# The version and slot id of a slot-boot image: THE ONE RULE'S ONE PLACE. Sourced (not run) by
# scripts/build-product.sh, scripts/check-devices.sh and scripts/check-config-only.sh.
#
#   version  the build's own: <release>-dev.<commit count>+<commit>, the Atlas dev scheme of dev's
#            scripts/version.sh (and scripts/build-version.rs): count = `git rev-list --count HEAD`, commit =
#            `git rev-parse --short=8 HEAD`, release = crates/Cargo.toml's [workspace.metadata.helios] release.
#            A tree with tracked changes is refused, naming the changed paths: its commit would not be what the
#            image holds (coordinator's ruling 2026-11-14: no `.dirty` mark, which would give two different images
#            one name prefix and complicate the slot id rule; a WIP commit is the way).
#   slot     <product>-<version>, every `+` read as `-`, lowercased (Lemnos: [a-z0-9._-], 1..64 bytes).
#   CHECK_VERSION  the TEST value the checks plan with. It is not a release and names no commit.
#
# The product.toml [images.settings] does NOT set version or slot, nor a firmware image's firmware_version: Gaia
# takes them as `--setting` (IMAGE.NAME=VALUE, for a parameter the product leaves unset), from slot_settings_args
# below. A firmware's version is the same rule's version (helios-mcu's OTA manifests and fleet release carry it).

CHECK_VERSION="2026.1.0-dev.0+check"

# Where the scripts keep what they build and cache (the pinned Gaia and Lemnos, kept check results, the Gaia
# store): under the build folder when one is set ($CARGO_TARGET_DIR, as a shared build runner sets it), so
# nothing big lands on the system disk; else the user's cache.
helios_cache_root() { echo "${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/atlas}"; }

