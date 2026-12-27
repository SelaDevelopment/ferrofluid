use crate::config::H2;
use crate::error::{Error, Result, chain};
use crate::gate::{Gate, Pool, lock};
use crate::java::Java;
use crate::prompt::Prompt;
use crate::store::{Backend, Stamp, Version};
use std::fs;
use std::path::{Path, PathBuf, absolute};
use std::process::Command;
use std::result;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::runtime::{Builder, Runtime};
use tokio::time::timeout;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{Client, Config, NoTls, Row};

const CONNECT: Duration = Duration::from_secs(10);
const ANSWER: Duration = Duration::from_secs(20);
// Older H2 versions allow binary values up to 1 MB.
const PIECE: usize = 1_000_000;

const TABLE: &str = "CREATE TABLE IF NOT EXISTS ferrofluid_entries (
    name VARBINARY(700) NOT NULL,
    piece INT NOT NULL,
    stamp VARBINARY(16) NOT NULL,
    data BINARY LARGE OBJECT NOT NULL,
    PRIMARY KEY (name, piece)
)";
const INSERT: &str =
    "INSERT INTO ferrofluid_entries (name, piece, stamp, data) VALUES ($1, $2, $3, $4)";

// A commit alone reaches the file half a second later, which is enough for removed entries.
const SAVE_LATER: &str = "COMMIT";
// The file has the change even when H2 ends now.
const SAVE: &str = "COMMIT; CHECKPOINT";
// The disk has this change and all before it.
const SAVE_ALL: &str = "COMMIT; CHECKPOINT SYNC";

type Value<'a> = (&'a (dyn ToSql + Sync), Type);

/// Entries as rows of 1 MB in an H2 database, reached through its PostgreSQL protocol.
pub(crate) struct H2Store {
    user: String,
    password: String,
    place: Place,
    pool: Pool<Link>,
    // H2 keeps unsaved changes in memory and a few large ones at once are too much for it.
    writes: Gate,
}

enum Place {
    Running {
        host: String,
        port: u16,
        name: String,
    },
    Own(Own),
}

// A database that runs in a process of this server.
struct Own {
    java: PathBuf,
    jar: PathBuf,
    folder: PathBuf,
    name: String,
    port: u16,
    server: Mutex<Option<Java>>,
}

impl H2Store {
    pub(crate) fn open(config: &H2) -> Result<Self> {
        let place = match &config.host {
            Some(host) => Place::Running {
                host: host.clone(),
                port: config.port,
                name: text(&config.database)?,
            },
            None => Place::Own(Own::new(config)?),
        };
        let store = Self {
            user: config.user.clone(),
            password: config.password.get().to_owned(),
            place,
            pool: Pool::new(),
            writes: Gate::new(1),
        };
        if let Place::Own(own) = &store.place
            && !own.file().exists()
        {
            // Only this first server may create a database, so that nobody else can later.
            *lock(&own.server) = Some(own.start(true)?);
            store.run(|link| link.say("SHUTDOWN").or(Ok(())))?;
            store.pool.clear();
            *lock(&own.server) = None;
        }
        store.run(|link| {
            link.say(TABLE)?;
            // Only an admin may do this, so a wrong user shows up here.
            link.say("CHECKPOINT")
        })?;
        Ok(store)
    }

    fn run<T>(&self, work: impl FnOnce(&mut Link) -> Result<T>) -> Result<T> {
        self.pool.run(|| self.connect(), work)
    }

    fn connect(&self) -> Result<Link> {
        match &self.place {
            Place::Running { host, port, name } => {
                Link::new(host, *port, name, &self.user, &self.password)
            }
            Place::Own(own) => {
                let port = own.port()?;
                let link = Link::new("127.0.0.1", port, &own.name, &self.user, &self.password);
                link.map_err(|e| own.explain(e))
            }
        }
    }

    // Does several steps as one change.
    fn change(&self, save: &str, work: impl FnOnce(&Link) -> Result<bool>) -> Result<bool> {
        let _pass = self.writes.enter()?;
        self.run(|link| {
            link.say("BEGIN")?;
            match work(link) {
                Ok(true) => link.say(save).map(|()| true),
                Ok(false) => link.say("ROLLBACK").map(|()| false),
                // The connection is not used again and H2 takes the change back.
                Err(e) => Err(e),
            }
        })
    }
}

