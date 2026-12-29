//! Consulting the model about the next step and taking up its decision.

use std::collections::BTreeMap;
use std::sync::Arc;

use aituner_ai::{
    AskFailure, BoostGate, ConsultContext, ConsultReason, DecisionReview, Gates, IdleTrialReturns,
    Known, PlanIssue, Provider, Purpose, RejectReason, Rejected, TrialOutcome, TrialRecord,
    WaitingTrialReturns, WindowBrief, WindowSummary, accepted_slowdown, ask, check_decision,
    check_plan_with_cores, consult_messages, core_count, cores_of, measured_factory,
    parse_decision,
};
use aituner_platform::PhysicalCore;
use aituner_schema::limits::{check_change, check_margin, moved_away};
use aituner_schema::{
    ConsultRule, Decision, KnobChange, KnobId, KnobState, Phase, Plan, Stage, TestMode, WaitReason,
};

use super::deaths::same_changes;
use super::model::Blocked;
use super::plan::HISTORY_LIMIT;
use super::recheck::PHASE_ID as RETEST_PHASE;
use super::slot::{
    Proposal, judge_waiting, phase_waits_in_slot, plan_keeps_waiting, to_be_tried, trial_waits,
};
use super::trial::{first_cpu, trial_phase, untestable};
use super::{
    Executor, add_reason, brake_refusal, has_urgent_reason, is_brake_reason, is_limit_trial,
    missing_phase_knobs,
};
use crate::store::{PendingTrial, Returns, Session, co_core_of};

/// Most measurement windows sent with one consultation.
const WINDOW_LIMIT: usize = 20;
/// Most windows read for that: the re-test records one for each of its pieces.
const WINDOWS_READ: usize = 1000;
/// Most consultations in a row that may end in nothing but refusals before
/// the next one waits for its time.
const MAX_REJECTED_ONLY: u32 = 3;
/// Most consultations in a row that may end in nothing but another phase,
/// reached by a revision of the plan, before the next one waits for its time.
const MAX_REVISION_ONLY: u32 = 3;

