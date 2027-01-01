use std::cmp::Reverse;

use serde::{Deserialize, Serialize};

use crate::config::null_default;
use crate::model::text_enum;
use crate::store::FileStore;
use crate::time::Time;

text_enum! {
    /// What Coldarr had the download client do.
    DownloadAction {
        Moved = "moved",
        Relabeled = "relabeled",
        Removed = "removed",
        /// A removal that left the files in place, because another download still
        /// seeds them.
        Unlisted = "unlisted",
    }
}

/// One thing Coldarr had the download client do to downloads. It's a log of its own rather
/// than library [`super::Record`]s: downloads have no Radarr/Sonarr item to verify
/// or put on cooldown, and their removals matter to see even more than their moves.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadEvent {
    pub action: DownloadAction,
    /// Names every download the action covered - more than one for cross-seeds
    /// sharing their files.
    #[serde(default, deserialize_with = "null_default")]
    pub names: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to_path: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub size_bytes: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default)]
    pub at: Time,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// An append-only log of what happened to downloads - the only record of what was
/// removed from the client.
#[derive(Debug)]
pub struct DownloadLog(FileStore<Vec<DownloadEvent>>);

impl DownloadLog {
    pub fn load(path: &str) -> anyhow::Result<DownloadLog> {
        FileStore::load(path, "download history").map(DownloadLog)
    }

    /// Records an event and saves the log at once, so a crash mid-run doesn't lose
    /// what already happened.
    pub fn append(&self, event: DownloadEvent) -> anyhow::Result<()> {
        self.0.update(|events| events.push(event))
    }

    /// Up to `n` events, most recent first.
    pub fn recent(&self, n: usize) -> Vec<DownloadEvent> {
        let mut events = self.0.get().to_vec();
        events.sort_by_key(|e| Reverse(e.at));
        events.truncate(n);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::days;

    #[test]
    fn recent_events_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/sub/downloads.json", dir.path().display());
        let log = DownloadLog::load(&path).unwrap();
        assert!(log.recent(10).is_empty());
        let start = Time::parse("2026-10-11T00:00:00Z").unwrap();
        for (i, action) in [
            DownloadAction::Moved,
            DownloadAction::Relabeled,
            DownloadAction::Removed,
        ]
        .into_iter()
        .enumerate()
        {
            log.append(DownloadEvent {
                action,
                names: vec!["a".into()],
                hashes: Vec::new(),
                from_path: String::new(),
                to_path: String::new(),
                size_bytes: i as i64,
                detail: String::new(),
                at: start.plus(days(i as i64)),
            })
            .unwrap();
        }
        let recent = DownloadLog::load(&path).unwrap().recent(2);
        let actions: Vec<_> = recent.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, ["removed", "relabeled"]);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("from_path") && raw.matches("size_bytes").count() == 2);
    }
}
