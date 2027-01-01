//! Sends Coldarr's notifications - a JSON POST to a user-configured URL, in the shape
//! the chosen service takes: the Apprise API's (https://github.com/caronc/apprise)
//! standard notify payload, a Discord webhook's, or one the operator wrote for a
//! webhook of their own.

use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::Serialize;
use serde_json::{Value, json};
use ureq::http::{HeaderName, HeaderValue};
use url::Url;

use crate::config::NotificationService;
use crate::{http, logf};

/// How a notification's news is. Services use this to choose an icon or color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Success,
    Warning,
    Failure,
}

impl Level {
    /// Apprise's name for it, which custom webhooks get as well.
    fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Success => "success",
            Level::Warning => "warning",
            Level::Failure => "failure",
        }
    }

    /// The color of its bar in Discord.
    fn color(self) -> u32 {
        match self {
            Level::Info => 0x34_98_db,
            Level::Success => 0x2e_cc_71,
            Level::Warning => 0xf1_c4_0f,
            Level::Failure => 0xe7_4c_3c,
        }
    }
}

/// What a custom webhook is sent unless the operator writes their own.
pub const DEFAULT_BODY: &str = r#"{
  "title": "{{title}}",
  "body": "{{body}}",
  "level": "{{level}}"
}"#;

/// The most text Discord takes in a title and in a message. It refuses anything longer.
const DISCORD_TITLE: usize = 256;
const DISCORD_TEXT: usize = 4096;

/// How often to try again when a service asks for a pause, and the longest one it gets.
const RETRIES: usize = 3;
const LONGEST_PAUSE: f64 = 90.0;

/// An Apprise notification.
#[derive(Serialize)]
struct Payload<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    title: &'a str,
    body: &'a str,
    #[serde(rename = "type")]
    level: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    tag: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    format: &'a str,
}

/// Sends notifications to one configured URL. With no URL, the default, it sends
/// nothing - callers never need to check "is this configured" themselves.
#[derive(Clone, Default)]
pub struct Notifier {
    pub service: NotificationService,
    pub url: String,
    pub verbose: bool,
    /// Makes `bold`/`code`/`join_lines` actually apply Markdown syntax instead of
    /// passing text through unchanged, and tells Apprise to interpret bodies as
    /// Markdown rather than plain text. Apprise's Markdown messages also put their
    /// action in a formatted body header rather than in the title field. Discord gets
    /// Markdown whatever this says.
    pub markdown: bool,
    /// Restricts delivery to the Apprise notification target(s) registered under
    /// this tag on the receiving end - many Apprise API deployments route entirely
    /// by tag and return HTTP 424 ("failed dependency") if a request matches none,
    /// most often because no tag was sent at all. Left blank, no "tag" field is
    /// sent (Apprise's own default routing applies).
    pub tag: String,
    /// A custom webhook's own headers, as [`parse_headers`] reads them.
    pub headers: String,
    /// The JSON a custom webhook is sent, as [`parse_body`] reads it.
    pub body: String,
}

/// Reads a custom webhook's headers, written one `Name: value` to a line. They may hold
/// credentials, so what's wrong with one is said without repeating it.
pub fn parse_headers(text: &str) -> anyhow::Result<Vec<(&str, &str)>> {
    let valid = |(name, value): &(&str, &str)| {
        HeaderName::from_bytes(name.as_bytes()).is_ok() && HeaderValue::from_str(value).is_ok()
    };
    let lines = text.lines().enumerate();
    lines
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            line.split_once(':')
                .map(|(name, value)| (name.trim(), value.trim()))
                .filter(valid)
                .with_context(|| {
                    format!("Header line {} must be written as Name: value", index + 1)
                })
        })
        .collect()
}

/// Reads the JSON for a custom webhook, whose placeholders are still to be filled in.
/// A blank one means the default.
pub fn parse_body(text: &str) -> anyhow::Result<Value> {
    let text = if text.trim().is_empty() {
        DEFAULT_BODY
    } else {
        text
    };
    serde_json::from_str(text)
        .context("The body must be valid JSON, with each placeholder inside quotes")
}

