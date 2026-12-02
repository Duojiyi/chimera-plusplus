//! Antigravity CLI 的官方账号：在本地管理快照、收录与切号。
//!
//! agy 只有一份全局登录，存在系统钥匙串里（见 `keychain`）。本模块自己存每个账号的整份
//! 登录数据（`agy_accounts.json`，0600，不随云同步），切换就是把目标账号那份写进钥匙串，
//! agy 下次启动就是这个号。账号按 id_token 的 `sub` 区分（邮箱可能相同前缀，名字可改）；
//! agy 1.5 起钥匙串里没有 id_token，按 refresh token / 邮箱对回已收录的号（见 `read_live`）。
//!
//! 几条规矩：
//! - 加号、切号前先把钥匙串里现在那份收回来：是已收录的号就更新它（agy 续期后写回的新
//!   access token）；没收录的号（没见过的、用户删过的、认不出格式的）整条暂存到
//!   `agy-login-stash.json`，不收进账号表——用户没点「收录」就不进账号表，切走也不会丢。
//! - 查看状态、查额度只刷新已收录的号：钥匙串里没收录过的登录不自动收进账号表（符合
//!   `PRODUCT.md` 不静默导入凭据的边界），由用户显式点「收录当前账号」收进来（`import_current`）。
//! - 从账号表删账号只删自己的副本，永远不动钥匙串（不替 agy 登出）。
//! - 不自动换号：额度用完、请求出错都不切，切换只由用户触发。
//! - 不发任何网络请求，不冒充 agy 的身份：不使用 agy 的 OAuth 客户端登录或续期，也不拿 agy
//!   的令牌去问 Google。加号委托真实的 `agy` CLI（如 `agy auth login` / `agy auth logout`，
//!   钥匙串变了就收录）；认账号只解本地的 id_token / 邮箱；令牌由 agy 自己续期（Google 不轮换
//!   refresh token，副本里过期的 access token 切过去后 agy 会自己换新）。
//! - 额度只问 agy 自己的 `/usage`（见 `services::subscription_agy`），所以只查得到 agy 当前登着
//!   的号；查到的按账号记下（`last_quota`），切走的号显示切走前最后一次查到的。
//!
//! Adapted from farion1231/cc-switch 9f387c2e, 536eb802, 30f54adc, a34b8b71, 80113bfd (MIT)

#![allow(dead_code)]

pub mod identity;
pub mod keychain;
mod stash;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::error::AppError;
use crate::services::subscription::SubscriptionQuota;
use keychain::AgyLoginStore;

const STORE_FILENAME: &str = "agy_accounts.json";
const STASH_FILENAME: &str = "agy-login-stash.json";
/// 在 agy CLI 里登录最多等这么久，过了就当放弃。
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AccountData {
    sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    picture: Option<String>,
    /// agy 钥匙串里那份 JSON 原样保存（以后 agy 新增的字段也跟着走）
    credential: Value,
    authenticated_at: i64,
    #[serde(default)]
    requires_reauth: bool,
    /// agy 登着这个号时最后一次查到的额度（`/usage`），切走后照样显示
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_quota: Option<SubscriptionQuota>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    accounts: BTreeMap<String, AccountData>,
    /// 用户删掉、但 agy 还登着的号：查看状态时不再自动收回来。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dismissed: Vec<String>,
    /// 已删账号的 `sub -> email`（不含令牌）：agy 1.5 钥匙串里不再带 `id_token`，
    /// 只有 `id_token_email`；留着邮箱才能在不发网的情况下认出钥匙串里还是这个被删掉的号。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    dismissed_emails: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgyAccount {
    pub id: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub authenticated_at: i64,
    pub requires_reauth: bool,
}

impl AgyAccount {
    /// 界面上显示的名字：邮箱 > 名字 > `Google (<sub 前 6 位>)`。
    pub fn label(&self) -> String {
        self.email
            .clone()
            .or_else(|| self.name.clone())
            .unwrap_or_else(|| {
                let short: String = self.id.chars().take(6).collect();
                format!("Google ({short})")
            })
    }
}

