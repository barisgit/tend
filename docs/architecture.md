# tend design

tend is one Rust tool for restic backups, cleanup of rebuildable clutter and repository upkeep,
on macOS and Linux servers. Backup and cleanup share one picture of which files
matter: discovery, ignore rules, configuration and backup state. Backup comes first: data loss is
the primary concern. The README lists what works today.

## Backup

- restic is the engine: it owns encryption, deduplication and repository operations. Backups need
  no tend-specific format, metadata or index; plain `restic restore` restores them. `tend restore` handles archive markers only.
- `machine` in `config.star` is passed to restic as `--host`, not the OS hostname, so a
  replacement machine continues the same snapshot history.
- Roots and exclusions are user configuration, with layered `.gitignore` and `.resticignore`;
  `.resticignore` can re-include ignored files such as `.env`. A set's `keep` lines do the same
  for every repository in the set, like `!` lines of a `.resticignore` at each root: below
  `exclude` and every `.resticignore`, above `.gitignore`. They are opt-in (`std_keep` is
  `.env`, `.env.*`), so no default changes what existing sets back up. Cloud sync is not a backup.
- Below a `.resticignore` that cannot be read, neither git's ignore files nor the outer
  `.resticignore` files apply, since it may re-include what they drop, also inside
  a directory git ignores. The set's `exclude` still does.
- A git repository is backed up whole: the filtered working tree plus all of `.git`, so unpushed
  commits, stashes and local branches survive. Git state feeds status and cleanup guards, never
  skips history.
- A file git tracks is backed up though an ignore line matches it, whatever spelling the index has
  for it: on a case-insensitive filesystem the disk may say `gen/` where the index says `Gen/`, and
  macOS and Linux may differ in Unicode form. The walk lists all tracked files and compares folded
  names itself, because git matches ignore lines against the index's spelling. Where the two
  spellings are different files, the untracked one is backed up too.
- tend walks each set and hands restic an exact exclude file; restic walks the roots; it never hands restic a file list,
  because an exclude file fails toward backing up more (a directory created mid-run stays under
  its root) while a file list fails silently (restic exits 0 when a listed directory vanishes). Measured on
  a 30 GB code folder: 2,772 exclude lines versus 9,930 list entries, 61-63 s versus
  56 s dry run. Set `exclude` lines may only drop paths, never whitelist. No gitignore form
  re-includes a file under an ignored parent directory; `!dir/`, `dir/*`, `!dir/keep` is the form.
- A destination is exactly one restic repository. A set can go to several, each with its own
  `restic backup`, not `restic copy`, for independent redundancy. Sets and machines may share a
  repository for deduplication; separate repositories isolate at the cost of separate uploads.
- A cloud drive is reached through restic's rclone backend, not a repository inside the local sync
  folder, which would need staging space and inherit sync fragility.

## Schedule and upkeep

- The daemon runs resident under launchd (`KeepAlive`) or systemd (`Restart=always`) and spawns restic and cleanup work as
  child processes, so a stuck upload never stalls scheduling. Measured idle cost: 0.75 MB RSS;
  5.9 MB with one FSEvents watch on all of `~`, the growth path for an incremental walk. A
  launchd timer would not be simpler: it would still need a hang watchdog and a second start path
  on wake. launchd restarts a crash, not a hang, hence the 30-minute progress watchdog.
- Work is due by the age of the last complete backup per (set, destination), never by a fixed
  clock; destinations never block one another. Only `every` and `keep` are configurable; prune,
  check and power-gate settings are fixed until a need appears.
- On Linux `agent print` emits a systemd user unit. `KillMode=mixed` lets the daemon stop
  workers before systemd kills stragglers. Alerts go to stderr (the journal) and `status`;
  servers have no battery gate. Linux uses `password_file`, not macOS Keychain.
- On macOS conditions are power only. Network conditions (metered, SSID) are not gated, because nothing
  verified detects them from a launchd agent.
