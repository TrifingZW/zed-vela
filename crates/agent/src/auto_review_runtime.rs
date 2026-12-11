use super::*;
use crate::auto_review::{
    AutoReviewSettings, AutoReviewState, ReviewContext, ReviewDecision, ReviewOutcome,
    ReviewOutcomeStatus, ReviewSubmission, ReviewerMessageMeta,
};
use anyhow::{Context as _, Result, anyhow, ensure};
use gpui::{App, AsyncApp, Entity, Task, WeakEntity};
use std::{rc::Rc, sync::Arc};
use uuid::Uuid;

const MAX_REVIEW_TRANSCRIPT_BYTES: usize = 96 * 1024;
const MAX_REVIEW_TOOL_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_AUTO_REVIEW_ROUNDS: u32 = 24;

#[derive(Clone)]
pub(super) struct CompletedTurn {
    pub(super) user_message_id: ClientUserMessageId,
    pub(super) node_id: u64,
    pub(super) transcript: Arc<str>,
}

#[derive(Default)]
pub(super) struct ReviewRuntime {
    pub(super) state: AutoReviewState,
    pub(super) last_turn: Option<CompletedTurn>,
    pub(super) pending_turn: Option<CompletedTurn>,
    pub(super) task: Option<Task<()>>,
    pub(super) review_session_id: Option<acp_v2::SessionId>,
    pub(super) active_review_id: Option<String>,
}

impl ReviewRuntime {
    pub(super) fn from_settings(settings: AutoReviewSettings) -> Self {
        Self {
            state: AutoReviewState::from_settings(&settings),
            ..Self::default()
        }
    }

    pub(super) fn cancel(&mut self) {
        self.task.take();
        self.pending_turn = None;
        self.state.busy = false;
        self.state.waiting_for_user = false;
    }
}

impl NativeAgent {
    pub fn auto_review_state(&self, session_id: &acp_v2::SessionId) -> Option<AutoReviewState> {
        self.sessions
            .get(session_id)
            .map(|session| session.review.state.clone())
    }

    /// Toggles automatic review for a normal native session.
    ///
    /// This only changes the enabled flag. It does not start or cancel a review;
    /// starting, pausing, and interrupting are separate actions owned by other
    /// entry points.
    pub fn toggle_auto_review(
        &mut self,
        session_id: &acp_v2::SessionId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let session = self
            .sessions
            .get_mut(session_id)
            .context("Native session not found")?;
        ensure!(
            !session.thread.read(cx).is_review(),
            "Review sessions cannot review themselves"
        );
        session.review.state.enabled = !session.review.state.enabled;
        let settings = session.review.state.settings();
        session.thread.update(cx, |thread, cx| {
            thread.set_auto_review_settings(settings, cx)
        });
        cx.notify();
        Ok(())
    }

    /// Cancels the current review/continuation but keeps automatic review enabled
    /// for subsequent turns. Used when a developer message takes priority.
    pub fn cancel_active_review(&mut self, session_id: &acp_v2::SessionId, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        session.review.cancel();
        let review_session_id = session.review.review_session_id.clone();
        let active_review_id = session.review.active_review_id.take();
        let thread = session.thread.clone();
        if let Some(review_id) = active_review_id {
            thread.update(cx, |thread, cx| {
                thread.set_review_outcome_status(
                    &review_id,
                    ReviewOutcomeStatus::Interrupted,
                    Some("Auto review interrupted by a new developer message".into()),
                    cx,
                );
            });
        }
        if let Some(review_session_id) = review_session_id {
            self.cancel_session(&review_session_id);
        }
        cx.notify();
    }

