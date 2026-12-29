//! `tend browse`: one level of a directory, each entry with its size and growth.

use std::path::Path;
use std::process::ExitCode;

use jiff::Timestamp;

use super::output::{self, MUTED, Table, WARN, bytes, paint, visible};
use crate::browse::{Kind, Listing, browse};
use crate::config::Config;
use crate::diagnostic::{Code, Diagnostic};
use crate::locations::Locations;
use crate::state::StateDir;
use crate::usage;

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    dir: Option<&Path>,
    recorded: bool,
    json: bool,
) -> ExitCode {
    let dir = dir.unwrap_or(&locations.home);
    match browse(config, locations, state, dir, recorded) {
        Ok(listing) if json => output::print_json("browse", true, &[], &listing),
        Ok(listing) => print(&listing, locations, recorded),
        Err(e) => {
            let problem = |why| Diagnostic::error(Code::BrowseFailed, why);
            let why = format!("{e:#}");
            if json {
                output::print_json("browse", false, &[problem(why)], ());
            } else {
                eprintln!("{}", problem(visible(&why)));
            }
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn print(listing: &Listing, locations: &Locations, recorded: bool) {
    let now = Timestamp::now();
    let size = |n: Option<u64>| n.map_or_else(|| "-".to_owned(), bytes);
    let sampled = listing.sampled_at.map_or_else(
        || "in no usage sample".to_owned(),
        |at| format!("usage sample from {}", output::age(at, now)),
    );
    println!(
        "{}: {sampled}; volume: {} free of {}",
        visible(&locations.display(&listing.dir)),
        size(listing.volume.free),
        size(listing.volume.total)
    );
    if listing.entries.is_empty() {
        let hint = "nothing recorded here; without --recorded tend measures it now";
        println!("{}", if recorded { hint } else { "empty" });
        return;
    }
    let mut table = Table::new(vec!["SIZE", "GREW", "NAME", "NOT REMOVABLE"], vec![0, 1]);
    for entry in &listing.entries {
        let grew = entry.grew.filter(|grew| *grew >= usage::LISTED);
        let end = match entry.kind {
            Kind::Dir => "/",
            Kind::Link => "@",
            Kind::File | Kind::Other => "",
        };
        table.row(vec![
            size(entry.bytes),
            grew.map_or_else(String::new, |n| paint(WARN, format!("+{}", bytes(n)))),
            format!("{}{end}", visible(&entry.name)),
            paint(MUTED, visible(entry.blocked.as_deref().unwrap_or_default())),
        ]);
    }
    print!("{}", table.render());
    if let Some(since) = listing.since {
        println!(
            "GREW is since {}, from {}.",
            usage::day(since),
            bytes(usage::LISTED)
        );
    }
}
