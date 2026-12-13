use super::{
    AutoDispatchSettings, AutoDispatchState, DispatchContext, DispatchDecision, DispatchOutcome,
    DispatchOutcomeStatus, DispatchSubmission, DispatcherMessageMeta, NativeAgent,
    NativeAgentConnection, Session, Thread, UserMessageAuthor,
    thread::DispatchSource,
    tools::ask_user_tool::{build_schema, string_field},
};
use crate::thread::DispatchPause;
use acp_thread::{AcpThread, AgentThreadEntry, ClientUserMessageId, ElicitationEntryId};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext, AsyncApp, Context, Entity, Task, WeakEntity};
use std::rc::Rc;
use util::ResultExt;
use uuid::Uuid;

const MAX_REPLY_BYTES: usize = 16 * 1024;
const DEFAULT_PROMPT: &str = include_str!("prompts/default_dispatch_prompt.txt");

/// The prompt shown as the dispatch session's first user message. A blank
/// custom brief falls back to the bundled prompt, and both paths are trimmed
/// so the bubble never renders a trailing blank line.
fn dispatch_prompt(brief: &str) -> &str {
    match brief.trim() {
        "" => DEFAULT_PROMPT.trim(),
        prompt => prompt,
    }
}
const ANSWER_SCOPE: &str = "Original Dispatch Agent questions and developer answers (JSON lines). Each answer applies only to its source question and step. Prior steps and earlier tasks are historical constraints only, never permission to act again. Preserve restrictions; never reuse one-time approval or infer general or tool permissions.";
// Appendices produced by the replaced automatic review feature carried a shorter
// scope line. Keep accepting them so saved threads can still hand off.
const LEGACY_ANSWER_SCOPE: &str = "Original Dispatch Agent questions and developer answers (JSON lines). Each answer applies only to its source question and step. Preserve restrictions; never reuse one-time approval or infer general or tool permissions.";

#[derive(Default)]
pub(super) struct DispatchRuntime {
    pub(super) state: AutoDispatchState,
    target: Option<Target>,
    task: Option<Task<()>>,
    question: Option<ElicitationEntryId>,
}

// Only a natural completion creates a target. A retry of the same message gets
// a new card; Resume replaces just the attempt, never the card or the capacity
// that paused it.
struct Target {
    card: DispatchOutcome,
    source: Option<Rc<DispatchSource>>,
    paused_budget: Option<crate::thread::DispatchBudget>,
    pending_instruction: Option<String>,
}

impl DispatchRuntime {
    pub(super) fn from_settings(settings: AutoDispatchSettings) -> Self {
        Self {
            state: AutoDispatchState::from_settings(&settings),
            ..Self::default()
        }
    }

    fn toggle(&mut self) {
        self.state.enabled = !self.state.enabled;
    }

    fn begin_round(&mut self) -> bool {
        self.state.has_turn = false;
        if !self.state.enabled {
            return false;
        }
        self.state.round = self.state.round.saturating_add(1);
        true
    }

    fn active(&self, meta: &DispatcherMessageMeta) -> Option<&Target> {
        self.target.as_ref().filter(|target| {
            self.state.busy
                && target.card.dispatch_id == meta.dispatch_id
                && target.card.dispatch_session_id == meta.dispatch_session_id
                && target.card.round == meta.round
                && self.state.round == meta.round
        })
    }

    fn ready_to_accept(&self, meta: &DispatcherMessageMeta) -> bool {
        self.active(meta).is_some_and(|target| {
            !self.state.waiting_for_user
                && target.card.status == DispatchOutcomeStatus::Dispatching
                && target.card.decision == Some(DispatchDecision::Continue)
                && target.card.next_prompt.is_some()
        })
    }

    fn invalidate(&mut self) -> Option<Task<()>> {
        self.state.busy = false;
        self.state.waiting_for_user = false;
        self.task.take()
    }
}

impl Target {
    fn check_main(&self, session: &Session, cx: &App) -> Result<Entity<AcpThread>> {
        let main = session
            .acp_thread
            .upgrade()
            .context("Main session closed")?;
        let conversation = main.read(cx);
        let latest = conversation
            .entries()
            .iter()
            .rev()
            .find_map(|entry| match entry {
                AgentThreadEntry::UserMessage(message) => Some(message),
                _ => None,
            });
        ensure!(
            !conversation.is_switching_conversation_branch()
                && !conversation.is_restoring_conversation_tree()
                && !conversation.is_observation_closed()
                && !session.developer_input_pending(conversation, cx)
                && self.card.node_id
                    == Some(conversation.conversation_tree().active_node().as_u64())
                && latest.is_some_and(|message| {
                    !message.is_optimistic
                        && message.client_id.as_ref() == Some(&self.card.user_message_id)
                })
                && session.thread.read(cx).last_user_message_id().as_ref()
                    == Some(&self.card.user_message_id),
            "The main conversation changed. Wait for a new completed turn."
        );
        Ok(main)
    }
}

