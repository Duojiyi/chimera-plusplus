//! OpenAI Chat Completions SSE → OpenAI Responses SSE conversion.

use super::codex_responses_sse as sse;
use super::{
    codex_chat_common::{
        chat_content_segments, extract_reasoning_field_text, tool_call_extra_content,
        ChatContentSegment, InlineThinkParser, InlineThinkPart,
    },
    transform_codex_chat::{
        chat_error_to_response_error, chat_usage_to_responses_usage,
        custom_tool_input_from_chat_arguments, incomplete_reason_from_finish_reason,
        response_id_from_chat_id, response_status_from_finish_reason,
        response_tool_call_item_from_chat_name, response_tool_call_item_id_from_chat_name,
        response_tool_call_status, CodexToolContext,
    },
};
use crate::proxy::json_canonical::canonicalize_tool_arguments_str;
use crate::proxy::sse::{strip_sse_field, take_sse_block};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Default)]
struct TextItemState {
    output_index: Option<u32>,
    item_id: String,
    text: String,
    added: bool,
    done: bool,
}

#[derive(Debug, Default)]
struct ReasoningItemState {
    output_index: Option<u32>,
    item_id: String,
    text: String,
    added: bool,
    done: bool,
}

#[derive(Debug, Default)]
struct ToolCallState {
    output_index: Option<u32>,
    item_id: String,
    call_id: String,
    name: String,
    fragmented_name: Option<String>,
    arguments: String,
    reasoning_content: String,
    /// Non-empty `extra_content` of the upstream call (Gemini thought
    /// signature), put back on the finished item.
    extra_content: Option<Value>,
    added: bool,
    done: bool,
}

impl ToolCallState {
    fn push_name(&mut self, fragment: &str, context: &CodexToolContext) {
        if self.added || fragment.is_empty() {
            return;
        }
        // Gateways send cumulative names or incremental fragments. A repeated
        // prefix ("l", "l", "m_query") can mean either until a later frame.
        let possible = |name: &str| {
            context.has_longer_chat_name(name) || context.lookup_chat_name(name).is_some()
        };
        if !self.name.is_empty() && fragment.starts_with(&self.name) && possible(fragment) {
            self.fragmented_name
                .get_or_insert_with(|| self.name.clone());
            self.name.clear();
        }
        self.name.push_str(fragment);
        if let Some(alternate) = self.fragmented_name.as_mut() {
            alternate.push_str(fragment);
            if !possible(alternate) {
                self.fragmented_name = None;
            } else if !possible(&self.name)
                || (context.lookup_chat_name(&self.name).is_none()
                    && context.lookup_chat_name(alternate).is_some())
            {
                self.name = std::mem::take(alternate);
                self.fragmented_name = None;
            }
        }
    }
}

#[derive(Debug)]
struct ChatToResponsesState {
    response_started: bool,
    completed: bool,
    response_id: String,
    model: String,
    created_at: u64,
    next_output_index: u32,
    text: TextItemState,
    reasoning: ReasoningItemState,
    inline_think: InlineThinkParser,
    tools: BTreeMap<usize, ToolCallState>,
    next_tool_index_to_add: usize,
    output_items: Vec<(u32, Value)>,
    latest_usage: Option<Value>,
    finish_reason: Option<String>,
    tool_context: CodexToolContext,
}

impl Default for ChatToResponsesState {
    fn default() -> Self {
        Self {
            response_started: false,
            completed: false,
            response_id: "resp_ccswitch".to_string(),
            model: String::new(),
            created_at: 0,
            next_output_index: 0,
            text: TextItemState::default(),
            reasoning: ReasoningItemState::default(),
            inline_think: InlineThinkParser::default(),
            tools: BTreeMap::new(),
            next_tool_index_to_add: 0,
            output_items: Vec::new(),
            latest_usage: None,
            finish_reason: None,
            tool_context: CodexToolContext::default(),
        }
    }
}

impl ChatToResponsesState {
    fn with_tool_context(tool_context: CodexToolContext) -> Self {
        Self {
            tool_context,
            ..Self::default()
        }
    }

