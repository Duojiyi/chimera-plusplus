//! Claude Desktop selects a gateway via its own 3P profile. It is not a
//! Claude Code takeover: never install placeholders or touch Code's files.
use super::ProxyService;
use crate::app_config::AppType;
use crate::claude_desktop_config as desktop;
use crate::provider::ClaudeDesktopMode;
use std::future::Future;
use std::sync::atomic::Ordering;

impl ProxyService {
    /// Manual settings changes must not orphan a live Desktop profile. Caller
    /// holds the lifecycle lock. A stopped listener can still be reconfigured
    /// to recover from a port conflict; a normal app exit is never blocked.
    pub(crate) async fn ensure_desktop_gateway_idle(&self) -> Result<(), String> {
        if self.is_running().await && desktop::active_local_gateway(&self.db) {
            return Err("Claude Desktop 正在使用本地路由。请先切回官方模式或直连线路，再停止服务或更改监听地址、端口。".into());
        }
        Ok(())
    }

    /// The caller holds profile -> lifecycle -> Desktop. Bind before publishing
    /// the profile (including assigning port 0), then let the original provider
    /// transaction commit. Failure must not stop a pre-existing shared server.
    pub(crate) async fn with_desktop_gateway<T>(
        &self,
        mode: Option<ClaudeDesktopMode>,
        apply: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let Some(mode) = mode else {
            return apply.await;
        };
        if mode == ClaudeDesktopMode::Direct {
            let result = apply.await?;
            self.release_desktop_gateway_inner().await;
            return Ok(result);
        }

        let previous = self
            .db
            .get_global_proxy_config()
            .await
            .map_err(|e| e.to_string())?;
        let running = self.get_status().await?;
        if running.running {
            if running.address != previous.listen_address || running.port != previous.listen_port {
                return Err(
                    "本地路由的运行端口或地址与设置不同，请重启 Chimera 后重新应用线路。".into(),
                );
            }
            return apply.await;
        }

        let result = match self.start_inner().await {
            Ok(_) => apply.await,
            Err(error) => Err(format!(
                "Claude Desktop 本地路由启动失败，未切换线路：{error}"
            )),
        };
        match result {
            Ok(value) => {
                self.auto_started.store(true, Ordering::Relaxed);
                Ok(value)
            }
            Err(error) => match self.restore_runtime_state_inner(false, &previous).await {
                Ok(()) => Err(error),
                Err(rollback) => Err(format!("{error}；恢复本地路由失败：{rollback}")),
            },
        }
    }

    /// Caller holds the lifecycle lock. An account change can also return
    /// Desktop to first-party mode; release only after that swap commits.
    pub(crate) async fn release_desktop_gateway_inner(&self) {
        if self.auto_started.load(Ordering::Relaxed)
            && self.is_running().await
            && matches!(self.db.is_live_takeover_active().await, Ok(false))
        {
            if let Err(error) = self.stop_inner().await {
                log::warn!("已切离 Claude Desktop 网关，但无法停用闲置监听：{error}");
            }
        }
    }

    /// Only resume an explicit selection on this machine. A synced provider,
    /// a dormant profile file or an unrelated third-party gateway isn't consent.
    pub(crate) async fn resume_desktop_gateway(&self, visible: bool) -> Result<(), String> {
        if !visible || !matches!(std::env::consts::OS, "windows" | "macos") {
            return Ok(());
        }
        let _lifecycle = self.lock_lifecycle().await;
        let _app = self
            .lock_switch_for_app(AppType::ClaudeDesktop.as_str())
            .await;
        if !desktop::active_local_gateway(&self.db) {
            return Ok(());
        }
        self.with_desktop_gateway(Some(ClaudeDesktopMode::Proxy), async { Ok(()) })
            .await
    }
}
