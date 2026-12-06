// Facts for the proposal explainer. Sources: docs/proposed-design.md on branch design/proposal (sections in comments),
// docs/design.md, .hillclimb/tend-design/{attempts.tsv, log.md, judging/final-b2-*.md, candidates/r3-a-excl.md, r4-a2.md}.

export type Mark = "yes" | "part" | "no" | "unk";

// §4.3 permission table.
export const permission = [
	{ coverage: "uncovered", claim: "regenerable", unattended: { mark: "yes" as Mark, text: "delete after G1–G5" }, interactive: { mark: "yes" as Mark, text: "same" } },
	{ coverage: "uncovered", claim: "none", unattended: { mark: "part" as Mark, text: "suggest:unclaimed" }, interactive: { mark: "yes" as Mark, text: "delete after confirm, G1, G3–G5" } },
	{ coverage: "covered", claim: "ignored", unattended: { mark: "no" as Mark, text: "suggest:covered" }, interactive: { mark: "no" as Mark, text: "refused; delete by hand" } },
];

// §8.3 guards.
export const guards = [
	{ id: "G1", name: "Path invariants", check: "not a symlink, /, $HOME, a set root or its ancestor, a repo, tend's own dirs; no .git, no tracked file; same volume as quarantine", fail: "refused:G1, one alert" },
	{ id: "G2", name: "Permission", check: "coverage recomputed for this candidate now (§4.3 table)", fail: "suggest:covered / unclaimed" },
	{ id: "G3", name: "Busy", check: "one lsof per pass (0.39 s): nothing open at the path or its project root; no unless_running process", fail: "blocked:G3, retry" },
	{ id: "G4", name: "Idle", check: "newest mtime in the subtree ≥ 24 h old", fail: "blocked:G4, retry" },
	{ id: "G5", name: "Quarantine", check: "ledger intent, rename into quarantine/, fresh lsof, rename back if opened, remove the rest", fail: "name restored" },
];

// §4.3 worked cases.
export const cases = [
	{ path: "p/target", why: "gitignored, Cargo.toml beside it", rule: "regenerable", coverage: "uncovered", outcome: { mark: "yes" as Mark, text: "deleted once guards pass" } },
	{ path: "p/build", why: "gitignored; !build/ added to .resticignore after the last backup", rule: "regenerable", coverage: "covered (recomputed)", outcome: { mark: "no" as Mark, text: "suggestion" } },
	{ path: "p/target", why: "a .resticignore is unreadable, or another root of the set is missing", rule: "regenerable", coverage: "covered (fail closed)", outcome: { mark: "no" as Mark, text: "suggestion" } },
	{ path: "$HOME, /, a set root", why: "a buggy rule returns it", rule: "any", coverage: "ancestor of a root", outcome: { mark: "no" as Mark, text: "refused:G1, one alert" } },
];

// Q14 fix options for H2 (§17.1, report). B's 7-day window comes from the page brief; judges suggested 72 h (gpt) or N days (opus).
export const fixes = [
	{ id: "a", name: "A. Tool signature inside the candidate", h2: { mark: "yes" as Mark, text: "not claimed" }, h2note: "KiCad build/ holds no CMakeCache.txt, so the std ESP-IDF row stops claiming it (inferred)", t2: { mark: "unk" as Mark, text: "spike" }, t2note: "Cargo, Node, ESP-IDF builds write a signature; how many real artifacts carry one is unmeasured", cost: "one signature per std row; a spike" },
	{ id: "b", name: "B. A, plus a 7-day undo window outside low disk", h2: { mark: "yes" as Mark, text: "not claimed; other false claims undoable" }, h2note: "the window catches false claims from user rules too, except under low disk", t2: { mark: "unk" as Mark, text: "as A" }, t2note: "below 20 GiB quarantine empties at once, as today", cost: "a week of quarantined bytes; eviction rules" },
	{ id: "c", name: "C. Uncovered deletion suggest-only", h2: { mark: "yes" as Mark, text: "suggested only" }, h2note: "nothing uncovered is deleted unattended", t2: { mark: "no" as Mark, text: "nothing freed unattended" }, t2note: "covered paths are already suggest-only, so only declared commands act (inferred from §4.3)", cost: "tend no longer replaces cache-maintain.py" },
	{ id: "d", name: "D. Not coverage-first", h2: { mark: "no" as Mark, text: "depends on the class order" }, h2note: "the original Q14 classes let a false detection drop a path from backup and delete it (earlier explainer, options A and C)", t2: { mark: "part" as Mark, text: "reopens Q14" }, t2note: "back to the three-class proposal in docs/design.md", cost: "the Q14 analysis restarts" },
];

