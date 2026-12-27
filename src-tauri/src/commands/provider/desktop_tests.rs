//! Desktop uses its own 3P profile and never takes over Claude Code.
use super::direct_update_tests::Home;
use crate::{app_config::AppType, database::Database, provider::Provider, store::AppState};
use serde_json::json;
use serial_test::serial;
use std::sync::Arc;

// The renderer saves a draft first. Only the explicit switch should touch
// Desktop, and the first request after a restart must reach the selected API.
fn desktop_line(origin: &str) -> Provider {
    use crate::provider::{ClaudeDesktopMode, ClaudeDesktopModelRoute, ProviderMeta};
    let mut p = Provider::with_id(
        "desktop-test".into(),
        "Desktop test".into(),
        json!({"env": {"ANTHROPIC_BASE_URL": origin, "ANTHROPIC_AUTH_TOKEN": "test-only"}}),
        None,
    );
    p.meta = Some(ProviderMeta {
        api_format: Some("openai_chat".into()),
        claude_desktop_mode: Some(ClaudeDesktopMode::Proxy),
        claude_desktop_model_routes: std::collections::HashMap::from([(
            "claude-sonnet-5".into(),
            ClaudeDesktopModelRoute {
                model: "claude-sonnet-5.6".into(),
                label_override: None,
                supports_1m: Some(true),
            },
        )]),
        ..Default::default()
    });
    p
}

#[tokio::test]
#[serial]
async fn desktop_draft_never_selects_or_writes_a_profile() {
    let _home = Home::new();
    let state = AppState::new(Arc::new(Database::memory().unwrap()));
    let app = AppType::ClaudeDesktop;
    super::add_provider_with_automatic_routing_state(
        state.clone(),
        app.clone(),
        desktop_line("https://example.invalid/v1"),
        false,
    )
    .await
    .unwrap();
    assert!(state
        .db
        .get_current_provider(app.as_str())
        .unwrap()
        .is_none());
    assert!(!state.proxy_service.is_running().await);
    assert!(crate::claude_desktop_config::live_file_paths()
        .unwrap()
        .iter()
        .all(|p| !p.exists()));
}

#[test]
#[serial]
fn restored_mapped_desktop_never_publishes_an_unbound_gateway() {
    let _home = Home::new();
    let state = AppState::new(Arc::new(Database::memory().unwrap()));
    let mut settings = crate::settings::get_settings();
    settings.visible_apps = Some(crate::settings::VisibleApps {
        claude_desktop: true,
        codex: false,
        ..Default::default()
    });
    crate::settings::update_settings(settings).unwrap();
    let line = desktop_line("https://example.invalid/v1");
    state.db.save_provider("claude-desktop", &line).unwrap();
    state
        .db
        .set_current_provider("claude-desktop", &line.id)
        .unwrap();
    for local in [None, Some(line.id.as_str())] {
        crate::settings::set_current_provider(&AppType::ClaudeDesktop, local).unwrap();
        let result = crate::services::ProviderService::sync_current_to_live(&state);
        assert!(crate::claude_desktop_config::live_file_paths()
            .unwrap()
            .iter()
            .all(|p| !p.exists()));
        assert!(result.unwrap_err().to_string().contains("重新应用"));
    }
}

#[tokio::test]
#[serial]
async fn desktop_releases_a_listener_started_by_another_auto_consumer() {
    let _home = Home::new();
    let db = Arc::new(Database::memory().unwrap());
    let state = AppState::new(db.clone());
    let mut config = db.get_global_proxy_config().await.unwrap();
    config.listen_port = 0;
    db.update_global_proxy_config(config).await.unwrap();
    let app = AppType::ClaudeDesktop;
    let line = desktop_line("https://example.invalid/v1");
    let mut direct = line.clone();
    direct.meta = None;
    let claude = Provider::with_id(
        "code".into(),
        "Claude".into(),
        json!({"env":{"ANTHROPIC_API_KEY":"test-only","ANTHROPIC_BASE_URL":"https://example.invalid"}}),
        None,
    );
    super::add_and_activate_provider_with_automatic_routing_state(
        state.clone(),
        AppType::Claude,
        claude,
        true,
    )
    .await
    .unwrap();
    state
        .proxy_service
        .set_takeover_for_app("claude", true)
        .await
        .unwrap();
    assert!(state.proxy_service.is_running().await);
    super::add_and_activate_provider_with_automatic_routing_state(
        state.clone(),
        app.clone(),
        line,
        true,
    )
    .await
    .unwrap();
    state
        .proxy_service
        .set_takeover_for_app("claude", false)
        .await
        .unwrap();
    assert!(state.proxy_service.is_running().await);
    super::update_provider_with_automatic_routing_state(state.clone(), app, None, direct)
        .await
        .unwrap();
    assert!(!state.proxy_service.is_running().await);
    assert!(!db.get_global_proxy_config().await.unwrap().proxy_enabled);
}

