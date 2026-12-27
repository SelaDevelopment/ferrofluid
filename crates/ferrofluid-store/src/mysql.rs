use crate::config::Sql;
use crate::error::{Error, Result};
use crate::gate::Pool;
use crate::store::{Backend, Stamp, Version};
use mysql::prelude::Queryable;
use mysql::{Conn, DriverError, Error as SqlError, OptsBuilder};
use std::time::Duration;

const CONNECT: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(20);

const NO_TABLE: u16 = 1146;
const TAKEN: u16 = 1062;
// Too many connections, shutdown, lock timeout, deadlock, killed and idle for too long.
const PASSING: [u16; 6] = [1040, 1053, 1205, 1213, 1927, 4031];

/// Entries as rows of one table in MySQL or MariaDB.
pub(crate) struct SqlStore {
    options: OptsBuilder,
    table: String,
    pool: Pool<Conn>,
}

impl SqlStore {
    pub(crate) fn open(config: &Sql) -> Result<Self> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        if config.prefix.len() > 40 || !config.prefix.bytes().all(plain) {
            let text = "the table prefix has other signs than letters, digits and _";
            return Err(Error::Settings(text.into()));
        }
        let options = OptsBuilder::new()
            .ip_or_hostname(Some(&config.host))
            .tcp_port(config.port)
            .user(Some(&config.user))
            .pass(Some(config.password.get()))
            .db_name(Some(&config.database))
            .prefer_socket(false)
            .init(vec!["SET autocommit = 1"])
            .tcp_connect_timeout(Some(CONNECT))
            .read_timeout(Some(ANSWER))
            .write_timeout(Some(ANSWER));
        let store = Self {
            options,
            table: format!("{}entries", config.prefix),
            pool: Pool::new(),
        };
        store.prepare()?;
        Ok(store)
    }

    // A user that may not create tables can still use an existing one.
    fn prepare(&self) -> Result<()> {
        let look = format!("SELECT 1 FROM {} LIMIT 0", self.table);
        let make = format!(
            "CREATE TABLE IF NOT EXISTS {} (
                name VARBINARY(700) NOT NULL PRIMARY KEY,
                stamp BINARY(16) NOT NULL,
                data LONGBLOB NOT NULL
            ) ENGINE = InnoDB ROW_FORMAT = DYNAMIC",
            self.table
        );
        self.run(|c| match c.query_drop(&look) {
            Err(e) if code(&e) == Some(NO_TABLE) => c.query_drop(&make),
            done => done,
        })
    }

    fn run<T>(&self, work: impl FnOnce(&mut Conn) -> mysql::Result<T>) -> Result<T> {
        self.pool.run(
            || Conn::new(self.options.clone()).map_err(failed),
            |c| work(c).map_err(failed),
        )
    }
}

impl Backend for SqlStore {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        let read = format!("SELECT data, stamp FROM {} WHERE name = ?", self.table);
        let row = self.run(|c| c.exec_first::<(Vec<u8>, Vec<u8>), _, _>(&read, (key,)))?;
        let Some((bytes, stamp)) = row else {
            return Ok(None);
        };
        let stamp = Stamp::try_from(stamp)
            .map_err(|_| Error::Refused("the table belongs to something else".into()))?;
        Ok(Some((bytes, stamp.into())))
    }

    fn put(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> Result<()> {
        let write = format!(
            "REPLACE INTO {} (name, stamp, data) VALUES (?, ?, ?)",
            self.table
        );
        self.run(|c| c.exec_drop(&write, (key, &stamp[..], bytes)))
    }

    fn swap(
        &self,
        key: &str,
        was: Option<&Version>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>> {
        let done = if let Some(was) = was {
            let write = format!(
                "UPDATE {} SET stamp = ?, data = ? WHERE name = ? AND stamp = ?",
                self.table
            );
            self.run(|c| {
                c.exec_drop(&write, (&stamp[..], bytes, key, &was.stamp[..]))?;
                Ok(c.affected_rows() == 1)
            })?
        } else {
            let write = format!(
                "INSERT INTO {} (name, stamp, data) VALUES (?, ?, ?)",
                self.table
            );
            self.run(|c| match c.exec_drop(&write, (key, &stamp[..], bytes)) {
                Err(e) if code(&e) == Some(TAKEN) => Ok(false),
                done => done.map(|()| true),
            })?
        };
        Ok(done.then(|| stamp.into()))
    }

    fn delete(&self, key: &str) -> Result<()> {
        let remove = format!("DELETE FROM {} WHERE name = ?", self.table);
        self.run(|c| c.exec_drop(&remove, (key,)))
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let list = format!(
            "SELECT name FROM {} WHERE name >= ? AND name < ?",
            self.table
        );
        let end = [prefix.as_bytes(), &[0xFF]].concat();
        self.run(|c| c.exec(&list, (prefix, end)))
    }
}

fn code(e: &SqlError) -> Option<u16> {
    match e {
        SqlError::MySqlError(e) => Some(e.code),
        _ => None,
    }
}

fn failed(e: SqlError) -> Error {
    let passing = match &e {
        SqlError::IoError(_) | SqlError::CodecError(_) => true,
        SqlError::DriverError(e) => matches!(
            e,
            DriverError::ConnectTimeout | DriverError::CouldNotConnect(_) | DriverError::Timeout
        ),
        SqlError::MySqlError(e) => PASSING.contains(&e.code),
        _ => false,
    };
    let text = match e {
        SqlError::MySqlError(e) => format!("{}, {}", e.code, e.message),
        e => e.to_string(),
    };
    if passing {
        Error::Unreachable(text)
    } else {
        Error::Refused(text)
    }
}