impl Executor {
    /// Asks the model. Where that cannot be done, what needs no model goes on
    /// (see [`Executor::goes_on_unasked`]).
    pub(super) async fn consult(
        &mut self,
        provider: Arc<dyn Provider>,
        asks: bool,
        candidate_active: bool,
    ) {
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return;
            }
        };
        if self.real_hardware
            && let Some(session) = &self.session
        {
            let missing = missing_phase_knobs(session, &knobs);
            let urgent = has_urgent_reason(&session.pending_reasons);
            let held = self.missing_holds_phase(&missing, &knobs);
            self.missing_knobs = missing;
            if held && !urgent {
                let blocked = Blocked::after(WaitReason::KnobNotOffered, self.cfg.hwd_retry);
                self.hold_for_model(blocked).await;
                return;
            }
        } else {
            self.missing_knobs.clear();
        }
        // Needed to judge the answer, so read before paying for one.
        let failures = match self.store.failure_points() {
            Ok(failures) => failures,
            Err(e) => {
                eprintln!("brain: {e}");
                let blocked = self.bench_blocked();
                if !self.goes_on_unasked(blocked, asks, candidate_active) {
                    self.hold_back(blocked).await;
                }
                return;
            }
        };
        let trials = match self.store.trials() {
            Ok(trials) => trials,
            Err(e) => {
                eprintln!("brain: {e}");
                let blocked = self.bench_blocked();
                if !self.goes_on_unasked(blocked, asks, candidate_active) {
                    self.hold_back(blocked).await;
                }
                return;
            }
        };
        let Some(context) = self.consult_context(knobs) else {
            return;
        };
        // A stop may have come while the knobs were read.
        if self.inbox.is_pending() {
            return;
        }
        self.publish(Stage::Consulting, None);

        let messages = consult_messages(self.cfg.lang, &context);
        // Only the reading: a value that breaks a limit is not asked again
        // but reported with the next consultation.
        let outcome = ask(
            provider.as_ref(),
            Purpose::Decision,
            messages,
            &parse_decision,
        )
        .await;
        self.record_calls(provider.name(), &outcome.calls);

        let blocked = match outcome.result {
            Ok(decision) => {
                self.take_decision(&decision, &context, &failures, &trials);
                self.publish(Stage::Consulting, None);
                return;
            }
            Err(failure) => {
                self.revert_trial_candidate().await;
                match failure {
                    AskFailure::Answer(e) => {
                        eprintln!("brain: unusable decision: {e}");
                        self.invalid_answer()
                    }
                    AskFailure::Provider(e) => self.provider_failed(&e),
                }
            }
        };
        self.model_wait = Some((blocked, self.clock.now_unix_ms()));
        if !self.goes_on_unasked(blocked, asks, candidate_active) {
            self.hold_for_model(blocked).await;
        }
    }

    /// What the model is told. `None` without a plan.
    fn consult_context(&self, knobs: Vec<KnobState>) -> Option<ConsultContext> {
        let session = self.session.as_ref()?;
        let plan = session.plan.as_ref()?;
        let phase = plan.phases.get(session.phase_index).cloned();
        let (mut allowed_knobs, done_knobs) = match &phase {
            Some(phase) => (phase.knobs.clone(), session.done_knobs.clone()),
            // Monitoring: anything the plan ever touched.
            None => {
                let mut all = Vec::new();
                for knob in plan.phases.iter().flat_map(|p| &p.knobs) {
                    if !all.contains(knob) {
                        all.push(knob.clone());
                    }
                }
                (all, Vec::new())
            }
        };
        allowed_knobs.retain(|id| knobs.iter().any(|k| &k.spec.id == id));
        let whole = u32::try_from(self.cfg.co_recheck.as_secs() / 60).unwrap_or(u32::MAX);
        let windows = self
            .store
            .windows_since(session.last_consult_ms, WINDOWS_READ)
            .map(|windows| match self.real_hardware {
                true => join_pieces(windows, whole),
                false => windows,
            });
        let history = self
            .store
            .history_for_prompt(HISTORY_LIMIT, &measured_factory(&knobs))
            .map(|history| self.name_unknown_loads(history));
        let since = match session.last_consult_ms {
            0 => 0,
            last => self.clock.now_unix_ms().saturating_sub(last) / 60_000,
        };
        Some(ConsultContext {
            goal: session.goal,
            test_mode: session.test_mode,
            cpu_cores: cores_of(self.layout_cores(), core_count(&knobs)),
            monitoring: phase.is_none(),
            phase,
            reasons: session.pending_reasons.clone(),
            knobs,
            allowed_knobs,
            done_knobs,
            windows: windows
                .unwrap_or_else(|e| {
                    eprintln!("brain: {e}");
                    Vec::new()
                })
                .iter()
                .rev()
                .take(WINDOW_LIMIT)
                .rev()
                .map(WindowBrief::from)
                .collect(),
            events: session.pending_events.clone(),
            history: history.unwrap_or_else(|e| {
                eprintln!("brain: {e}");
                Vec::new()
            }),
            rejections: session.pending_rejections.clone(),
            deferred_trial: session
                .deferred_trial
                .as_ref()
                .map(|trial| trial.changes.clone())
                .unwrap_or_default(),
            waiting_trial: session
                .load_trial
                .as_ref()
                .map(|trial| trial.changes.clone())
                .unwrap_or_default(),
            waiting_trial_max_slowdown_pct: session
                .load_trial
                .as_ref()
                .map(|trial| accepted_slowdown(session.goal, trial.max_slowdown_pct)),
            waiting_trial_not_run: session
                .load_trial
                .as_ref()
                .and_then(|trial| trial.not_run.why),
            waiting_trial_returns: session
                .load_trial
                .as_ref()
                .filter(|trial| trial.returns.tell)
                .map(|trial| returns_of(&trial.returns)),
            idle_trial_returns: session
                .trial
                .as_ref()
                // With every question that is asked beside it: the model would
                // not know otherwise that it waits.
                .filter(|trial| trial.returns.tell || self.stuck_trial() == Some(trial))
                .map(|trial| IdleTrialReturns {
                    values: trial.changes.clone(),
                    returns: returns_of(&trial.returns),
                }),
            trial_after_retest: session
                .trial
                .as_ref()
                .filter(|_| self.stuck_trial().is_none() && self.lets_retest_first())
                .filter(|_| self.retest_goes_first())
                .map(|trial| trial.changes.clone())
                .unwrap_or_default(),
            stopped: self.what_is_stopped(session),
            kept_gain: self.gain_brief(),
            minutes_since_last_consult: u32::try_from(since).unwrap_or(u32::MAX),
            real_hardware: self.real_hardware,
            deferred_idle_test: self.deferred_prompt_idle_state(),
        })
    }

    /// Takes up what passes the checks.
    fn take_decision(
        &mut self,
        decision: &Decision,
        context: &ConsultContext,
        failures: &BTreeMap<KnobId, Vec<i32>>,
        trials: &[TrialRecord],
    ) {
        let finished = self.session.as_ref().map(|s| s.done_knobs.clone());
        let finished = finished.unwrap_or_default();
        let stopped = self
            .session
            .as_ref()
            .is_some_and(|s| s.limit_trials_stopped);
        let known = (context.real_hardware && !stopped).then_some(Known {
            trials,
            goal: context.goal,
            asked: decision.max_slowdown_pct,
            waiting: &context.waiting_trial,
            allowed: &context.allowed_knobs,
            done: &finished,
        });
        let boost = BoostGate {
            test_mode: context.test_mode,
            plateau: self.session.as_ref().is_some_and(|s| s.boost_plateau),
            real_hardware: context.real_hardware,
        };
        let review = check_decision(
            decision,
            &context.knobs,
            context.goal,
            &context.allowed_knobs,
            &context.done_knobs,
            failures,
            Gates { boost, known },
        );
        let now = self.clock.now_unix_ms();
        if let Err(e) = self.store.save_decision(decision, &review, now) {
            eprintln!("brain: cannot save the decision: {e}");
        }
        let explain = Some(decision.explain.clone());
        if stopped {
            self.model_explain = explain;
        } else {
            self.last_explain = explain;
        }

        let proposed = proposed_values(&review, context);
        let mut rejected = review.rejected;
        // Refusals that are told and are no reason to ask again at once.
        let mut told = Vec::new();
        let layout_cores = self.layout_cores();
        let revision =
            decision.plan_revision.as_ref().and_then(|plan| {
                match check_plan_with_cores(
                    plan,
                    &context.knobs,
                    layout_cores,
                    context.goal,
                    context.test_mode,
                ) {
                    Ok(()) => Some(plan.clone()),
                    Err(issues) => {
                        rejected.push(Rejected::PlanRevision {
                            issues: issues.iter().map(PlanIssue::describe).collect(),
                        });
                        None
                    }
                }
            });
        let revision = revision.filter(|plan| {
            self.session.as_mut().is_none_or(|session| {
                plan_keeps_waiting(
                    session,
                    plan,
                    &proposed,
                    context,
                    known.as_ref(),
                    &mut told,
                    &mut rejected,
                )
            })
        });
        if let Some(plan) = &revision
            && let Err(e) = self.store.save_plan(plan, now)
        {
            eprintln!("brain: cannot save the plan: {e}");
        }

        let Some(session) = &mut self.session else {
            return;
        };
        session.invalid_answers = 0;
        // Before the decision is taken up: a trial it makes is told anew.
        // A question asked at once is not the one made for a held trial.
        if context.waiting_trial_not_run.is_some()
            && let Some(trial) = &mut session.load_trial
        {
            trial.not_run.told |= trial.not_run.held;
        }
        // What was told of the user's returns is told once.
        let idle_returns = context.idle_trial_returns.as_ref().map(|t| t.returns);
        let returns = [context.waiting_trial_returns, idle_returns];
        for told in returns.iter().flatten() {
            let longest = &mut session.returns_told;
            let longest = longest.entry(told.needed_minutes).or_default();
            *longest = told.longest_minutes.max(*longest);
        }
        let mut told_returns = false;
        for trial in session.trial.iter_mut().chain(&mut session.load_trial) {
            told_returns |= std::mem::take(&mut trial.returns.tell);
        }
        // One over the returns alone counts as idle whatever comes of it: only
        // a verdict shows that it led to something.
        let only_returns = told_returns
            && context.waiting_trial_not_run.is_none()
            && session.pending_reasons.iter().all(|reason| {
                matches!(
                    reason,
                    ConsultReason::Interrupted | ConsultReason::Scheduled
                )
            });
        // A consultation for no other reason than the time that leads to
        // nothing is an idle one.
        let only_scheduled = session.pending_reasons == [ConsultReason::Scheduled];
        // The quick repeat that follows a refusal.
        let only_repeating = session.pending_reasons == [ConsultReason::Rejected];
        // A knob already finished, or a plan equal to the one in force,
        // changes nothing.
        let open: Vec<KnobId> = review
            .done
            .iter()
            .filter(|mark| !session.done_knobs.contains(&mark.knob))
            .map(|mark| mark.knob.clone())
            .collect();
        let revised_the_plan = revision.as_ref().is_some_and(|new| {
            !session
                .plan
                .as_ref()
                .is_some_and(|old| same_in_effect(old, new))
        });
        let work_before = phase_work(session);
        session.pending_reasons.clear();
        session.pending_events.clear();
        session.last_consult_ms = now;
        session.next_consult_minutes = review.next_consult_minutes;

        // The runs of another plan may fit the pauses of the user: they are
        // tried before the trial counts as one that fits none again.
        if revised_the_plan && let Some(trial) = session.trial.as_mut().filter(|t| !t.limit_trial) {
            trial.returns.in_a_row = 0;
            trial.returns.longest_ms = 0;
        }

        if let Some(plan) = revision {
            session.phase_index = plan
                .phases
                .iter()
                .position(|phase| !is_finished(phase, &session.done_knobs))
                .unwrap_or(plan.phases.len());
            session.plan = Some(plan);
        }

        let lkg_of = |change: &KnobChange| {
            let state = context.knobs.iter().find(|k| k.spec.id == change.knob);
            state.map(|k| k.lkg)
        };
        let mut changes = review.accepted;
        let mut done_after = Vec::new();
        // A knob finished where it is kept is finished; one finished at
        // another value is a trial like the values proposed.
        let mut finals = Vec::new();
        let marked: Vec<KnobId> = review.done.iter().map(|m| m.knob.clone()).collect();
        for mark in review.done {
            let change = KnobChange {
                knob: mark.knob,
                value: mark.final_value,
            };
            if lkg_of(&change) == Some(change.value) {
                let waits = session
                    .load_trial
                    .as_ref()
                    .is_some_and(|t| t.changes.iter().any(|c| c.knob == change.knob));
                // The check left a knob that waits to that trial, which the
                // revision may have dropped since.
                let alone = known.map(|known| Known {
                    waiting: &[],
                    ..known
                });
                let unjudged = || {
                    let failed = failures.get(&change.knob).map_or(&[][..], Vec::as_slice);
                    never_judged(session, &change, context, failed, trials, &self.cores)
                };
                if waits {
                    told.push(trial_waits(change.knob, change.value, true));
                } else if let Some(at) = unjudged() {
                    // Stored with the refusal: the same answer is taken next.
                    session.finish_asked.push(change.clone());
                    rejected.push(Rejected::MarkDone {
                        knob: change.knob,
                        value: change.value,
                        reason: RejectReason::NeverJudged { at },
                    });
                } else if let Some(reason) =
                    alone.and_then(|known| known.finish_refusal(&context.knobs, &change.knob))
                {
                    rejected.push(Rejected::MarkDone {
                        knob: change.knob,
                        value: change.value,
                        reason,
                    });
                } else {
                    finish(session, change.knob);
                }
            } else {
                finals.push(change);
            }
        }
        // What the trial of these values could not test is refused now, with
        // its reason, by the same check the run makes before the apply.
        let all: Vec<KnobChange> = changes.iter().chain(&finals).cloned().collect();
        let slot = context.real_hardware && is_limit_trial(&all, &context.knobs);
        let untried: Vec<KnobChange> = session
            .plan
            .as_ref()
            .and_then(|plan| {
                Some(untestable(
                    trial_phase(plan, session.phase_index, &all, slot)?,
                    plan.phases.get(session.phase_index).is_none(),
                    session.test_mode,
                    &all,
                    &context.knobs,
                    &self.cores,
                    self.use_meter.has_source(),
                ))
            })
            .unwrap_or_default()
            .into_iter()
            .map(|(change, reason)| {
                let refused = change.clone();
                let told = if finals.contains(&change) {
                    Rejected::MarkDone {
                        knob: change.knob,
                        value: change.value,
                        reason,
                    }
                } else {
                    Rejected::Action {
                        knob: change.knob,
                        value: change.value,
                        reason,
                    }
                };
                rejected.push(told);
                refused
            })
            .collect();
        changes.retain(|c| !untried.contains(c));
        for change in finals {
            if !untried.contains(&change) {
                done_after.push(change.knob.clone());
                changes.push(change);
            }
        }
        // Apply the same brake rules used before apply so stopped limit trials
        // and stopped `gpu.power_limit_w` raises are refused immediately.
        let braked: Vec<KnobChange> =
            brake_refusal(session, context.real_hardware, &changes, &context.knobs)
                .into_iter()
                .map(|(change, reason)| {
                    let is_done = done_after.contains(&change.knob);
                    let told = if is_done {
                        Rejected::MarkDone {
                            knob: change.knob.clone(),
                            value: change.value,
                            reason,
                        }
                    } else {
                        Rejected::Action {
                            knob: change.knob.clone(),
                            value: change.value,
                            reason,
                        }
                    };
                    rejected.push(told);
                    change
                })
                .collect();
        changes.retain(|c| !braked.contains(c));
        done_after.retain(|k| !braked.iter().any(|c| &c.knob == k));
        // What is kept already has nothing to try, unless it is to be learnt
        // what it costs: a trial of it would pass and have the model asked
        // again at once, for ever.
        // Naming them is still a decision about a trial that was put off.
        let (tried, stayed_values) = to_be_tried(changes, &context.knobs, known.as_ref());
        changes = tried;
        told.extend(judge_waiting(
            session,
            Proposal {
                changes: &mut changes,
                done_after: &mut done_after,
                kept: &stayed_values,
                knobs: &context.knobs,
                max_slowdown_pct: decision.max_slowdown_pct,
            },
        ));
        let stayed: Vec<KnobId> = stayed_values.into_iter().map(|c| c.knob).collect();
        // A trial that was put off stays until the model decides otherwise:
        // by proposing a trial (also by finishing a knob at a value that is
        // not kept yet), finishing its knob or revising the plan. A session
        // never holds a pending and a deferred trial at once.
        let deferred_decided = session.deferred_trial.as_ref().is_some_and(|deferred| {
            let named = |knob: &KnobId| deferred.changes.iter().any(|c| &c.knob == knob);
            !changes.is_empty() || marked.iter().chain(&stayed).any(named) || revised_the_plan
        });
        if deferred_decided {
            session.deferred_trial = None;
            // The test that was asked for was of that trial.
            self.test_now = false;
        }
        // The use that was told is spent: the next consultation needs its own.
        // Keep per-core progress when a deferred trial stays in place.
        if session.deferred_trial.is_some() {
            self.use_meter.forget_whole();
        } else {
            self.use_meter.forget();
        }
        // What waits beside the pending trial goes where this decided about
        // one of its knobs.
        let finished = marked.iter().filter(|k| session.done_knobs.contains(k));
        let decided: Vec<KnobId> = changes
            .iter()
            .map(|c| &c.knob)
            .chain(&stayed)
            .chain(finished)
            .cloned()
            .collect();
        let before: Vec<PendingTrial> = session
            .trial
            .iter()
            .chain(&session.held_trials)
            .filter(|t| !t.limit_trial)
            .cloned()
            .collect();
        told.extend(self.drop_decided_trials(&decided, revised_the_plan, &changes));
        let parked = self.trial_is_parked();
        let Some(session) = &mut self.session else {
            return;
        };
        let made_trial = !changes.is_empty();
        // What only waits for the user to be away is no progress yet.
        let limit_trial = context.real_hardware && is_limit_trial(&changes, &context.knobs);
        let made_other = made_trial && !limit_trial;
        // Nor is a finish that was refused.
        let finished_a_knob = open.iter().any(|knob| {
            session.done_knobs.contains(knob) || made_other && done_after.contains(knob)
        });
        if made_trial {
            // The same values once more go on with what they have shown.
            let same = |t: &&PendingTrial| same_changes(&t.changes, &changes);
            let mut shown = before.iter().filter(same);
            let shown = shown
                .next()
                .map(|t| (t.progress.clone(), t.returns.clone()));
            let (progress, returns) = shown.unwrap_or_default();
            let base = changes
                .iter()
                .filter_map(|c| Some((c.knob.clone(), lkg_of(c)?)))
                .collect();
            let trial = PendingTrial {
                changes,
                done_after,
                base,
                interruptions: 0,
                applied_ms: None,
                applied_boot: None,
                candidate_id: None,
                apply_unconfirmed: false,
                lacking_cores: None,
                lacking_whole: None,
                idle_test: false,
                limit_trial,
                limit_kept: Vec::new(),
                limit_factory: BTreeMap::new(),
                max_slowdown_pct: decision.max_slowdown_pct,
                retests_co: false,
                broken_attempts: 0,
                not_run: Default::default(),
                progress,
                returns,
                attempt: None,
            };
            // A limit trial on real hardware waits for the program's loads.
            if limit_trial {
                session.load_trial = Some(trial);
                session.speed.unclear = 0;
                session.speed.tell_unmeasured = false;
            } else if let Some(parked) = session.trial.replace(trial) {
                // A trial that waits for a knob is kept.
                session.held_trials.push(parked);
            }
        }

        advance_phase(session);
        self.missing_knobs = if self.real_hardware {
            missing_phase_knobs(session, &context.knobs)
        } else {
            Vec::new()
        };
        // Another phase is one whose work differs, also when a revision put
        // it where the session stands. A phase that only has another name or
        // other words is the same phase.
        let moved = phase_work(session) != work_before;
        // Nothing but another plan: a model that does only that is not asked
        // again at once for ever.
        let only_revised = revised_the_plan && !made_other && !finished_a_knob;
        session.revision_only_consults = if only_revised {
            session.revision_only_consults.saturating_add(1)
        } else {
            0
        };
        // Once it happened too often in a row, the next consultation waits
        // for its time, and the ones after it count as idle.
        let waits = only_revised && session.revision_only_consults >= MAX_REVISION_ONLY;
        // Other tests for the waiting limit trial are what it is run with: they
        // leave nothing to ask about before its verdict.
        // So do they for another trial, which is run before anybody is asked.
        let runs_next = session.trial.is_some() && (made_trial || !parked);
        let settled =
            only_revised && phase_waits_in_slot(session) || context.real_hardware && runs_next;
        if moved && !waits && !settled {
            add_reason(&mut session.pending_reasons, ConsultReason::PhaseStart);
        }
        let refused = !rejected.is_empty();
        // A refusal alone does not make a consultation worth more: the model
        // that keeps proposing what is refused is asked less often too. Nor
        // does a trial: until it is judged it has taught nothing. However it
        // ends without being tried (refused before it is applied, put off,
        // left untested), the consultation that made it has led to nothing.
        // Its verdict ends the count, and so does, as always, a consultation
        // for any reason but the time (an error, an interruption, an event).
        let nothing_came_of_it =
            !finished_a_knob && (!moved || waits) && (!revised_the_plan || waits);
        session.idle_consults = if only_returns || (only_scheduled && nothing_came_of_it) {
            session.idle_consults.saturating_add(1)
        } else if only_repeating && nothing_came_of_it {
            // The quick repeats do not add to the count, nor end it.
            session.idle_consults
        } else {
            0
        };
        let only_braked = refused
            && rejected.iter().all(|r| {
                matches!(
                    r,
                    Rejected::Action { reason, .. } | Rejected::MarkDone { reason, .. }
                        if is_brake_reason(reason)
                )
            });
        session.pending_rejections = rejected;
        session.pending_rejections.extend(told);
        // With a trial it is the daemon's answer to it that counts.
        if !made_trial {
            if !refused {
                session.rejected_only_consults = 0;
            } else if !moved && !only_braked {
                count_rejected(session);
            }
        }
        self.forget_quiet_tries();
    }
}