    /// Stops one active review without changing the Auto Review setting.
    pub fn stop_review(
        &mut self,
        session_id: &acp_v2::SessionId,
        review_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let session = self
            .sessions
            .get_mut(session_id)
            .context("Native session not found")?;
        let is_active = session.review.active_review_id.as_deref() == Some(review_id);
        let review_session_id = if is_active {
            session.review.cancel();
            session.review.active_review_id = None;
            session.review.review_session_id.clone()
        } else {
            None
        };
        let thread = session.thread.clone();
        thread.update(cx, |thread, cx| {
            thread.set_review_outcome_status(
                review_id,
                ReviewOutcomeStatus::Interrupted,
                Some(if is_active {
                    "Review stopped by user".into()
                } else {
                    "Review is no longer active".into()
                }),
                cx,
            );
        });
        if let Some(review_session_id) = review_session_id {
            self.cancel_session(&review_session_id);
        }
        cx.notify();
        Ok(())
    }

    /// Resumes a terminated review card with a fresh, independent review session.
    /// This is an explicit user action and does not change the Auto Review setting.
    pub fn resume_review(
        &mut self,
        session_id: &acp_v2::SessionId,
        review_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let (turn, review_id) = {
            let session = self
                .sessions
                .get(session_id)
                .context("Native session not found")?;
            ensure!(!session.review.state.busy, "A review is already running");
            let outcome = session
                .thread
                .read(cx)
                .review_outcomes()
                .iter()
                .find(|outcome| outcome.review_id == review_id)
                .cloned()
                .context("Review not found")?;
            ensure!(outcome.can_resume_review(), "This review cannot be resumed");
            let turn = session
                .review
                .last_turn
                .clone()
                .context("There is no completed turn to review")?;
            ensure!(
                turn.user_message_id == outcome.user_message_id,
                "Only the latest completed turn can be retried"
            );
            (turn, outcome.review_id)
        };
        self.start_review_loop(session_id, turn, review_id, cx)
    }

