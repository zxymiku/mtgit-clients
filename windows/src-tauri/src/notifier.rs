use crate::collaboration::{request_json, ApiError, Client};
use crate::desktop_git::{local, local_window, server_origin};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, State, WebviewWindow};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupNotification {
    pub id: String,
    pub title: String,
    pub body: String,
    pub priority: u8,
    pub link_url: String,
    pub created_at: String,
}

#[derive(Default)]
pub struct NotifierState {
    active_token: Mutex<Option<String>>,
    generation: AtomicU64,
    live_generation: AtomicU64,
    popup_queue: Mutex<Vec<PopupNotification>>,
    pending_nav_link: Mutex<Option<String>>,
    seen_keys: Mutex<HashSet<String>>,
    last_db_id: Mutex<u64>,
    initialized_db: Mutex<bool>,
}

async fn sleep_secs(secs: u64) {
    tokio::time::sleep(Duration::from_secs(secs)).await;
}

fn clean_link_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "/".to_string();
    }
    let origin = server_origin();
    let stripped = trimmed
        .strip_prefix(origin)
        .or_else(|| trimmed.strip_prefix("https://mtgit.zxymiku.top"))
        .unwrap_or(trimmed);
    if stripped.starts_with('/') {
        stripped.to_string()
    } else {
        "/".to_string()
    }
}

fn play_notification_chime(priority: u8) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::thread::spawn(move || {
            let sound = if priority >= 4 { "Exclamation" } else { "Asterisk" };
            let ps = format!("[System.Media.SystemSounds]::{sound}.Play()");
            let _ = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
                .creation_flags(0x08000000)
                .output();
        });
    }
    #[cfg(not(target_os = "windows"))]
    let _ = priority;
}

fn record_seen_key(state: &NotifierState, key: String) -> bool {
    let Ok(mut set) = state.seen_keys.lock() else {
        return false;
    };
    if set.len() > 2000 {
        set.clear();
    }
    set.insert(key)
}

pub fn present_desktop_notification(app: &AppHandle, item: PopupNotification) {
    let state = app.state::<NotifierState>();
    let dedup_sig = format!("sig:{}|{}", item.title.trim(), item.body.trim());
    if !record_seen_key(&state, dedup_sig) && !item.id.starts_with("test_") {
        return;
    }

    if let Ok(mut queue) = state.popup_queue.lock() {
        queue.retain(|q| q.id != item.id);
        queue.insert(0, item.clone());
        queue.truncate(10);
    }

    play_notification_chime(item.priority);

    let popup_res = if let Some(existing) = app.get_webview_window("notify-popup") {
        Ok(existing)
    } else {
        tauri::WebviewWindowBuilder::new(
            app,
            "notify-popup",
            tauri::WebviewUrl::App("notify-popup.html".into()),
        )
        .title("MTGit 协同实时提醒")
        .inner_size(392.0, 212.0)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .build()
    };

    if let Ok(popup) = popup_res {
        if let Ok(Some(mon)) = app.primary_monitor() {
            let area = mon.work_area();
            let scale = mon.scale_factor();
            let pw = (392.0 * scale).round() as i32;
            let ph = (212.0 * scale).round() as i32;
            let margin = (18.0 * scale).round() as i32;
            let x = area.position.x + area.size.width as i32 - pw - margin;
            let y = area.position.y + area.size.height as i32 - ph - margin;
            let _ = popup.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(x, y)));
        }
        let _ = popup.show();
        let _ = popup.eval("window.__reloadPopup && window.__reloadPopup()");
    }

    if !item.id.starts_with("test_") {
        if let Some(git_win) = app.get_webview_window("git") {
            let from_stream = item.id.starts_with("ntfy_");
            let _ = git_win.eval(format!("window.__onDesktopNotif?.({from_stream})"));
        }
    }
}

