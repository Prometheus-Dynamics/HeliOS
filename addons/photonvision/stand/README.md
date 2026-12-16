# PhotonVision's page on a PC, for filming

The add-on's own start program, stock PhotonVision and our adapter, on this PC. Its camera is a
folder of PNG frames that Styx's test camera replays. No real camera is touched and no board is
connected to. Run from this tree's root.

1. Build the add-on's tree and Styx's service (the lane does both):

   ```bash
   ATLAS_GAIA_CACHE=/mnt/nvme-wd/agy/target/helios/gaia /mnt/nvme-wd/coordinator/bin/run.sh helios-addons scripts/check.sh addon photonvision
   ```

2. Start it, and leave it running; Ctrl-C stops it all:

   ```bash
   T=/mnt/nvme-wd/agy/target/helios-addons/addon-photonvision; python3 addons/photonvision/stand/stand.py /mnt/nvme-wd/agy/video/promo2/addons/work/field --styx $T/styx-wire/436be7aa5264e11b8adfec98db9606424cf52f81/bin/styx-service --tree $T/start-test/tree --state /mnt/nvme-wd/t/pv-stand
   ```

3. Open <http://127.0.0.1:5801/#/dashboard> once it prints that address.

Ports: 5801 the page, 1181 the camera's picture, 1182 the picture with the tags drawn on. All three
must be free: stop any other PhotonVision first. `--state` must be a short path of its own; a new
one starts PhotonVision from nothing, and the first start sets it up (camera on, lens calibration
in, 3D on).

The recording is `addons/work/field` of the video: 1280x800 frames of Atlas's simulated field, whose
lens is 54° from top to bottom. For another recording, give its folder and its lens (`--fov`): with
the wrong one the 3D boxes do not sit on the tags.

Nothing on the page reaches this PC. Reboot Device is refused by the add-on's own start program, as
on a board; and under that, `guarded.sh` gives PhotonVision a view of this PC where `reboot`,
`shutdown` and `systemctl` only write their names to `power.log` and the sockets that take such
requests are missing. The lane presses the button and reads that file. Restart Software ends
PhotonVision itself and nothing else; here that ends the stand.

A copy of the tree keeps a lane run from replacing it under you: copy `$T/start-test/tree` and give
the copy as `--tree`.

## What it shows

The dashboard: the picture with a 3D box and axes on each tag, and a table of each tag's number,
distance and angle, changing as the camera moves.

## What looks wrong on camera

These are stock PhotonVision's own page, which the add-on leaves as it is:

| What | Do |
|---|---|
| "Set up some cameras to get started!" flashes as the dashboard first loads | Start the shot after it, or load another tab first and click Dashboard |
| The picture's caption shows until its first frame | The same |
| "Unknown Camera:" before a camera's name on Camera Matching | Do not film that tab with a camera not yet activated |
| The pipeline is called "New Pipeline" | Rename it with the menu beside it |
| "Low Latency Mode" cannot be switched | Leave it: the page does not know a USB camera for one |

And these are the stand's:

| What | Why | Do |
|---|---|---|
| "Not connected to NetworkTables Server!", in red, bottom left | No team number is set, so there is no robot: true, and the Settings page says so | Crop it, or Compact the side bar (the red icon stays) |
| The picture with the boxes is grey | Stock PhotonVision draws on the grey frame it searched | Nothing; a real one looks so |
| The frame rate and latency over the picture | They are this PC's, and its load's | Crop them, and quote neither |
| Tag 18's box comes and goes | It is turned away from the camera for part of the recording (19 and 20 are boxed all through) | Nothing, or cut to where all three are |
| Settings page: "address is not set", "Linux AARCH64", CPU 99 %, "Unknown" | No team number is set, and the board's platform is named here too | Do not film the Settings page |
| The sliders under the picture do nothing to it | It is a recording | Do not move one on camera |

A real camera's picture was near black by default: its exposure was set in the wrong unit. USB
cameras are right since 2027.0.0-alpha-2.3 (seen on Raze #2) and ribbon cameras since alpha-2.4
(checked on the test camera, `tests/exposure/`, not yet on a board).
