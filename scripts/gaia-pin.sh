# The Gaia at the commit devices/gaia.lock names, as scripts/check-devices.sh builds it into its cache. Sourced (not
# run) by scripts/build-product.sh and scripts/check.sh, after scripts/version-rule.sh (helios_cache_root).
#
#   gaia_pinned <repo>          sets GAIA (the binary), GAIA_LINE (its --version line), GAIA_DIR (the pin's cache:
#                               bin/ and the checkout src/); non-zero with the reason on stderr when there is none
#   gaia_recipes <product.toml> the recipes a product builds with: its own recipes/ beside it, else Gaia's
#
# ATLAS_GAIA_CACHE is the cache, else <cache root>/gaia; GAIA_BIN a binary to use instead (it must print the pin).

gaia_pinned() {  # <repo>
  local lock=$1/devices/gaia.lock commit
  commit=$(sed -n 's/^commit = "\(.*\)"$/\1/p' "$lock")
  if [[ ! $commit =~ ^[0-9a-f]{40}$ ]]; then
    echo "gaia-pin: $lock has no full commit" >&2
    return 1
  fi
  GAIA_DIR=${ATLAS_GAIA_CACHE:-$(helios_cache_root)/gaia}/$commit
  GAIA=${GAIA_BIN:-$GAIA_DIR/bin/gaia}
  if [[ ! -x $GAIA ]]; then
    echo "gaia-pin: no gaia binary at $GAIA: run scripts/check-devices.sh first (it builds Gaia at the pin), or set GAIA_BIN" >&2
    return 1
  fi
  GAIA_LINE=$("$GAIA" --version 2>&1 | head -1 || true)
  if [[ $GAIA_LINE != *"($commit)"* ]]; then
    echo "gaia-pin: $GAIA prints '$GAIA_LINE', not the commit devices/gaia.lock names ($commit)" >&2
    return 1
  fi
}

gaia_recipes() {  # <product.toml>, after gaia_pinned
  local own
  own=$(dirname "$1")/recipes
  if [[ -d $own ]]; then
    echo "$own"
  elif [[ -d $GAIA_DIR/src/recipes ]]; then
    echo "$GAIA_DIR/src/recipes"
  else
    echo "gaia-pin: no recipes at $GAIA_DIR/src/recipes: run scripts/check-devices.sh first (it fetches Gaia's checkout)" >&2
    return 1
  fi
}