/// The step below the kept value of `end` that was tried and that nothing was
/// learnt of, where the model finishes this curve-optimizer knob: the runs
/// were cut each time, or the value was not used enough. `None` where it was
/// told so already, or where such a step could not be tried again.
fn never_judged(
    session: &Session,
    end: &KnobChange,
    context: &ConsultContext,
    failed_at: &[i32],
    trials: &[TrialRecord],
    cores: &[PhysicalCore],
) -> Option<i32> {
    let core = co_core_of(&end.knob)?;
    // In ordinary use no core is moved away from stability on real hardware.
    let tests = context.real_hardware && context.test_mode == TestMode::IdleOnly;
    if !tests || first_cpu(cores, core).is_none() || session.finish_asked.contains(end) {
        return None;
    }
    let state = context.knobs.iter().find(|k| k.spec.id == end.knob)?;
    let spec = &state.spec;
    let (factory, lkg) = (state.factory, state.lkg);
    let held = |value: i32| {
        let mut held = session.load_deaths.iter().filter(|d| d.held);
        let is = |c: &KnobChange| c.knob == end.knob && c.value == value;
        held.any(|d| d.changes.iter().any(is))
    };
    let allowed = |value: i32| {
        moved_away(spec, lkg, value)
            && check_change(spec, factory, lkg, lkg, Some(context.goal), value).is_ok()
            && check_margin(spec, factory, value, failed_at).is_ok()
            && !held(value)
    };
    let its = || trials.iter().filter(|t| t.knob == end.knob);
    let unjudged = |value: i32| {
        its().filter(|t| t.value == value).all(|t| {
            matches!(
                t.outcome,
                TrialOutcome::Interrupted | TrialOutcome::Untested
            )
        })
    };
    let tried = its().map(|t| t.value);
    tried
        .filter(|&value| allowed(value) && unjudged(value))
        .min_by_key(|value| value.abs_diff(lkg))
}

