//! The tar a package needs: read ustar and GNU headers (with GNU long names) from a stream, write ustar headers
//! and members in the one canonical form (docs/addons.md section 4).

use std::io::{self, Read, Write};

pub const BLOCK: usize = 512;

/// The kind of an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    /// Anything else: a hard link, a device, a FIFO, a pax or GNU extension header.
    Other(u8),
}

#[derive(Clone, Debug)]
pub struct Header {
    pub path: String,
    pub mode: u32,
    pub size: u64,
    pub kind: Kind,
    pub link: String,
    /// The header's block as read (the last one, after any long-name entries).
    pub block: [u8; BLOCK],
}

fn field_str(b: &[u8]) -> Result<String, String> {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8(b[..end].to_vec()).map_err(|_| "a name that is not UTF-8".to_owned())
}

fn octal(b: &[u8]) -> Result<u64, String> {
    if b.first().is_some_and(|c| c & 0x80 != 0) {
        return Err("a size in base-256 (over 8 GB)".into());
    }
    let s: Vec<u8> = b
        .iter()
        .copied()
        .take_while(|&c| c != 0 && c != b' ')
        .skip_while(|&c| c == b' ')
        .collect();
    if s.is_empty() {
        return Ok(0);
    }
    let s = std::str::from_utf8(&s).map_err(|_| "a number field that is not octal")?;
    u64::from_str_radix(s, 8).map_err(|_| "a number field that is not octal".into())
}

/// Reads the next header; `None` at the end (a zero block). Checks the magic and the checksum.
pub fn read_header(r: &mut impl Read) -> Result<Option<Header>, String> {
    let mut b = [0u8; BLOCK];
    r.read_exact(&mut b)
        .map_err(|e| format!("the archive ends early ({e})"))?;
    if b.iter().all(|&c| c == 0) {
        return Ok(None);
    }
    // POSIX ustar ("ustar\0" "00") has a name prefix; GNU ("ustar  \0") keeps other fields there and uses
    // long-name entries instead.
    let gnu = &b[257..265] == b"ustar  \0";
    if !gnu && &b[257..265] != b"ustar\x0000" {
        return Err("an entry that is not ustar".into());
    }
    let want = octal(&b[148..156])?;
    let sum: u64 = b
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            if (148..156).contains(&i) {
                32
            } else {
                u64::from(c)
            }
        })
        .sum();
    if want != sum {
        return Err("a header whose checksum is wrong".into());
    }
    let name = field_str(&b[0..100])?;
    let prefix = if gnu {
        String::new()
    } else {
        field_str(&b[345..500])?
    };
    let path = if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    };
    let kind = match b[156] {
        b'0' | 0 => Kind::File,
        b'5' => Kind::Dir,
        b'2' => Kind::Symlink,
        k => Kind::Other(k),
    };
    Ok(Some(Header {
        path,
        mode: octal(&b[100..108])? as u32,
        size: octal(&b[124..136])?,
        kind,
        link: field_str(&b[157..257])?,
        block: b,
    }))
}

/// Reads the next entry, folding GNU long-name (`L`) and long-link (`K`) entries into the header they name.
pub fn read_entry(r: &mut impl Read) -> Result<Option<Header>, String> {
    let (mut long_path, mut long_link) = (None, None);
    loop {
        let Some(mut h) = read_header(r)? else {
            return if long_path.is_some() || long_link.is_some() {
                Err("a long name with no entry after it".into())
            } else {
                Ok(None)
            };
        };
        match h.kind {
            Kind::Other(k @ (b'L' | b'K')) => {
                if h.size > 4096 {
                    return Err("a long name over 4 KiB".into());
                }
                let mut buf = vec![0u8; h.size as usize];
                r.read_exact(&mut buf)
                    .map_err(|e| format!("the archive ends early ({e})"))?;
                skip(r, padding(h.size))?;
                let name = field_str(&buf)?;
                *(if k == b'L' {
                    &mut long_path
                } else {
                    &mut long_link
                }) = Some(name);
            }
            _ => {
                if let Some(p) = long_path {
                    h.path = p;
                }
                if let Some(l) = long_link {
                    h.link = l;
                }
                return Ok(Some(h));
            }
        }
    }
}

