//! Locating Codex's per-thread state SQLite databases.
//!
//! Codex stores thread metadata in `state_5.sqlite`, normally inside the Codex
//! config dir (`CODEX_HOME` / `~/.codex`). The SQLite location can be moved with
//! the `sqlite_home` key in `config.toml` or the `CODEX_SQLITE_HOME` env var;
//! when set, a second DB lives there. Both history migration and the session
//! list's title lookup need the same resolution, so it lives here once.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{backup::Backup, Connection};
use toml_edit::DocumentMut;

use crate::config::get_home_dir;

/// Filename of Codex's per-thread state database. Codex bumps the version
/// number across releases; update this single source of truth when a new state
/// DB version ships.
pub(crate) const CODEX_STATE_DB_FILENAME: &str = "state_5.sqlite";

/// Env var that overrides the Codex SQLite state directory.
const CODEX_SQLITE_HOME_ENV: &str = "CODEX_SQLITE_HOME";

// Adapted from openai/codex codex-rs/state/src/sqlite.rs (Apache-2.0, modified)
/// The per-thread SQLite files Codex 0.157 keeps side by side in one SQLite
/// home (`RUNTIME_DBS` in `state/src/sqlite.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodexRuntimeDb {
    Logs,
    Queue,
    Memories,
    MemoriesV2,
    Goals,
    ThreadHistory,
    State,
}

impl CodexRuntimeDb {
    /// The order `delete_threads_strict` clears a thread in: logs, queue,
    /// memories, goals, then the state DB. The state DB is last because its
    /// spawn edges and thread rows are what a retry needs to find the same
    /// subtree again. Thread history (cleared separately by the thread store)
    /// goes just before it.
    pub(crate) const DELETE_ORDER: [Self; 7] = [
        Self::Logs,
        Self::Queue,
        Self::Memories,
        Self::MemoriesV2,
        Self::Goals,
        Self::ThreadHistory,
        Self::State,
    ];

    pub(crate) const fn filename(self) -> &'static str {
        match self {
            Self::Logs => "logs_2.sqlite",
            Self::Queue => "queue_1.sqlite",
            Self::Memories => "memories_1.sqlite",
            Self::MemoriesV2 => "memories_v2_1.sqlite",
            Self::Goals => "goals_1.sqlite",
            Self::ThreadHistory => "thread_history_1.sqlite",
            Self::State => CODEX_STATE_DB_FILENAME,
        }
    }
}

