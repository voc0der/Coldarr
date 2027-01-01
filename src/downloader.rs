//! What Coldarr needs of a download client - just enough to inventory torrents, read
//! their labels and trackers, and ask the client to move, label, or remove them. Like
//! [`crate::arrapi`] the clients hold no policy: what Coldarr should do with a torrent is
//! decided in [`crate::torrents`]. And like Radarr/Sonarr, the client does the moving
//! itself, so its own record of where each torrent lives never drifts from what's on disk.
//!
//! [`crate::qbit`], [`crate::deluge`] and [`crate::transmission`] each implement
//! [`Downloader`] and translate what their client reports into the types here.

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::time::Duration;

use url::Url;

pub use crate::http::StatusError;
use crate::paths;
use crate::time::Time;

pub trait Downloader: Send + Sync {
    /// The client's name, as messages spell it.
    fn name(&self) -> &'static str;

    /// The client's version - the connection test, and the cheapest call that proves
    /// signing in works.
    fn version(&self) -> anyhow::Result<String>;

    /// Every torrent the client has.
    fn torrents(&self) -> anyhow::Result<Vec<Torrent>>;

    /// Just the named torrents - those the client still has; a missing hash is simply
    /// absent from the result.
    fn torrents_by_hash(&self, hashes: &[String]) -> anyhow::Result<Vec<Torrent>>;

    /// Every label the client has, so each can be given a rule.
    fn labels(&self) -> anyhow::Result<Vec<Label>>;

    /// The host of every tracker the torrent announces to, lower-cased and de-duplicated.
    /// Only hosts ever leave this function: an announce URL usually carries the account's
    /// passkey. A [`NotFound`] error means the client no longer has the torrent.
    fn tracker_hosts(&self, hash: &str) -> anyhow::Result<Vec<String>>;

    /// Every path the client's torrents occupy, those still downloading included - what an
    /// orphan scan must leave alone.
    fn occupied_paths(&self) -> anyhow::Result<Vec<String>>;

    /// Asks the client to move the torrents' data to `location`. Returns once the client
    /// has accepted the move; the copy itself carries on inside the client, and survives
    /// Coldarr restarting.
    fn set_location(&self, hashes: &[String], location: &str) -> anyhow::Result<()>;

    /// Whether a torrent's state says when it's being moved. A client where it doesn't has
    /// finished with a move, one way or the other, by the time it answers anything else.
    fn shows_moves(&self) -> bool {
        true
    }

    /// Gives the torrents a label, creating it first if the client doesn't have it - one
    /// that never moves anything by itself. It takes the place of the one they have in a
    /// client that allows only one, and is added to them in one that allows several.
    fn set_label(&self, hashes: &[String], label: &str) -> anyhow::Result<()>;

    /// Switches off whatever ties the torrents' location to their label (see
    /// [`Torrent::auto_tmm`]). Only qBittorrent has such a thing.
    fn disable_auto_management(&self, _hashes: &[String]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Removes the torrents from the client, and their data with them when `delete_files`
    /// is true. Callers confirm by listing the torrents again.
    fn delete(&self, hashes: &[String], delete_files: bool) -> anyhow::Result<()>;
}

/// One of a client's labels, and what the client calls that kind of label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    pub name: String,
    pub kind: LabelKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelKind {
    /// qBittorrent's, one to a torrent.
    Category,
    /// qBittorrent's, any number to a torrent.
    Tag,
    /// Deluge's or Transmission's.
    Label,
}

impl fmt::Display for LabelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LabelKind::Category => "category",
            LabelKind::Tag => "tag",
            LabelKind::Label => "label",
        })
    }
}