/// The values the decision asks to have tried, as far as its checks passed
/// them: what it proposes, and what it finishes at a value that is not kept.
fn proposed_values(review: &DecisionReview, context: &ConsultContext) -> Vec<KnobChange> {
    let kept = |c: &KnobChange| {
        context
            .knobs
            .iter()
            .any(|k| k.spec.id == c.knob && k.lkg == c.value)
    };
    let finals = review.done.iter().map(|m| KnobChange {
        knob: m.knob.clone(),
        value: m.final_value,
    });
    let finals = finals.filter(|c| !kept(c));
    review.accepted.iter().cloned().chain(finals).collect()
}

/// Makes one window of the clean pieces of each load of the re-test, in the
/// place of the last one: the pieces are the program's own affair, and would
/// leave no room for the runs of the plan. Only pieces that follow each other
/// belong to one test, and no more of them than the `whole` minutes it has.
fn join_pieces(windows: Vec<WindowSummary>, whole: u32) -> Vec<WindowSummary> {
    let is_piece = |w: &WindowSummary| {
        w.phase_id == RETEST_PHASE
            && w.load
            && w.mismatches == 0
            && !w.load_crashed
            && w.kernel_errors.is_empty()
    };
    let mut joined: Vec<WindowSummary> = Vec::new();
    // From the newest one, so that the last test is the one told whole.
    for window in windows.into_iter().rev() {
        let next = joined.iter_mut().rfind(|w| w.load).filter(|next| {
            is_piece(next)
                && is_piece(&window)
                && next.pattern == window.pattern
                && next.cpu == window.cpu
                && next.minutes.saturating_add(window.minutes) <= whole
        });
        let Some(next) = next else {
            joined.push(window);
            continue;
        };
        next.minutes += window.minutes;
        for metric in &mut next.metrics {
            // The extremes of all pieces; the rest is of the last one.
            if let Some(old) = window.metrics.iter().find(|m| m.metric == metric.metric) {
                metric.min = metric.min.min(old.min);
                metric.max = metric.max.max(old.max);
            }
        }
    }
    joined.reverse();
    joined
}