/// Desktop may keep a second state DB here without a sqlite_home setting.
/// Only discover an existing regular store. Deletion journals require every
/// recorded home to be available, so a missing directory must stay optional.
/// Adapted from farion1231/cc-switch 8fb0f4bca9 (MIT).
fn desktop_store(
    config_dir: &Path,
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> std::io::Result<Option<PathBuf>> {
    let desktop = config_dir.join("sqlite");
    let db = desktop.join(CODEX_STATE_DB_FILENAME);
    for path in [&desktop, &db] {
        let meta = match metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if crate::security_limits::is_link_or_reparse_point(&meta)
            || (path == &desktop && !meta.is_dir())
            || (path == &db && !meta.is_file())
        {
            return Ok(None);
        }
    }
    Ok(Some(desktop))
}

/// Later databases win for duplicate titles and rollout paths. Keep an explicit
/// home last even when it names one of the local stores.
fn assemble_homes(
    config_dir: &Path,
    config_text: Option<&str>,
    desktop: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut homes = vec![config_dir.to_path_buf()];
    homes.extend(desktop);
    if let Some(explicit) = config_text.and_then(|text| {
        sqlite_home_from_codex_config(config_dir, text).or_else(|| sqlite_home_from_env(config_dir))
    }) {
        homes.retain(|home| home != &explicit);
        homes.push(explicit);
    }
    homes
}

fn codex_sqlite_homes(config_dir: &Path, config_text: &str) -> Vec<PathBuf> {
    let desktop = desktop_store(config_dir, Path::symlink_metadata)
        .ok()
        .flatten();
    assemble_homes(config_dir, Some(config_text), desktop)
}

/// A read-only scan may skip an unavailable optional store. Deletion must
/// stop before touching files if its existence cannot be determined.
pub(crate) fn deletion_sqlite_homes(
    config_dir: &Path,
    config_text: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    let desktop = desktop_store(config_dir, Path::symlink_metadata).map_err(|error| {
        format!(
            "无法检查 Codex 桌面会话库 {}：{error}",
            config_dir.join("sqlite").display()
        )
    })?;
    Ok(assemble_homes(config_dir, config_text, desktop))
}

// Adapted from openai/codex codex-rs/core/src/config/mod.rs &
// codex-rs/state/src/sqlite.rs (`SqliteConfig::with_local_logs_home`) (Apache-2.0, modified)
/// Resolve every candidate SQLite home for session deletion, including
/// `log_dir` from `config.toml` where Codex places `logs_2.sqlite` when set.
#[cfg(test)]
pub(crate) fn codex_runtime_db_homes(config_dir: &Path, config_text: &str) -> Vec<PathBuf> {
    let mut homes = codex_sqlite_homes(config_dir, config_text);
    if let Some(log_dir) = log_dir_from_codex_config(config_dir, config_text) {
        push_unique_path(&mut homes, log_dir);
    }
    homes
}

/// Resolve every candidate `state_5.sqlite` path, one per SQLite home.
pub(crate) fn codex_state_db_paths(config_dir: &Path, config_text: &str) -> Vec<PathBuf> {
    codex_sqlite_homes(config_dir, config_text)
        .into_iter()
        .map(|home| home.join(CODEX_STATE_DB_FILENAME))
        .collect()
}

/// Copy a SQLite DB with the online backup API. Codex keeps its DBs open in
/// WAL mode, so a plain file copy can miss pages still in the `-wal` file.
pub(crate) fn backup_sqlite_online(
    source: &Connection,
    backup_path: &Path,
) -> rusqlite::Result<()> {
    use rusqlite::backup::StepResult;
    use std::time::Instant;

    const MAX_CONTENTION_WAIT: Duration = Duration::from_secs(10);
    let result = (|| -> rusqlite::Result<()> {
        let mut backup_conn = Connection::open(backup_path)?;
        let backup = Backup::new(source, &mut backup_conn)?;
        let mut deadline = Instant::now() + MAX_CONTENTION_WAIT;
        loop {
            match backup.step(100) {
                Ok(StepResult::Done) => return Ok(()),
                Ok(StepResult::More) => {
                    // Normal forward progress — continue immediately without sleeping and
                    // reset the contention window.
                    deadline = Instant::now() + MAX_CONTENTION_WAIT;
                }
                Ok(_) => {
                    if Instant::now() >= deadline {
                        return Err(rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                            Some("online SQLite backup timed out".to_string()),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(rusqlite::Error::SqliteFailure(err, msg))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(rusqlite::Error::SqliteFailure(err, msg));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(backup_path);
    }
    result
}

#[cfg(test)]
fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

fn sqlite_home_from_codex_config(config_dir: &Path, config_text: &str) -> Option<PathBuf> {
    let doc = config_text.parse::<DocumentMut>().ok()?;
    let raw = doc.get("sqlite_home")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = resolve_user_path(raw);
    Some(if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    })
}

pub(crate) fn log_dir_from_codex_config(config_dir: &Path, config_text: &str) -> Option<PathBuf> {
    let doc = config_text.parse::<DocumentMut>().ok()?;
    let raw = doc.get("log_dir")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = resolve_user_path(raw);
    Some(if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    })
}

fn sqlite_home_from_env(config_dir: &Path) -> Option<PathBuf> {
    let raw = std::env::var(CODEX_SQLITE_HOME_ENV).ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let path = resolve_user_path(raw);
    Some(if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    })
}

fn resolve_user_path(raw: &str) -> PathBuf {
    if raw == "~" {
        return get_home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return get_home_dir().join(rest);
    }
    if let Some(rest) = raw.strip_prefix("~\\") {
        return get_home_dir().join(rest);
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn desktop_home_requires_a_real_state_file_and_explicit_homes_stay_last() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let desktop = root.join("sqlite");
        std::fs::create_dir(&desktop).unwrap();
        assert_eq!(deletion_sqlite_homes(root, None).unwrap(), [root]);
        std::fs::write(desktop.join(CODEX_STATE_DB_FILENAME), b"").unwrap();
        assert_eq!(
            deletion_sqlite_homes(root, None).unwrap(),
            [root, desktop.as_path()]
        );
        let explicit_root = format!("sqlite_home = '{}'", root.display());
        assert_eq!(
            codex_sqlite_homes(root, &explicit_root),
            [desktop.as_path(), root]
        );
        assert_eq!(
            codex_sqlite_homes(root, "sqlite_home = 'sqlite'"),
            [root, desktop.as_path()]
        );
        assert_eq!(
            codex_sqlite_homes(root, "sqlite_home = 'custom'"),
            [root.to_path_buf(), desktop, root.join("custom")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn implicit_desktop_discovery_ignores_redirected_directories_and_files() {
        let temp = tempdir().unwrap();
        let external = tempdir().unwrap();
        let file = external.path().join(CODEX_STATE_DB_FILENAME);
        std::fs::write(&file, b"").unwrap();
        let desktop = temp.path().join("sqlite");
        std::os::unix::fs::symlink(external.path(), &desktop).unwrap();
        assert_eq!(
            deletion_sqlite_homes(temp.path(), None).unwrap(),
            [temp.path()]
        );
        std::fs::remove_file(&desktop).unwrap();
        std::fs::create_dir(&desktop).unwrap();
        std::os::unix::fs::symlink(file, desktop.join(CODEX_STATE_DB_FILENAME)).unwrap();
        assert_eq!(
            deletion_sqlite_homes(temp.path(), None).unwrap(),
            [temp.path()]
        );
    }

    #[test]
    fn desktop_discovery_distinguishes_missing_and_unavailable_metadata() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let desktop = root.join("sqlite");
        let db = desktop.join(CODEX_STATE_DB_FILENAME);
        assert_eq!(desktop_store(root, Path::symlink_metadata).unwrap(), None);
        std::fs::create_dir(&desktop).unwrap();
        assert_eq!(desktop_store(root, Path::symlink_metadata).unwrap(), None);
        std::fs::write(&db, b"").unwrap();
        for inaccessible in [&desktop, &db] {
            let result = desktop_store(root, |path| {
                if path == inaccessible {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                path.symlink_metadata()
            });
            assert_eq!(
                result.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
        assert_eq!(
            deletion_sqlite_homes(root, None).unwrap(),
            [root, desktop.as_path()]
        );
    }

    #[test]
    fn includes_config_sqlite_home() {
        let temp = tempdir().expect("tempdir");
        let sqlite_home = temp.path().join("sqlite-home");
        // 用 TOML 字面量字符串(单引号)承载路径：Windows 路径含反斜杠，basic string(双引号)
        // 会把 `\U`/`\s` 等当作非法转义导致解析失败。
        let config_text = format!("sqlite_home = '{}'\n", sqlite_home.display());

        let paths = codex_state_db_paths(temp.path(), &config_text);

        assert_eq!(
            paths,
            vec![
                temp.path().join(CODEX_STATE_DB_FILENAME),
                sqlite_home.join(CODEX_STATE_DB_FILENAME),
            ]
        );
        assert_eq!(
            codex_sqlite_homes(temp.path(), &config_text),
            vec![temp.path().to_path_buf(), sqlite_home]
        );
        // An override naming the config dir itself is one home, not two.
        let same = format!("sqlite_home = '{}'\n", temp.path().display());
        assert_eq!(
            codex_sqlite_homes(temp.path(), &same),
            vec![temp.path().to_path_buf()]
        );
    }

    #[test]
    fn runtime_db_filenames_match_codex_0_157() {
        let names: Vec<_> = CodexRuntimeDb::DELETE_ORDER
            .iter()
            .map(|db| db.filename())
            .collect();
        assert_eq!(
            names,
            vec![
                "logs_2.sqlite",
                "queue_1.sqlite",
                "memories_1.sqlite",
                "memories_v2_1.sqlite",
                "goals_1.sqlite",
                "thread_history_1.sqlite",
                "state_5.sqlite",
            ]
        );
    }

    #[test]
    fn online_backup_includes_rows_still_in_the_wal() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join(CODEX_STATE_DB_FILENAME);
        // Codex keeps its writer open in WAL mode, so committed rows can sit in
        // the -wal file that a plain copy of the main file would miss.
        let writer = Connection::open(&db_path).unwrap();
        let mode: String = writer
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        writer
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY); INSERT INTO threads VALUES ('t1');",
            )
            .unwrap();

        let source = Connection::open(&db_path).unwrap();
        let backup_path = temp.path().join("backup.sqlite");
        backup_sqlite_online(&source, &backup_path).unwrap();
        drop(source);

        let backup = Connection::open(&backup_path).unwrap();
        let id: String = backup
            .query_row("SELECT id FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(id, "t1");
        drop(writer);
    }

    #[test]
    #[serial_test::serial]
    fn runtime_db_homes_include_log_dir_without_affecting_state_db_paths() {
        let temp = tempdir().expect("tempdir");
        let sqlite_home = temp.path().join("sqlite-home");
        let log_dir = temp.path().join("custom-logs");
        let config_text = format!(
            "sqlite_home = '{}'\nlog_dir = '{}'\n",
            sqlite_home.display(),
            log_dir.display()
        );

        assert_eq!(
            codex_runtime_db_homes(temp.path(), &config_text),
            vec![
                temp.path().to_path_buf(),
                sqlite_home.clone(),
                log_dir.clone()
            ]
        );
        // `state_5.sqlite` never lives in `log_dir`, so state DB paths stay focused.
        assert_eq!(
            codex_state_db_paths(temp.path(), &config_text),
            vec![
                temp.path().join(CODEX_STATE_DB_FILENAME),
                sqlite_home.join(CODEX_STATE_DB_FILENAME),
            ]
        );

        // Relative `log_dir` resolves under `config_dir`.
        assert_eq!(
            codex_runtime_db_homes(temp.path(), "log_dir = 'rel-logs'\n"),
            vec![temp.path().to_path_buf(), temp.path().join("rel-logs")]
        );

        // Deduplicates when `log_dir` matches `config_dir` or is blank.
        let same = format!("log_dir = '{}'\n", temp.path().display());
        assert_eq!(
            codex_runtime_db_homes(temp.path(), &same),
            vec![temp.path().to_path_buf()]
        );
        assert_eq!(
            codex_runtime_db_homes(temp.path(), "log_dir = '   '\n"),
            vec![temp.path().to_path_buf()]
        );
    }

    #[test]
    fn relative_sqlite_home_resolves_against_config_dir() {
        let temp = tempdir().expect("tempdir");
        assert_eq!(
            codex_sqlite_homes(temp.path(), "sqlite_home = 'db'\n"),
            vec![temp.path().to_path_buf(), temp.path().join("db")]
        );
        assert_eq!(
            codex_state_db_paths(temp.path(), "sqlite_home = 'nested/sqlite'\n"),
            vec![
                temp.path().join(CODEX_STATE_DB_FILENAME),
                temp.path()
                    .join("nested/sqlite")
                    .join(CODEX_STATE_DB_FILENAME),
            ]
        );
    }

    #[test]
    #[serial_test::serial]
    fn relative_env_sqlite_home_resolves_against_config_dir() {
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(prev) => std::env::set_var(CODEX_SQLITE_HOME_ENV, prev),
                    None => std::env::remove_var(CODEX_SQLITE_HOME_ENV),
                }
            }
        }
        let _guard = EnvGuard(std::env::var_os(CODEX_SQLITE_HOME_ENV));

        let temp = tempdir().expect("tempdir");
        std::env::set_var(CODEX_SQLITE_HOME_ENV, "env-sqlite/db");
        assert_eq!(
            codex_sqlite_homes(temp.path(), ""),
            vec![temp.path().to_path_buf(), temp.path().join("env-sqlite/db")]
        );
        assert_eq!(
            codex_state_db_paths(temp.path(), ""),
            vec![
                temp.path().join(CODEX_STATE_DB_FILENAME),
                temp.path()
                    .join("env-sqlite/db")
                    .join(CODEX_STATE_DB_FILENAME),
            ]
        );

        let abs = temp.path().join("abs-sqlite");
        std::env::set_var(CODEX_SQLITE_HOME_ENV, &abs);
        assert_eq!(
            codex_sqlite_homes(temp.path(), ""),
            vec![temp.path().to_path_buf(), abs]
        );
    }
}
