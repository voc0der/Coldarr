//! Human-readable tables for tier usage, scored inventory, and move plans. It never
//! makes decisions - purely formatting.

use std::fmt::Write as _;

use crate::diskusage::{UsageMap, gb};
use crate::engine::Inventory;
use crate::model::Tier;
use crate::paths;
use crate::planner::{ItemEval, Plan};
use crate::scoring::Decision;

/// Rows of cells, each column as wide as its longest cell.
struct Table<const N: usize>(Vec<[String; N]>);

impl<const N: usize> Table<N> {
    fn new(header: [&str; N]) -> Table<N> {
        Table(vec![header.map(String::from)])
    }

    fn row(&mut self, cells: [String; N]) {
        self.0.push(cells);
    }

    fn render(&self) -> String {
        let width = |column: usize| {
            let cells = self.0.iter().map(|row| row[column].chars().count());
            cells.max().unwrap_or_default() + 2
        };
        let widths: Vec<usize> = (0..N).map(width).collect();
        let mut out = String::new();
        for row in &self.0 {
            let (last, rest) = row.split_last().expect("a table has columns");
            for (cell, width) in rest.iter().zip(&widths) {
                let _ = write!(out, "{cell:width$}");
            }
            let _ = writeln!(out, "{last}");
        }
        out
    }
}

/// One row per configured path: role, tier, target/max thresholds, and current usage,
/// or the reason a path is being skipped. Hot tiers have no target, but their effective
/// reclaim ceiling is still shown so an operator can see why a hot-bound move may have
/// to wait. A path that's the same physical volume as another configured path (however
/// differently named) is flagged - Coldarr treats their capacity as shared, and moving
/// into one affects how much room the other has.
pub fn tier_usage(inventory: &Inventory) -> String {
    let mut table = Table::new([
        "TIER", "ROLE", "PATH", "USED", "FREE", "TOTAL", "USED%", "TARGET%", "MAX%", "STATUS",
    ]);
    for tier in &inventory.tiers {
        let ceiling = tier.effective_max_used_percent();
        let (target, max) = if tier.is_cold() {
            (
                format!("{:.1}", tier.target_used_percent),
                format!("{ceiling:.1}"),
            )
        } else if tier.is_downloads() {
            // Nothing is ever reclaimed onto a download drive.
            ("-".into(), "-".into())
        } else {
            let source = if tier.max_used_percent == 0.0 {
                "default"
            } else {
                "configured"
            };
            ("-".into(), format!("{ceiling:.1} ({source})"))
        };
        let downloads = if tier.is_downloads() {
            " (downloads)"
        } else {
            ""
        };
        let checked = tier
            .paths
            .iter()
            .filter_map(|path| Some((path, inventory.storage.get(path)?)));
        for (path, status) in checked {
            let ([used, free, total, percent], status) = match &status.usage {
                Err(err) => (["-"; 4].map(String::from), format!("UNAVAILABLE: {err}")),
                Ok(usage) => {
                    let siblings = inventory.storage.shared_volume_paths(path);
                    let status = if siblings.is_empty() {
                        "ok".to_string()
                    } else {
                        format!("ok (shares a disk with {})", siblings.join(", "))
                    };
                    let [used, free, total] =
                        [usage.used_bytes, usage.free_bytes, usage.total_bytes].map(gb);
                    (
                        [used, free, total, format!("{:.1}", usage.used_percent)],
                        status,
                    )
                }
            };
            table.row([
                tier.name.clone(),
                format!("{}{downloads}", tier.role),
                path.clone(),
                used,
                free,
                total,
                percent,
                target.clone(),
                max.clone(),
                status,
            ]);
        }
    }
    table.render()
}

/// Non-fatal problems the operator should see, such as quality-cutoff status that
/// hasn't been scanned yet. Empty if there are none.
pub fn warnings(warnings: &[String]) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let mut out = "\nWarnings:\n".to_string();
    for warning in warnings {
        let _ = writeln!(out, "  - {warning}");
    }
    out
}