fn returns_of(returns: &Returns) -> WaitingTrialReturns {
    WaitingTrialReturns {
        in_a_row: returns.in_a_row,
        longest_minutes: returns.longest_minutes(),
        needed_minutes: returns.needed_minutes(),
    }
}

/// Counts a round that ended in a refusal and asks again at once, unless
/// that happened too often in a row.
pub(super) fn count_rejected(session: &mut Session) {
    session.rejected_only_consults = session.rejected_only_consults.saturating_add(1);
    if session.rejected_only_consults < MAX_REJECTED_ONLY {
        add_reason(&mut session.pending_reasons, ConsultReason::Rejected);
    }
}

/// Whether two plans do the same: they differ at most in the names of the
/// phases and in the free text that the model writes for the user.
fn same_in_effect(a: &Plan, b: &Plan) -> bool {
    let unworded = |plan: &Plan| {
        let mut plan = plan.clone();
        plan.rationale.clear();
        for phase in &mut plan.phases {
            *phase = work_of(phase);
        }
        plan
    };
    unworded(a) == unworded(b)
}

/// `phase` without what does not change the work: its name and the words
/// the model writes for the user about it.
fn work_of(phase: &Phase) -> Phase {
    let mut work = phase.clone();
    work.id.clear();
    work.strategy.clear();
    work.success.clear();
    work
}

