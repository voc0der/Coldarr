use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Password sign-ins are limited per client: [`ATTEMPTS`] in any [`WINDOW`]. An attempt
/// counts from the moment it arrives until it turns out to be right, so guesses sent all
/// at once count too.
pub const WINDOW: Duration = Duration::from_mins(15);
const ATTEMPTS: usize = 10;
/// Bounds how many clients the limit keeps count for. Past it, a client it isn't counting
/// yet waits too: letting it through uncounted would let enough addresses guess without
/// limit.
const CLIENTS: usize = 10_000;

/// Counts recent password sign-in attempts per client.
#[derive(Default)]
pub struct SignInLimiter(Mutex<Counts>);

#[derive(Default)]
struct Counts {
    clients: HashMap<Client, Record>,
    /// Set once a refusal for want of room has been reported, until there is room again.
    full: bool,
}

#[derive(Default)]
struct Record {
    /// Within the window, oldest first.
    attempts: Vec<Instant>,
    /// Set once a refusal has been reported, until an attempt is let through again.
    refused: bool,
}

/// Who a request's attempts count against: the client's IPv4 address, or the /64 its IPv6
/// address is in, since one IPv6 client usually has a whole /64 to pick addresses from.
/// Requests with no address all count together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Client(Option<IpAddr>);

impl From<Option<IpAddr>> for Client {
    fn from(addr: Option<IpAddr>) -> Client {
        Client(addr.map(|addr| match addr {
            IpAddr::V4(_) => addr,
            IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() >> 64 << 64).into(),
        }))
    }
}

/// Whether an attempt may go ahead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    /// `report` is set on the first refusal since an attempt was last let through, so a
    /// client that keeps trying is logged once rather than on every try.
    Refused {
        report: bool,
    },
}

impl SignInLimiter {
    /// Counts an attempt against `client`, unless it's refused.
    pub fn attempt(&self, client: Client, now: Instant) -> Verdict {
        let recent = |at: &Instant| now.duration_since(*at) <= WINDOW;
        let mut counts = self.0.lock().unwrap();
        let Counts { clients, full } = &mut *counts;
        if !clients.contains_key(&client) {
            if clients.len() >= CLIENTS {
                clients.retain(|_, record| record.attempts.iter().any(recent));
            }
            if clients.len() >= CLIENTS {
                return Verdict::Refused {
                    report: !std::mem::replace(full, true),
                };
            }
            *full = false;
        }
        let record = clients.entry(client).or_default();
        record.attempts.retain(recent);
        if record.attempts.len() >= ATTEMPTS {
            return Verdict::Refused {
                report: !std::mem::replace(&mut record.refused, true),
            };
        }
        record.attempts.push(now);
        record.refused = false;
        Verdict::Allowed
    }

    /// Drops the attempts counted against `client`, which has just signed in: it knows the
    /// password, so its earlier mistakes no longer matter.
    pub fn forget(&self, client: Client) {
        self.0.lock().unwrap().clients.remove(&client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORTED: Verdict = Verdict::Refused { report: true };
    const REFUSED: Verdict = Verdict::Refused { report: false };

    fn client(addr: &str) -> Client {
        Some(addr.parse().unwrap()).into()
    }

    #[test]
    fn each_client_gets_ten_attempts_a_window() {
        let limiter = SignInLimiter::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let (a, b) = (client("192.0.2.1"), client("192.0.2.2"));
        for i in 0..10 {
            assert_eq!(limiter.attempt(a, at(i)), Verdict::Allowed);
        }
        assert_eq!(limiter.attempt(a, at(10)), REPORTED);
        assert_eq!(limiter.attempt(a, at(11)), REFUSED);
        assert_eq!(limiter.attempt(b, at(11)), Verdict::Allowed);

        // The first attempt is out of the window by then, but refusals never counted.
        let window = WINDOW.as_secs();
        assert_eq!(limiter.attempt(a, at(window)), REFUSED);
        assert_eq!(limiter.attempt(a, at(window + 1)), Verdict::Allowed);
        // Refused anew, so reported anew.
        assert_eq!(limiter.attempt(a, at(window + 1)), REPORTED);

        limiter.forget(a);
        assert_eq!(limiter.attempt(a, at(window + 1)), Verdict::Allowed);
    }

    #[test]
    fn an_ipv6_client_is_its_whole_network() {
        assert_eq!(client("2001:db8:1:2::1"), client("2001:db8:1:2:ffff::9"));
        assert_ne!(client("2001:db8:1:2::1"), client("2001:db8:1:3::1"));
        assert_ne!(client("192.0.2.1"), client("192.0.2.2"));
        assert_ne!(client("::"), None.into());
    }

    #[test]
    fn a_full_count_turns_new_clients_away_until_there_is_room() {
        let limiter = SignInLimiter::default();
        let start = Instant::now();
        let nth = |n: u32| Client(Some(IpAddr::V4(n.into())));
        for n in 0..CLIENTS as u32 {
            assert_eq!(limiter.attempt(nth(n), start), Verdict::Allowed);
        }
        let new = nth(CLIENTS as u32);
        assert_eq!(limiter.attempt(new, start), REPORTED);
        assert_eq!(limiter.attempt(new, start), REFUSED);
        // One already counted carries on.
        assert_eq!(limiter.attempt(nth(0), start), Verdict::Allowed);

        let later = start + WINDOW + Duration::from_secs(1);
        assert_eq!(limiter.attempt(new, later), Verdict::Allowed);
        assert_eq!(limiter.0.lock().unwrap().clients.len(), 1);
    }
}
