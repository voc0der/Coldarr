//! Keeps the Radarr/Sonarr title slugs and item folders and media server item-ID/
//! server-ID lookups the web GUI's Links column needs to build a deep link into
//! each app. This is reference data that rarely changes - an item's folder only
//! when it moves - so it's refreshed on a schedule (see the "Refresh Links cache"
//! scheduled task) rather than live on every Plan/History page view.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::arrapi::{LinkTarget, RadarrClient, SonarrClient};
use crate::config::{MediaServer, null_default};
use crate::medialibrary::MediaLibrary;
use crate::store::FileStore;
use crate::time::Time;

/// Everything the Links column needs to build its links, without asking
/// Radarr/Sonarr/the media server live.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    #[serde(deserialize_with = "null_default")]
    pub radarr_title_slug_by_id: BTreeMap<i64, String>,
    #[serde(deserialize_with = "null_default")]
    pub sonarr_title_slug_by_id: BTreeMap<i64, String>,
    /// Each item's current folder - what `media_id_by_path` is keyed by.
    /// History records only the tier roots a move went between, so this is how a
    /// History row finds its media server item, wherever the item lives now. Absent
    /// from a cache written before they existed, until its next refresh; the link
    /// is then just omitted.
    #[serde(deserialize_with = "null_default")]
    pub radarr_path_by_id: BTreeMap<i64, String>,
    #[serde(deserialize_with = "null_default")]
    pub sonarr_path_by_id: BTreeMap<i64, String>,
    /// The media server the IDs below are from. Another one's links can't be built with
    /// them.
    pub media_server: MediaServer,
    #[serde(alias = "jellyfin_path_to_id", deserialize_with = "null_default")]
    pub media_id_by_path: HashMap<String, String>,
    #[serde(alias = "jellyfin_server_id")]
    pub media_server_id: String,
    /// Zero until a refresh has succeeded at least once - callers use this to tell
    /// "nothing known yet" (e.g. a fresh install before its first scheduled
    /// refresh) from "refreshed, but nothing to report."
    pub refreshed_at: Time,
}

#[derive(Debug)]
pub struct Store(FileStore<Snapshot>);

impl Store {
    pub fn load(path: &str) -> anyhow::Result<Store> {
        FileStore::load(path, "link cache").map(Store)
    }

    pub fn get(&self) -> Arc<Snapshot> {
        self.0.get()
    }

    /// Fetches every piece of Links reference data (skipping whichever app isn't
    /// configured) and replaces the snapshot. Partial data (e.g. a media server
    /// configured but Radarr not) is normal, not an error - only a genuine fetch
    /// failure against a configured app fails the refresh, and leaves the snapshot
    /// as it was: half a refresh would mix a fresh Sonarr catalog with a stale
    /// media server one.
    pub fn refresh(
        &self,
        radarr: Option<&RadarrClient>,
        sonarr: Option<&SonarrClient>,
        media: Option<&dyn MediaLibrary>,
    ) -> anyhow::Result<()> {
        let mut next = Snapshot {
            refreshed_at: Time::now(),
            ..Snapshot::default()
        };
        if let Some(radarr) = radarr {
            let targets = radarr
                .link_targets()
                .context("fetching radarr link targets")?;
            (next.radarr_title_slug_by_id, next.radarr_path_by_id) = split(targets);
        }
        if let Some(sonarr) = sonarr {
            let targets = sonarr
                .link_targets()
                .context("fetching sonarr link targets")?;
            (next.sonarr_title_slug_by_id, next.sonarr_path_by_id) = split(targets);
        }
        if let Some(media) = media {
            let app = media.server().app();
            next.media_server = media.server();
            next.media_id_by_path = media
                .library_item_ids()
                .with_context(|| format!("fetching {app} library item IDs"))?;
            next.media_server_id = media
                .server_id()
                .with_context(|| format!("fetching {app} server ID"))?;
        }
        self.0.update(|snapshot| *snapshot = next)
    }
}

