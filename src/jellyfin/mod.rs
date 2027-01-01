//! Re-points Jellyfin at media Coldarr has moved between tiers, keeping each
//! item's artwork (see [`MediaLibrary::report_moved`] and
//! [`MediaLibrary::resolve_and_refresh`]), reads Favorite status (matched back to
//! Radarr/Sonarr items by path) so favorited items are kept on hot storage, and
//! confirms connectivity. Jellyfin is a consumer of the library, never the mover.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::config::MediaServer;
use crate::http::{self, Params};
use crate::json::{api_structs, decode};
use crate::medialibrary::{MediaLibrary, MovedItem, Patience, wait_for_moved};
use crate::{errors, logf, parallel, paths};

/// The server's name, as messages spell it.
pub const NAME: &str = "Jellyfin";

pub struct Client {
    base_url: String,
    api_key: String,
    http: http::Client,
    pub patience: Patience,
}

/// How long to wait for a moved item to be listed at its new path. Jellyfin debounces
/// filesystem-change reports before acting on them, so the new item is never visible
/// immediately after the move lands.
///
/// The timeout budgets for Jellyfin actually doing the work a reported path asks for, which
/// is far more than the report costs. Jellyfin sits on a filesystem-change report
/// for LibraryMonitorDelay (60s out of the box) before touching it, and a path it
/// has never seen before then resolves up to its containing library root and
/// re-validates that root - minutes on a large library, serialized against every
/// other root in the same batch.
///
/// Items reported as they landed (see [`MediaLibrary::report_moved`]) have usually been
/// indexed long before this matters; the budget exists for the tail of a run,
/// where the last item lands with no head start at all.
const PATIENCE: Patience = Patience {
    interval: Duration::from_secs(10),
    timeout: Duration::from_secs(15 * 60),
};

