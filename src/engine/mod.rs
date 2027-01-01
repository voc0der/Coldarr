//! Wires together config, the *arr API clients, disk usage checks, scoring, and
//! planning into the handful of operations the CLI commands and the web GUI need:
//! build an inventory, build a plan from it, and hand off execution to the mover.

mod downloads;
mod followup;
mod inventory;
mod reservations;
mod storage;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;

use crate::arrapi::{LidarrClient, RadarrClient, SonarrClient};
use crate::config::{Config, DownloadClient};
use crate::conncheck;
use crate::cutoffcache;
use crate::downloader::Downloader;
use crate::env;
use crate::history::{self, DownloadLog};
use crate::importcache;
use crate::jellyfin;
use crate::model::{TierDomain, tiers_in};
use crate::mover;
use crate::paths;
use crate::secrets::{self, Source};
use crate::time::parse_duration;
use crate::trackercache;

pub use downloads::DownloadsInventory;
pub use followup::JellyfinFollowUp;
pub use inventory::Inventory;
pub use storage::{PathStatus, Storage, check_storage};

/// Everything Coldarr works with, for one version of its settings.
pub struct Engine {
    pub config: Arc<Config>,
    pub radarr: Option<Arc<RadarrClient>>,
    pub sonarr: Option<Arc<SonarrClient>>,
    /// Lidarr and the download clients are only used for download tiers: Coldarr doesn't
    /// tier music libraries, and asks Lidarr only whether it has imported a music
    /// download.
    pub lidarr: Option<Arc<LidarrClient>>,
    /// Every download client that's connected. Coldarr works with the one the settings name
    /// (see [`Engine::downloader`]); the others only tell it which files they're using.
    pub downloaders: Vec<Arc<dyn Downloader>>,
    /// `None` when Jellyfin isn't configured, or is switched off.
    pub jellyfin: Option<Arc<jellyfin::Client>>,
    pub history: Arc<history::Store>,
    /// Which items have an unmet quality-profile cutoff (see [`cutoffcache`]) - read
    /// for every inventory, but never refreshed there. Refreshing means live-fetching
    /// Radarr/Sonarr's wanted/cutoff list, which is too slow on real libraries to do
    /// on every plan/dashboard page load; it only ever happens from the "Scan Quality
    /// Cutoffs" scheduled task or its manual "Scan now" trigger. A cache that's never
    /// been refreshed just means every item is treated as cutoff-met.
    pub cutoffs: cutoffcache::Store,
    /// Remembers which downloads an *arr app has confirmed importing (see
    /// [`importcache`]) - asked once per download, never again once confirmed.
    pub imports: importcache::Store,
    /// Records what Coldarr has had the download client do - moves, relabels, removals.
    pub download_log: Arc<DownloadLog>,
    /// Remembers each download's tracker hosts (see [`trackercache`]) - read on every
    /// downloads inventory, but only ever refreshed by [`Engine::scan_trackers`].
    pub trackers: trackercache::Store,
}

impl Engine {
    /// Builds an engine from the settings and the resolved connection store. It does
    /// not require any app to actually be configured - the web GUI needs an engine
    /// even on a completely fresh install so it can render the (empty) dashboard and
    /// let the operator add connections. Callers that need at least one library
    /// source (the CLI) should check for one themselves.
    pub fn new(config: Arc<Config>, connections: &secrets::Store) -> anyhow::Result<Engine> {
        let connection = |app: &str| match connections.effective(app) {
            (_, Source::None) => None,
            (conn, _) => Some(conn),
        };
        // Coldarr's caches live alongside the history file - not at separately
        // configurable paths, since they're purely internal rather than something an
        // operator needs to point elsewhere.
        let history = &config.history.path;
        let beside = |name: &str| paths::join(&paths::dir(history), name);
        Ok(Engine {
            radarr: connection("radarr").map(|c| Arc::new(RadarrClient::new(&c.url, &c.api_key))),
            sonarr: connection("sonarr").map(|c| Arc::new(SonarrClient::new(&c.url, &c.api_key))),
            lidarr: connection("lidarr").map(|c| Arc::new(LidarrClient::new(&c.url, &c.api_key))),
            downloaders: DownloadClient::ALL
                .into_iter()
                .filter_map(|client| {
                    conncheck::downloader(client.app(), &connection(client.app())?)
                })
                .collect(),
            jellyfin: connection("jellyfin").filter(|c| c.enabled).map(|c| {
                let mut client = jellyfin::Client::new(&c.url, &c.api_key);
                // How long Jellyfin takes to surface a moved item depends on its own
                // LibraryMonitorDelay and on how long re-validating a library root
                // takes, neither of which Coldarr can see - so both bounds are
                // overridable for libraries where the defaults don't fit.
                override_duration(
                    &mut client.resolve_poll_interval,
                    "COLDARR_JELLYFIN_RESOLVE_INTERVAL",
                );
                override_duration(
                    &mut client.resolve_timeout,
                    "COLDARR_JELLYFIN_RESOLVE_TIMEOUT",
                );
                Arc::new(client)
            }),
            history: Arc::new(history::Store::load(history)?),
            cutoffs: cutoffcache::Store::load(&beside("coldarr-cutoffcache.json"))?,
            imports: importcache::Store::load(&beside("coldarr-imports.json"))?,
            download_log: Arc::new(DownloadLog::load(&beside("coldarr-download-history.json"))?),
            trackers: trackercache::Store::load(&beside("coldarr-trackers.json"))?,
            config,
        })
    }

