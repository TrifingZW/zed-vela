use super::thread_view::{ASSISTANT_MESSAGE_HORIZONTAL_INSET, USER_MESSAGE_HORIZONTAL_INSET};
use super::*;
use acp_thread::DispatcherMessageMeta;
use agent::{AutoDispatchState, DispatchDecision, DispatchOutcome, DispatchOutcomeStatus};
use gpui::{Rgba, rgb, white};
use ui::SpinnerLabel;

const DISPATCH_ACCENT_CONTINUE: u32 = 0x0284c7;

const DISPATCH_CARD_COMPLETE: u32 = 0x15803d;
const DISPATCH_CARD_CONTINUE: u32 = 0x0369a1;
const DISPATCH_CARD_NEEDS_USER: u32 = 0xb45309;
const DISPATCH_CARD_BLOCKED: u32 = 0xb91c1c;
const DISPATCH_CARD_FAILED: u32 = 0xa21caf;
const DISPATCH_CARD_DISPATCHING: u32 = 0x6d28d9;
const DISPATCH_CARD_PAUSED: u32 = 0x475569;
const DISPATCH_CARD_INTERRUPTED: u32 = 0x57534e;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchControl {
    Stop,
    Resume,
}

fn dispatch_control_for_round(
    state: &AutoDispatchState,
    outcome: &DispatchOutcome,
    active_node: u64,
) -> Option<DispatchControl> {
    // History restores the round number but not the live target. The toggle
    // governs future turns, so turning it off does not prevent a manual resume.
    if !state.has_turn || state.round != outcome.round || outcome.node_id != Some(active_node) {
        return None;
    }
    if state.busy {
        return (outcome.status == DispatchOutcomeStatus::Dispatching
            || (state.waiting_for_user && outcome.decision == Some(DispatchDecision::NeedsUser)))
        .then_some(DispatchControl::Stop);
    }
    if state.waiting_for_user || !outcome.can_resume_dispatch() {
        return None;
    }
    Some(DispatchControl::Resume)
}

impl ThreadView {
    pub(super) fn render_auto_dispatch_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(native_thread) = self.as_native_thread(cx) else {
            return Empty.into_any_element();
        };
        if native_thread.read(cx).is_dispatch() || self.parent_session_id.is_some() {
            return Empty.into_any_element();
        }
        let Some(state) = self
            .as_native_connection(cx)
            .and_then(|connection| connection.auto_dispatch_state(&self.session_id, cx))
        else {
            return Empty.into_any_element();
        };
        let enabled = state.enabled;
        let busy = state.busy;
        let accent = Color::Custom(rgb(DISPATCH_ACCENT_CONTINUE).into());

