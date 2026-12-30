# tend

tend is a macOS and Linux server tool for restic backups, cleanup of rebuildable clutter, and scheduled repository upkeep.

Foreground and scheduled backups, repository upkeep (forget, prune,
rotating check, restore drill), alerts, status, browsing, removal by hand and cleanup work: rules in `mode = "delete"` remove their
would-delete findings and due delete-mode commands prune tools' own stores, by hand or hourly
from the daemon. Design and its reasons:
[docs/architecture.md](docs/architecture.md).

| Command | What it does |
|---|---|
| `tend check-config` | Validates `config.star`; missing roots, secrets and repositories are warnings |
| `tend init <dest>` | Runs `restic init` for a local-path destination |
| `tend backup [SET] [--dest NAME]` | Walks the set's roots, writes the exact exclude file, runs one restic backup per destination, then forget; exit 0 complete, 3 incomplete, 1 failed, 75 a destination skipped because the daemon is working on it, 130 interrupted |
| `tend status [--excluded] [--included]` | Per (set, destination): state, last complete backup, next backup, forget; per destination: prune and check ages and when each runs next or what holds it (waits for backups, paused while damaged), check bucket, the last drill's result and age, `damaged`; each cleanup command's last run, failures and backoff; whether the daemon runs; what needs you. `--excluded` lists the largest excluded paths, `--included` the folders holding the most backed-up bytes |
| `tend usage [--measure]` | Where the disk space goes: the biggest directories and what grew within the last week, from the daemon's last measurement or, with `--measure`, a new one ([below](#where-the-disk-space-goes)). Exit 1 when `usage(...)` is not declared or measuring failed, 75 when another measurement runs |
| `tend projects` | Git repositories under backup roots, with local work and recorded sizes ([below](#local-git-work)). Offline; no fetch |
| `tend browse [DIR] [--recorded]` | One level of a directory (default: home) with sizes, growth and what cannot be removed. Directories missing from the last measurement are measured now; `--recorded` shows only the measurement, at once |
| `tend remove PATH... --dry-run` | What removing each path would mean, and a token for it; with `--token TOKEN...` it moves them into tend's hold ([below](#remove-files-by-hand)). Exit 1 when a path was not removed, 75 when a cleanup runs |
| `tend removed [--restore ID...] [--purge ID... --permanent]` | What the hold keeps; puts it back, or deletes it for good |
| `tend check <dest>` | The rotating check now (structure plus the next 1/20 of the data), then the restore drill; exit 1 when either finds damage or could not run, or the destination stays `damaged`, 75 busy |
| `tend archive --dry-run` | Offline preview of inactive repositories in opted-in sets; `--apply` verifies origin and every archived copy, then replaces eligible checkouts with `.tend` markers |
| `tend restore PATH.tend` | Verify and restore one archived checkout beside its marker, without overwriting existing files |
| `tend daemon` | The scheduler in the foreground until Ctrl-C or SIGTERM; launchd or systemd runs it |
| `tend agent print [--program PATH]` | Prints a systemd user unit on Linux or a LaunchAgent plist on macOS; installs nothing |
| `tend clean --command NAME [--dry-run]` | Run just this declared command, even in suggest mode, without asking `due`. Preview with `--dry-run` |
| `tend clean [--dry-run] [--rule NAME] [--all]` | Plans cleanup (every candidate with the engine's verdict and size; suggest-only findings fold into one line per verdict unless `--all`), then removes the would-delete findings of `mode = "delete"` rules and runs the due `mode = "delete"` commands; `--rule` plans that rule alone, without commands; `--dry-run` stops after the plan. Exit 1 when a rule failed, a removal did not finish or a command or its `due` failed, 75 when another cleanup runs |

Every command takes `--config PATH` and `--color auto|always|never` (auto: a terminal without
`NO_COLOR`); every command that reports a result takes `--json`, which prints only the envelope
on stdout. When another tend process holds the destination or the cleanup, `backup`, `check` and
`clean` still print it, with `ok: false` and a `busy` diagnostic, and exit 75. `tend` alone prints the help.

## Install

Use Git, `lsof` and `ps` (procps on Linux). Backups also need restic 0.19.1 or later.
Linux artifact deletion requires kernel 5.6+ with `openat2` available. Install from this checkout for
Linux or scheduled commands; the published 0.1.0 predates both.

```sh
cargo install --locked --path . --root ~/.local   # ~/.local/bin/tend
```

The service below expects that path; rerun the command to upgrade. Keep an offline copy of
each repository password: tend cannot recover a lost Keychain item or password file, and without
it restic cannot open the repository.

## Try it

This backs up one real project into a scratch repository under `/tmp` and plans a cleanup of
`~/code`. The alias and exports below apply only in this shell. Keep it open for the daemon trial.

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
tend status --included       # which folders hold the backed-up bytes
tend clean --dry-run         # would-delete / suggest / blocked, with sizes; deletes nothing
restic -r /tmp/tend-try/repo --password-file /tmp/tend-try/password ls latest | head
```

Verdicts in the plan, in the order the engine decides them:

| Verdict | Meaning |
|---|---|
| `blocked:G1` | A path invariant fails: tracked by git, holds a repository, a root, tend's own files, unreadable entries |
| `suggest:covered` | A backup set includes it, so tend only suggests |
| `suggest:no-signature` | No tool-written signature such as `CACHEDIR.TAG` inside, nor, for `node_modules`, proof by `bun.lock` (below), or a child listed by `children(...)`, where tend looks for none |
| `blocked:G3` | A process has a file open inside or works in the project |
| `blocked:G4` | Changed in the last 24 hours |
| `would-delete` | Removed by `tend clean` when the rule is `mode = "delete"`; a suggest-mode rule only shows it |

A `node_modules` without a package manager's state file (Bun's hoisted installs, workspace
members) counts as signed when a `bun.lock` that git tracks, beside it or at the workspace root,
lists the project and records every package in it as coming from a registry. A package put there
by hand, one from a local file or git, or one the lockfile has since dropped keeps it suggest-only; a clean reinstall clears leftovers. `.cache`,
`.vite` and `.vite-temp` inside go with it.

### How a removal runs

```mermaid
sequenceDiagram
    participant C as tend clean
    participant L as ledger.jsonl
    participant Q as quarantine
    C->>C: recover intents left by a crash
    C->>C: per candidate: re-measure, G1, coverage now, signature or lockfile, G4
    C->>L: intent (rule, path)
    C->>Q: rename candidate (same volume, no replace)
    C->>C: one fresh lsof over the quarantine
    alt a file inside is open
        C->>Q: rename back
        C->>L: restored, or held while its name is taken
    else
        C->>Q: remove, never following symlinks
        C->>L: removed (freed bytes from st_blocks)
    end
```

The quarantine and ledger live in tend's state directory (`~/.local/state/tend/clean/`); no
backup set may contain the quarantine (`check-config` says `root-holds-quarantine`), and no backup set
or `usage` root may lie in what `tend remove` holds (`root-in-hold`). Freed space
is reported "up to": hard links elsewhere keep their data. A rule's `evaluate` runs in a child
process stopped after 10 s of CPU time or 512 MiB; the config itself is first evaluated the same
way. A rule that fails yields no findings and shows its error in the plan and `tend status`.

### Commands

Some clutter is a tool's own store, best pruned by the tool. Declare the command at top level:

```python
load("std.star", "std_every")

command(name = "pnpm-store", argv = ["pnpm", "store", "prune"],
        due = std_every("7d", low_disk = True), unless_running = ["pnpm"], mode = "delete")
```

Preview with `tend clean --command pnpm-store --dry-run`. Without `--dry-run`, naming the
command gives consent even in suggest mode and skips `due`. Failure backoff, `unless_running`,
the cleanup lock and timeout still apply. The run counts as `last_run`. Nothing else runs,
including rules and recovery. With `--json`, read `data.runs` for the decision and `data.ran`
for the result (empty when blocked or previewed).

On scheduled and ordinary passes, `due(ctx)` decides when it runs, evaluated each pass in a limited child process like a rule's
`evaluate`. `ctx` holds what rules see (`now`, `home`, `low_disk`, `free_bytes`) and
`last_run`: `None`, or `finished` (Unix seconds), `low_disk` (whether that run started under low
disk) and `ok`. `std_every(period, low_disk = False)` is due when the command never ran, its last
run failed, or `period` has passed since it ran, and with `low_disk = True` also once per
low-disk episode; `seconds("7d")` converts a period for your own function. A `due` that fails
is that command's error, shown in the plan and `tend status`; it does not stop the config
loading. Whatever `due` says, a failed or timed-out run backs off (15 min, 1 h, then 6 h).
`argv[0]` resolves to
an absolute path on tend's `PATH` (`check-config` fails when it does not; the service may have a narrower
`PATH` than your shell, so use an absolute or `~/` path for tools outside it). The command runs with no shell, in an empty directory of tend's
(a private `tend-command-*` temp directory, removed after the run), with only `PATH` and `HOME`; anything it
started is killed when it exits, and the whole command after `timeout` (default `"10m"`) or when
tend is stopped.

| Verdict | Meaning |
|---|---|
| `not-due` | `due` returned `False`, or a failure holds it back |
| `error` | `due` failed |
| `blocked:G3` | A process named in `unless_running` runs, matched by executable and argument basenames (`node …/pnpm` counts as `pnpm`) |
| `would-run` | Run by `tend clean` when `mode = "delete"`; `--command NAME` also runs suggest mode; `--dry-run` only shows the argv |

A run writes `command-start` and `command-end` to the ledger and reports freed space as the change
in free bytes around it, which is approximate.

### Tool caches without a prune command

Some caches have no command that drops only what is unused. `children(dir)` lists what lies
directly in a directory, files and subdirectories, with size and age:

```python
def stale(entries, ctx):
    return [finding(e, why = "modified %d d ago" % e.idle_days) for e in entries if e.idle_days >= 90]

rule(name = "bun-cache", scan = children("~/.bun/install/cache"), evaluate = stale)
```

`tend clean --dry-run --rule bun-cache --all` lists them. **tend only suggests**: with
`mode = "delete"` the config does not load. Age is the newest **modification** inside, which for a
cache is usually when the entry was downloaded or unpacked, **not when it was last used**: an old
entry may be one every build reads. Symlinks are left out, and a missing directory lists nothing.
Point it at the directory whose children are whole entries; some caches nest them deeper.

## Where the disk space goes

Off by default. Name what to measure, once, at top level:

```python
usage(roots = ["~", "/var/tmp", "/tmp"])
```

The daemon then measures every 6 hours. `tend usage` shows the last measurement, for example:

```text
measured 3h ago: 212.4 GiB in ~, /tmp, /var/tmp
volume: 18.0 GiB free, 442.3 GiB used, 229.9 GiB of it not measured

biggest, each without its listed subfolders
    SIZE  PATH
38.2 GiB  ~/Library/Application Support
24.0 GiB  /var/tmp/build

grown since 22 Dec (5d ago)
     GREW       NOW  PATH
+21.0 GiB  24.0 GiB  /var/tmp/build
```

Growth compares with the oldest measurement of the last 7 days and is named once, at the most
specific directory that explains it, from 1 GiB. A deletion elsewhere does not reduce it, but from
a new folder tend takes off what vanished beside it: 4 GiB in the place of 2 GiB is growth of
2 GiB. The `low-disk` alert then says the same:
`Free space is 18.0 GiB. Since 22 Dec: /var/tmp/build +21.0 GiB. Run: tend usage`.

- Sizes are allocated blocks. A file with several hard links counts once, in the directory of its
  shallowest link. **APFS clones count in full each**, so a tree of clones looks larger than it is.
- Symlinks are not followed, and other filesystems below a root are not entered: name them as
  roots of their own. Roots may overlap. One that is missing or not a
  directory is named in the report and stops nothing else.
- On macOS, folders behind a privacy prompt (Documents, Desktop, Downloads, Mail, app containers,
  photo libraries, the Trash and similar) are never opened, not even with Full Disk Access; they
  count as not measured. A root on a removable or network volume can still bring up a prompt.
- Samples are kept for 14 days, one a day, with directories of at least 256 MiB. One that was smaller in the older
  measurement grew by at least the number shown (`at_least` in `--json`).
- `--json` stays short whatever the disk holds: the measurement, at most 10 biggest and 10 grown
  directories.

## Local Git work

`tend projects --json` lists `data.projects` in path order, one row per checkout or bare
repository, including nested repositories and linked worktrees. If sets overlap, the first
declared set wins. It reads no remote:
**pushed means as of the last fetch or push**. `unpushed` counts commits on local branches,
tags or HEADs but no remote-tracking branch. `other_refs` counts commits reachable only from
other refs and names their namespaces. Stashes are separate. Linked rows share history;
don't add their counts together.

Each row also gives the set, `bytes` from the last usage sample or `null`, branch (`null`
when detached), HEAD commit time, whether a remote is configured, changed and untracked
file counts, linked worktrees outside the directory, and ignored files (count, logical bytes
and up to five largest names, excluding standard cleanup artifacts and `.DS_Store`).
Read `error` before interpreting counts: unknown or inapplicable answers are `null`, and
when Git hides changes the count includes only those it could see.
A directory that could not be walked appears in `data.walk_errors` and makes the command exit 1.

## Remove files by hand

`tend remove` takes any file or folder of yours, not only build output. It first says what you would
lose, then moves the path into a hold from which it can come back. Nothing is deleted, **and no space
is freed**, until you purge it.

```sh
tend browse ~/code                                    # what is big here
tend remove ~/code/old --dry-run                      # facts and a token; changes nothing
tend remove ~/code/old --accept --token TOKEN         # into the hold
tend removed                                          # what is held, with ids
tend removed --restore ID                             # back to where it was
tend removed --purge ID --permanent                   # deleted for good
```

| Verdict | Meaning |
|---|---|
| `clear` | Selected by a backup set, now and in its last complete backup to every destination, and unchanged since, or signed build output |
| `confirm` | Needs `--accept`: files no set selects or newer than the backup, Git work that is only here (changes, untracked files, unpushed commits, other local refs, stashes), or a check that could not finish |
| `refused` | Your home folder, a backup root, what tend or a local repository needs, a folder macOS guards, a mount, another volume, something in use, a repository whose worktrees lie elsewhere, an archive marker |

The removal checks again and stops at a path that was replaced or has more to warn about than the
token saw. A restore never overwrites and needs the original folder to exist. `tend status` shows
how much is held. An interrupted purge shows as `partial`; purge it again to finish.

`clear` is what tend's records say, **not proof that a snapshot holds the files**: that is what
`tend check` samples.

## Archive inactive Git repositories

Archiving is off by default. **Enabling it authorizes automatic removal of checkouts**,
not just build outputs. First test a copy of your config, not the one the daemon reloads.
In that copy, add `archive_after` to the appropriate set, for example:

```python
backup_set(name = "code", roots = ["~/code"], to = [offsite], archive_after = "60d")
```

```sh
tend --config /tmp/my-preview.star archive --dry-run
```

Keep the root above the repositories. The offline preview checks local origin-tracking
branches; it cannot prove the remote is reachable or its tags match. A candidate is not a
promise of space. Idle means no file, including under `.git`, was **modified** recently;
directory times are ignored, so cleanup removing `node_modules` does not reset the clock.
Reading a file or copying a tree with preserved timestamps may leave it looking idle.

Archive uses the backup set's selection. Tend discards excluded directories recognized by
`std_artifacts` that pass cleanup's safety checks. It also discards excluded, untracked regular
files named `.DS_Store`. Other exclusions, such as ignored videos and `.env`, block archiving.
The preview shows why:

```text
blocked  1.2 GiB  ~/code/demo  2 excluded path(s) block archive: back them up or remove them
  discard  840 MiB  target  cargo-target
  blocks   310 MiB  clip.mp4  ~/code/demo/.gitignore *.mp4; not a standard artifact
  blocks   4.0 KiB  .env  ~/code/demo/.gitignore .env; not a standard artifact
```

Remove a blocker, or have backup keep it: a `!` line in a `.resticignore`, or the set's
`keep` lines, which re-include what git ignores in every repository of the set
(`keep = std_keep` is `.env` and `.env.*`; opt in with `load("std.star", "std_keep")`).
Keep lines change the normal backup too and never override `exclude` or `.resticignore`.
They do not reach inside an ignored parent directory. A path excluded inside an already
verified discard goes with that artifact.

**Exclusions are not a privacy boundary.** Restic reads the live checkout. An ignored file
created after the final scan can reach a permanent snapshot. If the restored copy differs
from the selection, tend keeps the checkout but does not erase the upload. Keep files that
must never be uploaded outside the backup roots.

The isolated Git check ignores global Git configuration. A file ignored only by your
global ignore list counts as untracked. Open files, modified or untracked files
(other than `.DS_Store`), nested repositories, stashes, linked worktrees, local-only objects and ambiguous Git state block removal. Use only private trees
where the daemon can see your processes. **Avoid concurrent writers.** Open-file checks
before and after the final hash are not a write lock. An undetected writer can change an
already checked file before removal and lose that edit. HTTPS requiring credential helpers and custom SSH
aliases may fail the live check: tend does not execute project hooks or credential helpers.

Once enabled in the live config, the daemon tries daily when power permits, **regardless of
free space**. `tend archive --apply` runs it now. All local branches and tags must match
`origin` live. Keep password files outside checkouts. Each destination must accept a separate archive of the selection, including `.git`,
and restore it successfully for comparison before the original moves. A restored checkout lacks
the discarded artifacts (listed in the marker's `discarded`); rebuild them. Plan for space for
one full restore plus at least 1 GiB spare on the state volume. Archive snapshots carry only
`tend:archive`, outside normal set retention, and persist even after restore. Don't run an
unfiltered `restic forget` against that repository.

For `~/code/demo.tend`, run `tend restore ~/code/demo.tend` or
open it with the optional [Finder handler](macos/README.md). Restore needs the same machine
name, set, root and at least one configured destination with the original snapshot; the set
need no longer enable archiving. It tries other copies on error. The marker is removed only
after the complete checkout is published. Only open markers you trust. If one goes missing,
look for its `path` and `marker.json` in `~/.local/state/tend/archives/receipt-*` or recover
it from an ordinary backup. Keep any interrupted `checkout` there until you have inspected it.

## The daemon

`tend daemon` decides per (set, destination) what is due from the age of its last complete
backup, starts one worker process per destination with due work, and logs to stderr. A
destination's backups, forget, prune and check run one at a time; destinations run side by side
and never wait for each other.

| Work | When |
|---|---|
| Backup | The last complete snapshot is older than the destination's `every` (default 24 h). An incomplete backup (restic could not read some paths) is retried after 15 min, 1 h, then every 6 h, and alerts as `failing` from the second in a row |
| Forget | After each complete backup, with the destination's `keep`; restricted to this machine and set, always keeps the newest, and the last snapshot that held a root since removed from the set (below) and those a `selection-shrunk` alert names |
| Prune | Weekly, once every set going to the destination has a snapshot |
| Check | Weekly: structure plus the next 1/20 of the data (`--read-data-subset=n/20`), so a cycle reads everything in 20 weeks |
| Drill | Weekly, after the check: per set, 30 random backed-up files, and 30 from inside `.git` directories, unchanged since the last snapshot are restored in one `restic restore --verify` and compared byte for byte with the live files. All sampled files changed or gone: inconclusive, no alert |
| Retry | After a failure: 15 min, 1 h, then every 6 h. Unreachable network or a foreign lock: every 15 min, never alerted except as overdue |
| Cleanup | Hourly, and early (at most every 10 min) when free space drops below 50 GiB; a separate worker that yields to a daily archive pass. Under low disk `std_idle` drops from 7 to 2 idle days (G4's 24 h stays) and the power hold does not apply |
| Disk usage | Every 6 h with `usage(...)`, after a due cleanup; a separate low-priority worker nothing waits for. Failures retry as above and show in `tend usage` |
| Hold | On macOS, on battery below 30 %, new work waits |

A pass runs every minute, at once on wake from sleep and when free space on the home volume
drops below 50 GiB. A worker whose restic progress (files and bytes for a backup, progress lines
for prune, check and drill) stands still for 30 minutes is killed and recorded as `hung`; a slow
upload keeps moving and is never killed. A check that loses the network mid-read is a network
failure, not damage. Workers a daemon killed outright left running are stopped by the next
daemon at start.

A root you remove from a set, or that is gone for good, keeps its last snapshot **indefinitely**, whatever
`keep` says; `tend backup` and `tend status` show `kept N for removed roots`. Adding the root back
ends that. To let its data go, list the snapshots made of it and forget them by id; the next
prune frees the space:

```sh
restic -r <repo> snapshots --host <machine> --tag set:<set> --path /old/root
restic -r <repo> forget <id>...      # every one listed, or the next older one is kept instead
```

A snapshot holds all roots of its day, so check what else it is the last copy of. The kept one may
come from an incomplete backup: restic's listing does not say.

Alerts go to the Linux journal or macOS notifications, at most once a day per condition
(`selection-shrunk` once per change), and `tend status` lists
the same conditions under "needs you":

| Alert | Raised when |
|---|---|
| `archive-error` | An archive pass failed. Check the log and the receipt before retrying; an interrupted original is never automatically discarded |
| `damaged` | A check found errors, or a drilled file did not come back intact. Forget and prune pause; backups continue; it clears when each of check and drill that found it passes again. A drilled file that cannot be tested again (path too long, unreadable, no longer in the last snapshot) holds it until the file changes or is gone. Repair: `restic repair index` (or `restic repair packs <ids>` for the damaged packs `restic check --read-data` names), `tend backup`, `tend check`; if that check still fails, `restic repair snapshots --forget` and `tend check` |
| `failing` | Two or more failures in a row of a backup, forget, prune or check, or of the comparison behind `selection-shrunk` (such as an ignore file with an invalid line), other than network or lock failures |
| `overdue` | No complete backup for twice `every` |
| `selection-shrunk` | A rule change (an ignore line, `exclude`, `keep` or a removed root) dropped paths the previous snapshot holds. Names examples, what decided and that snapshot, which has them and is kept while the alert lasts. Shown for 7 days, or until the paths are backed up again and nothing under them is excluded. Changes made before the first backup with this version are not reported |
| `config-invalid` | `config.star` no longer loads; nothing is scheduled until it does |
| `rule-error` | A `mode = "delete"` rule failed two cleanup passes in a row, so its clutter is not removed |
| `command-error` | A `mode = "delete"` command failed or timed out two runs in a row (cleared by its next successful run), or its `due` failed two passes in a row (cleared when it evaluates) |
| `low-disk` | Free space is still below 50 GiB after a cleanup pass ran under low disk. With `usage(...)` it names up to three directories that grew, as of the last measurement |

In the shell from [Try it](#try-it), set `every = "2m"` on the `scratch` destination in
`/tmp/tend-try/config.star`, then run:

```sh
tend daemon                  # Ctrl-C stops it; workers end their task as interrupted
```

In a second shell at the checkout root, point status at the same scratch state and config:

```sh
export XDG_STATE_HOME=/tmp/tend-try/state RESTIC_CACHE_DIR=/tmp/tend-try/cache
./target/release/tend --config /tmp/tend-try/config.star status
```

Remove `/tmp/tend-try` when done.

### Linux server: preview first

[examples/server.star](examples/server.star) scans `~/code` and `~/work` in **suggest** mode.
It uses the same `std_idle` as macOS: 7 days normally, 2 below 50 GiB free on the home
filesystem. Review the roots and machine name.
No backup destination is required. With no sets, no path has backup coverage protection.

```sh
~/.local/bin/tend --config examples/server.star check-config
~/.local/bin/tend --config examples/server.star clean --dry-run --all
```

Run as the owner of the builds, not root. `lsof` can only see accessible processes; don't enable
deletes on trees shared across users or mount namespaces. Keep state and cleanup on the same
filesystem. For backups use `password_file` (mode 0600, outside the backed-up roots), not Keychain.

To schedule, save the reviewed config as `~/.config/tend/config.star` first. The service uses
that default config, not the preview's `--config`. Check its `PATH` for any custom tools.

```sh
mkdir -p ~/.config/systemd/user
~/.local/bin/tend agent print > ~/.config/systemd/user/tend.service
systemctl --user daemon-reload
systemctl --user enable --now tend.service
journalctl --user -u tend.service -f
```

For unattended operation after logout, check `loginctl show-user "$USER" -p Linger`;
ask the administrator to enable lingering if needed. After upgrading the binary, run
`systemctl --user restart tend.service`. To stop and disable it: `systemctl --user disable --now tend.service`.

### Run it under launchd

The agent starts `tend daemon` at login and restarts it whenever it exits. It reads
`~/.config/tend/config.star`, keeps state in `~/.local/state/tend` and logs to
`~/Library/Logs/tend.log`, which the daemon moves to `tend.log.1` once it passes 10 MiB.
macOS grants Full Disk Access per binary path, so the binary lives at a fixed path and rebuilds
replace it there.

```sh
just install                                           # then grant ~/.local/bin/tend Full Disk Access
tend agent print > ~/Library/LaunchAgents/tend.daemon.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/tend.daemon.plist
just install                                           # after each change: rebuild, replace, restart
launchctl kickstart -k gui/$(id -u)/tend.daemon        # restart after a cargo install upgrade
tail -f ~/Library/Logs/tend.log
launchctl bootout gui/$(id -u)/tend.daemon             # stop and unload
```

## Develop

```sh
just setup   # hook, prerequisites (cargo, just, restic >= 0.19.1, git, ps, lsof), crates
just ci      # formatting, Clippy, quality baseline, tests; GitHub Actions runs it on Linux
```

## License

MIT, see [LICENSE](LICENSE).
