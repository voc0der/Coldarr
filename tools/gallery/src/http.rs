//! Just enough of an HTTP server for the fake services: one request to a
//! connection, answered by a function.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde_json::Value;

#[derive(Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub raw_query: String,
    pub body: Vec<u8>,
}

impl Request {
    /// A query parameter, or nothing if it isn't there.
    pub fn query(&self, name: &str) -> String {
        param(self.raw_query.as_bytes(), name)
    }

    /// A form field, or nothing if it isn't there.
    pub fn form(&self, name: &str) -> String {
        param(&self.body, name)
    }
}

fn param(encoded: &[u8], name: &str) -> String {
    form_urlencoded::parse(encoded)
        .find(|(n, _)| n == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

pub struct Reply {
    pub status: u16,
    content_type: &'static str,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(status: u16, value: &Value) -> Reply {
        Reply {
            status,
            content_type: "application/json",
            body: value.to_string().into(),
        }
    }

    pub fn text(status: u16, text: &str) -> Reply {
        Reply {
            status,
            content_type: "text/plain; charset=utf-8",
            body: text.into(),
        }
    }

    pub fn no_content() -> Reply {
        Reply::text(204, "")
    }

    pub fn not_found() -> Reply {
        Reply::text(404, "not found")
    }
}

/// Answers `app`'s requests in the background, from this container alone.
pub fn serve(
    app: &'static str,
    port: u16,
    answer: impl Fn(&Request) -> Reply + Send + Sync + 'static,
) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .with_context(|| format!("listening for {app} on port {port}"))?;
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || handle(app, stream, &*answer));
        }
    });
    eprintln!("gallery: fake {app} on port {port}");
    Ok(())
}

fn handle(app: &str, stream: TcpStream, answer: &dyn Fn(&Request) -> Reply) -> Option<()> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let request = read(&mut BufReader::new(&stream))?;
    let reply = answer(&request);
    // Writes and anything that fails, not the steady stream of reads a
    // dashboard load makes.
    if request.method != "GET" || reply.status >= 400 {
        eprintln!(
            "gallery: {app}: {} {:?} -> {}",
            request.method, request.path, reply.status
        );
    }
    write(&stream, &reply)
}

fn read(reader: &mut impl BufRead) -> Option<Request> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next()?, parts.next()?);
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let mut request = Request {
        method: method.into(),
        path: path.into(),
        raw_query: raw_query.into(),
        body: Vec::new(),
    };

    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().ok()?;
        }
    }
    reader.take(length).read_to_end(&mut request.body).ok()?;
    Some(request)
}

fn write(mut stream: impl Write, reply: &Reply) -> Option<()> {
    let mut head = format!("HTTP/1.1 {}\r\nConnection: close\r\n", reply.status);
    // A 204 has no body to describe.
    if reply.status != 204 {
        head += &format!(
            "Content-Type: {}\r\nContent-Length: {}\r\n",
            reply.content_type,
            reply.body.len()
        );
    }
    head += "\r\n";
    stream.write_all(head.as_bytes()).ok()?;
    stream.write_all(&reply.body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_read_whole() {
        let sent = "POST /api/v2/torrents/setLocation?x=1&y=a%20b HTTP/1.1\r\nHost: qbittorrent\r\n\
                    content-length: 22\r\n\r\nlocation=%2Fseed%2Fmov+and what follows it";
        let request = read(&mut sent.as_bytes()).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/v2/torrents/setLocation");
        assert_eq!(request.query("y"), "a b");
        assert_eq!(request.query("z"), "");
        assert_eq!(request.body, b"location=%2Fseed%2Fmov");
        assert_eq!(request.form("location"), "/seed/mov");
    }

    #[test]
    fn replies_say_how_long_they_are() {
        let sent = |reply: Reply| {
            let mut out = Vec::new();
            write(&mut out, &reply).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            sent(Reply::text(200, "v5.2.0")),
            "HTTP/1.1 200\r\nConnection: close\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Length: 6\r\n\r\nv5.2.0"
        );
        assert_eq!(
            sent(Reply::no_content()),
            "HTTP/1.1 204\r\nConnection: close\r\n\r\n"
        );
    }
}
