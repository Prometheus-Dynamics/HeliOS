//! Zero-allocation `#![no_std]` framed HTTP/WebSocket-over-USB-UART tunnel (`HMCU` v1).
//!
//! Multiplexes full raw HTTP/1.1, WebSocket (`/v1/live/ws`, `/v1/cameras/{id}/preview/ws`),
//! SSE, and MJPEG byte streams across any half- or full-duplex byte transport (USB-UART,
//! USB-CDC, or shared serial socket) while cleanly coexisting with ASCII log output and
//! binary `BTC4` (`0xB7 0xC4`) camera frames on the same wire.
//!
//! # Wire Frame Format (`HMCU` v1)
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | `0` | 4 | Magic `b"HMCU"` (`[0x48, 0x4D, 0x43, 0x55]`) |
//! | `4` | 1 | `kind`: `1=OPEN`, `2=DATA`, `3=CLOSE`, `4=PING`, `5=PONG` |
//! | `5` | 1 | `flags`: bit 0 = `FLAG_FIN` (`0x01`) |
//! | `6` | 2 | `stream_id`: `u16` LE (`0` = control, `1..=65535` = client streams) |
//! | `8` | 2 | `payload_len`: `u16` LE (`0..=MAX_FRAME_PAYLOAD`) |
//! | `10` | `payload_len` | Raw payload bytes |
//! | `10+len` | 2 | `crc16`: `u16` LE (CRC-16/CCITT-FALSE over bytes `4..10+len`) |

use crate::{
    api::{MJPEG_HEADERS, RouteOutcome, SSE_HEADERS, handle_request, parse_http_request, write_live_ws_tick_json, write_mjpeg_part_header, write_static_asset_headers},
    engine::McuEngine,
    node::McuNode,
    ui::StaticUiBundle,
    ws,
};

/// 4-byte sync magic prefix for every `HMCU` v1 tunnel frame.
pub const FRAME_MAGIC: [u8; 4] = *b"HMCU";
/// Header length in bytes (`magic[4] + kind[1] + flags[1] + stream_id[2] + len[2]`).
pub const FRAME_HEADER_LEN: usize = 10;
/// Trailer length in bytes (`crc16[2]`).
pub const FRAME_TRAILER_LEN: usize = 2;
/// Maximum payload bytes per single `HMCU` frame.
pub const MAX_FRAME_PAYLOAD: usize = 1024;
/// Maximum encoded wire bytes for one `HMCU` frame.
pub const MAX_WIRE_FRAME_LEN: usize = FRAME_HEADER_LEN + MAX_FRAME_PAYLOAD + FRAME_TRAILER_LEN;

/// Frame kind: host opens a new logical TCP/HTTP/WS stream.
pub const KIND_OPEN: u8 = 1;
/// Frame kind: raw stream data bytes (bidirectional).
pub const KIND_DATA: u8 = 2;
/// Frame kind: close logical stream (bidirectional).
pub const KIND_CLOSE: u8 = 3;
/// Frame kind: host health / RTT ping (`stream_id = 0`).
pub const KIND_PING: u8 = 4;
/// Frame kind: device ping reply (`stream_id = 0`, echoes payload).
pub const KIND_PONG: u8 = 5;

/// Optional frame flag indicating final data chunk before stream close.
pub const FLAG_FIN: u8 = 0x01;

/// Compile-time 256-entry CRC-16/CCITT-FALSE lookup table (`512 B` `.rodata`, poly `0x1021`).
const CRC16_CCITT_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes CRC-16/CCITT-FALSE (poly `0x1021`, init `0xFFFF`, no reflection, xorout `0x0000`).
///
/// Uses a compile-time 256-entry lookup table (`512 B` `.rodata`) to avoid bit-by-bit loops
/// during large static UI asset and MJPEG chunk framing on MCUs.
pub fn crc16_ccitt(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in bytes {
        let idx = ((crc >> 8) as u8 ^ b) as usize;
        crc = (crc << 8) ^ CRC16_CCITT_TABLE[idx];
    }
    crc
}

/// Decoded zero-copy view of one validated `HMCU` v1 frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameView<'a> {
    pub kind: u8,
    pub flags: u8,
    pub stream_id: u16,
    pub payload: &'a [u8],
}

