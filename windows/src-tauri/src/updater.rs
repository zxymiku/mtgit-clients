use crate::collaboration::{
    refused_local_proxy, remember_direct_connection, request_json, response_trace,
    retryable_http_status, ApiError, Client,
};
use crate::desktop_git::{local, server_origin};
use crate::parallel_download::{DownloadFile, Progress, RangeDownload, TransferError};
use flate2::read::GzDecoder;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};
#[cfg(any(target_os = "windows", test))]
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
use tauri::{ipc::Channel, AppHandle, State, WebviewWindow};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_GZ_BYTES: usize = 32 * 1024 * 1024;
const MAX_EXE_BYTES: usize = 128 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const DOWNLOAD_HEADERS_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(25);
const DOWNLOAD_ATTEMPTS: usize = 6;
const OTA_PUBLIC_KEY: &str = include_str!("ota_public_key.hex");
const MANIFEST_REUSE_AGE: Duration = Duration::from_secs(45);
static CHECKED_MANIFEST: Mutex<Option<(Instant, Value)>> = Mutex::new(None);
static UPDATE_DOWNLOAD: Mutex<Option<RangeDownload>> = Mutex::new(None);

#[derive(Serialize)]
#[serde(tag = "stage", rename_all = "camelCase")]
pub enum UpdateProgress {
    Checking,
    Downloading {
        received: usize,
        total: usize,
        #[serde(rename = "bytesPerSecond")]
        bytes_per_second: u64,
    },
    Resuming {
        received: usize,
        total: usize,
    },
    Verifying,
    Extracting,
    Installing,
    #[cfg(target_os = "windows")]
    WaitingForApproval,
    Restarting,
}

#[cfg(any(target_os = "windows", test))]
fn backup_path(target: &Path) -> PathBuf {
    let mut path = target.as_os_str().to_owned();
    path.push(".old");
    path.into()
}

pub fn cleanup_old_binary() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    for ext in ["exe.old", "exe.new", "old", "new"] {
        let candidate = exe.with_extension(ext);
        if candidate.is_file() {
            let _ = fs::remove_file(candidate);
        }
    }
}

fn parse_semver(v: &str) -> (u32, u32, u32) {
    let clean = v.trim().trim_start_matches(['v', 'V']);
    let mut parts = clean.split('.').map(|s| s.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    parse_semver(latest) > parse_semver(current)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn hex_bytes(value: &str, length: usize) -> Option<Vec<u8>> {
    if value.len() != length * 2 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16).ok())
        .collect()
}

struct SignedOta<'a> {
    url: &'a str,
    fallback_url: Option<&'a str>,
    gz_size: usize,
    gz_sha: &'a str,
    exe_size: usize,
    exe_sha: &'a str,
}

fn is_safe_url_str(url: &str) -> bool {
    !url.is_empty()
        && url.len() <= 512
        && !url.contains("..")
        && !url.chars().any(char::is_whitespace)
}

fn expected_ota_filename(version: &str) -> String {
    format!("mtgit-windows-x64-ota-v{version}.exe.gz")
}

fn is_allowed_ota_url(url: &str, version: &str) -> bool {
    if !is_safe_url_str(url) {
        return false;
    }
    let file = expected_ota_filename(version);
    if url == format!("/api/client-releases/download/{file}") {
        return true;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let path = parsed.path();
    if host.eq_ignore_ascii_case("gh-proxy.com") {
        path.starts_with("/https://github.com/zxymiku/mtgit-clients/releases/download/")
            && path.ends_with(&format!("/{file}"))
    } else if host.eq_ignore_ascii_case("github.com") {
        path.starts_with("/zxymiku/mtgit-clients/releases/download/")
            && path.ends_with(&format!("/{file}"))
    } else {
        false
    }
}

pub(crate) fn is_allowed_external_download_url(url: &str) -> bool {
    if !is_safe_url_str(url) {
        return false;
    }
    if url == format!("{}/downloads", server_origin()) {
        return true;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https"
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let path = parsed.path();
    if host.eq_ignore_ascii_case("gh-proxy.com") {
        path.starts_with("/https://github.com/zxymiku/mtgit-clients/releases/download/")
    } else if host.eq_ignore_ascii_case("github.com") {
        path.starts_with("/zxymiku/mtgit-clients/releases/")
    } else {
        false
    }
}

fn is_allowed_redirect_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    matches!(
        host.as_str(),
        "gh-proxy.com" | "github.com" | "mtgit.zxymiku.top"
    ) || host.ends_with(".githubusercontent.com")
}

fn external_download_client(negotiated: bool) -> Result<reqwest::Client, ApiError> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("更新下载重定向次数过多。");
        }
        let next = attempt.url();
        if next.scheme() == "https" && next.host_str().is_some_and(is_allowed_redirect_host) {
            attempt.follow()
        } else {
            attempt.error("更新下载重定向到了未授权的地址。")
        }
    });
    let builder = if negotiated {
        Client::negotiated_builder()
    } else {
        Client::builder()
    };
    builder
        .redirect(policy)
        .build()
        .map_err(|_| "无法创建外部更新下载连接。".to_string().into())
}