    pub fn update_auto_review_brief(
        &mut self,
        session_id: &acp_v2::SessionId,
        brief: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.review.state.brief = brief;
            let settings = session.review.state.settings();
            session.thread.update(cx, |thread, cx| {
                thread.set_auto_review_settings(settings, cx)
            });
            cx.notify();
        }
    }

    /// A branch switch, rewind, or transcript reset invalidates the review round
    /// and its review session. The enabled setting is preserved; the next completed
    /// turn starts a fresh review session.
    pub fn reset_auto_review(&mut self, session_id: &acp_v2::SessionId, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        let review_session_id = session.review.review_session_id.take();
        session.review.last_turn = None;
        session.review.state.has_turn = false;
        session.review.state.waiting_for_user = false;
        session.review.cancel();
        let active_review_id = session.review.active_review_id.take();
        let thread = session.thread.clone();
        if let Some(review_id) = active_review_id {
            thread.update(cx, |thread, cx| {
                thread.set_review_outcome_status(
                    &review_id,
                    ReviewOutcomeStatus::Interrupted,
                    Some("Auto review interrupted by a conversation change".into()),
                    cx,
                );
            });
        }
        let settings = session.review.state.settings();
        session.thread.update(cx, |thread, cx| {
            thread.set_auto_review_settings(settings, cx)
        });
        if let Some(review_session_id) = review_session_id {
            self.cancel_session(&review_session_id);
        }
        cx.notify();
    }

    pub(super) fn on_reviewable_turn_completed(
        &mut self,
        session_id: &acp_v2::SessionId,
        turn: CompletedTurn,
        cx: &mut Context<Self>,
    ) {
        let should_start = {
            let Some(session) = self.sessions.get_mut(session_id) else {
                return;
            };
            if session.thread.read(cx).is_review() {
                return;
            }
            session.review.last_turn = Some(turn.clone());
            session.review.state.has_turn = true;
            if !session.review.state.enabled {
                return;
            }
            if session.review.state.busy {
                session.review.state.round = session.review.state.round.saturating_add(1);
                session.review.pending_turn = Some(turn);
                return;
            }
            true
        };
        if should_start
            && let Err(error) =
                self.start_review_loop(session_id, turn, Uuid::new_v4().to_string(), cx)
        {
            if let Some(session) = self.sessions.get_mut(session_id) {
                session.review.state.busy = false;
                session.review.state.enabled = false;
                let settings = session.review.state.settings();
                session.thread.update(cx, |thread, cx| {
                    thread.set_auto_review_settings(settings, cx)
                });
            }
            log::error!("Failed to start auto review: {error:#}");
            cx.notify();
        }
    }

    fn start_review_loop(
        &mut self,
        session_id: &acp_v2::SessionId,
        turn: CompletedTurn,
        review_id: String,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        {
            let session = self
                .sessions
                .get_mut(session_id)
                .context("Native session not found")?;
            ensure!(!session.review.state.busy, "A review is already running");
            session.review.state.busy = true;
            session.review.state.waiting_for_user = false;
            session.review.state.round = session.review.state.round.saturating_add(1);
            if session.review.state.round > MAX_AUTO_REVIEW_ROUNDS {
                session.review.state.busy = false;
                session.review.state.enabled = false;
                let settings = session.review.state.settings();
                session.thread.update(cx, |thread, cx| {
                    thread.set_auto_review_settings(settings, cx)
                });
                return Err(anyhow!(
                    "Automatic review reached its round limit; re-enable it to continue"
                ));
            }
        }
        let (review_acp, review_thread) = match self.ensure_review_session(session_id, &turn, cx) {
            Ok(review_session) => review_session,
            Err(error) => {
                if let Some(session) = self.sessions.get_mut(session_id) {
                    session.review.state.busy = false;
                }
                return Err(error);
            }
        };
        let review_session_id = review_acp.read(cx).session_id().clone();
        let (round, profile_id, parent_thread) = {
            let session = self
                .sessions
                .get(session_id)
                .context("Native session not found")?;
            (
                session.review.state.round,
                session.review.state.profile_id.clone(),
                session.thread.clone(),
            )
        };
        let model_name = review_thread
            .read(cx)
            .model()
            .map(|model| model.name().0.to_string());
        let provisional = ReviewOutcome::reviewing(
            review_id.clone(),
            review_session_id.clone(),
            &ReviewContext {
                parent_session_id: session_id.clone(),
                reviewed_user_message_id: turn.user_message_id.clone(),
                branch_id: turn.node_id,
                round,
                profile_id,
            },
            model_name,
        );
        let session = self
            .sessions
            .get_mut(session_id)
            .context("Native session not found")?;
        session.review.active_review_id = Some(review_id.clone());
        session.review.review_session_id = Some(review_session_id.clone());
        parent_thread.update(cx, |thread, cx| {
            thread.push_review_outcome(provisional, cx);
        });

        let parent_session = session_id.clone();
        let error_turn = turn.clone();
        let error_review_id = review_id.clone();
        let error_review_session_id = review_session_id.clone();
        let task = cx.spawn(async move |agent, cx| {
            let result = run_review_loop(
                agent.clone(),
                parent_session.clone(),
                review_acp,
                review_thread,
                turn,
                review_id,
                cx,
            )
            .await;
            if let Err(error) = result {
                agent
                    .update(cx, |agent, cx| {
                        if let Some(session) = agent.sessions.get_mut(&parent_session) {
                            session.review.state.busy = false;
                            session.review.state.enabled = false;
                            session.review.pending_turn = None;
                            session.review.active_review_id = None;
                            let context = ReviewContext {
                                parent_session_id: parent_session.clone(),
                                reviewed_user_message_id: error_turn.user_message_id.clone(),
                                branch_id: error_turn.node_id,
                                round: session.review.state.round,
                                profile_id: session.review.state.profile_id.clone(),
                            };
                            let outcome = ReviewOutcome::failed(
                                error_review_id.clone(),
                                error_review_session_id.clone(),
                                &context,
                                None,
                                format!("Auto review stopped: {error}"),
                            );
                            session.thread.update(cx, |thread, cx| {
                                thread.push_review_outcome(outcome, cx);
                            });
                            let settings = session.review.state.settings();
                            session.thread.update(cx, |thread, cx| {
                                thread.set_auto_review_settings(settings, cx)
                            });
                            cx.notify();
                        }
                        log::error!("Auto review stopped: {error:#}");
                    })
                    .log_err();
            }
        });
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.review.review_session_id = Some(review_session_id);
            session.review.task = Some(task);
        }
        cx.notify();
        Ok(())
    }

    fn ensure_review_session(
        &mut self,
        parent_session_id: &acp_v2::SessionId,
        turn: &CompletedTurn,
        cx: &mut Context<Self>,
    ) -> Result<(Entity<AcpThread>, Entity<Thread>)> {
        let (project_id, state, parent_thread) = {
            let session = self
                .sessions
                .get(parent_session_id)
                .context("Native session not found")?;
            (
                session.project_id,
                session.review.state.clone(),
                session.thread.clone(),
            )
        };

        let context = ReviewContext {
            parent_session_id: parent_session_id.clone(),
            reviewed_user_message_id: turn.user_message_id.clone(),
            branch_id: turn.node_id,
            round: state.round,
            profile_id: state.profile_id.clone(),
        };
        let review_thread =
            cx.new(|cx| Thread::new_review(&parent_thread, context, state.profile_id.clone(), cx));
        let review_thread_id = review_thread.read(cx).id().clone();
        let review_title: SharedString = if let Some(title) = parent_thread.read(cx).title() {
            format!("Review · {title}").into()
        } else {
            "Review".into()
        };
        review_thread.update(cx, |thread, cx| {
            thread.set_title(review_title, cx);
        });
        let review_acp = self.register_session(review_thread.clone(), project_id, cx);
        if let Some(session) = self.sessions.get_mut(parent_session_id) {
            session.review.review_session_id = Some(review_thread_id);
        }
        Ok((review_acp, review_thread))
    }
}

