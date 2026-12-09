# Agent Notes

## This repo

HeliOS is the home of the OS and the firmware. Orion is the API everything talks over; Atlas is
the one UI, and its web build is what a board serves; Daedalus runs graphs as a daemon
(`daedalusd`) with Eidos and Styx as plugins; Gaia builds every image, the MCU firmware included.

- `devices/`: the Gaia descriptions of every image (families, boards, components, products) and
  `scripts/`, which check and build them. `devices/README.md` is the reference for the format.
- `boards/`: the MCU firmware, its own Cargo workspace (`boards/README.md`).
- `crates/`: the Cargo workspace of the Linux programs (run cargo from `crates/`).
- `crates/helios-api`: the one program HeliOS adds to a board. It serves Atlas's web UI and gives
  it the board over HTTP (`POST /call`, `GET /updates`, `GET /stream`), by way of Orion and
  `daedalusd`. It holds no vision code and no UI code. UI work goes into Atlas.
- `api/board.toml`: the board API, described once for `helios-api` and the MCU firmware. Change a
  call there and run `scripts/api-gen` (from `scripts/api-gen`, `cargo run`); never edit the
  generated `api.rs` files.

## Working here

- `scripts/check.sh` is the check, by lane: `api` (format, clippy with warnings as errors, tests),
  `devices` (`scripts/check-devices.sh`, the rules in `scripts/check-*.py`, the Orion settings
  test, the kernel and U-Boot configurations and the config-only build), `boards` (each firmware
  crate for its target). Run the lanes your change touches; docs-only changes need none. A local
  pass is what a landing needs.
- On the team's machine there is one tree, `/mnt/nvme-wd/agy/wt/helios`, on `dev`: all edits,
  builds, commits and the push (`git push origin HEAD:dev`) happen there, and no other worktree or clone is made. Every build
  and test goes through `/mnt/nvme-wd/coordinator/bin/run.sh helios <command>` from inside the
  tree: it sets the build folder under `/mnt/nvme-wd/agy/target/`, 6 jobs and the lowest priority. One build at a
  time. Nothing big goes on the hard disk, in `/tmp` or under `~/.cache`; the scripts keep the
  pinned Gaia and Lemnos builds under the build folder.
- For `boards/`, check the firmware you changed (`scripts/check.sh boards CRATE`), all of them
  only for shared code. Never build inside `boards/`: `helios-mcu` locks its tree.
- A dependency on another repo of the stack is a git pin, never a path outside this repository.
  `boards/Cargo.toml` holds the firmware's pins in one place; `devices/` holds each component's.
- A change to `devices/` that alters what a product's lock holds needs
  `scripts/check-devices.sh --write-locks`. So does a change under `boards/` (`helios-mcu`
  builds the firmware from it and locks its tree) and under `crates/` (`helios-raze` and
  `systemcore-package` build `helios-api` from it). Never build inside either.
- Board and product names in code are allowed. What is not wanted is solving something for one
  named product when it could be built generally: prefer a fact the board states (an Orion fact,
  a Lemnos contract, a field in `devices/`) over a name in `helios-api`.
- Never drop the Orion recovery binary from an image. One OS image per product. CPU only.
- Releases, tags and version bumps are the user's. Boards are flashed only through Atlas.

## Daedalus graphs, frames, types

`helios-api` deploys graphs to `daedalusd`, and the images ship `daedalusd` with the Eidos and
Styx plugins in performance-critical frame paths. Most past regressions came from wrong
assumptions about types, transport, and CPU/GPU transfers.

These notes target Daedalus `dev` (Prometheus-Dynamics/Daedalus, branch `dev`). It is the
ground-up line once called `next`, built from nothing against its `docs/design.md`; it keeps
none of the old line's API.

Daedalus documents its own mechanics. Read these instead of guessing, and don't
restate them here (`docs/README.md` maps the rest):

- `docs/design.md`: the source of truth. A value is a type key, a memory space
  and an owner (`daedalus_value::Value`); "Moving data" covers memory spaces
  and `#[transfer]`. Daedalus has no frame or image type.
- `docs/node-authoring.md`: `#[node]`, parameter forms, `#[derive(Type)]` with
  `#[type_key("...")]`, `#[node(conversion)]`, `memory(port = "space")`,
  values that cross to another process (`WireForm`, layouts), and graph
  documents with `requires`.
- `docs/host.md`: plan, load, feed, step, take; queues and policies; failure
  and what a host can see. `daedalus_planner::explain::explain_plan` replaces
  `HostGraph::explain_plan`.
- `docs/plugins.md`: dylib plugins (`daedalus_loader::export_plugin!`, or
  `daedalus_cpu_plugin::export_nodes!` for a crate of `#[node]` functions),
  the check at load, and what crosses a plugin's boundary.
- `docs/foreign-values.md`: values Daedalus did not make (`ForeignHandle`,
  `Value::foreign`), memory spaces, the `dmabuf` space and `DmaBufBacked`.
