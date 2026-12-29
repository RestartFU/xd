#!/usr/bin/env bash
# Refresh the input to sips and iconutil when the app artwork changes.
set -euo pipefail
cd "$(dirname "$0")/.."

source_svg=data/icons/hicolor/scalable/apps/com.restartfu.Xd.svg
icon=installer/macos/xd.png

case "$*" in
  --check)
    if ! shasum -a 256 "$source_svg" "$icon" | cmp -s - "$icon.sha256"; then
      echo "Regenerate the macOS icon with scripts/build-macos-icon.sh" >&2
      exit 1
    fi
    ;;
  "")
    rsvg-convert -w 1024 -h 1024 "$source_svg" -o "$icon"
    shasum -a 256 "$source_svg" "$icon" > "$icon.sha256"
    ;;
  *)
    echo "usage: $0 [--check]" >&2
    exit 2
    ;;
esac
