//! Exercise the actual request router, not just model selection helpers.
//! Both candidate lines use the same loopback fixture; only the first can fail.
use super::*;
use crate::proxy::codex_url::CodexUpstreamProtocol;
use std::sync::Mutex;

struct Outcome {
    sent: Vec<(String, String)>,
    result: Result<ForwardResult, ForwardError>,
    failures: u32,
}

async fn send(primary_status: StatusCode, backup_format: &str, input: Value) -> Outcome {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback({
        let seen = seen.clone();
        move |uri: http::Uri, axum::Json(body): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                let first = {
                    let mut log = seen.lock().unwrap();
                    log.push((uri.path().to_owned(),body["model"].as_str().unwrap_or("").to_owned()));
                    log.len() == 1
                };
                if first && primary_status.is_success() {
                    return (primary_status,axum::Json(json!({
                        "type":"message","id":"ok","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"
                    })));
                }
                if first {
                    return (primary_status, axum::Json(json!({"error":{"type":"invalid_request_error","message":"cannot process request"}})));
                }
                (StatusCode::OK, axum::Json(json!({"id":"test","status":"completed","output":[],"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})))
            }
        }
    });
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let line = |id: &str, model: &str, format: &str| {
        let mut provider = Provider::with_id(
            id.into(),
            id.into(),
            json!({
                "auth":{"OPENAI_API_KEY":"test-only"},
                "config":format!("model = \"{model}\"\nmodel_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"{url}\"\nwire_api = \"responses\"\n"),
                "modelCatalog":{"models":[{"model":model},{"model":"shared"}]}
            }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some(format.into()),
            codex_auto_review_model: Some(format!("{id}-review")),
            ..Default::default()
        });
        provider
    };
    let primary = line("primary", "claude-test", "anthropic");
    let mut backup = line("backup", "backup-model", "openai_responses");
    backup
        .meta
        .as_mut()
        .unwrap()
        .codex_model_api_formats
        .insert("backup-model".into(), backup_format.into());
    let db = Arc::new(Database::memory().unwrap());
    for (index, mut provider) in [primary.clone(), backup].into_iter().enumerate() {
        provider.sort_index = Some(index);
        db.save_provider("codex", &provider).unwrap();
        db.add_to_failover_queue("codex", &provider.id).unwrap();
    }
    let router = Arc::new(ProviderRouter::new(db));
    let (providers, models) = router
        .select_for_request("codex", true, &primary.id)
        .await
        .unwrap();
    let mut forwarder =
        test_forwarder(Duration::from_secs(5), Duration::from_secs(5)).failover_chain(true, models);
    forwarder.router = router;
    forwarder.max_attempts = 2;
    forwarder.current_provider_id_at_start = primary.id.clone();
    let result = forwarder
        .forward_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses",
            input,
            HeaderMap::new(),
            Extensions::new(),
            providers,
        )
        .await;
    server.abort();
    let failures = forwarder
        .router
        .get_circuit_breaker_stats("primary", "codex")
        .await
        .unwrap()
        .failed_requests;
    let sent = seen.lock().unwrap().clone();
    Outcome {
        sent,
        result,
        failures,
    }
}

#[tokio::test]
async fn backup_selects_its_own_model_before_choosing_the_outbound_protocol() {
    for (format, path, bridge) in [
        (
            "openai_responses",
            "/v1/responses",
            CodexUpstreamProtocol::Native,
        ),
        (
            "openai_chat",
            "/v1/chat/completions",
            CodexUpstreamProtocol::Chat,
        ),
    ] {
        let outcome = send(
            StatusCode::SERVICE_UNAVAILABLE,
            format,
            json!({"model":"claude-test","input":"hello"}),
        )
        .await;
        let result = outcome.result.unwrap_or_else(|err| panic!("{}", err.error));
        assert_eq!(
            outcome.sent,
            vec![
                ("/v1/messages".to_string(), "claude-test".to_string()),
                (path.into(), "backup-model".into())
            ]
        );
        assert_eq!(result.provider.id, "backup");
        assert_eq!(result.outbound_model.as_deref(), Some("backup-model"));
        assert_eq!(result.codex_bridge, Some(bridge));
        assert_eq!(outcome.failures, 1);
    }
}

#[tokio::test]
async fn backup_preserves_a_supported_model() {
    let outcome = send(
        StatusCode::SERVICE_UNAVAILABLE,
        "openai_chat",
        json!({"model":"shared","input":"hello"}),
    )
    .await;
    let result = outcome.result.unwrap_or_else(|err| panic!("{}", err.error));
    assert_eq!(outcome.sent.len(), 2);
    assert_eq!(result.outbound_model.as_deref(), Some("shared"));
    assert_eq!(result.codex_bridge, Some(CodexUpstreamProtocol::Native));
}

#[tokio::test]
async fn preserves_manual_primary_and_per_line_review_models_across_conversion() {
    let manual = send(
        StatusCode::OK,
        "openai_chat",
        json!({"model":"hand-picked","input":"hello"}),
    )
    .await;
    assert_eq!(
        manual.sent,
        vec![("/v1/messages".into(), "hand-picked".into())]
    );
    let review = send(
        StatusCode::SERVICE_UNAVAILABLE,
        "openai_chat",
        json!({"model":"codex-auto-review","input":"hello"}),
    )
    .await;
    assert_eq!(
        review.sent,
        vec![
            ("/v1/messages".into(), "primary-review".into()),
            ("/v1/responses".into(), "backup-review".into())
        ]
    );
}

#[test]
fn failed_backup_does_not_try_to_learn_the_source_protocol_on_another_line() {
    let backup = Provider::with_id(
        "backup".into(),
        "backup".into(),
        json!({
            "model":"backup-model","modelCatalog":{"models":[{"model":"shared"}]}
        }),
        None,
    );
    let policy = crate::proxy::providers::CodexFailoverModels::new("primary", None);
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1))
        .failover_chain(true, Some(policy.clone()));
    assert_eq!(forwarder.failed_probe_model(&backup, "source-model"), None);
    assert_eq!(
        forwarder.failed_probe_model(&backup, "backup-model"),
        Some("backup-model")
    );
    assert_eq!(
        forwarder.failed_probe_model(&backup, "shared"),
        Some("shared")
    );
    assert_eq!(
        forwarder.failed_probe_model(&backup, "codex-auto-review"),
        None
    );
    let manual = forwarder.failover_chain(false, Some(policy));
    assert_eq!(
        manual.failed_probe_model(&backup, "hand-picked"),
        Some("hand-picked")
    );
}

