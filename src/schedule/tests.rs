//! Due logic, backoff and alerts against an injected clock.

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};

use super::alerts::AlertKind;
use super::due::is_due;
use super::*;
use crate::config::{Destination, Keep, Password};
use crate::restic::{Failure, Outcome};
use crate::state::{Attempt, PairRecord, Shrunk, SnapshotRef, UpkeepRecord, Verifier};

const HOUR: SignedDuration = SignedDuration::from_hours(1);

fn t0() -> Timestamp {
    "2026-12-01T00:00:00Z".parse().unwrap()
}

fn destination() -> Destination {
    Destination {
        name: "nas".to_owned(),
        repo: "/r".to_owned(),
        password: Password::File {
            path: "/p".to_owned(),
        },
        every: HOUR * 24,
        keep: Keep::DEFAULT,
    }
}

/// A pair that backed up at `at` with `outcome`.
fn backed_up(at: Timestamp, outcome: Outcome) -> PairRecord {
    let mut pair = PairRecord::new("code", "nas");
    pair.first_seen = Some(at);
    record(&mut pair, at, outcome, None);
    pair
}

fn record(pair: &mut PairRecord, at: Timestamp, outcome: Outcome, failure: Option<Failure>) {
    let snapshot = SnapshotRef {
        at,
        id: "abc".to_owned(),
    };
    if outcome != Outcome::Failed {
        pair.last_snapshot = Some(snapshot.clone());
    }
    if outcome == Outcome::Complete {
        pair.last_complete = Some(snapshot);
    }
    pair.last_attempt = Some(Attempt {
        started: at,
        finished: at,
        outcome,
        failure,
        exit_code: None,
        cause: failure.map(|f| f.as_str().to_owned()),
        problems: Vec::new(),
        problems_total: 0,
        summary: None,
    });
    after_attempt(&mut pair.retry, at, End::of_backup(outcome, failure));
}

#[test]
fn a_backup_is_due_by_the_age_of_its_last_snapshot() {
    let dest = destination();
    let never = PairRecord::new("code", "nas");
    assert!(
        is_due(backup_next(&never, dest.every), t0()),
        "never backed up: due at once"
    );

    let pair = backed_up(t0(), Outcome::Complete);
    assert!(!is_due(backup_next(&pair, dest.every), t0() + HOUR * 23));
    assert!(is_due(backup_next(&pair, dest.every), t0() + HOUR * 24));
}

#[test]
fn an_incomplete_backup_is_retried_after_backoff_and_alerts_when_it_repeats() {
    let dest = destination();
    let mut pair = backed_up(t0(), Outcome::Complete);
    let at = t0() + HOUR * 24;
    record(&mut pair, at, Outcome::Incomplete, None);
    assert_eq!(pair.last_complete.as_ref().unwrap().at, t0());
    assert!(!is_due(
        backup_next(&pair, dest.every),
        at + SignedDuration::from_mins(14)
    ));
    assert!(
        is_due(
            backup_next(&pair, dest.every),
            at + SignedDuration::from_mins(15)
        ),
        "retried after the first backoff step, not a whole interval later"
    );
    let upkeep = UpkeepRecord::new("nas");
    assert!(
        plan(&dest, &[pair.clone()], &upkeep, at + HOUR * 24 * 8).prune,
        "an unreadable local file does not hold repository upkeep"
    );
    record(&mut pair, at + HOUR, Outcome::Incomplete, None);
    let records = [DestinationRecords {
        destination: &dest,
        upkeep,
        pairs: vec![pair],
    }];
    assert!(
        alerts(&records, at + HOUR)
            .iter()
            .any(|a| a.kind == AlertKind::Failing),
        "the second incomplete backup in a row needs the user"
    );
}