/// Slugs and folders are stored as separate maps, so a cache file from before
/// folders were cached still loads.
fn split(targets: HashMap<i64, LinkTarget>) -> (BTreeMap<i64, String>, BTreeMap<i64, String>) {
    targets
        .into_iter()
        .map(|(id, target)| ((id, target.title_slug), (id, target.path)))
        .unzip()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin;
    use crate::testserver::{Reply, Server};

    fn store() -> (tempfile::TempDir, String, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/linkcache.json", dir.path().display());
        let store = Store::load(&path).unwrap();
        (dir, path, store)
    }

    /// Radarr, Sonarr and Jellyfin in one; the path `failing` answers 500.
    fn apps(failing: &'static str) -> Server {
        Server::new(move |r| match r.path.as_str() {
            path if path == failing => Reply::status(500, ""),
            "/api/v3/movie" => {
                Reply::ok(r#"[{"id": 1, "titleSlug": "movie-a", "path": "/cold/Movie A"}]"#)
            }
            "/api/v3/series" => {
                Reply::ok(r#"[{"id": 7, "titleSlug": "show-a", "path": "/cold/Show A"}]"#)
            }
            "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
            "/Users/u1/Items" => Reply::ok(
                r#"{"Items": [{"Id": "jf-7", "Type": "Series", "Path": "/cold/Show A"}]}"#,
            ),
            // System info.
            _ => Reply::ok(r#"{"Id": "server-1"}"#),
        })
    }

    fn refresh(store: &Store, server: &Server) -> anyhow::Result<()> {
        store.refresh(
            Some(&RadarrClient::new(&server.url, "key")),
            Some(&SonarrClient::new(&server.url, "key")),
            Some(&jellyfin::Client::new(&server.url, "key")),
        )
    }

    #[test]
    fn refreshes_and_persists() {
        let (_dir, path, store) = store();
        assert!(store.get().refreshed_at.is_zero());
        store.refresh(None, None, None).unwrap();
        let nothing = store.get();
        assert!(!nothing.refreshed_at.is_zero() && nothing.radarr_path_by_id.is_empty());

        refresh(&store, &apps("")).unwrap();
        let snapshot = Store::load(&path).unwrap().get();
        assert_eq!(snapshot, store.get());
        assert_eq!(snapshot.radarr_title_slug_by_id[&1], "movie-a");
        assert_eq!(snapshot.radarr_path_by_id[&1], "/cold/Movie A");
        assert_eq!(snapshot.sonarr_title_slug_by_id[&7], "show-a");
        assert_eq!(snapshot.sonarr_path_by_id[&7], "/cold/Show A");
        assert_eq!(snapshot.media_id_by_path["/cold/Show A"], "jf-7");
        assert_eq!(snapshot.media_server_id, "server-1");
    }

    #[test]
    fn any_failed_lookup_leaves_the_snapshot_unchanged() {
        for (failing, want) in [
            ("/api/v3/movie", "fetching radarr link targets"),
            ("/api/v3/series", "fetching sonarr link targets"),
            ("/Users/u1/Items", "fetching jellyfin library item IDs"),
            ("/System/Info", "fetching jellyfin server ID"),
        ] {
            let (_dir, _, store) = store();
            let e = refresh(&store, &apps(failing)).unwrap_err();
            assert_eq!(e.to_string(), want);
            assert!(store.get().refreshed_at.is_zero());
        }
    }

    /// A cache written before item folders were cached must still load (a failed
    /// load stops the server from starting), with its slugs intact.
    #[test]
    fn loads_a_cache_from_before_item_folders() {
        let (_dir, path, _) = store();
        std::fs::write(
            &path,
            r#"{"radarr_title_slug_by_id": {"1": "movie-a"}, "sonarr_title_slug_by_id": null,
                "jellyfin_path_to_id": {"/cold/Movie A": "jf-1"}, "jellyfin_server_id": "srv-1",
                "refreshed_at": "2026-01-02T03:04:05Z"}"#,
        )
        .unwrap();
        let snapshot = Store::load(&path).unwrap().get();
        assert_eq!(snapshot.radarr_title_slug_by_id[&1], "movie-a");
        assert_eq!(snapshot.media_id_by_path["/cold/Movie A"], "jf-1");
        assert!(snapshot.radarr_path_by_id.is_empty());
    }
}
