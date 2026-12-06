# tend's standard artifact table (D16), embedded in the binary.
#
# Load it from config.star with `load("std.star", "std_artifacts")`.
# A row finds a candidate directory named one of `dirs` whose parent holds every file in
# `markers`. The candidate is claimed regenerable only when one of `signatures`, a file the
# build tool itself writes, lies inside it (D14). CACHEDIR.TAG must carry the cachedir header.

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
