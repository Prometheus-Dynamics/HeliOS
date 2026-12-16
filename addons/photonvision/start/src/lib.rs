//! Preloaded (`LD_PRELOAD`) into PhotonVision's Java, to change the bind of a TCP socket to two ports,
//! and nothing else:
//! - **5800**, which PhotonVision's `Main` has compiled in for its page and which is HeliOS's own on
//!   a board, becomes the port HeliOS assigned the add-on (`HELIOS_CLAIM_WEB`, docs/addons.md 5);
//!   untouched when none is.
//! - **5810**, the board's NetworkTables server's (Orion's), is in use, whether or not it is: so
//!   PhotonVision's own server ("Run NetworkTables Server") never takes it.

use std::ffi::{CStr, CString};
use std::sync::OnceLock;

use libc::{AF_INET, AF_INET6, AT_FDCWD, AT_SYMLINK_NOFOLLOW, EADDRINUSE, SOCK_STREAM, c_char, c_int, c_uint, c_void, mode_t, sockaddr, sockaddr_in, sockaddr_in6, sockaddr_storage, socklen_t, stat as libc_stat, stat64 as libc_stat64};

/// The port in PhotonVision's `Main.DEFAULT_WEBPORT`.
const PAGE: u16 = 5800;
/// NetworkTables' port: HeliOS's board reserves it (devices/.../helios-addond/files/addons.toml).
const NT: u16 = 5810;
const IMAGE_VERSION_PATHS: [&[u8]; 2] = [
    b"/opt/photonvision/image-version.json\0",
    b"/opt/photonvision/image-metadata.json\0",
];

static IMAGE_VERSION_TARGET: OnceLock<Option<CString>> = OnceLock::new();

fn image_version_target() -> Option<&'static CStr> {
    IMAGE_VERSION_TARGET
        .get_or_init(|| {
            std::env::var_os("PV_IMAGE_VERSION_FILE")
                .filter(|v| !v.is_empty())
                .and_then(|v| CString::new(v.as_encoded_bytes()).ok())
        })
        .as_deref()
}

/// Returns a redirected path pointer if `path` matches `/opt/photonvision/image-version.json`
/// or `/opt/photonvision/image-metadata.json`.
///
/// # Safety
/// If `path` is non-null, it must point to a valid NUL-terminated C string.
unsafe fn redirected_path(path: *const c_char) -> *const c_char {
    if path.is_null() {
        return path;
    }
    // Check path match first so every other libc file call pays only quick byte compares.
    // SAFETY: Caller guarantees `path` is a valid NUL-terminated string.
    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes_with_nul();
    if !IMAGE_VERSION_PATHS.contains(&bytes) {
        return path;
    }
    match image_version_target() {
        Some(target) => target.as_ptr(),
        None => path,
    }
}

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

/// # Safety
/// Standard POSIX `open(2)` semantics on valid NUL-terminated `path`.
#[allow(invalid_runtime_symbol_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, oflag: c_int, mode: mode_t) -> c_int {
    // SAFETY: `redirected_path` returns either `path` or a valid static `CString`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_openat` with `AT_FDCWD` is equivalent to `open(2)` on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_openat, AT_FDCWD, p, oflag, mode as c_int) as c_int }
}

/// # Safety
/// Standard POSIX `open64(2)` semantics on valid NUL-terminated `path`.
#[allow(invalid_runtime_symbol_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open64(path: *const c_char, oflag: c_int, mode: mode_t) -> c_int {
    // SAFETY: same as `open`.
    unsafe { open(path, oflag, mode) }
}

/// # Safety
/// Standard POSIX `openat(2)` semantics on valid NUL-terminated `path`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat(dirfd: c_int, path: *const c_char, oflag: c_int, mode: mode_t) -> c_int {
    // SAFETY: `redirected_path` returns either `path` or a valid static `CString`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_openat` on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_openat, dirfd, p, oflag, mode as c_int) as c_int }
}

