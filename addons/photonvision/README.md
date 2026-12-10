# The PhotonVision add-on

Stock PhotonVision on HeliOS: an unmodified upstream PhotonVision release jar (pinned in
`upstream.toml`, byte-identical to the release) running beside HeliOS as a HeliOS add-on, with
our native adapter standing where its native libraries are.

- `adapter/`: the Rust library that stands in for the natives PhotonVision's Java loads (OpenCV's
  Java API, WPILib's AprilTag JNI; cscore's and photon-targeting's JNI next), over Eidos and Styx.
  Its JNI exports are generated from the natives the pinned jar declares; anything not provided
  throws an exception naming the function. `adapter/tools/natives.py check` fails the build on a
  native PhotonVision's bytecode can reach that is neither implemented nor listed as pending.
- `overlay/`: builds `overlay.jar`, our `ResourceInformation.json` and our libraries at the jar's
  native paths. PhotonVision runs as `java -cp overlay.jar:photonvision-<pin>.jar
  org.photonvision.Main`; its own loader then extracts ours where we replace a library and theirs
  otherwise, and never extracts what we leave out.
- `packaging/`: the HeliOS add-on manifest, the launch line and the runtime recipe.
- `tests/`: the replay against the pinned jar: stock natives, the adapter, and the truth (tags
  rendered by the AprilTag library at known poses).

Its Gaia product and component are in `devices/addons/photonvision/`.

Kept small: no upstream source, jars, images or calibration files are committed. Everything
fetched is pinned by hash in `upstream.toml` (and in the lab's downloads.md when fetched). The one
generated file committed is `adapter/natives.list`, every native the jars declare: it is generated
from the pinned jar (`adapter/tools/natives.py declare`), which an offline build doesn't have.
`natives.table` and `pending.list` are written by hand.

Licence: GPL-2.0-or-later, as the rest of HeliOS (`LICENSE` at the repository root). PhotonVision
itself is GPL-3.0; the add-on runs it unmodified.
