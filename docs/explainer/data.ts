// Facts for the explainer page. Decisions and open items mirror docs/design.md; disk numbers come from
// ~/.config/nix-darwin/BACKLOG.md (section "Disk hygiene tool"). Update design.md first, then this file.

export const decisions = [
	{ id: "D1", area: "scope", title: "Backup and cleanup in one tool, backup first", detail: "Data loss is the primary concern. Both jobs need the same knowledge of projects and rebuildable artifacts." },
	{ id: "D2", area: "scope", title: "Rust, with restic as the backup engine", detail: "restic owns encryption, incremental deduplication and repository operations. A fresh codebase: cobr's Python/zip approach is dropped, restic-enhanced is reference only." },
	{ id: "D3", area: "scope", title: "One tool for backup, cleanup and status", detail: "They share discovery, ignore rules, configuration and backup state; splitting them would duplicate that knowledge and complicate backup-aware cleanup." },
	{ id: "D7", area: "scope", title: "The binary is named tend", detail: "crates.io `tend` is taken by an unrelated process supervisor, so publishing would need another package name (tendhome is only an example). Personal nix-darwin installation is unaffected." },
	{ id: "D4", area: "backup", title: "Roots and exclusions are user configuration", detail: "Layered .gitignore and .resticignore; .resticignore can re-include ignored files such as .env. Whole-home coverage and skipping Documents/Downloads were examples of personal config, not product defaults. Cloud sync is not backup." },
	{ id: "D5", area: "backup", title: "Whole git repositories, including all of .git", detail: "Filtered working tree plus .git, so unpushed commits, stashes and local branches survive. Git state feeds status and cleanup guards, never skipping history. Deduplication keeps it affordable." },
	{ id: "D8", area: "backup", title: "Destinations are restic backends; OneDrive via rclone", detail: "Direct rclone access, not a repository staged in the OneDrive sync folder: no local staging space, no sync fragility. Must survive network drops and restarts." },
	{ id: "D13", area: "backup", title: "One destination is one restic repository", detail: "A backup set can target several destinations, each getting its own direct restic backup (not restic copy). Sharing a repository deduplicates across sets and machines; separate ones isolate at the cost of separate initial uploads and repository-wide prune contention." },
	{ id: "D9", area: "schedule", title: "Schedule by age of each destination's last success", detail: "Check about every 15 min, at login and on wake. Failures retry later without advancing success. Network/power gates, a single-instance lock, only provably dead local restic locks cleared. Alerts fire on overdue age, not every transient failure; destinations never block each other." },
	{ id: "D11", area: "schedule", title: "Upkeep cadence and retention defaults", detail: "Backup every 24 h; forget after each successful backup (7 daily, 4 weekly, 12 monthly, everything from the last 48 h); prune weekly; check a rotating 5% weekly; restore drill monthly. Each set's newest snapshot is always kept, zero retention is rejected, forget is restricted to this machine and set, failed checks/drills alert at once." },
	{ id: "D6", area: "cleanup", title: "Starlark rules return findings; the Rust engine acts", detail: "Rules have no filesystem or process access. The engine owns actions and safety checks in delete, suggest and dry-run modes. kondo-lib detects artifacts; CACHEDIR.TAG is a hint, not permission to delete." },
	{ id: "D10", area: "config", title: "One config.star, secrets by reference", detail: "Destinations, backup sets, schedules and rules in one Starlark file with optional load() files. nix-darwin/Home Manager installs the binary, launchd job and ~/.config/tend/; Keychain or rclone credentials resolve at runtime; tend check-config runs at activation." },
	{ id: "D12", area: "config", title: "Restore with plain restic; machine = \"mbp\"", detail: "No tend-specific format, metadata or index is needed to restore. The configured machine name becomes restic's host, so a replacement Mac continues the same snapshot history." },
];

export const areas = [
	{ value: "scope", label: "Scope and stack" },
	{ value: "backup", label: "What is backed up, and where" },
	{ value: "schedule", label: "Schedule and upkeep" },
	{ value: "cleanup", label: "Cleanup" },
	{ value: "config", label: "Configuration and restore" },
];

// What filled the disk (BACKLOG.md): the first two caused the 4 GB low on 2026-10-25, the rest grew from Oct 25 to 30.
export const disk = [
	{ name: "Chrome code_sign_clone bundles", gb: 19, incident: true },
	{ name: "Stale build folders", gb: 16, incident: true },
	{ name: "iOS Simulator runtime", gb: 7.9, incident: false },
	{ name: "Simulator devices", gb: 4.9, incident: false },
	{ name: "dyld cache", gb: 3.1, incident: false },
];

// restic forget --keep-within 48h --keep-daily 7 --keep-weekly 4 --keep-monthly 12, over one backup a day.
// Mirrors restic's bucket rule: newest first, a snapshot is kept when it opens a new bucket that still has count left.
function isoWeek(d: Date): string {
	const t = new Date(Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate()));
	const day = t.getUTCDay() || 7;
	t.setUTCDate(t.getUTCDate() + 4 - day);
	const yearStart = Date.UTC(t.getUTCFullYear(), 0, 1);
	return `${t.getUTCFullYear()}-${Math.ceil(((t.getTime() - yearStart) / 86400000 + 1) / 7)}`;
}