        IconButton::new("auto-dispatch-toggle", IconName::CheckDouble)
            .aria_label("Auto Dispatch")
            .icon_size(IconSize::Small)
            .icon_color(if enabled { accent } else { Color::Muted })
            .toggle_state(enabled)
            .selected_icon_color(Some(accent))
            .tooltip(move |_window, cx| {
                let detail = match (enabled, busy) {
                    (true, true) => "Turning this off won't stop the current round.",
                    (false, true) => "Off for future turns. The current round is still active.",
                    (true, false) => {
                        "After each completed turn, the Dispatch Agent decides whether to continue."
                    }
                    (false, false) => {
                        "Let the Dispatch Agent continue work within the scope you authorized."
                    }
                };
                Tooltip::with_meta("Auto Dispatch", None, detail, cx)
            })
            .on_click(cx.listener(|this, _, _window, cx| {
                let Some(agent) = this
                    .as_native_connection(cx)
                    .map(|connection| connection.0.clone())
                else {
                    return;
                };
                let session_id = this.session_id.clone();
                agent.update(cx, |agent, cx| {
                    if let Err(error) = agent.toggle_auto_dispatch(&session_id, cx) {
                        log::warn!("Could not toggle auto dispatch: {error:#}");
                    }
                });
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn render_auto_dispatch_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(native_thread) = self.as_native_thread(cx) else {
            return Empty.into_any_element();
        };
        if native_thread.read(cx).is_dispatch() || self.parent_session_id.is_some() {
            return Empty.into_any_element();
        }
        let Some(state) = self
            .as_native_connection(cx)
            .and_then(|connection| connection.auto_dispatch_state(&self.session_id, cx))
        else {
            return Empty.into_any_element();
        };
        if !state.enabled {
            return Empty.into_any_element();
        }
        if !self.auto_dispatch_prompt_initialized {
            self.auto_dispatch_prompt_initialized = true;
            if !state.brief.is_empty() {
                self.auto_dispatch_prompt_editor.update(cx, |editor, cx| {
                    editor.set_text(state.brief.clone(), window, cx);
                });
            }
        }

        let accent = rgb(DISPATCH_ACCENT_CONTINUE);
        v_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .pb_1()
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        Icon::new(IconName::CheckDouble)
                            .size(IconSize::XSmall)
                            .color(Color::Custom(accent.into())),
                    )
                    .child(
                        Label::new("Auto Dispatch Prompt")
                            .size(LabelSize::Small)
                            .color(Color::Custom(accent.into())),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .border_2()
                    .border_color(accent)
                    .bg(accent.opacity(0.06))
                    .px_2()
                    .py_1()
                    .child(self.auto_dispatch_prompt_editor.clone()),
            )
            .into_any_element()
    }

    pub(super) fn persist_auto_dispatch_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.as_native_connection(cx) else {
            return;
        };
        let Some(state) = connection.auto_dispatch_state(&self.session_id, cx) else {
            return;
        };
        if !state.enabled {
            return;
        }
        let brief = self.auto_dispatch_prompt_editor.read(cx).text(cx);
        if brief == state.brief {
            return;
        }
        let session_id = self.session_id.clone();
        connection.0.update(cx, |agent, cx| {
            agent.update_auto_dispatch_brief(&session_id, brief, cx);
        });
    }

    pub(super) fn render_dispatch_cards(&self, entry_ix: usize, cx: &Context<Self>) -> AnyElement {
        let Some(native_thread) = self.as_native_thread(cx) else {
            return Empty.into_any_element();
        };
        let native_thread = native_thread.read(cx);
        let outcomes = native_thread.dispatch_outcomes();
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        if outcomes.is_empty()
            || !matches!(
                entries.get(entry_ix),
                Some(AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::ToolCall(_))
            )
        {
            return Empty.into_any_element();
        }
        // Injected context belongs to the preceding prompt. A Dispatch Instruction
        // starts a turn even when replay places it next to another user message.
        let starts_turn =
            |message: &acp_thread::UserMessage| !message.indented || message.author.is_dispatcher();
        let mut latest_turn = true;
        for entry in &entries[entry_ix + 1..] {
            match entry {
                AgentThreadEntry::UserMessage(message) if starts_turn(message) => {
                    latest_turn = false;
                    break;
                }
                AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::ToolCall(_) => {
                    return Empty.into_any_element();
                }
                _ => {}
            }
        }

        let Some(turn_user_id) = entries[..entry_ix]
            .iter()
            .rev()
            .filter_map(AgentThreadEntry::user_message)
            .find(|message| starts_turn(message))
            .and_then(|message| message.client_id.as_ref())
        else {
            return Empty.into_any_element();
        };
        // A reply can belong to an ancestor of the current leaf. Only legacy
        // cards without a recorded node need the message-only fallback.
        let tree = thread.conversation_tree();
        let turn_node = tree.node_for_entry(entry_ix).map(|node| node.as_u64());
        let mut attempts = outcomes
            .iter()
            .filter(|outcome| {
                &outcome.user_message_id == turn_user_id
                    && (outcome.node_id.is_none() || outcome.node_id == turn_node)
            })
            .peekable();
        if attempts.peek().is_none() {
            return Empty.into_any_element();
        }
        let state = if latest_turn
            && !thread.is_switching_conversation_branch()
            && !thread.is_restoring_conversation_tree()
            && !thread.is_observation_closed()
            && !native_thread.is_subagent()
            && !native_thread.is_dispatch()
            && entries
                .iter()
                .rev()
                .find_map(AgentThreadEntry::user_message)
                .is_some_and(|message| {
                    !message.is_optimistic && message.client_id.as_ref() == Some(turn_user_id)
                }) {
            self.as_native_connection(cx)
                .and_then(|connection| connection.auto_dispatch_state(&self.session_id, cx))
        } else {
            None
        };
        let mut cards = v_flex()
            .w_full()
            .gap_2()
            .px(ASSISTANT_MESSAGE_HORIZONTAL_INSET)
            .pt_1p5()
            .mb_1p5();
        while let Some(outcome) = attempts.next() {
            let control = state
                .as_ref()
                .filter(|_| attempts.peek().is_none())
                .and_then(|state| {
                    dispatch_control_for_round(state, outcome, tree.active_node().as_u64())
                })
                .filter(|control| {
                    *control == DispatchControl::Stop
                        || (native_thread.is_turn_complete()
                            && !native_thread.end_turn_at_next_boundary()
                            && thread.status() == ThreadStatus::Idle
                            && !thread.has_unsettled_submissions()
                            && !thread.has_queued_developer_input()
                            && !thread.is_compacting()
                            && !self.is_loading_contents)
                });
            cards = cards.child(self.render_dispatch_outcome(outcome, control, cx));
        }
        cards.into_any_element()
    }