/// # Safety
/// Standard POSIX `openat64(2)` semantics on valid NUL-terminated `path`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat64(dirfd: c_int, path: *const c_char, oflag: c_int, mode: mode_t) -> c_int {
    // SAFETY: same as `openat`.
    unsafe { openat(dirfd, path, oflag, mode) }
}

/// # Safety
/// Standard POSIX `stat(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn stat(path: *const c_char, buf: *mut libc_stat) -> c_int {
    // SAFETY: valid `path` and writable `buf` per POSIX `stat`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_newfstatat` with `AT_FDCWD` works on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_newfstatat, AT_FDCWD, p, buf, 0 as c_int) as c_int }
}

/// # Safety
/// Standard POSIX `stat64(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn stat64(path: *const c_char, buf: *mut libc_stat64) -> c_int {
    // SAFETY: valid `path` and writable `buf` per POSIX `stat64`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: on 64-bit Linux, `SYS_newfstatat` writes 64-bit stat layout matching `stat64`.
    unsafe { libc::syscall(libc::SYS_newfstatat, AT_FDCWD, p, buf, 0 as c_int) as c_int }
}

/// # Safety
/// Standard POSIX `fstatat(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fstatat(dirfd: c_int, path: *const c_char, buf: *mut libc_stat, flags: c_int) -> c_int {
    // SAFETY: valid `path` and writable `buf`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_newfstatat` on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_newfstatat, dirfd, p, buf, flags) as c_int }
}

/// # Safety
/// Standard POSIX `fstatat64(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fstatat64(dirfd: c_int, path: *const c_char, buf: *mut libc_stat64, flags: c_int) -> c_int {
    // SAFETY: valid `path` and writable `buf`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_newfstatat` on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_newfstatat, dirfd, p, buf, flags) as c_int }
}

/// # Safety
/// Standard POSIX `statx(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn statx(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    mask: c_uint,
    buf: *mut libc::statx,
) -> c_int {
    // SAFETY: valid `path` and writable `buf`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_statx` exists on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_statx, dirfd, p, flags, mask, buf) as c_int }
}

/// # Safety
/// Standard POSIX `lstat(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lstat(path: *const c_char, buf: *mut libc_stat) -> c_int {
    // SAFETY: valid `path` and writable `buf`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_newfstatat` with `AT_SYMLINK_NOFOLLOW` works on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_newfstatat, AT_FDCWD, p, buf, AT_SYMLINK_NOFOLLOW) as c_int }
}

/// # Safety
/// Standard POSIX `lstat64(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lstat64(path: *const c_char, buf: *mut libc_stat64) -> c_int {
    // SAFETY: valid `path` and writable `buf`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_newfstatat` with `AT_SYMLINK_NOFOLLOW` writes 64-bit stat layout on 64-bit Linux.
    unsafe { libc::syscall(libc::SYS_newfstatat, AT_FDCWD, p, buf, AT_SYMLINK_NOFOLLOW) as c_int }
}

/// # Safety
/// Standard glibc legacy `__xstat` semantics (used by OpenJDK `libjava.so`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __xstat(_ver: c_int, path: *const c_char, buf: *mut libc_stat) -> c_int {
    // SAFETY: delegates to our redirected `stat`.
    unsafe { stat(path, buf) }
}

/// # Safety
/// Standard glibc legacy `__xstat64` semantics (used by OpenJDK `libjava.so`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __xstat64(_ver: c_int, path: *const c_char, buf: *mut libc_stat64) -> c_int {
    // SAFETY: delegates to our redirected `stat64`.
    unsafe { stat64(path, buf) }
}

/// # Safety
/// Standard glibc legacy `__lxstat` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __lxstat(_ver: c_int, path: *const c_char, buf: *mut libc_stat) -> c_int {
    // SAFETY: delegates to our redirected `lstat`.
    unsafe { lstat(path, buf) }
}

/// # Safety
/// Standard glibc legacy `__lxstat64` semantics (used by OpenJDK `libjava.so`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __lxstat64(_ver: c_int, path: *const c_char, buf: *mut libc_stat64) -> c_int {
    // SAFETY: delegates to our redirected `lstat64`.
    unsafe { lstat64(path, buf) }
}

