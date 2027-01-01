//! Which reverse proxies are trusted to say who a request is from and how it came.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, bail, ensure};
use hyper::header::HeaderName;

use super::web::Request;
use crate::logf;

/// A block of addresses, like 10.0.0.0/8.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cidr {
    network: IpAddr,
    bits: u32,
}

impl Cidr {
    fn parse(text: &str) -> anyhow::Result<Cidr> {
        let (network, bits) = text.split_once('/').context("it has no /bits")?;
        let network: IpAddr = network.parse()?;
        let most = if network.is_ipv4() { 32 } else { 128 };
        let bits = bits.parse().ok().filter(|&bits| bits <= most);
        let bits = bits.with_context(|| format!("its bits must be a number up to {most}"))?;
        Ok(Cidr { network, bits })
    }

    fn contains(&self, addr: IpAddr) -> bool {
        // All bits but the block's own, shifted out. A /0 covers its whole family.
        match (self.network, addr) {
            (IpAddr::V4(network), IpAddr::V4(addr)) => {
                let differ = network.to_bits() ^ addr.to_bits();
                differ.checked_shr(32 - self.bits).unwrap_or(0) == 0
            }
            (IpAddr::V6(network), IpAddr::V6(addr)) => {
                let differ = network.to_bits() ^ addr.to_bits();
                differ.checked_shr(128 - self.bits).unwrap_or(0) == 0
            }
            _ => false,
        }
    }
}

/// The reverse proxies whose forwarded headers are believed. The default trusts none.
#[derive(Debug, Default)]
pub struct Proxies {
    trusted: Vec<Cidr>,
    /// The header they name the user they signed in with, if that's enough to be signed in
    /// to Coldarr.
    user_header: Option<HeaderName>,
    /// Set once that header has been reported as coming from anyone else.
    reported: AtomicBool,
}

