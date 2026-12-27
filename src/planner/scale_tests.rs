//! Whole-library plans: thousands of items over fleets shaped like real ones,
//! checked against invariants rather than exact moves.
//!
//!   - `spare_fleet`: 120 TB, a 20 TB hot drive and four cold drives of
//!     different sizes. Cold has room to spare, so nearly everything eligible
//!     moves.
//!   - `big_hot_fleet`: 149 TB, a 105 TB hot array against five small satellites
//!     (4x10 TB + 4 TB), most of them already past their max. Cold can absorb
//!     only a few percent of what hot wants to shed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::tests::{GB, cold, tier, usage};
use super::*;
use crate::history::Record;
use crate::model::{ArrApp, DEFAULT_HOT_MAX_USED_PERCENT, Key};

const TB: u64 = 1 << 40;

/// One physical disk. Each carries two configured root folders, one for TV and
/// one for movies, that really share a single pool of capacity - the layout a
/// real deployment has, and the one that catches the same free bytes being
/// counted once per root folder.
struct Drive {
    name: &'static str,
    hot: bool,
    total_tb: u64,
    used_pct: f64,
}

impl Drive {
    fn tv(&self) -> String {
        format!("/{}/tv", self.name)
    }

    fn movies(&self) -> String {
        format!("/{}/movies", self.name)
    }

    fn total(&self) -> u64 {
        self.total_tb * TB
    }

    fn used(&self) -> u64 {
        (self.total() as f64 * self.used_pct / 100.0) as u64
    }
}

const fn drive(name: &'static str, total_tb: u64, used_pct: f64) -> Drive {
    Drive {
        name,
        hot: false,
        total_tb,
        used_pct,
    }
}

/// Hot starts past the default ceiling, though it has far more raw bytes free
/// than any single reclaim needs. Nothing can be reclaimed onto it until fills
/// bring it back under the ceiling.
const fn hot_drive(total_tb: u64) -> Drive {
    Drive {
        hot: true,
        ..drive("hot", total_tb, 98.6)
    }
}

/// The sizes are deliberately unequal so destination selection has to actually
/// choose between drives rather than getting the same answer whatever it does.
fn spare_fleet() -> Vec<Drive> {
    vec![
        hot_drive(20),
        drive("a", 40, 61.0),
        drive("b", 32, 88.4),
        // Already past its own 95% max - it must never be picked, only drained
        // by reclaims.
        drive("c", 18, 95.7),
        drive("d", 10, 41.0),
    ]
}

/// The inverted-pyramid shape where hot wants to shed far more than cold can
/// ever take: the planner has to pack the scraps correctly, reclaim what it
/// must, and account for the large remainder it cannot place, all in one pass.
fn big_hot_fleet() -> Vec<Drive> {
    vec![
        hot_drive(105),
        drive("1", 10, 62.0),
        drive("2", 10, 88.7),
        // Drainable, never fillable.
        drive("3", 10, 95.7),
        drive("4", 10, 99.1),
        drive("5", 4, 99.1),
    ]
}

/// A tiny deterministic generator, so the libraries below are byte-for-byte
/// identical on every run and every machine. The point is a repeatable library
/// of realistic shape, not statistical randomness.
struct Rng(u64);

