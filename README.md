# tend

tend is a personal macOS tool, with server support planned later, for restic backups, cleanup of rebuildable clutter, and scheduled repository upkeep.

Status: first runnable slice. Foreground backups, status and a dry-run cleanup plan work; tend
cannot delete anything yet, and has no daemon, schedule, alerts or repository upkeep. Settled
decisions are in [the design record](docs/design.md).

| Command | What it does |
|---|---|
| `tend check-config` | Validates `config.star`; missing roots, secrets and repositories are warnings |
| `tend init <dest>` | Runs `restic init` for a local-path destination |
| `tend backup [SET] [--dest NAME]` | Walks the set's roots, writes the exact exclude file, runs one restic backup per destination; exit 0 complete, 3 incomplete, 1 failed, 130 interrupted |
| `tend status [--excluded]` | Last attempt and last complete backup per (set, destination); the largest excluded paths and the ignore line behind each |
| `tend clean --dry-run [--rule NAME]` | The cleanup plan: every candidate with the engine's verdict and size |

Every command takes `--config PATH` and `--json` (except `init` and `backup`, which report as
they go).

## Try it

This backs up one real project into a scratch repository under `/tmp` and plans a cleanup of
`~/Programming_local`. It reads your files and writes only to `/tmp/tend-try`.

```sh
cargo build --release
mkdir -p /tmp/tend-try && printf 'try-password' > /tmp/tend-try/password
cp examples/config.star /tmp/tend-try/config.star   # then edit the set's root and rule roots
export XDG_STATE_HOME=/tmp/tend-try/state RESTIC_CACHE_DIR=/tmp/tend-try/cache
alias tend="$PWD/target/release/tend --config /tmp/tend-try/config.star"

tend check-config
tend init scratch
tend backup                  # project -> scratch: complete, snapshot ...
tend status --excluded       # what was left out and which ignore line decided it
tend clean --dry-run         # would-delete / suggest / blocked, with sizes; deletes nothing
restic -r /tmp/tend-try/repo --password-file /tmp/tend-try/password ls latest | head
```

Verdicts in the plan, in the order the engine decides them:

| Verdict | Meaning |
|---|---|
| `blocked:G1` | A path invariant fails: tracked by git, holds a repository, a root, tend's own files, unreadable entries |
| `suggest:covered` | A backup set includes it, so tend only suggests (D14) |
| `suggest:no-signature` | No tool-written signature such as `CACHEDIR.TAG` inside (D14) |
| `blocked:G3` | A process has a file open inside or works in the project |
| `blocked:G4` | Changed in the last 24 hours |
| `would-delete` | What `mode = "delete"` would remove once deletion exists |

Remove `/tmp/tend-try` when done.

## Develop

```sh
just setup   # hook, prerequisites (cargo, just, restic >= 0.19.1, git), crates
just ci      # formatting, Clippy, quality baseline, tests
```
