use acp_thread::ClientUserMessageId;
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::AgentProfileId;
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Metadata key attached to a user message authored by the review agent.
pub use acp_thread::REVIEWER_MESSAGE_META_KEY as REVIEW_MESSAGE_META_KEY;
pub use acp_thread::ReviewerMessageMeta;
pub const REVIEW_PROTOCOL_VERSION: u32 = 1;
pub const REVIEW_DEFAULT_PROFILE: &str = "ask";
pub const MAX_REVIEW_SUMMARY_BYTES: usize = 16 * 1024;
pub const MAX_REVIEW_PROMPT_BYTES: usize = 16 * 1024;
pub const MAX_REVIEW_QUESTION_BYTES: usize = 4 * 1024;
pub const MAX_REVIEW_OPTIONS: usize = 8;

fn review_protocol_version() -> u32 {
    REVIEW_PROTOCOL_VERSION
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Complete,
    Continue,
    NeedsUser,
    Blocked,
}

impl ReviewDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Continue => "continue",
            Self::NeedsUser => "needs_user",
            Self::Blocked => "blocked",
        }
    }
}

/// The structured result submitted by a review session through its terminal tool.
///
/// Call this exactly once when the review is complete. `continue` requires
/// `next_prompt`; `needs_user` requires `question`; the other decisions must not
/// carry either.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewSubmission {
    /// Protocol version. Omit it to use the current version.
    #[serde(default = "review_protocol_version")]
    pub version: u32,
    /// Final review decision.
    pub decision: ReviewDecision,
    /// Concise verdict summary shown on the review card.
    pub summary: String,
    /// Required only for `continue`: the next instruction for the main agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_prompt: Option<String>,
    /// Required only for `needs_user`: the question to ask the developer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// Optional choices shown with a `needs_user` question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

impl ReviewSubmission {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == REVIEW_PROTOCOL_VERSION,
            "unsupported review protocol version"
        );
        ensure!(
            !self.summary.trim().is_empty() && self.summary.len() <= MAX_REVIEW_SUMMARY_BYTES,
            "review summary is blank or too large"
        );
        ensure!(
            !self
                .summary
                .chars()
                .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t')),
            "review summary contains a control character"
        );
        match self.decision {
            ReviewDecision::Continue => {
                let prompt = self
                    .next_prompt
                    .as_deref()
                    .map(str::trim)
                    .filter(|prompt| !prompt.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("continue requires a next prompt"))?;
                ensure!(
                    prompt.len() <= MAX_REVIEW_PROMPT_BYTES,
                    "next prompt is too large"
                );
                ensure!(
                    self.question.is_none(),
                    "continue cannot include a question"
                );
                ensure!(self.options.is_empty(), "continue cannot include options");
            }
            ReviewDecision::NeedsUser => {
                let question = self
                    .question
                    .as_deref()
                    .map(str::trim)
                    .filter(|question| !question.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("needs_user requires a question"))?;
                ensure!(
                    question.len() <= MAX_REVIEW_QUESTION_BYTES,
                    "review question is too large"
                );
                ensure!(
                    self.next_prompt.is_none(),
                    "needs_user cannot include a next prompt"
                );
                ensure!(
                    self.options.len() <= MAX_REVIEW_OPTIONS,
                    "too many review question options"
                );
                for option in &self.options {
                    ensure!(
                        !option.trim().is_empty() && option.len() <= MAX_REVIEW_QUESTION_BYTES,
                        "review question option is blank or too large"
                    );
                }
            }
            ReviewDecision::Complete | ReviewDecision::Blocked => {
                ensure!(
                    self.next_prompt.is_none()
                        && self.question.is_none()
                        && self.options.is_empty(),
                    "this decision cannot carry a prompt, question, or options"
                );
            }
        }
        Ok(())
    }

    pub fn next_prompt(&self) -> Option<&str> {
        self.next_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
    }
}

/// Identifies the main conversation and logical review run that a review session belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewContext {
    pub parent_session_id: acp_v2::SessionId,
    pub reviewed_user_message_id: ClientUserMessageId,
    pub branch_id: u64,
    pub round: u32,
    pub profile_id: AgentProfileId,
}

/// Stable metadata used by the UI to render a reviewer-authored user message distinctly.
/// UI lifecycle of one review card. Final review cards keep the submitted
/// decision; progress cards are replaced in place when the review finishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcomeStatus {
    #[default]
    Final,
    Reviewing,
    Paused,
    Interrupted,
}

