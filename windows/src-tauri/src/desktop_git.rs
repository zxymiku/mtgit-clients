use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;
use tauri::{AppHandle, Manager, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

use crate::sw_companion;

const DEFAULT_SERVER: &str = "https://mtgit.zxymiku.top";

fn default_true() -> bool {
    true
}

type CleanCacheEntry = (String, u64, u128, u64, bool);
type CleanCacheMap = HashMap<PathBuf, HashMap<String, CleanCacheEntry>>;

pub(crate) fn server_origin() -> &'static str {
    static ORIGIN: OnceLock<String> = OnceLock::new();
    ORIGIN.get_or_init(|| {
        std::env::var("MTGIT_SERVER_ORIGIN")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_SERVER.to_string())
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedUser {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) role: String,
    #[serde(default)]
    pub(crate) must_change_password: bool,
    #[serde(default)]
    pub(crate) ntfy_topic: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedDisk {
    account_token: Option<String>,
    remember_me: bool,
    user: Option<CachedUser>,
    #[serde(default)]
    repo_paths: HashMap<u64, String>,
    #[serde(default)]
    recent_paths: Vec<String>,
    #[serde(default = "default_true")]
    auto_sw_preview: bool,
}

pub struct DesktopState {
    pub(crate) sessions: Mutex<Sessions>,
    session_file: OnceLock<PathBuf>,
    operation: Mutex<()>,
    configured_repos: Mutex<HashSet<PathBuf>>,
    identity_cache: Mutex<HashMap<PathBuf, (u64, String)>>,
    head_cache: Mutex<HashMap<PathBuf, (String, Arc<HashMap<String, HeadEntry>>)>>,
    clean_cache: Mutex<CleanCacheMap>,
}

impl Default for DesktopState {
    fn default() -> Self {
        Self {
            sessions: Mutex::new(Sessions {
                remember_me: true,
                auto_sw_preview: true,
                ..Sessions::default()
            }),
            session_file: OnceLock::new(),
            operation: Mutex::new(()),
            configured_repos: Mutex::new(HashSet::new()),
            identity_cache: Mutex::new(HashMap::new()),
            head_cache: Mutex::new(HashMap::new()),
            clean_cache: Mutex::new(HashMap::new()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProjectGrant {
    pub(crate) token: String,
    pub(crate) expires_at: u64,
    pub(crate) writable: bool,
}

#[derive(Default)]
pub(crate) struct Sessions {
    pub(crate) projects: HashMap<String, ProjectGrant>,
    pub(crate) account: Option<String>,
    pub(crate) remember_me: bool,
    pub(crate) user: Option<CachedUser>,
    pub(crate) repo_paths: HashMap<u64, String>,
    pub(crate) recent_paths: Vec<String>,
    pub(crate) auto_sw_preview: bool,
}

impl DesktopState {
    pub fn init_persistence(&self, dir: PathBuf) {
        let _ = std::fs::create_dir_all(&dir);
        let file_path = dir.join("mtgit-session.json");
        let _ = self.session_file.set(file_path.clone());
        if let Ok(raw) = std::fs::read_to_string(&file_path) {
            if let Ok(disk) = serde_json::from_str::<PersistedDisk>(&raw) {
                if let Ok(mut guard) = self.sessions.lock() {
                    if disk.remember_me {
                        guard.account = disk.account_token;
                        guard.user = disk.user;
                    }
                    guard.remember_me = disk.remember_me;
                    guard.repo_paths = disk.repo_paths;
                    guard.recent_paths = disk.recent_paths;
                    guard.auto_sw_preview = disk.auto_sw_preview;
                }
            }
        }
    }

    pub(crate) fn auto_sw_preview(&self) -> bool {
        self.sessions
            .lock()
            .map(|s| s.auto_sw_preview)
            .unwrap_or(true)
    }

    pub(crate) fn clear_identity_cache(&self) {
        if let Ok(mut guard) = self.identity_cache.lock() {
            guard.clear();
        }
    }

    pub(crate) fn invalidate_repo_caches(&self, cwd: &Path) {
        if let Ok(mut g) = self.head_cache.lock() {
            g.remove(cwd);
        }
        if let Ok(mut g) = self.clean_cache.lock() {
            g.remove(cwd);
        }
    }

    pub(crate) fn clear_all_repo_caches(&self) {
        if let Ok(mut g) = self.head_cache.lock() {
            g.clear();
        }
        if let Ok(mut g) = self.clean_cache.lock() {
            g.clear();
        }
        if let Ok(mut g) = self.configured_repos.lock() {
            g.clear();
        }
        if let Ok(mut g) = self.identity_cache.lock() {
            g.clear();
        }
    }

    pub(crate) fn save_disk(&self) {
        let Some(file_path) = self.session_file.get() else {
            return;
        };
        let snapshot = {
            let Ok(guard) = self.sessions.lock() else {
                return;
            };
            PersistedDisk {
                account_token: if guard.remember_me {
                    guard.account.clone()
                } else {
                    None
                },
                remember_me: guard.remember_me,
                user: if guard.remember_me {
                    guard.user.clone()
                } else {
                    None
                },
                repo_paths: guard.repo_paths.clone(),
                recent_paths: guard.recent_paths.clone(),
                auto_sw_preview: guard.auto_sw_preview,
            }
        };
        let _ = write_persisted_atomic(file_path, &snapshot);
    }

    pub(crate) fn record_recent_path(&self, path: &Path, remote: &str) {
        let path_str = path.to_string_lossy().into_owned();
        let mut changed = false;
        if let Ok(mut guard) = self.sessions.lock() {
            if guard.recent_paths.first().map(String::as_str) != Some(path_str.as_str()) {
                guard.recent_paths.retain(|p| p != &path_str);
                guard.recent_paths.insert(0, path_str.clone());
                guard.recent_paths.truncate(15);
                changed = true;
            }
            if let Some(id) = extract_mtgit_project_id(remote) {
                if guard.repo_paths.get(&id).map(String::as_str) != Some(path_str.as_str()) {
                    guard.repo_paths.insert(id, path_str);
                    changed = true;
                }
            }
        }
        if changed {
            self.save_disk();
        }
    }

    pub(crate) fn ensure_repo_configured_once(&self, cwd: &Path, remote: &str) {
        let key = cwd.to_path_buf();
        if let Ok(guard) = self.configured_repos.lock() {
            if guard.contains(&key) {
                return;
            }
        }
        if !config_has_deterministic_keys(cwd, remote) {
            apply_deterministic_repo_config(cwd, Some(remote), true);
        }
        if let Ok(mut guard) = self.configured_repos.lock() {
            guard.insert(key);
        }
    }

    pub(crate) fn ensure_repo_identity(&self, cwd: &Path) {
        let user = self
            .sessions
            .lock()
            .ok()
            .and_then(|s| s.user.clone());
        let Some(user) = user else {
            return;
        };
        let safe_name = user.name.trim().replace(['\r', '\n'], "");
        if safe_name.is_empty() {
            return;
        }
        let email = format!("uid_{}@mtgit.local", user.id);
        let key = cwd.to_path_buf();
        if let Ok(guard) = self.identity_cache.lock() {
            if guard.get(&key).is_some_and(|(uid, nm)| *uid == user.id && nm == &safe_name) {
                return;
            }
        }

        // Fast check against .git/config to avoid spawning 5 git processes on every open
        let cfg_text = std::fs::read_to_string(resolve_git_dir(cwd).join("config")).unwrap_or_default();
        if cfg_text.contains(&format!("name = {safe_name}")) && cfg_text.contains(&format!("email = {email}")) {
            if let Ok(mut guard) = self.identity_cache.lock() {
                guard.insert(key, (user.id, safe_name));
            }
            return;
        }

        let remote = read_origin_url_fast(cwd)
            .or_else(|| output(cwd, &["remote", "get-url", "origin"]).ok().map(|s| s.trim().to_string()))
            .unwrap_or_default();
        let is_mtgit = extract_mtgit_project_id(&remote).is_some();
        let has_name = cfg_text.contains("name = ") || output(cwd, &["config", "--local", "--get", "user.name"]).map(|v| !v.trim().is_empty()).unwrap_or(false);
        let has_email = cfg_text.contains("email = ") || output(cwd, &["config", "--local", "--get", "user.email"]).map(|v| !v.trim().is_empty()).unwrap_or(false);
        if is_mtgit || !has_name || !has_email {
            let _ = output(cwd, &["config", "--local", "user.name", &safe_name]);
            let _ = output(cwd, &["config", "--local", "user.email", &email]);
        }
        if let Ok(mut guard) = self.identity_cache.lock() {
            guard.insert(key, (user.id, safe_name));
        }
    }
}

fn write_persisted_atomic(file_path: &Path, disk: &PersistedDisk) -> std::io::Result<()> {
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = file_path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(disk).map_err(std::io::Error::other)?;
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&data)?;
        f.flush()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, file_path)?;
    Ok(())
}

fn extract_mtgit_project_id(remote: &str) -> Option<u64> {
    let prefix = format!("{}/api/git/", server_origin());
    remote
        .trim()
        .strip_prefix(&prefix)
        .and_then(|rest| rest.strip_suffix(".git"))
        .and_then(|id| id.parse::<u64>().ok())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Project {
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) directory_name: String,
    pub(crate) writable: bool,
    pub(crate) bound_path: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Change {
    path: String,
    status: String,
    kind: String,
    kind_label: String,
    staged: bool,
    category: String,
    size: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExistingFile {
    path: String,
    category: String,
    size: u64,
    is_lfs: bool,
}

#[derive(Clone)]
struct HeadEntry {
    blob_oid: String,
    raw_size: u64,
    lfs_sha256: Option<String>,
    lfs_real_size: Option<u64>,
}

pub(crate) fn local_window(window: &WebviewWindow, allowed_labels: &[&str]) -> Result<(), String> {
    let url = window.url().map_err(|e| e.to_string())?;
    if allowed_labels.contains(&window.label())
        && ((url.scheme() == "tauri" && url.host_str() == Some("localhost"))
            || (matches!(url.scheme(), "http" | "https")
                && url.host_str() == Some("tauri.localhost")))
    {
        Ok(())
    } else {
        Err("请在 MTGit 本地桌面工作区执行此操作。".into())
    }
}

pub(crate) fn local(window: &WebviewWindow) -> Result<(), String> {
    local_window(window, &["git"])
}

#[tauri::command]
pub async fn choose_git_directory(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Option<String>, String> {
    local(&window)?;
    Ok(app
        .dialog()
        .file()
        .set_parent(&window)
        .set_title("选择本地项目文件夹")
        .blocking_pick_folder()
        .map(|entry| {
            entry
                .into_path()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .transpose()
        .map_err(|e| e.to_string())?)
}

#[tauri::command]
pub async fn choose_local_files(
    app: AppHandle,
    window: WebviewWindow,
    title: Option<String>,
) -> Result<Vec<String>, String> {
    local(&window)?;
    let chosen = app
        .dialog()
        .file()
        .set_parent(&window)
        .set_title(title.as_deref().unwrap_or("选择图片、视频或工程文件"))
        .blocking_pick_files();
    let Some(entries) = chosen else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    for entry in entries {
        if let Ok(p) = entry.into_path() {
            paths.push(p.to_string_lossy().into_owned());
        }
    }
    Ok(paths)
}

fn git_program() -> PathBuf {
    static GIT_BIN: OnceLock<PathBuf> = OnceLock::new();
    GIT_BIN
        .get_or_init(|| {
            #[cfg(target_os = "windows")]
            {
                for key in ["ProgramW6432", "ProgramFiles", "LocalAppData"] {
                    if let Some(base) = std::env::var_os(key) {
                        let base = PathBuf::from(base);
                        let install = if key == "LocalAppData" {
                            base.join("Programs")
                        } else {
                            base
                        };
                        let git = install.join("Git").join("cmd").join("git.exe");
                        if git.is_file() {
                            return git;
                        }
                    }
                }
                // Resolve PATH explicitly, so Windows cannot pick up git.exe from a working tree.
                if let Some(paths) = std::env::var_os("PATH") {
                    for dir in std::env::split_paths(&paths).filter(|path| path.is_absolute()) {
                        let git = dir.join("git.exe");
                        if git.is_file() {
                            return git;
                        }
                    }
                }
                PathBuf::new()
            }
            #[cfg(not(target_os = "windows"))]
            {
                PathBuf::from("git")
            }
        })
        .clone()
}

pub(crate) fn git_command(cwd: &Path) -> Result<Command, String> {
    let program = git_program();
    if program.as_os_str().is_empty() {
        return Err("未找到 Git。请先安装 Git for Windows（保持勾选 Git LFS）后重试。".into());
    }
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_TRACE_CURL")
        .env_remove("GIT_CURL_VERBOSE")
        .env_remove("GIT_TRACE")
        .env_remove("GIT_TRACE2")
        .env_remove("GIT_TRACE2_EVENT")
        .env_remove("GIT_TRACE2_PERF")
        .env_remove("GIT_LFS_SKIP_SMUDGE");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    Ok(command)
}

pub(crate) fn run(command: &mut Command, input: Option<&[u8]>, diff: bool) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("无法启动 Git：{e}。请确认已安装 Git for Windows。"))?;
    let mut stdout = child.stdout.take().ok_or("无法读取 Git 输出。")?;
    let max = if diff { 512 * 1024 } else { 32 * 1024 * 1024 };
    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        stdout.by_ref().take(max + 1).read_to_end(&mut bytes)?;
        std::io::copy(&mut stdout, &mut std::io::sink())?;
        Ok(bytes)
    });
    let written = input.map(|bytes| {
        child
            .stdin
            .take()
            .ok_or("无法写入 Git 输入。")?
            .write_all(bytes)
            .map_err(|e| e.to_string())
    });
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    let mut bytes = reader
        .join()
        .map_err(|_| "无法读取 Git 输出。")?
        .map_err(|e| e.to_string())?;
    if !output.status.success() && !(diff && output.status.code() == Some(1)) {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(if error.trim().is_empty() {
            format!("Git 操作失败（{}）。", output.status)
        } else {
            error.trim().to_string()
        });
    }
    if let Some(result) = written {
        result?;
    }
    if bytes.len() > max as usize {
        if !diff {
            return Err("Git 输出超出工作区可显示的大小。".into());
        }
        bytes.truncate(max as usize);
        bytes.extend_from_slice("\n\n… 差异预览已截断".as_bytes());
    }
    Ok(bytes)
}

fn output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&run(git_command(cwd)?.args(args), None, false)?).into_owned())
}

fn resolve_git_dir(cwd: &Path) -> PathBuf {
    let dot_git = cwd.join(".git");
    if dot_git.is_file() {
        if let Ok(content) = std::fs::read_to_string(&dot_git) {
            if let Some(raw) = content.trim().strip_prefix("gitdir:") {
                let p = PathBuf::from(raw.trim());
                return if p.is_absolute() { p } else { cwd.join(p) };
            }
        }
    }
    dot_git
}

fn read_origin_url_fast(cwd: &Path) -> Option<String> {
    let cfg = std::fs::read_to_string(resolve_git_dir(cwd).join("config")).ok()?;
    let mut in_origin = false;
    for line in cfg.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_origin = t == "[remote \"origin\"]";
            continue;
        }
        if in_origin {
            if let Some(rest) = t.strip_prefix("url") {
                if let Some((_, val)) = rest.split_once('=') {
                    let u = val.trim();
                    if !u.is_empty() {
                        return Some(u.to_string());
                    }
                }
            }
        }
    }
    None
}

