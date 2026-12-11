use std::sync::Arc;

use crate::{
    AgentTool, ToolCallEventStream, ToolInput,
    auto_review::{REVIEW_PROTOCOL_VERSION, ReviewSubmission},
};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use serde::{Deserialize, Serialize};

/// Terminal tool used by a review session to publish its structured verdict.
pub struct SubmitReviewTool;

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SubmitReviewOutput {
    Recorded { recorded: bool },
    Error { error: String },
}

impl From<SubmitReviewOutput> for LanguageModelToolResultContent {
    fn from(value: SubmitReviewOutput) -> Self {
        match value {
            SubmitReviewOutput::Recorded { .. } => {
                "The review verdict was recorded. End the review turn now.".into()
            }
            SubmitReviewOutput::Error { error } => error.into(),
        }
    }
}

impl AgentTool for SubmitReviewTool {
    type Input = ReviewSubmission;
    type Output = SubmitReviewOutput;

    const NAME: &'static str = "submit_review";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => format!("Submit review: {:?}", input.decision).into(),
            Err(_) => "Submit review".into(),
        }
    }

    fn allow_in_restricted_mode() -> bool {
        true
    }

    fn ends_turn(&self) -> bool {
        true
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |_cx| {
            let input = input
                .recv()
                .await
                .map_err(|error| SubmitReviewOutput::Error {
                    error: error.to_string(),
                })?;
            if input.version != REVIEW_PROTOCOL_VERSION {
                return Err(SubmitReviewOutput::Error {
                    error: "Unsupported review protocol version.".into(),
                });
            }
            input
                .validate()
                .map_err(|error| SubmitReviewOutput::Error {
                    error: error.to_string(),
                })?;
            Ok(SubmitReviewOutput::Recorded { recorded: true })
        })
    }
}