    fn handle_chat_chunk(&mut self, chunk: &Value) -> Vec<Bytes> {
        let mut events = Vec::new();

        if let Some(id) = chunk.get("id").and_then(|v| v.as_str()) {
            self.response_id = response_id_from_chat_id(Some(id));
        }
        if let Some(model) = chunk.get("model").and_then(|v| v.as_str()) {
            if !model.is_empty() {
                self.model = model.to_string();
            }
        }
        if let Some(created) = chunk.get("created").and_then(|v| v.as_u64()) {
            self.created_at = created;
        }

        events.extend(self.ensure_response_started());

        if let Some(usage) = chunk.get("usage").filter(|v| !v.is_null()) {
            self.latest_usage = Some(chat_usage_to_responses_usage(Some(usage)));
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(|v| v.as_array())
            .and_then(|choices| choices.first())
        else {
            return events;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning) = chat_delta_reasoning_text(delta) {
                events.extend(self.push_reasoning_delta(&reasoning));
                self.append_reasoning_to_active_tools(&reasoning);
            }

            // content 可能是分段数组（Mistral 的 thinking / text 段，#9902），按顺序处理。
            // Adapted from farion1231/cc-switch 0c1121ce (MIT)
            for segment in delta
                .get("content")
                .map(chat_content_segments)
                .unwrap_or_default()
            {
                match segment {
                    ChatContentSegment::Thinking(thinking) => {
                        events.extend(self.flush_inline_think_at_boundary());
                        events.extend(self.push_reasoning_delta(&thinking));
                        self.append_reasoning_to_active_tools(&thinking);
                    }
                    ChatContentSegment::Text(content) => {
                        events.extend(self.push_content_delta(&content));
                    }
                }
            }

            // Surface refusal parts inside array content and top-level `delta.refusal`
            // as visible assistant output so Codex never silently finishes empty.
            if let Some(parts) = delta.get("content").and_then(Value::as_array) {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("refusal") {
                        if let Some(refusal) = part
                            .get("refusal")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            events.extend(self.flush_inline_think_at_boundary());
                            events.extend(self.finalize_reasoning());
                            events.extend(self.push_text_delta(refusal));
                        }
                    }
                }
            }
            if let Some(refusal) = delta
                .get("refusal")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                events.extend(self.flush_inline_think_at_boundary());
                events.extend(self.finalize_reasoning());
                events.extend(self.push_text_delta(refusal));
            }

            if let Some(tool_calls) = delta
                .get("tool_calls")
                .and_then(|v| v.as_array())
                .filter(|calls| !calls.is_empty())
            {
                events.extend(self.flush_inline_think_at_boundary());
                let reasoning_for_tool_call = self.current_reasoning_text();
                events.extend(self.finalize_reasoning());
                for tool_call in tool_calls {
                    events.extend(
                        self.push_tool_call_delta(tool_call, reasoning_for_tool_call.as_deref()),
                    );
                }
            }
        }

        if let Some(finish_reason) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            self.finish_reason = Some(finish_reason.to_string());
        }

        events
    }

    fn push_content_delta(&mut self, delta: &str) -> Vec<Bytes> {
        let parts = self.inline_think.push(delta);
        self.emit_inline_parts(parts)
    }

    fn emit_inline_parts(&mut self, parts: Vec<InlineThinkPart>) -> Vec<Bytes> {
        let mut events = Vec::new();
        for (reasoning, text) in parts {
            if reasoning {
                events.extend(self.finalize_text());
                events.extend(self.push_reasoning_delta(&text));
                self.append_reasoning_to_active_tools(&text);
            } else {
                events.extend(self.finalize_reasoning());
                events.extend(self.push_text_delta(&text));
            }
        }
        events
    }

    fn flush_inline_think_at_boundary(&mut self) -> Vec<Bytes> {
        let parts = self.inline_think.finish();
        self.emit_inline_parts(parts)
    }

    fn ensure_response_started(&mut self) -> Vec<Bytes> {
        if self.response_started {
            return Vec::new();
        }

        self.response_started = true;
        let response = self.base_response("in_progress", Vec::new());

        vec![
            sse::response_created(&response),
            sse::response_in_progress(&response),
        ]
    }

    fn push_reasoning_delta(&mut self, delta: &str) -> Vec<Bytes> {
        let mut events = Vec::new();

        if self.reasoning.done {
            self.reasoning = ReasoningItemState::default();
        }
        if !self.reasoning.added {
            let output_index = self.next_output_index();
            let item_id = format!("rs_{}_{}", self.response_id, output_index);
            self.reasoning.output_index = Some(output_index);
            self.reasoning.item_id = item_id.clone();
            self.reasoning.added = true;

            events.push(sse::reasoning_item_added(output_index, &item_id));
            events.push(sse::reasoning_summary_part_added(output_index, &item_id));
        }

        self.reasoning.text.push_str(delta);
        let output_index = self.reasoning.output_index.unwrap_or(0);
        events.push(sse::reasoning_summary_text_delta(
            output_index,
            &self.reasoning.item_id,
            delta,
        ));

        events
    }

    fn push_text_delta(&mut self, delta: &str) -> Vec<Bytes> {
        let mut events = Vec::new();

        if self.text.done {
            self.text = TextItemState::default();
        }
        if !self.text.added {
            let output_index = self.next_output_index();
            let item_id = format!("msg_{}_{}", self.response_id, output_index);
            self.text.output_index = Some(output_index);
            self.text.item_id = item_id.clone();
            self.text.added = true;

            events.push(sse::message_item_added(output_index, &item_id));
            events.push(sse::message_content_part_added(output_index, &item_id));
        }

        self.text.text.push_str(delta);
        let output_index = self.text.output_index.unwrap_or(0);
        events.push(sse::output_text_delta(
            output_index,
            &self.text.item_id,
            delta,
        ));

        events
    }

    fn current_reasoning_text(&self) -> Option<String> {
        let mut reasoning = self
            .output_items
            .iter()
            .filter(|(_, item)| item["type"] == "reasoning")
            .filter_map(|(_, item)| item["summary"][0]["text"].as_str())
            .collect::<String>();
        if !self.reasoning.done {
            reasoning.push_str(&self.reasoning.text);
        }
        (!reasoning.trim().is_empty()).then(|| reasoning.trim().to_string())
    }

    fn push_tool_call_delta(&mut self, tool_call: &Value, reasoning: Option<&str>) -> Vec<Bytes> {
        let chat_index = tool_call.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let id_delta = tool_call
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let function = tool_call.get("function").unwrap_or(&Value::Null);
        let name_delta = function.get("name").and_then(Value::as_str);
        let args_delta = function
            .get("arguments")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut output_index = None;
        let mut item_id = String::new();
        let current_name: String;

        {
            let state = self.tools.entry(chat_index).or_default();
            if let Some(ref id) = id_delta {
                if !state.added && !id.is_empty() {
                    state.call_id.clone_from(id);
                }
            }
            if let Some(name) = name_delta {
                state.push_name(name, &self.tool_context);
            }
            if !args_delta.is_empty() {
                state.arguments.push_str(&args_delta);
            }
            if let Some(extra) = tool_call_extra_content(tool_call) {
                state.extra_content = Some(extra.clone());
            }
            if state.reasoning_content.is_empty() {
                if let Some(reasoning) = reasoning.map(str::trim).filter(|value| !value.is_empty())
                {
                    state.reasoning_content = reasoning.to_string();
                }
            }

            if state.added {
                output_index = state.output_index;
                item_id = state.item_id.clone();
            }
            current_name = state.name.clone();
        }

        let is_custom_tool = self.tool_context.is_custom_tool_chat_name(&current_name);
        let mut events = Vec::new();

        if !args_delta.is_empty() && !is_custom_tool {
            if let Some(output_index) = output_index {
                events.push(sse::function_call_arguments_delta(
                    output_index,
                    &item_id,
                    &args_delta,
                ));
            }
        }

        events.extend(self.flush_ready_tool_calls());

        events
    }

    fn flush_ready_tool_calls(&mut self) -> Vec<Bytes> {
        // Release consecutive Chat indexes so late identity fragments cannot reorder calls.
        let mut events = Vec::new();
        loop {
            let key = self.next_tool_index_to_add;
            let Some(state) = self.tools.get(&key) else {
                break;
            };
            if state.added || state.done {
                self.next_tool_index_to_add += 1;
                continue;
            }
            if state.call_id.is_empty() || state.name.is_empty() {
                break;
            }
            if !self
                .tool_context
                .can_stream_tool(&state.name, !state.arguments.is_empty())
            {
                break;
            }

            let assigned = self.next_output_index();
            let Some(state) = self.tools.get_mut(&key) else {
                continue;
            };
            state.added = true;
            state.output_index = Some(assigned);
            state.item_id = response_tool_call_item_id_from_chat_name(
                &state.call_id,
                &state.name,
                &self.tool_context,
            );

            let item = response_tool_call_item_from_chat_name(
                &state.item_id,
                "in_progress",
                &state.call_id,
                &state.name,
                "",
                Some(&state.reasoning_content),
                &self.tool_context,
            );

            events.push(sse::output_item_added(assigned, &item));

            if !state.arguments.is_empty()
                && !self.tool_context.is_custom_tool_chat_name(&state.name)
            {
                events.push(sse::function_call_arguments_delta(
                    assigned,
                    &state.item_id,
                    &state.arguments,
                ));
            }
            self.next_tool_index_to_add += 1;
        }

        events
    }

    fn append_reasoning_to_active_tools(&mut self, delta: &str) {
        if delta.trim().is_empty() {
            return;
        }

        for state in self.tools.values_mut().filter(|state| !state.done) {
            if state.reasoning_content.is_empty() {
                state.reasoning_content = delta.trim_start().to_string();
            } else {
                state.reasoning_content.push_str(delta);
            }
        }
    }

    fn has_substantive_output(&self) -> bool {
        !self.text.text.trim().is_empty()
            || !self.reasoning.text.trim().is_empty()
            || self.inline_think.has_pending()
            || !self.output_items.is_empty()
            || self.tools.values().any(|state| {
                state.added
                    || !state.call_id.trim().is_empty()
                    || !state.name.trim().is_empty()
                    || !state.arguments.trim().is_empty()
                    || !state.reasoning_content.trim().is_empty()
            })
    }

    fn finalize(&mut self) -> Vec<Bytes> {
        if self.completed {
            return Vec::new();
        }

        let mut events = self.ensure_response_started();
        events.extend(self.flush_inline_think_at_boundary());
        events.extend(self.finalize_reasoning());
        events.extend(self.finalize_text());
        if let Some(error) = self
            .tools
            .values()
            .find_map(|tool| self.tool_context.validate_returned_tool(&tool.name).err())
        {
            events.push(self.failed_event(error.to_string(), Some("invalid_tool_call".into())));
            return events;
        }
        events.extend(self.finalize_tools());

        let status = response_status_from_finish_reason(self.finish_reason.as_deref());
        let output_items = self.completed_output_items();
        let has_visible_output = output_items.iter().any(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("message" | "function_call" | "custom_tool_call" | "tool_search_call")
            )
        });
        let mut response = self.base_response(status, output_items);
        if let Some(reason) = incomplete_reason_from_finish_reason(self.finish_reason.as_deref()) {
            response["incomplete_details"] = json!({ "reason": reason });
        }

        // Emit `response.incomplete` instead of silently completing when the upstream
        // stopped on `content_filter` or exhausted `max_tokens` inside reasoning with
        // zero visible text or tool calls.
        let emit_incomplete_event = self.finish_reason.as_deref() == Some("content_filter")
            || (self.finish_reason.as_deref() == Some("length") && !has_visible_output);
        if emit_incomplete_event {
            events.push(sse::response_incomplete(&response));
        } else {
            events.push(sse::response_completed(&response));
        }
        self.completed = true;
        events
    }

    fn finalize_reasoning(&mut self) -> Vec<Bytes> {
        if !self.reasoning.added || self.reasoning.done {
            return Vec::new();
        }

        let output_index = self.reasoning.output_index.unwrap_or(0);
        let item_id = self.reasoning.item_id.clone();
        let text = self.reasoning.text.clone();
        let (events, item) = sse::reasoning_close(output_index, &item_id, &text);
        self.output_items.push((output_index, item));
        self.reasoning.done = true;
        events
    }

    fn finalize_text(&mut self) -> Vec<Bytes> {
        if !self.text.added || self.text.done {
            return Vec::new();
        }

        let output_index = self.text.output_index.unwrap_or(0);
        let item_id = self.text.item_id.clone();
        let text = self.text.text.clone();
        let (events, item) = sse::message_close(output_index, &item_id, &text);
        self.output_items.push((output_index, item));
        self.text.done = true;
        events
    }

    fn finalize_tools(&mut self) -> Vec<Bytes> {
        let mut events = Vec::new();
        let keys: Vec<usize> = self.tools.keys().copied().collect();
        let truncated =
            response_status_from_finish_reason(self.finish_reason.as_deref()) == "incomplete";

        for key in keys {
            let mut add_event: Option<Bytes> = None;
            if self.tools.get(&key).map(|state| state.done).unwrap_or(true) {
                continue;
            }

            // Skip tool calls with missing names (defensive: some models generate
            // tool call deltas without providing a valid function name)
            let has_bad_name = self
                .tools
                .get(&key)
                .map(|state| state.name.is_empty())
                .unwrap_or(true);
            if has_bad_name {
                if let Some(state) = self.tools.get_mut(&key) {
                    state.done = true;
                }
                log::warn!("[Codex] Skipping streaming tool call with missing name");
                continue;
            }

            if self
                .tools
                .get(&key)
                .map(|state| !state.added && !state.done)
                .unwrap_or(false)
            {
                let assigned = self.next_output_index();
                let Some(state) = self.tools.get_mut(&key) else {
                    continue;
                };
                state.added = true;
                if state.call_id.is_empty() {
                    state.call_id = format!("call_{key}");
                }
                state.output_index = Some(assigned);
                state.item_id = response_tool_call_item_id_from_chat_name(
                    &state.call_id,
                    &state.name,
                    &self.tool_context,
                );
                let item = response_tool_call_item_from_chat_name(
                    &state.item_id,
                    "in_progress",
                    &state.call_id,
                    &state.name,
                    "",
                    Some(&state.reasoning_content),
                    &self.tool_context,
                );
                add_event = Some(sse::output_item_added(assigned, &item));
            }

            if let Some(event) = add_event {
                events.push(event);
            }

            let Some(state) = self.tools.get_mut(&key) else {
                continue;
            };
            let output_index = state.output_index.unwrap_or(0);
            let arguments = canonicalize_tool_arguments_str(&state.arguments);
            let is_custom_tool = self.tool_context.is_custom_tool_chat_name(&state.name);
            let mut item = response_tool_call_item_from_chat_name(
                &state.item_id,
                response_tool_call_status(&arguments, truncated),
                &state.call_id,
                &state.name,
                &arguments,
                Some(&state.reasoning_content),
                &self.tool_context,
            );
            // Adapted from farion1231/cc-switch f2906db6
            if let (Some(extra), Some(object)) = (&state.extra_content, item.as_object_mut()) {
                object.insert("extra_content".to_string(), extra.clone());
            }
            state.done = true;
            self.output_items.push((output_index, item.clone()));

            if is_custom_tool {
                let input = custom_tool_input_from_chat_arguments(&arguments);
                if !input.is_empty() {
                    events.push(sse::custom_tool_call_input_delta(
                        output_index,
                        &state.item_id,
                        &input,
                    ));
                }
                events.push(sse::custom_tool_call_input_done(
                    output_index,
                    &state.item_id,
                    &input,
                ));
            } else {
                events.push(sse::function_call_arguments_done(
                    output_index,
                    &state.item_id,
                    &arguments,
                ));
            }
            events.push(sse::output_item_done(output_index, &item));
        }

        events
    }

    fn completed_output_items(&self) -> Vec<Value> {
        let mut output_items = self.output_items.clone();
        output_items.sort_by_key(|(output_index, _)| *output_index);
        output_items
            .into_iter()
            .map(|(_, item)| item)
            .collect::<Vec<_>>()
    }

    fn base_response(&self, status: &str, output: Vec<Value>) -> Value {
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": self.latest_usage.clone().unwrap_or_else(|| {
                json!({
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "total_tokens": 0,
                    "output_tokens_details": { "reasoning_tokens": 0 }
                })
            })
        })
    }

    fn next_output_index(&mut self) -> u32 {
        let index = self.next_output_index;
        self.next_output_index += 1;
        index
    }

    fn failed_event(&mut self, message: String, error_type: Option<String>) -> Bytes {
        let mut error = json!({ "message": message });
        if let Some(error_type) = error_type.filter(|value| !value.is_empty()) {
            error["type"] = json!(error_type);
        }
        self.failed_event_with_error(error)
    }

    fn failed_event_with_error(&mut self, mut error: Value) -> Bytes {
        if let Some(object) = error.as_object_mut() {
            // Codex reads `code` as an optional string; a numeric code such as
            // Gemini's `429` would cost the event its upstream message.
            // Adapted from farion1231/cc-switch a94f997f
            if let Some(code) = object
                .get_mut("code")
                .filter(|code| !code.is_string() && !code.is_null())
            {
                *code = json!(code.to_string());
            }
            object.retain(|_, value| !value.is_null());
        }
        self.completed = true;

        let mut response = self.base_response("failed", self.completed_output_items());
        response["error"] = error;

        sse::response_failed(&response)
    }
}

