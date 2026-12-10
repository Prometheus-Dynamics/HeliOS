//! HeliOS add-ons: the format of docs/addons.md and the board side that installs and runs them.
//!
//! - [`manifest`], [`page`]: `addon.toml` and `page.toml`, checked.
//! - [`package`]: the signed package: check, unpack, and build (as Gaia's node does).
//! - [`store`]: the add-ons on a board under `/data/addons`, and the board calls `addon.*`.
//! - [`starts`]: when they start, and late after boots that ended as they did.
//! - `helios-addond`, the root helper that serves [`store`] to helios-api over a local socket.

pub mod b64;
#[cfg(unix)]
pub mod cameras;
pub mod icon;
pub mod manifest;
pub mod package;
pub mod page;
// The store installs on a board (permissions, links, a unix socket): unix only. Verifying a package, its
// manifest and its page builds everywhere, so a desktop tool checks a package with the board's own words.
#[cfg(unix)]
pub mod starts;
#[cfg(unix)]
pub mod store;
pub mod ustar;
pub mod version;
