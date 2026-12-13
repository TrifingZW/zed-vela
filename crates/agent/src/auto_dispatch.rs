use acp_thread::ClientUserMessageId;
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::AgentProfileId;
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Metadata key attached to a user message authored by the Dispatch Agent.
pub use acp_thread::DISPATCHER_MESSAGE_META_KEY as DISPATCH_MESSAGE_META_KEY;
pub use acp_thread::DispatcherMessageMeta;
pub const DISPATCH_PROTOCOL_VERSION: u32 = 1;
pub const DISPATCH_DEFAULT_PROFILE: &str = "ask";
pub const MAX_DISPATCH_SUMMARY_BYTES: usize = 16 * 1024;
pub const MAX_DISPATCH_PROMPT_BYTES: usize = 16 * 1024;
pub const MAX_DISPATCH_QUESTION_BYTES: usize = 4 * 1024;
pub const MAX_DISPATCH_OPTIONS: usize = 8;

fn dispatch_protocol_version() -> u32 {
    DISPATCH_PROTOCOL_VERSION
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchDecision {
    Complete,
    Continue,
    NeedsUser,
    Blocked,
}

impl DispatchDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Continue => "continue",
            Self::NeedsUser => "needs_user",
            Self::Blocked => "blocked",
        }
    }
}

/// Submit exactly one decision and end this turn. Only `continue` may supply
/// `next_prompt`. Only `needs_user` may supply `question` and `options`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchSubmission {
    /// Protocol version. Omit it to use the current version.
    #[serde(default = "dispatch_protocol_version")]
    pub version: u32,
    /// Final dispatch decision.
    pub decision: DispatchDecision,
    /// Nonblank summary shown on the dispatch card (at most 16 KiB).
    pub summary: String,
    /// Required for `continue`: one actionable Dispatch Instruction (at most 16 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_prompt: Option<String>,
    /// Required for `needs_user`: one specific question (at most 4 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// Up to eight nonblank choices for `needs_user` (at most 4 KiB each).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

fn validate_text(field: &str, text: &str, max_bytes: usize) -> Result<()> {
    ensure!(text.len() <= max_bytes, "{field} exceeds {max_bytes} bytes");
    ensure!(!text.trim().is_empty(), "{field} cannot be blank");
    ensure!(
        !text
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t')),
        "{field} contains a control character"
    );
    Ok(())
}

impl DispatchSubmission {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == DISPATCH_PROTOCOL_VERSION,
            "unsupported dispatch protocol version"
        );
        validate_text("summary", &self.summary, MAX_DISPATCH_SUMMARY_BYTES)?;
        match self.decision {
            DispatchDecision::Continue => {
                let prompt = self
                    .next_prompt
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("continue requires next_prompt"))?;
                validate_text("next_prompt", prompt, MAX_DISPATCH_PROMPT_BYTES)?;
                ensure!(
                    self.question.is_none(),
                    "continue cannot include a question"
                );
                ensure!(self.options.is_empty(), "continue cannot include options");
            }
            DispatchDecision::NeedsUser => {
                let question = self
                    .question
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("needs_user requires a question"))?;
                validate_text("question", question, MAX_DISPATCH_QUESTION_BYTES)?;
                ensure!(
                    self.next_prompt.is_none(),
                    "needs_user cannot include a next prompt"
                );
                ensure!(
                    self.options.len() <= MAX_DISPATCH_OPTIONS,
                    "too many dispatch question options"
                );
                for option in &self.options {
                    validate_text("option", option, MAX_DISPATCH_QUESTION_BYTES)?;
                }
            }
            DispatchDecision::Complete | DispatchDecision::Blocked => {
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
}

/// Identifies the main conversation and logical dispatch run that a dispatch session belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchContext {
    pub parent_session_id: acp_v2::SessionId,
    #[serde(alias = "reviewed_user_message_id")]
    pub dispatched_user_message_id: ClientUserMessageId,
    pub branch_id: u64,
    pub round: u32,
    pub profile_id: AgentProfileId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchOutcomeStatus {
    #[default]
    Final,
    #[serde(alias = "reviewing")]
    Dispatching,
    Paused,
    Interrupted,
}

