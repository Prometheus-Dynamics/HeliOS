#!/usr/bin/env bash
# List serial ports that belong to our Waveshare ESP32 boards:
# - Native Espressif USB-Serial-JTAG devices (USB vendor 303a)
# - Explicitly allowlisted Waveshare ESP32-P4-WIFI6-POE-ETH CH343P bridge
#   (1a86:55d3, serial 5CF7193675 — user-approved 2026-11-26; 1a86:55d2 and all
#   other non-303a ports remain strictly blocked).
# Only these ports may be opened by the team. Exits 1 if none are present.
set -euo pipefail
found=0
for tty in /dev/ttyACM* /dev/ttyUSB*; do
  [ -e "$tty" ] || continue
  dev="$(readlink -f "/sys/class/tty/$(basename "$tty")/device")" || continue
  usb="$dev"
  while [ "$usb" != "/" ] && [ ! -f "$usb/idVendor" ]; do usb="$(dirname "$usb")"; done
  [ -f "$usb/idVendor" ] || continue
  vid="$(cat "$usb/idVendor")"; pid="$(cat "$usb/idProduct")"
  serial="$(cat "$usb/serial" 2>/dev/null || echo '-')"
  allowed=0
  if [ "$vid" = "303a" ]; then
    allowed=1
  elif [ "$vid" = "1a86" ] && [ "$pid" = "55d3" ] && [ "$serial" = "5CF7193675" ]; then
    allowed=1
  fi
  [ "$allowed" = 1 ] || continue
  product="$(cat "$usb/product" 2>/dev/null || echo '-')"
  printf '%s\t%s:%s\t%s\t%s\n' "$tty" "$vid" "$pid" "$serial" "$product"
  found=1
done
[ "$found" = 1 ] || { echo "no allowlisted Waveshare ESP32 serial ports present" >&2; exit 1; }
