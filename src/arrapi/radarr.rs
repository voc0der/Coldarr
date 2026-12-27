use std::collections::{HashMap, HashSet};

use serde_json::json;

use super::{Client, ItemSize, LinkTarget, found};
use crate::json::api_structs;
use crate::model::{ArrApp, MediaItem, MediaType};
use crate::time::Time;

#[derive(Debug)]
pub struct RadarrClient {
    pub(super) c: Client,
}

api_structs! { "camelCase";
    struct Movie {
        id: i64,
        title: String,
        title_slug: String,
        path: String,
        root_folder_path: String,
        quality_profile_id: i64,
        monitored: bool,
        has_file: bool,
        added: Time,
        tags: Vec<i64>,
        size_on_disk: i64,
        /// "tba", "announced", "inCinemas", or "released" - anything short of
        /// "released" means no home-viewing file is expected yet.
        status: String,
    }
}

/// Whether a movie status means "not yet released for home viewing" - an
/// allow-list rather than checking for "released", so an unrecognized/future
/// status fails safe (not treated as upcoming) instead of accidentally locking a
/// movie onto hot storage forever.
fn upcoming(status: &str) -> bool {
    matches!(status, "tba" | "announced" | "inCinemas")
}

impl RadarrClient {
    pub fn new(base_url: &str, api_key: &str) -> RadarrClient {
        RadarrClient {
            c: Client::new(base_url, api_key),
        }
    }

    /// Confirms the connection works and returns Radarr's reported version.
    pub fn ping(&self) -> anyhow::Result<String> {
        self.c.ping()
    }

    /// Every movie Radarr knows about, with tag labels resolved and active-queue
    /// state filled in. `quality_cutoff_not_met` is deliberately not set here -
    /// it comes from the quality-cutoff cache instead, since Radarr's
    /// /wanted/cutoff (see [`Self::cutoff_unmet_movie_ids`]) is too slow on real
    /// libraries to fetch live on every page view; the engine fills it in from
    /// the cache after calling this.
    pub fn fetch_movies(&self) -> anyhow::Result<Vec<MediaItem>> {
        let (movies, lookups) = self
            .c
            .fetch_items::<Movie>("/api/v3/movie", || self.busy_movie_ids())?;
        Ok(movies
            .into_iter()
            .map(|m| MediaItem {
                arr_app: ArrApp::Radarr,
                id: m.id,
                media_type: MediaType::Movie,
                title: m.title,
                title_slug: m.title_slug,
                path: m.path,
                root_folder_path: m.root_folder_path,
                size_bytes: m.size_on_disk,
                added: m.added,
                tags: lookups.tag_labels(&m.tags),
                quality_profile_name: lookups.profile(m.quality_profile_id),
                monitored: m.monitored,
                has_file: m.has_file,
                upcoming: upcoming(&m.status),
                in_active_queue: lookups.busy.contains(&m.id),
                ..MediaItem::default()
            })
            .collect())
    }

    /// Every movie's title slug and current folder keyed by Radarr's internal
    /// ID - used by the History page (which only records the ID and the tier roots
    /// a move went between) to build deep links into Radarr and Jellyfin without
    /// paying for `fetch_movies`' extra round trips, which a link has no use for.
    pub fn link_targets(&self) -> anyhow::Result<HashMap<i64, LinkTarget>> {
        let movies: Vec<Movie> = self.c.get("/api/v3/movie", &[])?;
        Ok(movies
            .into_iter()
            .map(|m| {
                let target = LinkTarget {
                    title_slug: m.title_slug,
                    path: m.path,
                };
                (m.id, target)
            })
            .collect())
    }

    /// The size and current folder Radarr reports for a movie - used to verify a
    /// past move actually landed intact rather than being interrupted partway
    /// (e.g. by a crash). `None` if Radarr no longer knows about this movie.
    pub fn movie_size(&self, id: i64) -> anyhow::Result<Option<ItemSize>> {
        let movie = found(self.c.get::<Movie>(&format!("/api/v3/movie/{id}"), &[]))?;
        Ok(movie.map(|m| ItemSize {
            size_bytes: m.size_on_disk,
            path: m.path,
        }))
    }

    /// Asks Radarr to rescan a movie's folder on disk, refreshing its cached
    /// file/size info from the real filesystem, and blocks until the rescan
    /// finishes - used before a "complete" size verification so Radarr's own view
    /// is current before Coldarr also independently checks the folder itself.
    pub fn rescan_movie(&self, id: i64) -> anyhow::Result<()> {
        self.c.run_command("RescanMovie", "movieId", id)
    }

    /// The movies Radarr currently has an active download, import, or move in
    /// progress for, which protects them from being planned for a move.
    pub fn busy_movie_ids(&self) -> anyhow::Result<HashSet<i64>> {
        self.c.busy_ids("includeUnknownMovieItems", |r| r.movie_id)
    }

    /// The movies whose current file doesn't meet its quality profile's upgrade
    /// cutoff - Radarr will keep searching for a better release for these, so the
    /// file (and folder size) isn't settled yet.
    pub fn cutoff_unmet_movie_ids(&self) -> anyhow::Result<HashSet<i64>> {
        self.c.cutoff_unmet_ids(|r| r.id)
    }

    /// How many move-type commands Radarr currently has queued or running - the
    /// only reliable signal that a previously-requested relocation is still
    /// physically copying, independent of which process asked for it.
    pub fn active_move_commands(&self) -> anyhow::Result<usize> {
        self.c.active_move_commands()
    }

    /// Asks Radarr to relocate the given movies to `root_folder_path`, moving
    /// files on disk and keeping Radarr's database in sync. Radarr keeps each
    /// movie's existing folder name, so this maps a set of movies from one tier's
    /// root folder onto another's.
    pub fn move_movies(&self, ids: &[i64], root_folder_path: &str) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.c.put(
            "/api/v3/movie/editor",
            &json!({"movieIds": ids, "rootFolderPath": root_folder_path, "moveFiles": true}),
        )
    }
}
