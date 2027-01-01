//! Coldarr is a policy-based storage-tiering balancer for Radarr/Sonarr
//! libraries. It decides what belongs on hot vs. cold storage and asks
//! Radarr/Sonarr to relocate it, so their databases stay correct.

pub mod arrapi;
pub mod cli;
pub mod config;
pub mod conncheck;
pub mod cutoffcache;
pub mod deluge;
pub mod diskusage;
pub mod downloader;
pub mod engine;
pub mod env;
pub mod errors;
pub mod fsutil;
pub mod history;
pub mod http;
pub mod importcache;
pub mod jellyfin;
pub mod json;
pub mod linkcache;
pub mod logging;
pub mod medialibrary;
pub mod model;
pub mod mover;
pub mod notify;
pub mod orphans;
pub mod parallel;
pub mod paths;
pub mod planner;
pub mod plex;
pub mod qbit;
pub mod report;
pub mod scheduler;
pub mod scoring;
pub mod secrets;
pub mod store;
#[cfg(test)]
mod testclients;
#[cfg(test)]
pub mod testserver;
pub mod time;
pub mod torrents;
pub mod trackercache;
pub mod transmission;
pub mod webui;
