use crate::config::Redis;
use crate::error::{Error, Result};
use crate::gate::Pool;
use crate::store::{Backend, Stamp, Version};
use redis::{Client, Connection, ErrorKind, RedisError, ServerErrorKind, cmd, pipe};
use std::time::Duration;

const CONNECT: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(20);

// Writes only when the stamp is still the expected one.
const SWAP: &str = "
if (redis.call('HGET', KEYS[1], 's') or '') ~= ARGV[1] then return 0 end
redis.call('HSET', KEYS[1], 's', ARGV[2], 'd', ARGV[3])
redis.call('ZADD', KEYS[2], 0, ARGV[4])
return 1";

/// Entries as hashes with a stamp and data, and one sorted set with all keys.
pub(crate) struct RedisStore {
    client: Client,
    prefix: String,
    pool: Pool<Connection>,
}

type Row = (Option<Vec<u8>>, Option<Vec<u8>>);

impl RedisStore {
    pub(crate) fn open(config: &Redis) -> Result<Self> {
        let wrong = |e: RedisError| Error::Settings(e.to_string());
        let store = Self {
            client: Client::open(config.url.get()).map_err(wrong)?,
            prefix: config.prefix.clone(),
            pool: Pool::new(),
        };
        store.run(|c| cmd("PING").exec(c))?;
        Ok(store)
    }

    fn run<T>(&self, work: impl FnOnce(&mut Connection) -> redis::RedisResult<T>) -> Result<T> {
        let connect = || {
            let connection = self.client.get_connection_with_timeout(CONNECT)?;
            connection.set_read_timeout(Some(ANSWER))?;
            connection.set_write_timeout(Some(ANSWER))?;
            Ok(connection)
        };
        self.pool
            .run(|| connect().map_err(failed), |c| work(c).map_err(failed))
    }

    fn entry(&self, key: &str) -> String {
        format!("{}entry:{key}", self.prefix)
    }

    fn keys(&self) -> String {
        format!("{}keys", self.prefix)
    }
}

impl Backend for RedisStore {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        let mut read = cmd("HMGET");
        read.arg(self.entry(key)).arg("s").arg("d");
        let (Some(stamp), Some(bytes)) = self.run(|c| read.query::<Row>(c))? else {
            return Ok(None);
        };
        let stamp = Stamp::try_from(stamp)
            .map_err(|_| Error::Refused("a key belongs to something else".into()))?;
        Ok(Some((bytes, stamp.into())))
    }

    fn put(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> Result<()> {
        let mut both = pipe();
        both.atomic();
        both.cmd("HSET").arg(self.entry(key));
        both.arg("s").arg(&stamp[..]).arg("d").arg(bytes);
        both.cmd("ZADD").arg(self.keys()).arg(0).arg(key);
        self.run(|c| both.exec(c))
    }

    fn swap(
        &self,
        key: &str,
        was: Option<&Version>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>> {
        let was = was.map_or(&[][..], |v| &v.stamp);
        let mut swap = cmd("EVAL");
        swap.arg(SWAP).arg(2).arg(self.entry(key)).arg(self.keys());
        swap.arg(was).arg(&stamp[..]).arg(bytes).arg(key);
        let done: bool = self.run(|c| swap.query(c))?;
        Ok(done.then(|| stamp.into()))
    }

    fn delete(&self, key: &str) -> Result<()> {
        let mut both = pipe();
        both.atomic();
        both.cmd("DEL").arg(self.entry(key));
        both.cmd("ZREM").arg(self.keys()).arg(key);
        self.run(|c| both.exec(c))
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let end = [b"(", prefix.as_bytes(), &[0xFF]].concat();
        let mut list = cmd("ZRANGEBYLEX");
        list.arg(self.keys()).arg(format!("[{prefix}")).arg(end);
        self.run(|c| list.query(c))
    }
}

fn failed(e: RedisError) -> Error {
    let passing = [
        ErrorKind::Server(ServerErrorKind::BusyLoading),
        ErrorKind::Server(ServerErrorKind::MasterDown),
        ErrorKind::Server(ServerErrorKind::TryAgain),
    ];
    if e.is_io_error() || e.is_timeout() || e.is_connection_dropped() || passing.contains(&e.kind())
    {
        Error::Unreachable(e.to_string())
    } else {
        Error::Refused(e.to_string())
    }
}
