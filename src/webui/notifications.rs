use anyhow::{Context as _, ensure};
use askama::Template;
use url::Url;

use super::connections::{TestResult, same_address};
use super::web::{Request, Response};
use super::{Nav, Outcome, Server};
use crate::config::{NotificationService, NotificationsConfig};
use crate::notify::{self, Notifier};
use crate::secrets::Connection;

#[derive(Template)]
#[template(path = "settings_notifications.html")]
struct NotificationsPage {
    nav: Nav,
    outcome: Outcome,
    /// Each service, and whether its URL is saved. The URL itself is never shown, any more
    /// than an API key is.
    services: [(NotificationService, bool); 3],
    /// Whether a custom webhook's headers are saved. They aren't shown either.
    headers_set: bool,
    settings: NotificationsConfig,
}

impl NotificationsPage {
    /// The JSON a custom webhook is sent, ready to edit.
    fn body(&self) -> &str {
        if self.settings.custom_body.is_empty() {
            notify::DEFAULT_BODY
        } else {
            &self.settings.custom_body
        }
    }
}

impl Server {
    /// Sends notifications as the settings say to, if there's a URL to send them to.
    pub(super) fn notifier(&self) -> Notifier {
        let settings = self.config().notifications.clone();
        notifier(self.webhook(settings.service), settings)
    }

    /// Where a service's notifications go: its URL, and for a custom webhook its headers,
    /// stored as the API key. Both can act as a bearer credential, so they're encrypted
    /// with the apps' keys rather than kept in coldarr.yaml.
    fn webhook(&self, service: NotificationService) -> Connection {
        self.connections.get(service.app()).unwrap_or_default()
    }

    pub(super) fn notifications_page(&self, outcome: Outcome) -> Response {
        self.notifications_page_with(outcome, self.config().notifications.clone())
    }

    fn notifications_page_with(&self, outcome: Outcome, settings: NotificationsConfig) -> Response {
        let custom = self.webhook(NotificationService::Custom);
        Response::page(&NotificationsPage {
            nav: self.nav(),
            outcome,
            services: NotificationService::ALL
                .map(|service| (service, !self.webhook(service).url.is_empty())),
            headers_set: !custom.api_key.is_empty(),
            settings,
        })
    }

    pub(super) fn save_notifications(&self, request: &Request) -> Response {
        let settings = self.typed_settings(request);
        let save = || {
            let service = chosen(request)?;
            let webhook = self.typed_webhook(service, request)?;
            notify::parse_body(&settings.custom_body)?;
            self.connections.set(service.app(), webhook)?;
            self.update_config(|config| {
                config.notifications = settings.clone();
                Ok(())
            })?;
            Ok("Notification settings saved.".to_string())
        };
        let saved = save();
        // After a mistake the page keeps what was typed: a custom body can be long.
        self.notifications_page_with(Some(saved), settings)
    }

    pub(super) fn delete_notifications(&self, request: &Request) -> Response {
        let delete = || {
            let service = chosen(request)?;
            self.connections.delete(service.app())?;
            Ok(format!("{} removed.", service.url_name()))
        };
        self.notifications_page(Some(delete()))
    }

    /// Tests the form as filled in, so settings can be tried before they're saved. The URL,
    /// headers and tag fall back to the saved ones when they're blank.
    pub(super) fn test_notifications(&self, request: &Request) -> Response {
        let mut settings = self.typed_settings(request);
        if settings.tag.is_empty() {
            settings.tag.clone_from(&self.config().notifications.tag);
        }
        let test = || {
            let service = chosen(request)?;
            let webhook = self.typed_webhook(service, request)?;
            notifier(webhook, settings).test()?;
            Ok(format!("Sent - check {}", service.destination()))
        };
        Response::page(&TestResult(test()))
    }

    /// The settings as the form has them. Those of a service other than the one it chooses
    /// stay as they're saved.
    fn typed_settings(&self, request: &Request) -> NotificationsConfig {
        let mut settings = self.config().notifications.clone();
        let Ok(service) = chosen(request) else {
            return settings;
        };
        settings.service = service;
        settings.verbose = request.checked("verbose");
        if service != NotificationService::Discord {
            settings.markdown = request.checked("markdown");
        }
        if service == NotificationService::Apprise {
            settings.tag = request.trimmed("tag");
        }
        if service == NotificationService::Custom {
            settings.custom_body = request.trimmed("custom_body").replace("\r\n", "\n");
            if settings.custom_body == notify::DEFAULT_BODY {
                settings.custom_body.clear();
            }
        }
        settings
    }

    /// Where the form says the service's notifications go. Neither its URL nor its headers
    /// are ever shown, so a blank field means the saved one stays. Clearing them is what the
    /// Remove button is for.
    fn typed_webhook(
        &self,
        service: NotificationService,
        request: &Request,
    ) -> anyhow::Result<Connection> {
        let mut webhook = self.webhook(service);
        let saved_url = webhook.url.clone();
        let name = service.url_name();
        let url = request.trimmed(&format!("{}_url", service.app()));
        if !url.is_empty() {
            let valid = Url::parse(&url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
            ensure!(valid, "{name} must be a valid http:// or https:// URL");
            webhook.url = url;
        }
        ensure!(!webhook.url.is_empty(), "{name} is required");
        if service == NotificationService::Custom {
            let headers = request.trimmed("custom_headers");
            notify::parse_headers(&headers)?;
            if !headers.is_empty() || request.checked("clear_headers") {
                webhook.api_key = headers;
            } else if !webhook.api_key.is_empty() {
                // As with an app's API key, a session alone mustn't be enough to collect them.
                ensure!(
                    same_address(&webhook.url, &saved_url),
                    "Enter the headers again for this URL, or tick Forget the saved headers: saved headers are only sent to the URL they were saved for."
                );
            }
        }
        Ok(webhook)
    }
}

/// The service a form is about.
fn chosen(request: &Request) -> anyhow::Result<NotificationService> {
    NotificationService::of(&request.field("service")).context("unknown notification service")
}

fn notifier(webhook: Connection, settings: NotificationsConfig) -> Notifier {
    Notifier {
        service: settings.service,
        url: webhook.url,
        verbose: settings.verbose,
        markdown: settings.markdown,
        tag: settings.tag,
        headers: webhook.api_key,
        body: settings.custom_body,
    }
}
