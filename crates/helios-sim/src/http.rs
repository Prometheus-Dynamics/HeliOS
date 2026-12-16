use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::{ConfigPatch, ExternalFrame, Pose6D, SimMotion, SimState};

const MAX_HTTP_BODY: usize = 8 * 1024 * 1024;

pub fn serve_http(listener: TcpListener, state: Arc<Mutex<SimState>>) {
    let _ = listener.set_nonblocking(true);
    loop {
        if state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop
            .load(Ordering::Relaxed)
        {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let st = Arc::clone(&state);
                std::thread::spawn(move || handle_client(stream, &st));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn handle_client(stream: TcpStream, state: &Mutex<SimState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path_full = parts.next().unwrap_or("/");
    let path = path_full.split('?').next().unwrap_or(path_full);

    let mut content_len: usize = 0;
    let mut content_type = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_ascii_lowercase();
            }
        }
    }

    if content_len > MAX_HTTP_BODY {
        write_json(writer, 413, &json!({ "error": "payload too large" }));
        return;
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body).is_err() {
        write_json(writer, 400, &json!({ "error": "incomplete body" }));
        return;
    }

    if method.eq_ignore_ascii_case("OPTIONS") {
        write_json(writer, 200, &json!({ "ok": true }));
        return;
    }

    match (method, path) {
        ("GET", "/v1/sim/status") | ("GET", "/v1/health") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            write_json(writer, 200, &status_json(&guard));
        }
        ("POST", "/v1/sim/config") => {
            let patch: ConfigPatch = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(err) => {
                    write_json(writer, 400, &json!({ "error": err.to_string() }));
                    return;
                }
            };
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let size_changed = guard.apply_patch(patch);
            let mut out = status_json(&guard);
            if let Some(obj) = out.as_object_mut() {
                obj.insert("size_changed".to_owned(), json!(size_changed));
            }
            write_json(writer, 200, &out);
        }
        ("POST", "/v1/sim/pose") => {
            let val: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(err) => {
                    write_json(writer, 400, &json!({ "error": err.to_string() }));
                    return;
                }
            };
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rp) = val.get("robot_pose").and_then(Pose6D::from_value) {
                guard.config.robot_pose = rp;
                if val.get("keep_motion").and_then(Value::as_bool) != Some(true) {
                    guard.config.motion = SimMotion::PoseDriven;
                }
            } else if val.get("x").is_some()
                && let Some(rp) = Pose6D::from_value(&val)
            {
                guard.config.robot_pose = rp;
                guard.config.motion = SimMotion::PoseDriven;
            }
            if let Some(cp) = val.get("camera_pose").and_then(Pose6D::from_value) {
                guard.config.camera_pose = cp;
                guard.sync_calibrations();
            }
            guard.controls_seq += 1;
            write_json(writer, 200, &status_json(&guard));
        }
        ("POST", "/v1/sim/frame") => match decode_external_frame(&body, &content_type) {
            Ok((width, height, rgb)) => {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.external_frame = Some(ExternalFrame {
                    width,
                    height,
                    rgb,
                    updated: Instant::now(),
                });
                write_json(
                    writer,
                    200,
                    &json!({ "ok": true, "width": width, "height": height }),
                );
            }
            Err(err) => write_json(writer, 400, &json!({ "error": err })),
        },
        ("POST", "/v1/sim/stop") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop.store(true, Ordering::Release);
            write_json(writer, 200, &json!({ "ok": true, "stopping": true }));
        }
        _ => {
            write_json(writer, 404, &json!({ "error": "not found" }));
        }
    }
}

pub fn status_json(state: &SimState) -> Value {
    json!({
        "name": state.config.name,
        "serial": state.config.serial,
        "pid": std::process::id(),
        "orion_addr": state.orion_addr,
        "http_url": state.http_url,
        "sim_url": state.sim_url,
        "fps_actual": (state.fps_actual * 10.0).round() / 10.0,
        "frame_count": state.frame_count,
        "controls_seq": state.controls_seq,
        "config": state.config,
        "pose": {
            "robot": state.config.robot_pose,
            "camera": state.config.camera_pose,
        },
        "led_ring": state.led_ring,
        "children": state.children,
    })
}

fn write_json(mut stream: TcpStream, code: u16, body: &Value) {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}

pub fn decode_external_frame(
    body: &[u8],
    content_type: &str,
) -> Result<(u32, u32, Vec<u8>), String> {
    if body.len() >= 2 && body[0] == 0xFF && body[1] == 0xD8 {
        return decode_jpeg(body);
    }
    if content_type.contains("json") || body.first() == Some(&b'{') {
        let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if let Some(b64) = v
            .get("data_base64")
            .or_else(|| v.get("jpeg_base64"))
            .or_else(|| v.get("data"))
            .and_then(Value::as_str)
        {
            let clean = b64.split_once(',').map_or(b64, |(_, rhs)| rhs);
            let raw = decode_base64(clean)?;
            if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xD8 {
                return decode_jpeg(&raw);
            }
            let w = v.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
            let h = v.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
            if w > 0 && h > 0 {
                return raw_pixels_to_rgb(w, h, &raw);
            }
        }
        return Err("unsupported JSON frame payload".to_owned());
    }
    Err("expected JPEG bytes or JSON frame payload".to_owned())
}

fn decode_jpeg(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    let pixels = decoder
        .decode()
        .map_err(|e| format!("jpeg decode: {e:?}"))?;
    let info = decoder
        .info()
        .ok_or_else(|| "missing jpeg info".to_owned())?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    raw_pixels_to_rgb(w, h, &pixels)
}

fn raw_pixels_to_rgb(w: u32, h: u32, raw: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let px = (w as usize).saturating_mul(h as usize);
    if px == 0 {
        return Err("zero frame dimensions".to_owned());
    }
    if raw.len() == px * 3 {
        return Ok((w, h, raw.to_vec()));
    }
    if raw.len() == px * 4 {
        let mut out = Vec::with_capacity(px * 3);
        for c in raw.as_chunks::<4>().0 {
            out.extend_from_slice(&c[..3]);
        }
        return Ok((w, h, out));
    }
    if raw.len() == px {
        let mut out = Vec::with_capacity(px * 3);
        for &g in raw {
            out.extend_from_slice(&[g, g, g]);
        }
        return Ok((w, h, out));
    }
    Err(format!(
        "unexpected raw pixel byte count {} for {}x{}",
        raw.len(),
        w,
        h
    ))
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("invalid base64 byte".to_owned()),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}