/// One review outcome, persisted with the main thread as UI-only data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub review_id: String,
    pub review_session_id: acp_v2::SessionId,
    pub user_message_id: ClientUserMessageId,
    pub node_id: Option<u64>,
    pub round: u32,
    pub decision: Option<ReviewDecision>,
    pub summary: String,
    pub next_prompt: Option<String>,
    pub question: Option<String>,
    pub options: Vec<String>,
    pub answer: Option<String>,
    pub profile_id: AgentProfileId,
    pub model_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub failed: bool,
    #[serde(default)]
    pub status: ReviewOutcomeStatus,
}

impl ReviewOutcome {
    pub fn is_final(&self) -> bool {
        self.status == ReviewOutcomeStatus::Final
    }

    pub fn can_resume_review(&self) -> bool {
        self.failed
            || matches!(
                self.status,
                ReviewOutcomeStatus::Paused | ReviewOutcomeStatus::Interrupted
            )
    }

    pub fn reviewing(
        review_id: String,
        review_session_id: acp_v2::SessionId,
        context: &ReviewContext,
        model_name: Option<String>,
    ) -> Self {
        Self {
            review_id,
            review_session_id,
            user_message_id: context.reviewed_user_message_id.clone(),
            node_id: Some(context.branch_id),
            round: context.round,
            decision: None,
            summary: "The reviewer is inspecting the project…".into(),
            next_prompt: None,
            question: None,
            options: Vec::new(),
            answer: None,
            profile_id: context.profile_id.clone(),
            model_name,
            created_at: Utc::now(),
            failed: false,
            status: ReviewOutcomeStatus::Reviewing,
        }
    }

    pub fn from_submission(
        review_id: String,
        review_session_id: acp_v2::SessionId,
        context: &ReviewContext,
        model_name: Option<String>,
        submission: ReviewSubmission,
    ) -> Result<Self> {
        submission.validate()?;
        Ok(Self {
            review_id,
            review_session_id,
            user_message_id: context.reviewed_user_message_id.clone(),
            node_id: Some(context.branch_id),
            round: context.round,
            decision: Some(submission.decision),
            summary: submission.summary,
            next_prompt: submission
                .next_prompt
                .map(|prompt| prompt.trim().to_owned()),
            question: submission
                .question
                .map(|question| question.trim().to_owned()),
            options: submission.options,
            answer: None,
            profile_id: context.profile_id.clone(),
            model_name,
            created_at: Utc::now(),
            failed: false,
            status: ReviewOutcomeStatus::Final,
        })
    }

    pub fn failed(
        review_id: String,
        review_session_id: acp_v2::SessionId,
        context: &ReviewContext,
        model_name: Option<String>,
        summary: String,
    ) -> Self {
        Self {
            review_id,
            review_session_id,
            user_message_id: context.reviewed_user_message_id.clone(),
            node_id: Some(context.branch_id),
            round: context.round,
            decision: Some(ReviewDecision::Blocked),
            summary,
            next_prompt: None,
            question: None,
            options: Vec::new(),
            answer: None,
            profile_id: context.profile_id.clone(),
            model_name,
            created_at: Utc::now(),
            failed: true,
            status: ReviewOutcomeStatus::Final,
        }
    }
}

/// Mutable, in-memory state for one main session's automatic review loop.
#[derive(Clone, Debug)]
pub struct AutoReviewState {
    pub enabled: bool,
    pub brief: String,
    pub profile_id: AgentProfileId,
    pub busy: bool,
    pub waiting_for_user: bool,
    pub round: u32,
    pub has_turn: bool,
}

impl AutoReviewState {
    pub fn new() -> Self {
        Self {
            enabled: false,
            brief: String::new(),
            profile_id: AgentProfileId(REVIEW_DEFAULT_PROFILE.into()),
            busy: false,
            waiting_for_user: false,
            round: 0,
            has_turn: false,
        }
    }
}

impl Default for AutoReviewState {
    fn default() -> Self {
        Self::new()
    }
}

/// Persisted opt-in and reviewer configuration. Runtime status (busy, waiting,
/// round) is deliberately excluded so a restart never resumes a loop.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoReviewSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub brief: String,
    #[serde(default = "default_review_profile")]
    pub profile_id: AgentProfileId,
}

fn default_review_profile() -> AgentProfileId {
    AgentProfileId(REVIEW_DEFAULT_PROFILE.into())
}

impl Default for AutoReviewSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            brief: String::new(),
            profile_id: default_review_profile(),
        }
    }
}

