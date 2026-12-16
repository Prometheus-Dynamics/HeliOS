//! cscore's `CvSource` (a raw source PhotonVision puts frames into) and `MjpegServer` (an HTTP
//! server streaming a source as `multipart/x-mixed-replace` JPEG, cscore's protocol: `/stream.mjpg`,
//! `/?action=stream`, `/?action=snapshot`).
//!
//! Nothing is copied or encoded for a stream nobody watches: `putFrame` keeps the frame only
//! while a client is connected, and each new frame is encoded once, by the first client that
//! wants it, for every client.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::convert::Jpeg;
use super::rawframe::BGR;
use super::{LOG_ERROR, LOG_INFO, LOG_WARNING, VideoMode, log};
use crate::draw::{Call, apply};

const BOUNDARY: &str = "boundarydonotcross";

/// cscore's default JPEG quality for a server with `compression` -1.
const DEFAULT_COMPRESSION: i32 = 80;

/// How long a notice shows.
const NOTICE: Duration = Duration::from_secs(10);

static TOLD: Mutex<Option<(Instant, Duration, Vec<String>)>> = Mutex::new(None);

/// Writes `lines` over every streamed picture for a while: PhotonVision's page has no place of its own for what the
/// board refuses. The pictures it looks for targets in are not these.
pub fn tell(lines: Vec<String>) {
    tell_for(lines, NOTICE);
}

/// [`tell`], for `long`.
pub fn tell_for(lines: Vec<String>, long: Duration) {
    *TOLD.lock().unwrap() = Some((Instant::now(), long, lines));
}

/// What there is to tell now.
fn told() -> Option<Vec<String>> {
    let mut told = TOLD.lock().unwrap();
    if told.as_ref().is_some_and(|(since, long, _)| since.elapsed() > *long) {
        *told = None;
    }
    told.as_ref().map(|(_, _, lines)| lines.clone())
}

/// `lines` on a dark band over the top of a picture `width` wide, as large as fits.
fn notice(width: usize, lines: &[String]) -> Vec<Call> {
    let longest = lines.iter().map(String::len).max().unwrap_or(0).max(1);
    // A letter of Hershey's is about 20 wide and 21 high, at scale 1.
    let scale = (width as f64 / (longest as f64 * 20.0)).min(1.0);
    let line = 34.0 * scale;
    let band = Call::Rectangle {
        p1: (0.0, 0.0),
        p2: (width as f64, line * (lines.len() as f64 + 0.4)),
        color: [32.0, 32.0, 32.0, 0.0],
        thickness: -1,
    };
    let texts = lines.iter().enumerate().map(|(i, text)| Call::Text {
        text: text.clone(),
        org: (10.0 * scale, line * (i as f64 + 0.9)),
        font: 0,
        scale,
        color: [0.0, 220.0, 255.0, 0.0],
        thickness: if scale > 0.6 { 2 } else { 1 },
    });
    std::iter::once(band).chain(texts).collect()
}

/// Draws `calls` on a BGR picture.
fn write_over(data: &mut [u8], width: usize, height: usize, stride: usize, calls: &[Call]) {
    if width == 0 || height == 0 || stride < width * 3 || data.len() < stride * (height - 1) + width * 3 {
        return;
    }
    for call in calls {
        let _ = apply(call, data, height, width, CV_8UC3, stride);
    }
}

/// OpenCV's type of a BGR picture.
const CV_8UC3: i32 = 16;

/// A picture put for the stream.
#[derive(Default)]
pub struct Picture {
    pub data: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub pixel_format: i32,
    /// What is drawn on it, for a grey picture streamed in colour.
    pub drawing: Option<Vec<Call>>,
}

#[derive(Default)]
struct Latest {
    /// The newest picture, until it is encoded.
    picture: Option<Picture>,
    /// Its number; 0 for none. Stays when it is taken to be encoded.
    put: u64,
    /// The last number given.
    seq: u64,
    /// A picture done with: its memory is for the next.
    spare: Option<Picture>,
}

struct Encoded {
    seq: u64,
    bytes: Arc<Vec<u8>>,
    jpeg: Jpeg,
}

/// A `CvSource`.
pub struct RawSource {
    pub name: String,
    pub is_cv: bool,
    pub mode: Mutex<VideoMode>,
    latest: Mutex<Latest>,
    fresh: Condvar,
    watchers: AtomicUsize,
    encoded: Mutex<Encoded>,
}

impl RawSource {
    pub fn new(name: String, is_cv: bool, mode: VideoMode) -> Self {
        RawSource {
            name,
            is_cv,
            mode: Mutex::new(mode),
            latest: Mutex::default(),
            fresh: Condvar::new(),
            watchers: AtomicUsize::new(0),
            encoded: Mutex::new(Encoded { seq: 0, bytes: Arc::new(Vec::new()), jpeg: Jpeg::new() }),
        }
    }

