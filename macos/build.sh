#!/bin/sh
set -eu
out=${1:?usage: build.sh OUTPUT_DIRECTORY [swiftc flags...]}
shift
mkdir -p "$out"
app=$(cd "$out" && pwd)/'Tend Restore.app'
cd "$(dirname "$0")"
mkdir "$app"
mkdir -p "$app/Contents/MacOS"
cp Info.plist "$app/Contents/"
swiftc -swift-version 6 -O "$@" main.swift Dialogs.swift Restore.swift -o "$app/Contents/MacOS/TendRestore"