impl Session {
    pub(super) fn can_resume_dispatch(&self, cx: &App) -> bool {
        let Some(target) = &self.dispatch.target else {
            return false;
        };
        !self.dispatch.state.busy
            && target.source.is_some()
            && target.card.can_resume_dispatch()
            && target.card.round == self.dispatch.state.round
            && target.paused_budget.as_ref().is_none_or(|budget| {
                self.thread
                    .read(cx)
                    .dispatch_budget(&self.dispatch.state.brief, cx)
                    .is_some_and(|current| &current != budget)
            })
    }

    fn save_dispatch_settings(&self, cx: &mut Context<NativeAgent>) {
        let settings = self.dispatch.state.settings();
        self.thread.update(cx, |thread, cx| {
            thread.set_auto_dispatch_settings(settings, cx)
        });
        cx.notify();
    }

    fn publish_dispatch(&self, cx: &mut Context<NativeAgent>) {
        if let Some(target) = &self.dispatch.target {
            self.thread.update(cx, |thread, cx| {
                thread.push_dispatch_outcome(target.card.clone(), cx);
            });
            cx.notify();
        }
    }

    fn finish_dispatch(&mut self, resumable: bool, cx: &mut Context<NativeAgent>) {
        // Acceptance runs inside the receipt awaited by this task. Dropping the
        // task here could cancel the receipt after native history was written.
        if let Some(task) = self.dispatch.invalidate() {
            task.detach();
        }
        self.dispatch.question = None;
        self.publish_dispatch(cx);
        if !resumable
            || self
                .dispatch
                .target
                .as_ref()
                .is_none_or(|target| target.source.is_none())
        {
            self.dispatch.target = None;
        }
        // Keep a budget-paused target so a subsequent settings change can unlock it.
        self.dispatch.state.has_turn = self.can_resume_dispatch(cx);
        self.save_dispatch_settings(cx);
    }

    fn pause_dispatch(&mut self, summary: String, failed: bool, cx: &mut Context<NativeAgent>) {
        if let Some(target) = &mut self.dispatch.target {
            let card = &mut target.card;
            card.summary = summary;
            card.failed = failed;
            card.status = if failed {
                DispatchOutcomeStatus::Final
            } else {
                DispatchOutcomeStatus::Paused
            };
            card.decision = None;
            card.next_prompt = None;
            target.pending_instruction = None;
        }
        self.finish_dispatch(true, cx);
    }
}

impl NativeAgent {
    pub fn auto_dispatch_state(&self, session_id: &acp_v2::SessionId) -> Option<AutoDispatchState> {
        Some(self.sessions.get(session_id)?.dispatch.state.clone())
    }

    pub fn toggle_auto_dispatch(
        &mut self,
        session_id: &acp_v2::SessionId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let session = self
            .sessions
            .get_mut(session_id)
            .context("Native session not found")?;
        let thread = session.thread.read(cx);
        ensure!(
            !thread.is_dispatch() && !thread.is_subagent(),
            "Expected a main session"
        );
        session.dispatch.toggle();
        session.save_dispatch_settings(cx);
        Ok(())
    }