impl AutoReviewState {
    pub fn from_settings(settings: &AutoReviewSettings) -> Self {
        Self {
            enabled: settings.enabled,
            brief: settings.brief.clone(),
            profile_id: settings.profile_id.clone(),
            ..Self::new()
        }
    }

    pub fn settings(&self) -> AutoReviewSettings {
        AutoReviewSettings {
            enabled: self.enabled,
            brief: self.brief.clone(),
            profile_id: self.profile_id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_v2::SessionId;
    use agent_settings::AgentProfileId;
    use std::sync::Arc;

    fn submission(decision: ReviewDecision) -> ReviewSubmission {
        ReviewSubmission {
            version: REVIEW_PROTOCOL_VERSION,
            decision,
            summary: "summary".into(),
            next_prompt: None,
            question: None,
            options: Vec::new(),
        }
    }

    #[test]
    fn continue_requires_exactly_one_next_prompt() {
        let mut result = submission(ReviewDecision::Continue);
        assert!(result.validate().is_err());
        result.next_prompt = Some("next".into());
        assert!(result.validate().is_ok());
        result.question = Some("question".into());
        assert!(result.validate().is_err());
    }

    #[test]
    fn needs_user_requires_a_question_and_rejects_prompts() {
        let mut result = submission(ReviewDecision::NeedsUser);
        assert!(result.validate().is_err());
        result.question = Some("Which approach?".into());
        assert!(result.validate().is_ok());
        result.next_prompt = Some("next".into());
        assert!(result.validate().is_err());
    }

    #[test]
    fn complete_and_blocked_cannot_carry_actions() {
        for decision in [ReviewDecision::Complete, ReviewDecision::Blocked] {
            let mut result = submission(decision);
            assert!(result.validate().is_ok());
            result.next_prompt = Some("next".into());
            assert!(result.validate().is_err());
        }
    }

    #[test]
    fn review_message_metadata_round_trips_through_acp_meta() {
        let meta = ReviewerMessageMeta {
            review_id: "review-1".into(),
            review_session_id: SessionId::new("review-session"),
            round: 2,
        };
        let value = serde_json::to_value(&meta).unwrap();
        let decoded: ReviewerMessageMeta = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, meta);
    }

    #[test]
    fn failed_outcome_is_distinct_from_blocked() {
        let context = ReviewContext {
            parent_session_id: SessionId::new("parent"),
            reviewed_user_message_id: ClientUserMessageId::new(),
            branch_id: 4,
            round: 1,
            profile_id: AgentProfileId("ask".into()),
        };
        let outcome = ReviewOutcome::failed(
            "review-id".into(),
            SessionId::new("review-session"),
            &context,
            None,
            "failed".into(),
        );
        assert!(outcome.failed);
        assert_eq!(outcome.decision, Some(ReviewDecision::Blocked));
        assert_eq!(outcome.status, ReviewOutcomeStatus::Final);
    }

    #[test]
    fn reviewing_outcome_has_progress_status() {
        let context = ReviewContext {
            parent_session_id: SessionId::new("parent"),
            reviewed_user_message_id: ClientUserMessageId::new(),
            branch_id: 4,
            round: 1,
            profile_id: AgentProfileId("ask".into()),
        };
        let outcome = ReviewOutcome::reviewing(
            "review-id".into(),
            SessionId::new("review-session"),
            &context,
            None,
        );
        assert!(!outcome.is_final());
        assert_eq!(outcome.status, ReviewOutcomeStatus::Reviewing);
        assert_eq!(outcome.decision, None);
        assert!(outcome.next_prompt.is_none());
    }

    #[test]
    fn reviewer_author_survives_message_serialization() {
        let message = crate::Message::User(crate::UserMessage {
            id: ClientUserMessageId::new(),
            content: Arc::from([]),
            author: crate::UserMessageAuthor::Reviewer(ReviewerMessageMeta {
                review_id: "review-1".into(),
                review_session_id: SessionId::new("review-session"),
                round: 2,
            }),
        });
        let encoded = serde_json::to_string(&message).unwrap();
        let decoded: crate::Message = serde_json::from_str(&encoded).unwrap();
        let crate::Message::User(decoded) = decoded else {
            panic!("expected user message");
        };
        assert!(decoded.author.is_reviewer());
    }

    #[test]
    fn reviewer_message_author_round_trips() {
        let author = crate::UserMessageAuthor::Reviewer(ReviewerMessageMeta {
            review_id: "review-1".into(),
            review_session_id: SessionId::new("review-session"),
            round: 3,
        });
        let value = serde_json::to_value(&author).unwrap();
        let decoded: crate::UserMessageAuthor = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, author);
    }
}
