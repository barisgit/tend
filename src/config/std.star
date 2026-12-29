# tend's standard library, embedded in the binary: the artifact table, std_keep, std_idle and
# std_every.
#
# Load from config.star with `load("std.star", "std_artifacts", "std_every")`.
# A row finds a candidate directory named one of `dirs` whose parent holds every file in
# `markers`. The candidate is claimed regenerable only when one of `signatures`, a file the
# build tool itself writes, lies inside it with content that tool writes, such as the cachedir
# header in CACHEDIR.TAG. A signature tend does not know only has to be a file that is not blank.
# With `bun_install = True` a candidate without a signature is also claimed when a git-tracked
# bun.lock lists its project and records every package in it.

std_artifacts = [
    artifact(
        name = "cargo-target",
        dirs = ["target"],
        markers = ["Cargo.toml"],
        signatures = ["CACHEDIR.TAG"],
    ),
    artifact(
        name = "node-modules",
        dirs = ["node_modules"],
        markers = ["package.json"],
        # npm, pnpm, Yarn Berry, Yarn classic and Bun (isolated installs) state files.
        signatures = [".package-lock.json", ".modules.yaml", ".yarn-state.yml", ".yarn-integrity", ".bun"],
        # Bun's hoisted installs and workspace members carry none.
        bun_install = True,
    ),
    artifact(
        name = "esp-idf-build",
        dirs = ["build"],
        markers = ["sdkconfig", "CMakeLists.txt"],
        signatures = ["CMakeCache.txt"],
    ),
    artifact(
        name = "python-venv",
        dirs = [".venv", "venv"],
        markers = [],
        signatures = ["pyvenv.cfg"],
    ),
]

# Opt-in keep lines for `backup_set(keep = std_keep)`: back up local environment files even
# where git ignores them. Archive also needs these files in the backup, or it blocks.
std_keep = [".env", ".env.*"]

# The standard idle threshold, for `rule(evaluate = std_idle)`: a candidate untouched for 7
# days, or 2 days while free space is below 50 GiB. The engine's own 24 h idle guard (G4)
# applies either way.
def std_idle(entries, ctx):
    days = 2 if ctx.low_disk else 7
    return [finding(e, why = "idle %d d" % e.idle_days) for e in entries if e.idle_days >= days]

# The standard cadence, for `command(due = std_every("7d"))`: due when the command never ran,
# when its last run failed (the engine still backs off after failures: 15 min, 1 h, then 6 h),
# or once `period` has passed since its last run. With low_disk = True also once per low-disk
# episode: when free space is below 50 GiB and the last run was not.
def std_every(period, low_disk = False):
    wait = seconds(period)

    def due(ctx):
        last = ctx.last_run
        if last == None or not last.ok:
            return True
        if ctx.now - last.finished >= wait:
            return True
        return low_disk and ctx.low_disk and not last.low_disk

    return due
