# Headless Linux, cleanup only. Start with `tend clean --dry-run --all`.
load("std.star", "std_artifacts", "std_idle")

machine = "yocto-builder"

rule(
    name = "builds",
    scan = artifacts(roots = ["~/code", "~/work"], table = std_artifacts + [
        artifact(name = "units-target", dirs = ["units-engineering-target"], signatures = ["CACHEDIR.TAG"]),
    ]),
    evaluate = std_idle,
    mode = "suggest",
)
