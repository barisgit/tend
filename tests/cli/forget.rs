//! Retention end to end: forget keeps the last snapshot that held a root no longer backed up.

use std::collections::BTreeSet;
use std::fs;

use serde_json::Value;

use crate::fixture::{Sandbox, assert_success, describe, which, write};

/// A sandbox with files under `data` and `photos` whose destination keeps one daily snapshot,
/// so that only protection explains any other.
fn sandbox() -> Sandbox {
    let sandbox = Sandbox::new();
    write(&sandbox.path("data/a.txt"), "a");
    write(&sandbox.path("photos/b.png"), "b");
    sandbox.init_repo("repo");
    sandbox
}

fn backup(sandbox: &Sandbox, roots: &[&str]) -> Value {
    backup_with(sandbox, roots, "")
}

/// [`backup`] with further `backup_set` arguments.
fn backup_with(sandbox: &Sandbox, roots: &[&str], arguments: &str) -> Value {
    let roots: Vec<String> = roots
        .iter()
        .map(|root| format!("\"{}\"", sandbox.path(root).display()))
        .collect();
    sandbox.config(&format!(
        "backup_set(name = \"data\", roots = [{}], to = [dest]{arguments})\n",
        roots.join(", ")
    ));
    let config =
        sandbox
            .read("config.star")
            .replacen("repo =", "keep = keep(daily = 1), repo =", 1);
    fs::write(sandbox.path("config.star"), config).unwrap();
    let report = sandbox.tend_json(&["backup", "--json"]);
    report["data"]["results"][0].clone()
}

/// The ids in the repository.
fn snapshots(sandbox: &Sandbox) -> BTreeSet<String> {
    let output = sandbox.restic("repo", &["snapshots", "--json"]);
    assert!(output.status.success(), "{}", describe(&output));
    let list: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    list.iter()
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect()
}

fn id(result: &Value) -> String {
    let id = &result["attempt"]["summary"]["snapshot_id"];
    id.as_str().unwrap().to_owned()
}

/// restic behind a log of its commands, with `cases` answering some of them.
fn fake_restic(sandbox: &Sandbox, cases: &str) {
    sandbox.fake_tool(
        "restic",
        &format!(
            "echo \"$*\" >> '{}'\ncase \" $* \" in\n{cases}\nesac\nexec '{}' \"$@\"",
            sandbox.path("commands").display(),
            which("restic").display()
        ),
    );
}

/// The logged `forget` commands from `forget` on.
fn forgets(sandbox: &Sandbox) -> Vec<String> {
    sandbox
        .read("commands")
        .lines()
        .filter_map(|line| line.find(" forget ").map(|at| line[at + 1..].to_owned()))
        .collect()
}

#[test]
fn the_last_snapshot_of_a_removed_root_stays_until_the_root_is_back() {
    let sandbox = sandbox();
    let older = backup(&sandbox, &["data", "photos"]);
    let holder = backup(&sandbox, &["data", "photos"]);
    assert_eq!(snapshots(&sandbox), BTreeSet::from([id(&holder)]));
    assert!(!snapshots(&sandbox).contains(&id(&older)));

    backup(&sandbox, &["data"]);
    let newest = backup(&sandbox, &["data"]);
    assert_eq!(newest["forget"]["result"], "done", "{newest:#}");
    assert_eq!(newest["forget"]["removed"], 1, "{newest:#}");
    assert_eq!(newest["forget"]["kept_for_removed_roots"], 1, "{newest:#}");
    assert_eq!(
        snapshots(&sandbox),
        BTreeSet::from([id(&holder), id(&newest)])
    );
    let text = assert_success(&sandbox, &["backup"]);
    assert!(text.contains("kept 1 for removed roots"), "{text}");
    let status = assert_success(&sandbox, &["status"]);
    assert!(status.contains("kept 1 for removed roots"), "{status}");

    let back = backup(&sandbox, &["data", "photos"]);
    assert_eq!(back["forget"]["kept_for_removed_roots"], 0, "{back:#}");
    assert_eq!(snapshots(&sandbox), BTreeSet::from([id(&back)]));
}

