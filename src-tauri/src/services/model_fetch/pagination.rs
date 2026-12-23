//! Bounded model discovery. Gemini uses a page token on its models array.
//! Adapted from farion1231/cc-switch 1b6355fa88 (MIT) for Anthropic cursors.

use super::{
    catalog_model_ids, is_non_chat_model, model_list_error_envelope, read_response_body_limited,
    sanitize_probe_error, truncate_body, FetchedModel, ModelsResponse,
    MAX_MODEL_DISCOVERY_RESPONSE_BYTES,
};
use std::collections::HashSet;
use url::Url;

const MAX_PAGES: usize = 32;
const MAX_CURSOR_BYTES: usize = 4096;

impl ModelsResponse {
    fn next_page(&self) -> Result<Option<(&'static str, &str)>, String> {
        fn token(value: Option<&serde_json::Value>) -> Option<&str> {
            value
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
        }
        if self.data.is_some() {
            if self.has_more.as_ref().and_then(serde_json::Value::as_bool) == Some(true) {
                return token(self.last_id.as_ref())
                    .map(|id| Some(("after_id", id)))
                    .ok_or_else(|| "Model page is missing last_id".to_string());
            }
            return Ok(None);
        }
        Ok(token(self.next_page_token.as_ref()).map(|id| ("pageToken", id)))
    }

    fn append_to(self, models: &mut Vec<FetchedModel>) {
        match self.data {
            Some(data) => {
                models.extend(data.into_iter().filter(|m| !is_non_chat_model(m)).map(|m| {
                    FetchedModel {
                        id: m.id,
                        owned_by: m.owned_by,
                    }
                }))
            }
            None => models.extend(
                catalog_model_ids(self.models)
                    .into_iter()
                    .map(|id| FetchedModel { id, owned_by: None }),
            ),
        }
    }
}

// Always derive from the first endpoint. A response only supplies a query
// value and cannot choose the destination of a request carrying credentials.
fn page_url(endpoint: &str, key: &str, cursor: &str) -> Result<Url, String> {
    let mut url = Url::parse(endpoint).map_err(|_| "Invalid model endpoint".to_string())?;
    if url.query_pairs().any(|(name, _)| name == key) {
        let other: Vec<_> = url
            .query_pairs()
            .into_owned()
            .filter(|(name, _)| name != key)
            .collect();
        url.set_query(None);
        url.query_pairs_mut().extend_pairs(other);
    }
    url.query_pairs_mut().append_pair(key, cursor);
    Ok(url)
}

pub(super) async fn collect_pages(
    endpoint: &str,
    mut response: reqwest::Response,
    request: impl Fn(&str) -> reqwest::RequestBuilder,
    api_key: &str,
) -> Result<Vec<FetchedModel>, String> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    let mut remaining = MAX_MODEL_DISCOVERY_RESPONSE_BYTES;
    let mut expected = None;
    loop {
        let status = response.status();
        if !status.is_success() {
            return Err(format!("Model page request failed: HTTP {status}"));
        }
        let body = read_response_body_limited(response, remaining, "model discovery response")
            .await
            .map_err(|error| sanitize_probe_error(&error, api_key))?;
        remaining -= body.len();
        if let Some(message) = model_list_error_envelope(&body) {
            return Err(format!(
                "HTTP {status}: {}",
                truncate_body(sanitize_probe_error(&message, api_key))
            ));
        }
        let page: ModelsResponse = serde_json::from_slice(&body).map_err(|error| {
            sanitize_probe_error(&format!("Failed to parse response: {error}"), api_key)
        })?;
        if (expected == Some("after_id") && page.data.is_none())
            || (expected == Some("pageToken")
                && (page.data.is_some()
                    || !page
                        .models
                        .as_ref()
                        .is_some_and(serde_json::Value::is_array)))
        {
            return Err("Unexpected model page format".to_string());
        }
        let Some((key, cursor)) = page.next_page()? else {
            page.append_to(&mut models);
            models.sort_by(|a, b| a.id.cmp(&b.id));
            if !seen.is_empty() {
                models.dedup_by(|a, b| a.id == b.id);
            }
            return Ok(models);
        };
        if cursor.len() > MAX_CURSOR_BYTES
            || seen.len() >= MAX_PAGES - 1
            || !seen.insert(cursor.to_string())
        {
            return Err("Model pagination limit reached or repeated cursor".to_string());
        }
        let url = page_url(endpoint, key, cursor)?;
        expected = Some(key);
        page.append_to(&mut models);
        response = request(url.as_str()).send().await.map_err(|error| {
            sanitize_probe_error(
                &format!("Model page request failed: {}", error.without_url()),
                api_key,
            )
        })?;
    }
}
