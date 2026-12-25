//! Addresses that an agent's container must not reach. `docker/firewall.sh` enforces the result.
use crate::interfaces;
use serde_json::Value;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Keeps the generated rules far below the 128 KiB that Linux accepts in one process argument.
const MAX_CONFIGURED: usize = 1024;

/// Blocked on every machine: the host's private side, local networks, and cloud metadata, plus the IPv6
/// forms that embed or translate IPv4 addresses.
const ALWAYS_BLOCKED: [Network; 16] = [
    v4([0, 0, 0, 0], 8),
    v4([10, 0, 0, 0], 8),
    v4([100, 64, 0, 0], 10),
    v4([127, 0, 0, 0], 8),
    v4([169, 254, 0, 0], 16),
    v4([172, 16, 0, 0], 12),
    v4([192, 0, 0, 0], 24),
    v4([192, 168, 0, 0], 16),
    v4([198, 18, 0, 0], 15),
    v4([224, 0, 0, 0], 3),
    v6([0, 0, 0, 0, 0, 0, 0, 0], 96),
    v6([0, 0, 0, 0, 0, 0xffff, 0, 0], 96),
    v6([0x64, 0xff9b, 0, 0, 0, 0, 0, 0], 96),
    v6([0xfc00, 0, 0, 0, 0, 0, 0, 0], 7),
    v6([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10),
    v6([0xff00, 0, 0, 0, 0, 0, 0, 0], 8),
];

const fn v4(octets: [u8; 4], prefix: u8) -> Network {
    let [a, b, c, d] = octets;
    Network {
        address: IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
        prefix,
    }
}

const fn v6(segments: [u16; 8], prefix: u8) -> Network {
    let [a, b, c, d, e, f, g, h] = segments;
    Network {
        address: IpAddr::V6(Ipv6Addr::new(a, b, c, d, e, f, g, h)),
        prefix,
    }
}

/// A CIDR range without host bits. Two ranges are therefore either nested or disjoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    fn single(address: IpAddr) -> Self {
        Self {
            address,
            prefix: width(address),
        }
    }

    /// Accepts an IP address or a CIDR range in canonical form.
    fn parse(text: &str) -> Result<Self, String> {
        let malformed = || format!("{text:?} is not an IP address or CIDR range");
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().map_err(|_| malformed())?;
        if matches!(address, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some()) {
            // Connections to these leave the container as IPv4, which an IPv6 rule never sees.
            return Err(format!("{text:?} must be written as an IPv4 address"));
        }
        let Some(prefix) = prefix else {
            return Ok(Self::single(address));
        };
        let prefix = prefix
            .parse::<u8>()
            .ok()
            .filter(|bits| *bits <= width(address) && bits.to_string() == prefix)
            .ok_or_else(malformed)?;
        let network = Self {
            address: truncate(address, prefix),
            prefix,
        };
        if network.address != address {
            return Err(format!(
                "{text:?} has bits set after its prefix; use {network} or a single address"
            ));
        }
        Ok(network)
    }

    fn contains(&self, other: &Self) -> bool {
        self.prefix <= other.prefix && truncate(other.address, self.prefix) == self.address
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

/// Address bits in the family of `address`.
fn width(address: IpAddr) -> u8 {
    match address {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

/// Clears every bit after `prefix`.
fn truncate(address: IpAddr, prefix: u8) -> IpAddr {
    let cleared = u32::from(width(address) - prefix);
    match address {
        IpAddr::V4(v4) => {
            let mask = u32::MAX.checked_shl(cleared).unwrap_or(0);
            IpAddr::V4(Ipv4Addr::from_bits(v4.to_bits() & mask))
        }
        IpAddr::V6(v6) => {
            let mask = u128::MAX.checked_shl(cleared).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & mask))
        }
    }
}

/// Which network a container gets.
#[derive(Clone, Debug)]
pub enum NetworkChoice {
    /// The public internet without this machine, private networks, and these additional ranges.
    Restricted { blocked: Vec<Network> },
    /// `sandbox.network`, used without restrictions.
    Named(String),
    /// Chosen in the caller's `dockerArgs`, and not restricted either.
    DockerArgs,
}

impl Default for NetworkChoice {
    fn default() -> Self {
        Self::Restricted {
            blocked: Vec::new(),
        }
    }
}

impl NetworkChoice {
    pub(crate) fn decide(
        network: Option<String>,
        blocked: Vec<Network>,
        docker_args: &[String],
    ) -> Result<Self, String> {
        let chooses_network = |arg: &String| {
            ["--network", "--net"]
                .iter()
                .any(|flag| arg == flag || arg.starts_with(&format!("{flag}=")))
        };
        let choice = match network {
            Some(network) => Self::Named(network),
            None if docker_args.iter().any(chooses_network) => Self::DockerArgs,
            None => return Ok(Self::Restricted { blocked }),
        };
        if blocked.is_empty() {
            Ok(choice)
        } else {
            Err(
                "sandbox.blockedNetworks has no effect with an explicit network, which hbridge does not restrict; \
                 remove one of them"
                    .into(),
            )
        }
    }

    pub fn is_restricted(&self) -> bool {
        matches!(self, Self::Restricted { .. })
    }
}

/// Reads `sandbox.blockedNetworks` without looking at this machine.
pub(crate) fn decode_ranges(value: &Value) -> Result<Vec<Network>, String> {
    let invalid = |problem: String| format!("invalid sandbox.blockedNetworks: {problem}");
    let not_strings = || invalid("expected an array of IP addresses or CIDR ranges".into());
    let items = value.as_array().ok_or_else(not_strings)?;
    if items.len() > MAX_CONFIGURED {
        return Err(invalid(format!(
            "{} entries; at most {MAX_CONFIGURED} are allowed",
            items.len()
        )));
    }
    items
        .iter()
        .map(|item| Network::parse(item.as_str().ok_or_else(not_strings)?).map_err(invalid))
        .collect()
}

/// Everything one agent must not reach, as the arguments of `firewall.sh`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BlockedRanges {
    pub ipv4: String,
    pub ipv6: String,
}

