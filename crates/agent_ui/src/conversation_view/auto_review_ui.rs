use super::thread_view::{ASSISTANT_MESSAGE_HORIZONTAL_INSET, USER_MESSAGE_HORIZONTAL_INSET};
use super::*;
use agent::{ReviewDecision, ReviewOutcome, ReviewOutcomeStatus, ReviewerMessageMeta};
use gpui::{Rgba, rgb, white};
use ui::SpinnerLabel;

const REVIEW_ACCENT_CONTINUE: u32 = 0x0284c7;

const REVIEW_CARD_COMPLETE: u32 = 0x15803d;
const REVIEW_CARD_CONTINUE: u32 = 0x0369a1;
const REVIEW_CARD_NEEDS_USER: u32 = 0xb45309;
const REVIEW_CARD_BLOCKED: u32 = 0xb91c1c;
const REVIEW_CARD_FAILED: u32 = 0xa21caf;
const REVIEW_CARD_REVIEWING: u32 = 0x6d28d9;
const REVIEW_CARD_PAUSED: u32 = 0x475569;
const REVIEW_CARD_INTERRUPTED: u32 = 0x57534e;

impl ThreadView {
    pub(super) fn render_auto_review_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(native_thread) = self.as_native_thread(cx) else {
            return Empty.into_any_element();
        };
        if native_thread.read(cx).is_review() || self.parent_session_id.is_some() {
            return Empty.into_any_element();
        }
        let Some(state) = self
            .as_native_connection(cx)
            .and_then(|connection| connection.auto_review_state(&self.session_id, cx))
        else {
            return Empty.into_any_element();
        };
        let enabled = state.enabled;
        let busy = state.busy;
        let accent = Color::Custom(rgb(REVIEW_ACCENT_CONTINUE).into());

        IconButton::new("auto-review-toggle", IconName::UserCheck)
            .icon_size(IconSize::Small)
            .icon_color(if enabled { accent } else { Color::Muted })
            .toggle_state(enabled)
            .selected_icon_color(Some(accent))
            .tooltip(move |_window, cx| {
                let detail = if busy {
                    "Automatic review is in progress."
                } else if enabled {
                    "Automatic review is on. Each completed turn is reviewed."
                } else {
                    "Automatically review each completed turn."
                };
                Tooltip::with_meta("Auto Review", None, detail, cx)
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
                    if let Err(error) = agent.toggle_auto_review(&session_id, cx) {
                        log::warn!("Could not toggle auto review: {error:#}");
                    }
                });
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn render_auto_review_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(native_thread) = self.as_native_thread(cx) else {
            return Empty.into_any_element();
        };
        if native_thread.read(cx).is_review() || self.parent_session_id.is_some() {
            return Empty.into_any_element();
        }
        let Some(state) = self
            .as_native_connection(cx)
            .and_then(|connection| connection.auto_review_state(&self.session_id, cx))
        else {
            return Empty.into_any_element();
        };
        if !state.enabled {
            return Empty.into_any_element();
        }
        if !self.auto_review_prompt_initialized {
            self.auto_review_prompt_initialized = true;
            if !state.brief.is_empty() {
                self.auto_review_prompt_editor.update(cx, |editor, cx| {
                    editor.set_text(state.brief.clone(), window, cx);
                });
            }
        }

