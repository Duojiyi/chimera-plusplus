//! Skills 服务层
//!
//! v3.10.0+ 统一管理架构：
//! - SSOT（单一事实源）：`~/.cc-switch/skills/`
//! - 安装时下载到 SSOT，按需同步到各应用目录
//! - 数据库存储安装记录和启用状态

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::timeout;

use crate::app_config::{AppType, InstalledSkill, SkillApps, UnmanagedSkill};
use crate::config::get_app_config_dir;
use crate::database::Database;
use crate::error::format_skill_error;

const MAX_SKILL_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SKILL_SINGLE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SKILL_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SKILL_ARCHIVE_ENTRIES: usize = 2048;
const MAX_SKILL_FILES: usize = 2048;
const MAX_SKILL_SYMLINKS: usize = 256;
const MAX_SKILL_PATH_BYTES: usize = 4096;
const MAX_SKILL_COMPRESSION_RATIO: u64 = 1000;
const MAX_SKILL_DIRECTORY_DEPTH: usize = 32;
const MAX_SKILL_DIRECTORIES: usize = 4096;
const MAX_DISCOVERED_SKILLS: usize = 2048;
const HASH_READ_BUFFER_BYTES: usize = 64 * 1024;
const SKILL_PROJECTION_MARKER: &str = ".chimera-managed-skill";
const SKILL_PROJECTION_MARKER_CONTENT: &[u8] = b"chimera++ managed skill projection v1\n";

// Adapted from farion1231/cc-switch 6313363e (MIT)
/// 下载停滞判定：连接、等响应头、相邻两块数据之间，任一处等这么久都没动静即放弃。
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// 一次仓库下载（分支回落 + 下载 + 解压）的总上限，与共享 HTTP 客户端单个请求的 600 秒上限对齐。
const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

// ponytail: one process-wide lifecycle boundary also covers storage migration.
// Split by skill only if concurrent downloads become necessary; migrations need exclusivity.
static SKILL_MUTATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// GitHub 对不存在的分支归档返回 404。只有这种错误才值得换下一个候选分支；
/// 超时、限流等错误要原样报告，不能被最后一个分支的 404 掩盖。
#[derive(Debug)]
struct BranchArchiveMissing(String);

impl std::fmt::Display for BranchArchiveMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BranchArchiveMissing {}

fn archive_download_status_error(status: u16) -> anyhow::Error {
    let status = status.to_string();
    let message = format_skill_error(
        "DOWNLOAD_FAILED",
        &[("status", &status)],
        match status.as_str() {
            "403" => Some("http403"),
            "404" => Some("http404"),
            "429" => Some("http429"),
            _ => Some("checkNetwork"),
        },
    );
    if status == "404" {
        anyhow::Error::new(BranchArchiveMissing(message))
    } else {
        anyhow!(message)
    }
}

fn is_missing_branch_archive(error: &anyhow::Error) -> bool {
    error.downcast_ref::<BranchArchiveMissing>().is_some()
}

fn lock_skill_mutation() -> Result<tokio::sync::MutexGuard<'static, ()>> {
    // Sync command callers must never block an executor waiting for a download.
    SKILL_MUTATION_LOCK
        .try_lock()
        .map_err(|_| anyhow!("Skill 操作正在进行，请稍后重试"))
}

#[derive(Debug, Default)]
struct HashBudget {
    files: usize,
    directories: usize,
    total_bytes: u64,
}

impl HashBudget {
    fn reserve_directory(&mut self, path: &Path, depth: usize) -> Result<()> {
        if depth > MAX_SKILL_DIRECTORY_DEPTH {
            return Err(anyhow!(
                "Skill 目录递归深度超过限制（最多 {} 层）: {}",
                MAX_SKILL_DIRECTORY_DEPTH,
                path.display()
            ));
        }
        self.directories = self
            .directories
            .checked_add(1)
            .ok_or_else(|| anyhow!("Skill 目录数量溢出"))?;
        if self.directories > MAX_SKILL_DIRECTORIES {
            return Err(anyhow!(
                "Skill 目录数量超过限制（最多 {} 个）: {}",
                MAX_SKILL_DIRECTORIES,
                path.display()
            ));
        }
        if path.to_string_lossy().len() > MAX_SKILL_PATH_BYTES {
            return Err(anyhow!("Skill 路径过长: {}", path.display()));
        }
        Ok(())
    }

    fn reserve_file(&mut self, path: &Path, declared_size: u64) -> Result<()> {
        self.files = self
            .files
            .checked_add(1)
            .ok_or_else(|| anyhow!("Skill 文件数量溢出"))?;
        if self.files > MAX_SKILL_FILES {
            return Err(anyhow!(
                "Skill 文件数量超过限制（最多 {} 个）: {}",
                MAX_SKILL_FILES,
                path.display()
            ));
        }
        if declared_size > MAX_SKILL_SINGLE_FILE_BYTES {
            return Err(anyhow!(
                "Skill 单文件超过限制（最多 {} MiB）: {}",
                MAX_SKILL_SINGLE_FILE_BYTES / (1024 * 1024),
                path.display()
            ));
        }
        if path.to_string_lossy().len() > MAX_SKILL_PATH_BYTES {
            return Err(anyhow!("Skill 路径过长: {}", path.display()));
        }
        Ok(())
    }

    fn add_bytes(&mut self, path: &Path, file_bytes: &mut u64, bytes: usize) -> Result<()> {
        let bytes = u64::try_from(bytes).map_err(|_| anyhow!("Skill 文件大小溢出"))?;
        *file_bytes = (*file_bytes)
            .checked_add(bytes)
            .ok_or_else(|| anyhow!("Skill 单文件大小溢出"))?;
        if *file_bytes > MAX_SKILL_SINGLE_FILE_BYTES {
            return Err(anyhow!(
                "Skill 单文件超过限制（最多 {} MiB）: {}",
                MAX_SKILL_SINGLE_FILE_BYTES / (1024 * 1024),
                path.display()
            ));
        }
        self.total_bytes = self
            .total_bytes
            .checked_add(bytes)
            .ok_or_else(|| anyhow!("Skill 总大小溢出"))?;
        if self.total_bytes > MAX_SKILL_TOTAL_BYTES {
            return Err(anyhow!(
                "Skill 总大小超过限制（最多 {} MiB）",
                MAX_SKILL_TOTAL_BYTES / (1024 * 1024)
            ));
        }
        Ok(())
    }
}

// Adapted from yynxxxxx/Codex-X apps/desktop/src-tauri/src/skills_mcp/archive.rs `safe_relative` (MIT)
/// Extra ZIP entry-name rules on top of the size/ratio/entry limits, applied
/// on every OS so an archive stays usable when it moves between machines:
/// no backslash, colon, NUL, forbidden Windows characters, or ASCII control chars;
/// no empty, `.` or `..` segment; no segment or sub-stem ending in a space or dot;
/// no Windows reserved device names (CON, PRN, AUX, NUL, CONIN$, CONOUT$, CLOCK$,
/// COM0-9, LPT0-9), with or without an extension.
fn portable_archive_name_error(name: &str) -> Option<&'static str> {
    const FORBIDDEN_CHARS: &[char] = &['<', '>', '"', '|', '?', '*', ':', '\\', '\0'];
    if name
        .chars()
        .any(|c| FORBIDDEN_CHARS.contains(&c) || (c as u32) < 0x20)
    {
        return Some("Skill ZIP 条目路径含反斜杠、冒号、非法字符或控制字符");
    }
    for part in name.trim_end_matches('/').split('/') {
        if part.is_empty() || part.ends_with(' ') || part.ends_with('.') {
            return Some("Skill ZIP 条目路径无法跨平台使用（空段、以空格或点结尾）");
        }
        if part
            .split('.')
            .any(|s| s.ends_with(' ') || s.ends_with('.'))
        {
            return Some("Skill ZIP 条目路径段在扩展名包含非法空格或点");
        }
        let raw_stem = part
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches([' ', '.']);
        let stem = raw_stem.to_ascii_uppercase();
        let reserved = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        ) || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
        if reserved {
            return Some("Skill ZIP 条目路径包含 Windows 保留设备名");
        }
    }
    None
}

#[derive(Debug, Default)]
struct CopyBudget {
    files: usize,
    directories: usize,
    bytes: u64,
}

impl CopyBudget {
    fn reserve_directory(&mut self, path: &Path, depth: usize) -> Result<()> {
        if depth > MAX_SKILL_DIRECTORY_DEPTH {
            return Err(anyhow!(
                "Skill 目录复制递归深度超过限制（最多 {} 层）: {}",
                MAX_SKILL_DIRECTORY_DEPTH,
                path.display()
            ));
        }
        self.directories = self
            .directories
            .checked_add(1)
            .ok_or_else(|| anyhow!("Skill 目录复制数量溢出"))?;
        if self.directories > MAX_SKILL_DIRECTORIES {
            return Err(anyhow!(
                "Skill 目录复制数量超过限制（最多 {} 个）: {}",
                MAX_SKILL_DIRECTORIES,
                path.display()
            ));
        }
        Ok(())
    }

    fn reserve(&mut self, path: &Path, bytes: u64) -> Result<()> {
        self.files = self
            .files
            .checked_add(1)
            .ok_or_else(|| anyhow!("Skill 文件数量溢出"))?;
        if self.files > MAX_SKILL_FILES {
            return Err(anyhow!(
                "Skill 文件数量超过限制（最多 {} 个）: {}",
                MAX_SKILL_FILES,
                path.display()
            ));
        }
        if bytes > MAX_SKILL_SINGLE_FILE_BYTES {
            return Err(anyhow!(
                "Skill 单文件超过限制（最多 {} MiB）: {}",
                MAX_SKILL_SINGLE_FILE_BYTES / (1024 * 1024),
                path.display()
            ));
        }
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| anyhow!("Skill 解压总大小溢出"))?;
        if self.bytes > MAX_SKILL_TOTAL_BYTES {
            return Err(anyhow!(
                "Skill 解压总大小超过限制（最多 {} MiB）",
                MAX_SKILL_TOTAL_BYTES / (1024 * 1024)
            ));
        }
        Ok(())
    }
}

// ========== 数据结构 ==========

/// Skill 同步方式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SyncMethod {
    /// 自动选择：优先 symlink，失败时回退到 copy
    #[default]
    Auto,
    /// 符号链接（推荐，节省磁盘空间）
    Symlink,
    /// 文件复制（兼容模式）
    Copy,
}

/// Skill 存储位置（SSOT 目录选择）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SkillStorageLocation {
    /// CC Switch 管理目录 (~/.cc-switch/skills/)
    #[default]
    CcSwitch,
    /// Agent Skills 统一标准目录 (~/.agents/skills/)
    Unified,
}

/// 可发现的技能（来自仓库）
/// A local Skill folder the scan left out because its content could not be
/// read or verified. Only the folder name and a fixed reason are exposed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SkippedSkillDir {
    pub directory: String,
    /// Scan labels the folder was found under (e.g. "codex", "agents").
    pub found_in: Vec<String>,
    pub reason: String,
}

/// Result of an unmanaged-Skill scan, including the folders that were skipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnmanagedSkillScan {
    pub skills: Vec<UnmanagedSkill>,
    pub skipped: Vec<SkippedSkillDir>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverableSkill {
    /// 唯一标识: "owner/name:directory"
    pub key: String,
    /// 显示名称 (从 SKILL.md 解析)
    pub name: String,
    /// 技能描述
    pub description: String,
    /// 目录名称 (安装路径的最后一段)
    pub directory: String,
    /// GitHub README URL
    #[serde(rename = "readmeUrl")]
    pub readme_url: Option<String>,
    /// 仓库所有者
    #[serde(rename = "repoOwner")]
    pub repo_owner: String,
    /// 仓库名称
    #[serde(rename = "repoName")]
    pub repo_name: String,
    /// 分支名称
    #[serde(rename = "repoBranch")]
    pub repo_branch: String,
}

/// 技能对象（兼容旧 API，内部使用 DiscoverableSkill）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    /// 唯一标识: "owner/name:directory" 或 "local:directory"
    pub key: String,
    /// 显示名称 (从 SKILL.md 解析)
    pub name: String,
    /// 技能描述
    pub description: String,
    /// 目录名称 (安装路径的最后一段)
    pub directory: String,
    /// GitHub README URL
    #[serde(rename = "readmeUrl")]
    pub readme_url: Option<String>,
    /// 是否已安装
    pub installed: bool,
    /// 仓库所有者
    #[serde(rename = "repoOwner")]
    pub repo_owner: Option<String>,
    /// 仓库名称
    #[serde(rename = "repoName")]
    pub repo_name: Option<String>,
    /// 分支名称
    #[serde(rename = "repoBranch")]
    pub repo_branch: Option<String>,
}

/// 仓库配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRepo {
    /// GitHub 用户/组织名
    pub owner: String,
    /// 仓库名称
    pub name: String,
    /// 分支 (默认 "main")
    pub branch: String,
    /// 是否启用
    pub enabled: bool,
}

/// 技能安装状态（旧版兼容）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillState {
    /// 是否已安装
    pub installed: bool,
    /// 安装时间
    #[serde(rename = "installedAt")]
    pub installed_at: DateTime<Utc>,
}

/// 持久化存储结构（仓库配置）
///
/// 默认不带任何技能仓库：仓库只来自用户自己的添加。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillStore {
    /// directory -> 安装状态（旧版兼容，新版不使用）
    pub skills: HashMap<String, SkillState>,
    /// 仓库列表
    pub repos: Vec<SkillRepo>,
}

/// Skill 卸载结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillUninstallResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
}

/// Skill 更新检测结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillUpdateInfo {
    /// Skill ID
    pub id: String,
    /// Skill 名称
    pub name: String,
    /// 当前本地哈希
    pub current_hash: Option<String>,
    /// 远程最新哈希
    pub remote_hash: String,
}