    pub fn update_auto_dispatch_brief(
        &mut self,
        session_id: &acp_v2::SessionId,
        brief: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.dispatch.state.brief = brief;
            if !session.dispatch.state.busy {
                session.dispatch.state.has_turn = session.can_resume_dispatch(cx);
            }
            session.save_dispatch_settings(cx);
        }
    }

    pub fn reset_auto_dispatch(&mut self, session_id: &acp_v2::SessionId, cx: &mut Context<Self>) {
        self.cancel_active_dispatch(session_id, cx);
    }

    pub fn cancel_active_dispatch(
        &mut self,
        session_id: &acp_v2::SessionId,
        cx: &mut Context<Self>,
    ) {
        self.interrupt_dispatch(session_id, false, cx);
    }

    pub fn stop_dispatch(
        &mut self,
        session_id: &acp_v2::SessionId,
        dispatch_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let session = self
            .sessions
            .get(session_id)
            .context("Native session not found")?;
        ensure!(
            session.dispatch.state.busy
                && session
                    .dispatch
                    .target
                    .as_ref()
                    .is_some_and(|target| target.card.dispatch_id == dispatch_id),
            "This dispatch is no longer active"
        );
        self.interrupt_dispatch(session_id, true, cx);
        Ok(())
    }

    fn interrupt_dispatch(
        &mut self,
        session_id: &acp_v2::SessionId,
        stopped: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        let runtime = &mut session.dispatch;
        let was_busy = runtime.state.busy;
        let task = runtime.invalidate();
        runtime.state.has_turn = false;
        let question = runtime.question.take();
        let mut attempt_id = None;
        if let Some(mut target) = runtime.target.take() {
            attempt_id = Some(target.card.dispatch_session_id.clone());
            if was_busy {
                target.pending_instruction = None;
                target.card.status = DispatchOutcomeStatus::Interrupted;
                target.card.decision = None;
                target.card.next_prompt = None;
                target.card.summary = if stopped {
                    "Dispatch stopped. Resume to generate a new Dispatch Brief.".into()
                } else {
                    "The main conversation changed. Wait for a new completed turn.".into()
                };
                session.thread.update(cx, |thread, cx| {
                    thread.push_dispatch_outcome(target.card.clone(), cx)
                });
            }
            if stopped && target.source.is_some() {
                runtime.state.has_turn = true;
                runtime.target = Some(target);
            }
        }
        if let Some(id) = question
            && let Some(main) = session.acp_thread.upgrade()
        {
            // Cancellation can originate inside AcpThread::cancel. Close only
            // this form after the current entity update has unwound.
            cx.spawn(async move |_, cx| {
                main.update(cx, |thread, cx| thread.cancel_elicitation(&id, cx));
            })
            .detach();
        }
        drop(task);
        if was_busy && let Some(attempt_id) = attempt_id {
            self.cancel_session(&attempt_id);
        }
        cx.notify();
    }

    pub fn resume_dispatch(
        &mut self,
        session_id: &acp_v2::SessionId,
        dispatch_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let session = self
            .sessions
            .get(session_id)
            .context("Native session not found")?;
        session.ensure_dispatch_idle(cx)?;
        let target = session
            .dispatch
            .target
            .as_ref()
            .context("Wait for a new completed main turn")?;
        ensure!(
            !session.dispatch.state.busy
                && target.card.dispatch_id == dispatch_id
                && target.card.can_resume_dispatch(),
            "Only the latest interrupted or failed dispatch can be resumed"
        );
        let main = target.check_main(session, cx)?;
        ensure!(
            !main.read(cx).is_compacting() && !main.read(cx).has_unsettled_submissions(),
            "Wait for the main conversation to settle"
        );
        ensure!(
            target.source.is_some(),
            "No Dispatch Brief input. Wait for a new completed main turn."
        );
        ensure!(
            session.can_resume_dispatch(cx),
            "Check the latest target and adjust the model budget or dispatch prompt before resuming"
        );
        let card = &target.card;
        let context = DispatchContext {
            parent_session_id: session_id.clone(),
            dispatched_user_message_id: card.user_message_id.clone(),
            branch_id: card.node_id.context("Missing dispatch branch")?,
            round: card.round,
            profile_id: card.profile_id.clone(),
        };
        let dispatch_id = target.card.dispatch_id.clone();
        let source = target.source.clone();
        self.launch_dispatch(context, dispatch_id, source, cx);
        Ok(())
    }

    pub(super) fn on_dispatchable_turn_completed(
        &mut self,
        session_id: &acp_v2::SessionId,
        user_message_id: ClientUserMessageId,
        source: Option<Rc<DispatchSource>>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        let Some(main) = session.acp_thread.upgrade() else {
            return;
        };
        let thread = session.thread.read(cx);
        if thread.is_dispatch()
            || thread.is_subagent()
            || session.developer_input_pending(main.read(cx), cx)
            || main.read(cx).is_switching_conversation_branch()
            || main.read(cx).is_restoring_conversation_tree()
            || main.read(cx).is_observation_closed()
            || thread.last_user_message_id().as_ref() != Some(&user_message_id)
        {
            return;
        }
        self.cancel_active_dispatch(session_id, cx);
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        let runtime = &mut session.dispatch;
        if !runtime.begin_round() {
            session.save_dispatch_settings(cx);
            return;
        }
        let context = DispatchContext {
            parent_session_id: session_id.clone(),
            dispatched_user_message_id: user_message_id,
            branch_id: main.read(cx).conversation_tree().active_node().as_u64(),
            round: runtime.state.round,
            profile_id: runtime.state.profile_id.clone(),
        };
        let dispatch_id = Uuid::new_v4().to_string();
        self.launch_dispatch(context, dispatch_id, source, cx);
    }

    fn launch_dispatch(
        &mut self,
        context: DispatchContext,
        dispatch_id: String,
        source: Option<Rc<DispatchSource>>,
        cx: &mut Context<Self>,
    ) {
        let parent = context.parent_session_id.clone();
        let Some(session) = self.sessions.get(&parent) else {
            return;
        };
        let project_id = session.project_id;
        let thread = cx.new(|cx| {
            Thread::new_dispatch(
                &session.thread,
                context.clone(),
                context.profile_id.clone(),
                cx,
            )
        });
        let model = thread
            .read(cx)
            .model()
            .map(|model| model.name().0.to_string());
        let conversation = self.register_session(thread.clone(), project_id, cx);
        let meta = DispatcherMessageMeta {
            dispatch_id,
            dispatch_session_id: thread.read(cx).id().clone(),
            round: context.round,
        };
        let mut card = DispatchOutcome::dispatching(
            meta.dispatch_id.clone(),
            meta.dispatch_session_id.clone(),
            &context,
            model,
        );
        card.summary = "Generating the Dispatch Brief…".into();
        let Some(session) = self.sessions.get_mut(&parent) else {
            return;
        };
        let runtime = &mut session.dispatch;
        if let Some(previous) = runtime.target.take()
            && previous.card.answer.is_some()
        {
            card.question = previous.card.question;
            card.options = previous.card.options;
            card.answer = previous.card.answer;
        }
        runtime.target = Some(Target {
            card,
            source: source.clone(),
            paused_budget: None,
            pending_instruction: None,
        });
        runtime.state.has_turn = true;
        runtime.state.busy = true;
        let prompt = dispatch_prompt(&runtime.state.brief).to_owned();
        let budget = thread.read(cx).dispatch_budget(&runtime.state.brief, cx);
        runtime.task = Some(cx.spawn(async move |agent, cx| {
            let attempt = Attempt {
                agent,
                parent,
                meta,
            };
            if let Err(error) = attempt.run(source, thread, conversation, prompt, cx).await {
                attempt
                    .agent
                    .update(cx, |agent, cx| {
                        let Some(session) = agent.sessions.get_mut(&attempt.parent) else {
                            return;
                        };
                        let Some(target) = session.dispatch.active(&attempt.meta) else {
                            return;
                        };
                        if target.check_main(session, cx).is_err() {
                            agent.cancel_active_dispatch(&attempt.parent, cx);
                            return;
                        }
                        if let Some(pause) = error.downcast_ref::<DispatchPause>() {
                            if let Some(target) = &mut session.dispatch.target {
                                if pause.requires_new_turn() || budget.is_none() {
                                    target.source = None;
                                } else {
                                    target.paused_budget = budget;
                                }
                            }
                            session.pause_dispatch(format!("{error:#}"), false, cx);
                        } else {
                            session.pause_dispatch(format!("{error:#}"), true, cx);
                        }
                    })
                    .log_err();
            }
        }));
        session.publish_dispatch(cx);
    }

    pub(super) fn check_dispatch_acceptance(
        &self,
        session_id: &acp_v2::SessionId,
        meta: &DispatcherMessageMeta,
        cx: &App,
    ) -> Result<()> {
        let session = self
            .sessions
            .get(session_id)
            .context("Native session not found")?;
        let runtime = &session.dispatch;
        ensure!(
            runtime.ready_to_accept(meta),
            "No pending Dispatch Instruction for this attempt"
        );
        let target = runtime.active(meta).context("Dispatch expired")?;
        let main = target.check_main(session, cx)?;
        dispatch_evidence(session.thread.read(cx), main.read(cx), &target.card)?;
        Ok(())
    }

    pub(super) fn check_dispatch_content(
        &self,
        session_id: &acp_v2::SessionId,
        meta: &DispatcherMessageMeta,
        content: &[acp_v2::ContentBlock],
    ) -> Result<()> {
        let expected = self
            .sessions
            .get(session_id)
            .and_then(|session| session.dispatch.active(meta))
            .and_then(|target| target.pending_instruction.as_deref())
            .context("No instruction pending for this attempt")?;
        ensure!(
            matches!(content, [acp_v2::ContentBlock::Text(text)] if text.text == expected),
            "Dispatch Instruction changed before acceptance"
        );
        Ok(())
    }

    pub(super) fn accept_dispatch(
        &mut self,
        session_id: &acp_v2::SessionId,
        meta: &DispatcherMessageMeta,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        // The latest native message is now the instruction, not the old target.
        if session.dispatch.ready_to_accept(meta)
            && let Some(target) = &mut session.dispatch.target
        {
            target.card.status = DispatchOutcomeStatus::Final;
            session.finish_dispatch(false, cx);
        }
    }
}

