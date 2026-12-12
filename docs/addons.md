# Add-ons: the format

An add-on is something a user installs onto a running HeliOS board, beside the image, through Atlas: a background
service, a program with its own UI, a page of settings, or plain content (graphs, models, field maps) that HeliOS picks
up. This page is the one definition of an add-on. Gaia builds packages to it, Atlas installs and shows them to it, Orion
carries their calls and NetworkTables mapping to it, and HeliOS runs them to it. It is written for someone making an
add-on.

Format version 1. Parts that came from Gaia, Atlas and Orion say so; each owner changes its part only by an edit here.

## The rules

1. **It never carries OS parts.** System libraries, users, groups and unit files come from the image. An add-on
   carries only its own programs, data and configuration.
2. **It never writes outside its own directory.** Its tree is read-only to it; it writes only to its state directory.
   It never replaces a slot and never changes the image.
3. **The image is complete without it.** Every board function works with no add-on, and the board's own check passes
   with none installed.
4. **The OS knows no add-on.** Nothing in the image names an add-on: not an account, not a port, not a path. HeliOS
   learns everything about an add-on from its manifest, and deals with it only through the interfaces the manifest
   declares (section 3).
5. **HeliOS is primary.** A slot update is never held back by an add-on, and HeliOS's own ports, names and hardware
   are never given to one.

## 1. What an add-on can be

Every manifest section except `[addon]` is optional. The same format covers:

| Kind | What it has | Example |
|---|---|---|
| background service | `[[run]]`, claims, settings, maybe a described page | the robot-library keys add-on (section 12) |
| program with its own UI | `[[run]]`, a `web` page, claims (port, name) | a vision program with a Java runtime (section 13) |
| settings page | `page.toml` and `[[setting]]`, no process | a page that sets other add-ons' options through board calls |
| content | `[[content]]`, no process | graphs, ML models, field maps, calibration targets |

An add-on may need another one: `[requires.addons]` (section 3.3).

## 2. The package (Gaia)

One file, `<name>-<version>-<arch>.addon`, for example `robot-keys-0.1.0-aarch64.addon`. Gaia builds it with its node
`gaia.package.signed-archive` and recipe `signed-archive` from a component's built tree and its `[package]` section.

**The container** is an uncompressed POSIX `ustar` archive. Every header has mode 0644, uid and gid 0, mtime 0, no
user or group names; it ends with two zero blocks. Its members, in this order:

1. `addon.toml`, the manifest (section 4), `page.toml` when the add-on has a described page (section 7), then the
   icons `addon.toml` names (`icon`, then `icon-dark`; section 4.1). These are the component's `[package] members`, in
   this order; Gaia expands `@setting:<name>@` in the text of the first two. A member the manifest does not name is
   refused, and so is an icon it names that is not there.
2. `payload.tar.zst`: the add-on's tree. A `ustar` with no root entry and no `./` prefix, entries sorted bytewise,
   mtime 0, owners and modes as the tree has them; its first member is `files.sha256`. zstd level 19, one frame, with
   the content checksum. An add-on with nothing but a page still has a payload, holding only `files.sha256`.
3. `SHA256SUMS`: one line per member above, in member order: `<64 lowercase hex>  <member>\n`.
4. `addon.sig`: the signature record (below).

No other member is allowed.

**`files.sha256`**: one line per regular file of the payload, sorted bytewise by path, `<64 hex>  <path>\n`, paths
relative with no `./`. It does not list itself, directories or symbolic links; those are covered by the payload's
hash in `SHA256SUMS`.

**The tree** holds regular files, directories and symbolic links that stay inside it. The board refuses devices,
FIFOs, set-uid or set-gid files, hard links, absolute paths, `..`, and links that leave the tree. Modes `0755`, `0644`,
`0555` and `0444` only.

**The signature** is the 108-byte record the board already checks for slot bundles:

| Offset | Bytes | Field |
|---|---|---|
| 0 | 8 | `LMNSSIG1` |
| 8 | 1 | algorithm: `1` = Ed25519 |
| 9 | 3 | zero |
| 12 | 32 | key id: SHA-256 of the signing public key |
| 44 | 64 | Ed25519 signature over the message |

The message is in its own domain, so no signature made for a slot, a first flash or a security switch can verify as
an add-on (Gaia refuses any domain beginning `lemnos-`):

```text
"helios-addon\0"        the domain, with its NUL
u32 LE  1               message version
u32 LE  length, then [package].name
u32 LE  length, then [package].version
32 bytes                SHA-256 of the SHA256SUMS member's bytes
```

Gaia signs `[package].name` and `.version`; it does not read `addon.toml`. **The board checks that `addon.toml`'s
`name` and `version` equal the signed ones.**

**Trust:** it depends on the board's security switch.

- **Off:** any sound package installs and runs, whoever signed it, or if nobody did. `addon.list` says nobody the board
  knows signed it (`signed_by: null`), and Atlas shows that.
- **On:** only a package signed by a key the board trusts installs or runs. Turning the switch on stops an add-on
  that is not, and turning it off starts it again.

Either way a package that does not match its own hashes is refused, and so is one whose signature, by a key the board
trusts, does not match it.

