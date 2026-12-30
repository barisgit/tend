use super::{command, ledger, ledger_events, tool};
use crate::fixture::Sandbox;
use serde_json::Value;

#[test]
fn named_command_is_consent_for_only_that_command_and_records_the_run() {
    let s = Sandbox::new();
    let prune = tool(&s, "prune", "");
    s.config(&format!(
        "command(name = 'prune', argv = [{prune:?}], due = lambda ctx: False)\n{}",
        command("other", &["false"], "")
    ));
    let args = ["clean", "--command", "prune", "--json"];
    let preview = s.tend_json(&[&args[..], &["--dry-run"]].concat());
    assert_eq!(preview["data"]["runs"][0]["verdict"], "would-run");
    assert!(!s.path("prune.ran").exists());
    let report = s.tend_json(&args);
    assert_eq!(report["data"]["runs"].as_array().unwrap().len(), 1);
    assert_eq!(report["data"]["ran"][0]["result"], "done");
    assert_eq!(s.read("prune.ran"), "\n");
    assert_eq!(ledger_events(&s), ["command-start", "command-end"]);
    s.config(&format!(
        "command(name = 'prune', argv = [{prune:?}], due = lambda ctx: ctx.last_run == None)"
    ));
    let plan = s.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "not-due");
}

#[test]
fn named_command_keeps_failure_backoff() {
    let s = Sandbox::new();
    s.config(&command("prune", &["false"], ""));
    ledger(&s, "prune", &[(1, "failed")]);
    let report = s.tend_json(&["clean", "--command", "prune", "--json"]);
    assert_eq!(report["data"]["runs"][0]["verdict"], "not-due");
    assert_eq!(report["data"]["ran"], serde_json::json!([]));
}

#[test]
fn named_command_rejects_unknown_names_with_choices() {
    let s = Sandbox::new();
    s.config(&(command("one", &["true"], "") + &command("two", &["true"], "")));
    let output = s.tend(&["clean", "--command", "missing", "--json"]);
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).expect("JSON diagnostic");
    assert_eq!(report["ok"], false);
    assert!(report.to_string().contains("one, two"));
}

#[test]
fn named_command_does_not_replace_or_postpone_a_cleanup_pass() {
    let s = Sandbox::new();
    s.config("command(name='prune', argv=['true'], due=lambda ctx: False)");
    let run = || s.tend_json(&["clean", "--command", "prune", "--json"]);
    assert_eq!(run()["data"]["ran"][0]["result"], "done");
    let status = || s.tend_json(&["status", "--json"])["data"]["cleanup"].clone();
    assert!(status().is_null());
    s.tend_json(&["clean", "--json"]);
    let before = status();
    assert_eq!(run()["data"]["ran"][0]["result"], "done");
    let after = status();
    assert_eq!(after["started"], before["started"]);
    assert_ne!(
        after["commands"]["prune"]["last_run"],
        before["commands"]["prune"]["last_run"]
    );
}