fn verified_ota<'a>(win: &'a Value, public_key: &[u8]) -> Option<SignedOta<'a>> {
    if win["otaAvailable"].as_bool() != Some(true) {
        return None;
    }
    let version = win["version"].as_str()?;
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 3
        || version.len() > 24
        || parts
            .iter()
            .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let url = win["otaUrl"].as_str()?;
    if !is_allowed_ota_url(url, version) {
        return None;
    }
    let gz_size = usize::try_from(win["gzSize"].as_u64()?).ok()?;
    let exe_size = usize::try_from(win["exeSize"].as_u64()?).ok()?;
    if !(1..=MAX_GZ_BYTES).contains(&gz_size) || !(4096..=MAX_EXE_BYTES).contains(&exe_size) {
        return None;
    }
    let gz_sha = win["gzSha256"].as_str()?;
    let exe_sha = win["exeSha256"].as_str()?;
    hex_bytes(gz_sha, 32)?;
    hex_bytes(exe_sha, 32)?;
    let signature = hex_bytes(win["signature"].as_str()?, 64)?;
    let sig_version = win["signatureVersion"].as_u64().unwrap_or(1);
    let signed = match sig_version {
        2 => format!("MTGit Windows OTA v2\n{version}\n{gz_size}\n{gz_sha}\n{exe_size}\n{exe_sha}\n"),
        1 => format!(
            "MTGit Windows OTA v1\n{version}\n{url}\n{gz_size}\n{gz_sha}\n{exe_size}\n{exe_sha}\n"
        ),
        _ => return None,
    };
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(signed.as_bytes(), &signature)
        .ok()?;
    let fallback_url = win["otaFallbackUrl"]
        .as_str()
        .filter(|fb| *fb != url && is_allowed_ota_url(fb, version));
    Some(SignedOta {
        url,
        fallback_url,
        gz_size,
        gz_sha,
        exe_size,
        exe_sha,
    })
}