    fn render_dispatch_outcome(
        &self,
        outcome: &DispatchOutcome,
        control: Option<DispatchControl>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (accent, label, icon) = dispatch_presentation(outcome);
        let profile = outcome.profile_id.as_str();
        let round = outcome.round;
        let dispatch_session_id = outcome.dispatch_session_id.clone();
        let server_view = self.server_view.clone();
        let can_stop = control == Some(DispatchControl::Stop);
        let dispatch_in_progress = can_stop && outcome.status == DispatchOutcomeStatus::Dispatching;
        let dispatch_action = if dispatch_in_progress {
            "View live Dispatch session"
        } else {
            "View Dispatch session"
        };
        let stop_agent = self
            .as_native_connection(cx)
            .map(|connection| connection.0.clone());
        let stop_session_id = self.session_id.clone();
        let stop_dispatch_id = outcome.dispatch_id.clone();
        let resume_dispatch_agent = stop_agent.clone();
        let resume_session_id = stop_session_id.clone();
        let resume_dispatch_id = stop_dispatch_id.clone();

        let mut card = v_flex().w_full().gap_2().p_3().bg(accent).text_ui(cx);

        card = card.child(
            h_flex()
                .w_full()
                .justify_between()
                .child(
                    h_flex()
                        .gap_1()
                        .child({
                            if dispatch_in_progress {
                                h_flex()
                                    .w_2()
                                    .justify_center()
                                    .child(
                                        SpinnerLabel::dots()
                                            .size(LabelSize::Small)
                                            .color(Color::Custom(white())),
                                    )
                                    .into_any_element()
                            } else {
                                Icon::new(icon)
                                    .size(IconSize::Small)
                                    .color(Color::Custom(white()))
                                    .into_any_element()
                            }
                        })
                        .child(
                            Label::new(label)
                                .size(LabelSize::Small)
                                .color(Color::Custom(white())),
                        )
                        .child(
                            Label::new(format!("{} · Round {}", profile, round))
                                .size(LabelSize::Small)
                                .color(Color::Custom(white().opacity(0.82))),
                        ),
                )
                .child(
                    h_flex()
                        .gap_0p5()
                        .when(can_stop, |this| {
                            this.child(
                                IconButton::new(
                                    SharedString::from(format!(
                                        "stop-dispatch-{}",
                                        outcome.dispatch_id
                                    )),
                                    IconName::Stop,
                                )
                                .icon_size(IconSize::Small)
                                .icon_color(Color::Custom(white()))
                                .aria_label("Stop dispatch")
                                .hover_background(white().opacity(0.16))
                                .active_background(white().opacity(0.24))
                                .tooltip(Tooltip::text("Stop Dispatch"))
                                .on_click(cx.listener(
                                    move |_, _, _, cx| {
                                        let Some(agent) = stop_agent.as_ref() else {
                                            return;
                                        };
                                        agent.update(cx, |agent, cx| {
                                            if let Err(error) = agent.stop_dispatch(
                                                &stop_session_id,
                                                &stop_dispatch_id,
                                                cx,
                                            ) {
                                                log::warn!("Could not stop dispatch: {error:#}");
                                            }
                                        });
                                    },
                                )),
                            )
                        })
                        .when(control == Some(DispatchControl::Resume), |this| {
                            this.child(
                                IconButton::new(
                                    SharedString::from(format!(
                                        "resume-dispatch-{}",
                                        outcome.dispatch_id
                                    )),
                                    IconName::RotateCw,
                                )
                                .icon_size(IconSize::Small)
                                .icon_color(Color::Custom(white()))
                                .aria_label("Resume dispatch")
                                .hover_background(white().opacity(0.16))
                                .active_background(white().opacity(0.24))
                                .tooltip(Tooltip::text("Resume Dispatch"))
                                .on_click(cx.listener(
                                    move |_, _, _, cx| {
                                        let Some(agent) = resume_dispatch_agent.as_ref() else {
                                            return;
                                        };
                                        agent.update(cx, |agent, cx| {
                                            if let Err(error) = agent.resume_dispatch(
                                                &resume_session_id,
                                                &resume_dispatch_id,
                                                cx,
                                            ) {
                                                log::warn!("Could not resume dispatch: {error:#}");
                                            }
                                        });
                                    },
                                )),
                            )
                        })
                        .child(
                            IconButton::new(
                                SharedString::from(format!(
                                    "open-dispatch-{}",
                                    outcome.dispatch_id
                                )),
                                IconName::ArrowUpRight,
                            )
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Custom(white()))
                            .aria_label(dispatch_action)
                            .hover_background(white().opacity(0.16))
                            .active_background(white().opacity(0.24))
                            .tooltip(move |_window, cx| {
                                Tooltip::with_meta(
                                    dispatch_action,
                                    None,
                                    "Open the Dispatch Agent's history for this attempt.",
                                    cx,
                                )
                            })
                            .on_click(cx.listener(
                                move |_, _, window, cx| {
                                    if let Some(server_view) = server_view.upgrade() {
                                        server_view.update(cx, |view, cx| {
                                            view.open_dispatch_session(
                                                dispatch_session_id.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                },
                            )),
                        ),
                ),
        );

        card = card.child(
            Label::new(outcome.summary.clone())
                .size(LabelSize::Small)
                .color(Color::Custom(white())),
        );

        if let Some(question) = &outcome.question {
            card = card.child(
                Label::new(format!("Question: {question}"))
                    .size(LabelSize::Small)
                    .color(Color::Custom(white())),
            );
        }
        if let Some(answer) = &outcome.answer {
            card = card.child(
                Label::new(format!("Answer: {answer}"))
                    .size(LabelSize::Small)
                    .color(Color::Custom(white().opacity(0.82))),
            );
        }

        card.into_any_element()
    }

    pub(super) fn render_dispatcher_message(
        &self,
        entry_ix: usize,
        message: &acp_thread::UserMessage,
        meta: &DispatcherMessageMeta,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let accent = rgb(DISPATCH_ACCENT_CONTINUE);
        v_flex()
            .id(("dispatcher_message", entry_ix))
            .pt_2()
            .pb_3()
            .px(USER_MESSAGE_HORIZONTAL_INSET)
            .gap_1p5()
            .w_full()
            .child(
                div().relative().w_full().child(
                    div()
                        .w_full()
                        .py_3()
                        .px_2()
                        .rounded_md()
                        .bg(accent.opacity(0.08))
                        .border_2()
                        .border_color(accent)
                        .text_xs()
                        .child(
                            h_flex()
                                .gap_1()
                                .pb_2()
                                .child(
                                    Icon::new(IconName::Eye)
                                        .size(IconSize::XSmall)
                                        .color(Color::Custom(accent.into())),
                                )
                                .child(
                                    Label::new("Dispatch Instruction")
                                        .size(LabelSize::Small)
                                        .color(Color::Custom(accent.into())),
                                )
                                .child(
                                    Label::new(format!("Dispatch Agent · Round {}", meta.round))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child(self.render_message_content(
                            entry_ix,
                            0,
                            &message.content,
                            window,
                            cx,
                        )),
                ),
            )
            .into_any_element()
    }
}

fn dispatch_presentation(outcome: &DispatchOutcome) -> (Rgba, &'static str, IconName) {
    let (accent, label, icon) = match outcome.status {
        DispatchOutcomeStatus::Dispatching => {
            (DISPATCH_CARD_DISPATCHING, "Dispatching", IconName::ZedAgent)
        }
        DispatchOutcomeStatus::Paused => (
            DISPATCH_CARD_PAUSED,
            "Dispatch paused",
            IconName::DebugPause,
        ),
        DispatchOutcomeStatus::Interrupted => (
            DISPATCH_CARD_INTERRUPTED,
            "Dispatch interrupted",
            IconName::Warning,
        ),
        DispatchOutcomeStatus::Final => match (outcome.failed, outcome.decision) {
            (true, _) | (_, None) => (DISPATCH_CARD_FAILED, "Dispatch failed", IconName::Warning),
            (false, Some(DispatchDecision::Complete)) => {
                (DISPATCH_CARD_COMPLETE, "Dispatch complete", IconName::Check)
            }
            (false, Some(DispatchDecision::Continue)) => {
                (DISPATCH_CARD_CONTINUE, "Continue", IconName::ArrowRight)
            }
            (false, Some(DispatchDecision::NeedsUser)) => {
                (DISPATCH_CARD_NEEDS_USER, "Waiting for you", IconName::Info)
            }
            (false, Some(DispatchDecision::Blocked)) => {
                (DISPATCH_CARD_BLOCKED, "Dispatch blocked", IconName::Warning)
            }
        },
    };
    (rgb(accent), label, icon)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_controls_require_a_live_target_on_the_current_branch() {
        let mut state = AutoDispatchState::new();
        state.round = 24;
        let context = agent::DispatchContext {
            parent_session_id: acp_v2::SessionId::new("main"),
            dispatched_user_message_id: acp_thread::ClientUserMessageId::new(),
            branch_id: 7,
            round: state.round,
            profile_id: state.profile_id.clone(),
        };
        let mut card = DispatchOutcome::dispatching(
            "target".into(),
            acp_v2::SessionId::new("attempt"),
            &context,
            None,
        );
        card.status = DispatchOutcomeStatus::Interrupted;
        assert_eq!(dispatch_control_for_round(&state, &card, 7), None);
        state.has_turn = true;
        assert_eq!(dispatch_control_for_round(&state, &card, 8), None);
        assert_eq!(
            dispatch_control_for_round(&state, &card, 7),
            Some(DispatchControl::Resume)
        );
        state.busy = true;
        assert_eq!(dispatch_control_for_round(&state, &card, 7), None);
        card.status = DispatchOutcomeStatus::Dispatching;
        assert_eq!(
            dispatch_control_for_round(&state, &card, 7),
            Some(DispatchControl::Stop)
        );
        state.busy = false;
        card.status = DispatchOutcomeStatus::Paused;
        assert_eq!(
            dispatch_control_for_round(&state, &card, 7),
            Some(DispatchControl::Resume)
        );
        state.round += 1;
        assert_eq!(dispatch_control_for_round(&state, &card, 7), None);
        card.round = state.round;
        assert_eq!(
            dispatch_control_for_round(&state, &card, 7),
            Some(DispatchControl::Resume)
        );
    }
}
