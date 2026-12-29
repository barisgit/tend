//! `tend remove` and `tend removed`: check what removing a path means, move it into the hold,
//! and list, restore or purge what is held.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use jiff::Timestamp;
use serde::Serialize;

use super::backup::{BUSY, busy};
use super::output::{self, BAD, GOOD, MUTED, Table, WARN, bytes, paint, visible};
use crate::clean::OpenFiles;
use crate::config::Config;
use crate::diagnostic::{Code, Diagnostic};
use crate::disk;
use crate::locations::Locations;
use crate::remove::{
    Check, Hold, Item, Level, Outcome, Purged, Removed, Remover, Status, Token, Verdict,
};
use crate::state::{Lock, LockError, StateDir};

/// How long to wait for another tend process to finish cleaning before saying it is busy.
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Args)]
pub struct RemoveArgs {
    /// Files or directories to remove; links are removed, never followed.
    #[arg(required = true)]
    paths: Vec<PathBuf>,
    /// Only check: sizes, facts, and a token for each path that may go.
    #[arg(long, conflicts_with_all = ["token", "accept"])]
    dry_run: bool,
    /// The tokens a dry run gave, one per path in the same order.
    #[arg(long, num_args = 1.., value_name = "TOKEN", required_unless_present = "dry_run")]
    token: Vec<String>,
    /// Remove in spite of the warnings the dry run showed.
    #[arg(long)]
    accept: bool,
    /// Print the JSON envelope instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct RemovedArgs {
    /// Move these items back to where they were, never over something else.
    #[arg(long, num_args = 1.., value_name = "ID", conflicts_with = "purge")]
    restore: Vec<String>,
    /// Delete these items for good.
    #[arg(long, num_args = 1.., value_name = "ID", requires = "permanent")]
    purge: Vec<String>,
    /// Confirms that a purge cannot be undone.
    #[arg(long, requires = "purge")]
    permanent: bool,
    /// Print the JSON envelope instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
struct Items<T> {
    items: Vec<T>,
}

#[derive(Serialize)]
struct Held {
    items: Vec<Item>,
    /// What all of them take now.
    bytes: u64,
}

#[derive(Serialize)]
struct Changes {
    items: Vec<Change>,
    free_before: Option<u64>,
    free_after: Option<u64>,
}

/// What a restore or a purge did with one item.
#[derive(Serialize)]
struct Change {
    id: String,
    /// Empty when nothing is held under the id.
    path: PathBuf,
    status: Changed,
    /// Also what is left to look at once it is restored or purged.
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Changed {
    Restored,
    Purged,
    Partial,
    Failed,
}

pub fn remove(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    args: &RemoveArgs,
) -> ExitCode {
    let remover = match Remover::new(config, locations, state) {
        Ok(remover) => remover,
        Err(e) => return failed("remove", args.json, format!("{e:#}")),
    };
    if args.dry_run {
        let open = OpenFiles::snapshot();
        let check = |path: &PathBuf| remover.check(path, &open);
        let items: Vec<Check> = args.paths.iter().map(check).collect();
        if args.json {
            output::print_json("remove", true, &[], Items { items });
        } else {
            print_checks(&items);
        }
        return ExitCode::SUCCESS;
    }
    let tokens: Option<Vec<Token>> = args.token.iter().map(|t| Token::decode(t)).collect();
    let Some(tokens) = tokens.filter(|tokens| tokens.len() == args.paths.len()) else {
        let why = "each path needs its own token from tend remove --dry-run, in the same order";
        return failed("remove", args.json, why.to_owned());
    };
    let _lock = match lock(state) {
        Ok(lock) => lock,
        Err(e) => return locked_out("remove", args.json, &e),
    };
    let hold = Hold::new(locations.removed_dir());
    let pairs = args.paths.iter().zip(&tokens);
    let items: Vec<Outcome> = pairs
        .map(|(path, token)| remover.remove(path, token, args.accept, &hold))
        .collect();
    let ok = items.iter().all(|item| item.status == Removed::Held);
    if args.json {
        output::print_json("remove", ok, &[], Items { items });
    } else {
        print_outcomes(&items);
    }
    exit(ok)
}

/// Needs no config: a broken one must not keep anyone from an undo.
pub fn removed(locations: &Locations, state: &StateDir, args: &RemovedArgs) -> ExitCode {
    let hold = Hold::new(locations.removed_dir());
    if args.restore.is_empty() && args.purge.is_empty() {
        let items = match hold.items() {
            Ok(items) => items,
            Err(e) => return failed("removed", args.json, format!("{e:#}")),
        };
        let bytes = items.iter().filter_map(|item| item.bytes_left).sum();
        if args.json {
            output::print_json("removed", true, &[], Held { items, bytes });
        } else {
            print_held(&items, bytes, locations);
        }
        return ExitCode::SUCCESS;
    }
    let _lock = match lock(state) {
        Ok(lock) => lock,
        Err(e) => return locked_out("removed", args.json, &e),
    };
    let free_before = disk::free_bytes(&locations.state_dir);
    let restored = args.restore.iter().map(|id| change(&hold, id, false));
    let purged = args.purge.iter().map(|id| change(&hold, id, true));
    let items: Vec<Change> = restored.chain(purged).collect();
    let changes = Changes {
        items,
        free_before,
        free_after: disk::free_bytes(&locations.state_dir),
    };
    let done = |item: &Change| matches!(item.status, Changed::Restored | Changed::Purged);
    let ok = changes.items.iter().all(done);
    if args.json {
        output::print_json("removed", ok, &[], changes);
    } else {
        print_changes(&changes, locations);
    }
    exit(ok)
}

fn change(hold: &Hold, id: &str, purge: bool) -> Change {
    let mut change = Change {
        id: id.to_owned(),
        path: PathBuf::new(),
        status: Changed::Failed,
        error: None,
    };
    let Some(item) = hold.item(id) else {
        change.error = Some("nothing is held under this id".to_owned());
        return change;
    };
    change.path.clone_from(&item.path);
    let result = if purge {
        hold.purge(&item, &OpenFiles::snapshot())
            .map(|purged| match purged {
                Purged::Gone(left) => (Changed::Purged, left),
                Purged::Partial(why) => (Changed::Partial, Some(why)),
            })
    } else {
        hold.restore(&item).map(|left| (Changed::Restored, left))
    };
    (change.status, change.error) =
        result.unwrap_or_else(|e| (Changed::Failed, Some(format!("{e:#}"))));
    change
}

/// The cleanup lock, waited for briefly.
fn lock(state: &StateDir) -> Result<Lock, LockError> {
    let until = Instant::now() + PATIENCE;
    loop {
        match state.lock_clean() {
            Err(LockError::Busy(_)) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

fn locked_out(command: &str, json: bool, error: &LockError) -> ExitCode {
    if !matches!(error, LockError::Busy(_)) {
        return failed(command, json, error.to_string());
    }
    problem(command, json, busy(error.to_string()));
    ExitCode::from(BUSY)
}

fn failed(command: &str, json: bool, why: String) -> ExitCode {
    let why = if json { why } else { visible(&why) };
    problem(command, json, Diagnostic::error(Code::RemoveFailed, why));
    ExitCode::FAILURE
}

fn problem(command: &str, json: bool, problem: Diagnostic) {
    if json {
        output::print_json(command, false, &[problem], ());
    } else {
        eprintln!("{problem}");
    }
}

fn exit(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_checks(checks: &[Check]) {
    for check in checks {
        let (style, verdict) = match check.verdict {
            Verdict::Clear => (GOOD, "clear"),
            Verdict::Confirm => (WARN, "needs --accept"),
            Verdict::Refused => (BAD, "refused"),
        };
        let size = match check.verdict {
            Verdict::Refused => String::new(),
            _ => format!(", {}", bytes(check.bytes)),
        };
        println!("{}: {}{size}", visible(&check.path), paint(style, verdict));
        for fact in &check.facts {
            let style = match fact.level {
                Level::Info => MUTED,
                Level::Warn => WARN,
                Level::Refuse => BAD,
            };
            println!(
                "  {} {}",
                paint(style, format!("{}:", fact.code)),
                visible(&fact.text)
            );
        }
    }
    let free = checks.iter().filter(|c| c.token.is_some());
    let (mut paths, mut tokens, mut accept) = (String::new(), String::new(), "");
    for check in free {
        paths = format!("{paths} {}", quoted(&check.path));
        tokens = format!("{tokens} {}", check.token.as_deref().unwrap_or_default());
        if check.verdict == Verdict::Confirm {
            accept = " --accept";
        }
    }
    println!("Dry run: nothing was moved.");
    if !paths.is_empty() {
        println!("To move into the hold:\n  tend remove{paths}{accept} --token{tokens}");
    }
}

/// `path` as one word for a shell; with control characters in the `$'...'` of bash and zsh.
fn quoted(path: &str) -> String {
    if !path.contains(char::is_control) {
        return format!("'{}'", path.replace('\'', r"'\''"));
    }
    let mut word = String::from("$'");
    for c in path.chars() {
        if c.is_control() {
            for byte in c.to_string().bytes() {
                let _ = write!(word, "\\x{byte:02x}");
            }
        } else {
            word.extend(matches!(c, '\'' | '\\').then_some('\\'));
            word.push(c);
        }
    }
    word + "'"
}

fn print_outcomes(items: &[Outcome]) {
    let mut table = Table::new(vec!["STATUS", "SIZE", "ID", "PATH"], vec![1]);
    for item in items {
        let (style, status) = match item.status {
            Removed::Held => (GOOD, "held"),
            Removed::Refused => (BAD, "refused"),
            Removed::Changed => (WARN, "changed"),
            Removed::Failed => (BAD, "failed"),
        };
        table.row(vec![
            paint(style, status),
            bytes(item.bytes),
            item.id.clone().unwrap_or_else(|| "-".to_owned()),
            visible(&item.path),
        ]);
    }
    print!("{}", table.render());
    for item in items {
        if let Some(error) = &item.error {
            println!("  {}: {}", visible(&item.path), visible(error));
        }
    }
    if items.iter().any(|item| item.status == Removed::Held) {
        println!(
            "Holding frees no space. Undo: tend removed --restore ID; free it: tend removed --purge ID --permanent"
        );
    }
}

fn print_held(items: &[Item], total: u64, locations: &Locations) {
    if items.is_empty() {
        println!("Nothing is held.");
        return;
    }
    let now = Timestamp::now();
    let mut table = Table::new(vec!["ID", "REMOVED", "SIZE", "STATUS", "PATH"], vec![2]);
    for item in items {
        let status = match item.status {
            Status::Held => paint(GOOD, "held"),
            Status::Partial => paint(WARN, "partly deleted"),
            Status::NeedsInspection => paint(BAD, "needs a look"),
        };
        table.row(vec![
            visible(&item.id),
            item.removed_at
                .map_or_else(|| "-".to_owned(), |at| output::age(at, now)),
            item.bytes_left.map_or_else(|| "-".to_owned(), bytes),
            status,
            visible(&locations.display(&item.path)),
        ]);
    }
    print!("{}", table.render());
    for item in items
        .iter()
        .filter(|item| item.status == Status::NeedsInspection)
    {
        println!("  {}: {}", visible(&item.id), visible(item.problem()));
    }
    println!(
        "{} held; it is freed only by tend removed --purge ID --permanent",
        bytes(total)
    );
}

fn print_changes(changes: &Changes, locations: &Locations) {
    let mut table = Table::new(vec!["STATUS", "ID", "PATH"], vec![]);
    for item in &changes.items {
        let (style, status) = match item.status {
            Changed::Restored => (GOOD, "restored"),
            Changed::Purged => (GOOD, "purged"),
            Changed::Partial => (WARN, "partly deleted"),
            Changed::Failed => (BAD, "failed"),
        };
        let path = visible(&locations.display(&item.path));
        table.row(vec![paint(style, status), visible(&item.id), path]);
    }
    print!("{}", table.render());
    for item in &changes.items {
        if let Some(error) = &item.error {
            println!("  {}: {}", visible(&item.id), visible(error));
        }
    }
    if let (Some(before), Some(after)) = (changes.free_before, changes.free_after) {
        println!(
            "free space: {} before, {} after",
            bytes(before),
            bytes(after)
        );
    }
}
