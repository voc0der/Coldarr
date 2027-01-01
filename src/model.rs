//! The core domain types shared across Coldarr's inventory, scoring, planning,
//! and mover modules.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::{null_default, number, strings};
use crate::time::Time;

/// Declares an enum stored as text that also keeps a value it doesn't know, so
/// validation can name the bad value instead of the file failing to parse.
macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
            /// Anything else, kept as written.
            Other(String),
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $text,)+
                    Self::Other(s) => s,
                }
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                match s {
                    $($text => Self::$variant,)+
                    _ => Self::Other(s.to_string()),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(self.as_str())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d).map(|s| Self::from(s.as_str()))
            }
        }
    };
}
pub(crate) use text_enum;

text_enum! {
    /// The kind of library item.
    MediaType {
        Movie = "movie",
        Tv = "tv",
    }
}

text_enum! {
    /// Distinguishes primary ("hot") storage, which Coldarr never steers toward
    /// any particular usage level, from overflow ("cold") storage, which
    /// Coldarr actively packs toward its target usage.
    TierRole {
        Hot = "hot",
        Cold = "cold",
    }
}

impl Default for TierRole {
    fn default() -> Self {
        TierRole::Other(String::new())
    }
}

/// The reclaim ceiling used for a hot tier whose `max_used_percent` is left
/// unset. It lives with the tier model so planning and every UI/reporting
/// surface can describe the same effective policy without each carrying its
/// own copy of the default.
pub const DEFAULT_HOT_MAX_USED_PERCENT: f64 = 97.0;

text_enum! {
    /// What a tier holds: library media that Radarr/Sonarr manage, or downloads
    /// that a download client seeds. The two are tiered by different rules and moved
    /// by different apps, but share everything about storage itself - mount
    /// checks, usage, shared-volume detection.
    TierDomain {
        Library = "library",
        Downloads = "downloads",
    }
}

impl Default for TierDomain {
    fn default() -> Self {
        TierDomain::Other(String::new())
    }
}

impl TierDomain {
    pub(crate) fn is_unset(&self) -> bool {
        self.as_str().is_empty()
    }
}

/// A named storage policy applied to one or more physical paths. Each path is
/// evaluated independently against the same thresholds - a tier is a policy
/// shared by a set of mount points, not a single pooled volume.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tier {
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    /// Unset for every tier written before downloads tiers existed, which means
    /// library - see [`Tier::effective_domain`].
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "TierDomain::is_unset"
    )]
    pub domain: TierDomain,
    #[serde(deserialize_with = "null_default")]
    pub role: TierRole,
    #[serde(deserialize_with = "strings")]
    pub paths: Vec<String>,
    /// Only for library tiers: a downloads tier holds any torrent.
    #[serde(
        rename = "media_types",
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub media: Vec<MediaType>,
    /// Only meaningful for cold tiers - the fill goal Coldarr actively packs
    /// toward. Hot tiers are never proactively packed toward a level, so leave
    /// this at zero there.
    #[serde(deserialize_with = "null_default", serialize_with = "number")]
    pub target_used_percent: f64,
    /// A hard ceiling for both roles, but it means something different for each.
    /// For cold tiers it's the fallback destination used when no tier has room
    /// under its target, never crossed even then. For hot tiers there's no
    /// target to fall back from - it's the only ceiling, checked directly, and
    /// leaving it at zero (the default) does not mean "no ceiling": Coldarr
    /// falls back to a conservative built-in default instead, since reclaiming
    /// a grow-risk item back onto hot storage by packing its destination to
    /// literal 100% used would defeat the point (no room left for the item to
    /// actually grow). Set it explicitly (up to 100) to override that default.
    /// Coldarr does not clamp either value beyond this - set max to 100 if
    /// that's genuinely what you want.
    #[serde(deserialize_with = "null_default", serialize_with = "number")]
    pub max_used_percent: f64,
    /// When true, Coldarr refuses to treat a path as usable storage unless it is
    /// backed by its own mounted drive rather than the system disk (see
    /// `diskusage::check_path`). This guards against a satellite drive being
    /// unmounted or never reaching the machine and Coldarr planning moves into
    /// the empty directory left behind.
    #[serde(deserialize_with = "null_default")]
    pub require_mount: bool,
    /// Marks a downloads tier as not read-only: Coldarr may delete files there
    /// that no download client knows about, when someone asks it to from the
    /// Orphaned Storage page. Off by default, and never allowed on a library
    /// tier - Coldarr deletes no library files.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub allow_deletes: bool,
}

impl Tier {
    /// The tier's domain, library when unset.
    pub fn effective_domain(&self) -> TierDomain {
        if self.domain.is_unset() {
            TierDomain::Library
        } else {
            self.domain.clone()
        }
    }

    /// Whether the tier holds a download client's downloads.
    pub fn is_downloads(&self) -> bool {
        self.domain == TierDomain::Downloads
    }

    pub fn is_hot(&self) -> bool {
        self.role == TierRole::Hot
    }

    pub fn is_cold(&self) -> bool {
        self.role == TierRole::Cold
    }

    /// The tier's configured hard ceiling. A hot tier may leave
    /// `max_used_percent` unset to select the built-in reclaim ceiling; cold
    /// tiers always use their explicitly configured value.
    pub fn effective_max_used_percent(&self) -> f64 {
        if self.is_hot() && self.max_used_percent == 0.0 {
            DEFAULT_HOT_MAX_USED_PERCENT
        } else {
            self.max_used_percent
        }
    }

    /// Whether this tier is configured to hold the given media type.
    pub fn accepts_media_type(&self, media: &MediaType) -> bool {
        self.media.contains(media)
    }
}