/// Decision counts plus the `top` cold candidates and any items that look misplaced
/// relative to their current tier's role.
pub fn summary(inventory: &Inventory, top: usize) -> String {
    let count = |decision| {
        let items = inventory.items.iter();
        items.filter(|i| i.eval.decision == decision).count()
    };
    let mut out = format!(
        "\nInventory: {} items ({} protected, {} hot, {} cold candidates)\n",
        inventory.items.len(),
        count(Decision::Protected),
        count(Decision::Hot),
        count(Decision::Cold),
    );

    let on = |decision, wanted: fn(&Tier) -> bool| {
        let items = inventory
            .items
            .iter()
            .filter(move |i| i.eval.decision == decision);
        items.filter(move |i| {
            let tier = inventory.storage.tier_of(&i.item.root_folder_path);
            tier.is_some_and(wanted)
        })
    };

    out += "\nTop cold candidates currently on hot storage (move first, cold destination room permitting):\n";
    let mut candidates: Vec<&ItemEval> = on(Decision::Cold, Tier::is_hot).collect();
    candidates.sort_by(|a, b| b.eval.score.total_cmp(&a.eval.score));
    let mut table = Table::new(["TITLE", "TYPE", "SIZE", "SCORE", "WHY"]);
    for ItemEval { item, eval } in candidates.iter().take(top) {
        table.row([
            item.title.clone(),
            item.media_type.to_string(),
            gb(item.size_bytes),
            format!("{:.1}", eval.score),
            first(&eval.reasons),
        ]);
    }
    out += &table.render();
    if candidates.is_empty() {
        out += "  (none)\n";
    }

    let misplaced: Vec<&ItemEval> = on(Decision::Hot, Tier::is_cold).collect();
    if !misplaced.is_empty() {
        out += "\nItems that look misplaced (scored hot but currently on cold storage):\n";
        let mut table = Table::new(["TITLE", "TYPE", "SIZE", "CURRENT PATH", "WHY"]);
        for ItemEval { item, eval } in misplaced {
            table.row([
                item.title.clone(),
                item.media_type.to_string(),
                gb(item.size_bytes),
                item.root_folder_path.clone(),
                first(&eval.reasons),
            ]);
        }
        out += &table.render();
    }
    out
}

fn first(reasons: &[String]) -> String {
    reasons.first().cloned().unwrap_or_default()
}

/// The proposed moves and any planner warnings. It makes no changes - callers decide
/// separately whether to execute it.
pub fn plan(plan: &Plan) -> String {
    let mut out = if plan.entries.is_empty() {
        "\nNo moves needed - no cold-eligible items found on hot storage with room to accept them.\n".to_string()
    } else {
        let mut table = Table::new(["TITLE", "TYPE", "SIZE", "FROM", "TO", "SCORE", "WHY"]);
        for entry in &plan.entries {
            table.row([
                entry.item.title.clone(),
                entry.item.media_type.to_string(),
                gb(entry.item.size_bytes),
                format!("{} ({})", entry.from_tier, entry.from_path),
                format!("{} ({})", entry.to_tier, entry.to_path),
                format!("{:.1}", entry.score),
                first(&entry.reasons),
            ]);
        }
        let total: i64 = plan.entries.iter().map(|e| e.item.size_bytes).sum();
        format!(
            "{}\n{} items, {} total\n",
            table.render(),
            plan.entries.len(),
            gb(total)
        )
    };
    out += &warnings(&plan.warnings);
    out
}

/// A path the plan makes a visible difference to.
pub struct UsageChange {
    pub tier: String,
    pub path: String,
    /// In percent, each.
    pub before: f64,
    pub after: f64,
}

/// What a plan would do to each path's usage, leaving out any that would look the same.
pub fn usage_changes(before: &UsageMap, after: &UsageMap, tiers: &[Tier]) -> Vec<UsageChange> {
    let each = tiers
        .iter()
        .flat_map(|tier| tier.paths.iter().map(move |path| (tier, path)));
    let change = |(tier, path): (&Tier, &String)| {
        let before = before.get(path)?.used_percent;
        // Downloads plans go by cleaned paths.
        let after = after
            .get(path)
            .or_else(|| after.get(&paths::clean(path)))?
            .used_percent;
        let visible = format!("{before:.1}") != format!("{after:.1}");
        visible.then(|| UsageChange {
            tier: tier.name.clone(),
            path: path.clone(),
            before,
            after,
        })
    };
    each.filter_map(change).collect()
}

