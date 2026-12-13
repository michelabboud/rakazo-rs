//! OS interface addresses for the local-networks proxy setting.

use std::io;

use super::Network;

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
))]
pub(super) use unix::local_networks;

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
)))]
pub(super) fn local_networks() -> io::Result<Vec<Network>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "TRUSTED_PROXIES=local-networks is unavailable on this platform",
    ))
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
))]
mod unix {
    use std::{
        mem::offset_of,
        net::{Ipv4Addr, Ipv6Addr},
        ptr,
    };

    use libc::{
        AF_INET, AF_INET6, freeifaddrs, getifaddrs, ifaddrs, sockaddr, sockaddr_in, sockaddr_in6,
    };

    use super::{Network, io};

    struct Interfaces(*mut ifaddrs);

    impl Drop for Interfaces {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: getifaddrs allocated this list and this guard owns it.
                unsafe { freeifaddrs(self.0) };
            }
        }
    }

    pub(in crate::client_ip) fn local_networks() -> io::Result<Vec<Network>> {
        let mut first = ptr::null_mut();
        // SAFETY: first points to a writable pointer for getifaddrs to initialize.
        if unsafe { getifaddrs(&mut first) } != 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!("could not list local networks for TRUSTED_PROXIES: {error}"),
            ));
        }
        let interfaces = Interfaces(first);
        let mut networks = Vec::new();
        let mut current = interfaces.0.cast_const();
        // SAFETY: nodes and their socket addresses are owned by the live list.
        while let Some(interface) = unsafe { current.as_ref() } {
            // SAFETY: the checks require both addresses to belong to this live node.
            if !interface.ifa_addr.is_null()
                && !interface.ifa_netmask.is_null()
                && let Some(network) = unsafe { read_network(interface.ifa_addr, interface.ifa_netmask) }?
            {
                networks.push(network);
            }
            current = interface.ifa_next;
        }
        Ok(networks)
    }

    unsafe fn read_network(
        address: *const sockaddr,
        netmask: *const sockaddr,
    ) -> io::Result<Option<Network>> {
        // SAFETY: getifaddrs supplies the IP sockaddr layout for this interface.
        let network = unsafe {
            match i32::from((*address).sa_family) {
                AF_INET => {
                    let offset = offset_of!(sockaddr_in, sin_addr);
                    let ip = Ipv4Addr::from(octets::<4>(address, offset));
                    Network::new(ip.into(), mask_prefix(&octets::<4>(netmask, offset))?)
                }
                AF_INET6 => {
                    let offset = offset_of!(sockaddr_in6, sin6_addr);
                    let ip = Ipv6Addr::from(octets::<16>(address, offset));
                    Network::new(ip.into(), mask_prefix(&octets::<16>(netmask, offset))?)
                }
                _ => None,
            }
        };
        Ok(network)
    }

    unsafe fn octets<const N: usize>(address: *const sockaddr, offset: usize) -> [u8; N] {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let len = N;
        // BSD socket addresses can omit trailing zero bytes in a network mask.
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        // SAFETY: the live socket address contains its leading length field.
        let len = usize::from(unsafe { (*address).sa_len })
            .saturating_sub(offset)
            .min(N);
        let mut bytes = [0; N];
        if len != 0 {
            // SAFETY: the family layout and sockaddr length bound this read.
            unsafe { ptr::copy_nonoverlapping(address.cast::<u8>().add(offset), bytes.as_mut_ptr(), len) };
        }
        bytes
    }

    fn mask_prefix(mask: &[u8]) -> io::Result<u8> {
        let mut prefix = 0;
        let mut in_suffix = false;
        for &octet in mask {
            let ones = octet.leading_ones() as u8;
            if octet.count_ones() != u32::from(ones) || (in_suffix && ones != 0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-contiguous local network mask for TRUSTED_PROXIES",
                ));
            }
            prefix += ones;
            in_suffix |= ones < u8::BITS as u8;
        }
        Ok(prefix)
    }
}