/// One dispatch outcome, persisted with the main thread. The UI renders it as a
/// card, and later dispatch rounds use its question and answer as evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchOutcome {
    #[serde(alias = "review_id")]
    pub dispatch_id: String,
    #[serde(alias = "review_session_id")]
    pub dispatch_session_id: acp_v2::SessionId,
    pub user_message_id: ClientUserMessageId,
    pub node_id: Option<u64>,
    pub round: u32,
    pub decision: Option<DispatchDecision>,
    pub summary: String,
    pub next_prompt: Option<String>,
    pub question: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
    pub answer: Option<String>,
    pub profile_id: AgentProfileId,
    pub model_name: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub failed: bool,
    #[serde(default)]
    pub status: DispatchOutcomeStatus,
}

impl DispatchOutcome {
    pub fn is_final(&self) -> bool {
        self.status == DispatchOutcomeStatus::Final
    }

    pub fn can_resume_dispatch(&self) -> bool {
        self.failed
            || matches!(
                self.status,
                DispatchOutcomeStatus::Paused | DispatchOutcomeStatus::Interrupted
            )
    }

    pub fn dispatching(
        dispatch_id: String,
        dispatch_session_id: acp_v2::SessionId,
        context: &DispatchContext,
        model_name: Option<String>,
    ) -> Self {
        Self {
            dispatch_id,
            dispatch_session_id,
            user_message_id: context.dispatched_user_message_id.clone(),
            node_id: Some(context.branch_id),
            round: context.round,
            decision: None,
            summary: "The Dispatch Agent is checking progress…".into(),
            next_prompt: None,
            question: None,
            options: Vec::new(),
            answer: None,
            profile_id: context.profile_id.clone(),
            model_name,
            created_at: Utc::now(),
            failed: false,
            status: DispatchOutcomeStatus::Dispatching,
        }
    }

    pub fn from_submission(
        dispatch_id: String,
        dispatch_session_id: acp_v2::SessionId,
        context: &DispatchContext,
        model_name: Option<String>,
        submission: DispatchSubmission,
    ) -> Result<Self> {
        submission.validate()?;
        Ok(Self {
            dispatch_id,
            dispatch_session_id,
            user_message_id: context.dispatched_user_message_id.clone(),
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
            status: DispatchOutcomeStatus::Final,
        })
    }

    pub fn failed(
        dispatch_id: String,
        dispatch_session_id: acp_v2::SessionId,
        context: &DispatchContext,
        model_name: Option<String>,
        summary: String,
    ) -> Self {
        Self {
            dispatch_id,
            dispatch_session_id,
            user_message_id: context.dispatched_user_message_id.clone(),
            node_id: Some(context.branch_id),
            round: context.round,
            decision: Some(DispatchDecision::Blocked),
            summary,
            next_prompt: None,
            question: None,
            options: Vec::new(),
            answer: None,
            profile_id: context.profile_id.clone(),
            model_name,
            created_at: Utc::now(),
            failed: true,
            status: DispatchOutcomeStatus::Final,
        }
    }
}

/// Mutable, in-memory state for one main session's automatic dispatch loop.
#[derive(Clone, Debug)]
pub struct AutoDispatchState {
    pub enabled: bool,
    pub brief: String,
    pub profile_id: AgentProfileId,
    pub busy: bool,
    pub waiting_for_user: bool,
    pub round: u32,
    pub has_turn: bool,
}

impl AutoDispatchState {
    pub fn new() -> Self {
        Self {
            enabled: false,
            brief: String::new(),
            profile_id: AgentProfileId(DISPATCH_DEFAULT_PROFILE.into()),
            busy: false,
            waiting_for_user: false,
            round: 0,
            has_turn: false,
        }
    }
}

impl Default for AutoDispatchState {
    fn default() -> Self {
        Self::new()
    }
}

