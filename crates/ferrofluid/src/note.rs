// The note in a world folder that says which stored world it came from.

use ferrofluid_format::Mark;
use std::fs;
use std::io::Result;
use std::path::Path;

const NAME: &str = "ferrofluid.txt";

/// Where a world folder came from and how much of it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Note {
    pub world: String,
    /// The stored version, empty for a copy that is not saved.
    pub version: String,
    pub mark: Option<Mark>,
}

impl Note {
    pub fn read(folder: &Path) -> Option<Self> {
        let text = fs::read_to_string(folder.join(NAME)).ok()?;
        let mut lines = text.lines();
        Some(Self {
            world: lines.next()?.to_owned(),
            version: lines.next()?.to_owned(),
            mark: lines.next().and_then(Mark::parse),
        })
    }

    pub fn write(&self, folder: &Path) -> Result<()> {
        let mark = self.mark.map(|m| m.to_string()).unwrap_or_default();
        let text = format!("{}\n{}\n{mark}\n", self.world, self.version);
        let part = folder.join("ferrofluid.part");
        fs::write(&part, text)?;
        fs::rename(part, folder.join(NAME))
    }
}
