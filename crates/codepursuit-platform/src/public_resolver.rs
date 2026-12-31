//! Resolver wrapper that rejects an address set containing any non-public address.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use ureq::config::Config;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::NextTimeout;
use ureq::{Error as UreqError, http::Uri};

#[derive(Debug, Default)]
pub struct PublicAddressResolver<R = DefaultResolver> {
    inner: R,
}

impl<R> PublicAddressResolver<R> {
    pub fn new(inner: R) -> Self {
        Self { inner }
    }
}

impl<R: Resolver> Resolver for PublicAddressResolver<R> {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, UreqError> {
        let addresses = self.inner.resolve(uri, config, timeout)?;
        if !all_public_addresses(addresses.iter().copied()) {
            return Err(UreqError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "public unicast address required",
            )));
        }
        Ok(addresses)
    }
}

fn all_public_addresses(addresses: impl IntoIterator<Item = SocketAddr>) -> bool {
    let mut found = false;
    for address in addresses {
        found = true;
        if !is_public_ip(address.ip()) {
            return false;
        }
    }
    found
}

fn is_public_ip(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    const DENIED: &[([u8; 4], u8)] = &[
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([100, 64, 0, 0], 10),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 2, 0], 24),
        ([192, 88, 99, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([224, 0, 0, 0], 4),
        ([240, 0, 0, 0], 4),
    ];
    !DENIED
        .iter()
        .any(|(network, prefix)| ipv4_in(address, *network, *prefix))
}

fn ipv4_in(address: Ipv4Addr, network: [u8; 4], prefix: u8) -> bool {
    let address = u32::from_be_bytes(address.octets());
    let network = u32::from_be_bytes(network);
    let mask = u32::MAX << (32 - prefix);
    address & mask == network & mask
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    // Only global-unicast space is eligible. Specific-purpose, documentation, transition,
    // and tunnel assignments inside it are excluded below; OS routing remains outside this check.
    const GLOBAL_UNICAST: ([u8; 16], u8) = ([0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 3);
    const DENIED: &[([u8; 16], u8)] = &[
        ([0x20, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 23),
        (
            [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            32,
        ),
        ([0x20, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 16),
        ([0x3f, 0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 20),
        (
            [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            96,
        ),
        (
            [0x00, 0x64, 0xff, 0x9b, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            48,
        ),
    ];
    ipv6_in(address, GLOBAL_UNICAST.0, GLOBAL_UNICAST.1)
        && !DENIED
            .iter()
            .any(|(network, prefix)| ipv6_in(address, *network, *prefix))
}

fn ipv6_in(address: Ipv6Addr, network: [u8; 16], prefix: u8) -> bool {
    let address = u128::from_be_bytes(address.octets());
    let network = u128::from_be_bytes(network);
    let mask = u128::MAX << (128 - prefix);
    address & mask == network & mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_global_unicast_candidates_are_accepted() {
        for address in [
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "192.0.2.1",
            "198.18.0.1",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
            "2002::1",
            "64:ff9b::a00:1",
            "::ffff:192.0.2.1",
        ] {
            assert!(
                !is_public_ip(address.parse().unwrap()),
                "must reject {address}"
            );
        }
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn mixed_public_and_private_answers_are_rejected_together() {
        let public: SocketAddr = "1.1.1.1:443".parse().unwrap();
        let private: SocketAddr = "127.0.0.1:443".parse().unwrap();
        assert!(all_public_addresses([public]));
        assert!(!all_public_addresses([public, private]));
        assert!(!all_public_addresses([]));
    }
}
