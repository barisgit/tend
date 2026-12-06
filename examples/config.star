# Example tend config: back up one project to a scratch repository in /tmp and plan a
# cleanup over ~/Programming_local. Copy it, then edit the paths (README "Try it").
#
# Paths may start with ~/. Roots must exist. Nothing here is a product default.

load("std.star", "std_artifacts")

# Passed to restic as --host, so a replacement Mac continues the same history (D12).
machine = "mbp"

# One destination is one restic repository (D13). For a real one, prefer the Keychain:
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

# A user artifact row declares its own tool-written signature (D14).
stm32 = artifact(
    name = "stm32cubeide",
    dirs = ["Debug", "Release"],
    markers = [".cproject"],
    signatures = ["makefile"],
)

# evaluate(entries, ctx) is optional and pure: no files, no processes.
def idle_week(entries, ctx):
    return [finding(e, why = "idle %d d" % e.idle_days) for e in entries if e.idle_days >= 7]

# Rules start in suggest mode (D20); `tend clean --dry-run --rule artifacts` shows what
# mode = "delete" would remove. This version never deletes.
rule(
    name = "artifacts",
    scan = artifacts(roots = ["~/Programming_local"], table = std_artifacts + [stm32]),
    evaluate = idle_week,
)