        let accent = rgb(REVIEW_ACCENT_CONTINUE);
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
                        Icon::new(IconName::UserCheck)
                            .size(IconSize::XSmall)
                            .color(Color::Custom(accent.into())),
                    )
                    .child(
                        Label::new("AUTO REVIEW PROMPT")
                            .size(LabelSize::Small)
                            .color(Color::Custom(accent.into())),
                    )
                    .child(
                        Label::new("Optional instructions for the next review")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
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
                    .child(self.auto_review_prompt_editor.clone()),
            )
            .into_any_element()
    }

    pub(super) fn persist_auto_review_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.as_native_connection(cx) else {
            return;
        };
        let Some(state) = connection.auto_review_state(&self.session_id, cx) else {
            return;
        };
        if !state.enabled {
            return;
        }
        let brief = self.auto_review_prompt_editor.read(cx).text(cx);
        if brief == state.brief {
            return;
        }
        let session_id = self.session_id.clone();
        connection.0.update(cx, |agent, cx| {
            agent.update_auto_review_brief(&session_id, brief, cx);
        });
    }

    fn review_outcomes_for_entry(&self, entry_ix: usize, cx: &App) -> Vec<ReviewOutcome> {
        let Some(native_thread) = self.as_native_thread(cx) else {
            return Vec::new();
        };
        let outcomes = native_thread.read(cx).review_outcomes();
        if outcomes.is_empty() {
            return Vec::new();
        }
        let entries = self.thread.read(cx).entries();
        let Some(AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::ToolCall(_)) =
            entries.get(entry_ix)
        else {
            return Vec::new();
        };
        let next_user = entries
            .iter()
            .skip(entry_ix + 1)
            .position(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
            .map(|offset| entry_ix + 1 + offset)
            .unwrap_or(entries.len());
        let has_later_visible = entries[entry_ix + 1..next_user].iter().any(|entry| {
            matches!(
                entry,
                AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::ToolCall(_)
            )
        });
        if has_later_visible {
            return Vec::new();
        }

        let turn_user_id = entries[..=entry_ix]
            .iter()
            .rev()
            .find_map(|entry| match entry {
                AgentThreadEntry::UserMessage(message) => message.client_id.clone(),
                _ => None,
            });
        let Some(turn_user_id) = turn_user_id else {
            return Vec::new();
        };
        outcomes
            .iter()
            .filter(|outcome| outcome.user_message_id == turn_user_id)
            .cloned()
            .collect()
    }

    pub(super) fn render_review_cards(
        &self,
        entry_ix: usize,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let outcomes = self.review_outcomes_for_entry(entry_ix, cx);
        if outcomes.is_empty() {
            return Empty.into_any_element();
        }
        v_flex()
            .w_full()
            .gap_2()
            .px(ASSISTANT_MESSAGE_HORIZONTAL_INSET)
            .pt_1p5()
            .mb_1p5()
            .children(
                outcomes
                    .into_iter()
                    .map(|outcome| self.render_review_outcome(outcome, window, cx)),
            )
            .into_any_element()
    }

    fn render_review_outcome(
        &self,
        outcome: ReviewOutcome,
        _window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let accent = review_accent(&outcome);
        let label = review_label(&outcome);
        let summary = outcome.summary.clone();
        let question = outcome.question.clone();
        let answer = outcome.answer.clone();
        let profile = outcome.profile_id.as_str().to_string();
        let round = outcome.round;
        let review_session_id = outcome.review_session_id.clone();
        let server_view = self.server_view.clone();
        let review_in_progress = outcome.status == ReviewOutcomeStatus::Reviewing;
        let icon = review_icon(&outcome);
        let can_stop = review_in_progress
            || (outcome.status == ReviewOutcomeStatus::Final
                && !outcome.failed
                && outcome.decision == Some(ReviewDecision::NeedsUser));
        let latest_user_message_id =
            self.thread
                .read(cx)
                .entries()
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    AgentThreadEntry::UserMessage(message) if !message.author.is_reviewer() => {
                        message.client_id.clone()
                    }
                    _ => None,
                });
        let can_resume_review = outcome.can_resume_review()
            && latest_user_message_id.as_ref() == Some(&outcome.user_message_id);
        let review_action = if review_in_progress {
            "View live review session"
        } else {
            "View review session"
        };
        let stop_agent = self
            .as_native_connection(cx)
            .map(|connection| connection.0.clone());
        let stop_session_id = self.session_id.clone();
        let stop_review_id = outcome.review_id.clone();
        let resume_review_agent = stop_agent.clone();
        let resume_review_session_id = stop_session_id.clone();
        let resume_review_id = stop_review_id.clone();

        let mut card = v_flex().w_full().gap_2().p_3().bg(accent).text_ui(cx);

        card = card.child(
            h_flex()
                .w_full()
                .justify_between()
                .child(
                    h_flex()
                        .gap_1()
                        .child({
                            if review_in_progress {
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
                                        "stop-review-{}",
                                        outcome.review_id
                                    )),
                                    IconName::Stop,
                                )
                                .icon_size(IconSize::Small)
                                .icon_color(Color::Custom(white()))
                                .aria_label("Stop review")
                                .hover_background(white().opacity(0.16))
                                .active_background(white().opacity(0.24))
                                .tooltip(Tooltip::text("Stop Review"))
                                .on_click(cx.listener(
                                    move |_, _, _, cx| {
                                        let Some(agent) = stop_agent.as_ref() else {
                                            return;
                                        };
                                        let review_id = stop_review_id.clone();
                                        let session_id = stop_session_id.clone();
                                        agent.update(cx, |agent, cx| {
                                            if let Err(error) =
                                                agent.stop_review(&session_id, &review_id, cx)
                                            {
                                                log::warn!("Could not stop review: {error:#}");
                                            }
                                        });
                                    },
                                )),
                            )
                        })
                        .when(can_resume_review, |this| {
                            this.child(
                                IconButton::new(
                                    SharedString::from(format!(
                                        "resume-review-{}",
                                        outcome.review_id
                                    )),
                                    IconName::RotateCw,
                                )
                                .icon_size(IconSize::Small)
                                .icon_color(Color::Custom(white()))
                                .aria_label("Resume review")
                                .hover_background(white().opacity(0.16))
                                .active_background(white().opacity(0.24))
                                .tooltip(Tooltip::text("Resume Review"))
                                .on_click(cx.listener(
                                    move |_, _, _, cx| {
                                        let Some(agent) = resume_review_agent.as_ref() else {
                                            return;
                                        };
                                        let review_id = resume_review_id.clone();
                                        let session_id = resume_review_session_id.clone();
                                        agent.update(cx, |agent, cx| {
                                            if let Err(error) =
                                                agent.resume_review(&session_id, &review_id, cx)
                                            {
                                                log::warn!("Could not resume review: {error:#}");
                                            }
                                        });
                                    },
                                )),
                            )
                        })
                        .child(
                            IconButton::new(
                                SharedString::from(format!("open-review-{}", outcome.review_id)),
                                IconName::ArrowUpRight,
                            )
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Custom(white()))
                            .aria_label(review_action)
                            .hover_background(white().opacity(0.16))
                            .active_background(white().opacity(0.24))
                            .tooltip(move |_window, cx| {
                                Tooltip::with_meta(
                                    review_action,
                                    None,
                                    "Open the reviewer's full history.",
                                    cx,
                                )
                            })
                            .on_click(cx.listener(
                                move |_, _, window, cx| {
                                    if let Some(server_view) = server_view.upgrade() {
                                        server_view.update(cx, |view, cx| {
                                            view.open_review_session(
                                                review_session_id.clone(),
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
            Label::new(summary)
                .size(LabelSize::Small)
                .color(Color::Custom(white())),
        );

        if outcome.decision == Some(ReviewDecision::Continue) && outcome.next_prompt.is_some() {
            card = card.child(
                Label::new("The next instruction is below as a reviewer-authored message.")
                    .size(LabelSize::Small)
                    .color(Color::Custom(white().opacity(0.82))),
            );
        }

        if let Some(question) = question {
            card = card.child(
                Label::new(format!("Question: {question}"))
                    .size(LabelSize::Small)
                    .color(Color::Custom(white())),
            );
        }
        if let Some(answer) = answer {
            card = card.child(
                Label::new(format!("Answer: {answer}"))
                    .size(LabelSize::Small)
                    .color(Color::Custom(white().opacity(0.82))),
            );
        }

        card.into_any_element()
    }

    pub(super) fn render_reviewer_message(
        &self,
        entry_ix: usize,
        message: &acp_thread::UserMessage,
        meta: &ReviewerMessageMeta,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let accent = rgb(REVIEW_ACCENT_CONTINUE);
        v_flex()
            .id(("reviewer_message", entry_ix))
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
                                    Label::new("REVIEWER INSTRUCTION")
                                        .size(LabelSize::Small)
                                        .color(Color::Custom(accent.into())),
                                )
                                .child(
                                    Label::new(format!("Round {}", meta.round))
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

pub(super) fn review_meta(message: &acp_thread::UserMessage) -> Option<ReviewerMessageMeta> {
    match &message.author {
        acp_thread::UserMessageAuthor::Reviewer(meta) => Some(meta.clone()),
        acp_thread::UserMessageAuthor::Developer => None,
    }
}

fn review_accent(outcome: &ReviewOutcome) -> Rgba {
    match outcome.status {
        ReviewOutcomeStatus::Reviewing => return rgb(REVIEW_CARD_REVIEWING),
        ReviewOutcomeStatus::Paused => return rgb(REVIEW_CARD_PAUSED),
        ReviewOutcomeStatus::Interrupted => return rgb(REVIEW_CARD_INTERRUPTED),
        ReviewOutcomeStatus::Final => {}
    }
    if outcome.failed {
        return rgb(REVIEW_CARD_FAILED);
    }
    match outcome.decision.unwrap_or(ReviewDecision::Blocked) {
        ReviewDecision::Complete => rgb(REVIEW_CARD_COMPLETE),
        ReviewDecision::Continue => rgb(REVIEW_CARD_CONTINUE),
        ReviewDecision::NeedsUser => rgb(REVIEW_CARD_NEEDS_USER),
        ReviewDecision::Blocked => rgb(REVIEW_CARD_BLOCKED),
    }
}

fn review_label(outcome: &ReviewOutcome) -> &'static str {
    match outcome.status {
        ReviewOutcomeStatus::Reviewing => return "REVIEWING",
        ReviewOutcomeStatus::Paused => return "REVIEW PAUSED",
        ReviewOutcomeStatus::Interrupted => return "REVIEW INTERRUPTED",
        ReviewOutcomeStatus::Final => {}
    }
    if outcome.failed {
        return "REVIEW FAILED";
    }
    match outcome.decision.unwrap_or(ReviewDecision::Blocked) {
        ReviewDecision::Complete => "REVIEW COMPLETE",
        ReviewDecision::Continue => "REVIEW CONTINUE",
        ReviewDecision::NeedsUser => "REVIEW NEEDS USER",
        ReviewDecision::Blocked => "REVIEW BLOCKED",
    }
}

fn review_icon(outcome: &ReviewOutcome) -> IconName {
    match outcome.status {
        ReviewOutcomeStatus::Reviewing => return IconName::ZedAgent,
        ReviewOutcomeStatus::Paused => return IconName::DebugPause,
        ReviewOutcomeStatus::Interrupted => return IconName::Warning,
        ReviewOutcomeStatus::Final => {}
    }
    if outcome.failed {
        return IconName::Warning;
    }
    match outcome.decision.unwrap_or(ReviewDecision::Blocked) {
        ReviewDecision::Complete => IconName::Check,
        ReviewDecision::Continue => IconName::ArrowRight,
        ReviewDecision::NeedsUser => IconName::Info,
        ReviewDecision::Blocked => IconName::Warning,
    }
}
