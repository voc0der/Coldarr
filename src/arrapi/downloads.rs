//! Downloads as the *arr apps see them: what an app is still importing, and what
//! it has already imported. Each app records a download by its client's ID - for
//! qBittorrent the torrent's hash, upper-cased - so these are how Coldarr joins a
//! torrent to the app that grabbed it, without matching on names or paths.

use std::collections::HashSet;

use super::{Client, RadarrClient, SonarrClient};
use crate::json::api_structs;

api_structs! { "camelCase";
    struct DownloadPage {
        records: Vec<DownloadRecord>,
        total_records: i64,
    }

    struct DownloadRecord {
        download_id: String,
        event_type: String,
    }

    struct Artist {
        path: String,
    }
}

impl Client {
    /// The download ID of every item in the app's queue, upper-cased - downloads
    /// it is still fetching or has yet to import. `unknown_param` names the app's
    /// switch for including downloads it can't match to a library item, which are
    /// queued all the same (and are exactly the ones waiting on a manual import).
    /// Paginates, so a long queue can't hide a download past the first page.
    fn queue_download_ids(&self, unknown_param: &str) -> anyhow::Result<HashSet<String>> {
        let mut ids = HashSet::new();
        let mut fetched = 0;
        for page in 1.. {
            let got: DownloadPage = self.get(
                &format!("{}/queue", self.api),
                &[
                    ("page", &page.to_string()),
                    ("pageSize", "250"),
                    (unknown_param, "true"),
                ],
            )?;
            ids.extend(
                got.records
                    .iter()
                    .filter(|r| !r.download_id.is_empty())
                    .map(|r| r.download_id.to_uppercase()),
            );
            fetched += got.records.len() as i64;
            if got.records.is_empty() || fetched >= got.total_records {
                break;
            }
        }
        Ok(ids)
    }

    /// Whether the app's history holds `import_event` for the download. The apps
    /// filter history by exact download ID, so the ID is sent upper-cased the way
    /// they store it - and each record's own ID is checked again here, so an app
    /// that ignored the filter would return its latest history without that being
    /// taken for this download's import.
    fn imported(&self, download_id: &str, import_event: &str) -> anyhow::Result<bool> {
        let id = download_id.to_uppercase();
        let got: DownloadPage = self.get(
            &format!("{}/history", self.api),
            &[("downloadId", &id), ("pageSize", "100")],
        )?;
        Ok(got
            .records
            .iter()
            .any(|r| r.download_id.eq_ignore_ascii_case(&id) && r.event_type == import_event))
    }
}

impl RadarrClient {
    /// The upper-cased download ID of everything in Radarr's queue.
    pub fn queue_download_ids(&self) -> anyhow::Result<HashSet<String>> {
        self.c.queue_download_ids("includeUnknownMovieItems")
    }

    /// Whether Radarr has imported the download.
    pub fn imported(&self, download_id: &str) -> anyhow::Result<bool> {
        self.c.imported(download_id, "downloadFolderImported")
    }
}

impl SonarrClient {
    /// The upper-cased download ID of everything in Sonarr's queue.
    pub fn queue_download_ids(&self) -> anyhow::Result<HashSet<String>> {
        self.c.queue_download_ids("includeUnknownSeriesItems")
    }

    /// Whether Sonarr has imported the download. Sonarr records one import per
    /// episode; any of them counts, since a download it hasn't finished importing
    /// stays in its queue.
    pub fn imported(&self, download_id: &str) -> anyhow::Result<bool> {
        self.c.imported(download_id, "downloadFolderImported")
    }
}

/// Reads Lidarr's v1 API. Coldarr doesn't tier music libraries: Lidarr is only
/// asked what it is still importing and what it already has, before Coldarr moves
/// a music download.
#[derive(Debug)]
pub struct LidarrClient {
    c: Client,
}

impl LidarrClient {
    pub fn new(base_url: &str, api_key: &str) -> LidarrClient {
        LidarrClient {
            c: Client {
                api: "/api/v1",
                ..Client::new(base_url, api_key)
            },
        }
    }

    /// Confirms the connection works and returns Lidarr's reported version.
    pub fn ping(&self) -> anyhow::Result<String> {
        self.c.ping()
    }

    /// The upper-cased download ID of everything in Lidarr's queue.
    pub fn queue_download_ids(&self) -> anyhow::Result<HashSet<String>> {
        self.c.queue_download_ids("includeUnknownArtistItems")
    }

    /// Whether Lidarr has imported the download. Lidarr records each track as it
    /// lands and the download as a whole once every track has, so only the
    /// whole-download event counts - a download it only partly imported has not
    /// been.
    pub fn imported(&self, download_id: &str) -> anyhow::Result<bool> {
        self.c.imported(download_id, "downloadImported")
    }

    /// The folder of every artist Lidarr manages - content any configured service
    /// knows about, so never an orphan.
    pub fn artist_paths(&self) -> anyhow::Result<Vec<String>> {
        let artists: Vec<Artist> = self.c.get("/api/v1/artist", &[])?;
        Ok(artists
            .into_iter()
            .map(|a| a.path)
            .filter(|p| !p.is_empty())
            .collect())
    }
}
