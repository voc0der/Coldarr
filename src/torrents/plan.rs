use std::collections::{HashMap, HashSet};

use super::{Download, Files, State};
use crate::diskusage::{UsageMap, Volumes};
use crate::model::{Tier, TierDomain, tiers_in};
use crate::mover;
use crate::paths;
use crate::time::Time;

/// One move in a downloads plan: a download, together with every cross-seed sharing
/// its files, going from the download drive to seed storage in a single request to the
/// download client.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MoveEntry {
    pub name: String,
    /// Every download moving, the one that names the move first.
    pub names: Vec<String>,
    pub hashes: Vec<String>,
    /// What the move adds to seed storage - the largest member, since cross-seeds
    /// share their files.
    pub size_bytes: i64,
    pub from_tier: String,
    /// The download's save path now, and its content; `location` and
    /// `new_content_path` are the same after the move.
    pub from_path: String,
    pub content_path: String,
    pub location: String,
    pub new_content_path: String,
    pub to_tier: String,
    /// The seed storage tier path - what's checked for room and watched while the
    /// move lands.
    pub to_path: String,
    pub max_used_percent: f64,
    /// Members whose Automatic Torrent Management is switched off before the move
    /// (see [`Download::disable_auto_tmm`]).
    pub disable_auto_tmm: Vec<String>,
    /// When the last of the group finished downloading.
    pub completed_at: Time,
}

impl mover::Entry for MoveEntry {
    fn title(&self) -> &str {
        &self.name
    }

    fn size_bytes(&self) -> i64 {
        self.size_bytes
    }

    fn destination(&self) -> &str {
        &self.to_path
    }

    /// Downloads plans have one phase: every move is one-way, off the download
    /// drive.
    fn phase(&self) -> usize {
        0
    }

    fn max_used_percent(&self) -> f64 {
        self.max_used_percent
    }
}

/// A download already on seed storage that still needs the seed label (see
/// [`Download::relabel`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Relabel {
    pub name: String,
    pub hash: String,
    /// The label that the seed label takes the place of. Empty when there's none, or when it
    /// joins the ones the download has.
    pub category: String,
    /// What to show as its label until then.
    pub label: String,
    pub content_path: String,
    pub disable_auto_tmm: bool,
}