#[test]
fn real_failures_back_off_and_network_failures_do_not_escalate() {
    let dest = destination();
    let mut pair = backed_up(t0(), Outcome::Complete);
    let fail_at = t0() + HOUR * 24;
    record(
        &mut pair,
        fail_at,
        Outcome::Failed,
        Some(Failure::WrongPassword),
    );
    assert_eq!(pair.retry.failures, 1);
    let next = backup_next(&pair, dest.every).unwrap();
    assert_eq!(next, fail_at + SignedDuration::from_mins(15));

    let steps: Vec<SignedDuration> = (0..3)
        .map(|_| {
            let at = backup_next(&pair, dest.every).unwrap();
            record(&mut pair, at, Outcome::Failed, Some(Failure::Other));
            backup_next(&pair, dest.every).unwrap().duration_since(at)
        })
        .collect();
    assert_eq!(steps, [HOUR, HOUR * 6, HOUR * 6], "backoff caps at 6 h");
    assert_eq!(pair.retry.failures, 4);

    let mut offline = backed_up(t0(), Outcome::Complete);
    for i in 0..5 {
        record(
            &mut offline,
            fail_at + HOUR * i,
            Outcome::Failed,
            Some(Failure::Network),
        );
    }
    assert_eq!(offline.retry.failures, 0, "network failures never count");
    let quiet = alerts(
        &[records(
            &dest,
            std::slice::from_ref(&offline),
            &UpkeepRecord::new("nas"),
        )],
        fail_at,
    );
    assert_eq!(quiet, []);

    record(&mut pair, fail_at + HOUR * 30, Outcome::Complete, None);
    assert_eq!(pair.retry, crate::state::Retry::default(), "success resets");
}

fn records<'a>(
    dest: &'a Destination,
    pairs: &[PairRecord],
    upkeep: &UpkeepRecord,
) -> DestinationRecords<'a> {
    DestinationRecords {
        destination: dest,
        upkeep: upkeep.clone(),
        pairs: pairs.to_vec(),
    }
}

#[test]
fn repeated_failures_damage_and_overdue_need_the_user() {
    let dest = destination();
    let upkeep = UpkeepRecord::new("nas");
    let mut pair = backed_up(t0(), Outcome::Complete);
    record(
        &mut pair,
        t0() + HOUR,
        Outcome::Failed,
        Some(Failure::WrongPassword),
    );
    let kinds = |pairs: &[PairRecord], upkeep: &UpkeepRecord, now| {
        alerts(&[records(&dest, pairs, upkeep)], now)
            .into_iter()
            .map(|a| a.kind)
            .collect::<Vec<_>>()
    };
    assert!(
        kinds(&[pair.clone()], &upkeep, t0() + HOUR).is_empty(),
        "one failure is not repeated"
    );
    record(
        &mut pair,
        t0() + HOUR * 2,
        Outcome::Failed,
        Some(Failure::WrongPassword),
    );
    assert_eq!(
        kinds(&[pair.clone()], &upkeep, t0() + HOUR * 2),
        [AlertKind::Failing]
    );
    assert_eq!(
        kinds(&[pair.clone()], &upkeep, t0() + HOUR * 49),
        [AlertKind::Failing, AlertKind::Overdue],
        "overdue after two intervals without a complete backup"
    );

    let mut damaged = UpkeepRecord::new("nas");
    found(
        &mut damaged.damaged,
        Verifier::Check,
        "pack 1f: does not exist",
        t0(),
    );
    let fine = backed_up(t0(), Outcome::Complete);
    let alert = &alerts(
        &[records(&dest, std::slice::from_ref(&fine), &damaged)],
        t0(),
    )[0];
    assert_eq!(alert.kind, AlertKind::Damaged);
    assert!(
        alert.message.contains("restic -r /r repair index"),
        "{}",
        alert.message
    );
    let idle = &alerts(
        &[records(&dest, std::slice::from_ref(&fine), &upkeep)],
        t0() + HOUR * 49,
    )[0];
    assert_eq!(idle.kind, AlertKind::Overdue);
    assert!(
        !idle.message.contains("Last attempt"),
        "a complete last attempt explains nothing: {}",
        idle.message
    );
    let later = plan(&dest, &[fine], &damaged, t0() + HOUR * 24 * 8);
    assert_eq!(later.backups, ["code"], "backups continue while damaged");
    assert!(!later.prune, "prune stops while damaged");
    assert!(later.check, "the check that can clear it still runs");
}