The keys a board trusts are the image's and those its users add (`addon.keys.add`; with the switch on, an operator's
alone), so a team signs its own add-ons with a key of its own. The image's list is the one slots use:
`/etc/lemnos/slot-keys`, one line per key, `<64 hex public key>
<owner>`. At the bench that is the bench key (Gaia reads `ATLAS_BENCH_SEED_FILE` on the build machine and refuses a key
whose id is not the description's `key_id`); a shipped add-on carries the released key. `addon.keys` (section 11) gives
Atlas the same list, so Atlas checks a package before upload with the board's own keys and words.

## 3. Interfaces and versions

An add-on is not built for a HeliOS release. It declares the interfaces it uses, each with a version range, and the
board checks those and nothing else. A HeliOS update that keeps every range satisfied starts every installed add-on
untouched; no add-on is rebuilt for a minor release.

**This starts at the first release.** Until then every interface below is at its first version (1.0; `styx-ipc` at
the version Styx gives it), changes freely with no bump, and the add-ons in `addons/` are built with the tree they sit
in. The ranges, the promise and the checks are in place so that from the first release on an add-on survives OS
updates.

### 3.1 The interfaces a board offers

Each has a version `major.minor`. The board lists them in `/usr/share/helios/addons.toml`, and `addon.list` and
`/v1/info` give the same list.

| Interface | What it covers |
|---|---|
| `board-api` | the board calls and topics of `api/board.toml`, with their argument and result types |
| `addon-format` | this page: the package, the manifest, the claims, the delivery of settings |
| `addon-page` | the page description (section 7) |
| `styx-ipc` | the Styx frame socket protocol, for add-ons that read camera sockets |
| `base-libs` | the libraries the image promises to add-ons that link the root's. Version 1.0: glibc's `libc`, `libm`, `libpthread`, `libdl` and the loader (`ld-linux-aarch64.so.1`), and the toolchain's `libgcc_s`, `libstdc++`, `libatomic`. Nothing else (no `libz`): an add-on carries any other library in its tree. The promise is the product's `[images.base_libs]` key (`level`, `libs`), which Gaia keeps in the image's strip step and records in the lock as `base-libs.<image>`; a library leaves only with a new `level`. A static program declares none. |
| `orion` | the Orion session protocol an add-on's own process speaks, when it has one |

### 3.2 The promise

- **A minor version only adds.** A new call, a new optional argument, a new result field, a new topic, a new part, a
  new library in `base-libs`. Nothing is removed, renamed, retyped or made required, and no meaning changes.
- **A major version may break**, and says what in the release notes.
- **HeliOS's gate holds HeliOS to it, from the first release.** `api/board.toml` carries
  `interface = "<major>.<minor>"`, and from the first release `api/released/board-api-<version>.toml` is the file as
  each version shipped. `scripts/api-gen --check` then fails when the file differs from its own version's snapshot (a
  change needs a new version and its snapshot), or when a minor version removes or retypes a call, argument, topic,
  shape or field, makes an argument required, or adds a required argument or field. With no snapshot (today) it
  passes any change. A second test, the robot-keys add-on as built at the previous release installed and run on the
  current build, is written and becomes required once there is a previous release.

### 3.3 What an add-on declares

```toml
[requires]
board-api = "^1.0"           # ranges: "=x.y", ">=x.y", ">=x.y, <z", "^x.y" (same major, at least x.y)
styx-ipc = "^5.0"            # only if it reads camera sockets
base-libs = "^1.0"           # only if it links the root's libraries

[requires.addons]
field-maps = ">=1.0"         # another add-on it needs, by name and version range
```

An interface it does not name, it does not use; a change to it never affects the add-on. At install and at every boot,
each named interface must be offered in range. If one is not, the add-on stays installed but does not start, and its
state is `needs_update` with the interface named: "needs board-api ^1.0; this board has 2.0".

### 3.4 Tolerance

- **Manifest:** a key this board does not know is ignored, and `addon.list` shows a warning naming it. A newer add-on
  whose meaning depends on a key marks it: `[addon] must_understand = ["claim.hardware"]`. A listed feature this board
  does not know refuses the install, naming it.
- **Page:** an unknown part shows a notice; unknown fields on a known part are ignored (section 7.4).

### 3.5 What happens on an update

| Update | Effect on installed add-ons |
|---|---|
| HeliOS minor (interfaces gain minors) | all start as before; none is touched |
| HeliOS major of an interface an add-on names | that add-on is `needs_update`, naming the interface; others start |
| HeliOS major of an interface no add-on names | none affected |
| A/B slot switch or rollback | `/data` is untouched: trees, assignments, settings and state survive; the interface check runs at boot |
| First flash (fresh `/data`) | add-ons are erased; Atlas says so before the flash and offers to reinstall them after |
| Atlas update | nothing on the board changes; a newer Atlas draws older pages, an older Atlas draws newer pages as far as it can, with a notice for parts it lacks |
| Add-on update | its claims' assignments and its state stay; settings are migrated (section 6.3); the previous version is kept for rollback |

## 4. The manifest: `addon.toml`

Types are those of `api/board.toml`: `string`, `bool`, `u16`, `u32`, `u64`, `f64`, `[T]`, `?T`.

### 4.1 `[addon]` (required)

| Key | Type | Example | Rule |
|---|---|---|---|
| `format` | string | `"helios-addon"` | exactly this |
| `name` | string | `"robot-keys"` | `[a-z][a-z0-9-]{1,39}`, unique on the board; `addon-<name>` must be a valid Orion name (at most 63 bytes) and not a live resource |
| `title` | string | `"Robot-library keys"` | shown in Atlas, at most 48 characters |
| `version` | string | `"0.1.0"` | semantic version; equal to the signed version |
| `arch` | string | `"aarch64"` | the board's CPU |
| `boards` | ?[string] | `["raze"]` | board families it runs on; absent: any |
| `summary` | ?string | | one line for Atlas's list |
| `must_understand` | ?[string] | | features the board must know (section 3.4) |
| `icon` | ?string | `"icon.svg"` | the add-on's icon in Atlas's list: a file beside `addon.toml` in the package, so `SHA256SUMS` and the signature cover it |
| `icon-dark` | ?string | `"icon-dark.svg"` | its icon for a dark theme; the same rules |

**Icons.** A file name of `[a-z0-9._-]` (not starting with a dot, at most 40 characters) ending in `.svg` or `.png`,
at most 64 KiB; a PNG at most 256 by 256 pixels, with nothing after its end (IEND); an SVG with no scripts (`<script>`, `javascript:`, event-handler
attributes), no references outside itself (`href`, `xlink:href`, `src` or `url()` other than `#id`; no DOCTYPE,
entity, stylesheet import or `data:` URL) and no embedded foreign content (`foreignObject`, `iframe`, `embed`,
`object`). A file that breaks a rule is refused with the reason, never cleaned: `helios-addon-pack` and Gaia refuse it
when packing, the board when installing. An add-on without an icon is fine. The board keeps each version's icons with
it, so an update shows the new ones and a rollback the older ones; `addon.list` gives each add-on's `icon` and
`icon_dark` as `{type, sha256}` or null, and `addon.icon {name, variant}` (variant `light` or `dark`) the bytes, so
Atlas fetches an icon only when its hash changes. Draw your own: an add-on's icon is not another company's logo.

