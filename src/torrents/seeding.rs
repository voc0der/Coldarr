use std::time::Duration;

use jiff::SignedDuration;

use crate::config::{SeedingConfig, TrackerOverride};
use crate::downloader::Torrent;
use crate::time::{Time, days};
use crate::trackercache;

/// How a download stands against its trackers' seeding requirement.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Seeding {
    /// Not worked out: the download isn't finished, or isn't Coldarr's.
    #[default]
    NotConsidered,
    /// Either the requirement or the time seeded can't be worked out - this says
    /// what's missing. An unknown requirement is never met.
    Unknown(&'static str),
    Known {
        seeded: SignedDuration,
        /// Includes the grace margin; `None` means a tracker requires seeding with
        /// no end.
        required: Option<SignedDuration>,
        /// Which rule set the requirement.
        rule: String,
    },
}

/// A length of time the download client reported, as the rest of the arithmetic wants it.
pub(super) fn signed(d: Duration) -> SignedDuration {
    SignedDuration::try_from(d).unwrap_or(SignedDuration::MAX)
}

impl Seeding {
    /// Whether the download has seeded for as long as its trackers require.
    pub fn met(&self) -> bool {
        matches!(self, Seeding::Known { seeded, required: Some(required), .. } if seeded >= required)
    }

    /// Works out where a download stands against its trackers' requirements: the
    /// strictest of them, since it has to satisfy every tracker it announces to. A
    /// forever requirement from any of them wins.
    ///
    /// How long it has seeded is an approximation: trackers count their own
    /// announced time, which Coldarr can't see. A client's seeding time can
    /// reset (a recheck, a re-add), and wall-clock time since it finished includes
    /// time it was stopped, so the smaller of the two is used, and the grace margin
    /// covers what's left of the difference.
    pub(super) fn of(
        torrent: &Torrent,
        trackers: &trackercache::Snapshot,
        config: &SeedingConfig,
        now: Time,
    ) -> Seeding {
        let Some(hosts) = trackers.hosts(&torrent.hash) else {
            return Seeding::Unknown("its trackers haven't been scanned yet");
        };
        let Some(seeded) = torrent.seeding_time else {
            return Seeding::Unknown("the download client doesn't report how long it has seeded");
        };
        let mut seeded = signed(seeded);
        if !torrent.completed_on.is_zero() {
            seeded = seeded
                .min(now.since(torrent.completed_on))
                .max(SignedDuration::ZERO);
        }
        let (name, min_days) = strictest(hosts, config);
        Seeding::Known {
            seeded,
            required: (min_days != 0).then(|| days(min_days.saturating_add(config.grace()))),
            rule: match min_days {
                0 => format!("{name}: forever"),
                days => format!("{name}: {days} days"),
            },
        }
    }
}

/// The strictest requirement among `hosts`: the rule that sets it, and its days (0
/// for forever). A download with no trackers at all (DHT only) gets the default.
fn strictest<'a>(hosts: &[String], config: &'a SeedingConfig) -> (&'a str, i64) {
    let default = ("default", config.min_seed_days);
    let requirement = |host: &String| match override_for(host, &config.overrides) {
        Some(o) => (o.host.as_str(), o.min_seed_days),
        None => default,
    };
    let strictness = |(_, days): (&str, i64)| if days == 0 { i64::MAX } else { days };
    hosts
        .iter()
        .map(requirement)
        // The first of equals names the rule.
        .reduce(|a, b| if strictness(b) > strictness(a) { b } else { a })
        .unwrap_or(default)
}

/// The most specific override for `host`: an exact match, or the longest host it's
/// a subdomain of.
fn override_for<'a>(host: &str, overrides: &'a [TrackerOverride]) -> Option<&'a TrackerOverride> {
    overrides
        .iter()
        .filter(|o| o.covers(host))
        .max_by_key(|o| o.host.len())
}
