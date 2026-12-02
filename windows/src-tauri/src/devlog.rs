use crate::collaboration::{ApiError, Client};
use crate::desktop_git::{local, server_origin, DesktopState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

const MAX_LOG_ENTRIES: usize = 1000;
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevLogEntry {
    pub seq: u64,
    pub ts: String,
    pub level: String,
    pub category: String,
    pub title: String,
    pub detail: String,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DevModeConfig {
    enabled: bool,
}

struct DevLogInner {
    enabled: bool,
    data_dir: Option<PathBuf>,
    config_file: Option<PathBuf>,
    log_file: Option<PathBuf>,
    next_seq: u64,
    entries: VecDeque<DevLogEntry>,
}

impl Default for DevLogInner {
    fn default() -> Self {
        Self {
            enabled: false,
            data_dir: None,
            config_file: None,
            log_file: None,
            next_seq: 1,
            entries: VecDeque::with_capacity(256),
        }
    }
}

static DEVLOG: OnceLock<Mutex<DevLogInner>> = OnceLock::new();

fn store() -> &'static Mutex<DevLogInner> {
    DEVLOG.get_or_init(|| Mutex::new(DevLogInner::default()))
}

fn utc_timestamp_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = secs.div_euclid(86400);
    let day_secs = secs.rem_euclid(86400);
    let hour = day_secs / 3600;
    let minute = (day_secs % 3600) / 60;
    let second = day_secs % 60;

    // Howard Hinnant civil-from-days algorithm
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub fn init(data_dir: PathBuf) {
    let logs_dir = data_dir.join("logs");
    let _ = std::fs::create_dir_all(&logs_dir);
    let cfg_path = data_dir.join("dev-mode.json");
    let log_path = logs_dir.join("mtgit-dev.log");

    let saved_enabled = std::fs::read_to_string(&cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<DevModeConfig>(&s).ok())
        .map(|c| c.enabled)
        .unwrap_or(false);

    if let Ok(mut guard) = store().lock() {
        guard.enabled = saved_enabled;
        guard.data_dir = Some(data_dir);
        guard.config_file = Some(cfg_path);
        guard.log_file = Some(log_path);
    }

    log_event(
        "INFO",
        "system",
        "MTGit 桌面工作台初始化",
        format!(
            "version={}, server={}, devMode={}",
            env!("CARGO_PKG_VERSION"),
            server_origin(),
            saved_enabled
        ),
        None,
    );
}

pub fn is_enabled() -> bool {
    store().lock().map(|g| g.enabled).unwrap_or(false)
}

fn truncate_str(s: String, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s;
    }
    let prefix: String = s.chars().take(max_chars).collect();
    format!("{prefix}...(truncated)")
}