### 4.2 `[requires]`

Section 3.3.

### 4.3 `[account]`

| Key | Type | Example | Rule |
|---|---|---|---|
| `groups` | ?[string] | `["orion"]` | extra groups, from the image's allowed list only: `orion` (the board's Orion socket), `styx` (camera sockets, read-only) |

An add-on runs as an account from the image's pool: `helios-addon-1` to `helios-addon-16` (uids 960 to 975, group
`helios-addons`, no home, no shell). The installer gives the add-on a free one at install and records it on `/data`; it
keeps it across updates and returns it on remove. The pool and the allowed groups are in the image; neither names an
add-on.

### 4.4 `[[run]]`

One entry per process; each is one instance of the image's unit template (section 8.2).

| Key | Type | Example | Rule |
|---|---|---|---|
| `instance` | string | `"main"` | `[a-z][a-z0-9-]{0,15}`, unique in the add-on |
| `exec` | string | `"bin/robot-keys"` | a path in the tree |
| `args` | ?[string] | `["--config", "${CONFIG}"]` | `${TREE}`, `${STATE}`, `${CONFIG}`, `${NAME}`, `${VERSION}` are replaced; nothing else is |
| `env` | ?table | `{ RUST_LOG = "info" }` | plain strings; `PATH`, `HOME`, `LD_*` and `HELIOS_*` are refused |
| `restart` | ?string | `"always"` | `"always"` (default) or `"on-failure"` |
| `reload` | ?string | `"sighup"` | how it takes a settings or assignment change without a restart: `"sighup"`, `"watch"` (it watches `${CONFIG}`), or absent (it is restarted) |
| `memory_max` | ?string | `"64M"` | at most the template's cap |
| `ready` | ?string | `"notify"` | it reads `starting` until its main process (the one `exec` starts) sends systemd `READY=1` on `$NOTIFY_SOCKET`; absent: it runs as soon as it starts |
| `start_seconds` | ?int | `200` | with `ready`: how long it may take, 1 to 600 (90 if absent); past it, it is stopped and started again |
| `network` | ?bool | `true` | outbound IP (an NT client, say); a port claim implies it |

### 4.5 `[[claim]]`: shared resources

An add-on never hard-codes a shared resource. It claims one, and HeliOS assigns it.

| Key | Type | Example | Rule |
|---|---|---|---|
| `name` | string | `"web"` | the claim's id in the add-on; the assigned value reaches it under this name |
| `kind` | string | `"port"` | `port`, `mdns`, `nt-table`, `hardware` |
| `prefer` | string or u16 | `5801` | the value it would like |
| `exact` | ?bool | `false` | `true`: only `prefer` will do (robot code expects it); default `false` |
| `needed` | ?bool | `true` | `true`: the add-on does not start without it; default `true` |
| `per` | ?string | `"camera"` | one claim per camera of the board, `${camera}` in `prefer` is replaced by the camera's name: its Styx id's device, without a `-sensor` role suffix (`lemnos:cam0-sensor` is `cam0`) |
| `proto` | ?string | `"tcp"` | ports only: `tcp` or `udp` |
| `purpose` | ?string | `"web UI"` | shown in Atlas |

**Kinds.**
- `port`: 1024 to 65535; flexible claims are moved within the add-on range, 5820 to 5899.
- `mdns`: a host alias the board advertises while the add-on runs (`photonvision.local`); flexible claims get `-2`,
  `-3` ...
- `nt-table`: a NetworkTables table name the add-on publishes under; flexible claims get `-2`, `-3` ...
- `hardware`: a device the add-on drives exclusively. The image lists what may be claimed: `led-ring`. While an
  add-on holds it, HeliOS does not drive it, except for the board's locate signal, which takes it for its few seconds
  and gives it back.

**Assignment.**
- A flexible claim gets `prefer` if it is free, else the next free value.
- An exact claim whose value is held by another add-on is not a refusal. The add-on installs with the claim unmet;
  Atlas shows which add-on holds it, and the user chooses who gets it (`addon.claims.set`). A needed claim that is
  unmet keeps the add-on from starting, with the reason; an optional one starts it without.
- A value that is the board's own (5800, Orion's ports, NT4's 5810 server, the board's own name, the hardware HeliOS
  keeps) is never given out; an exact claim on one stays unmet, saying so.
- The user can change any assignment in Atlas. Assignments live on `/data` and survive add-on and OS updates.

### 4.6 `[[setting]]`: the add-on's settings

| Key | Type | Example | Rule |
|---|---|---|---|
| `key` | string | `"json_default"` | `[a-z][a-z0-9_]{0,39}` |
| `type` | string | `"bool"` | `bool`, `int`, `float`, `string`, `choice` |
| `default` | (the type) | `false` | required |
| `min`, `max`, `step` | ?number | | `int`, `float` |
| `choices` | ?[string] | | `choice` |
| `label` | string | `"Send json by default"` | shown in Atlas |
| `help` | ?string | | shown in Atlas |
| `restart` | ?bool | `false` | a change restarts the add-on (default `false`: delivered live as `[[run]] reload` says) |

### 4.7 `[[content]]`: things HeliOS picks up

| Key | Type | Example | Rule |
|---|---|---|---|
| `kind` | string | `"graph"` | `graph` (a graph document), `model` (an ML model and its labels), `field-map` (a tag layout), `calibration-target` |
| `path` | string | `"graphs/game-pieces.json"` | a file or directory in the tree |
| `title` | ?string | | shown where HeliOS lists it |

HeliOS lists an add-on's content beside its own, marked with the add-on's title: its graphs in the pipeline list, its
models in the model choice, its field maps in the layout choice. It reads them in place from the add-on's tree and
never copies them. A graph from an add-on runs like any graph, and can be copied into the user's own graphs to be
edited. **Removed cleanly:** on disable or remove, HeliOS drops the add-on's entries from its lists; a run of an
add-on's graph is stopped; nothing of it stays.

