use anyhow::{Context as _, bail};
use clap::Subcommand;
use clap::builder::{NonEmptyStringValueParser, PossibleValuesParser};

use super::Session;
use crate::conncheck;
use crate::secrets::{LOGIN_APP, Source};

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
        /// API key (optional for qbittorrent, which needs 5.2+ for keys)
        #[arg(
            long,
            value_name = "KEY",
            default_value = "",
            hide_default_value = true
        )]
        api_key: String,
        /// WebUI username (qbittorrent only - leave out if its WebUI skips authentication)
        #[arg(
            long,
            value_name = "NAME",
            default_value = "",
            hide_default_value = true
        )]
        username: String,
        /// WebUI password (qbittorrent only)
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
                    let login = if app == LOGIN_APP {
                        format!(", login: {}", or_none(&conn.username))
                    } else {
                        String::new()
                    };
                    self.print(format_args!(
                        "{app:<12} {} (source: {source}, enabled: {}, key: {}{login})\n",
                        conn.url,
                        conn.enabled,
                        mask(&conn.api_key),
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
                // qBittorrent can be reachable with a URL alone (its WebUI can skip
                // authentication), and signs in with a login rather than needing an API
                // key; every other app needs its key.
                if app == LOGIN_APP {
                    if !password.is_empty() && username.is_empty() {
                        bail!("--password needs --username");
                    }
                } else if api_key.is_empty() {
                    bail!("--api-key is required for {app}");
                } else if !username.is_empty() || !password.is_empty() {
                    bail!("--username and --password are only for {LOGIN_APP}");
                }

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
