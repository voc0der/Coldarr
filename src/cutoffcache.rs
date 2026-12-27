//! Remembers which Radarr movies / Sonarr series currently have a file that
//! doesn't meet its quality profile's upgrade cutoff. Coldarr's scoring uses this
//! to keep such items on hot storage - the owning Arr app will keep searching for
//! a better release, so the folder isn't settled yet.
//!
//! This is deliberately never fetched live on a Dashboard/Plan page view:
//! Radarr/Sonarr's own /wanted/cutoff endpoint is known to be slow on real-world
//! libraries (Sonarr's especially, since it's evaluated per episode, not per
//! series), and doing that on every page load turned a v0.18.0 upgrade into an
//! outage for at least one real library. Instead this is refreshed on a schedule
//! (see the "Scan Quality Cutoffs" scheduled task) or on demand via its "Scan now"
//! button, exactly like the Links column's reference data.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::arrapi::{RadarrClient, SonarrClient};
use crate::store::FileStore;
use crate::time::Time;

/// Which items have an unmet quality cutoff, without asking Radarr/Sonarr live.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    #[serde(with = "id_set")]
    pub radarr_unmet_ids: HashSet<i64>,
    #[serde(with = "id_set")]
    pub sonarr_unmet_ids: HashSet<i64>,
    /// Zero until a refresh has succeeded at least once - callers use this to tell
    /// "nothing known yet" (e.g. a fresh install, or an upgrade before its first
    /// scan) from "refreshed, but nothing is cutoff-unmet."
    pub refreshed_at: Time,
}

/// Stored as `{"12": true}`.
mod id_set {
    use std::collections::{BTreeMap, HashSet};

    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    pub fn serialize<S: Serializer>(ids: &HashSet<i64>, s: S) -> Result<S::Ok, S::Error> {
        let ids: BTreeMap<i64, bool> = ids.iter().map(|&id| (id, true)).collect();
        ids.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<HashSet<i64>, D::Error> {
        let ids = Option::<BTreeMap<i64, bool>>::deserialize(d)?.unwrap_or_default();
        Ok(ids
            .into_iter()
            .filter(|(_, unmet)| *unmet)
            .map(|(id, _)| id)
            .collect())
    }
}

#[derive(Debug)]
pub struct Store(FileStore<Snapshot>);

impl Store {
    pub fn load(path: &str) -> anyhow::Result<Store> {
        FileStore::load(path, "quality-cutoff cache").map(Store)
    }

    pub fn get(&self) -> Arc<Snapshot> {
        self.0.get()
    }

    /// Fetches Radarr/Sonarr's wanted/cutoff lists (skipping an app that isn't
    /// configured) and replaces the snapshot. This is the only place Coldarr ever
    /// asks for them - always from a scheduled tick or an explicit "Scan now"
    /// click, never from a page request, so however long a large library's scan
    /// genuinely takes never blocks anyone looking at the Dashboard or Plan page.
    pub fn refresh(
        &self,
        radarr: Option<&RadarrClient>,
        sonarr: Option<&SonarrClient>,
    ) -> anyhow::Result<()> {
        let mut next = Snapshot {
            refreshed_at: Time::now(),
            ..Snapshot::default()
        };
        if let Some(radarr) = radarr {
            next.radarr_unmet_ids = radarr
                .cutoff_unmet_movie_ids()
                .context("fetching radarr cutoff-unmet movie IDs")?;
        }
        if let Some(sonarr) = sonarr {
            next.sonarr_unmet_ids = sonarr
                .cutoff_unmet_series_ids()
                .context("fetching sonarr cutoff-unmet series IDs")?;
        }
        self.0.update(|snapshot| *snapshot = next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::{Reply, Server};

    fn store() -> (tempfile::TempDir, String, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/cutoffs.json", dir.path().display());
        let store = Store::load(&path).unwrap();
        (dir, path, store)
    }

    #[test]
    fn refreshes_what_is_configured_and_persists() {
        let (_dir, path, store) = store();
        assert!(store.get().refreshed_at.is_zero());
        store.refresh(None, None).unwrap();
        assert!(!store.get().refreshed_at.is_zero());
        assert!(store.get().radarr_unmet_ids.is_empty());

        let server = Server::fixed(
            200,
            r#"{"records": [{"id": 1, "seriesId": 7}, {"id": 2, "seriesId": 7}], "totalRecords": 2}"#,
        );
        let radarr = RadarrClient::new(&server.url, "key");
        let sonarr = SonarrClient::new(&server.url, "key");
        store.refresh(Some(&radarr), Some(&sonarr)).unwrap();
        let reloaded = Store::load(&path).unwrap().get();
        assert_eq!(reloaded, store.get());
        assert_eq!(reloaded.radarr_unmet_ids, HashSet::from([1, 2]));
        assert_eq!(reloaded.sonarr_unmet_ids, HashSet::from([7]));
    }

    #[test]
    fn a_failed_refresh_changes_nothing() {
        let (_dir, _, store) = store();
        let server = Server::new(|_| Reply::status(500, "boom"));
        let radarr = RadarrClient::new(&server.url, "key");
        let sonarr = SonarrClient::new(&server.url, "key");
        let e = store.refresh(Some(&radarr), None).unwrap_err();
        assert!(e.to_string().contains("radarr"));
        let e = store.refresh(None, Some(&sonarr)).unwrap_err();
        assert!(e.to_string().contains("sonarr"));
        assert!(store.get().refreshed_at.is_zero());
    }

    #[test]
    fn reads_the_format_on_disk() {
        let (_dir, path, _) = store();
        std::fs::write(
            &path,
            r#"{"radarr_unmet_ids": {"3": true, "4": false}, "sonarr_unmet_ids": null,
                "refreshed_at": "2026-01-02T03:04:05.123456789+05:30"}"#,
        )
        .unwrap();
        let snapshot = Store::load(&path).unwrap().get();
        assert_eq!(snapshot.radarr_unmet_ids, HashSet::from([3]));
        assert!(snapshot.sonarr_unmet_ids.is_empty() && !snapshot.refreshed_at.is_zero());
        assert_eq!(
            serde_json::to_value(&snapshot.radarr_unmet_ids).unwrap(),
            serde_json::json!([3])
        );
        assert_eq!(
            serde_json::to_value(&*snapshot).unwrap()["radarr_unmet_ids"],
            serde_json::json!({"3": true})
        );
    }
}