#[cfg(any(target_os = "windows", test))]
fn atomic_swap_binary(target_exe: &Path, new_bytes: &[u8]) -> io::Result<()> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| io::Error::other("无效的程序路径"))?;
    let mut staged = tempfile::Builder::new()
        .prefix("mtgit-update-")
        .suffix(".new")
        .tempfile_in(parent)?;
    staged.write_all(new_bytes)?;
    staged.as_file().sync_all()?;

    let backup = backup_path(target_exe);
    fs::rename(target_exe, &backup)?;
    if let Err(error) = staged.persist_noclobber(target_exe) {
        if let Err(rollback) = fs::rename(&backup, target_exe) {
            return Err(io::Error::other(format!(
                "替换程序失败：{}。恢复旧程序失败：{rollback}。备份位于 {}",
                error.error,
                backup.display()
            )));
        }
        return Err(error.error);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn schedule_binary_replacement(
    target: &Path,
    exe_bytes: &[u8],
    exe_sha: &str,
    elevate: bool,
    progress: &Channel<UpdateProgress>,
) -> Result<(), String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let powershell_dir = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .ok_or("无法定位系统 PowerShell。")?
        .join("System32/WindowsPowerShell/v1.0");
    let powershell = powershell_dir.join("powershell.exe");
    let mut file = tempfile::Builder::new()
        .prefix("mtgit-update-")
        .tempfile()
        .map_err(|e| format!("无法创建临时更新文件：{e}"))?;
    file.write_all(exe_bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|e| format!("无法保存临时更新文件：{e}"))?;
    let staged = file
        .into_temp_path()
        .keep()
        .map_err(|e| format!("无法暂存更新文件：{e}"))?;

    let settings = json!({
        "appProcessId": std::process::id(),
        "staged": staged.to_string_lossy(),
        "target": target.to_string_lossy(),
        "expectedHash": exe_sha,
        "powershell": powershell.to_string_lossy(),
        "elevate": elevate,
    });
    let script = format!(
        "$settingsBase64 = '{}'\n{}",
        STANDARD.encode(settings.to_string()),
        include_str!("install_update.ps1")
    );
    let encoded = STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    if elevate {
        let _ = progress.send(UpdateProgress::WaitingForApproval);
    }

    let result = (|| {
        let mut helper = Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .current_dir(powershell_dir)
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("无法启动 Windows 更新程序：{e}"))?;

        // The helper only signals readiness after launching the elevated worker, if needed.
        let mut response = String::new();
        if let Some(stdout) = helper.stdout.take() {
            BufReader::new(stdout)
                .read_line(&mut response)
                .map_err(|e| format!("无法读取 Windows 更新程序状态：{e}"))?;
        }
        match response.trim() {
            "READY" => Ok(()),
            "DENIED" => Err("未能获得 Windows 管理员授权，请重新尝试更新。".into()),
            _ => Err("Windows 更新程序未能就绪，请重新尝试更新。".into()),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

#[cfg(target_os = "windows")]
fn install_update(
    exe_bytes: &[u8],
    exe_sha: &str,
    progress: &Channel<UpdateProgress>,
) -> Result<bool, String> {
    let target = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    match atomic_swap_binary(&target, exe_bytes) {
        Ok(()) => {
            if let Err(error) = std::process::Command::new(&target).spawn() {
                let backup = backup_path(&target);
                fs::rename(&backup, &target).map_err(|rollback| {
                    format!(
                        "新版本启动失败：{error}。恢复旧程序失败：{rollback}。备份位于 {}",
                        backup.display()
                    )
                })?;
                return Err(format!("新版本启动失败，已恢复原程序：{error}"));
            }
            Ok(true)
        }
        // Windows can keep the executable locked for renaming until the app exits.
        Err(error) if matches!(error.raw_os_error(), Some(32 | 33 | 1224)) => {
            schedule_binary_replacement(&target, exe_bytes, exe_sha, false, progress)?;
            Ok(false)
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            schedule_binary_replacement(&target, exe_bytes, exe_sha, true, progress)?;
            Ok(false)
        }
        Err(error) => Err(format!("写入本地更新失败：{error}")),
    }
}

#[cfg(not(target_os = "windows"))]
fn install_update(
    _exe_bytes: &[u8],
    _exe_sha: &str,
    _progress: &Channel<UpdateProgress>,
) -> Result<bool, String> {
    Err("自动热替换更新仅在 Windows 正式桌面端运行。".into())
}

async fn fetch_manifest(client: &reqwest::Client) -> Result<Value, ApiError> {
    let path = "/api/client-updates/manifest";
    let request = client
        .get(format!("{}{path}", server_origin()))
        .header(reqwest::header::CACHE_CONTROL, "no-cache");
    request_json(client, request, &format!("GET {path}"))
        .await
        .map_err(|error| ApiError {
            status: error.status,
            message: format!("检查更新失败。{}", error.message),
        })
}

fn recently_checked_manifest() -> Option<Value> {
    CHECKED_MANIFEST.lock().ok()?.as_ref()
        .filter(|(checked, _)| checked.elapsed() <= MANIFEST_REUSE_AGE)
        .map(|(_, manifest)| manifest.clone())
}

pub(crate) fn signed_update_sample(manifest: &Value) -> Option<(&str, usize, usize)> {
    let key = hex_bytes(OTA_PUBLIC_KEY.trim(), 32)?;
    let update = verified_ota(&manifest["windows"], &key)?;
    Some((update.url, update.gz_size.min(8 * 1024 * 1024), update.gz_size))
}

#[tauri::command]
pub async fn check_app_update(
    window: WebviewWindow,
    client: State<'_, Client>,
) -> Result<Value, ApiError> {
    local(&window)?;
    let manifest = fetch_manifest(&client.0).await?;
    let win = &manifest["windows"];
    let latest_version = win["version"].as_str().unwrap_or(CURRENT_VERSION);
    let ota_available = hex_bytes(OTA_PUBLIC_KEY.trim(), 32)
        .and_then(|key| verified_ota(win, &key))
        .is_some();
    let has_update = is_newer_version(CURRENT_VERSION, latest_version);
    if let Ok(mut checked) = CHECKED_MANIFEST.lock() {
        *checked = (ota_available && has_update).then(|| (Instant::now(), manifest.clone()));
    }
    let installer_url = win["installerUrl"]
        .as_str()
        .filter(|u| is_allowed_external_download_url(u))
        .unwrap_or("");

    Ok(json!({
        "ok": true,
        "currentVersion": CURRENT_VERSION,
        "latestVersion": latest_version,
        "hasUpdate": has_update,
        "otaAvailable": ota_available,
        "gzSize": win["gzSize"].as_u64().unwrap_or(0),
        "exeSize": win["exeSize"].as_u64().unwrap_or(0),
        "installerUrl": installer_url,
        "installerSize": win["installerSize"].as_u64().unwrap_or(0),
        "downloadsUrl": format!("{}/downloads", server_origin()),
        "notesZh": win["notesZh"].as_str().unwrap_or(""),
        "publishedAt": win["publishedAt"].as_str().unwrap_or(""),
    }))
}

#[tauri::command]
pub async fn apply_app_update(
    app: AppHandle,
    window: WebviewWindow,
    client: State<'_, Client>,
    on_progress: Channel<UpdateProgress>,
) -> Result<Value, ApiError> {
    local(&window)?;
    use std::sync::atomic::{AtomicBool, Ordering};
    static UPDATING: AtomicBool = AtomicBool::new(false);
    if UPDATING.swap(true, Ordering::AcqRel) {
        return Err("正在应用更新，请稍候。".to_string().into());
    }
    struct UpdateGuard;
    impl Drop for UpdateGuard {
        fn drop(&mut self) {
            UPDATING.store(false, Ordering::Release);
        }
    }
    let guard = UpdateGuard;
    let _ = on_progress.send(UpdateProgress::Checking);
    let manifest = match recently_checked_manifest() {
        Some(manifest) => manifest,
        None => fetch_manifest(&client.0).await?,
    };
    let win = &manifest["windows"];
    let latest_version = win["version"].as_str().unwrap_or(CURRENT_VERSION);
    if !is_newer_version(CURRENT_VERSION, latest_version) {
        return Ok(json!({
            "ok": true,
            "updated": false,
            "message": format!("当前已是最新版本 v{CURRENT_VERSION}，无需更新。"),
        }));
    }
    let key = hex_bytes(OTA_PUBLIC_KEY.trim(), 32).ok_or("应用内置的更新公钥无效。".to_string())?;
    let update =
        verified_ota(win, &key).ok_or("更新清单缺少有效的发布签名或校验信息。".to_string())?;
    let gz_bytes = if update.url.starts_with('/') {
        let full_url = format!("{}{}", server_origin(), update.url);
        let pinned_etag = format!("\"{}\"", update.gz_sha.to_ascii_lowercase());
        let resource = DownloadFile {
            url: reqwest::Url::parse(&full_url).map_err(|_| "增量更新地址无效。".to_string())?,
            size: update.gz_size as u64,
            etag: pinned_etag.clone(),
            commit: None,
        };
        let mut download = match UPDATE_DOWNLOAD
            .lock()
            .ok()
            .and_then(|mut saved| saved.take())
            .filter(|download| download.matches(&resource))
        {
            Some(download) => download,
            None => RangeDownload::new(&resource, &std::env::temp_dir())?,
        };
        let already_received = download.received() as usize;
        if already_received > 0 {
            let _ = on_progress.send(UpdateProgress::Resuming {
                received: already_received,
                total: update.gz_size,
            });
        }
        let started = Instant::now();
        let channel = on_progress.clone();
        let report: Progress = std::sync::Arc::new(move |received, total, _| {
            let elapsed = started.elapsed().as_secs_f64().max(0.01);
            let _ = channel.send(UpdateProgress::Downloading {
                received: received as usize,
                total: total as usize,
                bytes_per_second: (received.saturating_sub(already_received as u64) as f64
                    / elapsed) as u64,
            });
        });
        match download.resume(None, report).await {
            Ok(()) => {
                let temporary = download.into_file();
                tokio::fs::read(temporary.path())
                    .await
                    .map_err(|e| format!("读取更新临时文件失败：{e}"))?
            }
            Err(TransferError::RangeUnavailable) => {
                drop(download);
                let preferred = Client::negotiated_builder()
                    .build()
                    .map_err(|_| "无法创建更新下载连接。".to_string())?;
                let fallback = Client::builder()
                    .build()
                    .map_err(|_| "无法创建更新下载备用连接。".to_string())?;
                download_update(
                    &preferred,
                    &fallback,
                    &full_url,
                    update.gz_size,
                    Some(&pinned_etag),
                    &on_progress,
                )
                .await?
            }
            Err(TransferError::Interrupted(mut error)) => {
                if download.received() > 0 {
                    if let Ok(mut saved) = UPDATE_DOWNLOAD.lock() {
                        *saved = Some(download);
                        error.message.push_str(" 点击「重试更新」可继续下载。");
                    }
                }
                return Err(error);
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        let preferred = external_download_client(true)?;
        let fallback = external_download_client(false)?;
        match download_update(
            &preferred,
            &fallback,
            update.url,
            update.gz_size,
            None,
            &on_progress,
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(primary_err) => {
                if let Some(fallback_url) = update.fallback_url {
                    crate::devlog::log_event(
                        "WARN",
                        "updater",
                        "主下载通道失败，切换直连发布源重试",
                        &primary_err.message,
                        None,
                    );
                    download_update(
                        &preferred,
                        &fallback,
                        fallback_url,
                        update.gz_size,
                        None,
                        &on_progress,
                    )
                    .await?
                } else {
                    return Err(primary_err);
                }
            }
        }
    };
    let gz_sha = update.gz_sha.to_owned();
    let exe_size = update.exe_size;
    let exe_sha = update.exe_sha.to_owned();
    let progress = on_progress.clone();
    let installed = tauri::async_runtime::spawn_blocking(move || {
        let _ = progress.send(UpdateProgress::Verifying);
        if !sha256_hex(&gz_bytes).eq_ignore_ascii_case(&gz_sha) {
            return Err("更新压缩包的 SHA-256 校验失败，请重新尝试下载。".to_string());
        }

        let _ = progress.send(UpdateProgress::Extracting);
        let decoder = GzDecoder::new(gz_bytes.as_slice());
        let mut exe_bytes = Vec::new();
        decoder
            .take(exe_size as u64 + 1)
            .read_to_end(&mut exe_bytes)
            .map_err(|e| format!("解压增量更新包失败：{e}"))?;
        if exe_bytes.len() != exe_size || !exe_bytes.starts_with(b"MZ") {
            return Err("解压后的更新文件格式或大小不符。".to_string());
        }
        if !sha256_hex(&exe_bytes).eq_ignore_ascii_case(&exe_sha) {
            return Err("新版本可执行文件的 SHA-256 校验失败。".to_string());
        }

        let _ = progress.send(UpdateProgress::Installing);
        install_update(&exe_bytes, &exe_sha, &progress)
    })
    .await
    .map_err(|e| format!("处理更新时发生错误：{e}"))??;

    let message = if installed {
        let _ = on_progress.send(UpdateProgress::Restarting);
        format!("已安装 v{latest_version}，正在重启客户端…")
    } else {
        let _ = on_progress.send(UpdateProgress::Installing);
        format!("正在安装 v{latest_version}，完成后将自动重启…")
    };
    // Leave the update locked until this process exits.
    std::mem::forget(guard);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        app.exit(0);
    });
    Ok(json!({
        "ok": true,
        "updated": installed,
        "restarting": true,
        "version": latest_version,
        "message": message,
    }))
}

async fn download_update(
    client: &reqwest::Client,
    negotiated: &reqwest::Client,
    url: &str,
    total: usize,
    pinned_etag: Option<&str>,
    progress: &Channel<UpdateProgress>,
) -> Result<Vec<u8>, ApiError> {
    use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG, IF_RANGE, RANGE};
    use reqwest::StatusCode;

    let mut gz_bytes = Vec::with_capacity(total);
    let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
    let target = reqwest::Url::parse(url).map_err(|_| "增量更新地址无效。".to_string())?;
    let mut direct_proxy = None;
    let mut resume_etag: Option<String> = pinned_etag.map(str::to_owned);
    let mut last_error = ApiError::from("下载的更新包不完整，请重新尝试下载。".to_string());
    let _ = progress.send(UpdateProgress::Downloading {
        received: 0,
        total,
        bytes_per_second: 0,
    });
    for attempt in 0..DOWNLOAD_ATTEMPTS {
        let offset = gz_bytes.len();
        if attempt > 0 {
            let _ = progress.send(UpdateProgress::Resuming {
                received: offset,
                total,
            });
            tokio::time::sleep(Duration::from_millis(250 * attempt as u64)).await;
        }
        let fallback = if attempt % 2 == 0 { client } else { negotiated };
        let transport = if direct_proxy.is_some() {
            Client::direct()
        } else {
            Client::for_url(fallback, url)
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("增量更新下载超时，请检查网络后重试。".to_string().into());
        }
        let mut request = transport
            .get(url)
            .header(ACCEPT_ENCODING, "identity")
            .timeout(remaining);
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
            if let Some(etag) = resume_etag.as_deref() {
                request = request.header(IF_RANGE, etag);
            }
        }
        let headers_started = Instant::now();
        let mut response = match tokio::time::timeout(DOWNLOAD_HEADERS_TIMEOUT, request.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                if direct_proxy.is_none() && std::ptr::eq(transport, fallback) {
                    direct_proxy = refused_local_proxy(&target, &error);
                }
                last_error = download_error(error.is_timeout(), offset, format!("等待响应头，{:?}", error.without_url()));
                continue;
            }
            Err(_) => {
                last_error = download_error(true, offset, "等待响应头超时".into());
                continue;
            }
        };
        let status = response.status();
        if !status.is_success() {
            last_error = ApiError {
                status: status.as_u16(),
                message: format!(
                    "下载增量更新包失败（HTTP {}），请稍后重试。",
                    status.as_u16()
                ),
            };
            if retryable_http_status(status.as_u16()) {
                continue;
            }
            return Err(last_error);
        }
        let transfer_info = format!(
            "protocol={:?}, headers={}ms, {}, cache={:?}",
            response.version(), headers_started.elapsed().as_millis(), response_trace(&response),
            response.headers().get("cf-cache-status"),
        );
        if response
            .headers()
            .get(CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
        {
            return Err("增量更新包的传输编码无效。".to_string().into());
        }
        match status {
            StatusCode::OK => {
                gz_bytes.clear();
                if pinned_etag.is_none() {
                    resume_etag = response
                        .headers()
                        .get(ETAG)
                        .and_then(|value| value.to_str().ok())
                        .map(|value| value.trim().to_owned())
                        .filter(|value| !value.is_empty());
                }
            }
            StatusCode::PARTIAL_CONTENT if offset > 0 => {
                let expected_range = format!("bytes {offset}-{}/{total}", total - 1);
                if response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    != Some(expected_range.as_str())
                {
                    return Err("增量更新包的续传位置无效。".to_string().into());
                }
            }
            _ => return Err("服务器返回了无效的增量下载响应。".to_string().into()),
        }
        let start = gz_bytes.len();
        if response
            .content_length()
            .is_some_and(|length| length != (total - start) as u64)
        {
            return Err("增量下载响应的大小与更新清单不符。".to_string().into());
        }
        if attempt > 0 {
            let _ = progress.send(UpdateProgress::Downloading {
                received: start,
                total,
                bytes_per_second: 0,
            });
        }
        let transfer_started = Instant::now();
        let mut last_report: Option<Instant> = None;
        loop {
            let chunk = match tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, response.chunk()).await {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => {
                    last_error = "下载的更新包不完整，请重新尝试下载。".to_string().into();
                    break;
                }
                Ok(Err(error)) => {
                    last_error = download_error(error.is_timeout(), gz_bytes.len(),
                        format!("{transfer_info}, {:?}", error.without_url()));
                    break;
                }
                Err(_) => {
                    last_error = download_error(true, gz_bytes.len(), format!("{transfer_info}, 响应体停止传输"));
                    break;
                }
            };
            if chunk.len() > total - gz_bytes.len() {
                return Err("收到的数据超过更新清单声明的大小。".to_string().into());
            }
            gz_bytes.extend_from_slice(&chunk);
            let received = gz_bytes.len();
            if received == total
                || last_report.is_none_or(|last| last.elapsed() >= Duration::from_millis(100))
            {
                let elapsed = transfer_started.elapsed().as_secs_f64().max(0.01);
                let bytes_per_second = ((received - start) as f64 / elapsed) as u64;
                let _ = progress.send(UpdateProgress::Downloading {
                    received,
                    total,
                    bytes_per_second,
                });
                last_report = Some(Instant::now());
            }
            if received == total {
                if let Some(proxy) = direct_proxy {
                    remember_direct_connection(proxy);
                }
                crate::devlog::log_event("INFO", "updater", "增量更新包下载完成",
                    format!("{transfer_info}, bytes={received}, attempts={}", attempt + 1),
                    Some((DOWNLOAD_TIMEOUT - deadline.saturating_duration_since(Instant::now())).as_millis() as u64));
                return Ok(gz_bytes);
            }
        }
    }
    Err(last_error)
}

