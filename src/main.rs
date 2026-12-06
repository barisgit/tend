//! tend: restic backups, cleanup of rebuildable clutter and repository upkeep.

use clap::Parser;

/// Back up, inspect and clean the roots described in `config.star`.
#[derive(Parser)]
#[command(version)]
struct Cli {}

fn main() {
    let _ = Cli::parse();
}