- An incomplete backup (unreadable paths) retries on the failure backoff and does not hold forget,
  prune or check: an unreadable local file says nothing about the repository.
- Forget is restricted to this machine and set, always keeps each set's newest snapshot and
  rejects zero retention. Prune still reclaims repository-wide unreferenced data, so it contends
  with other machines sharing the repository.
- Forget never removes the last snapshot that held a root the set no longer backs up, because the
  policy counts snapshots, not what is in them. The policy only runs as `--dry-run`, and exactly
  what it names minus the protected snapshots is forgotten by id. For every path a snapshot of
  the set was made of and the newest was not, the latest snapshot made of it is protected, unless
  the newest one holds the path with content through a wider root: an exclude can drop it from
  there, so `restic ls` says, and an empty directory or no answer protects.
  - A listing that skipped an unreadable snapshot or lacks the one just written, a dry run tend
    cannot read, or one that names a snapshot the listing lacks, removes nothing and is a failure.
  - The snapshot just written is never removed, though an older one dated ahead by a wrong clock
    may pass for the newest to the policy.
  - The snapshot the next selection comparison needs is protected too, so a comparison without an
    answer does not hold forget back. So are those live `selection-shrunk` alerts name, so no alert
    points at a snapshot retention removed.
  - No tags: tagging rewrites the snapshot and moves it out of the `host,tags` group. No grouping
    by paths: it would freeze the whole history of every earlier set of roots.
  - Protection has no expiry and ends when the root is backed up again. The protected snapshot may
    come from an incomplete backup, which restic's listing does not tell, so it may lack files an
    older one had. restic leaves a root missing on disk out of a snapshot's paths; that backup is
    incomplete, so no forget follows it.
  - Only roots count: a directory excluded inside a root ages out once its
    `selection-shrunk` alert ends, and so does what a root held before it was emptied or partly excluded.
- tend clears only provably dead restic locks of its own machine, never foreign ones, and none
  while it cannot read one of them: it tries the command once more instead.
- On repository damage tend alerts, stops forget and prune for that destination and keeps backing
  up; repair is the user's. `damaged` records which verifier found it (check, drill) and clears
  only when each of them passes again (`tend check <dest>` runs both at once): a check reads no
  file contents, so it cannot clear what a drill found, and a sample cannot clear a check's
  finding. Observed on restic 0.19.1: after a data pack is lost a plain backup uploads
  0 B and check still fails, because the index still lists the lost blobs; only
  `restic repair index` then a backup re-uploads them. A corrupted pack (the drill sees
  `ciphertext verification failed`) needs `restic repair packs` on the packs
  `check --read-data` names, in place of `repair index`, as restic's troubleshooting guide
  says. So the alert names the repair commands; tend runs none of them.
- The restore drill proves files come back byte for byte, which the check's rotating 1/20 of
  pack data does not. Weekly after the check, per (set, destination): tend's own walk of the
  live tree draws 30 files outside `.git` and 30 inside (each a uniform reservoir sample of kept
  regular files up to 64 MiB whose ctime predates the pair's last snapshot, apart so that
  neither crowds the other out), `restic ls` of exactly those paths reads what the
  latest snapshot recorded, files whose size, mtime and ctime still match go to one
  `restic restore --include-file --verify` in `dests/<dest>/drill/`, and each restored file
  is compared byte for byte with the live one. Listing only the sampled paths avoids the
  whole-snapshot listing (17 s, 223 MB for 432k files). Changed or missing files are skipped;
  when nothing is left to compare the drill is inconclusive: shown, not alerted, not a pass.
  A restic error naming a sampled file marks that file, one naming only other paths (a
  parent directory) marks every sampled file of the set, and a file not restored or one that
  differs marks itself; any of them marks `damaged`. Network errors, per file or not, and
  interrupt, lock and password failures back off like any task; a set that halts or fails after an
  earlier set found damage ends the drill with that damage. Files that failed are
  drawn again by the next drill, so damage is re-tested where it was found, as the check
  re-reads its bucket. Only the drill's walk descends into `.git`. A path that would pass
  `PATH_MAX` once restored under the scratch directory is never drawn: restic cannot write it
  there, which says nothing about the repository. A file recorded as damaged that cannot be tested
  again (its path is too long, it cannot be looked at or read, the last snapshot lacks it) stays
  damaged and alerted, since nothing disproved it, until it is proven changed or gone. A drill cut short
  keeps the last findings of the sets it did not reach.