### 4.8 `[page]`

| Key | Type | Example | Rule |
|---|---|---|---|
| `kind` | string | `"described"` | `described` (Atlas draws `page.toml`), `web` (it serves its own UI), `none`; default `none` |
| `claim` | ?string | `"web"` | `web` only: the port claim its UI is on |
| `path` | ?string | `"/"` | `web` only |

### 4.9 `[policy]`

The add-on's calls are actions of the Orion resource `addon-<name>` (section 10). Each call declares a policy kind
(section 7.2): `read`, `write` or `destructive`. Each kind gets exactly the Orion policy HeliOS's own board calls of
that kind use: today `Admits::OPERATOR`, `Admits::LOCAL` and `Admits::PEER` for all three
(`crates/helios-api/src/orion_api.rs`). An add-on never states a policy of its own and never gets `ANYONE` or
`without_grant`; it may only narrow:

```toml
[policy]
write = ["local", "operator"]        # any subset of local, operator, peer
destructive = ["local", "operator"]
```

### 4.10 `[nt4]`

```toml
[nt4]
fragment = true    # it publishes or accepts NetworkTables values (section 10.2)
```

## 5. How an add-on learns its assignments and settings

At start, and again at every change, HeliOS writes `${CONFIG}`: `/run/helios-addons/<name>/config.toml`, readable
by the add-on's account only. It holds:

```toml
[claims]
web = 5801                         # every claim's assigned value, or absent when unmet
"table@cam0" = "limelight"         # a per-camera claim: <name>@<camera>
[settings]
json_default = false
[board]
id = "raze-e5226d57"
cameras = ["cam0"]
[addon]
state_dir = "/data/addons/robot-keys/state"
tree = "/data/addons/robot-keys/current"
```

The same values come as environment: `HELIOS_CLAIM_<NAME>` (upper case, `-` and `.` and `@` as `_`),
`HELIOS_CONFIG`, `HELIOS_STATE`. An add-on uses these and never a fixed number from its own files. A change is
delivered as `[[run]] reload` says, and published on the board's `addon_config:<name>` topic.

`cameras` are the board's as of now, or at a start the ones it last had: an add-on starts before the cameras do. One
that is plugged in or taken away for a few seconds is a change; an add-on that names no `reload` is not started again
for it unless its claims changed. A camera that is away keeps its claims' values for when it is back.

## 6. Settings

### 6.1 Calls

`addon.settings.get {name}` gives every declared setting with its value, default and declaration;
`addon.settings.set {name, values: json}` checks each value against its declaration (type, range, choices) and
refuses the whole set with the key and reason if one fails. Stored at `/data/addons/<name>/settings.json`.

### 6.2 Where Atlas shows them

In the add-on's standard part (section 9.2), drawn from the declarations: no page needs to be written for settings.

### 6.3 Across versions

A newer version's new keys take their defaults. A key it no longer declares is dropped, and `addon.list` notes it
once. A kept key whose value no longer fits its new declaration is reset to the default, and noted.

## 7. The page: `page.toml` (Atlas)

A described page is drawn by Atlas with its own parts; the add-on supplies no HTML, script or style. The file also
declares every call the add-on offers, whatever its page kind.

### 7.1 The file

```toml
format = "addon-page"
version = 1
title = "Robot-library keys"           # the page's title

[[call]]
name = "slots.get"                     # offered as the Orion action addon-<name>.slots.get
args = [{ name = "camera", type = "string" }]   # board.toml rules: no default = required
ok = "json"                            # a plain type: string bool u8 u32 u64 f64 json null [T] ?T T|U
policy = "read"                        # read | write | destructive
summary = "The camera's 10 slots"      # optional; for logs and errors

[[section]]
title = "Slots"
span = 2                               # optional, 1 (default) or 2 grid columns
read = "camera.get"                    # optional: one call whose object fills each part's `field`
parts = [ ... ]
```

### 7.2 Calls

- `name`: `[a-z][a-z0-9_.]*`; the Orion action is `addon-<name>.<call>`.
- `args`: `{ name, type, default? }`; an argument with no default is required.
- `ok`: a plain type, `json` for objects.
- `policy`: `read`, `write` or `destructive` (section 4.9).
- Atlas sends only calls the installed, enabled add-on declares, with only declared arguments: "X is not a call of
  add-on Y on this board". Orion checks the policy again on the board.

### 7.3 Parts