    /// Whether a stream client is watching (and a put frame is kept).
    pub fn watched(&self) -> bool {
        self.watchers.load(Ordering::Acquire) > 0
    }

    /// `putRawSourceFrameData`: `fill` writes the picture, and is called only while someone watches.
    pub fn put(&self, fill: impl FnOnce(&mut Picture)) {
        let mut l = self.latest.lock().unwrap();
        l.seq += 1;
        let seq = l.seq;
        // The last picture, if nobody encoded it, is not to be any more.
        l.put = 0;
        let last = l.picture.take();
        l.spare = l.spare.take().or(last);
        if !self.watched() {
            return;
        }
        let mut picture = l.spare.take().unwrap_or_default();
        drop(l);
        fill(&mut picture);
        let mut l = self.latest.lock().unwrap();
        l.picture = Some(picture);
        l.put = seq;
        drop(l);
        self.fresh.notify_all();
    }

    /// The newest frame after `after` as JPEG at `quality`, waiting up to `wait`.
    fn jpeg_after(&self, mut after: u64, quality: u8, wait: Duration) -> Option<(u64, Arc<Vec<u8>>)> {
        loop {
            let mut l = self.latest.lock().unwrap();
            while l.put <= after {
                let (next, timeout) = self.fresh.wait_timeout(l, wait).unwrap();
                l = next;
                if timeout.timed_out() {
                    return None;
                }
            }
            drop(l);
            // One client encodes it, and whoever else waits for it here has it then. Frames are put meanwhile.
            let mut e = self.encoded.lock().unwrap();
            let mut l = self.latest.lock().unwrap();
            let (put, taken) = (l.put, l.picture.take());
            drop(l);
            if let Some(mut picture) = taken {
                let mut out = Vec::with_capacity(e.bytes.len() + e.bytes.len() / 8);
                let made = encode(&mut picture, &mut e.jpeg, quality, &mut out);
                self.latest.lock().unwrap().spare = Some(picture);
                if let Err(why) = made {
                    log(LOG_ERROR, &format!("{}: {why}", self.name));
                    out.clear();
                }
                (e.seq, e.bytes) = (put, Arc::new(out));
            }
            if e.seq > after {
                if !e.bytes.is_empty() {
                    return Some((e.seq, e.bytes.clone()));
                }
                after = e.seq;
            }
        }
    }
}

/// `picture` with what there is to tell, as JPEG.
fn encode(picture: &mut Picture, jpeg: &mut Jpeg, quality: u8, out: &mut Vec<u8>) -> Result<(), String> {
    let Picture { data, width, height, stride, pixel_format, drawing } = picture;
    let notice = told().map(|lines| notice(*width, &lines)).unwrap_or_default();
    if let Some(drawing) = drawing {
        drawing.extend(notice);
        return jpeg.encode_drawn(data, *width, *height, drawing, quality, out);
    }
    if *pixel_format == BGR {
        write_over(data, *width, *height, *stride, &notice);
    }
    jpeg.encode(data, *width, *height, *stride, *pixel_format, quality, out)
}

/// An `MjpegServer`.
pub struct Server {
    pub name: String,
    pub address: String,
    pub port: i32,
    pub source: Mutex<Option<Arc<RawSource>>>,
    pub compression: AtomicI32,
    pub default_compression: AtomicI32,
    stop: AtomicBool,
}

