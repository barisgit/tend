# tend design

Design phase: personal macOS tool first, server support later; no implementation exists in this repository.
Source: T3 Code thread `1d22cad6-a04f-47cf-99e2-786ea8f6cea8` (30 runs, read through item 187); question numbers below follow the original questions, not the thread's later renumbered summaries. Later user corrections take precedence.

## Settled decisions

1. **Backup and cleanup both belong in tend; backup comes first.** Data loss is the primary concern; both jobs need shared knowledge of projects and rebuildable artifacts.
2. **Use Rust with restic as the backup engine; start fresh, borrowing ideas rather than adopting an old codebase.** Restic owns encryption, incremental deduplication and repository operations; cobr's Python/zip approach is not carried forward, and restic-enhanced is reference material only.
3. **Ship one tool for backup, cleanup and status, sharing discovery, ignore rules, configuration and backup state.** Splitting the jobs would duplicate knowledge and complicate backup-aware cleanup; tool-specific restore commands are deferred under Q12.
4. **Backup roots and exclusions are user configuration, with layered `.gitignore` and `.resticignore` support; `.resticignore` can re-include ignored files such as `.env`.** Whole-home coverage and skipping Documents or Downloads were personal configuration examples, not product defaults; cloud sync is not equivalent to backup.
5. **Back up whole git repositories: filtered working trees plus all of `.git`; use git state for status and cleanup guards, never to skip repository history.** Restic deduplication makes this affordable while preserving unpushed commits, stashes and local branches; `.resticignore` can retain ignored secrets.
6. **Write cleanup rules in embedded Starlark; rules return structured findings, while the Rust engine owns actions and safety checks, supporting delete, suggest and dry-run modes.** No Python runtime or rule-side filesystem/process access is needed; use kondo-lib for artifact detection, with `CACHEDIR.TAG` a hint rather than deletion permission.
7. **The binary is named `tend`.** It fits backup and cleanup; crates.io `tend` belongs to an unrelated process supervisor, so publication would need another package name such as `tendhome`, without affecting personal nix-darwin installation.
8. **Destinations are user-configurable restic backends; use direct rclone access for OneDrive when possible, not a repository staged through its local sync folder.** This avoids local staging space and sync fragility; surviving network drops and restarts is required, with independent repositories clarified in Q13.
9. **Schedule by age of each destination's last success, checking roughly every 15 minutes, at login and on wake; failed runs retry at later checks without advancing success.** Configurable network/power conditions gate work; use a single-instance lock, clear only provably dead local-machine restic locks, never foreign locks, and persist per-destination success/error state so overdue macOS alerts and status report age and cause rather than every transient failure; destinations never block one another.
10. **Use one `config.star` for destinations, backup sets, schedules and rules, with optional Starlark `load()` files and secret references rather than secret values.** nix-darwin/Home Manager installs the binary and launchd job, and places configuration under `~/.config/tend/`; resolve Keychain passwords or rclone-managed credentials at runtime, and run `tend check-config` during rebuild/activation to validate types, references, roots and secret availability before unattended runs.
11. **Run per-destination upkeep on the age-based scheduler: backup every 24h; forget after successful backup (keep 7 daily, 4 weekly, 12 monthly and all snapshots from the last 48h); prune weekly; check a rotating 5% weekly; restore drill monthly.** These configurable defaults make retention and recoverability routine: retain each set's newest snapshot, reject zero-retention policies, restrict snapshot removal to the configured machine/set, alert immediately on failed checks/drills, and show task success ages in status; drills restore random latest-snapshot files to temporary storage with verification and compare only unchanged live files.
12. **Defer user-facing restore tooling: plain `restic restore` is sufficient; backups require no tend-specific format, metadata or index to restore.** Keep `machine = "mbp"` in configuration and pass it as restic's host, rather than deriving identity from the hostname, so a replacement Mac can continue the same snapshot history.
13. **A destination is exactly one restic repository; a backup set can target several, each receiving its own direct `restic backup`, not `restic copy`.** Independent destinations provide redundancy; sets/machines may share a repository for deduplication, while separate destinations provide isolation at the cost of separate initial uploads and repository-wide prune contention.

## Open questions

### Q14 — Path classes and engine-enforced deletion permissions (first question to resume)

**Not accepted:** the thread proposed this model, but the user never answered it; changing project or choosing a name did not settle it.

