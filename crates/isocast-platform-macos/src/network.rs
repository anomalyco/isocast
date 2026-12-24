//! Snapshot interface prefixes for remote-control's local-network UX guard.
use std::mem::{MaybeUninit, offset_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;

pub fn prefixes() -> Vec<(IpAddr, u8)> {
    let mut list = ptr::null_mut();
    let mut prefixes = Vec::new();
    // SAFETY: libc owns the returned linked list until freeifaddrs below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return prefixes;
    }
    let mut item = list;
    // SAFETY: every non-null node comes from getifaddrs and stays valid until
    // freeifaddrs below.
    unsafe {
        while !item.is_null() {
            let entry = &*item;
            if !entry.ifa_addr.is_null()
                && !entry.ifa_netmask.is_null()
                && entry.ifa_flags & libc::IFF_UP as u32 != 0
                && let Some(prefix) = parse_prefix(entry.ifa_addr, entry.ifa_netmask)
            {
                prefixes.push(prefix);
            }
            item = entry.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    prefixes
}

/// Copy `min(sa_len, size_of::<T>())` bytes from a BSD `sockaddr` into a
/// zeroed `T`, returning `(value, sa_len)`. BSD routing-socket netmasks may be
/// truncated after their last non-zero byte, so never form a reference to the
/// full struct before copying.
///
/// # Safety
///
/// `raw` must be non-null and readable for at least `sa_len.max(1)` bytes, and
/// any copied prefix followed by zero bytes must be a valid `T`.
unsafe fn copy_sockaddr<T>(raw: *const libc::sockaddr) -> (T, usize) {
    // SAFETY: caller guarantees at least the leading `sa_len` byte is readable.
    let len = unsafe { ptr::read(raw.cast::<u8>()) } as usize;
    let mut out = MaybeUninit::<T>::zeroed();
    let count = len.min(size_of::<T>());
    if count > 0 {
        // SAFETY: caller guarantees `len` readable bytes at `raw`, and `out`
        // holds `size_of::<T>()` disjoint writable bytes.
        unsafe {
            ptr::copy_nonoverlapping(raw.cast::<u8>(), out.as_mut_ptr().cast::<u8>(), count);
        }
    }
    // SAFETY: `out` is zero-initialized with `count` copied bytes; caller
    // guarantees that pattern is valid for `T`.
    (unsafe { out.assume_init() }, len)
}

/// Decode an interface `(address, prefix_len)` from BSD `ifa_addr` and
/// `ifa_netmask` pointers, honouring `sa_len` and stripping Darwin's embedded
/// KAME scope id from `fe80::/10` link-local IPv6 addresses.
///
/// # Safety
///
/// Both pointers must be non-null and readable for at least `sa_len.max(1)`
/// bytes as reported by their leading `sa_len` byte.
pub(crate) unsafe fn parse_prefix(
    addr_ptr: *const libc::sockaddr,
    mask_ptr: *const libc::sockaddr,
) -> Option<(IpAddr, u8)> {
    // SAFETY: caller guarantees at least the leading `sa_len` byte is readable.
    let addr_len = unsafe { ptr::read(addr_ptr.cast::<u8>()) } as usize;
    if addr_len < 2 {
        return None;
    }
    // SAFETY: `addr_len >= 2`, so `sa_family` at offset 1 is readable.
    let family = unsafe { ptr::read(addr_ptr.cast::<u8>().add(1)) } as i32;
    match family {
        libc::AF_INET => {
            let min_addr = offset_of!(libc::sockaddr_in, sin_addr) + size_of::<libc::in_addr>();
            if addr_len < min_addr {
                return None;
            }
            // SAFETY: `sockaddr_in` is plain integer/byte fields; caller backs `sa_len`.
            let (addr, _) = unsafe { copy_sockaddr::<libc::sockaddr_in>(addr_ptr) };
            let (mask, mask_len) = unsafe { copy_sockaddr::<libc::sockaddr_in>(mask_ptr) };
            if mask_len >= 2 && mask.sin_family != 0 && mask.sin_family as i32 != libc::AF_INET {
                return None;
            }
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
            let min_addr = offset_of!(libc::sockaddr_in6, sin6_addr) + size_of::<libc::in6_addr>();
            if addr_len < min_addr {
                return None;
            }
            // SAFETY: `sockaddr_in6` is plain integer/byte fields; caller backs `sa_len`.
            let (addr, _) = unsafe { copy_sockaddr::<libc::sockaddr_in6>(addr_ptr) };
            let (mask, mask_len) = unsafe { copy_sockaddr::<libc::sockaddr_in6>(mask_ptr) };
            if mask_len >= 2 && mask.sin6_family != 0 && mask.sin6_family as i32 != libc::AF_INET6 {
                return None;
            }
            let mask = u128::from_be_bytes(mask.sin6_addr.s6_addr);
            let bits = mask.leading_ones();
            if bits == 0 || mask != u128::MAX << (128 - bits) {
                return None;
            }
            let mut octets = addr.sin6_addr.s6_addr;
            // Darwin embeds the interface index in bytes 2..4 of fe80::/10
            // addresses (KAME form), while accepted peer sockets report zero.
            if octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80 {
                octets[2] = 0;
                octets[3] = 0;
            }
            Some((Ipv6Addr::from(octets).into(), bits as u8))
        }
        _ => None,
    }
}
