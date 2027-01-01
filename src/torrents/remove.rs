use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, bail, ensure};
use jiff::SignedDuration;

use super::executor::by_hash;
use super::groups::sharing;
use super::{Download, Imports, Seeding, State, cleaned};
use crate::config::SeedingConfig;
use crate::downloader::Downloader;
use crate::history::{DownloadAction, DownloadEvent, DownloadLog};
use crate::paths;
use crate::time::Time;
use crate::trackercache;

/// Downloads done seeding, removed from the download client together: every one that's done
/// among a set sharing files.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Removal {
    pub name: String,
    pub names: Vec<String>,
    pub hashes: Vec<String>,
    pub content_path: String,
    pub size_bytes: i64,
    pub tier_name: String,
    /// Names a download that isn't being removed and still uses these files: then
    /// only the finished downloads leave the client, and the files stay for it to go
    /// on seeding. `None` means the files go too.
    pub kept_for: Option<String>,
    /// The shortest time any of them has seeded, and the requirement it met.
    pub seeded: SignedDuration,
    pub rule: String,
}

impl Removal {
    /// How long it has seeded, to the day.
    pub fn seeded_days(&self) -> String {
        format!("{:.0} days", self.seeded.as_secs_f64() / 86400.0)
    }
}

/// A download done seeding that isn't being removed, and why.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldRemoval {
    pub name: String,
    pub reason: String,
}

/// What removal would do.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RemovalPlan {
    /// This run's, longest-seeded first.
    pub removals: Vec<Removal>,
    /// Past the per-run cap, left for later runs.
    pub deferred: Vec<Removal>,
    pub held: Vec<HeldRemoval>,
}

/// Works out which downloads are done seeding and safe to remove, from either drive.
/// The guards are the point:
///
///   - only a finished download Coldarr manages, on a downloads tier, whose seeding
///     requirement is known and met - an unscanned tracker, or one that requires
///     seeding forever, never qualifies;
///   - never one an *arr app hasn't confirmed importing, since removing it would lose
///     it - or one still in an *arr queue;
///   - never one any library item (`library_paths`) lives inside, or that lives
///     inside one - insurance for setups where a library and a download share a
///     folder;
///   - never the files of a download that isn't being removed: downloads sharing
///     files are removed together, and if any of them isn't done, the done ones leave
///     the client but their files stay;
///   - and at most `limit` downloads a run.
pub fn plan_removals(
    downloads: &[Download],
    library_paths: &[String],
    limit: usize,
) -> RemovalPlan {
    let mut plan = RemovalPlan::default();
    let mut removable = HashMap::new();
    for d in downloads {
        let eligible = matches!(
            d.state,
            State::Waiting | State::Ready | State::Held | State::Parked
        );
        let Seeding::Known { seeded, rule, .. } = &d.seeding else {
            continue;
        };
        if !eligible || d.place.is_none() || !d.seeding.met() {
            continue;
        }
        let obstacle = match &d.imports {
            Imports::Missing(reason) => Some(reason.clone()),
            Imports::NotChecked => Some("its import hasn't been checked".into()),
            Imports::Confirmed => overlapping(&d.torrent.content_path, library_paths)
                .map(|lib| format!("it shares a folder with a library item at {lib}")),
        };
        match obstacle {
            Some(reason) => plan.held.push(HeldRemoval {
                name: d.torrent.name.clone(),
                reason: format!("done seeding, but {reason}"),
            }),
            None => {
                removable.insert(d.torrent.hash.as_str(), (*seeded, rule.clone()));
            }
        }
    }

    let mut all: Vec<Removal> = Vec::new();
    for cluster in sharing(downloads) {
        let (done, others): (Vec<&Download>, Vec<&Download>) = cluster
            .into_iter()
            .partition(|d| removable.contains_key(d.torrent.hash.as_str()));
        let Some(first) = done.first() else {
            continue;
        };
        let shortest = done
            .iter()
            .filter_map(|d| removable.get(d.torrent.hash.as_str()))
            .min_by_key(|(seeded, _)| *seeded);
        let (seeded, rule) = shortest.cloned().unwrap_or_default();
        all.push(Removal {
            name: first.torrent.name.clone(),
            names: done.iter().map(|d| d.torrent.name.clone()).collect(),
            hashes: done.iter().map(|d| d.torrent.hash.clone()).collect(),
            content_path: first.torrent.content_path.clone(),
            size_bytes: done
                .iter()
                .map(|d| d.torrent.size)
                .max()
                .unwrap_or_default()
                .max(0),
            tier_name: first
                .place
                .as_ref()
                .map(|p| p.tier.name.clone())
                .unwrap_or_default(),
            kept_for: others.first().map(|d| d.torrent.name.clone()),
            seeded,
            rule,
        });
    }
    all.sort_by(|a, b| (Reverse(a.seeded), &a.name).cmp(&(Reverse(b.seeded), &b.name)));

    let mut count = 0;
    for r in all {
        if count + r.hashes.len() > limit {
            plan.deferred.push(r);
        } else {
            count += r.hashes.len();
            plan.removals.push(r);
        }
    }
    plan
}

