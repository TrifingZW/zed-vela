use std::sync::Arc;

use crate::{AgentTool, DispatchSubmission, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use serde::{Deserialize, Serialize};

/// Terminal tool used by the Dispatch Agent to submit a decision.
pub struct SubmitDispatchTool;

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SubmitDispatchOutput {
    Recorded { recorded: bool },
    Error { error: String },
}

impl From<SubmitDispatchOutput> for LanguageModelToolResultContent {
    fn from(value: SubmitDispatchOutput) -> Self {
        match value {
            SubmitDispatchOutput::Recorded { .. } => {
                "Dispatch decision recorded. End this turn now.".into()
            }
            SubmitDispatchOutput::Error { error } => error.into(),
        }
    }
}

impl AgentTool for SubmitDispatchTool {
    type Input = DispatchSubmission;
    type Output = SubmitDispatchOutput;

    const NAME: &'static str = "submit_dispatch";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => format!("Submit dispatch decision: {}", input.decision.label()).into(),
            Err(_) => "Submit dispatch decision".into(),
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
                .map_err(|error| SubmitDispatchOutput::Error {
                    error: error.to_string(),
                })?;
            input
                .validate()
                .map_err(|error| SubmitDispatchOutput::Error {
                    error: error.to_string(),
                })?;
            Ok(SubmitDispatchOutput::Recorded { recorded: true })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submitting_a_dispatch_ends_the_turn() {
        assert_eq!(SubmitDispatchTool::NAME, "submit_dispatch");
        assert!(SubmitDispatchTool.ends_turn());
    }
}
