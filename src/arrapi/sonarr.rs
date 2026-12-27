use std::collections::{HashMap, HashSet};

use serde_json::json;

use super::{Client, ItemSize, LinkTarget, found};
use crate::json::api_structs;
use crate::model::{ArrApp, MediaItem, MediaType};
use crate::time::Time;

#[derive(Debug)]
pub struct SonarrClient {
    pub(super) c: Client,
}

api_structs! { "camelCase";
    struct Statistics {
        size_on_disk: i64,
        episode_file_count: i64,
    }

    struct Series {
        id: i64,
        title: String,
        title_slug: String,
        path: String,
        root_folder_path: String,
        quality_profile_id: i64,
        monitored: bool,
        added: Time,
        tags: Vec<i64>,
        status: String,
        ended: bool,
        previous_airing: Option<Time>,
        statistics: Statistics,
    }
}

impl SonarrClient {
    pub fn new(base_url: &str, api_key: &str) -> SonarrClient {
        SonarrClient {
            c: Client::new(base_url, api_key),
        }
    }

    /// Confirms the connection works and returns Sonarr's reported version.
    pub fn ping(&self) -> anyhow::Result<String> {
        self.c.ping()
    }

    /// Every series Sonarr knows about, with tag labels resolved and
    /// active-queue state filled in. As with Radarr's movies,
    /// `quality_cutoff_not_met` comes from the quality-cutoff cache instead.
    pub fn fetch_series(&self) -> anyhow::Result<Vec<MediaItem>> {
        let (series, lookups) = self
            .c
            .fetch_items::<Series>("/api/v3/series", || self.busy_series_ids())?;
        Ok(series
            .into_iter()
            .map(|s| MediaItem {
                arr_app: ArrApp::Sonarr,
                id: s.id,
                media_type: MediaType::Tv,
                title: s.title,
                title_slug: s.title_slug,
                path: s.path,
                root_folder_path: s.root_folder_path,
                size_bytes: s.statistics.size_on_disk,
                added: s.added,
                tags: lookups.tag_labels(&s.tags),
                quality_profile_name: lookups.profile(s.quality_profile_id),
                monitored: s.monitored,
                has_file: s.statistics.episode_file_count > 0,
                ended: s.ended || s.status == "ended",
                upcoming: s.status == "upcoming",
                last_aired: s.previous_airing,
                in_active_queue: lookups.busy.contains(&s.id),
                ..MediaItem::default()
            })
            .collect())
    }

    /// Every series' title slug and current folder keyed by Sonarr's internal ID
    /// - see `RadarrClient::link_targets`.
    pub fn link_targets(&self) -> anyhow::Result<HashMap<i64, LinkTarget>> {
        let series: Vec<Series> = self.c.get("/api/v3/series", &[])?;
        Ok(series
            .into_iter()
            .map(|s| {
                let target = LinkTarget {
                    title_slug: s.title_slug,
                    path: s.path,
                };
                (s.id, target)
            })
            .collect())
    }

    /// The size and current folder Sonarr reports for a series - see
    /// `RadarrClient::movie_size`.
    pub fn series_size(&self, id: i64) -> anyhow::Result<Option<ItemSize>> {
        let series = found(self.c.get::<Series>(&format!("/api/v3/series/{id}"), &[]))?;
        Ok(series.map(|s| ItemSize {
            size_bytes: s.statistics.size_on_disk,
            path: s.path,
        }))
    }

    /// Asks Sonarr to rescan a series' folder on disk, and blocks until the
    /// rescan finishes - see `RadarrClient::rescan_movie`.
    pub fn rescan_series(&self, id: i64) -> anyhow::Result<()> {
        self.c.run_command("RescanSeries", "seriesId", id)
    }

    /// The series Sonarr currently has an active download, import, or move in
    /// progress for.
    pub fn busy_series_ids(&self) -> anyhow::Result<HashSet<i64>> {
        self.c
            .busy_ids("includeUnknownSeriesItems", |r| r.series_id)
    }

    /// The series with at least one episode file that doesn't meet its quality
    /// profile's upgrade cutoff - Sonarr will keep searching for a better release
    /// for those episodes, so the series' folder (and size) isn't settled yet.
    pub fn cutoff_unmet_series_ids(&self) -> anyhow::Result<HashSet<i64>> {
        self.c.cutoff_unmet_ids(|r| r.series_id)
    }

    /// How many move-type commands Sonarr currently has queued or running - see
    /// `RadarrClient::active_move_commands`.
    pub fn active_move_commands(&self) -> anyhow::Result<usize> {
        self.c.active_move_commands()
    }

    /// Asks Sonarr to relocate the given series to `root_folder_path`, moving
    /// files on disk and keeping Sonarr's database in sync.
    pub fn move_series(&self, ids: &[i64], root_folder_path: &str) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.c.put(
            "/api/v3/series/editor",
            &json!({"seriesIds": ids, "rootFolderPath": root_folder_path, "moveFiles": true}),
        )
    }
}
