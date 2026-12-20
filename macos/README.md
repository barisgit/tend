# Tend Restore

Finder document handler for `*.tend` archive markers. Requires Swift 6 to build.
For a local build, run `macos/build.sh "$(mktemp -d /tmp/tend.XXXXXXXX)"` from
this repository. The script creates `Tend Restore.app` in the output directory;
it does not install or register it. Use a fresh directory for each build.

After `cargo build --locked`, `macos/test.sh` creates a disposable repository, archives
it, checks the confirmation text offscreen and restores it using the Swift CLI bridge.
It does not register a handler or exercise Launch Services.

For Home Manager, add `pkgs.callPackage /path/to/tend/macos { }` to
`home.packages` on Darwin. The package supplies `Applications/Tend Restore.app`;
expose it through your usual Mac application linker. If Finder already has a
handler, use Get Info → Open with → Tend Restore → Change All on a `.tend` file.
The recipe does not change Launch Services preferences.

The app confirms each path separately (Return cancels). It previews the date, logical size and destinations from at most 64 KiB of marker data.
The separately installed `~/.local/bin/tend` must accept `restore -- PATH` without
interactive input, validate the untrusted marker and destination at action time,
and return zero only on success. Write failures to stderr (first 8 KiB displayed);
stdout is discarded. Finder does not source shell profiles. The child PATH covers
user-local, Nix, Homebrew and system tools; supply restic and rclone separately.