pub fn start_or_update_listener(app: AppHandle, account_token: Option<String>) {
    let state = app.state::<NotifierState>();
    let gen = {
        let mut active = match state.active_token.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if *active == account_token {
            return;
        }
        *active = account_token.clone();
        if account_token.is_none() {
            if let Ok(mut s) = state.seen_keys.lock() {
                s.clear();
            }
            if let Ok(mut q) = state.popup_queue.lock() {
                q.clear();
            }
            if let Ok(mut id) = state.last_db_id.lock() {
                *id = 0;
            }
            if let Ok(mut init) = state.initialized_db.lock() {
                *init = false;
            }
            if let Some(popup) = app.get_webview_window("notify-popup") {
                let _ = popup.hide();
            }
        }
        state.generation.fetch_add(1, Ordering::SeqCst) + 1
    };

    let Some(token) = account_token else {
        return;
    };

    // Task 1: Long-lived ntfy JSON SSE/NDJSON live stream (< 1s delivery even when hidden to tray)
    let app_stream = app.clone();
    let tok_stream = token.clone();
    tauri::async_runtime::spawn(async move {
        let http = Client::default().0;
        let stream = Client::builder().build().expect("创建通知流连接失败");
        let origin = server_origin();
        let mut credentials: Option<(String, String)> = None;
        let mut reconnect_delay = 5;
        sleep_secs(5).await;

        while app_stream.state::<NotifierState>().generation.load(Ordering::SeqCst) == gen {
            if credentials.is_none() {
                let request = http
                    .get(format!("{origin}/api/auth/client-creds"))
                    .bearer_auth(&tok_stream);
                match request_json(&http, request, "GET /api/auth/client-creds").await {
                    Ok(creds) => {
                        let url = creds["ntfyJsonUrl"].as_str().unwrap_or("");
                        let token = creds["ntfyToken"].as_str().unwrap_or("");
                        if !url.is_empty() && !token.is_empty() {
                            credentials = Some((url.to_owned(), token.to_owned()));
                        }
                    }
                    Err(error) if matches!(error.status, 401 | 403) => break,
                    Err(_) => {}
                }
            }
            let state = app_stream.state::<NotifierState>();
            if state.generation.load(Ordering::SeqCst) != gen {
                break;
            }
            let Some((json_url, ntfy_tok)) = credentials.as_ref() else {
                sleep_secs(reconnect_delay).await;
                reconnect_delay = (reconnect_delay * 2).min(60);
                continue;
            };
            let connect = Client::for_url(&stream, json_url).get(json_url).bearer_auth(ntfy_tok).send();
            match tokio::time::timeout(Duration::from_secs(10), connect).await {
                Ok(Ok(mut stream_resp)) => {
                    if stream_resp.status().is_success() {
                        state.live_generation.fetch_max(gen, Ordering::SeqCst);
                        let mut buf: Vec<u8> = Vec::new();
                        while state.generation.load(Ordering::SeqCst) == gen {
                            match tokio::time::timeout(Duration::from_secs(75), stream_resp.chunk()).await {
                                Ok(Ok(Some(chunk))) => {
                                    if state.generation.load(Ordering::SeqCst) != gen {
                                        break;
                                    }
                                    reconnect_delay = 5;
                                    buf.extend_from_slice(&chunk);
                                    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                                        let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                                        let line = String::from_utf8_lossy(&line_bytes).trim().to_string();
                                        if line.is_empty() {
                                            continue;
                                        }
                                        if let Ok(ev) = serde_json::from_str::<Value>(&line) {
                                            if ev["event"].as_str() == Some("message") {
                                                let nid = ev["id"].as_str().unwrap_or("").to_string();
                                                let key = if nid.is_empty() {
                                                    format!("ntfy:{}", line)
                                                } else {
                                                    format!("ntfy:{nid}")
                                                };
                                                let state_ref = app_stream.state::<NotifierState>();
                                                if record_seen_key(&state_ref, key) {
                                                    let item = PopupNotification {
                                                        id: if nid.is_empty() {
                                                            format!("ntfy_{}", std::time::UNIX_EPOCH.elapsed().map(|d| d.as_millis()).unwrap_or(0))
                                                        } else {
                                                            format!("ntfy_{nid}")
                                                        },
                                                        title: ev["title"].as_str().unwrap_or("MTGit 协同提醒").to_string(),
                                                        body: ev["message"].as_str().unwrap_or("").to_string(),
                                                        priority: ev["priority"].as_u64().unwrap_or(3) as u8,
                                                        link_url: clean_link_url(ev["click"].as_str().unwrap_or("/")),
                                                        created_at: "刚刚".to_string(),
                                                    };
                                                    present_desktop_notification(&app_stream, item);
                                                }
                                            }
                                        }
                                    }
                                }
                                _ => break,
                            }
                        }
                        let _ = state.live_generation.compare_exchange(gen, 0, Ordering::SeqCst, Ordering::SeqCst);
                    } else if matches!(stream_resp.status().as_u16(), 401 | 403) {
                        credentials = None;
                    }
                }
                Ok(Err(err)) => {
                    if let Ok(parsed) = reqwest::Url::parse(json_url) {
                        if let Some(proxy) = crate::collaboration::refused_local_proxy(&parsed, &err) {
                            crate::collaboration::remember_direct_connection(proxy);
                        }
                    }
                }
                Err(_) => {}
            }
            if app_stream.state::<NotifierState>().generation.load(Ordering::SeqCst) != gen {
                break;
            }
            sleep_secs(reconnect_delay).await;
            reconnect_delay = (reconnect_delay * 2).min(60);
        }
    });

    // Use the inbox for initial state and fallback while the notification stream reconnects.
    let app_poll = app;
    let tok_poll = token;
    tauri::async_runtime::spawn(async move {
        let http = Client::default().0;
        let origin = server_origin();
        let mut last_inbox_sync: Option<Instant> = None;
        let mut poll_delay = 15;
        sleep_secs(10).await;

        while app_poll.state::<NotifierState>().generation.load(Ordering::SeqCst) == gen {
            let live = app_poll.state::<NotifierState>().live_generation.load(Ordering::SeqCst) == gen;
            if live && last_inbox_sync.is_some_and(|last| last.elapsed() < Duration::from_secs(120)) {
                sleep_secs(15).await;
                continue;
            }
            let request = http
                .get(format!("{origin}/api/notifications"))
                .bearer_auth(&tok_poll);
            let result = request_json(&http, request, "GET /api/notifications").await;
            let state_ref = app_poll.state::<NotifierState>();
            if state_ref.generation.load(Ordering::SeqCst) != gen {
                break;
            }
            let data = match result {
                Ok(data) => data,
                Err(error) if matches!(error.status, 401 | 403) => break,
                Err(_) => {
                    sleep_secs(poll_delay).await;
                    poll_delay = (poll_delay * 2).min(120);
                    continue;
                }
            };
            last_inbox_sync = Some(Instant::now());
            poll_delay = 15;
            if let Some(window) = app_poll.get_webview_window("git") {
                let unread = data["unreadCount"].as_u64().unwrap_or(0);
                let _ = window.eval(format!("window.__setDesktopUnread?.({unread})"));
            }
            let items = data["items"].as_array().cloned().unwrap_or_default();
            let max_id = items.iter().filter_map(|x| x["id"].as_u64()).max().unwrap_or(0);
            let was_init = {
                let mut init_guard = state_ref.initialized_db.lock().unwrap();
                let prev = *init_guard;
                *init_guard = true;
                prev
            };

            if !was_init {
                if let Ok(mut last) = state_ref.last_db_id.lock() {
                    *last = max_id;
                }
                for it in &items {
                    if let Some(id) = it["id"].as_u64() {
                        record_seen_key(&state_ref, format!("db:{id}"));
                    }
                }
            } else {
                let prev_last = state_ref.last_db_id.lock().map(|g| *g).unwrap_or(0);
                if max_id > prev_last {
                    if let Ok(mut last) = state_ref.last_db_id.lock() {
                        *last = max_id;
                    }
                    for it in items.iter().rev() {
                        let Some(id) = it["id"].as_u64() else { continue };
                        if id <= prev_last || it["is_read"].as_i64().unwrap_or(0) != 0 {
                            continue;
                        }
                        if record_seen_key(&state_ref, format!("db:{id}")) {
                            present_desktop_notification(
                                &app_poll,
                                PopupNotification {
                                    id: format!("db_{id}"),
                                    title: it["title"].as_str().unwrap_or("MTGit 协同提醒").to_string(),
                                    body: it["body"].as_str().unwrap_or("").to_string(),
                                    priority: it["priority"].as_u64().unwrap_or(3) as u8,
                                    link_url: clean_link_url(it["link_url"].as_str().unwrap_or("/")),
                                    created_at: it["created_at"].as_str().unwrap_or("刚刚").to_string(),
                                },
                            );
                        }
                    }
                }
            }
            sleep_secs(15).await;
        }
    });
}

