use serde::{Deserialize, Deserializer};

use crate::downloader::{Activity, State, Torrent, seconds, tracker_host, unix_time};
use crate::json::api_structs;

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
            state: state(&r.state),
            category: r.category,
            tags: r.tags.0,
            save_path: r.save_path,
            content_path: r.content_path,
            added_on: unix_time(r.added_on),
            completed_on: unix_time(r.completion_on),
            seeding_time: r.seeding_time.and_then(seconds),
            amount_left: r.amount_left,
            size: r.size,
            progress: r.progress,
            auto_tmm: r.auto_tmm,
            tracker_host: tracker_host(&r.tracker),
            ratio: r.ratio,
        }
    }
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

/// Reads one of qBittorrent's states. Version 5 renamed pausedDL and pausedUP to stoppedDL
/// and stoppedUP, so both spellings count.
pub fn state(name: &str) -> State {
    let activity = match name {
        "moving" => Activity::Moving,
        "checkingUP" | "checkingDL" | "checkingResumeData" => Activity::Checking,
        "allocating" => Activity::Allocating,
        "uploading" | "stalledUP" | "queuedUP" | "forcedUP" | "pausedUP" | "stoppedUP" => {
            Activity::Seeding
        }
        "error" | "missingFiles" => Activity::Errored,
        _ => Activity::Other,
    };
    State {
        activity,
        stopped: matches!(name, "pausedDL" | "stoppedDL" | "pausedUP" | "stoppedUP"),
        name: name.to_string(),
    }
}
