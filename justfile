# tend development recipes. `just --list` for an overview.

default:
    @just --list

# Install the repository hook, check prerequisites and fetch dependencies
setup:
    @sh scripts/setup.sh

# Run every check: formatting, Clippy, the quality baseline and all tests
ci: lint test

# Run the test suite, including the end-to-end test against a real restic repository
test:
    cargo test --locked --all-targets

# Check formatting, Clippy (warnings denied) and the quality baseline
lint: fmt-check clippy quality-baseline

[private]
fmt-check:
    cargo fmt --all -- --check

[private]
clippy:
    cargo clippy --locked --all-targets -- -D warnings

# Check tracked Rust file lengths (600 lines) and cap length/complexity expectations
quality-baseline:
    @bash scripts/check-quality-baseline.sh

# Format the code
fmt:
    cargo fmt --all

# Build and run tend with arguments, e.g. `just run status`
run *args:
    cargo run --quiet -- {{args}}

# Build release, replace ~/.local/bin/tend and restart the daemon if it is loaded (your machine only)
install:
    cargo build --locked --release
    install -m 755 target/release/tend ~/.local/bin/tend
    if launchctl print gui/$(id -u)/tend.daemon >/dev/null 2>&1; then launchctl kickstart -k gui/$(id -u)/tend.daemon && echo "daemon restarted"; fi
