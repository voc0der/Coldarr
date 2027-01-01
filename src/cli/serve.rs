//! `coldarr serve`: the web GUI.

use std::convert::Infallible;

use super::Session;
use crate::config::Config;
use crate::env;
use crate::webui::{ListenOptions, Listener, Server};

/// Each can be set by an environment variable instead, as is easiest for a container.
#[derive(Debug, clap::Args)]
pub struct Options {
    /// Address to listen on (default ":8478", or COLDARR_LISTEN_ADDR if set)
    #[arg(long, value_name = "ADDR")]
    listen: Option<String>,
    /// TLS certificate file for serving HTTPS (default can be set via COLDARR_TLS_CERT_FILE)
    #[arg(long, value_name = "FILE")]
    tls_cert_file: Option<String>,
    /// TLS private key file for serving HTTPS (default can be set via COLDARR_TLS_KEY_FILE)
    #[arg(long, value_name = "FILE")]
    tls_key_file: Option<String>,
    /// Comma-separated reverse proxy CIDRs whose forwarded headers should be trusted
    /// (default can be set via COLDARR_TRUSTED_REVERSE_PROXIES_CIDR or
    /// TRUSTED_REVERSE_PROXIES_CIDR)
    #[arg(long, value_name = "CIDRS")]
    trusted_reverse_proxies_cidr: Option<String>,
    /// Header in which those proxies name the user they signed in, such as Remote-User, to
    /// let that user in without another sign-in (default can be set via
    /// COLDARR_AUTH_PROXY_HEADER)
    #[arg(long, value_name = "HEADER")]
    auth_proxy_header: Option<String>,
}

impl Options {
    fn resolve(self) -> ListenOptions {
        let or = |given: Option<String>, names: &[&str]| given.unwrap_or_else(|| env::first(names));
        let addr = or(self.listen, &["COLDARR_LISTEN_ADDR"]);
        ListenOptions {
            addr: match addr.as_str() {
                "" => ":8478".into(),
                // A bare port is the easiest mistake to make here, and the easiest to forgive.
                port if port.bytes().all(|b| b.is_ascii_digit()) => format!(":{port}"),
                _ => addr,
            },
            tls_cert_file: or(self.tls_cert_file, &["COLDARR_TLS_CERT_FILE"]),
            tls_key_file: or(self.tls_key_file, &["COLDARR_TLS_KEY_FILE"]),
            trusted_proxies: or(
                self.trusted_reverse_proxies_cidr,
                &[
                    "COLDARR_TRUSTED_REVERSE_PROXIES_CIDR",
                    "TRUSTED_REVERSE_PROXIES_CIDR",
                ],
            ),
            user_header: or(self.auth_proxy_header, &["COLDARR_AUTH_PROXY_HEADER"]),
        }
    }
}

impl Session<'_> {
    /// Only returns if the GUI can't be served.
    pub(super) fn serve(&self, options: Options) -> anyhow::Result<Infallible> {
        let config = Config::load_for_server(&self.config_path)?;
        let server = Server::new(&self.config_path, config, self.connection_store()?)?;
        let listener = Listener::bind(&options.resolve())?;
        server.start_scheduler();
        listener.serve(server)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::testing;

    fn options() -> Options {
        Options {
            listen: None,
            tls_cert_file: None,
            tls_key_file: None,
            trusted_reverse_proxies_cidr: None,
            auth_proxy_header: None,
        }
    }

    #[test]
    fn options_come_from_the_environment_too() {
        for name in [
            "COLDARR_LISTEN_ADDR",
            "COLDARR_TLS_CERT_FILE",
            "COLDARR_TLS_KEY_FILE",
            "COLDARR_TRUSTED_REVERSE_PROXIES_CIDR",
            "TRUSTED_REVERSE_PROXIES_CIDR",
            "COLDARR_AUTH_PROXY_HEADER",
        ] {
            testing::unset(name);
        }
        let resolved = options().resolve();
        assert_eq!((&*resolved.addr, &*resolved.trusted_proxies), (":8478", ""));
        assert_eq!(resolved.user_header, "");

        testing::set("COLDARR_LISTEN_ADDR", "127.0.0.1:9000");
        testing::set("COLDARR_TLS_CERT_FILE", "/certs/cert.pem");
        testing::set("COLDARR_TLS_KEY_FILE", "/certs/key.pem");
        testing::set("TRUSTED_REVERSE_PROXIES_CIDR", "192.168.0.0/16");
        testing::set("COLDARR_AUTH_PROXY_HEADER", "Remote-User");
        let resolved = options().resolve();
        assert_eq!(resolved.addr, "127.0.0.1:9000");
        assert_eq!(resolved.tls_cert_file, "/certs/cert.pem");
        assert_eq!(resolved.tls_key_file, "/certs/key.pem");
        assert_eq!(resolved.trusted_proxies, "192.168.0.0/16");
        assert_eq!(resolved.user_header, "Remote-User");
        testing::set("COLDARR_TRUSTED_REVERSE_PROXIES_CIDR", "10.0.0.0/8");
        assert_eq!(options().resolve().trusted_proxies, "10.0.0.0/8");

        for (given, want) in [
            ("8478", ":8478"),
            (":80", ":80"),
            ("0.0.0.0:80", "0.0.0.0:80"),
            ("localhost:80", "localhost:80"),
        ] {
            let options = Options {
                listen: Some(given.into()),
                ..options()
            };
            assert_eq!(options.resolve().addr, want);
        }
    }
}