/// Persisted opt-in and dispatcher configuration. Runtime status (busy, waiting,
/// round) is deliberately excluded so a restart never resumes a loop.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoDispatchSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub brief: String,
    #[serde(default = "default_dispatch_profile")]
    pub profile_id: AgentProfileId,
}

fn default_dispatch_profile() -> AgentProfileId {
    AgentProfileId(DISPATCH_DEFAULT_PROFILE.into())
}

impl Default for AutoDispatchSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            brief: String::new(),
            profile_id: default_dispatch_profile(),
        }
    }
}

impl AutoDispatchState {
    pub fn from_settings(settings: &AutoDispatchSettings) -> Self {
        Self {
            enabled: settings.enabled,
            brief: settings.brief.clone(),
            profile_id: settings.profile_id.clone(),
            ..Self::new()
        }
    }

    pub fn settings(&self) -> AutoDispatchSettings {
        AutoDispatchSettings {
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

    fn submission(decision: DispatchDecision) -> DispatchSubmission {
        DispatchSubmission {
            version: DISPATCH_PROTOCOL_VERSION,
            decision,
            summary: "summary".into(),
            next_prompt: None,
            question: None,
            options: Vec::new(),
        }
    }

    #[test]
    fn submission_defaults_to_version_one_and_rejects_unknown_fields() -> Result<()> {
        let mut input = serde_json::json!({"decision": "complete", "summary": "Done"});
        let mut result: DispatchSubmission = serde_json::from_value(input.clone())?;
        assert_eq!(result.version, 1);
        result.validate()?;
        result.version += 1;
        assert!(result.validate().is_err());
        input["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<DispatchSubmission>(input).is_err());
        Ok(())
    }

    #[test]
    fn submission_checks_raw_utf8_bytes_before_trimming() -> Result<()> {
        let mut result = submission(DispatchDecision::Continue);
        result.next_prompt = Some("x".repeat(MAX_DISPATCH_PROMPT_BYTES));
        result.summary = "é".repeat(MAX_DISPATCH_SUMMARY_BYTES / 2);
        result.validate()?;
        result.summary.push('x');
        assert!(result.validate().is_err());
        result.summary = "Done".into();
        result.next_prompt = Some(format!("x{}", " ".repeat(MAX_DISPATCH_PROMPT_BYTES)));
        assert!(result.validate().is_err());

        let mut result = submission(DispatchDecision::NeedsUser);
        result.question = Some("?".repeat(MAX_DISPATCH_QUESTION_BYTES));
        result.options = (0..MAX_DISPATCH_OPTIONS)
            .map(|index| index.to_string())
            .collect();
        result.validate()?;
        result.options.push("extra".into());
        assert!(result.validate().is_err());
        result.options = vec!["x".repeat(MAX_DISPATCH_QUESTION_BYTES + 1)];
        assert!(result.validate().is_err());
        result.options.clear();
        result.question = Some(format!("{}?", " ".repeat(MAX_DISPATCH_QUESTION_BYTES)));
        assert!(result.validate().is_err());
        Ok(())
    }

    #[test]
    fn submission_checks_every_text_field() {
        for invalid in ["", " \n\t", "text\0", "a\u{1b}b"] {
            let mut result = submission(DispatchDecision::Complete);
            result.summary = invalid.into();
            assert!(result.validate().is_err());

            let mut result = submission(DispatchDecision::Continue);
            result.next_prompt = Some(invalid.into());
            assert!(result.validate().is_err());

            let mut result = submission(DispatchDecision::NeedsUser);
            result.question = Some(invalid.into());
            assert!(result.validate().is_err());
            result.question = Some("Which one?".into());
            result.options = vec![invalid.into()];
            assert!(result.validate().is_err());
        }
    }

    #[test]
    fn continue_requires_exactly_one_next_prompt() {
        let mut result = submission(DispatchDecision::Continue);
        assert!(result.validate().is_err());
        result.next_prompt = Some("next".into());
        assert!(result.validate().is_ok());
        result.question = Some("question".into());
        assert!(result.validate().is_err());
        result.question = None;
        result.options = vec!["one".into()];
        assert!(result.validate().is_err());
    }

    #[test]
    fn needs_user_requires_a_question_and_rejects_prompts() {
        let mut result = submission(DispatchDecision::NeedsUser);
        assert!(result.validate().is_err());
        result.question = Some("Which approach?".into());
        assert!(result.validate().is_ok());
        result.next_prompt = Some("next".into());
        assert!(result.validate().is_err());
    }

    #[test]
    fn complete_and_blocked_cannot_carry_actions() {
        for decision in [DispatchDecision::Complete, DispatchDecision::Blocked] {
            let mut result = submission(decision);
            assert!(result.validate().is_ok());
            result.next_prompt = Some("next".into());
            assert!(result.validate().is_err());
            result.next_prompt = None;
            result.question = Some("Which?".into());
            assert!(result.validate().is_err());
            result.question = None;
            result.options = vec!["one".into()];
            assert!(result.validate().is_err());
        }
    }

    #[test]
    fn dispatch_message_metadata_round_trips_through_acp_meta() {
        let meta = DispatcherMessageMeta {
            dispatch_id: "dispatch-1".into(),
            dispatch_session_id: SessionId::new("dispatch-session"),
            round: 2,
        };
        let value = serde_json::to_value(&meta).unwrap();
        let decoded: DispatcherMessageMeta = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, meta);
    }

    #[test]
    fn failed_outcome_is_distinct_from_blocked() {
        let context = DispatchContext {
            parent_session_id: SessionId::new("parent"),
            dispatched_user_message_id: ClientUserMessageId::new(),
            branch_id: 4,
            round: 1,
            profile_id: AgentProfileId("ask".into()),
        };
        let outcome = DispatchOutcome::failed(
            "dispatch-id".into(),
            SessionId::new("dispatch-session"),
            &context,
            None,
            "failed".into(),
        );
        assert!(outcome.failed);
        assert_eq!(outcome.decision, Some(DispatchDecision::Blocked));
        assert_eq!(outcome.status, DispatchOutcomeStatus::Final);
    }

    #[test]
    fn dispatching_outcome_has_progress_status() {
        let context = DispatchContext {
            parent_session_id: SessionId::new("parent"),
            dispatched_user_message_id: ClientUserMessageId::new(),
            branch_id: 4,
            round: 1,
            profile_id: AgentProfileId("ask".into()),
        };
        let outcome = DispatchOutcome::dispatching(
            "dispatch-id".into(),
            SessionId::new("dispatch-session"),
            &context,
            None,
        );
        assert!(!outcome.is_final());
        assert_eq!(outcome.status, DispatchOutcomeStatus::Dispatching);
        assert_eq!(outcome.decision, None);
        assert!(outcome.next_prompt.is_none());
    }

    #[test]
    fn dispatcher_author_survives_message_serialization() {
        let message = crate::Message::User(crate::UserMessage {
            id: ClientUserMessageId::new(),
            content: Arc::from([]),
            author: crate::UserMessageAuthor::Dispatcher(DispatcherMessageMeta {
                dispatch_id: "dispatch-1".into(),
                dispatch_session_id: SessionId::new("dispatch-session"),
                round: 2,
            }),
        });
        let encoded = serde_json::to_string(&message).unwrap();
        let decoded: crate::Message = serde_json::from_str(&encoded).unwrap();
        let crate::Message::User(decoded) = decoded else {
            panic!("expected user message");
        };
        assert!(decoded.author.is_dispatcher());
    }

    #[test]
    fn dispatcher_message_author_round_trips() {
        let author = crate::UserMessageAuthor::Dispatcher(DispatcherMessageMeta {
            dispatch_id: "dispatch-1".into(),
            dispatch_session_id: SessionId::new("dispatch-session"),
            round: 3,
        });
        let value = serde_json::to_value(&author).unwrap();
        let decoded: crate::UserMessageAuthor = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, author);
    }
}