fn append_line_with_rotation(log_path: &Path, line: &str) {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(log_path) {
        if meta.len() >= MAX_LOG_FILE_BYTES {
            let rotated = log_path.with_extension("log.1");
            let _ = std::fs::remove_file(&rotated);
            let _ = std::fs::rename(log_path, &rotated);
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{line}");
    }
}

pub fn log_event(
    level: &str,
    category: &str,
    title: impl Into<String>,
    detail: impl Into<String>,
    duration_ms: Option<u64>,
) {
    let lvl = level.trim().to_ascii_uppercase();
    let cat = category.trim().to_string();
    let entry_title = truncate_str(title.into(), 300);
    let entry_detail = truncate_str(detail.into(), 8000);
    let ts = utc_timestamp_now();

    let Ok(mut guard) = store().lock() else {
        return;
    };
    let seq = guard.next_seq;
    guard.next_seq += 1;

    let entry = DevLogEntry {
        seq,
        ts: ts.clone(),
        level: lvl.clone(),
        category: cat.clone(),
        title: entry_title.clone(),
        detail: entry_detail.clone(),
        duration_ms,
    };
    if guard.entries.len() >= MAX_LOG_ENTRIES {
        guard.entries.pop_front();
    }
    guard.entries.push_back(entry);

    let should_persist =
        guard.enabled || lvl == "ERROR" || lvl == "WARN" || cat == "sw_preview" || cat == "updater";
    if should_persist {
        if let Some(log_path) = guard.log_file.clone() {
            let dur_part = duration_ms
                .map(|d| format!(" [{d}ms]"))
                .unwrap_or_default();
            let sanitized_detail = entry_detail.replace(['\r', '\n'], " | ");
            let line = if sanitized_detail.is_empty() {
                format!("[{ts}] #{seq} [{lvl}] [{cat}]{dur_part} {entry_title}")
            } else {
                format!("[{ts}] #{seq} [{lvl}] [{cat}]{dur_part} {entry_title} :: {sanitized_detail}")
            };
            append_line_with_rotation(&log_path, &line);
        }
    }
}

#[tauri::command]
pub fn get_dev_mode_state(window: WebviewWindow) -> Result<Value, String> {
    local(&window)?;
    let guard = store().lock().map_err(|e| e.to_string())?;
    let log_path_str = guard
        .log_file
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let log_size_bytes = guard
        .log_file
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    Ok(json!({
        "enabled": guard.enabled,
        "entryCount": guard.entries.len(),
        "nextSeq": guard.next_seq,
        "logFile": log_path_str,
        "logSizeBytes": log_size_bytes,
    }))
}

#[tauri::command]
pub fn set_dev_mode(window: WebviewWindow, enabled: bool) -> Result<Value, String> {
    local(&window)?;
    let cfg_path = {
        let mut guard = store().lock().map_err(|e| e.to_string())?;
        guard.enabled = enabled;
        guard.config_file.clone()
    };
    if let Some(p) = cfg_path {
        if let Ok(bytes) = serde_json::to_vec_pretty(&DevModeConfig { enabled }) {
            let _ = std::fs::write(p, bytes);
        }
    }
    log_event(
        "INFO",
        "system",
        if enabled { "已开启开发者调试模式" } else { "已关闭开发者详细日志模式" },
        "",
        None,
    );
    get_dev_mode_state(window)
}

#[tauri::command]
pub fn get_dev_logs(
    window: WebviewWindow,
    since_seq: Option<u64>,
    category: Option<String>,
    level: Option<String>,
    limit: Option<usize>,
) -> Result<Value, String> {
    local(&window)?;
    let guard = store().lock().map_err(|e| e.to_string())?;
    let cat_filter = category.unwrap_or_default().trim().to_ascii_lowercase();
    let lvl_filter = level.unwrap_or_default().trim().to_ascii_uppercase();
    let since = since_seq.unwrap_or(0);
    let max_items = limit.unwrap_or(300).min(MAX_LOG_ENTRIES);

    let filtered: Vec<DevLogEntry> = guard
        .entries
        .iter()
        .filter(|e| e.seq > since)
        .filter(|e| cat_filter.is_empty() || e.category.to_ascii_lowercase() == cat_filter)
        .filter(|e| lvl_filter.is_empty() || e.level.to_ascii_uppercase() == lvl_filter)
        .cloned()
        .collect();

    let total = filtered.len();
    let start = total.saturating_sub(max_items);
    let items = &filtered[start..];

    Ok(json!({
        "enabled": guard.enabled,
        "totalBuffered": guard.entries.len(),
        "totalMatched": total,
        "latestSeq": guard.next_seq.saturating_sub(1),
        "entries": items,
    }))
}

#[tauri::command]
pub fn clear_dev_logs(window: WebviewWindow) -> Result<Value, String> {
    local(&window)?;
    let log_file = {
        let mut guard = store().lock().map_err(|e| e.to_string())?;
        guard.entries.clear();
        guard.log_file.clone()
    };
    if let Some(p) = log_file {
        let _ = File::create(p);
    }
    log_event("INFO", "system", "已清空开发者缓冲区与本地日志文件", "", None);
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub fn append_client_dev_log(
    window: WebviewWindow,
    level: String,
    category: String,
    title: String,
    detail: String,
) -> Result<(), String> {
    local(&window)?;
    log_event(&level, &category, title, detail, None);
    Ok(())
}

#[tauri::command]
pub fn open_dev_log_dir(window: WebviewWindow) -> Result<Value, String> {
    local(&window)?;
    let dir = {
        let guard = store().lock().map_err(|e| e.to_string())?;
        guard
            .log_file
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf))
    }
    .ok_or_else(|| "日志目录尚未初始化。".to_string())?;
    let _ = std::fs::create_dir_all(&dir);

    #[cfg(target_os = "windows")]
    std::process::Command::new("explorer.exe")
        .arg(&dir)
        .spawn()
        .map_err(|e| e.to_string())?;
    #[cfg(not(target_os = "windows"))]
    std::process::Command::new("xdg-open")
        .arg(&dir)
        .spawn()
        .map_err(|e| e.to_string())?;

    Ok(json!({ "ok": true, "dir": dir.to_string_lossy() }))
}