fn chat_delta_reasoning_text(delta: &Value) -> Option<String> {
    extract_reasoning_field_text(delta)
}

/// Create a stream that converts Chat Completions SSE chunks into Responses SSE events.
#[allow(dead_code)]
pub fn create_responses_sse_stream_from_chat<E: std::error::Error + Send + 'static>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    create_responses_sse_stream_from_chat_with_context(stream, CodexToolContext::default())
}

/// Create a stream that converts Chat Completions SSE chunks into Responses SSE
/// events while restoring Codex tool namespace/custom/tool_search metadata.
pub fn create_responses_sse_stream_from_chat_with_context<E: std::error::Error + Send + 'static>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
    tool_context: CodexToolContext,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut buffer = String::new();
        let mut utf8_remainder: Vec<u8> = Vec::new();
        let mut state = ChatToResponsesState::with_tool_context(tool_context);
        let mut stream_failed = false;

        let stream = crate::proxy::sse::limit_sse_frames(stream);
        tokio::pin!(stream);

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    crate::proxy::sse::append_utf8_safe(&mut buffer, &mut utf8_remainder, &bytes);

                    while let Some(block) = take_sse_block(&mut buffer) {
                        if block.trim().is_empty() {
                            continue;
                        }

                        let mut event_name: Option<String> = None;
                        let mut data_parts: Vec<String> = Vec::new();
                        for line in block.lines() {
                            if let Some(event) = strip_sse_field(line, "event") {
                                event_name = Some(event.trim().to_string());
                            }
                            if let Some(data) = strip_sse_field(line, "data") {
                                data_parts.push(data.to_string());
                            }
                        }

                        if data_parts.is_empty() {
                            continue;
                        }

                        let data = data_parts.join("\n");
                        if data.trim() == "[DONE]" {
                            for event in state.finalize() {
                                yield Ok(event);
                            }
                            // [DONE] is terminal. Nothing read after it (a late delta,
                            // a second [DONE], an error event or a transport reset) may
                            // follow response.completed, and the turn must not wait for
                            // the upstream to close the connection.
                            // Adapted from farion1231/cc-switch f318e65e
                            return;
                        }

                        let chunk: Value = match serde_json::from_str(&data) {
                            Ok(value) => value,
                            Err(_) => continue,
                        };

                        let error_value = chunk.get("error");
                        let has_error = error_value.is_some_and(|value| match value {
                            Value::Null => false,
                            Value::Object(object) => !object.is_empty(),
                            Value::String(message) => !message.trim().is_empty(),
                            _ => true,
                        });
                        if event_name.as_deref() == Some("error") || has_error {
                            // Same normalisation as an HTTP error body, so a
                            // context overflow keeps the code Codex compacts on.
                            let normalized = chat_error_to_response_error(Some(&chunk));
                            yield Ok(state.failed_event_with_error(normalized["error"].clone()));
                            stream_failed = true;
                            break;
                        }

                        for event in state.handle_chat_chunk(&chunk) {
                            yield Ok(event);
                        }
                    }

                    if stream_failed {
                        break;
                    }
                }
                Err(e) => {
                    yield Ok(state.failed_event(
                        format!("Stream error: {e}"),
                        Some("stream_error".to_string()),
                    ));
                    stream_failed = true;
                    break;
                }
            }
        }

        if !stream_failed {
            if state.completed || state.finish_reason.is_some() {
                for event in state.finalize() {
                    yield Ok(event);
                }
            } else if state.has_substantive_output() {
                state.finish_reason = Some("length".to_string());
                for event in state.finalize() {
                    yield Ok(event);
                }
            } else {
                yield Ok(state.failed_event(
                    "Upstream Chat Completions stream ended before sending finish_reason".to_string(),
                    Some("stream_truncated".to_string()),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{stream, StreamExt};

    async fn collect(chunks: Vec<&str>) -> String {
        collect_with_context(chunks, CodexToolContext::default()).await
    }

    async fn collect_with_context(chunks: Vec<&str>, tool_context: CodexToolContext) -> String {
        let chunks: Vec<Result<Bytes, std::io::Error>> = chunks
            .into_iter()
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk.as_bytes())))
            .collect();
        let upstream = stream::iter(chunks);
        let converted = create_responses_sse_stream_from_chat_with_context(upstream, tool_context);
        let bytes: Vec<Bytes> = converted.map(|item| item.unwrap()).collect().await;
        String::from_utf8(bytes.concat()).unwrap()
    }

    fn parse_sse_events(output: &str) -> Vec<Value> {
        output
            .split("\n\n")
            .filter_map(|block| {
                let data = block.lines().find_map(|line| line.strip_prefix("data: "))?;
                serde_json::from_str(data).ok()
            })
            .collect()
    }

    #[tokio::test]
    async fn streaming_chat_conversion_preserves_relay_cache_hits_for_accounting() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_cache\",\"model\":\"deepseek-chat\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5,\"cache_read_input_tokens\":0,\"prompt_tokens_details\":{\"cached_tokens\":0},\"input_tokens_details\":{\"cached_tokens\":null},\"prompt_cache_hit_tokens\":64}}\n\n",
            "data: [DONE]\n\n",
        ]).await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(
            completed["response"]["usage"]["input_tokens_details"]["cached_tokens"],
            64
        );
        let parsed =
            crate::proxy::usage::TokenUsage::from_codex_stream_events_auto(&events).unwrap();
        assert_eq!(parsed.cache_read_tokens, 64);
        assert_eq!(parsed.input_tokens, 100);
        assert_eq!(parsed.output_tokens, 5);
    }

    #[test]
    fn inline_think_tool_boundary_keeps_all_reasoning() {
        let mut state = ChatToResponsesState::default();
        state.handle_chat_chunk(
            &json!({"choices": [{"delta": {"content": "<thi", "tool_calls": []}}]}),
        );
        state.handle_chat_chunk(
            &json!({"choices": [{"delta": {"content": "nk>one</think>text<thinking>two"}}]}),
        );
        state.handle_chat_chunk(&json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0, "id": "call_inline", "type": "function", "function": {"name": "test", "arguments": "{}"}
        }]}, "finish_reason": "tool_calls"}]}));
        assert_eq!(state.current_reasoning_text().as_deref(), Some("onetwo"));
        assert_eq!(state.tools[&0].reasoning_content, "onetwo");
        assert!(!state.inline_think.has_pending());
    }

    #[tokio::test]
    async fn inline_think_multiple_blocks_have_distinct_completed_items() {
        let input = "before<thinking>一</thinking>middle<think>二</think>after";
        let mut chunks: Vec<String> = input
            .chars()
            .map(|ch| {
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl_inline", "choices": [{"delta": {"content": ch.to_string()}}]
                    })
                )
            })
            .collect();
        chunks.push(format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})
        ));
        chunks.push("data: [DONE]\n\n".into());
        let output = collect(chunks.iter().map(String::as_str).collect()).await;
        let events = parse_sse_events(&output);
        let mut open = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for event in &events {
            match event["type"].as_str().unwrap_or_default() {
                "response.output_item.added" => {
                    assert!(open.insert(event["output_index"].as_u64().unwrap()));
                    assert!(ids.insert(event["item"]["id"].as_str().unwrap()));
                }
                "response.reasoning_summary_text.delta" | "response.output_text.delta" => {
                    assert!(open.contains(&event["output_index"].as_u64().unwrap()));
                }
                "response.output_item.done" => {
                    assert!(open.remove(&event["output_index"].as_u64().unwrap()));
                }
                _ => {}
            }
        }
        assert!(open.is_empty());
        let completed = events
            .iter()
            .find(|e| e["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(items[0]["content"][0]["text"], "before");
        assert_eq!(items[1]["summary"][0]["text"], "一");
        assert_eq!(items[2]["content"][0]["text"], "middle");
        assert_eq!(items[3]["summary"][0]["text"], "二");
        assert_eq!(items[4]["content"][0]["text"], "after");
    }

    #[tokio::test]
    async fn inline_think_terminal_and_literal_content() {
        for (input, expected_reasoning, expected_text) in [
            ("text<thinking>unfinished </thi", "unfinished </thi", "text"),
            ("text <thi", "", "text <thi"),
            ("`<think>literal</think>`", "", "`<think>literal</think>`"),
        ] {
            let chunk = format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": input}, "finish_reason": "length"}]})
            );
            // EOF without [DONE] must also flush the parser.
            let events = parse_sse_events(&collect(vec![chunk.as_str()]).await);
            let reasoning: String = events
                .iter()
                .filter(|e| e["type"] == "response.reasoning_summary_text.delta")
                .filter_map(|e| e["delta"].as_str())
                .collect();
            let text: String = events
                .iter()
                .filter(|e| e["type"] == "response.output_text.delta")
                .filter_map(|e| e["delta"].as_str())
                .collect();
            assert_eq!(reasoning, expected_reasoning);
            assert_eq!(text, expected_text);
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e["type"] == "response.completed")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn converts_text_chat_sse_to_responses_sse() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_1\",\"created\":123,\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_1\",\"created\":123,\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.created"));
        assert!(output.contains("event: response.output_text.delta"));
        assert!(output.contains("\"text\":\"Hello\""));
        assert!(output.contains("event: response.completed"));
        assert!(output.contains("\"input_tokens\":4"));
    }

    #[tokio::test]
    async fn converts_reasoning_content_chat_sse_to_responses_reasoning_events() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_reason\",\"created\":123,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need context. \"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_reason\",\"created\":123,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{\"reasoning\":\"Now answer. \"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_reason\",\"created\":123,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{\"content\":\"Done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":6,\"total_tokens\":10,\"completion_tokens_details\":{\"reasoning_tokens\":3}}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.reasoning_summary_part.added"));
        assert!(output.contains("event: response.reasoning_summary_text.delta"));
        assert!(output.contains("event: response.reasoning_summary_text.done"));
        assert!(output.contains("Need context. Now answer. "));
        assert!(output.contains("\"type\":\"reasoning\""));
        assert!(output.contains("\"text\":\"Done\""));
        assert!(output.contains("\"reasoning_tokens\":3"));

        let reasoning_pos = output.find("\"type\":\"reasoning\"").unwrap();
        let message_pos = output.find("\"type\":\"message\"").unwrap();
        assert!(reasoning_pos < message_pos);
    }

    #[tokio::test]
    async fn converts_inline_think_chat_sse_to_reasoning_without_leaking_tags() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_minimax\",\"created\":123,\"model\":\"MiniMax-M2.7\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"<think>\\nNeed\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_minimax\",\"created\":123,\"model\":\"MiniMax-M2.7\",\"choices\":[{\"delta\":{\"content\":\" context.</think>\\n\\npong\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"chatcmpl_minimax\",\"created\":123,\"model\":\"MiniMax-M2.7\",\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":6,\"total_tokens\":10,\"completion_tokens_details\":{\"reasoning_tokens\":3}}}\n\n",
        ])
        .await;

        assert!(output.contains("event: response.reasoning_summary_text.delta"));
        assert!(output.contains("Need context."));
        assert!(output.contains("\"text\":\"pong\""));
        assert!(output.contains("\"reasoning_tokens\":3"));
        assert!(!output.contains("<think>"));
        assert!(!output.contains("</think>"));
        assert!(output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn streams_inline_think_incrementally_and_survives_split_close_tag() {
        // A long think block must reach Codex while it is still being written:
        // buffering it whole produced no downstream events for minutes and the
        // silence watchdog cut the response. The close tag arrives split across
        // two chunks and must still be recognised (and never leak).
        let chunk = |content: &str| {
            format!(
                "data: {{\"id\":\"chatcmpl_think\",\"created\":123,\"model\":\"deepseek-reasoner\",\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n",
                serde_json::to_string(content).unwrap()
            )
        };
        let chunks = [
            chunk("<think>\nFirst, "),
            chunk("look at the repo layout. "),
            chunk("Then decide which files matter."),
            chunk("</thi"),
            chunk("nk>\n\nThe answer is 42."),
            "data: {\"id\":\"chatcmpl_think\",\"created\":123,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            "data: [DONE]\n\n".to_string(),
        ];
        // Assert delivery before a close tag (or later input) is supplied, not
        // just multiple deltas after the complete stream has been collected.
        let mut state = ChatToResponsesState::default();
        let early = state.handle_chat_chunk(&json!({
            "choices": [{"delta": {"content": "<think>\nFirst, "}}]
        }));
        let early = early
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes))
            .collect::<String>();
        let early_events = parse_sse_events(&early);
        assert!(early_events.iter().any(|event| {
            event["type"] == "response.reasoning_summary_text.delta"
                && event["delta"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("First,"))
        }));
        let output = collect(chunks.iter().map(String::as_str).collect()).await;
        let events = parse_sse_events(&output);

        let deltas: Vec<String> = events
            .iter()
            .filter(|event| event["type"] == "response.reasoning_summary_text.delta")
            .map(|event| event["delta"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            deltas.len() >= 2,
            "reasoning must be streamed as it arrives, not buffered whole: {deltas:?}"
        );
        // Boundary whitespace may be held until the next non-whitespace token.
        // The first substantive text must still be emitted incrementally.
        assert!(deltas[0].starts_with("First,"), "{deltas:?}");
        let reasoning: String = deltas.concat();
        assert_eq!(
            reasoning,
            "First, look at the repo layout. Then decide which files matter."
        );
        assert!(!output.contains("<think>"));
        assert!(!output.contains("</think>"));
        assert!(!output.contains("</thi"));
        assert!(output.contains("\"text\":\"The answer is 42.\""));
        assert!(output.contains("event: response.reasoning_summary_text.done"));

        let reasoning_pos = output.find("\"type\":\"reasoning\"").unwrap();
        let message_pos = output.find("\"type\":\"message\"").unwrap();
        assert!(reasoning_pos < message_pos);
    }

    #[tokio::test]
    async fn inline_think_cut_off_by_stream_end_still_closes_reasoning_item() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_cut\",\"created\":123,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{\"content\":\"<think>Thinking about it carefully\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_cut\",\"created\":123,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{\"content\":\" and more\"},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let reasoning: String = events
            .iter()
            .filter(|event| event["type"] == "response.reasoning_summary_text.delta")
            .map(|event| event["delta"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(reasoning, "Thinking about it carefully and more");
        assert!(output.contains("event: response.reasoning_summary_text.done"));
        // Reasoning-only `finish_reason: "length"` terminates with `response.incomplete`
        // so Codex surfaces the truncation instead of ending silently (ECO-11).
        assert!(output.contains("event: response.incomplete"));
        assert!(output.contains("\"reason\":\"max_output_tokens\""));
        assert!(!output.contains("<think>"));
    }

    #[tokio::test]
    async fn converts_tool_call_chat_sse_to_responses_sse() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_2\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_2\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\\\"Tokyo\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.function_call_arguments.delta"));
        assert!(output.contains("event: response.function_call_arguments.done"));
        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"call_id\":\"call_1\""));
    }

    #[tokio::test]
    async fn preserves_tool_identity_across_empty_continuation_deltas() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_dashscope\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_dashscope\",\"type\":\"function\",\"function\":{\"name\":\"exec_command\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_dashscope\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\",\"type\":\"function\",\"function\":{\"name\":\"\",\"arguments\":\"\\\"cmd\\\":\\\"date\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let added = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .collect::<Vec<_>>();
        let done = events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .unwrap();
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();

        assert_eq!(added.len(), 1);
        for item in [&done["item"], &completed["response"]["output"][0]] {
            assert_eq!(item["type"], "function_call");
            assert_eq!(item["name"], "exec_command");
            assert_eq!(item["call_id"], "call_dashscope");
            assert_eq!(item["arguments"], r#"{"cmd":"date"}"#);
        }
        assert!(!output.contains(r#""name":"""#));
        assert!(!output.contains(r#""call_id":"""#));
    }

    #[tokio::test]
    async fn preserves_parallel_tool_order_when_earlier_name_arrives_late() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_parallel\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_first\",\"type\":\"function\",\"function\":{\"name\":\"\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_parallel\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_second\",\"type\":\"function\",\"function\":{\"name\":\"second_tool\",\"arguments\":\"{\\\"value\\\":2}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_parallel\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"first_tool\",\"arguments\":\"\\\"value\\\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let added = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .collect::<Vec<_>>();
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(added.len(), 2);
        assert_eq!(added[0]["output_index"], 0);
        assert_eq!(added[0]["item"]["name"], "first_tool");
        assert_eq!(added[1]["output_index"], 1);
        assert_eq!(added[1]["item"]["name"], "second_tool");
        assert_eq!(items[0]["name"], "first_tool");
        assert_eq!(items[0]["call_id"], "call_first");
        assert_eq!(items[0]["arguments"], r#"{"value":1}"#);
        assert_eq!(items[1]["name"], "second_tool");
        assert_eq!(items[1]["call_id"], "call_second");
        assert_eq!(items[1]["arguments"], r#"{"value":2}"#);
    }

    #[tokio::test]
    async fn finalization_keeps_valid_call_after_unnamed_earlier_call() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_parallel_missing\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_missing\",\"type\":\"function\",\"function\":{\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_parallel_missing\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_valid\",\"type\":\"function\",\"function\":{\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"date\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "exec_command");
        assert_eq!(items[0]["call_id"], "call_valid");
        assert_eq!(items[0]["arguments"], r#"{"cmd":"date"}"#);
        assert!(!output.contains("call_missing"));
    }

    #[tokio::test]
    async fn finalization_keeps_non_contiguous_tool_index() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_sparse\",\"model\":\"deepseek-v4-pro\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"call_sparse\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "read_file");
        assert_eq!(items[0]["call_id"], "call_sparse");
        assert_eq!(items[0]["arguments"], r#"{"path":"README.md"}"#);
    }

    #[tokio::test]
    async fn restricted_tool_stream_resolves_permitted_aliases_and_rejects_other_calls() {
        use super::super::transform_codex_chat::{
            build_codex_tool_context_from_request, restricted_edit_request,
        };
        let context = build_codex_tool_context_from_request(&restricted_edit_request());
        for name in ["read", "edit", "functions__edit"] {
            let chunk = json!({"id":"r1","choices":[{"delta":{"tool_calls":[
                {"id":"c1","function":{"name":name,"arguments":r#"{"input":"test"}"#}}
            ]}}]});
            let output = collect_with_context(
                vec![&format!("data: {chunk}\n\n"), "data: [DONE]\n\n"],
                context.clone(),
            )
            .await;
            if name == "read" {
                assert_eq!(output.matches("event: response.failed").count(), 1);
                assert!(output.contains("invalid_tool_call"));
                assert!(!output.contains("response.output_item"));
                assert!(!output.contains("response.completed"));
            } else {
                assert!(output.contains("event: response.completed"));
                assert!(output.contains(r#""namespace":"functions""#));
                assert!(output.contains(r#""type":"custom_tool_call""#));
                assert!(output.contains(r#""input":"test""#));
            }
        }
    }

    #[tokio::test]
    async fn restricted_prefix_cannot_turn_an_excluded_long_name_into_a_short_call() {
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&json!({
                "tools":[{"type":"function","name":"read"},{"type":"function","name":"read_file"}],
                "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[
                    {"type":"function","name":"read"}
                ]}
            }));
        for (first, last) in [
            ("read_file", ""),
            ("read", "_file"),
            ("read", "read_file"),
            ("read", ""),
        ] {
            let frame = |name: &str, args: &str| {
                let part = json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"c1","function":{"name":name,"arguments":args}}
                ]}}]});
                format!("data: {part}\n\n")
            };
            let output = collect_with_context(
                vec![&frame(first, ""), &frame(last, "{}"), "data: [DONE]\n\n"],
                context.clone(),
            )
            .await;
            if first == "read" && last.is_empty() {
                assert!(output.contains("event: response.completed"));
                assert!(output.contains(r#""name":"read""#));
            } else {
                assert_eq!(output.matches("event: response.failed").count(), 1);
                assert!(!output.contains("response.output_item"));
                assert!(!output.contains("response.completed"));
            }
        }
    }

    #[tokio::test]
    async fn split_tool_names_keep_their_namespace_from_start_to_finish() {
        let request = json!({
            "tools": [
                {"type": "namespace", "name": "functions", "tools": [
                    {"type": "custom", "name": "exec"}, {"type": "custom", "name": "apply_patch"},
                    {"type": "custom", "name": "llm_query"}
                ]},
                {"type":"function","name":"apply"},
                {"type": "namespace", "name": "mcp__server", "tools": [{"type": "function", "name": "exec"}]}
            ]
        });
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        assert!(context.lookup_chat_name("exec").is_none());
        for (prefix, middle, suffix, ns, kind, name) in [
            (
                "l",
                "",
                "lm_query",
                "functions",
                "custom_tool_call",
                "llm_query",
            ),
            (
                "l",
                "l",
                "m_query",
                "functions",
                "custom_tool_call",
                "llm_query",
            ),
            (
                "l",
                "ll",
                "llm_query",
                "functions",
                "custom_tool_call",
                "llm_query",
            ),
            (
                "apply",
                "",
                "_patch",
                "functions",
                "custom_tool_call",
                "apply_patch",
            ),
            (
                "apply",
                "",
                "apply_patch",
                "functions",
                "custom_tool_call",
                "apply_patch",
            ),
            (
                "mcp__server__",
                "",
                "exec",
                "mcp__server",
                "function_call",
                "exec",
            ),
            (
                "functions__",
                "",
                "exec",
                "functions",
                "custom_tool_call",
                "exec",
            ),
            (
                "functions__",
                "",
                "functions__exec",
                "functions",
                "custom_tool_call",
                "exec",
            ),
            (
                "apply_",
                "",
                "patch",
                "functions",
                "custom_tool_call",
                "apply_patch",
            ),
            (
                "apply_",
                "",
                "apply_patch",
                "functions",
                "custom_tool_call",
                "apply_patch",
            ),
        ] {
            let start = json!({"id":"c1", "function":{"name":prefix}});
            let intermediate = json!({"function":{"name":middle}});
            let end = json!({"function":{"name":suffix, "arguments":r#"{"input":"sample"}"#}});
            let frame = |call: Value| {
                let chunk = json!({"id":"r1","choices":[{"delta":{"tool_calls":[call]}}]});
                format!("data: {chunk}\n\n")
            };
            let output = collect_with_context(
                vec![
                    &frame(start),
                    &frame(intermediate),
                    &frame(end),
                    "data: [DONE]\n\n",
                ],
                context.clone(),
            )
            .await;
            let events = parse_sse_events(&output);
            let find = |kind: &str| events.iter().find(|event| event["type"] == kind).unwrap();
            for item in [
                &find("response.output_item.added")["item"],
                &find("response.output_item.done")["item"],
                &find("response.completed")["response"]["output"][0],
            ] {
                assert_eq!(item["type"], kind);
                assert_eq!(item["namespace"], ns);
                assert_eq!(item["name"], name);
            }
            if kind == "custom_tool_call" {
                assert_eq!(
                    find("response.custom_tool_call_input.done")["input"],
                    "sample"
                );
                assert!(!output.contains("response.function_call_arguments"));
            } else {
                assert!(!output.contains("custom_tool_call"));
            }
        }
    }

    #[tokio::test]
    async fn restores_custom_tool_input_stream_events() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{ "type": "custom", "name": "exec" }]
        });
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        let output = collect_with_context(
            vec![
                "data: {\"id\":\"chatcmpl_custom\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_custom\",\"type\":\"function\",\"function\":{\"name\":\"exec\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_custom\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"input\\\":\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_custom\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"ls -la\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            context,
        )
        .await;

        assert!(output.contains("event: response.custom_tool_call_input.delta"));
        assert!(output.contains("event: response.custom_tool_call_input.done"));
        assert!(!output.contains("event: response.function_call_arguments.delta"));
        assert!(!output.contains("event: response.function_call_arguments.done"));
        assert!(output.contains("\"id\":\"ctc_call_custom\""));
        assert!(output.contains("\"type\":\"custom_tool_call\""));
        assert!(output.contains("\"name\":\"exec\""));
        assert!(output.contains("\"input\":\"ls -la\""));
    }

    #[tokio::test]
    async fn canonicalizes_streamed_tool_call_arguments_on_done_events() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_args\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_args\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{ \\\"b\\\": 2,\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_args\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\" \\\"a\\\": 1 }\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains(r#""arguments":"{\"a\":1,\"b\":2}""#));
    }

    // Adapted from farion1231/cc-switch f2906db6
    #[tokio::test]
    async fn keeps_gemini_tool_call_extra_content_on_done_item() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_gemini\",\"model\":\"gemini-3-pro-preview\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\"},\"extra_content\":{\"google\":{\"thought_signature\":\"sig-abc\"}}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_gemini\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"ls\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        let events = parse_sse_events(&output);
        let done = events
            .iter()
            .find(|event| {
                event["type"] == "response.output_item.done"
                    && event["item"]["type"] == "function_call"
            })
            .unwrap();
        assert_eq!(
            done["item"]["extra_content"]["google"]["thought_signature"],
            "sig-abc"
        );
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(
            completed["response"]["output"][0]["extra_content"]["google"]["thought_signature"],
            "sig-abc"
        );

        // Calls without it stay unchanged.
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_plain\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"exec_command\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let done = events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .unwrap();
        assert!(done["item"].get("extra_content").is_none());
    }

    #[tokio::test]
    async fn preserves_reasoning_content_on_streamed_tool_call_items() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_tool_reasoning\",\"model\":\"deepseek-v4-flash\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need file.\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_reasoning\",\"model\":\"deepseek-v4-flash\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_reasoning\",\"model\":\"deepseek-v4-flash\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.output_item.done"));
        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"reasoning_content\":\"Need file.\""));
    }

    #[tokio::test]
    async fn preserves_late_reasoning_content_on_streamed_tool_call_items() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"deepseek-v4-flash\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"deepseek-v4-flash\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"deepseek-v4-flash\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need file.\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"deepseek-v4-flash\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.output_item.done"));
        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"reasoning_content\":\"Need file.\""));
    }

    #[tokio::test]
    async fn restores_namespace_on_streamed_tool_call_items() {
        let request = json!({
            "model": "gpt-5.4",
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_tool_search_1",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__codex_apps__gmail",
                    "tools": [{
                        "type": "function",
                        "name": "_search_emails",
                        "description": "Search Gmail.",
                        "parameters": {"type": "object"}
                    }]
                }]
            }]
        });
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        let output = collect_with_context(
            vec![
                "data: {\"id\":\"chatcmpl_gmail\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_gmail\",\"type\":\"function\",\"function\":{\"name\":\"mcp__codex_apps__gmail___search_emails\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_gmail\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"query\\\":\\\"in:inbox\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            context,
        )
        .await;

        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"namespace\":\"mcp__codex_apps__gmail\""));
        assert!(output.contains("\"name\":\"_search_emails\""));
        assert!(output.contains(r#""arguments":"{\"query\":\"in:inbox\"}""#));
    }

    #[tokio::test]
    async fn restores_tool_search_on_streamed_tool_call_items() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": "Search for Gmail tools."
        });
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        let output = collect_with_context(
            vec![
                "data: {\"id\":\"chatcmpl_tool_search\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_tool_search_1\",\"type\":\"function\",\"function\":{\"name\":\"tool_search\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_tool_search\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"query\\\":\\\"Gmail search emails\\\",\\\"limit\\\":10}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            context,
        )
        .await;

        assert!(output.contains("\"type\":\"tool_search_call\""));
        assert!(output.contains("\"execution\":\"client\""));
        assert!(output.contains("\"call_id\":\"call_tool_search_1\""));
        assert!(output.contains("\"query\":\"Gmail search emails\""));
    }

    #[tokio::test]
    async fn stream_error_emits_failed_without_completed() {
        let upstream = stream::iter(vec![Err::<Bytes, std::io::Error>(std::io::Error::other(
            "boom",
        ))]);
        let converted = create_responses_sse_stream_from_chat(upstream);
        let bytes: Vec<Bytes> = converted.map(|item| item.unwrap()).collect().await;
        let output = String::from_utf8(bytes.concat()).unwrap();

        assert!(output.contains("event: response.failed"));
        assert!(!output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn stream_end_with_output_without_finish_reason_emits_incomplete_without_failed() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_truncated\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
        ])
        .await;

        assert!(output.contains("event: response.completed"));
        assert!(output.contains("\"status\":\"incomplete\""));
        assert!(output.contains("\"incomplete_details\":{\"reason\":\"max_output_tokens\"}"));
        assert!(!output.contains("event: response.failed"));
    }

    #[tokio::test]
    async fn truncated_tool_call_is_marked_incomplete_not_completed() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_cut_tool\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_cut\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\\\"content\\\":\\\"hel\"}}]},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        let events = parse_sse_events(&output);
        let done_item = events
            .iter()
            .find(|event| {
                event["type"] == "response.output_item.done"
                    && event["item"]["type"] == "function_call"
            })
            .expect("tool call item is still delivered");
        assert_eq!(done_item["item"]["status"], "incomplete");
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["status"], "incomplete");
        assert_eq!(completed["response"]["output"][0]["status"], "incomplete");
    }

    #[tokio::test]
    async fn stream_end_without_output_or_finish_reason_emits_failed_without_completed() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_truncated\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{}}]}\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("stream_truncated"));
        assert!(!output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn chat_sse_error_event_emits_failed_without_completed() {
        let output = collect(vec![
            "event: error\ndata: {\"error\":{\"message\":\"bad request\",\"type\":\"invalid_request_error\"}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("bad request"));
        assert!(output.contains("invalid_request_error"));
        assert!(!output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn chat_sse_data_only_error_emits_failed_without_completed() {
        let output = collect(vec![
            "data: {\"error\":{\"message\":\"quota exceeded\",\"code\":\"rate_limit_exceeded\"}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("quota exceeded"));
        assert!(output.contains("rate_limit_exceeded"));
        assert!(!output.contains("event: response.completed"));
    }

    // Adapted from farion1231/cc-switch a94f997f
    #[tokio::test]
    async fn chat_sse_numeric_error_code_keeps_message_as_string_code() {
        for prefix in ["", "event: error\n"] {
            let chunk = format!(
                "{prefix}data: {{\"error\":{{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"Quota exceeded for metric\"}}}}\n\n"
            );
            let output = collect(vec![&chunk, "data: [DONE]\n\n"]).await;
            let events = parse_sse_events(&output);
            let failed = events
                .iter()
                .find(|event| event["type"] == "response.failed")
                .unwrap();

            assert_eq!(failed["response"]["error"]["code"], "429");
            assert_eq!(
                failed["response"]["error"]["message"],
                "Quota exceeded for metric"
            );
            assert!(failed["response"]["error"].get("param").is_none());
            assert!(!output.contains("event: response.completed"));
        }
    }

    #[tokio::test]
    async fn chat_sse_gemini_overflow_carries_context_length_exceeded() {
        let output = collect(vec![
            "data: {\"error\":{\"code\":400,\"status\":\"INVALID_ARGUMENT\",\"message\":\"The input token count exceeds the maximum number of tokens allowed 1048576.\"}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let failed = events
            .iter()
            .find(|event| event["type"] == "response.failed")
            .unwrap();
        assert_eq!(
            failed["response"]["error"]["code"],
            "context_length_exceeded"
        );
        assert!(!output.contains("event: response.completed"));
    }

    // Adapted from farion1231/cc-switch f318e65e
    async fn terminal_boundary_output(prefix: String, tail: Option<&str>) -> String {
        let mut chunks = vec![Ok(Bytes::from(prefix))];
        match tail {
            Some("transport") => chunks.push(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "late reset",
            ))),
            Some(data) => chunks.push(Ok(Bytes::from(data.to_owned()))),
            None => {}
        }
        create_responses_sse_stream_from_chat(stream::iter(chunks))
            .map(|chunk| String::from_utf8(chunk.unwrap().to_vec()).unwrap())
            .collect::<Vec<_>>()
            .await
            .concat()
    }

    #[tokio::test]
    async fn done_preserves_terminal_result_against_late_input() {
        for reason in ["stop", "length"] {
            let prefix = format!(
                "data: {{\"id\":\"fixed\",\"model\":\"test\",\"choices\":[{{\"delta\":{{\"content\":\"visible\"}},\"finish_reason\":\"{reason}\"}}]}}\n\n\
                 data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":7,\"completion_tokens\":11}}}}\n\n\
                 data: [DONE]\n\n"
            );
            let expected = terminal_boundary_output(prefix.clone(), None).await;
            assert_eq!(expected.matches("event: response.completed\n").count(), 1);
            assert!(expected.contains("\"output_tokens\":11"));
            assert!(expected.contains("\"input_tokens\":7"));
            for tail in [
                "transport",
                "data: [DONE]\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n\n",
                "event: error\ndata: {\"error\":{\"message\":\"late error\"}}\n\n",
            ] {
                let actual = terminal_boundary_output(prefix.clone(), Some(tail)).await;
                assert_eq!(actual, expected, "{reason}, {tail}");
                if tail != "transport" {
                    let actual = terminal_boundary_output(format!("{prefix}{tail}"), None).await;
                    assert_eq!(actual, expected, "same chunk: {reason}, {tail}");
                }
            }
        }
    }

    #[tokio::test]
    async fn finish_reason_without_done_still_reports_transport_error() {
        let prefix = "data: {\"id\":\"fixed\",\"choices\":[{\"delta\":{\"content\":\"visible\"},\"finish_reason\":\"stop\"}]}\n\n";
        let actual = terminal_boundary_output(prefix.to_owned(), Some("transport")).await;
        assert_eq!(actual.matches("event: response.failed\n").count(), 1);
        assert!(!actual.contains("event: response.completed\n"));
    }

    #[tokio::test]
    async fn done_closes_without_waiting_for_upstream_eof() {
        let upstream = stream::once(async {
            Ok::<_, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n"))
        })
        .chain(stream::pending());
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            create_responses_sse_stream_from_chat(upstream).collect::<Vec<_>>(),
        )
        .await
        .expect("a terminal response must not await another upstream chunk");
    }

    #[tokio::test]
    async fn converts_mistral_chunked_content_to_reasoning_and_text() {
        let output = collect(vec![
            "data: {\"id\":\"c1\",\"created\":1,\"model\":\"mistral-large-4\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"created\":1,\"model\":\"mistral-large-4\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"We \"}]}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"created\":1,\"model\":\"mistral-large-4\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"add\"}],\"closed\":true},{\"type\":\"text\",\"text\":\"39\"}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"created\":1,\"model\":\"mistral-large-4\",\"choices\":[{\"delta\":{\"content\":\"1\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "reasoning");
        assert_eq!(items[0]["summary"][0]["text"], "We add");
        assert_eq!(items[1]["type"], "message");
        assert_eq!(items[1]["content"][0]["text"], "391");
    }

    #[tokio::test]
    async fn surfaces_delta_refusal_and_content_filter_as_incomplete() {
        let output = collect(vec![
            "data: {\"id\":\"c_ref\",\"created\":1,\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"refusal\":\"Cannot comply with that request.\"}}]}\n\n",
            "data: {\"id\":\"c_ref\",\"created\":1,\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let incomplete = events
            .iter()
            .find(|event| event["type"] == "response.incomplete")
            .expect("content_filter should emit response.incomplete");
        assert_eq!(incomplete["response"]["status"], "incomplete");
        assert_eq!(
            incomplete["response"]["incomplete_details"]["reason"],
            "content_filter"
        );
        let items = incomplete["response"]["output"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["type"], "message");
        assert_eq!(
            items[0]["content"][0]["text"],
            "Cannot comply with that request."
        );
        assert!(!output.contains("event: response.completed\n"));
    }

    #[tokio::test]
    async fn reasoning_only_length_truncation_emits_response_incomplete() {
        let output = collect(vec![
            "data: {\"id\":\"c_rlen\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"Still thinking deeply...\"}}]}\n\n",
            "data: {\"id\":\"c_rlen\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let incomplete = events
            .iter()
            .find(|event| event["type"] == "response.incomplete")
            .expect("reasoning-only length truncation should emit response.incomplete");
        assert_eq!(incomplete["response"]["status"], "incomplete");
        assert_eq!(
            incomplete["response"]["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        let items = incomplete["response"]["output"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["type"], "reasoning");
        assert_eq!(items[0]["summary"][0]["text"], "Still thinking deeply...");
        assert!(!output.contains("event: response.completed\n"));
    }
}