async fn run_review_loop(
    agent: WeakEntity<NativeAgent>,
    parent_session_id: acp_v2::SessionId,
    review_acp: Entity<AcpThread>,
    review_thread: Entity<Thread>,
    turn: CompletedTurn,
    review_id: String,
    cx: &mut AsyncApp,
) -> Result<()> {
    loop {
        let (brief, round, profile_id) = agent
            .read_with(cx, |agent, _cx| {
                let session = agent.sessions.get(&parent_session_id)?;
                Some((
                    session.review.state.brief.clone(),
                    session.review.state.round,
                    session.review.state.profile_id.clone(),
                ))
            })?
            .context("Native session was released")?;
        let visible_prompt = review_prompt(&brief);
        let context = turn.transcript.to_string();
        cx.update(|cx| {
            review_thread.update(cx, |thread, cx| {
                thread.push_review_context(context, cx);
            });
        });
        let entry_start = review_acp.read_with(cx, |thread, _cx| thread.entries().len());
        let review_session_id = review_acp.read_with(cx, |thread, _cx| thread.session_id().clone());

        let connection = agent
            .upgrade()
            .map(NativeAgentConnection)
            .map(Rc::new)
            .context("Native agent was released")?;
        let completion = cx.update(|cx| {
            connection.send_and_wait_for_completion(
                review_acp.clone(),
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    visible_prompt,
                ))],
                cx,
            )
        });
        let _ = completion.await?;

        let submission =
            review_acp.read_with(cx, |thread, _cx| find_submission(thread, entry_start));
        let outcome = match submission {
            Some(submission) => ReviewOutcome::from_submission(
                review_id.clone(),
                review_session_id.clone(),
                &ReviewContext {
                    parent_session_id: parent_session_id.clone(),
                    reviewed_user_message_id: turn.user_message_id.clone(),
                    branch_id: turn.node_id,
                    round,
                    profile_id: profile_id.clone(),
                },
                None,
                submission.clone(),
            )?,
            None => ReviewOutcome::failed(
                review_id.clone(),
                review_session_id.clone(),
                &ReviewContext {
                    parent_session_id: parent_session_id.clone(),
                    reviewed_user_message_id: turn.user_message_id.clone(),
                    branch_id: turn.node_id,
                    round,
                    profile_id: profile_id.clone(),
                },
                None,
                "The review session ended without a valid submit_review call.".into(),
            ),
        };
        let decision = outcome.decision.context("Review outcome has no decision")?;
        let next_prompt = outcome.next_prompt.clone();
        let question = outcome.question.clone();
        let options = outcome.options.clone();

        agent.update(cx, |agent, cx| -> Result<()> {
            let session = agent
                .sessions
                .get_mut(&parent_session_id)
                .context("Native session was released")?;
            session.thread.update(cx, |thread, cx| {
                thread.push_review_outcome(outcome.clone(), cx);
            });
            cx.notify();
            Ok(())
        })??;

        match decision {
            ReviewDecision::Complete | ReviewDecision::Blocked => {
                agent.update(cx, |agent, cx| {
                    if let Some(session) = agent.sessions.get_mut(&parent_session_id) {
                        session.review.state.busy = false;
                        session.review.state.enabled = false;
                        session.review.state.waiting_for_user = false;
                        session.review.active_review_id = None;
                        let settings = session.review.state.settings();
                        session.thread.update(cx, |thread, cx| {
                            thread.set_auto_review_settings(settings, cx)
                        });
                        cx.notify();
                    }
                })?;
                return Ok(());
            }
            ReviewDecision::Continue => {
                let next_prompt = next_prompt.context("continue review has no next prompt")?;
                agent.update(cx, |agent, cx| {
                    if let Some(session) = agent.sessions.get_mut(&parent_session_id) {
                        session.review.state.busy = false;
                        session.review.pending_turn = None;
                        session.review.active_review_id = None;
                        cx.notify();
                    }
                })?;
                start_reviewer_turn(
                    &agent,
                    &parent_session_id,
                    &review_id,
                    &review_session_id,
                    round,
                    next_prompt,
                    cx,
                )
                .await?;
                return Ok(());
            }
            ReviewDecision::NeedsUser => {
                agent.update(cx, |agent, cx| {
                    if let Some(session) = agent.sessions.get_mut(&parent_session_id) {
                        session.review.state.waiting_for_user = true;
                        cx.notify();
                    }
                })?;
                let main_acp = agent
                    .read_with(cx, |agent, _cx| {
                        agent
                            .sessions
                            .get(&parent_session_id)
                            .and_then(|session| session.acp_thread.upgrade())
                    })?
                    .context("Main session was released")?;
                let question = question.context("needs_user review has no question")?;
                let answer = ask_user(&main_acp, question, options, cx).await?;
                let Some(answer) = answer else {
                    agent.update(cx, |agent, cx| {
                        if let Some(session) = agent.sessions.get_mut(&parent_session_id) {
                            session.review.state.busy = false;
                            session.review.state.waiting_for_user = false;
                            session.review.active_review_id = None;
                            let thread = session.thread.clone();
                            thread.update(cx, |thread, cx| {
                                thread.set_review_outcome_status(
                                    &review_id,
                                    ReviewOutcomeStatus::Paused,
                                    Some("The review question was dismissed".into()),
                                    cx,
                                );
                            });
                            cx.notify();
                        }
                    })?;
                    return Ok(());
                };
                agent.update(cx, |agent, cx| -> Result<()> {
                    let session = agent
                        .sessions
                        .get_mut(&parent_session_id)
                        .context("Native session was released")?;
                    session.thread.update(cx, |thread, cx| {
                        thread.answer_review_outcome(&review_id, answer.clone(), cx);
                    });
                    session.review.state.waiting_for_user = false;
                    cx.notify();
                    Ok(())
                })??;
                let connection = agent
                    .upgrade()
                    .map(NativeAgentConnection)
                    .map(Rc::new)
                    .context("Native agent was released")?;
                let answer_entry_start =
                    review_acp.read_with(cx, |thread, _cx| thread.entries().len());
                let completion = cx.update(|cx| {
                    connection.send_and_wait_for_completion(
                        review_acp.clone(),
                        vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                            format!(
                                "The developer answered your review question:\n\n{answer}\n\nContinue the review and call submit_review exactly once."
                            ),
                        ))],
                        cx,
                    )
                });
                let _ = completion.await?;
                let submission = review_acp.read_with(cx, |thread, _cx| {
                    find_submission(thread, answer_entry_start)
                });
                let Some(submission) = submission else {
                    return Err(anyhow!(
                        "The reviewer did not submit a verdict after the developer's answer"
                    ));
                };
                // Reuse the same review round; the next iteration will replace the
                // outcome with the reviewer's final decision.
                let mut outcome = ReviewOutcome::from_submission(
                    review_id.clone(),
                    review_session_id.clone(),
                    &ReviewContext {
                        parent_session_id: parent_session_id.clone(),
                        reviewed_user_message_id: turn.user_message_id.clone(),
                        branch_id: turn.node_id,
                        round,
                        profile_id: profile_id.clone(),
                    },
                    None,
                    submission.clone(),
                )?;
                outcome.answer = Some(answer.clone());
                let decision = outcome.decision.context("Review outcome has no decision")?;
                let next_prompt = outcome.next_prompt.clone();
                agent.update(cx, |agent, cx| -> Result<()> {
                    let session = agent
                        .sessions
                        .get_mut(&parent_session_id)
                        .context("Native session was released")?;
                    session.thread.update(cx, |thread, cx| {
                        thread.push_review_outcome(outcome.clone(), cx);
                    });
                    cx.notify();
                    Ok(())
                })??;
                match decision {
                    ReviewDecision::Complete | ReviewDecision::Blocked => {
                        agent.update(cx, |agent, cx| {
                            if let Some(session) = agent.sessions.get_mut(&parent_session_id) {
                                session.review.state.busy = false;
                                session.review.state.enabled = false;
                                session.review.state.waiting_for_user = false;
                                session.review.active_review_id = None;
                                let settings = session.review.state.settings();
                                session.thread.update(cx, |thread, cx| {
                                    thread.set_auto_review_settings(settings, cx)
                                });
                                cx.notify();
                            }
                        })?;
                        return Ok(());
                    }
                    ReviewDecision::Continue => {
                        let next_prompt =
                            next_prompt.context("continue review has no next prompt")?;
                        agent.update(cx, |agent, cx| {
                            if let Some(session) = agent.sessions.get_mut(&parent_session_id) {
                                session.review.state.busy = false;
                                session.review.pending_turn = None;
                                session.review.active_review_id = None;
                                cx.notify();
                            }
                        })?;
                        start_reviewer_turn(
                            &agent,
                            &parent_session_id,
                            &review_id,
                            &review_session_id,
                            round,
                            next_prompt,
                            cx,
                        )
                        .await?;
                        return Ok(());
                    }
                    ReviewDecision::NeedsUser => {
                        return Err(anyhow!(
                            "The reviewer requested another user decision after the first answer"
                        ));
                    }
                }
            }
        }
    }
}

