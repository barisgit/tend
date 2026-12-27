//! Rule changes that take backed-up paths out of the backup, end to end: the previous
//! snapshot in a real restic repository decides what was lost.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use serde_json::Value;

use crate::fixture::{Sandbox, assert_success, describe, git, which, write};

/// A sandbox backing up the git repository `data`, with a backup of `src/main.rs` made.
fn sandbox() -> Sandbox {
    let sandbox = Sandbox::new();
    set_roots(&sandbox, &["data"], "");
    sandbox.init_repo("repo");
    write(&sandbox.path("data/src/main.rs"), "fn main() {}");
    git(&sandbox.path("data"), &["init", "-q"]);
    sandbox
}

fn set_roots(sandbox: &Sandbox, roots: &[&str], arguments: &str) {
    let roots: Vec<String> = roots
        .iter()
        .map(|root| format!("\"{}\"", sandbox.path(root).display()))
        .collect();
    sandbox.config(&format!(
        "backup_set(name = \"data\", roots = [{}], to = [dest]{arguments})\n",
        roots.join(", ")
    ));
}

/// The `selection-shrunk` alerts of `tend status`.
fn alerts(sandbox: &Sandbox) -> Vec<Value> {
    alerts_of(sandbox, "selection-shrunk")
}

fn alerts_of(sandbox: &Sandbox, kind: &str) -> Vec<Value> {
    let status = sandbox.tend_json(&["status", "--json"]);
    status["data"]["needs_you"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|alert| alert["kind"] == kind)
        .cloned()
        .collect()
}

fn messages(sandbox: &Sandbox) -> Vec<String> {
    alerts(sandbox)
        .iter()
        .map(|alert| alert["message"].as_str().unwrap().to_owned())
        .collect()
}

fn latest(sandbox: &Sandbox) -> String {
    let status = sandbox.tend_json(&["status", "--json"]);
    let id = &status["data"]["pairs"][0]["last_complete"]["id"];
    id.as_str().unwrap()[..8].to_owned()
}

/// Build output that appears already ignored was never backed up; a directory that was and is
/// then ignored is. The alert names it, the line that decided and the snapshot that has it,
/// stays over later backups and goes once the directory is backed up again.
#[test]
fn ignoring_a_backed_up_directory_alerts_until_it_is_backed_up_again() {
    let sandbox = sandbox();
    write(&sandbox.path("data/.gitignore"), "target/\n");
    write(&sandbox.path("data/notes/idea.txt"), "idea");
    assert_success(&sandbox, &["backup"]);
    write(&sandbox.path("data/target/app"), "binary");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox), [""; 0], "a new ignored directory");

    let holds = latest(&sandbox);
    write(&sandbox.path("data/.gitignore"), "target/\nnotes/\n");
    let backup = assert_success(&sandbox, &["backup"]);
    let notes = sandbox.path("data/notes").display().to_string();
    assert!(backup.contains(&notes), "{backup}");
    let found = messages(&sandbox);
    assert_eq!(found.len(), 1, "{found:?}");
    for part in [
        &notes,
        ".gitignore notes/",
        &holds,
        "tend backup data --dest dest",
    ] {
        assert!(found[0].contains(part), "{part}: {}", found[0]);
    }
    assert!(!found[0].contains("target"), "{}", found[0]);

    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox), found, "still shown, unchanged");

    write(&sandbox.path("data/.gitignore"), "target/\n");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox), [""; 0], "backed up again");
}