/// Skill 存储位置迁移结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationResult {
    pub migrated_count: usize,
    pub skipped_count: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillBackupEntry {
    pub backup_id: String,
    pub backup_path: String,
    pub created_at: i64,
    pub skill: InstalledSkill,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SkillBackupMetadata {
    skill: InstalledSkill,
    backup_created_at: i64,
    source_path: String,
}

const SKILL_BACKUP_RETAIN_COUNT: usize = 20;

/// 技能元数据 (从 SKILL.md 解析)
#[derive(Debug, Clone, Deserialize)]
pub struct SkillMetadata {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// 导入已有 Skill 时，前端显式提交的启用应用选择
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSkillSelection {
    pub directory: String,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub content_hash: Option<String>,
    #[serde(default)]
    pub apps: SkillApps,
}

#[derive(Debug, Clone, Deserialize)]
struct LegacySkillMigrationRow {
    directory: String,
    app_type: String,
}

// ========== ~/.agents/ lock 文件解析 ==========

/// `~/.agents/.skill-lock.json` 文件结构
#[derive(Deserialize)]
struct AgentsLockFile {
    skills: HashMap<String, AgentsLockSkill>,
}

/// lock 文件中单个 skill 的信息
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentsLockSkill {
    source: Option<String>,
    source_type: Option<String>,
    source_url: Option<String>,
    skill_path: Option<String>,
    branch: Option<String>,
    source_branch: Option<String>,
}

#[derive(Debug, Clone)]
struct LockRepoInfo {
    owner: String,
    repo: String,
    skill_path: Option<String>,
    branch: Option<String>,
}

fn normalize_optional_branch(branch: Option<String>) -> Option<String> {
    branch.and_then(|b| {
        let trimmed = b.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_branch_from_source_url(source_url: Option<&str>) -> Option<String> {
    let source_url = source_url?;
    let source_url = source_url.trim();
    if source_url.is_empty() {
        return None;
    }

    // 支持 https://github.com/owner/repo/tree/<branch>/...
    if let Some((_, after_tree)) = source_url.split_once("/tree/") {
        let branch = after_tree
            .split('/')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some(branch.to_string());
    }

    // 支持 URL fragment: ...git#branch
    if let Some((_, fragment)) = source_url.split_once('#') {
        let branch = fragment
            .split('&')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some(branch.to_string());
    }

    // 支持 query: ...?branch=xxx / ?ref=xxx
    if let Some((_, query)) = source_url.split_once('?') {
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if matches!(key, "branch" | "ref") {
                let branch = value.trim();
                if !branch.is_empty() {
                    return Some(branch.to_string());
                }
            }
        }
    }

    None
}

/// 获取 `~/.agents/skills/` 目录（存在时返回）。
///
/// 路径检查失败必须向上传播，不能把“不安全/不可读”降级成“目录不存在”。
fn get_agents_skills_dir() -> Result<Option<PathBuf>> {
    let dir = crate::config::get_home_dir().join(".agents").join("skills");
    SkillService::resolve_scan_root(&dir)
}

/// 解析 `~/.agents/.skill-lock.json`，返回 skill_name -> 仓库信息
fn parse_agents_lock() -> HashMap<String, LockRepoInfo> {
    let path = crate::config::get_home_dir()
        .join(".agents")
        .join(".skill-lock.json");
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                log::debug!("未找到 agents lock 文件: {}", path.display());
            } else {
                log::warn!("读取 agents lock 文件失败 ({}): {}", path.display(), e);
            }
            return HashMap::new();
        }
    };
    let lock: AgentsLockFile = match serde_json::from_str(&content) {
        Ok(l) => l,
        Err(e) => {
            log::warn!("解析 agents lock 文件失败 ({}): {}", path.display(), e);
            return HashMap::new();
        }
    };
    let parsed: HashMap<String, LockRepoInfo> = lock
        .skills
        .into_iter()
        .filter_map(|(name, skill)| {
            let source = skill.source?;
            if skill.source_type.as_deref() != Some("github") {
                return None;
            }
            let (owner, repo) = source.split_once('/')?;
            let branch = normalize_optional_branch(skill.branch)
                .or_else(|| normalize_optional_branch(skill.source_branch))
                .or_else(|| parse_branch_from_source_url(skill.source_url.as_deref()));
            Some((
                name,
                LockRepoInfo {
                    owner: owner.to_string(),
                    repo: repo.to_string(),
                    skill_path: skill.skill_path,
                    branch,
                },
            ))
        })
        .collect();
    log::info!(
        "agents lock 文件解析完成，共识别 {} 个 github skill",
        parsed.len()
    );
    parsed
}

// ========== SkillService ==========

pub struct SkillService;

struct PreparedZipSkill {
    source: PathBuf,
    install_name: String,
    name: String,
    description: Option<String>,
}

impl Default for SkillService {
    fn default() -> Self {
        Self::new()
    }
}

impl SkillService {
    pub fn new() -> Self {
        Self
    }

    fn resolve_exact_update_source(root: &Path, doc_path: &str) -> Result<PathBuf> {
        let relative = Self::sanitize_skill_source_path(doc_path)
            .ok_or_else(|| anyhow!("Invalid Skill source document: {doc_path}"))?;
        let manifest = root.join(relative);
        if manifest.file_name().and_then(|name| name.to_str()) != Some("SKILL.md")
            || !Self::normal_file_exists(&manifest)?
        {
            return Err(anyhow!("Skill source document not found: {doc_path}"));
        }
        Ok(manifest
            .parent()
            .expect("manifest is joined to repository root")
            .to_path_buf())
    }

    fn select_update_source<'a>(
        directory: &str,
        stored_url: Option<&str>,
        repo: &SkillRepo,
        remote: &'a [DiscoverableSkill],
    ) -> Result<&'a DiscoverableSkill> {
        let original = match stored_url {
            Some(url) => {
                // Strip the whole persisted branch, including slashes, not just its first segment.
                let base = format!("https://github.com/{}/{}/", repo.owner, repo.name);
                let tail = url
                    .strip_prefix(&base)
                    .and_then(|tail| {
                        tail.strip_prefix("blob/")
                            .or_else(|| tail.strip_prefix("tree/"))
                    })
                    .and_then(|tail| tail.strip_prefix(&format!("{}/", repo.branch)))
                    .ok_or_else(|| anyhow!("Cannot establish original Skill source: {url}"))?;
                Some(if tail == "SKILL.md" || tail.ends_with("/SKILL.md") {
                    tail.to_owned()
                } else {
                    format!("{}/SKILL.md", tail.trim_end_matches('/'))
                })
            }
            None => None,
        };
        let matches: Vec<_> = remote
            .iter()
            .filter(|candidate| {
                if let Some(path) = &original {
                    candidate
                        .readme_url
                        .as_deref()
                        .and_then(|url| Self::extract_doc_path_from_url(url, &repo.branch))
                        .as_deref()
                        == Some(path.as_str())
                } else {
                    candidate
                        .directory
                        .rsplit('/')
                        .next()
                        .unwrap_or("")
                        .eq_ignore_ascii_case(directory)
                }
            })
            .collect();
        match matches.as_slice() {
            [found] => Ok(*found),
            [] => Err(anyhow!(
                "Original Skill source not found: {}",
                original.as_deref().unwrap_or(directory)
            )),
            _ => Err(anyhow!(
                "Ambiguous Skill source: {}",
                original.as_deref().unwrap_or(directory)
            )),
        }
    }

    /// 构建 Skill 文档 URL（指向仓库中的 SKILL.md 文件）
    fn build_skill_doc_url(owner: &str, repo: &str, branch: &str, doc_path: &str) -> String {
        format!("https://github.com/{owner}/{repo}/blob/{branch}/{doc_path}")
    }

    /// 从旧 readme_url 中提取仓库内文档路径，兼容 `blob`/`tree` 两种格式
    fn extract_doc_path_from_url(url: &str, branch: &str) -> Option<String> {
        let marker = if url.contains("/blob/") {
            "/blob/"
        } else if url.contains("/tree/") {
            "/tree/"
        } else {
            return None;
        };

        let (_, tail) = url.split_once(marker)?;
        let path = tail.strip_prefix(&format!("{branch}/"))?;
        if path.is_empty() {
            return None;
        }
        Some(path.to_string())
    }

    // ========== 路径管理 ==========

    /// 获取 SSOT 目录（根据设置返回 ~/.cc-switch/skills/ 或 ~/.agents/skills/）
    pub fn get_ssot_dir() -> Result<PathBuf> {
        let dir = Self::ssot_path();
        Self::ensure_normal_directory(&dir)?;
        Ok(dir)
    }

    fn ssot_path() -> PathBuf {
        match crate::settings::get_skill_storage_location() {
            SkillStorageLocation::CcSwitch => get_app_config_dir().join("skills"),
            SkillStorageLocation::Unified => {
                crate::config::get_home_dir().join(".agents").join("skills")
            }
        }
    }

    /// 获取 Skill 卸载备份目录（~/.cc-switch/skill-backups/）
    fn get_backup_dir() -> Result<PathBuf> {
        let dir = get_app_config_dir().join("skill-backups");
        Self::ensure_normal_directory(&dir)?;
        Ok(dir)
    }

    /// 获取应用的 skills 目录
    pub fn get_app_skills_dir(app: &AppType) -> Result<PathBuf> {
        // 目录覆盖：优先使用用户在 settings.json 中配置的 override 目录
        match app {
            AppType::Claude => {
                if let Some(custom) = crate::settings::get_claude_override_dir() {
                    return Ok(custom.join("skills"));
                }
            }
            AppType::ClaudeDesktop => {}
            AppType::Codex => {
                if let Some(custom) = crate::settings::get_codex_override_dir() {
                    return Ok(custom.join("skills"));
                }
            }
            AppType::Gemini => {
                if let Some(custom) = crate::settings::get_gemini_override_dir() {
                    return Ok(custom.join("skills"));
                }
            }
            AppType::GrokBuild => {
                if let Some(custom) = crate::settings::get_grok_override_dir() {
                    return Ok(custom.join("skills"));
                }
            }
            AppType::OpenCode => {
                if let Some(custom) = crate::settings::get_opencode_override_dir() {
                    return Ok(custom.join("skills"));
                }
            }
            AppType::OpenClaw | AppType::Hermes => {
                if let Some(custom) = crate::settings::get_override_dir(app) {
                    return Ok(custom.join("skills"));
                }
            }
            AppType::Pi => {
                return Ok(crate::pi_config::get_pi_agent_dir()?.join("skills"));
            }
            AppType::Omp => {
                return Ok(crate::omp_config::get_omp_agent_dir()?.join("skills"));
            }
            AppType::Agy => {
                return Ok(crate::agy_config::customizations_dir().join("skills"));
            }
            AppType::Mcode
            | AppType::Kimi
            | AppType::Dsh
            | AppType::Copilot
            | AppType::WorkBuddy
            | AppType::Codebuddy => {}
        }

        // 默认路径：回退到用户主目录下的标准位置。
        // 必须走 get_home_dir()（可被 CC_SWITCH_TEST_HOME 覆盖）：Windows 上 dirs::home_dir()
        // 走 Known Folder API，测试无法隔离真实用户目录。
        let home = crate::config::get_home_dir();

        Ok(match app {
            AppType::Claude => home.join(".claude").join("skills"),
            AppType::ClaudeDesktop => home.join(".claude-desktop").join("skills"),
            AppType::Codex => home.join(".codex").join("skills"),
            AppType::Gemini => home.join(".gemini").join("skills"),
            AppType::GrokBuild => home.join(".grok").join("skills"),
            AppType::OpenCode => home.join(".config").join("opencode").join("skills"),
            AppType::OpenClaw => home.join(".openclaw").join("skills"),
            AppType::Hermes => crate::hermes_config::get_hermes_dir().join("skills"),
            AppType::Pi => crate::pi_config::get_pi_agent_dir()?.join("skills"),
            AppType::Omp => crate::omp_config::get_omp_agent_dir()?.join("skills"),
            AppType::Agy => crate::agy_config::customizations_dir().join("skills"),
            AppType::Mcode => crate::mcode_config::data_dir().join("skills"),
            AppType::Kimi => crate::kimi_config::data_dir().join("skills"),
            AppType::Dsh => crate::dsh_config::data_dir().join("skills"),
            AppType::Copilot => crate::copilot_config::skills_dir(),
            AppType::WorkBuddy => crate::workbuddy_config::data_dir().join("skills"),
            AppType::Codebuddy => crate::codebuddy_config::data_dir().join("skills"),
        })
    }

    // ========== 统一管理方法 ==========

    /// 获取所有已安装的 Skills
    pub fn get_all_installed(db: &Arc<Database>) -> Result<Vec<InstalledSkill>> {
        let skills = db.get_all_installed_skills()?;
        Ok(skills.into_values().collect())
    }

    /// 安装 Skill
    ///
    /// 流程：
    /// 1. 下载到 SSOT 目录
    /// 2. 保存到数据库
    /// 3. 同步到启用的应用目录
    pub async fn install(
        &self,
        db: &Arc<Database>,
        skill: &DiscoverableSkill,
        current_app: &AppType,
    ) -> Result<InstalledSkill> {
        let _guard = lock_skill_mutation()?;
        let ssot_dir = Self::get_ssot_dir()?;

        // 允许多级目录（如 a/b/c），但必须是安全的相对路径。
        let source_rel = Self::sanitize_skill_source_path(&skill.directory).ok_or_else(|| {
            anyhow!(format_skill_error(
                "INVALID_SKILL_DIRECTORY",
                &[("directory", &skill.directory)],
                Some("checkZipContent"),
            ))
        })?;
        // 安装目录名始终使用最后一段，避免在 SSOT 中创建多级目录。
        let install_name = source_rel
            .file_name()
            .and_then(|name| Self::sanitize_install_name(&name.to_string_lossy()))
            .ok_or_else(|| {
                anyhow!(format_skill_error(
                    "INVALID_SKILL_DIRECTORY",
                    &[("directory", &skill.directory)],
                    Some("checkZipContent"),
                ))
            })?;

        // 检查数据库中是否已有同名 directory 的 skill（来自其他仓库）
        let existing_skills = db.get_all_installed_skills()?;
        for existing in existing_skills.values() {
            if existing.directory.eq_ignore_ascii_case(&install_name) {
                // 检查是否来自同一仓库
                let same_repo = existing.repo_owner.as_deref() == Some(&skill.repo_owner)
                    && existing.repo_name.as_deref() == Some(&skill.repo_name);
                if same_repo {
                    // 同一仓库的同名 skill，返回现有记录（可能需要更新启用状态）
                    let mut updated = existing.clone();
                    updated.apps.set_enabled_for(current_app, true);
                    db.save_skill(&updated)?;
                    Self::sync_managed_to_app_dir(&updated.directory, current_app)?;
                    log::info!(
                        "Skill {} 已存在，更新 {:?} 启用状态",
                        updated.name,
                        current_app
                    );
                    return Ok(updated);
                } else {
                    // 不同仓库的同名 skill，报错
                    return Err(anyhow!(format_skill_error(
                        "SKILL_DIRECTORY_CONFLICT",
                        &[
                            ("directory", &install_name),
                            (
                                "existing_repo",
                                &format!(
                                    "{}/{}",
                                    existing.repo_owner.as_deref().unwrap_or("unknown"),
                                    existing.repo_name.as_deref().unwrap_or("unknown")
                                )
                            ),
                            (
                                "new_repo",
                                &format!("{}/{}", skill.repo_owner, skill.repo_name)
                            ),
                        ],
                        Some("uninstallFirst"),
                    )));
                }
            }
        }

        let dest = ssot_dir.join(&install_name);

        // 数据库中没有同名记录时，SSOT 中已有目录只能视为未管理内容，
        // 不得被远程安装流程静默接管或覆盖。
        match fs::symlink_metadata(&dest) {
            Ok(_) => {
                return Err(anyhow!(
                    "Skill 目标目录已存在但没有对应数据库记录，拒绝接管: {}",
                    dest.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 Skill 目标目录失败: {}", dest.display()))
            }
        }

        let repo_branch = {
            let repo = SkillRepo {
                owner: skill.repo_owner.clone(),
                name: skill.repo_name.clone(),
                branch: skill.repo_branch.clone(),
                enabled: true,
            };

            // 下载仓库
            let (temp_dir, used_branch) = self.download_repo_bounded(&repo).await?;
            let repo_branch = used_branch;

            // 复制到 SSOT
            let source = match Self::resolve_skill_source_dir_checked(&temp_dir, &skill.directory) {
                Ok(Some(source)) => source,
                Ok(None) => {
                    let missing = temp_dir.join(&source_rel).display().to_string();
                    let cleanup_error = Self::remove_path(&temp_dir).err();
                    return Err(anyhow!(
                        "{} (temp_cleanup={cleanup_error:?})",
                        format_skill_error(
                            "SKILL_DIR_NOT_FOUND",
                            &[("path", &missing)],
                            Some("checkRepoUrl"),
                        )
                    ));
                }
                Err(error) => {
                    let cleanup_error = Self::remove_path(&temp_dir).err();
                    return Err(anyhow!(
                        "解析远程 Skill 源目录失败（temp_cleanup={cleanup_error:?}）: {error:#}"
                    ));
                }
            };

            let canonical_temp = temp_dir.canonicalize().unwrap_or_else(|_| temp_dir.clone());
            let canonical_source = source.canonicalize().map_err(|_| {
                anyhow!(format_skill_error(
                    "SKILL_DIR_NOT_FOUND",
                    &[("path", &source.display().to_string())],
                    Some("checkRepoUrl"),
                ))
            })?;
            if !canonical_source.starts_with(&canonical_temp) || !canonical_source.is_dir() {
                let _ = Self::remove_path(&temp_dir);
                return Err(anyhow!(format_skill_error(
                    "INVALID_SKILL_DIRECTORY",
                    &[("directory", &skill.directory)],
                    Some("checkZipContent"),
                )));
            }

            let (staged, staging_root) =
                match Self::stage_directory_copy(&canonical_source, &ssot_dir, &install_name) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = Self::remove_path(&temp_dir);
                        return Err(error);
                    }
                };
            let commit_result = Self::commit_new_directory(&staged, &dest);
            let _ = Self::remove_path(&staging_root);
            let _ = Self::remove_path(&temp_dir);
            commit_result?;

            // 使用实际下载成功的分支，避免 readme_url / repo_branch 与真实分支不一致。
            if repo_branch != skill.repo_branch {
                log::info!(
                    "Skill {}/{} 分支自动回退: {} -> {}",
                    skill.repo_owner,
                    skill.repo_name,
                    skill.repo_branch,
                    repo_branch
                );
            }
            repo_branch
        };

        let doc_path = skill
            .readme_url
            .as_deref()
            .and_then(|url| Self::extract_doc_path_from_url(url, &skill.repo_branch))
            .map(|path| {
                if path.ends_with("/SKILL.md") || path == "SKILL.md" {
                    path
                } else {
                    format!("{}/SKILL.md", path.trim_end_matches('/'))
                }
            })
            .unwrap_or_else(|| format!("{}/SKILL.md", skill.directory.trim_end_matches('/')));

        let readme_url = Some(Self::build_skill_doc_url(
            &skill.repo_owner,
            &skill.repo_name,
            &repo_branch,
            &doc_path,
        ));

        // 创建 InstalledSkill 记录
        // 计算内容哈希；失败时回滚 SSOT，不能用 None 掩盖目录损坏或越界。
        let content_hash = match Self::compute_dir_hash(&dest) {
            Ok(hash) => Some(hash),
            Err(error) => {
                let cleanup_error = Self::remove_path(&dest).err();
                return Err(anyhow!(
                    "安装 Skill 后计算内容哈希失败，已尝试清理 SSOT（cleanup={cleanup_error:?}）: {error}"
                ));
            }
        };

        let installed_skill = InstalledSkill {
            id: skill.key.clone(),
            name: skill.name.clone(),
            description: if skill.description.is_empty() {
                None
            } else {
                Some(skill.description.clone())
            },
            directory: install_name.clone(),
            repo_owner: Some(skill.repo_owner.clone()),
            repo_name: Some(skill.repo_name.clone()),
            repo_branch: Some(repo_branch),
            readme_url,
            apps: SkillApps::only(current_app),
            installed_at: chrono::Utc::now().timestamp(),
            content_hash,
            updated_at: 0,
        };

        // 先保存数据库；任一步失败都撤销本次新目录，避免 SSOT/DB 分裂。
        if let Err(error) = db.save_skill(&installed_skill) {
            let _ = Self::remove_path(&dest);
            return Err(error.into());
        }

        // 同步到当前应用目录；失败时尽力回滚数据库、SSOT 和当前应用投影。
        if let Err(error) = Self::sync_to_app_dir_internal(&install_name, current_app) {
            let db_error = db.delete_skill(&installed_skill.id).err();
            let ssot_error = Self::remove_path(&dest).err();
            let app_error = Self::remove_from_app_locked(&install_name, current_app).err();
            return Err(anyhow!(
                "Skill 同步失败，已回滚安装（db={:?}, ssot={:?}, app={:?}）: {}",
                db_error,
                ssot_error,
                app_error,
                error
            ));
        }

        log::info!(
            "Skill {} 安装成功，已启用 {:?}",
            installed_skill.name,
            current_app
        );

        Ok(installed_skill)
    }

    /// 卸载 Skill
    ///
    /// 流程：
    /// 1. 从所有应用目录删除
    /// 2. 从 SSOT 删除
    /// 3. 从数据库删除
    pub fn uninstall(db: &Arc<Database>, id: &str) -> Result<SkillUninstallResult> {
        let _guard = lock_skill_mutation()?;
        // 获取 skill 信息
        let skill = db
            .get_installed_skill(id)?
            .ok_or_else(|| anyhow!("Skill not found: {id}"))?;
        Self::validate_managed_skill_directory(&skill.directory)?;

        // 先验证 SSOT 目标，再触碰任何应用投影。否则一个恶意 symlink/junction
        // 会导致应用投影已经删除、但 SSOT 校验才失败，形成半完成卸载。
        let ssot_dir = Self::get_ssot_dir()?;
        let skill_path = ssot_dir.join(&skill.directory);
        let ssot_present = match fs::symlink_metadata(&skill_path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink()
                    || Self::has_reparse_point(&metadata)
                    || !metadata.is_dir()
                {
                    return Err(anyhow!(
                        "SSOT Skill 不是普通目录，拒绝卸载以避免路径逃逸: {}",
                        skill_path.display()
                    ));
                }
                Self::validate_normal_directory_tree(&skill_path)?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 SSOT Skill 失败: {}", skill_path.display()))
            }
        };

        let backup_path = Self::create_uninstall_backup(&skill)?;
        let backup_path_string = backup_path
            .as_ref()
            .map(|path| path.to_string_lossy().to_string());

        // 从所有应用目录删除；不能吞掉错误，否则会出现数据库已删除但应用仍在使用旧文件。
        let mut removed_apps = Vec::new();
        for app in AppType::all() {
            if let Err(error) = Self::remove_from_app_locked(&skill.directory, &app) {
                // 当前 app 也纳入恢复尝试：remove_dir_all 可能已经部分完成。
                removed_apps.push(app.clone());
                let rollback_errors = Self::restore_removed_app_projections(&skill, &removed_apps);
                return Err(anyhow!(
                    "从 {:?} 删除 Skill {} 失败，已尝试恢复应用投影（rollback={:?}）: {}",
                    app,
                    skill.directory,
                    rollback_errors,
                    error
                ));
            }
            removed_apps.push(app);
        }

        // Recursive deletion may fail after removing children. Recover the source
        // from the independent backup before attempting any application projection.
        if ssot_present {
            Self::remove_ssot_with_recovery(
                &skill,
                &skill_path,
                backup_path.as_deref(),
                &removed_apps,
                Self::remove_path,
            )?;
        }

        // 数据库删除失败时必须恢复 SSOT 和应用投影；否则 DB 仍声明已安装，
        // 但文件已经消失。备份是卸载前创建的独立恢复源，不依赖已删除的 SSOT。
        if let Err(error) = db.delete_skill(id) {
            let rollback_errors =
                Self::recover_uninstall(&skill, &skill_path, backup_path.as_deref(), &removed_apps);
            return Err(anyhow!(
                "删除 Skill 数据库记录失败，已尝试恢复文件和应用投影（rollback={:?}）: {}",
                rollback_errors,
                error
            ));
        }

        log::info!(
            "Skill {} 卸载成功{}",
            skill.name,
            backup_path_string
                .as_deref()
                .map(|path| format!(", backup: {path}"))
                .unwrap_or_default()
        );

        Ok(SkillUninstallResult {
            backup_path: backup_path_string,
        })
    }

    // ========== 更新检测 ==========

    /// 计算目录内容的 SHA-256 哈希
    ///
    /// 递归遍历目录下所有非隐藏普通文件，按相对路径字典序排列，
    /// 将 "相对路径\0内容\0" 逐文件 feed 给同一个 hasher。读取过程使用
    /// 流式缓冲和统一资源预算，避免通过超大文件或符号链接耗尽内存/绕过目录边界。
    pub fn compute_dir_hash(dir: &Path) -> Result<String> {
        Self::hash_skill_tree(dir, false)
    }

    // Imports compare exactly what copy_dir_recursive copies, including hidden files.
    fn compute_import_hash(dir: &Path) -> Result<String> {
        Self::hash_skill_tree(dir, true)
    }

    fn hash_skill_tree(dir: &Path, include_hidden: bool) -> Result<String> {
        use sha2::{Digest, Sha256};

        let mut files: Vec<PathBuf> = Vec::new();
        let mut budget = HashBudget::default();
        Self::collect_files_for_hash(dir, &mut files, &mut budget, 0, include_hidden)?;
        files.sort();

        let mut hasher = Sha256::new();
        let mut buffer = [0u8; HASH_READ_BUFFER_BYTES];
        for file_path in &files {
            let relative = file_path.strip_prefix(dir).unwrap_or(file_path);
            let rel_str = relative.to_string_lossy().replace('\\', "/");
            hasher.update(rel_str.as_bytes());
            hasher.update(b"\0");

            let metadata = fs::symlink_metadata(file_path)
                .with_context(|| format!("读取文件失败: {}", file_path.display()))?;
            if metadata.file_type().is_symlink()
                || Self::has_reparse_point(&metadata)
                || !metadata.is_file()
            {
                return Err(anyhow!(
                    "Skill 哈希源在读取时变为非普通文件: {}",
                    file_path.display()
                ));
            }
            if include_hidden {
                hasher.update(metadata.len().to_le_bytes());
            }
            let mut file = fs::File::open(file_path)
                .with_context(|| format!("读取文件失败: {}", file_path.display()))?;
            let mut file_bytes = 0u64;
            loop {
                let read = file
                    .read(&mut buffer)
                    .with_context(|| format!("读取文件失败: {}", file_path.display()))?;
                if read == 0 {
                    break;
                }
                budget.add_bytes(file_path, &mut file_bytes, read)?;
                hasher.update(&buffer[..read]);
            }
            hasher.update(b"\0");
        }

        Ok(format!("{:x}", hasher.finalize()))
    }

    /// 判断条目名是否是解释器生成物，而不是 Skill 内容。
    ///
    /// 用户在投影目录里跑一次 Skill 自带的 Python 脚本，就会生成
    /// `__pycache__/` 与 `*.pyc`（Python 2 遗留名 `*.pyo`）。这两个名字
    /// 都不以 `.` 开头，上面的隐藏文件规则盖不住，于是被计入哈希，导致：
    /// 导入时被判「内容不同，未覆盖已有文件」；同一 Skill 的两份副本因
    /// 哈希不同不再合并而重复出现；扫描与导入之间报「已变化」。
    ///
    /// 两个哈希入口（`compute_dir_hash` / `compute_import_hash`）必须对
    /// 它们一致地视而不见，否则比较两侧永远不相等。
    fn is_interpreter_artifact(name: &str) -> bool {
        name == "__pycache__" || name.ends_with(".pyc") || name.ends_with(".pyo")
    }

    /// 递归收集目录下所有非隐藏普通文件，并拒绝符号链接和特殊文件。
    fn collect_files_for_hash(
        current: &Path,
        files: &mut Vec<PathBuf>,
        budget: &mut HashBudget,
        depth: usize,
        include_hidden: bool,
    ) -> Result<()> {
        let current_metadata = fs::symlink_metadata(current)
            .with_context(|| format!("读取目录失败: {}", current.display()))?;
        if current_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&current_metadata)
            || !current_metadata.is_dir()
        {
            return Err(anyhow!("Skill 哈希源不是普通目录: {}", current.display()));
        }
        budget.reserve_directory(current, depth)?;

        let entries = fs::read_dir(current)
            .with_context(|| format!("读取目录失败: {}", current.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("读取 Skill 条目失败: {}", path.display()))?;
            if metadata.file_type().is_symlink() || Self::has_reparse_point(&metadata) {
                return Err(anyhow!(
                    "Skill 哈希源包含符号链接或 junction: {}",
                    path.display()
                ));
            }
            // 解释器产物先按原规则校验完链接/重解析点再跳过，保持既有的
            // 「Skill 目录内不得含链接」约束不变，只是不把它们计入哈希。
            if Self::is_interpreter_artifact(&name) {
                continue;
            }
            if metadata.is_dir() {
                Self::collect_files_for_hash(&path, files, budget, depth + 1, include_hidden)?;
            } else if metadata.is_file() {
                budget.reserve_file(&path, metadata.len())?;
                files.push(path);
            } else {
                return Err(anyhow!(
                    "Skill 哈希源包含不支持的文件类型: {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    /// 检查所有已安装 Skill 的更新
    ///
    /// 仅检查有 repo_owner 的 Skill（本地 Skill 跳过），
    /// 按仓库分组下载，避免重复下载同一仓库。
    pub async fn check_updates(&self, db: &Arc<Database>) -> Result<Vec<SkillUpdateInfo>> {
        let _guard = lock_skill_mutation()?;
        let skills = db.get_all_installed_skills()?;
        let mut updates = Vec::new();

        // 按 (owner, name, branch) 分组
        let mut repo_groups: HashMap<(String, String, String), Vec<InstalledSkill>> =
            HashMap::new();

        for skill in skills.into_values() {
            if Self::validate_managed_skill_directory(&skill.directory).is_err() {
                log::warn!("跳过目录字段非法的 Skill 更新检查: {}", skill.id);
                continue;
            }
            let (owner, name, branch) =
                match (&skill.repo_owner, &skill.repo_name, &skill.repo_branch) {
                    (Some(o), Some(n), Some(b)) => (o.clone(), n.clone(), b.clone()),
                    (Some(o), Some(n), None) => (o.clone(), n.clone(), "main".to_string()),
                    _ => continue,
                };
            repo_groups
                .entry((owner, name, branch))
                .or_default()
                .push(skill);
        }

        let ssot_dir = Self::get_ssot_dir()?;

        for ((owner, name, branch), group_skills) in &repo_groups {
            let repo = SkillRepo {
                owner: owner.clone(),
                name: name.clone(),
                branch: branch.clone(),
                enabled: true,
            };

            // 下载仓库 ZIP
            let (temp_dir, _used_branch) = match self.download_repo_bounded(&repo).await {
                Ok(result) => result,
                Err(e) => {
                    log::warn!("检查更新时下载 {}/{} 失败: {e}", owner, name);
                    continue;
                }
            };

            // 扫描仓库中的所有 Skill 目录
            let mut remote_skills: Vec<DiscoverableSkill> = Vec::new();
            if let Err(error) =
                self.scan_dir_recursive(&temp_dir, &temp_dir, &repo, &mut remote_skills)
            {
                log::warn!("扫描远程仓库 {}/{} 失败: {error:#}", owner, name);
                let _ = Self::remove_path(&temp_dir);
                continue;
            }

            for skill in group_skills {
                // Checking and applying updates must agree on source identity.
                let remote_skill_dir = match (|| -> Result<PathBuf> {
                    let remote = Self::select_update_source(
                        &skill.directory,
                        skill.readme_url.as_deref(),
                        &repo,
                        &remote_skills,
                    )?;
                    let doc_path = remote
                        .readme_url
                        .as_deref()
                        .and_then(|url| Self::extract_doc_path_from_url(url, &repo.branch))
                        .ok_or_else(|| anyhow!("Missing scanned Skill source document"))?;
                    Self::resolve_exact_update_source(&temp_dir, &doc_path)
                })() {
                    Ok(path) => path,
                    Err(error) => {
                        log::warn!("拒绝来源不明确的 Skill 更新检查 {}: {error:#}", skill.id);
                        continue;
                    }
                };

                let remote_hash = match Self::compute_dir_hash(&remote_skill_dir) {
                    Ok(h) => h,
                    Err(e) => {
                        log::warn!("计算远程哈希失败 {}: {e}", skill.id);
                        continue;
                    }
                };

                // 本地哈希：优先数据库，否则实时计算
                let local_hash = match &skill.content_hash {
                    Some(h) => Some(h.clone()),
                    None => {
                        let local_dir = ssot_dir.join(&skill.directory);
                        if Self::normal_directory_exists(&local_dir)? {
                            match Self::compute_dir_hash(&local_dir) {
                                Ok(h) => {
                                    let _ = db.update_skill_hash(&skill.id, &h, 0);
                                    Some(h)
                                }
                                Err(_) => None,
                            }
                        } else {
                            None
                        }
                    }
                };

                if local_hash.as_deref() != Some(&remote_hash) {
                    updates.push(SkillUpdateInfo {
                        id: skill.id.clone(),
                        name: skill.name.clone(),
                        current_hash: local_hash,
                        remote_hash,
                    });
                }
            }

            let _ = Self::remove_path(&temp_dir);
        }

        Ok(updates)
    }

    /// 更新单个 Skill（重新下载并替换本地文件）
    pub async fn update_skill(&self, db: &Arc<Database>, skill_id: &str) -> Result<InstalledSkill> {
        let _guard = lock_skill_mutation()?;
        let skill = db
            .get_installed_skill(skill_id)?
            .ok_or_else(|| anyhow!("Skill not found: {skill_id}"))?;
        Self::validate_managed_skill_directory(&skill.directory)?;

        let (owner, name, branch) = match (&skill.repo_owner, &skill.repo_name) {
            (Some(o), Some(n)) => (
                o.clone(),
                n.clone(),
                skill
                    .repo_branch
                    .clone()
                    .unwrap_or_else(|| "main".to_string()),
            ),
            _ => return Err(anyhow!("Cannot update local skill: {skill_id}")),
        };

        let repo = SkillRepo {
            owner: owner.clone(),
            name: name.clone(),
            branch: branch.clone(),
            enabled: true,
        };

        let ssot_dir = Self::get_ssot_dir()?;

        // 下载仓库
        let (temp_dir, used_branch) = self.download_repo_bounded(&repo).await?;

        // 在解压的仓库中查找 Skill 源目录
        let mut remote_skills: Vec<DiscoverableSkill> = Vec::new();
        if let Err(error) = self.scan_dir_recursive(&temp_dir, &temp_dir, &repo, &mut remote_skills)
        {
            let _ = Self::remove_path(&temp_dir);
            return Err(error).context("扫描远程 Skill 仓库失败");
        }

        let remote_match = match Self::select_update_source(
            &skill.directory,
            skill.readme_url.as_deref(),
            &repo,
            &remote_skills,
        ) {
            Ok(found) => found,
            Err(error) => {
                let cleanup_error = Self::remove_path(&temp_dir).err();
                return Err(anyhow!("{error:#} (temp_cleanup={cleanup_error:?})"));
            }
        };

        let (source, doc_path) = match (|| -> Result<(PathBuf, String)> {
            let doc_path = remote_match
                .readme_url
                .as_deref()
                .and_then(|url| Self::extract_doc_path_from_url(url, &repo.branch))
                .ok_or_else(|| anyhow!("Missing scanned Skill source document"))?;
            let source = Self::resolve_exact_update_source(&temp_dir, &doc_path)?;
            Ok((source, doc_path))
        })() {
            Ok(source) => source,
            Err(error) => {
                let cleanup_error = Self::remove_path(&temp_dir).err();
                return Err(anyhow!(
                    "解析远程 Skill 精确源目录失败（temp_cleanup={cleanup_error:?}）: {error:#}"
                ));
            }
        };

        // The confirmation promises a persistent backup, not only a temporary swap.
        // This gate must run before staging or modifying any installed projection.
        Self::require_update_backup(&skill, &temp_dir)?;

        let dest = ssot_dir.join(&skill.directory);
        let (staged, staging_root) =
            match Self::stage_directory_copy(&source, &ssot_dir, &skill.directory) {
                Ok(value) => value,
                Err(error) => {
                    let cleanup_error = Self::remove_path(&temp_dir).err();
                    return Err(anyhow!(
                        "准备更新 Skill 失败（temp_cleanup={:?}）: {}",
                        cleanup_error,
                        error
                    ));
                }
            };
        let previous_dir = match Self::swap_staged_directory(&staged, &dest) {
            Ok(previous) => previous,
            Err(error) => {
                let staging_cleanup_error = Self::remove_path(&staging_root).err();
                let temp_cleanup_error = Self::remove_path(&temp_dir).err();
                return Err(anyhow!(
                    "替换 Skill 目录失败（staging_cleanup={:?}, temp_cleanup={:?}）: {}",
                    staging_cleanup_error,
                    temp_cleanup_error,
                    error
                ));
            }
        };
        let staging_cleanup_error = Self::remove_path(&staging_root).err();
        let temp_cleanup_error = Self::remove_path(&temp_dir).err();
        if staging_cleanup_error.is_some() || temp_cleanup_error.is_some() {
            let restore_error =
                Self::restore_swapped_directory(&dest, previous_dir.as_deref()).err();
            return Err(anyhow!(
                "更新 Skill 后临时目录清理失败，已尝试回滚（staging_cleanup={:?}, temp_cleanup={:?}, restore={:?}）",
                staging_cleanup_error,
                temp_cleanup_error,
                restore_error
            ));
        }

        // 计算新哈希；失败必须回滚，不能用 None 静默掩盖更新后的目录异常。
        let new_hash = match Self::compute_dir_hash(&dest) {
            Ok(hash) => Some(hash),
            Err(error) => {
                let restore_error =
                    Self::restore_swapped_directory(&dest, previous_dir.as_deref()).err();
                return Err(anyhow!(
                    "计算更新后的 Skill 哈希失败，已尝试恢复旧版本（restore={:?}）: {}",
                    restore_error,
                    error
                ));
            }
        };
        // 远端扫描阶段已经成功解析 SKILL.md，直接使用同一份元数据，避免
        // swap 后再次读取失败却继续写入不完整的数据库记录。
        let new_name = remote_match.name.clone();
        let new_description =
            Some(remote_match.description.clone()).filter(|value| !value.is_empty());

        // 更新 readme_url
        let readme_url = Some(Self::build_skill_doc_url(
            &owner,
            &name,
            &used_branch,
            &doc_path,
        ));

        let updated_skill = InstalledSkill {
            id: skill.id.clone(),
            name: new_name,
            description: new_description,
            directory: skill.directory.clone(),
            repo_owner: skill.repo_owner.clone(),
            repo_name: skill.repo_name.clone(),
            repo_branch: Some(used_branch),
            readme_url,
            apps: skill.apps.clone(),
            installed_at: skill.installed_at,
            content_hash: new_hash,
            updated_at: chrono::Utc::now().timestamp(),
        };

        if let Err(error) = db.save_skill(&updated_skill) {
            let restore_error =
                Self::restore_swapped_directory(&dest, previous_dir.as_deref()).err();
            return Err(anyhow!(
                "保存更新后的 Skill 记录失败，已尝试恢复旧版本（restore={:?}）: {}",
                restore_error,
                error
            ));
        }

        // 任一应用投影失败都回滚 DB 与 SSOT，并尽力重新投影旧版本。
        for app in updated_skill.apps.enabled_apps() {
            if let Err(error) = Self::sync_managed_to_app_dir(&updated_skill.directory, &app) {
                let db_restore_error = db.save_skill(&skill).err();
                let ssot_restore_error =
                    Self::restore_swapped_directory(&dest, previous_dir.as_deref()).err();
                let mut projection_errors = Vec::new();
                for old_app in skill.apps.enabled_apps() {
                    if let Err(restore_projection_error) =
                        Self::sync_managed_to_app_dir(&skill.directory, &old_app)
                    {
                        projection_errors.push(format!("{old_app:?}: {restore_projection_error}"));
                    }
                }
                return Err(anyhow!(
                    "同步更新后的 Skill 失败，已回滚（db={:?}, ssot={:?}, projections={:?}）: {}",
                    db_restore_error,
                    ssot_restore_error,
                    projection_errors,
                    error
                ));
            }
        }

        if let Some(previous) = previous_dir {
            if let Err(error) = Self::remove_path(&previous) {
                return Err(anyhow!(
                    "Skill {} 更新已完成，但旧版本目录清理失败，需人工/后续重试（path={}）: {}",
                    updated_skill.name,
                    previous.display(),
                    error
                ));
            }
        }

        log::info!("Skill {} 更新成功", updated_skill.name);
        Ok(updated_skill)
    }

    /// 为缺少 content_hash 的已安装 Skill 补算哈希
    pub fn backfill_content_hashes(db: &Arc<Database>) -> Result<usize> {
        let _guard = lock_skill_mutation()?;
        let skills = db.get_all_installed_skills()?;
        let ssot_dir = Self::get_ssot_dir()?;
        let mut count = 0;

        for skill in skills.values() {
            if skill.content_hash.is_some() {
                continue;
            }
            if Self::validate_managed_skill_directory(&skill.directory).is_err() {
                log::warn!("跳过目录字段非法的 Skill 哈希补算: {}", skill.id);
                continue;
            }
            let skill_dir = ssot_dir.join(&skill.directory);
            if !Self::normal_directory_exists(&skill_dir)? {
                continue;
            }
            match Self::compute_dir_hash(&skill_dir) {
                Ok(hash) => {
                    let _ = db.update_skill_hash(&skill.id, &hash, 0);
                    count += 1;
                }
                Err(e) => {
                    log::warn!("补算哈希失败 {}: {e}", skill.id);
                }
            }
        }

        if count > 0 {
            log::info!("已为 {count} 个 Skill 补算内容哈希");
        }
        Ok(count)
    }

    /// 迁移 Skill 存储位置（在两个 SSOT 目录间移动文件）
    ///
    /// 安全策略：先移文件，后改设置。中途崩溃时设置仍指向旧目录。
    pub fn migrate_storage(
        db: &Arc<Database>,
        target: SkillStorageLocation,
    ) -> Result<MigrationResult> {
        let _guard = lock_skill_mutation()?;
        let current = crate::settings::get_skill_storage_location();
        if current == target {
            return Ok(MigrationResult {
                migrated_count: 0,
                skipped_count: 0,
                errors: vec![],
            });
        }

        // 1. 解析旧目录和新目录（不改设置）
        let old_dir = Self::get_ssot_dir()?;
        let new_dir = match target {
            SkillStorageLocation::CcSwitch => get_app_config_dir().join("skills"),
            SkillStorageLocation::Unified => {
                crate::config::get_home_dir().join(".agents").join("skills")
            }
        };
        Self::ensure_normal_directory(&new_dir)?;

        // 2. 逐个移动 skill 目录
        let skills = db.get_all_installed_skills()?;
        let mut result = MigrationResult {
            migrated_count: 0,
            skipped_count: 0,
            errors: vec![],
        };

        for skill in skills.values() {
            if Self::validate_managed_skill_directory(&skill.directory).is_err() {
                result
                    .errors
                    .push(format!("{}: 非法 Skill 目录名", skill.directory));
                continue;
            }
            let src = old_dir.join(&skill.directory);
            let dst = new_dir.join(&skill.directory);

            if !Self::normal_directory_exists(&src)? {
                result.skipped_count += 1;
                continue;
            }
            if Self::path_exists_no_follow(&dst)? {
                result.skipped_count += 1;
                continue;
            }

            // 优先 rename（同文件系统原子操作），失败则 copy+delete
            match fs::rename(&src, &dst) {
                Ok(()) => result.migrated_count += 1,
                Err(_) => match Self::copy_dir_recursive(&src, &dst) {
                    Ok(()) => {
                        let _ = Self::remove_path(&src);
                        result.migrated_count += 1;
                    }
                    Err(e) => {
                        result.errors.push(format!("{}: {e}", skill.directory));
                    }
                },
            }
        }

        // 3. 文件移动完成后才持久化设置
        crate::settings::set_skill_storage_location(target)?;

        // 4. 刷新所有应用目录的 symlink（指向新 SSOT）。同步错误必须返回给调用方，
        // 否则设置已指向新目录而旧投影仍可能继续被使用。
        for app in AppType::all() {
            if let Err(error) = Self::sync_to_app_locked(db, &app) {
                result
                    .errors
                    .push(format!("同步 {:?} 应用目录失败: {error}", app));
            }
        }

        log::info!(
            "Skill 存储迁移完成: {} 迁移, {} 跳过, {} 错误",
            result.migrated_count,
            result.skipped_count,
            result.errors.len()
        );

        Ok(result)
    }

    pub fn list_backups() -> Result<Vec<SkillBackupEntry>> {
        let backup_dir = Self::get_backup_dir()?;
        let mut entries = Vec::new();

        for entry in fs::read_dir(&backup_dir)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    log::warn!("读取 Skill 备份目录项失败: {err}");
                    continue;
                }
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(err) => {
                    log::warn!("读取 Skill 备份目录项元数据失败 {}: {err}", path.display());
                    continue;
                }
            };
            if metadata.file_type().is_symlink()
                || Self::has_reparse_point(&metadata)
                || !metadata.is_dir()
            {
                log::warn!("跳过非普通 Skill 备份目录: {}", path.display());
                continue;
            }

            match Self::read_backup_metadata(&path) {
                Ok(metadata) => entries.push(SkillBackupEntry {
                    backup_id: entry.file_name().to_string_lossy().to_string(),
                    backup_path: path.to_string_lossy().to_string(),
                    created_at: metadata.backup_created_at,
                    skill: metadata.skill,
                }),
                Err(err) => {
                    log::warn!("解析 Skill 备份失败 {}: {err:#}", path.display());
                }
            }
        }

        entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
        Ok(entries)
    }

    pub fn delete_backup(backup_id: &str) -> Result<()> {
        let _guard = lock_skill_mutation()?;
        let backup_path = Self::backup_path_for_id(backup_id)?;
        let metadata = fs::symlink_metadata(&backup_path)
            .with_context(|| format!("failed to access {}", backup_path.display()))?;

        if metadata.file_type().is_symlink()
            || Self::has_reparse_point(&metadata)
            || !metadata.is_dir()
        {
            return Err(anyhow!(
                "Skill backup is not a directory: {}",
                backup_path.display()
            ));
        }

        Self::validate_normal_directory_tree(&backup_path)?;
        Self::remove_path(&backup_path)
            .with_context(|| format!("failed to delete {}", backup_path.display()))?;

        log::info!("Skill 备份已删除: {}", backup_path.display());
        Ok(())
    }

    pub fn restore_from_backup(
        db: &Arc<Database>,
        backup_id: &str,
        current_app: &AppType,
    ) -> Result<InstalledSkill> {
        let _guard = lock_skill_mutation()?;
        let backup_path = Self::backup_path_for_id(backup_id)?;
        if !Self::normal_directory_exists(&backup_path)? {
            return Err(anyhow!(
                "Skill backup is not a normal directory: {}",
                backup_path.display()
            ));
        }
        let metadata = Self::read_backup_metadata(&backup_path)?;
        let backup_skill_dir = backup_path.join("skill");
        if !Self::normal_file_exists(&backup_skill_dir.join("SKILL.md"))? {
            return Err(anyhow!(
                "Skill backup is invalid or missing SKILL.md: {}",
                backup_path.display()
            ));
        }

        Self::validate_managed_skill_directory(&metadata.skill.directory)?;
        let existing_skills = db.get_all_installed_skills()?;
        if existing_skills.contains_key(&metadata.skill.id)
            || existing_skills.values().any(|skill| {
                skill
                    .directory
                    .eq_ignore_ascii_case(&metadata.skill.directory)
            })
        {
            return Err(anyhow!(
                "Skill already exists, please uninstall the current one first: {}",
                metadata.skill.directory
            ));
        }

        let ssot_dir = Self::get_ssot_dir()?;
        let restore_path = ssot_dir.join(&metadata.skill.directory);
        if Self::path_exists_no_follow(&restore_path)? {
            return Err(anyhow!(
                "Restore target already exists: {}",
                restore_path.display()
            ));
        }

        let mut restored_skill = metadata.skill;
        restored_skill.installed_at = Utc::now().timestamp();
        restored_skill.apps = SkillApps::only(current_app);
        restored_skill.updated_at = 0;

        Self::copy_dir_recursive(&backup_skill_dir, &restore_path)?;

        // 重新计算内容哈希
        restored_skill.content_hash = match Self::compute_dir_hash(&restore_path) {
            Ok(hash) => Some(hash),
            Err(error) => {
                let cleanup_error = Self::remove_path(&restore_path).err();
                return Err(anyhow!(
                    "恢复 Skill 后计算内容哈希失败，已清理恢复目录（cleanup={cleanup_error:?}）: {error}"
                ));
            }
        };

        if let Err(err) = db.save_skill(&restored_skill) {
            let _ = Self::remove_path(&restore_path);
            return Err(err.into());
        }

        if !restored_skill.apps.is_empty() {
            if let Err(err) = Self::sync_to_app_dir_internal(&restored_skill.directory, current_app)
            {
                let _ = db.delete_skill(&restored_skill.id);
                let _ = Self::remove_path(&restore_path);
                return Err(err);
            }
        }

        log::info!(
            "Skill {} 已从备份恢复到 {}",
            restored_skill.name,
            restore_path.display()
        );

        Ok(restored_skill)
    }

    /// 切换应用启用状态
    ///
    /// 启用：复制到应用目录
    /// 禁用：从应用目录删除
    pub fn toggle_app(db: &Arc<Database>, id: &str, app: &AppType, enabled: bool) -> Result<()> {
        let _guard = lock_skill_mutation()?;
        let mut skill = db
            .get_installed_skill(id)?
            .ok_or_else(|| anyhow!("Skill not found: {id}"))?;
        Self::validate_managed_skill_directory(&skill.directory)?;
        if matches!(
            app,
            AppType::ClaudeDesktop | AppType::OpenClaw | AppType::Pi | AppType::Omp
        ) {
            return Err(anyhow!("Skill projection is unsupported for {app:?}"));
        }
        let app_dir = Self::get_app_skills_dir(app)?;
        Self::ensure_normal_directory(&app_dir)?;
        let dest = app_dir.join(&skill.directory);
        Self::validate_existing_projection_destination(&dest, &Self::get_ssot_dir()?)?;
        skill.apps.set_enabled_for(app, enabled);
        Self::with_projection_rollback(&dest, || {
            if enabled {
                Self::sync_managed_to_app_dir(&skill.directory, app)?;
            }
            db.update_skill_apps(id, &skill.apps)?;
            Ok(())
        })
    }

    /// Move the exact old projection aside, including symlinks and local copy edits.
    /// Keep the backup on rollback failure and include its location in the error.
    fn with_projection_rollback(dest: &Path, apply: impl FnOnce() -> Result<()>) -> Result<()> {
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("Projection has no parent"))?;
        Self::validate_path_components(parent)?;
        let previous = match fs::symlink_metadata(dest) {
            Ok(_) => {
                let backup = Self::unique_sibling_path(parent, "skill", "toggle-backup")?;
                fs::rename(dest, &backup)?;
                Some(backup)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Err(error) = apply() {
            let rollback = (|| -> Result<()> {
                Self::remove_path(dest)?;
                if let Some(backup) = &previous {
                    fs::rename(backup, dest)?;
                }
                Ok(())
            })();
            return Err(anyhow!(
                "Skill toggle failed: {error:#}; rollback={rollback:?}; backup={previous:?}"
            ));
        }
        if let Some(backup) = previous {
            Self::remove_path(&backup).with_context(|| {
                format!(
                    "Skill toggle committed, but backup cleanup failed: {}",
                    backup.display()
                )
            })?;
        }
        Ok(())
    }

    /// 扫描未管理的 Skills
    ///
    /// 扫描各应用目录，找出未被 CC Switch 管理的 Skills
    pub fn scan_unmanaged(db: &Arc<Database>) -> Result<Vec<UnmanagedSkill>> {
        Self::scan_unmanaged_scoped(db, None)
    }

    pub fn scan_unmanaged_scoped(
        db: &Arc<Database>,
        current_app: Option<AppType>,
    ) -> Result<Vec<UnmanagedSkill>> {
        Ok(Self::scan_unmanaged_report(db, current_app)?.skills)
    }

    /// Same scan as [`Self::scan_unmanaged_scoped`], plus the folders that were
    /// left out because their content could not be read or verified.
    pub fn scan_unmanaged_report(
        db: &Arc<Database>,
        current_app: Option<AppType>,
    ) -> Result<UnmanagedSkillScan> {
        let managed_skills = db.get_all_installed_skills()?;
        let managed_dirs: HashSet<String> = managed_skills
            .values()
            .map(|s| s.directory.clone())
            .collect();

        // 收集所有待扫描的目录及其来源标签；目录解析/安全检查失败必须终止，
        // 不能把不可读目录伪装成“没有未管理 Skill”。
        let mut scan_sources: Vec<(PathBuf, String)> = Vec::new();
        for app in AppType::all() {
            if current_app.as_ref().is_some_and(|current| current != &app) {
                continue;
            }
            let dir = Self::get_app_skills_dir(&app)
                .with_context(|| format!("解析 {:?} Skill 目录失败", app))?;
            if let Some(dir) = Self::resolve_scan_root(&dir)? {
                scan_sources.push((dir, app.as_str().to_string()));
            }
        }
        if current_app.is_none() || current_app == Some(AppType::Codex) {
            if let Some(agents_dir) = get_agents_skills_dir()? {
                scan_sources.push((agents_dir, "agents".to_string()));
            }
        }
        if current_app.is_none() {
            if let Some(dir) = Self::resolve_scan_root(&Self::ssot_path())? {
                scan_sources.push((dir, "cc-switch".to_string()));
            }
        }

        let mut unmanaged: HashMap<(String, String), UnmanagedSkill> = HashMap::new();
        let mut skipped: HashMap<(String, &'static str), Vec<String>> = HashMap::new();

        for (scan_dir, label) in &scan_sources {
            if !Self::normal_directory_exists(scan_dir)? {
                continue;
            }
            let entries = fs::read_dir(scan_dir)
                .with_context(|| format!("读取 Skill 扫描目录失败: {}", scan_dir.display()))?;
            for entry in entries {
                let entry = entry
                    .with_context(|| format!("遍历 Skill 扫描目录失败: {}", scan_dir.display()))?;
                let dir_name = entry.file_name().to_string_lossy().to_string();
                if dir_name.starts_with('.') || managed_dirs.contains(&dir_name) {
                    continue;
                }
                let path = entry.path();
                if !Self::normal_directory_exists(&path)? {
                    continue;
                }

                let skill_md = path.join("SKILL.md");
                if !Self::normal_file_exists(&skill_md)? {
                    continue;
                }
                let (name, description) = Self::read_skill_name_desc(&skill_md, &dir_name);

                // 相同目录名且完整内容一致才合并，不把副本误报成冲突。
                let physical_path = fs::canonicalize(&path)
                    .with_context(|| format!("解析 Skill 来源失败: {}", path.display()))?;
                // One folder that cannot be hashed (a link inside, over the
                // size budget, unreadable) must not hide every other skill.
                let content_hash = match Self::compute_import_hash(&physical_path) {
                    Ok(hash) => hash,
                    Err(error) => {
                        log::warn!(
                            "跳过无法校验内容的 Skill 目录 {}: {error:#}",
                            physical_path.display()
                        );
                        // The UI only gets the folder name and a fixed reason;
                        // the full error (paths, IO details) stays in the log.
                        let found_in = skipped
                            .entry((dir_name, Self::scan_skip_reason(&error)))
                            .or_default();
                        if !found_in.contains(label) {
                            found_in.push(label.clone());
                        }
                        continue;
                    }
                };
                unmanaged
                    .entry((dir_name.clone(), content_hash.clone()))
                    .and_modify(|s| {
                        if !s.found_in.contains(label) {
                            s.found_in.push(label.clone());
                        }
                        let candidate = physical_path.display().to_string();
                        if candidate < s.path {
                            s.path = candidate;
                        }
                    })
                    .or_insert(UnmanagedSkill {
                        directory: dir_name,
                        name,
                        description,
                        found_in: vec![label.clone()],
                        path: physical_path.display().to_string(),
                        content_hash,
                    });
            }
        }

        let mut result: Vec<_> = unmanaged.into_values().collect();
        for skill in &mut result {
            skill.found_in.sort();
        }
        result.sort_by(|a, b| a.directory.cmp(&b.directory).then(a.path.cmp(&b.path)));
        let mut skipped: Vec<_> = skipped
            .into_iter()
            .map(|((directory, reason), mut found_in)| {
                found_in.sort();
                SkippedSkillDir {
                    directory,
                    found_in,
                    reason: reason.to_string(),
                }
            })
            .collect();
        skipped.sort_by(|a, b| a.directory.cmp(&b.directory).then(a.reason.cmp(&b.reason)));
        Ok(UnmanagedSkillScan {
            skills: result,
            skipped,
        })
    }

    /// A short, fixed reason for a skipped folder. Never includes the error
    /// text itself, which may carry paths or IO details.
    fn scan_skip_reason(error: &anyhow::Error) -> &'static str {
        if error
            .chain()
            .any(|cause| cause.downcast_ref::<std::io::Error>().is_some())
        {
            return "无法读取目录或文件";
        }
        let message = error.to_string();
        if message.contains("符号链接") || message.contains("junction") {
            "包含符号链接或 junction"
        } else if message.contains("超过限制") || message.contains("过长") {
            "超出 Skill 大小或数量限制"
        } else {
            "内容无法校验"
        }
    }

    /// 从应用目录导入 Skills
    ///
    /// 将未管理的 Skills 导入到 CC Switch 统一管理
    pub fn import_from_apps(
        db: &Arc<Database>,
        imports: Vec<ImportSkillSelection>,
    ) -> Result<Vec<InstalledSkill>> {
        let _guard = lock_skill_mutation()?;
        let ssot_dir = Self::get_ssot_dir()?;
        let agents_lock = parse_agents_lock();
        let mut created_paths = Vec::new();

        let result: Result<Vec<InstalledSkill>> = (|| {
            let existing_skills = db.get_all_installed_skills()?;
            let existing_directories: HashSet<String> = existing_skills
                .values()
                .map(|skill| skill.directory.clone())
                .collect();
            let existing_ids: HashSet<String> = existing_skills.keys().cloned().collect();
            let mut staged_directories = HashSet::new();
            let mut imported = Vec::new();
            let mut verified_paths: Vec<(PathBuf, String)> = Vec::new();

            // 先保留受信根路径，在选择来源时解析，避免无关工具的损坏根目录阻断定向导入。
            let mut search_sources = Vec::new();
            for app in AppType::all() {
                search_sources.push(
                    Self::get_app_skills_dir(&app)
                        .with_context(|| format!("解析 {:?} Skill 目录失败", app))?,
                );
            }
            search_sources.push(crate::config::get_home_dir().join(".agents").join("skills"));
            search_sources.push(ssot_dir.clone());

            for selection in imports {
                let dir_name = selection.directory;
                if Self::validate_managed_skill_directory(&dir_name).is_err() {
                    return Err(anyhow!("Skill 导入目录字段非法: {dir_name}"));
                }
                if !staged_directories.insert(dir_name.clone()) {
                    return Err(anyhow!("同一批次重复导入 Skill: {dir_name}"));
                }
                if existing_directories.contains(&dir_name) {
                    return Err(anyhow!("拒绝覆盖已有数据库记录的 Skill: {dir_name}"));
                }

                // Only accept a source re-discovered under a trusted root; never read an arbitrary IPC path.
                let mut source_path: Option<PathBuf> = None;
                let mut source_hash: Option<String> = None;
                for raw_base in &search_sources {
                    let base = match Self::resolve_scan_root(raw_base) {
                        Ok(Some(base)) => base,
                        Ok(None) => continue,
                        // 定向导入只验证所选受信来源；若其根目录损坏，最终仍会拒绝导入。
                        Err(_) if selection.source_path.is_some() => continue,
                        Err(error) => return Err(error),
                    };
                    let skill_path = base.join(&dir_name);
                    // 先匹配规范化的受信根下的直接子目录，再检查该子目录，
                    // 不读取其他工具中同名 Skill 的链接、文件或内容。
                    if selection
                        .source_path
                        .as_ref()
                        .is_some_and(|selected| Path::new(selected) != skill_path.as_path())
                    {
                        continue;
                    }
                    if !Self::normal_directory_exists(&skill_path)?
                        || !Self::normal_file_exists(&skill_path.join("SKILL.md"))?
                    {
                        continue;
                    }
                    let physical_path = fs::canonicalize(&skill_path).with_context(|| {
                        format!("解析 Skill 来源失败: {}", skill_path.display())
                    })?;
                    if selection
                        .source_path
                        .as_ref()
                        .is_some_and(|selected| Path::new(selected) != physical_path.as_path())
                    {
                        continue;
                    }
                    let hash = Self::compute_import_hash(&physical_path)?;
                    if source_hash
                        .as_ref()
                        .is_some_and(|previous| previous != &hash)
                    {
                        return Err(anyhow!(
                            "Skill '{dir_name}' 存在不同内容的来源，请刷新列表并明确选择来源"
                        ));
                    }
                    source_hash = Some(hash);
                    source_path = Some(physical_path);
                }
                let source = source_path.ok_or_else(|| {
                    anyhow!("Skill '{dir_name}' 的所选来源已不存在或不属于受信目录，请重新扫描")
                })?;
                let expected_hash = source_hash.expect("a discovered source has a fingerprint");
                if selection
                    .content_hash
                    .as_ref()
                    .is_some_and(|hash| hash != &expected_hash)
                {
                    return Err(anyhow!(
                        "Skill '{dir_name}' 在扫描后已变化，请重新扫描再导入"
                    ));
                }
                verified_paths.push((source.clone(), expected_hash.clone()));

                // 复制到 SSOT；本批次新建的目录统一由外层回滚。
                let dest = ssot_dir.join(&dir_name);
                let dest_exists = Self::path_exists_no_follow(&dest)?;
                if dest_exists && !Self::normal_directory_exists(&dest)? {
                    return Err(anyhow!(
                        "拒绝覆盖非普通目录的 Skill SSOT 路径: {}",
                        dest.display()
                    ));
                }
                if !dest_exists {
                    created_paths.push(dest.clone());
                    Self::copy_dir_recursive(&source, &dest)
                        .with_context(|| format!("复制 Skill 到 SSOT 失败: {}", dest.display()))?;
                }

                if Self::compute_import_hash(&dest)? != expected_hash {
                    return Err(anyhow!(
                        "Skill '{dir_name}' 的共享目录内容与所选来源不同，未覆盖任何已有文件"
                    ));
                }
                verified_paths.push((dest.clone(), expected_hash.clone()));

                // 导入是持久化边界：损坏的 SKILL.md 元数据不能静默变成正常记录。
                let skill_md = dest.join("SKILL.md");
                let (name, description) = Self::read_skill_name_desc_strict(&skill_md, &dir_name)?;

                // 启用状态仅信任用户本次显式选择，不再根据“在哪些位置找到”自动推断。
                let apps = selection.apps;
                for app in apps.enabled_apps() {
                    let app_dir = Self::get_app_skills_dir(&app)?;
                    let existing =
                        Self::resolve_scan_root(&app_dir)?.map(|root| root.join(&dir_name));
                    if let Some(existing) = existing {
                        if Self::normal_directory_exists(&existing)? {
                            if !Self::normal_file_exists(&existing.join("SKILL.md"))? {
                                return Err(anyhow!(
                                    "目标 Skill 目录缺少有效 SKILL.md: {}",
                                    existing.display()
                                ));
                            }
                            Self::read_skill_name_desc_strict(
                                &existing.join("SKILL.md"),
                                &dir_name,
                            )?;
                            if Self::compute_import_hash(&existing)? != expected_hash {
                                return Err(anyhow!(
                                    "目标 {:?} 的 Skill '{dir_name}' 内容不同，未覆盖已有文件",
                                    app
                                ));
                            }
                            verified_paths.push((existing, expected_hash.clone()));
                            continue;
                        }
                    }
                    Self::sync_to_app_dir_internal(&dir_name, &app)?;
                    created_paths.push(app_dir.join(&dir_name));
                }

                // 从 lock 文件提取仓库信息
                let (id, repo_owner, repo_name, repo_branch, readme_url) =
                    build_repo_info_from_lock(&agents_lock, &dir_name);
                if existing_ids.contains(&id)
                    || imported.iter().any(|skill: &InstalledSkill| skill.id == id)
                {
                    return Err(anyhow!("拒绝覆盖已有 ID 的 Skill: {id}"));
                }

                // 计算内容哈希
                let content_hash = Self::compute_dir_hash(&dest).with_context(|| {
                    format!("导入 Skill 后计算内容哈希失败: {}", dest.display())
                })?;

                imported.push(InstalledSkill {
                    id,
                    name,
                    description,
                    directory: dir_name,
                    repo_owner,
                    repo_name,
                    repo_branch,
                    readme_url,
                    apps,
                    installed_at: chrono::Utc::now().timestamp(),
                    content_hash: Some(content_hash),
                    updated_at: 0,
                });
            }

            for (path, expected) in verified_paths {
                if Self::compute_import_hash(&path)? != expected {
                    return Err(anyhow!(
                        "Skill 内容在导入期间变化: {}；请重新扫描",
                        path.display()
                    ));
                }
            }
            let repos = repos_from_lock(
                &agents_lock,
                imported.iter().map(|skill| skill.directory.as_str()),
            );
            db.apply_skills_and_repos_atomic(&imported, &repos, false, None)
                .context("批量导入 Skills 写入数据库失败")?;

            Ok(imported)
        })();

        match result {
            Ok(imported) => {
                log::info!("成功导入 {} 个 Skills", imported.len());
                Ok(imported)
            }
            Err(error) => {
                let cleanup_errors = Self::cleanup_paths(&created_paths);
                if cleanup_errors.is_empty() {
                    Err(error)
                } else {
                    Err(anyhow!(
                        "批量导入失败: {error}；清理新 Skill 路径时另有失败: {}",
                        cleanup_errors.join("; ")
                    ))
                }
            }
        }
    }

    // ========== 文件同步方法 ==========

    // Adapted from farion1231/cc-switch 27b0a387 (MIT)
    /// 创建符号链接（跨平台）
    ///
    /// - Unix: 使用 std::os::unix::fs::symlink
    /// - Windows: 先用 std::os::windows::fs::symlink_dir；未开启开发者模式或非管理员时
    ///   若返回 ERROR_PRIVILEGE_NOT_HELD (1314)，退回 NTFS 目录联接（junction），无需提权。
    ///   std 将 junction 同样识别为符号链接（`is_symlink`、`read_link`、`remove_dir` 只删链接）。
    fn create_symlink(src: &Path, dest: &Path) -> Result<()> {
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(src, dest);
        #[cfg(windows)]
        let result = match std::os::windows::fs::symlink_dir(src, dest) {
            Ok(()) => Ok(()),
            // 1314 = ERROR_PRIVILEGE_NOT_HELD：缺建符号链接权限；其他错误原样报出。
            Err(error) if error.raw_os_error() != Some(1314) => Err(error),
            Err(error) => match Self::create_junction(src, dest) {
                Ok(()) => {
                    log::info!(
                        "目录符号链接创建失败（{error}），已改用目录联接: {} -> {}",
                        src.display(),
                        dest.display()
                    );
                    Ok(())
                }
                Err(junction_error) => {
                    log::warn!("目录联接也创建失败: {junction_error}");
                    Err(error)
                }
            },
        };
        result.map_err(|error| {
            anyhow!(
                "创建符号链接失败: {} -> {}: {error}",
                src.display(),
                dest.display()
            )
        })
    }

    // Adapted from farion1231/cc-switch 27b0a387 (MIT)
    /// 用 `mklink /J` 建目录联接。junction 只认绝对路径，目标先转成绝对路径。
    ///
    /// 路径里有来自技能仓库的目录名，`cmd` 会解释 `&`、`|` 等元字符，`Command::arg`
    /// 的转义防不住它，因此手工双引号包裹并经 `raw_arg` 传入；`/V:OFF` 禁用 `!` 延迟展开，
    /// `/D` 跳过注册表 AutoRun，拒绝仍会在引号内展开的 `%` 和非法 `"`。
    #[cfg(windows)]
    fn create_junction(src: &Path, dest: &Path) -> std::io::Result<()> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        fn quoted(path: &Path) -> std::io::Result<String> {
            match path.to_str() {
                Some(text) if !text.contains(['"', '%']) => Ok(format!("\"{text}\"")),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("路径不能交给 mklink: {}", path.display()),
                )),
            }
        }

        let link = std::path::absolute(dest)?;
        let target = std::path::absolute(src)?;
        let cmd_exe = std::env::var_os("SystemRoot")
            .filter(|root| !root.is_empty())
            .map(|root| PathBuf::from(root).join("System32").join("cmd.exe"))
            .unwrap_or_else(|| PathBuf::from("cmd.exe"));
        let output = std::process::Command::new(cmd_exe)
            .raw_arg(format!(
                "/D /V:OFF /C mklink /J {} {}",
                quoted(&link)?,
                quoted(&target)?
            ))
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "mklink /J 失败（{}）: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    /// 检查路径是否为符号链接
    fn is_symlink(path: &Path) -> bool {
        path.symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    }

    #[cfg(windows)]
    fn has_reparse_point(metadata: &fs::Metadata) -> bool {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x0400 != 0
    }

    #[cfg(not(windows))]
    fn has_reparse_point(_metadata: &fs::Metadata) -> bool {
        false
    }

    /// macOS 将 `/var` 作为指向 `/private/var` 的系统级固定别名。
    ///
    /// 临时目录通常位于 `/var/folders/...`；把该固定、可验证的系统别名
    /// 当作任意用户可控符号链接拒绝，会让安全的下载和解压路径失效。
    /// 仅放行精确的 `/var` -> `/private/var` 映射，其他任何符号链接仍会被拒绝。
    #[cfg(target_os = "macos")]
    fn is_macos_system_path_alias(path: &Path) -> bool {
        path == Path::new("/var")
            && matches!(
                fs::canonicalize(path),
                Ok(target) if target == Path::new("/private/var")
            )
    }

    #[cfg(not(target_os = "macos"))]
    fn is_macos_system_path_alias(_path: &Path) -> bool {
        false
    }

    fn validate_path_components(path: &Path) -> Result<()> {
        if path.as_os_str().is_empty() {
            return Err(anyhow!("目录路径不能为空"));
        }

        let mut current = Some(path);
        while let Some(candidate) = current {
            match fs::symlink_metadata(candidate) {
                Ok(metadata) => {
                    if (metadata.file_type().is_symlink()
                        && !Self::is_macos_system_path_alias(candidate))
                        || Self::has_reparse_point(&metadata)
                    {
                        return Err(anyhow!(
                            "路径不能穿过符号链接或 junction/reparse point: {}",
                            candidate.display()
                        ));
                    }
                    if candidate != path
                        && !metadata.is_dir()
                        && !Self::is_macos_system_path_alias(candidate)
                    {
                        return Err(anyhow!("路径包含非目录父组件: {}", candidate.display()));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("检查路径失败: {}", candidate.display()));
                }
            }
            current = candidate.parent();
        }
        Ok(())
    }

    fn resolve_scan_root(path: &Path) -> Result<Option<PathBuf>> {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 Skill 扫描根目录失败: {}", path.display()))
            }
            Ok(_) => {}
        }
        let resolved = fs::canonicalize(path)
            .with_context(|| format!("解析 Skill 扫描根目录失败: {}", path.display()))?;
        if !Self::normal_directory_exists(&resolved)? {
            return Err(anyhow!("Skill 扫描根路径不是目录: {}", path.display()));
        }
        Ok(Some(resolved))
    }

    fn normal_directory_exists(path: &Path) -> Result<bool> {
        Self::validate_path_components(path)?;
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_dir()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("读取目录失败: {}", path.display())),
        }
    }

    fn normal_file_exists(path: &Path) -> Result<bool> {
        Self::validate_path_components(path)?;
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("读取文件失败: {}", path.display())),
        }
    }

    fn path_exists_no_follow(path: &Path) -> Result<bool> {
        Self::validate_path_components(path)?;
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("读取路径失败: {}", path.display())),
        }
    }

    /// Create a directory without traversing an attacker-controlled symlink or
    /// Windows junction/reparse point in any existing path component.
    fn ensure_normal_directory(path: &Path) -> Result<()> {
        Self::validate_path_components(path)?;
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(anyhow!("目录路径不是普通目录: {}", path.display()));
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("检查目录失败: {}", path.display()))
            }
        }

        fs::create_dir_all(path).with_context(|| format!("创建目录失败: {}", path.display()))?;
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("读取新建目录失败: {}", path.display()))?;
        if metadata.file_type().is_symlink()
            || Self::has_reparse_point(&metadata)
            || !metadata.is_dir()
        {
            return Err(anyhow!("新建路径不是普通目录: {}", path.display()));
        }
        Ok(())
    }

    fn is_managed_copy(path: &Path) -> bool {
        let Ok(path_metadata) = fs::symlink_metadata(path) else {
            return false;
        };
        if path_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&path_metadata)
            || !path_metadata.is_dir()
        {
            return false;
        }

        let marker = path.join(SKILL_PROJECTION_MARKER);
        let Ok(marker_metadata) = fs::symlink_metadata(&marker) else {
            return false;
        };
        if marker_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&marker_metadata)
            || !marker_metadata.is_file()
            || marker_metadata.len() != SKILL_PROJECTION_MARKER_CONTENT.len() as u64
        {
            return false;
        }

        fs::read(marker)
            .map(|content| content == SKILL_PROJECTION_MARKER_CONTENT)
            .unwrap_or(false)
    }

    fn write_projection_marker(path: &Path) -> Result<()> {
        let path_metadata = fs::symlink_metadata(path)
            .with_context(|| format!("读取 Skill 投影目录失败: {}", path.display()))?;
        if path_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&path_metadata)
            || !path_metadata.is_dir()
        {
            return Err(anyhow!("Skill 投影目标不是普通目录: {}", path.display()));
        }

        let marker = path.join(SKILL_PROJECTION_MARKER);
        if let Ok(marker_metadata) = fs::symlink_metadata(&marker) {
            if marker_metadata.file_type().is_symlink()
                || Self::has_reparse_point(&marker_metadata)
                || !marker_metadata.is_file()
            {
                return Err(anyhow!("Skill 投影标记不是普通文件: {}", marker.display()));
            }
        }
        fs::write(&marker, SKILL_PROJECTION_MARKER_CONTENT)
            .with_context(|| format!("写入 Skill 投影标记失败: {}", marker.display()))
    }

    fn validate_existing_projection_destination(dest: &Path, ssot_dir: &Path) -> Result<()> {
        let metadata = match fs::symlink_metadata(dest) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 Skill 应用目标失败: {}", dest.display()))
            }
        };

        if metadata.file_type().is_symlink() {
            if !Self::is_symlink_to_ssot(dest, ssot_dir) {
                return Err(anyhow!(
                    "拒绝操作指向 SSOT 之外的 Skill 符号链接: {}",
                    dest.display()
                ));
            }
            return Ok(());
        }

        if metadata.is_dir() && !Self::has_reparse_point(&metadata) && Self::is_managed_copy(dest) {
            Self::validate_normal_directory_tree(dest)?;
            return Ok(());
        }

        Err(anyhow!(
            "Skill 应用目标已存在且不属于 Chimera++ 管理投影，拒绝覆盖或删除: {}",
            dest.display()
        ))
    }

    /// 获取当前同步方式配置
    fn get_sync_method() -> SyncMethod {
        crate::settings::get_skill_sync_method()
    }

    /// 同步 Skill 到应用目录（使用 symlink 或 copy）
    ///
    /// 新安装、更新和恢复均不覆盖应用目录中已有的普通目录；只有已标记为
    /// Chimera++ 投影，或指向 SSOT 的受控符号链接才允许替换。
    pub fn sync_to_app_dir(directory: &str, app: &AppType) -> Result<()> {
        let _guard = lock_skill_mutation()?;
        Self::sync_to_app_dir_internal(directory, app)
    }

    fn sync_managed_to_app_dir(directory: &str, app: &AppType) -> Result<()> {
        Self::sync_to_app_dir_internal(directory, app)
    }

    fn sync_to_app_dir_internal(directory: &str, app: &AppType) -> Result<()> {
        if matches!(
            app,
            AppType::ClaudeDesktop | AppType::OpenClaw | AppType::Pi | AppType::Omp
        ) {
            return Ok(());
        }

        let safe_directory = Self::sanitize_install_name(directory)
            .filter(|name| name == directory)
            .ok_or_else(|| anyhow!("Invalid Skill directory name: {directory}"))?;
        let ssot_dir = Self::get_ssot_dir()?;
        let source = ssot_dir.join(&safe_directory);

        Self::validate_sync_source_dir(&source, &safe_directory)?;

        let app_dir = Self::get_app_skills_dir(app)?;
        Self::ensure_normal_directory(&app_dir)?;

        let dest = app_dir.join(&safe_directory);
        Self::validate_existing_projection_destination(&dest, &ssot_dir)?;
        let existing = match fs::symlink_metadata(&dest) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 Skill 应用目标失败: {}", dest.display()))
            }
        };

        let sync_method = Self::get_sync_method();
        match sync_method {
            SyncMethod::Auto => {
                if existing
                    .as_ref()
                    .is_some_and(|metadata| metadata.file_type().is_symlink())
                {
                    Self::remove_path(&dest)?;
                }

                // 优先尝试 symlink；目标已存在的普通目录不会被静默覆盖。
                if !Self::path_exists_no_follow(&dest)? {
                    match Self::create_symlink(&source, &dest) {
                        Ok(()) => {
                            log::debug!("Skill {safe_directory} 已通过 symlink 同步到 {app:?}");
                            return Ok(());
                        }
                        Err(err) => {
                            log::warn!(
                                "Symlink 创建失败，将回退到文件复制: {} -> {}. 错误: {err:#}",
                                source.display(),
                                dest.display()
                            );
                        }
                    }
                }

                Self::replace_dest_with_copy(&source, &dest, &safe_directory)?;
                log::debug!("Skill {safe_directory} 已通过复制同步到 {app:?}");
            }
            SyncMethod::Symlink => {
                if existing.is_some() {
                    Self::remove_path(&dest)?;
                }
                Self::create_symlink(&source, &dest)?;
                log::debug!("Skill {safe_directory} 已通过 symlink 同步到 {app:?}");
            }
            SyncMethod::Copy => {
                Self::replace_dest_with_copy(&source, &dest, &safe_directory)?;
                log::debug!("Skill {safe_directory} 已通过复制同步到 {app:?}");
            }
        }

        Ok(())
    }

    /// 复制 Skill 到应用目录（保留用于向后兼容）
    #[deprecated(note = "请使用 sync_to_app_dir() 代替")]
    pub fn copy_to_app(directory: &str, app: &AppType) -> Result<()> {
        Self::sync_to_app_dir(directory, app)
    }

    /// 验证目录树中的每个条目都是普通文件或普通目录。
    ///
    /// `remove_dir_all` 对顶层目录做 symlink_metadata 检查还不够：旧 Skill、
    /// 投影或备份内部可能残留嵌套 symlink/junction。先完整扫描，再递归删除，
    /// 避免清理动作穿过 Windows reparse point 或误删外部路径。
    fn validate_normal_directory_tree(path: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("读取目录树失败: {}", path.display()))?;
        if metadata.file_type().is_symlink()
            || Self::has_reparse_point(&metadata)
            || !metadata.is_dir()
        {
            return Err(anyhow!("目录树包含非普通目录: {}", path.display()));
        }

        for entry in
            fs::read_dir(path).with_context(|| format!("读取目录树失败: {}", path.display()))?
        {
            let entry = entry?;
            let child = entry.path();
            let child_metadata = fs::symlink_metadata(&child)
                .with_context(|| format!("读取目录树条目失败: {}", child.display()))?;
            if child_metadata.file_type().is_symlink() || Self::has_reparse_point(&child_metadata) {
                return Err(anyhow!(
                    "目录树包含符号链接或 junction/reparse point: {}",
                    child.display()
                ));
            }
            if child_metadata.is_dir() {
                Self::validate_normal_directory_tree(&child)?;
            } else if !child_metadata.is_file() {
                return Err(anyhow!("目录树包含不支持的文件类型: {}", child.display()));
            }
        }
        Ok(())
    }

    /// 删除路径（支持 symlink 和真实目录），且不跟随 reparse point/junction。
    fn cleanup_paths(paths: &[PathBuf]) -> Vec<String> {
        let mut errors = Vec::new();
        for path in paths.iter().rev() {
            if let Err(error) = Self::remove_path(path) {
                errors.push(format!("{}: {error}", path.display()));
            }
        }
        errors
    }

    fn remove_path(path: &Path) -> Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };

        if metadata.file_type().is_symlink() {
            // 符号链接：仅删除链接本身，不影响源文件。
            #[cfg(unix)]
            fs::remove_file(path)?;
            #[cfg(windows)]
            {
                // Windows 无法仅凭 symlink_metadata 区分 broken file/dir link，
                // 先按目录链接删除，失败后再按文件链接删除；两者都只移除链接本身。
                if let Err(directory_error) = fs::remove_dir(path) {
                    fs::remove_file(path).with_context(|| {
                        format!(
                            "删除 Skill 符号链接失败（目录错误: {directory_error}）: {}",
                            path.display()
                        )
                    })?;
                }
            }
        } else if Self::has_reparse_point(&metadata) {
            return Err(anyhow!(
                "拒绝递归删除包含 reparse point/junction 的路径: {}",
                path.display()
            ));
        } else if metadata.is_dir() {
            // 真实目录：先检查整棵树，再递归删除。
            Self::validate_normal_directory_tree(path)?;
            fs::remove_dir_all(path)?;
        } else if metadata.is_file() {
            // 普通文件。
            fs::remove_file(path)?;
        } else {
            return Err(anyhow!("拒绝删除不支持的文件类型: {}", path.display()));
        }
        Ok(())
    }

    fn validate_sync_source_dir(source: &Path, directory: &str) -> Result<()> {
        if Self::sanitize_install_name(directory).as_deref() != Some(directory) {
            return Err(anyhow!("Invalid Skill directory name: {directory}"));
        }

        let source_metadata = fs::symlink_metadata(source)
            .with_context(|| format!("读取 Skill 源目录失败: {}", source.display()))?;
        if source_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&source_metadata)
            || !source_metadata.is_dir()
        {
            return Err(anyhow!(
                "Skill 不存在于 SSOT 或源路径不是普通目录: {directory}"
            ));
        }

        let manifest = source.join("SKILL.md");
        let manifest_metadata = fs::symlink_metadata(&manifest).with_context(|| {
            format!("Skill 源目录缺少 SKILL.md，拒绝同步: {}", source.display())
        })?;
        if manifest_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&manifest_metadata)
            || !manifest_metadata.is_file()
        {
            return Err(anyhow!(
                "Skill 源目录的 SKILL.md 不是普通文件，拒绝同步以避免覆盖目标目录: {}",
                manifest.display()
            ));
        }

        Ok(())
    }

    fn replace_dest_with_copy(source: &Path, dest: &Path, directory: &str) -> Result<()> {
        Self::validate_sync_source_dir(source, directory)?;

        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("Invalid skill destination: {}", dest.display()))?;
        Self::ensure_normal_directory(parent)?;

        let tmp = Self::unique_sibling_path(parent, directory, "copy")?;

        if let Err(error) = Self::copy_dir_recursive(source, &tmp) {
            let _ = Self::remove_path(&tmp);
            return Err(error);
        }

        let ssot_dir = source
            .parent()
            .ok_or_else(|| anyhow!("Invalid Skill source path: {}", source.display()))?;
        if let Err(error) = Self::validate_existing_projection_destination(dest, ssot_dir) {
            let _ = Self::remove_path(&tmp);
            return Err(error);
        }

        let backup = if fs::symlink_metadata(dest).is_ok() {
            let name = dest
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(directory);
            let backup = Self::unique_sibling_path(parent, name, "previous-copy")?;
            fs::rename(dest, &backup).with_context(|| {
                let _ = Self::remove_path(&tmp);
                format!("备份旧 Skill 投影失败: {}", dest.display())
            })?;
            Some(backup)
        } else {
            None
        };

        if let Err(error) = fs::rename(&tmp, dest) {
            let _ = Self::remove_path(&tmp);
            if let Some(previous) = &backup {
                if let Err(restore_error) = fs::rename(previous, dest) {
                    return Err(anyhow!(
                        "替换 Skill 投影失败: {error}; 恢复旧投影也失败: {restore_error}"
                    ));
                }
            }
            return Err(error).with_context(|| {
                format!(
                    "替换 Skill 目录失败: {} -> {}",
                    tmp.display(),
                    dest.display()
                )
            });
        }

        if let Err(marker_error) = Self::write_projection_marker(dest) {
            let restore_error = Self::restore_swapped_directory(dest, backup.as_deref()).err();
            return Err(anyhow!(
                "写入 Skill 投影所有权标记失败，已尝试恢复旧投影（restore={:?}）: {}",
                restore_error,
                marker_error
            ));
        }

        if let Some(previous) = backup {
            if let Err(error) = Self::remove_path(&previous) {
                log::warn!(
                    "清理旧 Skill 投影备份失败 {}: {error:#}",
                    previous.display()
                );
            }
        }

        Ok(())
    }

    fn normalize_lexical_path(path: &Path) -> Option<PathBuf> {
        let mut stack: Vec<Component<'_>> = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                    stack.push(component);
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if matches!(stack.last(), Some(Component::Normal(_))) {
                        stack.pop();
                    } else {
                        return None;
                    }
                }
            }
        }
        Some(stack.into_iter().collect())
    }

    fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            let raw = path.to_string_lossy();
            if let Some(rest) = raw
                .strip_prefix(r"\\?\UNC\")
                .or_else(|| raw.strip_prefix(r"\??\UNC\"))
            {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = raw
                .strip_prefix(r"\\?\")
                .or_else(|| raw.strip_prefix(r"\??\"))
            {
                return PathBuf::from(rest);
            }
        }
        path.to_path_buf()
    }

    /// 规范化可能已悬空的目标路径：目标存在时直接 `canonicalize`，目标缺失时先消除
    /// 词法 `..`，再自底向上对最深的存在祖先执行 `canonicalize` 并拼回剩余普通段，
    /// 避免 Windows 8.3 短名、`\\?\` 前缀或 macOS `/var` 别名导致悬空链接比对失败。
    fn canonicalize_or_normalize_target(path: &Path) -> Option<PathBuf> {
        if let Ok(canonical) = path.canonicalize() {
            return Some(canonical);
        }
        let normalized = Self::normalize_lexical_path(path)?;
        let mut tail = Vec::new();
        let mut cursor = normalized.as_path();
        loop {
            if let Ok(canonical) = cursor.canonicalize() {
                let mut result = canonical;
                for segment in tail.into_iter().rev() {
                    result.push(segment);
                }
                return Some(result);
            }
            let Some(name) = cursor.file_name() else {
                return Some(normalized);
            };
            tail.push(name.to_os_string());
            let Some(parent) = cursor.parent() else {
                return Some(normalized);
            };
            cursor = parent;
        }
    }

    fn normalized_components_for_compare(path: &Path) -> Vec<String> {
        let stripped = Self::strip_windows_verbatim_prefix(path);
        stripped
            .components()
            .map(|c| {
                let text = c.as_os_str().to_string_lossy();
                #[cfg(windows)]
                {
                    text.to_lowercase()
                }
                #[cfg(not(windows))]
                {
                    text.into_owned()
                }
            })
            .collect()
    }

    fn paths_equal_for_platform(left: &Path, right: &Path) -> bool {
        Self::normalized_components_for_compare(left)
            == Self::normalized_components_for_compare(right)
    }

    fn path_is_strict_descendant_for_platform(target: &Path, root: &Path) -> bool {
        let target_parts = Self::normalized_components_for_compare(target);
        let root_parts = Self::normalized_components_for_compare(root);
        target_parts.len() > root_parts.len() && target_parts[..root_parts.len()] == root_parts[..]
    }

    // Adapted from farion1231/cc-switch bdbc9604 (MIT)
    /// 判断符号链接解析后的目标是否指向指定的受管副本（含受管副本已删除时的悬空链接）。
    #[cfg_attr(not(test), allow(dead_code))]
    fn link_points_to_managed_copy(resolved: &Path, source: &Path) -> bool {
        if matches!(
            (resolved.canonicalize(), source.canonicalize()),
            (Ok(resolved), Ok(source)) if resolved == source
        ) {
            return true;
        }
        if source.exists() {
            return false;
        }
        let Some(resolved_norm) = Self::canonicalize_or_normalize_target(resolved) else {
            return false;
        };
        let Some(source_norm) = Self::canonicalize_or_normalize_target(source) else {
            return false;
        };
        Self::paths_equal_for_platform(&resolved_norm, &source_norm)
    }

    // Adapted from farion1231/cc-switch bdbc9604 (MIT)
    /// 判断路径是否为指向 SSOT 目录内的符号链接（含受管副本已被删除时的悬空链接）。
    fn is_symlink_to_ssot(path: &Path, ssot_dir: &Path) -> bool {
        if !Self::is_symlink(path) {
            return false;
        }

        let Ok(target) = fs::read_link(path) else {
            return false;
        };

        let resolved = if target.is_absolute() {
            target
        } else {
            path.parent()
                .map(|parent| parent.join(&target))
                .unwrap_or(target)
        };

        let Some(norm_ssot) = Self::canonicalize_or_normalize_target(ssot_dir) else {
            return false;
        };
        let Some(norm_target) = Self::canonicalize_or_normalize_target(&resolved) else {
            return false;
        };

        Self::path_is_strict_descendant_for_platform(&norm_target, &norm_ssot)
    }

    /// 从应用目录删除 Skill（仅允许删除 Chimera++ 自己创建的投影）。
    pub fn remove_from_app(directory: &str, app: &AppType) -> Result<()> {
        let _guard = lock_skill_mutation()?;
        Self::remove_from_app_locked(directory, app)
    }

    fn remove_from_app_locked(directory: &str, app: &AppType) -> Result<()> {
        if matches!(
            app,
            AppType::ClaudeDesktop | AppType::OpenClaw | AppType::Pi | AppType::Omp
        ) {
            return Ok(());
        }

        let safe_directory = Self::sanitize_install_name(directory)
            .filter(|name| name == directory)
            .ok_or_else(|| anyhow!("Invalid Skill directory name: {directory}"))?;
        let ssot_dir = Self::get_ssot_dir()?;
        let app_dir = Self::get_app_skills_dir(app)?;
        let skill_path = app_dir.join(&safe_directory);
        match fs::symlink_metadata(&skill_path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 Skill 应用目标失败: {}", skill_path.display()))
            }
        }
        Self::validate_path_components(&app_dir)?;

        Self::validate_existing_projection_destination(&skill_path, &ssot_dir)?;
        Self::remove_path(&skill_path)?;
        log::debug!("Skill {safe_directory} 已从 {app:?} 删除");

        Ok(())
    }

    /// 同步所有已启用的 Skills 到指定应用
    pub fn sync_to_app(db: &Arc<Database>, app: &AppType) -> Result<()> {
        let _guard = lock_skill_mutation()?;
        Self::sync_to_app_locked(db, app)
    }

    fn sync_to_app_locked(db: &Arc<Database>, app: &AppType) -> Result<()> {
        if matches!(
            app,
            AppType::ClaudeDesktop | AppType::OpenClaw | AppType::Pi | AppType::Omp
        ) {
            return Ok(());
        }

        let skills = db.get_all_installed_skills()?;
        let ssot_dir = Self::get_ssot_dir()?;
        let app_dir = Self::get_app_skills_dir(app)?;
        Self::validate_path_components(&app_dir)?;

        let indexed_skills: HashMap<String, &InstalledSkill> = skills
            .values()
            .map(|skill| (skill.directory.to_lowercase(), skill))
            .collect();

        if Self::normal_directory_exists(&app_dir)? {
            for entry in fs::read_dir(&app_dir)? {
                let entry = entry?;
                let path = entry.path();
                let dir_name = entry.file_name().to_string_lossy().to_string();

                if dir_name.starts_with('.') {
                    continue;
                }

                if let Some(skill) = indexed_skills.get(&dir_name.to_lowercase()) {
                    if !skill.apps.is_enabled_for(app) {
                        Self::remove_from_app_locked(&skill.directory, app)?;
                    }
                    continue;
                }

                // 数据库中没有对应 Skill 时，只清理带有明确所有权标记的复制投影
                // 或指向 SSOT 的受控链接；用户手工放入的目录/外部链接必须保留。
                if Self::is_symlink_to_ssot(&path, &ssot_dir) || Self::is_managed_copy(&path) {
                    Self::remove_path(&path)?;
                }
            }
        }

        for skill in skills.values() {
            if skill.apps.is_enabled_for(app) {
                Self::sync_managed_to_app_dir(&skill.directory, app)?;
            }
        }

        Ok(())
    }

    // ========== 发现功能（保留原有逻辑）==========

    /// 列出所有可发现的技能（从仓库获取）
    pub async fn discover_available(
        &self,
        repos: Vec<SkillRepo>,
    ) -> Result<Vec<DiscoverableSkill>> {
        let mut skills = Vec::new();

        // 仅使用启用的仓库
        let enabled_repos: Vec<SkillRepo> = repos.into_iter().filter(|repo| repo.enabled).collect();

        let fetch_tasks = enabled_repos
            .iter()
            .map(|repo| self.fetch_repo_skills(repo));

        let results: Vec<Result<Vec<DiscoverableSkill>>> =
            futures::future::join_all(fetch_tasks).await;

        let mut failures: Vec<(String, anyhow::Error)> = Vec::new();
        let repo_count = enabled_repos.len();
        for (repo, result) in enabled_repos.into_iter().zip(results) {
            match result {
                Ok(repo_skills) => skills.extend(repo_skills),
                Err(e) => {
                    log::warn!("获取仓库 {}/{} 技能失败: {}", repo.owner, repo.name, e);
                    failures.push((format!("{}/{}", repo.owner, repo.name), e));
                }
            }
        }
        // Every enabled repo failed: that is a fetch error, not "no skills".
        // Single-repo failure preserves structured errors (e.g. ARCHIVE_INVALID, DOWNLOAD_STALLED).
        // Partial failures keep the skills that did load.
        if repo_count > 0 && failures.len() == repo_count {
            if failures.len() == 1 {
                return Err(failures.into_iter().next().expect("single failure").1);
            }
            let summary = failures
                .into_iter()
                .map(|(repo, err)| format!("{repo} ({err})"))
                .collect::<Vec<_>>()
                .join("、");
            return Err(anyhow!("无法读取任何已启用的仓库：{summary}"));
        }

        // 去重并排序
        Self::deduplicate_discoverable_skills(&mut skills);
        skills.sort_by_key(|skill| skill.name.to_lowercase());

        Ok(skills)
    }

    /// 列出所有技能（兼容旧 API）
    pub async fn list_skills(
        &self,
        repos: Vec<SkillRepo>,
        db: &Arc<Database>,
    ) -> Result<Vec<Skill>> {
        // 获取可发现的技能
        let discoverable = self.discover_available(repos).await?;

        // 获取已安装的技能
        let installed = db.get_all_installed_skills()?;
        let installed_dirs: HashSet<String> =
            installed.values().map(|s| s.directory.clone()).collect();

        // 转换为 Skill 格式
        let mut skills: Vec<Skill> = discoverable
            .into_iter()
            .map(|d| {
                let install_name = Path::new(&d.directory)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| d.directory.clone());

                Skill {
                    key: d.key,
                    name: d.name,
                    description: d.description,
                    directory: d.directory,
                    readme_url: d.readme_url,
                    installed: installed_dirs.contains(&install_name),
                    repo_owner: Some(d.repo_owner),
                    repo_name: Some(d.repo_name),
                    repo_branch: Some(d.repo_branch),
                }
            })
            .collect();

        // 添加本地已安装但不在仓库中的技能
        for skill in installed.values() {
            let already_in_list = skills.iter().any(|s| {
                let s_install_name = Path::new(&s.directory)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| s.directory.clone());
                s_install_name == skill.directory
            });

            if !already_in_list {
                skills.push(Skill {
                    key: skill.id.clone(),
                    name: skill.name.clone(),
                    description: skill.description.clone().unwrap_or_default(),
                    directory: skill.directory.clone(),
                    readme_url: skill.readme_url.clone(),
                    installed: true,
                    repo_owner: skill.repo_owner.clone(),
                    repo_name: skill.repo_name.clone(),
                    repo_branch: skill.repo_branch.clone(),
                });
            }
        }

        skills.sort_by_key(|skill| skill.name.to_lowercase());

        Ok(skills)
    }

    /// 从仓库获取技能列表
    async fn fetch_repo_skills(&self, repo: &SkillRepo) -> Result<Vec<DiscoverableSkill>> {
        let (temp_dir, resolved_branch) = self.download_repo_bounded(repo).await?;

        let mut skills = Vec::new();
        let scan_dir = temp_dir.clone();
        let mut resolved_repo = repo.clone();
        resolved_repo.branch = resolved_branch;
        self.scan_dir_recursive(&scan_dir, &scan_dir, &resolved_repo, &mut skills)?;

        let _ = Self::remove_path(&temp_dir);

        Ok(skills)
    }

    /// 递归扫描目录查找 SKILL.md。
    ///
    /// 下载内容来自远端仓库，因此扫描本身也必须拒绝符号链接/junction，
    /// 并限制深度、目录数量和结果数量。
    fn scan_dir_recursive(
        &self,
        current_dir: &Path,
        base_dir: &Path,
        repo: &SkillRepo,
        skills: &mut Vec<DiscoverableSkill>,
    ) -> Result<()> {
        let mut directories = 0usize;
        self.scan_dir_recursive_with_budget(
            current_dir,
            base_dir,
            repo,
            skills,
            &mut directories,
            0,
        )
    }

    fn scan_dir_recursive_with_budget(
        &self,
        current_dir: &Path,
        base_dir: &Path,
        repo: &SkillRepo,
        skills: &mut Vec<DiscoverableSkill>,
        directories: &mut usize,
        depth: usize,
    ) -> Result<()> {
        let current_metadata = fs::symlink_metadata(current_dir)
            .with_context(|| format!("读取远端 Skill 目录失败: {}", current_dir.display()))?;
        if current_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&current_metadata)
            || !current_metadata.is_dir()
        {
            return Err(anyhow!(
                "远端 Skill 扫描路径不是普通目录: {}",
                current_dir.display()
            ));
        }
        if depth > MAX_SKILL_DIRECTORY_DEPTH {
            return Err(anyhow!(
                "远端 Skill 目录递归深度超过限制（最多 {} 层）: {}",
                MAX_SKILL_DIRECTORY_DEPTH,
                current_dir.display()
            ));
        }
        *directories = (*directories)
            .checked_add(1)
            .ok_or_else(|| anyhow!("远端 Skill 目录数量溢出"))?;
        if *directories > MAX_SKILL_DIRECTORIES {
            return Err(anyhow!(
                "远端 Skill 目录数量超过限制（最多 {} 个）",
                MAX_SKILL_DIRECTORIES
            ));
        }
        if current_dir.to_string_lossy().len() > MAX_SKILL_PATH_BYTES {
            return Err(anyhow!(
                "远端 Skill 扫描路径过长: {}",
                current_dir.display()
            ));
        }

        let skill_md = current_dir.join("SKILL.md");
        let skill_md_metadata = match fs::symlink_metadata(&skill_md) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("读取远端 Skill 的 SKILL.md 失败: {}", skill_md.display())
                })
            }
        };
        if let Some(metadata) = skill_md_metadata {
            if metadata.file_type().is_symlink() || Self::has_reparse_point(&metadata) {
                return Err(anyhow!(
                    "远端 Skill 的 SKILL.md 不能是符号链接: {}",
                    skill_md.display()
                ));
            }
            if !metadata.is_file() {
                return Err(anyhow!(
                    "远端 Skill 的 SKILL.md 不是普通文件: {}",
                    skill_md.display()
                ));
            }

            let directory = if current_dir == base_dir {
                repo.name.clone()
            } else {
                current_dir
                    .strip_prefix(base_dir)
                    .unwrap_or(current_dir)
                    .to_string_lossy()
                    .replace('\\', "/")
            };

            let doc_path = skill_md
                .strip_prefix(base_dir)
                .unwrap_or(skill_md.as_path())
                .to_string_lossy()
                .replace('\\', "/");

            let skill = self.build_skill_from_metadata(&skill_md, &directory, &doc_path, repo)?;
            if skills.len() >= MAX_DISCOVERED_SKILLS {
                return Err(anyhow!(
                    "远端仓库发现的 Skill 数量超过限制（最多 {} 个）",
                    MAX_DISCOVERED_SKILLS
                ));
            }
            skills.push(skill);

            return Ok(());
        }

        for entry in fs::read_dir(current_dir)? {
            let entry = entry?;
            let entry_name = entry.file_name();
            if entry_name.to_string_lossy() == ".git" {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("读取远端 Skill 条目失败: {}", path.display()))?;
            if metadata.file_type().is_symlink() || Self::has_reparse_point(&metadata) {
                // Scope symlink rejection to target skill subtrees (SKILL.md / copy / hash)
                // so unrelated symlinks elsewhere in the repository do not abort discovery.
                log::warn!(
                    "远端 Skill 扫描跳过非目标技能目录的符号链接或 junction: {}",
                    path.display()
                );
                continue;
            }
            if metadata.is_dir() {
                self.scan_dir_recursive_with_budget(
                    &path,
                    base_dir,
                    repo,
                    skills,
                    directories,
                    depth + 1,
                )?;
            }
        }

        Ok(())
    }

    /// 从 SKILL.md 构建技能对象
    fn build_skill_from_metadata(
        &self,
        skill_md: &Path,
        directory: &str,
        doc_path: &str,
        repo: &SkillRepo,
    ) -> Result<DiscoverableSkill> {
        let meta = self.parse_skill_metadata(skill_md)?;

        Ok(DiscoverableSkill {
            key: format!("{}/{}:{}", repo.owner, repo.name, directory),
            name: meta.name.unwrap_or_else(|| directory.to_string()),
            description: meta.description.unwrap_or_default(),
            directory: directory.to_string(),
            readme_url: Some(Self::build_skill_doc_url(
                &repo.owner,
                &repo.name,
                &repo.branch,
                doc_path,
            )),
            repo_owner: repo.owner.clone(),
            repo_name: repo.name.clone(),
            repo_branch: repo.branch.clone(),
        })
    }

    /// 解析技能元数据
    fn parse_skill_metadata(&self, path: &Path) -> Result<SkillMetadata> {
        Self::parse_skill_metadata_static(path)
    }

    /// 静态方法：解析技能元数据
    fn parse_skill_metadata_static(path: &Path) -> Result<SkillMetadata> {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("读取 SKILL.md 元数据失败: {}", path.display()))?;
        if metadata.file_type().is_symlink()
            || Self::has_reparse_point(&metadata)
            || !metadata.is_file()
        {
            return Err(anyhow!("SKILL.md 不是普通文件: {}", path.display()));
        }
        if metadata.len() > MAX_SKILL_SINGLE_FILE_BYTES {
            return Err(anyhow!(
                "SKILL.md 超过单文件大小限制（最多 {} MiB）: {}",
                MAX_SKILL_SINGLE_FILE_BYTES / (1024 * 1024),
                path.display()
            ));
        }
        let file = fs::File::open(path)
            .with_context(|| format!("打开 SKILL.md 失败: {}", path.display()))?;
        let mut bytes = Vec::new();
        file.take(MAX_SKILL_SINGLE_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("读取 SKILL.md 失败: {}", path.display()))?;
        if bytes.len() as u64 > MAX_SKILL_SINGLE_FILE_BYTES {
            return Err(anyhow!(
                "SKILL.md 超过单文件大小限制（最多 {} MiB）: {}",
                MAX_SKILL_SINGLE_FILE_BYTES / (1024 * 1024),
                path.display()
            ));
        }
        let content = String::from_utf8(bytes)
            .with_context(|| format!("SKILL.md 不是有效 UTF-8: {}", path.display()))?;
        let content = content.trim_start_matches('\u{feff}');

        let parts: Vec<&str> = content.splitn(3, "---").collect();
        if parts.len() < 3 {
            return Ok(SkillMetadata {
                name: None,
                description: None,
            });
        }

        let front_matter = parts[1].trim();
        if front_matter.is_empty() {
            return Ok(SkillMetadata {
                name: None,
                description: None,
            });
        }
        let meta: SkillMetadata = serde_yaml::from_str(front_matter)
            .with_context(|| format!("解析 SKILL.md YAML 元数据失败: {}", path.display()))?;

        Ok(meta)
    }

    fn read_skill_name_desc_strict(
        skill_md: &Path,
        fallback_name: &str,
    ) -> Result<(String, Option<String>)> {
        let meta = Self::parse_skill_metadata_static(skill_md)?;
        Ok((
            meta.name.unwrap_or_else(|| fallback_name.to_string()),
            meta.description,
        ))
    }

    /// 从 SKILL.md 读取名称和描述，不存在则用目录名兜底。
    /// 解析失败时保留兼容性回退，但必须留下明确日志，避免把损坏元数据伪装成正常数据。
    fn read_skill_name_desc(skill_md: &Path, fallback_name: &str) -> (String, Option<String>) {
        match Self::normal_file_exists(skill_md) {
            Ok(true) => match Self::parse_skill_metadata_static(skill_md) {
                Ok(meta) => (
                    meta.name.unwrap_or_else(|| fallback_name.to_string()),
                    meta.description,
                ),
                Err(error) => {
                    log::warn!(
                        "解析 Skill 元数据失败，使用目录名回退: {}: {error}",
                        skill_md.display()
                    );
                    (fallback_name.to_string(), None)
                }
            },
            Ok(false) => (fallback_name.to_string(), None),
            Err(error) => {
                log::warn!(
                    "检查 Skill 元数据文件失败，使用目录名回退: {}: {error}",
                    skill_md.display()
                );
                (fallback_name.to_string(), None)
            }
        }
    }

    /// 校验并规范化技能源路径（允许多级目录），拒绝路径穿越和绝对路径
    fn sanitize_skill_source_path(raw: &str) -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }

        let mut normalized = PathBuf::new();
        let mut has_component = false;

        for component in Path::new(trimmed).components() {
            match component {
                Component::Normal(name) => {
                    let segment = name.to_string_lossy().trim().to_string();
                    if segment.is_empty() || segment == "." || segment == ".." {
                        return None;
                    }
                    normalized.push(segment);
                    has_component = true;
                }
                Component::CurDir
                | Component::ParentDir
                | Component::RootDir
                | Component::Prefix(_) => {
                    return None;
                }
            }
        }

        has_component.then_some(normalized)
    }

    /// 校验并规范化安装目录名（最终落盘目录名，仅单段）
    fn sanitize_install_name(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }

        let path = Path::new(trimmed);
        let mut components = path.components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None) => {
                let normalized = name.to_string_lossy().trim().to_string();
                if normalized.is_empty()
                    || normalized == "."
                    || normalized == ".."
                    || normalized.starts_with('.')
                {
                    None
                } else {
                    Some(normalized)
                }
            }
            _ => None,
        }
    }

    fn validate_managed_skill_directory(directory: &str) -> Result<()> {
        if Self::sanitize_install_name(directory)
            .filter(|name| name == directory)
            .is_none()
        {
            return Err(anyhow!("Invalid managed Skill directory: {directory}"));
        }
        Ok(())
    }

    // Adapted from farion1231/cc-switch 31ef8c3a (MIT)
    /// 在目录树中查找名称匹配且包含 SKILL.md 的子目录。
    ///
    /// 用于 skills.sh 安装回退：API 只返回 skillId（如 "find-skills"），
    /// 但实际文件可能在仓库子目录中（如 "skills/find-skills"）。
    /// 先只走非隐藏目录（保持既有选择顺序）；找不到再放开点开头目录，
    /// 因为不少仓库只把技能放在 `.claude/skills/<name>`、`.agents/skills/<name>`
    /// 这类客户端目录里。`.git` 始终跳过；扫描过程中跳过无关符号链接而非中止整个仓库扫描。
    fn find_skill_dir_by_name(root: &Path, target_name: &str) -> Result<Option<PathBuf>> {
        fn walk(
            dir: &Path,
            target: &str,
            depth: usize,
            include_hidden: bool,
        ) -> Result<Option<PathBuf>> {
            if depth > 3 {
                return Ok(None);
            }
            let entries = fs::read_dir(dir)
                .with_context(|| format!("扫描 Skill 目录失败: {}", dir.display()))?;
            for entry in entries {
                let entry =
                    entry.with_context(|| format!("读取 Skill 目录条目失败: {}", dir.display()))?;
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with('.') && (!include_hidden || name_str == ".git") {
                    continue;
                }
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)
                    .with_context(|| format!("读取 Skill 目录条目失败: {}", path.display()))?;
                if metadata.file_type().is_symlink() || SkillService::has_reparse_point(&metadata) {
                    log::warn!(
                        "Skill 目录查找跳过无关符号链接或 junction: {}",
                        path.display()
                    );
                    continue;
                }
                if !metadata.is_dir() {
                    continue;
                }
                if name_str.eq_ignore_ascii_case(target)
                    && SkillService::normal_file_exists(&path.join("SKILL.md"))?
                {
                    return Ok(Some(path));
                }
                if let Some(found) = walk(&path, target, depth + 1, include_hidden)? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        }
        if let Some(found) = walk(root, target_name, 0, false)? {
            return Ok(Some(found));
        }
        walk(root, target_name, 0, true)
    }

    /// 将 discoverable skill 的目录信息重新解析为解压目录中的真实源目录。
    ///
    /// 兼容三种情况：
    /// 1. `skills/foo` 这类直接相对路径；
    /// 2. 仅持有安装名 `foo`，需要在仓库中递归查找真实目录；
    /// 3. 仓库根目录本身就是 skill，此时回退到解压根目录。
    ///
    /// 这里返回 `Result`，因为路径扫描时的权限错误、I/O 错误和不安全路径
    /// 不能被折叠成 `None`，否则上层会误报“目录不存在”并继续使用不完整结果。
    fn resolve_skill_source_dir_checked(
        root: &Path,
        raw_directory: &str,
    ) -> Result<Option<PathBuf>> {
        if !Self::normal_directory_exists(root)? {
            return Ok(None);
        }
        let Some(source_rel) = Self::sanitize_skill_source_path(raw_directory) else {
            return Ok(None);
        };
        let direct = root.join(&source_rel);
        if Self::normal_directory_exists(&direct)? {
            return Ok(Some(direct));
        }

        let Some(target_name) = source_rel
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
        else {
            return Ok(None);
        };
        if let Some(found) = Self::find_skill_dir_by_name(root, &target_name)? {
            log::info!(
                "Skill directory '{}' not found at direct path, using fallback: {}",
                target_name,
                found.display()
            );
            return Ok(Some(found));
        }

        if Self::normal_file_exists(&root.join("SKILL.md"))? {
            log::info!(
                "Skill directory '{}' not found, but SKILL.md exists at root, using repo root",
                target_name,
            );
            return Ok(Some(root.to_path_buf()));
        }

        Ok(None)
    }

    /// 去重技能列表（基于完整 key，不同仓库的同名 skill 分开显示）
    fn deduplicate_discoverable_skills(skills: &mut Vec<DiscoverableSkill>) {
        let mut seen = HashMap::new();
        skills.retain(|skill| {
            // 使用完整 key（owner/repo:directory）作为唯一标识
            // 这样不同仓库的同名 skill 会分开显示
            let unique_key = skill.key.to_lowercase();
            if let std::collections::hash_map::Entry::Vacant(e) = seen.entry(unique_key) {
                e.insert(true);
                true
            } else {
                false
            }
        });
    }

    /// 下载仓库
    pub fn validate_skill_repo(repo: &SkillRepo) -> Result<()> {
        let valid_ident = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        if !valid_ident(&repo.owner) {
            return Err(anyhow!("无效的仓库所有者名称: {}", repo.owner));
        }
        if !valid_ident(&repo.name) {
            return Err(anyhow!("无效的仓库名称: {}", repo.name));
        }
        if !repo.branch.is_empty() {
            let b = repo.branch.as_str();
            if b.len() > 200
                || b.starts_with('/')
                || b.ends_with('/')
                || b.contains("..")
                || b.contains('?')
                || b.contains('#')
                || b.contains('\\')
                || b.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(anyhow!("无效的分支名称: {}", repo.branch));
            }
        }
        Ok(())
    }

    // Adapted from farion1231/cc-switch 6313363e (MIT)
    fn download_timeout_error(repo: &SkillRepo) -> String {
        let seconds = DOWNLOAD_TOTAL_TIMEOUT.as_secs().to_string();
        format_skill_error(
            "DOWNLOAD_TIMEOUT",
            &[
                ("owner", &repo.owner),
                ("name", &repo.name),
                ("timeout", &seconds),
            ],
            Some("checkNetwork"),
        )
    }

    // Adapted from farion1231/cc-switch 6313363e (MIT)
    /// 下载仓库并套上总时长上限。停滞判定在 `download_and_extract` 里逐块做，
    /// 这里只兜底「一直有零星数据却始终下不完」的情况。
    async fn download_repo_bounded(&self, repo: &SkillRepo) -> Result<(PathBuf, String)> {
        timeout(DOWNLOAD_TOTAL_TIMEOUT, self.download_repo(repo))
            .await
            .map_err(|_| anyhow!(Self::download_timeout_error(repo)))?
    }

    // Adapted from farion1231/cc-switch 6313363e (MIT)
    /// 下载停滞的结构化错误。owner / name 由 `with_repo_context` 补上。
    fn download_stalled_error() -> anyhow::Error {
        let seconds = DOWNLOAD_STALL_TIMEOUT.as_secs().to_string();
        anyhow!(format_skill_error(
            "DOWNLOAD_STALLED",
            &[("timeout", &seconds)],
            Some("checkNetwork"),
        ))
    }

    /// 为结构化技能错误补齐仓库坐标（owner / name），非结构化错误保持原样。
    fn with_repo_context(error: anyhow::Error, repo: &SkillRepo) -> anyhow::Error {
        let raw = error.to_string();
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return error;
        };
        let Some(obj) = value.as_object_mut() else {
            return error;
        };
        if !obj.get("code").is_some_and(|v| v.is_string()) {
            return error;
        }
        let ctx = obj
            .entry("context")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let Some(map) = ctx.as_object_mut() {
            map.entry("owner".to_string())
                .or_insert_with(|| serde_json::Value::String(repo.owner.clone()));
            map.entry("name".to_string())
                .or_insert_with(|| serde_json::Value::String(repo.name.clone()));
        }
        let Ok(enriched) = serde_json::to_string(&value) else {
            return error;
        };
        if is_missing_branch_archive(&error) {
            anyhow::Error::new(BranchArchiveMissing(enriched))
        } else {
            anyhow!(enriched)
        }
    }

    async fn download_repo(&self, repo: &SkillRepo) -> Result<(PathBuf, String)> {
        Self::validate_skill_repo(repo)?;
        // The archive has no checksum and installs scripts that agents run,
        // so every redirect hop must stay on HTTPS, as for package downloads.
        let client =
            crate::proxy::http_client::get_for_download().map_err(|error| anyhow!(error))?;
        let temp_dir = tempfile::tempdir()?;
        let temp_path = temp_dir.keep();

        let mut branches = Vec::new();
        if !repo.branch.is_empty() && !repo.branch.eq_ignore_ascii_case("HEAD") {
            branches.push(repo.branch.as_str());
        }
        if !branches.contains(&"main") {
            branches.push("main");
        }
        if !branches.contains(&"master") {
            branches.push("master");
        }

        let branch = Self::download_first_existing_branch(&branches, &temp_path, |branch| {
            let url = format!(
                "https://github.com/{}/{}/archive/refs/heads/{}.zip",
                repo.owner, repo.name, branch
            );
            let client = &client;
            let dest = temp_path.as_path();
            async move { Self::download_and_extract(client, &url, dest).await }
        })
        .await
        .map_err(|err| Self::with_repo_context(err, repo))?;
        Ok((temp_path, branch))
    }

    /// 依次尝试候选分支，只有分支归档不存在(404)时才换下一个。
    /// 失败时清理 `temp_path`。
    // Adapted from farion1231/cc-switch 83f0155f
    async fn download_first_existing_branch<F, Fut>(
        branches: &[&str],
        temp_path: &Path,
        mut fetch: F,
    ) -> Result<String>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let mut last_error = None;
        for branch in branches {
            match fetch((*branch).to_string()).await {
                Ok(()) => return Ok((*branch).to_string()),
                Err(e) => {
                    // 每个候选分支必须使用干净目录，避免失败分支的残留条目污染下一次解压。
                    let _ = Self::remove_path(temp_path);
                    if !is_missing_branch_archive(&e) {
                        return Err(e);
                    }
                    last_error = Some(e);
                    Self::ensure_normal_directory(temp_path)?;
                }
            }
        }

        let _ = Self::remove_path(temp_path);
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("所有分支下载失败")))
    }

    // Adapted from farion1231/cc-switch a5fd82b6 (MIT)
    /// 打开下载到的归档，先校验 ZIP 魔数再交给 `ZipArchive::new`。
    /// 不兼容 GitHub 归档接口的站点常对未知路径返回 200 HTML 网页，映射为结构化
    /// `ARCHIVE_INVALID` 错误（非 404，不触发无效分支回退）。
    fn open_downloaded_archive<R: Read + Seek>(mut reader: R) -> Result<zip::ZipArchive<R>> {
        let invalid_archive = |reason: &str| {
            log::warn!("下载到的内容不是 ZIP 归档: {reason}");
            anyhow!(format_skill_error(
                "ARCHIVE_INVALID",
                &[],
                Some("checkRepoUrl"),
            ))
        };

        let mut magic = [0u8; 4];
        if let Err(err) = reader.read_exact(&mut magic) {
            return Err(invalid_archive(&format!("读取 ZIP 文件头失败: {err}")));
        }
        let valid_magic = matches!(&magic, b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08");
        if !valid_magic {
            return Err(invalid_archive(&format!("无效的 ZIP 魔数: {magic:02x?}")));
        }
        if let Err(err) = reader.seek(SeekFrom::Start(0)) {
            return Err(invalid_archive(&format!("重置 ZIP 读取位置失败: {err}")));
        }
        zip::ZipArchive::new(reader).map_err(|e| invalid_archive(&e.to_string()))
    }

    // Adapted from farion1231/cc-switch 6313363e, a5fd82b6 (MIT)
    /// 下载并解压 ZIP
    async fn download_and_extract(client: &reqwest::Client, url: &str, dest: &Path) -> Result<()> {
        let response = timeout(DOWNLOAD_STALL_TIMEOUT, client.get(url).send())
            .await
            .map_err(|_| Self::download_stalled_error())??;
        if !response.status().is_success() {
            return Err(archive_download_status_error(response.status().as_u16()));
        }

        if response
            .content_length()
            .is_some_and(|length| length > MAX_SKILL_ARCHIVE_BYTES)
        {
            return Err(anyhow!(
                "Skill 压缩包超过限制（最多 {} MiB）",
                MAX_SKILL_ARCHIVE_BYTES / (1024 * 1024)
            ));
        }

        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = timeout(DOWNLOAD_STALL_TIMEOUT, stream.next())
            .await
            .map_err(|_| Self::download_stalled_error())?
        {
            let chunk = chunk?;
            let next_len = bytes
                .len()
                .checked_add(chunk.len())
                .ok_or_else(|| anyhow!("Skill 压缩包大小溢出"))?;
            if next_len as u64 > MAX_SKILL_ARCHIVE_BYTES {
                return Err(anyhow!(
                    "Skill 压缩包超过限制（最多 {} MiB）",
                    MAX_SKILL_ARCHIVE_BYTES / (1024 * 1024)
                ));
            }
            bytes.extend_from_slice(&chunk);
        }

        let archive = Self::open_downloaded_archive(Cursor::new(bytes))?;
        Self::extract_opened_zip_archive(archive, dest, true)
    }

    /// 使用统一资源预算解压 ZIP。GitHub 归档会去掉最外层仓库目录，
    /// 本地 ZIP 则保留原始相对路径。
    fn extract_zip_archive<R: Read + Seek>(reader: R, dest: &Path, strip_root: bool) -> Result<()> {
        let archive = zip::ZipArchive::new(reader)?;
        Self::extract_opened_zip_archive(archive, dest, strip_root)
    }

    fn extract_opened_zip_archive<R: Read + Seek>(
        mut archive: zip::ZipArchive<R>,
        dest: &Path,
        strip_root: bool,
    ) -> Result<()> {
        if archive.is_empty() {
            return Err(anyhow!(format_skill_error(
                "EMPTY_ARCHIVE",
                &[],
                Some("checkZipContent"),
            )));
        }
        if archive.len() > MAX_SKILL_ARCHIVE_ENTRIES {
            return Err(anyhow!(
                "Skill 压缩包条目数量超过限制（最多 {} 个）",
                MAX_SKILL_ARCHIVE_ENTRIES
            ));
        }

        let root_path = if strip_root {
            let first_path = {
                let first = archive.by_index(0)?;
                first
                    .enclosed_name()
                    .ok_or_else(|| anyhow!("Skill ZIP 包含不安全路径"))?
            };
            first_path
                .components()
                .next()
                .and_then(|component| match component {
                    Component::Normal(name) => Some(PathBuf::from(name)),
                    _ => None,
                })
                .ok_or_else(|| anyhow!("Skill ZIP 缺少有效根目录"))?
        } else {
            PathBuf::new()
        };

        Self::ensure_normal_directory(dest)?;
        // Windows paths are case-insensitive. Track archive paths using the
        // platform's collision semantics so `foo/SKILL.md` and
        // `Foo/SKILL.md` cannot overwrite the same extracted file.
        let mut seen_paths: HashSet<String> = HashSet::new();
        let mut symlinks = Vec::new();
        let mut archive_total = 0u64;
        let mut output_budget = CopyBudget::default();

        for index in 0..archive.len() {
            let mut file = archive.by_index(index)?;
            let file_name = file.name()?.into_owned();
            if let Some(reason) = portable_archive_name_error(&file_name) {
                return Err(anyhow!(reason));
            }
            let enclosed = file
                .enclosed_name()
                .ok_or_else(|| anyhow!("Skill ZIP 包含不安全路径"))?;

            let relative = if strip_root {
                if enclosed == root_path {
                    continue;
                }
                enclosed
                    .strip_prefix(&root_path)
                    .map(Path::to_path_buf)
                    .map_err(|_| anyhow!("Skill ZIP 条目不在统一根目录下"))?
            } else {
                enclosed
            };

            if relative.as_os_str().is_empty() {
                continue;
            }
            if relative.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                return Err(anyhow!("Skill ZIP 包含路径穿越条目"));
            }
            if relative.to_string_lossy().len() > MAX_SKILL_PATH_BYTES {
                return Err(anyhow!("Skill ZIP 条目路径过长"));
            }

            let outpath = dest.join(&relative);
            let path_key = Self::archive_path_key(&relative);
            if !outpath.starts_with(dest) || !seen_paths.insert(path_key) {
                return Err(anyhow!("Skill ZIP 包含重复、大小写冲突或越界条目"));
            }

            let uncompressed_size = file.size();
            archive_total = archive_total
                .checked_add(uncompressed_size)
                .ok_or_else(|| anyhow!("Skill ZIP 解压大小溢出"))?;
            if archive_total > MAX_SKILL_TOTAL_BYTES {
                return Err(anyhow!(
                    "Skill ZIP 解压总大小超过限制（最多 {} MiB）",
                    MAX_SKILL_TOTAL_BYTES / (1024 * 1024)
                ));
            }
            if uncompressed_size > MAX_SKILL_SINGLE_FILE_BYTES {
                return Err(anyhow!(
                    "Skill ZIP 单文件超过限制（最多 {} MiB）: {}",
                    MAX_SKILL_SINGLE_FILE_BYTES / (1024 * 1024),
                    relative.display()
                ));
            }
            let compressed_size = file.compressed_size();
            if compressed_size == 0 {
                if uncompressed_size != 0 {
                    return Err(anyhow!("Skill ZIP 包含无效压缩大小"));
                }
            } else if uncompressed_size
                > compressed_size.saturating_mul(MAX_SKILL_COMPRESSION_RATIO)
            {
                return Err(anyhow!("Skill ZIP 压缩比超过安全限制"));
            }

            if file.is_symlink() {
                if symlinks.len() >= MAX_SKILL_SYMLINKS {
                    return Err(anyhow!(
                        "Skill ZIP 符号链接数量超过限制（最多 {} 个）",
                        MAX_SKILL_SYMLINKS
                    ));
                }
                let mut target_bytes = Vec::new();
                let mut limited = (&mut file).take((MAX_SKILL_PATH_BYTES + 1) as u64);
                limited.read_to_end(&mut target_bytes)?;
                if target_bytes.len() > MAX_SKILL_PATH_BYTES {
                    return Err(anyhow!("Skill ZIP 符号链接目标过长"));
                }
                let target = String::from_utf8(target_bytes)
                    .map_err(|_| anyhow!("Skill ZIP 符号链接目标不是有效 UTF-8"))?
                    .trim()
                    .to_string();
                if target.is_empty() || Path::new(&target).is_absolute() {
                    return Err(anyhow!("Skill ZIP 包含无效符号链接目标"));
                }
                symlinks.push((outpath, target));
            } else if file.is_dir() {
                Self::ensure_normal_directory(&outpath)?;
            } else {
                if let Some(parent) = outpath.parent() {
                    Self::ensure_normal_directory(parent)?;
                }
                match fs::symlink_metadata(&outpath) {
                    Ok(metadata)
                        if metadata.file_type().is_symlink()
                            || Self::has_reparse_point(&metadata)
                            || metadata.is_dir() =>
                    {
                        return Err(anyhow!(
                            "Skill ZIP 目标路径不是普通文件: {}",
                            outpath.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                let mut outfile = fs::File::create(&outpath)?;
                let remaining_total = MAX_SKILL_TOTAL_BYTES.saturating_sub(output_budget.bytes);
                let max_read = uncompressed_size
                    .min(MAX_SKILL_SINGLE_FILE_BYTES)
                    .min(remaining_total)
                    .saturating_add(1);
                let mut limited = (&mut file).take(max_read);
                let copied = std::io::copy(&mut limited, &mut outfile)?;
                if copied != uncompressed_size
                    || copied > MAX_SKILL_SINGLE_FILE_BYTES
                    || copied > remaining_total
                {
                    let _ = fs::remove_file(&outpath);
                    return Err(anyhow!(
                        "Skill ZIP 文件大小校验失败: {}",
                        relative.display()
                    ));
                }
                output_budget.reserve(&outpath, copied)?;
            }
        }

        Self::resolve_symlinks_in_dir(dest, &symlinks, &mut output_budget)?;
        Ok(())
    }

    fn archive_path_key(path: &Path) -> String {
        #[cfg(any(windows, target_os = "macos"))]
        {
            path.to_string_lossy().replace('\\', "/").to_lowercase()
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            path.to_string_lossy().replace('\\', "/")
        }
    }

    /// 递归复制目录，并对文件数量、单文件大小、总大小和符号链接做统一限制。
    fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<()> {
        let mut budget = CopyBudget::default();
        Self::copy_dir_recursive_with_budget(src, dest, &mut budget, 0)
    }

    fn copy_dir_recursive_with_budget(
        src: &Path,
        dest: &Path,
        budget: &mut CopyBudget,
        depth: usize,
    ) -> Result<()> {
        let source_metadata = fs::symlink_metadata(src)?;
        if source_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&source_metadata)
            || !source_metadata.is_dir()
        {
            return Err(anyhow!("Skill 源路径不是普通目录: {}", src.display()));
        }
        if src.to_string_lossy().len() > MAX_SKILL_PATH_BYTES
            || dest.to_string_lossy().len() > MAX_SKILL_PATH_BYTES
        {
            return Err(anyhow!("Skill 路径过长"));
        }
        budget.reserve_directory(src, depth)?;
        Self::ensure_normal_directory(dest)?;

        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let path = entry.path();
            let dest_path = dest.join(entry.file_name());
            if dest_path.to_string_lossy().len() > MAX_SKILL_PATH_BYTES {
                return Err(anyhow!("Skill 路径过长: {}", dest_path.display()));
            }

            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || Self::has_reparse_point(&metadata) {
                return Err(anyhow!(
                    "Skill 目录包含未解析符号链接或 junction: {}",
                    path.display()
                ));
            }
            if metadata.is_dir() {
                Self::copy_dir_recursive_with_budget(&path, &dest_path, budget, depth + 1)?;
            } else if metadata.is_file() {
                let size = metadata.len();
                budget.reserve(&path, size)?;
                fs::copy(&path, &dest_path)?;
            } else {
                return Err(anyhow!(
                    "Skill 目录包含不支持的文件类型: {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    fn stage_directory_copy(
        source: &Path,
        parent: &Path,
        name: &str,
    ) -> Result<(PathBuf, PathBuf)> {
        Self::ensure_normal_directory(parent)?;
        let staging_dir = tempfile::Builder::new()
            .prefix(".chimera-skill-stage-")
            .tempdir_in(parent)?;
        let staging_root = staging_dir.keep();
        let staged = staging_root.join(Self::sanitize_backup_segment(name));
        if let Err(error) = Self::copy_dir_recursive(source, &staged) {
            let _ = Self::remove_path(&staging_root);
            return Err(error);
        }
        Ok((staged, staging_root))
    }

    fn unique_sibling_path(parent: &Path, name: &str, suffix: &str) -> Result<PathBuf> {
        let base_nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let safe_name = Self::sanitize_backup_segment(name);
        for attempt in 0u128..64 {
            let nonce = base_nonce.saturating_add(attempt);
            let candidate = parent.join(format!(
                ".{}-{}-{}-{}",
                safe_name,
                suffix,
                std::process::id(),
                nonce
            ));
            match fs::symlink_metadata(&candidate) {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("检查临时 Skill 路径失败: {}", candidate.display())
                    })
                }
            }
        }
        Err(anyhow!(
            "无法生成未占用的临时 Skill 路径: {}",
            parent.display()
        ))
    }

    fn commit_new_directory(staged: &Path, dest: &Path) -> Result<()> {
        match fs::symlink_metadata(dest) {
            Ok(_) => return Err(anyhow!("Skill 目标目录已存在: {}", dest.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 Skill 目标目录失败: {}", dest.display()))
            }
        }
        fs::rename(staged, dest).with_context(|| {
            format!(
                "提交 Skill 目录失败: {} -> {}",
                staged.display(),
                dest.display()
            )
        })
    }

    fn swap_staged_directory(staged: &Path, dest: &Path) -> Result<Option<PathBuf>> {
        Self::swap_staged_directory_inner(staged, dest, true)
    }

    fn swap_staged_directory_inner(
        staged: &Path,
        dest: &Path,
        require_skill: bool,
    ) -> Result<Option<PathBuf>> {
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("Invalid skill destination: {}", dest.display()))?;
        Self::ensure_normal_directory(parent)?;

        let staged_metadata = fs::symlink_metadata(staged)
            .with_context(|| format!("读取 staged Skill 目录失败: {}", staged.display()))?;
        if staged_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&staged_metadata)
            || !staged_metadata.is_dir()
        {
            return Err(anyhow!(
                "Invalid staged skill directory: {}",
                staged.display()
            ));
        }

        let existing = match fs::symlink_metadata(dest) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取 Skill 目标目录失败: {}", dest.display()))
            }
        };
        if existing.as_ref().is_some_and(|metadata| {
            metadata.file_type().is_symlink()
                || Self::has_reparse_point(metadata)
                || !metadata.is_dir()
        }) {
            return Err(anyhow!(
                "Skill destination is not a normal directory: {}",
                dest.display()
            ));
        }
        if existing.is_some() {
            let name = dest
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| anyhow!("Invalid skill destination: {}", dest.display()))?;
            // 更新只允许替换已经被识别为 Skill 的普通目录；不要把任意用户目录
            // 当作 DB 记录对应的 Skill 并递归移走。
            if require_skill {
                Self::validate_sync_source_dir(dest, name)?;
            }
            Self::validate_normal_directory_tree(dest)?;
        }

        let backup = if existing.is_some() {
            let name = dest
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("skill");
            let backup = Self::unique_sibling_path(parent, name, "previous")?;
            fs::rename(dest, &backup)
                .with_context(|| format!("备份旧 Skill 目录失败: {}", dest.display()))?;
            Some(backup)
        } else {
            None
        };

        if let Err(error) = fs::rename(staged, dest) {
            if let Some(previous) = &backup {
                if let Err(restore_error) = fs::rename(previous, dest) {
                    return Err(anyhow!(
                        "替换 Skill 目录失败: {error}; 恢复旧目录也失败: {restore_error}"
                    ));
                }
            }
            return Err(error).with_context(|| {
                format!(
                    "替换 Skill 目录失败: {} -> {}",
                    staged.display(),
                    dest.display()
                )
            });
        }
        Ok(backup)
    }

    fn restore_swapped_directory(dest: &Path, backup: Option<&Path>) -> Result<()> {
        match fs::symlink_metadata(dest) {
            Ok(_) => Self::remove_path(dest)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取待恢复 Skill 目录失败: {}", dest.display()))
            }
        }
        if let Some(previous) = backup {
            fs::rename(previous, dest).with_context(|| {
                format!(
                    "恢复旧 Skill 目录失败: {} -> {}",
                    previous.display(),
                    dest.display()
                )
            })?;
        }
        Ok(())
    }

    fn remove_ssot_with_recovery(
        skill: &InstalledSkill,
        dest: &Path,
        backup: Option<&Path>,
        apps: &[AppType],
        remove: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        if let Err(error) = remove(dest) {
            let rollback = Self::recover_uninstall(skill, dest, backup, apps);
            return Err(anyhow!("删除 SSOT Skill 失败，已尝试先恢复 SSOT 再恢复投影（rollback={rollback:?}）: {error}"));
        }
        Ok(())
    }

    fn recover_uninstall(
        skill: &InstalledSkill,
        dest: &Path,
        backup: Option<&Path>,
        apps: &[AppType],
    ) -> Vec<String> {
        let Some(backup) = backup else {
            return vec!["ssot: 卸载备份不存在，拒绝从可能残缺的源恢复投影".into()];
        };
        if let Err(error) = Self::restore_skill_from_backup_to_ssot(backup, dest) {
            return vec![format!(
                "ssot: {error}; 未恢复应用投影，独立备份保留于 {}",
                backup.display()
            )];
        }
        Self::restore_removed_app_projections(skill, apps)
    }

    fn restore_skill_from_backup_to_ssot(backup_path: &Path, dest: &Path) -> Result<()> {
        if !Self::normal_directory_exists(backup_path)? {
            return Err(anyhow!(
                "卸载备份不是普通目录，无法恢复 SSOT: {}",
                backup_path.display()
            ));
        }
        let source = backup_path.join("skill");
        if !Self::normal_directory_exists(&source)?
            || !Self::normal_file_exists(&source.join("SKILL.md"))?
        {
            return Err(anyhow!(
                "卸载备份缺少有效 Skill 内容，无法恢复 SSOT: {}",
                backup_path.display()
            ));
        }

        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("Invalid SSOT Skill destination: {}", dest.display()))?;
        Self::ensure_normal_directory(parent)?;
        let (staged, staging_root) =
            Self::stage_directory_copy(&source, parent, &Self::skill_name_from_path(dest)?)?;
        // Swap instead of recursively removing the partial tree a second time.
        let previous = match Self::swap_staged_directory_inner(&staged, dest, false) {
            Ok(previous) => previous,
            Err(error) => {
                let cleanup = Self::remove_path(&staging_root).err();
                return Err(anyhow!(
                    "从卸载备份恢复 SSOT 失败（cleanup={cleanup:?}）: {error}"
                ));
            }
        };
        if let Some(previous) = previous {
            if let Err(error) = Self::remove_path(&previous) {
                log::warn!(
                    "SSOT 已恢复，残缺旧目录保留于 {}: {error}",
                    previous.display()
                );
            }
        }
        if let Err(cleanup_error) = Self::remove_path(&staging_root) {
            log::warn!(
                "SSOT 已从卸载备份恢复，但临时目录 {} 清理失败: {}",
                staging_root.display(),
                cleanup_error
            );
        }
        Ok(())
    }

    fn skill_name_from_path(path: &Path) -> Result<String> {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("Skill 路径缺少有效目录名: {}", path.display()))
    }

    fn restore_removed_app_projections(skill: &InstalledSkill, apps: &[AppType]) -> Vec<String> {
        let mut errors = Vec::new();
        for app in apps {
            if !skill.apps.is_enabled_for(app) {
                continue;
            }
            if let Err(error) = Self::sync_managed_to_app_dir(&skill.directory, app) {
                errors.push(format!("{app:?}: {error}"));
            }
        }
        errors
    }

    fn resolve_uninstall_backup_source(skill: &InstalledSkill) -> Result<Option<PathBuf>> {
        Self::validate_managed_skill_directory(&skill.directory)?;
        let ssot_path = Self::get_ssot_dir()?.join(&skill.directory);
        if Self::normal_directory_exists(&ssot_path)? {
            return Ok(Some(ssot_path));
        }

        for app in AppType::all() {
            let app_dir = match Self::get_app_skills_dir(&app) {
                Ok(dir) => dir,
                Err(_) => continue,
            };
            let candidate = app_dir.join(&skill.directory);
            // Adapted from farion1231/cc-switch bdbc9604 (MIT):
            // 符号链接/junction（含受管副本已删除时的悬空链接）只是投影而非物理备份源，
            // 跳过后交给 remove_from_app_locked 校验并清理（外部链接仍会被拒绝并保留）。
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() => continue,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("读取 Skill 备份候选目录失败: {}", candidate.display())
                    })
                }
            }
            if Self::normal_directory_exists(&candidate)? {
                return Ok(Some(candidate));
            }
        }

        Ok(None)
    }

    fn sanitize_backup_segment(segment: &str) -> String {
        let sanitized = segment
            .chars()
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
                _ => '-',
            })
            .collect::<String>()
            .trim_matches('-')
            .to_string();

        if sanitized.is_empty() {
            "skill".to_string()
        } else {
            sanitized
        }
    }

    fn cleanup_old_skill_backups(dir: &Path) -> Result<()> {
        let mut entries = fs::read_dir(dir)?
            .map(|entry| {
                let entry = entry?;
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)
                    .with_context(|| format!("读取 Skill 备份元数据失败: {}", path.display()))?;
                if metadata.file_type().is_symlink()
                    || Self::has_reparse_point(&metadata)
                    || !metadata.is_dir()
                {
                    return Err(anyhow!(
                        "Skill 备份目录包含非普通目录，拒绝清理: {}",
                        path.display()
                    ));
                }
                Self::validate_normal_directory_tree(&path)?;
                let modified = metadata
                    .modified()
                    .with_context(|| format!("读取 Skill 备份修改时间失败: {}", path.display()))?;
                Ok((path, modified))
            })
            .collect::<Result<Vec<_>>>()?;

        if entries.len() <= SKILL_BACKUP_RETAIN_COUNT {
            return Ok(());
        }

        entries.sort_by_key(|(_, modified)| *modified);
        let remove_count = entries.len().saturating_sub(SKILL_BACKUP_RETAIN_COUNT);

        for (path, _) in entries.into_iter().take(remove_count) {
            Self::remove_path(&path)?;
        }

        Ok(())
    }

    fn backup_path_for_id(backup_id: &str) -> Result<PathBuf> {
        // Backup IDs are generated as ordinary single path segments. Keep the
        // same invariant when the ID comes back from the UI/API: accepting "."
        // would resolve to the backup root and make delete_backup(".") remove
        // every backup.
        let valid = !backup_id.is_empty()
            && backup_id == backup_id.trim()
            && backup_id != "."
            && backup_id != ".."
            && backup_id.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
            })
            && !backup_id.ends_with('.');
        if !valid {
            return Err(anyhow!("Invalid backup id: {backup_id}"));
        }

        Ok(Self::get_backup_dir()?.join(backup_id))
    }

    fn read_backup_metadata(backup_path: &Path) -> Result<SkillBackupMetadata> {
        let metadata_path = backup_path.join("meta.json");
        let content = fs::read_to_string(&metadata_path)
            .with_context(|| format!("failed to read {}", metadata_path.display()))?;
        serde_json::from_str(&content)
            .with_context(|| format!("failed to parse {}", metadata_path.display()))
    }

    fn require_update_backup(skill: &InstalledSkill, download_dir: &Path) -> Result<()> {
        let backup = Self::create_uninstall_backup(skill).and_then(|path| {
            path.ok_or_else(|| anyhow!("No existing Skill directory could be backed up"))
        });
        if let Err(error) = backup {
            let cleanup_error = Self::remove_path(download_dir).err();
            return Err(anyhow!(
                "更新 Skill 前备份失败，已中止更新（temp_cleanup={cleanup_error:?}）: {error:#}"
            ));
        }
        Ok(())
    }

    fn create_uninstall_backup(skill: &InstalledSkill) -> Result<Option<PathBuf>> {
        Self::validate_managed_skill_directory(&skill.directory)?;
        let Some(source_path) = Self::resolve_uninstall_backup_source(skill)? else {
            log::warn!(
                "Skill {} 卸载前未找到可备份的目录，将跳过备份",
                skill.directory
            );
            return Ok(None);
        };

        let backup_root = Self::get_backup_dir()?;
        let timestamp = Utc::now().format("%Y%m%d_%H%M%S");
        let slug = Self::sanitize_backup_segment(&skill.directory);
        let mut backup_path = backup_root.join(format!("{timestamp}_{slug}"));
        let mut counter = 1;
        loop {
            match fs::symlink_metadata(&backup_path) {
                Ok(_) => {
                    backup_path = backup_root.join(format!("{timestamp}_{slug}_{counter}"));
                    counter += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("检查 Skill 备份目标失败: {}", backup_path.display())
                    });
                }
            }
        }

        let write_backup = || -> Result<()> {
            let skill_backup_dir = backup_path.join("skill");
            Self::copy_dir_recursive(&source_path, &skill_backup_dir)?;

            let metadata = SkillBackupMetadata {
                skill: skill.clone(),
                backup_created_at: Utc::now().timestamp(),
                source_path: source_path.to_string_lossy().to_string(),
            };
            let metadata_path = backup_path.join("meta.json");
            let metadata_json = serde_json::to_string_pretty(&metadata)
                .context("failed to serialize skill backup metadata")?;
            fs::write(&metadata_path, metadata_json)
                .with_context(|| format!("failed to write {}", metadata_path.display()))?;
            Ok(())
        };

        if let Err(err) = write_backup() {
            let _ = Self::remove_path(&backup_path);
            return Err(err);
        }

        if let Err(err) = Self::cleanup_old_skill_backups(&backup_root) {
            log::warn!("清理旧 Skill 备份失败: {err:#}");
        }

        log::info!(
            "Skill {} 已在卸载前备份到 {}",
            skill.name,
            backup_path.display()
        );

        Ok(Some(backup_path))
    }

    /// 解析 ZIP 中的符号链接：将目标内容复制到 symlink 位置。
    /// 不创建真实符号链接，且只允许目标留在归档根目录内。
    fn resolve_symlinks_in_dir(
        base_dir: &Path,
        symlinks: &[(PathBuf, String)],
        budget: &mut CopyBudget,
    ) -> Result<()> {
        let canonical_base = base_dir
            .canonicalize()
            .unwrap_or_else(|_| base_dir.to_path_buf());
        let mut pending = symlinks.to_vec();

        for _ in 0..=MAX_SKILL_SYMLINKS {
            if pending.is_empty() {
                return Ok(());
            }
            let mut next = Vec::new();
            let mut progressed = false;

            for (link_path, target) in pending {
                let parent = link_path.parent().unwrap_or(base_dir);
                let resolved = match parent.join(&target).canonicalize() {
                    Ok(path) => path,
                    Err(_) => {
                        next.push((link_path, target));
                        continue;
                    }
                };

                if !resolved.starts_with(&canonical_base) {
                    return Err(anyhow!(
                        "Skill ZIP 符号链接目标超出仓库范围: {} -> {}",
                        link_path.display(),
                        target
                    ));
                }
                if !link_path.starts_with(base_dir) {
                    return Err(anyhow!(
                        "Skill ZIP 符号链接路径越界: {}",
                        link_path.display()
                    ));
                }

                if resolved.is_dir() {
                    Self::copy_dir_recursive_with_budget(&resolved, &link_path, budget, 0)?;
                } else if resolved.is_file() {
                    let metadata = fs::metadata(&resolved)?;
                    budget.reserve(&resolved, metadata.len())?;
                    if let Some(parent) = link_path.parent() {
                        Self::ensure_normal_directory(parent)?;
                    }
                    match fs::symlink_metadata(&link_path) {
                        Ok(metadata)
                            if metadata.file_type().is_symlink()
                                || Self::has_reparse_point(&metadata)
                                || metadata.is_dir() =>
                        {
                            return Err(anyhow!(
                                "Skill ZIP 符号链接目标覆盖了非普通文件: {}",
                                link_path.display()
                            ));
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                    fs::copy(&resolved, link_path)?;
                } else {
                    return Err(anyhow!("Skill ZIP 符号链接目标不是普通文件或目录"));
                }
                progressed = true;
            }

            if next.is_empty() {
                return Ok(());
            }
            if !progressed {
                return Err(anyhow!("Skill ZIP 包含无法解析或循环符号链接"));
            }
            pending = next;
        }

        Err(anyhow!("Skill ZIP 符号链接解析超过限制"))
    }

    // ========== 从 ZIP 文件安装 ==========

    /// 从本地 ZIP 文件安装 Skills
    ///
    /// 流程：
    /// 1. 解压 ZIP 到临时目录
    /// 2. 扫描目录查找包含 SKILL.md 的技能
    /// 3. 复制到 SSOT 并保存到数据库
    /// 4. 同步到当前应用目录
    pub fn install_from_zip(
        db: &Arc<Database>,
        zip_path: &Path,
        current_app: &AppType,
    ) -> Result<Vec<InstalledSkill>> {
        let _guard = lock_skill_mutation()?;
        let temp_dir = Self::extract_local_zip(zip_path)?;
        let skill_dirs = match Self::scan_skills_in_dir(&temp_dir) {
            Ok(dirs) => dirs,
            Err(error) => {
                let _ = Self::remove_path(&temp_dir);
                return Err(error);
            }
        };

        if skill_dirs.is_empty() {
            let _ = Self::remove_path(&temp_dir);
            return Err(anyhow!(format_skill_error(
                "NO_SKILLS_IN_ZIP",
                &[],
                Some("checkZipContent"),
            )));
        }

        let ssot_dir = Self::get_ssot_dir()?;
        let existing_skills = db.get_all_installed_skills()?;
        let zip_stem = zip_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string());
        let mut seen_names = HashSet::new();
        let mut prepared = Vec::new();

        // 先全量解析和预校验，不在发现后续错误时留下前面已安装的条目。
        for skill_dir in skill_dirs {
            let skill_md = skill_dir.join("SKILL.md");
            let meta = match Self::parse_skill_metadata_static(&skill_md) {
                Ok(meta) => meta,
                Err(error) => {
                    let cleanup_error = Self::remove_path(&temp_dir).err();
                    return Err(anyhow!(
                        "解析 ZIP 中的 SKILL.md 失败，已尝试清理临时目录（cleanup={cleanup_error:?}）: {error}"
                    ));
                }
            };
            let dir_name = skill_dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let install_name =
                if skill_dir == temp_dir || dir_name.is_empty() || dir_name.starts_with('.') {
                    meta.name
                        .as_deref()
                        .and_then(Self::sanitize_install_name)
                        .or_else(|| zip_stem.as_deref().and_then(Self::sanitize_install_name))
                } else {
                    Self::sanitize_install_name(&dir_name)
                        .or_else(|| meta.name.as_deref().and_then(Self::sanitize_install_name))
                        .or_else(|| zip_stem.as_deref().and_then(Self::sanitize_install_name))
                };
            let install_name = match install_name {
                Some(name) => name,
                None => {
                    let _ = Self::remove_path(&temp_dir);
                    return Err(anyhow!(format_skill_error(
                        "INVALID_SKILL_DIRECTORY",
                        &[("zip", &zip_path.display().to_string())],
                        Some("checkZipContent"),
                    )));
                }
            };
            if !seen_names.insert(install_name.to_lowercase()) {
                let _ = Self::remove_path(&temp_dir);
                return Err(anyhow!("ZIP 中包含重复的 Skill 目录: {}", install_name));
            }

            if let Some(existing) = existing_skills
                .values()
                .find(|skill| skill.directory.eq_ignore_ascii_case(&install_name))
            {
                log::warn!(
                    "Skill directory '{}' already exists (from {}), skipping",
                    install_name,
                    existing.id
                );
                continue;
            }

            let dest = ssot_dir.join(&install_name);
            if fs::symlink_metadata(&dest).is_ok() {
                let _ = Self::remove_path(&temp_dir);
                return Err(anyhow!(
                    "Skill 目标目录已存在但没有对应数据库记录，拒绝覆盖: {}",
                    dest.display()
                ));
            }

            let (name, description) = (
                meta.name.unwrap_or_else(|| install_name.clone()),
                meta.description,
            );
            prepared.push(PreparedZipSkill {
                source: skill_dir,
                install_name,
                name,
                description,
            });
        }

        if prepared.is_empty() {
            let _ = Self::remove_path(&temp_dir);
            return Ok(Vec::new());
        }

        let batch_dir = tempfile::Builder::new()
            .prefix(".chimera-skill-batch-")
            .tempdir_in(&ssot_dir)?;
        let batch_root = batch_dir.keep();
        let mut staged = Vec::new();
        for item in prepared {
            let stage = batch_root.join(&item.install_name);
            if let Err(error) = Self::copy_dir_recursive(&item.source, &stage) {
                let _ = Self::remove_path(&batch_root);
                let _ = Self::remove_path(&temp_dir);
                return Err(error);
            }
            staged.push((item, stage));
        }

        let mut committed: Vec<(InstalledSkill, PathBuf)> = Vec::new();
        let rollback = |committed: &[(InstalledSkill, PathBuf)]| -> Vec<String> {
            let mut errors = Vec::new();
            for (skill, dest) in committed {
                if let Err(error) = db.delete_skill(&skill.id) {
                    errors.push(format!("db {}: {error}", skill.id));
                }
                if let Err(error) = Self::remove_path(dest) {
                    errors.push(format!("ssot {}: {error}", dest.display()));
                }
                if let Err(error) = Self::remove_from_app_locked(&skill.directory, current_app) {
                    errors.push(format!("app {}: {error}", skill.directory));
                }
            }
            errors
        };

        for (item, stage) in staged {
            let dest = ssot_dir.join(&item.install_name);
            if let Err(error) = Self::commit_new_directory(&stage, &dest) {
                let rollback_errors = rollback(&committed);
                let batch_cleanup = Self::remove_path(&batch_root).err();
                let temp_cleanup = Self::remove_path(&temp_dir).err();
                return Err(anyhow!(
                    "提交批量安装的 Skill 目录失败，已尝试回滚（rollback={rollback_errors:?}, batch_cleanup={batch_cleanup:?}, temp_cleanup={temp_cleanup:?}）: {error}"
                ));
            }

            let content_hash = match Self::compute_dir_hash(&dest) {
                Ok(hash) => Some(hash),
                Err(error) => {
                    let ssot_cleanup = Self::remove_path(&dest).err();
                    let rollback_errors = rollback(&committed);
                    let batch_cleanup = Self::remove_path(&batch_root).err();
                    let temp_cleanup = Self::remove_path(&temp_dir).err();
                    return Err(anyhow!(
                        "批量安装 Skill 后计算内容哈希失败，已尝试回滚（ssot_cleanup={ssot_cleanup:?}, rollback={rollback_errors:?}, batch_cleanup={batch_cleanup:?}, temp_cleanup={temp_cleanup:?}）: {error}"
                    ));
                }
            };

            let skill = InstalledSkill {
                id: format!("local:{}", item.install_name),
                name: item.name,
                description: item.description,
                directory: item.install_name,
                repo_owner: None,
                repo_name: None,
                repo_branch: None,
                readme_url: None,
                apps: SkillApps::only(current_app),
                installed_at: chrono::Utc::now().timestamp(),
                content_hash,
                updated_at: 0,
            };

            if let Err(error) = db.save_skill(&skill) {
                let ssot_cleanup = Self::remove_path(&dest).err();
                let rollback_errors = rollback(&committed);
                let batch_cleanup = Self::remove_path(&batch_root).err();
                let temp_cleanup = Self::remove_path(&temp_dir).err();
                return Err(anyhow!(
                    "保存批量安装的 Skill 记录失败，已尝试回滚（ssot_cleanup={ssot_cleanup:?}, rollback={rollback_errors:?}, batch_cleanup={batch_cleanup:?}, temp_cleanup={temp_cleanup:?}）: {error}"
                ));
            }
            committed.push((skill, dest));
        }

        let mut installed = Vec::with_capacity(committed.len());
        for (skill, _) in &committed {
            if let Err(error) = Self::sync_to_app_dir_internal(&skill.directory, current_app) {
                let rollback_errors = rollback(&committed);
                let batch_cleanup = Self::remove_path(&batch_root).err();
                let temp_cleanup = Self::remove_path(&temp_dir).err();
                return Err(anyhow!(
                    "批量安装 Skill 同步失败，已尝试回滚（rollback={rollback_errors:?}, batch_cleanup={batch_cleanup:?}, temp_cleanup={temp_cleanup:?}）: {error}"
                ));
            }
            log::info!(
                "Skill {} installed from ZIP, enabled for {:?}",
                skill.name,
                current_app
            );
            installed.push(skill.clone());
        }

        let _ = Self::remove_path(&batch_root);
        let _ = Self::remove_path(&temp_dir);
        Ok(installed)
    }

    /// 解压本地 ZIP 文件到临时目录。
    fn extract_local_zip(zip_path: &Path) -> Result<PathBuf> {
        let file =
            crate::security_limits::open_limited_regular_file(zip_path, MAX_SKILL_ARCHIVE_BYTES)
                .with_context(|| format!("Failed to open ZIP file: {}", zip_path.display()))?;
        let temp_dir = tempfile::tempdir()?;
        let temp_path = temp_dir.path().to_path_buf();

        if let Err(error) = Self::extract_zip_archive(file, &temp_path, false) {
            let _ = Self::remove_path(&temp_path);
            return Err(error)
                .with_context(|| format!("Failed to extract ZIP file: {}", zip_path.display()));
        }

        let kept_path = temp_dir.keep();
        Ok(kept_path)
    }

    /// 递归扫描目录查找包含 SKILL.md 的技能目录。
    ///
    /// 扫描只接受普通目录/普通文件，不跟随符号链接或 junction，并限制
    /// 递归深度、目录数量和发现数量，避免恶意 ZIP 造成资源消耗或路径逃逸。
    fn scan_skills_in_dir(dir: &Path) -> Result<Vec<PathBuf>> {
        let mut skill_dirs = Vec::new();
        let mut directories = 0usize;
        Self::scan_skills_recursive_with_budget(dir, &mut skill_dirs, &mut directories, 0)?;
        Ok(skill_dirs)
    }

    fn scan_skills_recursive_with_budget(
        current: &Path,
        results: &mut Vec<PathBuf>,
        directories: &mut usize,
        depth: usize,
    ) -> Result<()> {
        let current_metadata = fs::symlink_metadata(current)
            .with_context(|| format!("读取 Skill 扫描目录失败: {}", current.display()))?;
        if current_metadata.file_type().is_symlink()
            || Self::has_reparse_point(&current_metadata)
            || !current_metadata.is_dir()
        {
            return Err(anyhow!("Skill 扫描路径不是普通目录: {}", current.display()));
        }
        if depth > MAX_SKILL_DIRECTORY_DEPTH {
            return Err(anyhow!(
                "Skill ZIP 目录递归深度超过限制（最多 {} 层）: {}",
                MAX_SKILL_DIRECTORY_DEPTH,
                current.display()
            ));
        }
        *directories = (*directories)
            .checked_add(1)
            .ok_or_else(|| anyhow!("Skill ZIP 目录数量溢出"))?;
        if *directories > MAX_SKILL_DIRECTORIES {
            return Err(anyhow!(
                "Skill ZIP 目录数量超过限制（最多 {} 个）",
                MAX_SKILL_DIRECTORIES
            ));
        }
        if current.to_string_lossy().len() > MAX_SKILL_PATH_BYTES {
            return Err(anyhow!("Skill ZIP 扫描路径过长: {}", current.display()));
        }

        let skill_md = current.join("SKILL.md");
        let skill_md_metadata = match fs::symlink_metadata(&skill_md) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("读取 Skill ZIP 的 SKILL.md 失败: {}", skill_md.display())
                })
            }
        };
        if let Some(metadata) = skill_md_metadata {
            if metadata.file_type().is_symlink() || Self::has_reparse_point(&metadata) {
                return Err(anyhow!(
                    "Skill ZIP 的 SKILL.md 不能是符号链接: {}",
                    skill_md.display()
                ));
            }
            if metadata.is_file() {
                if results.len() >= MAX_DISCOVERED_SKILLS {
                    return Err(anyhow!(
                        "ZIP 中发现的 Skill 数量超过限制（最多 {} 个）",
                        MAX_DISCOVERED_SKILLS
                    ));
                }
                results.push(current.to_path_buf());
                // 找到后不再递归子目录（一个 skill 目录）。
                return Ok(());
            }
            return Err(anyhow!(
                "Skill ZIP 的 SKILL.md 不是普通文件: {}",
                skill_md.display()
            ));
        }

        let entries = fs::read_dir(current)
            .with_context(|| format!("读取 Skill 扫描目录失败: {}", current.display()))?;
        for entry in entries {
            let entry = entry?;
            let dir_name = entry.file_name().to_string_lossy().to_string();
            // Descend into known hidden skill client roots (`.claude`, `.agents`),
            // while skipping `.git` and other dotfiles/dotdirs.
            if dir_name.starts_with('.') && !matches!(dir_name.as_str(), ".claude" | ".agents") {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("读取 Skill 扫描条目失败: {}", path.display()))?;
            if metadata.file_type().is_symlink() || Self::has_reparse_point(&metadata) {
                // Scope symlink rejection to target skill subtrees (SKILL.md / copy / hash)
                // so unrelated symlinks outside skill directories do not abort the repo scan.
                log::warn!(
                    "Skill ZIP 扫描跳过非目标技能目录的符号链接或 junction: {}",
                    path.display()
                );
                continue;
            }
            if metadata.is_dir() {
                Self::scan_skills_recursive_with_budget(&path, results, directories, depth + 1)?;
            }
        }

        Ok(())
    }

    // ========== 仓库管理（保留原有逻辑）==========

    /// 列出仓库
    pub fn list_repos(&self, store: &SkillStore) -> Vec<SkillRepo> {
        store.repos.clone()
    }

    /// 添加仓库
    pub fn add_repo(&self, store: &mut SkillStore, repo: SkillRepo) -> Result<()> {
        if let Some(pos) = store
            .repos
            .iter()
            .position(|r| r.owner == repo.owner && r.name == repo.name)
        {
            store.repos[pos] = repo;
        } else {
            store.repos.push(repo);
        }

        Ok(())
    }

    /// 删除仓库
    pub fn remove_repo(&self, store: &mut SkillStore, owner: String, name: String) -> Result<()> {
        store
            .repos
            .retain(|r| !(r.owner == owner && r.name == name));

        Ok(())
    }
}