async fn start_reviewer_turn(
    agent: &WeakEntity<NativeAgent>,
    parent_session_id: &acp_v2::SessionId,
    review_id: &str,
    review_session_id: &acp_v2::SessionId,
    round: u32,
    next_prompt: String,
    cx: &mut AsyncApp,
) -> Result<()> {
    let main_acp = agent
        .read_with(cx, |agent, _cx| {
            agent
                .sessions
                .get(parent_session_id)
                .and_then(|session| session.acp_thread.upgrade())
        })?
        .context("Main session was released")?;
    let meta = ReviewerMessageMeta {
        review_id: review_id.to_owned(),
        review_session_id: review_session_id.clone(),
        round,
    };
    let connection = agent
        .upgrade()
        .map(NativeAgentConnection)
        .map(Rc::new)
        .context("Native agent was released")?;
    let completion = cx.update(|cx| {
        connection.send_reviewer_prompt_and_wait(
            main_acp,
            vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                next_prompt,
            ))],
            meta,
            cx,
        )
    });
    cx.spawn(async move |_cx| {
        if let Err(error) = completion.await {
            log::warn!("Could not continue the main session from the reviewer prompt: {error:#}");
        }
    })
    .detach();
    Ok(())
}

fn find_submission(thread: &AcpThread, entry_start: usize) -> Option<ReviewSubmission> {
    for entry in thread
        .entries()
        .get(entry_start..)
        .unwrap_or_default()
        .iter()
        .rev()
    {
        let acp_thread::AgentThreadEntry::ToolCall(tool_call) = entry else {
            continue;
        };
        let is_submit = tool_call
            .name
            .as_ref()
            .is_some_and(|name| name.as_ref() == SubmitReviewTool::NAME);
        if !is_submit {
            continue;
        }
        let Some(raw_input) = tool_call.raw_input.clone() else {
            continue;
        };
        let submission: ReviewSubmission = match serde_json::from_value(raw_input) {
            Ok(submission) => submission,
            Err(error) => {
                log::warn!("The reviewer submitted an invalid review verdict: {error:#}");
                return None;
            }
        };
        if let Err(error) = submission.validate() {
            log::warn!("The reviewer submitted an invalid review verdict: {error:#}");
            return None;
        }
        return Some(submission);
    }
    None
}