/// One torrent, whichever client has it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Torrent {
    /// Lower-case. Radarr, Sonarr and Lidarr record the same hash upper-cased as a
    /// download's ID, whichever client they sent it to.
    pub hash: String,
    pub name: String,
    pub state: State,
    /// The label that a new one takes the place of: qBittorrent's category, or Deluge's
    /// label. Always empty for Transmission, whose labels are all in `tags`.
    pub category: String,
    /// The labels a torrent can have any number of.
    pub tags: Vec<String>,
    /// The directory the torrent's content sits in, as the client sees it.
    pub save_path: String,
    /// The content itself - the root folder of a multi-file torrent, or the file
    /// of a single-file one - as the client sees it.
    pub content_path: String,
    pub added_on: Time,
    /// Zero until the torrent has finished downloading.
    pub completed_on: Time,
    /// How long the torrent has spent complete and running. `None` from a client that
    /// doesn't report it, which is not the same thing as zero.
    pub seeding_time: Option<Duration>,
    /// How many bytes are still to download.
    pub amount_left: i64,
    /// Counts the files selected for download - what the torrent occupies on disk
    /// once complete. Deselected files are excluded.
    pub size: i64,
    pub progress: f64,
    /// Whether the client keeps the torrent in its category's folder, and so would undo a
    /// move: qBittorrent's Automatic Torrent Management.
    pub auto_tmm: bool,
    /// The host of one of the torrent's trackers - the one currently working, from a client
    /// that says - or "" when there is none. Never the announce URL, which carries the
    /// account's passkey.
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

/// What a client is doing with a torrent, in terms they all share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Activity {
    /// Moving its data somewhere else.
    Moving,
    /// Hash-checking its data.
    Checking,
    /// Allocating its files.
    Allocating,
    /// Done with it: seeding, or finished and queued or stopped.
    Seeding,
    /// Given up on its data until someone intervenes.
    Errored,
    /// Still downloading, or something Coldarr doesn't know.
    #[default]
    Other,
}

/// A torrent's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub activity: Activity,
    /// Whether it's stopped by hand, so it won't grow or move until someone resumes it.
    pub stopped: bool,
    /// What to call it in a message: the client's own word, and with it the reason for an
    /// error, where the client gives one.
    pub name: String,
}

impl State {
    /// Whether the client is doing disk I/O on the torrent's data that changes or depends
    /// on where it lives. Disk numbers read meanwhile are unreliable, so no plan is built or
    /// applied while any torrent is in such a state.
    pub fn in_flight(&self) -> bool {
        matches!(
            self.activity,
            Activity::Moving | Activity::Checking | Activity::Allocating
        )
    }

    pub fn seeding(&self) -> bool {
        self.activity == Activity::Seeding
    }

    pub fn errored(&self) -> bool {
        self.activity == Activity::Errored
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

/// A client no longer has the torrent a request named - typically removed between listing
/// and asking about it. Holds the client's name.
#[derive(Debug)]
pub struct NotFound(pub &'static str);

impl fmt::Display for NotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: torrent not found", self.0)
    }
}

impl std::error::Error for NotFound {}

pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.is::<NotFound>()
}

/// A client would not let Coldarr in. It is never retried on its own: repeating a rejected
/// login is how an address gets banned.
#[derive(Debug)]
pub struct AuthError {
    pub client: &'static str,
    pub reason: String,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.client, self.reason)
    }
}

impl std::error::Error for AuthError {}

/// A client understood a request and won't or can't do it. Deluge and Transmission say so
/// in the body of an answer whose status is 200.
#[derive(Debug)]
pub struct Refused {
    pub client: &'static str,
    pub reason: String,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.client, self.reason)
    }
}

impl std::error::Error for Refused {}

/// Whether the client answered a request by turning it down - as opposed to one whose
/// answer was lost, which may have been carried out.
pub fn turned_down(err: &anyhow::Error) -> bool {
    err.is::<StatusError>() || err.is::<AuthError>() || err.is::<Refused>()
}

/// Checks up on a move the client didn't refuse, for the clients that say nothing when they
/// can't carry one out: if every torrent is neither moving nor at `location`, one of them.
pub(crate) fn unmoved<'a>(torrents: &'a [Torrent], location: &str) -> Option<&'a Torrent> {
    let location = paths::clean(location);
    let stayed = |t: &Torrent| {
        t.state.activity != Activity::Moving && paths::clean(&t.save_path) != location
    };
    torrents.first().filter(|_| torrents.iter().all(stayed))
}

/// The refusal for a move that turned out as [`unmoved`] says.
pub(crate) fn move_refused(client: &'static str, t: &Torrent, location: &str) -> Refused {
    let why = if t.state.errored() {
        format!("it reports {}", t.state)
    } else {
        "check that it can write there".to_string()
    };
    Refused {
        client,
        reason: format!("it didn't move {} to {location} - {why}", t.name),
    }
}