/// Bytes of padding after a member of `size` bytes.
pub fn padding(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

/// Skips `n` bytes.
pub fn skip(r: &mut impl Read, n: u64) -> Result<(), String> {
    let got = io::copy(&mut r.take(n), &mut io::sink()).map_err(|e| format!("the archive: {e}"))?;
    if got != n {
        Err("the archive ends early".into())
    } else {
        Ok(())
    }
}

fn put_octal(b: &mut [u8], v: u64) {
    let w = b.len() - 1;
    let s = format!("{v:0w$o}");
    b[..w].copy_from_slice(s.as_bytes());
    b[w] = 0;
}

/// One header block: mtime 0, uid and gid 0, no user or group names, every number zero-padded octal ending in a
/// NUL (the checksum too). This is the only form a package's outer archive may have.
pub fn header_block(
    path: &str,
    mode: u32,
    size: u64,
    kind: Kind,
    link: &str,
) -> io::Result<[u8; BLOCK]> {
    let mut b = [0u8; BLOCK];
    let (prefix, name) = if path.len() <= 100 {
        ("", path)
    } else {
        let cut = path[..path.len().min(156)]
            .rfind('/')
            .filter(|&i| path.len() - i - 1 <= 100 && i <= 155);
        match cut {
            Some(i) => (&path[..i], &path[i + 1..]),
            None => return Err(io::Error::other(format!("{path}: too long for ustar"))),
        }
    };
    if link.len() > 100 {
        return Err(io::Error::other(format!(
            "{path}: link target too long for ustar"
        )));
    }
    b[..name.len()].copy_from_slice(name.as_bytes());
    put_octal(&mut b[100..108], u64::from(mode));
    put_octal(&mut b[108..116], 0);
    put_octal(&mut b[116..124], 0);
    put_octal(&mut b[124..136], size);
    put_octal(&mut b[136..148], 0);
    b[156] = match kind {
        Kind::File => b'0',
        Kind::Dir => b'5',
        Kind::Symlink => b'2',
        Kind::Other(k) => k,
    };
    b[157..157 + link.len()].copy_from_slice(link.as_bytes());
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    b[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    b[148..156].fill(b' ');
    let sum: u64 = b.iter().map(|&c| u64::from(c)).sum();
    let s = format!("{sum:07o}\0");
    b[148..156].copy_from_slice(s.as_bytes());
    Ok(b)
}

/// Writes one header (see [`header_block`]).
pub fn write_header(
    w: &mut impl Write,
    path: &str,
    mode: u32,
    size: u64,
    kind: Kind,
    link: &str,
) -> io::Result<()> {
    w.write_all(&header_block(path, mode, size, kind, link)?)
}

/// Writes a whole regular-file member.
pub fn write_file(w: &mut impl Write, path: &str, mode: u32, data: &[u8]) -> io::Result<()> {
    write_header(w, path, mode, data.len() as u64, Kind::File, "")?;
    w.write_all(data)?;
    w.write_all(&[0u8; BLOCK][..padding(data.len() as u64) as usize])
}

/// Writes the end: two zero blocks.
pub fn write_end(w: &mut impl Write) -> io::Result<()> {
    w.write_all(&[0u8; BLOCK * 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_long_path() {
        let long = format!("{}/{}", "d".repeat(120), "f".repeat(60));
        let mut out = Vec::new();
        write_file(&mut out, &long, 0o644, b"hello").unwrap();
        write_header(&mut out, "lib/x.so", 0o777, 0, Kind::Symlink, "x.so.1").unwrap();
        write_end(&mut out).unwrap();
        let mut r = &out[..];
        let h = read_header(&mut r).unwrap().unwrap();
        assert_eq!(
            (h.path.as_str(), h.size, h.mode, h.kind),
            (long.as_str(), 5, 0o644, Kind::File)
        );
        skip(&mut r, h.size + padding(h.size)).unwrap();
        let h = read_header(&mut r).unwrap().unwrap();
        assert_eq!((h.kind, h.link.as_str()), (Kind::Symlink, "x.so.1"));
        assert!(read_header(&mut r).unwrap().is_none());
    }

    /// A GNU header: "ustar  \0" magic, other fields where ustar keeps its prefix.
    fn gnu(path: &str, size: u64, kind: u8) -> [u8; BLOCK] {
        let mut b = header_block(path, 0o644, size, Kind::Other(kind), "").unwrap();
        b[257..265].copy_from_slice(b"ustar  \0");
        b[345..357].copy_from_slice(b"00000000000\0"); // atime
        b[148..156].fill(b' ');
        let sum: u64 = b.iter().map(|&c| u64::from(c)).sum();
        b[148..156].copy_from_slice(format!("{sum:07o}\0").as_bytes());
        b
    }

    #[test]
    fn gnu_long_names_are_folded() {
        let long = format!("{}/{}", "d".repeat(150), "f".repeat(80));
        let mut out = Vec::new();
        out.extend_from_slice(&gnu("././@LongLink", long.len() as u64 + 1, b'L'));
        let mut name = long.clone().into_bytes();
        name.push(0);
        name.resize(BLOCK, 0);
        out.extend_from_slice(&name);
        out.extend_from_slice(&gnu("short", 0, b'0'));
        out.extend_from_slice(&gnu("next", 0, b'0'));
        write_end(&mut out).unwrap();
        let mut r = &out[..];
        let h = read_entry(&mut r).unwrap().unwrap();
        assert_eq!((h.path.as_str(), h.kind), (long.as_str(), Kind::File));
        // The GNU atime in the prefix field is not read as a prefix.
        assert_eq!(read_entry(&mut r).unwrap().unwrap().path, "next");
        assert!(read_entry(&mut r).unwrap().is_none());
    }

    #[test]
    fn bad_checksum_refused() {
        let mut out = Vec::new();
        write_file(&mut out, "a", 0o644, b"x").unwrap();
        out[0] = b'b';
        assert!(read_header(&mut &out[..]).unwrap_err().contains("checksum"));
    }
}
