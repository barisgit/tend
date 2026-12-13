# Example tend config: back up one project to a scratch repository in /tmp and plan a
# cleanup over ~/Programming_local. Copy it, then edit the paths (README "Try it").
#
# Paths may start with ~/. Roots must exist. Nothing here is a product default.

load("std.star", "std_artifacts", "std_idle")

# Passed to restic as --host, so a replacement Mac continues the same history.
machine = "mbp"

# One destination is one restic repository. For a real one, prefer the Keychain:
#   password = keychain("tend-onedrive")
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
# syntax, relative to each root) can only drop paths.
backup_set(
    name = "project",
    roots = ["~/Programming_local/Projects/kiq"],
    exclude = [".DS_Store"],
    to = [scratch],
)

# A user artifact row declares its own tool-written signature.
stm32 = artifact(
    name = "stm32cubeide",
    dirs = ["Debug", "Release"],
    markers = [".cproject"],
    signatures = ["makefile"],
)

# evaluate(entries, ctx) is optional and pure: no files, no processes. It runs in a child
# process with time (10 s) and memory (512 MiB) limits. std_idle keeps entries idle 14 days,
# 3 under low disk (ctx.low_disk); write your own to choose differently.
#
# Rules start in suggest mode; review `tend clean --dry-run --rule artifacts`, then
# write mode = "delete" to let tend remove its would-delete findings unattended.
rule(
    name = "artifacts",
    scan = artifacts(roots = ["~/Programming_local"], table = std_artifacts + [stm32]),
    evaluate = std_idle,
)

# A tool's own store is pruned by the tool. The argv is fixed here; argv[0] must resolve on
# tend's PATH (the daemon's is restic's directory plus system directories: write an absolute
# path for tools elsewhere). Uncomment with pnpm installed: under low disk only, never while
# pnpm runs.
# pnpm_prune = command("pnpm-store-prune", argv = ["pnpm", "store", "prune"])
#
# def prune_when_low(entries, ctx):
#     return [run(pnpm_prune)] if ctx.low_disk else []
#
# rule(
#     name = "pnpm-store",
#     scan = nothing(),
#     evaluate = prune_when_low,
#     unless_running = ["pnpm"],
# )
