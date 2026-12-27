//! Keeps a log of moves Coldarr has performed, so the planner can enforce a
//! cooldown and avoid moving the same item over and over.

mod downloads;

use std::cmp::Reverse;

use jiff::SignedDuration;
use serde::{Deserialize, Serialize};

use crate::model::{ArrApp, Key};
use crate::store::FileStore;
use crate::time::Time;
pub use downloads::{DownloadAction, DownloadEvent, DownloadLog};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub arr_app: ArrApp,
    #[serde(default)]
    pub item_id: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub from_tier: String,
    #[serde(default)]
    pub from_path: String,
    #[serde(default)]
    pub to_tier: String,
    #[serde(default)]
    pub to_path: String,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub moved_at: Time,
}

impl Record {
    pub fn key(&self) -> Key {
        Key {
            arr_app: self.arr_app,
            id: self.item_id,
        }
    }
}

/// An append-only log of past moves. The mover runs multiple volumes' moves in
/// parallel, each recording history as it completes.
#[derive(Debug)]
pub struct Store(FileStore<Vec<Record>>);

impl Store {
    pub fn load(path: &str) -> anyhow::Result<Store> {
        FileStore::load(path, "history").map(Store)
    }

    /// Records a completed move and saves the log at once, so a crash mid-run
    /// doesn't lose already-completed moves from the cooldown ledger.
    pub fn append(&self, record: Record) -> anyhow::Result<()> {
        self.0.update(|records| records.push(record))
    }

    /// The most recent time the given item was moved, if ever.
    pub fn last_moved(&self, key: Key) -> Option<Time> {
        let records = self.0.get();
        records
            .iter()
            .filter(|r| r.key() == key)
            .map(|r| r.moved_at)
            .max()
    }

    /// Whether the item was moved within the last cooldown window as of `now`.
    pub fn in_cooldown(&self, key: Key, cooldown: SignedDuration, now: Time) -> bool {
        self.last_moved(key)
            .is_some_and(|last| now.since(last) < cooldown)
    }

    /// Every recorded move, most recent first, for the history view.
    pub fn all(&self) -> Vec<Record> {
        let mut records = self.0.get().to_vec();
        records.sort_by_key(|r| Reverse(r.moved_at));
        records
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::days;

    fn record(id: i64, title: &str, moved_at: Time) -> Record {
        Record {
            arr_app: ArrApp::Radarr,
            item_id: id,
            title: title.into(),
            from_tier: "hot".into(),
            from_path: "/hot".into(),
            to_tier: "cold".into(),
            to_path: "/cold".into(),
            size_bytes: 5,
            moved_at,
        }
    }

    fn store() -> (tempfile::TempDir, String, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/history.json", dir.path().display());
        let store = Store::load(&path).unwrap();
        (dir, path, store)
    }

    #[test]
    fn records_survive_a_reload_most_recent_first() {
        let (_dir, path, store) = store();
        let now = Time::now();
        store
            .append(record(1, "Older", now.minus(days(1))))
            .unwrap();
        store.append(record(2, "Newer", now)).unwrap();
        let all = Store::load(&path).unwrap().all();
        assert_eq!(
            all,
            [
                record(2, "Newer", now),
                record(1, "Older", now.minus(days(1)))
            ]
        );
    }

    #[test]
    fn cooldown_runs_from_the_latest_move() {
        let (_dir, _, store) = store();
        let now = Time::now();
        let key = record(1, "", now).key();
        assert_eq!(store.last_moved(key), None);
        assert!(!store.in_cooldown(key, days(30), now));
        store.append(record(1, "", now.minus(days(5)))).unwrap();
        store.append(record(1, "", now.minus(days(48)))).unwrap();
        assert_eq!(store.last_moved(key), Some(now.minus(days(5))));
        assert!(store.in_cooldown(key, days(30), now));
        assert!(!store.in_cooldown(key, days(1), now));
        let series = Key {
            arr_app: ArrApp::Sonarr,
            id: 1,
        };
        assert!(!store.in_cooldown(series, days(30), now));
    }

    #[test]
    fn reads_the_format_on_disk() {
        let (_dir, path, _) = store();
        std::fs::write(
            &path,
            r#"[{"arr_app": "sonarr", "item_id": 7, "title": "Show", "from_tier": "hot",
                 "from_path": "/hot", "to_tier": "cold", "to_path": "/cold", "size_bytes": 12,
                 "moved_at": "2026-01-02T03:04:05.678901234-05:00"}]"#,
        )
        .unwrap();
        let all = Store::load(&path).unwrap().all();
        assert_eq!(all[0].arr_app, ArrApp::Sonarr);
        assert_eq!(
            all[0].moved_at,
            Time::parse("2026-01-02T08:04:05.678901234Z").unwrap()
        );
    }
}