| Part | Atlas draws | Fields |
|---|---|---|
| `section` | `.panel` | `title`, `span`, `read`, `parts` |
| `kv` | `.kv` rows | `read` (or the section's), `items = [{label, field, unit?}]` |
| `table` | `.tbl` | `rows` (a read call answering an array of objects), `key` (the row field that names a row), `columns` (parts drawn per row: `text`, `number`, `select`, `choice`, `toggle`, `button`, `status`) |
| `select` | `<select>` | `options` (a read call answering `[string]` or `[{value, label}]`, or a literal list), `empty` (a label for null, sent as null; the arg must be `?T`), `value` or `call` + `arg` |
| `text` | `<input>` | sends on Enter or blur, never per key |
| `number` | StudioControl | `min`, `max`, `step`, `unit`, `decimals` |
| `choice` | `.seg` | `options`: a literal list of strings or `{value, label}` |
| `toggle` | `.seg` off/on | sends a bool |
| `button` | `.btn` | `call`, `confirm` (words the confirm of a destructive call) |
| `status` | `.chip` and a line | `read` answering `{tone: "ok"|"warn"|"err"|"info"|"off", text, detail?}`, `every_ms` |
| `help` | HelpTip | `text`, plain text, never HTML |

### 7.4 Rules Atlas holds to

1. A part with no `call` is read-only.
2. **Values.** A part's value is its `field` in its row (in a table), else in its section's `read` answer, else from
   its own `read`. A `value = "x"` part sets the page variable `x` instead; page variables are page-local and start at
   the first option.
3. **Arguments are filled by name, and nothing else is sent.** For each declared argument, in order: the part's new
   value if `arg` names it; the row's field of that name; the page variable of that name; the declared default. A
   required argument still missing shows a notice naming it in the part's place. Read calls (rows, options, read) are
   filled the same way, so `graphs.list {camera}` follows the Camera select.
4. **Policy.** Only `read` calls may fill rows, options or reads; a part that reads through another kind shows a
   notice. A `destructive` call gets an in-page confirm (worded by `confirm`); `read` and `write` get none.
5. **After a write**, Atlas reads the section's reads and the table's rows again. A failure shows the board's words
   at that part; the rest of the page stays.
6. **Polling** runs only while the page is shown; `every_ms` is at least 500.
7. **Tolerance.** An unknown kind shows "This part needs a newer Atlas" in its place. Unknown fields on a known kind
   are ignored, so a 1.x may add optional fields. A part naming a call the page does not declare shows a notice saying
   so. A page of `version` above Atlas's draws what it can, with one notice at the top.

## 8. On the board

### 8.1 Where it lives

```text
/data/addons/<name>/
  <version>/            the unpacked tree: root-owned, read-only to the add-on
  current -> <version>  the version that runs
  previous -> <version> the one version kept for rollback
  state/                the add-on's data: its account, 0750; kept across updates and rollbacks
  package/<version>/    each kept version's addon.toml, page.toml, SHA256SUMS and addon.sig, for addon.verify
  settings.json         its settings (section 6)
  claims.json           its claims' assignments (section 4.5)
  account               the pool account it holds
  enabled               present: started at boot
```

### 8.2 The unit template: `helios-addon@.service`

The image ships one template. Each `[[run]]` entry is one instance: `helios-addon@<name>_<instance>.service`. HeliOS
writes each instance's account, groups, command, environment and network as a drop-in under `/run`, from the
installed manifest, at install and at every boot. Nothing of an add-on is written to the root.

Every instance gets the same sandbox: `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`,
`PrivateDevices=yes`, `NoNewPrivileges=yes`, no capabilities, `RestrictNamespaces=yes`, `LockPersonality=yes`,
`SystemCallFilter=@system-service`; `ReadWritePaths=` its state directory only; `RestrictAddressFamilies=AF_UNIX`,
plus `AF_INET AF_INET6` with a port claim or `network = true`. It runs below HeliOS's own units: `Nice=10`,
`CPUWeight=20`, `IOWeight=20`, `MemoryMax` (the manifest's, capped by the template), in `helios-addons.target`, which
starts after the board's own services. An instance that keeps failing is stopped and shown `failed`.

The privileged steps (unpacking a root-owned tree, writing drop-ins and mDNS records, starting units) are done by
HeliOS's add-on manager, which runs as root; helios-api asks it over a local socket only helios-api can reach.

**What an add-on may ask of the board** (over Orion, in the `orion` group):

- **Security switch off:** every call of the board's, as any program on it.
- **On:** the calls a vision add-on is for, and no other: pipelines, the cameras' mounts and calibrations, the LEDs, and
  its own robot keys. A restart, a settings change, another add-on's removal and the like are refused
  (`crates/helios-api/src/addons.rs`, `ADD_ON_MAY`), by Orion itself first:
  an add-on is an app to it (`socket.app_groups`; Orion's `docs/comm.md`, "Apps"), so it also runs no other program's
  actions and writes no record but its own resource's. Over HTTP it gets what anyone does then: nothing, localhost included.

### 8.3 At boot

For each add-on with `enabled`: its interfaces (section 3.3) and needed claims are checked; its config is written; its
mDNS names and NT4 fragment are registered; its instances start. A failed check leaves it stopped with its state and
reason. The board's own services never wait for an add-on.

An add-on that takes the board down as it starts (more power than the supply gives, a kernel fault) would do so at
every start, and the board could never be reached to stop it. So when two boots in a row end within a minute of
starting the add-ons, the next boot starts them late: once lemnosd has counted the boot a good one (30 s up on the
Raze), one every 5 s. Two, because after three the firmware runs the image before this one, and an add-on is ruled out
first.
Their state reads `starting_late` meanwhile, and says why; `addon.enable` starts one at once. They still start by
themselves, since a robot switched off and on quickly looks the same from here. Once the add-ons have run a minute, or
the board is shut down cleanly, the count is gone. The board's own pipelines are not held back.

## 9. Atlas

### 9.1 What Atlas learns, and from where

Only `addon.list`, `addon.describe`, `addon.settings.get`, `addon.claims.get` and `addon.keys`. Atlas carries no
add-on's UI and names no add-on.

### 9.2 Every add-on's entry

Each installed add-on has an entry under its board. Its top is a standard part Atlas draws for every add-on alike,
from `addon.list` and the manifest:
- state (and why it is not running), version, the previous version;
- the interfaces it needs and whether each is met;
- its claims and what each was assigned, with the holder of an unmet exact claim and a way to change it;
- its settings, from their declarations;
- enable, disable, update, rollback, remove, logs.

Below it comes what the add-on defines: its described page, its own UI (shown inside Atlas in a frame, with an
**Open in browser** button), or nothing. An add-on with no page still has a complete entry: a program with its own UI
shows its port and network name there with nothing written for it.

### 9.3 Install and update

Atlas checks the package's signature with `addon.keys`, sends it with `addon.upload`, then calls `addon.install`. A
refusal shows the board's words (section 14).

## 10. Orion

### 10.1 The `addon-<name>` resource

- The add-on's running process is the provider of resource `addon-<name>`: topics `addon-<name>.<topic>`, actions
  `addon-<name>.<call>` as its `page.toml` declares them. Each action carries the policy of its kind (section 4.9).
- The resource exists only while the add-on runs. `addon.describe` still gives the page and calls from the installed
  tree, so Atlas can draw a stopped add-on with its controls off.
- A client with only the board's HTTP (the board's own web page) makes the same calls through `addon.call {name, call,
  args}`. helios-api sends only what the installed page declares. With the board's security switch on it holds the
  caller to the add-on's `[policy]`, an HTTP client as a peer; with it off the board is open, its add-ons too.
- Orion does not reserve the `addon-` prefix; the installer owns the name, refusing one whose resource is live.

### 10.2 The NT4 mapping fragment

- The add-on states its NT rules with `addon.nt4.set {name, publish: [rule], accept: [rule]}`. Rules are the strings of
  `nt4.publish` / `nt4.accept` (`topic:field=type@name`); a rule starting with `*` sends every sample. HeliOS accepts
  only rules whose NT names lie under a table the add-on holds by claim, and sends them to the gateway as
  `Nt4Fragment { owner: "addon-<name>", publish, accept }`, answered by `Nt4FragmentState { owner, state: active |
  refused | set aside, reason }` (Orion).
- A publish rule marked `*` goes as it changes; one not marked waits for the gateway's period (`nt4.period_ms`, 100 ms
  by default, so 10 a second). Every field that changes per frame or per result (detections, poses, targets, latency,
  timestamps, frame counters, heartbeats) is marked. An unmarked rule is named in `on_period: {"topic:field": reason}`
  with why it may wait (state, configuration), or `addon.nt4.set` refuses the fragment, so a per-frame field cannot
  become 10 a second unnoticed.
- Only an add-on whose `addon.toml` says `[nt4] fragment = true` may set one; without it `addon.nt4.set` is refused.
  Add-ons never talk to the gateway's NT4 themselves: helios-api sends the fragment from its own Orion session, as
  the board's `helios` user, the one account the image's `nt4.uids` lists. The pool accounts get no NT4 grant, so the
  claim check above cannot be gone around.
- A fragment lives as long as the session that sent it. helios-api sends every enabled add-on's again at each new
  session with the gateway (its start, a reconnect), and withdraws one (sends it with no rules) on disable or remove.
  Its state (`active`, `refused`, `set aside`) and reason show as `nt4` in that add-on's `addon.list` entry.
- Every-sample (`*`) fields are bounded at a fixed 250 values a second per field (Orion); it is not a setting.
- It is a layer beside the board's own mapping and never changes it. A fragment that collides is refused whole, naming
  the first clash. If the board's mapping later changes to clash, the board wins and the fragment is set aside until
  the clash is gone. Its state shows in the board's NT4 status.
- A value accepted from NT4 carries its own NT time, carried to the board's `CLOCK_MONOTONIC`; when the offset is not
  known it is stamped when taken.

### 10.3 mDNS

HeliOS writes `/run/orion/mdns.d/addon-<name>.conf` (root-owned, mode 0644, the format of `/etc/orion/mdns.d`) and runs
`orion mdns reload` (Orion's `MdnsDeclaredReload`, from Orion c52cb7fd); it removes the file and reloads on disable or
remove. Orion says an mDNS goodbye only for the names removed. A reload that fails is logged and the add-on runs on.

Orion probes for each name before it answers (RFC 6762), so a name another device on the network holds (a real
Limelight's `limelight.local`) is not taken, and is tried again when that device lets it go.

An add-on that stands in for a camera another program expects by name pairs an `mdns` claim with
`camera.publisher.alias {name, camera}`: HeliOS publishes `/CameraPublisher/<name>` beside the board's own entry, its
streams on that camera's preview, and the stream port (5800) serves that camera's stream at its root to a request
whose Host is `<name>.local`. Every other Host gets HeliOS's page.

Orion's full text: `/mnt/nvme-wd/coordinator/plans/orion-addon-spec-section.md`.

## 11. Board calls

Added once to `api/board.toml`, module `addons`. No call names an add-on. All are calls of helios-api's resource;
those marked change are changes under its policy.

| Call | Args | Answer | Does |
|---|---|---|---|
| `addon.list` | — | `addon_list` | every installed add-on, each with `icon` and `icon_dark` (`{type, sha256}` or null) |
| `addon.call` | `name, call, args?` | `json` | one of the add-on's own calls, as its page declares it (section 10.1); null for no answer |
| `addon.icon` | `name`, `variant` (`light` or `dark`, default light) | `addon_icon` | `{type, sha256, data_base64}`: the installed version's icon |
| `addon.keys` | — | `addon_keys` `{keys: [{id, public_key, owner, added}]}` | the keys this board trusts for add-ons, `added` by its users or the image's |
| `addon.keys.add` (change) | `public_key` (64 hex digits), `owner` | `addon_keys` | the board trusts that key too; with the security switch on, an operator's alone |
| `addon.keys.remove` (change) | `public_key` | `addon_keys` | takes back a key that was added; with the switch on, an operator's alone |
| `addon.upload` (change) | `sha256`, `offset: u64`, `total: u64`, `data_base64` | `{next, total, done}` | one chunk (at most 40,000 bytes decoded) of a package into staging; works over every link |
| `addon.install` (change) | `sha256` | `addon_installed` `{name, version, previous?, state, warnings}` | checks the staged package (section 14); unpacks it; keeps state, settings and assignments; switches `current`; starts it if enabled (a new add-on is enabled) |
| `addon.enable` / `addon.disable` (change) | `name` | `addon_state` | starts or stops it, kept across boots |
| `addon.remove` (change) | `name`, `keep_state: bool = true` | `addon_removed` | stops it; withdraws its fragment, names, content and drop-ins; returns its account and claims; deletes its directory (but `state/` when kept) |
| `addon.rollback` (change) | `name` | `addon_installed` | swaps `current` and `previous`; restarts it |
| `addon.verify` | `name` | `{ok, bad: [string]}` | checks the installed tree against its kept signature and hashes |
| `addon.logs` | `name`, `instance: ?string`, `lines: u32 = 200` | `journal` | its instances' journal |
| `addon.describe` | `name` | `addon_described` | `{name, title, version, state, page_kind, page?, page_sha256?, calls: [{name, args, ok, policy}], url?}` from the installed tree |
| `addon.settings.get` | `name` | `addon_settings` | section 6 |
| `addon.settings.set` (change) | `name`, `values: json` | `addon_settings` | section 6 |
| `addon.claims.get` | `name: ?string` | `addon_claims` | every claim: add-on, name, kind, prefer, exact, needed, assigned value or unmet, holder |
| `addon.cameras.set` (change) | `name`, `cameras: [string]` | `{name, cameras}` | the cameras the add-on holds, all of them: while it is enabled only it may change their mode and controls, and everyone still reads their frames. Given to one add-on, a camera leaves the one that had it; `[]` gives them back (Atlas's Take). Kept across a restart. An add-on that reads camera sockets (`styx-ipc`) only reads until a camera is given to it |
| `addon.claims.set` (change) | `name`, `claim`, `value: ?json`, `take: bool = false` | `addon_claims` | the user's choice: a new value, or `take` an exact value from its holder (the holder's claim becomes unmet) |
| `addon.nt4.set` (change) | `name`, `publish: [string]`, `accept: [string]`, `on_period: {field: reason}` | `{state, reason?}` | section 10.2 |

`addon_list` items: `{name, title, version, previous?, state: running | starting | starting_late | stopped | failed | needs_update,
why?, page: described | web | none, url?, page_sha256?, interfaces: [{name, range, offered?, met}], claims: [{name,
kind, value?, met}], signed_by, account, size_bytes, state_bytes, warnings: [string]}`. Atlas fetches `addon.describe` again when
`page_sha256` changes.

Topics: `addons` (the list, on every change) and `addon_config:<name>` (section 5).

As built: every answer above is typed `json` in `api/board.toml` (the named shapes come later, as additions), and the `addons` topic is published after each change call. `addon_config:<name>`
is not published yet. helios-api forwards each call to helios-addond (`/run/helios-addond/sock`, one JSON line each
way), and sends an install the board's live `addon-*` Orion resources so a new add-on cannot take one's name.

## 12. Worked example: the background service, `robot-keys`

A Rust program, static, that answers the NetworkTables keys of robot code written for Limelight's library from HeliOS's
own results. It claims a table name per camera (exact by default for the first camera, since robot code passing "" asks
for `limelight`), has settings, and a described page for its slot table.

`addon.toml`:

```toml
[addon]
format = "helios-addon"
name = "robot-keys"
title = "Robot-library keys"
version = "0.1.0"
arch = "aarch64"
boards = ["raze"]
summary = "Robot code written for Limelight's library works with this board's cameras"
icon = "icon.svg"            # beside addon.toml in the package; drawn by us
icon-dark = "icon-dark.svg"

[requires]
board-api = "^1.0"
addon-format = "^1.0"
addon-page = "^1.0"

[account]
groups = ["orion"]

[[run]]
instance = "main"
exec = "bin/robot-keys"
args = ["--config", "${CONFIG}", "--state", "${STATE}"]
reload = "watch"
memory_max = "32M"
network = false

[[claim]]
name = "table"
kind = "nt-table"
per = "camera"
prefer = "limelight-${camera}"
exact = false
needed = true
purpose = "the table robot code reads this camera under"

[[claim]]
name = "default-table"
kind = "nt-table"
prefer = "limelight"
exact = true
needed = false
purpose = "the table robot code reaches with an empty name; given to the first camera"

[[setting]]
key = "json_default"
type = "bool"
default = false
label = "Send the json dump for new slots"
help = "Costs a few kB per frame. Robot code reads it only through getLatestResults."

[[setting]]
key = "autofill"
type = "bool"
default = true
label = "Put new pipelines in the lowest free slot"

[[setting]]
key = "boot_slot"
type = "int"
default = 0
min = 0
max = 9
label = "Slot that runs at start"

[page]
kind = "described"

[policy]
write = ["local", "operator"]
destructive = ["local", "operator"]

[nt4]
fragment = true
```

`page.toml`:

```toml
format = "addon-page"
version = 1
title = "Robot-library keys"

[[call]]
name = "cameras.list"
args = []
ok = "json"
policy = "read"

[[call]]
name = "graphs.list"
args = [{ name = "camera", type = "string" }]
ok = "json"
policy = "read"

[[call]]
name = "slots.get"
args = [{ name = "camera", type = "string" }]
ok = "json"
policy = "read"

[[call]]
name = "slot.set"
args = [{ name = "camera", type = "string" }, { name = "slot", type = "u32" }, { name = "graph", type = "?string" }]
ok = "json"
policy = "write"

[[call]]
name = "slot.mark"
args = [{ name = "camera", type = "string" }, { name = "slot", type = "u32" }, { name = "mark", type = "string" }]
ok = "json"
policy = "write"

[[call]]
name = "slot.json"
args = [{ name = "camera", type = "string" }, { name = "slot", type = "u32" }, { name = "on", type = "bool" }]
ok = "json"
policy = "write"

[[call]]
name = "slot.clear"
args = [{ name = "camera", type = "string" }, { name = "slot", type = "u32" }]
ok = "json"
policy = "destructive"

[[call]]
name = "status.get"
args = [{ name = "camera", type = "string" }]
ok = "json"
policy = "read"

[[section]]
title = "Camera"
parts = [
  { kind = "select", label = "Camera", value = "camera", options = "cameras.list" },
  { kind = "help", text = "The camera's table name is set in this add-on's claims, above." },
]

[[section]]
title = "Pipelines"
span = 2
parts = [
  { kind = "table", rows = "slots.get", key = "slot", columns = [
      { kind = "text", label = "Slot", field = "slot" },
      { kind = "select", label = "Pipeline", field = "graph", options = "graphs.list", empty = "Empty", call = "slot.set", arg = "graph" },
      { kind = "choice", label = "Mark", field = "mark", options = ["auto", "manual", "kept_empty"], call = "slot.mark", arg = "mark" },
      { kind = "toggle", label = "JSON", field = "json", call = "slot.json", arg = "on" },
      { kind = "button", label = "Clear", call = "slot.clear", confirm = "Free this slot? Other slots keep their numbers." } ] },
]

[[section]]
title = "Status"
parts = [
  { kind = "status", read = "status.get", every_ms = 1000 },
  { kind = "kv", read = "status.get", items = [
      { label = "Running slot", field = "slot" },
      { label = "Robot network", field = "nt" },
      { label = "Last robot command", field = "last" } ] },
]
```

Its tree: `bin/robot-keys`, `config/defaults.toml`, `files.sha256`. Its claims, settings and controls appear in its
Atlas entry's standard part with nothing written for them; its page holds only the slot table and status.

## 13. Worked example: the program with its own UI

A vision program with its own web UI, its own Java runtime and a camera client. It links the root's libraries and reads
camera sockets, so it names `base-libs` and `styx-ipc`; it has no page of its own beyond its UI.

```toml
[addon]
format = "helios-addon"
name = "photonvision"
title = "PhotonVision"
version = "2027.0.0-beta.1530"
arch = "aarch64"
boards = ["raze"]
icon = "icon.png"            # our own drawing, not the project's logo

[requires]
board-api = "^1.0"
addon-format = "^1.0"
styx-ipc = "^5.0"
base-libs = "^1.0"

[account]
groups = ["orion", "styx"]

[[run]]
instance = "main"
exec = "bin/run"          # ${TREE}/jre/bin/java -jar ${TREE}/jar/photonvision.jar, port from HELIOS_CLAIM_WEB
args = ["--config", "${CONFIG}", "--data", "${STATE}"]
env = { JAVA_TOOL_OPTIONS = "-Xmx512m" }
memory_max = "768M"
network = true

[[run]]
instance = "leds"
exec = "bin/leds"

[[claim]]
name = "web"
kind = "port"
prefer = 5801
proto = "tcp"
purpose = "web UI"

[[claim]]
name = "streams"
kind = "port"
prefer = 1181
proto = "tcp"
purpose = "camera streams"
needed = false

[[claim]]
name = "host"
kind = "mdns"
prefer = "photonvision"
purpose = "photonvision.local"
needed = false

[[claim]]
name = "ring"
kind = "hardware"
prefer = "led-ring"
exact = true
needed = false
purpose = "drives the LED ring for its pipelines"

[[setting]]
key = "team"
type = "int"
default = 0
min = 0
max = 25599
label = "Team number"
restart = true

[[setting]]
key = "nt_server"
type = "string"
default = ""
label = "NetworkTables server (blank: from the team number)"
restart = true

[page]
kind = "web"
claim = "web"
path = "/"
```

Its tree: `jre/` (about 87 MB), `jar/photonvision.jar` (62 MB), `bin/run`, `bin/leds`, `config/` (defaults only),
`files.sha256`. Its Atlas entry shows its port, its network name, the LED ring (and who holds it), the team number and
server, and its UI in a frame.

## 14. What is refused, and the words shown

An install is checked whole before anything changes; a refused install leaves the installed version as it was. Atlas's
check before upload uses the same words.

| Check | Words |
|---|---|
| not a ustar, a member missing, extra or out of order | `not an add-on package: <what>` |
| `addon.sig` missing, with the security switch on | `not an add-on package: a member is missing` |
| `addon.sig` malformed | `the signature record is malformed: <what>` |
| key not in the board's list, with the security switch on | `signed by key <id>, which this board does not trust` |
| signature does not verify | `the signature does not match the package` |
| a member's hash | `<member> does not match its hash` |
| a file's hash, a missing or extra file | `<path> does not match the signed tree` |
| a forbidden entry in the tree | `the tree holds <path>, which an add-on may not carry` |
| `addon.toml` name or version differ from the signed ones | `addon.toml says <name> <version>; the package is signed as <name> <version>` |
| a manifest value of the wrong type, or an invalid name or version | `addon.toml: <key>: <what>` |
| a feature in `must_understand` this board lacks | `needs <feature>, which this board does not know` |
| `arch` or `boards` | `made for <arch>/<boards>; this board is <arch>/<family>` |
| a group not allowed | `asks for group <group>, which add-ons may not have` |
| no pool account free | `no add-on account is free (16 in use)` |
| `addon-<name>` not a valid Orion name, or a live resource | `the name <name> cannot be used: <why>` |
| an older version over a newer | `<version> is older than the installed <installed>; use rollback` |
| no room on `/data` | `needs <n> MB on /data; <m> MB are free` |
| an icon named that is not a plain .svg or .png beside `addon.toml` | `addon.icon: \`<file>\` is not an icon: an .svg or .png file beside addon.toml` |
| an icon that breaks a rule (section 4.1) | `the icon <file> is refused: <why>` (for example `it holds a script`, `<w> by <h> pixels; a PNG icon is at most 256 by 256`, `it refers outside itself (href)`) |

Not refusals: an interface out of range (installed, `needs_update`), an unmet claim (installed, shown with its
holder), a missing required add-on (installed, `needs_update` naming it).

## 15. Where add-on sources live

An add-on HeliOS builds keeps its sources in this repository, in two places:

- `addons/<name>/`: its own code (a Cargo workspace of its own, never a member of `crates/`), any overlay or
  packaging it needs, its tests, and `check.sh`, the add-on's lane (`scripts/check.sh addon <name>`). No upstream
  source, jars or images are committed; the build fetches them pinned by hash.
- `devices/addons/<name>/`: its Gaia product and component(s) and their `gaia.lock` (the `signed-archive` recipe,
  section 2). The devices lane reads only `devices/products/`, so an add-on's change runs its own lane and no other.

An add-on there is built for the interface ranges its manifest declares (section 3.3), not for the commit it sits
beside: a board on any HeliOS that meets those ranges takes it, and a HeliOS change that keeps them needs no rebuild.

## 16. Who builds what

| Part | Owner |
|---|---|
| `gaia.package.signed-archive`, the `signed-archive` recipe, `@setting:` in members and `depends` | Gaia |
| the board calls, the add-on manager, the checks, the layout, the template, the account pool, claims, settings, content pickup, interfaces and the gate's compatibility test | HeliOS |
| each add-on's entry (the standard part), the one page renderer, the contract check from `addon.describe`, the check before upload | Atlas |
| `Nt4Fragment`, the accepted value's time, `mdns.declared_runtime` and `mdns.declared.reload` | Orion |
