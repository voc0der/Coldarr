//! Re-points Jellyfin at media Coldarr has moved between tiers, keeping each
//! item's artwork and date added (see [`Client::report_moved`],
//! [`Client::snapshot_added_dates`] and [`Client::resolve_and_refresh`]), reads
//! Favorite status (matched back to Radarr/Sonarr items by path) so favorited
//! items are kept on hot storage, and confirms connectivity. Jellyfin is a
//! consumer of the library, never the mover.

mod moved;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;

use crate::http::{self, Params};
use crate::json::{api_structs, decode};
use crate::time::Time;
use crate::{logf, parallel, paths};
pub use moved::{AddedDates, MovedItem};

pub struct Client {
    base_url: String,
    api_key: String,
    http: http::Client,

    /// How long [`Client::resolve_and_refresh`] waits before its second look at
    /// the library. Jellyfin debounces filesystem-change reports before acting on
    /// them, so the new item is never visible immediately after the move lands.
    /// Subsequent waits back off from here.
    pub resolve_poll_interval: Duration,
    /// How long it keeps looking for a moved item at its new path.
    pub resolve_timeout: Duration,
}

pub const DEFAULT_RESOLVE_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Budgets for Jellyfin actually doing the work a reported path asks for, which
/// is far more than the report costs. Jellyfin sits on a filesystem-change report
/// for LibraryMonitorDelay (60s out of the box) before touching it, and a path it
/// has never seen before then resolves up to its containing library root and
/// re-validates that root - minutes on a large library, serialized against every
/// other root in the same batch.
///
/// Items reported as they landed (see [`Client::report_moved`]) have usually been
/// indexed long before this matters; the budget exists for the tail of a run,
/// where the last item lands with no head start at all.
pub const DEFAULT_RESOLVE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The stable key published by the Restore User Data After Move plugin.
/// Jellyfin's task ID is a separate runtime value, so callers must resolve this
/// key before each launch rather than guessing an endpoint ID.
pub const USER_DATA_RESTORE_TASK_KEY: &str = "UserDataRestore";

/// Jellyfin answered 404: the item ID no longer exists. Jellyfin derives an
/// item's ID by hashing its path, so an ID captured before a move is guaranteed
/// dead after it; callers treat this as "re-resolve by the new path", never as a
/// hard failure.
#[derive(Debug)]
pub struct ItemNotFound;

impl fmt::Display for ItemNotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("jellyfin: item not found")
    }
}

impl std::error::Error for ItemNotFound {}

api_structs! { "PascalCase";
    struct ScheduledTask {
        id: String,
        key: String,
        state: String,
    }

    struct SystemInfo {
        id: String,
        version: String,
        server_name: String,
    }

    struct UserPolicy {
        is_administrator: bool,
    }

    struct User {
        id: String,
        policy: UserPolicy,
    }

    struct Item {
        id: String,
        path: String,
        /// "Movie" or "Series" for library items, since those are the only kinds
        /// requested. Needed because the two report `path` differently (see
        /// [`Item::folder`]).
        #[serde(rename = "Type")]
        kind: String,
        /// The item's date added, the one Recently Added sorts on. Zero unless
        /// the request asked for the field.
        date_created: Date,
    }

    struct Items {
        items: Vec<Item>,
    }
}

impl Item {
    /// The folder Radarr/Sonarr would know this item by. Jellyfin reports the
    /// path differently per item kind: a Series' path is already its containing
    /// folder (a series has no single file), but a Movie's is the video file
    /// itself, one level inside the folder Radarr manages - matching on it
    /// directly against Radarr's (folder) path never succeeds, silently breaking
    /// favorite protection and Jellyfin deep links for every movie.
    fn folder(&self) -> String {
        if self.kind == "Movie" {
            return paths::dir(&self.path);
        }
        paths::clean(&self.path)
    }
}

/// An item, and a user it was listed for. Reading one item, or the episodes under
/// a series, has to be done as a user who can see it.
#[derive(Clone, Debug)]
struct Listed {
    item: Item,
    user_id: String,
}

