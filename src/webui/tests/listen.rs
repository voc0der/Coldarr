use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use http_body_util::{BodyExt as _, Empty};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{CertifiedKey, KeyPair};
use rustls::pki_types::ServerName;

use super::*;
use crate::webui::listen::everywhere_on;
use crate::webui::{ListenOptions, Listener};

fn local() -> ListenOptions {
    ListenOptions {
        addr: "127.0.0.1:0".into(),
        ..ListenOptions::default()
    }
}

/// Serves a site until the tests are over, and returns where.
fn serve(site: &Site, options: &ListenOptions) -> SocketAddr {
    serve_with(site, Listener::bind(options).unwrap())
}

fn serve_with(site: &Site, listener: Listener) -> SocketAddr {
    let addr = listener.socket.local_addr().unwrap();
    let server = site.server.clone();
    std::thread::spawn(move || listener.serve(server));
    addr
}

/// Sends a request as it is, and reads all that comes back.
fn exchange(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn login(extra: &str) -> String {
    format!(
        "POST /login HTTP/1.1\r\nHost: coldarr.test\r\nConnection: close\r\n{extra}\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: 11\r\n\r\npassword=pw"
    )
}

fn start() -> Site {
    env::testing::set("COLDARR_PASSWORD", "pw");
    Setup::new().start().unwrap()
}

#[test]
fn what_keeps_it_from_listening_is_said() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = taken.local_addr().unwrap().to_string();
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let https = |cert: &str, key: &str| ListenOptions {
        tls_cert_file: cert.into(),
        tls_key_file: key.into(),
        ..local()
    };
    let CertifiedKey { cert, signing_key } = certificate();
    std::fs::write(file("cert.pem"), cert.pem()).unwrap();
    std::fs::write(file("key.pem"), signing_key.serialize_pem()).unwrap();
    std::fs::write(file("other.pem"), certificate().signing_key.serialize_pem()).unwrap();
    std::fs::write(file("empty.pem"), "").unwrap();

    let both = "both TLS certificate and key files are required";
    for (options, want) in [
        (https("cert.pem", ""), both),
        (https("", "key.pem"), both),
        (
            https(&file("none.pem"), &file("key.pem")),
            "reading TLS certificate /",
        ),
        (
            https(&file("cert.pem"), &file("none.pem")),
            "reading TLS key /",
        ),
        (
            https(&file("empty.pem"), &file("key.pem")),
            "using TLS certificate /",
        ),
        (
            https(&file("cert.pem"), &file("other.pem")),
            "using TLS certificate /",
        ),
        (
            ListenOptions {
                trusted_proxies: "10.0.0.0/33".into(),
                ..local()
            },
            "parsing trusted reverse proxy CIDR",
        ),
        (
            ListenOptions {
                user_header: "Remote-User".into(),
                ..local()
            },
            "needs the reverse proxy's address in COLDARR_TRUSTED_REVERSE_PROXIES_CIDR",
        ),
        (
            ListenOptions {
                addr: "8478".into(),
                ..local()
            },
            "listening on 8478: ",
        ),
        (
            ListenOptions {
                addr: "127.0.0.1:x".into(),
                ..local()
            },
            "listening on 127.0.0.1:x: ",
        ),
        (
            ListenOptions {
                addr: taken.clone(),
                ..local()
            },
            "Address already in use",
        ),
    ] {
        let err = format!("{:#}", Listener::bind(&options).err().unwrap());
        assert!(err.contains(want), "{options:?}: {err}");
    }
}

