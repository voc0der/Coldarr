//! A small client for the Radarr and Sonarr (Servarr) v3 REST APIs - just
//! enough to inventory library items, check for active downloads, and perform
//! bulk root-folder moves - plus Lidarr's v1 API, which Coldarr only reads, to
//! learn whether a music download has been imported.

mod downloads;
mod radarr;
mod sonarr;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

pub use crate::http::StatusError;
use crate::http::{self, Params};
use crate::json::{api_structs, decode};
pub use downloads::LidarrClient;
pub use radarr::RadarrClient;
pub use sonarr::SonarrClient;

#[derive(Debug)]
struct Client {
    base_url: String,
    api_key: String,
    http: http::Client,
    /// The versioned API root - "/api/v3" for Radarr and Sonarr, "/api/v1" for
    /// Lidarr - for the endpoints every Servarr app shares.
    api: &'static str,
    /// How often a running command is checked on, and for how long.
    poll_interval: Duration,
    command_timeout: Duration,
}

/// Whether `err` is a 404 response - Radarr/Sonarr return this when asked about
/// an item ID they no longer know about (e.g. deleted from the library since
/// Coldarr moved it).
pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<StatusError>()
        .is_some_and(|e| e.code == 404)
}

api_structs! { "camelCase";
    /// What callers need of a command: to trigger one and poll it to
    /// completion, plus its name for recognizing what a listed command actually
    /// is (see [`Client::active_move_commands`]).
    struct Command {
        id: i64,
        name: String,
        status: String,
    }

    struct SystemStatus {
        version: String,
    }

    struct Tag {
        id: i64,
        label: String,
    }

    struct QualityProfile {
        id: i64,
        name: String,
    }

    struct WantedPage {
        records: Vec<WantedRecord>,
        total_records: i64,
    }

    /// A movie, or an episode of the series `series_id`.
    struct WantedRecord {
        id: i64,
        series_id: i64,
    }

    struct QueuePage {
        records: Vec<QueueRecord>,
    }

    struct QueueRecord {
        movie_id: i64,
        series_id: i64,
    }
}

/// What a Links-column deep link needs for one item.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkTarget {
    /// For the item's page in Radarr/Sonarr.
    pub title_slug: String,
    /// Its folder, which is what Jellyfin items are matched to Radarr/Sonarr
    /// items by.
    pub path: String,
}

/// An item's size and folder, straight from its app's database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemSize {
    pub size_bytes: i64,
    pub path: String,
}

/// The lookups every library fetch makes besides the items themselves.
struct Lookups {
    tags: HashMap<i64, String>,
    profiles: HashMap<i64, String>,
    busy: HashSet<i64>,
}

impl Lookups {
    /// The labels of the tags with these IDs; unknown ones are left out.
    fn tag_labels(&self, ids: &[i64]) -> Vec<String> {
        ids.iter()
            .filter_map(|id| self.tags.get(id).cloned())
            .collect()
    }

    fn profile(&self, id: i64) -> String {
        self.profiles.get(&id).cloned().unwrap_or_default()
    }
}

impl Client {
    fn new(base_url: &str, api_key: &str) -> Client {
        Client {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            http: http::Client::new(Duration::from_secs(30)),
            api: "/api/v3",
            poll_interval: Duration::from_millis(500),
            command_timeout: Duration::from_secs(120),
        }
    }

    fn get<T: DeserializeOwned + Default>(
        &self,
        path: &str,
        query: &Params<'_>,
    ) -> anyhow::Result<T> {
        let body = self.send("GET", path, query, None)?;
        decode(&body).with_context(|| format!("GET {path}: decoding response"))
    }