    /// Re-checks every configured tier path (see [`check_storage`]) - every apply
    /// entry point does before building a plan, and the mover again before each move,
    /// since a drive can drop out mid-run.
    pub fn check_storage(&self) -> anyhow::Result<()> {
        check_storage(&self.config.tiers)
    }

    /// The move engine's settings for a library run: production settle-timing
    /// defaults, unless overridden via `COLDARR_SETTLE_CHECK_INTERVAL` /
    /// `COLDARR_SETTLE_STABLE_CHECKS` / `COLDARR_SETTLE_MAX_WAIT` (durations like
    /// "5s", "6h") - useful for storage that settles much faster or slower than the
    /// defaults assume.
    pub fn move_options(&self) -> mover::Options {
        let config = self.config.clone();
        let mut options = mover::Options {
            check_storage: Some(Arc::new(move || check_storage(&config.tiers))),
            ..mover::Options::default()
        };
        override_duration(
            &mut options.settle_check_interval,
            "COLDARR_SETTLE_CHECK_INTERVAL",
        );
        override_duration(&mut options.settle_max_wait, "COLDARR_SETTLE_MAX_WAIT");
        let checks = env::lookup("COLDARR_SETTLE_STABLE_CHECKS").and_then(|v| v.parse().ok());
        if let Some(checks) = checks.filter(|&n| n > 0) {
            options.settle_stable_checks = checks;
        }
        options
    }

    /// What carries out library plans. `follow_up`, from
    /// [`Engine::start_jellyfin_follow_up`], is handed each move as it lands; `None`
    /// when Jellyfin isn't configured.
    pub fn arr_mover(&self, follow_up: Option<&Arc<JellyfinFollowUp>>) -> mover::ArrMover {
        mover::ArrMover {
            radarr: self.radarr.clone(),
            sonarr: self.sonarr.clone(),
            history: self.history.clone(),
            reporter: follow_up.map(|f| f.clone() as Arc<dyn mover::MoveReporter>),
        }
    }

    /// The download client whose downloads Coldarr tiers, if it's connected.
    pub fn downloader(&self) -> Option<&Arc<dyn Downloader>> {
        let name = self.config.torrents.client.title();
        self.downloaders.iter().find(|d| d.name() == name)
    }

    /// Whether Coldarr tiers downloads at all: a connected download client, and at least
    /// one downloads tier to manage.
    pub fn downloads_enabled(&self) -> bool {
        self.downloader().is_some()
            && !tiers_in(&self.config.tiers, &TierDomain::Downloads).is_empty()
    }

    /// Checks every app that may still be moving data - Radarr/Sonarr and the download client -
    /// and is what every plan and apply gates on, library and downloads alike: a move
    /// in one domain can be filling the disk the other is about to measure. `Some`
    /// says what's still moving.
    pub fn moves_in_flight(&self) -> anyhow::Result<Option<String>> {
        let details = [self.arr_moves_in_flight()?, self.torrent_moves_in_flight()?];
        let details: Vec<String> = details.into_iter().flatten().collect();
        Ok((!details.is_empty()).then(|| details.join(" ")))
    }

    /// Whether Radarr or Sonarr is still executing (or has queued) any move command -
    /// regardless of who requested it or whether the requesting process is even alive
    /// anymore. Coldarr's own apply lock is one the kernel releases the moment
    /// Coldarr's process exits, but move commands already handed to Radarr/Sonarr keep
    /// physically copying files entirely on their own; after a Coldarr crash or
    /// restart, this is the ONLY signal that those writes are still happening. Every
    /// apply entry point must refuse to start - and any freshly-built plan should be
    /// distrusted - while this reports something: disk-usage numbers taken mid-move
    /// are garbage, and starting new moves on top of in-flight ones is how destination
    /// drives get overfilled. An error from either app is returned as an error, not
    /// treated as idle - "can't tell" must fail toward not moving anything.
    fn arr_moves_in_flight(&self) -> anyhow::Result<Option<String>> {
        let mut busy = Vec::new();
        let mut count = |app: &str, moves: usize| {
            if moves > 0 {
                busy.push(format!("{app} is still executing {moves} move command(s)"));
            }
        };
        if let Some(radarr) = &self.radarr {
            let moves = radarr.active_move_commands();
            count(
                "Radarr",
                moves.context("checking radarr for in-flight moves")?,
            );
        }
        if let Some(sonarr) = &self.sonarr {
            let moves = sonarr.active_move_commands();
            count(
                "Sonarr",
                moves.context("checking sonarr for in-flight moves")?,
            );
        }
        Ok((!busy.is_empty()).then(|| {
            format!(
                "{} - these keep running even across Coldarr restarts. Wait for them to finish before planning or applying anything.",
                busy.join("; ")
            )
        }))
    }
}

/// Replaces `value` with the duration in the environment variable `name`, if it holds a
/// usable one.
fn override_duration(value: &mut Duration, name: &str) {
    let set = env::lookup(name).and_then(|v| parse_duration(&v));
    if let Some(duration) = set.filter(|d| !d.is_zero()) {
        *value = duration;
    }
}
