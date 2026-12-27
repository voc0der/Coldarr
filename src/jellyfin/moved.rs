//! Following up on moves: having Jellyfin find items at their new paths, with
//! their artwork and dates added intact.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use jiff::SignedDuration;
use serde_json::value::RawValue;

use super::{Client, ItemNotFound, Items, Listed};
use crate::time::{Time, format_duration};
use crate::{errors, http, logf, paths};

/// Caps the backoff between polls. Each poll lists every movie and series in the
/// library, once per Jellyfin user, so polling on a fixed short interval for the
/// whole timeout would put its heaviest read load on a server that is, by
/// construction, busy running the very scan being waited for.
pub(super) const MAX_RESOLVE_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// When Jellyfin says each movie or episode in one folder was added - its
/// DateCreated, which Recently Added and the "Date Added" sort run on - keyed by
/// the file's path relative to that folder, the part of its path a move leaves
/// alone.
pub type AddedDates = BTreeMap<String, Time>;

/// How far apart two dates can be and still be the same date added, so a date the
/// move left alone is never rewritten over a difference in how precisely it was
/// stored.
const ADDED_DATE_SLACK: SignedDuration = SignedDuration::from_secs(1);

/// How Jellyfin itself writes a UTC date: seven fractional digits, a .NET tick,
/// and a Z. Always send UTC. Jellyfin labels a date it is sent as UTC without
/// converting it, and one sent with an offset has by then been shifted to
/// server-local time, so it would be stored off by the server's offset.
const JELLYFIN_TIME_LAYOUT: &str = "%Y-%m-%dT%H:%M:%S%.7fZ";

/// The fields Jellyfin's item update only writes when the request carries them.
/// Left out, they're left alone, which is right for the cast, genres, tags,
/// studios and provider IDs of an item that's only having its date put back.
pub(super) const ITEM_UPDATE_OPTIONAL_FIELDS: &[&str] = &[
    "People",
    "Genres",
    "Taglines",
    "Studios",
    "Tags",
    "ProductionLocations",
    "LockedFields",
    "ProviderIds",
    "AlbumArtists",
    "ArtistItems",
];

/// One item's relocation, in the folder paths Jellyfin matches on - NOT the tier
/// root the move targeted. A plan entry's destination is the tier root
/// ("/mnt/sat1/movies"), which every item in that tier shares; refreshing it would
/// target the library folder rather than the item.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MovedItem {
    pub title: String,
    pub old_path: String,
    pub new_path: String,
    /// What [`Client::snapshot_added_dates`] recorded for `old_path` before the
    /// move, put back on the items under `new_path` by
    /// [`Client::resolve_and_refresh`]. Empty leaves every date as the move set it.
    pub added_dates: AddedDates,
}

/// How far the poll interval may back off from the configured base.
///
/// Floored at base, because backoff must only ever slow polling down. The cap is
/// there to stop a short interval from hammering a server that's mid-scan; an
/// operator who configures an interval above it is asking for even less polling
/// pressure, so folding their interval into the cap unconditionally would silently
/// poll more often than they asked for - the opposite of what the knob is for,
/// aimed at exactly the large-library setup most likely to be reaching for it.
pub(super) fn resolve_backoff_ceiling(base: Duration) -> Duration {
    base.max(base.saturating_mul(8).min(MAX_RESOLVE_POLL_INTERVAL))
}

impl Client {
    /// Records [`AddedDates`] for each of the given folders, as Radarr/Sonarr name
    /// them, keyed by the cleaned folder path. Folders Jellyfin doesn't know are
    /// left out.
    ///
    /// This has to run before anything moves. A move writes each file anew on
    /// another disk, and Jellyfin dates a new file by its creation time, or by the
    /// scan that found it - either way, by the move. Once Jellyfin rescans the
    /// folder a move vacated, it deletes the old item, and with it the only record
    /// of the date the item had. [`Self::resolve_and_refresh`] puts these back.
    ///
    /// A series whose episodes can't be listed only loses its own dates, so an
    /// error comes back alongside everything that could be read.
    pub fn snapshot_added_dates(
        &self,
        folders: &[&str],
    ) -> (HashMap<String, AddedDates>, anyhow::Result<()>) {
        let mut snapshot = HashMap::new();
        let by_folder = match self.items_by_folder("Path,DateCreated") {
            Ok(by_folder) => by_folder,
            Err(e) => return (snapshot, Err(e)),
        };

        let mut failures = Vec::new();
        for folder in folders {
            let folder = paths::clean(folder);
            let Some(root) = by_folder.get(&folder) else {
                continue;
            };
            let leaves = match self.leaf_items(root) {
                Ok(leaves) => leaves,
                Err(e) => {
                    failures.push(e);
                    continue;
                }
            };
            let dates: AddedDates = leaves
                .into_iter()
                .map(|(rel, leaf)| (rel, leaf.item.date_created.0))
                .filter(|(_, added)| !added.is_zero())
                .collect();
            if !dates.is_empty() {
                snapshot.insert(folder, dates);
            }
        }
        (snapshot, errors::join(failures))
    }

