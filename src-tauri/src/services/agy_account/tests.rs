use std::sync::Mutex as StdMutex;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::json;

use super::*;

#[derive(Default)]
struct MemoryLogin {
    value: StdMutex<Option<String>>,
    writes: StdMutex<usize>,
    locked: StdMutex<bool>,
}

impl AgyLoginStore for MemoryLogin {
    fn read(&self) -> Result<Option<String>, AppError> {
        if *self.locked.lock().unwrap() {
            return Err(AppError::Config("test keychain is locked".into()));
        }
        Ok(self.value.lock().unwrap().clone())
    }
    fn read_for_switch(&self) -> Result<Option<String>, AppError> {
        *self.locked.lock().unwrap() = false;
        self.read()
    }
    fn write(&self, value: &str) -> Result<(), AppError> {
        *self.value.lock().unwrap() = Some(value.to_string());
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
}

fn id_token(sub: &str, email: &str) -> String {
    format!(
        "e30.{}.sig",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"sub": sub, "email": email})).unwrap())
    )
}

fn credential(sub: &str, access: &str) -> Value {
    json!({
        "token": {"access_token": access, "token_type": "Bearer", "refresh_token": format!("refresh-{sub}"),
                  "expiry": "2026-10-21T13:41:43.657824+08:00", "expires_in": 3599},
        "auth_method": "consumer",
        "id_token": id_token(sub, &format!("{sub}@example.com")),
    })
}

fn set_live(login: &MemoryLogin, credential: &Value) {
    *login.value.lock().unwrap() = Some(keychain::encode(credential).unwrap());
}

fn live_sub(login: &MemoryLogin) -> Option<String> {
    let raw = login.value.lock().unwrap().clone()?;
    let credential = keychain::decode(&raw).ok()?;
    identity::identity(credential["id_token"].as_str()?)?.sub
}

fn dir_holds_file_with(dir: &Path, bytes: &[u8]) -> bool {
    std::fs::read_dir(dir)
        .expect("read dir")
        .flatten()
        .filter(|entry| entry.path().is_file())
        .any(|entry| std::fs::read(entry.path()).is_ok_and(|content| content == bytes))
}

fn manager() -> (tempfile::TempDir, Arc<MemoryLogin>, AgyAccountManager) {
    let dir = tempfile::tempdir().unwrap();
    let login = Arc::new(MemoryLogin::default());
    let manager = AgyAccountManager::with_login_store(dir.path().to_path_buf(), login.clone());
    (dir, login, manager)
}

async fn add(manager: &AgyAccountManager, sub: &str) {
    let mut store = manager.store.lock().await;
    let credential = credential(sub, "fresh");
    let claims = identity::identity(credential["id_token"].as_str().unwrap()).unwrap();
    upsert(&mut store, credential, &claims);
    manager.persist(&store).unwrap();
}

// 以下测试只在支持切号的平台上有意义。
#[cfg(any(target_os = "macos", windows))]
mod switching {
    use super::*;

    /// agy 1.5 自己写回钥匙串的格式：没有 id_token，只有 id_token_email 和 writer_id。
    fn agy15_credential(sub: &str, access: &str) -> Value {
        let mut credential = credential(sub, access);
        let object = credential.as_object_mut().unwrap();
        object.remove("id_token");
        object.insert("id_token_email".into(), json!(format!("{sub}@example.com")));
        object.insert("writer_id".into(), json!("w1"));
        credential
    }