impl From<&AccountData> for AgyAccount {
    fn from(data: &AccountData) -> Self {
        Self {
            id: data.sub.clone(),
            email: data.email.clone(),
            name: data.name.clone(),
            picture: data.picture.clone(),
            authenticated_at: data.authenticated_at,
            requires_reauth: data.requires_reauth,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgyAccountStatus {
    pub accounts: Vec<AgyAccount>,
    /// agy 当前登录的是哪个已收录的号；没登录、读不到钥匙串、或钥匙串里的登录没收录时为 `None`
    pub current_account_id: Option<String>,
    /// 这个平台能不能切号（macOS、Windows）。
    pub supported: bool,
    /// 钥匙串里现在的登录没收录进账号表时给出它的显示名。状态读取不自动收录，
    /// 界面凭它提示用户点「收录当前账号」。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncollected_login: Option<String>,
}

pub struct LoginStart {
    pub flow_id: String,
    pub expires_in: u64,
}

/// 一次「添加账号」：记着开始时钥匙串里那份登录，变了就是用户在 agy CLI 里登录了新的。
struct PendingLogin {
    baseline: Option<String>,
    deadline: Instant,
}

/// 钥匙串里当前那份登录，解出来认得是谁时带上身份。
enum LiveLogin {
    None,
    Known {
        credential: Value,
        claims: identity::IdentityClaims,
    },
    /// 读得到但解不开或认不出账号
    Unrecognized(String),
}

impl LiveLogin {
    /// 用来判断钥匙串里的登录换没换：认得出的按 refresh token，认不出的按原文。
    fn fingerprint(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Known { credential, .. } => refresh_token_of(credential).map(str::to_string),
            Self::Unrecognized(raw) => Some(raw.clone()),
        }
    }
}

static QUARANTINE_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_quarantine_path(path: &Path) -> PathBuf {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let pid = std::process::id();
    loop {
        let seq = QUARANTINE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut aside = path.as_os_str().to_owned();
        aside.push(format!(".unreadable-{now_ms}-{pid}-{seq}"));
        let candidate = PathBuf::from(aside);
        if !candidate.exists() {
            return candidate;
        }
    }
}

/// 读账号表 JSON；不存在时返回默认值，损坏或不可读时重命名为
/// `<文件名>.unreadable-<毫秒>-<pid>-<序号>` 保留，避免下一次 persist 用空表覆盖已保存凭据。
/// 若改名也失败，则返回失败原因并锁死后续 `persist()`，拒绝覆盖原文件。
// Adapted from farion1231/cc-switch 536eb802 (MIT)
fn load_store_or_set_aside(path: &Path) -> (StoreFile, Option<String>) {
    load_store_or_set_aside_with(path, |from, to| std::fs::rename(from, to))
}

fn load_store_or_set_aside_with(
    path: &Path,
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> (StoreFile, Option<String>) {
    let error = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => return (value, None),
            Err(error) => error.to_string(),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (StoreFile::default(), None);
        }
        Err(error) => error.to_string(),
    };
    let aside = next_quarantine_path(path);
    match rename(path, &aside) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(perm_err) =
                    std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o600))
                {
                    log::warn!(
                        "[AgyAccount] 限制隔离文件权限失败 {}: {perm_err}",
                        aside.display()
                    );
                }
            }
            log::warn!(
                "[AgyAccount] {} 读不了（{error}），已改名为 {} 保留，按空表继续",
                path.display(),
                aside.display()
            );
            (StoreFile::default(), None)
        }
        Err(rename_error) => {
            log::warn!(
                "[AgyAccount] {} 读不了（{error}），改名保留也失败（{rename_error}），已禁止覆盖写入",
                path.display()
            );
            (
                StoreFile::default(),
                Some(format!("read={error}; rename={rename_error}")),
            )
        }
    }
}

pub struct AgyAccountManager {
    data_dir: PathBuf,
    login: Arc<dyn AgyLoginStore>,
    /// 账号表；同时充当所有改动（含写钥匙串）的互斥锁
    store: Mutex<StoreFile>,
    /// 若启动时账号表不可读且改名隔离失败，锁死后续 `persist()` 防止静默覆盖原凭据
    store_quarantine_error: Option<String>,
    pending: Mutex<HashMap<String, PendingLogin>>,
}

