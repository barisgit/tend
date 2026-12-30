# tend

## Orientation

tend is a personal Linux and macOS tool for restic backups, cleanup of rebuildable clutter and repository
upkeep. [`docs/architecture.md`](docs/architecture.md) holds how it works and why; read it before changing
behavior. Open work and questions are GitHub issues on `barisgit/tend`.

## Commands

| Command | What it does |
|---|---|
| `just setup` | Installs the pre-commit hook, checks for cargo, just, restic, git, ps and lsof, fetches crates |
| `just ci` | Formatting, Clippy (pedantic, warnings denied), quality baseline, all tests; GitHub Actions runs it on Linux for pull requests and main; run it on macOS yourself before merging |
| `just lint` | The pre-commit gate: formatting, Clippy, quality baseline |
| `just test` | All tests, including the end-to-end test against a real restic repository |
| `just run <args>` | Runs `tend` from source |
| `just install` | Yours, not an agent's: builds release, replaces `~/.local/bin/tend`, restarts a loaded daemon |

## Layout

| Module | Owns |
|---|---|
| `src/config/` | `config.star` evaluation (Starlark builtins, `std.star` artifact table, `std_idle` and `std_every`), its limits and contained child processes, validation, environment checks |
| `src/walk/` | The selection walk: layered ignore files and `keep` lines, nested-repository and tracked-file rescue, exact exclude-file lines, coverage, the drill's file sample |
| `src/restic/` | Running restic (backup, forget, prune, check, snapshots, ls and the drill's restore), classifying outcomes and failure kinds, clearing provably dead local locks |
| `src/state/` | The state directory: per-set walk, per-(set, destination) and per-destination records, the daemon record, locks, atomic writes |
| `src/schedule/` | Pure decisions on records and a clock: what is due, backoff, overdue, alerts, `damaged` found and cleared per verifier, the power gate |
| `src/backup.rs` | One (set, destination) backup: fresh walk, exclude file, restic, record, forget |
| `src/loss.rs` | Which backed-up paths a rule change dropped: the baseline, the lookup in its snapshot |
| `src/drill.rs` | The restore drill: sample, list, one batched restore, byte comparison, verdict |
| `src/upkeep.rs` | Forget, prune, the rotating check and the drill with their records, cursor and `damaged` |
| `src/daemon/` | `tend daemon`: passes, worker processes, the stall watchdog, wake and disk probes, notifications |
| `src/archive/` | Repository eligibility, the archive's selection (the set's backup minus standard artifacts; anything else excluded blocks), verified archive copies, durable markers, checkout retirement and restore |
| `src/clean/` | Cleanup: candidate scan, rule `evaluate` and command `due` in a contained child, engine guards and verdicts, the lockfile proof for `node_modules`, the action-time recheck, quarantine, ledger and recovery, declared commands and their runner |
| `src/projects.rs` | Offline repository inventory and ignored files; shares Git queries with removal in `src/remove/git.rs` |
| `src/remove/` | Removal by hand: the check (protected places, the tree, backup records, Git work), its token, the hold with receipts, restore and purge |
| `src/browse.rs` | One level of a directory with sizes, from the usage sample or live |
| `src/usage/` | Disk usage: the measuring walk, macOS's private folders and second routes, samples, what is biggest and what grew |
| `src/cli/` | Argument parsing, human tables and the `--json` envelope |
| `tests/cli/` | The binary end to end against real git and restic repositories; `daemon.rs` replaces `pmset`, `osascript` and one destination's `restic` with scripts on PATH |

## Rust conventions

- Suppress a lint only with a rule-specific `#[expect(lint, reason = "...")]`; `#[allow]` fails
  the gate. Length/complexity expectations in `quality-baseline.tsv` may only shrink.
- Modules: a folder is one concept with parts; a file is one cohesive responsibility named by
  domain concept, never `utils`, `helpers` or `types`. `mod.rs` holds module docs, `mod`
  declarations, re-exports and the module's small interface.
- Errors: `anyhow` with context at command level; typed enums where a caller branches.
- Tests sit at contracts: module interfaces and the CLI. No tests that mirror the implementation.
- Every dependency in `Cargo.toml` names the need it serves.

## Limits

- `tend clean` without `--dry-run` deletes. Run it for real only on fixture trees under `/tmp`
  that you created (the CLI tests' sandboxes live there); against real directories use
  `--dry-run`, with `XDG_STATE_HOME` pointing at a scratch directory.
- Never install or load the systemd user service or LaunchAgent from a test or agent session: `tend agent print` only
  prints, and the daemon runs in the foreground for trials.
- Tests and manual runs write only to temporary directories and the restic repositories they
  create; never point a test at real data or a real repository.
- This repository, its issues and its pull requests are public. Never put details of the user's
  setup in them: where secrets or backups live, account, machine or project names, personal paths.
