//! Preloaded (`LD_PRELOAD`) into PhotonVision's Java, to change one thing: the bind of a TCP socket
//! to port 5800, which PhotonVision's `Main` has compiled in and which is HeliOS's own port on a
//! board, goes to the port HeliOS assigned the add-on (`HELIOS_CLAIM_WEB`, docs/addons.md 5). Every
//! other bind is the kernel's untouched, and so is this one when no port is assigned.

use libc::{AF_INET, AF_INET6, SOCK_STREAM, c_int, c_void, sockaddr, sockaddr_in, sockaddr_in6, sockaddr_storage, socklen_t};

/// The port in PhotonVision's `Main.DEFAULT_WEBPORT`.
const THEIRS: u16 = 5800;

/// The bind of `addr` moved to `port`, if it is to [`THEIRS`] on an IP socket address.
///
/// # Safety
/// `addr` points at `len` readable bytes.
unsafe fn moved(addr: *const sockaddr, len: socklen_t, port: u16) -> Option<sockaddr_storage> {
    let n = len as usize;
    if addr.is_null() || n < size_of::<sockaddr_in>() || n > size_of::<sockaddr_storage>() {
        return None;
    }
    // SAFETY: zeroes are a valid sockaddr_storage; `n` bytes are readable at `addr` and fit it.
    let mut to: sockaddr_storage = unsafe {
        let mut to = std::mem::zeroed::<sockaddr_storage>();
        std::ptr::copy_nonoverlapping(addr.cast::<u8>(), (&raw mut to).cast::<u8>(), n);
        to
    };
    let at = match c_int::from(to.ss_family) {
        // SAFETY: the family says which address is in the storage, which is aligned for either.
        AF_INET => unsafe { &mut (*(&raw mut to).cast::<sockaddr_in>()).sin_port },
        // SAFETY: as above, and the caller's address was long enough for it.
        AF_INET6 if n >= size_of::<sockaddr_in6>() => unsafe { &mut (*(&raw mut to).cast::<sockaddr_in6>()).sin6_port },
        _ => return None,
    };
    if *at != THEIRS.to_be() {
        return None;
    }
    *at = port.to_be();
    Some(to)
}

fn assigned() -> Option<u16> {
    std::env::var("HELIOS_CLAIM_WEB").ok()?.parse().ok().filter(|&p| p != 0)
}

fn is_tcp(fd: c_int) -> bool {
    let mut kind: c_int = 0;
    let mut len = size_of::<c_int>() as socklen_t;
    // SAFETY: `kind` and `len` are live and of the sizes SO_TYPE writes.
    let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&raw mut kind).cast::<c_void>(), &mut len) };
    r == 0 && kind == SOCK_STREAM
}

/// `bind(2)`, in place of the C library's.
///
/// # Safety
/// As `bind(2)`: `addr` points at `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bind(fd: c_int, addr: *const sockaddr, len: socklen_t) -> c_int {
    // SAFETY: the caller's address, as it is.
    let to = assigned().and_then(|port| unsafe { moved(addr, len, port) }).filter(|_| is_tcp(fd));
    let addr = to.as_ref().map_or(addr, |to| std::ptr::from_ref(to).cast::<sockaddr>());
    // SAFETY: the kernel's bind on the caller's address, or on ours, of the same length.
    unsafe { libc::syscall(libc::SYS_bind, fd, addr, len) as c_int }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(port: u16) -> sockaddr_in {
        // SAFETY: zeroes are a valid sockaddr_in.
        let mut a: sockaddr_in = unsafe { std::mem::zeroed() };
        a.sin_family = AF_INET as _;
        a.sin_port = port.to_be();
        a.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
        a
    }

    fn port_of(a: &sockaddr_storage) -> u16 {
        // SAFETY: the tests' addresses are sockaddr_in or sockaddr_in6, whose ports are at one place.
        u16::from_be(unsafe { (*std::ptr::from_ref(a).cast::<sockaddr_in>()).sin_port })
    }

    fn of<T>(a: &T) -> (*const sockaddr, socklen_t) {
        (std::ptr::from_ref(a).cast(), size_of::<T>() as socklen_t)
    }

    #[test]
    fn only_5800_moves() {
        for port in [1u16, 80, 1181, 1182, 5799, 5801, 5810, 5823, 0x5800, 0xa816] {
            let a = v4(port);
            let (p, n) = of(&a);
            // SAFETY: `p` is `n` bytes.
            assert!(unsafe { moved(p, n, 5823) }.is_none(), "{port}");
        }
        let a = v4(5800);
        let (p, n) = of(&a);
        // SAFETY: `p` is `n` bytes.
        let to = unsafe { moved(p, n, 5823) }.unwrap();
        assert_eq!(port_of(&to), 5823);
        // SAFETY: an IPv4 address.
        assert_eq!(unsafe { (*std::ptr::from_ref(&to).cast::<sockaddr_in>()).sin_addr.s_addr }, a.sin_addr.s_addr);
    }

    #[test]
    fn ipv6_and_what_is_no_address() {
        // SAFETY: zeroes are a valid sockaddr_in6.
        let mut a: sockaddr_in6 = unsafe { std::mem::zeroed() };
        a.sin6_family = AF_INET6 as _;
        a.sin6_port = 5800u16.to_be();
        let (p, n) = of(&a);
        // SAFETY: `p` is at least the length passed, or null.
        unsafe {
            assert_eq!(port_of(&moved(p, n, 5823).unwrap()), 5823);
            assert!(moved(p, size_of::<sockaddr_in>() as _, 5823).is_none(), "short for IPv6");
            assert!(moved(std::ptr::null(), n, 5823).is_none());
            assert!(moved(p, 2, 5823).is_none());
            a.sin6_family = libc::AF_UNIX as _;
            let (p, n) = of(&a);
            assert!(moved(p, n, 5823).is_none(), "not IP");
        }
    }
}
