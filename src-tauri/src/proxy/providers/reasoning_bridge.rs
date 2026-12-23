//! Opaque reasoning transport helpers shared by the Messages ↔ Responses bridge.
//!
//! The Anthropic Messages protocol has no field for an OpenAI Responses
//! `reasoning` item. To keep stateless tool loops lossless, its replayable data is
//! carried in a versioned thinking signature/redacted-thinking payload and
//! restored when the client replays the assistant message.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};

pub(crate) const OPENAI_REASONING_ITEM_PREFIX: &str = "ccswitch-openai-reasoning-v1:";

// Adapted from CC Switch 335270b156 (MIT). A gateway can send both a
// placeholder and real replay content. Keep both, including for old histories,
// while dropping output-only fields that strict Responses inputs reject.
fn replay_item(item: &Value) -> Value {
    let mut result = json!({"type":"reasoning"});
    for key in ["id", "summary", "encrypted_content"] {
        if let Some(value) = item.get(key) {
            result[key] = value.clone();
        }
    }
    if has_replay_content(item) {
        result["content"] = item["content"].clone();
    }
    result
}

pub(crate) fn has_replay_content(item: &Value) -> bool {
    item.get("content")
        .and_then(Value::as_array)
        .is_some_and(|parts| !parts.is_empty())
}

pub(crate) fn needs_replay_envelope(item: &Value) -> bool {
    has_replay_content(item)
        || item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
}

pub(crate) fn reasoning_summary_text(item: &Value) -> String {
    item.get("summary")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("summary_text" | "reasoning_text")
            )
            .then(|| part.get("text").and_then(Value::as_str))
            .flatten()
        })
        .collect::<Vec<_>>()
        .join("")
}

pub(crate) fn encode_openai_reasoning_item(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    let bytes = serde_json::to_vec(&replay_item(item)).ok()?;
    Some(format!(
        "{OPENAI_REASONING_ITEM_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(bytes)
    ))
}

pub(crate) fn decode_openai_reasoning_item(encoded: &str) -> Option<Value> {
    let payload = encoded.strip_prefix(OPENAI_REASONING_ITEM_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let item: Value = serde_json::from_slice(&bytes).ok()?;
    (item.get("type").and_then(Value::as_str) == Some("reasoning")).then(|| replay_item(&item))
}

pub(crate) fn anthropic_block_from_openai_reasoning_item(item: &Value) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }

    let text = reasoning_summary_text(item);
    if needs_replay_envelope(item) {
        let envelope = encode_openai_reasoning_item(item)?;
        // 只有 encrypted_content、没有摘要时也发（空的）thinking 块，信封放进
        // signature：Claude Code 的 VS Code 扩展不认 redacted_thinking。回放侧
        // 两种载体等价解码，老历史里的 redacted_thinking 仍可用。
        // Adapted from farion1231/cc-switch 7ecce7c7
        return Some(json!({
            "type": "thinking",
            "thinking": text,
            "signature": envelope
        }));
    }

    (!text.is_empty()).then(|| {
        json!({
            "type": "thinking",
            "thinking": text
        })
    })
}

pub(crate) fn openai_reasoning_item_from_anthropic_block(block: &Value) -> Option<Value> {
    match block.get("type").and_then(Value::as_str) {
        Some("thinking") => block
            .get("signature")
            .and_then(Value::as_str)
            .and_then(decode_openai_reasoning_item),
        Some("redacted_thinking") => block
            .get("data")
            .and_then(Value::as_str)
            .and_then(decode_openai_reasoning_item),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_reasoning_item_round_trips_through_thinking_signature() {
        let item = json!({
            "id": "rs_1",
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "Need a tool."}],
            "encrypted_content": "opaque"
        });
        let block = anthropic_block_from_openai_reasoning_item(&item).unwrap();
        assert_eq!(block["type"], "thinking");
        assert_eq!(
            openai_reasoning_item_from_anthropic_block(&block),
            Some(item)
        );
    }

    #[test]
    fn gateway_content_is_preserved_without_replaying_output_only_fields() {
        for encrypted in [false, true] {
            let mut item = json!({
                "type":"reasoning","id":"rs_gw","summary":[],
                "content":[{"type":"reasoning_text","text":"sample"}]
            });
            if encrypted {
                item["encrypted_content"] = json!("placeholder");
            }
            let mut raw = item.clone();
            raw["status"] = json!("completed");
            let block = anthropic_block_from_openai_reasoning_item(&raw).unwrap();
            assert_eq!(block["thinking"], "");
            assert_eq!(
                openai_reasoning_item_from_anthropic_block(&block),
                Some(item.clone())
            );
            let legacy = format!(
                "{OPENAI_REASONING_ITEM_PREFIX}{}",
                URL_SAFE_NO_PAD.encode(raw.to_string())
            );
            assert_eq!(decode_openai_reasoning_item(&legacy), Some(item));
        }
        let encrypted = json!({"type":"reasoning","encrypted_content":"opaque","content":[]});
        let block = anthropic_block_from_openai_reasoning_item(&encrypted).unwrap();
        assert!(openai_reasoning_item_from_anthropic_block(&block)
            .unwrap()
            .get("content")
            .is_none());
    }

    #[test]
    fn encrypted_item_without_summary_uses_empty_thinking_with_signature() {
        let item = json!({
            "id": "rs_2",
            "type": "reasoning",
            "summary": [],
            "encrypted_content": "opaque"
        });
        let block = anthropic_block_from_openai_reasoning_item(&item).unwrap();
        assert_eq!(block["type"], "thinking");
        assert_eq!(block["thinking"], "");
        assert!(block.get("data").is_none());
        assert_eq!(
            openai_reasoning_item_from_anthropic_block(&block),
            Some(item.clone())
        );

        // 旧版本写进历史的 redacted_thinking 仍能解回同一个推理项。
        let legacy = json!({
            "type": "redacted_thinking",
            "data": block["signature"].clone()
        });
        assert_eq!(
            openai_reasoning_item_from_anthropic_block(&legacy),
            Some(item)
        );
    }
}
