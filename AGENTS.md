# Agent Contract

## Orientation

tend is a personal macOS tool for restic backups, cleanup of rebuildable clutter and repository
upkeep. Settled decisions live in [`docs/design.md`](docs/design.md) (D1-D21); read it before
changing behavior. The fuller proposal on branch `design/proposal` (`docs/proposed-design.md`)
is provisional guidance only; its section 17 lists defects to avoid.

## Commands

| Command | What it does |
|---|---|
| `just setup` | Installs the pre-commit hook, checks for cargo, just, restic and git, fetches crates |
| `just ci` | Formatting, Clippy (pedantic, warnings denied), quality baseline, all tests |
| `just lint` | The pre-commit gate: formatting, Clippy, quality baseline |
| `just test` | All tests, including the end-to-end test against a real restic repository |
| `just run <args>` | Runs `tend` from source |

## Layout

| Module | Owns |
|---|---|
| `src/config/` | `config.star` evaluation (Starlark builtins, `std.star` artifact table and `std_idle`), its limits and contained child processes, validation, environment checks |
| `src/walk/` | The selection walk: layered ignore files, nested-repository rescue, exact exclude-file lines, coverage |
| `src/restic/` | Running restic (backup, forget, prune, check), classifying outcomes and failure kinds, clearing provably dead local locks |
| `src/state/` | The state directory: per-set walk, per-(set, destination) and per-destination records, the daemon record, locks, atomic writes |
| `src/schedule/` | Pure decisions on records and a clock: what is due, backoff, overdue, alerts, the power gate |
| `src/backup.rs` | One (set, destination) backup: fresh walk, exclude file, restic, record, forget |
| `src/upkeep.rs` | Forget, prune and the rotating check with their records, cursor and `damaged` |
| `src/daemon/` | `tend daemon`: passes, worker processes, the stall watchdog, wake and disk probes, notifications |
| `src/clean/` | Cleanup: candidate scan, rule evaluation in a contained child, engine guards and verdicts, the action-time recheck, quarantine, ledger and recovery |
| `src/cli/` | Argument parsing, human tables and the `--json` envelope |
| `tests/cli/` | The binary end to end against real git and restic repositories; `daemon.rs` replaces `pmset`, `osascript` and one destination's `restic` with scripts on PATH |

## Rust conventions

- Edition 2024, latest stable toolchain, one binary crate. `unsafe_code` is denied; the one
  expectation is in `src/config/store.rs`, where starlark's `ProvidesStaticType` derive emits an
  unsafe impl.
- Clippy checks pedantic lints, function length (80 lines) and cognitive complexity (15) with
  warnings denied. Suppress only with a rule-specific `#[expect(lint, reason = "...")]`; `#[allow]`
  fails the gate. `scripts/check-quality-baseline.sh` holds file length at 600 lines and caps
  length/complexity expectations at the count in `quality-baseline.tsv` (zero); the baseline may
  only shrink.
- Modules: a folder is one concept with parts; a file is one cohesive responsibility named by
  domain concept, never `utils`, `helpers` or `types`. `mod.rs` holds module docs, `mod`
  declarations, re-exports and the module's small interface.
- Errors: `anyhow` with context at command level; typed enums where a caller branches
  (restic outcomes, diagnostics, verdicts).
- Tests sit at contracts: module interfaces (walk, exclude file, config, restic outcome) and the
  CLI. `tests/cli/` drives the binary against a real restic repository. No tests that mirror the
  implementation.
- Every dependency in `Cargo.toml` names the need it serves. `starlark` is pinned exactly: its API
  is unstable.

## Limits

- `tend clean` without `--dry-run` deletes. Run it for real only on fixture trees under `/tmp`
  that you created (the CLI tests' sandboxes live there); against real directories use
  `--dry-run`, with `XDG_STATE_HOME` pointing at a scratch directory.
- Never install or load the LaunchAgent from a test or agent session: `tend agent print` only
  prints, and the daemon runs in the foreground for trials.
- Tests and manual runs write only to temporary directories and the restic repositories they
  create; never point a test at real data or a real repository.
