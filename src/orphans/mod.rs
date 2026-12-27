//! Finds folders sitting on a configured tier path that no longer correspond to
//! anything Radarr, Sonarr, Lidarr, Jellyfin or qBittorrent still tracks - a movie
//! deleted from Radarr whose folder was never cleaned up, a failed or partial
//! import, a leftover from a prior reorganization, a download removed from
//! qBittorrent without its files. "Known" means known to any configured service,
//! not just the two *arr apps: a Jellyfin library can legitimately hold content
//! (home videos, directly-added media) that never touches Radarr/Sonarr, so that
//! alone doesn't make it an orphan.
//!
//! Download folders (downloads tiers) are compared against qBittorrent entry by
//! entry, loose files included, since a single-file download is a file sitting
//! directly in the folder. They're the one place Coldarr can delete what it finds,
//! and only when someone asks it to, for a tier marked as not read-only (see
//! [`Store::delete_download`]).
//!
//! The scan walks every configured tier's paths on disk, which can be slow on a
//! large or slow (archival, near-full) cold tier - exactly the kind of call that
//! must never run live on a page view (see [`crate::cutoffcache`] for the outage
//! that taught this lesson). It's refreshed only via the "Scan for Orphaned
//! Storage" scheduled task or its manual "Scan now" button, never from a GET
//! request.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::arrapi::{LidarrClient, RadarrClient, SonarrClient};
use crate::config::null_default;
use crate::diskusage;
use crate::fsutil;
use crate::jellyfin;
use crate::model::{Tier, TierDomain, TierRole};
use crate::paths;
use crate::qbit;
use crate::store::FileStore;
use crate::time::Time;

/// One folder found on a tier path that doesn't correspond to anything any
/// configured service still tracks.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Candidate {
    pub path: String,
    pub tier_name: String,
    pub tier_role: TierRole,
    pub size_bytes: u64,
    /// Which kind of tier it was found on - unset, meaning library, in a cache
    /// written before downloads tiers existed.
    #[serde(skip_serializing_if = "TierDomain::is_unset")]
    pub domain: TierDomain,
    /// Marks a loose file rather than a folder - only ever found in a download
    /// folder.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub file: bool,
}

impl Candidate {
    /// Whether it's in a download folder.
    pub fn is_downloads(&self) -> bool {
        self.domain == TierDomain::Downloads
    }
}

/// A point-in-time result of the last scan.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    #[serde(deserialize_with = "null_default")]
    pub candidates: Vec<Candidate>,
    /// Zero until a scan has succeeded at least once - which tells "never scanned"
    /// from "scanned, and found nothing."
    pub scanned_at: Time,
    /// Per tier path, whether a write-probe succeeded as of `scanned_at`, and why
    /// not if it didn't - used to grey out deletion for a path rather than let an
    /// operator click Delete and hit a raw error. Not a substitute for re-probing
    /// immediately before an actual delete, since a scan can be hours old.
    #[serde(deserialize_with = "null_default")]
    pub tier_writable: BTreeMap<String, bool>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub tier_write_error: BTreeMap<String, String>,
    /// Any configured tier path that was skipped entirely (e.g. failed its
    /// existence/mount check), mirroring the planner's own "skip, don't assume"
    /// treatment of an unusable path.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub warnings: Vec<String>,
}

/// The services whose content counts as known. `None` for an app that isn't
/// configured.
#[derive(Default)]
pub struct Sources {
    pub radarr: Option<Arc<RadarrClient>>,
    pub sonarr: Option<Arc<SonarrClient>>,
    pub lidarr: Option<Arc<LidarrClient>>,
    pub jellyfin: Option<Arc<jellyfin::Client>>,
    pub qbit: Option<Arc<qbit::Client>>,
}

/// The last scan, kept in a file.
#[derive(Debug)]
pub struct Store(FileStore<Snapshot>);

impl Store {
    pub fn load(path: &str) -> anyhow::Result<Store> {
        FileStore::load(path, "orphan scan cache").map(Store)
    }

    pub fn get(&self) -> Arc<Snapshot> {
        self.0.get()
    }

