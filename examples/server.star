# Headless Linux, cleanup only. Start with `tend clean --dry-run --all`.
load("std.star", "std_artifacts", "std_idle")

machine = "build-server"

rule(
    name = "builds",
    scan = artifacts(roots = ["~/code", "~/work"], table = std_artifacts + [
        artifact(name = "shared-target", dirs = ["shared-target"], signatures = ["CACHEDIR.TAG"]),
    ]),
    evaluate = std_idle,
    mode = "suggest",
)