/// A date as Jellyfin writes it into JSON. Jellyfin stores UTC, but a value read
/// back from its database can carry no DateTimeKind, and then goes out with no
/// zone designator at all - so a bare timestamp is read as UTC rather than
/// rejected.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Date(Time);

impl<'de> Deserialize<'de> for Date {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        if raw.is_empty() {
            return Ok(Date::default());
        }
        Time::parse(&raw)
            .or_else(|_| Time::parse_bare_utc(&raw))
            .map(Date)
            .map_err(|_| {
                serde::de::Error::custom(format!(
                    "decoding Jellyfin date {raw:?}: not an ISO 8601 timestamp"
                ))
            })
    }
}

impl Client {
    pub fn new(base_url: &str, api_key: &str) -> Client {
        Client {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            http: http::Client::new(Duration::from_secs(30)),
            resolve_poll_interval: DEFAULT_RESOLVE_POLL_INTERVAL,
            resolve_timeout: DEFAULT_RESOLVE_TIMEOUT,
        }
    }

    fn url(&self, path: &str, query: &Params<'_>) -> String {
        // The operator chooses Jellyfin's address in connection settings, and
        // reaching arbitrary LAN services is intentional.
        if query.is_empty() {
            return format!("{}{path}", self.base_url);
        }
        format!("{}{path}?{}", self.base_url, http::encode(query))
    }

    /// Jellyfin's authorization header. The MediaBrowser scheme is the only
    /// credential sent, and the only one accepted across both the 10.x line and
    /// 12.0, which defaults legacy authorization off. Only the token authorizes;
    /// the rest is metadata, but it's what Jellyfin writes to its logs and shows
    /// under Dashboard -> Devices, so an anonymous entry there is worth avoiding
    /// when something needs tracing back to Coldarr.
    fn authorization(&self) -> String {
        format!(
            "MediaBrowser Client=\"Coldarr\", Device=\"Coldarr\", DeviceId=\"coldarr\", \
             Version=\"{}\", Token={:?}",
            env!("COLDARR_VERSION"),
            self.api_key
        )
    }

    fn get<T: DeserializeOwned + Default>(
        &self,
        path: &str,
        query: &Params<'_>,
    ) -> anyhow::Result<T> {
        let response = self
            .http
            .get(
                &self.url(path, query),
                &[("Authorization", &self.authorization())],
            )
            .with_context(|| format!("GET {path}"))?;
        if !response.ok() {
            bail!("GET {path}: unexpected status {}", response.status);
        }
        decode(&response.body).with_context(|| format!("GET {path}: decoding response"))
    }

    /// Issues a POST, logging the request and its outcome - endpoint, query
    /// params, status, and any response body. A post-move refresh that silently
    /// targets the wrong item (or no item) is otherwise invisible: Jellyfin
    /// answers 204 for a refresh it will do nothing with, so the status code
    /// alone proves nothing. These endpoints answer with no content on success,
    /// so the body is only ever worth seeing when something went wrong; it's
    /// logged rather than returned.
    fn post<T: Serialize>(
        &self,
        path: &str,
        query: &Params<'_>,
        body: Option<&T>,
    ) -> anyhow::Result<()> {
        let body = body.map(serde_json::to_vec).transpose()?;
        let authorization = self.authorization();
        let mut headers = vec![("Authorization", authorization.as_str())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }

        let sent = self.http.send(
            "POST",
            &self.url(path, query),
            &headers,
            Some(body.as_deref().unwrap_or(b"")),
        );
        let query = http::encode(query);
        let response = match sent {
            Ok(response) => response,
            Err(e) => {
                logf!("jellyfin: POST {path}?{query} failed: {e}");
                return Err(anyhow!(e).context(format!("POST {path}")));
            }
        };
        let status = response.status;
        logf!(
            "jellyfin: POST {path}?{query} -> {status} {}",
            response.text().trim()
        );

        if status == 404 {
            return Err(anyhow!(ItemNotFound).context(format!("POST {path}")));
        }
        if !response.ok() {
            bail!("POST {path}: unexpected status {status}");
        }
        Ok(())
    }