#[tauri::command]
pub async fn export_dev_logs(app: AppHandle, window: WebviewWindow) -> Result<Option<String>, String> {
    local(&window)?;
    let suggested = format!("mtgit-dev-logs-{}.log", &utc_timestamp_now()[..10]);
    let picked = app
        .dialog()
        .file()
        .set_parent(&window)
        .set_title("导出 MTGit 开发者诊断日志")
        .set_file_name(&suggested)
        .blocking_save_file();
    let Some(entry) = picked else {
        return Ok(None);
    };
    let dest = entry.into_path().map_err(|e| e.to_string())?;

    let (enabled, log_file, snapshot): (bool, String, Vec<DevLogEntry>) = {
        let guard = store().lock().map_err(|e| e.to_string())?;
        (
            guard.enabled,
            guard
                .log_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            guard.entries.iter().cloned().collect(),
        )
    };

    let mut out = String::new();
    out.push_str("=== MTGit Desktop Developer Diagnostic Log Export ===\n");
    out.push_str(&format!("ExportedAt: {}\n", utc_timestamp_now()));
    out.push_str(&format!("ClientVersion: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("Platform: {} / {}\n", std::env::consts::OS, std::env::consts::ARCH));
    out.push_str(&format!("ServerOrigin: {}\n", server_origin()));
    out.push_str(&format!("DevModeEnabled: {enabled}\n"));
    out.push_str(&format!("LogFile: {log_file}\n"));
    out.push_str(&format!("Entries: {}\n\n", snapshot.len()));
    for e in snapshot {
        let dur = e.duration_ms.map(|d| format!(" [{d}ms]")).unwrap_or_default();
        out.push_str(&format!(
            "[{}] #{} [{}] [{}]{} {}\n",
            e.ts, e.seq, e.level, e.category, dur, e.title
        ));
        if !e.detail.is_empty() {
            out.push_str(&format!("    {}\n", e.detail));
        }
    }
    std::fs::write(&dest, out.as_bytes()).map_err(|e| e.to_string())?;
    Ok(Some(dest.to_string_lossy().into_owned()))
}

fn run_cli_version(program: &str, args: &[&str]) -> String {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    match cmd.output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                String::from_utf8_lossy(&out.stderr).trim().to_string()
            } else {
                text
            }
        }
        Err(e) => format!("不可用 ({e})"),
    }
}

