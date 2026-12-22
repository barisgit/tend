#!/bin/sh
# Test the real marker -> confirmation -> CLI path without installing or registering the app.
set -eu
cd "$(dirname "$0")/.."
d=$(mktemp -d /tmp/tend-finder-test.XXXXXX)
trap 'rm -rf "$d"' EXIT
d=$(cd "$d" && pwd -P)
export TMPDIR="$d" HOME="$d" XDG_STATE_HOME="$d/state" XDG_CONFIG_HOME="$d/.config" RESTIC_CACHE_DIR="$d/cache"
unset RESTIC_PASSWORD
mkdir -p "$d/.local/bin" "$d/.config/tend" "$d/code/demo"
cp target/debug/tend "$d/.local/bin/"
echo fixture > "$d/password"
cat > "$d/.config/tend/config.star" <<CONFIG
machine = "laptop"
dest = destination(name="test",repo="$d/repo",password=password_file("$d/password"))
backup_set(name="code",roots=["$d/code"],to=[dest],archive_after="60d")
CONFIG
git init -q --bare "$d/origin"
git -C "$d/code/demo" init -q -b main
echo restored > "$d/code/demo/demo.txt"
git -C "$d/code/demo" add demo.txt
git -C "$d/code/demo" -c user.email=fixture@example.invalid -c user.name=fixture commit -qm fixture
git -C "$d/code/demo" remote add origin "$d/origin"
git -C "$d/code/demo" push -qu origin main
find "$d/code/demo" -exec touch -t 202001010000 {} +
"$d/.local/bin/tend" init test >/dev/null
"$d/.local/bin/tend" archive --apply
cat > "$d/main.swift" <<'SWIFT'
import AppKit
let home = URL(fileURLWithPath: CommandLine.arguments[1])
let path = home.appendingPathComponent("code/demo.tend").path
let prompt = confirmation(path)
print(prompt.informativeText)
guard prompt.informativeText.contains("Destinations: test"),
      prompt.buttons.first?.title == "Cancel" else { exit(1) }
if let failure = restore(path, home: home) { print(failure); exit(1) }
SWIFT
swiftc -swift-version 6 "$d/main.swift" macos/Dialogs.swift macos/Restore.swift -o "$d/handler"
"$d/handler" "$d"
test -d "$d/code/demo/.git"
test "$(cat "$d/code/demo/demo.txt")" = restored
test ! -e "$d/code/demo.tend"