slot_id_for() {  # <product> <version> -> the slot id
  local v=${2//+/-}
  printf '%s-%s' "$1" "${v,,}"
}

atlas_version() {  # <repo dir> -> the Atlas dev version of its HEAD (prints it; non-zero with a reason on stderr)
  if [[ -n ${HELIOS_VERSION:-} ]]; then
    printf '%s\n' "$HELIOS_VERSION"
    return 0
  fi
  local root=$1 release count commit sep
  local changed
  changed=$(git -C "$root" status --porcelain --untracked-files=no 2>/dev/null | cut -c4- | tr '\n' ' ')
  if [[ -n $changed ]]; then
    echo "version-rule: $root has uncommitted changes in: ${changed% }. The version names a commit, and these are not in it: commit first (a WIP commit is fine)" >&2
    return 1
  fi
  release=$(sed -n '/^\[workspace.metadata.helios\]/,/^\[/s/^release *= *"\(.*\)"/\1/p' "$root/crates/Cargo.toml")
  if [[ -z $release ]]; then
    release=$(sed -n '/^\[workspace.metadata.atlas\]/,/^\[/s/^release *= *"\(.*\)"/\1/p' "$root/crates/Cargo.toml")
  fi
  if [[ -z $release ]]; then
    echo "version-rule: $root/crates/Cargo.toml has no [workspace.metadata.helios] or [workspace.metadata.atlas] release" >&2
    return 1
  fi
  if ! count=$(git -C "$root" rev-list --count HEAD) || ! commit=$(git -C "$root" rev-parse --short=8 HEAD); then
    echo "version-rule: $root is not a git checkout: no commit count or commit to version it with" >&2
    return 1
  fi
  if [[ $release == *-* ]]; then sep=.; else sep=-; fi
  printf '%s%sdev.%s+%s\n' "$release" "$sep" "$count" "$commit"
}

# The product whole: a product that extends another (Gaia's `extends`, docs/extends.md) writes only what it adds, so its
# recipe, image and settings are read from the merged product (scripts/product-view.py), as Gaia builds it.
version_rule_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
product_whole() {  # <product.toml> -> the merged product's text
  if grep -q '^extends = ' "$1"; then
    python3 -I "$version_rule_dir/product-view.py" --merged "$1"
  else
    cat "$1"
  fi
}

slot_product() {  # <product.toml> -> the product name its [images.settings] gives (the slot's product)
  # awk reads to the end (no `exit`): an early exit closed the pipe while product_whole's cat still wrote (a pipe is cut
  # to one page once a user holds many, so a 14 KB product takes several writes), cat died of SIGPIPE ("write error:
  # Broken pipe"), and under pipefail the slot settings were lost (gate 3575377c, 2026-12-01, under load).
  product_whole "$1" | awk '/^\[images\.settings\]/ { on = 1; next } /^\[/ { on = 0 } on && !found && /^product = "/ { split($0, a, "\""); found = a[2] } END { if (found != "") print found }'
}

# The --setting arguments a product's images take from the rule, one token per line (read with mapfile): for a
# slot-boot product's image --setting IMAGE.version=VERSION, --setting IMAGE.slot=SLOT (slot-boot and slot-disk declare
# both); for every firmware image (a recipe of the esp-flash-ota family, which declares firmware_version)
# --setting IMAGE.firmware_version=VERSION; for every package image (recipe ipk or ipk-bin, whose `version` its
# components' `[package] version = "@setting:version@"` reads) --setting IMAGE.version=VERSION. A product with none
# of these gets none.
slot_settings_args() {  # <product.toml> <version> -> one token per line
  local product=$1 version=$2 image pname slot whole
  whole=$(product_whole "$product") || { echo "version-rule: $product could not be read whole (above)" >&2; return 1; }
  # awk reads to the end, as slot_product's does (no early exit into a pipe).
  awk -v v="$version" '
    /^\[\[images\]\]/ { name = ""; next }
    /^\[/ { next }
    $1 == "name" && name == "" { name = $3; gsub(/"/, "", name) }
    $1 == "recipe" && $3 ~ /^"esp-flash-ota(-prebuilt)?"$/ { printf "--setting\n%s.firmware_version=%s\n", name, v }
    $1 == "recipe" && $3 ~ /^"ipk(-bin)?"$/ { printf "--setting\n%s.version=%s\n", name, v }
  ' <<<"$whole"
  grep -qE '^recipe = "slot-(boot|disk)"' <<<"$whole" || return 0
  image=$(awk '/^\[\[images\]\]/ { on = 1; next } /^\[/ { on = 0 } on && $1 == "name" { gsub(/"/, "", $3); print $3; exit }' <<<"$whole")
  pname=$(slot_product "$product")
  [[ -n $image && -n $pname ]] || { echo "version-rule: $product names no image or no settings product" >&2; return 1; }
  slot=$(slot_id_for "$pname" "$version")
  printf '%s\n' --setting "$image.version=$version" --setting "$image.slot=$slot"
}

# A build's own Gaia run record: the product's record that started at or after t0 (ns), with the newest end, finished.
# The product's newest record is not this build when another session built it after this one started (2026-11-29).
gaia_run_record() {  # <product.toml> <runs dir> <t0 ns> -> the record's path
  python3 -I - "$1" "$2" "$3" <<'PY'
import glob, json, os, sys
product, runs, t0 = sys.argv[1], sys.argv[2], int(sys.argv[3])
recs = []
for f in glob.glob(os.path.join(runs, "*.json")):
    try: r = json.load(open(f))
    except (OSError, ValueError): continue
    if os.path.realpath(r.get("product", "")) == os.path.realpath(product) and r.get("start_ns", 0) >= t0:
        recs.append((r.get("end_ns", 0), f, r))
if not recs: sys.exit(f"no run record of {product} started at or after this build in {runs}")
_, rec, run = max(recs)
if run.get("outcome") != "done": sys.exit(f"{rec}: this build's run record is not finished: {run.get('outcome')}")
print(rec)
PY
}
