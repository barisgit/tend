# Headless Linux, cleanup only. Start with `tend clean --dry-run --all`.
load("std.star", "std_artifacts")

machine = "yocto-builder"

def server_idle(entries, ctx):
    # Free space is on the home filesystem. Unknown (0) keeps the conservative policy.
    gib = 1024 * 1024 * 1024
    days = 14
    if 0 < ctx.free_bytes and ctx.free_bytes < 50 * gib:
        days = 3
    elif 0 < ctx.free_bytes and ctx.free_bytes < 75 * gib:
        days = 7
    return [finding(e, why = "idle %d d" % e.idle_days) for e in entries if e.idle_days >= days]

rule(
    name = "builds",
    scan = artifacts(roots = ["~/code", "~/work"], table = std_artifacts + [
        artifact(name = "units-target", dirs = ["units-engineering-target"], signatures = ["CACHEDIR.TAG"]),
    ]),
    evaluate = server_idle,
    mode = "suggest",
)