#[tokio::test]
#[serial]
async fn desktop_gateway_first_message_after_switch() {
    use crate::claude_desktop_config as desktop;
    use axum::{routing::post, Json, Router};
    let _home = Home::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/v1", listener.local_addr().unwrap());
    let upstream = Router::new().route("/v1/chat/completions", post(
        |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| async move {
            assert_eq!(headers["authorization"], "Bearer test-only");
            assert_eq!(body["model"], "claude-sonnet-5.6");
            assert_eq!(body["messages"][0]["content"], "ping");
            Json(json!({"id":"chatcmpl-local","object":"chat.completion","created":11,
                "model":"claude-sonnet-5.6",
                "choices":[{"index":0,"message":{"role":"assistant","content":"pong"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}))
        }
    ));
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let db = Arc::new(Database::memory().unwrap());
    let mut config = db.get_global_proxy_config().await.unwrap();
    config.listen_port = 0;
    db.update_global_proxy_config(config).await.unwrap();
    let state = AppState::new(db.clone());
    let line = desktop_line(&origin);
    db.save_provider("claude-desktop", &line).unwrap();
    super::switch_provider_with_automatic_routing_state(
        state.clone(),
        AppType::ClaudeDesktop,
        line.id,
    )
    .await
    .unwrap();
    assert!(state.proxy_service.is_running().await);
    let path = desktop::get_config_library_path()
        .unwrap()
        .join(format!("{}.json", desktop::PROFILE_ID));
    let profile: serde_json::Value = crate::config::read_json_file(&path).unwrap();
    let base = profile["inferenceGatewayBaseUrl"].as_str().unwrap();
    let token = profile["inferenceGatewayApiKey"].as_str().unwrap();
    assert!(base.starts_with("http://127.0.0.1:"));
    assert!(base.ends_with("/claude-desktop"));
    assert!(!profile.to_string().contains("test-only"));
    assert!(desktop::active_local_gateway(&db));
    assert!(state.proxy_service.stop_if_no_takeover().await.is_err());
    // Real Desktop seals the API key on first launch. Chimera must neither
    // replace the opaque value on startup nor accept it as an HTTP token.
    let mut sealed = profile.clone();
    sealed["inferenceGatewayApiKey"] = json!("__sealed__:test-only-opaque");
    crate::config::write_json_file(&path, &sealed).unwrap();
    let sealed_bytes = std::fs::read(&path).unwrap();
    assert!(desktop::active_local_gateway(&db));
    // Stop exactly as Chimera does on exit; reopen against the same
    // persisted provider, profile and credential without rewriting them.
    state.proxy_service.stop().await.unwrap();
    let state = AppState::new(db.clone());
    state
        .proxy_service
        .resume_desktop_gateway(false)
        .await
        .unwrap();
    assert!(!state.proxy_service.is_running().await);
    state
        .proxy_service
        .resume_desktop_gateway(true)
        .await
        .unwrap();
    assert!(state.proxy_service.is_running().await);
    assert_eq!(desktop::get_status(&db, true).unwrap().profile_issue, None);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), sealed_bytes);
    let rejected = client
        .get(format!("{base}/v1/models"))
        .bearer_auth("__sealed__:test-only-opaque")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::UNAUTHORIZED);
    let models = client
        .get(format!("{base}/v1/models"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(models["data"][0]["id"], "claude-sonnet-5-6");
    let response = client
        .post(format!("{base}/v1/messages?beta=true"))
        .header("x-api-key", token)
        .header("anthropic-version", "2023-06-01")
        .json(&json!({"model":"claude-sonnet-5-5[1m]","max_tokens":20,
            "messages":[{"role":"user","content":"ping"}]}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let reply = response.json::<serde_json::Value>().await.unwrap();
    assert!(status.is_success(), "{status}: {reply}");
    assert_eq!(reply["content"][0]["text"], "pong");
    let official = crate::database::CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID;
    db.ensure_official_seed_by_id(official, AppType::ClaudeDesktop)
        .unwrap();
    super::switch_provider_with_automatic_routing_state(
        state.clone(),
        AppType::ClaudeDesktop,
        official.into(),
    )
    .await
    .unwrap();
    assert!(!state.proxy_service.is_running().await);
    let status = desktop::get_status(&db, false).unwrap();
    assert_eq!(status.deployment_mode, "official");
    assert_eq!(status.mode, None);
    assert_eq!(status.profile_issue, None);
    // The edited profile is detached but not owned byte for byte anymore.
    assert_eq!(std::fs::read(&path).unwrap(), sealed_bytes);
    assert!(status.applied_id.is_none());
    assert!(!desktop::active_local_gateway(&db));
    task.abort();
}

#[tokio::test]
#[serial]
async fn desktop_mapped_messages_with_key_header_use_pasted_endpoint_once_after_restart() {
    use crate::claude_desktop_config as desktop;
    use axum::{http::HeaderMap, routing::post, Json, Router};
    let _home = Home::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/tenant/v1/messages",
        listener.local_addr().unwrap()
    );
    let upstream = Router::new().route(
        "/tenant/v1/messages",
        post(
            |headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                assert_eq!(headers["x-api-key"], "test-only");
                assert!(!headers.contains_key("authorization"));
                assert_eq!(body["model"], "claude-sonnet-5.6");
                Json(json!({"id":"msg_test","type":"message","role":"assistant",
                "model":"claude-sonnet-5.6",
                "content":[{"type":"text","text":"pong"}],"stop_reason":"end_turn",
                "usage":{"input_tokens":1,"output_tokens":1}}))
            },
        ),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let db = Arc::new(Database::memory().unwrap());
    let mut config = db.get_global_proxy_config().await.unwrap();
    config.listen_port = 0;
    db.update_global_proxy_config(config).await.unwrap();
    let mut line = desktop_line(&endpoint);
    line.meta.as_mut().unwrap().api_format = Some("anthropic".into());
    line.settings_config["env"] = json!({"ANTHROPIC_BASE_URL":endpoint,
        "ANTHROPIC_API_KEY":"test-only", "ANTHROPIC_AUTH_TOKEN":" "});
    let state = AppState::new(db.clone());
    super::add_and_activate_provider_with_automatic_routing_state(
        state.clone(),
        AppType::ClaudeDesktop,
        line,
        true,
    )
    .await
    .unwrap();
    let path = desktop::get_config_library_path()
        .unwrap()
        .join(format!("{}.json", desktop::PROFILE_ID));
    let doc: serde_json::Value = crate::config::read_json_file(&path).unwrap();
    let base = doc["inferenceGatewayBaseUrl"].as_str().unwrap();
    let token = doc["inferenceGatewayApiKey"].as_str().unwrap();
    state.proxy_service.stop().await.unwrap();
    let state = AppState::new(db);
    state
        .proxy_service
        .resume_desktop_gateway(true)
        .await
        .unwrap();
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap()
        .post(format!("{base}/v1/messages?beta=true"))
        .bearer_auth(token)
        .header("anthropic-version", "2023-06-01")
        .json(&json!({"model":"claude-sonnet-5-6","max_tokens":20,
            "messages":[{"role":"user","content":"ping"}]}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let reply = response.text().await.unwrap();
    state.proxy_service.stop().await.unwrap();
    task.abort();
    assert!(status.is_success(), "{status}: {reply}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reply).unwrap()["content"][0]["text"],
        "pong"
    );
}

#[tokio::test]
#[serial]
async fn desktop_gateway_protects_the_live_listener_but_allows_repair_while_stopped() {
    use crate::commands::proxy::update_global_proxy_config_state;
    let _home = Home::new();
    let db = Arc::new(Database::memory().unwrap());
    let mut config = db.get_global_proxy_config().await.unwrap();
    config.listen_port = 0;
    db.update_global_proxy_config(config).await.unwrap();
    let state = AppState::new(db.clone());
    super::add_and_activate_provider_with_automatic_routing_state(
        state.clone(),
        AppType::ClaudeDesktop,
        desktop_line("https://example.invalid/v1"),
        true,
    )
    .await
    .unwrap();
    let mut global = db.get_global_proxy_config().await.unwrap();
    let port = global.listen_port;
    assert_ne!(port, 0);
    let proxy = &state.proxy_service;
    assert!(proxy
        .stop_with_restore()
        .await
        .unwrap_err()
        .contains("Claude Desktop"));
    let mut scoped = db.get_proxy_config().await.unwrap();
    scoped.listen_port = 0;
    assert!(proxy
        .update_config(&scoped)
        .await
        .unwrap_err()
        .contains("Claude Desktop"));
    global.proxy_enabled = false;
    assert!(update_global_proxy_config_state(&state, global.clone())
        .await
        .is_err());
    global.proxy_enabled = true;
    global.enable_logging = !global.enable_logging;
    update_global_proxy_config_state(&state, global.clone())
        .await
        .unwrap();
    global.listen_port = 0;
    assert!(update_global_proxy_config_state(&state, global.clone())
        .await
        .is_err());
    assert_eq!(proxy.get_status().await.unwrap().port, port);
    assert_eq!(
        db.get_global_proxy_config().await.unwrap().listen_port,
        port
    );
    proxy.stop().await.unwrap();
    let busy = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    assert!(proxy.resume_desktop_gateway(true).await.is_err());
    assert!(!proxy.is_running().await);
    assert!(!db.get_global_proxy_config().await.unwrap().proxy_enabled);
    global.proxy_enabled = false;
    update_global_proxy_config_state(&state, global)
        .await
        .unwrap();
    drop(busy);
    super::switch_provider_with_automatic_routing_state(
        state.clone(),
        AppType::ClaudeDesktop,
        "desktop-test".into(),
    )
    .await
    .unwrap();
    assert!(proxy.is_running().await);
    assert!(crate::claude_desktop_config::active_local_gateway(&db));
    proxy.stop().await.unwrap();
}

#[tokio::test]
#[serial]
async fn desktop_status_is_read_only_and_restore_needs_local_selection_and_token() {
    use crate::claude_desktop_config as desktop;
    let _home = Home::new();
    let db = Arc::new(Database::memory().unwrap());
    let mut config = db.get_global_proxy_config().await.unwrap();
    config.listen_port = 0;
    db.update_global_proxy_config(config).await.unwrap();
    let state = AppState::new(db.clone());
    let app = AppType::ClaudeDesktop;
    super::add_and_activate_provider_with_automatic_routing_state(
        state.clone(),
        app.clone(),
        desktop_line("https://example.invalid/v1"),
        true,
    )
    .await
    .unwrap();
    state.proxy_service.stop().await.unwrap();
    for selection in [None, Some("missing-local-id")] {
        crate::settings::set_current_provider(&app, selection).unwrap();
        let _ = desktop::get_status(&db, false).unwrap();
        assert_eq!(
            crate::settings::get_current_provider(&app).as_deref(),
            selection
        );
        state
            .proxy_service
            .resume_desktop_gateway(true)
            .await
            .unwrap();
        assert!(!state.proxy_service.is_running().await);
    }
    crate::settings::set_current_provider(&app, Some("desktop-test")).unwrap();
    db.delete_setting("claude_desktop_gateway_token").unwrap();
    state
        .proxy_service
        .resume_desktop_gateway(true)
        .await
        .unwrap();
    assert!(!state.proxy_service.is_running().await);
    assert_eq!(
        desktop::get_status(&db, false).unwrap().profile_issue,
        Some("auth")
    );
    assert!(db
        .get_setting("claude_desktop_gateway_token")
        .unwrap()
        .is_none());
}

#[tokio::test]
#[serial]
async fn desktop_gateway_bind_failure_preserves_selection_and_files() {
    use crate::claude_desktop_config as desktop;
    let _home = Home::new();
    let db = Arc::new(Database::memory().unwrap());
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut config = db.get_global_proxy_config().await.unwrap();
    config.listen_port = busy.local_addr().unwrap().port();
    config.proxy_enabled = false;
    db.update_global_proxy_config(config).await.unwrap();
    let state = AppState::new(db.clone());
    let app = AppType::ClaudeDesktop;
    let official = crate::database::CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID;
    db.ensure_official_seed_by_id(official, app.clone())
        .unwrap();
    super::switch_provider_with_automatic_routing_state(
        state.clone(),
        app.clone(),
        official.into(),
    )
    .await
    .unwrap();
    let files = || {
        desktop::live_file_paths()
            .unwrap()
            .iter()
            .map(|p| std::fs::read(p).ok())
            .collect::<Vec<_>>()
    };
    let original = files();
    let err = super::add_and_activate_provider_with_automatic_routing_state(
        state.clone(),
        app.clone(),
        desktop_line("https://example.invalid/v1"),
        true,
    )
    .await
    .unwrap_err();
    assert!(err.contains("本地路由启动失败"), "{err}");
    assert_eq!(files(), original);
    assert_eq!(
        db.get_current_provider(app.as_str()).unwrap().as_deref(),
        Some(official)
    );
    assert!(!db.provider_exists(app.as_str(), "desktop-test").unwrap());
    assert!(!state.proxy_service.is_running().await);
    assert!(!db.get_global_proxy_config().await.unwrap().proxy_enabled);
}

#[tokio::test]
#[serial]
async fn desktop_gateway_edit_and_profile_drift_do_not_break_a_shared_listener() {
    use crate::claude_desktop_config as desktop;
    let _home = Home::new();
    let db = Arc::new(Database::memory().unwrap());
    let mut config = db.get_global_proxy_config().await.unwrap();
    config.listen_port = 0;
    db.update_global_proxy_config(config).await.unwrap();
    let state = AppState::new(db.clone());
    let app = AppType::ClaudeDesktop;
    let line = desktop_line("https://example.invalid/v1");
    let mut direct = line.clone();
    direct.meta = None;
    super::add_and_activate_provider_with_automatic_routing_state(
        state.clone(),
        app.clone(),
        direct.clone(),
        true,
    )
    .await
    .unwrap();
    assert!(!state.proxy_service.is_running().await);
    super::update_provider_with_automatic_routing_state(state.clone(), app.clone(), None, line)
        .await
        .unwrap();
    assert!(desktop::active_local_gateway(&db));
    let path = desktop::get_config_library_path()
        .unwrap()
        .join(format!("{}.json", desktop::PROFILE_ID));
    let mut profile: serde_json::Value = crate::config::read_json_file(&path).unwrap();
    profile["inferenceGatewayApiKey"] = json!("stale-test-value");
    crate::config::write_json_file(&path, &profile).unwrap();
    assert_eq!(
        desktop::get_status(&db, true).unwrap().profile_issue,
        Some("auth")
    );
    assert!(!desktop::active_local_gateway(&db));
    state.proxy_service.stop().await.unwrap();
    state
        .proxy_service
        .resume_desktop_gateway(true)
        .await
        .unwrap();
    assert!(!state.proxy_service.is_running().await);
    state.proxy_service.start().await.unwrap();
    super::switch_provider_with_automatic_routing_state(
        state.clone(),
        app.clone(),
        direct.id.clone(),
    )
    .await
    .unwrap();
    assert!(desktop::active_local_gateway(&db));
    super::update_provider_with_automatic_routing_state(state.clone(), app, None, direct)
        .await
        .unwrap();
    assert!(state.proxy_service.is_running().await);
    state.proxy_service.stop().await.unwrap();
}
