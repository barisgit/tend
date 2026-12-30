//! `tend projects`: offline repository facts.
use super::output::{self, bytes, visible};
use crate::config::Config;
use crate::projects::{self, Kind};
use crate::state::StateDir;
use std::process::ExitCode;

pub fn run(config: &Config, state: &StateDir, json: bool) -> anyhow::Result<ExitCode> {
    let inventory = projects::inventory(config, state)?;
    let ok = inventory.walk_errors.is_empty();
    if json {
        output::print_json("projects", ok, &[], &inventory);
    } else {
        println!(
            "Pushed: {}. Sizes from the last usage measurement.",
            inventory.pushed
        );
        for row in &inventory.projects {
            print_project(row);
        }
        for error in &inventory.walk_errors {
            output::error(visible(error));
        }
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn print_project(row: &projects::Project) {
    let kind = match row.kind {
        Kind::Checkout => "",
        Kind::Linked => " (linked)",
        Kind::Bare => " (bare)",
    };
    println!(
        "{}  {}{kind}  {}",
        visible(&row.set),
        visible(&row.path),
        row.bytes.map_or_else(|| "-".to_owned(), bytes)
    );
    if let Some(error) = &row.error {
        println!("  Incomplete: {}", visible(error));
    }
    if let Some(remote) = row.has_remote {
        let branch = row.branch.as_deref().unwrap_or("detached");
        let last = row
            .last_commit
            .map_or_else(|| "no commits".to_owned(), |t| t.to_string());
        println!(
            "  {}  {last}  {}",
            visible(branch),
            if remote { "has remote" } else { "no remote" }
        );
    }
    if let Some(n) = row.unpushed {
        print!("  {n} unpushed");
    }
    if let Some(n) = row.stashes {
        print!("  {n} {}", if n == 1 { "stash" } else { "stashes" });
    }
    if let Some(n) = row.changed {
        print!("  {n} changed");
    }
    if let Some(n) = row.untracked {
        print!("  {n} untracked");
    }
    println!();
    if let Some(other) = &row.other_refs
        && other.count > 0
    {
        let names = other
            .namespaces
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "  {} {} reachable only from other refs ({})",
            other.count,
            if other.count == 1 {
                "commit"
            } else {
                "commits"
            },
            visible(&names)
        );
    }
    if let Some(i) = &row.ignored {
        println!(
            "  {} ignored ({})  {}",
            i.count,
            bytes(i.bytes),
            visible(&i.largest.join(", "))
        );
    }
    if let Some(paths) = &row.worktrees {
        for path in paths {
            println!("  Linked outside: {}", visible(path));
        }
    }
}
