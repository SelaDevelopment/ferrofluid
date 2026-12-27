use crate::error::{Error, Result};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CONNECT: Duration = Duration::from_secs(10);
const DOWNLOAD: Duration = Duration::from_secs(120);

/// A library on Maven Central.
#[derive(Debug, Clone, Copy)]
pub struct Jar {
    /// The name of the file.
    pub name: &'static str,
    /// Where it is downloaded from.
    pub url: &'static str,
    /// Its checksum in lower case hex.
    pub sha256: &'static str,
}

/// The H2 database this crate works with. It needs Java 11 or newer.
pub const H2_JAR: Jar = Jar {
    name: "h2-2.6.260.jar",
    url: "https://repo1.maven.org/maven2/com/h2database/h2/2.6.260/h2-2.6.260.jar",
    sha256: "f56d88d44918981255857ae400f0df7f81cc4b085dd93b0aedccd76f76b9dbc7",
};

/// Downloads a library into a folder unless it is there, checks it and gives its path.
pub fn fetch(jar: &Jar, folder: &Path) -> Result<PathBuf> {
    let path = folder.join(jar.name);
    if fs::read(&path).is_ok_and(|bytes| sum(&bytes) == jar.sha256) {
        return Ok(path);
    }
    let bytes = download(jar.url).map_err(|e| {
        let text = format!("the download of {} failed, {}", jar.name, e.without_url());
        Error::Unreachable(text)
    })?;
    if sum(&bytes) != jar.sha256 {
        let text = format!("the download of {} has a wrong checksum", jar.name);
        return Err(Error::Refused(text));
    }
    fs::create_dir_all(folder)?;
    let part = folder.join(format!("{}.{:032x}", jar.name, rand::random::<u128>()));
    let done = fs::write(&part, &bytes).and_then(|()| fs::rename(&part, &path));
    if let Err(e) = done {
        let _ = fs::remove_file(&part);
        return Err(e.into());
    }
    Ok(path)
}

fn download(url: &str) -> reqwest::Result<Vec<u8>> {
    let client = Client::builder().connect_timeout(CONNECT).timeout(DOWNLOAD);
    let answer = client.build()?.get(url).send()?.error_for_status()?;
    answer.bytes().map(Vec::from)
}

fn sum(bytes: &[u8]) -> String {
    let mut text = String::new();
    for byte in Sha256::digest(bytes) {
        let _ = write!(text, "{byte:02x}");
    }
    text
}
