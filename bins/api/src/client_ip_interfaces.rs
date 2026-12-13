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
        ffi::{c_char, c_int, c_uint, c_void},
        mem::offset_of,
        net::{Ipv4Addr, Ipv6Addr},
        ptr,
    };

    use super::{Network, io};

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const AF_INET6: Family = 10;
    #[cfg(target_vendor = "apple")]
    const AF_INET6: Family = 30;
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    const AF_INET6: Family = 28;
    #[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
    const AF_INET6: Family = 24;
    const AF_INET: Family = 2;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    type Family = u16;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    type Family = u8;

    #[repr(C)]
    struct SockAddrHeader {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        family: Family,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        len: u8,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        family: Family,
    }

    #[repr(C)]
    struct SockAddrV4 {
        header: SockAddrHeader,
        port: u16,
        address: [u8; 4],
    }

    #[repr(C)]
    struct SockAddrV6 {
        header: SockAddrHeader,
        port: u16,
        flow: u32,
        address: [u8; 16],
    }

    #[repr(C)]
    struct IfAddrs {
        next: *const IfAddrs,
        name: *const c_char,
        flags: c_uint,
        address: *const SockAddrHeader,
        netmask: *const SockAddrHeader,
        destination: *const SockAddrHeader,
        data: *const c_void,
    }

    unsafe extern "C" {
        fn getifaddrs(first: *mut *mut IfAddrs) -> c_int;
        fn freeifaddrs(first: *mut IfAddrs);
    }

    struct Interfaces(*mut IfAddrs);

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
            if !interface.address.is_null()
                && !interface.netmask.is_null()
                && let Some(network) = unsafe { read_network(interface.address, interface.netmask) }?
            {
                networks.push(network);
            }
            current = interface.next;
        }
        Ok(networks)
    }

    unsafe fn read_network(
        address: *const SockAddrHeader,
        netmask: *const SockAddrHeader,
    ) -> io::Result<Option<Network>> {
        // SAFETY: getifaddrs supplies the IP sockaddr layout for this interface.
        let network = unsafe {
            match (*address).family {
                AF_INET => {
                    let offset = offset_of!(SockAddrV4, address);
                    let ip = Ipv4Addr::from(octets::<4>(address, offset));
                    Network::new(ip.into(), mask_prefix(&octets::<4>(netmask, offset))?)
                }
                AF_INET6 => {
                    let offset = offset_of!(SockAddrV6, address);
                    let ip = Ipv6Addr::from(octets::<16>(address, offset));
                    Network::new(ip.into(), mask_prefix(&octets::<16>(netmask, offset))?)
                }
                _ => None,
            }
        };
        Ok(network)
    }

    unsafe fn octets<const N: usize>(address: *const SockAddrHeader, offset: usize) -> [u8; N] {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let len = N;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        // BSD socket addresses can omit trailing zero bytes in a network mask.
        let len = usize::from(unsafe { (*address).len })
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