struct Attempt {
    agent: WeakEntity<NativeAgent>,
    parent: acp_v2::SessionId,
    meta: DispatcherMessageMeta,
}

impl Attempt {
    fn update<R>(
        &self,
        cx: &mut AsyncApp,
        update: impl FnOnce(&mut Session, Entity<AcpThread>, &mut Context<NativeAgent>) -> Result<R>,
    ) -> Result<R> {
        self.agent.update(cx, |agent, cx| {
            let session = agent
                .sessions
                .get_mut(&self.parent)
                .context("Main session closed")?;
            let target = session
                .dispatch
                .active(&self.meta)
                .context("Dispatch expired")?;
            let main = target.check_main(session, cx)?;
            update(session, main, cx)
        })?
    }

    async fn run(
        &self,
        source: Option<Rc<DispatchSource>>,
        thread: Entity<Thread>,
        conversation: Entity<AcpThread>,
        mut prompt: String,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let source =
            source.context("No Dispatch Brief input. Wait for a new completed main turn.")?;
        // The source is a frozen provider request. Changing the selected model
        // cannot make that same brief fit on a later attempt.
        let brief = source.generate_brief(cx).await.map_err(|error| {
            if error.is::<crate::thread::DispatchPause>() {
                crate::thread::DispatchPause::new_turn(format!(
                    "Dispatch Brief: {error:#}. Adjust the budget and start a new main turn."
                ))
            } else {
                error.context("Dispatch Brief failed")
            }
        })?;
        let evidence = self.update(cx, |session, main, cx| {
            let target = session
                .dispatch
                .target
                .as_mut()
                .context("Dispatch expired")?;
            target.card.summary = "The Dispatch Agent is checking progress…".into();
            let parent = session.thread.read(cx);
            let sources = dispatch_evidence(parent, main.read(cx), &target.card)?;
            let evidence = serde_json::json!({
                "developer_messages_json_lines": parent.dispatch_authority(),
                "current_developer_message_id": sources.root,
                "current_dispatch_id": target.card.dispatch_id,
                "answer_scope": ANSWER_SCOPE,
                "answers": sources.answers,
                "historical_constraints_only": sources.historical,
                "dispatch_brief": brief,
                "latest_final_reply": reply_excerpt(source.final_reply()),
            });
            session.publish_dispatch(cx);
            Ok(evidence.to_string())
        })?;
        drop(source);
        thread.update(cx, |thread, _| thread.set_dispatch_evidence(evidence));
        loop {
            let completion = cx.update(|cx| -> Result<_> {
                let connection =
                    NativeAgentConnection(self.agent.upgrade().context("Agent released")?);
                Ok(connection.send_and_wait_for_completion(conversation.clone(), text(prompt), cx))
            })?;
            let reason = completion.await.context("Dispatch Agent decision failed")?;
            ensure!(
                reason == acp_v2::StopReason::EndTurn,
                "Dispatch Agent stopped: {reason:?}"
            );
            let submission = thread
                .update(cx, |thread, _| thread.take_dispatch_submission())
                .context("Dispatch Agent ended without a valid submit_dispatch")?;
            if submission.decision != DispatchDecision::NeedsUser {
                return self.decide(submission, cx).await;
            }
            let Some(answer) = self.ask(submission, cx).await? else {
                return Ok(());
            };
            prompt = format!(
                "Developer answer to your question (JSON): {}\nDecide again using submit_dispatch. Do not ask another question this round.",
                serde_json::to_string(&answer)?
            );
        }
    }

