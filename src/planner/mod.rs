//! Turns a scored inventory into a concrete move plan. Coldarr does not
//! proactively steer hot storage toward any usage level - hot is runoff. The
//! actual goal is to pack cold tiers toward their target usage by moving every
//! cold-eligible item currently on hot storage, limited only by how much room
//! cold destinations have. Hot destinations still respect a ceiling when
//! accepting a reclaim (see [`crate::model::DEFAULT_HOT_MAX_USED_PERCENT`]) -
//! "runoff" means not actively packed toward a level, not "safe to fill
//! completely."

mod reclaim;
#[cfg(test)]
mod scale_tests;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};

use jiff::SignedDuration;

use crate::config::PolicyConfig;
use crate::diskusage::{Usage, UsageMap, Volumes};
use crate::history;
use crate::model::{MediaItem, MediaType, Tier, TierRole};
use crate::scoring::{Decision, Evaluation};
use crate::time::{Time, days};
use reclaim::{Reclaim, misplaced_on_cold};

#[derive(Clone, Debug, PartialEq)]
pub struct ItemEval {
    pub item: MediaItem,
    pub eval: Evaluation,
}

/// Everything the planner needs to build a move plan.
#[derive(Clone, Copy)]
pub struct Input<'a> {
    pub tiers: &'a [Tier],
    /// Must only contain paths that have already passed existence/mount-point
    /// checks - the planner treats a missing entry as "unusable," never as
    /// "assume empty and write there anyway."
    pub usage: &'a UsageMap,
    /// Maps a path to a device identifier, for paths where it's known. Two paths
    /// with the same value are really the same physical volume (however
    /// differently named or nested) and share the same capacity - moving
    /// something onto one must be reflected on the other too, or the planner
    /// would double-count the same disk's free space as if it were two
    /// independent pools.
    pub volume_of: &'a BTreeMap<String, u64>,
    pub items: &'a [ItemEval],
    pub history: &'a history::Store,
    pub policy: &'a PolicyConfig,
    pub now: Time,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MoveEntry {
    pub item: MediaItem,
    pub from_tier: String,
    /// The role `from_tier` had - descriptive metadata for whether this is a
    /// reclaim (cold) or an ordinary fill (hot). Execution order is driven by
    /// `phase` below, not this field.
    pub from_role: TierRole,
    pub from_path: String,
    pub to_tier: String,
    pub to_path: String,
    /// A nondecreasing batch number [`build`] assigns as it resolves mutual
    /// space dependencies between reclaims and fills (see the comment above its
    /// round loop): entries in the same phase are independent and may run
    /// concurrently; a lower phase may free space a higher-phase entry's
    /// placement depended on. The mover executes phases in ascending order,
    /// waiting for each one to fully land on disk before starting the next - it
    /// cannot just group by direction, since a later round's reclaim can depend
    /// on an earlier round's fill having actually happened, not merely having
    /// been planned.
    pub phase: usize,
    /// The destination's effective hard ceiling at plan time. Keeping it on the
    /// entry lets the mover reject a destination whose real usage drifted past
    /// the same limit before execution.
    pub max_used_percent: f64,
    pub score: f64,
    pub reasons: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub entries: Vec<MoveEntry>,
    /// The projected per-path usage if every entry in the plan is applied, for
    /// reporting before/after space.
    pub final_usage: UsageMap,
    pub warnings: Vec<String>,
}

