//! Preloaded (`LD_PRELOAD`) into PhotonVision's Java, to change the bind of a TCP socket to two ports,
//! and nothing else:
//! - **5800**, which PhotonVision's `Main` has compiled in for its page and which is HeliOS's own on
//!   a board, becomes the port HeliOS assigned the add-on (`HELIOS_CLAIM_WEB`, docs/addons.md 5);
//!   untouched when none is.
//! - **5810**, the board's NetworkTables server's (Orion's), is in use, whether or not it is: so
//!   PhotonVision's own server ("Run NetworkTables Server") never takes it.

use libc::{AF_INET, AF_INET6, EADDRINUSE, SOCK_STREAM, c_int, c_void, sockaddr, sockaddr_in, sockaddr_in6, sockaddr_storage, socklen_t};

/// The port in PhotonVision's `Main.DEFAULT_WEBPORT`.
const PAGE: u16 = 5800;
/// NetworkTables' port: HeliOS's board reserves it (devices/.../helios-addond/files/addons.toml).
const NT: u16 = 5810;

/// An IP socket address, copied, and its port.
///
/// # Safety
/// `addr` points at `len` readable bytes.
unsafe fn copied(addr: *const sockaddr, len: socklen_t) -> Option<(sockaddr_storage, u16)> {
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
    if c_int::from(to.ss_family) == AF_INET6 && n < size_of::<sockaddr_in6>() {
        return None;
    }
    let port = u16::from_be(*port_mut(&mut to)?);
    Some((to, port))
}

/// Where an IP socket address holds its port, in the network's order.
fn port_mut(addr: &mut sockaddr_storage) -> Option<&mut u16> {
    match c_int::from(addr.ss_family) {
        // SAFETY: the family says which address is in the storage, which is aligned and large enough for either.
        AF_INET => Some(unsafe { &mut (*(&raw mut *addr).cast::<sockaddr_in>()).sin_port }),
        // SAFETY: as above.
        AF_INET6 => Some(unsafe { &mut (*(&raw mut *addr).cast::<sockaddr_in6>()).sin6_port }),
        _ => None,
    }
}

/// What becomes of a TCP bind.
#[derive(Debug, PartialEq, Eq)]
enum Bind {
    As,
    To(u16),
    Refused,
}

fn rule(port: u16, assigned: Option<u16>) -> Bind {
    match port {
        NT => Bind::Refused,
        PAGE => assigned.map_or(Bind::As, Bind::To),
        _ => Bind::As,
    }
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
    // SAFETY: the caller's address.
    let ip = unsafe { copied(addr, len) };
    let mut at = addr;
    let mut to;
    if let Some((copy, port)) = ip {
        match rule(port, assigned()) {
            Bind::To(new) if is_tcp(fd) => {
                to = copy;
                if let Some(p) = port_mut(&mut to) {
                    *p = new.to_be();
                }
                at = (&raw const to).cast();
            }
            Bind::Refused if is_tcp(fd) => {
                // SAFETY: the calling thread's own errno.
                unsafe { *libc::__errno_location() = EADDRINUSE };
                return -1;
            }
            _ => {}
        }
    }
    // SAFETY: the kernel's bind on the caller's address, or on ours, of the same length.
    unsafe { libc::syscall(libc::SYS_bind, fd, at, len) as c_int }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket};

    fn of<T>(a: &T) -> (*const sockaddr, socklen_t) {
        (std::ptr::from_ref(a).cast(), size_of::<T>() as socklen_t)
    }

    #[test]
    fn two_ports_and_no_other() {
        for port in 1..=u16::MAX {
            let want = match port {
                5800 => Bind::To(5823),
                5810 => Bind::Refused,
                _ => Bind::As,
            };
            assert_eq!(rule(port, Some(5823)), want, "{port}");
        }
        assert_eq!(rule(5800, None), Bind::As);
        assert_eq!(rule(5810, None), Bind::Refused);
    }

    #[test]
    fn the_address_but_its_port_is_the_callers() {
        // SAFETY: zeroes are valid socket addresses.
        let (mut four, mut six): (sockaddr_in, sockaddr_in6) = unsafe { std::mem::zeroed() };
        four.sin_family = AF_INET as _;
        four.sin_port = 5800u16.to_be();
        four.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
        six.sin6_family = AF_INET6 as _;
        six.sin6_port = 5800u16.to_be();
        // SAFETY: each address with at most its length, or null.
        unsafe {
            let (p, n) = of(&four);
            let (mut to, port) = copied(p, n).unwrap();
            assert_eq!(port, 5800);
            *port_mut(&mut to).unwrap() = 5823u16.to_be();
            let to = *std::ptr::from_ref(&to).cast::<sockaddr_in>();
            assert_eq!((u16::from_be(to.sin_port), to.sin_addr.s_addr), (5823, four.sin_addr.s_addr));
            let (p, n) = of(&six);
            assert_eq!(copied(p, n).unwrap().1, 5800);
            assert!(copied(p, size_of::<sockaddr_in>() as _).is_none(), "short for IPv6");
            assert!(copied(std::ptr::null(), n).is_none());
            assert!(copied(p, 2).is_none());
            six.sin6_family = libc::AF_UNIX as _;
            let (p, n) = of(&six);
            assert!(copied(p, n).is_none(), "not IP");
        }
    }

    /// Through the C library's own callers: this test program's `bind` is the one above.
    #[test]
    fn networktables_port_is_in_use() {
        for at in [std::net::IpAddr::from(Ipv4Addr::LOCALHOST), Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::LOCALHOST.into()] {
            assert_eq!(TcpListener::bind((at, NT)).unwrap_err().kind(), ErrorKind::AddrInUse, "{at}");
        }
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // Not a listening socket: HeliOS's rule is about the server.
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    }
}
