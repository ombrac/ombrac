use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::{RData, RecordType};
use ombrac_macros::debug;
use tokio::sync::OnceCell;

/// How long to wait for the addresses of the other family once one is known
/// (RFC 8305, section 3).
const RESOLUTION_DELAY: Duration = Duration::from_millis(50);

// Global DNS resolver instance using hickory-resolver
static DNS_RESOLVER: OnceCell<TokioResolver> = OnceCell::const_new();

/// Gets or initializes the global DNS resolver instance.
///
/// The resolver is created from system configuration on first use.
///
/// # Errors
///
/// Returns an error if the system DNS configuration cannot be read.
pub(crate) async fn get_dns_resolver() -> io::Result<&'static TokioResolver> {
    DNS_RESOLVER
        .get_or_try_init(|| async {
            let builder = TokioResolver::builder_tokio().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::Other,
                    format!("failed to create dns resolver from system config: {e}"),
                )
            })?;
            builder.build().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::Other,
                    format!("failed to build dns resolver: {e}"),
                )
            })
        })
        .await
}

/// Resolves a domain name to the socket address that should be tried first.
///
/// See [`resolve_all`] for the order and the errors.
pub(crate) async fn resolve_domain(domain: &[u8], port: u16) -> io::Result<SocketAddr> {
    // Never empty when it succeeds.
    Ok(resolve_all(domain, port).await?[0])
}

/// Resolves a domain name to all its socket addresses, at least one.
///
/// IPv6 and IPv4 addresses alternate, starting with IPv6 (RFC 8305). Addresses
/// this host has no route to come last. For IP addresses, this function returns
/// them directly without DNS lookup.
///
/// # Errors
///
/// Returns an error if DNS resolution fails or no IP addresses are found.
pub(crate) async fn resolve_all(domain: &[u8], port: u16) -> io::Result<Vec<SocketAddr>> {
    let domain_str = std::str::from_utf8(domain).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "domain name contains invalid utf-8 characters",
        )
    })?;

    // If the input is already an IP literal, return it directly without DNS lookup
    if let Ok(ip) = domain_str.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let resolver = get_dns_resolver().await?;
    let (ipv6, ipv4) = join_with_grace(
        lookup(resolver, domain_str, RecordType::AAAA),
        lookup(resolver, domain_str, RecordType::A),
    )
    .await;

    let addrs = order_addresses(ipv6, ipv4, port);
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("dns resolution failed for {domain_str}: no records found"),
        ));
    }
    Ok(addrs)
}

/// Looks up one record type. A failure counts as no addresses, because many
/// domains only have one of the two types.
async fn lookup(resolver: &TokioResolver, domain: &str, record: RecordType) -> Vec<IpAddr> {
    match resolver.lookup(domain, record).await {
        Ok(lookup) => lookup
            .answers()
            .iter()
            .filter_map(|record| match record.data {
                RData::A(ip) => Some(IpAddr::V4(ip.0)),
                RData::AAAA(ip) => Some(IpAddr::V6(ip.0)),
                _ => None,
            })
            .collect(),
        Err(_e) => {
            debug!("{} lookup for {} failed: {}", record, domain, _e);
            Vec::new()
        }
    }
}

/// Runs both lookups at once. When one has found addresses, the other gets
/// [`RESOLUTION_DELAY`] to finish, so that a slow answer for one address family
/// does not hold up the other.
async fn join_with_grace(
    a: impl Future<Output = Vec<IpAddr>>,
    b: impl Future<Output = Vec<IpAddr>>,
) -> (Vec<IpAddr>, Vec<IpAddr>) {
    async fn finish(first: &[IpAddr], second: impl Future<Output = Vec<IpAddr>>) -> Vec<IpAddr> {
        if first.is_empty() {
            return second.await;
        }
        tokio::time::timeout(RESOLUTION_DELAY, second)
            .await
            .unwrap_or_default()
    }

    tokio::pin!(a, b);
    tokio::select! {
        a = &mut a => {
            let b = finish(&a, b).await;
            (a, b)
        }
        b = &mut b => {
            let a = finish(&b, a).await;
            (a, b)
        }
    }
}

