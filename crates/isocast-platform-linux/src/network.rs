//! Interface prefixes for the remote listener's local-network guard.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;

pub fn prefixes() -> Vec<(IpAddr, u8)> {
    let mut list = ptr::null_mut();
    let mut prefixes = Vec::new();
    // SAFETY: getifaddrs initializes a libc-owned list, freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return prefixes;
    }
    let mut item = list;
    // SAFETY: the list stays allocated throughout iteration; address and
    // netmask pointers are null-checked, family-matched and read unaligned.
    unsafe {
        while !item.is_null() {
            let entry = &*item;
            if !entry.ifa_addr.is_null()
                && !entry.ifa_netmask.is_null()
                && entry.ifa_flags & libc::IFF_UP as u32 != 0
                && let Some(prefix) = prefix_from_raw(entry.ifa_addr, entry.ifa_netmask)
            {
                prefixes.push(prefix);
            }
            item = entry.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    prefixes
}

/// # Safety
/// Both `addr` and `netmask` must be non-null pointers to initialized
/// `sockaddr` values valid for their respective `sa_family`.
pub(crate) unsafe fn prefix_from_raw(
    addr: *const libc::sockaddr,
    netmask: *const libc::sockaddr,
) -> Option<(IpAddr, u8)> {
    // SAFETY: caller guarantees readable `sa_family` headers; read unaligned
    // because `getifaddrs` buffers are not guaranteed to match `sockaddr_in*`.
    let (addr_family, mask_family) = unsafe {
        (
            ptr::addr_of!((*addr).sa_family).read_unaligned() as i32,
            ptr::addr_of!((*netmask).sa_family).read_unaligned() as i32,
        )
    };
    if addr_family != mask_family {
        return None;
    }
    match addr_family {
        libc::AF_INET => {
            // SAFETY: both pointers carry AF_INET and are read unaligned.
            let (addr, mask) = unsafe {
                (
                    ptr::read_unaligned(addr.cast::<libc::sockaddr_in>()),
                    ptr::read_unaligned(netmask.cast::<libc::sockaddr_in>()),
                )
            };
            let mask = u32::from_be(mask.sin_addr.s_addr);
            let bits = mask.leading_ones();
            (bits > 0 && mask == u32::MAX << (32 - bits)).then(|| {
                (
                    Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()).into(),
                    bits as u8,
                )
            })
        }
        libc::AF_INET6 => {
            // SAFETY: both pointers carry AF_INET6 and are read unaligned.
            let (addr, mask) = unsafe {
                (
                    ptr::read_unaligned(addr.cast::<libc::sockaddr_in6>()),
                    ptr::read_unaligned(netmask.cast::<libc::sockaddr_in6>()),
                )
            };
            let mask = u128::from_be_bytes(mask.sin6_addr.s6_addr);
            let bits = mask.leading_ones();
            (bits > 0 && mask == u128::MAX << (128 - bits))
                .then(|| (Ipv6Addr::from(addr.sin6_addr.s6_addr).into(), bits as u8))
        }
        _ => None,
    }
}
