//! Per-core evidence for Curve Optimizer trials in normal use.

use std::time::Duration;

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_brain::{Clock, Session};

use crate::executor::{C0, START_MS, decision, until};
use crate::testnow::deferred_of_minus_five;
use crate::trial::{consulting, with_trial};
use crate::untested::{World, no_failure_points, trial_of_minus_five, trial_of_minutes};
use crate::usage::{MINUTE, Reading};

pub(crate) fn deferred_lacking(seq: u64) -> Session {
    let mut session = deferred_of_minus_five(seq);
    session.deferred_trial.as_mut().unwrap().lacking_cores = Some(vec![0]);
    session
}

#[tokio::test]
async fn use_on_other_cores_does_not_pass_a_trial_of_a_core_it_never_touched() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    // Whole computer busy via core 3 (logical CPUs 3 and 11) until just past
    // the 240-minute wait, then idle so nothing restarts or consults after.
    let h = w.spawn(Some(Box::new(|m| {
        if m < 250 {
            Reading::BusyOn(&[3, 11])
        } else {
            Reading::Idle
        }
    })));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;

    let waited = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(waited >= 240, "{waited} minutes");
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![0]));
    assert!(no_failure_points(&w.rig));
    assert!(w.rig.consults().is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    h.close().await;
}

#[tokio::test]
async fn use_on_the_tuned_core_passes_the_trial() {
    for cpu in [&[0u32][..], &[8u32][..]] {
        let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
        let mut h = w.spawn(Some(Box::new(move |_| Reading::BusyOn(cpu))));
        until(&mut h, |_| w.rig.consults().len() == 1).await;

        assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)], "{cpu:?}");
        assert_eq!(
            w.rig.consults()[0].reasons,
            [ConsultReason::TrialPassed],
            "{cpu:?}"
        );
        assert_eq!(w.hardware(C0).await, (-5, false), "{cpu:?}");
        h.close().await;
    }
}

#[tokio::test]
async fn a_core_needs_its_own_share_of_the_trials_minutes() {
    // A 30-minute trial needs max(5, 15) = 15 busy minutes on core 0.
    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(30)).await;
    let h = w.spawn(Some(Box::new(|m| {
        if m < 10 {
            Reading::BusyOn(&[0])
        } else if m < 250 {
            Reading::BusyOn(&[3, 11])
        } else {
            Reading::Idle
        }
    })));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![0]));
    h.close().await;

    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(30)).await;
    let mut h = w.spawn(Some(Box::new(|m| {
        if m < 20 {
            Reading::BusyOn(&[0])
        } else {
            Reading::BusyOn(&[3, 11])
        }
    })));
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    h.close().await;
}

#[tokio::test]
async fn a_trial_over_two_cores_needs_evidence_on_both() {
    const C1: &str = "cpu.co.core1";
    let both = |seq| with_trial(seq, &[(C0, -5), (C1, -5)]);

    let mut w = World::new(consulting(Vec::new()), both).await;
    let h = w.spawn(Some(Box::new(|m| {
        if m < 250 {
            Reading::BusyOn(&[0])
        } else {
            Reading::Idle
        }
    })));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![1]));
    h.close().await;

    let mut w = World::new(consulting(Vec::new()), both).await;
    let mut h = w.spawn(Some(Box::new(|_| Reading::BusyOn(&[0, 1]))));
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Passed), (-5, TrialOutcome::Passed)]
    );
    h.close().await;
}

#[tokio::test]
async fn a_source_that_gives_no_cpu_shares_judges_by_the_whole_computer_as_before() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(Box::new(|_| Reading::BusyWholeOnly)));
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.hardware(C0).await, (-5, false));
    h.close().await;
}

#[tokio::test]
async fn use_on_other_cores_does_not_restart_a_deferred_trial() {
    let model = consulting(
        (0..50)
            .map(|_| Ok(decision("[]", r#","next_consult_minutes":30"#)))
            .collect(),
    );
    let mut w = World::new(model, deferred_lacking).await;
    let h = w.spawn(Some(Box::new(|_| Reading::BusyOn(&[3, 11]))));
    let end = START_MS + 180 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("180 simulated minutes pass");

    let session = w.rig.session();
    assert!(session.deferred_trial.is_some());
    assert!(session.trial.is_none());
    assert!(w.outcomes().is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    for consult in w.rig.consults() {
        assert_eq!(consult.reasons, [ConsultReason::Scheduled]);
    }
    let obs = w.bench.runs(false).len();
    assert!(obs <= 18, "too many observation runs: {obs}");
    h.close().await;
}

#[tokio::test]
async fn ten_busy_minutes_on_its_core_restart_it_and_it_then_passes() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let mut h = w.spawn(Some(Box::new(|m| {
        if m < 20 {
            Reading::Idle
        } else {
            Reading::BusyOn(&[0])
        }
    })));
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    let elapsed = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!((30..=75).contains(&elapsed), "elapsed {elapsed} minutes");
    assert_eq!(w.hardware(C0).await, (-5, false));
    h.close().await;
}
