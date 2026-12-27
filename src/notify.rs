//! Sends Coldarr's Apprise webhook notifications - a plain JSON POST to a
//! user-configured Apprise (https://github.com/caronc/apprise) endpoint, following
//! the Apprise API's standard notify payload shape.

use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::Serialize;

use crate::{http, logf};

/// The Apprise notification type - Apprise uses this to choose an icon/color in
/// whatever client renders the notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Success,
    Warning,
    Failure,
}

#[derive(Serialize)]
struct Payload<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    title: &'a str,
    body: &'a str,
    #[serde(rename = "type")]
    level: Level,
    #[serde(skip_serializing_if = "str::is_empty")]
    tag: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    format: &'a str,
}

/// Sends notifications to one configured URL. With no URL, the default, it sends
/// nothing - callers never need to check "is this configured" themselves.
#[derive(Clone, Debug, Default)]
pub struct Notifier {
    pub url: String,
    pub verbose: bool,
    /// Tells Apprise to interpret bodies as Markdown rather than plain text, and
    /// makes `bold`/`code`/`join_lines` actually apply Markdown syntax instead of
    /// passing text through unchanged. Markdown messages also put their action in a
    /// formatted body header rather than Apprise's title field.
    pub markdown: bool,
    /// Restricts delivery to the Apprise notification target(s) registered under
    /// this tag on the receiving end - many Apprise API deployments route entirely
    /// by tag and return HTTP 424 ("failed dependency") if a request matches none,
    /// most often because no tag was sent at all. Left blank, no "tag" field is
    /// sent (Apprise's own default routing applies).
    pub tag: String,
}

/// Neutralizes characters Markdown would otherwise parse as emphasis delimiters -
/// without it, a tier/label containing "_" (e.g. "temphdd_path2") could
/// unintentionally start an italic span instead of rendering literally.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '*' | '_' | '~') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The line break used inside Markdown bodies - Apprise renders a bare newline in
/// Markdown as a space on HTML-backed targets, while an inline <br> survives as a
/// real break.
const MARKDOWN_BREAK: &str = "<br>";

impl Notifier {
    /// Wraps `s` in Markdown emphasis when Markdown is enabled, escaping any
    /// emphasis-like characters it already contains. Meant for short label-like
    /// values (tier names, counts, percentages).
    pub fn bold(&self, s: &str) -> String {
        if self.markdown {
            format!("**{}**", escape(s))
        } else {
            s.to_string()
        }
    }

    /// Wraps `s` in a Markdown code span when Markdown is enabled. Meant for
    /// arbitrary/identifier-like values (paths, item titles, raw error text) - a
    /// code span is never parsed for emphasis, so unlike `bold` it needs no
    /// escaping.
    pub fn code(&self, s: &str) -> String {
        if self.markdown {
            format!("`{s}`")
        } else {
            s.to_string()
        }
    }

    /// Joins lines with a line break under Markdown and "; " otherwise.
    pub fn join_lines(&self, lines: &[String]) -> String {
        lines.join(if self.markdown { MARKDOWN_BREAK } else { "; " })
    }

    /// Always sends when a URL is configured - the low-noise default every task
    /// sends exactly once per run, regardless of `verbose`.
    pub fn summary(&self, title: &str, body: &str, level: Level) {
        self.send(title, body, level);
    }

    /// Only actually sends when `verbose` is enabled, so call sites never need to
    /// check the flag themselves.
    pub fn item(&self, title: &str, body: &str, level: Level) {
        if self.verbose {
            self.send(title, body, level);
        }
    }

    /// Logs and swallows any error - a failed notification must never fail the task
    /// that triggered it.
    fn send(&self, title: &str, body: &str, level: Level) {
        if self.url.is_empty() {
            return;
        }
        if let Err(e) = self.post(title, body, level) {
            logf!("notify: sending to apprise failed: {e:#}");
        }
    }

    /// Sends one notification and returns any error - unlike the others, this
    /// exists specifically to show an operator whether their configured URL (and
    /// tag, if their Apprise setup routes by one) actually works. Under Markdown the
    /// body demonstrates bold/code, so the operator can see whether their Apprise
    /// target actually renders it rather than showing literal asterisks/backticks.
    pub fn test(&self) -> anyhow::Result<()> {
        let body = if self.markdown {
            "If you can reach your Apprise endpoint, and **this** is bold and `this` is code \
             (not literal asterisks/backticks), Markdown formatting is working."
        } else {
            "If you can see this, Coldarr can reach your Apprise endpoint."
        };
        self.post("Coldarr test notification", body, Level::Info)
    }