impl Relabel {
    /// What changes, in a few words.
    pub fn change(&self, seed_label: &str) -> String {
        if self.category.is_empty() {
            format!("{seed_label:?} added")
        } else {
            format!("{:?} to {seed_label:?}", self.category)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub entries: Vec<MoveEntry>,
    pub relabels: Vec<Relabel>,
    /// Each usable path's projected usage once every entry has landed, keyed by
    /// cleaned path.
    pub final_usage: UsageMap,
    pub warnings: Vec<String>,
}

/// Everything [`build_plan`] needs.
pub struct PlanInput<'a> {
    /// The download client's name.
    pub client: &'a str,
    pub downloads: &'a [Download],
    /// Every configured tier; only downloads tiers are used.
    pub tiers: &'a [Tier],
    /// Only usable paths - a missing path is never a destination - with downloads
    /// still in progress already counted.
    pub usage: &'a UsageMap,
    pub volume_of: &'a std::collections::BTreeMap<String, u64>,
    /// (Cleaned) paths Coldarr can't see the client's downloads on; nothing moves
    /// into them.
    pub unseen: &'a HashSet<String>,
    /// Downloads, by hash, to leave where they are because they're about to be
    /// removed - a move group stays only if every member is.
    pub leave: &'a HashSet<String>,
    pub files: &'a dyn Files,
}

/// A path downloads can move to.
struct SeedPath {
    tier: Tier,
    path: String,
}

/// Works out which ready downloads move where. The longest-finished go first - the
/// download drive is a queue, and the oldest have waited longest - with the larger
/// first among equals. Each lands on the seed storage path with room under its
/// target, the fullest such path first so drives fill one at a time; failing that,
/// under its max, which is never crossed. A download keeps the folder it sat in
/// below its tier path (a category subfolder, say), and never moves onto a file or
/// folder already at the same name: depending on the client, one would end up in place of
/// the other.
pub fn build_plan(input: &PlanInput) -> Plan {
    let mut plan = Plan::default();
    // Paths are compared cleaned throughout - a download is located by its cleaned
    // save path, and a configured path may end in a slash.
    let mut working: UsageMap = input
        .usage
        .iter()
        .map(|(path, usage)| (paths::clean(path), usage.clone()))
        .collect();
    let volumes = Volumes::group(
        &input
            .volume_of
            .iter()
            .map(|(path, device)| (paths::clean(path), *device))
            .collect(),
    );

    let mut seeds = Vec::new();
    for tier in tiers_in(input.tiers, &TierDomain::Downloads) {
        if !tier.is_cold() {
            continue;
        }
        for path in &tier.paths {
            let path = paths::clean(path);
            if working.contains_key(&path) && !input.unseen.contains(&path) {
                seeds.push(SeedPath {
                    tier: tier.clone(),
                    path,
                });
            }
        }
    }

    let mut left = 0;
    for group in ready_groups(input.downloads) {
        if group.iter().all(|d| input.leave.contains(&d.torrent.hash)) {
            left += 1;
            continue;
        }
        let head = &group[0].torrent;
        let (name, content_path) = (&head.name, &head.content_path);
        let tier_path = group[0].tier_path().unwrap_or_default();

        // Where the download sits below its tier path, and its content below that.
        let subfolder = paths::inside(tier_path, &head.save_path);
        let content = paths::inside(&head.save_path, content_path).filter(|rel| rel != ".");
        let (Some(subfolder), Some(content)) = (subfolder, content) else {
            plan.warnings.push(format!(
                "{name}: its content ({content_path}) isn't inside its save path ({}), so Coldarr can't tell where it would land - move it in {} by hand",
                head.save_path, input.client
            ));
            continue;
        };

        if matches!(input.files.has_hard_links(content_path), Ok(true)) {
            plan.warnings.push(format!(
                "{name} has hard links (its files are also somewhere else on the download drive, likely your library): moving it copies it to seed storage but frees nothing on the download drive while the other links remain"
            ));
        }

        let size = largest(&group);
        let seed = match pick_seed_path(&seeds, &working, size, input.files, &subfolder, &content) {
            Ok(seed) => seed,
            Err(Some(taken)) => {
                plan.warnings.push(format!(
                    "{name}: something already exists at {taken}, which {} could mix up with this download's own files, so it isn't moved. If it's left over from an earlier move, the Orphaned Storage page lists it.",
                    input.client
                ));
                continue;
            }
            Err(None) => {
                plan.warnings.push(format!(
                    "no seed storage has room for {name} ({:.2} GB)",
                    size as f64 / (1_u64 << 30) as f64
                ));
                continue;
            }
        };

        let location = paths::join(&seed.path, &subfolder);
        plan.entries.push(MoveEntry {
            name: name.clone(),
            names: group.iter().map(|d| d.torrent.name.clone()).collect(),
            hashes: group.iter().map(|d| d.torrent.hash.clone()).collect(),
            size_bytes: size,
            from_tier: group[0]
                .place
                .as_ref()
                .map(|p| p.tier.name.clone())
                .unwrap_or_default(),
            from_path: head.save_path.clone(),
            content_path: content_path.clone(),
            new_content_path: paths::join(&location, &content),
            location,
            to_tier: seed.tier.name.clone(),
            to_path: seed.path.clone(),
            max_used_percent: seed.tier.max_used_percent,
            disable_auto_tmm: group
                .iter()
                .filter(|d| d.disable_auto_tmm)
                .map(|d| d.torrent.hash.clone())
                .collect(),
            completed_at: finished(&group),
        });
        volumes.apply(&mut working, tier_path, -size);
        volumes.apply(&mut working, &seed.path, size);
    }

    if left > 0 {
        plan.warnings.push(format!(
            "{left} download(s) on the download drive are done seeding, so they're left there to be removed rather than moved"
        ));
    }

    plan.relabels = input
        .downloads
        .iter()
        .filter(|d| d.relabel)
        .map(|d| Relabel {
            name: d.torrent.name.clone(),
            hash: d.torrent.hash.clone(),
            category: d.torrent.category.clone(),
            label: match d.torrent.category.as_str() {
                "" => d.torrent.tags.join(", "),
                category => category.to_string(),
            },
            content_path: d.torrent.content_path.clone(),
            disable_auto_tmm: d.disable_auto_tmm,
        })
        .collect();
    plan.final_usage = working;
    plan
}

/// The seed path a download of `size` bytes goes to, or, when nothing takes it, the
/// place it would have gone if something weren't already there.
fn pick_seed_path<'a>(
    seeds: &'a [SeedPath],
    working: &UsageMap,
    size: i64,
    files: &dyn Files,
    subfolder: &str,
    content: &str,
) -> Result<&'a SeedPath, Option<String>> {
    let mut taken = None;
    let ceilings: [fn(&Tier) -> f64; 2] = [|t| t.target_used_percent, |t| t.max_used_percent];
    for ceiling in ceilings {
        let mut candidates: Vec<&SeedPath> = seeds
            .iter()
            .filter(|s| working[&s.path].fits(size, ceiling(&s.tier)))
            .collect();
        candidates.sort_by(|a, b| {
            let used = |s: &SeedPath| working[&s.path].used_percent;
            used(b).total_cmp(&used(a))
        });
        for seed in candidates {
            let landing = paths::join(&paths::join(&seed.path, subfolder), content);
            // One Coldarr can't check is never moved onto either.
            if matches!(files.exists(&landing), Ok(false)) {
                return Ok(seed);
            }
            taken = Some(landing);
        }
    }
    Err(taken)
}

/// Every group of ready downloads - classification only ever leaves a whole group
/// ready or none of it - longest-finished first, then largest, then by name so equal
/// plans come out the same.
fn ready_groups(downloads: &[Download]) -> Vec<Vec<&Download>> {
    let mut groups: Vec<Vec<&Download>> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for d in downloads.iter().filter(|d| d.state == State::Ready) {
        let i = *index.entry(&d.group).or_insert(groups.len());
        if i == groups.len() {
            groups.push(Vec::new());
        }
        groups[i].push(d);
    }
    groups.sort_by(|a, b| {
        let by_name = || a[0].torrent.name.cmp(&b[0].torrent.name);
        finished(a)
            .cmp(&finished(b))
            .then(largest(b).cmp(&largest(a)))
            .then_with(by_name)
    });
    groups
}

/// When the last of a group finished downloading.
fn finished(group: &[&Download]) -> Time {
    let times = group.iter().map(|d| d.torrent.completed_on);
    times.max().unwrap_or_default()
}

fn largest(group: &[&Download]) -> i64 {
    let sizes = group.iter().map(|d| d.torrent.size);
    sizes.max().unwrap_or_default().max(0)
}