fn is_merging_fast(cwd: &Path) -> bool {
    resolve_git_dir(cwd).join("MERGE_HEAD").is_file()
}

fn read_head_oid_fast(cwd: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(cwd);
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head.trim();
    if let Some(rref) = trimmed.strip_prefix("ref:") {
        let rref = rref.trim();
        let loose = git_dir.join(rref);
        if let Ok(sha) = std::fs::read_to_string(loose) {
            let s = sha.trim();
            if (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(s.to_string());
            }
        }
        if let Ok(packed) = std::fs::read_to_string(git_dir.join("packed-refs")) {
            for line in packed.lines() {
                if line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((sha, name)) = line.split_once(' ') {
                    if name.trim() == rref {
                        return Some(sha.trim().to_string());
                    }
                }
            }
        }
        return None;
    }
    if (trimmed.len() == 40 || trimmed.len() == 64) && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_string());
    }
    None
}

fn config_has_deterministic_keys(cwd: &Path, remote: &str) -> bool {
    let git_dir = resolve_git_dir(cwd);
    let Ok(cfg) = std::fs::read_to_string(git_dir.join("config")) else {
        return false;
    };
    let basic_ok = cfg.contains("autocrlf = false")
        && cfg.contains("filemode = false")
        && cfg.contains("quotepath = false")
        && cfg.contains("locksverify = false")
        && cfg.contains("[filter \"lfs\"]")
        && git_dir.join("hooks").join("pre-push").is_file();
    if !basic_ok {
        return false;
    }
    if extract_mtgit_project_id(remote).is_some() && !cfg.contains(&format!("{remote}/info/lfs")) {
        return false;
    }
    true
}

fn root(path: &str) -> Result<PathBuf, String> {
    let path = Path::new(path);
    if !path.is_absolute() || !path.is_dir() {
        return Err("请选择有效的本地项目文件夹。".into());
    }
    for ancestor in path.ancestors() {
        let dot_git = ancestor.join(".git");
        if dot_git.is_dir() {
            return Ok(ancestor.to_path_buf());
        }
        if dot_git.is_file() {
            let top = output(path, &["rev-parse", "--show-toplevel"])?;
            return Ok(PathBuf::from(top.trim_end_matches(['\r', '\n'])));
        }
    }
    Err("所选目录尚未初始化本地协同仓库，请点击「同步/关联云端项目」建立连接。".into())
}

pub(crate) fn preview_repository(path: &str, project_id: u64) -> Result<PathBuf, String> {
    let cwd = root(path)?;
    let remote = read_origin_url_fast(&cwd).or_else(|| output(&cwd, &["remote", "get-url", "origin"]).ok());
    if remote.as_deref().and_then(extract_mtgit_project_id) != Some(project_id) {
        return Err("绑定目录的 Git 远端与当前项目不一致。".into());
    }
    Ok(cwd)
}

pub(crate) fn is_internal_metadata(rel: &str) -> bool {
    let norm = rel.trim_start_matches('/');
    norm == ".gitattributes"
        || norm == ".mtgitkeep"
        || norm.ends_with("/.mtgitkeep")
        || norm == ".__mtgit_companion"
        || norm.starts_with(".__mtgit_companion/")
        || norm.contains("/.__mtgit_companion/")
}

fn classify_file_category(rel: &str) -> &'static str {
    let ext = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "sldprt" | "sldasm" | "step" | "stp" | "iges" | "igs" | "stl" | "glb" | "gltf" | "obj"
        | "brep" | "x_t" | "x_b" | "3mf" => "三维模型",
        "slddrw" | "dwg" | "dxf" | "pdf" => "工程图/图纸",
        "md" | "markdown" | "doc" | "docx" | "txt" | "rtf" | "ppt" | "pptx" | "xls" | "xlsx"
        | "csv" | "tsv" => "文档与BOM表",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "mp4" | "mov" | "webm"
        | "avi" | "mkv" => "图片与视频",
        "rs" | "ts" | "tsx" | "js" | "jsx" | "vue" | "py" | "c" | "h" | "cpp" | "hpp" | "json"
        | "yaml" | "yml" | "toml" | "ini" | "cfg" | "nc" | "gcode" | "tap" | "cnc" | "sh" => {
            "代码与数控程序"
        }
        _ => "其他文件",
    }
}

fn classify_git_status(code: &str) -> (&'static str, &'static str, bool) {
    if matches!(code, "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU") {
        let staged = matches!(code.as_bytes().first(), Some(b'A' | b'U' | b'D'));
        return ("conflicted", "存在冲突", staged);
    }
    if code == "??" {
        return ("added", "新增文件", false);
    }
    let idx = code.as_bytes().first().copied().unwrap_or(b' ');
    let wt = code.as_bytes().get(1).copied().unwrap_or(b' ');
    if wt == b'D' || idx == b'D' {
        return ("deleted", "已删除", idx == b'D');
    }
    if idx == b'A' {
        return ("added", "新增文件", true);
    }
    if idx == b'R' || idx == b'C' {
        return ("renamed", "重命名", true);
    }
    ("modified", "内容已修改", matches!(idx, b'M' | b'T'))
}

pub(crate) fn parse_lfs_pointer(bytes: &[u8]) -> Option<(String, u64)> {
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.starts_with("version https://git-lfs.github.com/spec/v1") {
        return None;
    }
    let mut sha = None;
    let mut size = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("oid sha256:") {
            let trimmed = rest.trim();
            if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                sha = Some(trimmed.to_ascii_lowercase());
            }
        } else if let Some(rest) = line.strip_prefix("size ") {
            if let Ok(parsed) = rest.trim().parse::<u64>() {
                size = Some(parsed);
            }
        }
    }
    Some((sha?, size?))
}

fn parse_head_entries_for_oid(cwd: &Path, head_oid: &str) -> HashMap<String, HeadEntry> {
    let mut map = HashMap::new();
    if head_oid.is_empty() || head_oid == "(initial)" {
        return map;
    }
    let Ok(cmd) = git_command(cwd).map(|mut c| {
        c.args(["ls-tree", "-r", "-l", "-z", head_oid]);
        c
    }) else {
        return map;
    };
    let mut cmd = cmd;
    let Ok(bytes) = run(&mut cmd, None, false) else {
        return map;
    };

    let mut small_blobs: Vec<String> = Vec::new();
    for rec in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab_pos) = rec.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&rec[..tab_pos]);
        let Ok(rel_path) = std::str::from_utf8(&rec[tab_pos + 1..]) else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 4 || parts[1] != "blob" {
            continue;
        }
        let blob_oid = parts[2].to_string();
        let raw_size = parts[3].parse::<u64>().unwrap_or(0);
        if raw_size > 0 && raw_size <= 512 {
            small_blobs.push(blob_oid.clone());
        }
        map.insert(
            rel_path.to_string(),
            HeadEntry {
                blob_oid,
                raw_size,
                lfs_sha256: None,
                lfs_real_size: None,
            },
        );
    }

    if small_blobs.is_empty() {
        return map;
    }

    // Batch-inspect all potential LFS pointer blobs in a single git cat-file --batch call
    let mut batch_in = Vec::with_capacity(small_blobs.len() * 42);
    for oid in &small_blobs {
        batch_in.extend_from_slice(oid.as_bytes());
        batch_in.push(b'\n');
    }
    if let Ok(mut command) = git_command(cwd) {
        command.args(["cat-file", "--batch"]);
        if let Ok(batch_out) = run(&mut command, Some(&batch_in), false) {
            let mut lfs_by_blob: HashMap<String, (String, u64)> = HashMap::new();
            let mut cursor = 0usize;
            while cursor < batch_out.len() {
                let Some(nl) = batch_out[cursor..].iter().position(|b| *b == b'\n') else {
                    break;
                };
                let header = String::from_utf8_lossy(&batch_out[cursor..cursor + nl]);
                cursor += nl + 1;
                let mut parts = header.split_whitespace();
                let Some(oid) = parts.next() else { break };
                let Some(kind) = parts.next() else { break };
                if kind == "missing" {
                    continue;
                }
                let size = parts
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                if cursor + size > batch_out.len() {
                    break;
                }
                let payload = &batch_out[cursor..cursor + size];
                if let Some(lfs_info) = parse_lfs_pointer(payload) {
                    lfs_by_blob.insert(oid.to_string(), lfs_info);
                }
                cursor += size;
                if cursor < batch_out.len() && batch_out[cursor] == b'\n' {
                    cursor += 1;
                }
            }
            for entry in map.values_mut() {
                if let Some((sha, real_sz)) = lfs_by_blob.get(&entry.blob_oid) {
                    entry.lfs_sha256 = Some(sha.clone());
                    entry.lfs_real_size = Some(*real_sz);
                }
            }
        }
    }

    map
}

fn is_cad_lfs_extension(rel_path: &str) -> bool {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "sldprt"
            | "sldasm"
            | "slddrw"
            | "step"
            | "stp"
            | "iges"
            | "igs"
            | "x_t"
            | "x_b"
            | "stl"
            | "glb"
            | "gltf"
            | "obj"
            | "3mf"
            | "dwg"
            | "dxf"
            | "pdf"
            | "mp4"
            | "mov"
            | "avi"
            | "mkv"
            | "zip"
            | "7z"
            | "rar"
            | "png"
            | "jpg"
            | "jpeg"
            | "tif"
            | "tiff"
    )
}

fn format_git_attr_pattern(rel_path: &str) -> String {
    let clean = rel_path.replace('\\', "/");
    let clean = clean.trim_start_matches('/');
    let mut out = String::with_capacity(clean.len() + 16);
    out.push('/');
    for (idx, ch) in clean.chars().enumerate() {
        match ch {
            ' ' | '\t' => out.push_str("[[:space:]]"),
            '*' => out.push_str("[*]"),
            '?' => out.push_str("[?]"),
            '[' => out.push_str("[[]"),
            '#' if idx == 0 => out.push_str("[#]"),
            '!' if idx == 0 => out.push_str("[!]"),
            _ => out.push(ch),
        }
    }
    out
}

