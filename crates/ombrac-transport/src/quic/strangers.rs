//! Limits what clients can take before they have authenticated.
//!
//! Anybody can send the first packet of a handshake, even under the address of
//! somebody else, and the server has to remember the connection from then on. So
//! the number of such connections is limited, and shared between their sources.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ombrac_macros::warn;
use tokio::time::Instant;

/// How many connections may wait for the client to authenticate. Each takes
/// about 130 KB. A client usually needs less than a second, so this is enough
/// for thousands that come back after a restart.
const LIMIT: usize = 1024;

/// From this number on, clients have to prove that they receive packets at their
/// address. That takes them one more round trip.
const CHECK_ADDRESS_FROM: usize = 64;

/// How often to say in the log that there are too many of them.
const WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// The clients of a server that may be anybody.
pub(super) struct Strangers {
    limit: usize,
    check_address_from: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    total: usize,
    by_source: HashMap<IpAddr, usize>,
    last_warning: Option<Instant>,
}

/// What to do with a client that wants to connect.
pub(super) enum Admission {
    /// Accept it. It counts until it is dropped.
    Accept(Stranger),
    /// Let it prove its address first.
    CheckAddress,
    /// Do not answer. If the client is serious, it tries again by itself.
    Ignore,
}

impl Strangers {
    pub(super) fn new() -> Arc<Self> {
        Self::with_limits(LIMIT, CHECK_ADDRESS_FROM)
    }

    fn with_limits(limit: usize, check_address_from: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            check_address_from,
            state: Mutex::default(),
        })
    }

    /// Decides about a client. `is_checked` says whether it has proven that it
    /// receives packets at `address`.
    pub(super) fn admit(self: &Arc<Self>, address: SocketAddr, is_checked: bool) -> Admission {
        let mut state = self.state();
        if !is_checked && state.total >= self.check_address_from {
            state.warn(self.limit);
            return Admission::CheckAddress;
        }

        // No source gets more than what it leaves to the others. One alone gets
        // half of the connections, two get a third each. So there is always room
        // for a source that has none yet, unless there are very many of them.
        let source = source(address);
        let free = self.limit - state.total;
        let taken = state.by_source.get(&source).copied().unwrap_or(0);
        if taken >= free {
            state.warn(self.limit);
            return Admission::Ignore;
        }

        state.total += 1;
        *state.by_source.entry(source).or_default() += 1;
        drop(state);
        Admission::Accept(Stranger {
            strangers: self.clone(),
            source,
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn warn(&mut self, limit: usize) {
        let now = Instant::now();
        if self
            .last_warning
            .is_some_and(|last| now - last < WARNING_INTERVAL)
        {
            return;
        }
        self.last_warning = Some(now);
        warn!(
            waiting = self.total,
            limit,
            sources = self.by_source.len(),
            "many clients connect without authenticating, so new ones may take longer"
        );
    }
}

/// Counts as one of the [`Strangers`] while it exists.
pub(super) struct Stranger {
    strangers: Arc<Strangers>,
    source: IpAddr,
}

impl Drop for Stranger {
    fn drop(&mut self) {
        let mut state = self.strangers.state();
        state.total -= 1;
        if let Some(taken) = state.by_source.get_mut(&self.source) {
            *taken -= 1;
            if *taken == 0 {
                state.by_source.remove(&self.source);
            }
        }
    }
}

/// Addresses that somebody usually has all at once count as one source.
fn source(address: SocketAddr) -> IpAddr {
    match address.ip().to_canonical() {
        IpAddr::V6(ip) => {
            // The largest network that providers give to a customer
            let [a, b, c, ..] = ip.segments();
            Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0).into()
        }
        ip => ip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(ip: &str) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), 1234)
    }

    /// Connects as often as possible, at most `count` times.
    fn connect(strangers: &Arc<Strangers>, ip: &str, count: usize) -> Vec<Stranger> {
        (0..count)
            .map_while(|_| match strangers.admit(address(ip), true) {
                Admission::Accept(stranger) => Some(stranger),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn sources_leave_room_for_others() {
        let strangers = Strangers::with_limits(90, 0);
        let first = connect(&strangers, "192.0.2.1", 90);
        assert_eq!(first.len(), 45);
        // The rest is shared by those who come later.
        let second = connect(&strangers, "192.0.2.2", 90);
        assert_eq!(second.len(), 23);
        for host in 3..=6 {
            assert!(!connect(&strangers, &format!("192.0.2.{host}"), 1).is_empty());
        }

        // Who takes too much has to wait until enough others are gone.
        assert!(connect(&strangers, "192.0.2.1", 1).is_empty());
        drop((first, second));
        assert_eq!(connect(&strangers, "192.0.2.1", 90).len(), 45);
    }

    #[test]
    fn nobody_gets_in_above_the_limit() {
        let strangers = Strangers::with_limits(5, 0);
        let hosts = (0..10).map(|host| connect(&strangers, &format!("192.0.2.{host}"), 1));
        let accepted: Vec<_> = hosts.flatten().collect();
        assert_eq!(accepted.len(), 5);

        drop(accepted);
        let state = strangers.state();
        assert_eq!((state.total, state.by_source.len()), (0, 0));
    }

    #[test]
    fn addresses_are_checked_only_if_there_are_many() {
        let strangers = Strangers::with_limits(10, 2);
        let admit = |is_checked| strangers.admit(address("192.0.2.1"), is_checked);

        let first = admit(false);
        let second = admit(false);
        assert!(matches!(first, Admission::Accept(_)));
        assert!(matches!(second, Admission::Accept(_)));
        assert!(matches!(admit(false), Admission::CheckAddress));
        assert!(matches!(admit(true), Admission::Accept(_)));

        drop(first);
        assert!(matches!(admit(false), Admission::Accept(_)));
    }

    #[test]
    fn a_network_is_one_source() {
        let source = |ip| super::source(address(ip));
        assert_eq!(source("2001:db8:1:2::3"), source("2001:db8:1:4::5"));
        assert_ne!(source("2001:db8:1::"), source("2001:db8:2::"));
        // This is how a socket for both versions sees IPv4
        assert_eq!(source("::ffff:192.0.2.1"), source("192.0.2.1"));
        assert_ne!(source("::ffff:192.0.2.1"), source("::ffff:192.0.2.2"));
    }
}