#[tokio::test]
async fn last_eligible_automatic_line_still_observes_the_half_open_permit() {
    let forwarder =
        test_forwarder(Duration::from_secs(1), Duration::from_secs(1)).failover_chain(true, None);
    let breaker = forwarder
        .router
        .get_or_create_circuit_breaker("codex:only")
        .await;
    breaker
        .update_config(crate::proxy::circuit_breaker::CircuitBreakerConfig {
            failure_threshold: 1,
            timeout_seconds: 0,
            ..Default::default()
        })
        .await;
    breaker.record_failure(false).await;
    let held = breaker.allow_request().await;
    assert!(held.allowed && held.used_half_open_permit);
    let provider = Provider::with_id(
        "only".into(),
        "only".into(),
        json!({"base_url":"http://127.0.0.1:0","auth":{"OPENAI_API_KEY":"test-only"}}),
        None,
    );
    let error = forwarder
        .forward_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses",
            json!({"model":"shared","input":"hello"}),
            HeaderMap::new(),
            Extensions::new(),
            vec![provider],
        )
        .await
        .err()
        .unwrap();
    breaker.release_half_open_permit();
    assert!(matches!(error.error, ProxyError::NoAvailableProvider));
    assert!(error.provider.is_none());
}

#[tokio::test]
async fn invalid_input_neither_contacts_the_backup_nor_poisons_primary_health() {
    for (input, calls) in [(json!("hello"), 1), (json!([]), 0)] {
        let outcome = send(
            StatusCode::BAD_REQUEST,
            "openai_responses",
            json!({"model":"claude-test","input":input}),
        )
        .await;
        let error = outcome.result.err().expect("client errors must surface");
        assert!(matches!(
            error.error,
            ProxyError::InvalidRequest(_) | ProxyError::UpstreamError { status: 400, .. }
        ));
        assert_eq!(outcome.sent.len(), calls);
        assert_eq!(outcome.failures, 0);
    }
}