- A rule change that takes backed-up paths out of the backup (`selection-shrunk`) is found by
  asking the previous snapshot, because the exclusions alone cannot tell it from a build
  directory that appeared already ignored. Per (set, destination) a baseline keeps the snapshot
  id, roots and excluded paths of the last compared complete backup. After the next complete one,
  newly excluded paths and roots removed, or dropped from a wider root by a rule, are looked up in that snapshot with `restic ls`; without
  any, restic is not asked. Lost is only what the snapshot holds as a file that is still on disk
  and not backed up: a file deleted since is no rule's doing, though its deletion can fold an
  ignored directory into one new exclusion, and a directory held empty lost nothing. Only "not
  found" proves a file gone. Subdirectories are listed level by level until a file decides, in
  bounded argument lists. The backup is recorded first and the comparison is a task of its own to
  the watchdog from before it reads anything, so it can fail or hang without failing the backup or
  making it due again.
  - No answer (restic, or a path on disk that cannot be looked at) keeps the baseline for the next
    backup, and forget keeps the baseline's snapshot meanwhile. So does a walk that
    backed up more because git or an ignore file failed: its extra paths would look dropped once
    the rules apply again. The pair counts postponed comparisons, since when and why; from the
    second in a row, network and lock failures aside, `failing` names the cause until one is
    answered, its baseline written. Asked to stop, a comparison starts no further restic command
    and counts nothing. A baseline snapshot missing from a complete listing starts a new baseline.
  - Delivered once per change, because it may be intended, and shown for 7 days. A path leaves the
    alert once the walk selects it again and drops nothing below it, decided locally: restic is
    never asked about an old alert. What a narrowed rule still drops thus keeps the path, but so
    does something below it that was never backed up, until the 7 days end.
  - Not found: what an incomplete backup shows, changes made before the first complete backup of a
    tend that keeps baselines, and files first backed up while a comparison was postponed and
    dropped before it was made up, since the older baseline snapshot does not hold them.
- The `low-disk` alert fires only when a low-disk cleanup pass could not free enough space.
- `tend status` shows `damaged` ahead of "waits for backups".

### State

Under `~/.local/state/tend/`: `dests/<dest>/{lock, upkeep.json, drill/, sets/<set>.json,
sets/<set>.exclude, sets/<set>.selection}`, `sets/<set>.json`, `daemon.json`, `daemon.lock`, `usage.json`, `usage.lock`, `clean/` (quarantine
and ledger), and `removed/<id>/` (what the user removed: `receipt.json`, `object`, and `purging` once its deletion began). `usage.json` holds the measurement task and its samples; a damaged one counts as none. One lock per destination, so its upkeep never overlaps its backup and destinations
never wait on each other. `<set>.selection` is the baseline and the full lists of lost paths; the
pair's `<set>.json` carries counts and examples, since every pass and `status --json` read it. `drill/` is the drill's scratch restore, removed after each drill and
by the next one when a drill was killed; every walk excludes the state directory and no backup
root may hold it.

## Archive and restore

- A set opts in with `archive_after` (minimum 24 h). The selection walk supplies repository
  boundaries and exclusions, and the archive is the set's selection of the checkout. Archive is not a cleanup rule: it needs every destination,
  online Git evidence and an independent restore of the whole repository. An exclusive daily
  worker drains existing work, takes the cleanup lock and locks each participating destination
  without waiting. Its attempt timestamp survives restarts. The watchdog sees entries visited,
  bytes hashed and restic progress. If cleanup holds the lock after a watchdog kill, the
  daemon retries the alert until it obtains the lock or a newer archive result supersedes it.