#[test]
fn alerts_repeat_daily_and_clear_with_their_condition() {
    let alert = Alert::config_invalid("line 3: undefined name");
    let mut notified = BTreeMap::new();
    let alerts = [alert.clone()];
    assert_eq!(to_deliver(&alerts, &mut notified, t0()).len(), 1);
    assert_eq!(
        to_deliver(&alerts, &mut notified, t0() + HOUR * 23).len(),
        0
    );
    assert_eq!(
        to_deliver(&alerts, &mut notified, t0() + HOUR * 24).len(),
        1
    );
    assert_eq!(to_deliver(&[], &mut notified, t0() + HOUR * 25).len(), 0);
    assert!(notified.is_empty(), "a cleared condition forgets its key");
    assert_eq!(
        to_deliver(&alerts, &mut notified, t0() + HOUR * 26).len(),
        1,
        "it recurs at once"
    );
}

#[test]
fn upkeep_waits_for_healthy_backups_and_then_runs_weekly() {
    let dest = destination();
    let mut upkeep = UpkeepRecord::new("nas");
    let never = PairRecord::new("code", "nas");
    let first = plan(&dest, &[never], &upkeep, t0());
    assert_eq!(first.backups, ["code"]);
    assert!(
        !first.prune && !first.check && !first.drill,
        "no upkeep before a backup exists"
    );

    let pair = backed_up(t0(), Outcome::Complete);
    let after = plan(&dest, std::slice::from_ref(&pair), &upkeep, t0());
    assert!(after.backups.is_empty() && after.prune && after.check && after.drill);

    upkeep.prune.last_complete = Some(t0());
    upkeep.check.last_complete = Some(t0());
    upkeep.drill.last_complete = Some(t0());
    assert!(
        plan(
            &dest,
            std::slice::from_ref(&pair),
            &upkeep,
            t0() + HOUR * 23
        )
        .is_empty()
    );
    let week = plan(&dest, &[pair], &upkeep, t0() + HOUR * 24 * 7);
    assert!(week.prune && week.check && week.drill);
}

#[test]
fn held_upkeep_names_what_it_waits_for() {
    let mut upkeep = UpkeepRecord::new("nas");
    let never = PairRecord::new("code", "nas");
    let held = holds(&[never], &upkeep);
    assert_eq!(
        (held.prune, held.check),
        (Some(Hold::Backups), Some(Hold::Backups))
    );

    let mut failed = backed_up(t0(), Outcome::Complete);
    record(
        &mut failed,
        t0() + HOUR,
        Outcome::Failed,
        Some(Failure::Other),
    );
    let held = holds(&[failed], &upkeep);
    assert_eq!(
        (held.prune, held.check),
        (Some(Hold::Backups), Some(Hold::Backups))
    );

    let fine = backed_up(t0(), Outcome::Complete);
    let held = holds(std::slice::from_ref(&fine), &upkeep);
    assert_eq!((held.prune, held.check), (None, None));

    found(
        &mut upkeep.damaged,
        Verifier::Check,
        "check found errors",
        t0(),
    );
    let held = holds(&[fine], &upkeep);
    assert_eq!((held.prune, held.check), (Some(Hold::Damaged), None));
}