    fn post(&self, title: &str, body: &str, level: Level) -> anyhow::Result<()> {
        let url = &self.url;
        let header = format!("❄️`Coldarr` *{}*:{MARKDOWN_BREAK}{body}", escape(title));
        let payload = Payload {
            title: if self.markdown { "" } else { title },
            body: if self.markdown { &header } else { body },
            level,
            tag: &self.tag,
            format: if self.markdown { "markdown" } else { "" },
        };
        let data = serde_json::to_vec(&payload)?;
        // The operator chooses the endpoint in settings, and reaching arbitrary LAN
        // services is intentional.
        let response = http::Client::strict(Duration::from_secs(15))
            .send(
                "POST",
                url,
                &[("Content-Type", "application/json")],
                Some(&data),
            )
            .with_context(|| format!("POST {url}"))?;
        if !response.ok() {
            bail!("POST {url}: unexpected status {}", response.status);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::logging::capture;
    use crate::testserver::Server;

    fn notifier(server: &Server) -> Notifier {
        Notifier {
            url: server.url.clone(),
            ..Notifier::default()
        }
    }

    #[test]
    fn items_need_verbose_and_summaries_do_not() {
        let server = Server::fixed(200, "");
        let mut n = notifier(&server);
        n.item("Moved Movie X", "to cold1", Level::Info);
        assert!(server.requests().is_empty());
        n.summary("Apply finished", "moved 3, failed 0", Level::Success);
        n.verbose = true;
        n.tag = "mobile".into();
        n.item("Moved Movie X", "to cold1", Level::Warning);
        let requests = server.requests();
        assert_eq!(requests[0].header("content-type"), "application/json");
        assert_eq!(
            requests[0].json(),
            json!({"title": "Apply finished", "body": "moved 3, failed 0", "type": "success"})
        );
        assert_eq!(
            requests[1].json(),
            json!({"title": "Moved Movie X", "body": "to cold1", "type": "warning", "tag": "mobile"})
        );
    }

    #[test]
    fn nothing_is_sent_without_a_url() {
        let n = Notifier {
            verbose: true,
            ..Notifier::default()
        };
        n.summary("no-url title", "body", Level::Info);
        n.item("no-url title", "body", Level::Info);
    }

    /// The title moves into the body's header, and line breaks go out as literal
    /// <br> tags.
    #[test]
    fn markdown_messages() {
        let server = Server::fixed(200, "");
        let n = Notifier {
            markdown: true,
            ..notifier(&server)
        };
        let body = n.join_lines(&["a".into(), "b".into()]);
        n.summary("Apply_finished*", &body, Level::Info);
        let request = server.requests().remove(0);
        assert_eq!(
            request.json(),
            json!({
                "body": "❄️`Coldarr` *Apply\\_finished\\**:<br>a<br>b",
                "type": "info",
                "format": "markdown",
            })
        );
        assert!(request.text().contains("a<br>b"));
    }

    #[test]
    fn text_helpers() {
        let mut n = Notifier::default();
        assert_eq!(n.bold("temphdd_path2"), "temphdd_path2");
        assert_eq!(n.code("/data/tv"), "/data/tv");
        assert_eq!(n.join_lines(&["a".into(), "b".into()]), "a; b");
        n.markdown = true;
        assert_eq!(n.bold("temphdd_path2"), "**temphdd\\_path2**");
        assert_eq!(n.code("/data/tv_shows"), "`/data/tv_shows`");
    }

    #[test]
    fn a_test_reports_what_a_real_notification_swallows() {
        let server = Server::fixed(200, "");
        notifier(&server).test().unwrap();
        let markdown = Notifier {
            markdown: true,
            ..notifier(&server)
        };
        markdown.test().unwrap();
        let sent = server.requests();
        assert_eq!(sent[0].json()["title"], "Coldarr test notification");
        assert!(
            sent[1]
                .text()
                .contains("and **this** is bold and `this` is code")
        );

        let broken = Server::fixed(500, "");
        let n = notifier(&broken);
        assert!(
            n.test()
                .unwrap_err()
                .to_string()
                .ends_with("unexpected status 500")
        );
        n.summary("title", "body", Level::Info);
        assert!(capture::contains(&format!(
            "failed: POST {}: unexpected",
            broken.url
        )));

        let gone = Notifier {
            url: Server::unreachable(),
            ..Notifier::default()
        };
        assert!(gone.test().unwrap_err().to_string().contains(&gone.url));
    }
}
