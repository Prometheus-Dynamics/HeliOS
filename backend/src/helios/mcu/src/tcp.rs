//! Zero-allocation `#![no_std]` TCP/IP HTTP/1.1 + WebSocket + SSE + MJPEG connection driver.
//!
//! Designed for direct on-device IP stacks (`embassy-net` / `smoltcp` over ESP32-S3/P4 USB-OTG
//! CDC-NCM, ESP32-P4 RMII Ethernet + `IP101`, or Wi-Fi). Shares the exact same [`api::handle_request`]
//! router, Flash `StaticUiBundle`, `/v1/live/ws`, and `SPV1` preview WebSocket encoding as the
//! `HMCU` v1 USB-UART tunnel, with zero heap allocation and zero soft-float / `u64` division.

use crate::{
    api::{MJPEG_HEADERS, RouteOutcome, SSE_HEADERS, handle_request, parse_http_request, write_live_ws_tick_json, write_mjpeg_part_header, write_static_asset_headers},
    engine::McuEngine,
    node::McuNode,
    ui::StaticUiBundle,
    ws,
};

/// Current protocol mode of a single TCP socket served by [`TcpHttpConn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpConnMode {
    /// Accumulating HTTP/1.1 request headers and optional `Content-Length` body.
    HttpRx,
    /// Upgraded to `/v1/live/ws` RFC 6455 text WebSocket.
    WsLive,
    /// Upgraded to `/v1/cameras/{id}/preview/ws` RFC 6455 binary `SPV1` preview WebSocket.
    WsPreview,
    /// Streaming `/v1/events` or `/v1/logs/stream` Server-Sent Events.
    Sse,
    /// Streaming `/v1/cameras/{id}/preview` multipart MJPEG.
    Mjpeg,
    /// Response completed and connection should be closed by the TCP driver.
    Closed,
}

/// Zero-allocation `#![no_std]` single-socket HTTP/WebSocket connection handler for `embassy-net` / `smoltcp`.
pub struct TcpHttpConn<const RX_BUF: usize> {
    mode: TcpConnMode,
    rx_buf: [u8; RX_BUF],
    rx_len: usize,
}

impl<const RX_BUF: usize> TcpHttpConn<RX_BUF> {
    pub const fn new() -> Self {
        Self { mode: TcpConnMode::HttpRx, rx_buf: [0u8; RX_BUF], rx_len: 0 }
    }

    #[inline]
    pub const fn mode(&self) -> TcpConnMode {
        self.mode
    }

    #[inline]
    pub const fn is_closed(&self) -> bool {
        matches!(self.mode, TcpConnMode::Closed)
    }

    #[inline]
    pub const fn is_streaming(&self) -> bool {
        matches!(self.mode, TcpConnMode::WsLive | TcpConnMode::WsPreview | TcpConnMode::Sse | TcpConnMode::Mjpeg)
    }

    /// Resets this connection slot so it can be reused for the next accepted TCP socket.
    pub fn reset(&mut self) {
        self.mode = TcpConnMode::HttpRx;
        self.rx_len = 0;
    }

