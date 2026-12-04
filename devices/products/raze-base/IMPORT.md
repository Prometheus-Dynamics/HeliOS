# Building an app image on raze-base

raze-base is the Raze's OS: the board, the kernel, Lemnos (lemnosd, lemnos.ko, the board file), Orion and the
read-only slot it all boots from. An app image (PhotonVision, HeliOS) is raze-base plus the app: the app's program,
its unit, its user and its packages. This file is the contract an app product builds on (coordinator's ruling
2026-11-29).

## How a product takes raze-base

An app product **extends** raze-base (Gaia `docs/extends.md`) and writes only what it adds. The checked example is
[products/raze-app-example](../raze-app-example/product.toml): check-devices plans it, and plans the same product written
out whole ([merged-by-hand.toml](../raze-app-example/merged-by-hand.toml)), and requires the two plans to be identical.

- Pin Atlas next at a fixed relative path in the app's repository (a git submodule, for example `atlas/`).
- The app's product.toml:

  ```toml
  version = 1
  extends = "../../atlas/devices/products/raze-base/product.toml"
  name = "photonvision"
  description = "..."

  [components]
  photonvision = "components/photonvision/component.toml"

  [[images]]
  name = "raze-base"              # the base image's name: this entry adds to it
  components = ["photonvision"]
  os = { fragments = ["os/app.fragment"] }   # optional: appended after raze-base's

  [images.settings]
  product = "photonvision"
  id = "photonvision"
  ```

- Gaia merges it: raze-base's paths stay relative to raze-base's file; `[components]` and `[sources]` add names (a name
  raze-base has already is an error); the image entry appends its lists; a settings key replaces raze-base's. The board,
  the recipe and the OS provider and source are raze-base's. `gaia lock` records raze-base as `extends.raze-base`.
- Nothing that extends a product can take a component out. raze-base is the clean base: the bench components
  (`bench-comm-root`, the comm core as root, and `bench-trial-deadman`, the bench's way back) are in
  [products/raze-bench](../raze-bench/product.toml), which extends raze-base as an app does. `raze-orion-ssh` (the way
  in over SSH: Orion's own server, logins through Orion's trust store) is in raze-base.
- The image keeps raze-base's name, so build settings are `--setting raze-base.<key>=`. Set your own `product` and `id`.
- A shipped app image is signed with a released key, not the bench key: set `sign_key_id` (and the board's `[security]`
  keys list, `raze-lemnos-board`'s `slot-keys`, must carry that key).
- Copy raze-base's [os/data-owners](os/data-owners) and [script-commands](script-commands) into your product and add your
  lines; the checks read the product's own copy when it has one, raze-base's otherwise.

## What the app adds

**A component** with its program, its systemd unit as a `[[services]]` entry with `enable = true`, and its own user:

```toml
[[users]]
name = "photonvision"
uid = 950                      # a fixed id: every owner of files on /data has one
group = "photonvision"
groups = ["appdata", "orion"]
home = "/data/app"
```

- Its ids go in the app product's own copy of [os/data-owners](os/data-owners): raze-base's lines and one for the app's
  user (any user that can own files on /data has a fixed id, so an update never orphans its files; ids 900 to 904 are
  taken). check-devices holds the components' users to that table, and check-slot-users.sh the built root.
- `appdata` (gid 904, declared by `raze-base-files`) writes the app's data.
- `orion` (gid 901, declared by `orion`) reaches the comm core's socket, `/run/orion/orion.sock` (mode 0660, group
  orion). That is how a program on the board talks to Orion: no Orion setting is needed for it.

**Its data on /data.** The root is read-only EROFS; `/data` is the board's data partition (label `lemnos-data`).
The app's places are:

| Directory | Owner | Made by | Through Orion's files service |
| --- | --- | --- | --- |
| `/data/app` | root:appdata 2770 | raze-base-files (the comm core's drop-in, before node logic starts) | root `app`, rw |
| `/data/calibrations` | root:appdata 2770 | the same | root `calibrations`, rw |
| `/var/log` | (the journal, kept on /data) | board-journal.service | root `logs`, ro |

Setgid, so what is made inside keeps the group; Orion's node logic writes with umask 0007, so a file a client
places is 0660 in group appdata, which the app reads and writes. Everything else on `/data` is Lemnos's (the slots)
and Orion's (its state): an app does not write there.

**Orion lines, only when it needs more.** The ways in (port 9200 and mDNS on `lemnos0` and `end0`), the clock and the
three file roots are raze-base's product lines (`raze-base-files`: `30-raze-ways-in.conf`, `30-raze-file-roots.conf`).
An app that wants another file root adds a drop-in on `orion-node.service` with
`Environment="ORION_FILES_ROOT_<NAME>=<directory> rw|ro"`, and makes the directory itself.

**Its packages** in its own OS fragment: `os = { fragments = ["os/app.fragment"] }` on its image entry (for example the
JRE for PhotonVision). It is appended after raze-base's `os/raze.fragment`, which is the board's; the app's adds to it.
