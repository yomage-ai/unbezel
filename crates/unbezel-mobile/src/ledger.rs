//! Small on-disk record of which shared cards this device has already seen and downloaded.
//!
//! The table catalog only describes shared state. Without this record a restart would forget
//! finished downloads (and fetch a second copy) and treat every card as new.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    /// Card key -> saved files, relative to the inbox when possible. iOS moves the app
    /// container on update, so absolute paths would not survive.
    #[serde(default)]
    downloads: BTreeMap<String, Vec<String>>,
    /// Table ID -> card keys already shown to the user.
    #[serde(default)]
    seen: BTreeMap<String, BTreeSet<String>>,
}

/// In-memory by default. [`TableLedger::open`] attaches a file.
#[derive(Debug, Default)]
pub(crate) struct TableLedger {
    file: Option<PathBuf>,
    inbox: PathBuf,
    data: Data,
    dirty: bool,
}

pub(crate) fn all_exist(paths: &[String]) -> bool {
    !paths.is_empty() && paths.iter().all(|p| Path::new(p).is_file())
}

impl TableLedger {
    /// An unreadable record only costs the "downloaded" and "new" marks, so start over.
    pub(crate) fn open(file: PathBuf, inbox: PathBuf) -> Self {
        let data = std::fs::read(&file)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        Self {
            file: Some(file),
            inbox,
            data,
            dirty: false,
        }
    }

    /// Saved files for a card, or empty when any of them has since been removed.
    pub(crate) fn files(&self, key: &str) -> Vec<String> {
        let paths: Vec<String> = self
            .data
            .downloads
            .get(key)
            .into_iter()
            .flatten()
            .map(|p| self.inbox.join(p).to_string_lossy().into_owned())
            .collect();
        if all_exist(&paths) { paths } else { Vec::new() }
    }

    pub(crate) fn record_files(&mut self, key: &str, paths: &[String]) {
        let stored = paths
            .iter()
            .map(|p| {
                Path::new(p)
                    .strip_prefix(&self.inbox)
                    .map_or_else(|_| p.clone(), |rel| rel.to_string_lossy().into_owned())
            })
            .collect();
        self.data.downloads.insert(key.to_owned(), stored);
        self.dirty = true;
    }

    pub(crate) fn knows_table(&self, circle: &str) -> bool {
        self.data.seen.contains_key(circle)
    }

    pub(crate) fn add_table(&mut self, circle: &str) {
        self.data.seen.entry(circle.to_owned()).or_default();
        self.dirty = true;
    }

    pub(crate) fn is_seen(&self, circle: &str, key: &str) -> bool {
        self.data.seen.get(circle).is_some_and(|s| s.contains(key))
    }

    pub(crate) fn mark_seen(&mut self, circle: &str, key: &str) -> bool {
        let added = self
            .data
            .seen
            .entry(circle.to_owned())
            .or_default()
            .insert(key.to_owned());
        self.dirty |= added;
        added
    }

    /// Forgets tables that were left and cards that were recalled.
    pub(crate) fn retain(&mut self, tables: &BTreeSet<&str>, cards: &BTreeSet<&str>) {
        let before = self.len();
        self.data.seen.retain(|id, _| tables.contains(id.as_str()));
        for keys in self.data.seen.values_mut() {
            keys.retain(|key| cards.contains(key.as_str()));
        }
        self.data
            .downloads
            .retain(|key, _| cards.contains(key.as_str()));
        self.dirty |= self.len() != before;
    }

    fn len(&self) -> usize {
        self.data.downloads.len()
            + self.data.seen.len()
            + self.data.seen.values().map(BTreeSet::len).sum::<usize>()
    }

    /// Replaces the file atomically. A failed write is retried with the next change.
    pub(crate) fn save(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(file) = &self.file else {
            self.dirty = false;
            return;
        };
        let write = || -> std::io::Result<()> {
            let tmp = file.with_extension("tmp");
            let mut out = std::fs::File::create(&tmp)?;
            out.write_all(&serde_json::to_vec(&self.data)?)?;
            out.sync_all()?;
            std::fs::rename(&tmp, file)
        };
        if write().is_ok() {
            self.dirty = false;
        }
    }
}
