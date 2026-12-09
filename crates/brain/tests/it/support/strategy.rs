//! A model that follows a fixed strategy, to drive the whole loop without a
//! language model.

use aituner_ai::testing::FakeProvider;
use aituner_ai::{
    AiError, CompletionRequest, ConsultContext, PlanContext, Purpose, TrialOutcome,
    extract_json_object,
};
use serde::de::DeserializeOwned;

const CORE0: &str = "cpu.co.core0";
/// How far the strategy steps from the last known good value.
const STEP: i32 = 5;

/// A model that tunes core 0 downwards in steps of five until a value fails,
/// then keeps the last good one.
///
/// - The plan has one phase for core 0, tested on core 0 under a light load
///   for two hours and talked over again after six.
/// - A consultation proposes `lkg - 5` while nothing ever failed on core 0,
///   and finishes core 0 at its last good value once something did.
/// - While monitoring it asks for nothing.
pub fn strategy_bot() -> FakeProvider {
    FakeProvider::responder(|request| match request.purpose {
        Purpose::Plan => plan_for(&context::<PlanContext>(request)),
        _ => Ok(decide(&context::<ConsultContext>(request))),
    })
}

/// The JSON block the prompt carries.
fn context<T: DeserializeOwned>(request: &CompletionRequest) -> T {
    let prompt = request.messages.last().expect("a prompt");
    let json = extract_json_object(&prompt.content, None).expect("a context in the prompt");
    serde_json::from_value(json).expect("a context of the expected kind")
}

fn plan_for(context: &PlanContext) -> Result<String, AiError> {
    let goal = serde_json::to_string(&context.goal).expect("a goal");
    let mode = serde_json::to_string(&context.test_mode).expect("a test mode");
    Ok(format!(
        r#"{{"schema":"aituner.plan/1","goal":{goal},"phases":[{{"id":"core0","knobs":["{CORE0}"],
            "test":{{"mode":{mode},"patterns":[
                {{"kind":"cpu_single_core_light","core":0,"minutes":120}}]}},
            "consult":{{"after_minutes":360}}}}]}}"#
    ))
}

fn decide(context: &ConsultContext) -> String {
    let lkg = context
        .knobs
        .iter()
        .find(|k| k.spec.id.as_str() == CORE0)
        .map_or(0, |k| k.lkg);
    let failed = context.history.iter().any(|t| {
        t.knob.as_str() == CORE0
            && !matches!(t.outcome, TrialOutcome::Passed | TrialOutcome::SteppedBack)
    });
    let body = if context.monitoring {
        r#""actions":[]"#.to_owned()
    } else if failed {
        format!(r#""actions":[],"mark_done":[{{"knob":"{CORE0}","final":{lkg}}}]"#)
    } else {
        format!(r#""actions":[{{"knob":"{CORE0}","value":{}}}]"#, lkg - STEP)
    };
    format!(r#"{{"schema":"aituner.decision/1","explain":"the strategy of the test",{body}}}"#)
}
