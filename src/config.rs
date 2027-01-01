//! Loads, validates, and saves Coldarr's coldarr.yaml - tiers and policy only.
//! Radarr/Sonarr/Jellyfin connection info lives separately, encrypted, in
//! [`crate::secrets`] - see that module for why.

use std::collections::{BTreeMap, HashSet};
use std::io;

use anyhow::{Context as _, bail, ensure};
use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

use crate::model::{MediaType, Tier, TierDomain, TierRole, text_enum};
use crate::scheduler::{self, Schedule, Unit, Weekday};
use crate::{deluge, env, fsutil, jellyfin, logf, plex, qbit, transmission};

/// Reads a field that may be written as null (an empty `key:`), which means the
/// same as leaving it out.
pub fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Writes a whole number without a decimal point, the way people write it.
pub fn number<S: Serializer>(n: &f64, s: S) -> Result<S::Ok, S::Error> {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        s.serialize_i64(*n as i64)
    } else {
        s.serialize_f64(*n)
    }
}

/// Reads a list of strings, leaving out null entries.
pub fn strings<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let list = Option::<Vec<Option<String>>>::deserialize(d)?;
    Ok(list.unwrap_or_default().into_iter().flatten().collect())
}

/// Reads a whole number, however it's spelled: `30`, `30.0`, or null for 0.
pub fn int<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    optional_int(d).map(Option::unwrap_or_default)
}

fn optional_int<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        Int(i64),
        Float(f64),
    }
    match Option::<Number>::deserialize(d)? {
        None => Ok(None),
        Some(Number::Int(n)) => Ok(Some(n)),
        Some(Number::Float(f)) => Ok(Some(f as i64)),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicyConfig {
    /// How long an item is left alone after being moved, regardless of what its
    /// score says.
    #[serde(deserialize_with = "int")]
    pub cooldown_days: i64,
    /// Filters out items too small to be worth the risk of a move. Defaults to 1
    /// if unset - zero would let a stray near-zero-size item (e.g. one Coldarr
    /// otherwise fails to recognize as not yet downloaded) through the planner's
    /// size check unfiltered.
    #[serde(deserialize_with = "null_default", serialize_with = "number")]
    pub min_move_size_gb: f64,
    /// Keeps recently-added items on hot storage regardless of score.
    #[serde(deserialize_with = "int")]
    pub hot_grace_days: i64,

    #[serde(deserialize_with = "strings")]
    pub protected_tags: Vec<String>,
    #[serde(deserialize_with = "strings")]
    pub cold_ok_tags: Vec<String>,
    #[serde(deserialize_with = "strings")]
    pub never_move_tags: Vec<String>,

    #[serde(deserialize_with = "null_default")]
    pub protect_continuing_series: bool,

    #[serde(deserialize_with = "strings")]
    pub low_priority_quality_profiles: Vec<String>,

    /// The score (see [`crate::scoring`]) an item must reach before it is
    /// considered a cold candidate.
    #[serde(deserialize_with = "null_default", serialize_with = "number")]
    pub cold_score_threshold: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    #[serde(deserialize_with = "null_default")]
    pub path: String,
}

/// Where Coldarr's notifications can go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotificationService {
    #[default]
    Apprise,
    Discord,
    /// Any webhook that takes JSON, in a shape the operator writes.
    Custom,
}

impl NotificationService {
    pub const ALL: [NotificationService; 3] = [Self::Apprise, Self::Discord, Self::Custom];

    /// What its URL is stored under, among the apps' connections.
    pub fn app(self) -> &'static str {
        match self {
            Self::Apprise => "apprise",
            Self::Discord => "discord",
            Self::Custom => "custom",
        }
    }

    /// What the service is called where it's picked.
    pub fn title(self) -> &'static str {
        match self {
            Self::Apprise => "Apprise",
            Self::Discord => "Discord",
            Self::Custom => "Custom (JSON webhook)",
        }
    }

    /// What its URL is called.
    pub fn url_name(self) -> &'static str {
        match self {
            Self::Apprise => "Apprise URL",
            Self::Discord => "Discord webhook URL",
            Self::Custom => "Webhook URL",
        }
    }

    /// Where its notifications turn up.
    pub fn destination(self) -> &'static str {
        match self {
            Self::Apprise => "your Apprise endpoint",
            Self::Discord => "your Discord channel",
            Self::Custom => "your webhook",
        }
    }

    /// The service stored under `app`, if it's one's.
    pub fn of(app: &str) -> Option<NotificationService> {
        Self::ALL.into_iter().find(|service| service.app() == app)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Coldarr's notifications. The URL they're sent to is not here - each service's is
/// stored encrypted alongside the Radarr/Sonarr/Jellyfin connections in
/// [`crate::secrets`], with a custom webhook's headers, since a webhook URL can itself
/// function as a bearer credential.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// Where they go - one service at a time. Defaults to Apprise.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "NotificationService::is_default"
    )]
    pub service: NotificationService,
    /// Sends one additional notification per item (e.g. per moved file, per
    /// cold-storage path checked) alongside the summary every task always sends.
    /// Off by default to keep notifications low-noise.
    #[serde(deserialize_with = "null_default")]
    pub verbose: bool,
    /// Formats notification bodies with Markdown (bold labels, code-spans for
    /// paths/titles/errors) and tells Apprise to render the body as Markdown
    /// rather than plain text. Off by default since not every Apprise target
    /// renders Markdown. Discord always does, so this makes no difference there.
    #[serde(deserialize_with = "null_default")]
    pub markdown: bool,
    /// Restricts delivery to whatever Apprise notification target(s) are
    /// registered under this tag on the receiving end. Many Apprise API
    /// deployments route entirely by tag and fail a request that matches none -
    /// left blank, no tag is sent and Apprise's own default routing applies. Not
    /// sensitive (just a routing label), so unlike the Apprise URL itself, this
    /// lives in plain coldarr.yaml.
    #[serde(deserialize_with = "null_default")]
    pub tag: String,
    /// The JSON a custom webhook is sent, with placeholders for the notification - see
    /// [`crate::notify::DEFAULT_BODY`], which is used when this is blank.
    #[serde(
        deserialize_with = "null_default",
        serialize_with = "json_text",
        skip_serializing_if = "String::is_empty"
    )]
    pub custom_body: String,
}

/// Writes JSON with its dollar signs escaped. Otherwise a name like "$schema" would be
/// taken for an environment variable when the file is read back.
fn json_text<S: Serializer>(json: &str, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&json.replace('$', "\\u0024"))
}