    async fn ask(
        &self,
        submission: DispatchSubmission,
        cx: &mut AsyncApp,
    ) -> Result<Option<String>> {
        let response = self.update(cx, |session, main, cx| {
            let runtime = &mut session.dispatch;
            let card = &mut runtime.target.as_mut().context("Dispatch expired")?.card;
            if card.answer.is_some() {
                session.pause_dispatch("One question was already answered this round. Clarify in the main conversation or resume with the existing answer.".into(), false, cx);
                return Ok(None);
            }
            let question = submission.question.context("Missing dispatch question")?;
            let schema = build_schema(&submission.options, true);
            let request = acp_v2::CreateElicitationRequest::new(
                acp_v2::ElicitationFormMode::new(acp_v2::ElicitationSessionScope::new(self.parent.clone()), schema),
                question.clone(),
            );
            let (id, response) = main.update(cx, |thread, cx| thread.request_elicitation_with_id(request, cx))
                .context("Could not ask the dispatch question")?;
            runtime.question = Some(id);
            runtime.state.waiting_for_user = true;
            card.decision = Some(DispatchDecision::NeedsUser);
            card.status = DispatchOutcomeStatus::Final;
            card.summary = submission.summary;
            card.question = Some(question);
            card.options = submission.options;
            session.publish_dispatch(cx);
            Ok(Some(response))
        })?;
        let Some(response) = response else {
            return Ok(None);
        };
        let answer = developer_answer(response.await);
        self.update(cx, |session, _, cx| {
            let runtime = &mut session.dispatch;
            runtime.question = None;
            runtime.state.waiting_for_user = false;
            let Some(answer) = answer else {
                session.pause_dispatch(
                    "No answer received. Resume to reconsider the question.".into(),
                    false,
                    cx,
                );
                return Ok(None);
            };
            let card = &mut runtime.target.as_mut().context("Dispatch expired")?.card;
            card.answer = Some(answer.clone());
            card.status = DispatchOutcomeStatus::Dispatching;
            card.summary = "The Dispatch Agent is considering your answer…".into();
            session.publish_dispatch(cx);
            Ok(Some(answer))
        })
    }