/// Each verifier withdraws only its own finding: a check reads no file contents, so its pass
/// cannot clear what a drill found, and a drill's 30 files cannot clear a check's finding.
#[test]
fn damage_clears_only_when_every_verifier_that_found_it_passes() {
    let mut damaged = None;
    found(
        &mut damaged,
        Verifier::Drill,
        "blob.bin did not restore",
        t0(),
    );
    found(
        &mut damaged,
        Verifier::Check,
        "pack 1f: does not exist",
        t0() + HOUR,
    );
    passed(&mut damaged, Verifier::Check);
    let left = damaged.as_ref().expect("the drill's finding stands");
    assert_eq!(left.since, t0());
    passed(&mut damaged, Verifier::Drill);
    assert!(damaged.is_none());

    // Records written before the drill existed were marked by a check, which clears them.
    let old: crate::state::Damaged =
        serde_json::from_str(r#"{"since": "2026-12-01T00:00:00Z", "cause": "x"}"#).unwrap();
    let mut damaged = Some(old);
    passed(&mut damaged, Verifier::Drill);
    assert!(damaged.is_some());
    passed(&mut damaged, Verifier::Check);
    assert!(damaged.is_none());
}

fn cleaned(at: Timestamp, low_disk: bool) -> crate::state::CleanRecord {
    crate::state::CleanRecord {
        started: at,
        finished: at + SignedDuration::from_mins(1),
        trigger: "hourly".to_owned(),
        low_disk,
        free_before: None,
        free_after: Some(if low_disk { 5 << 30 } else { 100 << 30 }),
        removed: 0,
        freed_bytes: 0,
        restored: 0,
        failed: 0,
        suggested_bytes: 0,
        refused: 0,
        rule_failures: BTreeMap::new(),
        commands_ran: 0,
        commands_freed_about: None,
        commands: BTreeMap::new(),
        quarantine: Vec::new(),
    }
}

#[test]
fn cleanup_runs_hourly_and_at_once_when_disk_turns_low() {
    let last = cleaned(t0(), false);
    let soon = t0() + SignedDuration::from_mins(10);
    assert_eq!(
        cleanup_due(None, None, false, t0()),
        Some(CleanTrigger::Hourly)
    );
    assert_eq!(cleanup_due(Some(&last), None, false, soon), None);
    assert_eq!(
        cleanup_due(Some(&last), None, false, t0() + HOUR),
        Some(CleanTrigger::Hourly)
    );
    // Low disk since a pass that ran without it: early, but at most every 10 minutes, even
    // when free space hovers at the level and the worker measured it just above.
    assert_eq!(
        cleanup_due(Some(&last), None, true, soon),
        Some(CleanTrigger::LowDisk)
    );
    assert_eq!(cleanup_due(Some(&last), Some(soon), true, soon), None);
    let hovering = cleaned(soon, false);
    let later = soon + SignedDuration::from_mins(2);
    assert_eq!(cleanup_due(Some(&hovering), Some(soon), true, later), None);
    // A pass that already ran under low disk waits its hour.
    let low = cleaned(t0(), true);
    assert_eq!(cleanup_due(Some(&low), None, true, soon), None);
    // A worker that died before recording is not restarted every pass.
    assert_eq!(cleanup_due(None, Some(t0()), false, soon), None);
}

#[test]
fn a_delete_rule_failing_twice_and_lasting_low_disk_need_the_user() {
    let failure = |mode, passes| crate::state::RuleFailure {
        mode,
        error: "stopped after 10 s of CPU time (time limit)".to_owned(),
        passes,
    };
    let mut last = cleaned(t0(), false);
    last.rule_failures
        .insert("once".to_owned(), failure(crate::config::Mode::Delete, 1));
    last.rule_failures.insert(
        "suggest".to_owned(),
        failure(crate::config::Mode::Suggest, 5),
    );
    assert_eq!(cleanup_alerts(Some(&last), None), []);
    last.rule_failures
        .insert("twice".to_owned(), failure(crate::config::Mode::Delete, 2));
    let alerts = cleanup_alerts(Some(&last), None);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, AlertKind::RuleError);
    assert!(alerts[0].message.contains("twice"), "{}", alerts[0].message);

    let low = cleaned(t0(), true);
    let alerts = cleanup_alerts(Some(&low), None);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, AlertKind::LowDisk);
}