- `docs/development.md` and `docs/testing.md`: building and testing Daedalus.
- `docs/migration-from-dev.md`: where each crate and host call of the old
  line (the `dev` branch before 12-06) went. Read it before porting code that
  uses old-line names (`Payload`, `Residency`,
  `TypeExpr` derives, `#[adapt]`, `#[device]`, `GraphDocument`, `Engine`,
  `HostGraph`, `dylib-plugins`).

What the ground-up line removed, so don't look for it or rebuild it in HeliOS: the
Rust-ABI plugin path, plugin fingerprints, and every versioned plugin
handshake (`fingerprint.rs` and the stable-ABI tables went in Daedalus PR G2).
A plugin describes its `repr(C)` shapes and the host checks they fit, a shape
at a time; the host's and plugin's rustc need not match. A plugin's node
declares only its id, ports (name, type key, optional) and backend: no
labels, defaults, config struct, fan-in, state, or metrics. Rust nodes that
need those belong in a linked crate.

## HeliOS Rules

1. **Frames travel as Styx frames (`StyxFrame` over a `FrameLease`).**
   - A Styx frame is the only frame carrier between processes and between
     graph nodes. In a graph it is `StyxFrame` (crate `styx-daedalus`,
     `crates/out/daedalus` in Styx), a Daedalus foreign value
     (`Owner::Foreign`) with interface `styx:frame` v2. Its handle also
     answers `daedalus:dmabuf` and `daedalus:bytes`. It owns the frame's
     `ErasedLease`, never copies pixels, and does not use `DmaBufBacked`.
   - Hosts feed it with `feed_foreign(port, frame.into_handle())`; plans
     take `dmabuf_memory()`, `with_frames(gpu)` and, for a loaded plugin's
     backend, `with_plugin_frames(backend)`.
   - Across a plugin boundary a frame is not a Rust type. A plugin reads the
     host's frame in place through its `styx:frame` handle and hands back the
     same frame (Styx's `crates/out/daedalus-fixture` is that plugin). Other
     plugin-boundary edges carry only crossing forms (plain data of 16 bytes
     or less in place, bytes by handle, or a wire form) or foreign values.
     Never give a frame a wire form that copies pixels.
   - Styx owns its Daedalus integration (the `styx:frame` interface and its
     version). Don't define a frame type or key in HeliOS; HeliOS only adapts
     Styx's. Styx's own `AGENTS.md` is the reference for the details.
2. **No decoded images at transport boundaries.** `DynamicImage` (or any other
   decoded image type) is never a runtime transport boundary, an Orion/IPC
   payload, a plugin-boundary value, or a graph input/output that is meant to
   be wired between processes. A node that needs pixels asks for a view type,
   and a conversion produces it.
3. **No hand-wired conversion nodes.** Don't add `to_cpu_*`, `to_gray`,
   `frame_to_image`, `mask_to_frame`, or similar nodes for graphs to wire.
   Declare a type change once as `#[node(conversion)]` (one in, one out) and
   let the planner insert it; declare a memory move as a `#[transfer]` or the
   backend's own move (`with_dmabuf::<T>()`). If a path is missing, add the
   conversion or transfer; don't put a converter in a graph by hand.
4. **Avoid transfer round trips.** Group GPU stages together, and check
   `explain_plan` for unexpected transfers between memory spaces (CPU -> GPU
   -> CPU), and for crossings and decodes at plugin or worker boundaries.
5. **Node-groups over mega nodes.** Split a multi-stage node into a node-group
   whose stages are real nodes, so per-node profiling is actionable. The
   node-group takes the canonical node id. Don't create `*_grouped` aliases.
6. **Stable types at graph boundaries.** Anything wired outside a local
   subgraph, edited in the UI, stored in a graph, or crossing a plugin or
   process boundary uses a structured type (`#[derive(Type)]` with a pinned
   `#[type_key("...")]`, plus `#[derive(WireForm)]` when it crosses). Use
   `TypeExpr::Opaque` only for truly non-portable data, and then also provide
   an inspection path (an inspect hook, or a conversion to an inspectable
   descriptor type).
7. **Graphs are versioned graph documents** (`GraphDoc`: `format:
   "daedalus.graph"`, `schema_version`, `requires`, `metadata`, `graph`).
   Fill `requires` from `registry.requirements(&graph)`, check a loaded
   document with `registry.check_requires(&doc)`, and don't store or accept
   bare, unversioned graph JSON.

## Quick Checklist

- Does any new transport path, IPC message, plugin boundary, or graph
  boundary carry a decoded image instead of a Styx frame (`StyxFrame`, its
  `styx:frame` handle across a plugin)?
- Did you add a node whose only job is converting types or memory, wired by
  hand? Make it a `#[node(conversion)]` or a `#[transfer]` instead.
- Does `explain_plan` show an avoidable transfer round trip, or a decode at a
  boundary?
- Is a multi-stage algorithm hidden inside one node?
- Is a boundary type opaque when it should be a structured, keyed type? If it
  is truly opaque, can it still be inspected?
- Does anything rely on plugin fingerprints, ABI versions, or a matching
  rustc? Daedalus has none of those.
- Is the graph saved as a graph document with correct `requires`?
