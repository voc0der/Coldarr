//! Stands up a fake environment for Coldarr to run against, so its web GUI can
//! be screenshotted (or poked at) with realistic data and no real media server
//! anywhere near it:
//!
//!   - fake drives: FUSE mounts whose statfs reports the fixture's capacity and
//!     usage, so a "16TB" satellite at 89% costs nothing (see [`drive`])
//!   - fake Radarr, Sonarr, Jellyfin and qBittorrent APIs serving the fixture,
//!     whose moves really copy between those drives over a few seconds
//!
//! It runs inside the gallery container (see Dockerfile and entrypoint.sh),
//! which is where the FUSE mounts live; Coldarr runs in the same container so
//! it sees them.

mod arr;
mod drive;
mod fixture;
mod http;
mod jellyfin;
mod library;
mod qbittorrent;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use clap::Parser;
use jiff::Timestamp;

use drive::Drive;
use fixture::{App, Fixture};
use library::Library;

#[derive(Parser)]
struct Args {
    /// The fixture describing the drives and library
    #[arg(long)]
    fixture: PathBuf,
    /// The coldarr.yaml Coldarr will run with: its tier paths are created on the drives
    #[arg(long)]
    coldarr_config: PathBuf,
    /// Write a seeded move history here, in Coldarr's own format
    #[arg(long)]
    history_out: PathBuf,
    /// Create this file once the drives are mounted and the APIs are listening
    #[arg(long)]
    ready_file: PathBuf,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let fixture = Fixture::load(&args.fixture)?;
    let tiers = fixture::load_tiers(&args.coldarr_config)?;
    let versions = fixture.versions.clone();

    let drives: Vec<Arc<Drive>> = fixture.drives.iter().map(Drive::new).collect();
    let library = Arc::new(Library::new(
        &fixture,
        &tiers,
        drives.clone(),
        Timestamp::now(),
    )?);

    // Tier paths are created twice: under the mountpoint before mounting, and on
    // the drive after. Unmounting a drive then leaves what a dead drive leaves in
    // Docker - its tier directories still there, empty, on the system disk -
    // which is exactly what Coldarr's mount check is for.
    library.create_root_folders()?;
    let mut mounts = Vec::new();
    for drive in &drives {
        mounts.push(drive.mount()?);
    }
    library.create_root_folders()?;

    library.seed(&fixture.orphans).context("seeding library")?;
    for drive in &drives {
        drive.calibrate()?;
        eprintln!("gallery: drive {drive}");
    }

    let history = library.history(&tiers)?;
    fs::write(&args.history_out, serde_json::to_vec_pretty(&history)?)
        .with_context(|| format!("writing {}", args.history_out.display()))?;

    for (app, port, version) in [
        (App::Radarr, 7878, versions.radarr),
        (App::Sonarr, 8989, versions.sonarr),
    ] {
        let library = library.clone();
        http::serve(app.name(), port, move |request| {
            arr::answer(&library, app, &version, request)
        })?;
    }
    let shown = library.clone();
    http::serve("jellyfin", 8096, move |request| {
        jellyfin::answer(&shown, &versions.jellyfin, request)
    })?;
    http::serve("qbittorrent", 8080, move |request| {
        qbittorrent::answer(&library, &versions.qbittorrent, request)
    })?;

    fs::write(&args.ready_file, "")
        .with_context(|| format!("writing {}", args.ready_file.display()))?;
    loop {
        std::thread::park();
    }
}
