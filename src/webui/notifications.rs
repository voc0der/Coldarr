use anyhow::ensure;
use askama::Template;
use url::Url;

use super::connections::TestResult;
use super::web::{Request, Response};
use super::{Nav, Outcome, Server};
use crate::config::NotificationsConfig;
use crate::notify::Notifier;
use crate::secrets::Connection;

/// What the Apprise URL is stored under. It can itself act as a bearer credential, so it's
/// encrypted with the apps' keys rather than kept in coldarr.yaml.
const URL_APP: &str = "apprise";

#[derive(Template)]
#[template(path = "settings_notifications.html")]
struct NotificationsPage {
    nav: Nav,
    outcome: Outcome,
    /// The URL itself is never shown, any more than an API key is.
    url_set: bool,
    settings: NotificationsConfig,
}

impl Server {
    /// Sends notifications as the settings say to, if there's a URL to send them to.
    pub(super) fn notifier(&self) -> Notifier {
        let NotificationsConfig {
            verbose,
            markdown,
            tag,
        } = self.config().notifications.clone();
        Notifier {
            url: self.apprise_url(),
            verbose,
            markdown,
            tag,
        }
    }

    fn apprise_url(&self) -> String {
        self.connections.get(URL_APP).unwrap_or_default().url
    }

    pub(super) fn notifications_page(&self, outcome: Outcome) -> Response {
        Response::page(&NotificationsPage {
            nav: self.nav(),
            outcome,
            url_set: !self.apprise_url().is_empty(),
            settings: self.config().notifications.clone(),
        })
    }

    pub(super) fn save_notifications(&self, request: &Request) -> Response {
        let save = || {
            // A blank URL means "keep whatever's saved", as an API key does. Clearing it is
            // what the Remove button is for.
            let url = request.trimmed("apprise_url");
            if !url.is_empty() {
                check_url(&url)?;
                self.connections.set(
                    URL_APP,
                    Connection {
                        url,
                        ..Connection::default()
                    },
                )?;
            }
            self.update_config(|config| {
                config.notifications = NotificationsConfig {
                    verbose: request.checked("verbose"),
                    markdown: request.checked("markdown"),
                    tag: request.trimmed("tag"),
                };
                Ok(())
            })?;
            Ok("Notification settings saved.".to_string())
        };
        self.notifications_page(Some(save()))
    }

    pub(super) fn delete_notifications(&self) -> Response {
        let deleted = self.connections.delete(URL_APP);
        self.notifications_page(Some(deleted.map(|()| "Apprise URL removed.".to_string())))
    }

    /// Tests the form as filled in, so settings can be tried before they're saved. The URL
    /// and tag fall back to the saved ones when they're blank.
    pub(super) fn test_notifications(&self, request: &Request) -> Response {
        let or = |name: &str, saved: String| {
            Some(request.trimmed(name))
                .filter(|value| !value.is_empty())
                .unwrap_or(saved)
        };
        let notifier = Notifier {
            url: or("apprise_url", self.apprise_url()),
            tag: or("tag", self.config().notifications.tag.clone()),
            markdown: request.checked("markdown"),
            verbose: false,
        };
        let test = || {
            ensure!(
                !notifier.url.is_empty(),
                "Enter an Apprise URL (or save one first) to test"
            );
            check_url(&notifier.url)?;
            notifier.test()?;
            Ok("Sent - check your Apprise endpoint".to_string())
        };
        Response::page(&TestResult(test()))
    }
}

fn check_url(url: &str) -> anyhow::Result<()> {
    let valid = Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    ensure!(valid, "Apprise URL must be a valid http:// or https:// URL");
    Ok(())
}
