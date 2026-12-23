//! Responses 密文整流器
//!
//! Adapted from farion1231/cc-switch 24eb40c6, 4151bc33 (MIT).
//!
//! 同一个 Codex 线程可以在官方和第三方之间来回切，每家 Responses 后端只认自己签发的密文：
//! 推理条目的 `encrypted_content`、压缩条目、函数输出里的加密片段。发送前的清理
//! （`providers::codex_compaction`）只认得出 CC Switch 自己包装的内容；别家原生 Responses
//! 上游签发的密文看不出来源，只能等上游明确说"验不了"之后，去掉请求里的推理条目和加密
//! 片段，对同一家重发一次（先例：thinking 签名整流器）。
//!
//! 推理条目也可能不带密文、直接把思考原文放在 `content` 里（MiniMax），OpenAI 系上游同样不收，
//! 按同一套规则去掉推理条目重发。
//!
//! Claude Code 转 Responses 也会回放上游的推理条目（藏在 thinking 签名里），同一套识别，
//! 整流在 Anthropic Messages 上做（[`rectify_claude_responses_replay`]，#9424）。

use super::error::ProxyError;
use super::providers::codex_compaction::{
    compaction_item_replay_text, is_compaction_item, is_unrecognized_compaction_item,
    strip_mismatched_item_id, user_message_item,
};
use super::providers::reasoning_bridge::{
    has_replay_content, openai_reasoning_item_from_anthropic_block,
};
use super::types::RectifierConfig;
use serde_json::{json, Value};

/// ChatGPT 后端解不开函数输出里的加密片段时的原话（HTTP 502）。
const ENCRYPTED_FUNCTION_OUTPUT_REJECTION: &str =
    "Encrypted function output content could not be decrypted or decoded.";

/// 函数输出、agent_message 里去掉的加密片段换成这句。
const ENCRYPTED_PART_PLACEHOLDER: &str = "[encrypted content omitted]";

/// 子 agent 读不到任务时返回给 Codex 的错误码（与 opencodex 的同名错误一致）。
const UNREADABLE_AGENT_TASK_CODE: &str = "unreadable_encrypted_agent_task";

/// 子 agent 读不到任务时返回给 Codex 的说明。
const UNREADABLE_AGENT_TASK_MESSAGE: &str = "子 agent 的任务由主 agent 那家供应商加密，当前供应商解不开（主、子 agent 不在同一家）。可以在设置中切换为经典子 agent 工具或让子 agent 使用与主 agent 同一供应商的模型。 (The sub-agent task was encrypted by the main agent's provider and this provider cannot read it. Use classic sub-agent tools or give the sub-agent a model from the main agent's provider.)";

/// 上游拒绝了请求里的密文，重试前要去掉哪些状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpaqueStateRejection {
    /// 清掉别家回合留下的状态：去掉推理条目，函数输出、agent_message 里的加密片段换成
    /// 占位文字，前缀和条目类型对不上的 id 去掉。
    pub reasoning: bool,
    /// 压缩条目换成文字（没有载荷的标记直接去掉）。
    pub compaction: bool,
    /// 条目 id 一律去掉，不只是格式不对的（Azure 跨资源分流）。
    pub item_ids: bool,
}

/// 整流结果
#[derive(Debug, Clone, Default)]
pub struct OpaqueStateRectifyResult {
    /// 是否应用了整流
    pub applied: bool,
    /// 去掉的推理条目数量
    pub removed_reasoning_items: usize,
    /// 换成文字或去掉的压缩条目数量
    pub replaced_compaction_items: usize,
    /// 换成占位文字的加密片段数量
    pub replaced_encrypted_parts: usize,
    /// 去掉的别家格式条目 id 数量
    pub removed_foreign_ids: usize,
}