    /// The items under `root` that each have a date added of their own - the movie
    /// itself, or every episode of a series - keyed by path relative to root's
    /// folder. Series and seasons are deliberately not among them: see
    /// [`Self::set_date_created`].
    fn leaf_items(&self, root: &Listed) -> anyhow::Result<BTreeMap<String, Listed>> {
        let mut leaves = vec![root.item.clone()];
        if root.item.kind == "Series" {
            let user = http::escape_segment(&root.user_id);
            let episodes: Items = self
                .get(
                    &format!("/Users/{user}/Items"),
                    &[
                        ("ParentId", &root.item.id),
                        ("Recursive", "true"),
                        ("IncludeItemTypes", "Episode"),
                        ("Fields", "Path,DateCreated"),
                    ],
                )
                .with_context(|| format!("listing episodes of {}", root.item.path))?;
            leaves = episodes.items;
        }

        let base = root.item.folder();
        Ok(leaves
            .into_iter()
            // No path is a missing episode Jellyfin lists from metadata alone.
            .filter(|leaf| !leaf.id.is_empty() && !leaf.path.is_empty())
            .filter_map(|leaf| {
                let rel = paths::inside(&base, &leaf.path).filter(|rel| rel != ".")?;
                let user_id = root.user_id.clone();
                Some((
                    rel,
                    Listed {
                        item: leaf,
                        user_id,
                    },
                ))
            })
            .collect())
    }

    /// Writes `item`'s dates back onto the movie or episodes now under `root`,
    /// wherever the move made the date later, and reports whether root is ready to
    /// be refreshed.
    ///
    /// It runs before root's refresh, never after. Jellyfin's item update rewrites
    /// the whole item from what was read a moment earlier (see
    /// [`Self::set_date_created`]), and a scan that is still refreshing the new
    /// item can land in between. The full refresh that follows re-derives every
    /// field such a race could have put back, and never touches the date added, so
    /// the worst a race costs is the date. Done after the refresh, it could cost
    /// the refresh's own metadata and artwork instead.
    ///
    /// Until `last`, it writes nothing and returns false while a series is still
    /// missing any episode the snapshot had: Jellyfin lists a new series as soon as
    /// its scan creates it, before the same scan gets to its episodes. At `last` it
    /// puts back what is there. A movie is listed with its file, so there is never
    /// anything to wait for.
    fn put_back_added_dates(&self, item: &MovedItem, root: &Listed, last: bool) -> bool {
        let title = &item.title;
        let leaves = match self.leaf_items(root) {
            Ok(leaves) => leaves,
            Err(e) if !last => {
                logf!("jellyfin: {e:#}; looking again");
                return false;
            }
            Err(e) => {
                logf!("jellyfin: {title:?} keeps the date added the move gave it: {e:#}");
                return true;
            }
        };

        let folder = root.item.folder();
        let missing = item
            .added_dates
            .keys()
            .filter(|rel| !leaves.contains_key(*rel))
            .count();
        if missing > 0 && !last && root.item.kind == "Series" {
            logf!(
                "jellyfin: {title:?} is at {folder}, but {missing} of its episodes are not listed yet"
            );
            return false;
        }
        if missing > 0 {
            logf!(
                "jellyfin: {missing} item(s) of {title:?} never appeared under {folder}; they keep \
                 the date added the move gave them"
            );
        }

        let mut restored = 0;
        for (rel, &added) in &item.added_dates {
            // Only ever a move's date is undone. A date the move left alone, or
            // one already older than the snapshot, is not Coldarr's to change.
            let Some(leaf) = leaves
                .get(rel)
                .filter(|leaf| leaf.item.date_created.0 > added.plus(ADDED_DATE_SLACK))
            else {
                continue;
            };
            match self.set_date_created(&leaf.item.id, &leaf.user_id, added) {
                Ok(()) => restored += 1,
                Err(e) => logf!(
                    "jellyfin: could not put back the date added on {}: {e:#}",
                    paths::join(&folder, rel)
                ),
            }
        }
        if restored > 0 {
            logf!("jellyfin: put back the date added on {restored} item(s) of {title:?}");
        }
        true
    }