// ========== 迁移支持 ==========

/// 从 lock 文件信息构建 skill 的 ID、仓库字段和 readme URL
///
/// 返回 (id, repo_owner, repo_name, repo_branch, readme_url)
fn build_repo_info_from_lock(
    lock: &HashMap<String, LockRepoInfo>,
    dir_name: &str,
) -> (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    match lock.get(dir_name) {
        Some(info) => {
            let branch = info.branch.clone();
            let url_branch = branch.clone().unwrap_or_else(|| "HEAD".to_string());
            // 优先使用 lock 文件中的 skillPath，否则回退到 dir_name/SKILL.md
            let fallback = format!("{dir_name}/SKILL.md");
            let doc_path = info.skill_path.as_deref().unwrap_or(&fallback);
            let url = Some(SkillService::build_skill_doc_url(
                &info.owner,
                &info.repo,
                &url_branch,
                doc_path,
            ));
            (
                format!("{}/{}:{dir_name}", info.owner, info.repo),
                Some(info.owner.clone()),
                Some(info.repo.clone()),
                branch,
                url,
            )
        }
        None => (format!("local:{dir_name}"), None, None, None, None),
    }
}

/// 将 lock 文件中发现的仓库转换为去重后的数据库记录。
fn repos_from_lock(
    lock: &HashMap<String, LockRepoInfo>,
    directories: impl Iterator<Item = impl AsRef<str>>,
) -> Vec<SkillRepo> {
    let mut repos = Vec::new();
    let mut added = HashSet::new();

    for dir_name in directories {
        if let Some(info) = lock.get(dir_name.as_ref()) {
            let key = (info.owner.clone(), info.repo.clone());
            if added.insert(key) {
                repos.push(SkillRepo {
                    owner: info.owner.clone(),
                    name: info.repo.clone(),
                    // 未知分支时使用 HEAD 语义，后续下载会回退到 main/master。
                    branch: info.branch.clone().unwrap_or_else(|| "HEAD".to_string()),
                    enabled: true,
                });
            }
        }
    }

    repos
}