#[test]
fn requests_are_answered() {
    let site = start();
    let addr = serve(&site, &local());
    let one = |request: &str| exchange(addr, &format!("{request}Connection: close\r\n\r\n"));

    let response = one("GET /healthz HTTP/1.1\r\nHost: x\r\n");
    assert_has(
        &response,
        &["HTTP/1.1 200 OK\r\n", "content-length: 2\r\n", "\r\n\r\nok"],
    );
    // The headers are the same without the body.
    let response = one("HEAD /healthz HTTP/1.1\r\nHost: x\r\n");
    assert_has(&response, &["HTTP/1.1 200 OK\r\n", "content-length: 2\r\n"]);
    assert!(response.ends_with("\r\n\r\n"));
    let response = one("GET /plan?x=1 HTTP/1.1\r\nHost: x\r\n");
    assert_has(
        &response,
        &["location: /login?return_to=%2Fplan%3Fx%3D1\r\n"],
    );

    // A form is read, and checked against the host it was sent to.
    let response = exchange(addr, &login("Origin: http://coldarr.test\r\n"));
    assert_has(&response, &["302 Found", "set-cookie: coldarr_session="]);
    let response = exchange(addr, &login("Origin: http://evil.example\r\n"));
    assert_has(&response, &["403 Forbidden"]);

    // One connection can carry several, and one that isn't HTTP is let go.
    let twice = "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n".to_string()
        + "GET http://x/healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    assert_eq!(exchange(addr, &twice).matches("\r\n\r\nok").count(), 2);
    assert_has(
        &exchange(addr, "\u{16}\u{3}\u{1}nonsense\r\n\r\n"),
        &["400 Bad Request"],
    );
    let large = "POST /login HTTP/1.1\r\nHost: x\r\nContent-Length: 4194305\r\n\r\n";
    assert_has(&exchange(addr, large), &["413 Payload Too Large"]);
    let chunked = "POST /login HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n400001\r\n";
    let response = exchange(addr, &(chunked.to_string() + &"x".repeat(0x400001)));
    assert_has(&response, &["413 Payload Too Large"]);
    let garbled = "POST /login HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n";
    assert_has(&exchange(addr, garbled), &["400 Bad Request"]);
}

#[test]
fn a_request_that_never_ends_is_given_up_on() {
    let site = start();
    let mut listener = Listener::bind(&local()).unwrap();
    listener.request_timeout = Duration::from_millis(50);
    let addr = serve_with(&site, listener);
    let started = "POST /login HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\npass";
    assert_has(&exchange(addr, started), &["408 Request Timeout"]);
    // Without a whole request there's nothing to answer.
    assert_lacks(&exchange(addr, "GET / HTTP/1.1\r\n"), &["200 OK"]);
}

/// IPv6 can be switched off on a machine, or in a container.
#[test]
fn every_address_is_ipv4s_without_ipv6() {
    let without_ipv6 = |addr: SocketAddr| match addr {
        SocketAddr::V4(_) => Ok(addr.to_string()),
        SocketAddr::V6(_) => Err(std::io::ErrorKind::AddrNotAvailable.into()),
    };
    assert_eq!(everywhere_on(8478, without_ipv6).unwrap(), "0.0.0.0:8478");
    let both = |addr: SocketAddr| Ok(addr.to_string());
    assert_eq!(everywhere_on(8478, both).unwrap(), "[::]:8478");
    let taken = |_| Err::<(), _>(std::io::ErrorKind::AddrInUse.into());
    let err = everywhere_on(8478, taken).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
}

#[test]
fn a_request_that_goes_wrong_is_the_only_one() {
    let site = start();
    let addr = serve(&site, &local());
    let response = exchange(addr, &login(""));
    let (_, cookie) = response.split_once("set-cookie: ").unwrap();
    let cookie = cookie.split(';').next().unwrap();
    let server = site.server.clone();
    let broken = std::thread::spawn(move || {
        let _runs = server.runs.lock();
        panic!("on purpose");
    });
    broken.join().unwrap_err();
    let get = |path: &str| {
        let head = format!("GET {path} HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\n");
        exchange(addr, &format!("{head}Connection: close\r\n\r\n"))
    };
    assert_has(&get("/downloads"), &["500 Internal Server Error"]);
    assert_has(&get("/settings/tiers"), &["200 OK"]);
}

/// The default address is IPv6's, but a client on IPv4 keeps its IPv4 address - which is
/// what lists of trusted proxies are written in.
#[test]
fn only_trusted_proxies_are_believed() {
    let site = start();
    let https = "X-Forwarded-Proto: https\r\n";
    for (trusted, believed) in [("127.0.0.0/8", true), ("10.0.0.0/8", false), ("", false)] {
        let options = ListenOptions {
            addr: ":0".into(),
            trusted_proxies: trusted.into(),
            ..local()
        };
        let addr = serve(&site, &options);
        let response = exchange(([127, 0, 0, 1], addr.port()).into(), &login(https));
        assert_has(&response, &["302 Found"]);
        assert_eq!(
            response.contains("; Secure"),
            believed,
            "{trusted}: {response}"
        );
    }
}