/// A library path that is `path`, contains it, or sits inside it.
fn overlapping<'a>(path: &str, library_paths: &'a [String]) -> Option<&'a str> {
    let path = cleaned(path);
    library_paths.iter().map(String::as_str).find(|lib| {
        !lib.is_empty()
            && (paths::inside(lib, &path).is_some() || paths::inside(&path, lib).is_some())
    })
}

/// Carries out removals through the download client.
pub struct Remover {
    pub client: Arc<dyn Downloader>,
    pub trackers: Arc<trackercache::Snapshot>,
    pub seeding: SeedingConfig,
    pub log: Arc<DownloadLog>,
}

impl Remover {
    /// Removes one removal's downloads - with their files only when nothing else
    /// needs them - after asking the client again that each is still finished, still
    /// where the plan found it, and still done seeding: a plan can be minutes old,
    /// and a client's seeding time can reset. It then checks the client no longer
    /// lists them, and logs the removal.
    pub fn remove(&self, r: &Removal, now: Time) -> anyhow::Result<()> {
        let client = self.client.name();
        let found = self
            .client
            .torrents_by_hash(&r.hashes)
            .with_context(|| format!("checking {} with {client} before removing it", r.name))?;
        let found = by_hash(found);
        for hash in &r.hashes {
            let Some(t) = found.get(hash) else {
                bail!("{} is no longer in {client} - nothing was removed", r.name);
            };
            ensure!(
                t.complete() && t.state.seeding(),
                "{} isn't finished right now ({client} reports {}) - nothing was removed",
                t.name,
                t.state
            );
            ensure!(
                cleaned(&t.content_path) == cleaned(&r.content_path),
                "{} has moved since the plan was made - nothing was removed",
                t.name
            );
            ensure!(
                Seeding::of(t, &self.trackers, &self.seeding, now).met(),
                "{} isn't done seeding any more - nothing was removed",
                t.name
            );
        }

        let delete_files = r.kept_for.is_none();
        self.client
            .delete(&r.hashes, delete_files)
            .with_context(|| format!("removing {}", r.name))?;
        let left = self
            .client
            .torrents_by_hash(&r.hashes)
            .with_context(|| format!("checking {} was removed", r.name))?;
        ensure!(
            left.is_empty(),
            "{client} still lists {} after removing it",
            r.name
        );

        let seeded = format!("seeded {} ({})", in_days(r.seeded), r.rule);
        let (action, size_bytes, detail) = match &r.kept_for {
            None => (DownloadAction::Removed, r.size_bytes, seeded),
            Some(name) => (
                DownloadAction::Unlisted,
                0,
                format!("{seeded}; files kept for {name}"),
            ),
        };
        let recorded = self.log.append(DownloadEvent {
            action,
            names: r.names.clone(),
            hashes: r.hashes.clone(),
            from_path: r.content_path.clone(),
            to_path: String::new(),
            size_bytes,
            detail,
            at: now,
        });
        recorded.with_context(|| format!("removed {}, but recording it failed", r.name))
    }
}

fn in_days(d: SignedDuration) -> String {
    let days = format!("{:.1}", d.as_secs_f64() / 86400.0);
    format!("{} days", days.strip_suffix(".0").unwrap_or(&days))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_read_plainly() {
        assert_eq!(in_days(SignedDuration::from_hours(36)), "1.5 days");
        assert_eq!(in_days(SignedDuration::from_hours(30 * 24)), "30 days");
    }
}