/// The recurrence for Coldarr's schedulable tasks and the global weekly blackout
/// shared by them. All tasks default to disabled.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerConfig {
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub weekly_omit_days: Vec<Weekday>,
    #[serde(deserialize_with = "null_default")]
    pub run_plan: Schedule,
    /// Starts the companion Jellyfin plugin's recovery task once a scheduled plan
    /// has completely drained and every successful move has been resolved at its
    /// new Jellyfin path. It is a single post-plan action, not a per-item hook.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub start_userdata_restore_after_move: bool,
    #[serde(deserialize_with = "null_default")]
    pub rescan_cold: Schedule,
    #[serde(deserialize_with = "null_default")]
    pub refresh_links: Schedule,
    /// Refreshes [`crate::cutoffcache`] - which items have an unmet
    /// quality-profile cutoff - by calling Radarr/Sonarr's wanted/cutoff
    /// endpoint. Deliberately never done live on a Dashboard/Plan page view (see
    /// cutoffcache's docs for why), so scoring only actually keeps a cutoff-unmet
    /// item on hot storage once this has run at least once - enable it, or use
    /// its manual "Scan now" button, for that protection to take effect.
    #[serde(deserialize_with = "null_default")]
    pub scan_cutoffs: Schedule,
    /// Refreshes [`crate::orphans`] - folders sitting on a tier path that no
    /// service (Radarr, Sonarr, Jellyfin) still tracks - by walking every
    /// configured tier's paths on disk. Deliberately never done live on a page
    /// view (see orphans' docs for why); the Settings > Orphaned Storage page
    /// only ever shows the last scan's results.
    #[serde(deserialize_with = "null_default")]
    pub scan_orphans: Schedule,
    /// Moves settled downloads from the download drive to seed storage - the
    /// downloads counterpart of `run_plan`. Staggered after it by default: both
    /// hold the same apply lock, and a scheduled run that finds the lock taken
    /// simply tries again on the next tick.
    #[serde(deserialize_with = "null_default")]
    pub run_torrent_plan: Schedule,
    /// Refreshes [`crate::trackercache`] - which trackers each download announces
    /// to, one request per download not yet known - so seeding
    /// requirements can be worked out. Never done on a page view, for the same
    /// reason as `scan_cutoffs`.
    #[serde(deserialize_with = "null_default")]
    pub scan_trackers: Schedule,
    /// Reports or removes downloads whose seeding is done, according to
    /// torrents.removal - scanning trackers first. Staggered before
    /// `run_torrent_plan`, so a download that's done seeding on the download
    /// drive is removed rather than moved.
    #[serde(deserialize_with = "null_default")]
    pub expire_seeds: Schedule,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    #[serde(deserialize_with = "null_default")]
    pub oidc: OidcAuthConfig,
}

/// A media server Coldarr can keep up to date about moves, and read favorites from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaServer {
    #[default]
    Jellyfin,
    Plex,
}

impl MediaServer {
    pub const ALL: [MediaServer; 2] = [Self::Jellyfin, Self::Plex];

    /// The server's connection, among [`crate::conncheck::APPS`].
    pub fn app(self) -> &'static str {
        match self {
            Self::Jellyfin => "jellyfin",
            Self::Plex => "plex",
        }
    }

    /// The server's name, as its makers spell it.
    pub fn title(self) -> &'static str {
        match self {
            Self::Jellyfin => jellyfin::NAME,
            Self::Plex => plex::NAME,
        }
    }

    /// What makes a title a favorite there, as the reason it's kept on hot storage.
    pub fn favorite(self) -> &'static str {
        match self {
            Self::Jellyfin => "marked Favorite in Jellyfin",
            Self::Plex => "in Plex's Favorites collection",
        }
    }

    /// The server whose connection `app` is, if it's one's.
    pub fn of(app: &str) -> Option<MediaServer> {
        Self::ALL.into_iter().find(|server| server.app() == app)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A download client Coldarr can tier the downloads of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadClient {
    #[default]
    Qbittorrent,
    Deluge,
    Transmission,
}

impl DownloadClient {
    pub const ALL: [DownloadClient; 3] = [Self::Qbittorrent, Self::Deluge, Self::Transmission];

    /// The client's connection, among [`crate::conncheck::APPS`].
    pub fn app(self) -> &'static str {
        match self {
            Self::Qbittorrent => "qbittorrent",
            Self::Deluge => "deluge",
            Self::Transmission => "transmission",
        }
    }

    /// The client's name, as its makers spell it.
    pub fn title(self) -> &'static str {
        match self {
            Self::Qbittorrent => qbit::NAME,
            Self::Deluge => deluge::NAME,
            Self::Transmission => transmission::NAME,
        }
    }

    /// The client whose connection `app` is, if it's one's.
    pub fn of(app: &str) -> Option<DownloadClient> {
        Self::ALL.into_iter().find(|client| client.app() == app)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Download tiering: when Coldarr moves a finished download from the download drive to
/// seed storage, and which downloads it acts on at all. It does nothing until the download
/// client is connected and downloads tiers exist.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentsConfig {
    /// Which client the downloads are in - one at a time. Defaults to qBittorrent.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "DownloadClient::is_default"
    )]
    pub client: DownloadClient,
    /// How long a finished download stays on the download drive before it moves -
    /// time for Radarr/Sonarr/Lidarr to import it, and for anything else to
    /// finish reading it. Defaults to 3.
    #[serde(deserialize_with = "int")]
    pub settle_days: i64,
    /// The label a download is given once it has landed on seed storage - never
    /// before, so a move that fails part way never leaves a download labeled as
    /// archived while its data is still on the download drive. In qBittorrent it's the
    /// category. Defaults to "seed".
    #[serde(deserialize_with = "null_default")]
    pub seed_label: String,
    /// Lets Coldarr switch off qBittorrent's Automatic Torrent Management for a download
    /// it's about to move. A managed download's location follows its category, so
    /// qBittorrent would undo the move; without this, such downloads are held
    /// back and listed instead.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub allow_disabling_auto_tmm: bool,
    /// What Coldarr does with downloads carrying each of the client's labels -
    /// qBittorrent's categories and tags. One with no rule is left alone, so a label
    /// added next month is never acted on until someone decides it should be.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub labels: Vec<LabelRule>,
    /// How long downloads must seed before their trackers are satisfied - what
    /// eventually makes one removable.
    #[serde(deserialize_with = "null_default")]
    pub seeding: SeedingConfig,
    /// Whether Coldarr removes downloads whose seeding is done.
    #[serde(deserialize_with = "null_default")]
    pub removal: RemovalConfig,
}

text_enum! {
    /// How far Coldarr goes with downloads whose seeding is done.
    RemovalMode {
        /// The default: never removes anything.
        Off = "off",
        /// Lists what would be removed - on the Downloads page, and in a
        /// notification when the task runs - and removes nothing. A separate step
        /// from `Remove` on purpose: turning removal on should show what it would
        /// do before it does any of it.
        Report = "report",
        /// Removes them from the download client, with their files.
        Remove = "remove",
    }
}

impl Default for RemovalMode {
    fn default() -> Self {
        RemovalMode::Other(String::new())
    }
}

/// Whether, and how far, Coldarr removes downloads whose seeding is done.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemovalConfig {
    /// off (the default when unset), report, or remove.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "removal_mode_unset"
    )]
    pub mode: RemovalMode,
    /// Caps how many downloads one run removes: a mistaken rule should cost a
    /// handful of downloads and a notification, not the drive. Defaults to 25.
    #[serde(deserialize_with = "int", skip_serializing_if = "is_zero")]
    pub max_per_run: i64,
}