/// The names directly in a torrent's save path that its files make up, given each file's
/// path relative to it: its root folder, its one file, or everything loose in a torrent with
/// no folder of its own.
pub(crate) fn top_level<'a>(files: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
    files
        .into_iter()
        .filter_map(|file| file.split('/').next())
        .filter(|top| !matches!(*top, "" | "." | ".."))
        .collect()
}

/// A torrent's content path, worked out from its files for a client that doesn't say. The
/// torrent's name won't do: it can differ from the folder's, which the client may have
/// changed to suit the filesystem or someone may have renamed. With no folder of its own
/// it's the save path, as in qBittorrent, and empty when the files aren't known yet.
pub(crate) fn content_path<'a>(
    save_path: &str,
    files: impl IntoIterator<Item = &'a str>,
) -> String {
    let tops = top_level(files);
    match tops.first() {
        None => String::new(),
        Some(top) if tops.len() == 1 => paths::join(save_path, top),
        Some(_) => paths::clean(save_path),
    }
}

/// Converts a client's epoch seconds, treating its "never" markers - -1, 0, and 2^32-1 from
/// builds that stored it unsigned - as the zero time.
pub(crate) fn unix_time(seconds: i64) -> Time {
    if seconds <= 0 || seconds >= u32::MAX.into() {
        return Time::ZERO;
    }
    Time::from_unix(seconds).unwrap_or_default()
}

/// A length of time in whole seconds; a negative one means the client doesn't know.
pub(crate) fn seconds(n: i64) -> Option<Duration> {
    u64::try_from(n).ok().map(Duration::from_secs)
}

/// The lower-cased host of a tracker announce URL, or "" for anything that isn't
/// one - qBittorrent lists DHT, PeX and LSD as pseudo-trackers named like
/// "** [DHT] **".
pub fn tracker_host(raw: &str) -> String {
    Url::parse(raw.trim())
        .ok()
        .and_then(|url| {
            let host = url.host_str()?;
            Some(host.trim_matches(['[', ']']).to_lowercase())
        })
        .unwrap_or_default()
}

/// The host of each announce URL, each once, leaving out what isn't one.
pub(crate) fn tracker_hosts<'a>(urls: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    urls.into_iter()
        .map(tracker_host)
        .filter(|host| !host.is_empty() && seen.insert(host.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_paths_come_from_the_files() {
        for (files, want) in [
            (&["Show/s01/e1.mkv", "Show/e2.mkv"][..], "/downloads/Show"),
            (&["Movie.mkv"], "/downloads/Movie.mkv"),
            (&["a.mkv", "extras/b.srt"], "/downloads"),
            (&[], ""),
            (&["../escape", "./here", ""], ""),
        ] {
            let files = files.iter().copied();
            assert_eq!(content_path("/downloads/", files), want);
        }
    }

    #[test]
    fn a_move_that_never_began_shows() {
        let at = |save_path: &str, activity| Torrent {
            name: "Album".into(),
            save_path: save_path.into(),
            state: State {
                activity,
                name: "Error (disk full)".into(),
                ..State::default()
            },
            ..Torrent::default()
        };
        let stayed = at("/downloads/", Activity::Seeding);
        let moving = at("/downloads", Activity::Moving);
        let landed = at("/seed/", Activity::Seeding);
        assert!(unmoved(&[], "/seed").is_none(), "nothing to go by");
        assert!(unmoved(&[stayed.clone(), moving], "/seed").is_none());
        assert!(unmoved(&[stayed.clone(), landed], "/seed").is_none());
        let torrents = [stayed.clone(), stayed];
        let err = move_refused("Deluge", unmoved(&torrents, "/seed").unwrap(), "/seed");
        assert_eq!(
            err.to_string(),
            "Deluge: it didn't move Album to /seed - check that it can write there"
        );
        let err = move_refused("Deluge", &at("/downloads", Activity::Errored), "/seed");
        assert!(err.to_string().ends_with("it reports Error (disk full)"));
        assert!(turned_down(&err.into()));
    }

    #[test]
    fn tracker_hosts_from_urls() {
        for (raw, want) in [
            (
                "https://tracker.example.org/announce/abc",
                "tracker.example.org",
            ),
            ("udp://OPEN.Tracker.net:6969", "open.tracker.net"),
            ("** [LSD] **", ""),
            ("", ""),
            ("no scheme here", ""),
            ("http://[::1]:8080/announce", "::1"),
        ] {
            assert_eq!(tracker_host(raw), want, "{raw}");
        }
    }
}
