//! A call to the model that cannot be stored was still paid for: nothing more
//! is asked until the store takes it.

use std::time::Duration;

use aituner_brain::Clock;
use aituner_schema::TestMode;

use crate::limit_slot::*;
use crate::support::REAL_PPT;

fn refuse(scene: &Scene, tables: &[&str]) {
    let db = rusqlite::Connection::open(&scene.env.db).unwrap();
    for table in tables {
        for change in ["INSERT", "UPDATE"] {
            let name = format!("no_{change}_{table}");
            db.execute_batch(&format!(
                "CREATE TRIGGER {name} BEFORE {change} ON {table}
                 BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;"
            ))
            .unwrap();
        }
    }
}

fn accept(scene: &Scene, tables: &[&str]) {
    let db = rusqlite::Connection::open(&scene.env.db).unwrap();
    for table in tables {
        for change in ["INSERT", "UPDATE"] {
            db.execute_batch(&format!("DROP TRIGGER no_{change}_{table}"))
                .unwrap();
        }
    }
}

/// How often the provider was asked anything.
fn asked(scene: &Scene) -> usize {
    scene.env.provider.requests().len()
}

fn note(status: &aituner_schema::BrainStatus) -> Option<String> {
    let status = serde_json::to_value(status).unwrap();
    Some(status.get("history_trouble")?.as_str()?.to_owned())
}

#[tokio::test]
async fn nothing_more_is_asked_while_a_paid_call_cannot_be_stored() {
    for tables in [&["llm_calls"][..], &["llm_calls", "session"]] {
        let case = format!("{tables:?}");
        // Each answer proposes something, so that there is always a reason to
        // ask again.
        let answers = (0..500)
            .map(|n| propose(&[(REAL_PPT, 900 - n % 2)]))
            .collect();
        let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], answers).await;
        scene.bench.never_slower();
        scene.away();
        refuse(&scene, tables);
        let h = scene.spawn();
        pass_time(&h, 2 * HOUR).await;
        let status = h.status.borrow().clone();
        h.close().await;
        let paid = asked(&scene);
        assert!(paid <= 1, "{case}: {paid}");
        if paid == 1 {
            let said = note(&status).expect(&case);
            assert!(said.contains("could not be stored"), "{case}: {said}");
        }

        // Nor by a brain that starts anew.
        for _ in 0..3 {
            let h = scene.spawn();
            pass_time(&h, Duration::from_secs(900)).await;
            h.close().await;
        }
        assert!(asked(&scene) <= 1, "{case}: {}", asked(&scene));

        accept(&scene, tables);
        let h = scene.spawn();
        wait_for(|| asked(&scene) > 1).await;
        wait_for(|| note(&h.status.borrow()).is_none()).await;
        h.close().await;
        // The one that could not be stored counts with the others.
        let now = scene.env.clock.now_unix_ms();
        let stored = scene.env.store().calls_on_day(now).unwrap();
        assert_eq!(stored as usize, asked(&scene), "{case}");
    }
}