impl Proxies {
    /// Reads a comma-separated list of CIDRs. An empty one trusts nobody.
    pub fn parse(list: &str) -> anyhow::Result<Proxies> {
        let mut blocks = Vec::new();
        for part in list
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            let block = Cidr::parse(part);
            blocks.push(
                block.with_context(|| format!("parsing trusted reverse proxy CIDR {part:?}"))?,
            );
        }
        if blocks.is_empty() && !list.is_empty() {
            bail!("trusted reverse proxy CIDRs must include at least one CIDR");
        }
        Ok(Proxies {
            trusted: blocks,
            ..Proxies::default()
        })
    }

    /// Lets the proxies sign users in, by naming them in `header`. Coldarr can't tell a
    /// proxy's header from one anybody else sends, other than by the address it comes from,
    /// so without addresses to go by this is refused. A blank `header` changes nothing.
    pub fn with_user_header(mut self, header: &str) -> anyhow::Result<Proxies> {
        let header = header.trim();
        if header.is_empty() {
            return Ok(self);
        }
        let name = HeaderName::from_bytes(header.as_bytes());
        let name = name.with_context(|| format!("auth proxy header {header:?}"))?;
        ensure!(
            !self.is_empty(),
            "signing in with the {header} header needs the reverse proxy's address in COLDARR_TRUSTED_REVERSE_PROXIES_CIDR, or anyone could send it"
        );
        ensure!(
            self.trusted.iter().all(|block| block.bits > 0),
            "signing in with the {header} header needs COLDARR_TRUSTED_REVERSE_PROXIES_CIDR to list only the reverse proxy: it covers every address, so anyone could send it"
        );
        self.user_header = Some(name);
        Ok(self)
    }

    pub fn is_empty(&self) -> bool {
        self.trusted.is_empty()
    }

    fn trust(&self, addr: IpAddr) -> bool {
        self.trusted.iter().any(|block| block.contains(addr))
    }

    /// Takes a trusted proxy's word for the request's user, scheme, host and client.
    /// Nothing else reads those headers, so from anyone else they mean nothing.
    pub fn apply(&self, request: &mut Request) {
        if !request.client.is_some_and(|addr| self.trust(addr)) {
            self.report_stranger(request);
            return;
        }
        request.user = self.user(request);
        let forwarded = Forwarded::read(request);
        if let Some(https) = forwarded.https {
            request.https |= https;
        }
        if let Some(host) = forwarded.host {
            request.host = host;
        }
        // The request's address becomes the client's, so what counts per client - failed
        // sign-ins - counts each one behind the proxy separately.
        if let Some(client) = self.forwarded_client(request) {
            request.client = Some(client);
        }
    }

    /// The user a trusted proxy signed in. A proxy that adds its header to one the browser
    /// sent, rather than replacing it, leaves two: there's no telling them apart, so neither
    /// counts.
    fn user(&self, request: &Request) -> Option<String> {
        let mut users = request.headers.get_all(self.user_header.as_ref()?).iter();
        let user = users.next().filter(|_| users.next().is_none())?;
        let user = String::from_utf8_lossy(user.as_bytes()).trim().to_string();
        Some(user).filter(|user| !user.is_empty())
    }

    /// Logs the address the user's header came from when it isn't a trusted proxy's: most
    /// likely it's the proxy's, and needs to be listed. Anyone can send the header, so it's
    /// only logged once.
    fn report_stranger(&self, request: &Request) {
        if let (Some(header), Some(addr)) = (&self.user_header, request.client)
            && request.headers.contains_key(header)
            && !self.reported.swap(true, Ordering::Relaxed)
        {
            logf!(
                "auth: ignoring the {header} header from {addr}, which isn't in COLDARR_TRUSTED_REVERSE_PROXIES_CIDR (only logged once)"
            );
        }
    }

    /// The client a trusted proxy passed the request on for, read from X-Forwarded-For.
    /// Each proxy appends the address it heard from, so reading back from the end, past
    /// the trusted proxies' own addresses, reaches the client. Anything further left, the
    /// client sent itself, so the reading stops there, and at an entry that isn't an
    /// address.
    fn forwarded_client(&self, request: &Request) -> Option<IpAddr> {
        let values = request.header_values("x-forwarded-for");
        let hops: Vec<&str> = values.flat_map(|value| value.split(',')).collect();
        let mut client = None;
        for hop in hops.iter().rev() {
            let Some(addr) = parse_addr(hop) else {
                break;
            };
            client = Some(addr);
            if !self.trust(addr) {
                break;
            }
        }
        client
    }
}

/// Reads one X-Forwarded-For entry: an IP address, perhaps in brackets or with a port, as
/// some proxies write them.
fn parse_addr(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    let bare = entry.trim_matches(['[', ']']);
    // Which interface a link-local address was reached on says nothing about the client.
    let bare = bare.split('%').next().unwrap_or_default();
    let addr = bare.parse().ok();
    let addr = addr.or_else(|| Some(entry.parse::<SocketAddr>().ok()?.ip()));
    addr.map(|addr| addr.to_canonical())
}

/// What a proxy says about the request it's passing on.
#[derive(Default)]
struct Forwarded {
    https: Option<bool>,
    host: Option<String>,
}

impl Forwarded {
    /// The X-Forwarded headers win over the standard one, which fewer proxies are set up
    /// to replace.
    fn read(request: &Request) -> Forwarded {
        let standard = Forwarded::standard(request);
        let ssl = || {
            let on = first(request.header("x-forwarded-ssl")).eq_ignore_ascii_case("on");
            on.then_some(true)
        };
        Forwarded {
            https: is_https(request.header("x-forwarded-proto"))
                .or_else(ssl)
                .or(standard.https),
            host: clean_host(request.header("x-forwarded-host")).or(standard.host),
        }
    }

    /// The first element of a Forwarded header that names a scheme or a host.
    fn standard(request: &Request) -> Forwarded {
        let elements = request
            .header_values("forwarded")
            .flat_map(|value| value.split(','));
        let read = |element: &str| {
            let mut forwarded = Forwarded::default();
            for (key, value) in element.split(';').filter_map(|param| param.split_once('=')) {
                let value = value.trim().trim_matches('"');
                match key.trim().to_ascii_lowercase().as_str() {
                    "proto" => forwarded.https = is_https(value),
                    "host" => forwarded.host = clean_host(value),
                    _ => {}
                }
            }
            forwarded
        };
        let mut elements = elements.map(read);
        elements
            .find(|f| f.https.is_some() || f.host.is_some())
            .unwrap_or_default()
    }
}

