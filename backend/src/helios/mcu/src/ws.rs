//! Zero-allocation `#![no_std]` RFC 6455 WebSocket handshake (`Sec-WebSocket-Accept`)
//! and frame encoding (for `/v1/live/ws` and `/v1/cameras/{id}/preview/ws`).

use crate::json::BufWriter;

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Computes the 28-byte Base64 `Sec-WebSocket-Accept` header value for a client's
/// `Sec-WebSocket-Key` using pure-integer `#![no_std]` SHA-1.
pub fn compute_accept_key(client_key: &str) -> [u8; 28] {
    let mut sha = Sha1::new();
    sha.update(client_key.trim().as_bytes());
    sha.update(WS_GUID);
    let digest = sha.finalize();
    base64_encode_20(&digest)
}

/// Writes an HTTP `101 Switching Protocols` WebSocket upgrade response into `out`.
pub fn write_upgrade_response(client_key: &str, out: &mut [u8]) -> usize {
    let accept = compute_accept_key(client_key);
    let mut w = BufWriter::new(out);
    w.push_bytes(b"HTTP/1.1 101 Switching Protocols\r\n");
    w.push_bytes(b"Upgrade: websocket\r\n");
    w.push_bytes(b"Connection: Upgrade\r\n");
    w.push_bytes(b"Sec-WebSocket-Accept: ");
    w.push_bytes(&accept);
    w.push_bytes(b"\r\n\r\n");
    w.len()
}

/// Writes an unmasked server->client RFC 6455 WebSocket frame (`opcode = 0x1` text, `0x2` binary,
/// `0xA` pong) into `out`. Returns the total frame byte count, or `None` if `out` is too small.
pub fn write_server_frame(opcode: u8, payload: &[u8], out: &mut [u8]) -> Option<usize> {
    let len = payload.len();
    let hdr_len = if len <= 125 {
        2
    } else if len <= 65_535 {
        4
    } else {
        10
    };
    if out.len() < hdr_len + len {
        return None;
    }
    out[0] = 0x80 | (opcode & 0x0F);
    if len <= 125 {
        out[1] = len as u8;
    } else if len <= 65_535 {
        out[1] = 126;
        let be = (len as u16).to_be_bytes();
        out[2] = be[0];
        out[3] = be[1];
    } else {
        out[1] = 127;
        let be = (len as u64).to_be_bytes();
        out[2..10].copy_from_slice(&be);
    }
    out[hdr_len..hdr_len + len].copy_from_slice(payload);
    Some(hdr_len + len)
}

/// Writes an unmasked server->client RFC 6455 binary WebSocket frame carrying a Styx `SPV1`
/// 32-byte little-endian preview header followed immediately by `jpeg` bytes (matching
/// `styx::preview::ws_message` and HeliOS UI `preview-socket.ts`).
pub fn write_spv1_preview_frame(sequence: u64, timestamp_ns: u64, width: u16, height: u16, jpeg: &[u8], out: &mut [u8]) -> Option<usize> {
    let payload_len = 32usize.checked_add(jpeg.len())?;
    let ws_hdr_len = if payload_len <= 125 {
        2
    } else if payload_len <= 65_535 {
        4
    } else {
        10
    };
    if out.len() < ws_hdr_len + payload_len {
        return None;
    }
    out[0] = 0x82; // FIN + binary frame
    if payload_len <= 125 {
        out[1] = payload_len as u8;
    } else if payload_len <= 65_535 {
        out[1] = 126;
        let be = (payload_len as u16).to_be_bytes();
        out[2] = be[0];
        out[3] = be[1];
    } else {
        out[1] = 127;
        let be = (payload_len as u64).to_be_bytes();
        out[2..10].copy_from_slice(&be);
    }
    let p = &mut out[ws_hdr_len..ws_hdr_len + payload_len];
    p[0..4].copy_from_slice(b"SPV1");
    p[4..6].copy_from_slice(&32u16.to_le_bytes());
    p[6..8].copy_from_slice(&0u16.to_le_bytes());
    p[8..16].copy_from_slice(&sequence.to_le_bytes());
    p[16..24].copy_from_slice(&timestamp_ns.to_le_bytes());
    p[24..26].copy_from_slice(&width.to_le_bytes());
    p[26..28].copy_from_slice(&height.to_le_bytes());
    p[28..32].copy_from_slice(&(jpeg.len() as u32).to_le_bytes());
    p[32..].copy_from_slice(jpeg);
    Some(ws_hdr_len + payload_len)
}

/// Minimal pure-integer SHA-1 (FIPS 180-4) strictly for RFC 6455 WebSocket handshakes.
struct Sha1 {
    h: [u32; 5],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Sha1 {
    const fn new() -> Self {
        Self { h: [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0], block: [0u8; 64], block_len: 0, total_bytes: 0 }
    }

    fn update(&mut self, data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        let mut idx = 0usize;
        while idx < data.len() {
            let take = (64 - self.block_len).min(data.len() - idx);
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[idx..idx + take]);
            self.block_len += take;
            idx += take;
            if self.block_len == 64 {
                self.compress();
                self.block_len = 0;
            }
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            self.compress();
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&total_bits.to_be_bytes());
        self.compress();

        let mut out = [0u8; 20];
        for (i, &word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self) {
        let mut w = [0u32; 80];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *slot = u32::from_be_bytes([self.block[off], self.block[off + 1], self.block[off + 2], self.block[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }
}

fn base64_encode_20(input: &[u8; 20]) -> [u8; 28] {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = [b'='; 28];
    let mut in_i = 0usize;
    let mut out_i = 0usize;
    while in_i < 18 {
        let n = (u32::from(input[in_i]) << 16) | (u32::from(input[in_i + 1]) << 8) | u32::from(input[in_i + 2]);
        out[out_i] = TABLE[((n >> 18) & 0x3F) as usize];
        out[out_i + 1] = TABLE[((n >> 12) & 0x3F) as usize];
        out[out_i + 2] = TABLE[((n >> 6) & 0x3F) as usize];
        out[out_i + 3] = TABLE[(n & 0x3F) as usize];
        in_i += 3;
        out_i += 4;
    }
    let n = (u32::from(input[18]) << 16) | (u32::from(input[19]) << 8);
    out[24] = TABLE[((n >> 18) & 0x3F) as usize];
    out[25] = TABLE[((n >> 12) & 0x3F) as usize];
    out[26] = TABLE[((n >> 6) & 0x3F) as usize];
    out[27] = b'=';
    out
}
