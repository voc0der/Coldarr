use std::collections::BTreeMap;

use super::*;
use crate::config::MediaServer;
use crate::history::Record;
use crate::model::{ArrApp, DEFAULT_HOT_MAX_USED_PERCENT, Key};
use crate::scoring;

pub const GB: u64 = 1 << 30;
const BOTH: &[MediaType] = &[MediaType::Movie, MediaType::Tv];
const TV: &[MediaType] = &[MediaType::Tv];
const MOVIE: &[MediaType] = &[MediaType::Movie];

/// Usage of a drive, in bytes.
pub fn usage(total: u64, used: u64) -> Usage {
    Usage {
        total_bytes: total,
        used_bytes: used,
        free_bytes: total - used,
        used_percent: used as f64 / total as f64 * 100.0,
        ..Usage::default()
    }
}

/// Usage of a drive, in GB.
fn gb_used(total: u64, used: u64) -> Usage {
    usage(total * GB, used * GB)
}

pub fn tier(name: &str, role: TierRole, paths: &[&str], media: &[MediaType]) -> Tier {
    Tier {
        name: name.into(),
        role,
        paths: paths.iter().map(ToString::to_string).collect(),
        media: media.to_vec(),
        ..Tier::default()
    }
}

fn hot(name: &str, path: &str, media: &[MediaType], max: f64) -> Tier {
    Tier {
        max_used_percent: max,
        ..tier(name, TierRole::Hot, &[path], media)
    }
}

pub fn cold(name: &str, paths: &[&str], media: &[MediaType], target: f64, max: f64) -> Tier {
    Tier {
        target_used_percent: target,
        max_used_percent: max,
        ..tier(name, TierRole::Cold, paths, media)
    }
}

fn movie_tiers() -> Vec<Tier> {
    vec![
        hot("hot", "/hot", BOTH, 0.0),
        cold("cold-movies", &["/cold1", "/cold2"], MOVIE, 92.0, 95.0),
    ]
}

fn tv_tiers() -> Vec<Tier> {
    vec![
        hot("hot", "/hot", BOTH, 0.0),
        cold("cold-tv", &["/cold1"], TV, 92.0, 95.0),
    ]
}

fn scored(decision: Decision, score: f64) -> Evaluation {
    Evaluation {
        decision,
        score,
        reasons: vec!["the reason".into()],
    }
}

/// A cold-eligible movie on hot storage. A higher ID scores colder.
fn cold_movie(id: i64, title: &str, size_bytes: u64) -> ItemEval {
    ItemEval {
        item: MediaItem {
            id,
            title: title.into(),
            root_folder_path: "/hot".into(),
            size_bytes: size_bytes as i64,
            ..MediaItem::default()
        },
        eval: scored(Decision::Cold, 50.0 + id as f64),
    }
}

/// A series sitting at `path`, scored hot.
fn show(id: i64, title: &str, path: &str, size_gb: u64) -> ItemEval {
    ItemEval {
        item: MediaItem {
            arr_app: ArrApp::Sonarr,
            id,
            media_type: MediaType::Tv,
            title: title.into(),
            root_folder_path: path.into(),
            size_bytes: (size_gb * GB) as i64,
            ..MediaItem::default()
        },
        eval: scored(Decision::Hot, 0.0),
    }
}

fn cold_show(id: i64, title: &str, path: &str, size_gb: u64, score: f64) -> ItemEval {
    ItemEval {
        eval: scored(Decision::Cold, score),
        ..show(id, title, path, size_gb)
    }
}

fn upcoming(id: i64, title: &str, path: &str, size_gb: u64) -> ItemEval {
    let mut it = show(id, title, path, size_gb);
    it.item.upcoming = true;
    it
}

fn cutoff_unmet(id: i64, title: &str, path: &str, size_gb: u64) -> ItemEval {
    let mut it = show(id, title, path, size_gb);
    it.item.monitored = true;
    it.item.quality_cutoff_not_met = true;
    it
}

/// A Jellyfin-favorited series. A Favorite is an explicit user statement that
/// this title belongs on fast storage, so scoring hands the planner Hot (see
/// `scoring::evaluate`) - it is only Protected when something stricter
/// (never-move tag, active import) also applies.
fn favorite(id: i64, title: &str, path: &str, size_gb: u64) -> ItemEval {
    let mut it = show(id, title, path, size_gb);
    it.item.monitored = true;
    it.item.has_file = true;
    it.item.favorite = Some(MediaServer::Jellyfin);
    it
}