/// 上游是不是因为验不了请求里的密文而拒绝。受整流器总开关管辖。
pub fn detect_opaque_state_rejection(
    error: &ProxyError,
    config: &RectifierConfig,
    request: Option<&Value>,
    codex_third_party: bool,
) -> Option<OpaqueStateRejection> {
    if !config.enabled {
        return None;
    }
    let ProxyError::UpstreamError { status, body } = error else {
        return None;
    };

    if let Some(body) = body {
        let payload = serde_json::from_str::<Value>(body).ok();
        let messages = payload.as_ref().map(error_messages).unwrap_or_default();
        let rejected = match *status {
            400..=499 => is_self_identified_rejection(body, payload.as_ref(), &messages, request),
            // 函数输出里的加密片段解不开时 ChatGPT 后端回 502，只认这一种。
            502 => is_encrypted_function_output_rejection(body, &messages),
            _ => false,
        };
        if rejected {
            return Some(OpaqueStateRejection {
                reasoning: true,
                compaction: codex_third_party
                    || messages
                        .iter()
                        .any(|message| message.contains("compaction")),
                item_ids: messages
                    .iter()
                    .any(|message| is_foreign_resource_rejection(message)),
            });
        }
    }

    (codex_third_party
        && matches!(*status, 400 | 422)
        && request.is_none_or(|request| {
            request
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|items| items.iter().any(is_unrecognized_compaction_item))
        }))
    .then_some(OpaqueStateRejection {
        reasoning: false,
        compaction: true,
        item_ids: false,
    })
}

/// 上游的错误体是不是自证验不了请求里的密文（错误码或固定措辞）。
fn is_self_identified_rejection(
    body: &str,
    payload: Option<&Value>,
    messages: &[&str],
    request: Option<&Value>,
) -> bool {
    is_encrypted_function_output_rejection(body, messages)
        || payload.is_some_and(is_coded_rejection)
        || messages.iter().any(|message| is_rejection_message(message))
        || (messages
            .iter()
            .any(|message| is_content_array_rejection(message))
            && request.is_none_or(carries_plaintext_reasoning))
}

/// 流里还没有输出就到了的失败事件，它的 `error` 对象是不是自证验不了请求里的密文。是的话返回
/// 当作 HTTP 400 的上游错误，交给 [`detect_opaque_state_rejection`] 走和 HTTP 报错一样的整流；
/// 不是返回 `None`，流照常交给客户端。
pub fn in_stream_rejection(error: &Value, request: &Value) -> Option<ProxyError> {
    let payload = json!({ "error": error });
    let body = payload.to_string();
    let messages = error_messages(&payload);
    is_self_identified_rejection(&body, Some(&payload), &messages, Some(request)).then(|| {
        ProxyError::UpstreamError {
            status: 400,
            body: Some(body.clone()),
        }
    })
}

/// 请求末尾的条目：Codex 把这一轮的新输入放在最后，后面只可能跟着压缩触发、工具清单这类附加条目。
fn current_input_index(items: &[Value]) -> Option<usize> {
    items.iter().rposition(|item| {
        !matches!(
            item.get("type").and_then(Value::as_str),
            Some("compaction_trigger" | "additional_tools")
        )
    })
}

/// 这一轮的新输入是不是一条带密文的 `agent_message`。
pub fn carries_encrypted_agent_task(request: &Value) -> bool {
    let Some(items) = request.get("input").and_then(Value::as_array) else {
        return false;
    };
    current_input_index(items).is_some_and(|index| {
        let item = &items[index];
        item.get("type").and_then(Value::as_str) == Some("agent_message")
            && item
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| parts.iter().any(is_encrypted_part))
    })
}

/// 请求里有没有上游可能验不了的状态：推理条目、函数输出与 agent_message 里的加密片段、压缩条目。
pub fn carries_opaque_state(request: &Value) -> bool {
    let Some(items) = request.get("input").and_then(Value::as_array) else {
        return false;
    };
    let has_encrypted_part = |parts: Option<&Value>| {
        parts
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(is_encrypted_part))
    };
    items
        .iter()
        .any(|item| match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => true,
            Some("function_call_output" | "custom_tool_call_output") => {
                has_encrypted_part(item.get("output"))
            }
            Some("agent_message") => has_encrypted_part(item.get("content")),
            _ => is_compaction_item(item),
        })
}

/// 子 agent 读不到任务：上游解不开请求末尾那条任务的密文。HTTP 400，Codex 不会重试。
pub fn unreadable_agent_task_error() -> ProxyError {
    ProxyError::UpstreamError {
        status: 400,
        body: Some(
            json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": UNREADABLE_AGENT_TASK_CODE,
                    "message": UNREADABLE_AGENT_TASK_MESSAGE,
                }
            })
            .to_string(),
        ),
    }
}