fn download_error(timed_out: bool, received: usize, detail: String) -> ApiError {
    let message = if timed_out {
        "下载增量更新包超时，请检查网络后重试。"
    } else {
        "下载增量更新包时连接中断，请检查网络后重试。"
    };
    crate::devlog::log_event(
        "WARN",
        "updater",
        "增量下载传输失败",
        format!("{received} bytes, {detail}"),
        None,
    );
    message.to_string().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use tauri::ipc::InvokeResponseBody;

    fn request_headers(stream: &mut TcpStream) -> String {
        let mut reader = BufReader::new(stream);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                return headers;
            }
            headers.push_str(&line);
        }
    }

    #[test]
    fn download_progress_uses_the_signed_size() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/update", listener.local_addr().unwrap());
        let (send, events) = mpsc::channel();
        let (first_chunk, wait_for_first_chunk) = mpsc::channel();
        let progress = Channel::new(move |body| {
            let InvokeResponseBody::Json(body) = body else {
                panic!("expected JSON progress")
            };
            let event: Value = serde_json::from_str(&body).unwrap();
            if event["received"] == 3 {
                first_chunk.send(()).unwrap();
            }
            send.send(event).unwrap();
            Ok(())
        });
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            request_headers(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n")
                .unwrap();
            wait_for_first_chunk
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            stream.write_all(b"3\r\ndef\r\n0\r\n\r\n").unwrap();
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let pinned = format!("\"{}\"", sha256_hex(b"abcdef"));
        let result = tauri::async_runtime::block_on(download_update(
            &client,
            &client,
            &url,
            6,
            Some(&pinned),
            &progress,
        ));
        server.join().unwrap();
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(result.ok().unwrap(), b"abcdef");
        assert_eq!(
            events[0],
            json!({"stage":"downloading","received":0,"total":6,"bytesPerSecond":0})
        );
        assert_eq!(events[1]["received"], 3);
        assert!(events[1]["bytesPerSecond"].as_u64().unwrap() > 0);
        assert_eq!(events.last().unwrap()["received"], 6);
    }

    #[test]
    fn download_resumes_after_idle_timeout_and_validates_partial_responses() {
        const VALID: &[u8] = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef";
        const FULL: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef";
        const WRONG: &[u8] = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/6\r\nContent-Length: 4\r\n\r\ncdef";
        for (reply, succeeds) in [(VALID, true), (FULL, true), (WRONG, false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/update", listener.local_addr().unwrap());
            let sha = sha256_hex(b"abcdef");
            let expected = sha.clone();
            let server = std::thread::spawn(move || {
                let (mut first, _) = listener.accept().unwrap();
                assert!(!request_headers(&mut first).contains("\r\nrange:"));
                first
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc")
                    .unwrap();
                // Keep the first connection open so the client must recover from a stalled body.
                let (mut second, _) = listener.accept().unwrap();
                let headers = request_headers(&mut second).to_ascii_lowercase();
                assert!(headers.contains("\r\nrange: bytes=3-\r\n"));
                assert!(headers.contains(&format!("\r\nif-range: \"{expected}\"\r\n")));
                second.write_all(reply).unwrap();
                drop(first);
            });
            let client = Client::builder()
                .no_proxy()
                .read_timeout(Duration::from_millis(250))
                .build()
                .unwrap();
            let (send, events) = mpsc::channel();
            let progress = Channel::new(move |body| {
                let InvokeResponseBody::Json(body) = body else {
                    panic!("expected JSON progress")
                };
                send.send(serde_json::from_str::<Value>(&body).unwrap())
                    .unwrap();
                Ok(())
            });
            let pinned = format!("\"{sha}\"");
            let result = tauri::async_runtime::block_on(download_update(
                &client, &client, &url, 6, Some(&pinned), &progress,
            ));
            server.join().unwrap();
            assert!(events
                .try_iter()
                .any(|e| e == json!({"stage":"resuming","received":3,"total":6})));
            if succeeds {
                assert_eq!(result.ok().unwrap(), b"abcdef");
            } else {
                assert!(result.err().unwrap().message.contains("续传位置无效"));
            }
        }
    }

    #[test]
    fn download_captures_dynamic_etag_when_unpinned() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/update", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            assert!(!request_headers(&mut first).contains("\r\nrange:"));
            first
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"cdn-tag-1\"\r\n\r\nabc")
                .unwrap();
            let (mut second, _) = listener.accept().unwrap();
            let headers = request_headers(&mut second).to_ascii_lowercase();
            assert!(headers.contains("\r\nrange: bytes=3-\r\n"));
            assert!(headers.contains("\r\nif-range: \"cdn-tag-1\"\r\n"));
            second
                .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef")
                .unwrap();
            drop(first);
        });
        let client = Client::builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(250))
            .build()
            .unwrap();
        let progress = Channel::new(|_| Ok(()));
        let result = tauri::async_runtime::block_on(download_update(
            &client, &client, &url, 6, None, &progress,
        ));
        server.join().unwrap();
        assert_eq!(result.ok().unwrap(), b"abcdef");
    }

    #[test]
    fn accepts_signed_release_metadata_and_rejects_changes() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pair = Ed25519KeyPair::from_seed_unchecked(&[23; 32]).unwrap();
        let sha = "ab".repeat(32);
        let url = "/api/client-releases/download/mtgit-windows-x64-ota-v1.6.2.exe.gz";
        let payload = format!("MTGit Windows OTA v1\n1.6.2\n{url}\n2048\n{sha}\n4096\n{sha}\n");
        let signature = pair.sign(payload.as_bytes());
        let signature: String = signature
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut manifest = json!({"otaAvailable":true, "version":"1.6.2", "otaUrl":url,
            "gzSize":2048, "exeSize":4096, "gzSha256":sha, "exeSha256":sha, "signature":signature});
        assert!(verified_ota(&manifest, pair.public_key().as_ref()).is_some());
        manifest["exeSize"] = json!(4097);
        assert!(verified_ota(&manifest, pair.public_key().as_ref()).is_none());
    }

    #[test]
    fn accepts_signed_v2_gh_proxy_ota_and_rejects_untrusted_hosts() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pair = Ed25519KeyPair::from_seed_unchecked(&[41; 32]).unwrap();
        let sha = "cd".repeat(32);
        let payload = format!("MTGit Windows OTA v2\n1.6.11\n2048\n{sha}\n4096\n{sha}\n");
        let sig: String = pair
            .sign(payload.as_bytes())
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let proxy_url = "https://gh-proxy.com/https://github.com/zxymiku/mtgit-clients/releases/download/v1.6.11/mtgit-windows-x64-ota-v1.6.11.exe.gz";
        let github_url = "https://github.com/zxymiku/mtgit-clients/releases/download/v1.6.11/mtgit-windows-x64-ota-v1.6.11.exe.gz";
        let mut manifest = json!({
            "otaAvailable": true,
            "version": "1.6.11",
            "signatureVersion": 2,
            "otaUrl": proxy_url,
            "otaFallbackUrl": github_url,
            "gzSize": 2048,
            "exeSize": 4096,
            "gzSha256": sha,
            "exeSha256": sha,
            "signature": sig,
        });
        let verified = verified_ota(&manifest, pair.public_key().as_ref()).unwrap();
        assert_eq!(verified.url, proxy_url);
        assert_eq!(verified.fallback_url, Some(github_url));

        // Reject tampered URL/host or path traversal
        manifest["otaUrl"] = json!("https://evil.example.com/mtgit-windows-x64-ota-v1.6.11.exe.gz");
        assert!(verified_ota(&manifest, pair.public_key().as_ref()).is_none());
        manifest["otaUrl"] = json!("https://gh-proxy.com/https://github.com/other/repo/releases/download/v1.6.11/mtgit-windows-x64-ota-v1.6.11.exe.gz");
        assert!(verified_ota(&manifest, pair.public_key().as_ref()).is_none());
        manifest["otaUrl"] = json!("https://gh-proxy.com/https://github.com/zxymiku/mtgit-clients/releases/download/../v1.6.11/mtgit-windows-x64-ota-v1.6.11.exe.gz");
        assert!(verified_ota(&manifest, pair.public_key().as_ref()).is_none());
    }

    #[test]
    fn semver_and_atomic_swap_roundtrip() {
        assert!(is_newer_version("1.4.0", "1.5.0"));
        assert!(is_newer_version("v1.4.9", "1.5.0"));
        assert!(!is_newer_version("1.5.0", "1.5.0"));
        assert!(!is_newer_version("1.5.0", "1.4.9"));

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mtgit-upd-test-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("mtgit-windows-client.exe");
        std::fs::write(&exe_path, b"OLD_BINARY_DATA").unwrap();

        atomic_swap_binary(&exe_path, b"MZ_NEW_BINARY_PAYLOAD").unwrap();
        assert_eq!(std::fs::read(&exe_path).unwrap(), b"MZ_NEW_BINARY_PAYLOAD");
        assert!(dir.join("mtgit-windows-client.exe.old").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