/// 首次启动迁移：扫描应用目录，重建数据库
pub fn migrate_skills_to_ssot(db: &Arc<Database>) -> Result<usize> {
    let _guard = lock_skill_mutation()?;
    let ssot_dir = SkillService::get_ssot_dir()?;
    let mut created_ssot_paths = Vec::new();

    let result: Result<usize> = (|| {
        let agents_lock = parse_agents_lock();
        let (has_snapshot, snapshot): (bool, Vec<LegacySkillMigrationRow>) = match db
            .get_setting("skills_ssot_migration_snapshot")?
        {
            Some(value) if !value.trim().is_empty() => (
                true,
                serde_json::from_str(&value)
                    .with_context(|| "解析 skills 迁移快照失败；拒绝在快照损坏时重构用户选择")?,
            ),
            _ => (false, Vec::new()),
        };
        let mut discovered: HashMap<String, SkillApps> = HashMap::new();

        if has_snapshot {
            for row in &snapshot {
                SkillService::validate_managed_skill_directory(&row.directory)
                    .with_context(|| format!("迁移快照包含非法 Skill 目录: {}", row.directory))?;
                let app = row
                    .app_type
                    .parse::<AppType>()
                    .with_context(|| format!("迁移快照包含未知应用类型: {}", row.app_type))?;
                discovered
                    .entry(row.directory.clone())
                    .or_default()
                    .set_enabled_for(&app, true);
            }
        }

        // 扫描各应用目录；目录读取和结构检查失败时终止迁移，不能静默漏掉 Skill。
        for app in AppType::all() {
            let app_dir = SkillService::get_app_skills_dir(&app)
                .with_context(|| format!("解析 {:?} Skill 目录失败", app))?;

            if !SkillService::normal_directory_exists(&app_dir)? {
                continue;
            }
            let entries = fs::read_dir(&app_dir)
                .with_context(|| format!("读取 {:?} Skill 目录失败: {}", app, app_dir.display()))?;

            for entry in entries {
                let entry = entry.with_context(|| {
                    format!("遍历 {:?} Skill 目录失败: {}", app, app_dir.display())
                })?;
                let path = entry.path();
                if !SkillService::normal_directory_exists(&path)? {
                    continue;
                }

                let dir_name = entry.file_name().to_string_lossy().to_string();
                if dir_name.starts_with('.')
                    || SkillService::validate_managed_skill_directory(&dir_name).is_err()
                {
                    continue;
                }
                if !SkillService::normal_file_exists(&path.join("SKILL.md"))? {
                    continue;
                }
                if has_snapshot && !discovered.contains_key(&dir_name) {
                    continue;
                }

                // 复制到 SSOT；失败时由外层统一清理本次新建目录。
                let ssot_path = ssot_dir.join(&dir_name);
                if !SkillService::normal_directory_exists(&ssot_path)? {
                    created_ssot_paths.push(ssot_path.clone());
                    SkillService::copy_dir_recursive(&path, &ssot_path).with_context(|| {
                        format!("迁移 Skill 到 SSOT 失败: {}", ssot_path.display())
                    })?;
                }

                if !has_snapshot {
                    discovered
                        .entry(dir_name)
                        .or_default()
                        .set_enabled_for(&app, true);
                }
            }
        }

        // 先完成所有目录、元数据和哈希校验，再修改数据库；避免清空数据库后中途失败。
        let mut rebuilt_skills = Vec::with_capacity(discovered.len());
        for (directory, apps) in &discovered {
            let ssot_path = ssot_dir.join(directory);
            let skill_md = ssot_path.join("SKILL.md");

            let (name, description) =
                SkillService::read_skill_name_desc_strict(&skill_md, directory)?;
            let (id, repo_owner, repo_name, repo_branch, readme_url) =
                build_repo_info_from_lock(&agents_lock, directory);
            let content_hash = SkillService::compute_dir_hash(&ssot_path).map_err(|error| {
                anyhow!(
                    "迁移 Skill 时计算内容哈希失败: {}: {error}",
                    ssot_path.display()
                )
            })?;

            rebuilt_skills.push(InstalledSkill {
                id,
                name,
                description,
                directory: directory.clone(),
                repo_owner,
                repo_name,
                repo_branch,
                readme_url,
                apps: apps.clone(),
                installed_at: chrono::Utc::now().timestamp(),
                content_hash: Some(content_hash),
                updated_at: 0,
            });
        }

        let repos = repos_from_lock(
            &agents_lock,
            discovered.keys().map(|directory| directory.as_str()),
        );
        db.apply_skills_and_repos_atomic(
            &rebuilt_skills,
            &repos,
            true,
            Some("skills_ssot_migration_snapshot"),
        )
        .context("提交 Skills 迁移事务失败")?;

        Ok(rebuilt_skills.len())
    })();

    match result {
        Ok(count) => {
            log::info!("Skills 迁移完成，共 {count} 个");
            Ok(count)
        }
        Err(error) => {
            let cleanup_errors = SkillService::cleanup_paths(&created_ssot_paths);
            if cleanup_errors.is_empty() {
                Err(error)
            } else {
                Err(anyhow!(
                    "Skills 迁移失败: {error}；清理新 SSOT 时另有失败: {}",
                    cleanup_errors.join("; ")
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_skill(dir: &Path, name: &str) {
        fs::create_dir_all(dir).expect("create skill dir");
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Test skill\n---\n"),
        )
        .expect("write SKILL.md");
    }

    #[test]
    fn interpreter_artifacts_do_not_change_the_skill_hash() {
        let root = tempdir().unwrap();
        let skill = root.path().join("skill");
        write_skill(&skill, "artifact-free");
        fs::write(skill.join("run.py"), "print('hi')\n").unwrap();

        // The two hash calibers are intentionally distinct (the import hash also
        // feeds each file length), so each is compared against itself.
        let dir_before = SkillService::compute_dir_hash(&skill).unwrap();
        let import_before = SkillService::compute_import_hash(&skill).unwrap();
        assert_ne!(
            dir_before, import_before,
            "update-check and import hashes are different calibers by construction"
        );

        // Python leaves these behind the first time the Skill's script runs.
        fs::create_dir_all(skill.join("__pycache__")).unwrap();
        fs::write(
            skill.join("__pycache__/run.cpython-312.pyc"),
            b"\x00compiled",
        )
        .unwrap();
        fs::write(skill.join("legacy.pyo"), b"\x00pyo").unwrap();

        assert_eq!(
            SkillService::compute_dir_hash(&skill).unwrap(),
            dir_before,
            "__pycache__/*.pyc must not drift the update-check hash"
        );
        assert_eq!(
            SkillService::compute_import_hash(&skill).unwrap(),
            import_before,
            "interpreter artifacts must not make an import look like a different Skill"
        );
    }

    pub(super) fn link_skill_directory(target: &Path, link: &Path) {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let output = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link.components().collect::<PathBuf>())
                .arg(target.components().collect::<PathBuf>())
                .creation_flags(0x08000000)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn linked_local_skill_roots_can_be_scanned_and_imported_without_relaxing_writes() {
        let _home = crate::services::live_backup::tests::TempHome::new();
        crate::settings::reload_settings().unwrap();
        let home = crate::config::get_home_dir();
        let shared = home.join("shared-skills");
        write_skill(&shared.join("linked-skill"), "Linked Skill");
        let claude = home.join(".claude").join("skills");
        let agents = home.join(".agents").join("skills");
        link_skill_directory(&shared, &claude);
        link_skill_directory(&shared, &agents);
        let database = Arc::new(Database::memory().unwrap());
        let rows = SkillService::scan_unmanaged(&database).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].found_in.contains(&"claude".to_string()));
        assert!(rows[0].found_in.contains(&"agents".to_string()));
        assert!(!home.join(".chimera-plus-plus/skills").exists());
        let imported = SkillService::import_from_apps(
            &database,
            vec![ImportSkillSelection {
                source_path: None,
                content_hash: None,
                directory: "linked-skill".to_string(),
                apps: SkillApps::default(),
            }],
        )
        .unwrap();
        assert_eq!(imported.len(), 1);
        assert!(SkillService::scan_unmanaged(&database).unwrap().is_empty());
        assert!(shared.join("linked-skill/SKILL.md").exists());
        assert!(SkillService::ensure_normal_directory(&claude).is_err());
        assert!(SkillService::ensure_normal_directory(&agents).is_err());
        assert!(SkillService::remove_from_app("absent-skill", &AppType::Claude).is_ok());
        assert!(SkillService::remove_from_app("linked-skill", &AppType::Claude).is_err());
        assert!(shared.join("linked-skill/SKILL.md").exists());
    }

    #[test]
    #[serial_test::serial]
    fn import_rejects_distinct_sources_even_when_added_after_scan() {
        let _home = crate::services::live_backup::tests::TempHome::new();
        crate::settings::reload_settings().unwrap();
        let home = crate::config::get_home_dir();
        let shared = home.join("shared-skills");
        write_skill(&shared.join("same-name"), "Shared Skill");
        link_skill_directory(&shared, &home.join(".claude/skills"));
        link_skill_directory(&shared, &home.join(".agents/skills"));
        let database = Arc::new(Database::memory().unwrap());
        let rows = SkillService::scan_unmanaged(&database).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].found_in.contains(&"claude".to_string()));
        assert!(rows[0].found_in.contains(&"agents".to_string()));

        // 新来源在扫描后出现，导入边界也必须阻止歧义，不能只依赖 UI。
        let other = home.join(".codex/skills/same-name");
        write_skill(&other, "Other Skill");
        let error = SkillService::import_from_apps(
            &database,
            vec![ImportSkillSelection {
                source_path: None,
                content_hash: None,
                directory: "same-name".to_string(),
                apps: SkillApps::default(),
            }],
        )
        .unwrap_err();
        assert!(error.to_string().contains("存在不同内容的来源"));
        assert!(database.get_all_installed_skills().unwrap().is_empty());
        assert!(!SkillService::ssot_path().join("same-name").exists());
        assert!(fs::read_to_string(other.join("SKILL.md"))
            .unwrap()
            .contains("Other Skill"));
        assert!(fs::read_to_string(shared.join("same-name/SKILL.md"))
            .unwrap()
            .contains("Shared Skill"));

        let rows = SkillService::scan_unmanaged(&database).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.directory == "same-name"));
        let shared_row = rows.iter().find(|row| row.name == "Shared Skill").unwrap();
        assert!(shared_row.found_in.contains(&"claude".to_string()));
        assert!(shared_row.found_in.contains(&"agents".to_string()));
        assert_eq!(
            rows.iter()
                .find(|row| row.name == "Other Skill")
                .unwrap()
                .found_in,
            vec!["codex".to_string()]
        );
    }

    #[test]
    fn resolved_scan_roots_still_reject_unsafe_children_and_invalid_roots() {
        let temp = tempdir().unwrap();
        let shared = temp.path().join("shared");
        let outside = temp.path().join("outside");
        write_skill(&outside, "Outside");
        fs::create_dir_all(&shared).unwrap();
        link_skill_directory(&outside, &shared.join("nested-link"));
        let alias = temp.path().join("alias");
        link_skill_directory(&shared, &alias);
        let resolved = SkillService::resolve_scan_root(&alias).unwrap().unwrap();
        assert!(SkillService::normal_directory_exists(&resolved.join("nested-link")).is_err());
        assert!(SkillService::resolve_scan_root(&temp.path().join("absent"))
            .unwrap()
            .is_none());
        fs::write(temp.path().join("file"), "not a directory").unwrap();
        assert!(SkillService::resolve_scan_root(&temp.path().join("file")).is_err());
    }

    #[test]
    // serial：与 backup/s3_sync/deeplink 等同样读写进程级 CC_SWITCH_TEST_HOME 的测试互斥，
    // EnvGuard 只负责恢复不提供互斥。
    #[serial_test::serial]
    fn get_app_skills_dir_honors_test_home_override() {
        // 回归：曾直呼 dirs::home_dir() 绕过 CC_SWITCH_TEST_HOME——Unix 上碰巧跟 $HOME
        // 一致所以测试能过，Windows 上 dirs 走 Known Folder API，测试隔离整体失效
        // （tests/skill_sync.rs 扫到 runner 真实用户目录）。
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
                    None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
                }
            }
        }
        let temp = tempdir().expect("tempdir");
        let _guard = EnvGuard(std::env::var_os("CC_SWITCH_TEST_HOME"));
        std::env::set_var("CC_SWITCH_TEST_HOME", temp.path());

        let dir =
            SkillService::get_app_skills_dir(&AppType::Claude).expect("resolve claude skills dir");
        assert!(
            dir.starts_with(temp.path()),
            "skills dir must live under the overridden test home, got {}",
            dir.display()
        );
    }

    #[test]
    fn resolve_skill_source_dir_returns_repo_root_for_root_level_skill() {
        let temp = tempdir().expect("tempdir");
        write_skill(temp.path(), "Root Skill");

        let resolved =
            SkillService::resolve_skill_source_dir_checked(temp.path(), "last30days-skill-cn")
                .expect("root-level source lookup should not fail")
                .expect("root-level skill should resolve to the extracted repo root");

        assert_eq!(resolved, temp.path());
    }

    #[test]
    fn resolve_skill_source_dir_returns_direct_nested_directory_when_present() {
        let temp = tempdir().expect("tempdir");
        let nested = temp.path().join("skills").join("nested-skill");
        write_skill(&nested, "Nested Skill");

        let resolved =
            SkillService::resolve_skill_source_dir_checked(temp.path(), "skills/nested-skill")
                .expect("nested source lookup should not fail")
                .expect("nested skill should resolve from its relative source path");

        assert_eq!(resolved, nested);
    }

    #[test]
    fn resolve_skill_source_dir_falls_back_to_matching_install_name() {
        let temp = tempdir().expect("tempdir");
        let nested = temp.path().join("skills").join("nested-skill");
        write_skill(&nested, "Nested Skill");

        let resolved = SkillService::resolve_skill_source_dir_checked(temp.path(), "nested-skill")
            .expect("fallback source lookup should not fail")
            .expect("install name should fall back to the matching discovered skill directory");

        assert_eq!(resolved, nested);
    }

    #[test]
    fn backup_path_for_id_rejects_root_and_path_like_ids() {
        for invalid in [".", "..", "", " ", "foo/bar", "foo\\bar", "foo:bar", "foo."] {
            assert!(
                SkillService::backup_path_for_id(invalid).is_err(),
                "backup id should be rejected: {invalid:?}"
            );
        }
    }

    #[test]
    fn replace_dest_with_copy_rejects_empty_source_without_touching_existing_dest() {
        let temp = tempdir().expect("tempdir");
        let source = temp.path().join("source-skill");
        let dest = temp.path().join("app-skills").join("source-skill");
        fs::create_dir_all(&source).expect("create empty source");
        write_skill(&dest, "Existing Skill");

        let err = SkillService::replace_dest_with_copy(&source, &dest, "source-skill")
            .expect_err("empty source should not replace existing app skill");

        assert!(
            err.to_string().contains("SKILL.md"),
            "unexpected error: {err:#}"
        );
        assert!(
            dest.join("SKILL.md").is_file(),
            "existing destination skill should be preserved"
        );
    }

    #[test]
    fn portable_archive_name_error_catches_dangerous_names() {
        assert!(portable_archive_name_error("con .txt").is_some());
        assert!(portable_archive_name_error("aux .png").is_some());
        assert!(portable_archive_name_error("dir/nul .json").is_some());
        assert!(portable_archive_name_error("conin$.txt").is_some());
        assert!(portable_archive_name_error("clock$").is_some());
        assert!(portable_archive_name_error("file?.txt").is_some());
        assert!(portable_archive_name_error("bad*name").is_some());
        assert!(portable_archive_name_error("dir/name\0evil").is_some());
        assert!(portable_archive_name_error("dir/name:stream").is_some());
        assert!(portable_archive_name_error("dir\\backslash").is_some());
        assert!(portable_archive_name_error("valid/path/file.txt").is_none());
        assert!(portable_archive_name_error("skill/scripts/run.py").is_none());
    }

    /// A redirect through plain HTTP could swap the archive: it is refused
    /// before the hop is requested, and nothing is extracted.
    #[tokio::test]
    async fn skill_archive_download_refuses_a_plain_http_redirect_hop() {
        use crate::proxy::http_client::download_redirect_fixture::{start, START_URL};

        let fixture = start().await;
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("extracted");

        let error = SkillService::download_and_extract(&fixture.client, START_URL, &dest)
            .await
            .expect_err("a plain-HTTP hop must be refused");

        assert!(
            error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_redirect),
            "{error:#}"
        );
        assert_eq!(fixture.target_hits(), 0);
        assert!(!dest.exists(), "nothing may be extracted");
    }

    #[test]
    fn only_a_404_archive_status_counts_as_a_missing_branch() {
        assert!(is_missing_branch_archive(&archive_download_status_error(
            404
        )));
        for status in [403, 429, 500, 502] {
            assert!(!is_missing_branch_archive(&archive_download_status_error(
                status
            )));
        }
        assert!(!is_missing_branch_archive(&anyhow!("operation timed out")));
        // 包装成 BranchArchiveMissing 后,用户看到的文案不变。
        assert_eq!(
            archive_download_status_error(404).to_string(),
            anyhow!(format_skill_error(
                "DOWNLOAD_FAILED",
                &[("status", "404")],
                Some("http404")
            ))
            .to_string()
        );
    }

    #[tokio::test]
    async fn branch_fallback_stops_at_the_first_non_404_error() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("extracted");
        fs::create_dir_all(&dest).expect("create dest");
        let mut tried = Vec::new();

        let error = SkillService::download_first_existing_branch(
            &["dev", "main", "master"],
            &dest,
            |branch| {
                tried.push(branch);
                async { Err::<(), _>(anyhow!("operation timed out")) }
            },
        )
        .await
        .expect_err("a timeout must be reported");

        assert_eq!(error.to_string(), "operation timed out");
        assert_eq!(tried, vec!["dev".to_string()]);
        assert!(!dest.exists(), "temp dir is cleaned up on failure");
    }

    #[tokio::test]
    async fn branch_fallback_tries_the_next_branch_after_a_404() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("extracted");
        fs::create_dir_all(&dest).expect("create dest");
        let mut tried = Vec::new();

        let branch = SkillService::download_first_existing_branch(
            &["dev", "main", "master"],
            &dest,
            |branch| {
                let missing = branch == "dev";
                tried.push(branch);
                async move {
                    if missing {
                        Err(archive_download_status_error(404))
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await
        .expect("main exists");

        assert_eq!(branch, "main");
        assert_eq!(tried, vec!["dev".to_string(), "main".to_string()]);
        assert!(
            dest.is_dir(),
            "a clean directory is kept for the next branch"
        );
    }

    #[test]
    fn repo_downloads_use_the_https_only_download_client() {
        let source = include_str!("skill.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("source before tests");
        let download = source
            .split("async fn download_repo(")
            .nth(1)
            .and_then(|rest| rest.split("\n    }\n").next())
            .expect("download_repo body");
        assert!(download.contains("crate::proxy::http_client::get_for_download()"));
        assert!(!source.contains("http_client::get()"));
    }

    // Adapted from farion1231/cc-switch 27b0a387 (MIT)
    #[cfg(windows)]
    #[test]
    fn junction_fallback_is_treated_as_a_managed_link() {
        let temp = tempdir().expect("tempdir");
        let ssot_dir = temp.path().join("ssot");
        let source = ssot_dir.join("demo");
        write_skill(&source, "demo");
        let app_dir = temp.path().join("app-skills");
        fs::create_dir_all(&app_dir).unwrap();
        let native = app_dir.join("demo");

        SkillService::create_junction(&source, &native).expect("create junction");

        assert!(SkillService::is_symlink(&native));
        assert!(native.join("SKILL.md").is_file());
        assert!(SkillService::is_symlink_to_ssot(&native, &ssot_dir));
        assert!(SkillService::validate_existing_projection_destination(&native, &ssot_dir).is_ok());

        SkillService::remove_path(&native).expect("remove junction");
        assert!(!native.exists() && !SkillService::is_symlink(&native));
        assert!(
            source.join("SKILL.md").is_file(),
            "removing the junction must not touch the managed copy"
        );

        let probe = "chimera-junction-injection-probe";
        let odd_name = format!("a&md {probe}&(1)^");
        let odd_source = ssot_dir.join(&odd_name);
        write_skill(&odd_source, "odd");
        let odd_native = app_dir.join(&odd_name);
        SkillService::create_junction(&odd_source, &odd_native)
            .expect("metacharacters stay literal");
        assert!(SkillService::is_symlink(&odd_native));
        assert!(odd_native.join("SKILL.md").is_file());
        assert!(!std::env::current_dir().unwrap().join(probe).exists());

        let percent_source = ssot_dir.join("%PATH%");
        write_skill(&percent_source, "percent");
        assert!(SkillService::create_junction(&percent_source, &app_dir.join("%PATH%")).is_err());
    }

    // Adapted from farion1231/cc-switch bdbc9604 (MIT)
    #[test]
    #[serial_test::serial]
    fn uninstall_removes_a_dangling_link_to_a_missing_managed_copy() {
        let _home = crate::services::live_backup::tests::TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let skill = InstalledSkill {
            id: "owner/repo:test-skill".into(),
            name: "test-skill".into(),
            directory: "test-skill".into(),
            description: None,
            repo_owner: Some("owner".into()),
            repo_name: Some("repo".into()),
            repo_branch: Some("main".into()),
            readme_url: None,
            apps: SkillApps::only(&AppType::Claude),
            installed_at: 0,
            content_hash: None,
            updated_at: 0,
        };
        db.save_skill(&skill).unwrap();

        let ssot_dir = SkillService::get_ssot_dir().unwrap();
        let source = ssot_dir.join("test-skill");
        let native = SkillService::get_app_skills_dir(&AppType::Claude)
            .unwrap()
            .join("test-skill");
        write_skill(&source, "managed");
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        link_skill_directory(&source, &native);
        // Remove the managed SSOT copy so the app link becomes dangling.
        fs::remove_dir_all(&source).unwrap();

        assert!(SkillService::is_symlink(&native));
        assert!(SkillService::is_symlink_to_ssot(&native, &ssot_dir));
        assert!(SkillService::link_points_to_managed_copy(&source, &source));

        SkillService::uninstall(&db, &skill.id).expect("uninstall with a missing managed copy");

        assert!(db.get_installed_skill(&skill.id).unwrap().is_none());
        assert!(
            !SkillService::is_symlink(&native),
            "dangling managed link must be removed"
        );
    }

    // Adapted from farion1231/cc-switch bdbc9604 (MIT)
    #[test]
    #[serial_test::serial]
    fn uninstall_keeps_a_dangling_link_to_another_path_when_the_managed_copy_is_missing() {
        let home = crate::services::live_backup::tests::TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let skill = InstalledSkill {
            id: "owner/repo:foreign-skill".into(),
            name: "foreign-skill".into(),
            directory: "foreign-skill".into(),
            description: None,
            repo_owner: Some("owner".into()),
            repo_name: Some("repo".into()),
            repo_branch: Some("main".into()),
            readme_url: None,
            apps: SkillApps::only(&AppType::Claude),
            installed_at: 0,
            content_hash: None,
            updated_at: 0,
        };
        db.save_skill(&skill).unwrap();

        let native = SkillService::get_app_skills_dir(&AppType::Claude)
            .unwrap()
            .join("foreign-skill");
        let elsewhere = home.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        link_skill_directory(&elsewhere, &native);
        fs::remove_dir_all(&elsewhere).unwrap();

        assert!(SkillService::uninstall(&db, &skill.id).is_err());
        assert!(db.get_installed_skill(&skill.id).unwrap().is_some());
        assert!(
            SkillService::is_symlink(&native),
            "foreign dangling link must be preserved"
        );
    }

    // Adapted from farion1231/cc-switch 6313363e (MIT)
    #[tokio::test]
    async fn stalled_download_stops_branch_fallback_and_carries_repo_coordinates() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("extracted");
        fs::create_dir_all(&dest).expect("create dest");
        let repo = SkillRepo {
            owner: "acme".into(),
            name: "skills".into(),
            branch: "main".into(),
            enabled: true,
        };
        let mut attempted = Vec::new();
        let result =
            SkillService::download_first_existing_branch(&["main", "master"], &dest, |branch| {
                attempted.push(branch.clone());
                async move {
                    if branch == "main" {
                        Err(SkillService::download_stalled_error())
                    } else {
                        Err(archive_download_status_error(404))
                    }
                }
            })
            .await
            .map_err(|err| SkillService::with_repo_context(err, &repo));

        assert_eq!(attempted, ["main"]);
        let err: serde_json::Value =
            serde_json::from_str(&result.unwrap_err().to_string()).expect("structured skill error");
        assert_eq!(err["code"], "DOWNLOAD_STALLED");
        assert_eq!(err["context"]["owner"], "acme");
        assert_eq!(err["context"]["name"], "skills");
        assert_eq!(
            err["context"]["timeout"],
            DOWNLOAD_STALL_TIMEOUT.as_secs().to_string()
        );
        assert_eq!(err["suggestion"], "checkNetwork");
    }

    // Adapted from farion1231/cc-switch 6313363e (MIT)
    #[test]
    fn total_download_timeout_reports_the_real_ceiling() {
        let repo = SkillRepo {
            owner: "acme".into(),
            name: "skills".into(),
            branch: "main".into(),
            enabled: true,
        };
        let err: serde_json::Value =
            serde_json::from_str(&SkillService::download_timeout_error(&repo))
                .expect("structured skill error");
        assert_eq!(err["code"], "DOWNLOAD_TIMEOUT");
        assert_eq!(
            err["context"]["timeout"],
            DOWNLOAD_TOTAL_TIMEOUT.as_secs().to_string()
        );
    }

    // Adapted from farion1231/cc-switch 31ef8c3a (MIT)
    #[test]
    fn resolve_skill_source_dir_finds_skill_under_hidden_client_dir() {
        let temp = tempdir().expect("tempdir");
        let hidden_skill = temp
            .path()
            .join(".claude")
            .join("skills")
            .join("ui-ux-pro-max");
        write_skill(&hidden_skill, "ui-ux-pro-max");
        write_skill(
            &temp
                .path()
                .join("cli")
                .join("assets")
                .join("skills")
                .join("brand"),
            "brand",
        );

        let resolved = SkillService::resolve_skill_source_dir_checked(temp.path(), "ui-ux-pro-max")
            .expect("hidden lookup should not fail")
            .expect("skill stored only under .claude/skills should resolve");

        assert_eq!(resolved, hidden_skill);
    }

    // Adapted from farion1231/cc-switch 31ef8c3a (MIT)
    #[test]
    fn resolve_skill_source_dir_prefers_visible_copy_over_hidden_dir() {
        let temp = tempdir().expect("tempdir");
        write_skill(
            &temp.path().join(".agents").join("skills").join("foo"),
            "foo",
        );
        let visible = temp.path().join("skills").join("foo");
        write_skill(&visible, "foo");

        let resolved = SkillService::resolve_skill_source_dir_checked(temp.path(), "foo")
            .expect("lookup should not fail")
            .expect("should resolve foo");

        assert_eq!(resolved, visible);
    }

    // Adapted from farion1231/cc-switch 31ef8c3a (MIT)
    #[test]
    fn find_skill_dir_by_name_never_enters_git_dir() {
        let temp = tempdir().expect("tempdir");
        write_skill(&temp.path().join(".git").join("foo"), "foo");

        assert!(SkillService::find_skill_dir_by_name(temp.path(), "foo")
            .unwrap()
            .is_none());
    }

    // Adapted from farion1231/cc-switch a5fd82b6 (MIT)
    #[test]
    fn downloaded_html_page_is_reported_as_invalid_archive() {
        let page = Cursor::new(b"<!DOCTYPE html><html><body>app</body></html>".to_vec());
        let err = SkillService::open_downloaded_archive(page).unwrap_err();
        let value: serde_json::Value = serde_json::from_str(&err.to_string()).unwrap();
        assert_eq!(value["code"], "ARCHIVE_INVALID");
        assert_eq!(value["suggestion"], "checkRepoUrl");
        assert!(!is_missing_branch_archive(&err));

        // Short/truncated bodies without ZIP magic bytes also produce ARCHIVE_INVALID.
        let truncated = Cursor::new(b"PK".to_vec());
        let err = SkillService::open_downloaded_archive(truncated).unwrap_err();
        let value: serde_json::Value = serde_json::from_str(&err.to_string()).unwrap();
        assert_eq!(value["code"], "ARCHIVE_INVALID");
    }

    #[test]
    fn eco15_repo_scan_skips_unrelated_symlink_while_skill_subtree_rejects_symlink() {
        let temp = tempdir().expect("tempdir");
        let repo_root = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "outside").unwrap();

        let good_skill = repo_root.join(".agents").join("skills").join("good-skill");
        write_skill(&good_skill, "Good Skill");

        // Unrelated symlink outside any skill directory must not abort repo discovery.
        let unrelated_link = repo_root.join("docs").join("linked-outside");
        link_skill_directory(&outside, &unrelated_link);

        let discovered_local = SkillService::scan_skills_in_dir(&repo_root)
            .expect("scan_skills_in_dir must skip unrelated symlinks");
        assert_eq!(discovered_local, vec![good_skill.clone()]);

        let repo = SkillRepo {
            owner: "acme".into(),
            name: "skills".into(),
            branch: "main".into(),
            enabled: true,
        };
        let mut discovered_remote = Vec::new();
        SkillService::new()
            .scan_dir_recursive(&repo_root, &repo_root, &repo, &mut discovered_remote)
            .expect("scan_dir_recursive must skip unrelated symlinks");
        assert_eq!(discovered_remote.len(), 1);
        assert_eq!(discovered_remote[0].directory, ".agents/skills/good-skill");

        assert_eq!(
            SkillService::find_skill_dir_by_name(&repo_root, "good-skill")
                .unwrap()
                .as_deref(),
            Some(good_skill.as_path())
        );

        // Symlinks inside a target skill directory MUST still be rejected on copy/hash.
        let poisoned_skill = repo_root.join("skills").join("poisoned-skill");
        write_skill(&poisoned_skill, "Poisoned Skill");
        link_skill_directory(&outside, &poisoned_skill.join("linked-dir"));
        let copy_dest = temp.path().join("copied");
        assert!(SkillService::copy_dir_recursive(&poisoned_skill, &copy_dest).is_err());
        assert!(SkillService::compute_dir_hash(&poisoned_skill).is_err());
    }
}

#[cfg(test)]
mod audit_b06_b08_tests {
    use super::*;

    #[test]
    fn source_identity_survives_scan_order_and_slash_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = SkillRepo {
            owner: "owner".into(),
            name: "repo".into(),
            branch: "feature/skills".into(),
            enabled: true,
        };
        for path in ["a/review", "b/review"] {
            let dir = root.path().join(path);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                "---\nname: review\ndescription: test\n---\n",
            )
            .unwrap();
        }
        let mut remote = Vec::new();
        SkillService::new()
            .scan_dir_recursive(root.path(), root.path(), &repo, &mut remote)
            .unwrap();
        let url = "https://github.com/owner/repo/blob/feature/skills/b/review/SKILL.md";
        for _ in 0..2 {
            assert_eq!(
                SkillService::select_update_source("review", Some(url), &repo, &remote)
                    .unwrap()
                    .directory,
                "b/review"
            );
            assert!(SkillService::select_update_source("review", None, &repo, &remote).is_err());
            remote.reverse();
        }
        remote.retain(|item| item.directory == "a/review");
        assert!(SkillService::select_update_source("review", Some(url), &repo, &remote).is_err());
        assert_eq!(
            SkillService::select_update_source("review", None, &repo, &remote)
                .unwrap()
                .directory,
            "a/review"
        );
        assert!(SkillService::select_update_source(
            "review",
            Some("https://github.com/other/repo/blob/main/a/review/SKILL.md"),
            &repo,
            &remote
        )
        .is_err());
    }

    #[test]
    fn root_skill_source_is_not_confused_with_repo_named_child() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("SKILL.md"), "---\nname: root\n---\n").unwrap();
        let repo = SkillRepo {
            owner: "o".into(),
            name: "repo".into(),
            branch: "main".into(),
            enabled: true,
        };
        fs::create_dir(root.path().join("repo")).unwrap();
        fs::write(root.path().join("repo/SKILL.md"), "---\nname: wrong\n---\n").unwrap();
        assert_eq!(
            SkillService::resolve_exact_update_source(root.path(), "SKILL.md").unwrap(),
            root.path()
        );
        assert!(
            SkillService::resolve_exact_update_source(root.path(), "missing/SKILL.md").is_err()
        );
        let mut remote = Vec::new();
        SkillService::new()
            .scan_dir_recursive(root.path(), root.path(), &repo, &mut remote)
            .unwrap();
        assert!(SkillService::select_update_source(
            "repo",
            Some("https://github.com/o/repo/blob/main/SKILL.md"),
            &repo,
            &remote
        )
        .is_ok());
    }

    #[test]
    fn projection_and_database_errors_restore_exact_previous_bytes() {
        for previously_present in [false, true] {
            for enabled in [false, true] {
                for projection_error in [false, true] {
                    let temp = tempfile::tempdir().unwrap();
                    let dest = temp.path().join("projection");
                    if previously_present {
                        fs::create_dir(&dest).unwrap();
                        fs::write(dest.join("local-edit"), b"original").unwrap();
                    }
                    let db = Database::memory().unwrap();
                    let mut apps = SkillApps::default();
                    apps.set_enabled_for(&AppType::Codex, previously_present);
                    let skill = InstalledSkill {
                        id: "audit-skill".into(),
                        name: "audit".into(),
                        directory: "audit".into(),
                        description: None,
                        repo_owner: None,
                        repo_name: None,
                        repo_branch: None,
                        readme_url: None,
                        apps,
                        installed_at: 0,
                        content_hash: None,
                        updated_at: 0,
                    };
                    db.save_skill(&skill).unwrap();
                    db.conn.lock().unwrap().execute_batch(
                        "CREATE TRIGGER reject_toggle BEFORE UPDATE ON skills BEGIN SELECT RAISE(ABORT, 'injected'); END;"
                    ).unwrap();
                    let result = SkillService::with_projection_rollback(&dest, || {
                        if enabled {
                            fs::create_dir(&dest)?;
                            fs::write(dest.join("partial"), b"new")?;
                        }
                        if projection_error {
                            return Err(anyhow!("injected projection failure"));
                        }
                        let mut apps = skill.apps.clone();
                        apps.set_enabled_for(&AppType::Codex, enabled);
                        db.update_skill_apps(&skill.id, &apps)?;
                        Ok(())
                    });
                    assert!(result.is_err());
                    if previously_present {
                        assert_eq!(fs::read(dest.join("local-edit")).unwrap(), b"original");
                        assert!(!dest.join("partial").exists());
                    } else {
                        assert!(!dest.exists());
                    }
                    assert_eq!(
                        fs::read_dir(temp.path()).unwrap().count(),
                        usize::from(previously_present)
                    );
                    assert_eq!(
                        db.get_installed_skill(&skill.id)
                            .unwrap()
                            .unwrap()
                            .apps
                            .codex,
                        previously_present
                    );
                }
            }
        }
    }

    #[test]
    fn disable_database_failure_restores_projection_and_success_removes_it() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("projection");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("SKILL.md"), b"original").unwrap();
        assert!(
            SkillService::with_projection_rollback(&dest, || Err(anyhow!("DB failure"))).is_err()
        );
        assert_eq!(fs::read(dest.join("SKILL.md")).unwrap(), b"original");
        SkillService::with_projection_rollback(&dest, || Ok(())).unwrap();
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn failed_rollback_keeps_previous_projection_and_reports_backup() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("projection");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("original"), b"original").unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("untouched"), b"untouched").unwrap();
        let error = SkillService::with_projection_rollback(&dest, || {
            fs::create_dir(&dest)?;
            std::os::unix::fs::symlink(outside.path(), dest.join("unsafe"))?;
            Err(anyhow!("injected write failure"))
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("rollback=Err"));
        let backup = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".skill-toggle-backup-")
            })
            .unwrap();
        assert!(error.contains(&backup.display().to_string()));
        assert_eq!(fs::read(backup.join("original")).unwrap(), b"original");
        assert_eq!(
            fs::read(outside.path().join("untouched")).unwrap(),
            b"untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_preserves_symlink_instead_of_copying_target() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        let dest = temp.path().join("projection");
        std::os::unix::fs::symlink(&target, &dest).unwrap();
        assert!(
            SkillService::with_projection_rollback(&dest, || Err(anyhow!("DB failure"))).is_err()
        );
        assert_eq!(fs::read_link(dest).unwrap(), target);
    }
}

