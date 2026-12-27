use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Error, anyhow, bail, ensure};

use super::{Files, MoveEntry, Relabel};
use crate::errors;
use crate::history::{DownloadAction, DownloadEvent, DownloadLog};
use crate::mover::{Executor, Landing, RequestError, size_landed};
use crate::paths;
use crate::qbit::{self, AuthError, StatusError, Torrent};
use crate::time::Time;

/// Carries out downloads plans through qBittorrent, for the shared move engine
/// ([`crate::mover::run`]): each move is a setLocation for the whole group, waited
/// on until qBittorrent says it's done and Coldarr can see it at its new home -
/// then, and only then, labeled with the seed label.
pub struct TorrentMover {
    qbit: Arc<qbit::Client>,
    seed_label: String,
    files: Arc<dyn Files>,
    log: Arc<DownloadLog>,
    /// What confirmations have seen of each move, by its first hash.
    seen: Mutex<HashMap<String, Seen>>,
}

#[derive(Default)]
struct Seen {
    /// qBittorrent has been seen moving it - after which finding it back where it
    /// started means the move gave up, not that it hasn't begun.
    moving: bool,
    /// How many confirmations found qBittorrent saying it had landed while Coldarr
    /// couldn't see it.
    invisible: u32,
}

/// How many times a move qBittorrent calls done may be invisible to Coldarr before
/// that's taken as the mount mismatch it almost certainly is - a little slack for
/// network filesystems that show new files late.
const INVISIBLE_LIMIT: u32 = 3;

impl TorrentMover {
    pub fn new(
        qbit: Arc<qbit::Client>,
        seed_label: &str,
        files: Arc<dyn Files>,
        log: Arc<DownloadLog>,
    ) -> TorrentMover {
        TorrentMover {
            qbit,
            seed_label: seed_label.to_string(),
            files,
            log,
            seen: Mutex::default(),
        }
    }

    /// Checks a move can still go ahead, and readies it. The plan was made when the
    /// run started, and a run moving one download at a time can reach this one hours
    /// later - so qBittorrent is first asked again whether every member is still
    /// finished, and still where the plan found it. If not, the move is skipped: a
    /// download only ever moves once it's done, and one that isn't right now is
    /// considered afresh by a later run.
    fn prepare(&self, e: &MoveEntry) -> anyhow::Result<()> {
        let found =
            by_hash(self.qbit.torrents_by_hash(&e.hashes).with_context(|| {
                format!("checking {} with qBittorrent before moving it", e.name)
            })?);
        for hash in &e.hashes {
            let Some(t) = found.get(hash) else {
                bail!("{} is no longer in qBittorrent", e.name);
            };
            ensure!(
                t.complete() && qbit::seeding(&t.state),
                "{} isn't finished right now (qBittorrent reports {}) - it moves on a later run, once it's done",
                t.name,
                t.state
            );
            ensure!(
                paths::clean(&t.save_path) == paths::clean(&e.from_path),
                "{} has moved since the plan was made - it's now at {}",
                t.name,
                t.save_path
            );
            ensure!(
                !t.auto_tmm || e.disable_auto_tmm.contains(hash),
                "Automatic Torrent Management was switched on for {} since the plan was made",
                t.name
            );
        }
        self.switch_off_auto_tmm(&e.disable_auto_tmm, &e.name)
    }

    fn switch_off_auto_tmm(&self, hashes: &[String], name: &str) -> anyhow::Result<()> {
        if hashes.is_empty() {
            return Ok(());
        }
        self.qbit
            .set_auto_management(hashes, false)
            .with_context(|| format!("switching off Automatic Torrent Management for {name}"))
    }

    /// Checks one member of a move whose landing is being confirmed. qBittorrent
    /// reporting the move went wrong is final: the member gone, in an error state,
    /// incomplete after the move, or back where it started after being seen moving.
    fn member_landed(&self, e: &MoveEntry, t: Option<&Torrent>) -> Result<(), Landing> {
        let failed = |err: Error| Err(Landing::Failed(err));
        let not_yet = |err: Error| Err(Landing::Unconfirmed(err));
        let Some(t) = t else {
            return failed(anyhow!("move failed: qBittorrent no longer has {}", e.name));
        };
        let name = &t.name;
        if qbit::errored(&t.state) {
            return failed(anyhow!(
                "move failed: qBittorrent reports {} for {name}",
                t.state
            ));
        }
        if t.state == "moving" {
            self.with_seen(e, |seen| seen.moving = true);
            return not_yet(anyhow!("qBittorrent is still moving {name}"));
        }
        if qbit::in_flight(&t.state) {
            return not_yet(anyhow!("qBittorrent is checking {name}"));
        }
        let at = paths::clean(&t.save_path);
        if at != paths::clean(&e.location) {
            if self.with_seen(e, |seen| seen.moving) && at == paths::clean(&e.from_path) {
                return failed(anyhow!(
                    "move failed: qBittorrent stopped moving {name} and left it at {}",
                    t.save_path
                ));
            }
            return not_yet(anyhow!("qBittorrent still has {name} at {}", t.save_path));
        }
        if !t.complete() {
            return failed(anyhow!(
                "move failed: {name} is {:.0}% complete after the move - qBittorrent will download what's missing",
                t.progress * 100.0
            ));
        }
        Ok(())
    }

