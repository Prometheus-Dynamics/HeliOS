# LED states

The plan for the board's light ring as HeliOS draws it: named states with defaults in the image, one manager
that decides what shows, and graphs, add-ons and the board API asking it for a state, never writing the ring.
The user's words: when the board is "looking or idling, we have certain LED animations playing", and "one LED
state manager". The coordinator's decisions (2026-12-10) are taken as given; this file says how they are built.

Status: the manager, the board's own states, the calls and the `led` topic are in `crates/helios-api/src/led.rs`. The
graph node (section 4) and the add-ons' `addon.led.request` come with the Limelight add-on's Step C.

## 1. Where it sits: Lemnos's layers and the manager's one layer

On a Raze the ring is Lemnos's `indicator` device (`lights`) over the `ws2812` strip (`ring`, 16 LEDs). The
indicator is the only writer of the LEDs and draws in layers, the top one shown (Lemnos `docs/drivers.md`,
`indicator`), from the bottom:

| Lemnos layer | Who | What it shows |
|---|---|---|
| idle pattern | the board file (`devices/boards/raze/lemnos-board.toml`) | what shows when nobody holds the layer above |
| application layer (`pixels/1`, one owner) | **the LED manager, and nothing else** | HeliOS's states, below |
| named states (`indicator/1`, the contract's 14) | lemnosd and its callers | flashing and updating (`receiving`, `writing`, `verifying`, `failed`, `done`, `link_lost`, ...) |
| self-test | lemnosd | the lamp test |
| `locate` | `indicator/1` | find-the-board, for the seconds asked, over everything |
| ceiling (over every layer) | the board's own, and each caller's `hold_ceiling` | caps brightness; Atlas holds 0 during board work |

The manager owns the application layer and draws every HeliOS state there. Everything above it stays as it is:
an update, the self-test, `locate` and the ceiling always win, and the manager never works around them.

Consequences, each a change in this plan:

- **Booting, or HeliOS down** is the indicator's `idle` pattern, set in the board file
  (`devices/boards/raze/lemnos-board.toml`, the `lights` device): one look that means "HeliOS is not running",
  true while the board boots and if helios-api is gone. It shows from the indicator's first frame after lemnosd
  binds it (before that the ring is as the boot left it). When helios-api dies its Orion session ends,
  lemnos-orion closes its lemnosd connections and the layer goes at once; a hung helios-api whose session stays
  open loses it when its lease runs out (`LEMNOS_ORION_LEASE`, 60 s). A live manager renews the lease with every
  frame and with a keep-alive when still. HeliOS's own `idle` state is drawn by the manager, so "HeliOS idle"
  and "HeliOS absent" never look alike.
- **Updating** is Lemnos's named states. The manager does not draw it; it reports it in its status (read from
  `indicator/1`) so Atlas can show why the ring is not the manager's.
- **`board.locate`** moves to `indicator/1` method 3, `locate(seconds)` (at most 600 s; `locate(0)` ends it;
  method 4 `locating()` reads it), over every layer. Today helios-api flashes `pixels/1` itself
  (`orion_bridge.rs` `handle_locate`). A locate ends when the caller that asked goes, so helios-api asks on its
  long-lived Orion connection, never a one-shot one.
- **`board.ring.set`** (raw pixels) becomes a request through the manager (the API class, state `custom` with
  the frame given), so it no longer takes the layer from under the manager.

Lemnos confirmed (2026-12-10): one connection holds `pixels/1` for helios-api's life (the first `set` or `show`
makes it the owner, others are refused BUSY until it goes or calls `release`; to pause it shows a dark frame
and stays the owner); a frame is taken whole at `show`; the indicator draws every 20 ms when patterns move, so
50 frames a second is the most worth sending. `indicator/1`'s named states are the flasher's and are not reused
for HeliOS's.

## 2. The states

A state is a name and a look. A look is a Lemnos pattern in Lemnos's words, drawn by Lemnos's own pattern code
(`lemnos-driver-indicator`), so the ring and `indicator/1` draw alike: a shape (solid, blink, chase, bar, breathe, fade,
bloom, comet, halves, off), its `#rrggbb` colours, then `period=`MS, `brightness=`0 to 255, `tail=`LEDs. The looks ship in
helios-api; a user's edits are kept in `/data/helios/led-states.json` and override one by name; restoring a state
deletes its edit.

| State | When (default source) | Default look | Brightness |
|---|---|---|---|
| `idle` | the board is up, no pipeline runs | `breathe #0040ff period=4000` (blue) | 12 % |
| `looking` | a pipeline runs and finds nothing | `comet #00c8ff period=1200 tail=6` (cyan) | 12 % |
| `target` | a result held a tag or a detection in the last 0.3 s | `solid #00ff40` (green) | 15 % |
| `fault` | a pipeline that cannot run or gives nothing, or daedalusd gone, for 3 s | `halves #ff8000 #000000 period=1000` (amber) | 15 % |
| `illuminate` | a pipeline or a person asks for light on reflective targets, at a level | `solid #ffffff` | as asked |
| `custom` | the board API's raw frame (`board.ring.set`) | the frame given | as given |
| `off` | asked for | dark | 0 |

Booting and updating are Lemnos's (section 1) and are listed in the status, not drawn by the manager.

