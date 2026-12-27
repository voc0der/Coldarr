//! Remembers which downloads Radarr, Sonarr and Lidarr have confirmed importing.
//! Before moving a download off the download drive, Coldarr asks the app that
//! grabbed it whether the import happened, one request per download - and once an
//! app says yes, the answer can't change. Keeping the yeses means a download is
//! only ever asked about until it's confirmed, however many page views and plans it
//! sits through before it moves. "Not yet" is never kept: that can change any
//! minute.

use std::collections::{BTreeMap, HashSet};

use crate::store::FileStore;
use crate::time::Time;

/// When each confirmation was first seen, by "app|HASH".
#[derive(Debug)]
pub struct Store(FileStore<BTreeMap<String, Time>>);

/// Names one import: `app` having imported the download with this hash.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImportKey {
    pub app: String,
    /// Upper-cased, as the apps record it.
    pub hash: String,
}

fn key(app: &str, hash: &str) -> String {
    format!("{app}|{hash}")
}

impl Store {
    pub fn load(path: &str) -> anyhow::Result<Store> {
        FileStore::load(path, "import cache").map(Store)
    }

    /// Whether `app` has already confirmed importing the download with this
    /// (upper-cased) hash.
    pub fn imported(&self, app: &str, hash: &str) -> bool {
        self.0.get().contains_key(&key(app, hash))
    }

    /// Keeps each confirmation not already known, and drops every one whose hash
    /// isn't in `keep` - downloads qBittorrent no longer has, so the file doesn't
    /// grow forever. It writes only when something changed.
    pub fn record(
        &self,
        confirmed: &[ImportKey],
        keep: &HashSet<String>,
        now: Time,
    ) -> anyhow::Result<()> {
        self.0.update_if(|known| {
            let mut changed = false;
            for c in confirmed {
                known.entry(key(&c.app, &c.hash)).or_insert_with(|| {
                    changed = true;
                    now
                });
            }
            let before = known.len();
            known.retain(|key, _| {
                let hash = key.rsplit_once('|').map_or(key.as_str(), |(_, hash)| hash);
                keep.contains(hash)
            });
            changed || known.len() != before
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_confirmations_and_forgets_gone_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/imports.json", dir.path().display());
        let confirmation = |app: &str, hash: &str| ImportKey {
            app: app.into(),
            hash: hash.into(),
        };
        let keep = |hashes: &[&str]| hashes.iter().map(|h| h.to_string()).collect();
        let now = Time::parse("2026-10-11T00:00:00Z").unwrap();

        let store = Store::load(&path).unwrap();
        assert!(!store.imported("radarr", "ABC"));
        let (abc, def) = (confirmation("radarr", "ABC"), confirmation("sonarr", "DEF"));
        store
            .record(&[abc.clone(), def], &keep(&["ABC", "DEF"]), now)
            .unwrap();

        let store = Store::load(&path).unwrap();
        assert!(store.imported("radarr", "ABC") && store.imported("sonarr", "DEF"));
        assert!(
            !store.imported("sonarr", "ABC"),
            "a confirmation is per app"
        );

        // DEF is gone from qBittorrent; recording nothing new still prunes it.
        store.record(&[], &keep(&["ABC"]), now).unwrap();
        let store = Store::load(&path).unwrap();
        assert!(store.imported("radarr", "ABC") && !store.imported("sonarr", "DEF"));

        // Nothing changed, so nothing is written.
        std::fs::remove_file(&path).unwrap();
        store.record(&[abc], &keep(&["ABC"]), now).unwrap();
        assert!(!std::path::Path::new(&path).exists());
    }
}