#[test]
fn a_failing_command_backs_off_and_an_interrupted_one_does_not() {
    let mut history = CommandHistory::default();
    history.record(
        t0(),
        false,
        RunEnd::Failed,
        Some("failed: exit 1".to_owned()),
    );
    assert_eq!(
        history.backoff(t0()),
        Some(t0() + SignedDuration::from_mins(15))
    );
    history.record(
        t0() + HOUR,
        true,
        RunEnd::Failed,
        Some("timed out".to_owned()),
    );
    assert_eq!(history.backoff(t0() + HOUR), Some(t0() + HOUR * 2));
    assert_eq!(history.backoff(t0() + HOUR * 2), None);
    assert_eq!(history.retry.failures, 2);
    assert_eq!(history.last_error.as_deref(), Some("timed out"));
    let last = history.last_run.unwrap();
    assert!(last.low_disk && !last.ok);
    // Interrupted while backing off: retried at the next pass.
    history.record(t0() + HOUR, false, RunEnd::Interrupted, None);
    assert_eq!(history.backoff(t0() + HOUR), None);
    assert_eq!(
        history.retry.failures, 2,
        "an interrupted run leaves the count"
    );
    history.record(t0() + HOUR * 3, false, RunEnd::Done, None);
    assert_eq!(history.retry.failures, 0);
    assert_eq!(history.last_error, None);
    assert!(history.last_run.unwrap().ok);
}

#[test]
fn a_delete_command_failing_twice_needs_the_user() {
    let command = |mode, failures| crate::state::CommandRecord {
        mode,
        last_run: None,
        failures,
        error: Some("timed out".to_owned()),
        not_before: None,
        due_error: None,
        due_failures: 0,
    };
    let mut last = cleaned(t0(), false);
    last.commands
        .insert("once".to_owned(), command(crate::config::Mode::Delete, 1));
    last.commands
        .insert("shown".to_owned(), command(crate::config::Mode::Suggest, 3));
    assert_eq!(cleanup_alerts(Some(&last), None), []);
    last.commands
        .insert("twice".to_owned(), command(crate::config::Mode::Delete, 2));
    let alerts = cleanup_alerts(Some(&last), None);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, AlertKind::CommandError);
    assert!(alerts[0].message.contains("twice"), "{}", alerts[0].message);

    let mut broken = command(crate::config::Mode::Delete, 0);
    broken.due_error = Some("error: no attribute `nope`".to_owned());
    broken.due_failures = 1;
    last.commands.insert("broken".to_owned(), broken.clone());
    assert_eq!(cleanup_alerts(Some(&last), None).len(), 1);
    broken.due_failures = 2;
    last.commands.insert("broken".to_owned(), broken);
    let alerts = cleanup_alerts(Some(&last), None);
    assert_eq!(alerts.len(), 2);
    assert!(
        alerts.iter().any(|a| a.message.contains("due failed")),
        "{alerts:?}"
    );
}

/// A rule change is delivered once, however long its alert stays, and a second change on its
/// own; both leave after seven days.
#[test]
fn each_rule_change_is_delivered_once_and_shown_for_seven_days() {
    let dest = destination();
    let day = HOUR * 24;
    let change = |at, snapshot: &str| Shrunk {
        at,
        snapshot: snapshot.to_owned(),
        total: 1,
        examples: Vec::new(),
    };
    let raised = |shrunk: &[Shrunk], now| {
        let mut pair = backed_up(now, Outcome::Complete);
        pair.shrunk = shrunk.to_vec();
        let records = [DestinationRecords {
            destination: &dest,
            upkeep: UpkeepRecord::new("nas"),
            pairs: vec![pair],
        }];
        alerts(&records, now)
    };
    let mut notified = BTreeMap::new();
    let mut delivered =
        |shrunk: &[Shrunk], now| to_deliver(&raised(shrunk, now), &mut notified, now).len();
    let first = [change(t0(), "aaaa")];
    let both = [change(t0(), "aaaa"), change(t0() + day * 2, "bbbb")];
    assert_eq!(delivered(&first, t0()), 1);
    assert_eq!(delivered(&first, t0() + day * 2), 0, "not repeated daily");
    assert_eq!(delivered(&both, t0() + day * 2), 1, "the second change");
    assert_eq!(raised(&both, t0() + day * 6).len(), 2);
    assert_eq!(raised(&both, t0() + day * 7).len(), 1);
    assert_eq!(raised(&both, t0() + day * 9).len(), 0);
}
