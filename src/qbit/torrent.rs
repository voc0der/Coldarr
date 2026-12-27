use std::time::Duration;

use serde::{Deserialize, Deserializer};

use super::tracker_host;
use crate::json::api_structs;
use crate::time::Time;

/// One qBittorrent torrent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Torrent {
    /// Lower-case, as qBittorrent reports it. Radarr, Sonarr and Lidarr record
    /// the same hash upper-cased as a download's ID.
    pub hash: String,
    pub name: String,
    pub state: String,
    pub category: String,
    pub tags: Vec<String>,
    /// The directory the torrent's content sits in, as qBittorrent sees it.
    pub save_path: String,
    /// The content itself - the root folder of a multi-file torrent, or the file
    /// of a single-file one - as qBittorrent sees it.
    pub content_path: String,
    pub added_on: Time,
    /// Zero until the torrent has finished downloading (qBittorrent reports -1,
    /// 0, or 2^32-1 for that).
    pub completed_on: Time,
    /// How long the torrent has spent complete and running. `None` on qBittorrent
    /// versions too old to report it, which is not the same thing as zero.
    pub seeding_time: Option<Duration>,
    /// How many bytes are still to download.
    pub amount_left: i64,
    /// Counts the files selected for download - what the torrent occupies on disk
    /// once complete. Deselected files are excluded.
    pub size: i64,
    pub progress: f64,
    pub auto_tmm: bool,
    /// The host of the tracker currently working for the torrent, or "" when none
    /// is. Never the announce URL, which carries the account's passkey.
    pub tracker_host: String,
    pub ratio: f64,
}

impl Torrent {
    /// The torrent's category followed by its tags - the names a label rule can
    /// match.
    pub fn labels(&self) -> Vec<&str> {
        std::iter::once(&self.category)
            .filter(|category| !category.is_empty())
            .chain(&self.tags)
            .map(String::as_str)
            .collect()
    }

    /// Whether every selected byte is on disk.
    pub fn complete(&self) -> bool {
        self.amount_left == 0 && self.progress >= 1.0
    }
}

api_structs! { "snake_case";
    struct Resource {
        hash: String,
        name: String,
        state: String,
        category: String,
        tags: Labels,
        save_path: String,
        content_path: String,
        added_on: i64,
        completion_on: i64,
        seeding_time: Option<i64>,
        amount_left: i64,
        size: i64,
        progress: f64,
        auto_tmm: bool,
        tracker: String,
        ratio: f64,
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct TorrentResource(Resource);

impl From<TorrentResource> for Torrent {
    fn from(TorrentResource(r): TorrentResource) -> Torrent {
        Torrent {
            hash: r.hash.to_lowercase(),
            name: r.name,
            state: r.state,
            category: r.category,
            tags: r.tags.0,
            save_path: r.save_path,
            content_path: r.content_path,
            added_on: unix_time(r.added_on),
            completed_on: unix_time(r.completion_on),
            seeding_time: r
                .seeding_time
                .and_then(|s| u64::try_from(s).ok())
                .map(Duration::from_secs),
            amount_left: r.amount_left,
            size: r.size,
            progress: r.progress,
            auto_tmm: r.auto_tmm,
            tracker_host: tracker_host(&r.tracker),
            ratio: r.ratio,
        }
    }
}

/// Converts qBittorrent's epoch seconds, treating its "never" markers - -1, 0,
/// and 2^32-1 from builds that stored it unsigned - as the zero time.
fn unix_time(seconds: i64) -> Time {
    if seconds <= 0 || seconds >= u32::MAX.into() {
        return Time::ZERO;
    }
    Time::from_unix(seconds).unwrap_or_default()
}

/// Tags as qBittorrent sends them - one comma-separated string - and as a JSON
/// array, so a future API that switches to an array isn't mistaken for a torrent
/// with no tags. Any other shape is an error: read as "no tags", a download
/// tagged to be left alone would lose that protection.
#[derive(Clone, Debug, Default)]
struct Labels(Vec<String>);

impl<'de> Deserialize<'de> for Labels {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Joined(String),
            List(Vec<String>),
        }
        let list = match Raw::deserialize(d)? {
            Raw::Joined(joined) => joined.split(',').map(str::to_string).collect(),
            Raw::List(list) => list,
        };
        Ok(Labels(
            list.iter()
                .map(|label| label.trim().to_string())
                .filter(|label| !label.is_empty())
                .collect(),
        ))
    }
}

/// Whether qBittorrent is doing disk I/O on the torrent's data that changes or
/// depends on where it lives: moving it, hash-checking it, or allocating it. Disk
/// numbers read meanwhile are unreliable, so no plan is built or applied while
/// anything is in one of these states.
pub fn in_flight(state: &str) -> bool {
    matches!(
        state,
        "moving" | "checkingUP" | "checkingDL" | "checkingResumeData" | "allocating"
    )
}

/// Whether the state is one of the complete ones - qBittorrent 5 renamed pausedUP
/// to stoppedUP, so both spellings count.
pub fn seeding(state: &str) -> bool {
    matches!(
        state,
        "uploading" | "stalledUP" | "queuedUP" | "forcedUP" | "pausedUP" | "stoppedUP"
    )
}

/// Whether qBittorrent has given up on the torrent's data until someone
/// intervenes.
pub fn errored(state: &str) -> bool {
    matches!(state, "error" | "missingFiles")
}

/// Whether the torrent is stopped by hand, so it won't grow or move until someone
/// resumes it. pausedDL/pausedUP became stoppedDL/stoppedUP in qBittorrent 5.
pub fn paused(state: &str) -> bool {
    matches!(state, "pausedDL" | "stoppedDL" | "pausedUP" | "stoppedUP")
}
