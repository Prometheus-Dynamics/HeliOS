#!/usr/bin/env bash
# The add-on's package, built and signed by Gaia from devices/addons/photonvision:
#
#   run.sh helios-addons addons/photonvision/packaging/build.sh build <out dir>
#   run.sh helios-addons addons/photonvision/packaging/build.sh lock
#
# build: the signed file, copied into <out dir>. ATLAS_BENCH_SEED_FILE and ATLAS_BENCH_PUBKEY_FILE name the key's
# files; Gaia reads them and nothing else does. lock: writes gaia.lock again after a source changed.
# PV_CLONES (default /mnt/nvme-wd/agy/wt) holds clones of Eidos, Styx and Lemnos, asked before GitHub. Gaia is the
# one devices/gaia.lock pins (scripts/gaia-pin.sh; ATLAS_GAIA_CACHE says where it is).
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
usage() { sed -n '2,10p' "$0" >&2; exit 2; }
# shellcheck source=/dev/null
source "$repo/scripts/version-rule.sh"
# shellcheck source=/dev/null
source "$repo/scripts/gaia-pin.sh"
gaia_pinned "$repo"
product="$repo/devices/addons/photonvision/product.toml"
local_clones=()
for name in Eidos Styx Lemnos; do
    clone="${PV_CLONES:-/mnt/nvme-wd/agy/wt}/${name,,}"
    [ -d "$clone" ] && local_clones+=(--git-local "https://github.com/Prometheus-Dynamics/$name.git=$clone")
done
case "${1:-}" in
    lock)
        [ $# -eq 1 ] || usage
        "$GAIA" lock "$product" "${local_clones[@]}"
        ;;
    build)
        [ $# -eq 2 ] || usage
        : "${ATLAS_BENCH_SEED_FILE:?}" "${ATLAS_BENCH_PUBKEY_FILE:?}"
        recipes="$(gaia_recipes "$product")"
        started="$(date +%s%N)"
        "$GAIA" build "$product" --recipes "$recipes" --jobs 6 "${local_clones[@]}"
        record="$(gaia_run_record "$product" "$(dirname "$GAIA_STORE")/runs" "$started")"
        python3 -I - "$record" "$GAIA_STORE" "$product" "$2" <<'PY'
import hashlib, json, os, shutil, sys, tomllib
record, store, product, out = sys.argv[1:]
sha = json.load(open(record))["outputs"]["photonvision.package"]["object"].rsplit(":", 1)[1]
version = tomllib.load(open(product, "rb"))["images"][0]["settings"]["version"]
os.makedirs(out, exist_ok=True)
to = os.path.join(out, "photonvision-%s-aarch64.addon" % version)
shutil.copyfile(os.path.join(store, "objects", "file", sha[:2], sha), to)
with open(to, "rb") as fh:
    got = hashlib.file_digest(fh, "sha256").hexdigest()
if got != sha:
    sys.exit("build.sh: %s is not the file the build recorded (%s)" % (to, sha))
print(to, os.path.getsize(to), got)
PY
        ;;
    *) usage ;;
esac