impl AgyAccountManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_login_store(data_dir, Arc::new(keychain::SystemKeychain::agy()))
    }

    pub fn with_login_store(data_dir: PathBuf, login: Arc<dyn AgyLoginStore>) -> Self {
        let path = data_dir.join(STORE_FILENAME);
        let (store, store_quarantine_error) = load_store_or_set_aside(&path);
        Self {
            data_dir,
            login,
            store: Mutex::new(store),
            store_quarantine_error,
            pending: Mutex::new(HashMap::new()),
        }
    }

    // ---------- 委托 agy CLI 登录 ----------

    /// 开始「添加账号」：先把 agy 现在登着的号收回来（已收录的更新副本，没收录的暂存、
    /// 不进账号表），再记下钥匙串现在的样子。用户随后在真实 `agy` CLI 里执行
    /// `agy auth logout` / `agy auth login` 完成登录。
    pub async fn start_login(&self) -> Result<LoginStart, AppError> {
        if !keychain::supported() {
            return Err(keychain::unsupported_error());
        }
        let baseline = {
            let mut store = self.store.lock().await;
            let (raw, live) = self.read_live_with_raw(&store, true).await?;
            let baseline = live.fingerprint();
            if let Some(raw) = raw {
                let (_, changed) = self.refresh_or_stash(&mut store, live, &raw)?;
                if changed {
                    self.persist(&store)?;
                }
            }
            baseline
        };
        let flow_id = uuid::Uuid::new_v4().to_string();
        let mut pending = self.pending.lock().await;
        // 同时只留一个进行中的登录：再点一次「添加账号」就丢掉上一个
        pending.clear();
        pending.insert(
            flow_id.clone(),
            PendingLogin {
                baseline,
                deadline: Instant::now() + LOGIN_TIMEOUT,
            },
        );
        Ok(LoginStart {
            flow_id,
            expires_in: LOGIN_TIMEOUT.as_secs(),
        })
    }

    /// 钥匙串里还是开始时那份（或没登录）时返回 `Ok(None)`；换成认得出的登录就收录并返回它。
    pub async fn poll_login(&self, flow_id: &str) -> Result<Option<AgyAccount>, AppError> {
        let baseline = {
            let mut pending = self.pending.lock().await;
            let Some(entry) = pending.get(flow_id) else {
                return Err(login_ended());
            };
            if Instant::now() >= entry.deadline {
                pending.remove(flow_id);
                return Err(login_ended());
            }
            entry.baseline.clone()
        };
        let account = {
            let mut store = self.store.lock().await;
            let live = match self.read_live(&store, false).await {
                Ok(live) => live,
                Err(error) => {
                    log::debug!("[AgyAccount] 等待登录时读取钥匙串失败: {error}");
                    return Ok(None);
                }
            };
            if !matches!(live, LiveLogin::Known { .. }) || live.fingerprint() == baseline {
                return Ok(None);
            }
            let (id, changed) = absorb(&mut store, live, true, true);
            let Some(id) = id else {
                return Ok(None);
            };
            if changed {
                self.persist(&store)?;
            }
            self.forget_stashed(&id);
            store.accounts.get(&id).map(AgyAccount::from)
        };
        self.pending.lock().await.remove(flow_id);
        Ok(account)
    }

    pub async fn cancel_login(&self, flow_id: &str) -> bool {
        self.pending.lock().await.remove(flow_id).is_some()
    }

    // ---------- 状态与切换 ----------

    /// 查看账号。只刷新已收录的号：钥匙串里没收录过的登录不自动收进账号表，
    /// 只报出它的显示名（`uncollected_login`），由用户点「收录当前账号」显式收进来。
    pub async fn status(&self) -> Result<AgyAccountStatus, AppError> {
        let mut store = self.store.lock().await;
        let mut current = None;
        let mut uncollected = None;
        if keychain::supported() {
            match self.read_live(&store, false).await {
                Ok(live) => {
                    uncollected = uncollected_label(&store, &live);
                    let (id, changed) = absorb(&mut store, live, false, false);
                    current = id;
                    if changed {
                        self.persist(&store)?;
                    }
                }
                Err(error) => log::warn!("[AgyAccount] 读取 agy 当前登录失败: {error}"),
            }
        }
        Ok(AgyAccountStatus {
            accounts: sorted_accounts(&store),
            current_account_id: current,
            supported: keychain::supported(),
            uncollected_login: uncollected,
        })
    }

    /// 显式收录钥匙串里当前的登录（已收录的号就更新副本）。被删过的号也收回来。
    pub async fn import_current(&self) -> Result<AgyAccount, AppError> {
        if !keychain::supported() {
            return Err(keychain::unsupported_error());
        }
        let mut store = self.store.lock().await;
        let live = self.read_live(&store, false).await?;
        match &live {
            LiveLogin::None => return Err(not_logged_in()),
            LiveLogin::Unrecognized(raw) => {
                self.stash_unrecognized(raw)?;
                return Err(unrecognized_format());
            }
            LiveLogin::Known { .. } => {}
        }
        let (id, changed) = absorb(&mut store, live, true, true);
        if changed {
            self.persist(&store)?;
        }
        let id = id.ok_or_else(not_logged_in)?;
        self.forget_stashed(&id);
        let data = store
            .accounts
            .get(&id)
            .cloned()
            .ok_or_else(|| account_not_found(&id))?;
        Ok(AgyAccount::from(&data))
    }

    /// 把 agy 的全局登录换成这个账号。已经是它时什么都不写。
    pub async fn switch_to(&self, account_id: &str) -> Result<(), AppError> {
        if !keychain::supported() {
            return Err(keychain::unsupported_error());
        }
        let mut store = self.store.lock().await;
        let target = store
            .accounts
            .get(account_id)
            .cloned()
            .ok_or_else(|| account_not_found(account_id))?;
        if target.requires_reauth {
            return Err(AppError::localized(
                "agy.account.requires_reauth",
                "这个账号的登录已失效，请重新添加",
                "This account's sign-in has expired. Add it again.",
            ));
        }

        // 切走前先收回钥匙串里那份：已收录的号更新副本，没收录的（含用户删过的）只暂存，
        // 不收进账号表，也不会弄丢
        let (current, changed) = match self.read_live_with_raw(&store, true).await? {
            (Some(raw), live) => self.refresh_or_stash(&mut store, live, &raw)?,
            (None, _) => (None, false),
        };
        if changed {
            self.persist(&store)?;
        }
        if current.as_deref() == Some(account_id) {
            return Ok(());
        }

        let credential = target.credential;
        let expected = refresh_token_of(&credential).map(str::to_string);
        let encoded = keychain::encode(&credential)?;
        let login = Arc::clone(&self.login);
        run_blocking(move || login.write(&encoded)).await?;

        // 写完读回来核对，钥匙串偶尔会静默失败
        let written = match self.read_live(&store, false).await? {
            LiveLogin::Known { credential, .. } => {
                refresh_token_of(&credential).map(str::to_string)
            }
            _ => None,
        };
        if written.is_none() || written != expected {
            return Err(AppError::localized(
                "agy.account.write_verify_failed",
                "写入后核对不一致，agy 的登录可能没有切换成功",
                "The written sign-in did not verify; agy may not have switched accounts.",
            ));
        }
        self.pending.lock().await.clear();
        log::info!("[AgyAccount] 已切换 agy 登录");
        Ok(())
    }

    /// 只删本地账号表里的副本。删的是 agy 正登着的号时记下来，免得查看状态时误判。
    pub async fn remove(&self, account_id: &str) -> Result<(), AppError> {
        let mut store = self.store.lock().await;
        let Some(removed) = store.accounts.remove(account_id) else {
            return Err(account_not_found(account_id));
        };
        if !store.dismissed.iter().any(|id| id == account_id) {
            store.dismissed.push(account_id.to_string());
        }
        if let Some(email) = removed.email.filter(|email| !email.is_empty()) {
            store.dismissed_emails.insert(account_id.to_string(), email);
        }
        self.persist(&store)
    }

    pub async fn remove_all(&self) -> Result<Vec<String>, AppError> {
        let mut store = self.store.lock().await;
        let removed: Vec<String> = store.accounts.keys().cloned().collect();
        for (id, account) in std::mem::take(&mut store.accounts) {
            if !store.dismissed.contains(&id) {
                store.dismissed.push(id.clone());
            }
            if let Some(email) = account.email.filter(|email| !email.is_empty()) {
                store.dismissed_emails.insert(id, email);
            }
        }
        self.persist(&store)?;
        Ok(removed)
    }

    pub async fn list(&self) -> Vec<AgyAccount> {
        sorted_accounts(&*self.store.lock().await)
    }

    // ---------- 额度快照（不发任何网络请求，真实查询走 subscription_agy） ----------

    /// agy 现在登着哪个已收录的号。只刷新已收录的号，不自动收录没见过的登录。
    pub async fn current_account_id(&self) -> Option<String> {
        if !keychain::supported() {
            return None;
        }
        let mut store = self.store.lock().await;
        let live = match self.read_live(&store, false).await {
            Ok(live) => live,
            Err(error) => {
                log::warn!("[AgyAccount] 读取 agy 当前登录失败: {error}");
                return None;
            }
        };
        let (id, changed) = absorb(&mut store, live, false, false);
        if changed {
            if let Err(error) = self.persist(&store) {
                log::warn!("[AgyAccount] 保存账号文件失败: {error}");
            }
        }
        id
    }

    /// 记下 agy 登着这个号时查到的额度。
    pub async fn record_quota(&self, account_id: &str, quota: &SubscriptionQuota) {
        let mut store = self.store.lock().await;
        let Some(account) = store.accounts.get_mut(account_id) else {
            return;
        };
        account.last_quota = Some(quota.clone());
        if let Err(error) = self.persist(&store) {
            log::warn!("[AgyAccount] 保存账号文件失败: {error}");
        }
    }

    /// 这个号最后一次查到的额度（可能是很久以前的，看 `queried_at`）。
    pub async fn last_quota(&self, account_id: &str) -> Option<SubscriptionQuota> {
        self.store
            .lock()
            .await
            .accounts
            .get(account_id)?
            .last_quota
            .clone()
    }

    // ---------- 内部 ----------

    /// 读钥匙串里 agy 当前的登录并认出是谁（只看本地数据，见 [`identify`]）。
    async fn read_live(
        &self,
        store: &StoreFile,
        allow_unlock: bool,
    ) -> Result<LiveLogin, AppError> {
        Ok(self.read_live_with_raw(store, allow_unlock).await?.1)
    }

    async fn read_live_with_raw(
        &self,
        store: &StoreFile,
        allow_unlock: bool,
    ) -> Result<(Option<String>, LiveLogin), AppError> {
        let login = Arc::clone(&self.login);
        let raw = run_blocking(move || {
            if allow_unlock {
                login.read_for_switch()
            } else {
                login.read()
            }
        })
        .await?;
        let Some(raw) = raw else {
            return Ok((None, LiveLogin::None));
        };
        let Some(credential) = keychain::decode(&raw)
            .ok()
            .filter(|credential| refresh_token_of(credential).is_some())
        else {
            return Ok((Some(raw.clone()), LiveLogin::Unrecognized(raw)));
        };
        let live = match identify(store, &credential) {
            Some(claims) => LiveLogin::Known { credential, claims },
            None => LiveLogin::Unrecognized(raw.clone()),
        };
        Ok((Some(raw), live))
    }

    fn stash_unrecognized(&self, raw: &str) -> Result<(), AppError> {
        stash::put(
            &self.data_dir.join(STASH_FILENAME),
            stash::UNRECOGNIZED_KEY,
            raw,
        )
    }

    /// 钥匙串里的登录要被覆盖（切号、添加账号）前收回它：已收录的号更新副本；没收录的
    /// （没见过的、用户删过的、认不出格式的）原文写进暂存，不收进账号表。
    /// 暂存写不进去（文件坏了）时报错，调用方不能接着覆盖钥匙串。
    fn refresh_or_stash(
        &self,
        store: &mut StoreFile,
        live: LiveLogin,
        raw: &str,
    ) -> Result<(Option<String>, bool), AppError> {
        match &live {
            LiveLogin::Known { claims, .. } => {
                let key = claims.sub.as_deref().unwrap_or(stash::UNRECOGNIZED_KEY);
                if !store.accounts.contains_key(key) {
                    stash::put(&self.data_dir.join(STASH_FILENAME), key, raw)?;
                }
            }
            LiveLogin::Unrecognized(raw) => self.stash_unrecognized(raw)?,
            LiveLogin::None => {}
        }
        // 只刷新已收录的号；删过的号顺手补记邮箱（见 absorb）
        Ok(absorb(store, live, false, false))
    }

    /// 这个号正式收录了：暂存里它的那份登录用不上了。暂存读不出时只记日志，不挡收录。
    fn forget_stashed(&self, account_id: &str) {
        if let Err(error) = stash::forget(&self.data_dir.join(STASH_FILENAME), account_id) {
            log::warn!("[AgyAccount] 清理已收录账号的登录暂存失败: {error}");
        }
    }

    fn persist(&self, store: &StoreFile) -> Result<(), AppError> {
        if let Some(reason) = &self.store_quarantine_error {
            return Err(AppError::Config(format!(
                "无法保存 Antigravity 账号表：原有文件不可读且隔离改名失败（{reason}），已拒绝覆盖以保护历史凭据"
            )));
        }
        let snapshot = StoreFile {
            version: 1,
            accounts: store.accounts.clone(),
            dismissed: store.dismissed.clone(),
            dismissed_emails: store.dismissed_emails.clone(),
        };
        let content = serde_json::to_vec_pretty(&snapshot)
            .map_err(|source| AppError::JsonSerialize { source })?;
        crate::config::atomic_write_private(&self.data_dir.join(STORE_FILENAME), &content)
    }
}