/// Usage before and after, for every path the plan makes a visible difference to.
pub fn projected_usage(before: &UsageMap, after: &UsageMap, tiers: &[Tier]) -> String {
    let mut table = Table::new(["TIER", "PATH", "BEFORE", "AFTER"]);
    for change in usage_changes(before, after, tiers) {
        let [before, after] = [change.before, change.after].map(|p| format!("{p:.1}%"));
        table.row([change.tier, change.path, before, after]);
    }
    format!("\nProjected usage after plan:\n{}", table.render())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diskusage::Usage;
    use crate::engine::PathStatus;
    use crate::model::{MediaItem, MediaType, TierDomain, TierRole};
    use crate::planner::MoveEntry;
    use crate::scoring::Evaluation;

    const GB: u64 = 1 << 30;

    fn tier(name: &str, role: TierRole, paths: &[&str], target: f64, max: f64) -> Tier {
        Tier {
            name: name.into(),
            role,
            paths: paths.iter().map(ToString::to_string).collect(),
            target_used_percent: target,
            max_used_percent: max,
            ..Tier::default()
        }
    }

    /// Paths are on a disk of their own, `used` percent full, or missing.
    fn inventory(tiers: Vec<Tier>, used: &[Option<u64>]) -> Inventory {
        let mut inventory = Inventory::default();
        let paths = tiers
            .iter()
            .flat_map(|t| t.paths.iter().map(move |p| (t, p)));
        for (device, ((tier, path), used)) in (1..).zip(paths.zip(used)) {
            let usage = used.map(|used| Usage {
                total_bytes: 100 * GB,
                used_bytes: used * GB,
                free_bytes: (100 - used) * GB,
                used_percent: used as f64,
                ..Usage::default()
            });
            let status = PathStatus {
                tier: tier.clone(),
                path: path.clone(),
                device_id: usage.is_some().then_some(device),
                usage: usage.ok_or_else(|| "path does not exist".to_string()),
            };
            inventory.storage.0.insert(path.clone(), status);
        }
        inventory.tiers = tiers;
        inventory
    }

    fn library() -> Inventory {
        let tiers = vec![
            tier("hot", TierRole::Hot, &["/hot"], 0.0, 0.0),
            tier("cold", TierRole::Cold, &["/cold1", "/cold2"], 90.0, 95.0),
        ];
        let mut inventory = inventory(tiers, &[Some(50), Some(80), None]);
        inventory.items = vec![
            item(
                "Cold Candidate",
                "/hot",
                Decision::Cold,
                42.0,
                &["old and unwatched"],
            ),
            item("Protected Item", "/hot", Decision::Protected, 0.0, &[]),
            item(
                "Misplaced Item",
                "/cold1",
                Decision::Hot,
                0.0,
                &["recently added", "tagged"],
            ),
        ];
        inventory
    }

    fn item(title: &str, root: &str, decision: Decision, score: f64, why: &[&str]) -> ItemEval {
        ItemEval {
            item: MediaItem {
                title: title.into(),
                root_folder_path: root.into(),
                size_bytes: 3 * GB as i64 / 2,
                ..MediaItem::default()
            },
            eval: Evaluation {
                decision,
                score,
                reasons: why.iter().map(ToString::to_string).collect(),
            },
        }
    }

    #[test]
    fn usage_of_every_path() {
        assert_eq!(
            tier_usage(&library()),
            "\
TIER  ROLE  PATH    USED     FREE     TOTAL     USED%  TARGET%  MAX%            STATUS
hot   hot   /hot    50.0 GB  50.0 GB  100.0 GB  50.0   -        97.0 (default)  ok
cold  cold  /cold1  80.0 GB  20.0 GB  100.0 GB  80.0   90.0     95.0            ok
cold  cold  /cold2  -        -        -         -      90.0     95.0            UNAVAILABLE: path does not exist
"
        );
    }

    #[test]
    fn thresholds_keep_their_fractions() {
        let tiers = vec![
            tier("hot", TierRole::Hot, &["/hot"], 0.0, 96.5),
            tier("cold", TierRole::Cold, &["/cold"], 90.5, 95.5),
        ];
        let table = tier_usage(&inventory(tiers, &[Some(1), Some(1)]));
        for want in [
            "-        96.5 (configured)  ok",
            "90.5     95.5               ok",
        ] {
            assert!(table.contains(want), "{table}");
        }
    }

    #[test]
    fn download_drives_have_no_reclaim_ceiling() {
        let mut tiers = vec![
            tier("ssd", TierRole::Hot, &["/downloads"], 0.0, 0.0),
            tier("seed", TierRole::Cold, &["/seed"], 92.0, 97.0),
        ];
        for tier in &mut tiers {
            tier.domain = TierDomain::Downloads;
        }
        assert_eq!(
            tier_usage(&inventory(tiers, &[Some(40), None])),
            "\
TIER  ROLE              PATH        USED     FREE     TOTAL     USED%  TARGET%  MAX%  STATUS
ssd   hot (downloads)   /downloads  40.0 GB  60.0 GB  100.0 GB  40.0   -        -     ok
seed  cold (downloads)  /seed       -        -        -         -      92.0     97.0  UNAVAILABLE: path does not exist
"
        );
    }

    #[test]
    fn paths_on_one_disk_are_flagged() {
        let mut inventory = library();
        let device_id = inventory.storage.0["/hot"].device_id;
        inventory.storage.0.get_mut("/cold1").unwrap().device_id = device_id;
        let table = tier_usage(&inventory);
        assert!(table.contains("ok (shares a disk with /cold1)"), "{table}");
        assert!(table.contains("ok (shares a disk with /hot)"), "{table}");
    }

    #[test]
    fn warnings_are_listed_only_when_there_are_any() {
        assert_eq!(warnings(&[]), "");
        let some = ["one".to_string(), "two".to_string()];
        assert_eq!(warnings(&some), "\nWarnings:\n  - one\n  - two\n");
    }

    #[test]
    fn the_inventory_is_summed_up() {
        assert_eq!(
            summary(&library(), 5),
            "
Inventory: 3 items (1 protected, 1 hot, 1 cold candidates)

Top cold candidates currently on hot storage (move first, cold destination room permitting):
TITLE           TYPE   SIZE    SCORE  WHY
Cold Candidate  movie  1.5 GB  42.0   old and unwatched

Items that look misplaced (scored hot but currently on cold storage):
TITLE           TYPE   SIZE    CURRENT PATH  WHY
Misplaced Item  movie  1.5 GB  /cold1        recently added
"
        );
    }

    #[test]
    fn candidates_are_best_first_and_stop_at_the_top() {
        let mut inventory = library();
        inventory.items.extend([
            item("Best Candidate", "/hot", Decision::Cold, 90.0, &[]),
            // Counted, but not on hot storage as far as anyone can tell.
            item(
                "Untracked Folder Item",
                "/elsewhere",
                Decision::Cold,
                99.0,
                &[],
            ),
        ]);
        let out = summary(&inventory, 1);
        assert!(
            out.contains("3 cold candidates") && out.contains("Best Candidate"),
            "{out}"
        );
        assert!(
            !out.contains("Cold Candidate") && !out.contains("Untracked"),
            "{out}"
        );
    }

    #[test]
    fn no_candidates_says_so() {
        let mut inventory = library();
        inventory.items.truncate(2);
        inventory.items.remove(0);
        let out = summary(&inventory, 5);
        assert!(out.ends_with("WHY\n  (none)\n"), "{out}");
    }

    #[test]
    fn an_empty_plan_needs_no_moves() {
        let empty = Plan {
            warnings: vec!["cold2 is unavailable".into()],
            ..Plan::default()
        };
        assert_eq!(
            plan(&empty),
            "
No moves needed - no cold-eligible items found on hot storage with room to accept them.

Warnings:
  - cold2 is unavailable
"
        );
    }

    #[test]
    fn a_plan_lists_its_moves() {
        let entry = |title: &str, size: u64, reasons: Vec<String>| MoveEntry {
            item: MediaItem {
                title: title.into(),
                media_type: MediaType::Tv,
                size_bytes: (size * GB) as i64,
                ..MediaItem::default()
            },
            from_tier: "hot".into(),
            from_role: TierRole::Hot,
            from_path: "/hot".into(),
            to_tier: "cold".into(),
            to_path: "/cold1".into(),
            phase: 0,
            max_used_percent: 95.0,
            score: 10.0,
            reasons,
        };
        let moves = Plan {
            entries: vec![
                entry("Amélie", 5, vec!["old".into()]),
                entry("No Reason", 1, vec![]),
            ],
            warnings: vec!["cold2 is unavailable".into()],
            ..Plan::default()
        };
        assert_eq!(
            plan(&moves),
            "\
TITLE      TYPE  SIZE    FROM        TO             SCORE  WHY
Amélie     tv    5.0 GB  hot (/hot)  cold (/cold1)  10.0   old
No Reason  tv    1.0 GB  hot (/hot)  cold (/cold1)  10.0   \n
2 items, 6.0 GB total

Warnings:
  - cold2 is unavailable
"
        );
    }

    #[test]
    fn only_paths_whose_usage_changes_are_projected() {
        let usage = |paths: &[(&str, f64)]| -> UsageMap {
            let usage = |&(path, used_percent): &(&str, f64)| {
                (
                    path.to_string(),
                    Usage {
                        used_percent,
                        ..Usage::default()
                    },
                )
            };
            paths.iter().map(usage).collect()
        };
        let paths = ["/cold1", "/same", "/gone"];
        let out = projected_usage(
            &usage(&[("/cold1", 80.0), ("/same", 50.0)]),
            // One with no usable reading beforehand has nothing to compare.
            &usage(&[("/cold1", 85.0), ("/same", 50.01), ("/gone", 10.0)]),
            &[tier("cold", TierRole::Cold, &paths, 90.0, 95.0)],
        );
        let want = "\nProjected usage after plan:\nTIER  PATH    BEFORE  AFTER\ncold  /cold1  80.0%   85.0%\n";
        assert_eq!(out, want);

        // A plan can name a path in cleaned form.
        let tiers = [tier(
            "cold",
            TierRole::Cold,
            &["/cold1/", "/none/"],
            90.0,
            95.0,
        )];
        let before = usage(&[("/cold1/", 80.0), ("/none/", 1.0)]);
        let changes = usage_changes(&before, &usage(&[("/cold1", 85.0)]), &tiers);
        assert_eq!(changes.len(), 1);
        assert_eq!((changes[0].before, changes[0].after), (80.0, 85.0));
    }
}