/// The tiers in `domain`, in their configured order.
pub fn tiers_in(tiers: &[Tier], domain: &TierDomain) -> Vec<Tier> {
    tiers
        .iter()
        .filter(|t| t.effective_domain() == *domain)
        .cloned()
        .collect()
}

/// Which app owns a library item and must be used to perform any move.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArrApp {
    Radarr,
    Sonarr,
}

impl ArrApp {
    pub fn as_str(self) -> &'static str {
        match self {
            ArrApp::Radarr => "radarr",
            ArrApp::Sonarr => "sonarr",
        }
    }
}

impl fmt::Display for ArrApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_str())
    }
}

/// A normalized view of a Radarr movie or Sonarr series, independent of which
/// Arr app it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaItem {
    pub arr_app: ArrApp,
    pub id: i64,
    pub media_type: MediaType,
    pub title: String,
    /// Radarr/Sonarr's own URL-safe identifier for this item (their web UI
    /// routes by this, not by ID) - used to build a deep link into the owning
    /// app.
    pub title_slug: String,

    /// The item's current full folder path on disk as reported by the owning
    /// Arr app.
    pub path: String,
    /// The root folder the item currently lives under.
    pub root_folder_path: String,

    pub size_bytes: i64,
    pub added: Time,
    pub tags: Vec<String>,

    pub quality_profile_name: String,
    pub monitored: bool,
    pub has_file: bool,
    /// True if the current file doesn't meet its quality profile's upgrade
    /// cutoff - the owning Arr app will keep searching and eventually replace
    /// it, so the folder's contents (and size) aren't settled yet. Only
    /// meaningful alongside `monitored`: an unmonitored item won't actually be
    /// searched even if this is true.
    pub quality_cutoff_not_met: bool,

    /// Only meaningful for TV: true once a series has finished airing (Sonarr
    /// status "ended"), false while continuing/upcoming.
    pub ended: bool,
    /// True if the item hasn't been released/premiered yet - for TV, Sonarr
    /// status "upcoming" (announced, no aired episodes yet); for movies, Radarr
    /// status "tba"/"announced"/"inCinemas" (not yet released for home
    /// viewing). Distinct from `ended == false` for TV, which also covers an
    /// already-airing "continuing" series.
    pub upcoming: bool,
    /// The most recent known air date for a series, if any.
    pub last_aired: Option<Time>,

    /// True if the Arr app currently has an active download, import, or upgrade
    /// in progress for this item. Items in this state must never be moved.
    pub in_active_queue: bool,

    /// True if this item is marked as a Favorite in Jellyfin (matched by path),
    /// only ever set when Jellyfin is configured. Favorited items are kept on
    /// hot storage: never moved to cold, and pulled back to hot if they are
    /// already on cold.
    pub jellyfin_favorite: bool,
}

impl Default for MediaItem {
    fn default() -> Self {
        MediaItem {
            arr_app: ArrApp::Radarr,
            id: 0,
            media_type: MediaType::Movie,
            title: String::new(),
            title_slug: String::new(),
            path: String::new(),
            root_folder_path: String::new(),
            size_bytes: 0,
            added: Time::ZERO,
            tags: Vec::new(),
            quality_profile_name: String::new(),
            monitored: false,
            has_file: false,
            quality_cutoff_not_met: false,
            ended: false,
            upcoming: false,
            last_aired: None,
            in_active_queue: false,
            jellyfin_favorite: false,
        }
    }
}

/// Uniquely identifies an item across app restarts, for history/cooldown
/// lookups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    pub arr_app: ArrApp,
    pub id: i64,
}

impl MediaItem {
    pub fn key(&self) -> Key {
        Key {
            arr_app: self.arr_app,
            id: self.id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tier(role: TierRole, max: f64) -> Tier {
        Tier {
            role,
            max_used_percent: max,
            ..Tier::default()
        }
    }

    #[test]
    fn hot_tier_without_a_max_uses_the_default() {
        assert_eq!(tier(TierRole::Hot, 0.0).effective_max_used_percent(), 97.0);
        assert_eq!(tier(TierRole::Hot, 80.0).effective_max_used_percent(), 80.0);
        assert_eq!(tier(TierRole::Cold, 0.0).effective_max_used_percent(), 0.0);
        assert_eq!(
            tier(TierRole::Cold, 95.0).effective_max_used_percent(),
            95.0
        );
    }

    #[test]
    fn unset_domain_is_library() {
        let library = Tier::default();
        let downloads = Tier {
            name: "seed".into(),
            domain: TierDomain::Downloads,
            ..Tier::default()
        };
        assert_eq!(library.effective_domain(), TierDomain::Library);
        assert!(!library.is_downloads());
        assert!(downloads.is_downloads());
        let tiers = [library.clone(), downloads.clone()];
        assert_eq!(tiers_in(&tiers, &TierDomain::Library), [library]);
        assert_eq!(tiers_in(&tiers, &TierDomain::Downloads), [downloads]);
    }

    #[test]
    fn media_types_and_keys() {
        let t = Tier {
            media: vec![MediaType::Movie],
            ..Tier::default()
        };
        assert!(t.accepts_media_type(&MediaType::Movie));
        assert!(!t.accepts_media_type(&MediaType::Tv));
        let item = MediaItem {
            arr_app: ArrApp::Sonarr,
            id: 7,
            ..MediaItem::default()
        };
        assert_eq!(
            item.key(),
            Key {
                arr_app: ArrApp::Sonarr,
                id: 7
            }
        );
        assert_eq!(
            format!("{:<8}|{}", ArrApp::Radarr, TierRole::from("odd")),
            "radarr  |odd"
        );
    }
}