/// Computes a move plan.
pub fn build(input: Input) -> Plan {
    let volumes = Volumes::group(input.volume_of);
    let mut working = Space {
        usage: input.usage.clone(),
        volumes: &volumes,
    };

    let min_move_bytes = (input.policy.min_move_size_gb * GIB) as i64;
    let cooldown = days(input.policy.cooldown_days);

    let mut plan = Plan::default();

    let mut hot_paths = HashMap::new();
    let mut cold_paths = HashMap::new();
    for tier in input.tiers {
        for path in &tier.paths {
            let available = working.usage.contains_key(path);
            if tier.is_hot() && !available {
                plan.warnings.push(format!(
                    "skipping hot path {path}: not available (failed existence/mount check)"
                ));
            } else if tier.is_hot() {
                hot_paths.insert(path.as_str(), tier);
            } else if tier.is_cold() && available {
                cold_paths.insert(path.as_str(), tier);
            }
        }
    }

    // Reclaims (cold->hot, for items misplaced on cold - see misplaced_on_cold)
    // and fills (hot->cold, ordinary cold-eligible items - see cold_candidates)
    // can each depend on space the other frees. A phase may reserve room for
    // several independent moves, but a move is never allowed to spend space
    // another move in that same phase only promises to free: the mover executes
    // a phase concurrently. Fills stop as soon as their completed phase can
    // accommodate the current reclaim-wave goal, so the first newly safe
    // hot-bound item runs immediately and later work is batched without being
    // bunched behind every unrelated fill.
    let mut pending_reclaims = misplaced_on_cold(input.items, &cold_paths);
    let mut pending_fills = cold_candidates(input, &hot_paths, cooldown, min_move_bytes);

    let mut phase = 0;
    // The first reclaim wave runs as soon as one blocked item becomes placeable.
    // Later wave goals grow by four, keeping hot-bound work responsive while
    // limiting a large library to logarithmically many settle-and-wait
    // boundaries rather than one per reclaim.
    let mut reclaim_batch_goal = 1;
    // Each round that makes progress places at least one more candidate, so this
    // always ends.
    loop {
        let reclaims = reclaim::attempt(&mut pending_reclaims, input.tiers, &mut working, phase);
        let reclaims_progressed = !reclaims.is_empty();
        plan.entries.extend(reclaims);
        if reclaims_progressed {
            phase += 1;
            if reclaim_batch_goal < pending_reclaims.len() {
                reclaim_batch_goal = (reclaim_batch_goal * 4).min(pending_reclaims.len());
            }
        }

        let fills = attempt_fills(
            &mut pending_fills,
            &pending_reclaims,
            reclaim_batch_goal,
            input.tiers,
            &mut working,
            phase,
        );
        let fills_progressed = !fills.is_empty();
        plan.entries.extend(fills);
        if fills_progressed {
            phase += 1;
        }

        if !reclaims_progressed && !fills_progressed {
            break;
        }
    }

    // Whatever is still pending after a full round made no progress has no
    // destination in the final projected state. Warn once for those final
    // leftovers only (not per-round, which would misreport candidates that go on
    // to succeed in a later round).
    for r in &pending_reclaims {
        plan.warnings.push(format!(
            "no hot destination has room to move {:?} back ({}, {:.2} GB): {}",
            r.item.title,
            r.item.media_type,
            gb(r.item.size_bytes),
            r.reason
        ));
    }
    for fill in &pending_fills {
        let item = &fill.eval.item;
        plan.warnings.push(format!(
            "no cold destination has room for {:?} ({}, {:.2} GB)",
            item.title,
            item.media_type,
            gb(item.size_bytes)
        ));
    }

    plan.final_usage = working.usage;
    plan
}

/// Projected usage of every available path, where a change to one path shows on
/// every path sharing its physical volume.
#[derive(Clone)]
struct Space<'a> {
    usage: UsageMap,
    volumes: &'a Volumes,
}

impl Space<'_> {
    fn apply(&mut self, path: &str, delta_bytes: i64) {
        self.volumes.apply(&mut self.usage, path, delta_bytes);
    }

    /// `path`'s usage, if `size_bytes` more would fit both its free space and
    /// `ceiling`.
    fn fit(&self, path: &str, size_bytes: i64, ceiling: f64) -> Option<&Usage> {
        self.usage.get(path).filter(|u| u.fits(size_bytes, ceiling))
    }
}

/// A cold-eligible item on hot storage, and the tier it's in.
struct Fill<'a> {
    eval: &'a ItemEval,
    from: &'a Tier,
}

/// Places fills until they are exhausted or until the completed phase has enough
/// room for the reclaim batch this fill phase can enable. As with reclaims,
/// same-phase destination reservations count immediately while source frees
/// become usable only by later phases.
fn attempt_fills(
    pending: &mut Vec<Fill>,
    pending_reclaims: &[Reclaim],
    reclaim_batch_goal: usize,
    tiers: &[Tier],
    working: &mut Space,
    phase: usize,
) -> Vec<MoveEntry> {
    let reclaim_target = reclaim_batch_target(
        pending,
        pending_reclaims,
        reclaim_batch_goal,
        tiers,
        working,
    );
    let mut capacity = working.clone();
    let mut entries = Vec::new();
    let mut still_pending = Vec::new();
    let mut fills = std::mem::take(pending).into_iter();
    for fill in fills.by_ref() {
        let ItemEval { item, eval } = fill.eval;
        let Some((to_tier, to_path)) =
            pick_destination(tiers, &capacity, &item.media_type, item.size_bytes)
        else {
            still_pending.push(fill);
            continue;
        };

        entries.push(MoveEntry {
            item: item.clone(),
            from_tier: fill.from.name.clone(),
            from_role: fill.from.role.clone(),
            from_path: item.root_folder_path.clone(),
            to_tier: to_tier.name.clone(),
            to_path: to_path.to_string(),
            phase,
            max_used_percent: to_tier.effective_max_used_percent(),
            score: eval.score,
            reasons: eval.reasons.clone(),
        });

        capacity.apply(to_path, item.size_bytes);
        working.apply(&item.root_folder_path, -item.size_bytes);
        working.apply(to_path, item.size_bytes);

        if reclaim_target > 0
            && reclaim::placeable_count(pending_reclaims, tiers, working) >= reclaim_target
        {
            break;
        }
    }
    still_pending.extend(fills);
    *pending = still_pending;
    entries
}