fn order_addresses(ipv6: Vec<IpAddr>, ipv4: Vec<IpAddr>, port: u16) -> Vec<SocketAddr> {
    let both = !ipv6.is_empty() && !ipv4.is_empty();
    let (mut ipv6, mut ipv4) = (ipv6.into_iter(), ipv4.into_iter());
    let mut addrs = Vec::with_capacity(ipv6.len() + ipv4.len());
    loop {
        let pair = [ipv6.next(), ipv4.next()];
        if pair == [None, None] {
            break;
        }
        addrs.extend(
            pair.into_iter()
                .flatten()
                .map(|ip| SocketAddr::new(ip, port)),
        );
    }

    // Most hosts without IPv6 still get IPv6 addresses for most domains.
    if both {
        let reachable = |ipv6| {
            addrs
                .iter()
                .find(|a| a.is_ipv6() == ipv6)
                .is_some_and(has_route)
        };
        let (route6, route4) = (reachable(true), reachable(false));
        addrs.sort_by_key(|addr| !(if addr.is_ipv6() { route6 } else { route4 }));
    }
    addrs
}

/// Whether this host has a route to the address. Connecting a UDP socket only
/// looks up the route and sends nothing.
fn has_route(addr: &SocketAddr) -> bool {
    let any: SocketAddr = match addr {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    UdpSocket::bind(any).is_ok_and(|socket| socket.connect(addr).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Group I: resolve_domain() ────────────────────────────────────────────

    #[tokio::test]
    async fn test_resolve_domain_valid_localhost() {
        let result = resolve_domain(b"localhost", 80).await;
        let addr = result.expect("localhost should resolve");
        assert_eq!(addr.port(), 80);
    }

    #[tokio::test]
    async fn test_resolve_domain_ipv4_literal() {
        let result = resolve_domain(b"127.0.0.1", 9000).await;
        let addr = result.expect("IP literal should resolve");
        assert_eq!(addr.port(), 9000);
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
    }

    #[tokio::test]
    async fn test_resolve_domain_invalid_utf8() {
        let err = resolve_domain(b"\xff\xfe", 80)
            .await
            .expect_err("invalid utf-8 should fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("utf-8"));
    }

    #[tokio::test]
    async fn test_resolve_domain_empty_bytes() {
        let result = resolve_domain(b"", 80).await;
        assert!(result.is_err(), "empty domain should fail");
    }

    #[tokio::test]
    async fn test_resolve_domain_nonexistent() {
        // .invalid TLD is guaranteed non-resolvable per RFC 2606
        let err = resolve_domain(b"this-absolutely-does-not-exist.ombrac-test-invalid", 80)
            .await
            .expect_err("non-existent domain should fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    // ── Group J: address order and parallel lookups ──────────────────────────

    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    #[test]
    fn addresses_without_a_route_come_last() {
        // Hosts with IPv6 internet access may have a route to the discard
        // prefix, and then IPv6 comes first as usual.
        let v6 = ip("100::1");
        let v4 = ip("127.0.0.1");
        let addrs = order_addresses(vec![v6], vec![v4], 80);
        let expected = if has_route(&SocketAddr::new(v6, 80)) {
            v6
        } else {
            v4
        };
        assert_eq!(addrs.len(), 2);
        assert_eq!(addrs[0].ip(), expected);
    }

    #[test]
    fn a_single_family_keeps_its_order() {
        let ips = vec![ip("192.0.2.1"), ip("192.0.2.2")];
        let addrs = order_addresses(Vec::new(), ips.clone(), 80);
        assert_eq!(addrs.iter().map(|a| a.ip()).collect::<Vec<_>>(), ips);
    }

    #[tokio::test(start_paused = true)]
    async fn lookups_run_at_once_and_a_slow_one_is_left_behind() {
        let after = |ms, ips: Vec<IpAddr>| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            ips
        };
        let (v6, v4) = (vec![ip("::1")], vec![ip("127.0.0.1")]);
        let elapsed = |start: tokio::time::Instant| start.elapsed().as_millis();

        let start = tokio::time::Instant::now();
        let both = join_with_grace(after(30, v6.clone()), after(20, v4.clone())).await;
        assert_eq!(both, (v6.clone(), v4.clone()));
        assert_eq!(elapsed(start), 30);

        let start = tokio::time::Instant::now();
        let only_v4 = join_with_grace(after(5000, v6.clone()), after(20, v4.clone())).await;
        assert_eq!(only_v4, (Vec::new(), v4.clone()));
        assert_eq!(elapsed(start), 70);

        // An empty answer is no reason to give up on the other one.
        let start = tokio::time::Instant::now();
        let late = join_with_grace(after(20, Vec::new()), after(300, v4.clone())).await;
        assert_eq!(late, (Vec::new(), v4));
        assert_eq!(elapsed(start), 300);
    }
}