/// # Safety
/// Standard glibc legacy `__fxstatat` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __fxstatat(_ver: c_int, dirfd: c_int, path: *const c_char, buf: *mut libc_stat, flags: c_int) -> c_int {
    // SAFETY: delegates to our redirected `fstatat`.
    unsafe { fstatat(dirfd, path, buf, flags) }
}

/// # Safety
/// Standard glibc legacy `__fxstatat64` semantics (used by OpenJDK `libnio.so`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __fxstatat64(_ver: c_int, dirfd: c_int, path: *const c_char, buf: *mut libc_stat64, flags: c_int) -> c_int {
    // SAFETY: delegates to our redirected `fstatat64`.
    unsafe { fstatat64(dirfd, path, buf, flags) }
}

/// # Safety
/// Standard POSIX `access(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn access(path: *const c_char, amode: c_int) -> c_int {
    // SAFETY: valid `path`.
    let p = unsafe { redirected_path(path) };
    // SAFETY: `SYS_faccessat` with `AT_FDCWD` works on both x86_64 and aarch64.
    unsafe { libc::syscall(libc::SYS_faccessat, AT_FDCWD, p, amode) as c_int }
}

/// # Safety
/// Standard POSIX `faccessat(2)` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn faccessat(dirfd: c_int, path: *const c_char, amode: c_int, flags: c_int) -> c_int {
    // SAFETY: valid `path`.
    let p = unsafe { redirected_path(path) };
    if flags == 0 {
        // SAFETY: `SYS_faccessat` on both x86_64 and aarch64.
        unsafe { libc::syscall(libc::SYS_faccessat, dirfd, p, amode) as c_int }
    } else {
        // SAFETY: `SYS_faccessat2` supports AT_* flags on modern Linux kernels.
        unsafe { libc::syscall(libc::SYS_faccessat2, dirfd, p, amode, flags) as c_int }
    }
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

    #[test]
    fn redirects_only_exact_image_version_path() {
        let tmp = std::env::temp_dir().join(format!("pvport-imgver-{}.json", std::process::id()));
        std::fs::write(&tmp, "{\"commit_tag\":\"test\"}\n").unwrap();
        // SAFETY: Test-scoped env initialization before initializing OnceLock.
        unsafe { std::env::set_var("PV_IMAGE_VERSION_FILE", &tmp) };
        let version_path = CString::new("/opt/photonvision/image-version.json").unwrap();
        let metadata_path = CString::new("/opt/photonvision/image-metadata.json").unwrap();
        let other = CString::new("/etc/hosts").unwrap();
        // SAFETY: Valid CStrings, zeroed stat structs, and null pointer.
        unsafe {
            assert_ne!(redirected_path(version_path.as_ptr()), version_path.as_ptr());
            assert_ne!(redirected_path(metadata_path.as_ptr()), metadata_path.as_ptr());
            assert_eq!(redirected_path(other.as_ptr()), other.as_ptr());
            assert!(redirected_path(std::ptr::null()).is_null());
            for exact in [&version_path, &metadata_path] {
                let mut st: libc_stat = std::mem::zeroed();
                assert_eq!(stat(exact.as_ptr(), &raw mut st), 0);
                assert!(st.st_size > 0);
                let mut st64: libc_stat64 = std::mem::zeroed();
                assert_eq!(__xstat64(0, exact.as_ptr(), &raw mut st64), 0);
                assert!(st64.st_size > 0);
                let mut lst64: libc_stat64 = std::mem::zeroed();
                assert_eq!(__lxstat64(0, exact.as_ptr(), &raw mut lst64), 0);
                assert!(lst64.st_size > 0);
                let fd = open64(exact.as_ptr(), libc::O_RDONLY, 0);
                assert!(fd >= 0);
                libc::close(fd);
            }
        }
        let _ = std::fs::remove_file(&tmp);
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