    /// Walks every configured tier's paths and reports every folder that doesn't
    /// correspond to a path any configured service still tracks - and, in download
    /// folders, every loose file too. Download folders are skipped, with a warning,
    /// when qBittorrent isn't connected: nothing else accounts for downloads, so
    /// every one of them would look orphaned. A tier path failing its
    /// existence/mount check is recorded as a warning and skipped, not an error; any
    /// other failure (a service unreachable, a directory unreadable partway through
    /// a walk) fails the whole refresh and leaves the stored snapshot unchanged,
    /// matching the other caches' all-or-nothing behavior.
    pub fn refresh(&self, sources: &Sources, tiers: &[Tier]) -> anyhow::Result<()> {
        let known = known_paths(sources)?;
        let ancestors = ancestor_dirs(&known);
        let mut next = Snapshot {
            scanned_at: Time::now(),
            ..Snapshot::default()
        };

        for tier in tiers {
            for path in &tier.paths {
                if tier.is_downloads() && sources.qbit.is_none() {
                    next.warnings.push(format!(
                        "skipping {path}: qBittorrent isn't connected, so there's nothing to tell its downloads from orphans"
                    ));
                    continue;
                }
                if let Err(err) = diskusage::check_path(path, tier.require_mount) {
                    next.warnings.push(format!("skipping {path}: {err:#}"));
                    continue;
                }
                let mut scan = Scan {
                    tier,
                    known: &known,
                    ancestors: &ancestors,
                    found: &mut next.candidates,
                };
                scan.walk(Path::new(&paths::clean(path)))
                    .with_context(|| format!("scanning {path}"))?;

                // A downloads tier marked read-only is never written to, not even to
                // test it - nothing will be deleted from it anyway.
                if tier.is_downloads() && !tier.allow_deletes {
                    continue;
                }
                let probe = probe_writable(path, |marker| fs::remove_file(marker));
                next.tier_writable.insert(path.clone(), probe.is_ok());
                if let Err(err) = probe {
                    next.tier_write_error.insert(path.clone(), err.to_string());
                }
            }
        }
        self.0.update(|snapshot| *snapshot = next)
    }

    /// Deletes one entry the last scan found in a download folder - the only thing
    /// Coldarr ever deletes from disk itself - and drops it from the snapshot. Every
    /// guard is re-checked against the present, since a scan can be hours old:
    ///
    ///   - `requested` must be exactly an entry the last scan listed in a download
    ///     folder, and from then on only the scan's own copy of the path is used -
    ///     never the one from the form;
    ///   - its tier must still be a downloads tier marked as not read-only, with the
    ///     path strictly inside one of its paths;
    ///   - that tier path must pass its storage check, so nothing is deleted from an
    ///     empty mountpoint left by a missing drive (or worse, from whatever is
    ///     mounted there instead);
    ///   - and, asked afresh, no configured service may know the path, or anything
    ///     inside it - a download added since the scan may be using it.
    pub fn delete_download(
        &self,
        requested: &str,
        sources: &Sources,
        tiers: &[Tier],
    ) -> anyhow::Result<Candidate> {
        ensure!(
            sources.qbit.is_some(),
            "qBittorrent isn't connected, so there's no telling what in its download folders is orphaned"
        );
        let requested = paths::clean(requested);
        let snapshot = self.get();
        let found = snapshot
            .candidates
            .iter()
            .find(|c| c.is_downloads() && c.path == requested)
            .ok_or_else(|| {
                anyhow!("{requested} isn't on the list from the last scan of the download folders - scan again")
            })?;
        let path = &found.path;

        let tier = tiers
            .iter()
            .find(|t| t.name == found.tier_name)
            .filter(|t| t.is_downloads())
            .ok_or_else(|| anyhow!("the tier {path} was found in is no longer a downloads tier"))?;
        ensure!(
            tier.allow_deletes,
            "tier {:?} is read-only - mark it as not read-only under Settings > Storage tiers to delete from it",
            tier.name
        );
        let contains = |outer: &str, path: &str| paths::inside(outer, path).is_some();
        let root = tier
            .paths
            .iter()
            .map(|p| paths::clean(p))
            .find(|root| root != path && contains(root, path))
            .ok_or_else(|| anyhow!("{path} isn't inside any of tier {:?}'s paths", tier.name))?;
        diskusage::check_path(&root, tier.require_mount)
            .with_context(|| format!("refusing to delete from {root}"))?;

        let known =
            known_paths(sources).with_context(|| format!("checking {path} is still orphaned"))?;
        if let Some(user) = known
            .iter()
            .find(|k| contains(path, k) || contains(k, path))
        {
            bail!("{path} is in use now ({user}) - nothing was deleted");
        }
        let info = fs::symlink_metadata(path).with_context(|| format!("checking {path}"))?;
        let deleted = if info.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        deleted.with_context(|| format!("deleting {path}"))?;

        self.0
            .update(|s| s.candidates.retain(|c| c.path != *path))?;
        Ok(found.clone())
    }
}

/// The cleaned path of every item any configured service currently tracks.
/// Radarr/Sonarr's plain movie/series list (not /wanted/cutoff) is the same fast call
/// Dashboard/Plan already make every load - only the filesystem walk is the expensive
/// part this module exists to keep off the request path.
fn known_paths(sources: &Sources) -> anyhow::Result<HashSet<String>> {
    let mut known: Vec<String> = Vec::new();
    if let Some(radarr) = &sources.radarr {
        let movies = radarr.fetch_movies().context("fetching radarr movies")?;
        known.extend(movies.into_iter().map(|m| m.path));
    }
    if let Some(sonarr) = &sources.sonarr {
        let series = sonarr.fetch_series().context("fetching sonarr series")?;
        known.extend(series.into_iter().map(|s| s.path));
    }
    if let Some(jellyfin) = &sources.jellyfin {
        let ids = jellyfin
            .library_item_ids()
            .context("fetching jellyfin library item paths")?;
        known.extend(ids.into_keys());
    }
    if let Some(lidarr) = &sources.lidarr {
        known.extend(lidarr.artist_paths().context("fetching lidarr artists")?);
    }
    if let Some(qbit) = &sources.qbit {
        known.extend(download_paths(qbit)?);
    }
    Ok(known.iter().map(|path| paths::clean(path)).collect())
}