// File list (r2-b2, §4.1) against exclude list (r3-a-excl §4.1, measured on ~/Programming_local: 30 GB, 255 repositories).
export const listMeasures = [
	{ what: "Size", file: "9,930 entries, 964 KB", excl: "2,772 lines, 272 KB" },
	{ what: "Dry run, 12.4 GB / 427 k files", file: "56 s wall, 73 s CPU", excl: "61–63 s wall, 105 s CPU" },
	{ what: "Files selected", file: "426,494", excl: "427,172, a superset" },
	{ what: "snapshot.paths", file: "every entry", excl: "the roots" },
];
export const listFailures = [
	{ what: "Path created after tend's walk", file: { mark: "no" as Mark, text: "missed until next run" }, excl: { mark: "yes" as Mark, text: "backed up" } },
	{ what: "Directory moved mid-run", file: { mark: "no" as Mark, text: "silent gap; exit 0 (§17.4)" }, excl: { mark: "yes" as Mark, text: "backed up, unfiltered" } },
	{ what: "A wrong line", file: { mark: "no" as Mark, text: "data silently skipped" }, excl: { mark: "part" as Mark, text: "exit 1, or a sibling skipped" } },
	{ what: "Fails toward", file: { mark: "no" as Mark, text: "missing data" }, excl: { mark: "part" as Mark, text: "backing up more" } },
];

// §6.2 state, one writer per file.
export const stateFiles = [
	{ file: "dest-<name>.json", writer: "destination worker, tend run", holds: "per task: last_attempt, last_complete, last_snapshot, failures, not_before, error, progress mark, check cursor, damaged" },
	{ file: "set-<name>.json, .list", writer: "worker computing the selection", holds: "pruned entries (exposure), the list last given to restic" },
	{ file: "cleanup.json, ledger.jsonl, quarantine/", writer: "cleanup worker, tend clean", holds: "findings, rule errors, intents and completions" },
	{ file: "tick.json", writer: "tick", holds: "last tick, overdue notified" },
	{ file: "~/.local/state/tend-launch", writer: "launcher only", holds: "consecutive failed ticks, last cause" },
];

// §9 alert classes.
export const alerts = [
	{ cls: "Immediate", kinds: "root-missing, unreadable, fda-missing, damaged, coverage loss, refused:G1", fires: "first time", repeats: "daily (loss, G1: once)" },
	{ cls: "Needs you", kinds: "auth-expired, wrong-password, repo-missing, no-space, stale-lock, forget-incomplete", fires: "2nd failure in a row", repeats: "daily" },
	{ cls: "Overdue", kinds: "now − last_complete > 2 × every, no progress for 6 h", fires: "on crossing", repeats: "daily" },
	{ cls: "Scheduler", kinds: "3 failed ticks in a row", fires: "by the launcher", repeats: "daily" },
	{ cls: "Low disk", kinds: "cleanup pass ended below 20 GiB", fires: "once", repeats: "daily" },
	{ cls: "Never alone", kinds: "network, locked, interrupted, secret-unavailable, conditions", fires: "never", repeats: "show as overdue age" },
];

// §5 exit 3: what restic says about a skipped path.
export const skipped = [
	{ says: "no such file / does not exist", path: "a root", cls: "root-missing", effect: { mark: "no" as Mark, text: "alert; no forget" } },
	{ says: "no such file / does not exist", path: "not a root", cls: "vanished", effect: { mark: "yes" as Mark, text: "complete" } },
	{ says: "operation not permitted", path: "FDA probe failed, or a TCC folder", cls: "fda-missing", effect: { mark: "part" as Mark, text: "degraded" } },
	{ says: "permission denied, other", path: "any", cls: "unreadable", effect: { mark: "part" as Mark, text: "degraded" } },
];

// §7 upkeep.
export const upkeep = [
	{ task: "forget", due: "after a complete backup of the set", scope: "--host <machine> --tag set:<n> --group-by host,tags", stops: "damaged" },
	{ task: "prune", due: "7 d, no backup due here", scope: "repository-wide, unreferenced data only", stops: "damaged" },
	{ task: "check", due: "7 d", scope: "--read-data-subset=n/20, n = 1..20", stops: "—" },
	{ task: "drill", due: "30 d per set and destination", scope: "20 sampled files ≤ 64 MiB, restored, hashed", stops: "< 2 GiB free" },
];

// §15 challenges.
export const challenges = [
	{ id: "C1", d: "D6", says: "use kondo-lib for artifact detection", proposal: "own ~150-line Starlark marker table, claims need two signals", evidence: "kondo 1d351ca: closed ProjectType enum, no registration API (ESP-IDF, STM32 need a fork); stops at the first project root; names build, bin, obj, vendor on one marker", status: "verified by all three judges" },
	{ id: "C2", d: "D9", says: "configurable network/power conditions", proposal: "power only: when = [on_ac()]", evidence: "nothing verified detects a metered network or SSID from a launchd agent", status: "weak: gpt names NWPath.isExpensive / isConstrained, no Location permission" },
	{ id: "C3", d: "D10", says: "check-config validates secret availability", proposal: "a warning, not a failed rebuild", evidence: "a locked keychain makes security exit 152; activation may run outside the GUI session (inferred)", status: "152 reproduced by ds; opus could not verify" },
	{ id: "C4", d: "D11", says: "these configurable defaults", proposal: "only every and keep; prune 7 d, check 7 d, drill 30 d fixed", evidence: "no present need; two Macs sharing a repo could disagree on prune timing; a named argument can be added later", status: "judges agree; ds calls it a scope cut" },
];