/// The policy only ever runs dry: what it names is forgotten by id, also with nothing to protect.
#[test]
fn the_policy_never_removes_anything_itself() {
    let sandbox = sandbox();
    fake_restic(&sandbox, "");
    let first = backup(&sandbox, &["data"]);
    backup(&sandbox, &["data"]);
    let forgets = forgets(&sandbox);
    assert_eq!(forgets.len(), 3, "{forgets:?}");
    for dry_run in &forgets[..2] {
        assert!(dry_run.contains("--keep-daily 1"), "{dry_run}");
        assert!(dry_run.contains("--dry-run"), "{dry_run}");
    }
    assert_eq!(forgets[2], format!("forget --json {}", id(&first)));
    assert_eq!(snapshots(&sandbox).len(), 1);
}

/// A wider root does not prove its former self is backed up: an exclude may drop it, or it may
/// be there only as an empty directory. Its last snapshot goes once the newest really has it.
#[test]
fn a_root_inside_a_wider_one_is_let_go_only_when_the_newest_snapshot_holds_it() {
    let sandbox = sandbox();
    write(&sandbox.path("data/photos/a.png"), "a");
    let holder = backup(&sandbox, &["data/photos"]);
    for _ in 0..2 {
        let newest = backup_with(&sandbox, &["data"], ", exclude = [\"photos/\"]");
        assert_eq!(newest["forget"]["kept_for_removed_roots"], 1, "{newest:#}");
        let expected = BTreeSet::from([id(&holder), id(&newest)]);
        assert_eq!(snapshots(&sandbox), expected, "excluded");
    }

    fs::rename(sandbox.path("data/photos/a.png"), sandbox.path("a.png")).unwrap();
    let newest = backup(&sandbox, &["data"]);
    let expected = BTreeSet::from([id(&holder), id(&newest)]);
    assert_eq!(snapshots(&sandbox), expected, "only an empty directory");

    fs::rename(sandbox.path("a.png"), sandbox.path("data/photos/a.png")).unwrap();
    fake_restic(
        &sandbox,
        "*' ls '*) echo 'Fatal: i/o timeout' >&2; exit 1;;",
    );
    let newest = backup(&sandbox, &["data"]);
    assert_eq!(newest["forget"]["result"], "done", "{newest:#}");
    let expected = BTreeSet::from([id(&holder), id(&newest)]);
    assert_eq!(snapshots(&sandbox), expected, "no answer");

    fs::remove_file(sandbox.path("bin/restic")).unwrap();
    let newest = backup(&sandbox, &["data"]);
    assert_eq!(newest["forget"]["kept_for_removed_roots"], 0, "{newest:#}");
    assert_eq!(snapshots(&sandbox), BTreeSet::from([id(&newest)]));
}

/// Forget runs while a comparison waits for its answer, but leaves the snapshot it needs.
#[test]
fn the_snapshot_a_postponed_comparison_needs_stays_until_it_is_answered() {
    let sandbox = sandbox();
    write(&sandbox.path("data/notes/idea.txt"), "idea");
    let baseline = backup(&sandbox, &["data"]);
    fake_restic(
        &sandbox,
        "*' ls '*) echo 'Fatal: i/o timeout' >&2; exit 1;;",
    );
    let exclude = ", exclude = [\"notes/\"]";
    for removed in [0, 1] {
        let newest = backup_with(&sandbox, &["data"], exclude);
        assert!(newest["comparison_postponed"].is_string(), "{newest:#}");
        assert_eq!(newest["forget"]["removed"], removed, "{newest:#}");
        let expected = BTreeSet::from([id(&baseline), id(&newest)]);
        assert_eq!(snapshots(&sandbox), expected);
    }

    fs::remove_file(sandbox.path("bin/restic")).unwrap();
    let answered = backup_with(&sandbox, &["data"], exclude);
    assert_eq!(answered["lost"]["snapshot"], id(&baseline).as_str());
    let expected = BTreeSet::from([id(&baseline), id(&answered)]);
    assert_eq!(snapshots(&sandbox), expected, "named by the alert");
}

