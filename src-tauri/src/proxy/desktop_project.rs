//! Claude Desktop「按工程路由」：把 Code 标签页的会话按目录分流到项目绑定的 provider。
//!
//! 背景：Claude Desktop 的网关地址只认全局的第三方推理配置（3P profile），项目目录里的
//! `.claude/settings.local.json` 在 Desktop 会话中被官方客户端忽略（官方文档明确）。
//! 因此按工程分流只能在代理侧做：
//!
//! 1. Desktop 的 Code 会话就是普通 Claude Code 会话，transcript 落在
//!    `~/.claude/projects/<slug>/<session-id>.jsonl`，记录里带 `cwd`；
//! 2. 请求头带 `x-claude-code-session-id`（或 body `metadata.user_id` 里的 session，
//!    由 `extract_session_id` 统一提取）；
//! 3. 代理按 `session_id → cwd → 项目（最长前缀）→ 项目绑定的 Claude provider` 选家。
//!
//! 匹配不到项目（聊天窗口、非项目目录、SSH/云会话）时返回 `None`，调用方回落全局路由。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::get_claude_config_dir;
use crate::database::Database;

/// 解析 transcript 头部的窗口大小。首条记录必带 cwd，通常几十 KB 内就有；
/// 个别会话开头先写文件快照（fork），给足余量。
const CWD_SCAN_BYTES: u64 = 512 * 1024;

/// 命中后的缓存时长。会话的 cwd 基本不变（`/cd` 属于少数派，MVP 不跟随）。
const HIT_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// 未命中（transcript 尚未落盘）的缓存时长。首轮请求可能早于文件写入，
/// 只短暂记住失败，后续请求重试。
const MISS_TTL: Duration = Duration::from_secs(15);

struct Entry {
    cwd: Option<String>,
    at: Instant,
}

static CACHE: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, Entry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 会话 ID 会被拼进文件名，只接受 UUID 形状的字符，避免路径穿越与奇怪输入。
fn is_safe_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 该 session 所属项目的 ID；无法确定时返回 `None`。
pub(crate) fn resolve_project_for_session(db: &Database, session_id: &str) -> Option<String> {
    let cwd = session_cwd_cached(session_id)?;
    let projects = db.list_projects(false).ok()?;
    projects
        .iter()
        .filter(|p| {
            p.claude_provider_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
        })
        .filter(|p| is_under(&cwd, &p.path))
        .max_by_key(|p| normalized(&p.path).len())
        .map(|p| p.id.clone())
}

fn session_cwd_cached(session_id: &str) -> Option<String> {
    if !is_safe_session_id(session_id) {
        return None;
    }
    // 1) 缓存
    {
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(session_id) {
            let ttl = if entry.cwd.is_some() {
                HIT_TTL
            } else {
                MISS_TTL
            };
            if entry.at.elapsed() < ttl {
                return entry.cwd.clone();
            }
        }
    }
    // 2) 扫盘
    let cwd = find_session_transcript(session_id).and_then(|path| cwd_from_transcript(&path));
    {
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        // 防止缓存无限增长：粗粒度上限，满了整体清空（条目都是可重算的）
        if guard.len() >= 4096 {
            guard.clear();
        }
        guard.insert(
            session_id.to_string(),
            Entry {
                cwd: cwd.clone(),
                at: Instant::now(),
            },
        );
    }
    cwd
}

/// 按 session id 找 transcript：`<claude 配置目录>/projects/<slug>/<session-id>.jsonl`。
fn find_session_transcript(session_id: &str) -> Option<PathBuf> {
    let projects_root = get_claude_config_dir().join("projects");
    let file_name = format!("{session_id}.jsonl");
    let entries = std::fs::read_dir(&projects_root).ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let candidate = dir.join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 读 transcript 头部，取第一条带 `cwd` 的记录。
fn cwd_from_transcript(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(CWD_SCAN_BYTES).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(cwd) = value
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
        {
            return Some(cwd.to_string());
        }
    }
    None
}

#[cfg(windows)]
const SEP: char = '\\';
#[cfg(not(windows))]
const SEP: char = '/';

#[cfg(windows)]
fn normalized(path: &str) -> String {
    let trimmed = path.trim();
    // 去掉 `\\?\` 扩展前缀并统一分隔符；Windows 路径比较不区分大小写
    let trimmed = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let replaced = trimmed.replace('/', "\\");
    let mut s = replaced.as_str();
    while s.len() > 3 && s.ends_with('\\') {
        s = &s[..s.len() - 1];
    }
    s.to_lowercase()
}

#[cfg(not(windows))]
fn normalized(path: &str) -> String {
    let trimmed = path.trim();
    let mut end = trimmed.len();
    while end > 1 && trimmed.as_bytes().get(end - 1) == Some(&b'/') {
        end -= 1;
    }
    trimmed[..end].to_string()
}