/// What the current phase does: the knobs it works on and how it tests
/// them. Neither its name, nor its words, nor when the model wants to be
/// asked again make it another phase. `None` while monitoring.
fn phase_work(session: &Session) -> Option<Phase> {
    let phase = session.plan.as_ref()?.phases.get(session.phase_index)?;
    let mut work = work_of(phase);
    work.consult = ConsultRule::default();
    work.watch_logs.clear();
    Some(work)
}

pub(super) fn finish(session: &mut Session, knob: KnobId) {
    if !session.done_knobs.contains(&knob) {
        session.done_knobs.push(knob);
        session.idle_consults = 0;
    }
}

fn is_finished(phase: &Phase, done: &[KnobId]) -> bool {
    phase.knobs.iter().all(|knob| done.contains(knob))
}

/// Moves past every phase whose knobs are all finished. Past the last one
/// the plan is only monitored.
fn advance_phase(session: &mut Session) {
    let Some(plan) = &session.plan else {
        return;
    };
    while plan
        .phases
        .get(session.phase_index)
        .is_some_and(|phase| is_finished(phase, &session.done_knobs))
    {
        session.phase_index += 1;
    }
}

#[cfg(test)]
mod tests {
    use aituner_ai::MetricSummary;
    use aituner_schema::PatternKind;

