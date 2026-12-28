use std::io;
use std::net::{IpAddr, SocketAddr};

use crate::config::ConnectionConfig;

/// Decides which addresses clients may reach through the server.
///
/// It has to see the addresses that are about to be used, not what the client
/// has asked for, because every domain can point to a loopback address.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AddressFilter {
    allow_loopback: bool,
}

impl AddressFilter {
    pub(crate) fn new(config: &ConnectionConfig) -> Self {
        Self {
            allow_loopback: config.allow_loopback(),
        }
    }

    pub(crate) fn allows(self, addr: &SocketAddr) -> bool {
        self.allow_loopback || !leads_to_loopback(addr.ip())
    }

    /// Returns the address, or an error if clients may not reach it.
    #[cfg(feature = "datagram")]
    pub(crate) fn check(self, addr: SocketAddr) -> io::Result<SocketAddr> {
        self.allows(&addr).then_some(addr).ok_or_else(denied)
    }

    /// Leaves out the addresses that clients may not reach. Returns an error if
    /// none is left.
    pub(crate) fn apply(self, mut addrs: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
        addrs.retain(|addr| self.allows(addr));
        if addrs.is_empty() {
            return Err(denied());
        }
        Ok(addrs)
    }
}

/// Goes to the log of the server, and for TCP to the client as well.
fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "the server does not let clients reach its loopback addresses, \
         see 'connection.allow_loopback'",
    )
}

/// Whether packets to the address end up at a loopback address of this host.
fn leads_to_loopback(ip: IpAddr) -> bool {
    // IPv6 sockets reach IPv4 addresses as well, such as `::ffff:127.0.0.1`.
    let ip = ip.to_canonical();
    // Systems take `0.0.0.0` and `::` as a destination for this host.
    ip.is_loopback() || ip.is_unspecified()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DENY: AddressFilter = AddressFilter {
        allow_loopback: false,
    };
    const ALLOW: AddressFilter = AddressFilter {
        allow_loopback: true,
    };

    fn addr(ip: &str) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), 80)
    }

    #[test]
    fn every_way_to_write_a_loopback_address_is_found() {
        for ip in [
            "127.0.0.1",
            "127.0.0.53",
            "127.255.255.254",
            "0.0.0.0",
            "::1",
            "::",
            "::ffff:127.0.0.1",
            "::ffff:7f00:35",
            "::ffff:0.0.0.0",
        ] {
            assert!(!DENY.allows(&addr(ip)), "{ip}");
            assert!(ALLOW.allows(&addr(ip)), "{ip}");
        }
    }

    #[test]
    fn other_addresses_are_left_alone() {
        for ip in [
            "1.1.1.1",
            "126.255.255.255",
            "128.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "2606:4700:4700::1111",
            "fd00::1",
            "::2",
            "::ffff:1.1.1.1",
        ] {
            assert!(DENY.allows(&addr(ip)), "{ip}");
        }
    }

    #[test]
    fn a_domain_keeps_its_other_addresses() {
        let addrs = vec![addr("::1"), addr("192.0.2.1"), addr("127.0.0.1")];
        assert_eq!(DENY.apply(addrs.clone()).unwrap(), [addr("192.0.2.1")]);
        assert_eq!(ALLOW.apply(addrs.clone()).unwrap(), addrs);

        let error = DENY.apply(vec![addr("127.0.0.1")]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