/// `cwd` 是否位于 `project_path` 之下（含相等）。
fn is_under(cwd: &str, project_path: &str) -> bool {
    let project = normalized(project_path);
    if project.is_empty() {
        return false;
    }
    let cwd = normalized(cwd);
    if cwd == project {
        return true;
    }
    // `D:\work\slg` 不能匹配 `D:\work\slg2`：要求边界是分隔符。
    if project.ends_with(SEP) {
        cwd.starts_with(&project)
    } else {
        cwd.starts_with(&format!("{project}{SEP}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_under_matches_same_path_and_subdirectory() {
        assert!(is_under(r"D:\work\slg", r"D:\work\slg"));
        assert!(is_under(r"D:\work\slg\src\app.ts", r"D:\work\slg"));
    }

    #[test]
    fn is_under_rejects_sibling_prefix() {
        assert!(!is_under(r"D:\work\slg2", r"D:\work\slg"));
        assert!(!is_under(r"D:\work\slg2\src", r"D:\work\slg"));
        assert!(!is_under(r"D:\work", r"D:\work\slg"));
    }

    #[cfg(windows)]
    #[test]
    fn is_under_windows_is_case_and_separator_insensitive() {
        assert!(is_under(r"d:/work/SLG/src", r"D:\Work\slg"));
        assert!(is_under(r"\\?\D:\work\slg", r"D:\work\slg"));
        assert!(is_under("D:\\work\\slg\\", "D:\\work\\slg\\"));
    }

    #[test]
    fn empty_project_path_never_matches() {
        assert!(!is_under(r"D:\work\slg", ""));
        assert!(!is_under("", ""));
    }

    #[test]
    fn cwd_from_transcript_reads_first_cwd_line() {
        let dir = tempfile::TempDir::new().expect("tmp");
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"summary\",\"summary\":\"x\"}\n",
                "not json at all\n",
                "{\"type\":\"user\",\"cwd\":\"D:\\\\work\\\\slg\",\"message\":{}}\n",
                "{\"type\":\"assistant\",\"cwd\":\"D:\\\\work\\\\other\"}\n",
            ),
        )
        .expect("write");
        assert_eq!(cwd_from_transcript(&path).as_deref(), Some(r"D:\work\slg"));
    }

    #[test]
    fn cwd_from_transcript_returns_none_without_cwd() {
        let dir = tempfile::TempDir::new().expect("tmp");
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{\"type\":\"user\"}\n").expect("write");
        assert_eq!(cwd_from_transcript(&path), None);
    }

    #[test]
    fn unsafe_session_ids_are_rejected() {
        assert!(!is_safe_session_id("../../etc/passwd"));
        assert!(!is_safe_session_id("a/b"));
        assert!(!is_safe_session_id(""));
        assert!(is_safe_session_id("9c3f8b2e-1d4a-4c2b-8f6e-2a1b3c4d5e6f"));
    }

    fn make_project(id: &str, path: &str, provider_id: Option<&str>) -> crate::database::Project {
        crate::database::Project {
            id: id.into(),
            name: id.into(),
            path: path.into(),
            description: None,
            claude_provider_id: provider_id.map(str::to_string),
            created_at: 0,
            updated_at: 0,
            last_written_at: None,
            deleted_at: None,
            sort_index: None,
            icon: None,
            icon_color: None,
        }
    }

    /// 端到端：session transcript 里的 cwd -> 项目 -> 返回项目 ID；
    /// 未绑 provider 的项目、目录外的会话都返回 None。
    #[test]
    #[serial_test::serial]
    fn resolve_project_for_session_matches_transcript_cwd() {
        use crate::test_support::TempUserHome;
        let home = TempUserHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let session_id = "9c3f8b2e-1d4a-4c2b-8f6e-2a1b3c4d5e6f";
        let slug_dir = home
            .path()
            .join(".claude")
            .join("projects")
            .join("d--work-slg");
        std::fs::create_dir_all(&slug_dir).expect("mkdir");
        let cwd = if cfg!(windows) {
            r"D:\work\slg"
        } else {
            "/work/slg"
        };
        let record = serde_json::json!({"type": "user", "cwd": cwd, "message": {}});
        std::fs::write(
            slug_dir.join(format!("{session_id}.jsonl")),
            format!("{record}\n"),
        )
        .expect("write transcript");

        let db = Database::memory().expect("memory db");
        db.save_project(&make_project("slg", cwd, Some("p1")))
            .expect("save project");
        // 更长的兄弟目录 / 未绑定 provider 的项目都不应改变结果
        let sibling = if cfg!(windows) {
            r"D:\work\slg2"
        } else {
            "/work/slg2"
        };
        db.save_project(&make_project("slg2", sibling, Some("p2")))
            .expect("save sibling");
        let parent = if cfg!(windows) { r"D:\work" } else { "/work" };
        db.save_project(&make_project("work", parent, None))
            .expect("save unbound");

        assert_eq!(
            resolve_project_for_session(&db, session_id).as_deref(),
            Some("slg")
        );
        assert_eq!(resolve_project_for_session(&db, "missing-session"), None);
        assert_eq!(resolve_project_for_session(&db, "../evil"), None);
    }
}