    use super::*;

    /// A window of `minutes` with a load on `cpu`, during which the
    /// temperature was `temp` at most.
    fn window(phase: &str, cpu: u32, minutes: u32, temp: f64) -> WindowSummary {
        WindowSummary {
            phase_id: phase.into(),
            pattern: PatternKind::CpuSingleCoreLight,
            cpu: Some(cpu),
            minutes,
            load: true,
            busy_minutes: None,
            core_busy_minutes: Vec::new(),
            metrics: vec![MetricSummary {
                metric: "cpu.temp_c".parse().unwrap(),
                min: temp - 20.0,
                avg: temp - 10.0,
                max: temp,
                p95: temp,
            }],
            iterations_per_s: 1.0,
            mismatches: 0,
            load_crashed: false,
            kernel_errors: Vec::new(),
        }
    }

    /// The phase, the CPU, the minutes and the highest temperature of each.
    fn told(windows: Vec<WindowSummary>) -> Vec<(String, u32, u32, f64)> {
        let joined = join_pieces(windows, 3).into_iter();
        joined
            .map(|w| (w.phase_id, w.cpu.unwrap(), w.minutes, w.metrics[0].max))
            .collect()
    }

    fn piece(cpu: u32, temp: f64) -> WindowSummary {
        window(RETEST_PHASE, cpu, 1, temp)
    }