    /// Looks for the landed content from Coldarr's own side of the mount.
    fn content_landed(&self, e: &MoveEntry) -> anyhow::Result<()> {
        let path = &e.new_content_path;
        let exists = self
            .files
            .exists(path)
            .with_context(|| format!("checking {path}"))?;
        ensure!(
            exists,
            "qBittorrent reports {} moved, but Coldarr can't see {path} yet",
            e.name
        );
        let size = self
            .files
            .size(path)
            .with_context(|| format!("sizing {path}"))?;
        ensure!(
            size_landed(size.try_into().unwrap_or(i64::MAX), e.size_bytes),
            "{} is {size} bytes at {path} so far, expected about {}",
            e.name,
            e.size_bytes
        );
        Ok(())
    }

    fn with_seen<R>(&self, e: &MoveEntry, f: impl FnOnce(&mut Seen) -> R) -> R {
        let mut seen = self.seen.lock().unwrap();
        f(seen
            .entry(e.hashes.first().cloned().unwrap_or_default())
            .or_default())
    }

    /// Gives a download already on seed storage the seed label (see
    /// [`super::Download::relabel`]), switching off Automatic Torrent Management
    /// first when that's what it takes - with it on, a category change would move
    /// the download.
    pub fn relabel(&self, r: &Relabel) -> anyhow::Result<()> {
        let hashes = [r.hash.clone()];
        if r.disable_auto_tmm {
            self.switch_off_auto_tmm(&hashes, &r.name)?;
        }
        self.apply_seed_label(&hashes)
            .with_context(|| format!("giving {} the {:?} label", r.name, self.seed_label))?;
        self.log.append(DownloadEvent {
            action: DownloadAction::Relabeled,
            names: vec![r.name.clone()],
            hashes: hashes.to_vec(),
            from_path: String::new(),
            to_path: String::new(),
            size_bytes: 0,
            detail: format!("{:?} to {:?}", r.category, self.seed_label),
            at: Time::now(),
        })
    }

    /// Sets the seed label as the downloads' category, creating it first if
    /// qBittorrent doesn't have it - with no save path of its own, so the category
    /// change alone never moves anything.
    fn apply_seed_label(&self, hashes: &[String]) -> anyhow::Result<()> {
        let label = &self.seed_label;
        let categories = self
            .qbit
            .categories()
            .context("reading qBittorrent's categories")?;
        if !categories.contains_key(label) {
            self.qbit
                .create_category(label)
                .with_context(|| format!("creating the {label:?} category"))?;
        }
        self.qbit.set_category(hashes, label)
    }
}

impl Executor<MoveEntry> for TorrentMover {
    /// Asks qBittorrent to move the group to its new location. A move skipped before
    /// the request, or one qBittorrent answered with an error status, never started.
    /// Anything else - a request whose answer was lost - may have.
    fn request(&self, e: &MoveEntry) -> Result<(), RequestError> {
        self.prepare(e).map_err(RequestError::Rejected)?;
        self.qbit
            .set_location(&e.hashes, &e.location)
            .map_err(|err| {
                if err.is::<StatusError>() || err.is::<AuthError>() {
                    RequestError::Rejected(err)
                } else {
                    RequestError::Unknown(err)
                }
            })
    }

    /// Asks whether qBittorrent has finished moving every member - none of them
    /// still moving or checking, each saved at the new location and complete - and
    /// whether Coldarr, looking for itself, finds it there at about the right size.
    /// A landing that stays invisible to Coldarr ends the wait: the drive isn't
    /// mounted in Coldarr the way it is in qBittorrent.
    fn confirm_landed(&self, e: &MoveEntry) -> Landing {
        let list = match self.qbit.torrents_by_hash(&e.hashes) {
            Ok(list) => list,
            Err(err) => {
                let asking = format!("asking qBittorrent about {}", e.name);
                return Landing::Unconfirmed(err.context(asking));
            }
        };
        let found = by_hash(list);
        for hash in &e.hashes {
            if let Err(landing) = self.member_landed(e, found.get(hash)) {
                return landing;
            }
        }

        if let Ok(false) = self.files.exists(&e.new_content_path) {
            let times = self.with_seen(e, |seen| {
                seen.invisible += 1;
                seen.invisible
            });
            if times >= INVISIBLE_LIMIT {
                return Landing::Failed(anyhow!(
                    "move failed: qBittorrent reports {} moved to {}, but Coldarr can't see it there - is {} mounted into Coldarr from the same drive, at the same path, as in qBittorrent?",
                    e.name,
                    e.new_content_path,
                    e.to_path
                ));
            }
        }
        match self.content_landed(e) {
            Ok(()) => Landing::Landed(e.new_content_path.clone()),
            Err(err) => Landing::Unconfirmed(err),
        }
    }

    /// Gives the group the seed label - only now that the move has landed - and
    /// records the move. A failed relabel is retried by the next run (see
    /// [`super::Download::relabel`]); either failure leaves the move counted as
    /// landed, since its data has moved.
    fn landed(&self, e: &MoveEntry, landed_path: &str) -> (bool, anyhow::Result<()>) {
        let relabeled = self.apply_seed_label(&e.hashes).with_context(|| {
            format!(
                "moved, but giving it the {:?} label failed - the next run tries again",
                self.seed_label
            )
        });
        let recorded = self.log.append(DownloadEvent {
            action: DownloadAction::Moved,
            names: e.names.clone(),
            hashes: e.hashes.clone(),
            from_path: e.content_path.clone(),
            to_path: landed_path.to_string(),
            size_bytes: e.size_bytes,
            detail: String::new(),
            at: Time::now(),
        });
        let recorded = recorded.context("moved, but recording it failed");
        let failures = [relabeled, recorded].into_iter().filter_map(Result::err);
        (false, errors::join(failures.collect()))
    }
}

/// qBittorrent's answer by hash.
pub(super) fn by_hash(list: Vec<Torrent>) -> HashMap<String, Torrent> {
    list.into_iter().map(|t| (t.hash.clone(), t)).collect()
}
