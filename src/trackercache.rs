//! Remembers which trackers each download announces to - what its
//! seeding requirement depends on (see [`crate::torrents`]). qBittorrent only
//! answers that one download per request, so for a few thousand downloads it's a
//! few thousand requests: exactly the kind of call [`crate::cutoffcache`] warns
//! must never run on a page view. It's refreshed only by the "Scan Torrent
//! Trackers" scheduled task or its "Scan now" button, and each download is looked up
//! once (then again only every so often, in case its trackers were edited), not on
//! every scan.
//!
//! Only tracker hosts are kept, never announce URLs: those usually carry the
//! account's passkey.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::null_default;
use crate::downloader::{Downloader, Torrent, is_not_found};
use crate::parallel;
use crate::store::FileStore;
use crate::time::{Time, days};

/// How many days a download's trackers are trusted before being looked up again -
/// they rarely change, but a tracker moving to a new domain changes them for every
/// download it has.
const REFRESH_AFTER_DAYS: i64 = 30;

/// Bounds how many tracker lookups run at once against the download client.
const LOOKUP_CONCURRENCY: usize = 4;

/// One download's trackers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    #[serde(deserialize_with = "null_default")]
    pub hosts: Vec<String>,
    pub checked_at: Time,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    /// Maps a (lower-case) hash to its trackers. A download with no entry hasn't
    /// been looked up yet, which is not the same as having no trackers.
    #[serde(deserialize_with = "null_default")]
    pub downloads: BTreeMap<String, Entry>,
    /// Every tracker host any scan has found, with when it was last seen. It's never
    /// pruned: the Seeding rules picker keeps offering a tracker after the downloads
    /// that used it are gone.
    #[serde(deserialize_with = "null_default")]
    pub seen: BTreeMap<String, Time>,
    /// Zero until a scan has completed.
    pub refreshed_at: Time,
}

impl Snapshot {
    /// The hosts cached for `hash`, or `None` if it hasn't been looked up.
    pub fn hosts(&self, hash: &str) -> Option<&[String]> {
        self.downloads.get(hash).map(|e| e.hosts.as_slice())
    }
}

#[derive(Debug)]
pub struct Store(FileStore<Snapshot>);

impl Store {
    pub fn load(path: &str) -> anyhow::Result<Store> {
        FileStore::load(path, "tracker cache").map(Store)
    }

    pub fn get(&self) -> Arc<Snapshot> {
        self.0.get()
    }