/// What every qBittorrent download occupies: its content path - the root folder of a
/// multi-file download, or the file of a single-file one. A download saved with no
/// folder of its own (qBittorrent's "Don't create subfolder" layout) reports its save
/// folder as its content, which would claim everything else in that folder too, so
/// for those the top-level entries of its actual files count instead.
fn download_paths(qbit: &qbit::Client) -> anyhow::Result<Vec<String>> {
    let list = qbit.torrents().context("fetching qbittorrent downloads")?;
    let mut occupied = Vec::new();
    for t in list {
        if t.content_path.is_empty() {
            continue;
        }
        let save = paths::clean(&t.save_path);
        if paths::clean(&t.content_path) != save {
            occupied.push(t.content_path);
            continue;
        }
        let names = match qbit.file_names(&t.hash) {
            Ok(names) => names,
            Err(err) if qbit::is_not_found(&err) => continue, // removed since it was listed
            Err(err) => {
                let what = format!("fetching the files of qbittorrent download {:?}", t.name);
                return Err(err.context(what));
            }
        };
        let tops = names.iter().filter_map(|name| name.split('/').next());
        occupied.extend(
            tops.filter(|top| !matches!(*top, "" | "." | ".."))
                .map(|top| paths::join(&save, top)),
        );
    }
    Ok(occupied)
}

/// Every directory that is a strict ancestor of some known path - organizational
/// folders (e.g. a tier's /TV, or a genre subfolder above the actual show folder) that
/// a scan should keep descending into rather than flag as orphaned themselves.
fn ancestor_dirs(known: &HashSet<String>) -> HashSet<String> {
    let mut ancestors = HashSet::new();
    for path in known {
        let mut dir = paths::dir(path);
        // Once one is there, so is everything above it, from an earlier path.
        while dir != "." && dir != "/" && ancestors.insert(dir.clone()) {
            dir = paths::dir(&dir);
        }
    }
    ancestors
}

/// What qBittorrent appends to a file it hasn't finished downloading, when set to -
/// the file on disk is name.!qB while qBittorrent still reports it as name.
const INCOMPLETE_SUFFIX: &str = ".!qB";

struct Scan<'a> {
    tier: &'a Tier,
    known: &'a HashSet<String>,
    ancestors: &'a HashSet<String>,
    found: &'a mut Vec<Candidate>,
}

impl Scan<'_> {
    /// Walks the tree at `dir`, pruning at anything matching a known item's own path
    /// (its internal structure - seasons, extras, subs - is that item's own business,
    /// not this scan's concern) and descending through any organizational ancestor
    /// directory. Anything else is the root of an orphaned subtree - reported once, at
    /// its root, not per file inside it.
    ///
    /// Loose files on a library tier aren't item folders, so they're not this scan's
    /// concern. In a download folder every entry is judged, files included: a
    /// single-file download is just a file in the folder, so a leftover one is too.
    /// Symlinks are judged as entries, never followed.
    fn walk(&mut self, dir: &Path) -> anyhow::Result<()> {
        let reading = || format!("reading {}", dir.display());
        let mut entries = fs::read_dir(dir)
            .and_then(|entries| entries.collect::<io::Result<Vec<_>>>())
            .with_context(reading)?;
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let at = entry.path();
            let child = at.to_string_lossy();
            let is_dir = entry.file_type().with_context(reading)?.is_dir();
            if !is_dir && !self.tier.is_downloads() {
                continue;
            }
            let finished_name = child.strip_suffix(INCOMPLETE_SUFFIX);
            if self.known.contains(&*child)
                || (self.tier.is_downloads()
                    && finished_name.is_some_and(|name| self.known.contains(name)))
            {
                continue;
            }
            if is_dir && self.ancestors.contains(&*child) {
                self.walk(&at)?;
                continue;
            }
            let size_bytes = fsutil::size(&at).with_context(|| format!("sizing {child}"))?;
            self.found.push(Candidate {
                size_bytes,
                tier_name: self.tier.name.clone(),
                tier_role: self.tier.role.clone(),
                domain: self.tier.domain.clone(),
                file: !is_dir,
                path: child.into_owned(),
            });
        }
        Ok(())
    }
}

/// Creates and removes a small marker file in `dir`, to find out whether a write
/// actually succeeds - not just what the mount's declared flags claim, since those can
/// lie (a mount can report rw while the underlying export/device rejects writes) - and
/// why not if it fails, so the reason (e.g. "read-only file system", "permission
/// denied") can be shown directly rather than only surfacing if someone later tries to
/// delete something there.
fn probe_writable(dir: &str, remove: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let now = Time::now().timestamp().as_nanosecond();
    let marker = Path::new(dir).join(format!(".coldarr-writetest-{now}"));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)?;
    remove(&marker)
}