    fn command(&self, path: &str, query: &Params<'_>) -> anyhow::Result<()> {
        self.post(path, query, None::<&()>)
    }

    /// Starts one Jellyfin scheduled task by its stable key. Jellyfin's start
    /// endpoint accepts the task's runtime ID, while plugin code exposes a stable
    /// key, so this first resolves key -> ID from /ScheduledTasks and then issues
    /// exactly one start request. An already-running task needs no second start
    /// and is treated as success.
    pub fn start_scheduled_task(&self, key: &str) -> anyhow::Result<()> {
        if key.trim().is_empty() {
            bail!("scheduled task key is required");
        }
        let tasks: Vec<ScheduledTask> = self
            .get("/ScheduledTasks", &[])
            .context("listing scheduled tasks")?;
        let Some(task) = tasks.iter().find(|t| t.key.eq_ignore_ascii_case(key)) else {
            bail!("scheduled task {key:?} not found (required plugin is not installed or loaded)");
        };
        if task.id.is_empty() {
            bail!("scheduled task {key:?} has no runtime ID");
        }
        if task.state.eq_ignore_ascii_case("Running") {
            return Ok(());
        }
        let id = http::escape_segment(&task.id);
        self.command(&format!("/ScheduledTasks/Running/{id}"), &[])
    }

    /// Re-fetches metadata and images for a single item - the API equivalent of
    /// the web UI's "Refresh metadata" with "Replace existing images" ticked, the
    /// only combination that fixes artwork after a move. Fails with
    /// [`ItemNotFound`] if Jellyfin no longer knows the ID.
    ///
    /// Replacing is what matters, not merely refreshing. A library scan (POST
    /// /Library/Refresh) runs in Jellyfin's "Default" mode with replaceAllImages
    /// false, which only fills in images it considers *missing*; it can never
    /// displace an image record that already exists but points into the tier the
    /// item just left. FullRefresh + replace discards the stale record and
    /// re-fetches. Both modes are always sent: Jellyfin defaults them to "None",
    /// making a bare refresh a no-op that still answers 204.
    ///
    /// Trickplay stays off: it re-transcodes the video to rebuild scrubbing
    /// thumbnails, which is far more expensive than a metadata fetch and unrelated
    /// to the missing-poster problem.
    pub fn refresh_item(&self, item_id: &str) -> anyhow::Result<()> {
        if item_id.is_empty() {
            bail!("refreshing item: empty item ID");
        }
        self.command(
            &format!("/Items/{}/Refresh", http::escape_segment(item_id)),
            &[
                ("metadataRefreshMode", "FullRefresh"),
                ("imageRefreshMode", "FullRefresh"),
                ("replaceAllMetadata", "true"),
                ("replaceAllImages", "true"),
                ("regenerateTrickplay", "false"),
            ],
        )
    }

    /// Triggers a full library scan. This is the fallback for when an item can't
    /// be resolved by path, not the primary notification: the scan walks every
    /// library root and runs in Jellyfin's "Default" refresh mode, so it cannot
    /// replace stale artwork (see [`Self::refresh_item`]), and the 204 it returns
    /// means only "a scan started".
    pub fn refresh_library(&self) -> anyhow::Result<()> {
        self.command("/Library/Refresh", &[])
    }