fn removal_mode_unset(mode: &RemovalMode) -> bool {
    mode.as_str().is_empty()
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl RemovalConfig {
    /// The mode, off when unset.
    pub fn effective_mode(&self) -> RemovalMode {
        if removal_mode_unset(&self.mode) {
            RemovalMode::Off
        } else {
            self.mode.clone()
        }
    }

    /// The most downloads one run removes, 25 when unset.
    pub fn limit(&self) -> usize {
        usize::try_from(self.max_per_run)
            .ok()
            .filter(|&n| n > 0)
            .unwrap_or(25)
    }
}

/// Each tracker's seeding requirement: a default for every tracker, and overrides
/// for particular ones.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeedingConfig {
    /// The requirement for any tracker without an override. 0 - the default -
    /// means forever: such downloads are never done, so an incomplete setup errs
    /// toward keeping things.
    #[serde(deserialize_with = "int")]
    pub min_seed_days: i64,
    /// Added to every requirement as a margin: Coldarr can't see a tracker's own
    /// count of seeding time, only an approximation of it (see
    /// [`crate::torrents`]). Defaults to 7; `None` means unset.
    #[serde(
        deserialize_with = "optional_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub grace_days: Option<i64>,
    /// Set the requirement for particular trackers.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub overrides: Vec<TrackerOverride>,
}

impl SeedingConfig {
    /// The grace period in days, 7 when unset.
    pub fn grace(&self) -> i64 {
        self.grace_days.unwrap_or(7)
    }
}

/// Sets one tracker's seeding requirement. `host` matches the tracker's own host
/// and any subdomain of it, so "example.org" covers "tracker.example.org" too;
/// the most specific override wins.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackerOverride {
    #[serde(deserialize_with = "null_default")]
    pub host: String,
    /// This tracker's requirement; 0 means forever.
    #[serde(deserialize_with = "int")]
    pub min_seed_days: i64,
}

impl TrackerOverride {
    pub fn covers(&self, host: &str) -> bool {
        host.strip_suffix(self.host.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    }
}

/// Reduces whatever someone typed or pasted - a bare host, or a whole announce
/// URL, passkey and all - to the lower-case host an override is keyed by. Nothing
/// past the host is ever kept.
pub fn normalize_tracker_host(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    let mut host = lower.as_str();
    if let Some((_, rest)) = host.split_once("://") {
        host = rest;
    }
    if let Some(end) = host.find(['/', '?', '#']) {
        host = &host[..end];
    }
    if let Some((_, rest)) = host.rsplit_once('@') {
        host = rest;
    }
    if !host.starts_with('[')
        && let Some((name, _)) = host.split_once(':')
    {
        host = name;
    }
    host.trim_matches('.').to_string()
}

text_enum! {
    /// What a label rule tells Coldarr to do.
    LabelAction {
        /// Downloads with this label move to seed storage once they've settled,
        /// and are Coldarr's to manage from then on.
        Move = "move",
        /// Downloads with this label are never touched, even if another of their
        /// labels says to move them. Their bytes still count toward each drive's
        /// usage.
        Ignore = "ignore",
    }
}

impl Default for LabelAction {
    fn default() -> Self {
        LabelAction::Other(String::new())
    }
}

/// The *arr apps a label can name as the one that imports its downloads.
pub const IMPORT_APPS: [&str; 3] = ["radarr", "sonarr", "lidarr"];

/// One category or tag and what Coldarr does with it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LabelRule {
    #[serde(deserialize_with = "null_default")]
    pub label: String,
    #[serde(deserialize_with = "null_default")]
    pub action: LabelAction,
    /// The app that imports downloads with this label - radarr, sonarr or lidarr.
    /// A download it hasn't imported yet stays on the download drive, since
    /// moving it would break the import. Empty for labels no *arr app imports
    /// (manual downloads, say), which move without asking anyone.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub imported_by: String,
}

impl TorrentsConfig {
    /// The rule for `label`, if there is one.
    pub fn rule(&self, label: &str) -> Option<&LabelRule> {
        self.labels.iter().find(|r| r.label == label)
    }

    /// Checks the download-tiering settings - invoked wherever config is loaded,
    /// and again before saving a change made through the web GUI.
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.settle_days >= 0,
            "torrents.settle_days must not be negative, got {}",
            self.settle_days
        );
        ensure!(
            self.seed_label.trim() == self.seed_label,
            "torrents.seed_label must not start or end with spaces, got {:?}",
            self.seed_label
        );
        // What each client won't take as a label, it says only once Coldarr gives it one.
        let allowed = |c: char| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-' | '.');
        ensure!(
            self.client != DownloadClient::Deluge || self.seed_label.chars().all(allowed),
            "torrents.seed_label: Deluge's labels can only have lower-case letters, digits, dots, dashes and underscores, got {:?}",
            self.seed_label
        );
        ensure!(
            self.client != DownloadClient::Transmission || !self.seed_label.contains(','),
            "torrents.seed_label: Transmission's labels can't have commas, got {:?}",
            self.seed_label
        );
        let mut seen = HashSet::new();
        for r in &self.labels {
            let label = &r.label;
            ensure!(
                !label.is_empty() && label.trim() == label,
                "torrents.labels: a label must be a non-empty name without surrounding spaces, got {label:?}"
            );
            ensure!(
                seen.insert(label),
                "torrents.labels: {label:?} is listed twice"
            );
            match &r.action {
                LabelAction::Move => {}
                LabelAction::Ignore => ensure!(
                    r.imported_by.is_empty(),
                    "torrents.labels: {label:?} is ignored, so nothing imports it - drop imported_by"
                ),
                LabelAction::Other(action) => bail!(
                    "torrents.labels: {label:?}: action must be \"move\" or \"ignore\", got {action:?}"
                ),
            }
            ensure!(
                r.imported_by.is_empty() || IMPORT_APPS.contains(&r.imported_by.as_str()),
                "torrents.labels: {label:?}: imported_by must be one of {}, got {:?}",
                IMPORT_APPS.join(", "),
                r.imported_by
            );
            ensure!(
                *label != self.seed_label
                    || (r.action == LabelAction::Move && r.imported_by.is_empty()),
                "torrents.labels: {label:?} is the seed label Coldarr gives downloads on seed storage, so it can only be a plain move label"
            );
        }
        self.seeding.validate()?;
        if let RemovalMode::Other(mode) = self.removal.effective_mode() {
            bail!("torrents.removal.mode must be \"off\", \"report\" or \"remove\", got {mode:?}");
        }
        ensure!(
            self.removal.max_per_run >= 0,
            "torrents.removal.max_per_run must not be negative, got {}",
            self.removal.max_per_run
        );
        Ok(())
    }
}