// §17 known issues, with who rated them in the held-out judging (judging/final-b2-*.md).
export const issues = [
	{ n: 1, issue: "False claim on uncovered data (H2)", detail: "gitignored KiCad build/ beside sdkconfig + CMakeLists.txt: claimed, deleted, no undo; exposure hides claimed entries", severity: "Blocking", who: "opus, ds; gpt high" },
	{ n: 2, issue: "G1 tracked-file test lacks a pathspec", detail: "ls-files without -- <candidate> lists the whole repo and refuses every artifact", severity: "Blocking", who: "ds (reproduced)" },
	{ n: 3, issue: "A mount under a root leaves the backup", detail: "--one-file-system: exit 0, empty stderr, contents absent", severity: "Blocking", who: "ds (observed)" },
	{ n: 4, issue: "A directory vanishing mid-run exits 0", detail: "a scan error line or none; the file list makes it a silent gap", severity: "Silent gap", who: "ds, round 3 (reproduced)" },
	{ n: 5, issue: "Verification gaps", detail: "damaged clears on a payload-blind check; drill sees one path group; files_restored counts dirs; check's exclusive lock blocks other Macs", severity: "Blocking", who: "ds; opus, gpt on damaged" },
	{ n: 6, issue: "Retention of vanished roots", detail: "a root gone for good ages out within about a year, no alert", severity: "Serious, bounded", who: "ds" },
	{ n: 7, issue: "Smaller corrections", detail: "P2's re-include argument false; exit 0 complete despite sleep; quarantine and state must be hard G1 refusals; no worker watchdog; tend init prints the only password", severity: "Minor", who: "gpt, opus, ds" },
];

// Held-out scenarios as the judges walked them (judging/final-b2-{gpt,opus,ds}.md).
export const heldOut = [
	{ id: "H1", what: "Laptop stolen, new Mac", verdict: { mark: "part" as Mark, text: "safe, runbook gap" }, note: "no command imports an existing password; old Mac's token and key not revoked" },
	{ id: "H2", what: "Hand-made KiCad build/ looks like an artifact", verdict: { mark: "no" as Mark, text: "unsafe" }, note: "deleted unattended, no snapshot, no undo" },
	{ id: "H3", what: "Second Mac shares the repo, prune vs backup", verdict: { mark: "yes" as Mark, text: "safe" }, note: "foreign lock waits; forget scoped by host and tag" },
	{ id: "H4", what: "check finds a missing pack", verdict: { mark: "part" as Mark, text: "safe, overstated" }, note: "backups before repair index reuse the missing pack yet read complete" },
	{ id: "H5", what: "Rule returns $HOME and a symlink to /", verdict: { mark: "yes" as Mark, text: "safe" }, note: "refused:G1, one alert each" },
	{ id: "H6", what: "Three weeks asleep, wakes on tethering at 8%", verdict: { mark: "part" as Mark, text: "safe, unhelpful" }, note: "no metered gate: backup, check and drill run on the hotspot" },
];

// §16 recommendations not among the five decisions on this page.
export const otherRecs = [
	{ n: 4, what: "Stable launcher that spawns, waits, alerts after 3 failed ticks (P9)", rec: "Yes" },
	{ n: 5, what: "Detached per-destination workers (P3), subject to the FDA inheritance spike", rec: "Yes" },
	{ n: 7, what: "Consent to deletion is mode = \"delete\", no separate approval", rec: "Yes" },
	{ n: 8, what: "Overdue waits while an upload advances, up to a 6 h stall", rec: "Yes" },
	{ n: 9, what: "Recovery by attestation (P12); tend init explicit, never auto-init", rec: "Yes" },
	{ n: 10, what: "Backups continue while damaged, against restic's guide", rec: "Yes (judges: not complete before repair index)" },
	{ n: 12, what: "Accept the liveness gap for an agent unloaded outside a rebuild", rec: "Yes, until a second host exists" },
];

// attempts.tsv: primary score = mean of the gpt and opus judges (oracle v1.1). Notes give the same-round incumbent where it decided.
export const rounds = [
	{ name: "design.md", note: "baseline", score: 5.17, proposal: false },
	{ name: "r0-b", note: "gpt draft", score: 7.28, proposal: false },
	{ name: "r1-b1", note: "merge, kept", score: 7.78, proposal: false },
	{ name: "r2-b2", note: "kept; rescored 7.89, 7.94", score: 7.78, proposal: true },
	{ name: "r3-a", note: "exclude list; r2-b2 7.89", score: 7.78, proposal: false },
	{ name: "r3-b", note: "cuts; r2-b2 7.89", score: 7.78, proposal: false },
	{ name: "r4-a2", note: "exclude list; r2-b2 7.94", score: 7.56, proposal: false },
	{ name: "r2-b2 held-out", note: "baseline 5.17", score: 7.67, proposal: true },
];
