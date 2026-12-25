//! IP addresses assigned to the network interfaces of the machine running hbridge.
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;

/// Every assigned IPv4 and IPv6 address, including those on loopback and inactive interfaces.
/// The kernel answers from memory, so this does not wait for the network.
pub(crate) fn addresses() -> io::Result<Vec<IpAddr>> {
    let list = InterfaceList::read()?;
    Ok(list.entries().filter_map(assigned_address).collect())
}

/// Owns the list allocated by `getifaddrs`.
struct InterfaceList(*mut libc::ifaddrs);

impl InterfaceList {
    fn read() -> io::Result<Self> {
        let mut head = ptr::null_mut();
        // SAFETY: `head` is a valid place for the list pointer, which is read only after success.
        if unsafe { libc::getifaddrs(&mut head) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(head))
    }

    fn entries(&self) -> impl Iterator<Item = &libc::ifaddrs> {
        // SAFETY: the head and every `ifa_next` are null or point to an entry that lives until `self` drops.
        let entry = |pointer: *mut libc::ifaddrs| unsafe { pointer.as_ref() };
        std::iter::successors(entry(self.0), move |current| entry(current.ifa_next))
    }
}

impl Drop for InterfaceList {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a successful `getifaddrs`, and no entry outlives `self`.
        unsafe { libc::freeifaddrs(self.0) }
    }
}

/// The entry's own address; `None` for interfaces without one and for link-layer records.
fn assigned_address(entry: &libc::ifaddrs) -> Option<IpAddr> {
    let address = entry.ifa_addr;
    if address.is_null() {
        return None;
    }
    // SAFETY: a non-null `ifa_addr` points to a socket address whose family determines its type. Reads are
    // unaligned because the list only promises the alignment of the generic `sockaddr`.
    unsafe {
        match i32::from(ptr::read_unaligned(address).sa_family) {
            libc::AF_INET => {
                let socket = ptr::read_unaligned(address.cast::<libc::sockaddr_in>());
                let octets = socket.sin_addr.s_addr.to_ne_bytes();
                Some(IpAddr::V4(Ipv4Addr::from(octets)))
            }
            libc::AF_INET6 => {
                let socket = ptr::read_unaligned(address.cast::<libc::sockaddr_in6>());
                Some(IpAddr::V6(Ipv6Addr::from(socket.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_addresses_of_this_machine() {
        let found = addresses().unwrap();
        assert!(
            found.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "{found:?}"
        );
        // Binding proves that an address is assigned here. Link-local IPv6 also needs an interface to bind.
        for address in found.iter().filter(|address| {
            !matches!(address, IpAddr::V6(v6) if v6.is_unicast_link_local() || v6.is_multicast())
        }) {
            if let Err(problem) = std::net::UdpSocket::bind((*address, 0)) {
                // Inactive or tentative addresses are listed but cannot be bound yet.
                assert_eq!(
                    problem.kind(),
                    io::ErrorKind::AddrNotAvailable,
                    "{address}: {problem}"
                );
            }
        }
    }
}
