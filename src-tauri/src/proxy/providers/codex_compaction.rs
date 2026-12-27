//! Codex 远程压缩（Responses compaction V2）与第三方模型之间的桥接。
//!
//! Adapted from farion1231/cc-switch 0e49c881 (MIT).

use crate::proxy::sse::{split_sse_lines, strip_sse_field, SseBuffer};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use serde_json::{json, Value};

pub(crate) const CCSWITCH_COMPACTION_PREFIX: &str = "ccswitch-compaction-v1:";

/// CC Switch 自己包装进 `encrypted_content` 的内容都以它开头，官方后端一律解不开。
const CCSWITCH_ENVELOPE_PREFIX: &str = "ccswitch-";

/// 与 codex-rs `prompts/templates/compact/prompt.md` 一致（Codex 本地压缩用的提示词）。
pub(crate) const COMPACT_PROMPT: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.

Include:
- Current progress and key decisions made
- Important context, constraints, or user preferences
- What remains to be done (clear next steps)
- Any critical data, examples, or references needed to continue

Be concise, structured, and focused on helping the next LLM seamlessly continue the work.
";

/// 与 codex-rs `prompts/templates/compact/summary_prefix.md` 一致；Codex 本地压缩把摘要
/// 写成 `{SUMMARY_PREFIX}\n{summary}` 的用户消息，这里保持同一形态。
pub(crate) const SUMMARY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";

/// 历史里的压缩条目是别家的密文、当前模型读不了时，用这句话占位。
pub(crate) const OPAQUE_COMPACTION_NOTE: &str =
    "[earlier conversation was compacted; the summary is stored in a format this model cannot read]";

/// Codex 在历史里回放的压缩条目类型（`compaction_summary` 是 `compaction` 的别名）。
pub(crate) fn is_compaction_item(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("compaction" | "compaction_summary" | "context_compaction")
    )
}

pub(crate) fn is_compaction_trigger(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("compaction_trigger")
}

/// 这个 Responses 请求是不是一次 V2 压缩。
pub(crate) fn is_compaction_request(body: &Value) -> bool {
    body.get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(is_compaction_trigger))
}

pub(crate) fn encode_compaction_summary(summary: &str) -> String {
    format!(
        "{CCSWITCH_COMPACTION_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(summary.as_bytes())
    )
}

/// 解开 CC Switch 包装的摘要；别家密文或损坏的内容返回 None。
pub(crate) fn decode_compaction_summary(encrypted_content: &str) -> Option<String> {
    let encoded = encrypted_content.strip_prefix(CCSWITCH_COMPACTION_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    String::from_utf8(bytes).ok()
}

fn is_ccswitch_envelope(encrypted_content: &str) -> bool {
    encrypted_content.starts_with(CCSWITCH_ENVELOPE_PREFIX)
}

fn compaction_encrypted_content(item: &Value) -> Option<&str> {
    item.get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn is_empty_compaction(item: &Value) -> bool {
    is_compaction_item(item) && compaction_encrypted_content(item).is_none()
}

fn discard_empty_compactions(response: &mut Value) {
    if let Some(output) = response.get_mut("output").and_then(Value::as_array_mut) {
        output.retain(|item| !is_empty_compaction(item));
    }
}

// Adapted from farion1231/cc-switch 8b57c574d6 (MIT). A placeholder
// without a payload cannot restore context on the next turn.
fn has_native_compaction(items: &[Value]) -> bool {
    items
        .iter()
        .any(|item| is_compaction_item(item) && compaction_encrypted_content(item).is_some())
}

/// CC Switch 自己包装的压缩条目，解回摘要正文；别的条目返回 None。
fn own_compaction_summary(item: &Value) -> Option<String> {
    if !is_compaction_item(item) {
        return None;
    }
    compaction_encrypted_content(item).and_then(decode_compaction_summary)
}

/// 看不出来源的压缩条目：别家签发的密文，或没有载荷的标记。
pub(crate) fn is_unrecognized_compaction_item(item: &Value) -> bool {
    is_compaction_item(item) && own_compaction_summary(item).is_none()
}

fn own_compaction_message(summary: &str) -> Value {
    user_message_item(&format!("{SUMMARY_PREFIX}\n{summary}"))
}

/// 压缩条目回放给第三方模型时的文字。没有载荷的 `context_compaction` 只是个标记，返回 None。
pub(crate) fn compaction_item_replay_text(item: &Value) -> Option<String> {
    let encrypted_content = compaction_encrypted_content(item)?;
    Some(match decode_compaction_summary(encrypted_content) {
        Some(summary) => format!("{SUMMARY_PREFIX}\n{summary}"),
        None => OPAQUE_COMPACTION_NOTE.to_string(),
    })
}

pub(crate) fn user_message_item(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": text }]
    })
}