impl Rng {
    /// A value in [0, n).
    fn roll(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// The generated library plus the bookkeeping the assertions need: which items
/// were made ineligible on purpose, and which should move.
struct Fleet {
    drives: Vec<Drive>,
    tiers: Vec<Tier>,
    usage: UsageMap,
    volume_of: BTreeMap<String, u64>,
    items: Vec<ItemEval>,
    in_cooldown: HashSet<Key>,
    /// Every item the planner should at least have considered: cold-scored items
    /// on hot that clear cooldown and the minimum move size, plus grow-risk
    /// items sitting on cold.
    eligible: HashMap<Key, String>,
    now: Time,
}

/// Fills every drive with items until roughly 92% of its used bytes are
/// accounted for - the remaining ~8% stands in for content Coldarr doesn't
/// manage (music, protected libraries, filesystem overhead), so item sizes never
/// have to add up to a disk's used bytes exactly.
fn fleet(drives: Vec<Drive>) -> Fleet {
    let mut fleet = Fleet {
        tiers: Vec::new(),
        usage: UsageMap::new(),
        volume_of: BTreeMap::new(),
        items: Vec::new(),
        in_cooldown: HashSet::new(),
        eligible: HashMap::new(),
        now: Time::now(),
        drives,
    };
    let mut rng = Rng(20_260_806);
    let mut cold_on_hot = 0;
    for (device, d) in (100..).zip(&fleet.drives) {
        for (path, media) in [(d.tv(), MediaType::Tv), (d.movies(), MediaType::Movie)] {
            let name = format!("{}-{media}", d.name);
            fleet.tiers.push(if d.hot {
                tier(&name, TierRole::Hot, &[&path], &[media])
            } else {
                cold(&name, &[&path], &[media], 92.0, 95.0)
            });
            fleet.usage.insert(path.clone(), usage(d.total(), d.used()));
            fleet.volume_of.insert(path, device);
        }

        let mut budget = (d.used() * 92 / 100) as i64;
        while budget > 0 {
            let id = fleet.items.len() as i64;
            let mut item = if rng.roll(2) == 0 {
                MediaItem {
                    arr_app: ArrApp::Sonarr,
                    id,
                    media_type: MediaType::Tv,
                    title: format!("Series {id}"),
                    root_folder_path: d.tv(),
                    size_bytes: ((5 + rng.roll(115)) * GB) as i64,
                    ..MediaItem::default()
                }
            } else {
                MediaItem {
                    id,
                    title: format!("Movie {id}"),
                    root_folder_path: d.movies(),
                    size_bytes: ((2 + rng.roll(28)) * GB) as i64,
                    ..MediaItem::default()
                }
            };

            let mut eligible = false;
            let decision = if d.hot {
                match rng.roll(100) {
                    0..5 => Decision::Protected,
                    5..30 => Decision::Hot,
                    _ => {
                        cold_on_hot += 1;
                        if cold_on_hot % 23 == 0 {
                            item.size_bytes = GB as i64 / 2; // under the 1 GB minimum
                        } else if cold_on_hot % 17 == 0 {
                            fleet.in_cooldown.insert(item.key());
                        } else {
                            eligible = true;
                        }
                        Decision::Cold
                    }
                }
            } else {
                match rng.roll(100) {
                    0 => item.upcoming = true,
                    1 | 2 => {
                        item.monitored = true;
                        item.quality_cutoff_not_met = true;
                    }
                    _ => {}
                }
                eligible = item.upcoming || item.quality_cutoff_not_met;
                if eligible {
                    Decision::Hot
                } else {
                    Decision::Cold
                }
            };
            if eligible {
                fleet.eligible.insert(item.key(), item.title.clone());
            }
            budget -= item.size_bytes;
            let eval = Evaluation {
                decision,
                score: (40 + rng.roll(60)) as f64,
                reasons: Vec::new(),
            };
            fleet.items.push(ItemEval { item, eval });
        }
    }
    assert!(
        fleet.items.len() >= 2000,
        "only {} items",
        fleet.items.len()
    );
    fleet
}

/// What the checks observed, for a caller to make its own fleet-specific
/// assertions on top.
struct Outcome {
    placed: usize,
    leftovers: usize,
    /// The highest used-percent each drive reached at any point during the plan,
    /// not just where it ended. Interleaved reclaims can pull items back off
    /// cold before later fills use the room, so the peak is what shows how
    /// tightly each drive was actually filled.
    peak: BTreeMap<String, f64>,
    first_fill_to: String,
    hot_after: f64,
}

/// Capacity of one physical drive. Deliberately independent of the planner's own
/// bookkeeping: the replay is meant to catch defects in that, so sharing the
/// implementation under test would let the same bug agree with itself.
#[derive(Clone, Copy)]
struct Capacity {
    used: u64,
    free: u64,
}

impl Capacity {
    fn percent(self) -> f64 {
        self.used as f64 / (self.used + self.free) as f64 * 100.0
    }
}

fn drive_of(path: &str) -> &str {
    path.split('/').nth(1).unwrap()
}

impl Fleet {
    /// Plans the fleet and asserts everything that must hold for any fleet,
    /// whatever its shape: legal moves only, no double moves, ceilings respected
    /// at the moment of every placement, shared-volume capacity never spent
    /// twice, reclaims ordered after the fills that make room for them, a plan
    /// shallow enough for the mover to still overlap drives, and every eligible
    /// item accounted for either in the plan or in a warning. `max_phases` is the
    /// budget for how deep the fill/reclaim dependency chain is allowed to get
    /// on this fleet.
    fn check(&self, max_phases: usize) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/history.json", dir.path().display());
        let moved: Vec<Record> = self
            .in_cooldown
            .iter()
            .map(|key| Record {
                arr_app: key.arr_app,
                item_id: key.id,
                title: String::new(),
                from_tier: String::new(),
                from_path: String::new(),
                to_tier: String::new(),
                to_path: String::new(),
                size_bytes: 0,
                moved_at: self.now.minus(days(3)),
            })
            .collect();
        std::fs::write(&path, serde_json::to_vec(&moved).unwrap()).unwrap();
        let plan = build(Input {
            tiers: &self.tiers,
            usage: &self.usage,
            volume_of: &self.volume_of,
            items: &self.items,
            history: &history::Store::load(&path).unwrap(),
            policy: &PolicyConfig {
                cooldown_days: 30,
                min_move_size_gb: 1.0,
                ..PolicyConfig::default()
            },
            now: self.now,
        });

        let leftovers = self.check_moves_are_legal(&plan);
        self.check_order(&plan, max_phases);
        let peak = self.replay(&plan);
        check_warnings(&plan, &leftovers);

        let first_fill = plan.entries.iter().find(|e| e.from_role == TierRole::Hot);
        let outcome = Outcome {
            placed: plan.entries.len(),
            leftovers: leftovers.len(),
            peak,
            first_fill_to: drive_of(&first_fill.unwrap().to_path).to_string(),
            hot_after: plan.final_usage["/hot/tv"].used_percent,
        };
        // Drives that started past their own max are only ever drained.
        for d in self.drives.iter().filter(|d| !d.hot && d.used_pct > 95.0) {
            let peak = outcome.peak[d.name];
            assert!(
                peak <= d.used_pct + 0.0001,
                "{} was filled to {peak:.2}%",
                d.name
            );
        }
        outcome
    }

    /// Every move must be a legal one for that specific item, and no item may be
    /// moved twice in a single plan. Returns the eligible items left out.
    fn check_moves_are_legal(&self, plan: &Plan) -> HashMap<Key, String> {
        let tier_of = |path: &str| {
            let found = self.tiers.iter().find(|t| t.paths[0] == path);
            found.unwrap_or_else(|| panic!("{path} is in no tier"))
        };
        let mut leftovers = self.eligible.clone();
        for e in &plan.entries {
            let removed = leftovers.remove(&e.item.key());
            assert!(
                removed.is_some(),
                "{:?} moved twice or was never eligible",
                e.item.title
            );
            let (from, to) = (tier_of(&e.from_path), tier_of(&e.to_path));
            assert!(to.accepts_media_type(&e.item.media_type));
            assert_ne!(from.role, to.role, "neither a fill nor a reclaim: {e:?}");
            assert_eq!(e.from_role, from.role);
            assert_eq!(e.max_used_percent, to.effective_max_used_percent());
        }
        leftovers
    }

    fn check_order(&self, plan: &Plan, max_phases: usize) {
        let position = |role| {
            plan.entries
                .iter()
                .position(|e| e.from_role == role)
                .unwrap()
        };
        let first_reclaim = position(TierRole::Cold);
        let first_fill = position(TierRole::Hot);
        // Hot starts above its ceiling in every fleet, so the first reclaim
        // genuinely needs an earlier fill phase. Once enough room is available,
        // however, reclaims should run before unrelated remaining fills instead
        // of being bunched at the end of the plan.
        assert!(plan.entries[first_fill].phase < plan.entries[first_reclaim].phase);
        assert!(
            plan.entries[first_reclaim..]
                .iter()
                .any(|e| e.from_role == TierRole::Hot),
            "all reclaims were delayed until after every fill"
        );

        // The mover runs phases strictly one after another, waiting for each to
        // fully land - settle included - before starting the next, so phase
        // count is a hard cap on how much of a plan can overlap across drives.
        // How deep the chain gets is a property of the fleet, not of the library
        // size: when cold has room, one round of fills is enough and everything
        // resolves in two or three phases. When cold is nearly full, fills and
        // reclaims feed each other - fills free hot room, the reclaims that
        // unlocks free cold room, which unlocks more fills - and the chain runs
        // as many rounds deep as that ping-pong lasts. The point is that it stays
        // bounded by the real dependency chain and never approaches the
        // candidate count.
        assert!(plan.entries.is_sorted_by_key(|e| e.phase));
        let phases: BTreeSet<usize> = plan.entries.iter().map(|e| e.phase).collect();
        assert!(phases.len() <= max_phases, "{} mover phases", phases.len());
    }

    /// Replays at actual phase boundaries. Every destination in a phase is
    /// checked against the phase's starting usage plus other destination
    /// reservations, never against source bytes another concurrent move only
    /// promises to free. This independently catches unsafe same-phase credit as
    /// well as aggregate ceiling and writable-space overshoots.
    fn replay(&self, plan: &Plan) -> BTreeMap<String, f64> {
        let mut drives: BTreeMap<String, Capacity> = self
            .drives
            .iter()
            .map(|d| {
                let (used, free) = (d.used(), d.total() - d.used());
                (d.name.to_string(), Capacity { used, free })
            })
            .collect();
        let mut peak: BTreeMap<String, f64> = drives
            .iter()
            .map(|(name, c)| (name.clone(), c.percent()))
            .collect();
        for phase in plan.entries.chunk_by(|a, b| a.phase == b.phase) {
            let mut reserved = drives.clone();
            for e in phase {
                let size = e.item.size_bytes as u64;
                let to = reserved.get_mut(drive_of(&e.to_path)).unwrap();
                assert!(
                    size <= to.free,
                    "{:?} needs more than {} has free",
                    e.item.title,
                    e.to_path
                );
                to.used += size;
                to.free -= size;
                assert!(
                    to.percent() <= e.max_used_percent,
                    "{:?} overfills {}",
                    e.item.title,
                    e.to_path
                );
            }
            // Once the whole phase has settled, both sides become visible to the
            // next one.
            for e in phase {
                let size = e.item.size_bytes as u64;
                let from = drives.get_mut(drive_of(&e.from_path)).unwrap();
                from.used -= size;
                from.free += size;
                let to = drives.get_mut(drive_of(&e.to_path)).unwrap();
                to.used += size;
                to.free -= size;
            }
            for (name, c) in &drives {
                let peak = peak.get_mut(name).unwrap();
                *peak = peak.max(c.percent());
            }
        }

        // The two root folders on a drive are one pool of bytes: they must stay
        // in lockstep, and the planner's own projection must agree with this
        // replay. Disagreement here is free space spent twice.
        for d in &self.drives {
            let projected = &plan.final_usage[&d.tv()];
            assert_eq!(projected, &plan.final_usage[&d.movies()]);
            let replayed = drives[d.name];
            assert_eq!(
                (projected.used_bytes, projected.free_bytes),
                (replayed.used, replayed.free),
                "{}",
                d.name
            );
        }
        peak
    }

    /// Asserts the plan opened the cold drive that was already fullest while
    /// still under target, rather than spreading the first moves over emptier
    /// ones.
    fn check_packs_fullest_drive_first(&self, outcome: &Outcome) {
        let fullest = self
            .drives
            .iter()
            .filter(|d| !d.hot && d.used_pct <= 92.0)
            .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct))
            .unwrap();
        assert_eq!(outcome.first_fill_to, fullest.name);
        assert!(outcome.peak[fullest.name] >= 91.5);
    }
}