Current draw (Lemnos, Raze #2, 2026-12-10, all 16 LEDs white, extra at the board's input; the milliamps rest on the
board file's 0.010 ohm shunt, not confirmed from the schematic): 5 mA at brightness 16, 36 at 32, 65 at 48, 131 at 96,
207 at 128, 300 at 192, 416 at 255. One colour alone at 255 takes 122 to 134. So no default passes 96, and `level`
scales `illuminate` from there; a user may set it brighter.

## 3. Requests, priorities, endings

Nothing writes the ring but the manager. Everything else asks:

```
request {source, class, state, level?, frame?} -> {showing: bool, because?: "covered by <who> (<class>)"}
```

Classes, lowest to highest, a fixed order:

1. `board`: the board's own state, the defaults: `idle`, `looking`, `target` from the built-in presets.
2. `graph`: a graph's request through the LED node (section 4).
3. `addon`: an add-on with a `led-ring` claim, through `addon.led.request`.
4. `alert`: `fault` raised by the board (helios-api itself: camera gone, a pipeline that cannot start).
5. `illuminate`: a request for the `illuminate` state, from a graph or an add-on.
6. `api`: the board API (`led.request`, `board.ring.set`), so a person at Atlas sees what they asked for.

Within a class the newest request wins and the one it covers is told (`showing: false, because: ...`) and gets
the ring back when the newer one ends. `illuminate` has its own class because a pipeline's result depends on it: it
outranks every other graph and add-on request and the `alert` class too (coordinator 2026-12-10), so on a board
with two cameras a fault on one never puts out the light the other's pipeline detects by. The fault still shows
in the status, in Atlas and in the board's health, and on the ring when illuminate ends. Strobing or syncing light with exposure is a later step (Styx or Lemnos,
if the ring supports it) and is not built here.

A request ends when its source ends: a graph's when its run stops or dies (helios-api sees the run end), an
add-on's when it is stopped or disabled. The API's ends after its `hold_s` (60 s unless it says; 0 holds it until
`led.release`), since a call over HTTP has no session to end with; a caller that wants it longer asks again. Nothing
can leave a state stuck.

Status (`led.status`, and the `led` topic on change): what shows, its class and source, every request waiting
with why, and Lemnos's layer over the manager if one shows (update, self-test, locate, a ceiling under the
state's brightness).

## 4. Graphs

One sink node in HeliOS's node crate: `helios:led.state`, inputs `when` (bool) and `level` (f64, optional; for
`illuminate`), constants `state` (a state name) and `priority` (`normal` or, for illuminate only, `illuminate`).
It outputs `helios:led_request` (`#[derive(Type, WireForm)]`, `#[type_key("helios:led_request")]`: state, on,
level) to a host port only when its value changes; helios-api reads that port as it reads the other result
ports and passes the change to the manager. Its input is a small structured value, never a frame and nothing
per pixel, so it costs a comparison a frame.

A graph drives a state from its own outputs (a detection count above 0 for `target`), or from another graph's
published result through a source node that reads it; the manager is never a graph.

The built-in presets get default wiring: `apriltag-live` and `mapping-3d-live` ask `looking` while running and
`target` when the detection count is above 0; `ml-detect-live` the same from its detection count. A user's graph
asks for what it wires.

## 5. Off the frame path

The node posts changes only. The manager runs on its own thread in helios-api, animating at 25 frames a second
at most (16 LEDs; the indicator takes up to 50) and not at all for a still state; a frame goes to `pixels/1` only when it differs from the last.
Proof at the board session: the tag pipeline's per-frame figures before and after on Raze #2, and the manager's
CPU while animating `looking` (expected well under 1 % of a core).

## 6. Calls (for Atlas's LED Studio States view)

| Call | Arguments | Answer |
|---|---|---|
| `led.states` | | every state: `name`, `look`, `shipped` (the image's look), `default: bool` |
| `led.state.set` | `name`, `look` | the state as kept (an edit, on /data); any look Lemnos can draw is taken, even a dark one |
| `led.state.restore` | `name` | the state as shipped |
| `led.request` | `state`, `level?`, `hold_s?` | `{showing, because?}` |
| `led.release` | | `{released: bool}`; ends `board.ring.set`'s frame too |
| `led.status` | | what shows, who asked, who waits, what covers it, how many LEDs, the ceiling |

The `led` topic carries `led.status`'s answer on each change. Atlas edits a state's look with the editor its LED
Studio already has and sends it as pattern text.

## 7. Tests

- Two graphs ask at once: one shows, the other is told why, and gets the ring when the first stops.
- A graph killed while its state shows: its request ends and the one under it shows.
- The ceiling held at 0 (Atlas's board-work hold): nothing lights, the status says why, the state shows again
  when it is released.
- `locate` over every state, and the state back after it.
- Every default state drawn on the sim ring and compared against its description, frame by frame.
- A fault raised while `illuminate` shows: the light stays, and the status names both.
- An edited state restored to its default. An edit that would make a default unreadable (brightness 0 on
  `fault`) is allowed, never refused, and restorable.
- helios-api killed: the ring falls to the board's idle pattern (Lemnos ends the layer), and the manager takes it
  back on restart.