/// A second change is a second alert beside the first, and a removed root is a change.
#[test]
fn a_removed_root_alerts_beside_an_earlier_change() {
    let sandbox = sandbox();
    write(&sandbox.path("photos/a.png"), "a");
    write(&sandbox.path("data/notes/idea.txt"), "idea");
    set_roots(&sandbox, &["data", "photos"], "");
    assert_success(&sandbox, &["backup"]);
    set_roots(&sandbox, &["data", "photos"], ", exclude = [\"notes/\"]");
    assert_success(&sandbox, &["backup"]);
    set_roots(&sandbox, &["data"], ", exclude = [\"notes/\"]");
    let report = sandbox.tend_json(&["backup", "--json"]);
    let lost = &report["data"]["results"][0]["lost"];
    assert_eq!(lost["total"], 1, "{report:#}");

    let found = messages(&sandbox);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("set exclude notes/"), "{}", found[0]);
    let photos = sandbox.path("photos").display().to_string();
    assert!(found[1].contains(&photos), "{}", found[1]);

    // Splitting a root into everything it held loses nothing.
    set_roots(&sandbox, &["data/src", "data/.git"], "");
    write(&sandbox.path("photos/b.png"), "b");
    fs::remove_dir_all(sandbox.path("data/notes")).unwrap();
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox), found, "{found:?}");
}

/// Widening a root to a directory whose rules drop a parent of the old root loses the old root,
/// though a root still contains it.
#[test]
fn an_old_root_below_an_excluded_directory_of_a_wider_root_is_lost() {
    for (ignore, exclude, decided) in [
        ("", ", exclude = [\"x/\"]", "(set exclude x/)"),
        ("x/\n", "", ".gitignore x/)"),
    ] {
        let sandbox = sandbox();
        let photos = sandbox.path("data/x/photos");
        write(&photos.join("a.png"), "a");
        write(&sandbox.path("data/.gitignore"), ignore);
        set_roots(&sandbox, &["data/x/photos"], "");
        assert_success(&sandbox, &["backup"]);
        let holds = latest(&sandbox);
        set_roots(&sandbox, &["data"], exclude);
        assert_success(&sandbox, &["backup"]);
        let found = messages(&sandbox);
        assert_eq!(found.len(), 1, "{decided}: {found:?}");
        for part in [&photos.display().to_string(), decided, &holds] {
            assert!(found[0].contains(part), "{part}: {}", found[0]);
        }

        set_roots(&sandbox, &["data"], "");
        write(&sandbox.path("data/.gitignore"), "");
        assert_success(&sandbox, &["backup"]);
        assert_eq!(messages(&sandbox), [""; 0], "backed up again");
    }
}

/// Narrowing the rule that dropped a directory leaves it in the alert, with what still drops
/// part of it, until nothing does.
#[test]
fn a_narrowed_rule_stays_in_the_alert_while_it_drops_anything() {
    let sandbox = sandbox();
    write(&sandbox.path("data/lab/raw/1.csv"), "1");
    write(&sandbox.path("data/lab/report.txt"), "r");
    assert_success(&sandbox, &["backup"]);
    let holds = latest(&sandbox);
    set_roots(&sandbox, &["data"], ", exclude = [\"lab/\"]");
    assert_success(&sandbox, &["backup"]);
    for _ in 0..2 {
        set_roots(&sandbox, &["data"], ", exclude = [\"lab/raw/\"]");
        assert_success(&sandbox, &["backup"]);
        let found = messages(&sandbox);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("(set exclude lab/raw/)"), "{}", found[0]);
        assert!(found[0].contains(&holds), "{}", found[0]);
    }
    set_roots(&sandbox, &["data"], "");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox), [""; 0]);
}

/// Deleting the one tracked file an ignored directory was kept for folds the directory into a
/// single excluded path the previous snapshot has, but nothing was dropped by a rule. Nor was
/// a directory the snapshot has only as an empty one.
#[test]
fn deleted_files_and_empty_directories_are_not_a_rule_change() {
    let sandbox = sandbox();
    write(&sandbox.path("data/.gitignore"), "gen/\n*.o\n");
    write(&sandbox.path("data/gen/out/a.bin"), "a");
    write(&sandbox.path("data/gen/tracked.txt"), "t");
    write(&sandbox.path("data/obj/deep/b.o"), "b");
    git(&sandbox.path("data"), &["add", "-f", "gen/tracked.txt"]);
    assert_success(&sandbox, &["backup"]);

    git(&sandbox.path("data"), &["rm", "-qf", "gen/tracked.txt"]);
    write(&sandbox.path("data/.gitignore"), "gen/\n*.o\nobj/\n");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox), [""; 0]);
}