impl SeedingConfig {
    fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.min_seed_days >= 0,
            "torrents.seeding.min_seed_days must not be negative, got {}",
            self.min_seed_days
        );
        ensure!(
            self.grace() >= 0,
            "torrents.seeding.grace_days must not be negative, got {}",
            self.grace()
        );
        let mut seen = HashSet::new();
        for o in &self.overrides {
            let host = &o.host;
            ensure!(
                !host.is_empty() && normalize_tracker_host(host) == *host,
                "torrents.seeding.overrides: {host:?} isn't a tracker host - use just the host, like tracker.example.org"
            );
            ensure!(
                seen.insert(host),
                "torrents.seeding.overrides: {host:?} is listed twice"
            );
            ensure!(
                o.min_seed_days >= 0,
                "torrents.seeding.overrides: {host:?}: min_seed_days must not be negative, got {}",
                o.min_seed_days
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OidcAuthConfig {
    #[serde(deserialize_with = "null_default")]
    pub enabled: bool,
    #[serde(deserialize_with = "null_default")]
    pub issuer_url: String,
    #[serde(deserialize_with = "null_default")]
    pub client_id: String,
    #[serde(deserialize_with = "null_default")]
    pub redirect_url: String,
    #[serde(deserialize_with = "null_default")]
    pub required_group: String,
    #[serde(deserialize_with = "null_default")]
    pub groups_claim: String,
    #[serde(deserialize_with = "null_default")]
    pub token_auth_method: String,
    #[serde(deserialize_with = "null_default")]
    pub auto_login: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(deserialize_with = "null_default")]
    pub tiers: Vec<Tier>,
    #[serde(deserialize_with = "null_default")]
    pub policy: PolicyConfig,
    /// Which media server Coldarr works with - one at a time. Defaults to Jellyfin.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "MediaServer::is_default"
    )]
    pub media_server: MediaServer,
    #[serde(deserialize_with = "null_default")]
    pub torrents: TorrentsConfig,
    #[serde(deserialize_with = "null_default")]
    pub history: HistoryConfig,
    #[serde(deserialize_with = "null_default")]
    pub notifications: NotificationsConfig,
    #[serde(deserialize_with = "null_default")]
    pub scheduler: SchedulerConfig,
    #[serde(deserialize_with = "null_default")]
    pub auth: AuthConfig,
}

impl Config {
    /// Reads, parses, and strictly validates the config file at `path` - used by
    /// the report/plan/apply CLI commands, which should fail fast and clearly if
    /// the config isn't ready to plan against. Values may reference environment
    /// variables via `${VAR}`.
    pub fn load(path: &str) -> anyhow::Result<Config> {
        let cfg = Config::read(path)?;
        cfg.validate(true)
            .with_context(|| format!("invalid config {path}"))?;
        Ok(cfg)
    }

    /// Reads and parses the config file at `path` like [`Config::load`], but
    /// tolerates a missing file (returning an empty default config so a fresh
    /// /config volume can be configured for the first time through the web GUI)
    /// and does not require at least one hot and one cold tier to already exist -
    /// the GUI's job includes getting a new install to that state.
    pub fn load_for_server(path: &str) -> anyhow::Result<Config> {
        logf!(
            "config: using config file {} (resolved from {path:?})",
            fsutil::absolute(path)
        );
        if matches!(std::fs::metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            logf!("config: no config file found at {path} (fresh install, or none saved yet)");
            return Ok(Config::with_defaults());
        }
        let cfg = Config::read(path)?;
        cfg.validate(false)
            .with_context(|| format!("invalid config {path}"))?;
        logf!(
            "config: loaded {} tier(s) from {path}: [{}]",
            cfg.tiers.len(),
            cfg.tier_names()
        );
        Ok(cfg)
    }

    /// An empty config with every default filled in.
    pub fn with_defaults() -> Config {
        let mut cfg = Config::default();
        cfg.apply_defaults();
        cfg
    }

    pub fn validate(&self, require_hot_and_cold: bool) -> anyhow::Result<()> {
        validate_tiers(&self.tiers, require_hot_and_cold)?;
        self.scheduler.validate()?;
        self.torrents.validate()
    }

    fn read(path: &str) -> anyhow::Result<Config> {
        let raw = std::fs::read(path).with_context(|| format!("reading config {path}"))?;
        let raw = String::from_utf8(raw).with_context(|| format!("parsing config {path}"))?;
        let expanded = expand_env(&raw, env::get);
        Config::parse(&expanded).with_context(|| format!("parsing config {path}"))
    }

    fn parse(text: &str) -> anyhow::Result<Config> {
        let mut cfg: Config = serde_saphyr::from_str(text)?;
        cfg.apply_defaults();
        Ok(cfg)
    }