    fn post<T: DeserializeOwned + Default>(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> anyhow::Result<T> {
        let body = serde_json::to_vec(body).context("encoding request body")?;
        let body = self.send("POST", path, &[], Some(&body))?;
        decode(&body).with_context(|| format!("POST {path}: decoding response"))
    }

    fn put(&self, path: &str, body: &impl Serialize) -> anyhow::Result<()> {
        let body = serde_json::to_vec(body).context("encoding request body")?;
        self.send("PUT", path, &[], Some(&body)).map(drop)
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        query: &Params<'_>,
        body: Option<&[u8]>,
    ) -> anyhow::Result<Vec<u8>> {
        let mut url = format!("{}{path}", self.base_url);
        if !query.is_empty() {
            url = format!("{url}?{}", http::encode(query));
        }
        // The operator chooses the app's address in connection settings, and
        // reaching arbitrary LAN services is intentional.
        let response = self
            .http
            .send(
                method,
                &url,
                &[
                    ("X-Api-Key", &self.api_key),
                    ("Content-Type", "application/json"),
                ],
                body,
            )
            .with_context(|| format!("{method} {path}"))?;
        if !response.ok() {
            bail!(StatusError {
                method: method.to_string(),
                path: path.to_string(),
                code: response.status,
                body: response.text(),
            });
        }
        Ok(response.body)
    }

    /// Hits the system status endpoint common to Radarr, Sonarr and Lidarr, and
    /// returns the reported version - used to confirm a connection actually
    /// works before saving it.
    fn ping(&self) -> anyhow::Result<String> {
        let status: SystemStatus = self.get(&format!("{}/system/status", self.api), &[])?;
        Ok(status.version)
    }

    /// Fetches the app's items along with the lookups needed to normalize them.
    /// The four are independent, so they run concurrently - sequentially they
    /// add up to four round trips of network latency on every plan/dashboard
    /// page load. Any of them failing fails the fetch: without the queue, say,
    /// an item still being imported would look idle and get planned for a move.
    fn fetch_items<T>(
        &self,
        path: &str,
        busy: impl FnOnce() -> anyhow::Result<HashSet<i64>> + Send,
    ) -> anyhow::Result<(Vec<T>, Lookups)>
    where
        T: DeserializeOwned + Send,
    {
        std::thread::scope(|s| {
            let items = s.spawn(|| self.get::<Vec<T>>(path, &[]));
            let tags = s.spawn(|| self.get::<Vec<Tag>>("/api/v3/tag", &[]));
            let profiles =
                s.spawn(|| self.get::<Vec<QualityProfile>>("/api/v3/qualityprofile", &[]));
            let busy = busy();
            let items = items.join().expect("fetch thread panicked")?;
            let tags = tags.join().expect("fetch thread panicked")?;
            let profiles = profiles.join().expect("fetch thread panicked")?;
            Ok((
                items,
                Lookups {
                    tags: tags.into_iter().map(|t| (t.id, t.label)).collect(),
                    profiles: profiles.into_iter().map(|p| (p.id, p.name)).collect(),
                    busy: busy?,
                },
            ))
        })
    }

    /// The items the queue currently has an active download, import, or move in
    /// progress for, by the ID `id` picks out of each record.
    fn busy_ids(
        &self,
        unknown_param: &str,
        id: fn(&QueueRecord) -> i64,
    ) -> anyhow::Result<HashSet<i64>> {
        let queue: QueuePage = self.get(
            "/api/v3/queue",
            &[("pageSize", "1000"), (unknown_param, "true")],
        )?;
        Ok(queue.records.iter().map(id).filter(|&id| id != 0).collect())
    }

    /// Every ID in the app's wanted/cutoff list, by the ID `id` picks out of
    /// each record. Restricted to monitored items since that's the only case the
    /// app actually searches. Paginates through the whole result set: a large
    /// library after a profile change can plausibly have more than fit on one
    /// page.
    fn cutoff_unmet_ids(&self, id: fn(&WantedRecord) -> i64) -> anyhow::Result<HashSet<i64>> {
        let mut unmet = HashSet::new();
        let mut fetched = 0;
        for page in 1.. {
            let got: WantedPage = self.get(
                "/api/v3/wanted/cutoff",
                &[
                    ("page", &page.to_string()),
                    ("pageSize", "250"),
                    ("monitored", "true"),
                ],
            )?;
            unmet.extend(got.records.iter().map(id).filter(|&id| id != 0));
            fetched += got.records.len() as i64;
            if got.records.is_empty() || fetched >= got.total_records {
                break;
            }
        }
        Ok(unmet)
    }

    /// How many move-type commands the app is currently executing or has queued.
    /// Bulk root-folder relocations (movie/editor, series/editor with moveFiles)
    /// run as commands in this queue - NOT as records in /api/v3/queue, which
    /// only tracks downloads/imports - so this, not the download queue, is the
    /// only place an in-flight move is visible from outside. Critically, these
    /// commands keep running inside Radarr/Sonarr even if the process that
    /// requested them (Coldarr) has since crashed or restarted, so callers use
    /// this to detect "a previous run's moves are still physically copying"
    /// before trusting disk numbers or starting new moves. Matched by name
    /// substring rather than an exact allow-list so renamed/added move-type
    /// commands in future Radarr/Sonarr versions fail toward caution (a false
    /// positive merely delays an apply; a false negative overlaps writes).
    fn active_move_commands(&self) -> anyhow::Result<usize> {
        let commands: Vec<Command> = self.get(&format!("{}/command", self.api), &[])?;
        Ok(commands
            .iter()
            .filter(|c| matches!(c.status.as_str(), "queued" | "started"))
            .filter(|c| c.name.to_lowercase().contains("move"))
            .count())
    }

    /// Starts a rescan of one item and blocks until it reaches a terminal state,
    /// so callers see its effect (an updated database record) rather than racing
    /// a still-running background job. `id_field` names the item's ID among the
    /// command's arguments, which varies per command.
    fn run_command(&self, name: &str, id_field: &str, id: i64) -> anyhow::Result<()> {
        let mut command: Command = self.post(
            &format!("{}/command", self.api),
            &json!({"name": name, id_field: id}),
        )?;
        let id = command.id;
        let deadline = Instant::now() + self.command_timeout;
        loop {
            command = self.get(&format!("{}/command/{id}", self.api), &[])?;
            let status = &command.status;
            match status.as_str() {
                "completed" => return Ok(()),
                "failed" | "aborted" | "cancelled" | "orphaned" => {
                    bail!("command {id} ended with status {status:?}")
                }
                _ => {}
            }
            if Instant::now() > deadline {
                bail!(
                    "command {id} did not finish within {}m (last status {status:?})",
                    self.command_timeout.as_secs() / 60,
                );
            }
            std::thread::sleep(self.poll_interval);
        }
    }
}

/// `None` for an item the app no longer knows about - deleted or replaced since
/// Coldarr moved it - which is not an error.
fn found<T>(result: anyhow::Result<T>) -> anyhow::Result<Option<T>> {
    match result {
        Ok(item) => Ok(Some(item)),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;