/// restic cannot answer: the backup is complete all the same, and the next one that gets an
/// answer still compares with the last snapshot that was compared.
#[test]
fn a_comparison_without_an_answer_is_made_up_by_the_next_backup() {
    let sandbox = sandbox();
    write(&sandbox.path("data/notes/idea.txt"), "idea");
    assert_success(&sandbox, &["backup"]);
    let holds = latest(&sandbox);
    sandbox.fake_tool(
        "restic",
        &format!(
            "case \" $* \" in *\" ls \"*) echo 'Fatal: dial tcp: i/o timeout' >&2; exit 1;; esac\n\
             exec '{}' \"$@\"",
            which("restic").display()
        ),
    );
    write(&sandbox.path("data/.gitignore"), "notes/\n");
    // A policy that would remove the snapshot the next comparison needs.
    let config = sandbox.read("config.star");
    let daily = config.replacen("repo =", "keep = keep(daily = 1), repo =", 1);
    fs::write(sandbox.path("config.star"), daily).unwrap();
    let output = sandbox.tend(&["backup"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(messages(&sandbox), [""; 0]);
    let status = sandbox.tend_json(&["status", "--json"]);
    let pair = &status["data"]["pairs"][0];
    assert_eq!(pair["retry"]["failures"], 0);
    assert_eq!(pair["comparison_postponed"]["count"], 1, "{pair:#}");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(
        alerts_of(&sandbox, "failing"),
        [Value::Null; 0],
        "a network failure"
    );

    fs::remove_file(sandbox.path("bin/restic")).unwrap();
    assert_success(&sandbox, &["backup"]);
    let found = messages(&sandbox);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains(&holds), "{}", found[0]);
}

/// A sandbox whose rules drop the backed-up `data/notes/deep`, with restic behind `cases` and a
/// log of its commands.
fn dropped_behind(cases: &str) -> Sandbox {
    let sandbox = sandbox();
    write(&sandbox.path("data/notes/deep/idea.txt"), "idea");
    assert_success(&sandbox, &["backup"]);
    set_roots(&sandbox, &["data"], ", exclude = [\"notes/\"]");
    sandbox.fake_tool(
        "restic",
        &format!(
            "echo \"$*\" >> '{}'\nselection='{}'\ncase \" $* \" in\n{cases}\nesac\nexec '{}' \"$@\"",
            sandbox.path("commands").display(),
            sandbox
                .path("state/tend/dests/dest/sets/data.selection")
                .display(),
            which("restic").display()
        ),
    );
    sandbox
}

/// The alert is recorded before the baseline. While the baseline cannot be written every
/// comparison starts over, so that is a postponement like any other.
#[test]
fn a_baseline_that_cannot_be_written_alerts() {
    // A directory takes the baseline's place between its read and its write.
    let sandbox = dropped_behind(
        "*' backup '*) if [ -d \"$selection\" ]; then rm -r \"$selection\"; mv \"$selection.old\" \"$selection\"; fi;;\n\
         *' ls '*) if [ -f \"$selection\" ]; then mv \"$selection\" \"$selection.old\"; mkdir -p \"$selection/x\"; fi;;",
    );
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox).len(), 1, "recorded first");
    assert_eq!(alerts_of(&sandbox, "failing"), [Value::Null; 0]);
    assert_success(&sandbox, &["backup"]);
    let failing = alerts_of(&sandbox, "failing");
    let comparison = failing
        .iter()
        .find(|alert| alert["key"] == "failing:compare data@dest")
        .unwrap_or_else(|| panic!("{failing:?}"));
    let message = comparison["message"].as_str().unwrap();
    assert!(message.contains("cannot write"), "{message}");
    let left: Vec<_> = fs::read_dir(sandbox.path("state/tend/dests/dest/sets"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // The next backup puts the file back, and restic leaves it alone.
    fs::remove_dir_all(sandbox.path("state/tend/dests/dest/sets/data.selection")).unwrap();
    fs::remove_file(sandbox.path("bin/restic")).unwrap();
    let old = sandbox.path("state/tend/dests/dest/sets/data.selection.old");
    fs::rename(&old, old.with_extension("")).unwrap();
    assert_success(&sandbox, &["backup"]);
    assert_eq!(alerts_of(&sandbox, "failing"), [Value::Null; 0], "answered");
    assert_eq!(messages(&sandbox).len(), 1);
}

/// When the lookup fails and the listing that would explain it meets the network, the network is
/// why there is no answer.
#[test]
fn a_network_failure_behind_a_failed_lookup_stays_quiet() {
    let sandbox = dropped_behind(
        "*' ls '*) echo 'Fatal: no such snapshot' >&2; exit 1;;\n\
         *' snapshots '*) echo 'Fatal: dial tcp: i/o timeout' >&2; exit 1;;",
    );
    assert_success(&sandbox, &["backup"]);
    let text = assert_success(&sandbox, &["backup"]);
    assert!(text.contains("i/o timeout"), "{text}");
    assert_eq!(alerts_of(&sandbox, "failing"), [Value::Null; 0]);
}

/// Once tend is asked to stop, a comparison starts no further restic command, neither the next
/// level of a lookup nor the listing after a failed one, and counts toward no alert.
#[test]
fn a_stopped_comparison_starts_no_further_restic_command() {
    for lookup in ["", "echo 'Fatal: unexpected' >&2; exit 1"] {
        let sandbox = dropped_behind(&format!(
            "*' ls '*) kill -INT $PPID; sleep 0.5; {lookup}\n;;"
        ));
        let output = sandbox.tend(&["backup"]);
        let commands = sandbox.read("commands");
        let after = commands.lines().skip_while(|line| !line.contains(" ls "));
        assert_eq!(after.count(), 1, "{commands}{}", describe(&output));
        let status = sandbox.tend_json(&["status", "--json"]);
        let pair = &status["data"]["pairs"][0];
        assert!(pair["comparison_postponed"].is_null(), "{pair:#}");
        assert_eq!(pair["retry"]["failures"], 0, "{pair:#}");
    }
}

/// Without the snapshot to compare with (forgotten by hand, or state from before baselines
/// existed) the backup starts a new baseline and alerts nothing.
#[test]
fn a_missing_baseline_starts_over_without_an_alert() {
    let sandbox = sandbox();
    write(&sandbox.path("data/notes/idea.txt"), "idea");
    write(&sandbox.path("data/plans/a.txt"), "a");
    assert_success(&sandbox, &["backup"]);
    let baseline: PathBuf = sandbox.path("state/tend/dests/dest/sets/data.selection");
    fs::remove_file(&baseline).unwrap();
    write(&sandbox.path("data/.gitignore"), "notes/\n");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox), [""; 0]);

    let forget = sandbox.restic("repo", &["forget", &latest(&sandbox)]);
    assert!(forget.status.success(), "{}", describe(&forget));
    write(&sandbox.path("data/.gitignore"), "notes/\nplans/\n");
    let text = assert_success(&sandbox, &["backup"]);
    assert!(!text.contains("postponed"), "{text}");
    assert_eq!(messages(&sandbox), [""; 0]);

    write(&sandbox.path("data/.gitignore"), "notes/\nplans/\nsrc/\n");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox).len(), 1, "the new baseline works");
}