/// 把钥匙串里的登录并进账号表，返回它对应的账号 id 和表有没有变。
/// `import_unknown`：没收录的号也收进来，只在用户亲手要收这份登录时传 `true`（加号后轮询到的
/// 新登录、手动收录）；查看状态、切号只传 `false`，只刷新已收录的号，没收录的不会自己冒出来。
/// `import_dismissed`：被用户删过的号也收回来（同样只在用户亲手收录时）。
fn absorb(
    store: &mut StoreFile,
    live: LiveLogin,
    import_unknown: bool,
    import_dismissed: bool,
) -> (Option<String>, bool) {
    let LiveLogin::Known { credential, claims } = live else {
        return (None, false);
    };
    let sub = claims.sub.clone().unwrap_or_default();
    if let Some(existing) = store.accounts.get_mut(&sub) {
        let mut changed = false;
        if existing.credential != credential {
            existing.credential = credential;
            existing.requires_reauth = false;
            changed = true;
        }
        // 续期后的 id_token 不带名字和头像，有新值才更新
        changed |= fill(&mut existing.email, claims.email);
        changed |= fill(&mut existing.name, claims.name);
        changed |= fill(&mut existing.picture, claims.picture);
        return (Some(sub), changed);
    }
    let dismissed = store.dismissed.contains(&sub);
    if dismissed && !import_dismissed {
        // 旧版删过的号只有 `dismissed` 里的 sub、没有邮箱：经 id_token 认出后顺手把邮箱
        // 补进 `dismissed_emails`，agy 换成只存邮箱的格式后也能靠 `match_stored` 认出来。
        let changed = claims
            .email
            .or_else(|| live_email(&credential))
            .filter(|email| !email.is_empty())
            .is_some_and(|email| {
                if store.dismissed_emails.get(&sub) == Some(&email) {
                    false
                } else {
                    store.dismissed_emails.insert(sub, email);
                    true
                }
            });
        return (None, changed);
    }
    if !import_unknown {
        // 没收录的号：查看状态不自动收录，只报名字让用户点「收录」
        return (None, false);
    }
    store.dismissed.retain(|id| *id != sub);
    store.dismissed_emails.remove(&sub);
    upsert(store, credential, &claims);
    (Some(sub), true)
}