    /// Writes the config back to `path` as YAML, atomically, keeping a copy of
    /// whatever was there before as `path.bak` - a cheap recovery path if a save
    /// turns out to be wrong for any reason. Note this rewrites the whole file -
    /// hand-added comments will not survive a save made through the web GUI.
    pub fn save(&self, path: &str) -> anyhow::Result<()> {
        fsutil::create_parent(path)?;
        match std::fs::read(path) {
            Ok(existing) => fsutil::write_private(&format!("{path}.bak"), &existing)
                .with_context(|| format!("backing up {path}"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {path} to back it up")),
        }
        // Long paths stay on one line, for people who edit the file by hand.
        let layout = serde_saphyr::ser_options! { folded_wrap_chars: usize::MAX };
        let data = serde_saphyr::to_string_with_options(self, layout)?;
        fsutil::replace(path, data.as_bytes())?;
        logf!(
            "config: saved {} tier(s) to {}: [{}]",
            self.tiers.len(),
            fsutil::absolute(path),
            self.tier_names()
        );
        Ok(())
    }

    fn tier_names(&self) -> String {
        let names: Vec<&str> = self.tiers.iter().map(|t| t.name.as_str()).collect();
        names.join(" ")
    }

    fn apply_defaults(&mut self) {
        fn number(value: &mut f64, default: f64) {
            if *value == 0.0 {
                *value = default;
            }
        }
        fn days(value: &mut i64, default: i64) {
            if *value == 0 {
                *value = default;
            }
        }
        fn text(value: &mut String, default: &str) {
            if value.is_empty() {
                *value = default.to_string();
            }
        }
        /// Fills in cosmetic defaults for a not-yet-configured schedule, so its
        /// form has sane pre-filled values before an operator ever enables it. It
        /// never touches `enabled` - that stays false until someone explicitly
        /// turns the task on.
        fn schedule(s: &mut Schedule, at: &str) {
            if s.unit.as_str().is_empty() {
                s.unit = Unit::Daily;
            }
            days(&mut s.every, 1);
            text(&mut s.at, at);
        }

        days(&mut self.policy.cooldown_days, 30);
        days(&mut self.policy.hot_grace_days, 14);
        number(&mut self.policy.cold_score_threshold, 40.0);
        number(&mut self.policy.min_move_size_gb, 1.0);
        text(&mut self.history.path, "./coldarr-history.json");
        text(&mut self.auth.oidc.required_group, "coldarr");
        text(&mut self.auth.oidc.groups_claim, "groups");
        text(&mut self.auth.oidc.token_auth_method, "auto");
        days(&mut self.torrents.settle_days, 3);
        text(&mut self.torrents.seed_label, "seed");
        schedule(&mut self.scheduler.run_plan, "03:00");
        schedule(&mut self.scheduler.rescan_cold, "02:00");
        schedule(&mut self.scheduler.refresh_links, "01:00");
        schedule(&mut self.scheduler.scan_cutoffs, "00:30");
        schedule(&mut self.scheduler.scan_orphans, "00:45");
        schedule(&mut self.scheduler.run_torrent_plan, "04:30");
        schedule(&mut self.scheduler.scan_trackers, "04:00");
        schedule(&mut self.scheduler.expire_seeds, "04:15");
        for t in self.tiers.iter_mut().filter(|t| t.is_cold()) {
            number(&mut t.target_used_percent, t.max_used_percent);
        }
    }
}

impl SchedulerConfig {
    /// Checks the scheduler's global omit days and task schedules - invoked
    /// wherever config is loaded, and again before saving a schedule change
    /// through the web GUI, so a malformed every/at value never reaches
    /// coldarr.yaml.
    pub fn validate(&self) -> anyhow::Result<()> {
        scheduler::validate_omit_days(&self.weekly_omit_days)
            .context("scheduler.weekly_omit_days")?;
        for (name, schedule) in [
            ("run_plan", &self.run_plan),
            ("rescan_cold", &self.rescan_cold),
            ("refresh_links", &self.refresh_links),
            ("scan_cutoffs", &self.scan_cutoffs),
            ("scan_orphans", &self.scan_orphans),
            ("run_torrent_plan", &self.run_torrent_plan),
            ("scan_trackers", &self.scan_trackers),
            ("expire_seeds", &self.expire_seeds),
        ] {
            schedule
                .validate()
                .with_context(|| format!("scheduler.{name}"))?;
        }
        Ok(())
    }
}

/// Checks tiers for structural correctness (unique names, absolute
/// non-overlapping paths, valid domains/roles/media types/thresholds). If
/// `require_hot_and_cold` is true, it also requires at least one tier of each
/// role in every domain that has tiers at all - appropriate when about to build a
/// plan, not appropriate while a fresh install is still being configured one tier
/// at a time through the GUI. A domain nobody uses needs nothing: a library-only
/// config is as valid as ever.
pub fn validate_tiers(tiers: &[Tier], require_hot_and_cold: bool) -> anyhow::Result<()> {
    ensure!(
        !require_hot_and_cold || !tiers.is_empty(),
        "at least one tier must be configured"
    );

    // Each domain in use, and whether it has a hot and a cold tier. Ordered, so
    // the same config always reports the same problem first.
    let mut domains: BTreeMap<TierDomain, (bool, bool)> = BTreeMap::new();
    let mut names = HashSet::new();
    let mut owners: BTreeMap<&str, &str> = BTreeMap::new();

    for t in tiers {
        let name = &t.name;
        ensure!(!name.is_empty(), "tier missing name");
        ensure!(names.insert(name), "duplicate tier name {name:?}");

        let domain = t.effective_domain();
        if let TierDomain::Other(other) = &domain {
            bail!("tier {name:?}: domain must be \"library\" or \"downloads\", got {other:?}");
        }
        let (hot, cold) = domains.entry(domain).or_default();
        match &t.role {
            TierRole::Hot => *hot = true,
            TierRole::Cold => *cold = true,
            TierRole::Other(role) => {
                bail!("tier {name:?}: role must be \"hot\" or \"cold\", got {role:?}")
            }
        }

        ensure!(
            !t.paths.is_empty(),
            "tier {name:?}: must configure at least one path"
        );
        for p in &t.paths {
            ensure!(
                p.starts_with('/'),
                "tier {name:?}: path {p:?} must be absolute"
            );
            if let Some(owner) = owners.insert(p, name) {
                bail!("path {p:?} used by both tier {owner:?} and tier {name:?}");
            }
        }

        if t.is_downloads() {
            ensure!(
                t.media.is_empty(),
                "tier {name:?}: media_types only applies to library tiers - a downloads tier holds any torrent"
            );
        } else {
            ensure!(
                !t.media.is_empty(),
                "tier {name:?}: must configure at least one media type (movie, tv)"
            );
            for media in &t.media {
                if let MediaType::Other(other) = media {
                    bail!("tier {name:?}: unknown media type {other:?}");
                }
            }
            ensure!(
                !t.allow_deletes,
                "tier {name:?}: allow_deletes only applies to downloads tiers - Coldarr never deletes library files"
            );
        }

        // Hot storage has no target because it is runoff rather than a level
        // Coldarr actively steers toward. It does still have a hard ceiling for
        // reclaims: zero selects the built-in default, while a positive value
        // explicitly overrides it.
        let (target, max) = (t.target_used_percent, t.max_used_percent);
        if t.is_hot() {
            ensure!(
                max == 0.0 || valid_used_percent(max),
                "tier {name:?}: max_used_percent must be 0 (default) or in (0, 100], got {max}"
            );
        } else {
            ensure!(
                valid_used_percent(max),
                "tier {name:?}: max_used_percent must be in (0, 100], got {max}"
            );
            ensure!(
                valid_used_percent(target) && target <= max,
                "tier {name:?}: target_used_percent must be in (0, max_used_percent], got {target}"
            );
        }
    }

    if require_hot_and_cold {
        for (domain, (hot, cold)) in domains {
            ensure!(
                hot,
                "at least one {domain} tier with role \"hot\" is required"
            );
            ensure!(
                cold,
                "at least one {domain} tier with role \"cold\" is required"
            );
        }
    }
    Ok(())
}

fn valid_used_percent(v: f64) -> bool {
    v > 0.0 && v <= 100.0
}

/// Replaces `$name` and `${name}` with what `lookup` returns, as a shell would.
/// A `$` followed by anything else stays as it is, and a malformed `${` is
/// dropped.
fn expand_env(text: &str, lookup: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (name, used) = shell_name(after);
        if !name.is_empty() {
            out.push_str(&lookup(name));
        } else if used == 0 {
            out.push('$');
        }
        rest = &after[used..];
    }
    out.push_str(rest);
    out
}

/// The variable name at the start of `s`, just past a `$`, and how much of `s` it
/// takes up.
fn shell_name(s: &str) -> (&str, usize) {
    let special = |c: u8| {
        matches!(
            c,
            b'*' | b'#' | b'$' | b'@' | b'!' | b'?' | b'-' | b'0'..=b'9'
        )
    };
    let bytes = s.as_bytes();
    match bytes.first() {
        None => ("", 0),
        Some(b'{') => match s.find('}') {
            Some(1) => ("", 2),
            Some(end) => (&s[1..end], end + 1),
            None => ("", 1),
        },
        Some(&c) if special(c) => (&s[..1], 1),
        Some(_) => {
            let end = bytes
                .iter()
                .position(|c| !c.is_ascii_alphanumeric() && *c != b'_')
                .unwrap_or(bytes.len());
            (&s[..end], end)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIERS: &str = "\
tiers:
  - name: hot
    role: hot
    paths: [\"${COLDARR_TEST_HOT}\"]
    media_types: [movie, tv]
  - name: cold
    role: cold
    paths: [/mnt/cold]
    media_types: [movie, tv]
    max_used_percent: 95
";

    fn hot() -> Tier {
        Tier {
            name: "hot".into(),
            role: TierRole::Hot,
            paths: vec!["/hot".into()],
            media: vec![MediaType::Movie],
            ..Tier::default()
        }
    }

    fn cold() -> Tier {
        Tier {
            name: "cold".into(),
            role: TierRole::Cold,
            paths: vec!["/cold".into()],
            target_used_percent: 85.0,
            max_used_percent: 95.0,
            ..hot()
        }
    }

    fn ssd() -> Tier {
        Tier {
            name: "ssd".into(),
            domain: TierDomain::Downloads,
            paths: vec!["/downloads".into()],
            media: vec![],
            ..hot()
        }
    }

    fn seed() -> Tier {
        Tier {
            name: "seed".into(),
            domain: TierDomain::Downloads,
            paths: vec!["/seed".into()],
            media: vec![],
            ..cold()
        }
    }

    fn message<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
        format!("{:#}", result.unwrap_err())
    }

    fn file(body: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coldarr.yaml").display().to_string();
        std::fs::write(&path, body).unwrap();
        (dir, path)
    }

    #[test]
    fn defaults_leave_every_task_off() {
        let cfg = Config::with_defaults();
        let s = &cfg.scheduler;
        let mut slots = HashSet::new();
        for schedule in [
            &s.run_plan,
            &s.rescan_cold,
            &s.refresh_links,
            &s.scan_cutoffs,
            &s.scan_orphans,
            &s.run_torrent_plan,
            &s.scan_trackers,
            &s.expire_seeds,
        ] {
            assert!(!schedule.enabled);
            assert_eq!((&schedule.unit, schedule.every), (&Unit::Daily, 1));
            assert!(slots.insert(schedule.at.clone()), "staggered");
        }
        assert_eq!(cfg.policy.cooldown_days, 30);
        assert_eq!(cfg.policy.hot_grace_days, 14);
        assert_eq!(cfg.policy.cold_score_threshold, 40.0);
        assert_eq!(cfg.policy.min_move_size_gb, 1.0);
        assert_eq!(cfg.history.path, "./coldarr-history.json");
        let oidc = &cfg.auth.oidc;
        assert_eq!(oidc.required_group, "coldarr");
        assert_eq!(oidc.groups_claim, "groups");
        assert_eq!(oidc.token_auth_method, "auto");
        assert_eq!(cfg.torrents.settle_days, 3);
        assert_eq!(cfg.torrents.seed_label, "seed");
        assert!(!cfg.torrents.allow_disabling_auto_tmm && cfg.torrents.labels.is_empty());
        cfg.validate(false).unwrap();
    }

    #[test]
    fn explicit_values_win_over_defaults() {
        let cfg = Config::parse(
            "policy: {min_move_size_gb: 5, cooldown_days: 7.0}\n\
             scheduler: {run_plan: {enabled: yes, unit: hourly, every: 6}}\n\
             torrents: {settle_days: 9, seed_label: archive}\n",
        )
        .unwrap();
        assert_eq!(cfg.policy.min_move_size_gb, 5.0);
        assert_eq!(cfg.policy.cooldown_days, 7);
        let plan = &cfg.scheduler.run_plan;
        assert_eq!(
            (plan.enabled, &plan.unit, plan.every),
            (true, &Unit::Hourly, 6)
        );
        assert_eq!(cfg.torrents.settle_days, 9);
        assert_eq!(cfg.torrents.seed_label, "archive");
    }

    #[test]
    fn accepts_what_people_write_by_hand() {
        // Empty keys, numbers where text belongs, clock times without quotes,
        // unknown keys, anchors: all loaded before, so all still must.
        let cfg = Config::parse(
            "tiers:\n\
             policy:\n  protected_tags:\n  cold_ok_tags: [4k, 2160, null]\n  cooldown_days:\n\
             notifications: {tag: 123, verbose: on}\n\
             scheduler:\n  run_plan: &daily {enabled: true, at: 03:00}\n  rescan_cold:\n    <<: *daily\n    at: 05:10\n  scan_orphans:\n\
             torrents: {seeding: {grace_days: }}\n\
             auth:\nsomething_new: 1\n",
        )
        .unwrap();
        assert!(cfg.tiers.is_empty() && cfg.policy.protected_tags.is_empty());
        assert_eq!(cfg.policy.cold_ok_tags, ["4k", "2160"]);
        assert_eq!(cfg.policy.cooldown_days, 30);
        assert_eq!(cfg.notifications.tag, "123");
        assert!(cfg.notifications.verbose);
        assert_eq!(cfg.scheduler.run_plan.at, "03:00");
        assert!(cfg.scheduler.rescan_cold.enabled);
        assert_eq!(cfg.scheduler.rescan_cold.at, "05:10");
        assert_eq!(cfg.torrents.seeding.grace(), 7);
        assert!(Config::parse("policy: {cooldown_days: .inf}").is_err());
        assert_eq!(Config::parse("").unwrap(), Config::with_defaults());
    }

    #[test]
    fn notification_settings() {
        let cfg = Config::parse("notifications: {service: , tag: a}").unwrap();
        assert_eq!(cfg.notifications.service, NotificationService::Apprise);
        assert!(Config::parse("notifications: {service: pigeon}").is_err());

        let (_dir, path) = file("notifications: {service: discord}");
        let mut cfg = Config::load_for_server(&path).unwrap();
        assert_eq!(cfg.notifications.service, NotificationService::Discord);
        cfg.notifications.service = NotificationService::Custom;
        let body = "{\n  \"$schema\": \"${x}\",\n\n  \"a\": \"{{title}}: #1 \\\"b\\\"\"\n}";
        cfg.notifications.custom_body = body.into();
        cfg.save(&path).unwrap();
        let loaded = Config::load_for_server(&path).unwrap().notifications;
        assert_eq!(loaded.service, NotificationService::Custom);
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(json(&loaded.custom_body), json(body));

        // Left alone, neither is written down.
        Config::with_defaults().save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("service:") && !text.contains("custom_body:"));
    }

    #[test]
    fn the_example_config_loads() {
        let cfg = Config::load("coldarr.example.yaml").unwrap();
        assert!(cfg.tiers.len() >= 2);
    }

    #[test]
    fn load_expands_the_environment_and_fills_in_targets() {
        env::testing::set("COLDARR_TEST_HOT", "/mnt/hot");
        let (_dir, path) = file(TIERS);
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.tiers[0].paths, ["/mnt/hot"]);
        assert_eq!(cfg.tiers[1].target_used_percent, 95.0);
    }

    #[test]
    fn only_planning_needs_hot_and_cold() {
        let (_dir, path) =
            file("tiers:\n  - {name: hot, role: hot, paths: [/hot], media_types: [movie]}\n");
        assert!(message(Config::load(&path)).contains("role \"cold\" is required"));
        assert_eq!(Config::load_for_server(&path).unwrap().tiers.len(), 1);
    }

    #[test]
    fn broken_files_are_refused() {
        assert!(message(Config::load("/no/such/coldarr.yaml")).starts_with("reading config"));
        for (body, want) in [
            ("tiers: [unclosed", "parsing config"),
            ("tiers: 5", "parsing config"),
            ("policy: {cooldown_days: soon}", "parsing config"),
            (
                "tiers:\n  - {name: a, role: hot, paths: [/a], media_types: [movie]}\n  - {name: a, role: hot, paths: [/b], media_types: [movie]}\n",
                "duplicate tier name \"a\"",
            ),
            (
                "scheduler:\n  weekly_omit_days: [funday]\n",
                "scheduler.weekly_omit_days",
            ),
            (
                "torrents:\n  labels: [{label: x, action: keep}]\n",
                "torrents.labels: \"x\"",
            ),
        ] {
            let (_dir, path) = file(body);
            let err = message(Config::load_for_server(&path));
            assert!(err.contains(want), "{err}");
        }
        let (_dir, path) = file("");
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(message(Config::load(&path)).starts_with("parsing config"));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(message(Config::load_for_server(&path)).starts_with("reading config"));
    }

    #[test]
    fn a_missing_file_is_a_fresh_install() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coldarr.yaml").display().to_string();
        assert_eq!(
            Config::load_for_server(&path).unwrap(),
            Config::with_defaults()
        );
    }