    /// Tells Jellyfin that specific paths changed on disk, so it rescans just
    /// those folders instead of the whole library.
    ///
    /// Jellyfin's handler for this endpoint uses every entry's path and ignores
    /// the update type entirely - the schema documents "Created, Modified,
    /// Deleted", but no server code reads the field. It is populated for
    /// correctness against the schema, not because it changes behaviour. Empty
    /// paths are left out: the handler throws on one and rejects the whole batch.
    fn report_media_updated<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
        update_type: &str,
    ) -> anyhow::Result<()> {
        let updates: Vec<_> = paths
            .into_iter()
            .filter(|path| !path.is_empty())
            .map(|path| json!({"Path": path, "UpdateType": update_type}))
            .collect();
        if updates.is_empty() {
            return Ok(());
        }
        self.post(
            "/Library/Media/Updated",
            &[],
            Some(&json!({"Updates": updates})),
        )
    }

    fn system_info(&self) -> anyhow::Result<SystemInfo> {
        self.get("/System/Info", &[])
    }

    /// Confirms the connection works and returns Jellyfin's reported version and
    /// server name.
    pub fn ping(&self) -> anyhow::Result<(String, String)> {
        let info = self.system_info()?;
        Ok((info.version, info.server_name))
    }

    /// This Jellyfin server's own ID, needed for the "serverId" query parameter
    /// on a web UI deep link.
    pub fn server_id(&self) -> anyhow::Result<String> {
        Ok(self.system_info()?.id)
    }

    /// Fans out "/Users/{id}/Items" with the given query across every Jellyfin
    /// user and returns the union of items seen by any of them, deduplicated by
    /// ID - a library-restricted user might not see every item, so this counts
    /// anything visible to at least one household member. Per-user lookups are
    /// independent, so they run concurrently rather than adding one round trip of
    /// network latency per user to every plan/dashboard page load.
    ///
    /// Administrators come first, so whenever one can see an item, later per-user
    /// reads of it run as that administrator - the account least likely to have
    /// episodes hidden from it by parental controls.
    fn per_user_items(&self, query: &Params<'_>) -> anyhow::Result<Vec<Listed>> {
        let mut users: Vec<User> = self.get("/Users", &[]).context("listing users")?;
        users.sort_by_key(|user| !user.policy.is_administrator);

        let per_user: Vec<anyhow::Result<Items>> = parallel::map(&users, users.len(), |user| {
            self.get(&format!("/Users/{}/Items", user.id), query)
                .with_context(|| format!("listing items for user {}", user.id))
        });

        let mut seen = HashSet::new();
        let mut listed = Vec::new();
        for (user, items) in users.iter().zip(per_user) {
            for item in items?.items {
                if !item.id.is_empty() && seen.insert(item.id.clone()) {
                    listed.push(Listed {
                        item,
                        user_id: user.id.clone(),
                    });
                }
            }
        }
        Ok(listed)
    }

    /// The folder path (see [`Item::folder`]) of every movie and series marked as
    /// a Favorite by any Jellyfin user, for matching back to Radarr/Sonarr items
    /// by path. Favorite status is per-user in Jellyfin's API (there's no
    /// library-wide "is this a favorite" flag), so this enumerates every user and
    /// unions their favorites - if anyone in the household favorited it, Coldarr
    /// keeps it on hot storage.
    pub fn favorite_paths(&self) -> anyhow::Result<HashSet<String>> {
        let items = self.per_user_items(&[
            ("Recursive", "true"),
            ("Filters", "IsFavorite"),
            ("IncludeItemTypes", "Movie,Series"),
            ("Fields", "Path"),
        ])?;
        Ok(items
            .iter()
            .filter(|listed| !listed.item.path.is_empty())
            .map(|listed| listed.item.folder())
            .collect())
    }

    /// Every movie/series Jellyfin knows about, keyed by folder path (see
    /// [`Item::folder`]), mapped to Jellyfin's own internal item ID - used to
    /// build a deep link from a Radarr/Sonarr item into its Jellyfin entry, when
    /// the two can be matched by path.
    pub fn library_item_ids(&self) -> anyhow::Result<HashMap<String, String>> {
        let by_folder = self.items_by_folder("Path")?;
        Ok(by_folder
            .into_iter()
            .map(|(folder, listed)| (folder, listed.item.id))
            .collect())
    }

    /// Every movie/series Jellyfin knows about, keyed by folder path, carrying the
    /// given comma-separated fields.
    fn items_by_folder(&self, fields: &str) -> anyhow::Result<HashMap<String, Listed>> {
        let items = self.per_user_items(&[
            ("Recursive", "true"),
            ("IncludeItemTypes", "Movie,Series"),
            ("Fields", fields),
        ])?;
        Ok(items
            .into_iter()
            .filter(|listed| !listed.item.path.is_empty())
            .map(|listed| (listed.item.folder(), listed))
            .collect())
    }
}

#[cfg(test)]
mod tests;