/// 钥匙串里没收录过的登录的显示名（查看状态时带给界面，提示用户点「收录」）。
/// 已收录的号、没登录或认不出的返回 `None`。
fn uncollected_label(store: &StoreFile, live: &LiveLogin) -> Option<String> {
    let LiveLogin::Known { claims, .. } = live else {
        return None;
    };
    let sub = claims.sub.clone().unwrap_or_default();
    if store.accounts.contains_key(&sub) {
        return None;
    }
    let label = claims
        .email
        .clone()
        .or_else(|| claims.name.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| {
            let short: String = sub.chars().take(6).collect();
            format!("Google ({short})")
        });
    Some(label)
}

fn fill(slot: &mut Option<String>, value: Option<String>) -> bool {
    match value.filter(|v| !v.is_empty()) {
        Some(value) if slot.as_deref() != Some(value.as_str()) => {
            *slot = Some(value);
            true
        }
        _ => false,
    }
}

fn upsert(
    store: &mut StoreFile,
    credential: Value,
    claims: &identity::IdentityClaims,
) -> AgyAccount {
    let sub = claims.sub.clone().unwrap_or_default();
    store.dismissed.retain(|id| *id != sub);
    store.dismissed_emails.remove(&sub);
    let now = chrono::Utc::now().timestamp();
    let entry = store
        .accounts
        .entry(sub.clone())
        .or_insert_with(|| AccountData {
            sub: sub.clone(),
            email: None,
            name: None,
            picture: None,
            credential: Value::Null,
            authenticated_at: now,
            requires_reauth: false,
            last_quota: None,
        });
    entry.credential = credential;
    entry.requires_reauth = false;
    entry.authenticated_at = now;
    fill(&mut entry.email, claims.email.clone());
    fill(&mut entry.name, claims.name.clone());
    fill(&mut entry.picture, claims.picture.clone());
    AgyAccount::from(&*entry)
}

