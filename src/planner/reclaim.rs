//! Reclaims: items on cold storage that belong back on hot.

use std::cmp::Reverse;
use std::collections::HashMap;

use super::{ItemEval, MoveEntry, Space};
use crate::config::MediaServer;
use crate::model::{MediaItem, MediaType, Tier};
use crate::scoring::Decision;

/// An item that needs to be pulled back from cold storage, with the specific
/// reason it doesn't belong there and the cold tier it currently occupies.
#[derive(Clone, Copy)]
pub(super) struct Reclaim<'a> {
    pub item: &'a MediaItem,
    pub reason: &'static str,
    from: &'a Tier,
}

/// Every item currently sitting on a cold-tier path that doesn't belong there -
/// either because its contents aren't actually settled yet, so cold (which
/// Coldarr packs tight toward its target/max on purpose) is the worst possible
/// place for it, or because a user has said outright that they want it on hot:
///
///   - A favorite in the media server: someone in the household asked for this
///     title to live on fast storage. Typically it reached cold before it was
///     favorited - Coldarr demoted it, the user noticed, and starred it
///     precisely to undo that - so the next plan has to be willing to bring it
///     back rather than only to leave future favorites alone.
///
///   - Upcoming: hasn't been released/premiered yet, and is about to start
///     actively receiving new episodes/a release. Likely on cold because it was
///     imported straight into a root folder Coldarr had previously packed with
///     older, already-cold-eligible content, or because a prior season/cut of it
///     was moved to cold before this one was announced.
///
///   - Monitored with an unmet quality cutoff: the owning Arr app will keep
///     searching and eventually replace the file with a bigger upgrade, wherever
///     it happens to live. It may have reached cold before this check existed,
///     or become grow-risk afterward (a series un-ends, a quality profile's
///     cutoff changes) - either way, leaving it on an already near-full cold
///     tier risks that tier overflowing once the upgrade lands.
///
/// Not gated by cooldown or minimum move size: unlike the coldness ranking, none
/// of these are a stylistic rebalance. The grow-risk states are one-time
/// transitions (once released, or upgraded to meet its cutoff, an item stops
/// matching), and a Favorite is a direct user instruction that should take
/// effect on the very next plan - most of all when Coldarr moved the item
/// minutes ago, which is exactly what prompted the favoriting. Protected remains
/// absolute, however: active imports, never-move tags, and other protected
/// states must not be reclaimed even for a favorite.
pub(super) fn misplaced_on_cold<'a>(
    items: &'a [ItemEval],
    cold_paths: &HashMap<&str, &'a Tier>,
) -> Vec<Reclaim<'a>> {
    items
        .iter()
        .filter(|it| it.eval.decision != Decision::Protected)
        .filter_map(|ItemEval { item, .. }| {
            let from = *cold_paths.get(item.root_folder_path.as_str())?;
            let reason = if let Some(server) = item.favorite {
                match server {
                    MediaServer::Jellyfin => {
                        "marked Favorite in Jellyfin - moving back to hot storage"
                    }
                    MediaServer::Plex => {
                        "in Plex's Favorites collection - moving back to hot storage"
                    }
                }
            } else if item.upcoming {
                "upcoming - misplaced on cold storage, moving back before it's released"
            } else if item.monitored && item.quality_cutoff_not_met {
                "quality cutoff not met - misplaced on cold storage, moving back so the eventual upgrade lands on fast storage"
            } else {
                return None;
            };
            Some(Reclaim { item, reason, from })
        })
        .collect()
}

/// Places the largest feasible reclaim set in one phase (up to the bounded
/// search performed by [`allocate`]), leaving the rest in `pending`. Destination
/// reservations made in this call count immediately; source space is credited
/// only to `working`, for subsequent phases, because same-phase moves execute
/// concurrently.
pub(super) fn attempt(
    pending: &mut Vec<Reclaim>,
    tiers: &[Tier],
    working: &mut Space,
    phase: usize,
) -> Vec<MoveEntry> {
    let placements = allocate(pending, tiers, working);
    let mut placed = vec![false; pending.len()];
    let entries = placements
        .iter()
        .map(|placement| {
            placed[placement.candidate] = true;
            let Reclaim { item, reason, from } = pending[placement.candidate];
            working.apply(&item.root_folder_path, -item.size_bytes);
            working.apply(placement.path, item.size_bytes);
            MoveEntry {
                item: item.clone(),
                from_tier: from.name.clone(),
                from_role: from.role.clone(),
                from_path: item.root_folder_path.clone(),
                to_tier: placement.tier.name.clone(),
                to_path: placement.path.to_string(),
                phase,
                max_used_percent: placement.tier.effective_max_used_percent(),
                score: 0.0,
                reasons: vec![reason.to_string()],
            }
        })
        .collect();
    let mut placed = placed.into_iter();
    pending.retain(|_| !placed.next().unwrap_or_default());
    entries
}

/// How many of `pending` a phase starting from `space` could place.
pub(super) fn placeable_count(pending: &[Reclaim], tiers: &[Tier], space: &Space) -> usize {
    greedy(pending, tiers, space).len()
}

const ALLOCATION_SEARCH_BUDGET: usize = 50_000;

#[derive(Clone, Copy)]
struct Placement<'a> {
    /// Index into the pending reclaims.
    candidate: usize,
    tier: &'a Tier,
    path: &'a str,
}

