//! HeliOS add-ons: the format of docs/addons.md and the board side that installs and runs them.
//!
//! - [`manifest`], [`page`]: `addon.toml` and `page.toml`, checked.
//! - [`package`]: the signed package: check, unpack, and build (as Gaia's node does).
//! - [`store`]: the add-ons on a board under `/data/addons`, and the board calls `addon.*`.
//! - `helios-addond`, the root helper that serves [`store`] to helios-api over a local socket.

pub mod b64;
pub mod manifest;
pub mod package;
pub mod page;
pub mod store;
pub mod ustar;
pub mod version;
