# tend

tend is a personal macOS tool, with server support planned later, for restic backups, cleanup of rebuildable clutter, and scheduled repository upkeep.

Status: first runnable slice in progress. Settled decisions are in [the design record](docs/design.md).

## Develop

```sh
just setup   # hook, prerequisites (cargo, just, restic >= 0.19.1, git), crates
just ci      # formatting, Clippy, quality baseline, tests
```
