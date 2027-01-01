//! The `coldarr` command line.

mod apply;
mod connections;
mod serve;
#[cfg(test)]
mod tests;

use std::fmt::Display;
use std::io::{self, BufRead, Write};
use std::process::{self, ExitCode};
use std::sync::Arc;
use std::thread;

use anyhow::bail;
use clap::{CommandFactory as _, Parser, Subcommand};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::config::Config;
use crate::engine::{Engine, Inventory};
use crate::env;
use crate::paths;
use crate::planner::Plan;
use crate::report;
use crate::secrets;
use crate::time::Time;

/// Storage-tiering balancer for Radarr/Sonarr libraries
///
/// Coldarr analyzes disk usage and library metadata from Radarr/Sonarr, decides which
/// movies and series belong on hot vs. cold storage, and asks those apps to relocate
/// items so their databases remain the source of truth.
#[derive(Debug, Parser)]
#[command(name = "coldarr", version = env!("COLDARR_VERSION"))]
struct Cli {
    /// Path to config file (default "coldarr.yaml", or COLDARR_CONFIG if set)
    #[arg(short, long, global = true, value_name = "FILE")]
    config: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show tier usage and scored inventory - read-only, makes no changes
    Report,
    /// Build and print a proposed move plan - dry run, makes no changes
    Plan,
    /// Build a move plan and execute it through Radarr/Sonarr, after confirmation
    Apply {
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Run the Coldarr web GUI
    ///
    /// Runs a persistent web server for configuring connections and tiers, viewing disk
    /// usage, previewing move plans, and applying them - a browser-based alternative to the
    /// report/plan/apply CLI commands, backed by the same config.
    Serve(serve::Options),
    /// Print the Coldarr version
    Version,
    /// Manage Radarr, Sonarr, Lidarr, media server and download client connections (stored encrypted,
    /// or set via env vars)
    #[command(subcommand)]
    Connections(connections::Command),
    /// Generate the autocompletion script for a shell
    Completion { shell: clap_complete::Shell },
}

/// Runs the command this process was started with. One that fails says why on stderr
/// and exits 1, for scripts to act on.
pub fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return if err.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    exit_on_signals();
    let mut session = Session::new(
        cli.config,
        Box::new(io::stdout()),
        Box::new(io::stderr()),
        Box::new(io::stdin().lock()),
    );
    match session.run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            session.warn(format_args!("error: {err:#}"));
            ExitCode::FAILURE
        }
    }
}

/// Has Ctrl-C and `docker stop` end Coldarr at once. They would anyway, except in a container:
/// Coldarr is its first process, and the kernel only passes that one signals it handles.
/// Nothing needs winding down - every file is replaced whole, and moves are the apps' own.
fn exit_on_signals() {
    let mut signals = Signals::new([SIGINT, SIGTERM]).expect("both can be handled");
    thread::spawn(move || {
        let signal = signals.forever().next();
        process::exit(128 + signal.unwrap_or(SIGTERM));
    });
}

/// One command's settings and where it reads and writes.
struct Session<'a> {
    config_path: String,
    out: Box<dyn Write + 'a>,
    err: Box<dyn Write + 'a>,
    input: Box<dyn BufRead + 'a>,
}

impl<'a> Session<'a> {
    /// The config comes from COLDARR_CONFIG when it isn't named on the command line,
    /// which is how the Docker image points Coldarr at /config.
    fn new(
        config: Option<String>,
        out: Box<dyn Write + 'a>,
        err: Box<dyn Write + 'a>,
        input: Box<dyn BufRead + 'a>,
    ) -> Session<'a> {
        let from_env = || Some(env::get("COLDARR_CONFIG")).filter(|path| !path.is_empty());
        let config_path = config.or_else(from_env);
        Session {
            config_path: config_path.unwrap_or_else(|| "coldarr.yaml".to_string()),
            out,
            err,
            input,
        }
    }

    fn run(&mut self, command: Option<Command>) -> anyhow::Result<()> {
        match command {
            None => self.print(Cli::command().render_long_help()),
            Some(Command::Report) => {
                let inventory = self.load_engine()?.build_inventory(Time::now())?;
                self.print(report::tier_usage(&inventory));
                self.print(report::summary(&inventory, 20));
                self.print(report::warnings(&inventory.warnings));
            }
            Some(Command::Plan) => {
                self.plan(&self.load_engine()?)?;
            }
            Some(Command::Apply { yes }) => self.apply(yes)?,
            Some(Command::Serve(options)) => match self.serve(options)? {},
            Some(Command::Version) => self.print(concat!(env!("COLDARR_VERSION"), "\n")),
            Some(Command::Connections(command)) => self.connections(command)?,
            Some(Command::Completion { shell }) => {
                clap_complete::generate(shell, &mut Cli::command(), "coldarr", &mut self.out);
            }
        }
        Ok(())
    }

    /// Builds a plan from the library as it is now, and prints both.
    fn plan(&mut self, engine: &Engine) -> anyhow::Result<(Inventory, Plan)> {
        let now = Time::now();
        let inventory = engine.build_inventory(now)?;
        self.print(report::tier_usage(&inventory));
        self.print(report::warnings(&inventory.warnings));

        let plan = engine.build_plan(&inventory, now);
        self.print(report::plan(&plan));
        let before = inventory.storage.usable_usage();
        self.print(report::projected_usage(
            &before,
            &plan.final_usage,
            &inventory.tiers,
        ));
        Ok((inventory, plan))
    }

    fn load_engine(&self) -> anyhow::Result<Engine> {
        let config = Config::load(&self.config_path)?;
        let engine = Engine::new(Arc::new(config), &self.connection_store()?)?;
        if engine.radarr.is_none() && engine.sonarr.is_none() {
            bail!(
                "no Radarr or Sonarr connection is configured - set one via `coldarr connections set`, the web GUI, or RADARR_URL/RADARR_API_KEY (or SONARR_*) env vars"
            );
        }
        Ok(engine)
    }

    fn config_dir(&self) -> String {
        paths::dir(&self.config_path)
    }

    /// The encrypted connection store, which lives alongside the config file.
    fn connection_store(&self) -> anyhow::Result<secrets::Store> {
        secrets::Store::load_or_create(&self.config_dir())
    }

    /// Prints `text` as it is. A closed stdout is no reason to stop part way through
    /// moving files.
    fn print(&mut self, text: impl Display) {
        let _ = write!(self.out, "{text}").and_then(|()| self.out.flush());
    }

    /// Prints a line on stderr.
    fn warn(&mut self, line: impl Display) {
        let _ = writeln!(self.err, "{line}");
    }
}