/// Once tend is asked to stop, forget starts no further restic command.
#[test]
fn a_stopped_forget_starts_no_further_restic_command() {
    let sandbox = sandbox();
    backup(&sandbox, &["data"]);
    fake_restic(&sandbox, "*' snapshots '*) kill -INT $PPID; sleep 0.5;;");
    let newest = backup(&sandbox, &["data"]);
    assert_eq!(newest["forget"]["result"], "interrupted", "{newest:#}");
    assert_eq!(forgets(&sandbox), [""; 0]);
    assert_eq!(snapshots(&sandbox).len(), 2);
}

/// A clock once set ahead leaves a snapshot the policy takes for the newest. The one just
/// written stays all the same, here with nothing else protecting it: its comparison has no answer.
#[test]
fn the_snapshot_just_written_is_never_forgotten() {
    let sandbox = sandbox();
    let baseline = backup(&sandbox, &["data"]);
    let data = sandbox.path("data").display().to_string();
    let host = ["--host", "test", "--tag", "set:data"];
    let ahead = ["backup", "--time", "2099-01-01 00:00:00", data.as_str()];
    let ahead = sandbox.restic("repo", &[&ahead[..], &host].concat());
    assert!(ahead.status.success(), "{}", describe(&ahead));
    let before = snapshots(&sandbox);
    assert_eq!(before.len(), 2);

    write(&sandbox.path("data/notes/idea.txt"), "idea");
    fake_restic(
        &sandbox,
        "*' ls '*) echo 'Fatal: i/o timeout' >&2; exit 1;;",
    );
    let newest = backup_with(&sandbox, &["data"], ", exclude = [\"notes/\"]");
    assert!(newest["comparison_postponed"].is_string(), "{newest:#}");
    assert_eq!(newest["forget"]["result"], "done", "{newest:#}");
    assert!(before.contains(&id(&baseline)));
    let expected: BTreeSet<_> = before.into_iter().chain([id(&newest)]).collect();
    assert_eq!(snapshots(&sandbox), expected);
}

/// The snapshot a `selection-shrunk` alert names stays as long as the alert does.
#[test]
fn the_snapshot_an_alert_names_stays_until_the_alert_ends() {
    let sandbox = sandbox();
    write(&sandbox.path("data/notes/idea.txt"), "idea");
    let exclude = ", exclude = [\"notes/\"]";
    for end in ["backed up again", "seven days"] {
        let holder = backup(&sandbox, &["data"]);
        for _ in 0..3 {
            let newest = backup_with(&sandbox, &["data"], exclude);
            assert_eq!(newest["forget"]["kept_for_removed_roots"], 0);
            let expected = BTreeSet::from([id(&holder), id(&newest)]);
            assert_eq!(snapshots(&sandbox), expected, "{end}");
        }
        let newest = if end == "seven days" {
            let path = sandbox.path("state/tend/dests/dest/sets/data.selection");
            let mut baseline: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            baseline["changes"][0]["at"] = "2020-01-01T00:00:00Z".into();
            fs::write(&path, baseline.to_string()).unwrap();
            backup_with(&sandbox, &["data"], exclude)
        } else {
            backup(&sandbox, &["data"])
        };
        assert_eq!(snapshots(&sandbox), BTreeSet::from([id(&newest)]), "{end}");
    }
}

const UNLISTED: &str = "*' --dry-run '*) echo '[{\"remove\":[{\"id\":\"\
    abababababababababababababababababababababababababababababababab\"}]}]'; exit 0;;";