/// Fills in the placeholders in every string of some JSON. Doing it after the JSON is
/// read means no title or path can break it, whatever characters it has.
fn fill_in<'a>(json: &mut Value, value: &impl Fn(&str) -> Option<&'a str>) {
    match json {
        Value::String(text) => *text = fill_in_text(text, value),
        Value::Array(list) => list.iter_mut().for_each(|item| fill_in(item, value)),
        Value::Object(fields) => fields.values_mut().for_each(|field| fill_in(field, value)),
        _ => {}
    }
}

/// Replaces each `{{name}}` that `value` knows, and leaves any other as it is.
fn fill_in_text<'a>(text: &str, value: &impl Fn(&str) -> Option<&'a str>) -> String {
    let mut filled = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("{{") {
        let known = after
            .split_once("}}")
            .and_then(|(name, after)| Some((value(name.trim())?, after)));
        let (value, after) = known.unwrap_or(("{{", after));
        filled.extend([before, value]);
        rest = after;
    }
    filled + rest
}

/// How long a service wants to be left alone for, when that's why it refused a request.
fn pause(response: &http::Response) -> Option<Duration> {
    let wait = response.header("retry-after").parse::<f64>().ok()?;
    (response.status == 429 && (0.0..=LONGEST_PAUSE).contains(&wait))
        .then(|| Duration::from_secs_f64(wait))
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
    /// Whether messages are written in Markdown. Discord reads every message as Markdown,
    /// so there an unescaped name could turn into formatting.
    fn formats(&self) -> bool {
        self.markdown || self.service == NotificationService::Discord
    }

    /// Wraps `s` in Markdown emphasis when Markdown is enabled, escaping any
    /// emphasis-like characters it already contains. Meant for short label-like
    /// values (tier names, counts, percentages).
    pub fn bold(&self, s: &str) -> String {
        if self.formats() {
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
        if self.formats() {
            format!("`{s}`")
        } else {
            s.to_string()
        }
    }

    /// Joins lines with a line break under Markdown and "; " otherwise.
    pub fn join_lines(&self, lines: &[String]) -> String {
        lines.join(match self.service {
            _ if !self.formats() => "; ",
            NotificationService::Apprise => MARKDOWN_BREAK,
            _ => "\n",
        })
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
        if let Err(e) = self.post(title, body, level, RETRIES) {
            logf!("notify: sending to {} failed: {e:#}", self.service.app());
        }
    }

    /// Sends one notification and returns any error - unlike the others, this
    /// exists specifically to show an operator whether their configured URL (and
    /// tag, if their Apprise setup routes by one) actually works. Under Markdown the
    /// body demonstrates bold/code, so the operator can see whether their
    /// target actually renders it rather than showing literal asterisks/backticks.
    pub fn test(&self) -> anyhow::Result<()> {
        let destination = self.service.destination();
        let body = if self.formats() {
            format!(
                "If you can see this, and **this** is bold and `this` is code (not literal \
                 asterisks/backticks), Coldarr can reach {destination} and Markdown \
                 formatting is working."
            )
        } else {
            format!("If you can see this, Coldarr can reach {destination}.")
        };
        self.post("Coldarr test notification", &body, Level::Info, 0)
    }

    /// What the service is sent for a notification.
    fn payload(&self, title: &str, body: &str, level: Level) -> anyhow::Result<Value> {
        match self.service {
            NotificationService::Apprise => {
                let header = format!("❄️`Coldarr` *{}*:{MARKDOWN_BREAK}{body}", escape(title));
                Ok(json!(Payload {
                    title: if self.markdown { "" } else { title },
                    body: if self.markdown { &header } else { body },
                    level: level.name(),
                    tag: &self.tag,
                    format: if self.markdown { "markdown" } else { "" },
                }))
            }
            // The limits are in characters, of which there are never more than bytes.
            NotificationService::Discord => Ok(json!({"embeds": [{
                "author": {"name": "❄️ Coldarr"},
                "title": http::truncate(&escape(title), DISCORD_TITLE - 3),
                "description": http::truncate(body, DISCORD_TEXT - 3),
                "color": level.color(),
            }]})),
            NotificationService::Custom => {
                let mut json = parse_body(&self.body)?;
                fill_in(&mut json, &|name| match name {
                    "title" => Some(title),
                    "body" => Some(body),
                    "level" => Some(level.name()),
                    _ => None,
                });
                Ok(json)
            }
        }
    }

    /// Sends a notification. A service that says it's getting too many at once - Discord
    /// does after a handful, which verbose notifications soon are - is given the time it
    /// asks for, up to `retries` times.
    fn post(
        &self,
        title: &str,
        body: &str,
        level: Level,
        mut retries: usize,
    ) -> anyhow::Result<()> {
        // The rest of the URL can be a credential, so errors leave it out.
        let origin = Url::parse(&self.url)?.origin().ascii_serialization();
        let data = serde_json::to_vec(&self.payload(title, body, level)?)?;
        let mut headers = match self.service {
            NotificationService::Custom => parse_headers(&self.headers)?,
            _ => Vec::new(),
        };
        let is_type = |(name, _): &(&str, &str)| name.eq_ignore_ascii_case("content-type");
        if !headers.iter().any(is_type) {
            headers.push(("Content-Type", "application/json"));
        }
        // The operator chooses the endpoint in settings, and reaching arbitrary LAN
        // services is intentional.
        let client = http::Client::strict(Duration::from_secs(15));
        loop {
            let response = client
                .send("POST", &self.url, &headers, Some(&data))
                .with_context(|| format!("POST {origin}"))?;
            match pause(&response) {
                _ if response.ok() => return Ok(()),
                Some(pause) if retries > 0 => {
                    retries -= 1;
                    std::thread::sleep(pause);
                }
                _ => bail!(http::StatusError {
                    method: "POST".into(),
                    path: origin,
                    code: response.status,
                    body: response.text(),
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::logging::capture;
    use crate::testserver::{Reply, Server};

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
                .contains("unexpected status 500")
        );
        n.summary("title", "body", Level::Info);
        assert!(capture::contains(&format!(
            "failed: POST {}: unexpected",
            broken.url
        )));

        // Only as much of the URL as doesn't give away a credential.
        let gone = Notifier {
            url: format!("{}/hook/secret", Server::unreachable()),
            ..Notifier::default()
        };
        let err = format!("{:#}", gone.test().unwrap_err());
        assert!(err.starts_with("POST http://127.0.0.1:") && !err.contains("secret"));
    }

    /// Discord takes no <br>, always renders Markdown, and refuses anything too long.
    #[test]
    fn discord_messages() {
        let server = Server::fixed(204, "");
        let n = Notifier {
            service: NotificationService::Discord,
            headers: "only for a custom webhook".into(),
            ..notifier(&server)
        };
        let body = n.join_lines(&[n.bold("cold_1"), n.code("/data/tv")]);
        n.summary("Moved A_B", &body, Level::Success);
        n.summary(&"é".repeat(300), &"long ".repeat(1000), Level::Failure);
        n.test().unwrap();
        let sent: Vec<_> = server.requests().iter().map(|r| r.json()).collect();
        assert_eq!(
            sent[0],
            json!({"embeds": [{
                "author": {"name": "❄️ Coldarr"},
                "title": "Moved A\\_B",
                "description": "**cold\\_1**\n`/data/tv`",
                "color": 0x2e_cc_71,
            }]})
        );
        let long = &sent[1]["embeds"][0];
        let (title, text) = (&long["title"], &long["description"]);
        assert!(title.as_str().unwrap().ends_with("é..."));
        assert!(title.as_str().unwrap().chars().count() <= DISCORD_TITLE);
        assert_eq!(text.as_str().unwrap().len(), DISCORD_TEXT);
        let test = &sent[2]["embeds"][0]["description"];
        assert!(
            test.as_str()
                .unwrap()
                .contains("reach your Discord channel")
        );
        let colors = [Level::Info, Level::Success, Level::Warning, Level::Failure];
        let colors: std::collections::HashSet<_> = colors.map(Level::color).into();
        assert_eq!(colors.len(), 4);
    }

    #[test]
    fn custom_messages() {
        let server = Server::fixed(200, "");
        let mut n = Notifier {
            service: NotificationService::Custom,
            ..notifier(&server)
        };
        let title = r#"Moved "{{body}}" \ é"#;
        n.summary(title, "to cold", Level::Info);
        n.headers = "Authorization: Bearer a:b\n\n X-Key :  1 ".into();
        n.body = r#"{"topic": "coldarr", "priority": 4, "{{title}}": null,
            "text": ["{{ title }}: {{body}} ({{level}})", "{{other}} {{title"]}"#
            .into();
        n.summary(title, "to cold", Level::Warning);
        n.headers = "content-type: application/cloudevents+json".into();
        n.markdown = true;
        let lines = n.join_lines(&[n.bold("a"), n.code("b")]);
        n.summary("Done", &lines, Level::Failure);

        let sent = server.requests();
        assert_eq!(
            sent[0].json(),
            json!({"title": title, "body": "to cold", "level": "info"})
        );
        assert_eq!(sent[0].header("content-type"), "application/json");
        assert_eq!(
            sent[1].json(),
            json!({
                "topic": "coldarr", "priority": 4, "{{title}}": null,
                "text": [format!("{title}: to cold (warning)"), "{{other}} {{title"],
            })
        );
        assert_eq!(sent[1].header("authorization"), "Bearer a:b");
        assert_eq!(sent[1].header("x-key"), "1");
        let types: Vec<_> = sent[2]
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .collect();
        assert!(types.len() == 1 && types[0].1 == "application/cloudevents+json");
        assert!(sent[2].text().contains(r"**a**\n`b`"));
    }

    #[test]
    fn mistakes_in_a_custom_webhook_are_named() {
        for (headers, line) in [
            ("secret", 1),
            ("X-Key: 1\n\nsecret key: 2", 3),
            ("X-Key: secret\u{7}", 1),
        ] {
            let err = parse_headers(headers).unwrap_err().to_string();
            assert_eq!(
                err,
                format!("Header line {line} must be written as Name: value")
            );
        }
        let err = format!("{:#}", parse_body(r#"{"a": {{title}}}"#).unwrap_err());
        assert!(err.contains("must be valid JSON") && err.contains("line 1"));
        assert_eq!(parse_body(" ").unwrap(), parse_body(DEFAULT_BODY).unwrap());
    }

    /// Discord takes a handful of messages at a time, and a verbose run can have more.
    #[test]
    fn a_service_that_is_too_busy_gets_another_try() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let busy = |times: usize, wait: &'static str| {
            let asked = AtomicUsize::new(0);
            Server::new(move |_| match asked.fetch_add(1, Ordering::SeqCst) {
                n if n < times => Reply::status(429, "slow down").with_header("Retry-After", wait),
                _ => Reply::status(204, ""),
            })
        };
        let soon = busy(2, "0.01");
        notifier(&soon).summary("title", "body", Level::Info);
        assert_eq!(soon.requests().len(), 3);

        // Not forever, not for long, and not while someone waits for a test.
        let never = busy(usize::MAX, "0");
        notifier(&never).summary("title", "body", Level::Info);
        assert_eq!(never.requests().len(), 1 + RETRIES);
        for wait in ["3600", "-1", "Wed, 21 Oct 2026 07:28:00 GMT"] {
            let later = busy(1, wait);
            notifier(&later).summary("title", "body", Level::Info);
            assert_eq!(later.requests().len(), 1, "{wait}");
        }
        let err = notifier(&busy(1, "0")).test().unwrap_err().to_string();
        assert!(err.ends_with("unexpected status 429: slow down"), "{err}");
    }
}
