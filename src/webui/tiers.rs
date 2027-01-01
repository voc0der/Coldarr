use std::collections::BTreeMap;

use anyhow::{bail, ensure};
use askama::Template;

use super::web::{Request, Response};
use super::{Nav, Outcome, Server, filters};
use crate::diskusage::{self, Usage};
use crate::model::{MediaType, Tier, TierDomain, TierRole};

#[derive(Template)]
#[template(path = "tiers.html")]
struct TiersPage<'a> {
    nav: Nav,
    outcome: Outcome,
    tiers: Vec<(&'a Tier, Vec<PathStatus<'a>>)>,
}

struct PathStatus<'a> {
    path: &'a str,
    usage: anyhow::Result<Usage>,
    /// The other configured paths, of any tier, that are on the same physical volume -
    /// detected by device ID, so it's never stale even if the mounts change. These share
    /// capacity: filling one affects how much room the others actually have, no matter how
    /// independent they look.
    shares_with: Vec<String>,
}

#[derive(Template)]
#[template(path = "tier_form.html")]
struct TierForm {
    nav: Nav,
    error: Option<anyhow::Error>,
    /// The name of the tier being edited, if it isn't a new one.
    editing: Option<String>,
    tier: Tier,
    /// Offers the choice between a library and a downloads tier - once a download client is
    /// connected, or for a tier that's already downloads - so a library-only setup never
    /// sees it.
    shows_domain: bool,
}

impl TierForm {
    fn default_hot_max(&self) -> f64 {
        crate::model::DEFAULT_HOT_MAX_USED_PERCENT
    }
}

impl Server {
    pub(super) fn tiers_page(&self, outcome: Outcome) -> Response {
        let config = self.config();
        let configured = || {
            config
                .tiers
                .iter()
                .flat_map(|t| t.paths.iter().map(move |path| (t, path.as_str())))
        };
        let mut by_volume: BTreeMap<u64, Vec<(&str, &str)>> = BTreeMap::new();
        for (tier, path) in configured() {
            if diskusage::check_path(path, tier.require_mount).is_ok()
                && let Ok(device) = diskusage::device_id(path)
            {
                by_volume
                    .entry(device)
                    .or_default()
                    .push((path, &tier.name));
            }
        }
        let shares_with = |path: &str| {
            let volume = by_volume
                .values()
                .find(|paths| paths.iter().any(|(p, _)| *p == path));
            let others = volume
                .into_iter()
                .flatten()
                .filter(|(other, _)| *other != path);
            others
                .map(|(other, tier)| format!("{other} ({tier})"))
                .collect()
        };
        let status = |tier: &'_ Tier, path| PathStatus {
            path,
            usage: diskusage::checked_stat(path, tier.require_mount),
            shares_with: shares_with(path),
        };
        let tiers = config.tiers.iter().map(|tier| {
            (
                tier,
                tier.paths.iter().map(|path| status(tier, path)).collect(),
            )
        });
        Response::page(&TiersPage {
            nav: self.nav(),
            outcome,
            tiers: tiers.collect(),
        })
    }

    fn tier_form(
        &self,
        tier: Tier,
        editing: Option<&str>,
        error: Option<anyhow::Error>,
    ) -> Response {
        Response::page(&TierForm {
            nav: self.nav(),
            error,
            editing: editing.map(str::to_string),
            shows_domain: self.downloads_enabled() || tier.is_downloads(),
            tier,
        })
    }

    pub(super) fn new_tier_page(&self) -> Response {
        self.tier_form(Tier::default(), None, None)
    }

    pub(super) fn edit_tier_page(&self, request: &Request) -> Response {
        let config = self.config();
        match config.tiers.iter().find(|tier| tier.name == request.param) {
            Some(tier) => self.tier_form(tier.clone(), Some(&tier.name), None),
            None => Response::not_found(),
        }
    }

    pub(super) fn create_tier(&self, request: &Request) -> Response {
        self.save_tier(request, None)
    }

    pub(super) fn update_tier(&self, request: &Request) -> Response {
        self.save_tier(request, Some(&request.param))
    }

    /// Adds the submitted tier, or puts it in place of the one it was edited from.
    fn save_tier(&self, request: &Request, editing: Option<&str>) -> Response {
        let (tier, valid) = submitted_tier(request);
        let saved = valid.and_then(|()| {
            self.update_config(|config| {
                let tiers = &mut config.tiers;
                let taken = |t: &Tier| t.name == tier.name && Some(t.name.as_str()) != editing;
                if tiers.iter().any(taken) {
                    bail!("a storage tier named {:?} already exists", tier.name);
                }
                match editing {
                    None => tiers.push(tier.clone()),
                    Some(name) => match tiers.iter_mut().find(|t| t.name == name) {
                        Some(edited) => *edited = tier.clone(),
                        None => bail!("storage tier {name:?} not found"),
                    },
                }
                Ok(())
            })
        });
        match saved {
            Ok(()) => Response::see_other("/settings/tiers"),
            Err(err) => self.tier_form(tier, editing, Some(err)),
        }
    }

    pub(super) fn delete_tier(&self, request: &Request) -> Response {
        let deleted = self.update_config(|config| {
            config.tiers.retain(|tier| tier.name != request.param);
            Ok(())
        });
        match deleted {
            Ok(()) => Response::see_other("/settings/tiers"),
            Err(err) => self.tiers_page(Some(Err(err))),
        }
    }
}

/// Reads the tier form, and whether what it says makes sense by itself. Whatever could be
/// read comes back either way, for the form to show again.
fn submitted_tier(request: &Request) -> (Tier, anyhow::Result<()>) {
    let mut tier = Tier {
        name: request.trimmed("name"),
        role: TierRole::from(request.field("role").as_str()),
        require_mount: request.checked("require_mount"),
        ..Tier::default()
    };
    let paths = request.field("paths");
    let paths = paths.lines().map(str::trim).filter(|path| !path.is_empty());
    tier.paths = paths.map(str::to_string).collect();

    // No domain means the form didn't offer the choice: a library tier, which is written
    // without one.
    let domain = TierDomain::from(request.field("domain").as_str());
    if domain != TierDomain::Library {
        tier.domain = domain;
    }
    if tier.is_downloads() {
        // A downloads tier holds any torrent, so media types never apply, and only it can
        // allow deletes - which takes an explicit choice: anything short of one, a missing
        // field included, leaves it read-only.
        tier.allow_deletes = request.field("access") == "allow_deletes";
    } else {
        for (field, media) in [
            ("media_movie", MediaType::Movie),
            ("media_tv", MediaType::Tv),
        ] {
            if request.checked(field) {
                tier.media.push(media);
            }
        }
    }

    let percent = |field: &str, label: &str| match request.trimmed(field).as_str() {
        "" => Ok(0.0),
        text => text
            .parse()
            .map_err(|_| anyhow::anyhow!("{label} must be a number")),
    };
    let mut check = || {
        ensure!(!tier.name.is_empty(), "name is required");
        // The target only applies to cold tiers. The max applies to both: zero or blank on
        // a hot tier selects the built-in default, while a cold tier needs one.
        if tier.is_cold() {
            tier.target_used_percent = percent("target_used_percent", "target used percent")?;
        }
        // Nothing is reclaimed onto a download drive, so its max is never offered, and
        // never kept from a stray submission either.
        if tier.is_cold() || !tier.is_downloads() {
            tier.max_used_percent = percent("max_used_percent", "max used percent")?;
        }
        Ok(())
    };
    let valid = check();
    (tier, valid)
}