    /// Looks up the trackers of every download in `list` that isn't cached yet, or
    /// was cached too long ago, and forgets downloads the client no longer has.
    /// Hosts found are added to `seen`.
    ///
    /// It saves what it resolved even when some lookups fail - a scan of thousands
    /// of downloads shouldn't be thrown away over one hiccup - and returns how many
    /// it looked up along with the first failure. A download removed between the
    /// list and its lookup is skipped.
    pub fn refresh(
        &self,
        client: &dyn Downloader,
        list: &[Torrent],
        now: Time,
    ) -> (usize, anyhow::Result<()>) {
        let current = self.get();
        let todo: Vec<&str> = list
            .iter()
            .map(|t| t.hash.as_str())
            .filter(|&hash| {
                current
                    .downloads
                    .get(hash)
                    .is_none_or(|e| now.since(e.checked_at) > days(REFRESH_AFTER_DAYS))
            })
            .collect();
        let results = parallel::map(&todo, LOOKUP_CONCURRENCY, |hash| client.tracker_hosts(hash));

        let mut looked = 0;
        let mut failure = Ok(());
        let saved = self.0.update(|snapshot| {
            for (&hash, result) in todo.iter().zip(results) {
                match result {
                    Ok(hosts) => {
                        let entry = Entry {
                            hosts,
                            checked_at: now,
                        };
                        snapshot.downloads.insert(hash.to_string(), entry);
                        looked += 1;
                    }
                    Err(e) if is_not_found(&e) => {}
                    Err(e) if failure.is_ok() => {
                        failure =
                            Err(e.context(format!("looking up the trackers of download {hash}")));
                    }
                    Err(_) => {}
                }
            }
            let keep: HashSet<&str> = list.iter().map(|t| t.hash.as_str()).collect();
            snapshot
                .downloads
                .retain(|hash, _| keep.contains(hash.as_str()));

            // Seen comes from every cached download, plus each one's currently
            // working tracker - free in the listing, so the picker has hosts to
            // offer even before a scan has looked up a single download.
            let cached = snapshot.downloads.values().flat_map(|e| &e.hosts);
            let live = list
                .iter()
                .map(|t| &t.tracker_host)
                .filter(|h| !h.is_empty());
            snapshot
                .seen
                .extend(cached.chain(live).map(|host| (host.clone(), now)));
            if failure.is_ok() {
                snapshot.refreshed_at = now;
            }
        });
        (looked, saved.and(failure))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qbit;
    use crate::testserver::{Reply, Server};

    /// Each download's trackers, among a pseudo-tracker and passkeys.
    fn trackers() -> (Server, qbit::Client) {
        let server = Server::new(|r| {
            let hosts: &[&str] = match r.query("hash").as_str() {
                "a" => &["tracker.example.org"],
                "b" => &["one.example.net", "two.example.net"],
                "c" => &[],
                "broken" => return Reply::status(500, "boom"),
                _ => return Reply::not_found(),
            };
            let mut list = vec![serde_json::json!({"url": "** [DHT] **"})];
            for host in hosts {
                list.push(serde_json::json!({"url": format!("https://{host}/announce/PASSKEY")}));
            }
            Reply::json(&list.into())
        });
        let client = qbit::Client::new(&server.url, qbit::Auth::default());
        (server, client)
    }

    fn torrent(hash: &str) -> Torrent {
        Torrent {
            hash: hash.into(),
            ..Torrent::default()
        }
    }

    #[test]
    fn looks_up_only_what_it_does_not_know() {
        let (server, client) = trackers();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/trackers.json", dir.path().display());
        let store = Store::load(&path).unwrap();
        let now = Time::parse("2026-10-11T00:00:00Z").unwrap();

        let c = Torrent {
            tracker_host: "live.example.com".into(),
            ..torrent("c")
        };
        let list = [torrent("a"), torrent("b"), c, torrent("gone")];
        let (looked, result) = store.refresh(&client, &list, now);
        result.unwrap();
        assert_eq!(looked, 3, "the vanished one is skipped");
        let snapshot = store.get();
        assert_eq!(
            snapshot.hosts("b").unwrap(),
            ["one.example.net", "two.example.net"]
        );
        assert!(
            snapshot.hosts("c").unwrap().is_empty(),
            "looked up, with no trackers"
        );
        assert_eq!(snapshot.hosts("gone"), None);
        assert_eq!(
            snapshot.seen.keys().collect::<Vec<_>>(),
            [
                "live.example.com",
                "one.example.net",
                "tracker.example.org",
                "two.example.net"
            ]
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("PASSKEY"),
            "an announce URL's passkey reached the file"
        );

        // A second scan looks nothing up again; a download that's gone is forgotten,
        // but its trackers stay in seen.
        let lookups = || {
            server
                .requests()
                .iter()
                .filter(|r| r.query("hash") == "a")
                .count()
        };
        let (looked, result) = store.refresh(&client, &[torrent("a")], now.plus(days(1)));
        assert_eq!((looked, result.is_ok(), lookups()), (0, true, 1));
        let store = Store::load(&path).unwrap();
        assert_eq!(store.get().hosts("b"), None);
        assert_eq!(store.get().seen.len(), 4);

        let (_, result) = store.refresh(&client, &[torrent("a")], now.plus(days(31)));
        assert_eq!(
            (result.is_ok(), lookups()),
            (true, 2),
            "after a month it's asked again"
        );
    }

    #[test]
    fn keeps_what_it_resolved_when_some_fail() {
        let (_server, client) = trackers();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/trackers.json", dir.path().display());
        let store = Store::load(&path).unwrap();
        let list = [torrent("broken"), torrent("a"), torrent("broken")];
        let (looked, result) = store.refresh(&client, &list, Time::now());
        assert_eq!(looked, 1);
        assert!(result.unwrap_err().to_string().contains("download broken"));
        let snapshot = Store::load(&path).unwrap().get();
        assert!(snapshot.hosts("a").is_some());
        assert!(snapshot.refreshed_at.is_zero(), "the scan isn't complete");

        std::fs::create_dir(format!("{path}.tmp")).unwrap();
        let (_, result) = store.refresh(&client, &[], Time::now());
        assert!(result.is_err(), "a cache that can't be saved should say so");
    }
}