- Preview checks tracking refs in an isolated Git view. Apply checks live origin tips twice.
  The newest file mtime in the tree, including Git metadata, sets the age; directory times
  are ignored because cleanup's deletions touch them, and this is not last access. Restore
  touches `.git/HEAD` so a restored project starts a fresh period. The walk reports set
  drops inside a folded gitignored directory separately. A drop inside an already verified
  discard belongs to that artifact. On a partial walk, re-walk each checkout independently
  and still report the incomplete set.
  Unsupported states fail closed; modified or untracked work blocks.
- The archive discards excluded directories that the embedded `std_artifacts` table recognizes
  and that pass cleanup's checks (row, markers, signature, G1 including tracked files and nested
  repositories, G3, G4). Excluded, untracked regular `.DS_Store` files can also be discarded.
  An exact restic exclude line keeps each discard out of the archive, and retirement removes it
  with the checkout. Other exclusions block with their paths and sizes, including ignored media,
  `.env`, unnameable paths and drops inside folded ignored directories outside verified discards.
  A file backup keeps inside an artifact keeps the artifact from folding, so its excluded
  siblings block. The user can remove blockers or keep them in backup (`.resticignore`, `keep`).
- Apply measures, then selects again with a walk of the checkout alone (`walk_under`).
  Two fingerprints guard retirement: the
  BLAKE3 digest of the selection, and a metadata fingerprint (name, mode, size, inode, mtime,
  ctime) of every discarded subtree, compared after the backup and on the held checkout.
  Open-file scans bracket the held hash to catch writers that retained descriptors across
  the rename. They do not exclude writes: a writer missed by both scans can edit a file
  after it was hashed and lose that edit when the held checkout is removed.
  Like backup, archive gives restic exact exclusions, not an immutable source tree. Files
  created after selection can enter the snapshot. Verification protects retirement, not
  confidentiality: a mismatch leaves the checkout in place and the snapshot in retention.
  A missing checkpointed snapshot is proven by a warning-free listing of the machine's
  archives, never inferred from an empty lookup, so a flaky backend keeps its checkpoint.
- Archive backups use only `tend:archive`, never a `set:` tag. Normal forget cannot select them;
  prune preserves referenced packs. Per-tree, per-destination ID checkpoints let retries reuse
  a copy after another target failed. No automatic archive expiry or snapshot deletion.
- Each copy is restored into private staging and reread with progress for the watchdog.
  A BLAKE3 fingerprint covers sorted relative names, modes, file contents and link targets of
  the selection, not extended metadata; the marker lists the discarded artifacts. Persist a receipt
  and a sibling marker before the no-replace rename into the receipt. Check the held tree and
  open files again before descriptor-relative removal. Never feed an interrupted checkout to
  cleanup recovery: surface it for inspection; only abandoned verification scratch is disposable.
- Restore takes the configured destinations from the set, not from arbitrary URLs in a marker.
  Require a matching machine, full archive ID and digest, verify in staging, then publish to
  the marker's sibling without replacement. An interrupted hold for that path blocks restore.
  Publication precedes marker removal: if both exist after a crash, inspect the checkout
  instead of retrying over it. A touched `.git/HEAD` prevents immediate eviction.
  Finder is a confirmation front end for the same CLI, not a second restore implementation.

## Cleanup

- Rules are embedded Starlark: they return path findings and nothing else, and have no
  filesystem or process access. The Rust engine owns every action and safety check.
- Artifact detection is tend's own marker table (`std.star`), not kondo-lib: kondo's project types
  are a closed enum (ESP-IDF and STM32 would need a fork), its scan stops at the first project
  root, and it treats `build`, `bin`, `obj` and `vendor` as artifacts from a marker alone.