struct Case {
    tiers: Vec<Tier>,
    usage: UsageMap,
    volume_of: BTreeMap<String, u64>,
    items: Vec<ItemEval>,
    policy: PolicyConfig,
    /// When each item was last moved.
    moved: Vec<(Key, SignedDuration)>,
}

impl Case {
    fn new(tiers: Vec<Tier>, usage: &[(&str, Usage)], items: Vec<ItemEval>) -> Case {
        Case {
            tiers,
            usage: usage
                .iter()
                .map(|(path, u)| (path.to_string(), u.clone()))
                .collect(),
            volume_of: BTreeMap::new(),
            items,
            policy: PolicyConfig {
                cooldown_days: 30,
                min_move_size_gb: 1.0,
                ..PolicyConfig::default()
            },
            moved: Vec::new(),
        }
    }

    fn shared(mut self, paths: &[&str]) -> Case {
        let dev = 42 + self.volume_of.len() as u64;
        for path in paths {
            self.volume_of.insert(path.to_string(), dev);
        }
        self
    }

    fn build(&self) -> Plan {
        let dir = tempfile::tempdir().unwrap();
        let history =
            history::Store::load(&format!("{}/history.json", dir.path().display())).unwrap();
        let now = Time::now();
        for (key, ago) in &self.moved {
            let record = Record {
                arr_app: key.arr_app,
                item_id: key.id,
                title: String::new(),
                from_tier: String::new(),
                from_path: String::new(),
                to_tier: String::new(),
                to_path: String::new(),
                size_bytes: 0,
                moved_at: now.minus(*ago),
            };
            history.append(record).unwrap();
        }
        build(Input {
            tiers: &self.tiers,
            usage: &self.usage,
            volume_of: &self.volume_of,
            items: &self.items,
            history: &history,
            policy: &self.policy,
            now,
        })
    }

    #[track_caller]
    fn assert_nothing_moves(&self, warnings: usize) {
        let plan = self.build();
        assert_eq!(plan.entries, []);
        assert_eq!(plan.warnings.len(), warnings, "{:?}", plan.warnings);
        assert_eq!(plan.final_usage, self.usage);
    }
}

fn find<'a>(plan: &'a Plan, title: &str) -> &'a MoveEntry {
    let found = plan.entries.iter().find(|e| e.item.title == title);
    found.unwrap_or_else(|| panic!("{title} isn't in the plan: {plan:#?}"))
}

/// (title, from path, to path), in plan order.
fn moves(plan: &Plan) -> Vec<(&str, &str, &str)> {
    plan.entries
        .iter()
        .map(|e| {
            (
                e.item.title.as_str(),
                e.from_path.as_str(),
                e.to_path.as_str(),
            )
        })
        .collect()
}

fn gb_placed(plan: &Plan) -> BTreeMap<&str, u64> {
    let mut placed = BTreeMap::new();
    for e in &plan.entries {
        *placed.entry(e.to_path.as_str()).or_default() += e.item.size_bytes as u64 / GB;
    }
    placed
}