/// What the first proxy in a chain said.
fn first(value: &str) -> &str {
    value.split(',').next().unwrap_or_default().trim()
}

fn is_https(proto: &str) -> Option<bool> {
    match first(proto).to_ascii_lowercase().as_str() {
        "https" => Some(true),
        "http" => Some(false),
        _ => None,
    }
}

fn clean_host(host: &str) -> Option<String> {
    let host = first(host);
    let clean = !host.is_empty() && !host.contains([' ', '\t', '\r', '\n', '/']);
    clean.then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use hyper::header::HeaderValue;
    use proptest::prelude::*;

    use super::*;
    use crate::logging::capture;

    /// A request from 10.0.0.2, as Coldarr sees it with 10.0.0.0/8 and fd00::/8 trusted.
    fn seen(headers: &[(&'static str, &str)]) -> Request {
        seen_from("10.0.0.2", headers)
    }

    fn seen_from(peer: &str, headers: &[(&'static str, &str)]) -> Request {
        let mut request = Request {
            host: "coldarr:8478".into(),
            client: Some(peer.parse().unwrap()),
            ..Request::default()
        };
        for (name, value) in headers {
            let name = HeaderName::from_static(name);
            request
                .headers
                .append(name, HeaderValue::from_bytes(value.as_bytes()).unwrap());
        }
        let proxies = Proxies::parse("10.0.0.0/8, fd00::/8").unwrap();
        let proxies = proxies.with_user_header("Remote-User").unwrap();
        proxies.apply(&mut request);
        request
    }

    fn client(headers: &[(&'static str, &str)]) -> String {
        seen(headers).client.unwrap().to_string()
    }

    #[test]
    fn proxies_are_listed_as_cidrs() {
        assert!(Proxies::parse("").unwrap().is_empty());
        let proxies = Proxies::parse(" 192.168.1.77/24 ,, ::1/128,0.0.0.0/0").unwrap();
        let trusted = |addr: &str| proxies.trust(addr.parse().unwrap());
        assert!(trusted("192.168.1.1") && trusted("8.8.8.8") && trusted("::1"));
        assert!(!trusted("::2"));
        let one = Proxies::parse("192.168.1.77/24").unwrap();
        assert!(!one.trust("192.168.2.1".parse().unwrap()));

        for (list, want) in [
            (
                "10.0.0.0/33",
                r#"parsing trusted reverse proxy CIDR "10.0.0.0/33": its bits"#,
            ),
            ("::1/129", "up to 128"),
            ("10.0.0.1", "it has no /bits"),
            ("proxy/8", "invalid IP address"),
            ("10.0.0.0/8, nope", r#"CIDR "nope""#),
            (" , ", "at least one CIDR"),
        ] {
            let err = format!("{:#}", Proxies::parse(list).unwrap_err());
            assert!(err.contains(want), "{list}: {err}");
        }
    }

    #[test]
    fn a_trusted_proxy_says_how_the_request_came() {
        let request = seen(&[
            ("x-forwarded-proto", "HTTPS, http"),
            ("x-forwarded-host", "coldarr.example.com, inner"),
        ]);
        assert!(request.https);
        assert_eq!(request.host, "coldarr.example.com");

        for (headers, https, host) in [
            (vec![("x-forwarded-ssl", "on")], true, "coldarr:8478"),
            (
                vec![("x-forwarded-ssl", "on"), ("x-forwarded-proto", "http")],
                false,
                "coldarr:8478",
            ),
            (
                vec![(
                    "forwarded",
                    r#"for=1.2.3.4, for=x;Proto=https;host="a.example""#,
                )],
                true,
                "a.example",
            ),
            (
                vec![
                    ("forwarded", "proto=https;host=a"),
                    ("x-forwarded-proto", "http"),
                    ("x-forwarded-host", "b"),
                ],
                false,
                "b",
            ),
            (
                vec![("x-forwarded-proto", "gopher"), ("x-forwarded-host", "a/b")],
                false,
                "coldarr:8478",
            ),
            (vec![("forwarded", "nonsense")], false, "coldarr:8478"),
        ] {
            let request = seen(&headers);
            assert_eq!(
                (request.https, request.host.as_str()),
                (https, host),
                "{headers:?}"
            );
        }
    }

    #[test]
    fn a_trusted_proxy_names_the_user() {
        let user = |values: &[&str]| {
            let headers: Vec<_> = values.iter().map(|value| ("remote-user", *value)).collect();
            seen(&headers).user
        };
        assert_eq!(user(&[" alice "]).as_deref(), Some("alice"));
        assert_eq!(user(&["Zoë"]).as_deref(), Some("Zoë"));
        for nobody in [&[][..], &[""], &["  "], &["admin", "alice"], &["", "alice"]] {
            assert_eq!(user(nobody), None, "{nobody:?}");
        }
        // Only the header that was asked for.
        assert_eq!(seen(&[("x-forwarded-user", "alice")]).user, None);
        let plain = Proxies::parse("10.0.0.0/8").unwrap();
        let mut request = seen(&[("remote-user", "alice")]);
        request.user = None;
        plain.with_user_header(" ").unwrap().apply(&mut request);
        assert_eq!(request.user, None);
    }

    #[test]
    fn naming_users_takes_a_proxy_to_trust() {
        for (trusted, header, want) in [
            ("", "Remote-User", "or anyone could send it"),
            (
                "10.0.0.2/32, 0.0.0.0/0",
                "Remote-User",
                "covers every address",
            ),
            ("::/0", "Remote-User", "covers every address"),
            (
                "10.0.0.2/32",
                "Remote User",
                r#"auth proxy header "Remote User""#,
            ),
        ] {
            let proxies = Proxies::parse(trusted).unwrap();
            let err = format!("{:#}", proxies.with_user_header(header).unwrap_err());
            assert!(err.contains(want), "{trusted} {header}: {err}");
        }
    }

    /// The likeliest mistake is a proxy that isn't listed, and the log says which address is
    /// missing - without letting a stranger fill it.
    #[test]
    fn a_stranger_naming_a_user_is_logged_once() {
        let proxies = Proxies::parse("10.0.0.0/8").unwrap();
        let proxies = proxies.with_user_header("X-Auth-User").unwrap();
        let ask = |peer: &str, header: &'static str| {
            let mut request = Request {
                client: Some(peer.parse().unwrap()),
                ..Request::default()
            };
            request
                .headers
                .insert(header, HeaderValue::from_static("admin"));
            proxies.apply(&mut request);
            assert_eq!(request.user, None);
        };
        ask("192.0.2.50", "x-other");
        ask("192.0.2.51", "x-auth-user");
        ask("192.0.2.52", "x-auth-user");
        let logged = |addr: &str| {
            capture::contains(&format!("ignoring the x-auth-user header from {addr},"))
        };
        assert!(logged("192.0.2.51"));
        assert!(!logged("192.0.2.50") && !logged("192.0.2.52"));
    }

    #[test]
    fn nobody_else_is_believed() {
        let headers = [
            ("remote-user", "admin"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "evil.example"),
            ("x-forwarded-for", "1.2.3.4"),
            ("forwarded", "proto=https;host=evil.example"),
        ];
        let request = seen_from("192.168.1.5", &headers);
        assert!(!request.https && request.user.is_none());
        assert_eq!(request.host, "coldarr:8478");
        assert_eq!(request.client.unwrap().to_string(), "192.168.1.5");
    }

    #[test]
    fn the_client_is_the_last_address_that_isnt_a_proxy() {
        for (forwarded, want) in [
            ("203.0.113.7", "203.0.113.7"),
            // What the client claimed itself comes first, and isn't believed.
            ("1.1.1.1, 203.0.113.7, 10.1.1.1", "203.0.113.7"),
            ("1.1.1.1, garbage, 10.1.1.1", "10.1.1.1"),
            ("10.3.3.3, 10.1.1.1", "10.3.3.3"),
            ("[2001:db8::1]:4711", "2001:db8::1"),
            ("203.0.113.7:4711", "203.0.113.7"),
            ("::ffff:203.0.113.7", "203.0.113.7"),
            ("fe80::1%eth0", "fe80::1"),
            ("garbage", "10.0.0.2"),
            ("", "10.0.0.2"),
        ] {
            assert_eq!(
                client(&[("x-forwarded-for", forwarded)]),
                want,
                "{forwarded:?}"
            );
        }
        // One header per proxy reads the same as one list.
        let split = [
            ("x-forwarded-for", "1.1.1.1"),
            ("x-forwarded-for", "203.0.113.7, 10.1.1.1"),
        ];
        assert_eq!(client(&split), "203.0.113.7");
        assert_eq!(client(&[]), "10.0.0.2");
    }

    /// Any address, but as often as not one near those trusted here.
    fn address() -> impl Strategy<Value = IpAddr> {
        let near_v4 = any::<u8>().prop_map(|last| Ipv4Addr::new(10, 0, 0, last));
        let near_v6 = any::<u16>().prop_map(|last| Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, last));
        prop_oneof![
            any::<Ipv4Addr>().prop_map(IpAddr::V4),
            any::<Ipv6Addr>().prop_map(|addr| IpAddr::V6(addr).to_canonical()),
            near_v4.prop_map(IpAddr::V4),
            near_v6.prop_map(IpAddr::V6),
        ]
    }

    proptest! {
        #[test]
        fn an_untrusted_client_changes_nothing(
            proto in "(https?|[ -~]{0,8})",
            host in "[ -~]{0,16}",
            forwarded in "(for=127\\.0\\.0\\.1;)?proto=https;host=[ -~]{0,16}",
            user in "[ -~]{0,16}",
        ) {
            let request = seen_from("198.51.100.1", &[
                ("remote-user", &user),
                ("x-forwarded-proto", &proto),
                ("x-forwarded-host", &host),
                ("x-forwarded-for", "10.0.0.1"),
                ("x-forwarded-ssl", "on"),
                ("forwarded", &forwarded),
            ]);
            prop_assert!(!request.https && request.user.is_none());
            prop_assert_eq!(request.host, "coldarr:8478");
            prop_assert_eq!(request.client, Some("198.51.100.1".parse().unwrap()));
        }

        /// Whatever a client claims, the trusted proxies append the addresses they heard
        /// from, and it's the first of those - not one the client wrote - that counts.
        #[test]
        fn a_client_cant_pass_for_another(
            sent in "([0-9a-f.:, \\[\\]%]|10\\.0\\.0\\.1|[ -~]){0,40}",
            client in address(),
            hops in 0..4,
        ) {
            let proxies = Proxies::parse("10.0.0.0/8, fd00::/8").unwrap();
            prop_assume!(!proxies.trust(client));
            let hops = (1..=hops).map(|hop| format!("10.0.0.{hop}"));
            let mut chain = vec![sent, client.to_string()];
            chain.extend(hops);
            let request = seen(&[("x-forwarded-for", &chain.join(", "))]);
            prop_assert_eq!(request.client, Some(client));
        }

        /// Checked bit by bit, the long way round.
        #[test]
        fn a_block_is_the_addresses_that_start_alike(
            network in address(),
            addr in address(),
            bits in 0..=128u32,
        ) {
            let most = if network.is_ipv4() { 32 } else { 128 };
            let parsed = Cidr::parse(&format!("{network}/{bits}"));
            if bits > most {
                prop_assert!(parsed.is_err());
                return Ok(());
            }
            let binary = |addr: IpAddr| match addr {
                IpAddr::V4(addr) => format!("{:032b}", addr.to_bits()),
                IpAddr::V6(addr) => format!("{:0128b}", addr.to_bits()),
            };
            let (a, b, bits) = (binary(network), binary(addr), bits as usize);
            let alike = network.is_ipv4() == addr.is_ipv4() && a[..bits] == b[..bits];
            prop_assert_eq!(parsed.unwrap().contains(addr), alike);
        }
    }
}