#[cfg(test)]
mod audit_a05_tests {
    use super::*;
    use crate::services::live_backup::tests::TempHome;
    use serial_test::serial;

    #[test]
    #[serial]
    fn update_backup_failure_aborts_and_cleans_download_without_touching_source() {
        let home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let skill = InstalledSkill {
            id: "audit-a05".into(),
            name: "audit-a05".into(),
            directory: "audit-a05".into(),
            description: None,
            repo_owner: None,
            repo_name: None,
            repo_branch: None,
            readme_url: None,
            apps: SkillApps::default(),
            installed_at: 0,
            content_hash: None,
            updated_at: 0,
        };
        let db = Database::memory().unwrap();
        db.save_skill(&skill).unwrap();
        let source = SkillService::get_ssot_dir().unwrap().join(&skill.directory);
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "local changes").unwrap();
        let backup_root = SkillService::get_backup_dir().unwrap();
        assert!(backup_root
            .canonicalize()
            .unwrap()
            .starts_with(home.path().canonicalize().unwrap()));
        // get_backup_dir creates the directory. Remove only that empty fixture
        // directory before replacing it with a file (writing a directory is
        // PermissionDenied on Windows, before the backup gate can be exercised).
        fs::remove_dir(&backup_root).unwrap();
        // Block persistent backup while the installed directory remains writable.
        fs::write(&backup_root, "blocked").unwrap();
        let download = home.path().join("download");
        fs::create_dir(&download).unwrap();
        fs::write(download.join("SKILL.md"), "upstream").unwrap();
        let error = SkillService::require_update_backup(&skill, &download).unwrap_err();
        assert!(error.to_string().contains("备份失败"));
        assert!(!download.exists());
        assert_eq!(
            fs::read_to_string(source.join("SKILL.md")).unwrap(),
            "local changes"
        );
        assert_eq!(
            db.get_installed_skill(&skill.id)
                .unwrap()
                .unwrap()
                .content_hash,
            None
        );
        fs::write(source.join("staging-probe"), "writable").unwrap();
        fs::remove_file(&backup_root).unwrap();
        fs::create_dir(&download).unwrap();
        SkillService::require_update_backup(&skill, &download).unwrap();
        assert!(
            download.exists(),
            "successful backup leaves download for update"
        );
        let backup = fs::read_dir(&backup_root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(
            fs::read_to_string(backup.join("skill/SKILL.md")).unwrap(),
            "local changes"
        );
        assert!(backup.join("meta.json").is_file());
    }
}