/// 压缩请求里 `compaction_trigger` 所在位置换成的那条用户消息。
pub(crate) fn compaction_prompt_item() -> Value {
    user_message_item(COMPACT_PROMPT)
}

/// 压缩回合要交回 Codex 的唯一一个 compaction 条目。
pub(crate) fn compaction_output_item(summary: &str) -> Value {
    json!({
        "type": "compaction",
        "id": format!("cmp_{}", uuid::Uuid::new_v4().simple()),
        "encrypted_content": encode_compaction_summary(summary)
    })
}

/// 从本回合的输出条目里取摘要正文：所有 assistant message 的文字按顺序拼起来。
pub(crate) fn summary_from_output_items<'a>(items: impl IntoIterator<Item = &'a Value>) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(content) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in content {
            if part.get("type").and_then(Value::as_str) != Some("output_text") {
                continue;
            }
            if let Some(text) = part
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                parts.push(text);
            }
        }
    }
    parts.join("\n\n")
}

/// 为非流式原生 Responses 第三方上游的压缩回合补上 compaction 输出条目。
pub(crate) fn apply_native_compaction_to_response(response: &mut Value) {
    let status = response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    if status != "completed" {
        return;
    }
    discard_empty_compactions(response);
    if response
        .get("output")
        .and_then(Value::as_array)
        .is_some_and(|items| has_native_compaction(items))
    {
        return;
    }
    let summary = response
        .get("output")
        .and_then(Value::as_array)
        .map(summary_from_output_items)
        .unwrap_or_default();
    if summary.is_empty() {
        response["status"] = json!("failed");
        response["error"] = json!({
            "type": "compaction_summary_empty",
            "message": "Upstream returned no summary text for the compaction turn"
        });
        return;
    }
    let item = compaction_output_item(&summary);
    match response.get_mut("output").and_then(Value::as_array_mut) {
        Some(output) => output.push(item),
        None => response["output"] = json!([item]),
    }
}

/// 原生 Responses 格式的第三方上游：压缩触发是 Codex 私有协议，普通 Responses 网关收到
/// 只会回一条普通消息（Codex 照样 Fatal），这里改成和 Chat / Anthropic 转换一样的摘要回合；
/// CC Switch 包装的压缩摘要谁都解不开，转成用户消息。
pub(crate) fn prepare_native_third_party_request(body: &mut Value) -> bool {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    // IDs invented by the Chat/Anthropic/Gemini adapters do not identify
    // stored items at a native upstream. Preserve native and opaque state.
    // Adapted from farion1231/cc-switch d46474021 (MIT).
    let mut stripped = false;
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        if item.get("type").and_then(Value::as_str) == Some("reasoning")
            && item
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("rs_resp_"))
            && item
                .get("encrypted_content")
                .is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            item.remove("id");
            stripped = true;
        }
    }
    if !items
        .iter()
        .any(|item| is_compaction_trigger(item) || own_compaction_summary(item).is_some())
    {
        return stripped;
    }

    let mut compaction = false;
    let rewritten: Vec<Value> = items
        .iter()
        .map(|item| {
            if is_compaction_trigger(item) {
                compaction = true;
                compaction_prompt_item()
            } else if let Some(summary) = own_compaction_summary(item) {
                own_compaction_message(&summary)
            } else {
                item.clone()
            }
        })
        .collect();
    body["input"] = Value::Array(rewritten);

    if compaction {
        shape_summary_turn_request(body);
    }
    true
}