/// Roomy hot and cold storage.
fn roomy() -> [(&'static str, Usage); 2] {
    [("/hot", gb_used(1000, 100)), ("/cold1", gb_used(1000, 100))]
}

#[test]
fn a_full_hot_tier_alone_moves_nothing() {
    let mut it = cold_movie(1, "Hot Movie", 20 * GB);
    it.eval = scored(Decision::Hot, 0.0);
    let usage = [
        ("/hot", gb_used(1000, 950)),
        ("/cold1", gb_used(1000, 100)),
        ("/cold2", gb_used(1000, 100)),
    ];
    Case::new(movie_tiers(), &usage, vec![it]).assert_nothing_moves(0);
}

#[test]
fn cold_items_move_however_empty_hot_is_coldest_first() {
    let usage = [
        ("/hot", gb_used(1000, 100)),
        ("/cold1", gb_used(1000, 100)),
        ("/cold2", gb_used(1000, 100)),
    ];
    let items = vec![
        cold_movie(1, "Movie A", 60 * GB),
        cold_movie(2, "Movie B", 60 * GB),
    ];
    let plan = Case::new(movie_tiers(), &usage, items).build();
    assert_eq!(
        moves(&plan),
        [("Movie B", "/hot", "/cold1"), ("Movie A", "/hot", "/cold1")]
    );
    let first = &plan.entries[0];
    assert_eq!(
        (first.from_tier.as_str(), first.to_tier.as_str()),
        ("hot", "cold-movies")
    );
    assert_eq!(first.from_role, TierRole::Hot);
    assert_eq!((first.score, first.max_used_percent), (52.0, 95.0));
    assert_eq!(first.reasons, ["the reason"]);
}

#[test]
fn equally_cold_items_go_biggest_first() {
    let mut items = vec![
        cold_movie(1, "Small", 2 * GB),
        cold_movie(2, "Too small to bother", GB / 2),
        cold_movie(3, "Big", 20 * GB),
    ];
    for it in &mut items {
        it.eval.score = 50.0;
    }
    let usage = [("/hot", gb_used(1000, 100)), ("/cold1", gb_used(1000, 100))];
    let plan = Case::new(movie_tiers(), &usage, items).build();
    assert_eq!(
        moves(&plan),
        [("Big", "/hot", "/cold1"), ("Small", "/hot", "/cold1")]
    );
}

/// /cold2 would also technically fit under its max, but /cold1 has room under
/// target - target-eligible destinations always win over a max-only fallback,
/// regardless of relative fullness.
#[test]
fn room_under_target_beats_room_under_max() {
    let usage = [
        ("/hot", gb_used(1000, 500)),
        ("/cold1", gb_used(100, 50)),
        ("/cold2", gb_used(100, 93)),
    ];
    let plan = Case::new(movie_tiers(), &usage, vec![cold_movie(1, "Movie A", GB)]).build();
    assert_eq!(moves(&plan), [("Movie A", "/hot", "/cold1")]);
}

#[test]
fn falls_back_to_max_when_no_target_has_room() {
    let usage = [
        ("/hot", gb_used(1000, 500)),
        ("/cold1", gb_used(100, 93)), // 2 GB left under its max
        ("/cold2", gb_used(100, 94)), // 1 GB left under its max
    ];
    let items = vec![cold_movie(1, "Movie A", 3 * GB / 2)];
    let plan = Case::new(movie_tiers(), &usage, items).build();
    assert_eq!(moves(&plan), [("Movie A", "/hot", "/cold1")]);
    assert!(plan.final_usage["/cold1"].used_percent <= 95.0);
}

#[test]
fn never_exceeds_max_even_as_a_fallback() {
    let usage = [
        ("/hot", gb_used(1000, 500)),
        ("/cold1", gb_used(100, 94)),
        ("/cold2", gb_used(100, 94)),
    ];
    let case = Case::new(
        movie_tiers(),
        &usage,
        vec![cold_movie(1, "Big \"Movie\"", 50 * GB)],
    );
    case.assert_nothing_moves(1);
    assert_eq!(
        case.build().warnings,
        [r#"no cold destination has room for "Big \"Movie\"" (movie, 50.00 GB)"#]
    );
}

#[test]
fn respects_cooldown() {
    let usage = [("/hot", gb_used(1000, 500)), ("/cold1", gb_used(1000, 100))];
    let it = cold_movie(1, "Movie A", 60 * GB);
    let key = it.item.key();
    let mut case = Case::new(movie_tiers(), &usage, vec![it]);
    case.moved = vec![(key, days(5))];
    case.assert_nothing_moves(0);
    case.moved = vec![(key, days(31))];
    assert_eq!(case.build().entries.len(), 1);
}

/// /cold1 and /cold-shared are different tiers/paths but the same physical
/// volume - moving into one must reduce the other's room too, or the planner
/// would double-count 50 GB of free space as 100 GB.
#[test]
fn paths_on_one_volume_share_its_capacity() {
    let tiers = vec![
        hot("hot", "/hot", MOVIE, 0.0),
        cold("cold-a", &["/cold1"], MOVIE, 92.0, 95.0),
        cold("cold-b", &["/cold-shared"], MOVIE, 92.0, 95.0),
    ];
    let usage = [
        ("/hot", gb_used(1000, 500)),
        ("/cold1", gb_used(100, 50)),
        ("/cold-shared", gb_used(100, 50)),
    ];
    let items = vec![
        cold_movie(1, "Movie A", 40 * GB),
        cold_movie(2, "Movie B", 40 * GB),
    ];
    let plan = Case::new(tiers, &usage, items)
        .shared(&["/cold1", "/cold-shared"])
        .build();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.warnings.len(), 1);
    assert_eq!(plan.final_usage["/cold1"], plan.final_usage["/cold-shared"]);
    assert_eq!(plan.final_usage["/cold1"].used_bytes, 90 * GB);
}

#[test]
fn an_unavailable_destination_is_not_assumed_empty() {
    let usage = [("/hot", gb_used(1000, 500))];
    Case::new(
        movie_tiers(),
        &usage,
        vec![cold_movie(1, "Movie A", 60 * GB)],
    )
    .assert_nothing_moves(1);
}

#[test]
fn an_unavailable_source_is_not_planned_from() {
    let usage = [
        ("/cold1", gb_used(1000, 100)),
        ("/cold2", gb_used(1000, 100)),
    ];
    let case = Case::new(
        movie_tiers(),
        &usage,
        vec![cold_movie(1, "Movie A", 5 * GB)],
    );
    case.assert_nothing_moves(1);
    assert_eq!(
        case.build().warnings,
        ["skipping hot path /hot: not available (failed existence/mount check)"]
    );

    let usage = [("/hot", gb_used(1000, 100))];
    Case::new(tv_tiers(), &usage, vec![upcoming(1, "Show", "/cold1", 5)]).assert_nothing_moves(0);
}

#[test]
fn a_move_never_spends_space_its_own_phase_only_promises_to_free() {
    let tiers = vec![
        hot("hot-tv", "/hot-tv", TV, 0.0),
        hot("hot-movies", "/hot-movies", MOVIE, 0.0),
        cold("cold-tv", &["/cold-tv"], TV, 100.0, 100.0),
        cold("cold-movies", &["/cold-movies"], MOVIE, 100.0, 100.0),
    ];
    let mut movie = cold_movie(50, "Movie", 10 * GB);
    movie.item.root_folder_path = "/hot-movies".into();
    let show = cold_show(1, "Show", "/hot-tv", 10, 90.0);
    let usage = [
        ("/hot-tv", gb_used(100, 50)),
        ("/hot-movies", gb_used(100, 95)),
        ("/cold-tv", gb_used(100, 95)), // same device: only 5 GB free initially
        ("/cold-movies", gb_used(100, 10)),
    ];
    let plan = Case::new(tiers, &usage, vec![movie, show])
        .shared(&["/hot-movies", "/cold-tv"])
        .build();
    assert_eq!(plan.entries.len(), 2);
    assert!(find(&plan, "Movie").phase < find(&plan, "Show").phase);
}

/// Reproduces a real incident: a filesystem with a reserved-blocks margin (e.g.
/// ext4's default 5% root-reserved blocks) reports less free space (what a
/// writer can actually use) than total minus used would suggest. If the ceiling
/// check divides by the raw total instead of used+free, it can accept an item
/// that looks like it fits by nominal-capacity math but doesn't actually fit in
/// the space a writer can reach - which is exactly what let a prior plan
/// overshoot its configured max and run a cold drive to `df -h` 100% while
/// Coldarr's own projection still showed headroom.
#[test]
fn respects_real_free_space_not_the_raw_total() {
    // A 100% policy ceiling deliberately removes percentage as the reason to
    // reject this move. Only the writer-visible free space check can do it.
    let tiers = vec![
        hot("hot", "/hot", BOTH, 0.0),
        cold("cold", &["/cold1"], MOVIE, 100.0, 100.0),
    ];
    let reserved = Usage {
        total_bytes: 100 * GB,
        used_bytes: 90 * GB,
        free_bytes: 5 * GB,
        used_percent: 90.0 / 95.0 * 100.0,
        ..Usage::default()
    };
    let usage = [("/hot", gb_used(1000, 500)), ("/cold1", reserved)];
    // Bigger than the real 5 GB free. Projected free space is floored at zero,
    // so without a direct check this appears to land at exactly 100%.
    Case::new(tiers, &usage, vec![cold_movie(1, "Movie A", 6 * GB)]).assert_nothing_moves(1);
}

/// A filesystem can report a size of zero (some network mounts do), or free
/// space beyond its own size (a dataset drawing on a shared pool). Neither says
/// how full a move would leave it, so nothing is planned there - on cold storage
/// or hot.
#[test]
fn never_picks_a_destination_it_cannot_measure() {
    let oversized = Usage {
        total_bytes: 100 * GB,
        used_bytes: 60 * GB,
        free_bytes: 100 * GB,
        used_percent: 37.5,
        ..Usage::default()
    };
    for bad in [Usage::default(), oversized] {
        let usage = [
            ("/hot", gb_used(1000, 500)),
            ("/cold1", bad.clone()),
            ("/cold2", bad.clone()),
        ];
        Case::new(
            movie_tiers(),
            &usage,
            vec![cold_movie(1, "Movie A", 50 * GB)],
        )
        .assert_nothing_moves(1);
        let usage = [("/hot", bad), ("/cold1", gb_used(1000, 100))];
        Case::new(
            tv_tiers(),
            &usage,
            vec![upcoming(1, "Show A", "/cold1", 50)],
        )
        .assert_nothing_moves(1);
    }
}

#[test]
fn misplaced_items_on_cold_come_back_to_hot() {
    let cases = [
        (upcoming(1, "Show", "/cold1", 5), "upcoming - "),
        (
            cutoff_unmet(1, "Show", "/cold1", 5),
            "quality cutoff not met - ",
        ),
        (
            favorite(1, "Show", "/cold1", 5),
            "marked Favorite in Jellyfin - ",
        ),
    ];
    for (it, reason) in cases {
        let plan = Case::new(tv_tiers(), &roomy(), vec![it]).build();
        assert_eq!(moves(&plan), [("Show", "/cold1", "/hot")]);
        let e = &plan.entries[0];
        assert_eq!(
            (e.from_tier.as_str(), e.to_tier.as_str()),
            ("cold-tv", "hot")
        );
        assert_eq!(e.from_role, TierRole::Cold);
        assert_eq!(e.max_used_percent, DEFAULT_HOT_MAX_USED_PERCENT);
        assert!(e.reasons[0].starts_with(reason), "{:?}", e.reasons);
    }
}

/// Protected stays absolute: a title that is mid-import or tagged never-move
/// isn't reclaimed however much it would otherwise belong on hot, and isn't an
/// unplaced candidate to warn about either.
#[test]
fn protected_items_are_never_reclaimed() {
    for mut it in [
        upcoming(1, "Show", "/cold1", 5),
        cutoff_unmet(1, "Show", "/cold1", 5),
        favorite(1, "Show", "/cold1", 5),
    ] {
        it.eval = scored(Decision::Protected, 0.0);
        Case::new(tv_tiers(), &roomy(), vec![it]).assert_nothing_moves(0);
    }
}

/// Being hot for some ordinary reason (inside the grace period, a continuing
/// series, a below-threshold score) is not on its own grounds to pull a title
/// back off cold storage; nor is an unmet cutoff nothing will search for.
#[test]
fn only_misplaced_items_are_reclaimed() {
    let mut unmonitored = cutoff_unmet(2, "Unmonitored", "/cold1", 5);
    unmonitored.item.monitored = false;
    let items = vec![show(1, "Continuing", "/cold1", 5), unmonitored];
    Case::new(tv_tiers(), &roomy(), items).assert_nothing_moves(0);
}

#[test]
fn items_already_on_hot_that_belong_there_stay() {
    let usage = [("/hot", gb_used(100, 95)), ("/cold1", gb_used(1000, 100))];
    let items = vec![
        upcoming(1, "Upcoming", "/hot", 5),
        cutoff_unmet(2, "Cutoff", "/hot", 5),
        favorite(3, "Favorite", "/hot", 50),
    ];
    Case::new(tv_tiers(), &usage, items).assert_nothing_moves(0);
}

#[test]
fn a_reclaim_with_no_hot_room_warns() {
    let usage = [("/hot", gb_used(100, 99)), ("/cold1", gb_used(1000, 100))];
    let case = Case::new(
        tv_tiers(),
        &usage,
        vec![favorite(1, "Bonkers", "/cold1", 5)],
    );
    case.assert_nothing_moves(1);
    assert_eq!(
        case.build().warnings,
        [
            r#"no hot destination has room to move "Bonkers" back (tv, 5.00 GB): marked Favorite in Jellyfin - moving back to hot storage"#
        ]
    );
    let full = [("/hot", gb_used(100, 100)), ("/cold1", gb_used(1000, 100))];
    Case::new(
        tv_tiers(),
        &full,
        vec![cutoff_unmet(1, "Show", "/cold1", 10)],
    )
    .assert_nothing_moves(1);
}

/// A cold tier sitting right at its ceiling, holding one item that needs to
/// leave, and one genuinely cold-eligible item on hot that's waiting for room.
#[test]
fn a_reclaim_frees_cold_room_for_a_fill() {
    let usage = [("/hot", gb_used(1000, 100)), ("/cold1", gb_used(100, 95))];
    for misplaced in [
        upcoming(1, "Show A", "/cold1", 10),
        cutoff_unmet(1, "Show A", "/cold1", 10),
    ] {
        let items = vec![misplaced, cold_show(2, "Show B", "/hot", 5, 80.0)];
        let plan = Case::new(tv_tiers(), &usage, items).build();
        assert_eq!(plan.entries.len(), 2);
        assert!(find(&plan, "Show A").phase < find(&plan, "Show B").phase);
    }
}

/// The reverse dependency: hot only has 7 GB free - not enough for the 10 GB
/// reclaim - until an 8 GB fill frees up more, landing the reclaim's destination
/// at 95% used, still under the hot tier's default ceiling. The reclaim's phase
/// must come later, so the mover executes the fill first for real, not just on
/// paper.
///
/// For the favorite this is issue #77: Coldarr moved a show to cold, the user
/// then favorited it, and the next plan must pull it back. It is deliberately
/// inside the move cooldown, because "Coldarr just moved this and I immediately
/// favorited it" is the literal bug report.
#[test]
fn a_fill_frees_hot_room_for_a_reclaim() {
    let usage = [("/hot", gb_used(100, 93)), ("/cold1", gb_used(1000, 100))];
    for misplaced in [
        cutoff_unmet(1, "Show A", "/cold1", 10),
        favorite(1, "Show A", "/cold1", 10),
    ] {
        let key = misplaced.item.key();
        let items = vec![misplaced, cold_show(2, "Show B", "/hot", 8, 80.0)];
        let mut case = Case::new(tv_tiers(), &usage, items);
        case.moved = vec![(key, SignedDuration::from_hours(1))];
        let plan = case.build();
        assert_eq!(plan.warnings, [] as [&str; 0]);
        assert_eq!(
            moves(&plan),
            [("Show B", "/hot", "/cold1"), ("Show A", "/cold1", "/hot")]
        );
        assert!(plan.entries[0].phase < plan.entries[1].phase);
    }
}

/// Favoriting a title is an explicit request that must take effect on the next
/// plan, however recently Coldarr moved it and however small it is.
#[test]
fn a_reclaim_ignores_cooldown_and_minimum_size() {
    let it = favorite(1, "Bonkers", "/cold1", 2);
    let key = it.item.key();
    let mut case = Case::new(tv_tiers(), &roomy(), vec![it]);
    case.policy.min_move_size_gb = 50.0;
    case.moved = vec![(key, SignedDuration::from_mins(1))];
    assert_eq!(moves(&case.build()), [("Bonkers", "/cold1", "/hot")]);
}

/// What the plan says about a favorite is how its server marks one.
#[test]
fn a_reclaim_names_where_the_favorite_is_from() {
    for (server, want) in [
        (MediaServer::Jellyfin, "marked Favorite in Jellyfin - "),
        (MediaServer::Plex, "in Plex's Favorites collection - "),
    ] {
        let mut it = favorite(1, "Bonkers", "/cold1", 2);
        it.item.favorite = Some(server);
        let plan = Case::new(tv_tiers(), &roomy(), vec![it]).build();
        let reason = &plan.entries[0].reasons[0];
        assert!(reason.starts_with(want), "{reason}");
    }
}

/// A reclaim is rejected once it would push its hot destination past the model's
/// default ceiling, even though there is plainly enough raw free space for the
/// bytes themselves - packing a hot tier to the wire defeats the reason reclaim
/// exists (giving a grow-risk item room to actually grow) and risks real
/// filesystem trouble besides.
#[test]
fn a_reclaim_respects_the_default_hot_ceiling() {
    let usage = [("/hot", gb_used(100, 96)), ("/cold1", gb_used(1000, 100))];
    Case::new(
        tv_tiers(),
        &usage,
        vec![cutoff_unmet(1, "Show A", "/cold1", 2)],
    )
    .assert_nothing_moves(1);
}

/// An operator who deliberately wants a hot tier packed tighter (or looser) than
/// the built-in default can do so.
#[test]
fn an_explicit_hot_ceiling_overrides_the_default() {
    // 88 GB used + 10 GB lands at 98%: over the default, under the override.
    let usage = [("/hot", gb_used(100, 88)), ("/cold1", gb_used(1000, 100))];
    let items = vec![cutoff_unmet(1, "Show A", "/cold1", 10)];
    let mut case = Case::new(tv_tiers(), &usage, items);
    case.assert_nothing_moves(1);
    case.tiers[0].max_used_percent = 99.0;
    assert_eq!(moves(&case.build()), [("Show A", "/cold1", "/hot")]);
}

#[test]
fn the_larger_constrained_reclaim_is_placed_first() {
    let tiers = vec![
        hot("hot-large", "/hot-large", TV, 100.0),
        hot("hot-small", "/hot-small", TV, 100.0),
        cold("cold", &["/cold"], TV, 92.0, 95.0),
    ];
    let usage = [
        ("/hot-large", gb_used(100, 73)),
        ("/hot-small", gb_used(100, 83)),
        ("/cold", gb_used(1000, 100)),
    ];
    // Inventory order is deliberately the bad greedy order.
    let items = vec![
        upcoming(1, "Small", "/cold", 15),
        upcoming(2, "Large", "/cold", 25),
    ];
    let plan = Case::new(tiers, &usage, items).build();
    assert_eq!(plan.entries.len(), 2);
    assert_eq!(find(&plan, "Large").to_path, "/hot-large");
    assert_eq!(find(&plan, "Small").to_path, "/hot-small");
}

#[test]
fn a_reclaim_leaves_the_only_slot_another_can_use() {
    let tiers = vec![
        hot("hot-shared", "/hot-shared", BOTH, 100.0),
        hot("hot-tv", "/hot-tv", TV, 100.0),
        cold("cold", &["/cold"], BOTH, 92.0, 95.0),
    ];
    let usage = [
        ("/hot-shared", gb_used(100, 90)),
        ("/hot-tv", gb_used(100, 90)),
        ("/cold", gb_used(1000, 100)),
    ];
    let mut movie = upcoming(2, "Movie", "/cold", 10);
    movie.item.arr_app = ArrApp::Radarr;
    movie.item.media_type = MediaType::Movie;
    let items = vec![upcoming(1, "Show", "/cold", 10), movie];
    let plan = Case::new(tiers, &usage, items).build();
    assert_eq!(plan.entries.len(), 2);
    assert_eq!(find(&plan, "Movie").to_path, "/hot-shared");
    assert_eq!(find(&plan, "Show").to_path, "/hot-tv");
}

#[test]
fn allocation_repairs_greedy_bin_packing() {
    let shows = || {
        (1..)
            .zip([2, 2, 3, 4])
            .map(|(id, size)| upcoming(id, "Show", "/cold", size))
    };

    let tiers = vec![
        hot("hot-five", "/hot-five", TV, 100.0),
        hot("hot-six", "/hot-six", TV, 100.0),
        cold("cold", &["/cold"], TV, 92.0, 95.0),
    ];
    let usage = [
        ("/hot-five", gb_used(100, 95)),
        ("/hot-six", gb_used(100, 94)),
        ("/cold", gb_used(1000, 100)),
    ];
    let plan = Case::new(tiers, &usage, shows().collect()).build();
    assert_eq!((plan.entries.len(), plan.warnings.len()), (4, 0));
    assert_eq!(
        gb_placed(&plan),
        BTreeMap::from([("/hot-five", 5), ("/hot-six", 6)])
    );

    // The same repair, with an item in the batch that only one drive can take.
    // It's given its place first, and the rest are packed around it.
    let tiers = vec![
        hot("hot-five", "/hot-five", TV, 100.0),
        hot("hot-shared", "/hot-shared", BOTH, 100.0),
        cold("cold", &["/cold"], BOTH, 92.0, 95.0),
    ];
    let usage = [
        ("/hot-five", gb_used(100, 95)),
        ("/hot-shared", gb_used(100, 93)),
        ("/cold", gb_used(1000, 100)),
    ];
    let mut movie = upcoming(1, "Movie", "/cold", 1);
    movie.item.arr_app = ArrApp::Radarr;
    movie.item.media_type = MediaType::Movie;
    let plan = Case::new(tiers, &usage, shows().chain([movie]).collect()).build();
    assert_eq!((plan.entries.len(), plan.warnings.len()), (5, 0));
    assert_eq!(find(&plan, "Movie").to_path, "/hot-shared");
    assert_eq!(
        gb_placed(&plan),
        BTreeMap::from([("/hot-five", 5), ("/hot-shared", 7)])
    );
}

/// More reclaims than the search could ever try every arrangement of: it gives
/// up at its budget and keeps the best arrangement it found.
#[test]
fn allocation_search_is_bounded() {
    let paths: Vec<String> = (0..6).map(|i| format!("/hot{i}")).collect();
    let mut tiers = vec![cold("cold", &["/cold"], TV, 92.0, 95.0)];
    let mut usage = vec![("/cold", gb_used(1000, 500))];
    for path in &paths {
        tiers.push(hot(path, path, TV, 100.0));
        usage.push((path, gb_used(100, 90)));
    }
    let items = (0..30)
        .map(|i| upcoming(i, "Show", "/cold", 3 + i as u64 % 3))
        .collect();
    let plan = Case::new(tiers, &usage, items).build();
    // Placing the largest first gets two on each drive; a drive takes at most
    // three (3+3+4).
    assert!(
        (13..=18).contains(&plan.entries.len()),
        "{}",
        plan.entries.len()
    );
    assert!(gb_placed(&plan).values().all(|gb| *gb <= 10));
    assert_eq!(plan.entries.len() + plan.warnings.len(), 30);
}

#[test]
fn the_first_enabled_reclaim_does_not_wait_for_a_larger_one() {
    let tiers = vec![
        hot("hot", "/hot", TV, 100.0),
        cold("cold", &["/cold"], TV, 100.0, 100.0),
    ];
    let usage = [("/hot", gb_used(100, 100)), ("/cold", gb_used(100, 50))];
    let mut items = vec![
        upcoming(1, "Small", "/cold", 2),
        upcoming(2, "Large", "/cold", 8),
    ];
    items.extend((0..5).map(|i| cold_show(100 + i, "Fill", "/hot", 2, 100.0 - i as f64)));
    let plan = Case::new(tiers, &usage, items).build();
    assert_eq!((plan.entries.len(), plan.warnings.len()), (7, 0));
    let small = find(&plan, "Small").phase;
    let earlier = plan.entries.iter().filter(|e| e.phase < small).count();
    assert_eq!(earlier, 1, "{:?}", moves(&plan));
    assert!(find(&plan, "Large").phase > small);
}

/// Guards against bunching all hot-bound work at the end. Hot starts past its
/// percentage ceiling, so three fills genuinely must precede the two reclaims;
/// the other three fills are unrelated and must remain behind the now-enabled
/// reclaim phase.
#[test]
fn reclaims_run_as_soon_as_fills_make_enough_room() {
    let usage = [
        ("/hot", gb_used(1000, 986)),
        ("/cold1", gb_used(10_000, 1000)),
    ];
    let mut items = vec![
        cutoff_unmet(1, "Reclaim", "/cold1", 10),
        upcoming(99, "Reclaim", "/cold1", 10),
    ];
    items.extend((2..8).map(|i| cold_show(100 + i, "Fill", "/hot", 12, 60.0 + i as f64)));
    let plan = Case::new(tv_tiers(), &usage, items).build();
    let order: Vec<(&str, usize)> = plan
        .entries
        .iter()
        .map(|e| (e.item.title.as_str(), e.phase))
        .collect();
    let expected = [("Fill", 0), ("Reclaim", 1), ("Fill", 2)];
    let expected: Vec<_> = expected
        .into_iter()
        .zip([3, 2, 3])
        .flat_map(|(e, n)| std::iter::repeat_n(e, n))
        .collect();
    assert_eq!(order, expected);
    assert!(plan.final_usage["/hot"].used_percent <= DEFAULT_HOT_MAX_USED_PERCENT);
}

/// Uses the real scoring policy instead of a hand-written evaluation, so the two
/// halves of the #77 fix cannot drift apart: whatever decision scoring hands a
/// favorite has to be one the planner is willing to act on. The identical item
/// without the star is the control - it is genuinely cold by every other measure
/// and must be left on cold storage.
#[test]
fn a_favorite_scored_by_the_real_policy_is_reclaimed() {
    let policy = PolicyConfig {
        cooldown_days: 30,
        hot_grace_days: 14,
        min_move_size_gb: 1.0,
        never_move_tags: vec!["never-move".into()],
        protected_tags: vec!["keep-hot".into()],
        cold_ok_tags: vec!["cold-ok".into()],
        protect_continuing_series: true,
        cold_score_threshold: 40.0,
        ..PolicyConfig::default()
    };
    let now = Time::now();
    for (starred, decision, reclaimed) in [(true, Decision::Hot, 1), (false, Decision::Cold, 0)] {
        let mut it = favorite(1, "Bonkers", "/cold1", 10);
        it.item.added = now.minus(days(3 * 365));
        it.item.ended = true;
        it.item.last_aired = Some(now.minus(days(2 * 365)));
        it.item.favorite = starred.then_some(MediaServer::Jellyfin);
        it.eval = scoring::evaluate(&it.item, &policy, now);
        assert_eq!(it.eval.decision, decision);
        let mut case = Case::new(tv_tiers(), &roomy(), vec![it]);
        case.policy = policy.clone();
        assert_eq!(case.build().entries.len(), reclaimed);
    }
}