/// How many reclaims the subsequent phase could place if every independently
/// safe fill ran first, capped at the current geometric wave goal.
/// [`attempt_fills`] stops once it reaches that target, leaving additional fills
/// for later instead of delaying hot-bound work for no gain.
fn reclaim_batch_target(
    pending_fills: &[Fill],
    pending_reclaims: &[Reclaim],
    reclaim_batch_goal: usize,
    tiers: &[Tier],
    working: &Space,
) -> usize {
    if pending_reclaims.is_empty() {
        return 0;
    }
    let mut capacity = working.clone();
    let mut projected = working.clone();
    for fill in pending_fills {
        let item = &fill.eval.item;
        if let Some((_, to_path)) =
            pick_destination(tiers, &capacity, &item.media_type, item.size_bytes)
        {
            capacity.apply(to_path, item.size_bytes);
            projected.apply(&item.root_folder_path, -item.size_bytes);
            projected.apply(to_path, item.size_bytes);
        }
    }
    reclaim::placeable_count(pending_reclaims, tiers, &projected).min(reclaim_batch_goal)
}

/// Every cold-scored item currently sitting on a hot path, sorted
/// coldest-and-biggest first so a handful of large moves are preferred over many
/// small ones.
fn cold_candidates<'a>(
    input: Input<'a>,
    hot_paths: &HashMap<&str, &'a Tier>,
    cooldown: SignedDuration,
    min_move_bytes: i64,
) -> Vec<Fill<'a>> {
    let mut fills: Vec<Fill> = input
        .items
        .iter()
        .filter(|it| it.eval.decision == Decision::Cold && it.item.size_bytes >= min_move_bytes)
        .filter_map(|eval| {
            let from = *hot_paths.get(eval.item.root_folder_path.as_str())?;
            Some(Fill { eval, from })
        })
        .filter(|fill| {
            !input
                .history
                .in_cooldown(fill.eval.item.key(), cooldown, input.now)
        })
        .collect();
    fills.sort_by(|a, b| {
        let (a, b) = (a.eval, b.eval);
        b.eval
            .score
            .total_cmp(&a.eval.score)
            .then(b.item.size_bytes.cmp(&a.item.size_bytes))
    });
    fills
}

/// Finds the best cold-tier path to accept `size_bytes`. It first tries to find
/// room under each cold tier's target (the fill goal Coldarr actively packs
/// toward); if nothing has room there, it falls back to room under max (the hard
/// ceiling, used as a last resort so an item isn't stranded on hot storage just
/// because every tier is already past its preferred fill level). Either way, the
/// destination's max is never crossed. Among viable paths on a given pass, it
/// prefers the one that is already fullest, so satellites are packed one at a
/// time rather than spread thin.
fn pick_destination<'a>(
    tiers: &'a [Tier],
    space: &Space,
    media: &MediaType,
    size_bytes: i64,
) -> Option<(&'a Tier, &'a str)> {
    let fullest = |ceiling: fn(&Tier) -> f64| {
        let mut best = None;
        let mut best_used_percent = -1.0;
        let accepting = tiers
            .iter()
            .filter(|t| t.is_cold() && t.accepts_media_type(media));
        for tier in accepting {
            for path in &tier.paths {
                let Some(usage) = space.fit(path, size_bytes, ceiling(tier)) else {
                    continue;
                };
                if usage.used_percent > best_used_percent {
                    best_used_percent = usage.used_percent;
                    best = Some((tier, path.as_str()));
                }
            }
        }
        best
    };
    fullest(|t| t.target_used_percent).or_else(|| fullest(|t| t.max_used_percent))
}

const GIB: f64 = (1_u64 << 30) as f64;

fn gb(bytes: i64) -> f64 {
    bytes as f64 / GIB
}
