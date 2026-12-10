//! Reads a Styx camera service through one Styx rev's own client and reader, the calls the
//! PhotonVision adapter makes (control `list`, `controls`, `modes`; frames from a camera socket),
//! and prints what it read as canonical lines, so `run.sh` can hold two revs' readings of the same
//! service against each other.
//!
//! Usage: `styx-wire-probe <control socket> <truth dir>`. Fails (exit 1, a `FAIL` line) when an
//! answer has a `control`, `device` or `mode` line the rev's parser drops, when the replay camera
//! `replay0` is missing, or when a frame from it is not byte for byte one of the truth frames
//! (`<truth dir>/*.pgm`, the frames the service replays).

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use styx_control_client::{ControlClient, Options};
use styx_socket::Reader;

fn pgm(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    let mut fields = Vec::new();
    let mut i = 0;
    while fields.len() < 4 {
        while bytes.get(i)?.is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while !bytes.get(i)?.is_ascii_whitespace() {
            i += 1;
        }
        fields.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
    }
    let (w, h) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
    Some((w, h, bytes.get(i + 1..i + 1 + w * h)?.to_vec()))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let (control, truth) = (Path::new(&args[1]), Path::new(&args[2]));
    let mut fail = Vec::new();
    let mut client = ControlClient::with_options(control, Options { timeout: Duration::from_secs(3), ..Options::default() });

    // The service brings its cameras up after its control socket (the replay from a backoff):
    // list until replay0 has its socket, for up to 10 s.
    let deadline = Instant::now() + Duration::from_secs(10);
    let lines = loop {
        let lines = client.ask("list").unwrap_or_default();
        let ready = styx_service::control::parse_list(&lines).cameras.iter().any(|c| c.id == "replay0" && c.socket.is_some());
        if ready || Instant::now() >= deadline {
            break lines;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let listing = styx_service::control::parse_list(&lines);
    let raw = lines.iter().filter(|l| l.starts_with("camera ")).count();
    if raw != listing.cameras.len() {
        fail.push(format!("list: {raw} camera lines, {} parsed", listing.cameras.len()));
    }
    let mut cameras = listing.cameras.clone();
    cameras.sort_by(|a, b| a.id.cmp(&b.id));
    for c in &cameras {
        let socket = c.socket.as_ref().and_then(|s| s.file_name()).map(|s| s.to_string_lossy().into_owned());
        println!("camera {} socket={socket:?} owner={:?}", c.id, c.owner);

        let lines = client.ask(&format!("controls {}", c.id)).unwrap_or_default();
        let answer = styx_service::control::parse_controls_answer(&lines);
        for (kind, parsed) in [("control ", answer.standard.len()), ("device ", answer.device.len())] {
            let raw = lines.iter().filter(|l| l.starts_with(kind)).count();
            if raw != parsed {
                fail.push(format!("controls {}: {raw} `{}` lines, {parsed} parsed", c.id, kind.trim()));
            }
        }
        for l in &answer.standard {
            println!(
                "  control {} range={:?} step={:?} default={:?} auto={:?} access={:?}",
                l.name, l.range, l.step, l.default, l.auto.is_some(), l.access
            );
        }
        for d in &answer.device {
            let menu: Vec<String> = d.menu.iter().map(|e| format!("{}={:?}", e.value, e.label)).collect();
            println!(
                "  device {} {:?} kind={:?} access={:?} min={:?} max={:?} step={:?} default={:?} standard={:?} menu={menu:?}",
                d.id, d.name, d.kind, d.access, d.min, d.max, d.step, d.default, d.standard
            );
        }

        let lines = client.ask(&format!("modes {}", c.id)).unwrap_or_default();
        let modes: Vec<_> = lines.iter().filter_map(|l| styx_service::control::parse_mode_line(l)).collect();
        let raw = lines.iter().filter(|l| l.starts_with("mode ")).count();
        if raw != modes.len() {
            fail.push(format!("modes {}: {raw} mode lines, {} parsed", c.id, modes.len()));
        }
        for m in &modes {
            println!("  mode {}x{} fps_milli={} format={:?} current={}", m.width, m.height, m.max_fps_milli, m.format, m.current);
        }
    }

    // Frames: the replay camera's, each one of the truth frames.
    let mut truths: Vec<(String, (usize, usize, Vec<u8>))> = std::fs::read_dir(truth)
        .map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "pgm")).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| Some((p.file_stem()?.to_string_lossy().into_owned(), pgm(&p)?)))
        .collect();
    truths.sort_by(|a, b| a.0.cmp(&b.0));
    match cameras.iter().find(|c| c.id == "replay0").and_then(|c| c.socket.clone()) {
        None => fail.push("no replay0 camera with a socket".into()),
        Some(socket) => {
            let mut seen = std::collections::BTreeSet::new();
            let mut frames = 0;
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = UnixStream::connect(&socket).expect("connect replay0");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            match Reader::connect(stream) {
                Err(e) => fail.push(format!("replay0 handshake: {e:?}")),
                Ok(mut reader) => {
                    let mut last = None;
                    while Instant::now() < deadline && seen.len() < truths.len() {
                        let frame = match reader.latest() {
                            Ok(Some(f)) => f,
                            Ok(None) => {
                                let _ = reader.wait(Some(Duration::from_millis(200)));
                                continue;
                            }
                            Err(e) => {
                                fail.push(format!("replay0 read: {e:?}"));
                                break;
                            }
                        };
                        let got = frame.read(|lease| {
                            let f = *lease.format();
                            let (w, h) = (f.resolution.width.get() as usize, f.resolution.height.get() as usize);
                            let read = lease.read()?;
                            let plane = read.plane(0)?;
                            let mut px = Vec::with_capacity(w * h);
                            for y in 0..h {
                                px.extend_from_slice(plane.row_bytes(y, w)?);
                            }
                            Some((format!("{}", f.code), lease.timestamp_ns(), w, h, px))
                        });
                        let Ok(Some((code, ts, w, h, px))) = got else { continue };
                        if last == Some(ts) {
                            let _ = reader.wait(Some(Duration::from_millis(200)));
                            continue;
                        }
                        last = Some(ts);
                        frames += 1;
                        match truths.iter().find(|(_, (tw, th, tp))| *tw == w && *th == h && *tp == px) {
                            Some((name, _)) => {
                                seen.insert(name.clone());
                            }
                            None => fail.push(format!("replay0 frame {frames} ({code} {w}x{h}) is none of the truth frames")),
                        }
                    }
                }
            }
            println!("replay0 truth frames matched={}/{}", seen.len(), truths.len());
            if seen.len() < truths.len() {
                fail.push(format!("replay0: {} of {} truth frames seen in 5 s", seen.len(), truths.len()));
            }
        }
    }
    for f in &fail {
        println!("FAIL {f}");
    }
    if fail.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
