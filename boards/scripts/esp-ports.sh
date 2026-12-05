#!/usr/bin/env bash
# List serial ports that belong to our Waveshare ESP32 boards:
# - Native Espressif USB-Serial-JTAG devices (USB vendor 303a)
# - Explicitly allowlisted Waveshare ESP32-P4-WIFI6-POE-ETH CH343P bridge
#   (1a86:55d3, serial 5CF7193675 — user-approved 2026-11-26; 1a86:55d2 and all
#   other non-303a ports remain strictly blocked).
# Only these ports may be opened by the team. Exits 1 if none are present.
#
# The bench's boards by USB serial (the key: /dev/ttyACM numbers change from boot to boot):
#   ESP32-S3-LCD-3.16    B8:1F:3F:CA:F0:54
#   ESP32-S3-LCD-1.47B   7C:0C:5F:49:90:08
#   ESP32-C5-LCD-1.47    CC:68:C7:15:57:30   (esp32c5 v1.2)
#   ESP32-C3-LCD-1.47    9C:CC:01:D7:D8:B4   (esp32c3 v1.1)
#   ESP32-P4-WIFI6-POE-ETH  CH343 1a86:55d3 serial 5CF7193675   (esp32p4 v3.2, MAC e8:f6:0a:e8:84:df)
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
