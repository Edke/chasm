#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}"
ANDROID_JAR="${ANDROID_JAR:-$SDK/platforms/android-36/android.jar}"
D8="${D8:-$SDK/build-tools/36.0.0/d8}"

if [[ ! -f "$ANDROID_JAR" ]]; then
    echo "missing android.jar at $ANDROID_JAR" >&2
    exit 1
fi
if [[ ! -x "$D8" ]]; then
    echo "missing d8 at $D8" >&2
    exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

javac -source 8 -target 8 -cp "$ANDROID_JAR" -d "$TMP" "$DIR/GuestHelper.java"
"$D8" --lib "$ANDROID_JAR" --min-api 30 --output "$TMP" "$TMP"/*.class
cp "$TMP/classes.dex" "$DIR/guest.dex"
ls -la "$DIR/guest.dex"
