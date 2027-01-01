use anyhow::{Context as _, bail, ensure};
use clap::Subcommand;
use clap::builder::{NonEmptyStringValueParser, PossibleValuesParser};

use super::Session;
use crate::conncheck;
use crate::secrets::{Source, takes_api_key, takes_password, takes_username};

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// Show the effective connection for each app and where it comes from
    List,
    /// Store connection info for an app, encrypted
    Set {
        #[arg(value_parser = PossibleValuesParser::new(conncheck::APPS))]
        app: String,
        /// Base URL, e.g. http://radarr:7878
        #[arg(long, value_parser = NonEmptyStringValueParser::new())]
        url: String,
        /// API key, or plex's token (optional for qbittorrent, which needs 5.2+ for keys; not
        /// for deluge or transmission)
        #[arg(
            long,
            visible_alias = "token",
            value_name = "KEY",
            default_value = "",
            hide_default_value = true
        )]
        api_key: String,
        /// Username (qbittorrent and transmission only - leave out if it doesn't ask for a
        /// login)
        #[arg(
            long,
            value_name = "NAME",
            default_value = "",
            hide_default_value = true
        )]
        username: String,
        /// Password (qbittorrent, transmission and deluge only)
        #[arg(long, default_value = "", hide_default_value = true)]
        password: String,
        /// Store but mark disabled (jellyfin only - every other app is enabled whenever
        /// configured)
        #[arg(long)]
        disabled: bool,
    },
    /// Test the currently effective connection for an app
    Test {
        #[arg(value_parser = PossibleValuesParser::new(conncheck::APPS))]
        app: String,
    },
    /// Remove a stored connection
    Delete {
        #[arg(value_parser = PossibleValuesParser::new(conncheck::APPS))]
        app: String,
    },
}

impl Session<'_> {
    pub(super) fn connections(&mut self, command: Command) -> anyhow::Result<()> {
        match command {
            Command::List => {
                let store = self.connection_store()?;
                for app in conncheck::APPS {
                    let (conn, source) = store.effective(app);
                    if source == Source::None {
                        self.print(format_args!("{app:<12} not configured\n"));
                        continue;
                    }
                    let mut signs_in = String::new();
                    if takes_api_key(app) {
                        signs_in += &format!(", key: {}", mask(&conn.api_key));
                    }
                    if takes_username(app) {
                        signs_in += &format!(", login: {}", or_none(&conn.username));
                    } else if takes_password(app) {
                        signs_in += &format!(", password: {}", mask(&conn.password));
                    }
                    self.print(format_args!(
                        "{app:<12} {} (source: {source}, enabled: {}{signs_in})\n",
                        conn.url, conn.enabled,
                    ));
                }
            }
            Command::Set {
                app,
                url,
                api_key,
                username,
                password,
                disabled,
            } => {
                // A download client can be reachable with a URL alone, if it's set to let
                // Coldarr in without signing in; every other app needs its key.
                ensure!(
                    takes_password(&app) || !api_key.is_empty(),
                    "--api-key is required for {app}"
                );
                for (option, value, taken) in [
                    ("--api-key", &api_key, takes_api_key(&app)),
                    ("--username", &username, takes_username(&app)),
                    ("--password", &password, takes_password(&app)),
                ] {
                    ensure!(taken || value.is_empty(), "{app} has no use for {option}");
                }
                ensure!(
                    password.is_empty() || !username.is_empty() || !takes_username(&app),
                    "--password needs --username"
                );

                let store = self.connection_store()?;
                // Saved over what's already stored rather than replacing it, so the
                // External URL - set only in the web GUI - survives.
                let mut conn = store.get(&app).unwrap_or_default();
                conn.url = url;
                conn.api_key = api_key;
                conn.username = username;
                conn.password = password;
                conn.enabled = !disabled;
                store.set(&app, conn)?;
                self.print(format_args!("saved {app} connection\n"));
            }
            Command::Test { app } => {
                let (conn, source) = self.connection_store()?.effective(&app);
                if source == Source::None {
                    bail!("{app} is not configured");
                }
                let version = conncheck::test(&app, &conn).with_context(|| app.clone())?;
                self.print(format_args!(
                    "{app}: connected (version {version}, source: {source})\n"
                ));
            }
            Command::Delete { app } => {
                self.connection_store()?.delete(&app)?;
                self.print(format_args!(
                    "deleted stored {app} connection (env var override, if any, still applies)\n"
                ));
            }
        }
        Ok(())
    }
}

fn or_none(s: &str) -> &str {
    if s.is_empty() { "(none)" } else { s }
}

/// All but the last four characters starred out, or all of a key no longer than that.
pub(super) fn mask(key: &str) -> String {
    let hidden = match key.chars().count() {
        0 => return or_none(key).to_string(),
        n if n <= 4 => n,
        n => n - 4,
    };
    let shown: String = key.chars().skip(hidden).collect();
    "*".repeat(hidden) + &shown
}