function retention() {
	const today = Date.UTC(2026, 10, 15, 3); // illustrative "now": a backup at 03:00 each day
	const kinds = [
		{ name: "daily", count: 7, key: (d: Date) => d.toISOString().slice(0, 10) },
		{ name: "weekly", count: 4, key: isoWeek },
		{ name: "monthly", count: 12, key: (d: Date) => d.toISOString().slice(0, 7) },
	];
	const last: Record<string, string> = {};
	const left: Record<string, number> = Object.fromEntries(kinds.map((k) => [k.name, k.count]));
	const kept: { age: number; why: string }[] = [];
	for (let age = 0; age <= 420; age++) {
		const d = new Date(today - age * 86400000);
		const why: string[] = age * 24 < 48 ? ["within 48 h"] : [];
		for (const k of kinds) {
			if (left[k.name] <= 0) continue;
			const v = k.key(d);
			if (v !== last[k.name]) {
				last[k.name] = v;
				left[k.name]--;
				why.push(k.name);
			}
		}
		if (why.length) kept.push({ age, why: why.includes("daily") || why.includes("within 48 h") ? "daily" : why.includes("weekly") ? "weekly" : "monthly" });
	}
	return kept;
}

export const kept = retention();
export const keptBy = (why: string) => kept.filter((k) => k.why === why).map((k) => [k.age, 1] as [number, number]);
export const oldestKept = Math.max(...kept.map((k) => k.age));

// Q14 worked examples: each path under each proposed precedence. Marks: yes = safe and cleanable,
// part = safe but tend cannot clean it unattended, no = data can be lost.
type Cell = { mark: "yes" | "part" | "no"; text: string; note: string };
export const q14Paths: { path: string; what: string; a: Cell; b: Cell; c: Cell }[] = [
	{
		path: "proj/target/",
		what: "Rust build output, gitignored, kondo match",
		a: { mark: "yes", text: "Rebuildable", note: "Not backed up; deleted unattended after guards" },
		b: { mark: "yes", text: "Rebuildable", note: "Gitignored, so outside coverage; same as A" },
		c: { mark: "yes", text: "Rebuildable", note: "Same as A" },
	},
	{
		path: "web/node_modules/",
		what: "Artifact the repo forgot to gitignore",
		a: { mark: "yes", text: "Rebuildable", note: "Dropped from backup; deleted unattended" },
		b: { mark: "part", text: "Protected", note: "Backed up (extra upload); deletable once a snapshot is newer" },
		c: { mark: "yes", text: "Rebuildable", note: "Same as A" },
	},
	{
		path: "lab/build/",
		what: "Hand-made data, wrongly matched as artifact",
		a: { mark: "no", text: "Rebuildable", note: "Dropped from backup and deleted: lost" },
		b: { mark: "yes", text: "Protected", note: "Stays backed up; deleted only after a snapshot" },
		c: { mark: "no", text: "Rebuildable", note: "Lost, as in A" },
	},
	{
		path: "proj/data/big.csv",
		what: "Gitignored dataset, not re-included",
		a: { mark: "part", text: "Unprotected", note: "Suggested only; delete with per-item confirmation" },
		b: { mark: "part", text: "Unprotected", note: "Same as A" },
		c: { mark: "part", text: "Protected", note: "Never snapshotted, so tend can never delete it" },
	},
	{
		path: "~/Downloads/old.dmg",
		what: "Downloads excluded from backup in config",
		a: { mark: "part", text: "Unprotected", note: "Suggested only; delete with per-item confirmation" },
		b: { mark: "part", text: "Unprotected", note: "Same as A" },
		c: { mark: "part", text: "Protected", note: "Never snapshotted, so tend can never delete it" },
	},
	{
		path: "Chrome code_sign_clone",
		what: "Temp folder, not detected by kondo",
		a: { mark: "part", text: "Unprotected", note: "Suggested until a config declaration makes it Rebuildable" },
		b: { mark: "part", text: "Unprotected", note: "Same as A" },
		c: { mark: "part", text: "Protected", note: "Stuck until declared Rebuildable" },
	},
];

export const openItems = [
	{ item: "Q14 path classes", blocks: "Cleanup", missing: "Which class each path gets, in which order; what each class may delete" },
	{ item: "Detection extensions", blocks: "Cleanup", missing: "ESP-IDF/STM32 markers for kondo-lib were suggested, not specified" },
	{ item: "Rule API and safety contract", blocks: "Cleanup", missing: "Starlark API, guard coverage, snapshot freshness, command actions that cannot bypass the engine" },
	{ item: "Shared-repository upkeep", blocks: "Upkeep", missing: "Snapshot selectors, locking, check/drill accounting when machines share a repository" },
	{ item: "Verification mechanics", blocks: "Upkeep", missing: "A check rotation that provably covers all data; drill sampling and comparison with a changing live tree" },
	{ item: "Config validation details", blocks: "Install", missing: "Keychain and activation-time check-config were recorded, never separately approved" },
	{ item: "Credential recovery", blocks: "Status", missing: "How tend could know an offline restic-password copy exists, if at all" },
];