/// 压缩回合被原生 Responses 第三方拒绝（HTTP 400）后的重试请求体：改写同
/// [`prepare_native_third_party_request`]，但不带 `tool_choice`。有的上游不收
/// `tool_choice: "none"`，整个请求只回一句「Invalid request」（Kimi For Coding 实测）。
pub(crate) fn compaction_retry_without_tool_choice(request: &Value) -> Option<Value> {
    if !is_compaction_request(request) || !request_has_tools(request) {
        return None;
    }
    let mut body = request.clone();
    prepare_native_third_party_request(&mut body);
    body.as_object_mut()?.remove("tool_choice")?;
    Some(body)
}

/// Responses Lite can supply tools in input even with an empty top-level array.
/// Adapted from farion1231/cc-switch 8b57c574d6 and 56ac21cf1a (MIT).
pub(super) fn request_has_tools(body: &Value) -> bool {
    let declares_tools = |item: &Value| {
        item.get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
    };
    declares_tools(body)
        || body
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("additional_tools" | "tool_search_output")
                    ) && declares_tools(item)
                })
            })
}

fn shape_summary_turn_request(body: &mut Value) {
    let has_tools = request_has_tools(body);
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if has_tools {
        obj.insert("tool_choice".to_string(), json!("none"));
    } else {
        obj.remove("tool_choice");
        obj.remove("parallel_tool_calls");
    }
    let text_is_empty = obj
        .get_mut("text")
        .and_then(Value::as_object_mut)
        .map(|text| {
            text.remove("format");
            text.is_empty()
        })
        .unwrap_or(false);
    if text_is_empty {
        obj.remove("text");
    }
}

/// codex-rs `ResponseItem::id_prefix` 与 OpenAI 实测校验一致的类型 → id 前缀。
fn expected_item_id_prefix(item_type: &str) -> Option<&'static str> {
    Some(match item_type {
        "message" => "msg_",
        "agent_message" => "amsg_",
        "reasoning" => "rs_",
        "function_call" => "fc_",
        "custom_tool_call" => "ctc_",
        "tool_search_call" => "tsc_",
        "web_search_call" => "ws_",
        _ => return None,
    })
}

/// id 前缀和条目类型对不上（转换器产出的、别家签发的）就去掉 id，返回是否去掉了。
pub(crate) fn strip_mismatched_item_id(item: &mut Value, item_type: &str) -> bool {
    let Some(prefix) = expected_item_id_prefix(item_type) else {
        return false;
    };
    let bad_id = item
        .get("id")
        .is_some_and(|id| !id.as_str().is_some_and(|id| id.starts_with(prefix)));
    bad_id
        && item
            .as_object_mut()
            .is_some_and(|obj| obj.remove("id").is_some())
}

/// 发往官方（ChatGPT 登录直通）前，清理同一线程里第三方回合留下、官方一定会拒的东西。
pub(crate) fn scrub_ccswitch_state_for_official(body: &mut Value) -> bool {
    let stored = body.get("store").and_then(Value::as_bool) == Some(true);
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };

    let mut changed = false;
    let mut scrubbed = Vec::with_capacity(items.len());
    for mut item in std::mem::take(items) {
        let item_type = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        if let Some(summary) = own_compaction_summary(&item) {
            changed = true;
            scrubbed.push(own_compaction_message(&summary));
            continue;
        }

        if item_type == "reasoning" {
            let foreign = match compaction_encrypted_content(&item) {
                Some(encrypted_content) => is_ccswitch_envelope(encrypted_content),
                None => !stored,
            };
            if foreign {
                changed = true;
                continue;
            }
        }

        changed |= strip_mismatched_item_id(&mut item, &item_type);

        scrubbed.push(item);
    }
    *items = scrubbed;
    changed
}

/// 原生 Responses 第三方上游的压缩回合：上游只回了普通消息，在 `response.completed`
/// 之前补上唯一一个 compaction 条目。
pub(crate) fn create_native_compaction_sse_stream<E>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    E: std::error::Error + Send + 'static,
{
    async_stream::stream! {
        let mut sse = SseBuffer::new();
        let mut state = NativeCompactionState::default();

        tokio::pin!(stream);

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if let Err(error) = sse.try_push_bytes(&bytes) {
                        yield Err(error);
                        return;
                    }
                    while let Some(block) = sse.next_block() {
                        if block.trim().is_empty() {
                            continue;
                        }
                        match state.handle_block(&block) {
                            Ok(events) => for event in events { yield Ok(event); },
                            Err(error) => {
                                yield Err(error);
                                return;
                            }
                        }
                    }
                }
                Err(e) => {
                    yield Err(std::io::Error::other(e.to_string()));
                    return;
                }
            }
        }

        let tail = sse.take_tail();
        if !tail.trim().is_empty() {
            match state.handle_block(&tail) {
                Ok(events) => for event in events { yield Ok(event); },
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        if !state.pending.is_empty() {
            yield Err(NativeCompactionState::unresolved_eof());
        }
    }
}