/// Who sent the header goes by the connection's own address, whatever its other headers say.
#[test]
fn only_a_trusted_proxy_can_sign_a_user_in() {
    let site = start();
    let get = |trusted: &str, header: &str, sent: &str| {
        let options = ListenOptions {
            trusted_proxies: trusted.into(),
            user_header: header.into(),
            ..local()
        };
        let request = format!(
            "GET /settings/auth HTTP/1.1\r\nHost: coldarr.test\r\nConnection: close\r\n{sent}\r\n"
        );
        exchange(serve(&site, &options), &request)
    };
    let (trusted, alice) = ("127.0.0.1/32", "remote-user: alice\r\n");
    let page = get(trusted, "Remote-User", alice);
    assert_has(
        &page,
        &["200 OK", "signed you in as <strong>alice</strong>"],
    );
    let passed_on = format!("{alice}X-Forwarded-For: 203.0.113.7\r\n");
    assert_has(&get(trusted, "Remote-User", &passed_on), &["200 OK"]);

    let posing = format!("{alice}X-Forwarded-For: 10.0.0.2\r\nForwarded: for=10.0.0.2\r\n");
    let twice = format!("{alice}Remote-User: admin\r\n");
    for (trusted, header, sent) in [
        (trusted, "Remote-User", ""),
        (trusted, "Remote-User", "Remote-User:\r\n"),
        (trusted, "Remote-User", &*twice),
        (trusted, "X-Auth-User", alice),
        (trusted, "", alice),
        ("", "", alice),
        ("10.0.0.0/8", "Remote-User", alice),
        ("10.0.0.0/8", "Remote-User", &*posing),
    ] {
        let response = get(trusted, header, sent);
        let to_login = ["302 Found", "location: /login?"];
        assert_has(&response, &to_login);
    }
}

fn certificate() -> CertifiedKey<KeyPair> {
    rcgen::generate_simple_self_signed(["coldarr.test".to_string()]).unwrap()
}

/// Browsers use HTTP/2 when they can, which only HTTPS lets them find out.
#[test]
fn https_speaks_both_versions() {
    let CertifiedKey { cert, signing_key } = certificate();
    let site = start();
    std::fs::write(site.at("cert.pem"), cert.pem()).unwrap();
    std::fs::write(site.at("key.pem"), signing_key.serialize_pem()).unwrap();
    let options = ListenOptions {
        tls_cert_file: site.at("cert.pem"),
        tls_key_file: site.at("key.pem"),
        ..local()
    };
    let addr = serve(&site, &options);
    let plain = "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";
    assert_lacks(&exchange(addr, plain), &["HTTP"]);
    let client = |protocol: &str| {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![protocol.into()];
        (
            Arc::new(config),
            ServerName::try_from("coldarr.test").unwrap(),
        )
    };

    let (config, name) = client("http/1.1");
    let session = rustls::ClientConnection::new(config, name).unwrap();
    let mut stream = rustls::StreamOwned::new(session, TcpStream::connect(addr).unwrap());
    stream
        .write_all(login("Origin: https://coldarr.test\r\n").as_bytes())
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert_has(&response, &["HTTP/1.1 302 Found", "; Secure"]);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (config, name) = client("h2");
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect(name, stream)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        let http2 = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls));
        let (mut sender, connection) = http2.await.unwrap();
        tokio::spawn(connection);
        for (method, length) in [(Method::GET, 2), (Method::HEAD, 0)] {
            let request = hyper::Request::builder()
                .method(method)
                .uri("https://coldarr.test/healthz")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["content-length"], "2");
            assert_eq!(response.collect().await.unwrap().to_bytes().len(), length);
        }
        // The host is in the target, and is still what a form's origin has to match.
        for (origin, status) in [
            ("https://coldarr.test", StatusCode::OK),
            ("https://evil.example", StatusCode::FORBIDDEN),
        ] {
            let request = hyper::Request::post("https://coldarr.test/login")
                .header("origin", origin)
                .body(Empty::<Bytes>::new())
                .unwrap();
            assert_eq!(
                sender.send_request(request).await.unwrap().status(),
                status,
                "{origin}"
            );
        }
    });
}