    #[test]
    fn save_round_trips_and_keeps_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/coldarr.yaml").display().to_string();
        let mut cfg = Config::with_defaults();
        cfg.tiers = vec![hot(), cold(), ssd(), seed()];
        cfg.tiers[0].name = "yes: #1 'odd' \"name\"".into();
        let long = format!("/mnt/{} (2024)", "a long name ".repeat(20));
        cfg.tiers[1].paths = vec![long.clone()];
        (
            cfg.tiers[1].target_used_percent,
            cfg.tiers[1].max_used_percent,
        ) = (80.0, 90.5);
        cfg.notifications.tag = "null".into();
        cfg.scheduler.weekly_omit_days = vec![Weekday::Sunday];
        cfg.torrents.labels = vec![LabelRule {
            label: "123".into(),
            action: LabelAction::Move,
            imported_by: "radarr".into(),
        }];
        cfg.torrents.seeding.grace_days = Some(0);
        cfg.torrents.removal.mode = RemovalMode::Report;
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), cfg);

        let first = std::fs::read_to_string(&path).unwrap();
        assert_eq!(first.matches("domain:").count(), 2, "{first}");
        for written in [
            &format!("- {long}\n"),
            "target_used_percent: 80\n",
            "max_used_percent: 90.5\n",
        ] {
            assert!(first.contains(written), "no {written} in {first}");
        }
        cfg.tiers.pop();
        cfg.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("{path}.bak")).unwrap(),
            first
        );
    }

    #[test]
    fn a_failed_save_leaves_the_config_alone() {
        for (blocked, want) in [(".bak", "backing up"), (".tmp", "writing")] {
            let (_dir, path) = file("history: {path: x}\n");
            std::fs::create_dir(format!("{path}{blocked}")).unwrap();
            assert!(message(Config::default().save(&path)).contains(want));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "history: {path: x}\n"
            );
        }
        let (_dir, path) = file("x");
        assert!(
            message(Config::default().save(&format!("{path}/coldarr.yaml"))).contains("creating")
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(message(Config::default().save(&path)).contains("to back it up"));
    }

    #[test]
    fn hot_ceiling_is_optional_but_never_nonsense() {
        for (max, ok) in [
            (0.0, true),
            (90.0, true),
            (100.0, true),
            (-1.0, false),
            (100.1, false),
            (f64::NAN, false),
            (f64::INFINITY, false),
            (f64::NEG_INFINITY, false),
        ] {
            let tier = Tier {
                max_used_percent: max,
                ..hot()
            };
            assert_eq!(validate_tiers(&[tier], false).is_ok(), ok, "{max}");
        }
        for bad in [f64::NAN, f64::INFINITY, 0.0] {
            let max = Tier {
                max_used_percent: bad,
                ..cold()
            };
            assert!(message(validate_tiers(&[max], false)).contains("max_used_percent"));
            let target = Tier {
                target_used_percent: bad,
                ..cold()
            };
            assert!(message(validate_tiers(&[target], false)).contains("target_used_percent"));
        }
    }

    #[test]
    fn tier_structure_errors() {
        type Edit = fn(&mut Tier);
        let edited = |mut t: Tier, edit: Edit| {
            edit(&mut t);
            t
        };
        let cases: Vec<(Vec<Tier>, &str)> = vec![
            (vec![], "at least one tier must be configured"),
            (vec![edited(hot(), |t| t.name.clear())], "tier missing name"),
            (
                vec![hot(), edited(hot(), |t| t.paths = vec!["/2".into()])],
                "duplicate tier name \"hot\"",
            ),
            (
                vec![edited(hot(), |t| t.role = "warm".into())],
                "got \"warm\"",
            ),
            (
                vec![edited(hot(), |t| t.paths.clear())],
                "at least one path",
            ),
            (
                vec![edited(hot(), |t| t.paths = vec!["media/hot".into()])],
                "path \"media/hot\" must be absolute",
            ),
            (
                vec![hot(), edited(cold(), |t| t.paths = vec!["/hot".into()])],
                "path \"/hot\" used by both tier \"hot\" and tier \"cold\"",
            ),
            (
                vec![edited(hot(), |t| t.media.clear())],
                "at least one media type",
            ),
            (
                vec![edited(hot(), |t| t.media = vec!["music".into()])],
                "unknown media type \"music\"",
            ),
            (
                vec![edited(cold(), |t| t.target_used_percent = 96.0)],
                "target_used_percent",
            ),
            (vec![cold()], "role \"hot\" is required"),
            (vec![hot()], "role \"cold\" is required"),
            (
                vec![edited(ssd(), |t| t.media = vec![MediaType::Tv])],
                "media_types only applies to library tiers",
            ),
            (
                vec![edited(hot(), |t| t.allow_deletes = true)],
                "never deletes library files",
            ),
            (
                vec![edited(hot(), |t| t.domain = "music".into())],
                "domain must be \"library\" or \"downloads\", got \"music\"",
            ),
            (
                vec![hot(), cold(), ssd()],
                "at least one downloads tier with role \"cold\"",
            ),
            (
                vec![seed()],
                "at least one downloads tier with role \"hot\"",
            ),
        ];
        for (tiers, want) in cases {
            let err = message(validate_tiers(&tiers, true));
            assert!(err.contains(want), "{err}");
        }
        validate_tiers(&[], false).unwrap();
        validate_tiers(&[seed()], false).unwrap();
        validate_tiers(&[ssd(), seed()], true).unwrap();
        validate_tiers(
            &[
                hot(),
                cold(),
                ssd(),
                edited(seed(), |t| t.allow_deletes = true),
            ],
            true,
        )
        .unwrap();
        validate_tiers(
            &[edited(hot(), |t| t.domain = TierDomain::Library), cold()],
            true,
        )
        .unwrap();
    }

    fn torrents() -> TorrentsConfig {
        let rule = |label: &str, action, by: &str| LabelRule {
            label: label.into(),
            action,
            imported_by: by.into(),
        };
        TorrentsConfig {
            settle_days: 3,
            seed_label: "seed".into(),
            labels: vec![
                rule("movies", LabelAction::Move, "radarr"),
                rule("manual", LabelAction::Move, ""),
                rule("keep", LabelAction::Ignore, ""),
                rule("seed", LabelAction::Move, ""),
            ],
            seeding: SeedingConfig {
                min_seed_days: 14,
                grace_days: None,
                overrides: vec![
                    TrackerOverride {
                        host: "tracker.example.org".into(),
                        min_seed_days: 30,
                    },
                    TrackerOverride {
                        host: "example.net".into(),
                        min_seed_days: 0,
                    },
                ],
            },
            ..TorrentsConfig::default()
        }
    }

    #[test]
    fn the_download_client_is_qbittorrent_unless_it_says() {
        let client = |text: &str| {
            let cfg = Config::parse(&format!("torrents: {{{text}}}\n"))?;
            cfg.validate(false)?;
            anyhow::Ok(cfg.torrents.client)
        };
        for text in ["", "client:", "client: qbittorrent"] {
            assert_eq!(client(text).unwrap(), DownloadClient::Qbittorrent, "{text}");
        }
        for wanted in DownloadClient::ALL {
            let text = format!("client: {}", wanted.app());
            assert_eq!(client(&text).unwrap(), wanted);
            assert_eq!(DownloadClient::of(wanted.app()), Some(wanted));
        }
        let err = format!("{:#}", client("client: utorrent").unwrap_err());
        assert!(
            err.contains("utorrent") && err.contains("transmission"),
            "{err}"
        );

        // It's only written down when it isn't the default.
        let written = |client| {
            let mut cfg = Config::with_defaults();
            cfg.torrents.client = client;
            serde_saphyr::to_string(&cfg).unwrap()
        };
        assert!(!written(DownloadClient::Qbittorrent).contains("client:"));
        assert!(written(DownloadClient::Transmission).contains("client: transmission"));
    }

    #[test]
    fn the_media_server_is_jellyfin_unless_it_says() {
        let server = |text: &str| Config::parse(text).map(|cfg| cfg.media_server);
        for text in ["tiers: []", "media_server:", "media_server: jellyfin"] {
            assert_eq!(server(text).unwrap(), MediaServer::Jellyfin, "{text}");
        }
        for wanted in MediaServer::ALL {
            let text = format!("media_server: {}", wanted.app());
            assert_eq!(server(&text).unwrap(), wanted);
            assert_eq!(MediaServer::of(wanted.app()), Some(wanted));
        }
        let err = format!("{:#}", server("media_server: emby").unwrap_err());
        assert!(err.contains("emby") && err.contains("plex"), "{err}");

        // It's only written down when it isn't the default.
        let written = |media_server| {
            let cfg = Config {
                media_server,
                ..Config::with_defaults()
            };
            serde_saphyr::to_string(&cfg).unwrap()
        };
        assert!(!written(MediaServer::Jellyfin).contains("media_server"));
        assert!(written(MediaServer::Plex).contains("media_server: plex"));
    }

    #[test]
    fn torrent_settings() {
        let ok = torrents();
        ok.validate().unwrap();
        assert_eq!(ok.rule("movies").unwrap().imported_by, "radarr");
        assert!(ok.rule("unknown").is_none());

        type Edit = fn(&mut TorrentsConfig);
        let cases: Vec<(Edit, &str)> = vec![
            (|c| c.settle_days = -1, "settle_days must not be negative"),
            (
                |c| c.seed_label = " seed".into(),
                "seed_label must not start or end with spaces",
            ),
            (
                |c| (c.client, c.seed_label) = (DownloadClient::Deluge, "Seed".into()),
                "Deluge's labels can only have lower-case letters",
            ),
            (
                |c| (c.client, c.seed_label) = (DownloadClient::Transmission, "a,b".into()),
                "Transmission's labels can't have commas",
            ),
            (|c| c.labels[0].label.clear(), "non-empty name"),
            (
                |c| c.labels[1].label = "movies".into(),
                "\"movies\" is listed twice",
            ),
            (
                |c| c.labels[0].action = "keep".into(),
                "action must be \"move\" or \"ignore\"",
            ),
            (
                |c| c.labels[2].imported_by = "radarr".into(),
                "drop imported_by",
            ),
            (
                |c| c.labels[0].imported_by = "readarr".into(),
                "imported_by must be one of radarr, sonarr, lidarr",
            ),
            (|c| c.labels[3].action = LabelAction::Ignore, "seed label"),
            (|c| c.labels[3].imported_by = "sonarr".into(), "seed label"),
            (|c| c.removal.mode = "purge".into(), "removal.mode must be"),
            (
                |c| c.removal.max_per_run = -1,
                "max_per_run must not be negative",
            ),
            (
                |c| c.seeding.min_seed_days = -1,
                "min_seed_days must not be negative",
            ),
            (
                |c| c.seeding.grace_days = Some(-1),
                "grace_days must not be negative",
            ),
            (
                |c| c.seeding.overrides[0].host = "https://tracker.example.org/announce".into(),
                "isn't a tracker host",
            ),
            (
                |c| c.seeding.overrides[0].host = "Tracker.example.org".into(),
                "isn't a tracker host",
            ),
            (
                |c| c.seeding.overrides[0].host.clear(),
                "isn't a tracker host",
            ),
            (
                |c| c.seeding.overrides[1].host = "tracker.example.org".into(),
                "listed twice",
            ),
            (
                |c| c.seeding.overrides[0].min_seed_days = -2,
                "must not be negative, got -2",
            ),
        ];
        for (edit, want) in cases {
            let mut cfg = torrents();
            edit(&mut cfg);
            let err = message(cfg.validate());
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn removal_defaults_to_off_and_a_small_cap() {
        let unset = RemovalConfig::default();
        assert_eq!(
            (unset.effective_mode(), unset.limit()),
            (RemovalMode::Off, 25)
        );
        let set = RemovalConfig {
            mode: RemovalMode::Remove,
            max_per_run: 5,
        };
        assert_eq!(
            (set.effective_mode(), set.limit()),
            (RemovalMode::Remove, 5)
        );
    }

    #[test]
    fn tracker_hosts_lose_everything_but_the_host() {
        for (raw, want) in [
            ("tracker.example.org", "tracker.example.org"),
            (" Tracker.Example.org. ", "tracker.example.org"),
            (
                "https://tracker.example.org:443/PASSKEY/announce?x=1",
                "tracker.example.org",
            ),
            (
                "udp://user:pw@tracker.example.org:6969",
                "tracker.example.org",
            ),
            ("[::1]:80", "[::1]:80"),
            ("example.org#frag", "example.org"),
            ("", ""),
        ] {
            assert_eq!(normalize_tracker_host(raw), want, "{raw}");
        }
    }

    #[test]
    fn scheduler_errors_name_the_task() {
        for task in [
            "run_plan",
            "rescan_cold",
            "refresh_links",
            "scan_cutoffs",
            "scan_orphans",
            "run_torrent_plan",
            "scan_trackers",
            "expire_seeds",
        ] {
            let cfg = Config::parse(&format!(
                "scheduler: {{{task}: {{enabled: true, every: -1}}}}"
            ));
            let err = message(cfg.unwrap().scheduler.validate());
            assert!(err.starts_with(&format!("scheduler.{task}: ")), "{err}");
        }
    }

    #[test]
    fn expands_like_a_shell() {
        let lookup = |name: &str| format!("<{name}>");
        for (raw, want) in [
            ("a$HOME/b", "a<HOME>/b"),
            ("${A_1}x", "<A_1>x"),
            ("cost: 5$", "cost: 5$"),
            ("$ x", "$ x"),
            ("$$ $1x", "<$> <1>x"),
            ("${}y", "y"),
            ("${open", "open"),
            ("é$Bé", "é<B>é"),
        ] {
            assert_eq!(expand_env(raw, lookup), want, "{raw}");
        }
    }
}