#[derive(Default)]
struct NativeCompactionState {
    done_items: Vec<Value>,
    next_output_index: u64,
    // An empty added item can acquire its payload at done. Until then all
    // subsequent indices depend on whether that item will be retained.
    pending: std::collections::HashSet<u64>,
    queued: Vec<String>,
    queued_bytes: usize,
    discarded: Vec<u64>,
}

impl NativeCompactionState {
    fn unresolved_eof() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "Compaction stream ended before the pending output was resolved",
        )
    }

    fn discard(&mut self, index: u64) {
        if let Err(at) = self.discarded.binary_search(&index) {
            self.discarded.insert(at, index);
        }
    }

    fn parse_event(block: &str) -> Option<Value> {
        let data = split_sse_lines(block)
            .into_iter()
            .filter_map(|line| strip_sse_field(line, "data"))
            .collect::<Vec<_>>()
            .join("\n");
        serde_json::from_str(&data).ok()
    }

    fn handle_block(&mut self, block: &str) -> std::io::Result<Vec<Bytes>> {
        if !self.pending.is_empty()
            && split_sse_lines(block)
                .into_iter()
                .any(|line| strip_sse_field(line, "data").is_some_and(|s| s.trim() == "[DONE]"))
        {
            return Err(Self::unresolved_eof());
        }
        let Some(event) = Self::parse_event(block) else {
            return Ok(vec![Bytes::from(format!("{block}\n\n"))]);
        };
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| {
                split_sse_lines(block)
                    .into_iter()
                    .find_map(|line| strip_sse_field(line, "event"))
            })
            .unwrap_or_default();
        let empty = event.get("item").is_some_and(is_empty_compaction);
        if let Some(index) = event.get("output_index").and_then(Value::as_u64) {
            match kind {
                "response.output_item.added" if empty => {
                    self.pending.insert(index);
                }
                "response.output_item.done" => {
                    self.pending.remove(&index);
                    if empty {
                        self.discard(index);
                    }
                }
                _ => {}
            }
        } else if empty {
            return Ok(Vec::new());
        }
        if matches!(
            kind,
            "response.completed" | "response.failed" | "response.incomplete" | "error"
        ) {
            // Some upstreams skip done and send the payload only at completion.
            for index in std::mem::take(&mut self.pending) {
                let final_item = event.pointer(&format!("/response/output/{index}"));
                if !final_item
                    .is_some_and(|item| is_compaction_item(item) && !is_empty_compaction(item))
                {
                    self.discard(index);
                }
            }
        }
        if !self.pending.is_empty() {
            self.queued_bytes = self.queued_bytes.saturating_add(block.len());
            if self.queued_bytes > crate::security_limits::MAX_SSE_FRAME_BYTES
                || self.queued.len() >= 65_536
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Unresolved compaction events exceeded the buffer limit",
                ));
            }
            self.queued.push(block.to_owned());
            return Ok(Vec::new());
        }
        let mut forwarded = Vec::new();
        self.queued_bytes = 0;
        for queued in std::mem::take(&mut self.queued) {
            if let Some(value) = Self::parse_event(&queued) {
                forwarded.extend(self.forward_item(&queued, value));
            }
        }
        if kind == "response.completed" {
            forwarded.extend(self.finish(event));
        } else if matches!(kind, "error" | "response.failed" | "response.incomplete") {
            forwarded.push(Bytes::from(format!("{block}\n\n")));
        } else {
            forwarded.extend(self.forward_item(block, event));
        }
        Ok(forwarded)
    }

    fn forward_item(&mut self, block: &str, mut event: Value) -> Option<Bytes> {
        let done = event.get("type").and_then(Value::as_str) == Some("response.output_item.done");
        let mut changed = false;
        if let Some(index) = event.get("output_index").and_then(Value::as_u64) {
            // A successful lookup means this event belongs to a discarded item.
            let before = self.discarded.binary_search(&index).err()?;
            let mapped = index.saturating_sub(before as u64);
            if done {
                self.next_output_index = self.next_output_index.max(mapped.saturating_add(1));
            }
            if mapped != index {
                event["output_index"] = json!(mapped);
                changed = true;
            }
        }
        if done {
            if let Some(item) = event.get("item") {
                self.done_items.push(item.clone());
            }
        }
        if changed {
            let kind = event.get("type").and_then(Value::as_str)?.to_owned();
            return Some(response_event_with(&kind, event));
        }
        Some(Bytes::from(format!("{block}\n\n")))
    }

    fn finish(&mut self, event: Value) -> Vec<Bytes> {
        let mut response = event.get("response").cloned().unwrap_or_else(|| json!({}));
        let status = response
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        if status == "incomplete" {
            return vec![response_event("response.incomplete", response)];
        }
        discard_empty_compactions(&mut response);
        let already_has_compaction = has_native_compaction(&self.done_items)
            || response
                .get("output")
                .and_then(Value::as_array)
                .is_some_and(|items| has_native_compaction(items));
        if already_has_compaction {
            return vec![response_event("response.completed", response)];
        }

        let mut summary = summary_from_output_items(&self.done_items);
        if summary.is_empty() {
            if let Some(output) = response.get("output").and_then(Value::as_array) {
                summary = summary_from_output_items(output);
            }
        }
        if summary.is_empty() {
            response["status"] = json!("failed");
            response["error"] = json!({
                "type": "compaction_summary_empty",
                "message": "Upstream returned no summary text for the compaction turn"
            });
            return vec![response_event("response.failed", response)];
        }

        if response
            .get("output")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
            && !self.done_items.is_empty()
        {
            response["output"] = Value::Array(std::mem::take(&mut self.done_items));
        }
        let item = compaction_output_item(&summary);
        let output_index = response
            .get("output")
            .and_then(Value::as_array)
            .map(|output| output.len() as u64)
            .unwrap_or(0)
            .max(self.next_output_index);
        let item_done = response_event_with(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            }),
        );
        match response.get_mut("output").and_then(Value::as_array_mut) {
            Some(output) => output.push(item),
            None => response["output"] = json!([item]),
        }
        vec![item_done, response_event("response.completed", response)]
    }
}

