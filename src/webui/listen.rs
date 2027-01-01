//! Listens for browsers, and passes on what they ask for.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs as _};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper::{Method, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::runtime::{Builder, Runtime};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;

use super::proxy::Proxies;
use super::{Request, Response, Server};
use crate::logf;

/// No form comes anywhere near this.
const MAX_BODY: usize = 4 << 20;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a connection may take to send its next request, and then the request's body.
/// A reverse proxy holds on to idle connections to use again, for up to two minutes by
/// default in the common ones. Closing them sooner than it does would now and then fail a
/// request it was just sending.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(130);

/// How often to check that an idle HTTP/2 connection still has someone at the other end.
const PING_INTERVAL: Duration = Duration::from_secs(60);

/// Where to listen, and who to trust.
#[derive(Clone, Debug, Default)]
pub struct ListenOptions {
    /// A host and port. No host, or one like 0.0.0.0, is every address this machine has,
    /// IPv4 and IPv6 alike.
    pub addr: String,
    /// The certificate and key to serve HTTPS with, as PEM files. Neither, for plain HTTP.
    pub tls_cert_file: String,
    pub tls_key_file: String,
    /// The CIDRs of reverse proxies whose forwarded headers to believe, comma-separated.
    pub trusted_proxies: String,
    /// The header in which those proxies name the user they signed in, for that to count as
    /// signed in to Coldarr. Blank for it not to.
    pub user_header: String,
}

/// A socket that's open and ready for a [`Server`] to answer.
pub struct Listener {
    pub(super) socket: TcpListener,
    tls: Option<TlsAcceptor>,
    proxies: Proxies,
    runtime: Runtime,
    pub(super) request_timeout: Duration,
}

impl Listener {
    /// Everything that can keep the GUI from being served fails here.
    pub fn bind(options: &ListenOptions) -> anyhow::Result<Listener> {
        let (cert, key) = (&options.tls_cert_file, &options.tls_key_file);
        ensure!(
            cert.is_empty() == key.is_empty(),
            "both TLS certificate and key files are required when serving HTTPS"
        );
        let proxies = Proxies::parse(&options.trusted_proxies)?;
        let proxies = proxies.with_user_header(&options.user_header)?;
        let tls = if cert.is_empty() {
            None
        } else {
            Some(tls(cert, key)?)
        };

        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let socket = open(&options.addr)
            .and_then(|socket| {
                let _runtime = runtime.enter();
                Ok(TcpListener::from_std(socket.into())?)
            })
            .with_context(|| format!("listening on {}", options.addr))?;

        if !proxies.is_empty() {
            let trusted = &options.trusted_proxies;
            // Which proxies are trusted is a setting, not a secret.
            // codeql[rust/cleartext-logging]
            logf!("coldarr web GUI trusting forwarded headers from {trusted}");
            let header = options.user_header.trim();
            if !header.is_empty() {
                logf!("coldarr web GUI signing in whoever those proxies name in {header}");
            }
        }
        let https = if tls.is_some() { "with HTTPS " } else { "" };
        logf!("coldarr web GUI listening {https}on {}", options.addr);
        Ok(Listener {
            socket,
            tls,
            proxies,
            runtime,
            request_timeout: REQUEST_TIMEOUT,
        })
    }

    /// Answers requests for as long as Coldarr runs.
    pub fn serve(self, server: Arc<Server>) -> ! {
        let site = Arc::new(Site {
            server,
            proxies: self.proxies,
            request_timeout: self.request_timeout,
        });
        self.runtime.block_on(async {
            loop {
                match self.socket.accept().await {
                    Ok((stream, peer)) => {
                        // A page goes out in one write, so there's nothing to wait for.
                        let _ = stream.set_nodelay(true);
                        let connection = Connection {
                            site: site.clone(),
                            peer: peer.ip().to_canonical(),
                            https: self.tls.is_some(),
                        };
                        match &self.tls {
                            None => tokio::spawn(connection.http1(stream)),
                            Some(tls) => tokio::spawn(connection.tls(tls.clone(), stream)),
                        };
                    }
                    // Most likely too many files are open, which waiting may solve.
                    Err(err) => {
                        logf!("webui: accepting a connection failed: {err}");
                        sleep(Duration::from_millis(500)).await;
                    }
                }
            }
        })
    }
}