    /// Sets one movie's or episode's date added. Jellyfin's item update has no
    /// partial form: every scalar field in the request replaces the item's, so the
    /// item is read whole, as the user it was listed for, and sent back with only
    /// the date changed.
    ///
    /// Never point this at a series or a season. Updating either rewrites the
    /// official and custom rating of every episode under it to its own, and
    /// re-saves each one.
    pub(super) fn set_date_created(
        &self,
        item_id: &str,
        user_id: &str,
        added: Time,
    ) -> anyhow::Result<()> {
        let id = http::escape_segment(item_id);
        let user = http::escape_segment(user_id);
        let mut item: BTreeMap<String, Box<RawValue>> = self
            .get(&format!("/Users/{user}/Items/{id}"), &[])
            .with_context(|| format!("reading item {item_id}"))?;
        for &field in ITEM_UPDATE_OPTIONAL_FIELDS {
            item.remove(field);
        }
        let added = serde_json::value::to_raw_value(&added.format_utc(JELLYFIN_TIME_LAYOUT))?;
        item.insert("DateCreated".to_string(), added);
        self.post(&format!("/Items/{id}"), &[], Some(&item))
    }

    /// Tells Jellyfin which folders items have just vacated and occupied, so it
    /// rescans those rather than walking every library root.
    ///
    /// This is deliberately callable on its own, one item at a time, and that is
    /// how a mid-run caller should use it. Jellyfin does not act on a report when
    /// it arrives: it debounces for LibraryMonitorDelay (60s by default) and only
    /// then validates the affected folder, which for a path it has never seen
    /// before means resolving up to the containing library root and re-validating
    /// the whole root. Reporting each item the moment it lands puts that work in
    /// parallel with the rest of the run - moves take minutes to hours - instead of
    /// starting it cold after the last move finishes and then waiting on it. See
    /// [`Self::resolve_and_refresh`] for the other half.
    ///
    /// Reporting the same path twice is not free. Jellyfin folds a new report into
    /// the pending refresher already covering that path and restarts its timer, so
    /// a redundant second report pushes the rescan back by another
    /// LibraryMonitorDelay - delaying the very work the first report asked for.
    /// Callers that reported an item during the run must not report it again.
    ///
    /// Errors are worth returning rather than swallowing: `resolve_and_refresh` is
    /// what ultimately establishes the item exists, so a failed report is not
    /// fatal, but it does mean this item got no head start and the caller may want
    /// to retry it later.
    pub fn report_moved(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        let landed: Vec<_> = items.iter().filter(|i| !i.new_path.is_empty()).collect();
        for item in &landed {
            logf!(
                "jellyfin: reporting move {} -> {}",
                item.old_path,
                item.new_path
            );
        }
        let mut failures = Vec::new();
        for (paths, update_type, what) in [
            (
                landed
                    .iter()
                    .map(|i| i.old_path.as_str())
                    .collect::<Vec<_>>(),
                "Deleted",
                "vacated",
            ),
            (
                landed.iter().map(|i| i.new_path.as_str()).collect(),
                "Created",
                "new",
            ),
        ] {
            if let Err(e) = self.report_media_updated(paths, update_type) {
                failures.push(e.context(format!("reporting {what} paths")));
            }
        }
        errors::join(failures)
    }