impl Backend for H2Store {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        // Older H2 versions can not send a large object as it is.
        let read = "SELECT stamp, CAST(data AS VARBINARY(1000000)) FROM ferrofluid_entries
                    WHERE name = $1 ORDER BY piece";
        let rows = self.run(|link| link.read(read, &[(&key.as_bytes(), Type::BYTEA)]))?;
        let mut found = None;
        for row in rows {
            let stamp: &[u8] = row.try_get(0).map_err(failed)?;
            let data: &[u8] = row.try_get(1).map_err(failed)?;
            let (bytes, _) = found.get_or_insert_with(|| (Vec::new(), stamp.to_vec()));
            bytes.extend_from_slice(data);
        }
        let Some((bytes, stamp)) = found else {
            return Ok(None);
        };
        let stamp = Stamp::try_from(stamp)
            .map_err(|_| Error::Refused("the table belongs to something else".into()))?;
        Ok(Some((bytes, stamp.into())))
    }

    fn put(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> Result<()> {
        self.change(SAVE, |link| {
            link.remove(key, 0)?;
            link.insert(key, stamp, bytes, 0)?;
            Ok(true)
        })?;
        Ok(())
    }

    fn swap(
        &self,
        key: &str,
        was: Option<&Version>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>> {
        let first = bytes.chunks(PIECE).next().unwrap_or_default();
        let name = key.as_bytes();
        let done = self.change(SAVE_ALL, |link| {
            let new = [
                (&name as &(dyn ToSql + Sync), Type::BYTEA),
                (&0, Type::INT4),
                (&&stamp[..], Type::BYTEA),
                (&first, Type::BYTEA),
            ];
            let count = match was {
                None => link.write(INSERT, &new)?,
                Some(was) => link.write(
                    "UPDATE ferrofluid_entries SET stamp = $3, data = $4
                     WHERE name = $1 AND piece = $2 AND stamp = $5",
                    &[&new[..], &[(&&was.stamp[..], Type::BYTEA)]].concat(),
                )?,
            };
            if count == Some(1) {
                link.remove(key, 1)?;
                link.insert(key, stamp, bytes, 1)?;
            }
            Ok(count == Some(1))
        })?;
        Ok(done.then(|| stamp.into()))
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.change(SAVE_LATER, |link| link.remove(key, 0).map(|()| true))?;
        Ok(())
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let list = "SELECT name FROM ferrofluid_entries
                    WHERE name >= $1 AND name < $2 AND piece = 0";
        let end = [prefix.as_bytes(), &[0xFF]].concat();
        let range: [Value<'_>; 2] = [(&prefix.as_bytes(), Type::BYTEA), (&end, Type::BYTEA)];
        let rows = self.run(|link| link.read(list, &range))?;
        rows.iter()
            .map(|row| {
                let name = row.try_get(0).map_err(failed)?;
                Ok(String::from_utf8_lossy(name).into_owned())
            })
            .collect()
    }
}

impl Drop for H2Store {
    fn drop(&mut self) {
        if let Place::Own(own) = &self.place
            && lock(&own.server).as_ref().is_some_and(Java::runs)
        {
            // Closing the database cleanly also makes the file smaller.
            let _ = self.run(|link| link.say("SHUTDOWN"));
        }
    }
}

impl Own {
    fn new(config: &H2) -> Result<Self> {
        let file = absolute(&config.database)
            .map_err(|_| Error::Settings("the H2 database needs a file".into()))?;
        let (Some(folder), Some(name)) = (file.parent(), file.file_name()) else {
            return Err(Error::Settings("the H2 database needs a file".into()));
        };
        fs::create_dir_all(folder).map_err(|e| Error::Refused(e.to_string()))?;
        Ok(Self {
            java: config.java.clone(),
            jar: config.jar.clone(),
            folder: folder.to_owned(),
            name: text(Path::new(name))?,
            port: config.port,
            server: Mutex::default(),
        })
    }

    fn file(&self) -> PathBuf {
        self.folder.join(format!("{}.mv.db", self.name))
    }

    fn start(&self, creates: bool) -> Result<Java> {
        if !self.jar.is_file() {
            let text = format!("the H2 library {} is missing", self.jar.display());
            return Err(Error::Settings(text));
        }
        let mut command = Command::new(&self.java);
        // A process without memory left is better replaced by a new one.
        command
            .args(["-Xmx256m", "-XX:+ExitOnOutOfMemoryError"])
            .args(["-Dh2.bindAddress=127.0.0.1", "-cp"])
            .arg(&self.jar)
            .args(["org.h2.tools.Server", "-pg", "-pgPort"])
            .arg(self.port.to_string())
            .arg("-baseDir")
            .arg(&self.folder);
        if creates {
            command.arg("-ifNotExists");
        }
        Java::start(command)
    }

    // The port of the server, which is started again after it ended.
    fn port(&self) -> Result<u16> {
        let mut server = lock(&self.server);
        if let Some(java) = server.as_ref().filter(|java| java.runs()) {
            return Ok(java.port());
        }
        *server = None;
        let java = server.insert(self.start(false)?);
        Ok(java.port())
    }

    // H2 closes the connection without a reason but prints one.
    fn explain(&self, e: Error) -> Error {
        // The message takes another way and may come a moment later.
        sleep(Duration::from_millis(100));
        let said = lock(&self.server).as_ref().map(Java::said);
        match (e, said.filter(|said| !said.is_empty())) {
            (Error::Refused(text), Some(said)) => Error::Refused(format!("{text}, {said}")),
            (Error::Unreachable(text), Some(said)) => Error::Unreachable(format!("{text}, {said}")),
            (e, _) => e,
        }
    }
}

// One connection. The runtime works only while a call waits.
struct Link {
    client: Client,
    runtime: Runtime,
}

impl Link {
    fn new(host: &str, port: u16, name: &str, user: &str, password: &str) -> Result<Self> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::Refused(e.to_string()))?;
        let mut config = Config::new();
        config.dbname(name).user(user).password(password);
        let connect = async { timeout(CONNECT, TcpStream::connect((host, port))).await };
        let stream = runtime.block_on(connect).map_err(|_| slow())?;
        let stream = stream.map_err(|e| Error::Unreachable(e.to_string()))?;
        let _ = stream.set_nodelay(true);
        let login = config.connect_raw(Prompt(stream), NoTls);
        let login = async { timeout(ANSWER, login).await };
        let (client, connection) = match runtime.block_on(login) {
            Ok(Ok(both)) => both,
            Ok(Err(e)) if e.is_closed() => {
                return Err(Error::Refused("H2 did not accept the login".into()));
            }
            Ok(Err(e)) => return Err(failed(e)),
            Err(_) => return Err(slow()),
        };
        runtime.spawn(connection);
        Ok(Self { client, runtime })
    }

    fn wait<T>(&self, work: impl Future<Output = Outcome<T>>) -> Result<T> {
        self.runtime
            .block_on(async { timeout(ANSWER, work).await })
            .map_err(|_| slow())?
            .map_err(failed)
    }

    fn say(&self, text: &str) -> Result<()> {
        self.wait(self.client.batch_execute(text))
    }

    fn read(&self, text: &str, values: &[Value<'_>]) -> Result<Vec<Row>> {
        self.wait(self.client.query_typed(text, values))
    }

    // Gives the number of changed rows, or None when the key is there already.
    fn write(&self, text: &str, values: &[Value<'_>]) -> Result<Option<u64>> {
        let write = async {
            match self.client.execute_typed(text, values).await {
                Err(e) if e.code() == Some(&SqlState::UNIQUE_VIOLATION) => Ok(None),
                done => done.map(Some),
            }
        };
        self.wait(write)
    }

    fn remove(&self, key: &str, from: i32) -> Result<()> {
        let remove = "DELETE FROM ferrofluid_entries WHERE name = $1 AND piece >= $2";
        let range: [Value<'_>; 2] = [(&key.as_bytes(), Type::BYTEA), (&from, Type::INT4)];
        self.write(remove, &range)?;
        Ok(())
    }

    // An entry without bytes still has one row.
    fn insert(&self, key: &str, stamp: Stamp, bytes: &[u8], from: usize) -> Result<()> {
        let empty = bytes.is_empty().then_some(&[][..]);
        let pieces = bytes.chunks(PIECE).chain(empty).zip(0i32..).skip(from);
        for (piece, number) in pieces {
            let row: [Value<'_>; 4] = [
                (&key.as_bytes(), Type::BYTEA),
                (&number, Type::INT4),
                (&&stamp[..], Type::BYTEA),
                (&piece, Type::BYTEA),
            ];
            if self.write(INSERT, &row)?.is_none() {
                return Err(Error::Unreachable("two writes met".into()));
            }
        }
        Ok(())
    }
}

type Outcome<T> = result::Result<T, tokio_postgres::Error>;

fn text(path: &Path) -> Result<String> {
    // H2 reads settings behind a semicolon.
    path.to_str()
        .filter(|name| !name.is_empty() && !name.contains(';'))
        .map(str::to_owned)
        .ok_or_else(|| Error::Settings("the H2 database needs a plain name".into()))
}

fn slow() -> Error {
    Error::Unreachable("H2 takes too long".into())
}

fn failed(e: tokio_postgres::Error) -> Error {
    let Some(reason) = e.as_db_error() else {
        return Error::Unreachable(chain(&e));
    };
    let text = reason.message().to_owned();
    // Waiting for a lock, a deadlock and a database that closes pass by.
    let passing = ["HYT00", "40001", "90098", "90121"];
    if passing.contains(&reason.code().code()) {
        Error::Unreachable(text)
    } else {
        Error::Refused(text)
    }
}