async fn ask_user(
    thread: &Entity<AcpThread>,
    question: String,
    options: Vec<String>,
    cx: &mut AsyncApp,
) -> Result<Option<String>> {
    let schema = crate::tools::ask_user_tool::build_schema(&options, true);
    let (_, response) = cx.update(|cx| {
        thread.update(cx, |thread, cx| {
            let session_id = thread.session_id().clone();
            thread.request_elicitation_with_id(
                acp_v2::CreateElicitationRequest::new(
                    acp_v2::ElicitationFormMode::new(
                        acp_v2::ElicitationSessionScope::new(session_id),
                        schema,
                    ),
                    question,
                ),
                cx,
            )
        })
    })?;
    let response = response.await;
    match response.action {
        acp_v2::ElicitationAction::Accept(accept) => {
            let content = accept.content.unwrap_or_default();
            Ok(crate::tools::ask_user_tool::string_field(&content, "other")
                .or_else(|| crate::tools::ask_user_tool::string_field(&content, "choice")))
        }
        _ => Ok(None),
    }
}

fn review_prompt(brief: &str) -> String {
    if brief.trim().is_empty() {
        "Review the latest main-agent turn against the developer's requested end state, roadmap, and constraints."
            .to_string()
    } else {
        brief.trim().to_string()
    }
}