    /// Waits for each moved item to reappear at its new path and then refreshes
    /// it, which is the reason a moved item keeps its artwork. An item carrying
    /// dates first gets those put back, which is the reason it doesn't turn up
    /// under Recently Added again. It does not report any paths itself - see
    /// [`Self::report_moved`], which the caller is expected to have already done,
    /// ideally per item as each move landed.
    ///
    /// Re-resolving is not optional, and cannot be collapsed into a library scan.
    /// Jellyfin hashes an item's path into its ID, so the move necessarily produced
    /// a *different* item; any ID held from before the move now refers to something
    /// that no longer exists. And only a replacing refresh displaces artwork
    /// records still pointing at the old tier (see [`Self::refresh_item`]), which
    /// needs that new ID.
    ///
    /// Fails naming every item it could not refresh, so the caller can fall back to
    /// a whole-library scan. Items that did get refreshed stay refreshed - a
    /// partial failure is never rolled back. A date that could not be put back is
    /// logged rather than returned: the item still has its artwork, and a library
    /// scan would not bring the date back either.
    pub fn resolve_and_refresh(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        // Keyed by the item's new path rather than by title: two items can
        // legitimately share a title (a remake, or the same show tracked in two
        // libraries), and keying by it would collapse them into one -
        // under-reporting both the count and which items were actually left with
        // stale artwork.
        let mut pending: BTreeMap<String, &MovedItem> = items
            .iter()
            .filter(|item| !item.new_path.is_empty())
            .map(|item| (paths::clean(&item.new_path), item))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }

        let or_default = |set: Duration, default| if set.is_zero() { default } else { set };
        let interval = or_default(
            self.resolve_poll_interval,
            super::DEFAULT_RESOLVE_POLL_INTERVAL,
        );
        let timeout = or_default(self.resolve_timeout, super::DEFAULT_RESOLVE_TIMEOUT);
        let max_interval = resolve_backoff_ceiling(interval);

        let mut failures = Vec::new();
        let deadline = Instant::now() + timeout;
        let mut wait = interval;
        loop {
            // The last round is the first to start once the budget is spent, and
            // it's where a series still short of episodes stops waiting for them.
            // That's decided as a round starts, because its listings take time: a
            // round that runs past the deadline was never the last, so the last one
            // starts straight after it.
            let last = Instant::now() >= deadline;

            // One library snapshot per round, matched against every outstanding
            // item - resolving them one at a time would re-list the entire library,
            // for every user, once per item per round.
            match self.items_by_folder("Path,DateCreated") {
                Err(e) => logf!("jellyfin: listing items to resolve moved paths failed: {e:#}"),
                Ok(by_folder) => pending.retain(|path, item| {
                    let Some(root) = by_folder.get(path) else {
                        return true;
                    };
                    if !item.added_dates.is_empty() && !self.put_back_added_dates(item, root, last)
                    {
                        return true;
                    }
                    let (title, id) = (&item.title, &root.item.id);
                    logf!("jellyfin: resolved {title:?} at {path} to item {id}, refreshing");
                    match self.refresh_item(id) {
                        Ok(()) => false,
                        // Resolved and then vanished: the listing was stale. Leave
                        // it pending for the next round.
                        Err(e) if e.is::<ItemNotFound>() => true,
                        Err(e) => {
                            failures.push(format!("{title}: {e:#}"));
                            false
                        }
                    }
                }),
            }

            if pending.is_empty() || last {
                break;
            }

            // Clamp the sleep to what's left rather than breaking out early on a
            // backed-off interval that overshoots the deadline: a poll that still
            // fits inside the budget is always worth taking, so the last one lands
            // right at it. Clamping the sleep and not `wait` keeps that from also
            // shortening the interval every round after it.
            let sleep = wait.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep.is_zero() {
                logf!(
                    "jellyfin: {} item(s) not yet visible at their new path, re-checking in {}",
                    pending.len(),
                    format_duration(Duration::from_secs(sleep.as_secs_f64().round() as u64))
                );
                std::thread::sleep(sleep);
            }
            wait = (wait * 2).min(max_interval);
        }

        let timeout = format_duration(timeout);
        failures.extend(pending.values().map(|item| {
            let MovedItem {
                title, new_path, ..
            } = item;
            format!("{title}: no Jellyfin item appeared at {new_path} within {timeout}")
        }));
        if failures.is_empty() {
            return Ok(());
        }
        failures.sort();
        bail!(anyhow!(
            "could not refresh {} item(s) in Jellyfin: {}",
            failures.len(),
            failures.join("; ")
        ))
    }
}