#[tauri::command]
pub async fn get_pending_popup_notifications(
    window: WebviewWindow,
    state: State<'_, NotifierState>,
) -> Result<Vec<PopupNotification>, ApiError> {
    local_window(&window, &["git", "notify-popup"])?;
    let items = state.popup_queue.lock().map_err(|e| e.to_string())?.clone();
    Ok(items)
}

#[tauri::command]
pub async fn open_notification_target(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, NotifierState>,
    id: String,
    link_url: String,
) -> Result<Value, ApiError> {
    local_window(&window, &["git", "notify-popup"])?;
    let remaining = {
        let mut q = state.popup_queue.lock().map_err(|e| e.to_string())?;
        q.retain(|n| n.id != id);
        q.len()
    };
    if let Ok(mut nav) = state.pending_nav_link.lock() {
        *nav = Some(link_url);
    }
    if let Some(popup) = app.get_webview_window("notify-popup") {
        if remaining == 0 {
            let _ = popup.hide();
        } else {
            let _ = popup.eval("window.__reloadPopup && window.__reloadPopup()");
        }
    }
    if let Some(git_win) = app.get_webview_window("git") {
        let _ = git_win.show();
        let _ = git_win.unminimize();
        let _ = git_win.set_focus();
        let _ = git_win.eval("window.__consumeNotifNav && window.__consumeNotifNav()");
    }
    Ok(json!({ "ok": true, "remaining": remaining }))
}

