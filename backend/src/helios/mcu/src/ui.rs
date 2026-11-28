//! Zero-allocation `#![no_std]` static asset table for serving the real HeliOS Svelte 5 UI
//! directly out of MCU Flash (or a Gaia `web-bundle` partition).

/// Content encoding of a packed UI asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentEncoding {
    Identity,
    Gzip,
    Brotli,
}

impl ContentEncoding {
    #[inline]
    pub const fn header_value(self) -> Option<&'static str> {
        match self {
            Self::Identity => None,
            Self::Gzip => Some("gzip"),
            Self::Brotli => Some("br"),
        }
    }
}

/// One packed asset in Flash (compatible with Gaia's `web-bundle` index table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiAsset<'a> {
    /// Canonical URL path starting with `/` (e.g. `"/index.html"`, `"/_app/immutable/entry/app.js"`).
    pub path: &'a str,
    pub content_type: &'a str,
    pub encoding: ContentEncoding,
    /// True for hashed SvelteKit immutable chunks (`/_app/immutable/*`).
    pub immutable: bool,
    pub body: &'a [u8],
}

/// Read-only static bundle of pre-built HeliOS UI files stored in Flash or PSRAM.
#[derive(Clone, Copy, Debug)]
pub struct StaticUiBundle<'a> {
    assets: &'a [UiAsset<'a>],
}

impl<'a> StaticUiBundle<'a> {
    #[inline]
    pub const fn empty() -> Self {
        Self { assets: &[] }
    }

    #[inline]
    pub const fn new(assets: &'a [UiAsset<'a>]) -> Self {
        Self { assets }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.assets.len()
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.assets.is_empty()
    }

    #[inline]
    pub const fn assets(&self) -> &'a [UiAsset<'a>] {
        self.assets
    }

    /// Returns the index of `asset` inside this bundle, if present.
    pub fn index_of(&self, asset: &UiAsset<'a>) -> Option<usize> {
        for (i, candidate) in self.assets.iter().enumerate() {
            if candidate.path == asset.path && candidate.encoding == asset.encoding && candidate.body.len() == asset.body.len() {
                return Some(i);
            }
        }
        None
    }

    /// Resolves a URL path to a UI asset, matching `helios-api::ui::resolve`:
    /// - Rejects `/v1`, `/v1/*`, `..`, backslashes, and NUL bytes.
    /// - Maps `/` to `/index.html`.
    /// - Maps extensionless client-side SvelteKit routes (e.g. `/pipelines/abc`) to `/index.html`.
    /// - Prefers a client-accepted compressed twin when multiple entries share the same `path`.
    pub fn resolve(&self, raw_path: &str, accept_encoding: &str) -> Option<&'a UiAsset<'a>> {
        let path = raw_path.split('?').next().unwrap_or(raw_path);
        if path.is_empty() || path == "/v1" || path.starts_with("/v1/") {
            return None;
        }
        if path.contains("..") || path.contains('\\') || path.contains('\0') {
            return None;
        }

        let target = if path == "/" { "/index.html" } else { path };
        if let Some(hit) = self.find_best(target, accept_encoding) {
            return Some(hit);
        }

        // Client-side SPA route: paths without a file extension fall back to `/index.html`.
        let last_seg = target.rsplit('/').next().unwrap_or("");
        if !last_seg.contains('.') {
            return self.find_best("/index.html", accept_encoding);
        }
        None
    }

    fn find_best(&self, path: &str, accept_encoding: &str) -> Option<&'a UiAsset<'a>> {
        let allow_br = accepts_encoding(accept_encoding, "br");
        let allow_gz = accepts_encoding(accept_encoding, "gzip");
        let mut best: Option<&'a UiAsset<'a>> = None;
        for asset in self.assets {
            if asset.path != path {
                continue;
            }
            let allowed = match asset.encoding {
                ContentEncoding::Identity => true,
                ContentEncoding::Gzip => allow_gz,
                ContentEncoding::Brotli => allow_br,
            };
            if !allowed {
                continue;
            }
            best = match (best, asset.encoding) {
                (None, _) => Some(asset),
                (Some(cur), ContentEncoding::Brotli) if cur.encoding != ContentEncoding::Brotli => Some(asset),
                (Some(cur), ContentEncoding::Gzip) if cur.encoding == ContentEncoding::Identity => Some(asset),
                (Some(cur), _) => Some(cur),
            };
        }
        best
    }
}

/// Checks whether an HTTP `Accept-Encoding` header allows `coding` (respecting `q=0`).
pub fn accepts_encoding(header: &str, coding: &str) -> bool {
    for part in header.split(',') {
        let mut fields = part.split(';');
        let name = fields.next().unwrap_or("").trim();
        if !name.eq_ignore_ascii_case(coding) {
            continue;
        }
        let mut refused = false;
        for param in fields {
            let p = param.trim();
            if p == "q=0" || p == "q=0.0" || p == "q=0.00" || p == "q=0.000" {
                refused = true;
                break;
            }
        }
        if !refused {
            return true;
        }
    }
    false
}

/// Maps a file extension to the exact MIME type used by `helios-api::ui`.
pub fn content_type_for_path(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    if ext.eq_ignore_ascii_case("html") {
        "text/html; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs") {
        "text/javascript; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("css") {
        "text/css; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("map") {
        "application/json"
    } else if ext.eq_ignore_ascii_case("webmanifest") {
        "application/manifest+json"
    } else if ext.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if ext.eq_ignore_ascii_case("png") {
        "image/png"
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if ext.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else if ext.eq_ignore_ascii_case("ico") {
        "image/x-icon"
    } else if ext.eq_ignore_ascii_case("woff2") {
        "font/woff2"
    } else if ext.eq_ignore_ascii_case("woff") {
        "font/woff"
    } else if ext.eq_ignore_ascii_case("ttf") {
        "font/ttf"
    } else if ext.eq_ignore_ascii_case("wasm") {
        "application/wasm"
    } else if ext.eq_ignore_ascii_case("txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}
