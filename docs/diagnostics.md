# Diagnostics capture

When a board misbehaves (a camera freezes, a pipeline goes silent, a service stalls), capture first and restart
after: a restart wipes the state that says why. `board.diagnostics.capture` reads what the board's software is doing
now into one archive on the board, and `board.diagnostics.fetch` gives it to a client a piece at a time. Atlas does
both; on a computer with the board's HTTP API in reach, `scripts/board-capture.sh <board>` does too.

## What it does

- **Read only.** It reads `/proc`, the journal, unit states, Styx's control socket and the services' diagnostics
  folders. It changes nothing on the board but its own captures folder.
- **Every part within its own time limit.** The parts run side by side. A part that does not finish within its limit
  is reported as such and the others are kept, so a journal or socket that hangs costs its own limit and nothing more.
  The slowest limit (the journal's, 20 s) bounds the parts; with the archive's write the whole capture takes at most
  `helios_diagnostics::CAPTURE_LIMIT` (23 s), which a client waits for.
- **Bounded.** Each part has a byte cap (a cut part keeps its newest bytes and says it was cut). The caps add up to
  8 MiB, so an archive is never more than that plus its headers, manifest and sums.
- **Secrets scrubbed.** Every text taken is scrubbed before it is written: a private key block whole, and on a line
  naming a secret (password, passphrase, secret, token, psk, private key, API key, authorization, cookie, seed), what
  follows its `=` or `:`. Only text files are collected from the diagnostics folders.
- **Under the security switch.** With the switch off, anyone may capture and fetch. With it on, only an operator (an
  enrolled key, through Orion) or root on the board may: an HTTP client and other callers are refused, with the reason.
- One capture runs at a time; the newest 3 are kept in `/data/helios/diagnostics`.

## The archive

`capture-<UTC time>.tar`, a plain tar of one folder `capture-<UTC time>/`:

| File | Part | What |
|---|---|---|
| `system.txt` | system | kernel, uptime, load, memory and pressure, OS release, the security switch, disks |
| `units.txt` | units | failed units; each board service's status (helios-api, helios-addond, lemnosd, orion-comm, orion-node, styx-service, daedalusd) |
| `journal.txt` | journal | the whole journal of the last `journal_seconds` (default 600), oldest first |
| `threads.txt` | threads | each board service's threads as helios-api can read them: tid, name, state; wchan and fds where the kernel lets it |
| `threads-root.txt` | threads-root | the same read by root: every thread's wchan and kernel stack, each process's fds by kind (memfd:shm-ring, memfd:camera, dmabuf, socket, ...) |
| `styx-status.txt` | styx | Styx's camera status lines (`list` on `/run/styx/control.sock`): state, isp active and reason, health, last error, stall |
| `collected/<service>/...` | collected | every service's folder under `/data/diagnostics` (Lemnos's stall records, ...), each file at most 1 MiB |
| `helios-api.json` | helios | helios-api's own state: its faults in force, the snapshot of every topic, its log |
| `manifest.json` | | the board, version, time, caller, each part's outcome (`ok`, `seconds`, `bytes`, `truncated`, `error` or `note`) and each file's size and SHA-256 |
| `SHA256SUMS` | | every file above, `manifest.json` included |

A thread line is `tid <tab> name <tab> state <tab> wchan`; in `threads-root.txt` the kernel stack follows, indented.
A soft-ISP helper (`styx-soft-N`) in state `D` beside `styx-isp` in a futex wait is a helper stuck on a frame
mapping (Styx's reading). From Styx 1b898e90, a soft-ISP frame held up by its helpers for over 1 s shows in
`styx-status.txt` as `isp_short=held up:_soft_ISP_helper_N_in_band_B_for_T_ms` (spaces as `_`), and the journal has
`isp held up: ...` and `isp held up, ended: ...` lines: that beside `styx-isp` in a futex wait is the soft pool, and
helper N's wchan and stack in `threads-root.txt` say what it is stuck on.

## How the root part works

helios-api runs as its own user and cannot read other services' wchan, stacks or fds. Root reads them with
helios-api's own code: helios-api (group `diagcapture`) writes a token to `/run/board-diagnostics/ask`,
`board-diagnostics-threads.path` starts `board-diagnostics-threads.service`, which runs `helios-api
diagnostics-threads` as root, and that answers with `/run/board-diagnostics/<token>.txt`. It takes no input but the
token (hex only), reads only `/proc`, writes only its answer (to a file it makes itself, never one already there),
and keeps one answer. A board without it says so in the manifest, and the threads part has the rest.

## The code

`crates/helios-diagnostics` holds it all (the parts, the archive, the switch rule and its words, the root side);
helios-api serves it. Atlas's simulated board links the same crate with a `Places` of its own folders: a fake
`/proc`, its own captures and diagnostics folders, and `programs`, a folder of `journalctl.txt`, `systemctl.txt` and
`df.txt` read in place of running them. A control socket that accepts and never answers makes the `styx` part fail
within its limit, as a board's would.

## The calls

| Call | Arguments | Answer |
|---|---|---|
| `board.diagnostics.capture` | `journal_seconds` (600) | `{name, bytes, sha256, parts}` |
| `board.diagnostics.fetch` | `name`, `offset` (0), `length` (at most 196608) | `{offset, size, sha256, data_base64}` |

A client fetches from offset 0 until it has `bytes`, and checks the whole against `sha256`.