#[cfg(test)]
mod audit_b03_b04_tests {
    use super::*;
    use crate::services::live_backup::tests::TempHome;
    use serial_test::serial;

    fn skill() -> InstalledSkill {
        InstalledSkill {
            id: "audit-b03".into(),
            name: "audit".into(),
            directory: "audit-b03".into(),
            description: None,
            repo_owner: None,
            repo_name: None,
            repo_branch: None,
            readme_url: None,
            apps: SkillApps::only(&AppType::Claude),
            installed_at: 0,
            content_hash: None,
            updated_at: 0,
        }
    }

    #[test]
    #[serial]
    fn lifecycle_boundary_rejects_toggle_uninstall_and_update_at_both_checkpoints() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let skill = skill();
        db.save_skill(&skill).unwrap();
        let dest = SkillService::get_ssot_dir().unwrap().join(&skill.directory);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("SKILL.md"), "old").unwrap();
        SkillService::sync_to_app_dir(&skill.directory, &AppType::Claude).unwrap();
        let projection = SkillService::get_app_skills_dir(&AppType::Claude)
            .unwrap()
            .join(&skill.directory);
        for after_backup in [false, true] {
            // Same guard held by update across download await and backup/swap.
            let guard = lock_skill_mutation().unwrap();
            if after_backup {
                SkillService::create_uninstall_backup(&skill)
                    .unwrap()
                    .unwrap();
            }
            let worker_db = db.clone();
            let id = skill.id.clone();
            std::thread::spawn(move || {
                assert!(
                    SkillService::toggle_app(&worker_db, &id, &AppType::Claude, false)
                        .unwrap_err()
                        .to_string()
                        .contains("稍后重试")
                );
                assert!(SkillService::uninstall(&worker_db, &id)
                    .unwrap_err()
                    .to_string()
                    .contains("稍后重试"));
                assert!(futures::executor::block_on(
                    SkillService::new().update_skill(&worker_db, &id)
                )
                .unwrap_err()
                .to_string()
                .contains("稍后重试"));
            })
            .join()
            .unwrap();
            assert!(
                db.get_installed_skill(&skill.id)
                    .unwrap()
                    .unwrap()
                    .apps
                    .claude
            );
            assert_eq!(fs::read(dest.join("SKILL.md")).unwrap(), b"old");
            assert_eq!(fs::read(projection.join("SKILL.md")).unwrap(), b"old");
            drop(guard);
        }
        SkillService::toggle_app(&db, &skill.id, &AppType::Claude, false).unwrap();
        assert!(
            !db.get_installed_skill(&skill.id)
                .unwrap()
                .unwrap()
                .apps
                .claude
        );
        assert!(!projection.exists());
        SkillService::uninstall(&db, &skill.id).unwrap();
        assert!(db.get_installed_skill(&skill.id).unwrap().is_none());
        assert!(!dest.exists());
        assert!(
            futures::executor::block_on(SkillService::new().update_skill(&db, &skill.id)).is_err()
        );
        assert!(!dest.exists());
    }

    #[test]
    #[serial]
    fn partial_ssot_delete_restores_independent_backup_before_projection() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let _guard = lock_skill_mutation().unwrap();
        let db = Database::memory().unwrap();
        let skill = skill();
        db.save_skill(&skill).unwrap();
        let dest = SkillService::get_ssot_dir().unwrap().join(&skill.directory);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("SKILL.md"), "complete original").unwrap();
        fs::write(dest.join("other"), "second file").unwrap();
        let backup = SkillService::create_uninstall_backup(&skill)
            .unwrap()
            .unwrap();
        let error = SkillService::remove_ssot_with_recovery(
            &skill,
            &dest,
            Some(&backup),
            &[AppType::Claude],
            |path| {
                // Fail after deletion, including SKILL.md, not before touching the tree.
                fs::remove_file(path.join("SKILL.md"))?;
                Err(anyhow!("injected partial deletion"))
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected partial deletion"));
        assert_eq!(
            fs::read(dest.join("SKILL.md")).unwrap(),
            b"complete original"
        );
        assert_eq!(fs::read(dest.join("other")).unwrap(), b"second file");
        let projection = SkillService::get_app_skills_dir(&AppType::Claude)
            .unwrap()
            .join(&skill.directory);
        assert_eq!(
            fs::read(projection.join("SKILL.md")).unwrap(),
            b"complete original"
        );
        assert_eq!(fs::read(projection.join("other")).unwrap(), b"second file");
        assert!(db.get_installed_skill(&skill.id).unwrap().is_some());
        assert!(backup.join("skill/SKILL.md").exists());
        // Failed independent-source recovery must not project the damaged SSOT.
        SkillService::remove_from_app_locked(&skill.directory, &AppType::Claude).unwrap();
        let errors = SkillService::recover_uninstall(
            &skill,
            &dest,
            Some(&backup.join("missing")),
            &[AppType::Claude],
        );
        assert!(!errors.is_empty());
        assert!(!projection.exists());
    }
}