/// Encodes one `HMCU` v1 frame into `out`, returning the total encoded byte count.
/// Returns `None` if `payload.len() > MAX_FRAME_PAYLOAD` or `out` is too small.
pub fn encode_frame(kind: u8, flags: u8, stream_id: u16, payload: &[u8], out: &mut [u8]) -> Option<usize> {
    if payload.len() > MAX_FRAME_PAYLOAD {
        return None;
    }
    let total = FRAME_HEADER_LEN + payload.len() + FRAME_TRAILER_LEN;
    if out.len() < total {
        return None;
    }
    out[0..4].copy_from_slice(&FRAME_MAGIC);
    out[4] = kind;
    out[5] = flags;
    out[6..8].copy_from_slice(&stream_id.to_le_bytes());
    out[8..10].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    out[10..10 + payload.len()].copy_from_slice(payload);
    let crc = crc16_ccitt(&out[4..10 + payload.len()]);
    out[10 + payload.len()..total].copy_from_slice(&crc.to_le_bytes());
    Some(total)
}

/// Emits `data` on `stream_id` chunked into `<= MAX_FRAME_PAYLOAD` `KIND_DATA` frames.
/// If `fin_close` is true, sets `FLAG_FIN` on the final chunk and appends a `KIND_CLOSE` frame.
pub fn emit_data_chunks<F: FnMut(&[u8])>(stream_id: u16, data: &[u8], fin_close: bool, emit: &mut F) {
    let mut wire = [0u8; MAX_WIRE_FRAME_LEN];
    let mut off = 0usize;
    while off < data.len() {
        let take = (data.len() - off).min(MAX_FRAME_PAYLOAD);
        let is_last = off + take == data.len();
        let flags = if fin_close && is_last { FLAG_FIN } else { 0 };
        if let Some(n) = encode_frame(KIND_DATA, flags, stream_id, &data[off..off + take], &mut wire) {
            emit(&wire[..n]);
        }
        off += take;
    }
    if fin_close && let Some(n) = encode_frame(KIND_CLOSE, 0, stream_id, &[], &mut wire) {
        emit(&wire[..n]);
    }
}

/// Streaming byte-by-byte resynchronizing `HMCU` v1 frame parser.
///
/// Cleanly skips interleaved ASCII logs or binary `BTC4` camera frames and verifies
/// `kind`, `payload_len <= MAX_FRAME_PAYLOAD`, and CRC-16/CCITT-FALSE before yielding a frame.
pub struct FrameDecoder {
    buf: [u8; MAX_WIRE_FRAME_LEN],
    len: usize,
    expected: usize,
    pub frames_ok: u32,
    pub crc_errors: u32,
}

impl FrameDecoder {
    pub const fn new() -> Self {
        Self { buf: [0u8; MAX_WIRE_FRAME_LEN], len: 0, expected: 0, frames_ok: 0, crc_errors: 0 }
    }

    /// Resets the decoder state without clearing statistics.
    pub fn reset(&mut self) {
        self.len = 0;
        self.expected = 0;
    }

    /// Feeds one incoming wire byte. Returns `Some(FrameView)` when a CRC-verified frame completes.
    pub fn push_byte(&mut self, byte: u8) -> Option<FrameView<'_>> {
        if self.len < 4 {
            if byte == FRAME_MAGIC[self.len] {
                self.buf[self.len] = byte;
                self.len += 1;
            } else if byte == FRAME_MAGIC[0] {
                self.buf[0] = byte;
                self.len = 1;
            } else {
                self.len = 0;
            }
            return None;
        }

        self.buf[self.len] = byte;
        self.len += 1;

        if self.len == FRAME_HEADER_LEN {
            let kind = self.buf[4];
            let payload_len = usize::from(u16::from_le_bytes([self.buf[8], self.buf[9]]));
            if !(KIND_OPEN..=KIND_PONG).contains(&kind) || payload_len > MAX_FRAME_PAYLOAD {
                self.resync_after_bad_header();
                return None;
            }
            self.expected = FRAME_HEADER_LEN + payload_len + FRAME_TRAILER_LEN;
            return None;
        }