    async fn decide(&self, submission: DispatchSubmission, cx: &mut AsyncApp) -> Result<()> {
        let handoff = self.update(cx, |session, main, cx| {
            let target = session
                .dispatch
                .target
                .as_mut()
                .context("Dispatch expired")?;
            let card = &mut target.card;
            // The submission has already been validated by Thread. Replace only
            // decision fields so the original question survives a final verdict.
            card.summary = submission.summary;
            card.decision = Some(submission.decision);
            card.next_prompt = submission.next_prompt;
            if submission.decision != DispatchDecision::Continue {
                card.status = DispatchOutcomeStatus::Final;
                session.dispatch.state.enabled = false;
                session.finish_dispatch(false, cx);
                return Ok(None);
            }
            let parent = session.thread.read(cx);
            let sources = dispatch_evidence(parent, main.read(cx), card)?;
            let instruction = card
                .next_prompt
                .as_deref()
                .context("Missing Dispatch Instruction")?;
            let instruction = sources.handoff(instruction);
            parent
                .check_dispatch_handoff(&instruction, cx)
                .context("Dispatch Instruction preflight failed")?;
            card.status = DispatchOutcomeStatus::Dispatching;
            target.pending_instruction = Some(instruction.clone());
            session.publish_dispatch(cx);
            Ok(Some((main, instruction)))
        })?;
        let Some((main, instruction)) = handoff else {
            return Ok(());
        };
        let completion = cx.update(|cx| -> Result<_> {
            let connection = NativeAgentConnection(self.agent.upgrade().context("Agent released")?);
            Ok(connection.send_dispatcher_prompt_and_wait(
                main,
                text(instruction),
                self.meta.clone(),
                cx,
            ))
        })?;
        let result = completion.await;
        // A committed instruction belongs to the main driver even if its ACP
        // receipt was lost. Never turn a later main error into a retryable card.
        let pending = self.agent.read_with(cx, |agent, _| {
            agent
                .sessions
                .get(&self.parent)
                .is_some_and(|session| session.dispatch.ready_to_accept(&self.meta))
        })?;
        if pending {
            let reason = result.context("Main session did not accept the Dispatch Instruction")?;
            anyhow::bail!("Dispatch Instruction was not accepted ({reason:?})");
        }
        Ok(())
    }
}

fn text(value: String) -> Vec<acp_v2::ContentBlock> {
    vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(value))]
}

fn developer_answer(response: acp_v2::CreateElicitationResponse) -> Option<String> {
    let acp_v2::ElicitationAction::Accept(accepted) = response.action else {
        return None;
    };
    let content = accepted.content?;
    let field = |name| string_field(&content, name).filter(|value| !value.trim().is_empty());
    match (field("choice"), field("other")) {
        (Some(choice), Some(other)) => {
            Some(format!("Selected: {choice}\nAdditional text: {other}"))
        }
        (choice, other) => choice.or(other),
    }
}

fn reply_excerpt(reply: &str) -> String {
    const MARKER: &str = "\n[excerpt: middle omitted]\n";
    if reply.len() <= MAX_REPLY_BYTES {
        return reply.to_owned();
    }
    let half = (MAX_REPLY_BYTES - MARKER.len()) / 2;
    let start = reply.floor_char_boundary(half);
    let end = reply.ceil_char_boundary(reply.len() - half);
    format!("{}{MARKER}{}", &reply[..start], &reply[end..])
}

struct DispatchEvidence {
    root: ClientUserMessageId,
    answers: Vec<serde_json::Value>,
    historical: Vec<serde_json::Value>,
    retained: collections::HashSet<String>,
}

fn missing_authority() -> anyhow::Error {
    DispatchPause::new_turn(
        "Cannot establish the original developer instructions on this branch. Clarify the scope in a new main turn.".into(),
    )
}