| Proposed class | Classification | Proposed deletion permission |
| --- | --- | --- |
| Protected | Inside backup roots and not excluded | Only with a snapshot newer than the path's last change |
| Rebuildable | Positively identified by artifact detection, `CACHEDIR.TAG`, or an explicit config declaration; gitignored alone is insufficient | Without a snapshot, still subject to open-file, process and idle guards |
| Unprotected | Outside backup coverage and not positively identified as rebuildable | Suggest only in scheduled runs; deletion requires explicit per-item confirmation |

The engine, not rules, would enforce these permissions; status would report exposed data, and positively rebuildable paths would be excluded from backups automatically.
**Gain:** distinguishes disposable artifacts from irreplaceable exclusions, prevents unattended deletion of Downloads or ignored datasets, and gives backup and cleanup one exposure model.
**Cost:** scans must combine ignore rules, artifact detection and markers; missed detection requires declarations, and classification precedence/coverage must be specified. An in-scope non-excluded path remains Protected unless explicitly classified otherwise.
The proposal would replace the earlier blanket “snapshot before cleaning a project's artifacts” guard with class-specific permissions; do not implement that relaxation before Q14 is decided, or treat `CACHEDIR.TAG` alone as already-authorized deletion.

### Remaining specification and implementation checks

- **Detection extensions:** ESP-IDF/STM32 markers were recommended additions to kondo-lib, not a separately accepted detector specification.
- **Rule/API and safety details:** the thread's Starlark function names, CLI examples, thresholds and action signatures were illustrative, not an accepted API. Define discovery, guard coverage, path/snapshot freshness, and safe handling of command actions before implementation; a subprocess action must not bypass the engine's safety contract.
- **Shared-repository upkeep:** Q11's machine/set isolation is the intended retention boundary, not a claim that `restic prune` is host-scoped; prune reclaims repository-wide unreferenced data. Specify snapshot selectors, locking and check/drill accounting without touching other machines' retained snapshots.
- **Verification mechanics:** Q11 accepts rotating data checks, but repeating a literal `--read-data-subset=5%` is not evidence of complete coverage in 20 weeks; choose a supported rotation scheme. Define drill sample selection and unchanged-file comparison without assuming the live tree is static.
- **Config-detail consent:** Q10's user reply was “yes one starlark”; the assistant then recorded Keychain and rebuild-time validation as settled. This record retains that interpretation, but those details were not separately approved; exact validation/activation mechanics remain to be specified.
- **Credential recovery:** keep an offline restic-password copy; the suggested status warning for a missing offline copy has no defined way to establish its existence. Do not claim automatic detection without a design.

## Deferred items

- **Restore conveniences:** snapshot search/history, staging versus in-place restore policy, pausing scheduled backups during full restore, and post-restore rebuild suggestions were proposed in Q12, not accepted. Plain restic remains sufficient; automated restore drills from Q11 are still in scope.
- **Desktop UI:** possible later consumer of structured findings and suggestions; no UI or interaction design is settled.
- **Server integration and publication:** later platform scheduling/secret integration and a published package name remain unspecified; `tendhome` is an example, not a chosen package name.

## Original handoff and prior art

- The thread's identified starting brief is `/Users/blaz/.config/nix-darwin/BACKLOG.md`, section **Disk hygiene tool (cobr rewrite)**. The assistant inferred this was the requested handoff; the user selected that work item but never confirmed the handoff identification, and no separate handoff file was found. Its Rust, flake installation, launchd and Nix-managed project/cache-rule direction survives, with backup scope and kondo reuse resolved above.
- That backlog's operational motivation remains relevant: Chrome clone accumulation and stale builds exhausted disk space; `/Users/blaz/.config/nix-darwin/scripts/cache-maintain.py` is the existing stopgap to replace eventually, not something this repository has replaced. Candidate rule areas include globs, age/size limits, command-based cache pruning, open-file checks, low-disk behavior, simulator artifacts, logs and temporary files; exact policies remain undesigned.
- `/Users/blaz/Programming_local/Projects/restic-enhanced` is an earlier uncommitted Rust prototype with layered `.gitignore`/`.resticignore` handling; leave it untouched and consult it only as prior art. The thread confirmed it produced existing OneDrive restic snapshots, so this is not a claim that no backups exist.
- `/Users/blaz/Programming_local/Python/Projects/code_backuper` (cobr) is the separate zip-based predecessor; its git-aware skipping can lose local history and is not the backup-selection model for tend.
