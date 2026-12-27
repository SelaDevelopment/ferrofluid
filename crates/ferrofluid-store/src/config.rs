use serde::{Deserialize, Serialize};
use std::fmt::{Debug, Formatter, Result};
use std::path::PathBuf;

/// Where worlds are stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Config {
    /// A folder on this computer.
    Folder(Folder),
    /// A Redis server.
    Redis(Redis),
    /// A MySQL server.
    MySql(Sql),
    /// A MariaDB server.
    MariaDb(Sql),
    /// Amazon S3 or another service that speaks its protocol.
    S3(S3),
    /// An H2 database.
    H2(H2),
}

/// The settings of a folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Folder {
    /// Created when it is missing.
    pub path: PathBuf,
}

/// The settings of a Redis server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Redis {
    /// The address with user, password and database number. The scheme rediss turns TLS on.
    pub url: Secret,
    /// What every key starts with.
    #[serde(default = "redis_prefix")]
    pub prefix: String,
}

/// The settings of a MySQL or MariaDB server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sql {
    /// The name or address of the server.
    pub host: String,
    /// The port of the server.
    #[serde(default = "sql_port")]
    pub port: u16,
    /// The user that logs in.
    pub user: String,
    /// The password of the user.
    pub password: Secret,
    /// An existing database.
    pub database: String,
    /// What the name of the table starts with.
    #[serde(default = "sql_prefix")]
    pub prefix: String,
}

/// The settings of an S3 bucket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct S3 {
    /// The address of the service with http or https.
    pub endpoint: String,
    /// The region of the bucket.
    #[serde(default = "s3_region")]
    pub region: String,
    /// An existing bucket.
    pub bucket: String,
    /// The folder inside the bucket, empty for the top.
    #[serde(default)]
    pub folder: String,
    /// The public part of the key.
    pub access_key: String,
    /// The secret part of the key.
    pub secret_key: Secret,
    /// Puts the bucket into the path and not into the host name.
    #[serde(default)]
    pub path_style: bool,
}

/// The settings of an H2 database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct H2 {
    /// The file without its ending, or the name of the database when a host is given.
    pub database: PathBuf,
    /// An admin of the database. A new database gets this user.
    pub user: String,
    /// The password of the user.
    pub password: Secret,
    /// An H2 server that runs already. Without it the database runs inside a process of its own.
    #[serde(default)]
    pub host: Option<String>,
    /// The port of that server or for the new process, 0 for any free one.
    #[serde(default)]
    pub port: u16,
    /// The Java program of the new process, version 11 or newer.
    #[serde(default = "java")]
    pub java: PathBuf,
    /// The H2 library of the new process.
    #[serde(default)]
    pub jar: PathBuf,
}

/// A text that never shows up in debug output.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub(crate) fn get(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(text: String) -> Self {
        Self(text)
    }
}

impl Debug for Secret {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        f.write_str("hidden")
    }
}

fn redis_prefix() -> String {
    "ferrofluid:".into()
}

fn sql_port() -> u16 {
    3306
}

fn sql_prefix() -> String {
    "ferrofluid_".into()
}

fn s3_region() -> String {
    "us-east-1".into()
}

fn java() -> PathBuf {
    "java".into()
}
