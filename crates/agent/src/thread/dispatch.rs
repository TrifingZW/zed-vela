use super::*;
use crate::DispatchSubmission;
use anyhow::{Context as _, bail, ensure};
use language_model::LanguageModelProvider;
use std::any::TypeId;
use std::rc::Rc;

const BRIEF_PROMPT: &str = include_str!("../prompts/dispatch_brief_prompt.txt");

#[derive(Clone, Debug)]
pub(crate) enum DispatchPause {
    Budget(String),
    NewTurn(String),
}

impl DispatchPause {
    pub(crate) fn new_turn(message: String) -> anyhow::Error {
        Self::NewTurn(message).into()
    }

    pub(crate) fn requires_new_turn(&self) -> bool {
        matches!(self, Self::NewTurn(_))
    }
}

impl std::fmt::Display for DispatchPause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget(reason) => write!(
                formatter,
                "{reason}. Adjust the model budget or dispatch prompt before resuming."
            ),
            Self::NewTurn(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for DispatchPause {}

#[derive(PartialEq, Eq)]
pub(crate) struct DispatchBudget {
    model: (LanguageModelProviderId, LanguageModelId),
    input: u64,
    total: Option<u64>,
    output: Option<u64>,
    prompt: String,
}

#[derive(Default)]
pub(super) struct DispatchState {
    pub(super) source: Option<Rc<DispatchSource>>,
    pub(super) submission: Option<DispatchSubmission>,
    evidence: Option<String>,
    prefix: Option<Box<LanguageModelRequest>>,
    model: Option<(LanguageModelProviderId, LanguageModelId)>,
    requests: usize,
}

pub(crate) struct DispatchSource {
    provider: Arc<dyn LanguageModelProvider>,
    model: LanguageModel,
    request: LanguageModelRequest,
    final_reply: String,
}

impl DispatchSource {
    pub(crate) fn final_reply(&self) -> &str {
        &self.final_reply
    }

    fn brief_request(&self) -> LanguageModelRequest {
        let mut request = self.request.clone();
        // Preserve provider cache affinity without reusing the main transport session.
        if request.prompt_cache_key.is_none() {
            request.prompt_cache_key = request.thread_id.clone();
        }
        request.thread_id = Some(Uuid::new_v4().to_string());
        request.prompt_id = Some(PromptId::new().to_string());
        request.intent = Some(CompletionIntent::ThreadContextSummarization);
        request.compact_at_tokens = None;
        request.messages.push(user_text(BRIEF_PROMPT.to_owned()));
        request
    }

    pub(crate) async fn generate_brief(&self, cx: &mut AsyncApp) -> Result<String> {
        let request = self.brief_request();
        let tokens = self
            .provider
            .count_input_tokens(&self.model, request.clone(), cx)
            .await?;
        let input = match tokens {
            Some(tokens) => tokens,
            None => estimate_request(&request)?,
        };
        check_capacity(
            &self.model,
            request.effective_max_output_tokens(self.model.max_output_tokens()),
            input,
        )?;
        let mut cost = RequestLog::new("brief", 1, &self.model);
        let mut events = self
            .provider
            .stream_completion(&self.model, request, cx)
            .await?;
        let mut brief = Brief::default();
        while let Some(event) = events.next().await {
            let event = event?;
            cost.observe(&event);
            brief.push(event)?;
        }
        brief.finish()
    }
}

#[derive(Default)]
struct Brief {
    text: String,
    ended: bool,
}

impl Brief {
    fn push(&mut self, event: LanguageModelCompletionEvent) -> Result<()> {
        use LanguageModelCompletionEvent::*;
        match event {
            UsageUpdate(_) => {}
            _ if self.ended => bail!("Unexpected content after Dispatch Brief stop"),
            Text(text) => self.text.push_str(&text),
            Stop(StopReason::EndTurn) => self.ended = true,
            Stop(reason) => bail!("Dispatch Brief did not finish normally: {reason:?}"),
            ToolUse(_) | ToolUseJsonParseError { .. } => {
                bail!("Dispatch Brief attempted a tool call")
            }
            Compaction(_) => bail!("Unexpected compaction during Dispatch Brief"),
            Started
            | Queued { .. }
            | StartMessage { .. }
            | Thinking { .. }
            | RedactedThinking { .. }
            | ReasoningDetails(_)
            | InputTransformations(_) => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<String> {
        ensure!(
            self.ended,
            "Dispatch Brief stream ended without a stop reason"
        );
        ensure!(!self.text.trim().is_empty(), "Empty Dispatch Brief");
        Ok(self.text)
    }
}

// Usage updates are cumulative, and some providers only send a subset on each event.
struct RequestLog {
    stage: &'static str,
    number: usize,
    started: Instant,
    model: String,
    usage: Option<TokenUsage>,
}

impl RequestLog {
    fn new(stage: &'static str, number: usize, model: &LanguageModel) -> Self {
        Self {
            stage,
            number,
            started: Instant::now(),
            model: format!("{}/{}", model.provider_id(), model.id().0),
            usage: None,
        }
    }

    fn observe(&mut self, event: &LanguageModelCompletionEvent) {
        if let LanguageModelCompletionEvent::UsageUpdate(update) = event {
            let usage = self.usage.get_or_insert_with(TokenUsage::default);
            usage.input_tokens = usage.input_tokens.max(update.input_tokens);
            usage.output_tokens = usage.output_tokens.max(update.output_tokens);
            usage.cache_read_input_tokens = usage
                .cache_read_input_tokens
                .max(update.cache_read_input_tokens);
            usage.cache_creation_input_tokens = usage
                .cache_creation_input_tokens
                .max(update.cache_creation_input_tokens);
        }
    }
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        // TokenUsage does not distinguish missing cache counters from a reported zero.
        log::info!(
            "Auto Dispatch {} request={} model={} elapsed={:?} input={:?} output={:?} cache_read={:?} cache_write={:?}",
            self.stage,
            self.number,
            self.model,
            self.started.elapsed(),
            self.usage.map(|usage| usage.input_tokens),
            self.usage.map(|usage| usage.output_tokens),
            self.usage
                .map(|usage| usage.cache_read_input_tokens)
                .filter(|count| *count != 0),
            self.usage
                .map(|usage| usage.cache_creation_input_tokens)
                .filter(|count| *count != 0)
        );
    }
}

fn user_text(text: String) -> LanguageModelRequestMessage {
    LanguageModelRequestMessage {
        role: Role::User,
        content: vec![MessageContent::Text(text)],
        cache: false,
        reasoning_details: None,
    }
}

fn check_capacity(model: &LanguageModel, output: Option<u64>, input: u64) -> Result<()> {
    let capacity =
        compaction_input_capacity(model.max_input_tokens(), model.max_total_tokens(), output);
    ensure!(
        output != Some(0) && capacity > 0 && input <= capacity,
        DispatchPause::Budget(format!(
            "Auto Dispatch input requires {input} tokens, available {capacity}"
        ))
    );
    Ok(())
}

// Synchronous preflight and fallback for providers without a counter. Include tool schemas,
// framing, opaque reasoning, images and tool results, not just the visible conversation.
fn estimate(value: &impl Serialize) -> Result<u64> {
    let encoded = serde_json::to_string(value)?;
    let ascii = encoded.bytes().filter(u8::is_ascii).count();
    Ok((ascii.div_ceil(3) + (encoded.len() - ascii).div_ceil(2)) as u64)
}

fn estimate_request(request: &LanguageModelRequest) -> Result<u64> {
    Ok(estimate(&request.messages)?.saturating_add(estimate(&request.tools)?))
}

pub(super) fn check_request_capacity(
    model: &LanguageModel,
    request: &LanguageModelRequest,
    reserve: u64,
) -> Result<()> {
    check_capacity(
        model,
        request.effective_max_output_tokens(model.max_output_tokens()),
        estimate_request(request)?.saturating_add(reserve),
    )
}

impl Thread {
    pub(crate) fn dispatch_budget(&self, prompt: &str, cx: &App) -> Option<DispatchBudget> {
        let model = self.model()?;
        let output = LanguageModelRegistry::read_global(cx)
            .model_override_for(&model.provider_id, &model.id)
            .and_then(|settings| settings.max_output_tokens)
            .or_else(|| model.max_output_tokens());
        Some(DispatchBudget {
            model: (model.provider_id(), model.id()),
            input: model.max_input_tokens(),
            total: model.max_total_tokens(),
            output,
            prompt: prompt.trim().to_owned(),
        })
    }

    pub(crate) fn take_dispatch_source(&mut self) -> Option<Rc<DispatchSource>> {
        self.dispatch.source.take()
    }

    pub(super) fn capture_dispatch_source(
        &mut self,
        model: LanguageModel,
        provider: Arc<dyn LanguageModelProvider>,
        snapshot: Option<LanguageModelRequest>,
        boundary: usize,
        intent: CompletionIntent,
        cx: &App,
    ) {
        let Some(reply) = self.messages.get(boundary..) else {
            return;
        };
        if reply
            .iter()
            .any(|message| !matches!(message.as_ref(), Message::Agent(_)))
        {
            return;
        }
        let mut request = match snapshot {
            Some(request) => request,
            None => {
                // Enabled during streaming. Rebuild only the history preceding this response.
                let Some(request) = self
                    .completion_request_until(intent, Some(boundary), cx)
                    .log_err()
                else {
                    return;
                };
                request
            }
        };
        let mut final_reply = String::new();
        for message in reply {
            for assistant in message.to_request() {
                if assistant.role != Role::Assistant {
                    return;
                }
                for content in &assistant.content {
                    if let MessageContent::Text(text) = content {
                        final_reply.push_str(text);
                    }
                }
                request.messages.push(assistant);
            }
        }
        self.dispatch.source = Some(Rc::new(DispatchSource {
            provider,
            model,
            request,
            final_reply,
        }));
    }

    pub(crate) fn dispatch_authority(&self) -> String {
        authority(&self.messages)
    }

    // Use the native retention boundary, not a search for user-provided text
    // in the effective request. A partial record cannot suppress a handoff.
    pub(crate) fn dispatch_user_history(&self) -> impl Iterator<Item = (&UserMessage, bool)> {
        let boundary = latest_compaction_message_ix_before(&self.messages, self.messages.len());
        let mut retained = boundary.unwrap_or(0);
        if let Some(index) = boundary
            && matches!(
                self.messages[index].as_ref(),
                Message::Compaction(CompactionInfo::Summary(_))
            )
        {
            let mut remaining = COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET;
            for (index, message) in self.messages[..index].iter().enumerate().rev() {
                let Message::User(user) = message.as_ref() else {
                    continue;
                };
                let Some(bytes) = remaining.checked_sub(user_message_byte_len(&user.to_request()))
                else {
                    break;
                };
                remaining = bytes;
                retained = index;
            }
        }
        self.messages
            .iter()
            .enumerate()
            .filter_map(move |(index, message)| match message.as_ref() {
                Message::User(user) => Some((user, index >= retained)),
                _ => None,
            })
    }

    pub(crate) fn check_dispatch_handoff(&self, text: &str, cx: &App) -> Result<()> {
        ensure!(
            !self.is_dispatch() && !self.is_subagent(),
            "Expected a main thread"
        );
        ensure!(!text.trim().is_empty(), "Empty Dispatch Instruction");
        let model = self.model().context("No main model configured")?;
        let mut messages = self.messages.clone();
        messages.push(Arc::new(Message::User(UserMessage {
            id: ClientUserMessageId::new(),
            author: UserMessageAuthor::Dispatcher(DispatcherMessageMeta {
                dispatch_id: Uuid::new_v4().to_string(),
                dispatch_session_id: acp_v2::SessionId::new(Uuid::new_v4().to_string()),
                round: u32::MAX,
            }),
            content: Arc::from([UserMessageContent::Text(text.to_owned())]),
        })));
        // The user may have changed model, profile or tool settings while the
        // Dispatch Agent was working. Rebuild the next request's system prefix.
        let tools = self.enabled_tools(cx);
        let names = tools.keys().cloned().collect();
        let mut history = self.build_request_messages_until(names, 0, cx);
        if !extend_handoff_history(&messages, &mut history, messages.len()) {
            extend_request_history_until(&messages, &mut history, messages.len());
        }
        let mut required =
            estimate(&history)?.saturating_add(estimate(&build_request_tools(&tools, cx))?);
        if let Some(usage) = self.context_usage {
            let measured = total_input_tokens(usage).saturating_add(usage.output_tokens);
            required = required.max(measured.saturating_add(estimate(&history.last())?));
        }
        let output = self
            .dispatch_budget("", cx)
            .context("No main model configured")?
            .output;
        check_capacity(model, output, required)
    }

    pub(crate) fn set_dispatch_evidence(&mut self, evidence: String) {
        if self.is_dispatch() && self.dispatch.requests == 0 && self.dispatch.evidence.is_none() {
            self.dispatch.evidence = Some(evidence);
        }
    }

    pub(crate) fn take_dispatch_submission(&mut self) -> Option<DispatchSubmission> {
        self.dispatch.submission.take()
    }
}

fn authority(messages: &[Arc<Message>]) -> String {
    let mut result = String::new();
    for message in messages {
        let Message::User(user) = message.as_ref() else {
            continue;
        };
        if user.author != UserMessageAuthor::Developer {
            continue;
        }
        let text: String = user
            .content
            .iter()
            .filter_map(|item| match item {
                UserMessageContent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if text.trim().is_empty() {
            continue;
        }
        // Only structural authorship is trusted. Quoted markup cannot create another record.
        let record = serde_json::json!({"message_id": user.id, "text": text});
        result.push_str(
            &record
                .to_string()
                .replace('<', "\\u003c")
                .replace('>', "\\u003e"),
        );
        result.push('\n');
    }
    result
}

// Use the same retention boundary as ordinary summary history. Replace a partially
// retained developer message rather than repeating its leading fragment as authority.
// A compaction can also land after the Dispatch Instruction while the main agent
// runs tools; the instruction is then carried by the retention window, so the
// restored developer authority must be attached to that instruction wherever it
// ends up in the rebuilt history.
pub(super) fn extend_handoff_history(
    messages: &[Arc<Message>],
    output: &mut Vec<LanguageModelRequestMessage>,
    end: usize,
) -> bool {
    let end = end.min(messages.len());
    let Some(dispatch_index) = messages[..end]
        .iter()
        .rposition(|message| matches!(message.as_ref(), Message::User(_)))
    else {
        return false;
    };
    let Some(dispatch_message) = messages.get(dispatch_index) else {
        return false;
    };
    let Message::User(dispatch_user) = dispatch_message.as_ref() else {
        return false;
    };
    let UserMessageAuthor::Dispatcher(dispatch_meta) = &dispatch_user.author else {
        return false;
    };
    // Without a compaction the ordinary history already contains the instruction
    // and every developer message, so there is nothing to restore.
    let Some(boundary) = latest_compaction_message_ix_before(messages, end) else {
        return false;
    };
    let mut missing_end = boundary;
    if matches!(
        messages[boundary].as_ref(),
        Message::Compaction(CompactionInfo::Summary(_))
    ) {
        let retained = retained_user_request_messages_before(messages, boundary);
        let mut originals =
            messages[..boundary]
                .iter()
                .enumerate()
                .rev()
                .filter_map(|(index, message)| match message.as_ref() {
                    Message::User(user) if !user.content.is_empty() => Some((index, user)),
                    _ => None,
                });
        let mut partial = false;
        for message in retained.iter().rev() {
            let Some((index, user)) = originals.next() else {
                break;
            };
            if *message != user.to_request() {
                partial = true;
                break;
            }
            missing_end = index;
        }
        output.extend(retained.into_iter().skip(usize::from(partial)));
    }
    output.extend(
        messages[boundary..end]
            .iter()
            .flat_map(|message| message.to_request()),
    );
    let missing = authority(&messages[..missing_end]);
    if missing.is_empty() {
        return true;
    }
    let supplement = format!(
        "Original developer messages missing after compaction (JSON lines, chronological; later corrections take precedence):\n{missing}"
    );
    // Match the instruction by its own attribution tag so a history that holds
    // several dispatch rounds only receives the authority for this one.
    let instruction_tag = format!(
        "<dispatcher_instruction round=\"{}\" dispatch_session=\"{}\">",
        dispatch_meta.round, dispatch_meta.dispatch_session_id
    );
    let instruction_ix = output.iter().rposition(|message| {
        message.role == Role::User
            && message.content.iter().any(|content| {
                matches!(content, MessageContent::Text(text) if text.starts_with(&instruction_tag))
            })
    });
    if let Some(instruction) = instruction_ix.and_then(|index| output.get_mut(index)) {
        instruction.content.push(MessageContent::Text(supplement));
    } else if let Some(mut instruction) = messages
        .get(dispatch_index)
        .and_then(|message| message.to_request().into_iter().next())
    {
        instruction.content.push(MessageContent::Text(supplement));
        output.push(instruction);
    }
    true
}

pub(super) fn allowed_tool<T: AgentTool>() -> bool {
    let id = TypeId::of::<T>();
    [
        TypeId::of::<ReadFileTool>(),
        TypeId::of::<FindPathTool>(),
        TypeId::of::<ListDirectoryTool>(),
        TypeId::of::<GrepTool>(),
        TypeId::of::<FindReferencesTool>(),
        TypeId::of::<GoToDefinitionTool>(),
        TypeId::of::<SubmitDispatchTool>(),
    ]
    .contains(&id)
}

pub(super) fn allowed_name(name: &str) -> bool {
    matches!(
        name,
        ReadFileTool::NAME
            | FindPathTool::NAME
            | ListDirectoryTool::NAME
            | GrepTool::NAME
            | FindReferencesTool::NAME
            | GoToDefinitionTool::NAME
            | SubmitDispatchTool::NAME
    )
}

impl DispatchState {
    pub(super) fn inject_evidence(&self, messages: &mut [LanguageModelRequestMessage]) {
        if let Some(prefix) = &self.prefix
            && let (Some(system), Some(original)) = (messages.first_mut(), prefix.messages.first())
        {
            *system = original.clone();
        }
        if let Some(evidence) = &self.evidence
            && let Some(first) = messages
                .iter_mut()
                .find(|message| message.role == Role::User)
        {
            first.content.push(MessageContent::Text(evidence.clone()));
            first.cache = true;
        }
    }

    pub(super) fn check_request(
        &self,
        model: &LanguageModel,
        request: &LanguageModelRequest,
    ) -> Result<()> {
        if let Some(prefix) = &self.prefix {
            ensure!(
                self.model.as_ref() == Some(&(model.provider_id(), model.id()))
                    && request.tools == prefix.tools
                    && request.messages.starts_with(&prefix.messages)
                    && request.thinking_allowed == prefix.thinking_allowed
                    && request.thinking_effort == prefix.thinking_effort,
                "Dispatch Agent model, tools or conversation prefix changed"
            );
        }
        Ok(())
    }
}

#[derive(Default)]
struct DispatchResponse {
    events: Vec<LanguageModelCompletionEvent>,
    tools: IndexMap<LanguageModelToolUseId, LanguageModelToolUse>,
    stopped: bool,
}

impl DispatchResponse {
    fn push(&mut self, event: LanguageModelCompletionEvent) -> Result<()> {
        use LanguageModelCompletionEvent::*;
        match event {
            UsageUpdate(_) => self.events.push(event),
            _ if self.stopped => bail!("Unexpected event after dispatch stop"),
            Stop(StopReason::EndTurn | StopReason::ToolUse) => self.stopped = true,
            Stop(reason) => bail!("Dispatch Agent stopped abnormally: {reason:?}"),
            ToolUse(call) => {
                ensure!(
                    allowed_name(&call.name),
                    "Forbidden dispatch tool: {}",
                    call.name
                );
                if let Some(previous) = self.tools.get(&call.id) {
                    ensure!(
                        !previous.is_input_complete && previous.name == call.name,
                        "Duplicate or conflicting dispatch tool call"
                    );
                }
                self.tools.insert(call.id.clone(), call);
                ensure!(
                    self.tools.len() == 1
                        || !self
                            .tools
                            .values()
                            .any(|call| call.name.as_ref() == SubmitDispatchTool::NAME),
                    "submit_dispatch must be the only tool call"
                );
            }
            ToolUseJsonParseError { .. } => bail!("Invalid dispatch tool input"),
            Compaction(_) => bail!("Unexpected dispatch compaction"),
            _ => self.events.push(event),
        }
        Ok(())
    }

    fn submission(&self) -> Result<Option<DispatchSubmission>> {
        ensure!(self.stopped, "Dispatch stream ended without a stop reason");
        ensure!(!self.tools.is_empty(), "Missing submit_dispatch");
        for call in self.tools.values() {
            ensure!(call.is_input_complete, "Incomplete dispatch tool input");
            if call.name.as_ref() == SubmitDispatchTool::NAME {
                let input: DispatchSubmission =
                    serde_json::from_value(call.input.clone().into_json()?)?;
                input.validate()?;
                return Ok(Some(input));
            }
        }
        Ok(None)
    }
}

impl Thread {
    // Buffer this small decision before publishing or executing any tool. A
    // late error, second submission or mixed batch must not leave a successful ACP call.
    pub(super) async fn run_dispatch_turn(
        this: &WeakEntity<Self>,
        stream: &ThreadEventStream,
        prompt_id: &PromptId,
        user_id: Option<&ClientUserMessageId>,
        mut cancellation: watch::Receiver<bool>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let mut intent = CompletionIntent::UserPrompt;
        let mut attempt = 0;
        loop {
            if *cancellation.borrow() {
                return Ok(());
            }
            let (model, provider, request) = this.update(cx, |thread, cx| {
                ensure!(&thread.prompt_id == prompt_id, "Dispatch turn changed");
                ensure!(
                    thread.dispatch.evidence.is_some(),
                    "Missing dispatch evidence"
                );
                ensure!(
                    thread.tool(SubmitDispatchTool::NAME).is_some(),
                    "Missing local submit_dispatch tool"
                );
                let model = thread
                    .model()
                    .cloned()
                    .context("No dispatch model configured")?;
                let provider = LanguageModelRegistry::read_global(cx).provider_for_model(&model)?;
                let request = thread.build_completion_request(intent, cx)?;
                anyhow::Ok((model, provider, request))
            })??;
            let count = futures::select_biased! {
                _ = cancellation.changed().fuse() => return Ok(()),
                result = provider.count_input_tokens(&model, request.clone(), cx).fuse() => result?,
            };
            let number = this.update(cx, |thread, _| {
                ensure!(
                    &thread.prompt_id == prompt_id && !*cancellation.borrow(),
                    "Dispatch cancelled"
                );
                let reserve = if thread.dispatch.requests == 0 {
                    2048
                } else {
                    0
                };
                match count {
                    Some(count) => check_capacity(
                        &model,
                        request.effective_max_output_tokens(model.max_output_tokens()),
                        count.saturating_add(reserve),
                    )?,
                    None => check_request_capacity(&model, &request, reserve)?,
                }
                thread.current_request_token_usage = TokenUsage::default();
                thread.dispatch.requests += 1;
                thread.dispatch.model = Some((model.provider_id(), model.id()));
                thread.dispatch.prefix = Some(Box::new(request.clone()));
                anyhow::Ok(thread.dispatch.requests)
            })??;
            let mut cost = RequestLog::new("agent", number, &model);
            let mut response = DispatchResponse::default();
            let result = futures::select_biased! {
                _ = cancellation.changed().fuse() => return Ok(()),
                result = provider.stream_completion(&model, request, cx).fuse() => result,
            };
            let error = match result {
                Err(error) => Some(error),
                Ok(mut events) => loop {
                    let event = futures::select_biased! {
                        _ = cancellation.changed().fuse() => return Ok(()),
                        event = events.next().fuse() => event,
                    };
                    match event {
                        None => break None,
                        Some(Err(error)) => break Some(error),
                        Some(Ok(event)) => {
                            cost.observe(&event);
                            response.push(event)?;
                        }
                    }
                },
            };
            drop(cost);
            if let Some(error) = error {
                if !response.tools.is_empty() || response.stopped {
                    return Err(error.into());
                }
                attempt += 1;
                if Self::retry_completion_error(this, stream, &mut cancellation, error, attempt, cx)
                    .await?
                    .is_break()
                {
                    return Ok(());
                }
                continue;
            }
            let submission = response.submission()?;
            let tasks = this.update(cx, |thread, cx| {
                ensure!(
                    &thread.prompt_id == prompt_id && !*cancellation.borrow(),
                    "Dispatch cancelled"
                );
                for call in response.tools.values() {
                    ensure!(
                        thread.tool(call.name.as_ref()).is_some(),
                        "Unavailable dispatch tool: {}",
                        call.name
                    );
                }
                for event in response.events {
                    if thread
                        .handle_completion_event(event, stream, cancellation.clone(), cx)?
                        .is_some()
                    {
                        bail!("Unexpected dispatch tool outside validated batch");
                    }
                }
                let tasks = FuturesUnordered::new();
                for call in response.tools.into_values() {
                    let name = call.name.clone();
                    let started = Instant::now();
                    let task = thread
                        .handle_tool_use_event(call, stream, cancellation.clone(), cx)
                        .context("Dispatch tool did not start")?;
                    tasks.push(async move {
                        let result = task.await;
                        log::info!(
                            "Auto Dispatch tool={name} request={number} elapsed={:?} error={}",
                            started.elapsed(),
                            result.1.is_error
                        );
                        result
                    });
                }
                cx.notify();
                anyhow::Ok(tasks)
            })??;
            let mut tasks = tasks;
            while !tasks.is_empty() {
                let result = futures::select_biased! {
                    _ = cancellation.changed().fuse() => return Ok(()),
                    result = tasks.next().fuse() => result,
                };
                let Some((index, result)) = result else { break };
                if *cancellation.borrow() {
                    return Ok(());
                }
                let failed = result.is_error;
                Self::process_tool_result(this, stream, prompt_id, user_id, cx, index, result)?;
                ensure!(submission.is_none() || !failed, "submit_dispatch failed");
            }
            let done = submission.is_some();
            this.update(cx, |thread, cx| {
                ensure!(
                    &thread.prompt_id == prompt_id && !*cancellation.borrow(),
                    "Dispatch cancelled"
                );
                thread.flush_pending_message(cx);
                thread.dispatch.submission = submission;
                anyhow::Ok(())
            })??;
            if done {
                return Ok(());
            }
            attempt = 0;
            intent = CompletionIntent::ToolResults;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use language_model::LanguageModelCompletionEvent::{Stop, Text, ToolUse};

    fn call(name: &str, id: &str) -> LanguageModelCompletionEvent {
        ToolUse(LanguageModelToolUse {
            id: id.to_owned().into(),
            name: Arc::from(name),
            input: language_model::LanguageModelToolUseInput::Json(
                serde_json::json!({"decision":"complete", "summary":"done"}),
            ),
            raw_input: String::new(),
            is_input_complete: true,
            thought_signature: None,
        })
    }

    #[test]
    fn brief_requires_clean_end_and_text_only() -> Result<()> {
        for invalid in [
            Stop(StopReason::MaxTokens),
            Stop(StopReason::ToolUse),
            call(ReadFileTool::NAME, "1"),
        ] {
            let mut brief = Brief::default();
            brief.push(Text("partial".into()))?;
            assert!(brief.push(invalid).is_err());
        }
        let mut brief = Brief::default();
        brief.push(Text("partial".into()))?;
        assert!(brief.finish().is_err());
        let mut brief = Brief::default();
        brief.push(Text("  ".into()))?;
        brief.push(Stop(StopReason::EndTurn))?;
        assert!(brief.finish().is_err());
        let mut brief = Brief::default();
        brief.push(Text("facts".into()))?;
        brief.push(Stop(StopReason::EndTurn))?;
        assert_eq!(brief.finish()?, "facts");
        Ok(())
    }

    #[test]
    fn dispatch_batch_is_atomic() -> Result<()> {
        let mut response = DispatchResponse::default();
        assert!(response.push(call(TerminalTool::NAME, "0")).is_err());
        assert!(!allowed_tool::<SpawnAgentTool>());
        assert!(!allowed_tool::<WriteFileTool>());
        assert!(allowed_tool::<ReadFileTool>());
        for other in [SubmitDispatchTool::NAME, GrepTool::NAME] {
            let mut response = DispatchResponse::default();
            response.push(call(SubmitDispatchTool::NAME, "1"))?;
            assert!(response.push(call(other, "2")).is_err());
        }
        response.push(call(SubmitDispatchTool::NAME, "1"))?;
        assert!(response.submission().is_err());
        response.push(Stop(StopReason::ToolUse))?;
        assert_eq!(
            response.submission()?.map(|input| input.decision),
            Some(DispatchDecision::Complete)
        );
        Ok(())
    }

    #[test]
    fn evidence_stays_in_first_user_block() {
        let state = DispatchState {
            evidence: Some("facts".into()),
            ..Default::default()
        };
        let mut messages = vec![user_text("prompt".into()), user_text("answer".into())];
        state.inject_evidence(&mut messages);
        assert_eq!(
            messages[0].content,
            vec![
                MessageContent::Text("prompt".into()),
                MessageContent::Text("facts".into())
            ]
        );
        assert_eq!(messages[1], user_text("answer".into()));
    }

    #[test]
    fn handoff_restores_only_missing_developer_text() {
        let original = "unique-goal".repeat(COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET / 8);
        let developer = |text: String| {
            Arc::new(Message::User(UserMessage::developer(
                ClientUserMessageId::new(),
                Arc::from([UserMessageContent::Text(text)]),
            )))
        };
        let messages = vec![
            developer(original.clone()),
            developer("latest correction".into()),
            Arc::new(Message::Compaction(CompactionInfo::Summary(
                "summary".into(),
            ))),
            Arc::new(Message::User(UserMessage {
                id: ClientUserMessageId::new(),
                author: UserMessageAuthor::Dispatcher(DispatcherMessageMeta {
                    dispatch_id: "1".into(),
                    dispatch_session_id: acp_v2::SessionId::new("dispatch"),
                    round: 1,
                }),
                content: Arc::from([UserMessageContent::Text("next step".into())]),
            })),
        ];
        let mut history = Vec::new();
        assert!(extend_handoff_history(
            &messages,
            &mut history,
            messages.len()
        ));
        let text = history
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|part| match part {
                MessageContent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(
            text.matches("unique-goal").count(),
            original.matches("unique-goal").count()
        );
        assert_eq!(text.matches("latest correction").count(), 1);
        assert!(!authority(&messages).contains("next step"));
    }
}