    #[tokio::test]
    async fn status_reports_an_uncollected_login_and_import_collects_it() {
        let (dir, login, manager) = manager();
        set_live(&login, &credential("alice", "a1"));
        // 查看状态不收录没见过的号，只报出它的名字，不写账号表
        let status = manager.status().await.unwrap();
        assert_eq!(status.current_account_id, None);
        assert!(status.accounts.is_empty());
        assert_eq!(
            status.uncollected_login.as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(manager.current_account_id().await, None);
        assert!(!dir.path().join(STORE_FILENAME).exists());

        // 用户显式点「收录」才收进来
        let account = manager.import_current().await.unwrap();
        assert_eq!(account.id, "alice");
        let status = manager.status().await.unwrap();
        assert_eq!(status.current_account_id.as_deref(), Some("alice"));
        assert_eq!(status.accounts.len(), 1);
        assert_eq!(status.uncollected_login, None);
        assert_eq!(*login.writes.lock().unwrap(), 0, "查看、收录都不写钥匙串");
    }

    #[tokio::test]
    async fn status_refreshes_the_copy_of_a_collected_login() {
        let (_dir, login, manager) = manager();
        add(&manager, "alice").await;
        set_live(&login, &credential("alice", "renewed"));
        let status = manager.status().await.unwrap();
        assert_eq!(status.current_account_id.as_deref(), Some("alice"));
        assert_eq!(status.uncollected_login, None);
        let store = manager.store.lock().await;
        assert_eq!(
            store.accounts["alice"].credential["token"]["access_token"],
            "renewed"
        );
    }

    #[tokio::test]
    async fn status_leaves_a_locked_keychain_alone_but_switch_can_unlock_it() {
        let (dir, login, manager) = manager();
        set_live(&login, &credential("alice", "a1"));
        add(&manager, "bob").await;
        *login.locked.lock().unwrap() = true;

        let status = manager.status().await.unwrap();
        assert!(status.current_account_id.is_none());
        assert_eq!(status.accounts.len(), 1);
        assert!(*login.locked.lock().unwrap());

        manager.switch_to("bob").await.unwrap();
        assert_eq!(live_sub(&login).as_deref(), Some("bob"));
        // 没收录过的 alice 只暂存，不自动收进账号表
        assert!(!manager
            .list()
            .await
            .iter()
            .any(|account| account.id == "alice"));
        assert!(stash::raw_of(&dir.path().join(STASH_FILENAME), "alice").is_some());
    }

    #[tokio::test]
    async fn switching_stashes_an_uncollected_displaced_login_without_collecting_it() {
        let (dir, login, manager) = manager();
        add(&manager, "bob").await;
        set_live(&login, &credential("alice", "a1"));
        let original = login.value.lock().unwrap().clone().unwrap();

        manager.switch_to("bob").await.unwrap();
        assert_eq!(live_sub(&login).as_deref(), Some("bob"));

        let reopened = AgyAccountManager::with_login_store(dir.path().to_path_buf(), login.clone());
        let ids: Vec<_> = reopened.list().await.into_iter().map(|a| a.id).collect();
        assert_eq!(ids, vec!["bob".to_string()]);
        let stash_path = dir.path().join(STASH_FILENAME);
        assert_eq!(stash::raw_of(&stash_path, "alice"), Some(original.clone()));

        // 用户之后重新登回 alice 并显式收录：暂存里那份清理掉
        *login.value.lock().unwrap() = Some(original);
        reopened.import_current().await.unwrap();
        assert_eq!(stash::raw_of(&stash_path, "alice"), None);
    }

    #[tokio::test]
    async fn stash_keeps_one_entry_per_account_and_reads_the_legacy_format() {
        let (dir, login, manager) = manager();
        let stash_path = dir.path().join(STASH_FILENAME);
        std::fs::write(
            &stash_path,
            serde_json::to_vec(&json!({"raw": "legacy", "saved_at": 1})).unwrap(),
        )
        .unwrap();
        add(&manager, "bob").await;
        set_live(&login, &credential("alice", "a1"));
        manager.switch_to("bob").await.unwrap();
        set_live(&login, &credential("carol", "c1"));
        manager.switch_to("bob").await.unwrap();

        assert_eq!(
            stash::raw_of(&stash_path, stash::UNRECOGNIZED_KEY).as_deref(),
            Some("legacy")
        );
        assert!(stash::raw_of(&stash_path, "alice").is_some());
        assert!(stash::raw_of(&stash_path, "carol").is_some());
        assert_eq!(manager.list().await.len(), 1);
    }

    #[tokio::test]
    async fn an_unreadable_stash_stops_the_switch_and_is_kept() {
        let (dir, login, manager) = manager();
        let stash_path = dir.path().join(STASH_FILENAME);
        std::fs::write(&stash_path, b"{ not json").unwrap();
        add(&manager, "bob").await;
        set_live(&login, &credential("alice", "a1"));

        let error = manager.switch_to("bob").await.unwrap_err();
        assert!(matches!(
            error,
            AppError::Localized { key, .. } if key == "agy.account.login_stash_unreadable"
        ));
        assert_eq!(live_sub(&login).as_deref(), Some("alice"));
        assert_eq!(*login.writes.lock().unwrap(), 0);
        assert_eq!(std::fs::read(&stash_path).unwrap(), b"{ not json");
    }

    #[tokio::test]
    async fn switching_away_adopts_tokens_agy_refreshed() {
        let (_dir, login, manager) = manager();
        add(&manager, "alice").await;
        add(&manager, "bob").await;
        manager.switch_to("alice").await.unwrap();
        set_live(&login, &credential("alice", "renewed"));
        manager.switch_to("bob").await.unwrap();
        let store = manager.store.lock().await;
        assert_eq!(
            store.accounts["alice"].credential["token"]["access_token"],
            "renewed"
        );
    }

    #[tokio::test]
    async fn switching_to_the_current_login_writes_nothing() {
        let (_dir, login, manager) = manager();
        set_live(&login, &credential("alice", "a1"));
        manager.import_current().await.unwrap();
        manager.switch_to("alice").await.unwrap();
        assert_eq!(*login.writes.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn removing_the_live_account_keeps_it_out_and_stashes_it_on_switch() {
        let (dir, login, manager) = manager();
        add(&manager, "bob").await;
        set_live(&login, &credential("alice", "a1"));
        manager.import_current().await.unwrap();
        manager.remove("alice").await.unwrap();
        let status = manager.status().await.unwrap();
        assert_eq!(status.current_account_id, None);
        assert_eq!(status.accounts.len(), 1);
        assert_eq!(live_sub(&login).as_deref(), Some("alice"));
        // 切走时不复活，登录暂存起来不丢
        manager.switch_to("bob").await.unwrap();
        assert_eq!(manager.list().await.len(), 1);
        assert!(stash::raw_of(&dir.path().join(STASH_FILENAME), "alice").is_some());
    }

    #[tokio::test]
    async fn unrecognized_login_is_stashed_before_overwrite() {
        let (dir, login, manager) = manager();
        add(&manager, "bob").await;
        *login.value.lock().unwrap() = Some("something-else".into());
        manager.switch_to("bob").await.unwrap();
        assert_eq!(
            stash::raw_of(&dir.path().join(STASH_FILENAME), stash::UNRECOGNIZED_KEY).as_deref(),
            Some("something-else")
        );
        assert_eq!(live_sub(&login).as_deref(), Some("bob"));
    }

    #[tokio::test]
    async fn accounts_needing_reauth_cannot_be_switched_to() {
        let (_dir, _login, manager) = manager();
        add(&manager, "bob").await;
        manager
            .store
            .lock()
            .await
            .accounts
            .get_mut("bob")
            .unwrap()
            .requires_reauth = true;
        assert!(manager.switch_to("bob").await.is_err());
    }

    #[tokio::test]
    async fn cli_login_flow_waits_for_a_new_keychain_login_and_stashes_uncollected_current() {
        let (dir, login, manager) = manager();
        set_live(&login, &credential("alice", "a1"));
        let start = manager.start_login().await.unwrap();
        assert!(manager.list().await.is_empty());
        assert!(stash::raw_of(&dir.path().join(STASH_FILENAME), "alice").is_some());
        // 钥匙串还没换：继续等
        assert!(manager.poll_login(&start.flow_id).await.unwrap().is_none());
        // 用户在 agy CLI 里登进了新号（agy 1.5 格式，无 id_token，靠 id_token_email 识别）
        set_live(&login, &agy15_credential("bob", "b1"));
        let account = manager.poll_login(&start.flow_id).await.unwrap().unwrap();
        assert_eq!(account.id, "email:bob@example.com");
        assert_eq!(account.email.as_deref(), Some("bob@example.com"));
        assert_eq!(manager.list().await.len(), 1);
        assert!(manager.poll_login(&start.flow_id).await.is_err());
        assert_eq!(*login.writes.lock().unwrap(), 0, "加号不写钥匙串");
    }

    #[tokio::test]
    async fn agy15_login_is_recognized_by_refresh_token_and_email() {
        let (_dir, login, manager) = manager();
        add(&manager, "alice").await;
        add(&manager, "bob").await;
        set_live(&login, &agy15_credential("alice", "renewed-by-agy15"));
        let status = manager.status().await.unwrap();
        assert_eq!(status.current_account_id.as_deref(), Some("alice"));
        assert_eq!(status.accounts.len(), 2);

        let mut relogged = agy15_credential("alice", "a2");
        relogged["token"]["refresh_token"] = json!("another-refresh");
        relogged["id_token_email"] = json!("Alice@Example.com");
        set_live(&login, &relogged);
        assert_eq!(manager.current_account_id().await.as_deref(), Some("alice"));
        let store = manager.store.lock().await;
        assert_eq!(
            store.accounts["alice"].credential["token"]["refresh_token"],
            "another-refresh"
        );
    }

    #[tokio::test]
    async fn removing_an_agy15_live_account_keeps_it_out_and_stashes_on_switch() {
        let (dir, login, manager) = manager();
        add(&manager, "alice").await;
        add(&manager, "bob").await;
        set_live(&login, &agy15_credential("alice", "a2"));

        manager.remove("alice").await.unwrap();
        assert_eq!(*login.writes.lock().unwrap(), 0, "删账号不动钥匙串");
        let status = manager.status().await.unwrap();
        assert_eq!(status.current_account_id, None);
        assert_eq!(status.accounts.len(), 1);
        assert_eq!(manager.current_account_id().await, None);

        manager.switch_to("bob").await.unwrap();
        assert_eq!(manager.list().await.len(), 1);
        let stash_path = dir.path().join(STASH_FILENAME);
        assert!(stash::raw_of(&stash_path, "alice").is_some());
        assert_eq!(stash::raw_of(&stash_path, stash::UNRECOGNIZED_KEY), None);
    }

    #[tokio::test]
    async fn an_unreadable_account_file_is_kept_instead_of_overwritten() {
        let (dir, login, manager) = manager();
        add(&manager, "alice").await;
        add(&manager, "bob").await;
        let store_path = dir.path().join(STORE_FILENAME);
        let mut unreadable = std::fs::read(&store_path).unwrap();
        unreadable.extend_from_slice(b"\n}");
        std::fs::write(&store_path, &unreadable).unwrap();
        set_live(&login, &credential("carol", "c1"));

        let reopened = AgyAccountManager::with_login_store(dir.path().to_path_buf(), login.clone());
        reopened.import_current().await.unwrap();

        assert!(
            dir_holds_file_with(dir.path(), &unreadable),
            "the unreadable account file was overwritten"
        );
        let has_quarantine_name = std::fs::read_dir(dir.path()).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("{STORE_FILENAME}.unreadable-"))
        });
        assert!(has_quarantine_name);
    }