/// The stable key published by the Restore User Data After Move plugin.
/// Jellyfin's task ID is a separate runtime value, so callers must resolve this
/// key before each launch rather than guessing an endpoint ID.
const USER_DATA_RESTORE_TASK_KEY: &str = "UserDataRestore";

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
    }

    struct User {
        id: String,
    }

    struct Item {
        id: String,
        path: String,
        /// "Movie" or "Series" for library items, since those are the only kinds
        /// requested. Needed because the two report `path` differently (see
        /// [`Item::folder`]).
        #[serde(rename = "Type")]
        kind: String,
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

impl Client {
    pub fn new(base_url: &str, api_key: &str) -> Client {
        Client {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            http: http::Client::new(Duration::from_secs(30)),
            patience: PATIENCE,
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
    fn start_scheduled_task(&self, key: &str) -> anyhow::Result<()> {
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
    fn refresh_item(&self, item_id: &str) -> anyhow::Result<()> {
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

    /// Fans out "/Users/{id}/Items" with the given query across every Jellyfin
    /// user and returns the union of items seen by any of them, deduplicated by
    /// ID - a library-restricted user might not see every item, so this counts
    /// anything visible to at least one household member. Per-user lookups are
    /// independent, so they run concurrently rather than adding one round trip of
    /// network latency per user to every plan/dashboard page load.
    fn per_user_items(&self, query: &Params<'_>) -> anyhow::Result<Vec<Item>> {
        let users: Vec<User> = self.get("/Users", &[]).context("listing users")?;

        let per_user: Vec<anyhow::Result<Items>> = parallel::map(&users, users.len(), |user| {
            self.get(&format!("/Users/{}/Items", user.id), query)
                .with_context(|| format!("listing items for user {}", user.id))
        });

        let mut seen = HashSet::new();
        let mut listed = Vec::new();
        for items in per_user {
            for item in items?.items {
                if !item.id.is_empty() && seen.insert(item.id.clone()) {
                    listed.push(item);
                }
            }
        }
        Ok(listed)
    }
}

impl MediaLibrary for Client {
    fn server(&self) -> MediaServer {
        MediaServer::Jellyfin
    }

    fn version(&self) -> anyhow::Result<String> {
        Ok(self.system_info()?.version)
    }

    /// This Jellyfin server's own ID, needed for the "serverId" query parameter
    /// on a web UI deep link.
    fn server_id(&self) -> anyhow::Result<String> {
        Ok(self.system_info()?.id)
    }

    /// The folder path (see [`Item::folder`]) of every movie and series marked as
    /// a Favorite by any Jellyfin user, for matching back to Radarr/Sonarr items
    /// by path. Favorite status is per-user in Jellyfin's API (there's no
    /// library-wide "is this a favorite" flag), so this enumerates every user and
    /// unions their favorites - if anyone in the household favorited it, Coldarr
    /// keeps it on hot storage.
    fn favorite_paths(&self) -> anyhow::Result<HashSet<String>> {
        let items = self.per_user_items(&[
            ("Recursive", "true"),
            ("Filters", "IsFavorite"),
            ("IncludeItemTypes", "Movie,Series"),
            ("Fields", "Path"),
        ])?;
        Ok(items
            .iter()
            .filter(|item| !item.path.is_empty())
            .map(Item::folder)
            .collect())
    }

    /// Every movie/series Jellyfin knows about, keyed by folder path (see
    /// [`Item::folder`]), mapped to Jellyfin's own internal item ID - used to
    /// build a deep link from a Radarr/Sonarr item into its Jellyfin entry, when
    /// the two can be matched by path, and to find a moved item at its new path.
    fn library_item_ids(&self) -> anyhow::Result<HashMap<String, String>> {
        let items = self.per_user_items(&[
            ("Recursive", "true"),
            ("IncludeItemTypes", "Movie,Series"),
            ("Fields", "Path"),
        ])?;
        Ok(items
            .into_iter()
            .filter(|item| !item.path.is_empty())
            .map(|item| (item.folder(), item.id))
            .collect())
    }

    /// Tells Jellyfin which folders items have just vacated and occupied, so it
    /// rescans those rather than walking every library root.
    ///
    /// This is deliberately callable on its own, one item at a time, and that is
    /// how a mid-run caller should use it. Jellyfin does not act on a report when
    /// it arrives: it debounces for LibraryMonitorDelay (60s by default) and only
    /// then validates the affected folder, which for a path it has never seen
    /// before means resolving up to the containing library root and re-validating
    /// the whole root. Reporting each item the moment it lands puts that work in
    /// parallel with the rest of the run - moves take minutes to hours - instead of
    /// starting it cold after the last move finishes and then waiting on it. See
    /// [`Self::resolve_and_refresh`] for the other half.
    ///
    /// Reporting the same path twice is not free. Jellyfin folds a new report into
    /// the pending refresher already covering that path and restarts its timer, so
    /// a redundant second report pushes the rescan back by another
    /// LibraryMonitorDelay - delaying the very work the first report asked for.
    /// Callers that reported an item during the run must not report it again.
    ///
    /// Errors are worth returning rather than swallowing: `resolve_and_refresh` is
    /// what ultimately establishes the item exists, so a failed report is not
    /// fatal, but it does mean this item got no head start and the caller may want
    /// to retry it later.
    fn report_moved(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        let landed: Vec<_> = items.iter().filter(|i| !i.new_path.is_empty()).collect();
        for item in &landed {
            logf!(
                "jellyfin: reporting move {} -> {}",
                item.old_path,
                item.new_path
            );
        }
        let mut failures = Vec::new();
        for (paths, update_type, what) in [
            (
                landed
                    .iter()
                    .map(|i| i.old_path.as_str())
                    .collect::<Vec<_>>(),
                "Deleted",
                "vacated",
            ),
            (
                landed.iter().map(|i| i.new_path.as_str()).collect(),
                "Created",
                "new",
            ),
        ] {
            if let Err(e) = self.report_media_updated(paths, update_type) {
                failures.push(e.context(format!("reporting {what} paths")));
            }
        }
        errors::join(failures)
    }

    /// Waits for each moved item to reappear at its new path and then refreshes
    /// it, which is the reason a moved item keeps its artwork. It does not report
    /// any paths itself - see [`Self::report_moved`], which the caller is expected
    /// to have already done, ideally per item as each move landed.
    ///
    /// Re-resolving is not optional, and cannot be collapsed into a library scan.
    /// Jellyfin hashes an item's path into its ID, so the move necessarily produced
    /// a *different* item; any ID held from before the move now refers to something
    /// that no longer exists. And only a replacing refresh displaces artwork
    /// records still pointing at the old tier (see [`Self::refresh_item`]), which
    /// needs that new ID.
    ///
    /// Fails naming every item it could not refresh, so the caller can fall back to
    /// a whole-library scan. Items that did get refreshed stay refreshed - a
    /// partial failure is never rolled back.
    fn resolve_and_refresh(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        let refresh = |_: &MovedItem, id: &str| match self.refresh_item(id) {
            Ok(()) => Ok(true),
            // Resolved and then vanished: the listing was stale. Leave it for the next
            // round.
            Err(e) if e.is::<ItemNotFound>() => Ok(false),
            Err(e) => Err(e),
        };
        wait_for_moved(self, self.patience, items, refresh, |_| ())
    }

    /// Triggers a full library scan. This is the fallback for when an item can't
    /// be resolved by path, not the primary notification: the scan walks every
    /// library root and runs in Jellyfin's "Default" refresh mode, so it cannot
    /// replace stale artwork (see [`Self::refresh_item`]), and the 204 it returns
    /// means only "a scan started".
    fn refresh_library(&self) -> anyhow::Result<()> {
        self.command("/Library/Refresh", &[])
    }

    /// Started through the Restore User Data After Move plugin, which has to be installed.
    fn restore_user_data(&self) -> anyhow::Result<()> {
        self.start_scheduled_task(USER_DATA_RESTORE_TASK_KEY)
    }
}

#[cfg(test)]
mod tests;