/// Ensures raw (non-LFS) CAD/binary blobs in HEAD (e.g. uppercase `.SLDPRT` uploaded from Linux
/// when `.gitattributes` only had lowercase `*.sldprt`) are NOT piped through `git-lfs clean` on
/// case-insensitive Windows NTFS checkouts. Writes a managed section to `.git/info/attributes`.
fn reconcile_raw_blob_attributes(cwd: &Path, head_map: &HashMap<String, HeadEntry>) -> bool {
    const START_MARK: &str = "# --- MTGIT RAW BLOB OVERRIDE START ---";
    const END_MARK: &str = "# --- MTGIT RAW BLOB OVERRIDE END ---";

    let mut raw_paths: Vec<&str> = head_map
        .iter()
        .filter(|(rel, entry)| {
            entry.lfs_sha256.is_none()
                && !is_internal_metadata(rel)
                && is_cad_lfs_extension(rel)
        })
        .map(|(rel, _)| rel.as_str())
        .collect();
    raw_paths.sort_unstable();

    let git_dir = resolve_git_dir(cwd);
    let info_dir = git_dir.join("info");
    let attr_file = info_dir.join("attributes");
    let existing = std::fs::read_to_string(&attr_file).unwrap_or_default();

    // Preserve any user-authored rules outside our managed block
    let mut preserved = String::new();
    let mut skipping = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed == START_MARK {
            skipping = true;
            continue;
        }
        if trimmed == END_MARK {
            skipping = false;
            continue;
        }
        if !skipping {
            preserved.push_str(line);
            preserved.push('\n');
        }
    }

    let mut next = preserved;
    if !raw_paths.is_empty() {
        if !next.is_empty() && !next.ends_with("\n\n") {
            if !next.ends_with('\n') {
                next.push('\n');
            }
        }
        next.push_str(START_MARK);
        next.push('\n');
        for rel in raw_paths {
            next.push_str(&format_git_attr_pattern(rel));
            next.push_str(" -filter -diff -merge -text\n");
        }
        next.push_str(END_MARK);
        next.push('\n');
    }

    if next == existing {
        return false;
    }

    let _ = std::fs::create_dir_all(&info_dir);
    if std::fs::write(&attr_file, next).is_ok() {
        let _ = output(cwd, &["update-index", "-q", "--refresh"]);
        return true;
    }
    false
}