impl Server {
    /// Binds `address:port` (all interfaces for an empty address) and serves until released.
    pub fn start(name: String, address: String, port: i32) -> Arc<Server> {
        let server = Arc::new(Server {
            name,
            address,
            port,
            source: Mutex::new(None),
            compression: AtomicI32::new(-1),
            default_compression: AtomicI32::new(DEFAULT_COMPRESSION),
            stop: AtomicBool::new(false),
        });
        let host = if server.address.is_empty() { "0.0.0.0" } else { server.address.as_str() };
        match TcpListener::bind((host, server.port as u16)) {
            Ok(listener) => {
                log(LOG_INFO, &format!("{}: serving MJPEG on {host}:{}", server.name, server.port));
                let s = server.clone();
                let _ = listener.set_nonblocking(true);
                thread::Builder::new()
                    .name(format!("mjpeg-{}", server.port))
                    .spawn(move || s.accept(listener))
                    .ok();
            }
            Err(e) => log(LOG_ERROR, &format!("{}: cannot listen on {host}:{}: {e}", server.name, server.port)),
        }
        server
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn accept(self: Arc<Self>, listener: TcpListener) {
        while !self.stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let s = self.clone();
                    let _ = stream.set_nonblocking(false);
                    thread::Builder::new().name(format!("mjpeg-{}-client", self.port)).spawn(move || s.client(stream)).ok();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(100)),
                Err(e) => {
                    log(LOG_WARNING, &format!("{}: accept: {e}", self.name));
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    fn quality(&self) -> u8 {
        let c = self.compression.load(Ordering::Relaxed);
        let c = if c < 0 { self.default_compression.load(Ordering::Relaxed) } else { c };
        c.clamp(1, 100) as u8
    }

    fn client(&self, mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut request = String::new();
        {
            let mut reader = BufReader::new(&stream);
            if reader.read_line(&mut request).is_err() {
                return;
            }
            // The headers, read and ignored.
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
        }
        let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
        let stream_kind = if path.starts_with("/stream.mjpg") || path.contains("action=stream") {
            Some(true)
        } else if path.contains("action=snapshot") || path.starts_with("/snapshot") {
            Some(false)
        } else {
            None
        };
        let Some(streaming) = stream_kind else {
            let body = "<html><body><img src=\"/stream.mjpg\"></body></html>";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.flush();
            return;
        };
        let Some(source) = self.source.lock().unwrap().clone() else {
            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\nno source\r\n");
            let _ = stream.flush();
            return;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_nodelay(true);
        source.watchers.fetch_add(1, Ordering::AcqRel);
        let _guard = Watching(&source);
        let head = if streaming {
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nServer: CameraServer/1.0\r\nCache-Control: no-store, no-cache, must-revalidate, pre-check=0, post-check=0, max-age=0\r\nPragma: no-cache\r\nAccess-Control-Allow-Origin: *\r\nCross-Origin-Resource-Policy: cross-origin\r\nContent-Type: multipart/x-mixed-replace; boundary={BOUNDARY}\r\n\r\n"
            )
        } else {
            String::new()
        };
        if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
            return;
        }
        let mut last = 0;
        while !self.stop.load(Ordering::Acquire) {
            let Some((seq, jpeg)) = source.jpeg_after(last, self.quality(), Duration::from_secs(1)) else {
                continue;
            };
            last = seq;
            let part = part_header(streaming, jpeg.len());
            if stream.write_all(part.as_bytes()).is_err() || stream.write_all(&jpeg).is_err() {
                return;
            }
            if !streaming {
                let _ = stream.flush();
                return;
            }
            if stream.write_all(b"\r\n").is_err() || stream.flush().is_err() {
                return;
            }
        }
    }
}

/// Headers for a single multipart MJPEG frame or HTTP JPEG snapshot.
///
/// WebKitGTK 4.1 creates a fresh per-part `ResourceResponse` on `multipart/x-mixed-replace`
/// chunks without copying the outer HTTP response's CORS headers, so cross-port `<img crossorigin="anonymous">`
/// elements require `Access-Control-Allow-Origin` and `Cross-Origin-Resource-Policy` on each part.
fn part_header(streaming: bool, jpeg_len: usize) -> String {
    if streaming {
        format!(
            "--{BOUNDARY}\r\nAccess-Control-Allow-Origin: *\r\nCross-Origin-Resource-Policy: cross-origin\r\nContent-Type: image/jpeg\r\nContent-Length: {jpeg_len}\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nCross-Origin-Resource-Policy: cross-origin\r\nContent-Type: image/jpeg\r\nContent-Length: {jpeg_len}\r\n\r\n"
        )
    }
}

struct Watching<'a>(&'a RawSource);

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        self.0.watchers.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_is_written_over_the_top() {
        let lines = ["cam0 is not given to PhotonVision,".to_owned(), "so nothing changes.".to_owned()];
        for (w, h) in [(320, 200), (1280, 800)] {
            let stride = w * 3 + 4;
            let mut picture = vec![128; stride * h];
            write_over(&mut picture, w, h, stride, &notice(w, &lines));
            assert!(picture[..stride * h / 4].contains(&255), "it is written at {w}x{h}");
            assert!(picture[stride * h / 2..].iter().all(|b| *b == 128), "and below it the picture stays");
        }
        // A size the bytes do not hold is left alone.
        write_over(&mut [0; 10], 320, 200, 960, &notice(320, &lines));
        write_over(&mut [], 0, 0, 0, &notice(0, &lines));
    }

    #[test]
    fn multipart_parts_carry_cors_headers_for_webkitgtk() {
        let part = part_header(true, 1234);
        assert!(part.starts_with("--boundarydonotcross\r\n"));
        assert!(part.contains("Access-Control-Allow-Origin: *\r\n"));
        assert!(part.contains("Cross-Origin-Resource-Policy: cross-origin\r\n"));
        assert!(part.contains("Content-Length: 1234\r\n"));

        let snap = part_header(false, 567);
        assert!(snap.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(snap.contains("Access-Control-Allow-Origin: *\r\n"));
        assert!(snap.contains("Cross-Origin-Resource-Policy: cross-origin\r\n"));
        assert!(snap.contains("Content-Length: 567\r\n"));
    }
}