fn dispatch_evidence(
    parent: &Thread,
    main: &AcpThread,
    current: &DispatchOutcome,
) -> Result<DispatchEvidence> {
    let mut visible = main
        .entries()
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.user_message().map(|message| (index, message)))
        .peekable();
    let mut root = None;
    let mut previous: Option<(ClientUserMessageId, usize)> = None;
    let mut answers = Vec::new();
    let mut historical = Vec::new();
    let mut retained = collections::HashSet::default();
    let mut seen = collections::HashSet::default();
    let mut ids = collections::HashSet::default();
    for (user, fully_retained) in parent.dispatch_user_history() {
        // Zero-content command markers (`/compact`) stay in the native history,
        // but a restored transcript drops them during replay. Only consume an
        // ACP entry when the marker itself is present; otherwise the next real
        // message would be paired with the wrong id.
        let marker_present = user.content.is_empty()
            && visible
                .peek()
                .is_some_and(|(_, message)| message.client_id.as_ref() == Some(&user.id));
        if user.content.is_empty() && !marker_present {
            continue;
        }
        let (index, message) = visible.next().ok_or_else(missing_authority)?;
        ensure!(
            !message.is_optimistic
                && ids.insert(user.id.clone())
                && message.client_id.as_ref() == Some(&user.id)
                && message.author == user.author,
            missing_authority()
        );
        if user.content.is_empty() {
            previous = Some((user.id.clone(), index));
            continue;
        }
        match &user.author {
            UserMessageAuthor::Developer => {
                // A correction may narrow a prior task, but cannot silently renew
                // an earlier one-time approval. Keep the restrictions separately.
                let original = message
                    .content
                    .source_blocks()
                    .iter()
                    .filter_map(|block| match block {
                        acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let native = user
                    .content
                    .iter()
                    .filter_map(|item| match item {
                        crate::UserMessageContent::Text(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                ensure!(
                    !message.indented
                        && native.iter().any(|text| !text.trim().is_empty())
                        && !native
                            .iter()
                            .any(|text| text.starts_with("<skill_content "))
                        && original == native,
                    missing_authority()
                );
                root = Some(user.id.clone());
            }
            UserMessageAuthor::Dispatcher(meta) => {
                let (previous_id, start) = previous.as_ref().ok_or_else(missing_authority)?;
                let response = main
                    .entries()
                    .get(*start..index)
                    .ok_or_else(missing_authority)?;
                let offset = response
                    .iter()
                    .rposition(|entry| {
                        matches!(
                            entry,
                            AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::ToolCall(_)
                        )
                    })
                    .ok_or_else(missing_authority)?;
                let node = main
                    .conversation_tree()
                    .node_for_entry(*start + offset)
                    .ok_or_else(missing_authority)?;
                let mut matches = parent
                    .dispatch_outcomes()
                    .iter()
                    .filter(|card| card.dispatch_id == meta.dispatch_id);
                let card = matches.next().ok_or_else(missing_authority)?;
                ensure!(
                    matches.next().is_none()
                        && root.is_some()
                        && seen.insert(meta.dispatch_id.clone())
                        && UserMessageAuthor::from_meta(message.meta.as_ref()) == user.author
                        && card.is_final()
                        && !card.failed
                        && card.decision == Some(DispatchDecision::Continue)
                        && card.dispatch_session_id == meta.dispatch_session_id
                        && card.round == meta.round
                        && card.round < current.round
                        && card.node_id == Some(node.as_u64())
                        && &card.user_message_id == previous_id,
                    missing_authority()
                );
                if let Some(answer) = scoped_answer(card)? {
                    historical.push(answer);
                }
                let [crate::UserMessageContent::Text(text)] = user.content.as_ref() else {
                    return Err(missing_authority());
                };
                ensure!(
                    matches!(message.content.source_blocks(),
                        [acp_v2::ContentBlock::Text(block)] if block.text.as_str() == text.as_str()
                    ),
                    missing_authority()
                );
                let prompt = card.next_prompt.as_deref().ok_or_else(missing_authority)?;
                let suffix = text.strip_prefix(prompt).ok_or_else(missing_authority)?;
                if fully_retained && !suffix.is_empty() {
                    record_retained_answers(suffix, &historical, &answers, &mut retained)?;
                }
            }
        }
        previous = Some((user.id.clone(), index));
    }
    ensure!(
        visible.next().is_none()
            && previous
                .as_ref()
                .is_some_and(|(id, _)| id == &current.user_message_id),
        missing_authority()
    );
    if let Some(answer) = scoped_answer(current)? {
        answers.push(answer);
    }
    Ok(DispatchEvidence {
        root: root.ok_or_else(missing_authority)?,
        answers,
        historical,
        retained,
    })
}

fn scoped_answer(card: &DispatchOutcome) -> Result<Option<serde_json::Value>> {
    let Some(answer) = card.answer.as_ref() else {
        return Ok(None);
    };
    // Legacy automatic review data could persist an answer without the question
    // it belonged to. Such a record cannot be scoped to a step, so it stays on
    // the card for display instead of invalidating the whole branch.
    let Some(question) = card
        .question
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    else {
        return Ok(None);
    };
    if answer.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::json!({
        "dispatch_id": card.dispatch_id, "user_message_id": card.user_message_id,
        "dispatch_session_id": card.dispatch_session_id,
        "branch_id": card.node_id, "round": card.round,
        "question": question, "options": card.options, "answer": answer,
    })))
}

// Only the controller's suffix after the exact stored next_prompt can carry
// answers. Neither quoted JSON in the prompt nor a developer message counts.
fn record_retained_answers(
    suffix: &str,
    historical: &[serde_json::Value],
    answers: &[serde_json::Value],
    retained: &mut collections::HashSet<String>,
) -> Result<()> {
    let (scope, records) = suffix
        .strip_prefix("\n\n")
        .and_then(|suffix| suffix.split_once('\n'))
        .ok_or_else(missing_authority)?;
    ensure!(
        !records.is_empty() && matches!(scope, ANSWER_SCOPE | LEGACY_ANSWER_SCOPE),
        missing_authority()
    );
    for line in records.lines() {
        let mut record: serde_json::Value =
            serde_json::from_str(line).map_err(|_| missing_authority())?;
        // The same answer may have been current when first sent, and restored
        // only as a restriction after a later compaction.
        if let Some(fields) = record.as_object_mut()
            && let Some(flag) = fields.remove("constraints_only")
        {
            ensure!(flag == serde_json::Value::Bool(true), missing_authority());
        }
        let source = historical
            .iter()
            .chain(answers)
            .find(|source| {
                if **source == record {
                    return true;
                }
                // Old appendices predate the attempt field. The carrier's own
                // author, attempt and card have already been checked above.
                if scope != LEGACY_ANSWER_SCOPE {
                    return false;
                }
                let mut legacy = (*source).clone();
                if let Some(fields) = legacy.as_object_mut() {
                    fields.remove("dispatch_session_id");
                }
                legacy == record
            })
            .ok_or_else(missing_authority)?;
        let id = source
            .get("dispatch_id")
            .and_then(|id| id.as_str())
            .ok_or_else(missing_authority)?;
        retained.insert(id.to_owned());
    }
    Ok(())
}

impl DispatchEvidence {
    fn handoff(&self, instruction: &str) -> String {
        let mut result = instruction.to_owned();
        for (answer, historical) in self
            .historical
            .iter()
            .map(|answer| (answer, true))
            .chain(self.answers.iter().map(|answer| (answer, false)))
        {
            if answer
                .get("dispatch_id")
                .and_then(|id| id.as_str())
                .is_some_and(|id| self.retained.contains(id))
            {
                continue;
            }
            if result.len() == instruction.len() {
                result.push_str("\n\n");
                result.push_str(ANSWER_SCOPE);
            }
            result.push('\n');
            if historical {
                let mut restriction = answer.clone();
                restriction["constraints_only"] = serde_json::Value::Bool(true);
                result.push_str(&restriction.to_string());
            } else {
                result.push_str(&answer.to_string());
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(runtime: &DispatchRuntime, meta: &DispatcherMessageMeta) -> Target {
        let context = DispatchContext {
            parent_session_id: acp_v2::SessionId::new("main"),
            dispatched_user_message_id: ClientUserMessageId::new(),
            branch_id: 4,
            round: meta.round,
            profile_id: runtime.state.profile_id.clone(),
        };
        let card = DispatchOutcome::dispatching(
            meta.dispatch_id.clone(),
            meta.dispatch_session_id.clone(),
            &context,
            None,
        );
        Target {
            card,
            source: None,
            paused_budget: None,
            pending_instruction: None,
        }
    }

    #[test]
    fn dispatch_prompt_trims_the_default_and_custom_text() {
        let default = dispatch_prompt(" \n\t");
        assert_eq!(default, DEFAULT_PROMPT.trim());
        assert!(!default.is_empty());
        assert!(!default.ends_with('\n'));
        assert_eq!(dispatch_prompt("  custom rules \n"), "custom rules");
    }

    #[test]
    fn rounds_follow_enabled_state() {
        let mut runtime = DispatchRuntime::default();
        runtime.state.round = 41;
        runtime.toggle();
        assert!(runtime.begin_round());
        assert!(runtime.begin_round());
        assert_eq!(runtime.state.round, 43);
        runtime.toggle();
        assert!(!runtime.begin_round());
        assert_eq!(runtime.state.round, 43);
        runtime.toggle();
        assert!(runtime.begin_round());
        assert_eq!(runtime.state.round, 44);
    }

    #[test]
    fn only_the_current_pending_attempt_can_commit() {
        let mut runtime = DispatchRuntime::default();
        runtime.toggle();
        assert!(runtime.begin_round());
        let mut meta = DispatcherMessageMeta {
            dispatch_id: "target".into(),
            dispatch_session_id: acp_v2::SessionId::new("first"),
            round: 1,
        };
        let mut turn = target(&runtime, &meta);
        turn.card.decision = Some(DispatchDecision::Continue);
        turn.card.next_prompt = Some("next".into());
        runtime.target = Some(turn);
        runtime.state.busy = true;
        runtime.toggle();
        assert!(runtime.ready_to_accept(&meta));
        drop(runtime.invalidate());
        assert!(!runtime.ready_to_accept(&meta));
        if let Some(target) = &mut runtime.target {
            target.card.dispatch_session_id = acp_v2::SessionId::new("resumed");
        }
        runtime.state.busy = true;
        assert!(!runtime.ready_to_accept(&meta));
        meta.dispatch_session_id = acp_v2::SessionId::new("resumed");
        assert!(runtime.ready_to_accept(&meta));
        runtime.state.waiting_for_user = true;
        assert!(!runtime.ready_to_accept(&meta));
        runtime.state.waiting_for_user = false;
    }

    #[test]
    fn only_complete_retained_answers_suppress_handoff() -> Result<()> {
        let record = serde_json::json!({"dispatch_id":"source", "answer":"only Vela\nno tests"});
        let mut sources = DispatchEvidence {
            root: ClientUserMessageId::new(),
            answers: vec![record.clone()],
            historical: Vec::new(),
            retained: Default::default(),
        };
        let instruction = sources.handoff("next");
        assert!(instruction.contains(&record.to_string()));
        assert!(
            record_retained_answers(
                &record.to_string(),
                &[],
                &sources.answers,
                &mut sources.retained
            )
            .is_err()
        );
        let suffix = instruction.strip_prefix("next").context("prefix")?;
        assert!(record_retained_answers(suffix, &[], &[], &mut sources.retained).is_err());
        assert!(sources.retained.is_empty());
        record_retained_answers(suffix, &[], &sources.answers, &mut sources.retained)?;
        assert_eq!(sources.handoff("next"), "next");
        Ok(())
    }

    #[test]
    fn excerpt_is_utf8_safe_and_preserves_both_ends() {
        let reply = format!("start{}end", "界".repeat(MAX_REPLY_BYTES));
        let excerpt = reply_excerpt(&reply);
        assert!(excerpt.len() <= MAX_REPLY_BYTES);
        assert!(excerpt.starts_with("start") && excerpt.ends_with("end"));
        assert!(excerpt.contains("middle omitted"));
        assert_eq!(reply_excerpt("short"), "short");
    }
}