#[tauri::command]
pub async fn dismiss_notification_popup(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, NotifierState>,
    id: Option<String>,
    all: Option<bool>,
) -> Result<Value, ApiError> {
    local_window(&window, &["git", "notify-popup"])?;
    let remaining = {
        let mut q = state.popup_queue.lock().map_err(|e| e.to_string())?;
        if all.unwrap_or(false) {
            q.clear();
        } else if let Some(target_id) = id {
            q.retain(|n| n.id != target_id);
        } else if !q.is_empty() {
            q.remove(0);
        }
        q.len()
    };
    if let Some(popup) = app.get_webview_window("notify-popup") {
        if remaining == 0 {
            let _ = popup.hide();
        } else {
            let _ = popup.eval("window.__reloadPopup && window.__reloadPopup()");
        }
    }
    Ok(json!({ "ok": true, "remaining": remaining }))
}

#[tauri::command]
pub async fn consume_notification_nav(
    window: WebviewWindow,
    state: State<'_, NotifierState>,
) -> Result<Option<String>, ApiError> {
    local(&window)?;
    let link = state.pending_nav_link.lock().map_err(|e| e.to_string())?.take();
    Ok(link)
}

#[tauri::command]
pub async fn test_desktop_notification(
    app: AppHandle,
    window: WebviewWindow,
    client: State<'_, Client>,
) -> Result<Value, ApiError> {
    local(&window)?;
    let _ = &client.0;
    let nonce = std::time::UNIX_EPOCH.elapsed().map(|d| d.as_millis()).unwrap_or(1);
    present_desktop_notification(
        &app,
        PopupNotification {
            id: format!("test_{nonce}"),
            title: "🔔 MTGit 桌面端实时通知弹窗已开启".to_string(),
            body: "当项目组长指派设计任务、审批通过、@提醒或发起今日进度催促时，系统将直接在 Windows 右下角弹出独立提醒卡片，支持一键直达处理。".to_string(),
            priority: 4,
            link_url: "/?tab=notifications".to_string(),
            created_at: "刚刚".to_string(),
        },
    );
    Ok(json!({ "ok": true, "message": "已触发桌面右下角测试提醒弹窗。" }))
}
