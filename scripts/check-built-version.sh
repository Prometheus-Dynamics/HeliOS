#!/usr/bin/env bash
# Whether what a build made says the build's own version: the version clients read (helios-api's /v1/info and
# snapshot `version`, an MCU board's `version`) is the one scripts/version-rule.sh gives the build, never the crate's
# version or a fallback. Run by scripts/build-product.sh on what it built.
#
#   scripts/check-built-version.sh <version> firmware <file>   an MCU firmware image (helios_mcu::FW_VERSION)
#   scripts/check-built-version.sh <version> ipk <file>        an ipk holding usr/bin/helios-api
#   scripts/check-built-version.sh <version> erofs <file>      a slot root (EROFS) holding usr/bin/helios-api
#   scripts/check-built-version.sh --self-test                 on small files made here; the gate runs it
#
# Refused:
#   - a version that is not the rule's: <release>-dev.<count>+<8 hex digits> (CHECK_VERSION's `+check` included,
#     for the checks' own plans);
#   - a holder that does not carry the version's exact bytes, or carries the fallback of a build that was given none
#     (`unversioned`), or, for helios-api, has no binary where it is installed.
set -uo pipefail

FALLBACK="unversioned"
RULE='^[0-9]+\.[0-9]+\.[0-9]+-dev\.[0-9]+\+([0-9a-f]{8}|check)$'

# The bytes that say the version: the holder itself, or the helios-api binary in it, on stdout.
holder_bytes() {  # <kind> <file>
  case $1 in
    firmware) cat -- "$2" ;;
    ipk)
      local data z
      data=$(ar t "$2" 2>/dev/null | grep -m1 -E '^data\.tar\.(gz|xz|zst)$') || return 1
      case $data in *.gz) z=--gzip ;; *.xz) z=--xz ;; *) z=--zstd ;; esac
      ar p "$2" "$data" | tar -xO "$z" --wildcards -f - '*usr/bin/helios-api' 2>/dev/null ;;
    erofs) dump.erofs --cat --path=/usr/bin/helios-api -- "$2" 2>/dev/null ;;
    *) echo "check-built-version: no kind $1 (firmware, ipk or erofs)" >&2; return 2 ;;
  esac
}

check() {  # <version> <kind> <file>
  local version=$1 kind=$2 file=$3 tmp rc=0
  [[ $version =~ $RULE ]] || { echo "check-built-version: $version is not the version rule's (<release>-dev.<count>+<commit>)" >&2; return 1; }
  [[ -f $file ]] || { echo "check-built-version: no file at $file" >&2; return 1; }
  tmp=$(mktemp)
  holder_bytes "$kind" "$file" >"$tmp"
  local got=$?
  if [[ $got -eq 2 ]]; then rm -f "$tmp"; return 1; fi
  if [[ ! -s $tmp ]]; then
    echo "check-built-version: $file ($kind) holds no helios-api binary at /usr/bin/helios-api" >&2; rm -f "$tmp"; return 1
  fi
  if ! grep -qaF -- "$version" "$tmp"; then
    echo "check-built-version: $file ($kind) does not say the build's version $version" >&2; rc=1
  fi
  if grep -qaF -- "$FALLBACK" "$tmp"; then
    echo "check-built-version: $file ($kind) carries \`$FALLBACK\`: it was built without the version" >&2; rc=1
  fi
  rm -f "$tmp"
  [[ $rc -eq 0 ]] && echo "check-built-version: $(basename -- "$file") ($kind) says $version"
  return $rc
}

self_test() {
  local tmp rc=0 v="2026.1.0-dev.1148+0123abcd"
  tmp=$(mktemp -d)
  printf 'head\0%s\0tail' "$v" >"$tmp/good.image"
  printf 'head\0%s\0tail' "0.1.0-next" >"$tmp/crate.image"
  printf 'head\0%s\0%s\0' "$v" "$FALLBACK" >"$tmp/fallback.image"
  check "$v" firmware "$tmp/good.image" >/dev/null 2>&1 || { echo "check-built-version: self-test: a firmware with the version was refused" >&2; rc=1; }
  check "$v" firmware "$tmp/crate.image" >/dev/null 2>&1 && { echo "check-built-version: self-test: a firmware with the crate's version passed" >&2; rc=1; }
  check "$v" firmware "$tmp/fallback.image" >/dev/null 2>&1 && { echo "check-built-version: self-test: a firmware with the fallback passed" >&2; rc=1; }
  check "0.1.0-next" firmware "$tmp/crate.image" >/dev/null 2>&1 && { echo "check-built-version: self-test: a version off the rule passed" >&2; rc=1; }
  check "2026.1.0-dev.0+check" firmware "$tmp/good.image" >/dev/null 2>&1 && { echo "check-built-version: self-test: another build's version passed" >&2; rc=1; }
  # An ipk as opkg reads one: an ar archive of debian-binary, control.tar.gz and data.tar.gz.
  local make_ipk
  make_ipk() {  # <name> <helios-api bytes, or empty for none>
    local d=$tmp/$1
    mkdir -p "$d/data/usr/bin" "$d/control"
    [[ -z $2 ]] || printf '%s' "$2" >"$d/data/usr/bin/helios-api"
    [[ -n $2 ]] || printf 'x' >"$d/data/usr/bin/other"
    printf 'Package: x\n' >"$d/control/control"
    printf '2.0\n' >"$d/debian-binary"
    tar -czf "$d/data.tar.gz" -C "$d/data" ./usr
    tar -czf "$d/control.tar.gz" -C "$d/control" ./control
    (cd "$d" && ar rc "$tmp/$1.ipk" debian-binary control.tar.gz data.tar.gz)
  }
  make_ipk good "elf $v elf"
  make_ipk crate "elf 0.1.0-next elf"
  make_ipk none ""
  check "$v" ipk "$tmp/good.ipk" >/dev/null 2>&1 || { echo "check-built-version: self-test: an ipk whose helios-api says the version was refused" >&2; rc=1; }
  check "$v" ipk "$tmp/crate.ipk" >/dev/null 2>&1 && { echo "check-built-version: self-test: an ipk whose helios-api says the crate's version passed" >&2; rc=1; }
  check "$v" ipk "$tmp/none.ipk" >/dev/null 2>&1 && { echo "check-built-version: self-test: an ipk without helios-api passed" >&2; rc=1; }
  rm -rf "${tmp:?}"
  [[ $rc -eq 0 ]] && echo "check-built-version: self-test: a holder with the build's version passes; the crate's version, the fallback, another build's version, a version off the rule and a missing helios-api are refused"
  return $rc
}

case ${1:-} in
  --self-test) self_test ;;
  "" | -h | --help) sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
  *) [[ $# -eq 3 ]] || { echo "usage: check-built-version.sh <version> firmware|ipk|erofs <file>" >&2; exit 2; }
     check "$@" ;;
esac