/// Combines the ranges blocked everywhere, the addresses of this machine, and `sandbox.blockedNetworks`.
pub(crate) fn blocked_ranges(configured: &[Network]) -> Result<BlockedRanges, String> {
    combine(interfaces::addresses(), configured)
}

fn combine(own: io::Result<Vec<IpAddr>>, configured: &[Network]) -> Result<BlockedRanges, String> {
    let own = own.map_err(|e| format!("could not read the addresses of this machine: {e}"))?;
    let own = own.into_iter().map(Network::single);
    let blocked = without_covered(
        ALWAYS_BLOCKED
            .into_iter()
            .chain(own)
            .chain(configured.iter().copied()),
    );
    let elements = |family: fn(&IpAddr) -> bool| {
        blocked
            .iter()
            .filter(|network| family(&network.address))
            .map(Network::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    Ok(BlockedRanges {
        ipv4: elements(IpAddr::is_ipv4),
        ipv6: elements(IpAddr::is_ipv6),
    })
}

/// Drops duplicates and ranges inside a wider one; some nft versions reject sets with overlapping elements.
fn without_covered(networks: impl Iterator<Item = Network>) -> Vec<Network> {
    let mut widest_first: Vec<_> = networks.collect();
    widest_first.sort_by_key(|network| network.prefix);
    let mut kept: Vec<Network> = Vec::new();
    for network in widest_first {
        if !kept.iter().any(|wider| wider.contains(&network)) {
            kept.push(network);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn elements(own: &[&str], blocked: Value) -> BlockedRanges {
        let own = own.iter().map(|text| text.parse().unwrap()).collect();
        combine(Ok(own), &decode_ranges(&blocked).unwrap()).unwrap()
    }

    #[test]
    fn built_in_ranges_are_canonical_and_disjoint() {
        for network in ALWAYS_BLOCKED {
            assert_eq!(truncate(network.address, network.prefix), network.address);
        }
        assert_eq!(
            without_covered(ALWAYS_BLOCKED.into_iter()).len(),
            ALWAYS_BLOCKED.len()
        );
        assert_eq!(
            elements(&[], json!([])),
            BlockedRanges {
                ipv4: "224.0.0.0/3, 0.0.0.0/8, 10.0.0.0/8, 127.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, \
                       198.18.0.0/15, 169.254.0.0/16, 192.168.0.0/16, 192.0.0.0/24"
                    .into(),
                ipv6: "fc00::/7, ff00::/8, fe80::/10, ::/96, ::ffff:0.0.0.0/96, 64:ff9b::/96"
                    .into(),
            }
        );
    }

    #[test]
    fn only_addresses_outside_the_built_in_ranges_are_added() {
        let default = elements(&[], json!([]));
        let covered = [
            "127.0.0.1",
            "::1",
            "192.168.1.34",
            "172.17.0.1",
            "169.254.7.7",
            "fe80::b6:a84c:8a6:7f2e",
            "fd00::1",
        ];
        assert_eq!(elements(&covered, json!(["10.1.0.0/16"])), default);
        let public = ["203.0.113.5", "2001:db8::5", "203.0.113.5"];
        let blocked = elements(&public, json!([]));
        assert_eq!(blocked.ipv4, format!("{}, 203.0.113.5/32", default.ipv4));
        assert_eq!(blocked.ipv6, format!("{}, 2001:db8::5/128", default.ipv6));
    }

    #[test]
    fn configured_ranges_absorb_the_addresses_inside_them() {
        let blocked = elements(
            &["203.0.113.5", "198.51.100.7"],
            json!(["203.0.113.0/24", "203.0.113.128/25", "2001:db8::/32"]),
        );
        assert!(
            blocked
                .ipv4
                .ends_with("192.0.0.0/24, 203.0.113.0/24, 198.51.100.7/32"),
            "{blocked:?}"
        );
        assert!(blocked.ipv6.contains(", 2001:db8::/32, "), "{blocked:?}");
        let everything = elements(&["203.0.113.5"], json!(["0.0.0.0/0", "::/0"]));
        assert_eq!(
            (everything.ipv4.as_str(), everything.ipv6.as_str()),
            ("0.0.0.0/0", "::/0")
        );
    }

    #[test]
    fn unreadable_interfaces_leave_no_rules_to_apply() {
        let problem = combine(Err(io::Error::from_raw_os_error(libc::EPERM)), &[]).unwrap_err();
        assert!(
            problem.starts_with("could not read the addresses of this machine: "),
            "{problem}"
        );
    }

    #[test]
    fn configured_entries_must_be_canonical_addresses_or_ranges() {
        let accepted = [
            "203.0.113.7",
            "203.0.113.0/24",
            "203.0.113.7/32",
            "0.0.0.0/0",
            "2001:db8::7",
            "2001:DB8:0:0::/64",
        ];
        assert!(decode_ranges(&json!(accepted)).is_ok());
        let rejected = [
            ("", "not an IP address"),
            ("example.com", "not an IP address"),
            (" 203.0.113.7", "not an IP address"),
            ("203.0.113.7:80", "not an IP address"),
            ("203.0.113", "not an IP address"),
            ("203.0.113.007", "not an IP address"),
            ("203.0.113.1-203.0.113.9", "not an IP address"),
            ("203.0.113.0/", "not an IP address"),
            ("203.0.113.0/33", "not an IP address"),
            ("203.0.113.0/+24", "not an IP address"),
            ("203.0.113.0/024", "not an IP address"),
            ("203.0.113.0/24/24", "not an IP address"),
            ("203.0.113.0/255.255.255.0", "not an IP address"),
            ("203.0.113.7 } accept", "not an IP address"),
            ("fe80::1%eth0", "not an IP address"),
            ("2001:db8::/129", "not an IP address"),
            ("203.0.113.7/24", "use 203.0.113.0/24"),
            ("2001:db8::7/64", "use 2001:db8::/64"),
            ("::ffff:203.0.113.7", "written as an IPv4 address"),
        ];
        for (text, reason) in rejected {
            let problem = decode_ranges(&json!(["203.0.113.7", text])).unwrap_err();
            assert!(
                problem.starts_with("invalid sandbox.blockedNetworks: ")
                    && problem.contains(&format!("{text:?}"))
                    && problem.contains(reason),
                "{problem}"
            );
        }
        let too_many = vec!["203.0.113.7"; MAX_CONFIGURED + 1];
        for value in [
            json!("203.0.113.7"),
            json!([1]),
            json!(null),
            json!(too_many),
        ] {
            assert!(decode_ranges(&value).is_err(), "{value}");
        }
    }
}
