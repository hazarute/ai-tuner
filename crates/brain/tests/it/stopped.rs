//! What becomes of a boost kept above factory while limit trials are stopped:
//! nothing would find out any more that it is what fails.

use aituner_ai::{Lang, RejectReason, Rejected, TrialOutcome};
use aituner_brain::{Session, SpeedStop};
use aituner_schema::TestMode;

use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_BOOST, REAL_PPT};

const FACTORY: i32 = 5550;

/// Limit trials are stopped with boost above factory, a lowered power limit
/// and a core kept.
async fn stopped(lang: Lang, answers: Vec<String>, edit: impl FnOnce(&mut Session)) -> Scene {
    let env = RealEnv::new(lang, scripted(answers));
    let hwd = setup_real_hwd(env.dir.path(), aituner_schema::Goal::HighestPerformance).await;
    let knobs = [REAL_BOOST, REAL_PPT];
    let scene = Scene::on(env, hwd, TestMode::IdleOnly, &knobs).await;
    keep_real_step(&scene.hwd, &[(&co(0), -5)]).await;
    keep_real_step(&scene.hwd, &[(REAL_PPT, 900)]).await;
    keep_real_step(&scene.hwd, &[(REAL_BOOST, 5575)]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.limit_trials_stopped = true;
    session.boost_best_mhz = Some(5600);
    edit(&mut session);
    scene.save(&session);
    scene
}

#[tokio::test]
async fn a_boost_above_factory_goes_back_while_limit_trials_are_stopped() {
    let stops = [
        None,
        Some(SpeedStop::Unmeasured),
        Some(SpeedStop::FactoryCrash),
        Some(SpeedStop::FactoryFailure),
    ];
    for stop in stops {
        for monitoring in [false, true] {
            let case = format!("{stop:?}, monitoring {monitoring}");
            let scene = stopped(EN, Vec::new(), |s| {
                s.speed.stop = stop;
                s.phase_index = usize::from(monitoring);
            })
            .await;
            let h = scene.spawn();
            pass_time(&h, HOUR).await;
            let text = h.status.borrow().last_explain.clone().unwrap();
            h.close().await;
            assert_eq!(scene.lkg(REAL_BOOST).await, FACTORY, "{case}");
            assert_eq!(
                scene.outcomes(REAL_BOOST, FACTORY),
                [TrialOutcome::SteppedBack],
                "{case}"
            );
            // Boost is not recorded as failed: nothing says that it was it.
            assert_eq!(scene.outcomes(REAL_BOOST, 5575), [], "{case}");
            assert_eq!(scene.lkg(REAL_PPT).await, 900, "{case}");
            assert_eq!(scene.lkg(&co(0)).await, -5, "{case}");
            assert!(text.to_lowercase().contains("boost"), "{case}: {text}");
        }
    }
}

#[tokio::test]
async fn boost_is_not_raised_while_limit_trials_are_stopped() {
    // As the answer of the model, and as a trial that waited meanwhile.
    for waits in [false, true] {
        let answers = vec![propose(&[(REAL_BOOST, 5575)])];
        let scene = stopped(EN, answers, |s| {
            if waits {
                s.trial = Some(aituner_brain::PendingTrial {
                    changes: vec![change(REAL_BOOST, 5575)],
                    base: [(id(REAL_BOOST), FACTORY)].into(),
                    limit_trial: false,
                    ..waiting_ppt_trial()
                });
            }
        })
        .await;
        scene.away();
        let h = scene.spawn();
        pass_time(&h, 12 * HOUR).await;
        h.close().await;
        assert_eq!(scene.lkg(REAL_BOOST).await, FACTORY, "{waits}");
        let raised = scene.outcomes(REAL_BOOST, 5575);
        assert!(!raised.contains(&TrialOutcome::Passed), "{waits}");
        let consults = scene.env.consults();
        let told = consults.iter().flat_map(|c| &c.rejections);
        let refused = told.filter(|r| {
            matches!(r, Rejected::Action { knob, reason: RejectReason::LimitTrialsStopped, .. }
                if *knob == id(REAL_BOOST))
        });
        assert!(refused.count() > 0, "{waits}: {consults:?}");
    }
}

#[tokio::test]
async fn the_stop_names_boost_only_where_it_was_raised() {
    for (lang, says_when) in [(Lang::En, "start"), (Lang::Tr, "Başlat")] {
        for stop in [
            None,
            Some(SpeedStop::Unmeasured),
            Some(SpeedStop::FactoryCrash),
            Some(SpeedStop::FactoryFailure),
        ] {
            let env = RealEnv::new(lang, scripted(Vec::new()));
            let hwd =
                setup_real_hwd(env.dir.path(), aituner_schema::Goal::HighestPerformance).await;
            let scene = Scene::on(env, hwd, TestMode::IdleOnly, &[REAL_PPT]).await;
            let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
            session.limit_trials_stopped = true;
            session.speed.stop = stop;
            scene.save(&session);
            let h = scene.spawn();
            pass_time(&h, HOUR).await;
            let text = h.status.borrow().last_explain.clone().unwrap();
            h.close().await;
            assert!(!text.to_lowercase().contains("boost"), "{stop:?}: {text}");
            assert!(text.contains(says_when), "{stop:?}: {text}");
        }
    }
}

/// Why limit trials are stopped does not hide what the model does meanwhile.
#[tokio::test]
async fn the_words_of_the_model_are_shown_beside_the_stop() {
    let words = "the cores come next";
    let answers = vec![decision_json(&[], &[], words); 500];
    let scene = stopped(EN, answers, |_| ()).await;
    let h = scene.spawn();
    wait_for(|| scene.env.consults().len() > 1).await;
    let status = h.status.borrow().clone();
    h.close().await;
    let stop = status.last_explain.unwrap();
    assert!(stop.contains("limit trials stopped"), "{stop}");
    assert_eq!(status.model_explain.as_deref(), Some(words));
}