    #[tokio::test]
    async fn record_and_read_last_quota_snapshot() {
        let (_dir, _login, manager) = manager();
        add(&manager, "alice").await;
        assert!(manager.last_quota("alice").await.is_none());
        let snapshot = SubscriptionQuota::not_found("agy");
        manager.record_quota("alice", &snapshot).await;
        assert_eq!(
            manager.last_quota("alice").await.map(|q| q.tool),
            Some("agy".to_string())
        );
    }
}

#[tokio::test]
async fn removing_from_store_never_touches_the_keychain() {
    let (_dir, login, manager) = manager();
    add(&manager, "bob").await;
    set_live(&login, &credential("bob", "b1"));
    manager.remove("bob").await.unwrap();
    assert!(manager.list().await.is_empty());
    assert_eq!(*login.writes.lock().unwrap(), 0);
    assert_eq!(live_sub(&login).as_deref(), Some("bob"));
}

#[tokio::test]
async fn unknown_login_flow_reports_an_error() {
    let (_dir, _login, manager) = manager();
    assert!(manager.poll_login("nope").await.is_err());
    assert!(!manager.cancel_login("nope").await);
}

#[test]
fn tasklist_parser_matches_exact_agy_executable_only() {
    assert!(has_agy_in_tasklist(
        "\"agy.exe\",\"1234\",\"Console\",\"1\",\"50,000 K\"\r\n"
    ));
    assert!(has_agy_in_tasklist(
        "  \"AGY.EXE\",\"5678\",\"Console\",\"1\",\"42,000 K\""
    ));
    assert!(!has_agy_in_tasklist(
        "INFO: No tasks are running which match the specified criteria.\r\n"
    ));
    assert!(!has_agy_in_tasklist(
        "信息: 没有运行的任务匹配指定标准。\r\n"
    ));
    assert!(!has_agy_in_tasklist(
        "\"agy-node.exe\",\"12\",\"Console\",\"1\",\"10,000 K\"\n\"antigravity.exe\",\"34\",\"Console\",\"1\",\"20,000 K\"\n\"myagy.exe\",\"56\",\"Console\",\"1\",\"30,000 K\"\n"
    ));
}