/// Captures the visible main transcript for a completed turn. Hidden reasoning
/// and sibling branches are intentionally excluded.
pub(super) fn capture_completed_turn(
    acp_thread: &AcpThread,
    user_message_id: ClientUserMessageId,
    cx: &App,
) -> Option<CompletedTurn> {
    let node_id = acp_thread.conversation_tree().active_node().as_u64();
    let mut transcript = String::new();
    for entry in acp_thread.entries() {
        if transcript.len() >= MAX_REVIEW_TRANSCRIPT_BYTES {
            transcript.push_str("\n\n[earlier context omitted]\n");
            break;
        }
        match entry {
            acp_thread::AgentThreadEntry::UserMessage(message) => {
                let reviewer = message.author.is_reviewer();
                transcript.push_str(if reviewer {
                    "\n## Reviewer instruction\n\n"
                } else {
                    "\n## Developer\n\n"
                });
                append_blocks(&mut transcript, message.content.source_blocks(), cx);
            }
            acp_thread::AgentThreadEntry::AssistantMessage(message) => {
                let mut text = String::new();
                for chunk in &message.chunks {
                    if let acp_thread::AssistantMessageChunk::Message { block, .. } = chunk {
                        for block in block.source_blocks() {
                            append_block(&mut text, block);
                        }
                    }
                }
                if !text.trim().is_empty() {
                    transcript.push_str("\n## Assistant\n\n");
                    append_limited(&mut transcript, &text);
                }
            }
            acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                transcript.push_str("\n## Tool call\n\n");
                if let Some(name) = &tool_call.name {
                    transcript.push_str(&format!("Tool: `{name}`\n"));
                }
                if let Some(input) = &tool_call.raw_input {
                    transcript.push_str("Input:\n```json\n");
                    append_limited(
                        &mut transcript,
                        &serde_json::to_string_pretty(input).unwrap_or_default(),
                    );
                    transcript.push_str("\n```\n");
                }
                if let Some(output) = &tool_call.raw_output {
                    transcript.push_str("Output:\n```json\n");
                    let output = serde_json::to_string_pretty(output).unwrap_or_default();
                    append_limited_bytes(&mut transcript, &output, MAX_REVIEW_TOOL_OUTPUT_BYTES);
                    transcript.push_str("\n```\n");
                }
            }
            acp_thread::AgentThreadEntry::ContextCompaction(compaction) => {
                let mut text = String::new();
                append_blocks(&mut text, compaction.summary.source_blocks(), cx);
                if !text.trim().is_empty() {
                    transcript.push_str("\n## Compaction summary\n\n");
                    append_limited(&mut transcript, &text);
                }
            }
            acp_thread::AgentThreadEntry::SessionMessage(message) => {
                transcript.push_str("\n## Session message\n\n");
                append_blocks(&mut transcript, message.content.source_blocks(), cx);
            }
            acp_thread::AgentThreadEntry::Elicitation(_) => {}
        }
    }
    if transcript.trim().is_empty() {
        return None;
    }
    Some(CompletedTurn {
        user_message_id,
        node_id,
        transcript: transcript.into(),
    })
}