async fn measure_response(
    request: reqwest::RequestBuilder,
    expected_status: u16,
    limit: usize,
    sample_size: Option<usize>,
) -> (Value, Vec<u8>) {
    let started = Instant::now();
    let mut report = json!({ "ok": false, "stage": "headers" });
    let mut body = Vec::new();
    let mut bytes = 0;
    let mut body_started = None;
    let result = async {
        let mut response = request.header(reqwest::header::ACCEPT_ENCODING, "identity")
            .timeout(Duration::from_secs(if sample_size.is_some() { 45 } else { 10 }))
            .send().await.map_err(|e| {
                if e.is_connect() { report["stage"] = json!("connect"); }
                e.without_url().to_string()
            })?;
        report["status"] = json!(response.status().as_u16());
        report["protocol"] = json!(format!("{:?}", response.version()));
        report["headerMs"] = json!(started.elapsed().as_millis() as u64);
        report["trace"] = json!(crate::collaboration::response_trace(&response));
        report["cache"] = json!(response.headers().get("cf-cache-status").and_then(|value| value.to_str().ok()));
        if response.status().as_u16() != expected_status {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        if let Some(total) = sample_size {
            let range = format!("bytes 0-{}/{total}", limit - 1);
            if response.headers().get(reqwest::header::CONTENT_RANGE).and_then(|value| value.to_str().ok()) != Some(range.as_str())
                || response.headers().get(reqwest::header::CONTENT_ENCODING).is_some_and(|value| value != "identity")
                || response.content_length().is_some_and(|length| length != limit as u64) {
                return Err("服务器返回的测速分段无效。".into());
            }
        }
        report["stage"] = json!("body");
        body_started = Some(Instant::now());
        while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url().to_string())? {
            if chunk.len() > limit - bytes {
                return Err("响应超过测速范围。".into());
            }
            bytes += chunk.len();
            if sample_size.is_none() {
                body.extend_from_slice(&chunk);
            } else if bytes == limit {
                break;
            }
        }
        if sample_size.is_some() && bytes != limit {
            return Err("实际接收的字节数与测速范围不一致。".into());
        }
        Ok::<_, String>(())
    }.await;
    let elapsed = started.elapsed();
    report["latencyMs"] = json!(elapsed.as_millis() as u64);
    report["bytes"] = json!(bytes);
    match result {
        Ok(()) => {
            if let Some(body_started) = body_started.filter(|_| sample_size.is_some()) {
                let body_elapsed = body_started.elapsed();
                report["bodyMs"] = json!(body_elapsed.as_millis() as u64);
                report["bodyMbps"] = json!(bytes as f64 * 8.0 / body_elapsed.as_secs_f64().max(0.001) / 1_000_000.0);
                report["endToEndMbps"] = json!(bytes as f64 * 8.0 / elapsed.as_secs_f64().max(0.001) / 1_000_000.0);
            }
            report["stage"] = json!("complete");
            report["ok"] = json!(true);
        }
        Err(error) => report["error"] = json!(error),
    }
    (report, body)
}

async fn check_network(client: &reqwest::Client, origin: &str, probe_download: bool) -> (Value, Value) {
    let (mut manifest_report, manifest_body) = measure_response(
        client.get(format!("{origin}/api/client-updates/manifest")).header(reqwest::header::ACCEPT, "application/json"),
        200,
        64 * 1024,
        None,
    ).await;
    let manifest = serde_json::from_slice::<Value>(&manifest_body).ok().filter(|m| m["ok"] == true);
    if manifest_report["ok"] == true && manifest.is_none() {
        manifest_report["ok"] = json!(false);
        manifest_report["error"] = json!("更新清单不是有效的 JSON 响应。");
    }
    let mut download_report = Value::Null;
    if probe_download {
        if let Some((path, size, total)) = manifest.as_ref().and_then(crate::updater::signed_update_sample) {
            let probe_url = if path.starts_with("https://") || path.starts_with("http://") {
                path.to_owned()
            } else {
                format!("{origin}{path}")
            };
            let (report, _) = measure_response(
                client.get(probe_url).header(reqwest::header::RANGE, format!("bytes=0-{}", size - 1)),
                206,
                size,
                Some(total),
            ).await;
            download_report = report;
        }
    }
    (manifest_report, download_report)
}