/// Whatever the listing or the dry run says that tend cannot use, nothing is removed.
#[test]
fn an_answer_forget_cannot_use_removes_nothing() {
    let unusable = [
        "*' snapshots '*) echo 'Ignoring \"ab\": failed to load snapshot ab' >&2; echo '[]'; exit 0;;",
        "*' snapshots '*) echo '{}'; exit 0;;",
        "*' --dry-run '*) echo 'would remove many'; exit 0;;",
        "*' --dry-run '*) echo '[{\"keep\":[],\"remove\":[{\"id\":\"ab\"}]}]'; exit 0;;",
        "*' --dry-run '*) echo '[]'; exit 1;;",
        // A full id the listing does not have.
        UNLISTED,
        "*' --dry-run '*) exit 0;;",
    ];
    let sandbox = sandbox();
    backup(&sandbox, &["data", "photos"]);
    for (n, case) in unusable.iter().enumerate() {
        fake_restic(&sandbox, case);
        let result = backup(&sandbox, &["data"]);
        assert_eq!(result["attempt"]["outcome"], "complete", "{result:#}");
        assert_eq!(result["forget"]["result"], "failed", "{case}: {result:#}");
        assert_eq!(snapshots(&sandbox).len(), n + 2, "{case}");
    }
    let removing: Vec<String> = forgets(&sandbox)
        .into_iter()
        .filter(|command| !command.contains("--dry-run"))
        .collect();
    assert_eq!(removing, [""; 0]);
}

/// When the policy would remove only the protected snapshot there is no id to forget, so no
/// removing command runs. Forgetting it by hand, as the README says, lets the root go.
#[test]
fn a_protected_snapshot_goes_only_by_hand() {
    let sandbox = sandbox();
    let holder = backup(&sandbox, &["data", "photos"]);
    fake_restic(&sandbox, "");
    backup(&sandbox, &["data"]);
    let commands = forgets(&sandbox);
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(commands[0].contains("--dry-run"), "{commands:?}");

    let photos = sandbox.path("photos").display().to_string();
    let filter = ["--host", "test", "--tag", "set:data", "--path", &photos];
    let listed = sandbox.restic("repo", &[&["snapshots", "--json"][..], &filter].concat());
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed:#}");
    assert_eq!(listed[0]["id"], id(&holder).as_str(), "{listed:#}");
    let forget = sandbox.restic("repo", &["forget", &id(&holder)]);
    assert!(forget.status.success(), "{}", describe(&forget));
    let newest = backup(&sandbox, &["data"]);
    assert_eq!(newest["forget"]["kept_for_removed_roots"], 0);
    assert_eq!(snapshots(&sandbox), BTreeSet::from([id(&newest)]));
}

/// A root missing on disk makes the backup incomplete, so nothing is forgotten; restic leaves
/// the root out of the snapshot's paths, so once another backup is complete without it the
/// last snapshot that had it counts as the last of a removed root.
#[test]
fn a_root_missing_on_disk_keeps_its_last_snapshot() {
    let sandbox = sandbox();
    let holder = backup(&sandbox, &["data", "photos"]);
    fs::rename(sandbox.path("photos"), sandbox.path("unplugged")).unwrap();
    let missing = backup(&sandbox, &["data", "photos"]);
    assert_eq!(missing["attempt"]["outcome"], "incomplete", "{missing:#}");
    assert_eq!(missing["forget"], Value::Null, "{missing:#}");
    let output = sandbox.restic("repo", &["snapshots", "--json", "latest"]);
    let latest: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        latest[0]["paths"],
        serde_json::json!([sandbox.path("data")]),
        "{latest:#}"
    );
    let newest = backup(&sandbox, &["data"]);
    assert_eq!(
        snapshots(&sandbox),
        BTreeSet::from([id(&holder), id(&newest)])
    );
}

/// A lock that cannot be read may be another machine's, so nothing is unlocked; it may also have
/// just been released, so the backup is tried once more.
#[test]
fn a_lock_that_cannot_be_read_is_retried_and_never_unlocked() {
    let sandbox = sandbox();
    let tried = sandbox.path("tried");
    let cases = format!(
        "*' backup '*) [ -e '{0}' ] || {{ : > '{0}'; exit 11; }};;\n\
         *' list locks '*) echo 1f2e; exit 0;;\n\
         *' cat lock '*) echo 'Fatal: not found' >&2; exit 1;;",
        tried.display()
    );
    fake_restic(&sandbox, &cases);
    let result = backup(&sandbox, &["data"]);
    assert_eq!(result["attempt"]["outcome"], "complete", "{result:#}");
    let commands = sandbox.read("commands");
    assert!(commands.contains("cat lock 1f2e"), "{commands}");
    assert!(!commands.contains("unlock"), "{commands}");
}
