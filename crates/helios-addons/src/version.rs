//! Versions and ranges: an add-on's own version (semantic, `1.2.3-beta.4`) and the interface ranges of
//! `[requires]` (`"^1.2"`, `">=1.2, <2"`, `"=1.0"`), docs/addons.md section 3.

use std::cmp::Ordering;
use std::fmt;

/// An interface version, `major.minor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Iv {
    pub major: u32,
    pub minor: u32,
}

impl Iv {
    pub fn parse(s: &str) -> Result<Iv, String> {
        let s = s.trim();
        let (a, b) = s.split_once('.').unwrap_or((s, "0"));
        let num = |t: &str| {
            if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit()) || t.len() > 9 {
                Err(format!("`{s}` is not a version (major.minor)"))
            } else {
                Ok(t.parse::<u32>().unwrap_or(0))
            }
        };
        Ok(Iv {
            major: num(a)?,
            minor: num(b)?,
        })
    }
}

impl fmt::Display for Iv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// One bound of a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Eq,
    Ge,
    Gt,
    Le,
    Lt,
}

/// A range of interface versions: every bound must hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Range {
    text: String,
    bounds: Vec<(Op, Iv)>,
}

impl Range {
    pub fn parse(s: &str) -> Result<Range, String> {
        let mut bounds = Vec::new();
        for part in s.split(',') {
            let p = part.trim();
            if p.is_empty() {
                return Err(format!("`{s}`: an empty bound"));
            }
            if let Some(v) = p.strip_prefix('^') {
                let v = Iv::parse(v)?;
                bounds.push((Op::Ge, v));
                bounds.push((
                    Op::Lt,
                    Iv {
                        major: v.major + 1,
                        minor: 0,
                    },
                ));
                continue;
            }
            let (op, rest) = if let Some(r) = p.strip_prefix(">=") {
                (Op::Ge, r)
            } else if let Some(r) = p.strip_prefix("<=") {
                (Op::Le, r)
            } else if let Some(r) = p.strip_prefix('>') {
                (Op::Gt, r)
            } else if let Some(r) = p.strip_prefix('<') {
                (Op::Lt, r)
            } else if let Some(r) = p.strip_prefix('=') {
                (Op::Eq, r)
            } else {
                return Err(format!("`{s}`: a bound needs one of ^ = >= > <= <"));
            };
            bounds.push((op, Iv::parse(rest)?));
        }
        Ok(Range {
            text: s.trim().to_owned(),
            bounds,
        })
    }

    pub fn contains(&self, v: Iv) -> bool {
        self.bounds.iter().all(|&(op, b)| match op {
            Op::Eq => v == b,
            Op::Ge => v >= b,
            Op::Gt => v > b,
            Op::Le => v <= b,
            Op::Lt => v < b,
        })
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// An add-on's version: `major.minor.patch`, an optional `-pre` of dot-separated parts, an optional `+build`
/// (ignored in comparison), as semantic versioning orders them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Semver {
    nums: [u64; 3],
    pre: Vec<String>,
}

impl Semver {
    pub fn parse(s: &str) -> Result<Semver, String> {
        let bad = || format!("`{s}` is not a semantic version (1.2.3, 1.2.3-beta.4)");
        let core = s.split('+').next().unwrap_or("");
        let (nums, pre) = match core.split_once('-') {
            Some((n, p)) => (n, Some(p)),
            None => (core, None),
        };
        let parts: Vec<&str> = nums.split('.').collect();
        if parts.len() != 3 {
            return Err(bad());
        }
        let mut out = [0u64; 3];
        for (o, p) in out.iter_mut().zip(&parts) {
            if p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()) || p.len() > 18 {
                return Err(bad());
            }
            *o = p.parse().map_err(|_| bad())?;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(p) => {
                let ids: Vec<String> = p.split('.').map(str::to_owned).collect();
                if ids.iter().any(|i| {
                    i.is_empty() || !i.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                }) {
                    return Err(bad());
                }
                ids
            }
        };
        Ok(Semver { nums: out, pre })
    }
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> Ordering {
        self.nums
            .cmp(&other.nums)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let o = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(x), Ok(y)) => x.cmp(&y),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iv(s: &str) -> Iv {
        Iv::parse(s).unwrap()
    }

    #[test]
    fn ranges() {
        let r = Range::parse("^1.2").unwrap();
        assert!(r.contains(iv("1.2")) && r.contains(iv("1.9")));
        assert!(!r.contains(iv("1.1")) && !r.contains(iv("2.0")));
        let r = Range::parse(">=1.2, <3").unwrap();
        assert!(r.contains(iv("2.5")) && !r.contains(iv("3.0")));
        assert!(Range::parse("=1.0").unwrap().contains(iv("1")));
        assert!(Range::parse("1.0").is_err());
        assert!(Range::parse(">=x").is_err());
    }

    #[test]
    fn semver_order() {
        let v = |s| Semver::parse(s).unwrap();
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-beta"));
        assert!(v("1.0.0-beta.2") < v("1.0.0-beta.11"));
        assert!(v("1.0.0-rc.1") < v("1.0.0"));
        assert!(v("0.9.9") < v("0.10.0"));
        assert_eq!(v("1.2.3+abc"), v("1.2.3"));
        assert!(Semver::parse("1.2").is_err());
        assert!(Semver::parse("1.2.3-").is_err());
    }
}