        if self.expected > 0 && self.len == self.expected {
            let total = self.expected;
            let payload_end = total - FRAME_TRAILER_LEN;
            let got_crc = u16::from_le_bytes([self.buf[payload_end], self.buf[payload_end + 1]]);
            let want_crc = crc16_ccitt(&self.buf[4..payload_end]);
            if got_crc == want_crc {
                let kind = self.buf[4];
                let flags = self.buf[5];
                let stream_id = u16::from_le_bytes([self.buf[6], self.buf[7]]);
                self.len = 0;
                self.expected = 0;
                self.frames_ok = self.frames_ok.wrapping_add(1);
                return Some(FrameView { kind, flags, stream_id, payload: &self.buf[FRAME_HEADER_LEN..payload_end] });
            }
            self.crc_errors = self.crc_errors.wrapping_add(1);
            self.resync_after_bad_header();
        }
        None
    }

    fn resync_after_bad_header(&mut self) {
        // Scan inside buffered bytes (starting at index 1) for an embedded `FRAME_MAGIC` prefix.
        let filled = self.len;
        self.len = 0;
        self.expected = 0;
        let mut start = 1usize;
        while start < filled {
            if self.buf[start] == FRAME_MAGIC[0] {
                let rem = filled - start;
                let check = rem.min(4);
                let mut matched = true;
                let mut i = 0;
                while i < check {
                    if self.buf[start + i] != FRAME_MAGIC[i] {
                        matched = false;
                        break;
                    }
                    i += 1;
                }
                if matched {
                    self.buf.copy_within(start..filled, 0);
                    self.len = rem;
                    if self.len >= FRAME_HEADER_LEN {
                        let kind = self.buf[4];
                        let payload_len = usize::from(u16::from_le_bytes([self.buf[8], self.buf[9]]));
                        if (KIND_OPEN..=KIND_PONG).contains(&kind) && payload_len <= MAX_FRAME_PAYLOAD {
                            let exp = FRAME_HEADER_LEN + payload_len + FRAME_TRAILER_LEN;
                            if self.len < exp {
                                self.expected = exp;
                                return;
                            }
                        }
                        // Bad embedded header; keep scanning.
                        self.len = 0;
                        start += 1;
                        continue;
                    }
                    return;
                }
            }
            start += 1;
        }
    }
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamMode {
    Closed,
    HttpRx,
    StaticTx,
    WsLive,
    WsPreview,
    Sse,
    Mjpeg,
}

struct StreamSlot<const RX_BUF: usize> {
    stream_id: u16,
    mode: StreamMode,
    rx_buf: [u8; RX_BUF],
    rx_len: usize,
    asset_index: usize,
    asset_offset: usize,
    age: u32,
}

impl<const RX_BUF: usize> StreamSlot<RX_BUF> {
    const fn new() -> Self {
        Self { stream_id: 0, mode: StreamMode::Closed, rx_buf: [0u8; RX_BUF], rx_len: 0, asset_index: 0, asset_offset: 0, age: 0 }
    }

    fn reset(&mut self) {
        self.stream_id = 0;
        self.mode = StreamMode::Closed;
        self.rx_len = 0;
        self.asset_index = 0;
        self.asset_offset = 0;
    }
}

/// Zero-allocation `#![no_std]` multiplexed HTTP/WebSocket server running over `HMCU` frames.
///
/// Typical embedded configuration: `TunnelServer<8, 2048>` (~16.5 KiB total RAM, or placed in
/// PSRAM/static BSS) supporting 8 simultaneous browser HTTP/WS/preview connections over one UART.
pub struct TunnelServer<const MAX_STREAMS: usize, const RX_BUF: usize> {
    decoder: FrameDecoder,
    slots: [StreamSlot<RX_BUF>; MAX_STREAMS],
    tick_seq: u32,
    static_tx_budget: usize,
    pub requests_served: u32,
    pub pings_replied: u32,
}

impl<const MAX_STREAMS: usize, const RX_BUF: usize> TunnelServer<MAX_STREAMS, RX_BUF> {
    pub const fn new() -> Self {
        Self { decoder: FrameDecoder::new(), slots: [const { StreamSlot::new() }; MAX_STREAMS], tick_seq: 0, static_tx_budget: usize::MAX, requests_served: 0, pings_replied: 0 }
    }

    /// Bounds how many raw static-asset payload bytes are framed per `feed_bytes` / `pump_static_assets`
    /// call. Pass `usize::MAX` (default) for synchronous single-call delivery, or e.g. `16_384` on
    /// real-time MCU vision loops so cold-loading a 500 KiB UI bundle never stalls a frame deadline.
    #[inline]
    pub fn set_static_tx_budget(&mut self, max_bytes_per_tick: usize) {
        self.static_tx_budget = max_bytes_per_tick.max(MAX_FRAME_PAYLOAD);
    }

    /// Returns `true` if any open stream still has pending paced static-asset bytes to emit.
    pub fn has_pending_static_tx(&self) -> bool {
        for s in &self.slots {
            if s.mode == StreamMode::StaticTx {
                return true;
            }
        }
        false
    }