fn error_messages(payload: &Value) -> Vec<&str> {
    [
        payload.pointer("/error/message"),
        payload.get("message"),
        payload.get("error"),
        payload.get("detail"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .collect()
}

/// 中转转述时常在原话前加自己的前缀（如 "OpenAI Responses bad request: "），按整句包含认。
fn is_encrypted_function_output_rejection(body: &str, messages: &[&str]) -> bool {
    body.trim() == ENCRYPTED_FUNCTION_OUTPUT_REJECTION
        || messages
            .iter()
            .any(|message| message.contains(ENCRYPTED_FUNCTION_OUTPUT_REJECTION))
}

fn is_coded_rejection(payload: &Value) -> bool {
    if payload.pointer("/error/code").and_then(Value::as_str) == Some("invalid_encrypted_content") {
        return true;
    }
    payload.get("code").and_then(Value::as_str) == Some("invalid-argument")
        && payload
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| {
                error.starts_with("Could not decode the compaction blob")
                    || error.starts_with("Could not decrypt the provided encrypted_content")
            })
}

fn is_rejection_message(message: &str) -> bool {
    (message.starts_with("The encrypted content") && message.contains("could not be verified"))
        || (message.contains("was not issued to this caller")
            && (message.contains("encrypted_content") || message.contains("reasoning")))
        || (message.contains("Invalid 'input[")
            && message.contains("Expected an ID that begins with"))
        || (message.contains("not found") && message.contains("Items are not persisted when"))
        || is_foreign_resource_rejection(message)
}

fn is_foreign_resource_rejection(message: &str) -> bool {
    message.contains("created under a different") && message.contains("resource")
}

fn is_content_array_rejection(message: &str) -> bool {
    message.contains("Invalid 'input[")
        && message.contains(".content': array too long")
        && message.contains("maximum length 0")
}

fn carries_plaintext_reasoning(request: &Value) -> bool {
    let direct = request
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("reasoning")
                    && has_replay_content(item)
            })
        });
    direct
        || request
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
            .filter_map(|message| message.get("content").and_then(Value::as_array))
            .flatten()
            .filter_map(openai_reasoning_item_from_anthropic_block)
            .any(|item| has_replay_content(&item))
}

/// 去掉请求里上游可能验不了的状态（按 `rejection` 的开关）。
pub fn rectify_opaque_state(
    body: &mut Value,
    rejection: OpaqueStateRejection,
) -> OpaqueStateRectifyResult {
    let mut result = OpaqueStateRectifyResult::default();
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return result;
    };

    let current = current_input_index(items);
    let mut rectified = Vec::with_capacity(items.len());
    for (index, mut item) in std::mem::take(items).into_iter().enumerate() {
        let item_type = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match item_type.as_str() {
            "agent_message" if Some(index) == current => {}
            "reasoning" if rejection.reasoning => {
                result.removed_reasoning_items += 1;
                continue;
            }
            "function_call_output" | "custom_tool_call_output" if rejection.reasoning => {
                result.replaced_encrypted_parts += replace_encrypted_parts(item.get_mut("output"));
            }
            "agent_message" if rejection.reasoning => {
                result.replaced_encrypted_parts += replace_encrypted_parts(item.get_mut("content"));
            }
            _ if rejection.compaction && is_compaction_item(&item) => {
                result.replaced_compaction_items += 1;
                if let Some(text) = compaction_item_replay_text(&item) {
                    rectified.push(user_message_item(&text));
                }
                continue;
            }
            _ => {}
        }
        let stripped = if rejection.item_ids && item_type != "item_reference" {
            item.as_object_mut()
                .is_some_and(|obj| obj.remove("id").is_some())
        } else {
            rejection.reasoning && strip_mismatched_item_id(&mut item, &item_type)
        };
        if stripped {
            result.removed_foreign_ids += 1;
        }
        rectified.push(item);
    }
    *items = rectified;

    result.applied = result.removed_reasoning_items
        + result.replaced_compaction_items
        + result.replaced_encrypted_parts
        + result.removed_foreign_ids
        > 0;
    result
}

/// [`rectify_opaque_state`] 的 Anthropic Messages 版本，供 Claude 转 Responses 的路径用。
pub fn rectify_claude_responses_replay(
    body: &mut Value,
    rejection: OpaqueStateRejection,
) -> OpaqueStateRectifyResult {
    let mut result = OpaqueStateRectifyResult::default();
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return result;
    };

    messages.retain_mut(|message| {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = content.len();
        content.retain(|block| {
            if rejection.reasoning && is_responses_reasoning_block(block) {
                result.removed_reasoning_items += 1;
                return false;
            }
            if rejection.item_ids
                && matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("server_tool_use" | "web_search_tool_result")
                )
            {
                result.removed_foreign_ids += 1;
                return false;
            }
            true
        });
        !(before > 0 && content.is_empty())
    });

    result.applied = result.removed_reasoning_items + result.removed_foreign_ids > 0;
    result
}