#[cfg(test)]
mod scoped_import_regression_tests {
    use super::*;
    use crate::services::live_backup::tests::TempHome;
    use serial_test::serial;

    fn context() -> (TempHome, Arc<Database>) {
        let home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        crate::settings::update_settings(crate::settings::AppSettings {
            skill_sync_method: SyncMethod::Copy,
            ..Default::default()
        })
        .unwrap();
        (home, Arc::new(Database::memory().unwrap()))
    }

    fn write_skill(path: &Path, name: &str) {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Regression fixture\n---\n"),
        )
        .unwrap();
    }

    fn app_skill(app: &AppType, directory: &str) -> PathBuf {
        SkillService::get_app_skills_dir(app)
            .unwrap()
            .join(directory)
    }

    fn selection(
        database: &Arc<Database>,
        app: AppType,
        directory: &str,
        apps: SkillApps,
    ) -> ImportSkillSelection {
        let row = SkillService::scan_unmanaged_scoped(database, Some(app))
            .unwrap()
            .into_iter()
            .find(|row| row.directory == directory)
            .expect("scanned fixture");
        ImportSkillSelection {
            directory: row.directory,
            source_path: Some(row.path),
            content_hash: Some(row.content_hash),
            apps,
        }
    }

    fn installed(directory: &str) -> InstalledSkill {
        InstalledSkill {
            id: format!("local:{directory}"),
            name: directory.to_string(),
            directory: directory.to_string(),
            description: Some("preexisting database record".to_string()),
            repo_owner: None,
            repo_name: None,
            repo_branch: None,
            readme_url: None,
            apps: SkillApps::default(),
            installed_at: 17,
            content_hash: None,
            updated_at: 0,
        }
    }

    #[test]
    #[serial]
    fn codex_scope_excludes_other_tools_and_ssot_but_includes_agents() {
        let (home, database) = context();
        for app in AppType::all() {
            write_skill(
                &app_skill(&app, &format!("{}-only", app.as_str())),
                app.as_str(),
            );
        }
        write_skill(&home.path().join(".agents/skills/agents-only"), "Agents");
        write_skill(&SkillService::ssot_path().join("ssot-only"), "SSOT");

        for app in AppType::all() {
            let rows = SkillService::scan_unmanaged_scoped(&database, Some(app.clone())).unwrap();
            let expected_directories = if app == AppType::Codex {
                vec!["agents-only".to_string(), "codex-only".to_string()]
            } else {
                vec![format!("{}-only", app.as_str())]
            };
            assert_eq!(
                rows.iter()
                    .map(|row| row.directory.clone())
                    .collect::<Vec<_>>(),
                expected_directories,
                "scope: {app:?}"
            );
            for row in rows {
                let label = if row.directory == "agents-only" {
                    "agents"
                } else {
                    app.as_str()
                };
                assert_eq!(row.found_in, vec![label.to_string()]);
            }
        }
        let all = SkillService::scan_unmanaged(&database).unwrap();
        assert_eq!(all.len(), AppType::all().count() + 2);
        assert!(all.iter().any(|row| row.found_in == ["cc-switch"]));
    }

    #[test]
    #[serial]
    fn scoped_scan_still_excludes_managed_names_and_hidden_skill_directories() {
        let (_home, database) = context();
        for directory in ["managed", ".hidden-skill", "unmanaged"] {
            write_skill(&app_skill(&AppType::Codex, directory), directory);
        }
        database.save_skill(&installed("managed")).unwrap();
        let rows = SkillService::scan_unmanaged_scoped(&database, Some(AppType::Codex)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].directory, "unmanaged");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn one_unhashable_skill_does_not_hide_the_others() {
        let (_home, database) = context();
        for directory in ["linked", "plain"] {
            write_skill(&app_skill(&AppType::Codex, directory), directory);
        }
        let linked = app_skill(&AppType::Codex, "linked");
        std::os::unix::fs::symlink(linked.join("SKILL.md"), linked.join("alias.md")).unwrap();

        let rows = SkillService::scan_unmanaged_scoped(&database, Some(AppType::Codex)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].directory, "plain");

        let report = SkillService::scan_unmanaged_report(&database, Some(AppType::Codex)).unwrap();
        assert_eq!(report.skills.len(), 1);
        assert_eq!(
            report.skipped,
            vec![SkippedSkillDir {
                directory: "linked".to_string(),
                found_in: vec!["codex".to_string()],
                reason: "包含符号链接或 junction".to_string(),
            }]
        );
    }

    #[test]
    #[serial]
    fn scan_report_lists_oversized_skill_folders_without_their_contents() {
        let (_home, database) = context();
        for directory in ["oversized", "plain"] {
            write_skill(&app_skill(&AppType::Codex, directory), directory);
        }
        let oversized = app_skill(&AppType::Codex, "oversized");
        fs::File::create(oversized.join("payload.bin"))
            .unwrap()
            .set_len(MAX_SKILL_SINGLE_FILE_BYTES + 1)
            .unwrap();

        let report = SkillService::scan_unmanaged_report(&database, Some(AppType::Codex)).unwrap();
        assert_eq!(
            report
                .skills
                .iter()
                .map(|row| row.directory.as_str())
                .collect::<Vec<_>>(),
            ["plain"]
        );
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].directory, "oversized");
        assert_eq!(report.skipped[0].found_in, ["codex"]);
        assert_eq!(report.skipped[0].reason, "超出 Skill 大小或数量限制");
        let json = serde_json::to_value(&report.skipped).unwrap();
        assert_eq!(json[0]["foundIn"], serde_json::json!(["codex"]));
        assert!(!json.to_string().contains("payload.bin"));
        // The plain list stays what existing callers have always received.
        assert_eq!(
            serde_json::to_value(&report.skills).unwrap(),
            serde_json::to_value(
                SkillService::scan_unmanaged_scoped(&database, Some(AppType::Codex)).unwrap()
            )
            .unwrap()
        );
    }

    #[test]
    fn scan_skip_reason_never_echoes_the_error_text() {
        let io = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("读取目录失败: C:/secret/path");
        assert_eq!(SkillService::scan_skip_reason(&io), "无法读取目录或文件");
        assert_eq!(
            SkillService::scan_skip_reason(&anyhow!("Skill 路径过长: C:/x")),
            "超出 Skill 大小或数量限制"
        );
        assert_eq!(
            SkillService::scan_skip_reason(&anyhow!("something else: C:/x")),
            "内容无法校验"
        );
    }

    #[test]
    #[serial]
    fn identical_physical_copies_merge_only_when_directory_names_also_match() {
        let (home, database) = context();
        let sources = [
            app_skill(&AppType::Claude, "same-copy"),
            app_skill(&AppType::Codex, "same-copy"),
            home.path().join(".agents/skills/same-copy"),
        ];
        for path in &sources {
            write_skill(path, "Identical");
            fs::create_dir(path.join(".internal")).unwrap();
            fs::write(path.join(".internal/policy.md"), b"same hidden policy").unwrap();
            fs::write(path.join(".env"), b"same hidden config").unwrap();
        }
        let renamed = app_skill(&AppType::Gemini, "other-name");
        SkillService::copy_dir_recursive(&sources[0], &renamed).unwrap();
        let rows = SkillService::scan_unmanaged(&database).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "different directory names are not duplicates"
        );
        let merged = rows
            .iter()
            .find(|row| row.directory == "same-copy")
            .unwrap();
        assert_eq!(merged.found_in, ["agents", "claude", "codex"]);
        let canonical_paths: Vec<_> = sources
            .iter()
            .map(|path| path.canonicalize().unwrap().display().to_string())
            .collect();
        assert_eq!(&merged.path, canonical_paths.iter().min().unwrap());
        assert_eq!(
            merged.content_hash,
            rows.iter()
                .find(|row| row.directory == "other-name")
                .unwrap()
                .content_hash
        );
        assert_eq!(
            serde_json::to_value(&rows).unwrap(),
            serde_json::to_value(SkillService::scan_unmanaged(&database).unwrap()).unwrap()
        );

        let imported = SkillService::import_from_apps(
            &database,
            vec![ImportSkillSelection {
                directory: "same-copy".to_string(),
                source_path: None,
                content_hash: Some(merged.content_hash.clone()),
                apps: SkillApps::default(),
            }],
        )
        .unwrap();
        assert_eq!(imported.len(), 1);
        assert!(
            imported[0].apps.is_empty(),
            "found_in is not an enablement request"
        );
        let ssot = SkillService::ssot_path().join("same-copy");
        assert_eq!(
            SkillService::compute_import_hash(&ssot).unwrap(),
            merged.content_hash
        );
        assert_eq!(
            fs::read(ssot.join(".internal/policy.md")).unwrap(),
            b"same hidden policy"
        );
        for path in &sources {
            assert_eq!(
                SkillService::compute_import_hash(path).unwrap(),
                merged.content_hash
            );
        }
    }

    #[test]
    #[serial]
    fn hidden_file_and_hidden_directory_differences_remain_separate_variants() {
        let (_home, database) = context();
        for (directory, hidden) in [
            ("hidden-file", ".local"),
            ("hidden-directory", ".config/nested/policy.md"),
        ] {
            let left = app_skill(&AppType::Claude, directory);
            let right = app_skill(&AppType::Codex, directory);
            for (path, value) in [(&left, b"variant-a"), (&right, b"variant-b")] {
                write_skill(path, "Same visible content");
                fs::create_dir_all(path.join(hidden).parent().unwrap()).unwrap();
                fs::write(path.join(hidden), value).unwrap();
            }
            assert_eq!(
                SkillService::compute_dir_hash(&left).unwrap(),
                SkillService::compute_dir_hash(&right).unwrap(),
                "legacy update hash intentionally ignores hidden entries"
            );
            let variants: Vec<_> = SkillService::scan_unmanaged(&database)
                .unwrap()
                .into_iter()
                .filter(|row| row.directory == directory)
                .collect();
            assert_eq!(
                variants.len(),
                2,
                "{hidden} must participate in import identity"
            );
            assert_ne!(variants[0].content_hash, variants[1].content_hash);
            assert!(variants.iter().any(|row| row.found_in == ["claude"]));
            assert!(variants.iter().any(|row| row.found_in == ["codex"]));
        }
    }

    #[test]
    #[serial]
    fn explicit_source_selects_the_requested_variant_without_rewriting_other_copies() {
        let (_home, database) = context();
        let left = app_skill(&AppType::Claude, "choose-source");
        let right = app_skill(&AppType::Codex, "choose-source");
        write_skill(&left, "Claude variant");
        write_skill(&right, "Codex variant");
        fs::write(right.join(".selected"), b"selected hidden file").unwrap();
        let original_left = SkillService::compute_import_hash(&left).unwrap();
        let original_right = SkillService::compute_import_hash(&right).unwrap();
        let request = selection(
            &database,
            AppType::Codex,
            "choose-source",
            SkillApps::only(&AppType::Gemini),
        );
        let imported = SkillService::import_from_apps(&database, vec![request]).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "Codex variant");
        assert_eq!(imported[0].apps.enabled_apps(), vec![AppType::Gemini]);
        assert_eq!(
            SkillService::compute_import_hash(&left).unwrap(),
            original_left
        );
        assert_eq!(
            SkillService::compute_import_hash(&right).unwrap(),
            original_right
        );
        let ssot = SkillService::ssot_path().join("choose-source");
        assert_eq!(
            SkillService::compute_import_hash(&ssot).unwrap(),
            original_right
        );
        let projection = app_skill(&AppType::Gemini, "choose-source");
        assert_eq!(
            fs::read(projection.join(".selected")).unwrap(),
            b"selected hidden file"
        );
        assert!(projection.join(SKILL_PROJECTION_MARKER).exists());
        assert!(database
            .get_installed_skill("local:choose-source")
            .unwrap()
            .is_some());
    }

    #[test]
    #[serial]
    fn codex_selected_import_ignores_other_tools_same_name_junction() {
        let (home, database) = context();
        let source = app_skill(&AppType::Codex, "chosen-skill");
        let unrelated = home.path().join("unrelated-source");
        write_skill(&source, "Selected Codex skill");
        write_skill(&unrelated, "Unrelated skill");
        let unrelated_hash = SkillService::compute_import_hash(&unrelated).unwrap();
        super::tests::link_skill_directory(
            &unrelated,
            &app_skill(&AppType::Claude, "chosen-skill"),
        );
        let request = selection(
            &database,
            AppType::Codex,
            "chosen-skill",
            SkillApps::only(&AppType::Codex),
        );
        let imported = SkillService::import_from_apps(&database, vec![request]).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "Selected Codex skill");
        assert_eq!(imported[0].apps.enabled_apps(), vec![AppType::Codex]);
        assert_eq!(
            SkillService::compute_import_hash(&unrelated).unwrap(),
            unrelated_hash
        );
        assert_eq!(
            SkillService::compute_import_hash(&SkillService::ssot_path().join("chosen-skill"))
                .unwrap(),
            SkillService::compute_import_hash(&source).unwrap()
        );
    }

    #[test]
    #[serial]
    fn codex_selected_import_ignores_unrelated_invalid_roots() {
        let (home, database) = context();
        let source = app_skill(&AppType::Codex, "valid-codex");
        write_skill(&source, "Valid Codex skill");
        let claude_root = SkillService::get_app_skills_dir(&AppType::Claude).unwrap();
        fs::create_dir_all(claude_root.parent().unwrap()).unwrap();
        fs::write(&claude_root, b"not a directory").unwrap();
        let agents_root = home.path().join(".agents/skills");
        fs::create_dir_all(agents_root.parent().unwrap()).unwrap();
        fs::write(&agents_root, b"also not a directory").unwrap();
        let request = ImportSkillSelection {
            directory: "valid-codex".to_string(),
            source_path: Some(source.canonicalize().unwrap().display().to_string()),
            content_hash: Some(SkillService::compute_import_hash(&source).unwrap()),
            apps: SkillApps::only(&AppType::Codex),
        };
        assert!(
            SkillService::import_from_apps(
                &database,
                vec![ImportSkillSelection {
                    source_path: None,
                    ..request.clone()
                }],
            )
            .is_err(),
            "unscoped legacy discovery must still report invalid roots"
        );
        let imported = SkillService::import_from_apps(&database, vec![request]).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "Valid Codex skill");
        assert_eq!(fs::read(claude_root).unwrap(), b"not a directory");
        assert_eq!(fs::read(agents_root).unwrap(), b"also not a directory");
    }

    #[test]
    #[serial]
    fn selected_source_replaced_with_link_after_scan_is_rejected() {
        let (home, database) = context();
        let source = app_skill(&AppType::Codex, "replaced-source");
        write_skill(&source, "Original");
        let request = selection(
            &database,
            AppType::Codex,
            "replaced-source",
            SkillApps::default(),
        );
        let moved = home.path().join("moved-source");
        fs::rename(&source, &moved).unwrap();
        super::tests::link_skill_directory(&moved, &source);
        assert!(SkillService::import_from_apps(&database, vec![request]).is_err());
        assert!(database.get_all_installed_skills().unwrap().is_empty());
        assert!(!SkillService::ssot_path().join("replaced-source").exists());
        assert!(moved.join("SKILL.md").is_file());
    }

    #[test]
    #[serial]
    fn explicit_source_rejects_arbitrary_paths_and_other_trusted_skill_names() {
        let (home, database) = context();
        let source = app_skill(&AppType::Codex, "trusted-skill");
        let other_trusted = app_skill(&AppType::Claude, "different-name");
        let outside = home.path().join("not-a-tool/skills/trusted-skill");
        for path in [&source, &other_trusted, &outside] {
            write_skill(path, "Identical bytes are not authorization");
        }
        let snapshot = selection(
            &database,
            AppType::Codex,
            "trusted-skill",
            SkillApps::only(&AppType::Gemini),
        );
        for rejected in [&outside, &other_trusted, &source.join("SKILL.md")] {
            let request = ImportSkillSelection {
                source_path: Some(rejected.canonicalize().unwrap().display().to_string()),
                ..snapshot.clone()
            };
            let error = SkillService::import_from_apps(&database, vec![request]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("所选来源已不存在或不属于受信目录"),
                "{error:#}"
            );
            assert!(database.get_all_installed_skills().unwrap().is_empty());
            assert!(!SkillService::ssot_path().join("trusted-skill").exists());
            assert!(!app_skill(&AppType::Gemini, "trusted-skill").exists());
            assert_eq!(
                SkillService::compute_import_hash(&outside).unwrap(),
                snapshot.content_hash.clone().unwrap()
            );
        }
    }

    #[test]
    #[serial]
    fn explicit_source_disappearing_after_scan_does_not_fall_back_to_a_copy() {
        let (home, database) = context();
        let source = app_skill(&AppType::Codex, "disappeared");
        let fallback = app_skill(&AppType::Claude, "disappeared");
        write_skill(&source, "Same content");
        write_skill(&fallback, "Same content");
        let request = selection(
            &database,
            AppType::Codex,
            "disappeared",
            SkillApps::default(),
        );
        let moved = home.path().join("removed-source");
        fs::rename(&source, &moved).unwrap();
        let error = SkillService::import_from_apps(&database, vec![request]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("所选来源已不存在或不属于受信目录"),
            "{error:#}"
        );
        assert!(database.get_all_installed_skills().unwrap().is_empty());
        assert!(!SkillService::ssot_path().join("disappeared").exists());
        assert_eq!(
            SkillService::compute_import_hash(&fallback).unwrap(),
            SkillService::compute_import_hash(&moved).unwrap()
        );
    }

    #[test]
    #[serial]
    fn scanned_fingerprint_rejects_visible_and_hidden_only_content_changes() {
        let (_home, database) = context();
        for (directory, file) in [
            ("changed-visible", "prompt.md"),
            ("changed-hidden", ".local"),
        ] {
            let source = app_skill(&AppType::Claude, directory);
            write_skill(&source, "Mutable source");
            fs::write(source.join(file), b"before").unwrap();
            let legacy_before = SkillService::compute_dir_hash(&source).unwrap();
            let request = selection(
                &database,
                AppType::Claude,
                directory,
                SkillApps::only(&AppType::Codex),
            );
            // Same-length changes must be rejected, even when the update hash is unchanged.
            fs::write(source.join(file), b"after!").unwrap();
            if file.starts_with('.') {
                assert_eq!(
                    SkillService::compute_dir_hash(&source).unwrap(),
                    legacy_before
                );
            }
            let error = SkillService::import_from_apps(&database, vec![request]).unwrap_err();
            assert!(error.to_string().contains("在扫描后已变化"), "{error:#}");
            assert!(database.get_all_installed_skills().unwrap().is_empty());
            assert!(!SkillService::ssot_path().join(directory).exists());
            assert!(!app_skill(&AppType::Codex, directory).exists());
            assert_eq!(fs::read(source.join(file)).unwrap(), b"after!");
        }
    }

    #[test]
    #[serial]
    fn import_rejects_directory_traversal_and_absolute_directory_fields() {
        let (home, database) = context();
        let outside = home.path().join("outside");
        write_skill(&outside, "Outside");
        for directory in [
            "../outside".to_string(),
            ".".to_string(),
            outside.display().to_string(),
        ] {
            let error = SkillService::import_from_apps(
                &database,
                vec![ImportSkillSelection {
                    directory,
                    source_path: Some(outside.canonicalize().unwrap().display().to_string()),
                    content_hash: Some(SkillService::compute_import_hash(&outside).unwrap()),
                    apps: SkillApps::default(),
                }],
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("Skill 导入目录字段非法"),
                "{error:#}"
            );
            assert!(database.get_all_installed_skills().unwrap().is_empty());
            assert_eq!(fs::read_dir(SkillService::ssot_path()).unwrap().count(), 0);
        }
        assert!(outside.join("SKILL.md").is_file());
    }

    #[test]
    #[serial]
    fn duplicate_batch_selection_rolls_back_new_ssot_and_app_projection() {
        let (_home, database) = context();
        let source = app_skill(&AppType::Claude, "duplicate-batch");
        write_skill(&source, "Duplicate");
        let request = selection(
            &database,
            AppType::Claude,
            "duplicate-batch",
            SkillApps::only(&AppType::Codex),
        );
        let before = SkillService::compute_import_hash(&source).unwrap();
        let error =
            SkillService::import_from_apps(&database, vec![request.clone(), request]).unwrap_err();
        assert!(
            error.to_string().contains("同一批次重复导入 Skill"),
            "{error:#}"
        );
        assert!(database.get_all_installed_skills().unwrap().is_empty());
        assert!(!SkillService::ssot_path().join("duplicate-batch").exists());
        assert!(fs::symlink_metadata(app_skill(&AppType::Codex, "duplicate-batch")).is_err());
        assert_eq!(SkillService::compute_import_hash(&source).unwrap(), before);
    }

    #[test]
    #[serial]
    fn existing_database_directory_is_preserved_even_under_a_different_id() {
        let (_home, database) = context();
        let source = app_skill(&AppType::Claude, "reserved");
        write_skill(&source, "Candidate");
        let request = selection(
            &database,
            AppType::Claude,
            "reserved",
            SkillApps::only(&AppType::Codex),
        );
        let mut existing = installed("reserved");
        existing.id = "owner/repo:reserved".to_string();
        database.save_skill(&existing).unwrap();
        let error = SkillService::import_from_apps(&database, vec![request]).unwrap_err();
        assert!(
            error.to_string().contains("拒绝覆盖已有数据库记录的 Skill"),
            "{error:#}"
        );
        let rows = database.get_all_installed_skills().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            serde_json::to_value(rows.get(&existing.id).unwrap()).unwrap(),
            serde_json::to_value(&existing).unwrap()
        );
        assert!(!SkillService::ssot_path().join("reserved").exists());
        assert!(!app_skill(&AppType::Codex, "reserved").exists());
        assert!(source.join("SKILL.md").is_file());
    }

    #[test]
    #[serial]
    fn database_insert_failure_rolls_back_the_whole_batch_and_preserves_preexisting_data() {
        let (_home, database) = context();
        let mut requests = Vec::new();
        for directory in ["staged-first", "reject-second"] {
            let source = app_skill(&AppType::Claude, directory);
            write_skill(&source, directory);
            fs::write(source.join(".local"), directory).unwrap();
            requests.push(selection(
                &database,
                AppType::Claude,
                directory,
                SkillApps::only(&AppType::Codex),
            ));
        }
        database.save_skill(&installed("preexisting")).unwrap();
        database.conn.lock().unwrap().execute_batch(
            "INSERT INTO skill_repos (owner, name, branch, enabled) VALUES ('existing', 'repo', 'custom', 0);
             CREATE TRIGGER reject_second_import BEFORE INSERT ON skills
             WHEN NEW.directory = 'reject-second'
             BEGIN SELECT RAISE(ABORT, 'injected second import failure'); END;"
        ).unwrap();
        let before_skills =
            serde_json::to_value(database.get_all_installed_skills().unwrap()).unwrap();
        let before_repos = serde_json::to_value(database.get_skill_repos().unwrap()).unwrap();
        let error = SkillService::import_from_apps(&database, requests).unwrap_err();
        assert!(
            error.to_string().contains("批量导入 Skills 写入数据库失败"),
            "{error:#}"
        );
        assert!(format!("{error:#}").contains("injected second import failure"));
        assert_eq!(
            serde_json::to_value(database.get_all_installed_skills().unwrap()).unwrap(),
            before_skills
        );
        assert_eq!(
            serde_json::to_value(database.get_skill_repos().unwrap()).unwrap(),
            before_repos
        );
        for directory in ["staged-first", "reject-second"] {
            assert!(!SkillService::ssot_path().join(directory).exists());
            assert!(fs::symlink_metadata(app_skill(&AppType::Codex, directory)).is_err());
            let source = app_skill(&AppType::Claude, directory);
            assert_eq!(
                fs::read(source.join(".local")).unwrap(),
                directory.as_bytes()
            );
            assert!(source.join("SKILL.md").is_file());
        }
    }
}