fn append_blocks(transcript: &mut String, blocks: &[acp_v2::ContentBlock], _cx: &App) {
    for block in blocks {
        append_block(transcript, block);
    }
}

fn append_block(transcript: &mut String, block: &acp_v2::ContentBlock) {
    match block {
        acp_v2::ContentBlock::Text(text) => {
            append_limited(transcript, &text.text);
        }
        acp_v2::ContentBlock::Image(_) => transcript.push_str("[image]\n"),
        acp_v2::ContentBlock::Audio(_) => transcript.push_str("[audio]\n"),
        acp_v2::ContentBlock::ResourceLink(link) => {
            transcript.push_str(&format!("[resource: {}]\n", link.uri));
        }
        acp_v2::ContentBlock::Resource(_) => transcript.push_str("[embedded resource]\n"),
        _ => {}
    }
}

fn append_limited(transcript: &mut String, text: &str) {
    append_limited_bytes(transcript, text, MAX_REVIEW_TRANSCRIPT_BYTES / 2);
}

fn append_limited_bytes(transcript: &mut String, text: &str, limit: usize) {
    let remaining = MAX_REVIEW_TRANSCRIPT_BYTES.saturating_sub(transcript.len());
    let limit = remaining.min(limit);
    if text.len() <= limit {
        transcript.push_str(text);
        return;
    }
    let boundary = text.floor_char_boundary(limit);
    transcript.push_str(&text[..boundary]);
    transcript.push_str("\n[truncated]\n");
}