- Permission is coverage first. Detection never removes a path from backup. A covered path is only
  suggested. An uncovered path is deleted unattended only when a `mode = "delete"` rule claims it,
  the engine guards pass, and a signature the build tool itself writes lies inside the candidate
  (`CMakeCache.txt`, `CACHEDIR.TAG`, a package manager's state file). It must be a file with content
  only that tool writes, since an empty `pyvenv.cfg` proves nothing; Bun's store is a directory that is not
  empty. For a signature from the user's own row, any text will do. Markers alone are not enough:
  they once deleted hand-made KiCad outputs in a gitignored `build/` beside `sdkconfig` and `CMakeLists.txt`.
  Cost: nothing is freed for an artifact type until its signature is known.
- `node_modules` is the exception (`bun_install` on its row): Bun's hoisted installs and the
  members of its workspaces carry no state file; measured on one code folder, 7 of 409 had one. A
  lockfile beside them is still no signature, because it says nothing about what is inside. Without
  a signature the engine wants all of this, at planning and again right before the deletion:
  - The nearest `bun.lock`, no higher than the root of the same repository, is itself tracked by
    git and lists the project's directory under `workspaces`. Only the text format: npm, pnpm and
    Yarn write state files, and `bun.lockb` cannot be read exactly.
  - Every real directory in `node_modules`, or one level down in an `@scope`, has a record of its
    own there: under its name at the root, under `<member name>/<name>` in a member. Its
    `package.json` carries the name in that record. A package put there by hand has a
    `package.json` too, and no install brings it back. Only a package from a
    registry counts: a local tarball, folder or git source may be gone, leaving the only copy here.
  - The rest is links, a `.bin` of links only, and `.cache`, `.vite` and `.vite-temp`, whatever
    they hold: caches by convention, and deleted with every signed `node_modules` already. There
    is at least one package or link.
  - Versions are not compared: an install older than its lockfile is still an install. One with a
    package the lockfile has since dropped stays suggested.
  - Not found, as with a signature: files edited or added inside a package directory, such as a
    `bun patch` left idle without its `--commit`.
  - Archive does not take this proof: it removes the whole checkout, so it wants the signature.
- G1 refuses a candidate that is or holds a repository: a `.git` in any case, since macOS takes
  `.Git` too, or a directory with a file `HEAD` and the directories `objects` and `refs`, which is a bare one.
- What was found open after its rename goes back. When its name is taken by then, the ledger records
  `held`, and later passes only try to put it back, whether or not it is still open.
- G1 asks git for tracked files ignoring ASCII case, because on a case-insensitive filesystem an
  index entry under `Build/` is the file in `build/`. A case-sensitive one refuses more than it must.
- `children(dir)` lists a cache's direct children for rules over tool caches that no command
  prunes safely. Suggest only: nothing a tool writes tells a stale entry from a needed one, and age
  is modification time, for a cache usually the download, not the last use. A child never has a
  signature, so the engine cannot reach `would-delete` for one, whatever the config says; on top,
  `mode = "delete"` is a config error. Consent and guards for deleting are undecided (issue #34).
- Consent is the rule's mode: rules start in `suggest`, the user reviews
  `tend clean --dry-run --rule <name>` and switches to `delete`. An edited delete rule acts at the
  next pass without further approval; a widened selector acts before the user sees its findings.
- Opening the source parent refuses symlinks in every component (`O_NOFOLLOW_ANY` on macOS,
  `openat2` with `RESOLVE_NO_SYMLINKS` on Linux). No fallback to a last-component-only check.
  Linux removal also refuses nested bind mounts, even on the same device. A failed or empty
  `lsof` listing blocks cleanup. User services cannot see every other user's open files: only
  enable deletion for private trees whose processes are visible to the service.
- A backup root may not contain the quarantine, so with the default state directory it cannot
  be the whole home folder. A cleanup rule may scan home; G1 protects the quarantine.
- Below 50 GiB free on the home filesystem, the daemon triggers early cleanup and sets
  `ctx.low_disk`. The idle drop (7 to 2 days) lives in `std_idle`, not the engine; the engine's 24 h idle
  guard applies to every rule.
- A tool's own store (pnpm store, uv cache, simulator runtimes) is pruned by the tool: a top-level
  `command(name, argv, due, ...)`, not part of any rule. The declaration is the user's trust
  statement, so a run has no coverage, claim or signature; it is gated by its `mode`, its
  `unless_running`, its `due` and failure backoff.
- `clean --command NAME` selects one command instead of rules, recovery or the full command
  list. Naming it gives consent regardless of mode and skips only `due`, not failure backoff.
  The existing lock, process checks, timeout and ledger apply; the next `due` sees the run.
  Refresh only that command in the last pass record, if any. Do not move the next pass,
  replace its totals or clear rule or `due` failures; no rule or `due` was evaluated.
- Cadence is config, not engine policy: `due(ctx)` is a Starlark function evaluated like a
  rule's `evaluate` (contained child, same limits), seeing the pass's facts and the command's
  `last_run` from the ledger (`finished`, `low_disk` at its start, `ok`). `std_every` in
  `std.star` is the standard one: a period since the last run, a failed last run, and optionally
  once per low-disk episode (low now, and the last run was not). A failing `due` is that
  command's error, never a load error, so it cannot stop backups. The engine keeps what must not
  depend on config: a failed or timed-out run backs off like any task (15 min, 1 h, then 6 h)
  whatever `due` says, and two such runs in a row of a delete-mode command, or two passes in a
  row its `due` fails, raise `command-error`; an interrupted run or one `unless_running` held
  back is not a failure.
- `argv[0]` resolves to an absolute path on tend's `PATH` when the config loads; one that does not
  resolve is a `check-config` error but only a failed run at run time, because the daemon's `PATH`
  (set by its service) may lack a tool the shell has, and that must not
  stop backups; a relative path resolves nowhere and is a config error. No shell; `cwd` is
  a private, randomly named `tend-command-*` directory under the system temp root, empty at the start and removed after
  the run (a killed run may leave it behind): `/` is read-only on macOS and tools such as pnpm write
  temp files in `cwd`, while npm and pnpm look upward from `cwd` for a project, and home holds
  one when it has a `package.json`; only `PATH` and `HOME`; its own process group killed at
  the timeout (10 min default), once the command exits (a helper it left running goes too) and
  when tend is told to stop (SIGTERM, SIGINT, SIGHUP), after recording the run as interrupted.
  Freed space is the change in free bytes around the run, approximate.
- `unless_running` holds a command (G3) while a process other than tend and the processes that
  started it has that name as its executable's basename or any argument's, so a script run by an
  interpreter or launcher (`node …/pnpm`, `corepack pnpm`) is found by its own name. Matching
  more than needed only delays the command.

## Local Git work

`projects` inventories backup roots, not the filtered backup selection. Look inside ignored
and excluded directories but not through symlinks, inside `.git`, or inside bare stores. A nested
repository (including a checked-out submodule) or linked worktree gets its own row, not files
on its parent's row. When roots overlap, list a path once under the first declared set.
Linked checkouts show their own HEAD and file status but the repository's
shared history and stashes. Query those once per common Git directory on each invocation.
Discovery and inspection use the same work-stealing pool: whole subtrees and batches of adjacent
checkouts vary too much in cost for fixed assignments. Eight concurrent walks were faster than
using every core on a laptop. One protected `git status` lists ignored and untracked files
together; if status fails, still ask Git for the ignored files separately.
Size is an exact directory lookup
in the latest matching usage sample, never a new measurement. Git lists ignored names; skip
`.DS_Store` and standard cleanup output proven by a signature or Bun lockfile, then stat the
remaining names without following links. Show incomplete checks on the row, not zero counts.

Removal and inventory share Git queries. Pushed is relative to local remote-tracking refs,
not a live check. Count local branches first for examples, then commits added by tags and
worktree HEADs, excluding remote history in both. The remaining commits reachable only from
other refs get their own count and namespaces (`other-refs` on removal). A commit with several
names counts once. Exclude `refs/stash` from that walk and count stash entries by reflog.

## Removal by hand

`tend browse` shows one level of a directory, `tend remove` moves paths into a hold, `tend removed`
restores or purges them. The user may remove any file of his own, so permission is not coverage as in
cleanup: it is an informed yes, and the undo is the safety net.

- The check states facts, never "safe" or "backed up": a record says that a backup was complete, not
  that a snapshot holds these bytes. What cannot be undone or known is refused: what tend and its
  backups need, mounts, open files, other users' files, folders macOS guards, anything unreadable
  inside. What may exist nowhere else is a warning to accept, and so is a check that could not finish.
- Two commands with a token between them, not one with a prompt: a window or script shows the facts,
  and the removal must act on what was shown. The token names the object (device, inode, birth time)
  and counts its warnings; a replaced object, a new warning or a higher count stops that item. It is
  no secret: consent is `--accept`.
- Protected paths are compared by device and inode. macOS shows `/Users` twice, and a
  case-insensitive filesystem has many spellings of one name. The links that lead to them are
  protected too: without a linked state directory tend would start a new one and strand the hold.
- An open file counts under any of its names, by inode. It is looked for again after the move, and
  what was opened meanwhile goes back.
- `changed` compares with when the last *complete* backup began, per destination of the set, since a
  file written while it ran may have been missed. A moved file keeps its times, so a directory whose
  status time is newer than its modification time dates everything in it. Two moves escape: a file
  moved in before that backup but skipped by it, and a move followed by another change in the same
  directory.
- `left-out` is what the set selects now but its last complete backup did not, by the baseline that
  backup recorded. Without a baseline of that very snapshot the check could not finish.
- Signed build output is `clear` whatever the backup says, by the same signatures as cleanup, but
  only a file proves it: with Bun's directory the backup's warnings stay. Git's always do.
- Git runs in repositories that may come from anywhere, so it must run nothing they name: filter
  programs are overridden, hooks and `fsmonitor` are off, commits are listed by `rev-list`, which heeds no
  configuration, and the index is not refreshed. The archive's isolated view is not used because it
  refuses worktrees and submodules. A file only its filter could compare is a check that could not finish.
- What a repository is needed for is asked apart from its work tree's status, which a damaged index
  ends. Linked worktrees that cannot be told are refused. A submodule's repository in `.git/modules` is
  looked at even when its folder is gone: `git submodule deinit` leaves unpushed work there. A part of
  a repository is refused like all of it while a worktree elsewhere needs it.
- The hold is not cleanup's quarantine: recovery there deletes what a pass left behind, unless
  it is recorded as `held`. Nothing but
  the user's restore or purge touches `removed/`; the cleanup scan and the usage walk pass over it, or
  a removal would show as growth. It lies on the state volume, because only a rename is atomic, so
  paths on other volumes are refused.
- The receipt is on disk before the move and keeps the accepted facts. It omits the device number,
  which may change at reboot. An item that does not match its receipt, or whose receipt names no
  plain absolute path, is `needs_inspection` and neither restored nor purged, also after a purge that
  was interrupted. In its folder tend deletes only its own files; anything else stays and is shown.
- A restore replaces nothing, creates no directory and follows no link. When the original folder is
  held too, the error names that item. It needs no config, so a broken one never blocks an undo.
- A purge records its intent first. An interrupted one shows as `partial` and goes on only when the
  user purges again: resuming by itself would delete without anyone asking. Holding frees nothing,
  so `tend status` says how much is held.
- Removing, restoring and purging take the cleanup lock, waiting 5 s before they answer `busy`.

## Disk usage

- `usage(roots)` is opt-in; the report explains, it never decides what to delete. No directory
  name is special: size and growth alone select what is listed.
- A full walk each time, not an incremental index: 6.2 million entries took 46 s and 21 MB of
  resident memory on a laptop at normal priority. A directory's total goes to its parent once
  everything below it is read, so memory follows the directories in progress, plus some 60 bytes
  per file with several hard links: tens of millions of those would take gigabytes.
- A hard-linked file belongs to its shallowest link's directory, then the first by name. The
  choice must not depend on thread order, or bytes would move between samples and pass for
  growth. Removing that link still moves them to the next one, which can. `tend browse` measures what
  the sample lacks by itself, so there a file linked from both sides counts twice.
- APFS clones count in full: finding shared blocks needs `getattrlist` and so unsafe code. When
  the measured sum exceeds what the volume uses, the unmeasured space is left out.
- Folders macOS guards with a privacy prompt are matched by resolved path before anything opens
  them, and no directory is opened through a symlink. The daemon cannot tell whether it was
  granted access without risking the prompt, so the list applies always and the report says what
  was passed over. `/System/Volumes/Data` is a second way to `/Users` and others: roots through it
  are taken from `/`, and a walk from `/` leaves it out. Bind mounts on Linux do count twice.
- Only the measurement looks at the roots, so a bad one cannot invalidate the config and stop
  backups. Samples compare only when they measured the same resolved roots.
- A sample keeps directories of at least 256 MiB. One missing from the older sample may have held
  almost that, so its growth is stated less 256 MiB, as a lower bound.
- Growth is explained bottom-up: a directory is listed for what it grew by apart from the listed
  ones inside it, from 1 GiB; less is left to its parent. So parent chains collapse and no byte is
  listed twice. A directory in both samples shows its true growth, whatever was deleted beside it.
  One missing from the older sample is reduced by the recorded sizes of the directories that
  vanished from the same parent, each byte once, so a cache's `v2` in the place of `v1` shows the
  difference; an unrelated folder removed right beside a new one reduces it too. An emptied folder is
  still there, so it does not: a sample notes those (`shrunk`).
  What the older sample could not read is not claimed as growth, there or above.
- The measurement is a worker of its own under the watchdog, at low CPU priority (launchd already
  gives low IO priority). Nothing waits for it, a daily archive's drain included, and it does not
  start while cleanup or archive runs. A candidate it happens to have open counts as busy (G3)
  and is taken by a later pass; exempting it would open a hole in that check.
- Its attempt is recorded as failed before it starts, so a crash or a watchdog kill backs off
  like any failure. Failures show in `tend usage`, not as an alert: nothing is at risk. A sample
  or a backoff dated where the clock cannot have been holds nothing back.
- The `low-disk` alert names growth from the samples there are and never waits for one. Alerts are
  rate-limited by condition, not by text, so changed growth never repeats one within the day.

## Configuration

One `config.star` holds destinations, sets, schedules and rules, with secret references
but never secret values (Keychain items or rclone-managed credentials, resolved at
runtime). Only the embedded `std.star` can be loaded with `load()`. The config is `$XDG_CONFIG_HOME/tend/config.star`,
`~/.config/tend/config.star` when that is unset; `--config` overrides both. A deployment tool
can run `tend check-config` on activation: secret problems are warnings, so a locked keychain
cannot block an unrelated rebuild. Full Disk Access needs a fixed binary path, and an upgrade must
restart the daemon (`launchctl kickstart -k`).

## Distribution

Public on GitHub (`barisgit/tend`) under MIT, the Rust default: crates.io ships the full source
anyway. The crate is `tend-backup` because crates.io `tend` is taken; the command stays `tend`.
Open questions and planned work live in the GitHub issues, not here.