fn response_event(event: &str, response: Value) -> Bytes {
    response_event_with(event, json!({ "type": event, "response": response }))
}

fn response_event_with(event: &str, data: Value) -> Bytes {
    Bytes::from(format!(
        "event: {event}\ndata: {}\n\n",
        serde_json::to_string(&data).unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_events(output: &str) -> Vec<Value> {
        output
            .split("\n\n")
            .filter_map(|block| {
                split_sse_lines(block)
                    .into_iter()
                    .find_map(|line| strip_sse_field(line, "data"))
                    .and_then(|data| serde_json::from_str(data).ok())
            })
            .collect()
    }

    async fn run_native(input: &str) -> Vec<Value> {
        let upstream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(
            input.to_string(),
        ))]);
        let chunks: Vec<_> = create_native_compaction_sse_stream(upstream)
            .collect()
            .await;
        let merged = chunks
            .into_iter()
            .map(|chunk| String::from_utf8(chunk.unwrap().to_vec()).unwrap())
            .collect::<String>();
        parse_events(&merged)
    }

    #[test]
    fn native_third_party_removes_only_synthetic_reasoning_ids() {
        let mut body = json!({"input":[
            {"type":"reasoning","id":"rs_resp_local_0","summary":[{"text":"keep"}]},
            {"type":"reasoning","id":"rs_resp_local_1","encrypted_content":null,"content":[{"text":"ok"}]},
            {"type":"reasoning","id":"rs_resp_local_2","encrypted_content":"  "},
            {"type":"reasoning","id":"rs_resp_native","encrypted_content":"upstream-state"},
            {"type":"reasoning","id":"rs_resp_unknown","encrypted_content":[1]},
            {"type":"reasoning","id":"rs_native"},
            {"type":"function_call","id":"rs_resp_local_3","call_id":"1"},
            {"type":"message","id":"rs_resp_local_4"}
        ]});
        let mut expected = body.clone();
        for i in 0..3 {
            expected["input"][i].as_object_mut().unwrap().remove("id");
        }
        assert!(prepare_native_third_party_request(&mut body));
        assert_eq!(body, expected);
        assert!(!prepare_native_third_party_request(&mut body));
        assert!(!prepare_native_third_party_request(
            &mut json!({"input":"plain text"})
        ));
    }

    #[test]
    fn summary_envelope_round_trips_and_rejects_foreign_blobs() {
        let encoded = encode_compaction_summary("进度：修好了压缩\nnext: test");
        assert!(encoded.starts_with(CCSWITCH_COMPACTION_PREFIX));
        assert_eq!(
            decode_compaction_summary(&encoded).as_deref(),
            Some("进度：修好了压缩\nnext: test")
        );
        assert_eq!(decode_compaction_summary("gAAAAABopenai-blob"), None);
    }

    #[test]
    fn summary_recognizes_inline_tools_and_only_retries_real_tool_choices() {
        for kind in ["additional_tools", "tool_search_output"] {
            for available in [false, true] {
                let tools = if available {
                    json!([{"type":"function","name":"lookup"}])
                } else {
                    json!([])
                };
                let request = json!({
                    "input": [{"type":kind,"tools":tools},{"type":"compaction_trigger"}],
                    "tools": [], "tool_choice": "auto", "parallel_tool_calls": false
                });
                let mut forwarded = request.clone();
                assert!(prepare_native_third_party_request(&mut forwarded));
                assert_eq!(forwarded["input"][0], request["input"][0]);
                assert_eq!(
                    forwarded.get("tool_choice").and_then(Value::as_str),
                    available.then_some("none")
                );
                assert_eq!(forwarded.get("parallel_tool_calls").is_some(), available);
                let retry = compaction_retry_without_tool_choice(&request);
                assert_eq!(retry.is_some(), available);
                if let Some(mut retry) = retry {
                    assert!(retry.get("tool_choice").is_none());
                    assert!(!prepare_native_third_party_request(&mut retry));
                }
            }
        }
    }

    #[tokio::test]
    async fn native_compaction_aliases_survive_stream_and_json_without_a_duplicate() {
        for kind in ["compaction", "compaction_summary", "context_compaction"] {
            let item = json!({"type":kind,"encrypted_content":"upstream-payload"});
            let response = json!({"status":"completed","output":[item]});
            let mut non_streaming = response.clone();
            apply_native_compaction_to_response(&mut non_streaming);
            assert_eq!(non_streaming, response);
            let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
            let completed = json!({"type":"response.completed","response":response});
            let events = run_native(&format!("data: {completed}\n\n")).await;
            assert_eq!(events, [completed]);
            let terminal =
                json!({"type":"response.completed","response":{"status":"completed","output":[]}});
            let events = run_native(&format!("data: {done}\n\ndata: {terminal}\n\n")).await;
            assert_eq!(events, [done, terminal]);
        }
        let mut empty = json!({"output":[{"type":"compaction","encrypted_content":""}]});
        apply_native_compaction_to_response(&mut empty);
        assert_eq!(empty["error"]["type"], "compaction_summary_empty");
    }

    #[tokio::test]
    async fn empty_compaction_placeholders_do_not_duplicate_real_summaries() {
        for kind in ["compaction", "compaction_summary", "context_compaction"] {
            for payload in [json!(""), json!(" \t\n"), Value::Null] {
                let empty = json!({"type":kind, "encrypted_content":payload});
                let done =
                    json!({"type":"response.output_item.done","output_index":0,"item":empty});
                for with_summary in [false, true] {
                    let mut output = vec![empty.clone()];
                    if with_summary {
                        output.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"actual summary"}]}));
                    }
                    let mut response = json!({"status":"completed","output":output});
                    let completed = json!({"type":"response.completed","response":response});
                    let events =
                        run_native(&format!("data: {done}\n\ndata: {completed}\n\n")).await;
                    apply_native_compaction_to_response(&mut response);
                    let streamed = &events.last().unwrap()["response"];
                    if with_summary {
                        assert_eq!(events.len(), 2);
                        assert_eq!(events[0]["type"], "response.output_item.done");
                        assert_eq!(streamed["output"][1], events[0]["item"]);
                        for result in [&response, streamed] {
                            let items = result["output"].as_array().unwrap();
                            assert_eq!(items.len(), 2);
                            assert_eq!(items[0]["type"], "message");
                            assert_eq!(
                                own_compaction_summary(&items[1]).as_deref(),
                                Some("actual summary")
                            );
                        }
                    } else {
                        assert_eq!(events.len(), 1);
                        assert_eq!(events[0]["type"], "response.failed");
                        assert_eq!(*streamed, response);
                        assert_eq!(response["error"]["type"], "compaction_summary_empty");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn filtered_sse_placeholder_preserves_the_indices_of_every_surviving_event() {
        let blank = json!({"type":"compaction","id":"empty","encrypted_content":" "});
        let message = json!({"type":"message","id":"answer","role":"assistant",
            "content":[{"type":"output_text","text":"summary"}]});
        for (output, done_at) in [
            (json!([blank, message]), Some(1)),
            (json!([]), Some(1)),
            (json!([blank, message]), Some(2)),
            (json!([blank, message]), Some(5)),
            (json!([blank, message]), None),
        ] {
            let mut stream = vec![
                json!({"type":"response.output_item.added","item":blank,"output_index":0}),
                json!({"type":"response.output_item.added","item":message,"output_index":1}),
                json!({"type":"response.content_part.added","output_index":1,"content_index":0}),
                json!({"type":"response.output_text.delta","delta":"summary","output_index":1}),
                json!({"type":"response.output_item.done","item":message,"output_index":1}),
                json!({"type":"response.completed","response":{"status":"completed","output":output}}),
            ];
            if let Some(at) = done_at {
                stream.insert(
                    at,
                    json!({"type":"response.output_item.done","item":blank,"output_index":0}),
                );
            }
            let stream = stream
                .into_iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect::<String>();
            let events = run_native(&stream).await;
            assert_eq!(events.len(), 6);
            let items = events[5]["response"]["output"].as_array().unwrap();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0], message);
            assert_eq!(
                own_compaction_summary(&items[1]).as_deref(),
                Some("summary")
            );
            for event in &events[..4] {
                assert_eq!(event["output_index"], 0);
            }
            assert_eq!(events[4]["output_index"], 1);
            for event in [&events[0], &events[3], &events[4]] {
                let i = event["output_index"].as_u64().unwrap() as usize;
                assert_eq!(event["item"], items[i]);
            }
        }
    }

    #[tokio::test]
    async fn initially_empty_native_item_can_finish_with_an_opaque_payload() {
        let initial = json!({"type":"compaction","id":"cmp"});
        let item = json!({"type":"compaction","id":"cmp","encrypted_content":" native "});
        let added = json!({"type":"response.output_item.added","item":initial,"output_index":0});
        let done = json!({"type":"response.output_item.done","item":item,"output_index":0});
        let completed = json!({"type":"response.completed","response":{"output":[item]}});
        let events = run_native(&format!(
            "data: {added}\n\ndata: {done}\n\ndata: {completed}\n\n"
        ))
        .await;
        assert_eq!(events, [added, done, completed]);
    }

    #[test]
    fn pending_compaction_is_bounded_even_if_done_never_arrives() {
        let mut state = NativeCompactionState::default();
        let added = json!({"type":"response.output_item.added","item":{"type":"compaction"},"output_index":0});
        assert!(state
            .handle_block(&format!("data: {added}"))
            .unwrap()
            .is_empty());
        state.queued_bytes = crate::security_limits::MAX_SSE_FRAME_BYTES;
        let delta = json!({"type":"response.output_text.delta","output_index":1,"delta":"more"});
        let error = state.handle_block(&format!("data: {delta}")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn pending_compaction_propagates_errors_and_rejects_truncated_streams() {
        let added = json!({"type":"response.output_item.added","item":{"type":"compaction"},"output_index":0});
        let error = json!({"type":"error","message":"upstream failed"});
        let events = run_native(&format!("data: {added}\n\ndata: {error}\n\n")).await;
        assert_eq!(events, [error]);
        let named_error = json!({"message":"upstream error without type"});
        let events = run_native(&format!(
            "data: {added}\n\nevent: error\ndata: {named_error}\n\n"
        ))
        .await;
        assert_eq!(events, [named_error]);

        for tail in ["", "\n\ndata: [DONE]\n\n"] {
            let upstream = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(format!(
                "data: {added}{tail}"
            )))]);
            let chunks: Vec<_> = create_native_compaction_sse_stream(upstream)
                .collect()
                .await;
            assert_eq!(chunks.len(), 1);
            assert_eq!(
                chunks[0].as_ref().unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[test]
    fn compaction_retry_without_tool_choice_strips_only_tool_choice() {
        let request = json!({
            "model": "kimi-k3",
            "tools": [{ "type": "function", "name": "shell" }],
            "input": [
                { "type": "message", "role": "user", "content": "hi" },
                { "type": "compaction_trigger" }
            ]
        });
        let retried = compaction_retry_without_tool_choice(&request).expect("retry body");
        assert!(retried.get("tool_choice").is_none());
        assert!(retried.get("tools").is_some());
        let input = retried["input"].as_array().unwrap();
        assert_eq!(input.last().unwrap()["content"][0]["text"], COMPACT_PROMPT);
    }

    #[test]
    fn official_scrub_removes_third_party_state() {
        let mut body = json!({
            "store": false,
            "input": [
                { "type": "reasoning", "id": "rs_resp_chat", "summary": [{ "type": "summary_text", "text": "t" }] },
                { "type": "reasoning", "id": "rs_resp_msg_0", "summary": [],
                  "encrypted_content": "ccswitch-anthropic-thinking-v1:abc" },
                { "type": "message", "id": "resp_msg_01_msg_0", "role": "assistant",
                  "content": [{ "type": "output_text", "text": "hi" }] },
                { "type": "compaction", "id": "cmp_2", "encrypted_content": encode_compaction_summary("done so far") },
                { "type": "message", "role": "user", "content": "next" }
            ]
        });
        assert!(scrub_ccswitch_state_for_official(&mut body));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert!(input[0].get("id").is_none());
        assert_eq!(input[0]["content"][0]["text"], "hi");
        assert_eq!(
            input[1]["content"][0]["text"],
            format!("{SUMMARY_PREFIX}\ndone so far")
        );
        assert_eq!(input[2]["content"], "next");
    }

    #[tokio::test]
    async fn native_stream_appends_single_compaction_item_before_completed() {
        let events = run_native(concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"sum\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"summary text\"}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\"}]}}\n\n"
        ))
        .await;
        assert_eq!(events.len(), 4);
        assert_eq!(events[2]["item"]["type"], "compaction");
        assert_eq!(
            decode_compaction_summary(events[2]["item"]["encrypted_content"].as_str().unwrap())
                .as_deref(),
            Some("summary text")
        );
    }

    #[tokio::test]
    async fn native_stream_handles_bare_cr_sse_lines() {
        let events = run_native(concat!(
            "event: response.output_item.done\r",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"bare cr summary\"}]}}\r\r",
            "event: response.completed\r",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_cr\",\"status\":\"completed\",\"output\":[{\"type\":\"message\"}]}}\r\r"
        ))
        .await;
        assert_eq!(events.len(), 3);
        assert_eq!(events[1]["item"]["type"], "compaction");
        assert_eq!(
            decode_compaction_summary(events[1]["item"]["encrypted_content"].as_str().unwrap())
                .as_deref(),
            Some("bare cr summary")
        );
    }

    #[test]
    fn apply_native_compaction_to_non_streaming_response_appends_compaction_item() {
        let mut resp = json!({
            "id": "resp_1",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "non-stream summary" }]
            }]
        });
        apply_native_compaction_to_response(&mut resp);
        let output = resp["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[1]["type"], "compaction");
        assert_eq!(
            decode_compaction_summary(output[1]["encrypted_content"].as_str().unwrap()).as_deref(),
            Some("non-stream summary")
        );

        // Idempotent: a response that already carries a compaction item is not duplicated.
        apply_native_compaction_to_response(&mut resp);
        assert_eq!(resp["output"].as_array().unwrap().len(), 2);

        // Empty summary turns into a failed compaction response.
        let mut empty_resp = json!({
            "id": "resp_2",
            "status": "completed",
            "output": []
        });
        apply_native_compaction_to_response(&mut empty_resp);
        assert_eq!(empty_resp["status"], "failed");
        assert_eq!(empty_resp["error"]["type"], "compaction_summary_empty");
    }
}