/// Seeds a solution with the fast constrained/largest-first heuristic, then uses
/// bounded backtracking to repair bin-packing mistakes. A full feasible
/// allocation terminates immediately; genuinely difficult large batches cannot
/// exceed [`ALLOCATION_SEARCH_BUDGET`] search nodes.
fn allocate<'a>(pending: &[Reclaim], tiers: &'a [Tier], space: &Space) -> Vec<Placement<'a>> {
    let best = greedy(pending, tiers, space);
    if best.len() == pending.len() {
        return best;
    }

    // Capacity only shrinks during a reclaim phase, so a candidate with no
    // option now can never become placeable in this search.
    let mut order: Vec<(usize, usize)> = pending
        .iter()
        .map(|r| hot_destinations(tiers, space, r.item).count())
        .enumerate()
        .filter(|(_, options)| *options > 0)
        .collect();
    order.sort_by_key(|&(i, options)| (options, Reverse(pending[i].item.size_bytes)));

    let mut search = Search {
        pending,
        tiers,
        order: order.into_iter().map(|(i, _)| i).collect(),
        capacity: space.clone(),
        current: Vec::new(),
        best,
        nodes: 0,
    };
    search.visit(0);
    search.best
}

struct Search<'a, 'b> {
    pending: &'b [Reclaim<'b>],
    tiers: &'a [Tier],
    /// Indices into `pending`, most constrained first.
    order: Vec<usize>,
    capacity: Space<'b>,
    current: Vec<Placement<'a>>,
    best: Vec<Placement<'a>>,
    nodes: usize,
}

impl Search<'_, '_> {
    fn finished(&self) -> bool {
        self.best.len() == self.order.len() || self.nodes >= ALLOCATION_SEARCH_BUDGET
    }

    fn visit(&mut self, position: usize) {
        if self.finished() {
            return;
        }
        self.nodes += 1;
        if self.current.len() + self.order.len() - position <= self.best.len() {
            return;
        }
        let Some(&candidate) = self.order.get(position) else {
            self.best.clone_from(&self.current);
            return;
        };

        let item = self.pending[candidate].item;
        let mut options: Vec<_> = hot_destinations(self.tiers, &self.capacity, item).collect();
        options.sort_by(|a, b| a.remaining_room.total_cmp(&b.remaining_room));
        for Destination { tier, path, .. } in options {
            self.current.push(Placement {
                candidate,
                tier,
                path,
            });
            self.capacity.apply(path, item.size_bytes);
            self.visit(position + 1);
            self.capacity.apply(path, -item.size_bytes);
            self.current.pop();
            if self.finished() {
                return;
            }
        }
        self.visit(position + 1);
    }
}

/// Repeatedly places the reclaim with the fewest destinations left, largest
/// first among equals.
fn greedy<'a>(pending: &[Reclaim], tiers: &'a [Tier], space: &Space) -> Vec<Placement<'a>> {
    let mut capacity = space.clone();
    let mut remaining: Vec<usize> = (0..pending.len()).collect();
    let mut placements = Vec::new();
    loop {
        // (options, size, position in remaining, placement)
        let mut best: Option<(usize, i64, usize, Placement)> = None;
        for (position, &candidate) in remaining.iter().enumerate() {
            let item = pending[candidate].item;
            let size = item.size_bytes;
            let mut count = 0;
            let mut tightest: Option<Destination> = None;
            for option in hot_destinations(tiers, &capacity, item) {
                count += 1;
                // The tightest fit preserves larger slots for reclaims that
                // cannot fit anywhere else.
                if tightest
                    .as_ref()
                    .is_none_or(|t| option.remaining_room < t.remaining_room)
                {
                    tightest = Some(option);
                }
            }
            let Some(Destination { tier, path, .. }) = tightest else {
                continue;
            };
            if best.as_ref().is_none_or(|&(options, largest, ..)| {
                (count, Reverse(size)) < (options, Reverse(largest))
            }) {
                let placement = Placement {
                    candidate,
                    tier,
                    path,
                };
                best = Some((count, size, position, placement));
            }
        }
        let Some((_, size, position, placement)) = best else {
            return placements;
        };
        placements.push(placement);
        capacity.apply(placement.path, size);
        remaining.remove(position);
    }
}

struct Destination<'a> {
    tier: &'a Tier,
    path: &'a str,
    remaining_room: f64,
}

/// Every hot-tier path with enough free room to accept `item`, for moving it
/// back off cold storage (see [`misplaced_on_cold`]). Hot storage is never
/// proactively packed toward a usage level the way cold tiers are packed toward
/// their target - but a destination's projected usage still may not cross its
/// ceiling: the tier's own max if it has set one, else the model default.
fn hot_destinations<'a, 's>(
    tiers: &'a [Tier],
    space: &'s Space,
    item: &'s MediaItem,
) -> impl Iterator<Item = Destination<'a>> + use<'a, 's> {
    let media: &MediaType = &item.media_type;
    let size_bytes = item.size_bytes;
    tiers
        .iter()
        .filter(move |t| t.is_hot() && t.accepts_media_type(media))
        .flat_map(move |tier| {
            let ceiling = tier.effective_max_used_percent();
            tier.paths.iter().filter_map(move |path| {
                let usage = space.fit(path, size_bytes, ceiling)?;
                let writable = usage.free_bytes as f64;
                let used = usage.used_bytes as f64;
                let under_ceiling =
                    (usage.used_bytes + usage.free_bytes) as f64 * ceiling / 100.0 - used;
                Some(Destination {
                    tier,
                    path,
                    remaining_room: writable.min(under_ceiling) - size_bytes as f64,
                })
            })
        })
}
