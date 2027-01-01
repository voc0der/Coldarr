use askama::Template;

use super::connections::same_address;
use super::oidc::{AUTH_BASIC, AUTH_POST, SECRET_APP, Settings, stored_secret};
use super::web::{Request, Response};
use super::{Nav, Outcome, Server};
use crate::config::OidcAuthConfig;

#[derive(Template)]
#[template(path = "settings_auth.html")]
struct AuthPage {
    nav: Nav,
    outcome: Outcome,
    oidc: OidcAuthConfig,
    client_secret_set: bool,
    locked: bool,
    /// Who the reverse proxy signed in. Only it can sign them out.
    user: Option<String>,
}

impl AuthPage {
    fn client_secret_post(&self) -> bool {
        self.oidc.token_auth_method == AUTH_POST
    }
}

impl Server {
    pub(super) fn auth_page(&self, request: &Request) -> Response {
        self.show_auth(request, self.oidc_settings(), None)
    }

    fn show_auth(&self, request: &Request, settings: Settings, outcome: Outcome) -> Response {
        Response::page(&AuthPage {
            nav: self.nav(),
            outcome,
            client_secret_set: !settings.client_secret.is_empty(),
            locked: settings.env_locked,
            oidc: settings.oidc,
            user: request.user.clone(),
        })
    }

    pub(super) fn save_auth(&self, request: &Request) -> Response {
        let current = self.oidc_settings();
        if current.env_locked {
            let err = anyhow::anyhow!(
                "OIDC auth is currently set through environment variables and cannot be edited here."
            );
            return self.show_auth(request, current, Some(Err(err)));
        }

        let or = |name: &str, default: &str| {
            Some(request.trimmed(name))
                .filter(|v| !v.is_empty())
                .unwrap_or(default.to_string())
        };
        let post = request.checked("client_secret_post");
        let mut submitted = Settings {
            oidc: OidcAuthConfig {
                enabled: request.checked("enabled"),
                issuer_url: request.trimmed("issuer_url"),
                client_id: request.trimmed("client_id"),
                redirect_url: request.trimmed("redirect_url"),
                required_group: or("required_group", "coldarr"),
                groups_claim: or("groups_claim", "groups"),
                token_auth_method: if post { AUTH_POST } else { AUTH_BASIC }.to_string(),
                auto_login: request.checked("auto_login"),
            },
            client_secret: request.trimmed("client_secret"),
            env_locked: false,
        };

        // What's wrong with the form is said on the form as it was filled in.
        let stored = self.connections.get(SECRET_APP).unwrap_or_default().api_key;
        if submitted.client_secret.is_empty() && !stored.is_empty() {
            // A saved secret is only sent to the issuer it was saved for, the way a
            // connection's saved key only goes to its own URL: otherwise a session alone
            // could point sign-in at a provider of its own and collect the secret from the
            // token request.
            let issuer = &submitted.oidc.issuer_url;
            if !issuer.is_empty() && !same_address(issuer, &self.config().auth.oidc.issuer_url) {
                let err = anyhow::anyhow!(
                    "Enter the client secret again for this issuer: a saved secret is only sent to the issuer it was saved for."
                );
                return self.show_auth(request, submitted, Some(Err(err)));
            }
            submitted.client_secret = stored;
        }
        if submitted.oidc.enabled
            && let Err(err) = submitted.validate()
        {
            return self.show_auth(request, submitted, Some(Err(err)));
        }

        let saved = self
            .store_auth(submitted)
            .map(|()| "OIDC auth settings saved.".to_string());
        self.show_auth(request, self.oidc_settings(), Some(saved))
    }

    fn store_auth(&self, settings: Settings) -> anyhow::Result<()> {
        let Settings {
            oidc,
            client_secret,
            ..
        } = settings;
        let client_id = oidc.client_id.clone();
        self.update_config(|config| {
            config.auth.oidc = oidc;
            Ok(())
        })?;
        if client_id.is_empty() && client_secret.is_empty() {
            self.connections.delete(SECRET_APP).map_err(|err| {
                err.context("auth settings saved, but removing stored OIDC secret failed")
            })
        } else {
            let secret = stored_secret(&client_id, &client_secret);
            self.connections
                .set(SECRET_APP, secret)
                .map_err(|err| err.context("auth settings saved, but storing OIDC secret failed"))
        }
    }
}
