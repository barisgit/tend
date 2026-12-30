# Example tend config: back up one project to a scratch repository in /tmp and plan a
# cleanup over ~/code. Copy it, then edit the paths (README "Try it").
#
# Paths may start with ~/. `check-config` warns about missing roots. Nothing here is a product default.

load("std.star", "std_artifacts", "std_every", "std_idle", "std_keep")

# Passed to restic as --host, so a replacement Mac continues the same history.
machine = "laptop"

# One destination is one restic repository. For a real one, prefer the Keychain:
#   password = keychain("restic-password")
# `every` (default "24h") is how old the last complete backup may get before the daemon backs
# up again; `keep` is the forget policy after each complete backup (default: everything from
# the last 48 h, 7 daily, 4 weekly, 12 monthly). Prune and check cadences are fixed (weekly).
scratch = destination(
    name = "scratch",
    repo = "/tmp/tend-try/repo",
    password = password_file("/tmp/tend-try/password"),
    every = "24h",
    keep = keep(within = "48h", daily = 7, weekly = 4, monthly = 12),
)

# Roots are walked with layered .gitignore and .resticignore; `exclude` lines (gitignore
# syntax, relative to each root) can only drop paths. `keep` lines only keep what git ignores,
# in every repository of the set (std_keep: .env and .env.*); opt-in.
backup_set(
    name = "project",
    # Opt-in only for roots ABOVE repositories. This authorizes daily checkout removal.
    # archive_after = "60d",
    roots = ["~/code/my-project"],
    exclude = [".DS_Store"],
    keep = std_keep,
    to = [scratch],
)

# Opt-in: measure these every 6 hours; `tend usage` and the low-disk alert then name what is big and
# what grew.
# usage(roots = ["~", "/var/tmp", "/tmp"])

# A user artifact row declares its own tool-written signature.
stm32 = artifact(
    name = "stm32cubeide",
    dirs = ["Debug", "Release"],
    markers = [".cproject"],
    signatures = ["makefile"],
)

# evaluate(entries, ctx) is optional and pure: no files, no processes. It runs in a child
# process with time (10 s) and memory (512 MiB) limits. std_idle keeps entries idle 7 days,
# 2 under low disk (ctx.low_disk); write your own to choose differently.
#
# Rules start in suggest mode; review `tend clean --dry-run --rule artifacts`, then
# write mode = "delete" to let tend remove its would-delete findings unattended.
rule(
    name = "artifacts",
    scan = artifacts(roots = ["~/code"], table = std_artifacts + [stm32]),
    evaluate = std_idle,
)

# A cache no command prunes safely: list its direct children with size and age. Suggest only;
# age is modification time, usually the download, not the last use.
# rule(name = "bun-cache", scan = children("~/.bun/install/cache"), evaluate = std_idle)

# A tool's own store is pruned by the tool: weekly, and once more whenever free space turns
# low, never while the tool runs. due(ctx) is a function like evaluate; std_every is the
# standard one. argv[0] must resolve on tend's PATH. On macOS the LaunchAgent uses system
# directories plus restic's directory if found. Use an absolute or ~/ path for tools elsewhere.
# Uncomment with the tool installed.
# command(name = "pnpm-store", argv = ["pnpm", "store", "prune"],
#         due = std_every("7d", low_disk = True), unless_running = ["pnpm"], mode = "delete")
# command(name = "uv-cache", argv = ["uv", "cache", "prune"],
#         due = std_every("7d", low_disk = True), unless_running = ["uv"], mode = "delete")