fn tls(cert: &str, key: &str) -> anyhow::Result<TlsAcceptor> {
    let chain = CertificateDer::pem_file_iter(cert).and_then(Iterator::collect);
    let chain: Vec<CertificateDer<'_>> =
        chain.with_context(|| format!("reading TLS certificate {cert}"))?;
    let secret =
        PrivateKeyDer::from_pem_file(key).with_context(|| format!("reading TLS key {key}"))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, secret)
        .with_context(|| format!("using TLS certificate {cert} with key {key}"))?;
    config.alpn_protocols = vec![b"h2".into(), b"http/1.1".into()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn open(addr: &str) -> anyhow::Result<Socket> {
    // Of a name's addresses, IPv4 goes first.
    let resolve = |addr: &str| {
        let found = addr.to_socket_addrs()?.min_by_key(SocketAddr::is_ipv6);
        found.context("no such host")
    };
    let everywhere = addr.starts_with(':');
    let found = if everywhere {
        resolve(&format!("0.0.0.0{addr}"))?
    } else {
        resolve(addr)?
    };
    if !found.ip().is_unspecified() {
        return Ok(listen(found)?);
    }
    Ok(everywhere_on(found.port(), listen)?)
}

/// Listens on every address. An IPv6 socket takes IPv4 connections too; without IPv6
/// there's only IPv4.
pub(super) fn everywhere_on<T>(
    port: u16,
    listen: impl Fn(SocketAddr) -> std::io::Result<T>,
) -> std::io::Result<T> {
    match listen((Ipv6Addr::UNSPECIFIED, port).into()) {
        Err(err) if err.kind() != std::io::ErrorKind::AddrInUse => {
            listen((Ipv4Addr::UNSPECIFIED, port).into())
        }
        socket => socket,
    }
}

fn listen(addr: SocketAddr) -> std::io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(!addr.ip().is_unspecified())?;
    }
    // Lets a restarted Coldarr have its port back right away.
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket)
}

struct Site {
    server: Arc<Server>,
    proxies: Proxies,
    request_timeout: Duration,
}

/// One browser's or proxy's connection.
struct Connection {
    site: Arc<Site>,
    peer: IpAddr,
    https: bool,
}

/// What goes wrong with a connection - it was cut off, most often - is of no interest to
/// anyone but the other end, so none of it is logged.
impl Connection {
    async fn tls(self, tls: TlsAcceptor, stream: tokio::net::TcpStream) {
        let Ok(Ok(stream)) = timeout(HANDSHAKE_TIMEOUT, tls.accept(stream)).await else {
            return;
        };
        if stream.get_ref().1.alpn_protocol() == Some(b"h2") {
            self.http2(stream).await;
        } else {
            self.http1(stream).await;
        }
    }

    async fn http1(self, stream: impl AsyncRead + AsyncWrite + Unpin) {
        let service = service_fn(|request| self.answer(request));
        let _ = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(self.site.request_timeout)
            .serve_connection(TokioIo::new(stream), service)
            .await;
    }

    async fn http2(self, stream: impl AsyncRead + AsyncWrite + Unpin) {
        let connection = Arc::new(self);
        let service = service_fn(|request| {
            let connection = connection.clone();
            async move { connection.answer(request).await }
        });
        let _ = http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .keep_alive_interval(PING_INTERVAL)
            .serve_connection(TokioIo::new(stream), service)
            .await;
    }

    async fn answer(
        &self,
        request: hyper::Request<Incoming>,
    ) -> Result<hyper::Response<Full<Bytes>>, Infallible> {
        let is_head = request.method() == Method::HEAD;
        let response = match self.read(request).await {
            Err(status) => error(status),
            Ok(request) => {
                let site = self.site.clone();
                // Handlers block, on disks and other apps.
                let handled = tokio::task::spawn_blocking(move || site.handle(request)).await;
                handled.unwrap_or_else(|_panicked| error(StatusCode::INTERNAL_SERVER_ERROR))
            }
        };
        Ok(write(response, is_head))
    }

    /// Reads a request in full.
    async fn read(&self, request: hyper::Request<Incoming>) -> Result<Request, StatusCode> {
        let (head, body) = request.into_parts();
        // One that says it's too large is refused without waiting for it.
        if body.size_hint().lower() > MAX_BODY as u64 {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let body = Limited::new(body, MAX_BODY);
        let body = timeout(self.site.request_timeout, body.collect()).await;
        let body = body
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
            .map_err(|err| {
                if err.is::<LengthLimitError>() {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                }
            })?;
        // HTTP/2 names the host in the target rather than a header, as HTTP/1 may too.
        let host = match head.uri.authority() {
            Some(authority) => authority.as_str().rsplit('@').next().unwrap_or_default(),
            None => head
                .headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or_default(),
        };
        Ok(Request {
            target: head
                .uri
                .path_and_query()
                .map_or("/", |target| target.as_str())
                .to_string(),
            host: host.to_string(),
            method: head.method,
            headers: head.headers,
            body: body.to_bytes().into(),
            https: self.https,
            client: Some(self.peer),
            user: None,
            param: String::new(),
        })
    }
}

impl Site {
    fn handle(&self, mut request: Request) -> Response {
        self.proxies.apply(&mut request);
        self.server.handle(request)
    }
}

fn error(status: StatusCode) -> Response {
    Response::text(status, status.canonical_reason().unwrap_or_default())
}

fn write(response: Response, is_head: bool) -> hyper::Response<Full<Bytes>> {
    let length = response.body.len();
    let body = if is_head {
        Bytes::new()
    } else {
        Bytes::from_owner(response.body)
    };
    let mut sent = hyper::Response::new(Full::new(body));
    *sent.status_mut() = response.status;
    *sent.headers_mut() = response.headers;
    sent.headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    sent
}