/// Whatever could not be placed has to be named in a warning - one per leftover,
/// no more (a per-round warning would report the same item several times,
/// including ones that later succeeded). With hundreds of candidates retried
/// across rounds, the failure mode that matters is the silent one: an item
/// dropped between rounds that nobody notices is missing from a 300-move plan.
fn check_warnings(plan: &Plan, leftovers: &HashMap<Key, String>) {
    let named: BTreeSet<&str> = plan
        .warnings
        .iter()
        .map(|w| w.split('"').nth(1).unwrap())
        .collect();
    let expected: BTreeSet<&str> = leftovers.values().map(String::as_str).collect();
    assert_eq!(named, expected);
    assert_eq!(plan.warnings.len(), leftovers.len());
}

#[test]
fn a_large_library_with_cold_room_to_spare() {
    let fleet = fleet(spare_fleet());
    assert_eq!(fleet.drives.iter().map(|d| d.total_tb).sum::<u64>(), 120);
    // The first newly enabled reclaim runs eagerly; subsequent goals grow 4x, so
    // hundreds of moves still fit in a single-digit number of phases rather than
    // one phase per reclaim.
    let outcome = fleet.check(10);
    fleet.check_packs_fullest_drive_first(&outcome);

    // Packing concentrates: b (88.4%, fullest under target) is filled to target
    // first, a (61%) takes the overflow, and d is never opened while a still has
    // target room.
    assert!(outcome.peak["a"] <= 92.0001);
    assert!(outcome.peak["d"] <= 41.0001 || outcome.peak["a"] >= 91.5);
    // The library entirely finds a home.
    assert_eq!(outcome.leftovers, 0);
}