fn is_responses_reasoning_block(block: &Value) -> bool {
    openai_reasoning_item_from_anthropic_block(block).is_some()
}

fn is_encrypted_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("encrypted_content")
        && part
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|content| !content.is_empty())
}

fn replace_encrypted_parts(parts: Option<&mut Value>) -> usize {
    let Some(parts) = parts.and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut replaced = 0;
    for part in parts {
        if is_encrypted_part(part) {
            *part = json!({ "type": "input_text", "text": ENCRYPTED_PART_PLACEHOLDER });
            replaced += 1;
        }
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::providers::codex_compaction::{
        encode_compaction_summary, OPAQUE_COMPACTION_NOTE, SUMMARY_PREFIX,
    };

    const OFFICIAL: bool = false;
    const THIRD_PARTY: bool = true;

    const ALL_STATE: OpaqueStateRejection = OpaqueStateRejection {
        reasoning: true,
        compaction: true,
        item_ids: false,
    };
    const REASONING_ONLY: OpaqueStateRejection = OpaqueStateRejection {
        reasoning: true,
        compaction: false,
        item_ids: false,
    };
    const COMPACTION_ONLY: OpaqueStateRejection = OpaqueStateRejection {
        reasoning: false,
        compaction: true,
        item_ids: false,
    };

    fn upstream(status: u16, body: Value) -> ProxyError {
        ProxyError::UpstreamError {
            status,
            body: Some(body.to_string()),
        }
    }

    fn detect(error: &ProxyError) -> Option<OpaqueStateRejection> {
        detect_opaque_state_rejection(
            error,
            &RectifierConfig::default(),
            Some(&json!({})),
            OFFICIAL,
        )
    }

    fn detect_with(
        error: &ProxyError,
        request: &Value,
        codex_third_party: bool,
    ) -> Option<OpaqueStateRejection> {
        detect_opaque_state_rejection(
            error,
            &RectifierConfig::default(),
            Some(request),
            codex_third_party,
        )
    }

    #[test]
    fn detects_self_identified_rejections() {
        let coded = upstream(
            400,
            json!({ "error": { "type": "invalid_request_error", "code": "invalid_encrypted_content",
                               "message": "Encrypted content is invalid." } }),
        );
        assert_eq!(detect(&coded), Some(REASONING_ONLY));

        let unverifiable = upstream(
            400,
            json!({ "error": { "type": "invalid_request_error", "code": null,
                               "message": "The encrypted content gAAA could not be verified. Reason: Encrypted content could not be decrypted or parsed." } }),
        );
        assert!(detect(&unverifiable).is_some());

        let xai = upstream(
            400,
            json!({ "code": "invalid-argument", "error": "Could not decode the compaction blob: bad" }),
        );
        assert_eq!(detect(&xai), Some(ALL_STATE));

        let function_output = ProxyError::UpstreamError {
            status: 502,
            body: Some(ENCRYPTED_FUNCTION_OUTPUT_REJECTION.to_string()),
        };
        assert!(detect(&function_output).is_some());
    }

    #[test]
    fn in_stream_failures_follow_the_same_rejection_rules() {
        let request = json!({ "input": [{ "type": "reasoning", "id": "rs_1", "encrypted_content": "gAAAA" }] });
        let rejection = in_stream_rejection(
            &json!({ "code": "server_error", "message": format!("OpenAI Responses bad request: {ENCRYPTED_FUNCTION_OUTPUT_REJECTION}") }),
            &request,
        )
        .expect("rejection");
        assert_eq!(
            detect_with(&rejection, &request, THIRD_PARTY),
            Some(ALL_STATE)
        );
        assert!(in_stream_rejection(
            &json!({ "code": "invalid_encrypted_content", "message": "x" }),
            &request
        )
        .is_some());
        assert!(in_stream_rejection(
            &json!({ "code": "server_error", "message": "backend exploded" }),
            &request
        )
        .is_none());
    }

    #[test]
    fn azure_foreign_resource_rejection_strips_every_item_id() {
        let rejection = upstream(
            400,
            json!({ "error": { "type": "invalid_request_error", "param": "input", "code": null,
                               "message": "The requested item was created under a different Azure OpenAI resource. Use the same resource that created the item to access it." } }),
        );
        let request = json!({ "input": [] });
        let azure = detect_with(&rejection, &request, THIRD_PARTY).unwrap();
        assert!(azure.reasoning && azure.compaction && azure.item_ids);

        let mut body = json!({ "input": [
            { "type": "message", "id": "msg_01a1", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] },
            { "type": "reasoning", "id": "rs_01a1", "summary": [], "encrypted_content": "gAAAA-resource-a" },
            { "type": "function_call", "id": "fc_01a1", "call_id": "call_9", "name": "exec_command", "arguments": "{}" },
            { "type": "item_reference", "id": "msg_01a3" }
        ] });
        let result = rectify_opaque_state(&mut body, azure);
        assert!(result.applied);
        assert_eq!(result.removed_reasoning_items, 1);
        assert_eq!(result.removed_foreign_ids, 2);
        let input = body["input"].as_array().unwrap();
        assert!(input[0].get("id").is_none());
        assert!(input[1].get("id").is_none());
        assert_eq!(input[2]["id"], "msg_01a3");
    }

    #[test]
    fn claude_content_rejection_requires_a_replayable_gateway_item() {
        use crate::proxy::providers::reasoning_bridge::encode_openai_reasoning_item;
        let error = upstream(
            400,
            json!({"error":{
                "message":"Invalid 'input[1].content': array too long, maximum length 0"
            }}),
        );
        for content in [
            json!([]),
            json!([{"type":"reasoning_text","text":"sample"}]),
        ] {
            let signature = encode_openai_reasoning_item(&json!({
                "type":"reasoning", "content":content,"encrypted_content":"placeholder"
            }))
            .unwrap();
            let messages = json!({"messages":[{"role":"assistant","content":[
                {"type":"thinking","thinking":"","signature":signature},
                {"type":"text","text":"reply"}
            ]}]});
            assert_eq!(
                detect_with(&error, &messages, false).is_some(),
                content != json!([])
            );
        }
    }

    #[test]
    fn claude_replay_drops_reasoning_envelopes_and_foreign_search_items() {
        use crate::proxy::providers::reasoning_bridge::encode_openai_reasoning_item;
        let envelope = encode_openai_reasoning_item(&json!({
            "type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAAA"
        }))
        .unwrap();
        let body = json!({ "messages": [
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "plain", "signature": "anthropic-sig" },
                { "type": "thinking", "thinking": "", "signature": envelope },
                { "type": "server_tool_use", "id": "ws_1", "name": "web_search", "input": {} },
                { "type": "web_search_tool_result", "tool_use_id": "ws_1", "content": [] },
                { "type": "tool_use", "id": "call_1", "name": "Read", "input": {} }
            ] },
            { "role": "assistant", "content": [{ "type": "redacted_thinking", "data": envelope }] }
        ] });

        let mut reasoning_only = body.clone();
        let result = rectify_claude_responses_replay(&mut reasoning_only, REASONING_ONLY);
        assert!(result.applied);
        assert_eq!(result.removed_reasoning_items, 2);
        assert_eq!(reasoning_only["messages"].as_array().unwrap().len(), 2);

        let mut azure = body.clone();
        let result = rectify_claude_responses_replay(
            &mut azure,
            OpaqueStateRejection {
                reasoning: true,
                compaction: false,
                item_ids: true,
            },
        );
        assert_eq!(result.removed_reasoning_items, 2);
        assert_eq!(result.removed_foreign_ids, 2);
    }

    #[test]
    fn carries_opaque_state_and_compaction_replace_work() {
        let mut body = json!({ "input": [
            { "type": "compaction", "encrypted_content": "gAAAA-openai" },
            { "type": "compaction", "encrypted_content": encode_compaction_summary("done") }
        ] });
        assert!(carries_opaque_state(&body));
        let result = rectify_opaque_state(&mut body, COMPACTION_ONLY);
        assert!(result.applied);
        assert_eq!(result.replaced_compaction_items, 2);
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            OPAQUE_COMPACTION_NOTE
        );
        assert_eq!(
            body["input"][1]["content"][0]["text"],
            format!("{SUMMARY_PREFIX}\ndone")
        );
        assert!(!carries_opaque_state(&json!({ "input": [
            { "type": "message", "role": "user", "content": "hi" }
        ] })));
    }
}