fn sorted_accounts(store: &StoreFile) -> Vec<AgyAccount> {
    let mut accounts: Vec<AgyAccount> = store.accounts.values().map(AgyAccount::from).collect();
    accounts.sort_by_key(|account| account.authenticated_at);
    accounts
}

pub(crate) fn refresh_token_of(credential: &Value) -> Option<&str> {
    credential
        .pointer("/token/refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
}

/// agy 1.5 起写进钥匙串的邮箱（替代了 id_token）。
fn live_email(credential: &Value) -> Option<String> {
    credential
        .get("id_token_email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(str::to_string)
}

/// 这份登录对应哪个已收录（或已删但仍在钥匙串里）的号：同一个 refresh token 优先，
/// 其次邮箱相同（在 agy 里重新登录过同一个号，或刚删掉的号）。
fn match_stored(store: &StoreFile, credential: &Value) -> Option<identity::IdentityClaims> {
    let refresh_token = refresh_token_of(credential)?;
    let email = live_email(credential);
    if let Some(account) = store
        .accounts
        .values()
        .find(|account| refresh_token_of(&account.credential) == Some(refresh_token))
        .or_else(|| {
            let email = email.as_deref()?;
            store.accounts.values().find(|account| {
                account
                    .email
                    .as_deref()
                    .is_some_and(|stored| stored.eq_ignore_ascii_case(email))
            })
        })
    {
        return Some(identity::IdentityClaims {
            sub: Some(account.sub.clone()),
            email: email.or_else(|| account.email.clone()),
            name: None,
            picture: None,
        });
    }
    let email = email?;
    let (sub, stored_email) = store
        .dismissed_emails
        .iter()
        .find(|(_, stored)| stored.eq_ignore_ascii_case(&email))?;
    Some(identity::IdentityClaims {
        sub: Some(sub.clone()),
        email: Some(stored_email.clone()),
        name: None,
        picture: None,
    })
}

/// 钥匙串里这份登录是谁：先对已收录（或已删）的号——同一个 refresh token、再同一个邮箱，
/// 账号 id 沿用已有的；对不上时看 id_token 的 `sub`（agy 1.5 以前）；再没有就用
/// `id_token_email` 当 id（agy 1.5 起只存邮箱）。都没有的认不出。
fn identify(store: &StoreFile, credential: &Value) -> Option<identity::IdentityClaims> {
    let token_claims = credential["id_token"].as_str().and_then(identity::identity);
    match (match_stored(store, credential), token_claims) {
        (Some(stored), Some(mut claims)) => {
            claims.sub = stored.sub;
            claims.email = claims.email.or(stored.email);
            Some(claims)
        }
        (Some(stored), None) => Some(stored),
        (None, Some(claims)) => Some(claims),
        (None, None) => live_email(credential).map(|email| identity::IdentityClaims {
            sub: Some(identity::email_account_id(&email)),
            email: Some(email),
            name: None,
            picture: None,
        }),
    }
}

/// 构造委托真实 `agy` CLI 登录/登出的终端命令（不冒充 agy OAuth 客户端）。
// Adapted from farion1231/cc-switch a34b8b71 (MIT)
pub fn cli_auth_command(bin: Option<&Path>, action: &str) -> String {
    let subcommand = match action {
        "logout" => "auth logout",
        _ => "auth login",
    };
    if cfg!(windows) {
        format_windows_cli_command(bin, subcommand)
    } else {
        format_unix_cli_command(bin, subcommand)
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn format_windows_cli_command(bin: Option<&Path>, subcommand: &str) -> String {
    let invocation = match bin
        .and_then(|path| path.to_str().filter(|s| s.is_ascii()).map(|s| (path, s)))
    {
        Some((path, ascii)) => {
            let is_batch = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
                });
            if is_batch {
                let escaped = ascii.replace('%', "%%%%");
                format!("call \"{escaped}\" {subcommand}")
            } else {
                let escaped = ascii.replace('%', "%%");
                format!("\"{escaped}\" {subcommand}")
            }
        }
        None => {
            format!(
                    "set \"PATH=%LOCALAPPDATA%\\agy\\bin;%USERPROFILE%\\.gemini\\bin;%PATH%\" & agy {subcommand}"
                )
        }
    };
    format!("set \"GEMINI_API_KEY=\" & set \"GOOGLE_GEMINI_BASE_URL=\" & {invocation}")
}

#[cfg_attr(windows, allow(dead_code))]
fn format_unix_cli_command(bin: Option<&Path>, subcommand: &str) -> String {
    let invocation = match bin {
        Some(path) => {
            let escaped = path.to_string_lossy().replace('\'', "'\\''");
            format!("'{escaped}' {subcommand}")
        }
        None => format!("agy {subcommand}"),
    };
    format!("env -u GEMINI_API_KEY -u GOOGLE_GEMINI_BASE_URL {invocation}")
}

fn not_logged_in() -> AppError {
    AppError::localized(
        "agy.account.not_logged_in",
        "Antigravity 当前没有登录",
        "Antigravity is not signed in.",
    )
}

fn unrecognized_format() -> AppError {
    AppError::localized(
        "agy.account.unrecognized",
        "Antigravity 的登录格式认不出，已原样暂存，没有改动它",
        "Antigravity's sign-in is in a format we do not recognize. It was backed up as-is and left untouched.",
    )
}

fn login_ended() -> AppError {
    AppError::localized(
        "agy.account.login_expired",
        "这次登录已结束，请重新添加账号",
        "This sign-in has ended. Add the account again.",
    )
}

async fn run_blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|error| AppError::Message(format!("钥匙串操作中断: {error}")))?
}