#[test]
fn cli_auth_commands_delegate_to_real_agy_cli() {
    let win_login = format_windows_cli_command(None, "auth login");
    assert!(win_login.contains("agy auth login"));
    assert!(win_login.contains("%USERPROFILE%\\.gemini\\bin"));
    let win_logout = format_windows_cli_command(
        Some(Path::new(r"C:\Users\me\.gemini\bin\agy.exe")),
        "auth logout",
    );
    assert_eq!(
        win_logout,
        r#"set "GEMINI_API_KEY=" & set "GOOGLE_GEMINI_BASE_URL=" & "C:\Users\me\.gemini\bin\agy.exe" auth logout"#
    );
    let unix_login =
        format_unix_cli_command(Some(Path::new("/Users/me/.gemini/bin/agy")), "auth login");
    assert_eq!(
        unix_login,
        "env -u GEMINI_API_KEY -u GOOGLE_GEMINI_BASE_URL '/Users/me/.gemini/bin/agy' auth login"
    );
}

#[tokio::test]
async fn failed_quarantine_latches_persist_error_and_collision_free_names_keep_both() {
    let (dir, login, mut manager) = manager();
    let store_path = dir.path().join(STORE_FILENAME);
    let original = b"{broken-1";
    std::fs::write(&store_path, original).unwrap();

    let (_store, err) = load_store_or_set_aside_with(&store_path, |_, _| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "file locked",
        ))
    });
    assert!(err.is_some(), "failed rename must report quarantine error");
    assert_eq!(std::fs::read(&store_path).unwrap(), original);

    manager.store_quarantine_error = err;
    let persist_err = manager.persist(&StoreFile::default());
    assert!(
        persist_err.is_err(),
        "persist must refuse to overwrite unquarantined store"
    );
    assert_eq!(std::fs::read(&store_path).unwrap(), original);

    // Back-to-back quarantines in the same millisecond produce distinct filenames.
    let (_s1, err1) = load_store_or_set_aside(&store_path);
    assert!(err1.is_none());
    let second = b"{broken-2";
    std::fs::write(&store_path, second).unwrap();
    let (_s2, err2) = load_store_or_set_aside(&store_path);
    assert!(err2.is_none());
    assert!(dir_holds_file_with(dir.path(), original));
    assert!(dir_holds_file_with(dir.path(), second));
    let _ = login;
}