/// Cold can take only a few TB of the tens of TB hot wants to shed, so almost
/// every invariant is exercised under scarcity instead of plenty: the scraps of
/// room have to be packed correctly, the reclaims still have to happen, and the
/// very large remainder has to be reported rather than silently dropped.
#[test]
fn a_large_library_on_big_hot_with_small_cold_satellites() {
    let fleet = fleet(big_hot_fleet());
    assert_eq!(fleet.drives.iter().map(|d| d.total_tb).sum::<u64>(), 149);
    let outcome = fleet.check(10);
    fleet.check_packs_fullest_drive_first(&outcome);

    // Only drives 1 and 2 can take anything at all, and between them that is a
    // few TB - so the plan must be mostly leftovers, and both should end up
    // packed to their 95% max rather than stopping at target while candidates go
    // unplaced.
    assert!(outcome.leftovers >= fleet.items.len() / 4);
    assert!(outcome.peak["1"] >= 94.5 && outcome.peak["2"] >= 94.5);
    // Hot is 98.6% full and cold is nearly untouchable, yet grow-risk items still
    // have to come back off cold - the few TB of fills must be enough to get hot
    // under its ceiling first.
    assert!(outcome.hot_after <= DEFAULT_HOT_MAX_USED_PERCENT);
}

/// Every cold drive is pushed to or past its target, so the only room left
/// anywhere is the sliver between target and max. Unlike the big-hot fleet, no
/// single drive is roomy, so the fallback-to-max pass has to do all the work.
#[test]
fn a_large_library_reports_every_item_it_cannot_place() {
    let mut drives = spare_fleet();
    for d in &mut drives {
        match d.name {
            "a" | "d" => d.used_pct = 94.0,
            "b" => d.used_pct = 94.5,
            _ => {}
        }
    }
    // This is the fleet that makes fills and reclaims feed each other: each
    // handful of fills unlocks a handful of reclaims, which frees cold room for
    // the next handful of fills. That is a real dependency chain - the mover
    // genuinely cannot run these in parallel - but it costs a full
    // settle-and-wait per wave, so it must stay in the low tens rather than
    // growing with the hundreds of candidates competing here.
    let outcome = fleet(drives).check(36);
    assert!(outcome.placed + outcome.leftovers >= 300);
    assert!(outcome.leftovers > 0);
}