    /// Feeds incoming TCP bytes read from the socket. Any HTTP response, Flash static asset, or
    /// WebSocket upgrade/control reply is emitted via `write_all` (zero-copy direct from Flash for
    /// `StaticUiBundle` bodies!).
    ///
    /// Returns the updated [`TcpConnMode`]; when `TcpConnMode::Closed`, the caller should flush
    /// and close the TCP socket.
    pub fn feed_rx<'a, F: FnMut(&[u8])>(&mut self, bytes: &[u8], node: &McuNode, engine: &mut McuEngine, ui: StaticUiBundle<'a>, tx_scratch: &mut [u8], write_all: &mut F) -> TcpConnMode {
        match self.mode {
            TcpConnMode::Closed => TcpConnMode::Closed,
            TcpConnMode::HttpRx => {
                let avail = RX_BUF.saturating_sub(self.rx_len);
                let take = bytes.len().min(avail);
                self.rx_buf[self.rx_len..self.rx_len + take].copy_from_slice(&bytes[..take]);
                self.rx_len += take;

                if let Some(req_len) = http_request_complete_len(&self.rx_buf[..self.rx_len]) {
                    let mut req_copy = [0u8; RX_BUF];
                    req_copy[..req_len].copy_from_slice(&self.rx_buf[..req_len]);
                    self.serve_http(&req_copy[..req_len], node, engine, ui, tx_scratch, write_all);
                } else if self.rx_len >= RX_BUF {
                    write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    self.mode = TcpConnMode::Closed;
                }
                self.mode
            }
            TcpConnMode::WsLive | TcpConnMode::WsPreview => {
                if !bytes.is_empty() {
                    let opcode = bytes[0] & 0x0F;
                    if opcode == 0x8 {
                        if let Some(n) = ws::write_server_frame(0x8, &[], tx_scratch) {
                            write_all(&tx_scratch[..n]);
                        }
                        self.mode = TcpConnMode::Closed;
                    } else if opcode == 0x9
                        && let Some(n) = ws::write_server_frame(0xA, &[], tx_scratch)
                    {
                        write_all(&tx_scratch[..n]);
                    }
                }
                self.mode
            }
            TcpConnMode::Sse | TcpConnMode::Mjpeg => self.mode,
        }
    }

    /// Pushes one live telemetry + detection tick if this socket is upgraded to `WsLive` or `Sse`.
    pub fn push_live_tick<F: FnMut(&[u8])>(&self, engine: &McuEngine, scratch: &mut [u8], write_all: &mut F) {
        match self.mode {
            TcpConnMode::WsLive if scratch.len() >= 128 => {
                let half = scratch.len() / 2;
                let (json_buf, ws_buf) = scratch.split_at_mut(half);
                let json_len = write_live_ws_tick_json(engine, json_buf);
                if let Some(ws_len) = ws::write_server_frame(0x1, &json_buf[..json_len], ws_buf) {
                    write_all(&ws_buf[..ws_len]);
                }
            }
            TcpConnMode::Sse => write_all(b": tick\n\n"),
            _ => {}
        }
    }

    /// Pushes one JPEG preview frame if this socket is upgraded to `WsPreview` (`SPV1`) or `Mjpeg`.
    #[allow(clippy::too_many_arguments)]
    pub fn push_preview_jpeg<F: FnMut(&[u8])>(&self, sequence: u64, timestamp_ns: u64, width: u16, height: u16, jpeg: &[u8], scratch: &mut [u8], write_all: &mut F) {
        match self.mode {
            TcpConnMode::WsPreview => {
                if let Some(ws_len) = ws::write_spv1_preview_frame(sequence, timestamp_ns, width, height, jpeg, scratch) {
                    write_all(&scratch[..ws_len]);
                }
            }
            TcpConnMode::Mjpeg => {
                let mut hdr = [0u8; 96];
                let hlen = write_mjpeg_part_header(jpeg.len(), &mut hdr);
                write_all(&hdr[..hlen]);
                write_all(jpeg);
                write_all(b"\r\n");
            }
            _ => {}
        }
    }

    fn serve_http<'a, F: FnMut(&[u8])>(&mut self, raw_req: &[u8], node: &McuNode, engine: &mut McuEngine, ui: StaticUiBundle<'a>, tx_scratch: &mut [u8], write_all: &mut F) {
        let Some(req) = parse_http_request(raw_req) else {
            write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            self.mode = TcpConnMode::Closed;
            return;
        };
        match handle_request(&req, node, engine, ui, tx_scratch) {
            RouteOutcome::Response(n) => {
                write_all(&tx_scratch[..n]);
                self.mode = TcpConnMode::Closed;
            }
            RouteOutcome::StaticAsset { asset, head_only } => {
                let hdr_len = write_static_asset_headers(asset, tx_scratch);
                write_all(&tx_scratch[..hdr_len]);
                if !head_only && !asset.body.is_empty() {
                    write_all(asset.body);
                }
                self.mode = TcpConnMode::Closed;
            }
            RouteOutcome::WebSocketLive { upgrade_len } => {
                write_all(&tx_scratch[..upgrade_len]);
                self.mode = TcpConnMode::WsLive;
                self.rx_len = 0;
                // Push immediate first live tick so the UI hydrates right away.
                let half = tx_scratch.len() / 2;
                let (json_buf, ws_buf) = tx_scratch.split_at_mut(half);
                let json_len = write_live_ws_tick_json(engine, json_buf);
                if let Some(ws_len) = ws::write_server_frame(0x1, &json_buf[..json_len], ws_buf) {
                    write_all(&ws_buf[..ws_len]);
                }
            }
            RouteOutcome::WebSocketPreview { upgrade_len } => {
                write_all(&tx_scratch[..upgrade_len]);
                self.mode = TcpConnMode::WsPreview;
                self.rx_len = 0;
            }
            RouteOutcome::SseEvents => {
                write_all(SSE_HEADERS);
                self.mode = TcpConnMode::Sse;
                self.rx_len = 0;
            }
            RouteOutcome::MjpegStream => {
                write_all(MJPEG_HEADERS);
                self.mode = TcpConnMode::Mjpeg;
                self.rx_len = 0;
            }
        }
    }
}

impl<const RX_BUF: usize> Default for TcpHttpConn<RX_BUF> {
    fn default() -> Self {
        Self::new()
    }
}

fn http_request_complete_len(raw: &[u8]) -> Option<usize> {
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let body_start = head_end + 4;
    let head_str = core::str::from_utf8(&raw[..head_end]).ok()?;
    let mut content_len = 0usize;
    for line in head_str.split("\r\n").skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = parse_ascii_usize(val.trim()).unwrap_or(0);
        }
    }
    let total = body_start.checked_add(content_len)?;
    (raw.len() >= total).then_some(total)
}

fn parse_ascii_usize(s: &str) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut acc = 0usize;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(usize::from(b - b'0'))?;
    }
    Some(acc)
}