/// Not being allowed to look at a path does not prove it is gone: the comparison waits.
#[test]
fn a_path_that_cannot_be_looked_at_postpones_the_comparison() {
    let sandbox = sandbox();
    let notes = sandbox.path("data/notes");
    write(&notes.join("idea.txt"), "idea");
    assert_success(&sandbox, &["backup"]);
    let holds = latest(&sandbox);
    set_roots(&sandbox, &["data"], ", exclude = [\"notes/\"]");
    let mode = |bits| fs::set_permissions(&notes, fs::Permissions::from_mode(bits)).unwrap();
    mode(0o000);
    let blind = sandbox.tend(&["backup"]);
    mode(0o755);
    assert_eq!(blind.status.code(), Some(0), "{}", describe(&blind));
    let text = String::from_utf8_lossy(&blind.stdout);
    assert!(text.contains("postponed"), "{text}");
    assert_eq!(messages(&sandbox), [""; 0]);

    assert_success(&sandbox, &["backup"]);
    let found = messages(&sandbox);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains(&holds), "{}", found[0]);
}

/// While git fails, its ignore files are off and more is backed up. That selection is no
/// baseline: what git ignores again afterwards was not dropped by a rule, and a rule changed
/// meanwhile is still found.
#[test]
fn a_backup_without_git_ignore_files_is_not_compared() {
    let sandbox = sandbox();
    write(&sandbox.path("data/.gitignore"), "build/\n");
    write(&sandbox.path("data/build/app"), "binary");
    write(&sandbox.path("data/notes/idea.txt"), "idea");
    assert_success(&sandbox, &["backup"]);
    let holds = latest(&sandbox);

    set_roots(&sandbox, &["data"], ", exclude = [\"notes/\"]");
    sandbox.fake_tool("git", "echo 'fatal: bad index' >&2; exit 128");
    let text = assert_success(&sandbox, &["backup"]);
    assert!(text.contains("postponed"), "{text}");
    assert_eq!(messages(&sandbox), [""; 0]);
    assert_eq!(
        alerts_of(&sandbox, "failing"),
        [Value::Null; 0],
        "once may pass"
    );

    // While it lasts no change is noticed, so it needs the user.
    assert_success(&sandbox, &["backup"]);
    let failing = alerts_of(&sandbox, "failing");
    assert_eq!(failing.len(), 1, "{failing:?}");
    let message = failing[0]["message"].as_str().unwrap();
    for part in ["2 times", "bad index", "tend backup data --dest dest"] {
        assert!(message.contains(part), "{part}: {message}");
    }

    fs::remove_file(sandbox.path("bin/git")).unwrap();
    assert_success(&sandbox, &["backup"]);
    assert_eq!(alerts_of(&sandbox, "failing"), [Value::Null; 0], "answered");
    let found = messages(&sandbox);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("data/notes"), "{}", found[0]);
    assert!(!found[0].contains("data/build"), "{}", found[0]);
    assert!(found[0].contains(&holds), "{}", found[0]);
}

/// Keeping an old alert current asks restic nothing, so an old snapshot restic cannot read
/// never hides a new loss.
#[test]
fn an_old_alert_never_postpones_finding_a_new_loss() {
    let sandbox = sandbox();
    write(&sandbox.path("data/notes/raw/1.csv"), "1");
    write(&sandbox.path("data/plans/a.txt"), "a");
    assert_success(&sandbox, &["backup"]);
    let first = latest(&sandbox);
    set_roots(&sandbox, &["data"], ", exclude = [\"notes/\"]");
    assert_success(&sandbox, &["backup"]);
    assert_eq!(messages(&sandbox).len(), 1);

    sandbox.fake_tool(
        "restic",
        &format!(
            "case \" $* \" in *\" ls \"*\" {first}\"*) echo 'Fatal: i/o timeout' >&2; exit 1;; esac\n\
             exec '{}' \"$@\"",
            which("restic").display()
        ),
    );
    set_roots(
        &sandbox,
        &["data"],
        ", exclude = [\"notes/raw/\", \"plans/\"]",
    );
    assert_success(&sandbox, &["backup"]);
    let found = messages(&sandbox);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[1].contains("data/plans"), "{}", found[1]);
}