fn get_head_entries_with_reconcile(
    state: Option<&DesktopState>,
    cwd: &Path,
    head_oid_hint: Option<&str>,
) -> (Arc<HashMap<String, HeadEntry>>, bool) {
    let head_oid = head_oid_hint
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "(initial)")
        .map(str::to_string)
        .or_else(|| read_head_oid_fast(cwd))
        .or_else(|| {
            output(cwd, &["rev-parse", "--quiet", "--verify", "HEAD"])
                .ok()
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_default();

    if head_oid.is_empty() {
        return (Arc::new(HashMap::new()), false);
    }

    if let Some(st) = state {
        if let Ok(guard) = st.head_cache.lock() {
            if let Some((cached_oid, cached_map)) = guard.get(cwd) {
                if cached_oid == &head_oid {
                    return (Arc::clone(cached_map), false);
                }
            }
        }
    }

    let raw_map = parse_head_entries_for_oid(cwd, &head_oid);
    let reconciled = reconcile_raw_blob_attributes(cwd, &raw_map);
    let parsed = Arc::new(raw_map);
    if let Some(st) = state {
        if let Ok(mut guard) = st.head_cache.lock() {
            guard.insert(cwd.to_path_buf(), (head_oid, Arc::clone(&parsed)));
        }
    }
    (parsed, reconciled)
}

fn get_head_entries(
    state: Option<&DesktopState>,
    cwd: &Path,
    head_oid_hint: Option<&str>,
) -> Arc<HashMap<String, HeadEntry>> {
    get_head_entries_with_reconcile(state, cwd, head_oid_hint).0
}

fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    let f = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn normalize_lf_slice(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn is_false_positive_modification(cwd: &Path, rel_path: &str, head: &HeadEntry) -> bool {
    let abs = cwd.join(rel_path);
    let Ok(meta) = std::fs::symlink_metadata(&abs) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let disk_len = meta.len();

    // 0. Unfiltered raw Git blob OID verification (protects uppercase raw CAD files committed on Linux
    // from being falsely flagged modified when case-insensitive Windows matches lowercase *.sldprt LFS rules)
    if head.lfs_sha256.is_none() && disk_len == head.raw_size {
        if let Ok(mut cmd) = git_command(cwd) {
            if let Ok(raw_hashed) = run(
                cmd.args(["--literal-pathspecs", "hash-object", "--no-filters", "--", rel_path]),
                None,
                false,
            ) {
                if String::from_utf8_lossy(&raw_hashed).trim() == head.blob_oid {
                    let _ = output(
                        cwd,
                        &["--literal-pathspecs", "update-index", "-q", "--refresh", "--", rel_path],
                    );
                    return true;
                }
            }
        }
    }

    // 1. Filter-aware object hash matches HEAD blob exact OID (mtime/filter stat mismatch)
    if let Ok(mut cmd) = git_command(cwd) {
        if let Ok(hashed) = run(
            cmd.args([
                "--literal-pathspecs",
                "hash-object",
                "--path",
                rel_path,
                "--",
                rel_path,
            ]),
            None,
            false,
        ) {
            if String::from_utf8_lossy(&hashed).trim() == head.blob_oid {
                let _ = output(cwd, &["--literal-pathspecs", "update-index", "-q", "--refresh", "--", rel_path]);
                return true;
            }
        }
    }

    // 2. LFS object SHA-256 content verification
    if let Some(expected_sha) = &head.lfs_sha256 {
        // 2a. Disk file is still an un-smudged LFS pointer matching HEAD
        if disk_len <= 512 {
            if let Ok(small) = std::fs::read(&abs) {
                if let Some((disk_sha, _)) = parse_lfs_pointer(&small) {
                    if &disk_sha == expected_sha {
                        return true;
                    }
                }
            }
        }
        // 2b. Disk file is real CAD/binary whose SHA-256 exactly matches HEAD's LFS OID
        if head.lfs_real_size == Some(disk_len) {
            if let Ok(actual_sha) = sha256_file_hex(&abs) {
                if &actual_sha == expected_sha {
                    if output(cwd, &["lfs", "version"]).is_ok() {
                        let _ = output(cwd, &["config", "--local", "filter.lfs.clean", "git-lfs clean -- %f"]);
                        let _ = output(cwd, &["config", "--local", "filter.lfs.smudge", "git-lfs smudge -- %f"]);
                        let _ = output(cwd, &["config", "--local", "filter.lfs.process", "git-lfs filter-process"]);
                        let _ = output(cwd, &["--literal-pathspecs", "add", "--renormalize", "--", rel_path]);
                    }
                    return true;
                }
            }
        }
        return false;
    }

    // 3. Windows CRLF checkout artifact verification for text/code files <= 4 MiB
    if disk_len <= 4 * 1024 * 1024 && head.raw_size <= 4 * 1024 * 1024 {
        if let Ok(local_bytes) = std::fs::read(&abs) {
            if !local_bytes.contains(&0) {
                if let Ok(mut cmd) = git_command(cwd) {
                    if let Ok(head_bytes) =
                        run(cmd.args(["cat-file", "blob", &head.blob_oid]), None, false)
                    {
                        if !head_bytes.contains(&0)
                            && normalize_lf_slice(&local_bytes) == normalize_lf_slice(&head_bytes)
                        {
                            let _ = output(cwd, &["config", "--local", "core.autocrlf", "false"]);
                            if local_bytes != head_bytes {
                                let _ = std::fs::write(&abs, &head_bytes);
                            }
                            let _ = output(
                                cwd,
                                &["--literal-pathspecs", "update-index", "-q", "--refresh", "--", rel_path],
                            );
                            return true;
                        }
                    }
                }
            }
        }
    }

    false
}

fn quick_file_fingerprint(abs: &Path) -> Option<(u64, u128, u64)> {
    let meta = std::fs::symlink_metadata(abs).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let len = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hash: u64 = 0xcbf29ce484222325 ^ len;
    if let Ok(mut f) = File::open(abs) {
        let mut buf = [0u8; 2048];
        if let Ok(n) = f.read(&mut buf) {
            for &b in &buf[..n] {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
        if len > 2048 && f.seek(SeekFrom::End(-2048)).is_ok() {
            if let Ok(n) = f.read(&mut buf) {
                for &b in &buf[..n] {
                    hash ^= b as u64;
                    hash = hash.wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    Some((len, mtime_ns, hash))
}

fn format_bytes_human(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    if bytes < 1024 * 1024 {
        return format!("{:.1} KB", bytes as f64 / 1024.0);
    }
    if bytes < 1024 * 1024 * 1024 {
        return format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0));
    }
    format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn porcelain_v2_xy_to_v1(xy: &[u8]) -> String {
    let idx = xy.first().copied().map(|b| if b == b'.' { b' ' } else { b }).unwrap_or(b' ');
    let wt = xy.get(1).copied().map(|b| if b == b'.' { b' ' } else { b }).unwrap_or(b' ');
    String::from_utf8_lossy(&[idx, wt]).into_owned()
}

struct ParsedStatusV2 {
    head_oid: Option<String>,
    branch: Option<String>,
    tracking: bool,
    ahead: u64,
    behind: u64,
    entries: Vec<(String, String)>,
}

fn parse_status_porcelain_v2_bytes(raw: &[u8]) -> Result<ParsedStatusV2, String> {
    let mut out = ParsedStatusV2 {
        head_oid: None,
        branch: None,
        tracking: false,
        ahead: 0,
        behind: 0,
        entries: Vec::new(),
    };
    let mut records = raw.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(rec) = records.next() {
        if rec.starts_with(b"# branch.oid ") {
            let v = String::from_utf8_lossy(&rec[13..]).trim().to_string();
            if v != "(initial)" && !v.is_empty() {
                out.head_oid = Some(v);
            }
            continue;
        }
        if rec.starts_with(b"# branch.head ") {
            let v = String::from_utf8_lossy(&rec[14..]).trim().to_string();
            if v != "(detached)" && !v.is_empty() {
                out.branch = Some(v);
            }
            continue;
        }
        if rec.starts_with(b"# branch.upstream ") {
            out.tracking = true;
            continue;
        }
        if rec.starts_with(b"# branch.ab ") {
            let ab = String::from_utf8_lossy(&rec[12..]);
            for tok in ab.split_whitespace() {
                if let Some(a) = tok.strip_prefix('+') {
                    out.ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = tok.strip_prefix('-') {
                    out.behind = b.parse().unwrap_or(0);
                }
            }
            continue;
        }
        if rec.starts_with(b"# ") || rec.starts_with(b"! ") {
            continue;
        }
        if rec.starts_with(b"? ") {
            let rel_path = String::from_utf8(rec[2..].to_vec())
                .map_err(|_| "存在无法按 UTF-8 显示的文件名，请避免特殊编码字符。")?;
            out.entries.push(("??".to_string(), rel_path));
            continue;
        }
        if rec.starts_with(b"1 ") {
            let mut parts = rec.splitn(9, |b| *b == b' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or(b"..");
            for _ in 0..6 {
                let _ = parts.next();
            }
            let path_bytes = parts.next().ok_or("Git 返回了无效的变更记录。")?;
            let rel_path = String::from_utf8(path_bytes.to_vec())
                .map_err(|_| "存在无法按 UTF-8 显示的文件名，请避免特殊编码字符。")?;
            out.entries.push((porcelain_v2_xy_to_v1(xy), rel_path));
            continue;
        }
        if rec.starts_with(b"2 ") {
            let mut parts = rec.splitn(10, |b| *b == b' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or(b"..");
            for _ in 0..7 {
                let _ = parts.next();
            }
            let path_bytes = parts.next().ok_or("Git 返回了无效的变更记录。")?;
            let rel_path = String::from_utf8(path_bytes.to_vec())
                .map_err(|_| "存在无法按 UTF-8 显示的文件名，请避免特殊编码字符。")?;
            let _ = records.next();
            out.entries.push((porcelain_v2_xy_to_v1(xy), rel_path));
            continue;
        }
        if rec.starts_with(b"u ") {
            let mut parts = rec.splitn(11, |b| *b == b' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or(b"UU");
            for _ in 0..8 {
                let _ = parts.next();
            }
            let path_bytes = parts.next().ok_or("Git 返回了无效的变更记录。")?;
            let rel_path = String::from_utf8(path_bytes.to_vec())
                .map_err(|_| "存在无法按 UTF-8 显示的文件名，请避免特殊编码字符。")?;
            out.entries.push((porcelain_v2_xy_to_v1(xy), rel_path));
        }
    }
    Ok(out)
}

fn single_path_status(cwd: &Path, file: &str) -> Result<Option<String>, String> {
    if file.is_empty() || file.contains("..") || Path::new(file).is_absolute() {
        return Err("无效的文件路径。".into());
    }
    let raw = run(
        git_command(cwd)?.args([
            "-c",
            "core.quotepath=false",
            "--literal-pathspecs",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--",
            file,
        ]),
        None,
        false,
    )?;
    for rec in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        if rec.len() < 4 {
            continue;
        }
        let status = String::from_utf8_lossy(&rec[..2]).into_owned();
        if let Ok(rel_path) = std::str::from_utf8(&rec[3..]) {
            if rel_path == file {
                return Ok(Some(status));
            }
        }
    }
    Ok(None)
}

fn inspect_worktree_from_entries(
    state: Option<&DesktopState>,
    cwd: &Path,
    raw_entries: Vec<(String, String)>,
    head_oid_hint: Option<&str>,
) -> Result<(Vec<Change>, Vec<ExistingFile>), String> {
    let head_map = get_head_entries(state, cwd, head_oid_hint);
    let mut real_changes = Vec::new();
    let mut changed_paths = HashSet::new();
    let mut refreshed_stat = false;

    for (status, rel_path) in raw_entries {
        if is_internal_metadata(&rel_path) {
            continue;
        }

        // Only unstaged modified entries matching HEAD content are tested for false positive
        if status == " M" {
            if let Some(head_entry) = head_map.get(&rel_path) {
                let abs = cwd.join(&rel_path);
                let fp = quick_file_fingerprint(&abs);
                let cached_hit = state.and_then(|st| {
                    let (len, mtime_ns, sig) = fp?;
                    st.clean_cache.lock().ok().and_then(|g| {
                        g.get(cwd).and_then(|m| {
                            m.get(&rel_path).and_then(|(oid, clen, cmtime, csig, clean)| {
                                (oid == &head_entry.blob_oid && *clen == len && *cmtime == mtime_ns && *csig == sig)
                                    .then_some(*clean)
                            })
                        })
                    })
                });
                let is_fp = if let Some(hit) = cached_hit {
                    hit
                } else {
                    if !refreshed_stat {
                        let _ = output(cwd, &["update-index", "-q", "--refresh"]);
                        refreshed_stat = true;
                    }
                    let res = is_false_positive_modification(cwd, &rel_path, head_entry);
                    if let Some(st) = state {
                        if let Some((len_after, mtime_after, sig_after)) = quick_file_fingerprint(&abs) {
                            if let Ok(mut g) = st.clean_cache.lock() {
                                g.entry(cwd.to_path_buf()).or_default().insert(
                                    rel_path.clone(),
                                    (head_entry.blob_oid.clone(), len_after, mtime_after, sig_after, res),
                                );
                            }
                        }
                    }
                    res
                };
                if is_fp {
                    continue;
                }
            }
        }

        let (kind, kind_label, staged) = classify_git_status(&status);
        let size = std::fs::symlink_metadata(cwd.join(&rel_path))
            .map(|m| m.len())
            .or_else(|_| {
                head_map
                    .get(&rel_path)
                    .map(|h| h.lfs_real_size.unwrap_or(h.raw_size))
                    .ok_or(())
            })
            .unwrap_or(0);

        changed_paths.insert(rel_path.clone());
        real_changes.push(Change {
            category: classify_file_category(&rel_path).to_string(),
            path: rel_path,
            status,
            kind: kind.to_string(),
            kind_label: kind_label.to_string(),
            staged,
            size,
        });
    }

    let mut existing_files = Vec::new();
    for (rel_path, entry) in head_map.iter() {
        if is_internal_metadata(rel_path) || changed_paths.contains(rel_path) {
            continue;
        }
        existing_files.push(ExistingFile {
            path: rel_path.clone(),
            category: classify_file_category(rel_path).to_string(),
            size: entry.lfs_real_size.unwrap_or(entry.raw_size),
            is_lfs: entry.lfs_sha256.is_some(),
        });
    }
    existing_files.sort_by(|a, b| a.path.cmp(&b.path));

    Ok((real_changes, existing_files))
}

fn inspect_worktree_with_state(
    state: Option<&DesktopState>,
    cwd: &Path,
) -> Result<(Vec<Change>, Vec<ExistingFile>), String> {
    let raw = run(
        git_command(cwd)?.args([
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ]),
        None,
        false,
    )?;
    let parsed = parse_status_porcelain_v2_bytes(&raw)?;
    inspect_worktree_from_entries(state, cwd, parsed.entries, parsed.head_oid.as_deref())
}

fn inspect_worktree(cwd: &Path) -> Result<(Vec<Change>, Vec<ExistingFile>), String> {
    inspect_worktree_with_state(None, cwd)
}

fn raw_changes(cwd: &Path) -> Result<Vec<Change>, String> {
    Ok(inspect_worktree(cwd)?.0)
}

fn find_changes(cwd: &Path, paths: &[String]) -> Result<Vec<Change>, String> {
    let requested: HashSet<_> = paths.iter().collect();
    let selected: Vec<_> = raw_changes(cwd)?
        .into_iter()
        .filter(|entry| requested.contains(&entry.path))
        .collect();
    if requested.len() != selected.len() || selected.is_empty() {
        return Err("所选变更已更新，请刷新工作区后重试。".into());
    }
    Ok(selected)
}

fn commit(state: &DesktopState, cwd: &Path, paths: &[String], message: &str) -> Result<String, String> {
    if message.trim().is_empty() {
        return Err("请输入本次修改的中文说明。".into());
    }
    state.ensure_repo_identity(cwd);
    for variable in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
        output(cwd, &["var", variable])
            .map_err(|_| "尚未检测到提交身份，请登录 MTGit 或在「高级工具 -> 提交身份」设置姓名和邮箱。")?;
    }
    let selected = find_changes(cwd, paths)?;
    let mut new_paths: Vec<String> = selected
        .iter()
        .filter(|entry| entry.status == "??")
        .map(|entry| entry.path.clone())
        .collect();
    let mut commit_paths = paths.to_vec();

    // Auto-export SolidWorks companion .step files so web 3D preview builds automatically on push
    let sw_outcome = sw_companion::prepare_companions_for_commit(cwd, paths, state.auto_sw_preview());
    for comp_rel in &sw_outcome.companion_rels_to_include {
        if let Ok(Some(st)) = single_path_status(cwd, comp_rel) {
            if st == "??" && !new_paths.contains(comp_rel) {
                new_paths.push(comp_rel.clone());
            }
            if !commit_paths.contains(comp_rel) {
                commit_paths.push(comp_rel.clone());
            }
        }
    }

    let pathspec: Vec<_> = commit_paths
        .iter()
        .flat_map(|path| path.bytes().chain(std::iter::once(0)))
        .collect();
    if !new_paths.is_empty() {
        let new_pathspec: Vec<_> = new_paths
            .iter()
            .flat_map(|path| path.bytes().chain(std::iter::once(0)))
            .collect();
        run(
            git_command(cwd)?.args([
                "--literal-pathspecs",
                "add",
                "--intent-to-add",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ]),
            Some(&new_pathspec),
            false,
        )?;
    }
    let result = run(
        git_command(cwd)?.args([
            "--literal-pathspecs",
            "commit",
            "--only",
            "--message",
            message,
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ]),
        Some(&pathspec),
        false,
    );
    if result.is_err() && !new_paths.is_empty() {
        let new_set: HashSet<&str> = new_paths.iter().map(String::as_str).collect();
        let unfinished: Vec<u8> = raw_changes(cwd)?
            .into_iter()
            .filter(|entry| entry.status == " A" && new_set.contains(entry.path.as_str()))
            .flat_map(|entry| {
                entry
                    .path
                    .into_bytes()
                    .into_iter()
                    .chain(std::iter::once(0))
            })
            .collect();
        if !unfinished.is_empty() {
            run(
                git_command(cwd)?.args([
                    "--literal-pathspecs",
                    "reset",
                    "--quiet",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ]),
                Some(&unfinished),
                false,
            )?;
        }
    }
    let out_str = result.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())?;
    state.invalidate_repo_caches(cwd);
    let sw_total = sw_outcome.exported_count + sw_outcome.reused_count;
    if sw_total > 0 {
        Ok(format!(
            "{out_str}\n🧊 已为 {sw_total} 个 SolidWorks 模型生成网页三维预览数据（推送后网页与客户端即可交互看图）。"
        ))
    } else {
        Ok(out_str)
    }
}

fn text_hunks(cwd: &Path, file: &str) -> Result<(String, Vec<String>), String> {
    let Some(status) = single_path_status(cwd, file)? else {
        return Err("所选变更已更新，请刷新工作区后重试。".into());
    };
    if !matches!(status.as_bytes(), [b' ' | b'M' | b'A', b'M']) {
        return Ok((String::new(), Vec::new()));
    }
    let patch = run(
        git_command(cwd)?.args([
            "--literal-pathspecs",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--unified=3",
            "--",
            file,
        ]),
        None,
        true,
    )?;
    let patch = match String::from_utf8(patch) {
        Ok(patch) if !patch.ends_with("差异预览已截断") => patch,
        _ => return Ok((String::new(), Vec::new())),
    };
    let offsets: Vec<usize> = patch
        .match_indices("\n@@ ")
        .map(|(position, _)| position + 1)
        .collect();
    let Some(&start) = offsets.first() else {
        return Ok((String::new(), Vec::new()));
    };
    let header = &patch[..start];
    if !header.lines().all(|line| {
        ["diff --git ", "index ", "--- ", "+++ "]
            .iter()
            .any(|prefix| line.starts_with(prefix))
    }) {
        return Ok((String::new(), Vec::new()));
    }
    let hunks = offsets
        .iter()
        .enumerate()
        .map(|(index, start)| {
            patch[*start..offsets.get(index + 1).copied().unwrap_or(patch.len())].to_owned()
        })
        .collect();
    Ok((header.to_owned(), hunks))
}

fn git_network_config_pairs(
    remote: &str,
    token: &str,
    force_http1: bool,
    bypass_proxy: bool,
) -> Vec<(String, String)> {
    let mut pairs = vec![
        (
            format!("http.{remote}.extraHeader"),
            format!("Authorization: Bearer {token}"),
        ),
        (format!("http.{remote}.followRedirects"), "false".into()),
        ("http.postBuffer".into(), "52428800".into()),
        ("http.lowSpeedLimit".into(), "1024".into()),
        ("http.lowSpeedTime".into(), "45".into()),
        ("lfs.url".into(), format!("{remote}/info/lfs")),
        ("lfs.locksverify".into(), "false".into()),
        ("lfs.concurrenttransfers".into(), "4".into()),
        ("lfs.activitytimeout".into(), "45".into()),
        ("lfs.dialtimeout".into(), "15".into()),
        ("lfs.tlstimeout".into(), "15".into()),
        ("lfs.keepalive".into(), "60".into()),
        ("lfs.transfer.maxretries".into(), "4".into()),
        ("lfs.transfer.maxretrydelay".into(), "5".into()),
        ("lfs.tustransfers".into(), "false".into()),
    ];
    if force_http1 {
        pairs.push(("http.version".into(), "HTTP/1.1".into()));
    }
    if bypass_proxy {
        pairs.push((format!("http.{remote}.proxy"), String::new()));
    }
    pairs
}

fn configure_network(
    command: &mut Command,
    remote: &str,
    token: Option<&str>,
    force_http1: bool,
) -> Result<(), String> {
    let Some(token) = token else {
        if extract_mtgit_project_id(remote).is_some() {
            return Err("请先登录 MTGit，并从「项目协同空间」同步授权该仓库。".into());
        }
        return Ok(());
    };
    let bypass_proxy = crate::collaboration::has_unavailable_loopback_proxy(remote);
    let pairs = git_network_config_pairs(remote, token, force_http1, bypass_proxy);
    command.env("GIT_CONFIG_COUNT", pairs.len().to_string());
    for (idx, (key, val)) in pairs.iter().enumerate() {
        command
            .env(format!("GIT_CONFIG_KEY_{idx}"), key)
            .env(format!("GIT_CONFIG_VALUE_{idx}"), val);
    }
    if bypass_proxy {
        command.env("NO_PROXY", "*");
    }
    Ok(())
}

fn is_http2_git_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("http/2")
        || lower.contains("http2")
        || lower.contains("curl 92")
        || lower.contains("rst_stream")
}

fn is_transient_git_network_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("non-fast-forward")
        || lower.contains("fetch first")
        || lower.contains("[rejected]")
        || lower.contains("403")
        || lower.contains("507")
        || err.contains("配额")
    {
        return false;
    }
    [
        "lfs: client error",
        "http/2 stream",
        "http2",
        "curl 92",
        "recv failure",
        "connection reset",
        "failed to connect",
        "timed out",
        "timeout",
        "the remote end hung up unexpectedly",
        "rpc failed",
        "early eof",
        "empty reply from server",
        "could not resolve host",
        "ssl",
        "tls",
        "502",
        "503",
        "504",
        "520",
        "521",
        "522",
        "523",
        "524",
        "525",
        "526",
        "527",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn apply_deterministic_repo_config(cwd: &Path, remote: Option<&str>, enable_lfs: bool) {
    let pairs = [
        ("core.autocrlf", "false"),
        ("core.safecrlf", "false"),
        ("core.filemode", "false"),
        ("core.quotepath", "false"),
        ("core.longpaths", "true"),
        ("core.symlinks", "false"),
        ("lfs.locksverify", "false"),
    ];
    for (k, v) in pairs {
        let _ = output(cwd, &["config", "--local", k, v]);
    }
    if let Some(r) = remote {
        if extract_mtgit_project_id(r).is_some() {
            let _ = output(cwd, &["config", "--local", "lfs.url", &format!("{r}/info/lfs")]);
        }
    }
    if enable_lfs && output(cwd, &["lfs", "version"]).is_ok() {
        let _ = output(cwd, &["lfs", "install", "--local", "--force"]);
        let _ = output(cwd, &["config", "--local", "filter.lfs.clean", "git-lfs clean -- %f"]);
        let _ = output(cwd, &["config", "--local", "filter.lfs.smudge", "git-lfs smudge -- %f"]);
        let _ = output(cwd, &["config", "--local", "filter.lfs.process", "git-lfs filter-process"]);
        let _ = output(cwd, &["config", "--local", "filter.lfs.required", "true"]);
    }
}

fn validate_remote(remote: &str) -> Result<(), String> {
    let url: reqwest::Url = remote
        .parse()
        .map_err(|_| "请输入有效的 HTTPS 或 SSH 仓库地址。")?;
    let allowed_scheme = matches!(url.scheme(), "https" | "ssh")
        || (url.scheme() == "http" && remote.starts_with(server_origin()));
    if !allowed_scheme || url.host_str().is_none() || url.password().is_some() {
        return Err("请输入不含明文密码的 HTTPS 或 SSH 仓库地址。".into());
    }
    Ok(())
}

fn detect_remote_default_branch(cwd: &Path, remote: &str, token: Option<&str>) -> String {
    let Ok(mut cmd) = git_command(cwd) else {
        return "main".into();
    };
    if configure_network(&mut cmd, remote, token, false).is_err() {
        return "main".into();
    }
    cmd.args(["ls-remote", "--symref", remote, "HEAD"]);
    if let Ok(raw) = run(&mut cmd, None, false) {
        let txt = String::from_utf8_lossy(&raw);
        for line in txt.lines() {
            if let Some(rest) = line.strip_prefix("ref: refs/heads/") {
                if let Some((branch, _)) = rest.split_once('\t') {
                    if !branch.trim().is_empty() {
                        return branch.trim().to_string();
                    }
                }
            }
        }
    }
    "main".into()
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum GitRequest {
    Clone {
        remote: String,
        parent: String,
        directory_name: Option<String>,
        #[serde(default)]
        reconcile_existing: bool,
    },
    Status {
        path: String,
    },
    Diff {
        path: String,
        file: String,
    },
    Commit {
        path: String,
        files: Vec<String>,
        message: String,
    },
    DiscardPaths {
        path: String,
        files: Vec<String>,
        confirmed: bool,
    },
    Identity {
        path: String,
        name: String,
        email: String,
    },
    History {
        path: String,
    },
    Inspect {
        path: String,
        sha: String,
    },
    Stage {
        path: String,
        files: Vec<String>,
        unstage: bool,
    },
    CommitStaged {
        path: String,
        message: String,
    },
    Stash {
        path: String,
        operation: StashOperation,
    },
    TrackBranch {
        path: String,
        branch: String,
    },
    Merge {
        path: String,
        branch: String,
    },
    Hunks {
        path: String,
        file: String,
    },
    StageHunk {
        path: String,
        file: String,
        hunk: String,
    },
    SwitchBranch {
        path: String,
        branch: String,
        create: bool,
    },
    Fetch {
        path: String,
    },
    Pull {
        path: String,
    },
    Push {
        path: String,
        publish: bool,
    },
    OpenFolder {
        path: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StashOperation {
    Save,
    List,
    ApplyLatest,
}

#[tauri::command]
pub async fn desktop_git(
    app: AppHandle,
    window: WebviewWindow,
    request: GitRequest,
) -> Result<serde_json::Value, String> {
    local(&window)?;
    let started = std::time::Instant::now();
    let req_tag = match &request {
        GitRequest::Clone { .. } => "clone",
        GitRequest::Status { .. } => "status",
        GitRequest::Diff { .. } => "diff",
        GitRequest::Commit { .. } => "commit",
        GitRequest::DiscardPaths { .. } => "discard_paths",
        GitRequest::Identity { .. } => "identity",
        GitRequest::History { .. } => "history",
        GitRequest::Inspect { .. } => "inspect",
        GitRequest::Stage { .. } => "stage",
        GitRequest::CommitStaged { .. } => "commit_staged",
        GitRequest::Stash { .. } => "stash",
        GitRequest::TrackBranch { .. } => "track_branch",
        GitRequest::Merge { .. } => "merge",
        GitRequest::Hunks { .. } => "hunks",
        GitRequest::StageHunk { .. } => "stage_hunk",
        GitRequest::SwitchBranch { .. } => "switch_branch",
        GitRequest::Fetch { .. } => "fetch",
        GitRequest::Pull { .. } => "pull",
        GitRequest::Push { .. } => "push",
        GitRequest::OpenFolder { .. } => "open_folder",
    };
    let res = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopState>();
        let needs_write_lock = !matches!(
            request,
            GitRequest::Status { .. }
                | GitRequest::Diff { .. }
                | GitRequest::History { .. }
                | GitRequest::Inspect { .. }
                | GitRequest::Hunks { .. }
                | GitRequest::OpenFolder { .. }
                | GitRequest::Stash {
                    operation: StashOperation::List,
                    ..
                }
        );
        let _guard = if needs_write_lock {
            Some(state.operation.lock().map_err(|e| e.to_string())?)
        } else {
            None
        };
        execute(&state, request)
    })
    .await
    .map_err(|e| e.to_string())?;

    let ms = started.elapsed().as_millis() as u64;
    match &res {
        Ok(val) => {
            if crate::devlog::is_enabled() || !matches!(req_tag, "status" | "diff" | "history") {
                let extra = if req_tag == "status" {
                    format!(
                        "changes={}, existing={}",
                        val["changes"].as_array().map(|a| a.len()).unwrap_or(0),
                        val["existingCount"].as_u64().unwrap_or(0)
                    )
                } else {
                    String::new()
                };
                crate::devlog::log_event("INFO", "git", format!("Git 操作完成：{req_tag}"), extra, Some(ms));
            }
        }
        Err(err) => {
            crate::devlog::log_event("ERROR", "git", format!("Git 操作失败：{req_tag}"), err.clone(), Some(ms));
        }
    }
    res
}

fn execute(state: &DesktopState, request: GitRequest) -> Result<serde_json::Value, String> {
    use serde_json::json;
    if let GitRequest::Clone {
        remote,
        parent,
        directory_name,
        reconcile_existing,
    } = request
    {
        validate_remote(&remote)?;
        let parent = Path::new(&parent);
        if !parent.is_absolute() || !parent.is_dir() {
            return Err("请选择有效的本地保存目录。".into());
        }
        let (destination, cwd) = if let Some(name) = directory_name {
            if name.trim() != name
                || name.is_empty()
                || name.ends_with('.')
                || name
                    .chars()
                    .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
            {
                return Err("请输入合法的单层文件夹名称。".into());
            }
            (parent.join(name), parent)
        } else {
            (
                parent.to_path_buf(),
                parent.parent().ok_or("请选择磁盘中的有效文件夹。")?,
            )
        };

        let has_entries = destination.exists()
            && (!destination.is_dir()
                || std::fs::read_dir(&destination)
                    .map_err(|e| e.to_string())?
                    .next()
                    .is_some());

        if has_entries && !reconcile_existing {
            return Err("目标文件夹已有内容。请选择空文件夹，勾选「智能关联已有文件夹」，或直接打开已有仓库。".into());
        }

        let is_mtgit = extract_mtgit_project_id(&remote).is_some();
        let token = state
            .sessions
            .lock()
            .map_err(|e| e.to_string())?
            .projects
            .get(&remote)
            .map(|grant| grant.token.clone());
        let has_lfs = output(cwd, &["lfs", "version"]).is_ok();
        if is_mtgit && token.is_some() && !has_lfs {
            return Err("请先安装带 Git LFS 组件的 Git for Windows。".into());
        }

        if reconcile_existing && has_entries {
            if destination.join(".git").exists() {
                return Err("该文件夹已是本地同步仓库，请直接点击「打开已有本地仓库」。".into());
            }
            let branch = detect_remote_default_branch(cwd, &remote, token.as_deref());
            run(
                git_command(&destination)?.args(["init", "-b", &branch]),
                None,
                false,
            )?;
            apply_deterministic_repo_config(&destination, Some(&remote), is_mtgit || has_lfs);
            output(&destination, &["remote", "add", "origin", &remote])?;

            let mut fetch_cmd = git_command(&destination)?;
            configure_network(&mut fetch_cmd, &remote, token.as_deref(), false)?;
            run(fetch_cmd.args(["fetch", "origin"]), None, false)?;

            let remote_ref = format!("refs/remotes/origin/{branch}");
            if output(&destination, &["rev-parse", "--quiet", "--verify", &remote_ref]).is_ok() {
                output(
                    &destination,
                    &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
                )?;
                // Reset mixed aligns the index to remote HEAD without overwriting user's local files on disk
                output(&destination, &["reset", "--mixed", &remote_ref])?;
                let _ = output(
                    &destination,
                    &["branch", "--set-upstream-to", &format!("origin/{branch}"), &branch],
                );
            }
            state.ensure_repo_identity(&destination);
            let _ = inspect_worktree_with_state(Some(state), &destination)?;
            state.record_recent_path(&destination, &remote);
            return Ok(json!({ "path": destination, "reconciled": true }));
        }

        let mut command = git_command(cwd)?;
        configure_network(&mut command, &remote, token.as_deref(), false)?;
        // Enforce deterministic line-ending & filemode flags BEFORE clone writes checkout tree
        command.args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.filemode=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "core.symlinks=false",
        ]);
        if has_lfs {
            command.args([
                "-c",
                "filter.lfs.required=true",
                "-c",
                "filter.lfs.clean=git-lfs clean -- %f",
                "-c",
                "filter.lfs.smudge=git-lfs smudge -- %f",
                "-c",
                "filter.lfs.process=git-lfs filter-process",
            ]);
        }
        run(
            command.args(["clone", "--", &remote]).arg(&destination),
            None,
            false,
        )?;
        apply_deterministic_repo_config(&destination, Some(&remote), is_mtgit || has_lfs);
        if is_mtgit && has_lfs && token.is_some() {
            if let Ok(mut pull_lfs) = git_command(&destination) {
                if configure_network(&mut pull_lfs, &remote, token.as_deref(), false).is_ok() {
                    let _ = run(pull_lfs.args(["lfs", "pull", "origin"]), None, false);
                }
            }
        }
        state.ensure_repo_identity(&destination);
        let _ = inspect_worktree_with_state(Some(state), &destination)?;
        state.record_recent_path(&destination, &remote);
        return Ok(json!({ "path": destination, "reconciled": false }));
    }

    let path = match &request {
        GitRequest::Clone { .. } => unreachable!(),
        GitRequest::Status { path }
        | GitRequest::Diff { path, .. }
        | GitRequest::Commit { path, .. }
        | GitRequest::DiscardPaths { path, .. }
        | GitRequest::Identity { path, .. }
        | GitRequest::History { path }
        | GitRequest::Inspect { path, .. }
        | GitRequest::Stage { path, .. }
        | GitRequest::CommitStaged { path, .. }
        | GitRequest::Stash { path, .. }
        | GitRequest::TrackBranch { path, .. }
        | GitRequest::Merge { path, .. }
        | GitRequest::Hunks { path, .. }
        | GitRequest::StageHunk { path, .. }
        | GitRequest::SwitchBranch { path, .. }
        | GitRequest::Fetch { path }
        | GitRequest::Pull { path }
        | GitRequest::Push { path, .. }
        | GitRequest::OpenFolder { path } => path,
    };
    let cwd = root(path)?;
    match request {
        GitRequest::Status { .. } => {
            let remote_trim = read_origin_url_fast(&cwd)
                .or_else(|| output(&cwd, &["remote", "get-url", "origin"]).ok().map(|s| s.trim().to_string()))
                .unwrap_or_default();
            if extract_mtgit_project_id(&remote_trim).is_some() {
                state.ensure_repo_configured_once(&cwd, &remote_trim);
            }
            state.ensure_repo_identity(&cwd);
            state.record_recent_path(&cwd, &remote_trim);

            let raw_status = run(
                git_command(&cwd)?.args([
                    "-c",
                    "core.quotepath=false",
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "-z",
                    "--no-renames",
                    "--untracked-files=all",
                ]),
                None,
                false,
            )?;
            let mut parsed_status = parse_status_porcelain_v2_bytes(&raw_status)?;

            // Ensure raw non-LFS CAD blobs in HEAD have .git/info/attributes overrides BEFORE inspecting entries;
            // if attributes were just written on a freshly pulled/opened repo, re-run status once so Git clears
            // all false LFS filter mismatches in ~15ms without per-file hash-object spawns.
            let head_hint_str = parsed_status.head_oid.clone();
            let (_, attrs_updated) =
                get_head_entries_with_reconcile(Some(state), &cwd, head_hint_str.as_deref());
            if attrs_updated {
                let raw_status2 = run(
                    git_command(&cwd)?.args([
                        "-c",
                        "core.quotepath=false",
                        "status",
                        "--porcelain=v2",
                        "--branch",
                        "-z",
                        "--no-renames",
                        "--untracked-files=all",
                    ]),
                    None,
                    false,
                )?;
                parsed_status = parse_status_porcelain_v2_bytes(&raw_status2)?;
            }

            // Combined single for-each-ref call for local + origin remote branches
            let all_refs = output(
                &cwd,
                &[
                    "for-each-ref",
                    "--format=%(refname)%09%(symref)",
                    "refs/heads",
                    "refs/remotes/origin",
                ],
            )?;
            let mut branches = Vec::new();
            let mut remote_branches = Vec::new();
            for line in all_refs.lines() {
                let (full_ref, symbolic) = match line.split_once('\t') {
                    Some(pair) => pair,
                    None => (line, ""),
                };
                if let Some(local_name) = full_ref.strip_prefix("refs/heads/") {
                    branches.push(local_name.to_string());
                } else if let Some(remote_name) = full_ref.strip_prefix("refs/remotes/") {
                    if symbolic.is_empty() {
                        remote_branches.push(remote_name.to_string());
                    }
                }
            }
            let merging = is_merging_fast(&cwd);
            let head_hint = parsed_status.head_oid.as_deref();
            let (changes, existing_files) =
                inspect_worktree_from_entries(Some(state), &cwd, parsed_status.entries, head_hint)?;
            let existing_count = existing_files.len();
            Ok(json!({
                "merging": merging,
                "remoteBranches": remote_branches,
                "path": cwd,
                "branch": parsed_status.branch,
                "branches": branches,
                "remote": remote_trim,
                "tracking": parsed_status.tracking,
                "ahead": parsed_status.ahead,
                "behind": parsed_status.behind,
                "changes": changes,
                "existingFiles": existing_files,
                "existingCount": existing_count,
            }))
        }
        GitRequest::Diff { file, .. } => {
            let Some(status) = single_path_status(&cwd, &file)? else {
                return Ok(json!("该文件当前与云端/上次提交版本一致，无未提交改动。"));
            };
            if status == " M" {
                let head_map = get_head_entries(Some(state), &cwd, None);
                if let Some(head_entry) = head_map.get(&file) {
                    if is_false_positive_modification(&cwd, &file, head_entry) {
                        return Ok(json!("✅ 该文件内容与云端最新版本完全一致，无未提交改动（已自动修复过滤器索引对齐）。"));
                    }
                }
            }
            let abs_path = cwd.join(&file);
            let disk_len = std::fs::symlink_metadata(&abs_path).map(|m| m.len()).unwrap_or(0);
            let category = classify_file_category(&file);
            let mut command = git_command(&cwd)?;
            let diff = if status == "??" {
                if disk_len > 16 * 1024 * 1024 {
                    return Ok(json!(format!(
                        "新增大型{category}「{file}」（{}），已自动省略文本差异预览，勾选后将通过 Git LFS 安全上传。",
                        format_bytes_human(disk_len)
                    )));
                }
                if let Ok(mut f) = File::open(&abs_path) {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = f.read(&mut buf) {
                        if buf[..n].contains(&0) {
                            return Ok(json!(format!(
                                "新增二进制/工程文件「{file}」（{category} · {}），支持直接勾选提交并自动托管至大文件库。",
                                format_bytes_human(disk_len)
                            )));
                        }
                    }
                }
                #[cfg(target_os = "windows")]
                let null = "NUL";
                #[cfg(not(target_os = "windows"))]
                let null = "/dev/null";
                run(
                    command.args([
                        "diff",
                        "--no-index",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--",
                        null,
                        &file,
                    ]),
                    None,
                    true,
                )?
            } else {
                let mut diff = Vec::new();
                let check_cached = !status.starts_with(' ');
                let check_wt = !status.ends_with(' ');
                let stages: &[(&str, Option<&str>)] = match (check_cached, check_wt) {
                    (true, true) => &[("已暂存修改", Some("--cached")), ("工作区修改", None)],
                    (true, false) => &[("已暂存修改", Some("--cached"))],
                    (false, true) => &[("工作区修改", None)],
                    (false, false) => &[("工作区修改", None)],
                };
                for (label, flag) in stages {
                    let part = run(
                        git_command(&cwd)?
                            .args([
                                "--literal-pathspecs",
                                "diff",
                                "--no-ext-diff",
                                "--no-textconv",
                            ])
                            .args(*flag)
                            .args(["--", &file]),
                        None,
                        true,
                    )?;
                    if !part.is_empty() {
                        let text_part = String::from_utf8_lossy(&part);
                        if text_part.contains("Binary files ")
                            || text_part.contains("version https://git-lfs.github.com/spec/v1")
                        {
                            diff.extend_from_slice(
                                format!(
                                    "── {label} ──\n{category}「{file}」为二进制模型或 Git LFS 大文件改动（当前磁盘大小：{}）。\n请确认模型设计更新无误后勾选提交。\n",
                                    format_bytes_human(disk_len)
                                )
                                .as_bytes(),
                            );
                        } else {
                            diff.extend_from_slice(format!("── {label} ──\n").as_bytes());
                            diff.extend(part);
                        }
                    }
                }
                diff
            };
            Ok(json!(String::from_utf8_lossy(&diff)))
        }
        GitRequest::Commit { files, message, .. } => Ok(json!(commit(state, &cwd, &files, &message)?)),
        GitRequest::DiscardPaths {
            files, confirmed, ..
        } => {
            if !confirmed {
                return Err("撤销本地未提交修改属于不可恢复操作，请二次确认后果后再执行。".into());
            }
            let selected = find_changes(&cwd, &files)?;
            for item in selected {
                if item.status == "??" {
                    let abs = cwd.join(&item.path);
                    if abs.is_file() {
                        std::fs::remove_file(&abs).map_err(|e| format!("无法删除新增文件：{}", e))?;
                    }
                } else {
                    let has_head = output(&cwd, &["rev-parse", "--quiet", "--verify", "HEAD"]).is_ok();
                    let spec = format!("HEAD:{}", item.path);
                    let in_head = has_head
                        && output(&cwd, &["--literal-pathspecs", "cat-file", "-e", &spec]).is_ok();
                    if in_head {
                        output(
                            &cwd,
                            &["--literal-pathspecs", "checkout", "HEAD", "--", &item.path],
                        )?;
                    } else {
                        let _ = output(&cwd, &["--literal-pathspecs", "reset", "-q", "HEAD", "--", &item.path]);
                        let abs = cwd.join(&item.path);
                        if abs.is_file() {
                            std::fs::remove_file(&abs)
                                .map_err(|e| format!("无法清理未追踪新增文件：{}", e))?;
                        }
                    }
                }
                // Remove stale untracked companion preview step if any
                if sw_companion::is_solidworks_part_or_assembly(&item.path) {
                    let comp_rel = sw_companion::companion_rel_path(&item.path);
                    if single_path_status(&cwd, &comp_rel).ok().flatten().as_deref() == Some("??") {
                        let _ = std::fs::remove_file(cwd.join(comp_rel));
                    }
                }
            }
            state.invalidate_repo_caches(&cwd);
            Ok(json!({ "ok": true, "message": "已安全还原所选文件的本地改动。" }))
        }
        GitRequest::Identity { name, email, .. } => {
            if name.trim().is_empty()
                || !email.trim().contains('@')
                || name.contains(['\r', '\n'])
                || email.contains(['\r', '\n'])
            {
                return Err("请输入有效的提交姓名和邮箱。".into());
            }
            output(&cwd, &["config", "--local", "user.name", name.trim()])?;
            output(&cwd, &["config", "--local", "user.email", email.trim()])?;
            state.clear_identity_cache();
            Ok(json!(null))
        }
        GitRequest::History { .. } => {
            if output(&cwd, &["rev-parse", "--verify", "HEAD"]).is_err() {
                return Ok(json!([]));
            }
            let log = output(
                &cwd,
                &[
                    "log",
                    "-n",
                    "100",
                    "--date=short",
                    "--format=%H%x00%ad%x00%an%x00%D%x00%s",
                ],
            )?;
            Ok(json!(log.lines().filter_map(|line| {
                let fields: Vec<_> = line.splitn(5, '\0').collect();
                (fields.len() == 5).then(|| json!({
                    "sha": fields[0],
                    "date": fields[1],
                    "author": fields[2],
                    "refs": fields[3],
                    "subject": fields[4]
                }))
            }).collect::<Vec<_>>()))
        }
        GitRequest::Inspect { sha, .. } => {
            if !(sha.len() == 40 || sha.len() == 64)
                || !sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err("无效的提交编号。".into());
            }
            let patch = run(
                git_command(&cwd)?.args([
                    "show",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--stat",
                    "--patch",
                    &sha,
                    "--",
                ]),
                None,
                true,
            )?;
            Ok(json!(String::from_utf8_lossy(&patch)))
        }
        GitRequest::Stage { files, unstage, .. } => {
            find_changes(&cwd, &files)?;
            let paths: Vec<u8> = files
                .iter()
                .flat_map(|path| path.bytes().chain(std::iter::once(0)))
                .collect();
            let mut command = git_command(&cwd)?;
            command.arg("--literal-pathspecs");
            if unstage {
                if output(&cwd, &["rev-parse", "--verify", "HEAD"]).is_ok() {
                    command.args(["restore", "--staged"]);
                } else {
                    command.args(["reset", "--quiet"]);
                }
            } else {
                command.args(["add", "-A"]);
            }
            run(
                command.args(["--pathspec-from-file=-", "--pathspec-file-nul"]),
                Some(&paths),
                false,
            )?;
            state.invalidate_repo_caches(&cwd);
            Ok(json!(null))
        }
        GitRequest::CommitStaged { message, .. } => {
            if message.trim().is_empty() {
                return Err("请输入提交说明。".into());
            }
            state.ensure_repo_identity(&cwd);
            if let Ok(staged_raw) = run(
                git_command(&cwd)?.args([
                    "-c",
                    "core.quotepath=false",
                    "diff",
                    "--cached",
                    "--name-only",
                    "--diff-filter=AMRC",
                    "-z",
                ]),
                None,
                false,
            ) {
                let staged_paths: Vec<String> = staged_raw
                    .split(|b| *b == 0)
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| String::from_utf8(s.to_vec()).ok())
                    .collect();
                let sw_outcome = sw_companion::prepare_companions_for_commit(
                    &cwd,
                    &staged_paths,
                    state.auto_sw_preview(),
                );
                if !sw_outcome.companion_rels_to_include.is_empty() {
                    let add_spec: Vec<u8> = sw_outcome
                        .companion_rels_to_include
                        .iter()
                        .flat_map(|p| p.bytes().chain(std::iter::once(0)))
                        .collect();
                    let _ = run(
                        git_command(&cwd)?.args([
                            "--literal-pathspecs",
                            "add",
                            "--pathspec-from-file=-",
                            "--pathspec-file-nul",
                        ]),
                        Some(&add_spec),
                        false,
                    );
                }
            }
            let out = output(&cwd, &["commit", "--message", &message])?;
            state.invalidate_repo_caches(&cwd);
            Ok(json!(out))
        }
        GitRequest::Stash { operation, .. } => {
            let is_mut = !matches!(operation, StashOperation::List);
            let args: &[&str] = match operation {
                StashOperation::Save => &["stash", "push", "--include-untracked", "-m", "MTGit 临时暂存"],
                StashOperation::List => &["stash", "list"],
                StashOperation::ApplyLatest => &["stash", "apply", "stash@{0}"],
            };
            let out = output(&cwd, args)?;
            if is_mut {
                state.invalidate_repo_caches(&cwd);
            }
            Ok(json!(out))
        }
        GitRequest::Merge { branch, .. } => {
            state.ensure_repo_identity(&cwd);
            let refs = output(
                &cwd,
                &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
            )?;
            if !refs.lines().any(|name| name == branch) {
                return Err("请选择要合并的本地分支。".into());
            }
            let out = output(
                &cwd,
                &["merge", "--no-edit", "--", &format!("refs/heads/{branch}")],
            )?;
            state.invalidate_repo_caches(&cwd);
            Ok(json!(out))
        }
        GitRequest::Hunks { file, .. } => Ok(json!(text_hunks(&cwd, &file)?.1)),
        GitRequest::StageHunk { file, hunk, .. } => {
            let (header, available) = text_hunks(&cwd, &file)?;
            if !available.contains(&hunk) {
                return Err("文件差异已变化，请刷新后重新选择差异块。".into());
            }
            let patch = header + &hunk;
            run(
                git_command(&cwd)?.args(["apply", "--cached", "--recount", "-"]),
                Some(patch.as_bytes()),
                false,
            )?;
            state.invalidate_repo_caches(&cwd);
            Ok(json!(null))
        }
        GitRequest::TrackBranch { branch, .. } => {
            let name = branch
                .strip_prefix("origin/")
                .filter(|name| !name.starts_with(['-', '@']) && !name.is_empty())
                .ok_or("请选择 origin 上的分支。")?;
            output(
                &cwd,
                &[
                    "switch",
                    "--track",
                    "-c",
                    name,
                    &format!("refs/remotes/{branch}"),
                ],
            )?;
            state.invalidate_repo_caches(&cwd);
            Ok(json!(null))
        }
        GitRequest::SwitchBranch { branch, create, .. } => {
            if branch.starts_with('-') || branch.starts_with('@') {
                return Err("请输入有效的分支名称。".into());
            }
            if create {
                output(&cwd, &["switch", "-c", &branch])?;
            } else {
                output(&cwd, &["switch", "--", &branch])?;
            }
            state.invalidate_repo_caches(&cwd);
            Ok(json!(null))
        }
        GitRequest::Fetch { .. } | GitRequest::Pull { .. } | GitRequest::Push { .. } => {
            let pushing = matches!(request, GitRequest::Push { .. });
            let remote = if pushing {
                output(&cwd, &["remote", "get-url", "--push", "--all", "origin"])?
            } else {
                output(&cwd, &["remote", "get-url", "origin"])?
            };
            let remote = remote.trim_end();
            if remote.lines().count() != 1 {
                return Err("请为 origin 配置唯一远程项目地址。".into());
            }
            validate_remote(remote)?;
            let mtgit_project_id = extract_mtgit_project_id(remote);
            let branch = output(&cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
            let git_args: Vec<String> = match request {
                GitRequest::Fetch { .. } => vec!["fetch".into(), "--".into(), "origin".into()],
                GitRequest::Pull { .. } => {
                    let branch = branch?;
                    let merge = output(
                        &cwd,
                        &[
                            "config",
                            "--get",
                            &format!("branch.{}.merge", branch.trim()),
                        ],
                    )?;
                    let tracking_remote = output(
                        &cwd,
                        &[
                            "config",
                            "--get",
                            &format!("branch.{}.remote", branch.trim()),
                        ],
                    )?;
                    if tracking_remote.trim() != "origin"
                        || !merge.trim().starts_with("refs/heads/")
                    {
                        return Err("当前分支需要跟踪 origin 上的远端分支。".into());
                    }
                    vec![
                        "pull".into(),
                        "--ff-only".into(),
                        "--".into(),
                        "origin".into(),
                        merge.trim().to_string(),
                    ]
                }
                GitRequest::Push { publish, .. } => {
                    let branch = branch?;
                    let reference = format!("refs/heads/{}", branch.trim());
                    let destination = if publish {
                        reference.clone()
                    } else {
                        let tracking_remote = output(
                            &cwd,
                            &[
                                "config",
                                "--get",
                                &format!("branch.{}.remote", branch.trim()),
                            ],
                        )?;
                        let merge = output(
                            &cwd,
                            &[
                                "config",
                                "--get",
                                &format!("branch.{}.merge", branch.trim()),
                            ],
                        )?;
                        if tracking_remote.trim() != "origin"
                            || !merge.trim().starts_with("refs/heads/")
                        {
                            return Err("当前分支需要跟踪 origin 上的远端分支。".into());
                        }
                        merge.trim().to_string()
                    };
                    let mut args = vec!["push".into()];
                    if publish {
                        args.push("--set-upstream".into());
                    }
                    args.push("--".into());
                    args.push("origin".into());
                    args.push(format!("{reference}:{destination}"));
                    args
                }
                _ => unreachable!(),
            };

            let mut force_http1 = false;
            let mut refreshed_auth = false;
            let mut result = Err("Git 网络请求失败，请重试。".to_string());
            for attempt in 0..3 {
                let token = match mtgit_project_id {
                    Some(id) => Some(
                        tauri::async_runtime::block_on(crate::collaboration::grant_cached(
                            state,
                            id,
                            pushing,
                        ))
                        .map_err(|error| error.message)?
                        .0,
                    ),
                    None => None,
                };
                let mut command = git_command(&cwd)?;
                configure_network(&mut command, remote, token.as_deref(), force_http1)?;
                command.args(&git_args);
                match run(&mut command, None, false) {
                    Ok(bytes) => {
                        result = Ok(bytes);
                        break;
                    }
                    Err(err) => {
                        if token.is_some()
                            && (err.contains("401")
                                || err.contains("Authentication failed")
                                || err.contains("could not read Username"))
                        {
                            if !refreshed_auth {
                                if let Some(id) = mtgit_project_id {
                                    refreshed_auth = true;
                                    crate::collaboration::invalidate_project_grant(state, id);
                                    continue;
                                }
                            }
                            result = Err("Git 授权已失效，请重新登录 MTGit。".to_string());
                            break;
                        }
                        if attempt < 2 && is_transient_git_network_error(&err) {
                            if is_http2_git_error(&err) {
                                force_http1 = true;
                            }
                            crate::devlog::log_event(
                                "WARN",
                                "git",
                                format!(
                                    "Git 网络请求重试 (attempt={}, http1={force_http1})",
                                    attempt + 2
                                ),
                                err.chars().take(240).collect::<String>(),
                                None,
                            );
                            std::thread::sleep(std::time::Duration::from_millis(
                                1500 * (attempt as u64 + 1),
                            ));
                            continue;
                        }
                        result = Err(err);
                        break;
                    }
                }
            }
            let result = result?;
            if matches!(request, GitRequest::Pull { .. }) {
                state.invalidate_repo_caches(&cwd);
                let _ = get_head_entries(Some(state), &cwd, None);
            }
            Ok(json!(String::from_utf8_lossy(&result)))
        }
        GitRequest::OpenFolder { .. } => {
            #[cfg(target_os = "windows")]
            Command::new("explorer.exe")
                .arg(&cwd)
                .spawn()
                .map_err(|e| e.to_string())?;
            #[cfg(not(target_os = "windows"))]
            Command::new("xdg-open")
                .arg(&cwd)
                .spawn()
                .map_err(|e| e.to_string())?;
            Ok(json!(null))
        }
        GitRequest::Clone { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cloned_repo_and_crlf_or_lfs_touch_produce_zero_false_changes() {
        let bare = temp_dir("mtgit-bare");
        let work_src = temp_dir("mtgit-src");
        let work_clone = temp_dir("mtgit-clone");
        let _clean_a = Cleanup(bare.clone());
        let _clean_b = Cleanup(work_src.clone());
        let _clean_c = Cleanup(work_clone.clone());

        output(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        output(&work_src, &["init", "-b", "main"]).unwrap();
        output(&work_src, &["config", "user.name", "朱新愿"]).unwrap();
        output(&work_src, &["config", "user.email", "uid_10@mtgit.local"]).unwrap();
        output(&work_src, &["config", "commit.gpgsign", "false"]).unwrap();
        output(&work_src, &["config", "core.autocrlf", "false"]).unwrap();

        // Populate server-side files: normal text, CRLF-sensitive BOM doc, LFS pointer, .gitattributes, .mtgitkeep
        std::fs::write(work_src.join(".gitattributes"), "*.sldprt filter=lfs diff=lfs merge=lfs -text\n").unwrap();
        std::fs::create_dir_all(work_src.join("empty_folder")).unwrap();
        std::fs::write(work_src.join("empty_folder/.mtgitkeep"), "").unwrap();
        std::fs::write(work_src.join("README.md"), "# 减速机装配体\n第一行\n第二行\n").unwrap();

        let cad_payload = b"FAKE_SOLIDWORKS_BINARY_PART_BYTES_v1";
        let mut hasher = Sha256::new();
        hasher.update(cad_payload);
        let hex_sha: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{hex_sha}\nsize {}\n",
            cad_payload.len()
        );
        std::fs::write(work_src.join("bracket.sldprt"), &pointer).unwrap();

        output(&work_src, &["add", "-A"]).unwrap();
        output(&work_src, &["commit", "-m", "初始模型库"]).unwrap();
        output(&work_src, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        output(&work_src, &["push", "--no-verify", "-u", "origin", "HEAD:main"]).unwrap();

        // Clone into work_clone with deterministic settings (override LFS smudge for synthetic bare repo)
        let cloned_dest = work_clone.join("project");
        run(
            git_command(&work_clone)
                .unwrap()
                .args([
                    "-c",
                    "core.autocrlf=false",
                    "-c",
                    "filter.lfs.required=false",
                    "-c",
                    "filter.lfs.process=",
                    "-c",
                    "filter.lfs.smudge=cat",
                    "-c",
                    "filter.lfs.clean=cat",
                    "clone",
                    bare.to_str().unwrap(),
                    cloned_dest.to_str().unwrap(),
                ]),
            None,
            false,
        )
        .unwrap();
        apply_deterministic_repo_config(&cloned_dest, None, false);
        let _ = output(&cloned_dest, &["config", "--local", "filter.lfs.required", "false"]);
        let _ = output(&cloned_dest, &["config", "--local", "filter.lfs.process", ""]);
        let _ = output(&cloned_dest, &["config", "--local", "filter.lfs.smudge", "cat"]);
        let _ = output(&cloned_dest, &["config", "--local", "filter.lfs.clean", "git-lfs clean -- %f"]);

        // 1. Fresh clone must have ZERO pending changes and list real existing files (hiding .gitattributes / .mtgitkeep)
        let (changes_initial, existing_initial) = inspect_worktree(&cloned_dest).unwrap();
        assert!(
            changes_initial.is_empty(),
            "刚克隆仓库不应有任何待提交修改: {changes_initial:?}"
        );
        assert_eq!(existing_initial.len(), 2);
        assert!(existing_initial.iter().any(|f| f.path == "README.md" && !f.is_lfs));
        assert!(existing_initial
            .iter()
            .any(|f| f.path == "bracket.sldprt" && f.is_lfs && f.size == cad_payload.len() as u64));

        // 2. Simulate Windows CRLF auto-conversion + SolidWorks mtime touch on README.md -> must auto-reconcile to 0 changes!
        std::fs::write(cloned_dest.join("README.md"), "# 减速机装配体\r\n第一行\r\n第二行\r\n").unwrap();
        let (changes_crlf, _) = inspect_worktree(&cloned_dest).unwrap();
        assert!(
            changes_crlf.is_empty(),
            "CRLF 行尾漂移不应被误报为待提交变更: {changes_crlf:?}"
        );

        // 3. Simulate real LFS binary on disk matching HEAD pointer's SHA-256 -> must NOT flag as modified!
        std::fs::write(cloned_dest.join("bracket.sldprt"), cad_payload).unwrap();
        let (changes_lfs, _) = inspect_worktree(&cloned_dest).unwrap();
        assert!(
            changes_lfs.is_empty(),
            "与远端 LFS OID 相同的实体二进制文件不应误报修改: {changes_lfs:?}"
        );

        // 4. Make one real modification and one real new file -> only those 2 appear in changes, existing untouched remains in existingFiles!
        std::fs::write(cloned_dest.join("README.md"), "# 减速机装配体\n用户真实编辑了此处\n").unwrap();
        std::fs::write(cloned_dest.join("new_shaft.step"), "ISO-10303-21;\n").unwrap();
        let (changes_real, existing_real) = inspect_worktree(&cloned_dest).unwrap();
        assert_eq!(changes_real.len(), 2);
        assert!(changes_real.iter().any(|c| c.path == "README.md" && c.kind == "modified"));
        assert!(changes_real.iter().any(|c| c.path == "new_shaft.step" && c.kind == "added"));
        assert_eq!(existing_real.len(), 1);
        assert_eq!(existing_real[0].path, "bracket.sldprt");

        // 5. Reconcile non-empty existing folder without .git against bare remote
        let pre_existing_dir = temp_dir("mtgit-reconcile");
        let _clean_d = Cleanup(pre_existing_dir.clone());
        std::fs::write(pre_existing_dir.join("README.md"), "# 减速机装配体\r\n第一行\r\n第二行\r\n").unwrap();
        std::fs::write(pre_existing_dir.join("bracket.sldprt"), cad_payload).unwrap();
        std::fs::write(pre_existing_dir.join("local_only_drawing.dwg"), "DWG").unwrap();

        let branch = detect_remote_default_branch(&pre_existing_dir, bare.to_str().unwrap(), None);
        assert_eq!(branch, "main");
        run(git_command(&pre_existing_dir).unwrap().args(["init", "-b", &branch]), None, false).unwrap();
        apply_deterministic_repo_config(&pre_existing_dir, None, false);
        let _ = output(&pre_existing_dir, &["config", "--local", "filter.lfs.required", "false"]);
        let _ = output(&pre_existing_dir, &["config", "--local", "filter.lfs.process", ""]);
        let _ = output(&pre_existing_dir, &["config", "--local", "filter.lfs.smudge", "cat"]);
        let _ = output(&pre_existing_dir, &["config", "--local", "filter.lfs.clean", "git-lfs clean -- %f"]);
        output(&pre_existing_dir, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        output(&pre_existing_dir, &["fetch", "origin"]).unwrap();
        output(&pre_existing_dir, &["reset", "--mixed", "refs/remotes/origin/main"]).unwrap();

        let (rec_changes, rec_existing) = inspect_worktree(&pre_existing_dir).unwrap();
        assert_eq!(rec_changes.len(), 1, "已有目录对齐后应仅识别新增文件: {rec_changes:?}");
        assert_eq!(rec_changes[0].path, "local_only_drawing.dwg");
        assert_eq!(rec_existing.len(), 2);
    }

    #[test]
    fn persisted_session_roundtrip_and_clear_on_forget() {
        let dir = temp_dir("mtgit-session");
        let _clean = Cleanup(dir.clone());

        let state = DesktopState::default();
        state.init_persistence(dir.clone());
        {
            let mut s = state.sessions.lock().unwrap();
            s.remember_me = true;
            s.account = Some("jwt-token-xyz".into());
            s.user = Some(CachedUser {
                id: 10,
                name: "朱新愿".into(),
                role: "admin".into(),
                must_change_password: false,
                ntfy_topic: "mtgit_topic".into(),
            });
            s.repo_paths.insert(3, "D:/CAD/Proj3".into());
        }
        state.save_disk();

        // Reload in a brand-new DesktopState instance simulating app restart
        let restored = DesktopState::default();
        restored.init_persistence(dir);
        let guard = restored.sessions.lock().unwrap();
        assert_eq!(guard.account.as_deref(), Some("jwt-token-xyz"));
        assert_eq!(guard.user.as_ref().map(|u| u.name.as_str()), Some("朱新愿"));
        assert_eq!(guard.repo_paths.get(&3).map(String::as_str), Some("D:/CAD/Proj3"));
    }

    #[test]
    fn selected_files_commit_without_unrelated_staged_changes() {
        let path = temp_dir("mtgit-select");
        let _cleanup = Cleanup(path.clone());
        let git = |args: &[&str]| output(&path, args).unwrap();
        let write = |name: &str, value: &str| std::fs::write(path.join(name), value).unwrap();

        let state = DesktopState::default();
        {
            let mut s = state.sessions.lock().unwrap();
            s.user = Some(CachedUser {
                id: 7,
                name: "张工".into(),
                role: "member".into(),
                must_change_password: false,
                ntfy_topic: "".into(),
            });
        }

        git(&["init", "-b", "main"]);
        git(&["config", "commit.gpgsign", "false"]);
        write("baseline.txt", "before");
        write("unrelated.txt", "also before");
        commit(
            &state,
            &path,
            &["baseline.txt".into(), "unrelated.txt".into()],
            "initial",
        )
        .unwrap();

        std::fs::remove_file(path.join("baseline.txt")).unwrap();
        write("unrelated.txt", "already staged");
        git(&["add", "--", "unrelated.txt"]);
        write("图纸 [1].txt", "new file");
        write("unselected.txt", "leave me here");

        let selected = vec!["baseline.txt".into(), "图纸 [1].txt".into()];
        commit(&state, &path, &selected, "selected files").unwrap();
        assert_eq!(git(&["show", "HEAD:图纸 [1].txt"]), "new file");
        assert_eq!(git(&["show", "HEAD:unrelated.txt"]), "also before");
        assert!(output(&path, &["show", "HEAD:baseline.txt"]).is_err());
        assert_eq!(
            git(&["diff", "--cached", "--name-only"]).trim(),
            "unrelated.txt"
        );
        assert!(raw_changes(&path)
            .unwrap()
            .iter()
            .any(|change| change.path == "unselected.txt" && change.status == "??"));

        let as_text = path.to_string_lossy().into_owned();
        let command = |request| execute(&state, request).unwrap();
        command(GitRequest::Stage {
            path: as_text.clone(),
            files: vec!["unselected.txt".into()],
            unstage: false,
        });
        assert!(git(&["diff", "--cached", "--name-only"]).contains("unselected.txt"));
        command(GitRequest::Stage {
            path: as_text.clone(),
            files: vec!["unselected.txt".into()],
            unstage: true,
        });
        assert!(!git(&["diff", "--cached", "--name-only"]).contains("unselected.txt"));
        command(GitRequest::CommitStaged {
            path: as_text.clone(),
            message: "staged-only".into(),
        });
        assert_eq!(git(&["show", "HEAD:unrelated.txt"]), "already staged");
        let history = command(GitRequest::History {
            path: as_text.clone(),
        });
        assert_eq!(history[0]["subject"], "staged-only");
        assert_eq!(history[0]["author"], "张工");

        // DiscardPaths with confirmed: true restores modified tracked file and deletes untracked file
        write("unrelated.txt", "accidental edit");
        write("temp_scratch.txt", "to discard");
        command(GitRequest::DiscardPaths {
            path: as_text.clone(),
            files: vec!["unrelated.txt".into(), "temp_scratch.txt".into()],
            confirmed: true,
        });
        assert_eq!(std::fs::read_to_string(path.join("unrelated.txt")).unwrap(), "already staged");
        assert!(!path.join("temp_scratch.txt").exists());
    }

    #[test]
    fn fast_status_cache_diff_and_mock_sw_companion_commit() {
        let bare = temp_dir("mtgit-v140-bare");
        let work = temp_dir("mtgit-v140-work");
        let _clean_a = Cleanup(bare.clone());
        let _clean_b = Cleanup(work.clone());

        output(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        output(&work, &["init", "-b", "main"]).unwrap();
        output(&work, &["config", "user.name", "朱新愿"]).unwrap();
        output(&work, &["config", "user.email", "uid_10@mtgit.local"]).unwrap();
        output(&work, &["config", "commit.gpgsign", "false"]).unwrap();
        output(&work, &["config", "core.autocrlf", "false"]).unwrap();
        output(&work, &["config", "core.filemode", "false"]).unwrap();
        output(&work, &["config", "core.quotepath", "false"]).unwrap();

        let state = DesktopState::default();
        {
            let mut s = state.sessions.lock().unwrap();
            s.user = Some(CachedUser {
                id: 10,
                name: "朱新愿".into(),
                role: "admin".into(),
                must_change_password: false,
                ntfy_topic: "".into(),
            });
        }

        std::fs::write(work.join(".gitattributes"), "*.sldprt filter=lfs diff=lfs merge=lfs -text\n").unwrap();
        std::fs::write(work.join("gearbox.step"), "ISO-10303-21;\nHEADER;\nENDSEC;\n").unwrap();
        output(&work, &["add", "-A"]).unwrap();
        output(&work, &["commit", "-m", "init"]).unwrap();
        output(&work, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();

        // 1. Add binary untracked file -> fast 4KB binary sniff diff works without loading whole file
        let mut fake_bin = vec![0x4Eu8, 0xB6, 0x0A, 0x97, 0x00, 0x01, 0x02];
        fake_bin.resize(16384, 0x55);
        std::fs::write(work.join("housing.SLDPRT"), &fake_bin).unwrap();
        std::fs::write(work.join("notes.txt"), "hello\n").unwrap();

        let work_str = work.to_string_lossy().into_owned();
        let st1 = execute(&state, GitRequest::Status { path: work_str.clone() }).unwrap();
        assert_eq!(st1["changes"].as_array().unwrap().len(), 2);
        assert_eq!(st1["existingCount"].as_u64(), Some(1));

        // 2. Diff on untracked binary & text paths
        let diff_bin = execute(&state, GitRequest::Diff {
            path: work_str.clone(),
            file: "housing.SLDPRT".into(),
        }).unwrap();
        assert!(diff_bin.as_str().unwrap().contains("新增二进制/工程文件"));
        let diff_txt = execute(&state, GitRequest::Diff {
            path: work_str.clone(),
            file: "notes.txt".into(),
        }).unwrap();
        assert!(diff_txt.as_str().unwrap().contains("+hello"));

        // 3. Auto SolidWorks companion STEP export via env hook during commit
        std::env::set_var("MTGIT_MOCK_SW_COMPANION_STEP", "ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n");
        let commit_res = execute(
            &state,
            GitRequest::Commit {
                path: work_str.clone(),
                files: vec!["housing.SLDPRT".into()],
                message: "提交机壳零件".into(),
            },
        );
        std::env::remove_var("MTGIT_MOCK_SW_COMPANION_STEP");
        let commit_msg = commit_res.unwrap();
        assert!(commit_msg.as_str().unwrap().contains("SolidWorks"));

        // Companion file exists in HEAD commit AND is completely hidden from inspect_worktree / Status!
        assert!(work.join(".__mtgit_companion/housing.SLDPRT.step").is_file());
        let head_tree = output(&work, &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap();
        assert!(head_tree.contains(".__mtgit_companion/housing.SLDPRT.step"));

        let st2 = execute(&state, GitRequest::Status { path: work_str }).unwrap();
        let existing_paths: Vec<&str> = st2["existingFiles"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["path"].as_str())
            .collect();
        assert!(existing_paths.contains(&"housing.SLDPRT"));
        assert!(!existing_paths.iter().any(|p| p.contains(".__mtgit_companion")));
    }

    #[test]
    fn windows_ignorecase_uppercase_raw_sldprt_produces_zero_false_modifications() {
        let bare = temp_dir("mtgit-case-bare");
        let work_linux = temp_dir("mtgit-case-linux");
        let work_win = temp_dir("mtgit-case-win");
        let _c1 = Cleanup(bare.clone());
        let _c2 = Cleanup(work_linux.clone());
        let _c3 = Cleanup(work_win.clone());

        output(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        output(&work_linux, &["init", "-b", "main"]).unwrap();
        output(&work_linux, &["config", "user.name", "朱新愿"]).unwrap();
        output(&work_linux, &["config", "user.email", "uid_10@mtgit.local"]).unwrap();
        output(&work_linux, &["config", "commit.gpgsign", "false"]).unwrap();
        output(&work_linux, &["config", "core.autocrlf", "false"]).unwrap();

        // Simulate Linux repo with lowercase *.sldprt rule and UPPERCASE raw non-LFS .SLDPRT blobs
        std::fs::write(work_linux.join(".gitattributes"), "*.sldprt filter=lfs diff=lfs merge=lfs -text\n").unwrap();
        std::fs::create_dir_all(work_linux.join("swmodels")).unwrap();
        let mut sld_a = vec![0x4Eu8, 0xB6, 0x0A, 0x97];
        sld_a.resize(53_098, 0x2A);
        let mut sld_b = vec![0x4Eu8, 0xB6, 0x0A, 0x97];
        sld_b.resize(68_549, 0x7C);
        let path_a = "swmodels/1.2x28x8_铝合金_超容前后挡板.SLDPRT";
        let path_b = "swmodels/28x14x9_设备_XT30 与导线包络 [1].SLDPRT";
        std::fs::write(work_linux.join(path_a), &sld_a).unwrap();
        std::fs::write(work_linux.join(path_b), &sld_b).unwrap();

        output(&work_linux, &["add", "-A"]).unwrap();
        output(&work_linux, &["commit", "-m", "Linux upload raw uppercase SLDPRT"]).unwrap();
        output(&work_linux, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        output(&work_linux, &["push", "--no-verify", "-u", "origin", "HEAD:main"]).unwrap();

        // Clone to simulate Windows NTFS (core.ignorecase = true + active LFS clean filter!)
        let cloned = work_win.join("proj21");
        output(&work_win, &["clone", bare.to_str().unwrap(), cloned.to_str().unwrap()]).unwrap();
        output(&cloned, &["config", "--local", "core.ignorecase", "true"]).unwrap();
        output(&cloned, &["config", "--local", "core.autocrlf", "false"]).unwrap();
        // Inject a synthetic filter that simulates git-lfs converting raw binary to an LFS pointer if invoked
        output(&cloned, &["config", "--local", "filter.lfs.required", "false"]).unwrap();
        output(&cloned, &["config", "--local", "filter.lfs.clean", "printf 'version https://git-lfs.github.com/spec/v1\\noid sha256:0000000000000000000000000000000000000000000000000000000000000000\\nsize 53098\\n'"]).unwrap();
        output(&cloned, &["config", "--local", "filter.lfs.smudge", "cat"]).unwrap();

        // Rewrite mtimes so Git runs filter/stat check against Windows core.ignorecase=true
        std::fs::write(cloned.join(path_a), &sld_a).unwrap();
        std::fs::write(cloned.join(path_b), &sld_b).unwrap();

        // Native git check-attr before MTGit reconciliation WOULD have filter=lfs due to core.ignorecase=true!
        let before_attr = output(&cloned, &["check-attr", "filter", "--", path_a]).unwrap();
        assert!(before_attr.contains("lfs"), "precondition: case-insensitive windows sees filter=lfs: {before_attr}");

        let state = DesktopState::default();
        let st = execute(&state, GitRequest::Status { path: cloned.to_string_lossy().into_owned() }).unwrap();
        assert_eq!(st["changes"].as_array().unwrap().len(), 0, "Raw uppercase SLDPRT must NEVER show fake modifications after reconcile: {st}");
        assert_eq!(st["existingCount"].as_u64(), Some(2));

        // Even native git status on disk must now be 100% clean because .git/info/attributes overrides filter!
        let native_status = output(&cloned, &["status", "--porcelain=v1"]).unwrap();
        assert_eq!(native_status.trim(), "", "Native git status must also be clean: {native_status}");

        // Now modify one SLDPRT genuinely on disk -> ONLY that 1 file appears in changes!
        let mut sld_a_edited = sld_a.clone();
        sld_a_edited.push(0x99);
        std::fs::write(cloned.join(path_a), &sld_a_edited).unwrap();
        let st_edited = execute(&state, GitRequest::Status { path: cloned.to_string_lossy().into_owned() }).unwrap();
        let changes = st_edited["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["path"].as_str(), Some(path_a));
    }

    #[test]
    fn git_network_tuning_and_transient_error_classification() {
        let remote = "https://mtgit.zxymiku.top/api/git/50.git";
        let pairs = git_network_config_pairs(remote, "tok_abc", false, false);
        assert!(pairs.iter().any(|(k, v)| k == "http.postBuffer" && v == "52428800"));
        assert!(pairs.iter().any(|(k, v)| k == "lfs.concurrenttransfers" && v == "4"));
        assert!(pairs.iter().any(|(k, v)| k == "lfs.transfer.maxretries" && v == "4"));
        assert!(pairs.iter().any(|(k, v)| k == "lfs.tustransfers" && v == "false"));
        assert!(!pairs.iter().any(|(k, _)| k == "http.version"));

        let fallback = git_network_config_pairs(remote, "tok_abc", true, true);
        assert!(fallback.iter().any(|(k, v)| k == "http.version" && v == "HTTP/1.1"));
        assert!(fallback.iter().any(|(k, v)| k == &format!("http.{remote}.proxy") && v.is_empty()));

        assert!(is_transient_git_network_error("LFS: Client error: https://mtgit.zxymiku.top/api/git/50.git/info/lfs/objects/abc/123"));
        assert!(is_transient_git_network_error("fatal: unable to access '...': HTTP/2 stream 1 was not closed cleanly: CANCEL (err 8)"));
        assert!(is_http2_git_error("HTTP/2 stream 1 was not closed cleanly: RST_STREAM"));
        assert!(!is_transient_git_network_error("! [rejected] main -> main (non-fast-forward)"));
        assert!(!is_transient_git_network_error("remote: HTTP 507 该操作会超过项目存储配额"));
    }
}