fn account_not_found(account_id: &str) -> AppError {
    AppError::Message(format!("找不到这个 Antigravity 账号: {account_id}"))
}

/// Windows 下检查 `tasklist /FI "IMAGENAME eq agy.exe" /FO CSV /NH` 输出里是否包含 `agy.exe`。
// Adapted from farion1231/cc-switch a34b8b71 (MIT)
#[cfg_attr(not(windows), allow(dead_code))]
fn has_agy_in_tasklist(stdout: &str) -> bool {
    stdout.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with('"')
            && trimmed[1..]
                .split('"')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("agy.exe"))
    })
}

/// agy 有没有在跑。在跑的 agy 会继续用切换前的账号，续期时还可能把旧登录写回钥匙串。
// Adapted from farion1231/cc-switch a34b8b71 (MIT)
pub fn agy_running() -> bool {
    #[cfg(unix)]
    {
        let Ok(output) = std::process::Command::new("ps")
            .args(["-axo", "comm="])
            .stdin(std::process::Stdio::null())
            .output()
        else {
            return false;
        };
        String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            std::path::Path::new(line.trim())
                .file_name()
                .is_some_and(|name| name == "agy")
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let Ok(output) = std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq agy.exe", "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .output()
        else {
            return false;
        };
        has_agy_in_tasklist(&String::from_utf8_lossy(&output.stdout))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(test)]
mod tests;