    /// Emits up to `static_tx_budget` total payload bytes across active paced static-asset streams,
    /// closing each stream cleanly with `FLAG_FIN` + `KIND_CLOSE` upon completion.
    ///
    /// Returns the total raw asset payload bytes emitted during this tick.
    pub fn pump_static_assets<'a, F: FnMut(&[u8])>(&mut self, ui: StaticUiBundle<'a>, emit: &mut F) -> usize {
        let mut remaining_budget = self.static_tx_budget;
        let mut emitted = 0usize;
        let assets = ui.assets();
        for s in &mut self.slots {
            if s.mode != StreamMode::StaticTx {
                continue;
            }
            if remaining_budget == 0 {
                break;
            }
            let Some(asset) = assets.get(s.asset_index) else {
                emit_data_chunks(s.stream_id, &[], true, emit);
                s.reset();
                continue;
            };
            if s.asset_offset >= asset.body.len() {
                emit_data_chunks(s.stream_id, &[], true, emit);
                s.reset();
                continue;
            }
            let left = asset.body.len() - s.asset_offset;
            let take = left.min(remaining_budget);
            let done = s.asset_offset + take >= asset.body.len();
            emit_data_chunks(s.stream_id, &asset.body[s.asset_offset..s.asset_offset + take], done, emit);
            s.asset_offset += take;
            emitted += take;
            remaining_budget -= take;
            if done {
                s.reset();
            }
        }
        emitted
    }

    #[inline]
    pub fn frames_ok(&self) -> u32 {
        self.decoder.frames_ok
    }

    #[inline]
    pub fn crc_errors(&self) -> u32 {
        self.decoder.crc_errors
    }

    /// Number of currently open WebSocket/SSE/MJPEG streaming clients.
    pub fn active_streaming_clients(&self) -> usize {
        let mut n = 0;
        for s in &self.slots {
            if matches!(s.mode, StreamMode::WsLive | StreamMode::WsPreview | StreamMode::Sse | StreamMode::Mjpeg) {
                n += 1;
            }
        }
        n
    }

    /// Feeds incoming raw UART bytes into the tunnel, routing any completed HTTP/WS requests
    /// against `node`, `engine`, and `ui` and emitting outgoing `HMCU` wire bytes via `emit`.
    ///
    /// `tx_scratch` holds formatted HTTP/JSON responses (recommend `>= 16384` bytes on P4/S3,
    /// `>= 8192` bytes on C3/C5).
    pub fn feed_bytes<'a, F: FnMut(&[u8])>(&mut self, bytes: &[u8], node: &McuNode, engine: &mut McuEngine, ui: StaticUiBundle<'a>, tx_scratch: &mut [u8], emit: &mut F) {
        let mut payload_copy = [0u8; MAX_FRAME_PAYLOAD];
        for &b in bytes {
            let parsed = match self.decoder.push_byte(b) {
                Some(fv) => {
                    let plen = fv.payload.len();
                    payload_copy[..plen].copy_from_slice(fv.payload);
                    Some((fv.kind, fv.flags, fv.stream_id, plen))
                }
                None => None,
            };
            if let Some((kind, _flags, stream_id, plen)) = parsed {
                self.dispatch_frame(kind, stream_id, &payload_copy[..plen], node, engine, ui, tx_scratch, emit);
            }
        }
    }

    /// Pushes one live `/v1/live/ws` JSON telemetry + detection tick to every connected `WsLive`
    /// client (and an SSE keepalive comment to any `Sse` client).
    pub fn push_live_tick<F: FnMut(&[u8])>(&mut self, engine: &McuEngine, scratch: &mut [u8], emit: &mut F) {
        let mut has_ws = false;
        let mut has_sse = false;
        for s in &self.slots {
            if s.mode == StreamMode::WsLive {
                has_ws = true;
            } else if s.mode == StreamMode::Sse {
                has_sse = true;
            }
        }
        if !has_ws && !has_sse {
            return;
        }
        if has_ws && scratch.len() >= 128 {
            // Split scratch: first half JSON, second half RFC 6455 framed WS message.
            let half = scratch.len() / 2;
            let (json_buf, ws_buf) = scratch.split_at_mut(half);
            let json_len = write_live_ws_tick_json(engine, json_buf);
            if let Some(ws_len) = ws::write_server_frame(0x1, &json_buf[..json_len], ws_buf) {
                for s in &self.slots {
                    if s.mode == StreamMode::WsLive {
                        emit_data_chunks(s.stream_id, &ws_buf[..ws_len], false, emit);
                    }
                }
            }
        }
        if has_sse {
            let ping = b": tick\n\n";
            for s in &self.slots {
                if s.mode == StreamMode::Sse {
                    emit_data_chunks(s.stream_id, ping, false, emit);
                }
            }
        }
    }

    /// Pushes one preview JPEG frame to every connected `WsPreview` (as Styx `SPV1` binary WS)
    /// and `Mjpeg` client.
    #[allow(clippy::too_many_arguments)]
    pub fn push_preview_jpeg<F: FnMut(&[u8])>(&mut self, sequence: u64, timestamp_ns: u64, width: u16, height: u16, jpeg: &[u8], scratch: &mut [u8], emit: &mut F) {
        let mut has_ws = false;
        let mut has_mjpeg = false;
        for s in &self.slots {
            if s.mode == StreamMode::WsPreview {
                has_ws = true;
            } else if s.mode == StreamMode::Mjpeg {
                has_mjpeg = true;
            }
        }
        if has_ws && let Some(ws_len) = ws::write_spv1_preview_frame(sequence, timestamp_ns, width, height, jpeg, scratch) {
            for s in &self.slots {
                if s.mode == StreamMode::WsPreview {
                    emit_data_chunks(s.stream_id, &scratch[..ws_len], false, emit);
                }
            }
        }
        if has_mjpeg {
            let mut hdr = [0u8; 96];
            let hlen = write_mjpeg_part_header(jpeg.len(), &mut hdr);
            for s in &self.slots {
                if s.mode == StreamMode::Mjpeg {
                    emit_data_chunks(s.stream_id, &hdr[..hlen], false, emit);
                    emit_data_chunks(s.stream_id, jpeg, false, emit);
                    emit_data_chunks(s.stream_id, b"\r\n", false, emit);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_frame<'a, F: FnMut(&[u8])>(&mut self, kind: u8, stream_id: u16, payload: &[u8], node: &McuNode, engine: &mut McuEngine, ui: StaticUiBundle<'a>, tx_scratch: &mut [u8], emit: &mut F) {
        let mut wire = [0u8; MAX_WIRE_FRAME_LEN];
        match kind {
            KIND_PING => {
                self.pings_replied = self.pings_replied.wrapping_add(1);
                if let Some(n) = encode_frame(KIND_PONG, 0, 0, payload, &mut wire) {
                    emit(&wire[..n]);
                }
            }
            KIND_PONG => {}
            KIND_OPEN => {
                if stream_id != 0 {
                    let _ = self.open_or_find_slot(stream_id, emit);
                }
            }
            KIND_CLOSE => {
                if let Some(idx) = self.find_slot(stream_id) {
                    self.slots[idx].reset();
                }
            }
            KIND_DATA => {
                if stream_id == 0 {
                    return;
                }
                let idx = match self.find_slot(stream_id) {
                    Some(i) => i,
                    None => self.open_or_find_slot(stream_id, emit),
                };
                match self.slots[idx].mode {
                    StreamMode::HttpRx => {
                        let avail = RX_BUF.saturating_sub(self.slots[idx].rx_len);
                        let copy_n = payload.len().min(avail);
                        let start = self.slots[idx].rx_len;
                        self.slots[idx].rx_buf[start..start + copy_n].copy_from_slice(&payload[..copy_n]);
                        self.slots[idx].rx_len += copy_n;

                        if let Some(total_req_len) = http_request_complete_len(&self.slots[idx].rx_buf[..self.slots[idx].rx_len]) {
                            let mut req_copy = [0u8; RX_BUF];
                            req_copy[..total_req_len].copy_from_slice(&self.slots[idx].rx_buf[..total_req_len]);
                            self.serve_http(idx, stream_id, &req_copy[..total_req_len], node, engine, ui, tx_scratch, emit);
                        } else if self.slots[idx].rx_len >= RX_BUF {
                            // Oversized HTTP request -> 413 + close
                            let resp = b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            emit_data_chunks(stream_id, resp, true, emit);
                            self.slots[idx].reset();
                        }
                    }
                    StreamMode::WsLive | StreamMode::WsPreview => {
                        // Inspect client RFC 6455 opcode: handle Close (0x8) and Ping (0x9).
                        if !payload.is_empty() {
                            let opcode = payload[0] & 0x0F;
                            if opcode == 0x8 {
                                if let Some(close_len) = ws::write_server_frame(0x8, &[], tx_scratch) {
                                    emit_data_chunks(stream_id, &tx_scratch[..close_len], true, emit);
                                }
                                self.slots[idx].reset();
                            } else if opcode == 0x9
                                && let Some(pong_len) = ws::write_server_frame(0xA, &[], tx_scratch)
                            {
                                emit_data_chunks(stream_id, &tx_scratch[..pong_len], false, emit);
                            }
                        }
                    }
                    StreamMode::StaticTx | StreamMode::Sse | StreamMode::Mjpeg | StreamMode::Closed => {}
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn serve_http<'a, F: FnMut(&[u8])>(
        &mut self,
        slot_idx: usize,
        stream_id: u16,
        raw_req: &[u8],
        node: &McuNode,
        engine: &mut McuEngine,
        ui: StaticUiBundle<'a>,
        tx_scratch: &mut [u8],
        emit: &mut F,
    ) {
        let Some(req) = parse_http_request(raw_req) else {
            let resp = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            emit_data_chunks(stream_id, resp, true, emit);
            self.slots[slot_idx].reset();
            return;
        };
        self.requests_served = self.requests_served.wrapping_add(1);
        match handle_request(&req, node, engine, ui, tx_scratch) {
            RouteOutcome::Response(n) => {
                emit_data_chunks(stream_id, &tx_scratch[..n], true, emit);
                self.slots[slot_idx].reset();
            }
            RouteOutcome::StaticAsset { asset, head_only } => {
                let hdr_len = write_static_asset_headers(asset, tx_scratch);
                if head_only || asset.body.is_empty() {
                    emit_data_chunks(stream_id, &tx_scratch[..hdr_len], true, emit);
                    self.slots[slot_idx].reset();
                } else if self.static_tx_budget == usize::MAX || asset.body.len() <= self.static_tx_budget {
                    emit_data_chunks(stream_id, &tx_scratch[..hdr_len], false, emit);
                    emit_data_chunks(stream_id, asset.body, true, emit);
                    self.slots[slot_idx].reset();
                } else if let Some(asset_idx) = ui.index_of(asset) {
                    emit_data_chunks(stream_id, &tx_scratch[..hdr_len], false, emit);
                    let first = asset.body.len().min(self.static_tx_budget);
                    emit_data_chunks(stream_id, &asset.body[..first], false, emit);
                    self.slots[slot_idx].mode = StreamMode::StaticTx;
                    self.slots[slot_idx].rx_len = 0;
                    self.slots[slot_idx].asset_index = asset_idx;
                    self.slots[slot_idx].asset_offset = first;
                } else {
                    emit_data_chunks(stream_id, &tx_scratch[..hdr_len], false, emit);
                    emit_data_chunks(stream_id, asset.body, true, emit);
                    self.slots[slot_idx].reset();
                }
            }
            RouteOutcome::WebSocketLive { upgrade_len } => {
                emit_data_chunks(stream_id, &tx_scratch[..upgrade_len], false, emit);
                self.slots[slot_idx].mode = StreamMode::WsLive;
                self.slots[slot_idx].rx_len = 0;
                // Push an immediate first live tick so the UI hydrates without waiting.
                let half = tx_scratch.len() / 2;
                let (json_buf, ws_buf) = tx_scratch.split_at_mut(half);
                let json_len = write_live_ws_tick_json(engine, json_buf);
                if let Some(ws_len) = ws::write_server_frame(0x1, &json_buf[..json_len], ws_buf) {
                    emit_data_chunks(stream_id, &ws_buf[..ws_len], false, emit);
                }
            }
            RouteOutcome::WebSocketPreview { upgrade_len } => {
                emit_data_chunks(stream_id, &tx_scratch[..upgrade_len], false, emit);
                self.slots[slot_idx].mode = StreamMode::WsPreview;
                self.slots[slot_idx].rx_len = 0;
            }
            RouteOutcome::SseEvents => {
                emit_data_chunks(stream_id, SSE_HEADERS, false, emit);
                self.slots[slot_idx].mode = StreamMode::Sse;
                self.slots[slot_idx].rx_len = 0;
            }
            RouteOutcome::MjpegStream => {
                emit_data_chunks(stream_id, MJPEG_HEADERS, false, emit);
                self.slots[slot_idx].mode = StreamMode::Mjpeg;
                self.slots[slot_idx].rx_len = 0;
            }
        }
    }

    fn find_slot(&self, stream_id: u16) -> Option<usize> {
        for (i, s) in self.slots.iter().enumerate() {
            if s.mode != StreamMode::Closed && s.stream_id == stream_id {
                return Some(i);
            }
        }
        None
    }

    fn open_or_find_slot<F: FnMut(&[u8])>(&mut self, stream_id: u16, emit: &mut F) -> usize {
        if let Some(i) = self.find_slot(stream_id) {
            return i;
        }
        self.tick_seq = self.tick_seq.wrapping_add(1);
        for (i, s) in self.slots.iter_mut().enumerate() {
            if s.mode == StreamMode::Closed {
                s.stream_id = stream_id;
                s.mode = StreamMode::HttpRx;
                s.rx_len = 0;
                s.age = self.tick_seq;
                return i;
            }
        }
        // Evict oldest HTTP slot first (preferring not to evict live WebSockets).
        let mut victim = 0usize;
        let mut best_score = u32::MAX;
        for (i, s) in self.slots.iter().enumerate() {
            let penalty = if s.mode == StreamMode::HttpRx { 0 } else { 0x8000_0000 };
            let score = penalty | (s.age & 0x7FFF_FFFF);
            if score < best_score {
                best_score = score;
                victim = i;
            }
        }
        let evicted_id = self.slots[victim].stream_id;
        if evicted_id != 0 {
            let mut wire = [0u8; FRAME_HEADER_LEN + FRAME_TRAILER_LEN];
            if let Some(n) = encode_frame(KIND_CLOSE, 0, evicted_id, &[], &mut wire) {
                emit(&wire[..n]);
            }
        }
        self.slots[victim].stream_id = stream_id;
        self.slots[victim].mode = StreamMode::HttpRx;
        self.slots[victim].rx_len = 0;
        self.slots[victim].age = self.tick_seq;
        victim
    }
}

impl<const MAX_STREAMS: usize, const RX_BUF: usize> Default for TunnelServer<MAX_STREAMS, RX_BUF> {
    fn default() -> Self {
        Self::new()
    }
}

/// Checks whether `raw` contains a complete HTTP/1.1 request head (`\r\n\r\n`) plus the full
/// `Content-Length` body (defaulting to 0 when absent), returning the exact request length.
fn http_request_complete_len(raw: &[u8]) -> Option<usize> {
    let head_end = find_crlfcrlf(raw)?;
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
    if raw.len() >= total { Some(total) } else { None }
}

fn find_crlfcrlf(haystack: &[u8]) -> Option<usize> {
    if haystack.len() < 4 {
        return None;
    }
    let mut i = 0;
    while i + 4 <= haystack.len() {
        if &haystack[i..i + 4] == b"\r\n\r\n" {
            return Some(i);
        }
        i += 1;
    }
    None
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

/// Zero-allocation `#![no_std]` `HMCU` v1 byte-stream frame splitter for multiplexed links.
///
/// Tracks `HMCU` v1 frame boundaries on a shared byte stream (e.g. UART / USB-Serial-JTAG shared
/// with another binary or ASCII protocol) so payload bytes inside an `HMCU` frame never falsely
/// trigger out-of-band commands, corrupt headers are discarded immediately, and stalled partial
/// frames expire cleanly after a caller-chosen timeout.
pub struct FrameSplitter<const BUF: usize = 4096> {
    win: [u8; 4],
    in_frame: bool,
    hdr_pos: usize,
    frame_start_len: usize,
    last_rx_us: u64,
    len_lo: u8,
    rem_after_hdr: usize,
    rx_buf: [u8; BUF],
    rx_len: usize,
}

impl<const BUF: usize> Default for FrameSplitter<BUF> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const BUF: usize> FrameSplitter<BUF> {
    /// Creates an empty splitter with no pending frame bytes.
    #[inline]
    pub const fn new() -> Self {
        Self {
            win: [0; 4],
            in_frame: false,
            hdr_pos: 0,
            frame_start_len: 0,
            last_rx_us: 0,
            len_lo: 0,
            rem_after_hdr: 0,
            rx_buf: [0; BUF],
            rx_len: 0,
        }
    }

    /// Number of buffered `HMCU` bytes awaiting extraction.
    #[inline]
    pub const fn len(&self) -> usize {
        self.rx_len
    }

    /// Returns `true` when no `HMCU` bytes are buffered.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.rx_len == 0
    }

    /// Clears all buffered bytes and resets framing state.
    #[inline]
    pub fn clear(&mut self) {
        self.win = [0; 4];
        self.in_frame = false;
        self.hdr_pos = 0;
        self.frame_start_len = 0;
        self.len_lo = 0;
        self.rem_after_hdr = 0;
        self.rx_len = 0;
    }

    /// Aborts any stalled partial `HMCU` frame if no byte arrived for more than `timeout_us`,
    /// truncating the partial tail back to the last complete frame boundary so a dropped byte
    /// never wedges subsequent requests.
    #[inline]
    pub fn expire_stale_partial(&mut self, now_us: u64, timeout_us: u64) {
        if self.in_frame && now_us.saturating_sub(self.last_rx_us) > timeout_us {
            core::hint::cold_path();
            self.rx_len = self.frame_start_len.min(self.rx_len);
            self.in_frame = false;
            self.hdr_pos = 0;
            self.rem_after_hdr = 0;
            self.win = [0; 4];
        }
    }

    #[inline]
    fn push_raw(&mut self, b: u8) -> bool {
        if self.rx_len < BUF {
            self.rx_buf[self.rx_len] = b;
            self.rx_len += 1;
            true
        } else {
            core::hint::cold_path();
            false
        }
    }

    /// Consumes one incoming stream byte. Returns `true` if the byte belongs to an `HMCU` v1
    /// frame (so the caller should not feed it to another protocol on the same link).
    #[inline]
    pub fn push_byte(&mut self, b: u8, now_us: u64) -> bool {
        if self.in_frame {
            self.last_rx_us = now_us;
            if !self.push_raw(b) {
                // Buffer full mid-frame: drop the incomplete tail so prior complete frames stay intact.
                self.rx_len = self.frame_start_len.min(self.rx_len);
                self.in_frame = false;
                self.hdr_pos = 0;
                self.rem_after_hdr = 0;
                return true;
            }
            if self.hdr_pos < FRAME_HEADER_LEN {
                if self.hdr_pos == 8 {
                    self.len_lo = b;
                } else if self.hdr_pos == 9 {
                    let plen = usize::from(u16::from_le_bytes([self.len_lo, b]));
                    if plen > MAX_FRAME_PAYLOAD {
                        core::hint::cold_path();
                        self.rx_len = self.frame_start_len.min(self.rx_len);
                        self.in_frame = false;
                        self.hdr_pos = 0;
                        self.rem_after_hdr = 0;
                        return true;
                    }
                    self.rem_after_hdr = plen + FRAME_TRAILER_LEN;
                }
                self.hdr_pos += 1;
            } else if self.rem_after_hdr > 0 {
                self.rem_after_hdr -= 1;
                if self.rem_after_hdr == 0 {
                    self.in_frame = false;
                    self.hdr_pos = 0;
                }
            } else {
                self.in_frame = false;
                self.hdr_pos = 0;
            }
            return true;
        }

        self.win[0] = self.win[1];
        self.win[1] = self.win[2];
        self.win[2] = self.win[3];
        self.win[3] = b;
        if self.win == FRAME_MAGIC {
            self.frame_start_len = self.rx_len;
            self.last_rx_us = now_us;
            if self.rx_len + 4 <= BUF {
                self.rx_buf[self.rx_len..self.rx_len + 4].copy_from_slice(&FRAME_MAGIC);
                self.rx_len += 4;
                self.in_frame = true;
                self.hdr_pos = 4;
                self.rem_after_hdr = 0;
            }
            self.win = [0; 4];
            return true;
        }
        false
    }

    /// Returns `true` when at least one complete (or resync-pending) `HMCU` v1 frame is buffered.
    #[inline]
    pub fn has_complete_frame(&self) -> bool {
        if self.rx_len < FRAME_HEADER_LEN {
            return false;
        }
        if self.rx_buf[..4] != FRAME_MAGIC {
            return true;
        }
        let plen = usize::from(u16::from_le_bytes([self.rx_buf[8], self.rx_buf[9]]));
        if plen > MAX_FRAME_PAYLOAD {
            return true;
        }
        let frame_len = FRAME_HEADER_LEN + plen + FRAME_TRAILER_LEN;
        self.rx_len >= frame_len
    }

    /// Extracts at most one complete `HMCU` v1 frame into `dst`, returning its byte length.
    ///
    /// Extracting one frame per tick prevents bursty HTTP clients from stacking multiple large
    /// responses inside a single real-time control or vision iteration.
    pub fn take_one_frame(&mut self, dst: &mut [u8]) -> Option<usize> {
        while self.rx_len >= FRAME_HEADER_LEN {
            if self.rx_buf[..4] != FRAME_MAGIC {
                if let Some(pos) = self.rx_buf[..self.rx_len]
                    .windows(4)
                    .position(|w| w == FRAME_MAGIC)
                {
                    let rem = self.rx_len - pos;
                    self.rx_buf.copy_within(pos..self.rx_len, 0);
                    self.rx_len = rem;
                    self.frame_start_len = self.frame_start_len.saturating_sub(pos);
                    continue;
                }
                self.rx_len = 0;
                self.frame_start_len = 0;
                return None;
            }
            let plen = usize::from(u16::from_le_bytes([self.rx_buf[8], self.rx_buf[9]]));
            if plen > MAX_FRAME_PAYLOAD {
                let rem = self.rx_len - 4;
                self.rx_buf.copy_within(4..self.rx_len, 0);
                self.rx_len = rem;
                self.frame_start_len = self.frame_start_len.saturating_sub(4);
                continue;
            }
            let frame_len = FRAME_HEADER_LEN + plen + FRAME_TRAILER_LEN;
            if self.rx_len < frame_len {
                return None;
            }
            if frame_len > dst.len() {
                core::hint::cold_path();
                // Drop oversized frame cleanly instead of wedging the queue.
                let rem = self.rx_len - frame_len;
                self.rx_buf.copy_within(frame_len..self.rx_len, 0);
                self.rx_len = rem;
                self.frame_start_len = self.frame_start_len.saturating_sub(frame_len);
                continue;
            }
            dst[..frame_len].copy_from_slice(&self.rx_buf[..frame_len]);
            let rem = self.rx_len - frame_len;
            if rem == 0 {
                self.rx_len = 0;
                self.frame_start_len = 0;
            } else {
                self.rx_buf.copy_within(frame_len..self.rx_len, 0);
                self.rx_len = rem;
                self.frame_start_len = self.frame_start_len.saturating_sub(frame_len);
            }
            return Some(frame_len);
        }
        None
    }
}