    #[test]
    fn the_pieces_of_a_load_are_told_as_one_window() {
        let mut used = window("p1", 0, 5, 40.0);
        used.load = false;
        let windows = vec![
            window("p1", 0, 2, 60.0),
            piece(0, 70.0),
            // The computer in use between two pauses.
            used,
            piece(0, 80.0),
            piece(0, 75.0),
            piece(1, 71.0),
        ];
        let pieces = |cpu, minutes, temp| (RETEST_PHASE.to_owned(), cpu, minutes, temp);
        assert_eq!(
            told(windows),
            [
                ("p1".to_owned(), 0, 2, 60.0),
                ("p1".to_owned(), 0, 5, 40.0),
                pieces(0, 3, 80.0),
                pieces(1, 1, 71.0),
            ]
        );
    }

    #[test]
    fn a_piece_whose_load_crashed_is_told_on_its_own() {
        let crashed = WindowSummary {
            load_crashed: true,
            ..piece(0, 80.0)
        };
        let joined = join_pieces(vec![piece(0, 70.0), crashed.clone(), piece(0, 75.0)], 3);
        assert_eq!(joined, [piece(0, 70.0), crashed, piece(0, 75.0)]);
    }

    #[test]
    fn the_pieces_of_two_retests_are_not_told_as_one() {
        let pieces = |cpu, minutes, temp| (RETEST_PHASE.to_owned(), cpu, minutes, temp);
        // The second one began after the first piece of the first one.
        let temps = [90.0, 70.0, 71.0, 72.0];
        assert_eq!(
            told(temps.map(|t| piece(0, t)).to_vec()),
            [pieces(0, 1, 90.0), pieces(0, 3, 72.0)]
        );
        // Another load was tested since, or the trial had other runs.
        for between in [piece(1, 60.0), window("p1", 0, 1, 60.0)] {
            let windows = vec![piece(0, 90.0), between, piece(0, 70.0)];
            let all = told(windows);
            assert_eq!(all[0], pieces(0, 1, 90.0));
            assert_eq!(all[2], pieces(0, 1, 70.0));
        }
    }
}
