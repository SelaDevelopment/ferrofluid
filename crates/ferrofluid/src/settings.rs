// The settings in ferrofluid.toml.

use crate::hub::Hub;
use anyhow::{Context, Result};
use ferrofluid_store::{Config, H2_JAR, Worlds, fetch};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const NAME: &str = "ferrofluid.toml";
const FIRST: &str = include_str!("ferrofluid.toml");
// Files that can go away while the server is off.
const CACHE: &str = "cache/ferrofluid";

/// What ferrofluid.toml says.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Stored worlds that load when the server starts.
    #[serde(default)]
    pub load: Vec<String>,
    storage: Config,
}

impl Settings {
    /// Reads the settings of a server folder. The first start writes them.
    pub fn read(dir: &Path) -> Result<Self> {
        let path = dir.join(NAME);
        if !path.exists() {
            fs::write(&path, FIRST).with_context(|| format!("cannot write {}", path.display()))?;
        }
        let text = fs::read_to_string(&path)?;
        // The error of the parser would show the line, which may hold a password.
        toml::from_str(&text).map_err(|e| {
            let line = e
                .span()
                .map_or(0, |s| text[..s.start].matches('\n').count() + 1);
            anyhow::anyhow!(
                "line {line} of {} is wrong. {}",
                path.display(),
                e.message()
            )
        })
    }

    /// True when the storage runs in a Java process.
    pub fn needs_java(&self) -> bool {
        matches!(&self.storage, Config::H2(h2) if h2.host.is_none())
    }

    /// Opens the storage. Paths in the settings start at the server folder.
    pub fn open(&self, dir: &Path, java: Option<PathBuf>) -> Result<Arc<Hub>> {
        let mut config = self.storage.clone();
        match &mut config {
            Config::Folder(folder) => folder.path = dir.join(&folder.path),
            Config::H2(h2) if h2.host.is_none() => {
                h2.database = dir.join(&h2.database);
                if let Some(java) = java {
                    h2.java = java;
                }
                if h2.jar.as_os_str().is_empty() {
                    let jar = fetch(&H2_JAR, &dir.join(CACHE));
                    h2.jar = jar.context("cannot get the H2 library")?;
                }
            }
            _ => {}
        }
        let store = ferrofluid_store::open(&config).context("cannot open the storage of worlds")?;
        let worlds = Worlds::open(store).context("cannot use the storage of worlds")?;
        Hub::start(worlds, dir.join(CACHE))
    }
}