#[tauri::command]
pub async fn run_dev_diagnostics(
    window: WebviewWindow,
    state: State<'_, DesktopState>,
    client: State<'_, Client>,
    probe_sw_com: Option<bool>,
    clear_repo_caches: Option<bool>,
    probe_network: Option<bool>,
) -> Result<Value, ApiError> {
    local(&window)?;

    let cleared_caches = clear_repo_caches.unwrap_or(false);
    if cleared_caches {
        state.clear_all_repo_caches();
        log_event("INFO", "git", "手动清理桌面端全量仓库指纹与 HEAD 缓存", "", None);
    }

    let (authenticated, user_name, user_role, repo_paths, recent_paths) = {
        let g = state.sessions.lock().map_err(|e| e.to_string())?;
        (
            g.account.is_some(),
            g.user.as_ref().map(|u| u.name.clone()).unwrap_or_default(),
            g.user.as_ref().map(|u| u.role.clone()).unwrap_or_default(),
            g.repo_paths.clone(),
            g.recent_paths.clone(),
        )
    };

    let origin = server_origin();
    let compare_network = probe_network.unwrap_or(false);
    let (server_check, primary_download) = check_network(&client.0, origin, compare_network).await;
    let network_comparison = if compare_network {
        let (alternate, alternate_download) = check_network(Client::negotiated(), origin, true).await;
        json!({
            "http1": { "manifest": server_check, "downloadSample": primary_download },
            "negotiated": { "manifest": alternate, "downloadSample": alternate_download },
        })
    } else {
        Value::Null
    };

    let git_version = tauri::async_runtime::spawn_blocking(|| run_cli_version("git", &["--version"]))
        .await
        .unwrap_or_default();
    let git_lfs_version = tauri::async_runtime::spawn_blocking(|| run_cli_version("git-lfs", &["version"]))
        .await
        .unwrap_or_default();

    let sw_installed = crate::sw_companion::detect_solidworks_installed();
    let sw_probe = if probe_sw_com.unwrap_or(false) {
        Some(
            tauri::async_runtime::spawn_blocking(crate::sw_companion::probe_solidworks_com)
                .await
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };

    let (log_file, log_size) = {
        let g = store().lock().map_err(|e| e.to_string())?;
        let p = g.log_file.as_ref().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
        let sz = g
            .log_file
            .as_ref()
            .and_then(|x| std::fs::metadata(x).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        (p, sz)
    };

    log_event(
        "INFO",
        "diagnostics",
        "执行环境诊断与自检",
        format!("swInstalled={sw_installed}, clearedCaches={cleared_caches}, probeSw={}", sw_probe.is_some()),
        None,
    );
    if compare_network {
        log_event("INFO", "network", "HTTP/1.1 与备用连接测速", network_comparison.to_string(), None);
    }

    Ok(json!({
        "clientVersion": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "serverOrigin": origin,
        "serverCheck": server_check,
        "networkComparison": network_comparison,
        "authenticated": authenticated,
        "userName": user_name,
        "userRole": user_role,
        "repoBindings": repo_paths,
        "recentPathsCount": recent_paths.len(),
        "gitVersion": git_version,
        "gitLfsVersion": git_lfs_version,
        "swInstalled": sw_installed,
        "swProbe": sw_probe,
        "logFile": log_file,
        "logSizeBytes": log_size,
        "clearedCaches": cleared_caches,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_and_persistence_roundtrip() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let tmp = std::env::temp_dir().join(format!("mtgit-devlog-test-{}-{nonce}", std::process::id()));
        init(tmp.clone());

        log_event("INFO", "sw_preview", "测试日志写入", "stepBytes=1024", Some(42));
        log_event("ERROR", "api", "测试错误日志", "status=500", Some(120));

        let g = store().lock().unwrap();
        assert!(g.entries.iter().any(|e| e.category == "sw_preview" && e.title == "测试日志写入"));
        assert!(g.log_file.as_ref().unwrap().is_file());
        drop(g);

        let _ = std::fs::remove_dir_all(tmp);
    }
}
