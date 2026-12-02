use crate::desktop_git::{local, server_origin, CachedUser, DesktopState, Project};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tauri::{ipc::Channel, AppHandle, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

#[derive(Debug, Serialize)]
pub struct ApiError {
    pub(crate) status: u16,
    pub(crate) message: String,
}

impl From<String> for ApiError {
    fn from(message: String) -> Self {
        Self { status: 0, message }
    }
}

pub struct Client(pub(crate) reqwest::Client);

static UNAVAILABLE_LOCAL_PROXY: std::sync::Mutex<Option<(SocketAddr, Instant)>> = std::sync::Mutex::new(None);
static STARTUP_LOOPBACK_PROXY: OnceLock<Option<SocketAddr>> = OnceLock::new();
static API_ROUTE: std::sync::Mutex<Option<(bool, Instant)>> = std::sync::Mutex::new(None);

impl Client {
    pub(crate) fn builder() -> reqwest::ClientBuilder {
        Self::negotiated_builder().http1_only()
    }

    pub(crate) fn negotiated_builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(6)
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(20))
            .http2_adaptive_window(true)
            .http2_keep_alive_interval(Duration::from_secs(25))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .user_agent(concat!("MTGit/", env!("CARGO_PKG_VERSION")))
    }

    pub(crate) fn negotiated() -> &'static reqwest::Client {
        static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
        CLIENT.get_or_init(|| Self::negotiated_builder().build().expect("创建 MTGit 重试客户端失败"))
    }

    pub(crate) fn direct() -> &'static reqwest::Client {
        static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
        CLIENT.get_or_init(|| Self::builder().no_proxy().build().expect("创建 MTGit 直连客户端失败"))
    }

    pub(crate) fn for_url<'a>(client: &'a reqwest::Client, url: &str) -> &'a reqwest::Client {
        let cached = UNAVAILABLE_LOCAL_PROXY.lock().ok().and_then(|guard| *guard);
        if let Some((proxy, observed)) = cached {
            if observed.elapsed() < Duration::from_secs(60) {
                if let Ok(url) = reqwest::Url::parse(url) {
                    if effective_loopback_proxy(&url) == Some(proxy) {
                        return Self::direct();
                    }
                }
            }
        }
        client
    }
}

impl Default for Client {
    fn default() -> Self {
        static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
        Self(CLIENT.get_or_init(|| {
            STARTUP_LOOPBACK_PROXY.get_or_init(|| {
                let origin = reqwest::Url::parse(server_origin()).ok()?;
                local_proxy_address(&origin, &hyper_util::client::proxy::matcher::Matcher::from_system())
            });
            Self::builder().build().expect("创建 MTGit 请求客户端失败")
        }).clone())
    }
}

fn is_default_https_origin(url: &reqwest::Url) -> bool {
    url.scheme() == "https" && url.host_str() == Some("mtgit.zxymiku.top") && url.port_or_known_default() == Some(443)
}

fn prefer_negotiated_api(url: &reqwest::Url) -> bool {
    is_default_https_origin(url)
        && API_ROUTE.lock().ok().and_then(|route| *route)
            .is_some_and(|(negotiated, observed)| negotiated && observed.elapsed() < Duration::from_secs(180))
}

fn remember_api_route(url: &reqwest::Url, negotiated: bool) {
    if is_default_https_origin(url) {
        if let Ok(mut route) = API_ROUTE.lock() {
            *route = Some((negotiated, Instant::now()));
        }
    }
}

fn local_proxy_address(
    url: &reqwest::Url,
    matcher: &hyper_util::client::proxy::matcher::Matcher,
) -> Option<SocketAddr> {
    if !is_default_https_origin(url) {
        return None;
    }
    let target = url.as_str().parse().ok()?;
    let proxy = matcher.intercept(&target)?;
    let uri = proxy.uri();
    let host = uri.host()?.trim_matches(['[', ']']);
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        host.parse().ok()?
    };
    ip.is_loopback().then(|| SocketAddr::new(ip, uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 })))
}

fn effective_loopback_proxy(url: &reqwest::Url) -> Option<SocketAddr> {
    if !is_default_https_origin(url) {
        return None;
    }
    let matcher = hyper_util::client::proxy::matcher::Matcher::from_system();
    let target = url.as_str().parse().ok()?;
    if matcher.intercept(&target).is_none() {
        // Existing pools may still hold the proxy sampled before Windows settings changed.
        STARTUP_LOOPBACK_PROXY.get().copied().flatten()
    } else {
        local_proxy_address(url, &matcher)
    }
}

fn connection_refused(error: &reqwest::Error) -> bool {
    if !error.is_connect() {
        return false;
    }
    let mut cause = std::error::Error::source(error);
    while let Some(error) = cause {
        if error.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused) {
            return true;
        }
        cause = error.source();
    }
    false
}

pub(crate) fn refused_local_proxy(url: &reqwest::Url, error: &reqwest::Error) -> Option<SocketAddr> {
    if !connection_refused(error) {
        return None;
    }
    effective_loopback_proxy(url)
}

pub(crate) fn remember_direct_connection(proxy: SocketAddr) {
    if let Ok(mut route) = UNAVAILABLE_LOCAL_PROXY.lock() {
        *route = Some((proxy, Instant::now()));
    }
}

pub(crate) fn has_unavailable_loopback_proxy(url: &str) -> bool {
    let cached = UNAVAILABLE_LOCAL_PROXY.lock().ok().and_then(|guard| *guard);
    let Some((proxy, observed)) = cached else {
        return false;
    };
    if observed.elapsed() >= Duration::from_secs(60) {
        return false;
    }
    reqwest::Url::parse(url)
        .ok()
        .is_some_and(|parsed| effective_loopback_proxy(&parsed) == Some(proxy))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    Session {
        #[serde(default)]
        local_only: bool,
    },
    Login {
        username: String,
        password: String,
        #[serde(default = "default_true")]
        remember_me: bool,
    },
    Register {
        username: String,
        name: String,
        password: String,
        invite_code: String,
        #[serde(default = "default_true")]
        remember_me: bool,
    },
    QrCreate,
    QrPoll {
        qr_token: String,
    },
    ChangePassword {
        current_password: Option<String>,
        password: String,
    },
    Logout,
    BindRepo {
        project_id: u64,
        path: String,
    },
    UnbindRepo {
        project_id: u64,
    },
    OpenExternalUrl {
        url: String,
    },
    Projects,
    SetAutoSwPreview {
        enabled: bool,
    },
    Project {
        id: u64,
    },
    CreateProject {
        name: String,
        code: Option<String>,
        description: Option<String>,
        progress_rule_mode: Option<String>,
        progress_cutoff_time: Option<String>,
        visible_to_empty: Option<bool>,
        #[serde(default)]
        client_request_id: Option<String>,
    },
    MyInvitations,
    RespondInvitation {
        id: u64,
        accept: bool,
    },
    RequestAccess {
        id: u64,
        message: Option<String>,
    },
    FinishProject {
        id: u64,
        confirmed: bool,
    },
    GitProject {
        id: u64,
        name: String,
    },
    Files {
        id: u64,
        path: String,
    },
    FilePreview {
        id: u64,
        path: String,
        ref_name: Option<String>,
    },
    DownloadCheck {
        id: u64,
        path: String,
        ref_name: Option<String>,
    },
    ProjectCommits {
        id: u64,
    },
    CommitDiff {
        id: u64,
        sha: String,
        path: Option<String>,
    },
    RestoreProject {
        id: u64,
        commit_sha: String,
        confirmed: bool,
    },
    DeleteProjectPath {
        id: u64,
        path: String,
        confirmed: bool,
    },
    Tasks {
        id: u64,
    },
    MyTasks,
    CreateTask {
        id: u64,
        title: String,
        description: Option<String>,
        assignee_id: Option<u64>,
        priority: Option<String>,
        due_date: Option<String>,
        required_specialty: Option<String>,
        auto_assign: Option<bool>,
    },
    RecommendTaskAssignee {
        id: u64,
        title: Option<String>,
        description: Option<String>,
        required_specialty: Option<String>,
    },
    AutoAssignTasks {
        id: u64,
        tasks: Option<Vec<Value>>,
        assign_existing_open: Option<bool>,
        task_ids: Option<Vec<u64>>,
    },
    Claim {
        id: u64,
    },
    Comment {
        id: u64,
        body: String,
        commit_sha: Option<String>,
    },
    Task {
        id: u64,
    },
    LinkCommit {
        id: u64,
        sha: String,
    },
    TaskStatus {
        id: u64,
        status: String,
    },
    Notifications,
    MarkNotificationRead {
        id: u64,
    },
    ReadNotifications,
    Progress {
        id: u64,
    },
    ProgressStatus {
        id: u64,
    },
    PublishProgress {
        id: u64,
        content: String,
        report_date: Option<String>,
        is_draft: Option<bool>,
        media: Option<Vec<Value>>,
    },
    DeleteProgress {
        id: u64,
    },
    UploadProgressMedia {
        file_path: String,
    },
    UrgeLogs {
        id: u64,
    },
    Urge {
        id: u64,
        target_user_id: u64,
        task_id: Option<u64>,
        report_date: Option<String>,
        message: Option<String>,
    },
    ConvertModel {
        id: u64,
        path: String,
        sha: String,
    },
    ReconvertModel {
        job_id: u64,
    },
    Annotations {
        id: u64,
        model_path: Option<String>,
        commit_sha: Option<String>,
    },
    AddAnnotation {
        id: u64,
        model_path: String,
        commit_sha: String,
        part_name: Option<String>,
        local_pos: Option<Vec<f64>>,
        world_pos: Option<Vec<f64>>,
        normal: Option<Vec<f64>>,
        camera_state: Option<Value>,
        content: String,
    },
    DeleteAnnotation {
        id: u64,
    },
    PublicAiShares,
    ProjectAiShares {
        id: u64,
        part_path: Option<String>,
    },
    AiShareDetail {
        id: u64,
    },
    CreateAiShare {
        id: u64,
        title: Option<String>,
        platform: Option<String>,
        source_url: Option<String>,
        snapshot_raw: Option<String>,
        visibility_scope: Option<String>,
        linked_part_path: Option<String>,
        linked_task_id: Option<u64>,
    },
    ReviewAiShare {
        id: u64,
        decision: String,
        visibility_scope: Option<String>,
    },
    UpdateAiShareVisibility {
        id: u64,
        visibility_scope: String,
        locked: Option<bool>,
    },
    UpdateAiShareSnapshot {
        id: u64,
        snapshot_raw: String,
        title: Option<String>,
    },
    DeleteAiShare {
        id: u64,
    },
    UserDirectory,
    InviteMember {
        id: u64,
        invitee_id: u64,
        specialties: Option<Vec<String>>,
    },
    AddProjectMember {
        id: u64,
        user_id: u64,
        role: String,
        specialties: Option<Vec<String>>,
    },
    UpdateMemberSpecialties {
        id: u64,
        user_id: u64,
        specialties: Vec<String>,
    },
    AddProjectSpecialty {
        id: u64,
        name: String,
        code: Option<String>,
        icon: Option<String>,
        description: Option<String>,
    },
    DeleteProjectSpecialty {
        id: u64,
        code: String,
    },
    ApiTokens,
    CreateApiToken {
        name: Option<String>,
        expires_in_days: Option<u64>,
    },
    DeleteApiToken {
        id: u64,
    },
    AgentDocs,
    DevApiCall {
        method: String,
        path: String,
        body: Option<Value>,
    },
    RemoveProjectMember {
        id: u64,
        user_id: u64,
    },
    ProjectJoinRequests {
        id: u64,
    },
    ReviewJoinRequest {
        id: u64,
        decision: String,
    },
    UpdateProjectSettings {
        id: u64,
        settings: Value,
    },
    ProjectSettingLogs {
        id: u64,
    },
    AdminProjects,
    AdminUsers,
    AdminInviteCodes,
    AdminCreateInviteCode {
        code: String,
        note: Option<String>,
        max_uses: Option<u64>,
    },
    AdminUpdateInviteCode {
        id: u64,
        code: Option<String>,
        note: Option<String>,
        max_uses: Option<u64>,
        is_active: Option<bool>,
    },
    AdminDeleteInviteCode {
        id: u64,
    },
    AdminJoinRequests,
    AdminAiShares,
    AdminSettingLogs,
    AdminCreateUser {
        username: String,
        name: String,
        password: String,
        role: String,
        must_change_password: bool,
    },
    AdminBatchCreateUsers {
        items: Vec<Value>,
        default_password: Option<String>,
        default_role: Option<String>,
        must_change_password: bool,
    },
    AdminUpdateUser {
        id: u64,
        name: Option<String>,
        new_username: Option<String>,
        role: Option<String>,
        is_active: Option<bool>,
        must_change_password: Option<bool>,
    },
    AdminResetUserPassword {
        id: u64,
        password: String,
        force_change: bool,
    },
    AdminDeleteUser {
        id: u64,
    },
    AdminDeleteProject {
        id: u64,
        confirmed: bool,
    },
    AdminProjectGc {
        id: u64,
    },
    AdminUpdateSettings {
        settings: Value,
    },
    BatchProjects {
        ids: Vec<u64>,
        operation: String,
        value: Option<bool>,
        confirmed: bool,
    },
    BatchUsers {
        ids: Vec<u64>,
        operation: String,
        role: Option<String>,
        password: Option<String>,
        force_change: Option<bool>,
        projects: Option<Vec<u64>>,
        confirmed: bool,
    },
}

fn default_true() -> bool {
    true
}

fn parse_cached_user(val: &Value) -> Option<CachedUser> {
    let id = val.get("id")?.as_u64()?;
    let name = val.get("name")?.as_str()?.to_string();
    let role = val.get("role")?.as_str()?.to_string();
    let must_change_password = val
        .get("must_change_password")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ntfy_topic = val
        .get("ntfy_topic")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some(CachedUser {
        id,
        name,
        role,
        must_change_password,
        ntfy_topic,
    })
}

async fn api(
    client: &reqwest::Client,
    token: Option<&str>,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
    query: Option<&[(&str, String)]>,
) -> Result<Value, ApiError> {
    let origin = server_origin();
    let qr_poll = path.starts_with("/api/auth/qr/status/");
    let mut request = client.request(method.clone(), format!("{origin}{path}"));
    if method != reqwest::Method::GET || qr_poll {
        request = request.timeout(Duration::from_secs(30));
    } else if !quick_read(path) && !is_pending_sld_path(path) {
        request = request.timeout(Duration::from_secs(12));
    }
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    if let Some(query) = query {
        request = request.query(query);
    }
    let log_path = if qr_poll { "/api/auth/qr/status" } else { path };
    request_json(client, request, &format!("{method} {log_path}")).await
}

struct ApiFailure {
    error: ApiError,
    retryable: bool,
    local_proxy: Option<SocketAddr>,
}

const QUICK_RESPONSE_HEADERS: Duration = Duration::from_secs(8);
const QUICK_RETRY_HEADERS: Duration = Duration::from_secs(11);
// Each attempt leaves time for the body after the header wait.
const QUICK_FIRST_ATTEMPT: Duration = Duration::from_secs(17);
const QUICK_RESPONSE_TOTAL: Duration = Duration::from_secs(38);
const JSON_BODY_IDLE: Duration = Duration::from_secs(8);
const PENDING_RESPONSE_HEADERS: Duration = Duration::from_secs(12);
const PENDING_BODY_IDLE: Duration = Duration::from_secs(10);

fn quick_read(path: &str) -> bool {
    if matches!(path, "/api/projects" | "/api/tasks/my" | "/api/invitations/my" |
        "/api/notifications" | "/api/agent/docs" | "/api/auth/me" | "/api/auth/client-creds" |
        "/api/client-updates/manifest" | "/api/users/directory") {
        return true;
    }
    if path.strip_prefix("/api/downloads/jobs/").is_some_and(|id| !id.is_empty() && !id.contains('/')) {
        return true;
    }
    path.strip_prefix("/api/projects/").is_some_and(|part| {
        let (id, section) = part.split_once('/').unwrap_or((part, ""));
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
            && matches!(section, "" | "tasks" | "progress" | "progress-status" | "join-requests" | "setting-logs")
    })
}

fn is_pending_sld_path(path: &str) -> bool {
    path.strip_prefix("/api/projects/")
        .and_then(|rest| rest.strip_suffix("/pending-sld-jobs"))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

async fn request_pending_sld(request: reqwest::Request, request_name: &str) -> Result<Value, ApiError> {
    let deadline = Instant::now() + Duration::from_secs(48);
    let prefer_negotiated = prefer_negotiated_api(request.url());
    let mut last_error = ApiError::from("等待待转换列表超时，请重试。".to_string());
    let mut direct_proxy = None;
    for attempt in 0..4 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { break; }
        let mut pending = request.try_clone().ok_or_else(|| "无法重试待转换列表请求。".to_string())?;
        *pending.timeout_mut() = Some(remaining.min(PENDING_RESPONSE_HEADERS + PENDING_BODY_IDLE));
        let negotiated = prefer_negotiated ^ (attempt % 2 != 0);
        let builder = if negotiated { Client::negotiated_builder() } else { Client::builder() };
        let pool = builder
            .connect_timeout(PENDING_RESPONSE_HEADERS)
            .build()
            .map_err(|_| "无法创建待转换列表连接。".to_string())?;
        let transport = if direct_proxy.is_some() { Client::direct() } else { Client::for_url(&pool, pending.url().as_str()) };
        let using_proxy = std::ptr::eq(transport, &pool);
        if attempt > 0 {
            crate::devlog::log_event("INFO", "api", format!("{request_name} 重试待转换列表"), format!("attempt={}", attempt + 1), None);
        }
        let header_timeout = Some(remaining.min(PENDING_RESPONSE_HEADERS));
        match send_json(transport, pending, request_name, header_timeout, attempt < 3, using_proxy).await {
            Ok(value) => {
                if let Some(proxy) = direct_proxy { remember_direct_connection(proxy); }
                if attempt > 0 && using_proxy { remember_api_route(request.url(), negotiated); }
                return Ok(value);
            }
            Err(failure) if failure.retryable => {
                direct_proxy = direct_proxy.or(failure.local_proxy);
                last_error = failure.error;
            }
            Err(failure) => return Err(failure.error),
        }
    }
    Err(last_error)
}

pub(crate) fn retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 502..=504 | 520..=527)
}

fn is_idempotent_desktop_git_grant(request: &reqwest::Request) -> bool {
    request.method() == reqwest::Method::POST
        && request
            .url()
            .path()
            .strip_prefix("/api/projects/")
            .and_then(|rest| rest.strip_suffix("/desktop-git"))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) async fn request_json(
    client: &reqwest::Client,
    builder: reqwest::RequestBuilder,
    request_name: &str,
) -> Result<Value, ApiError> {
    let mut request = builder
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .build()
        .map_err(|_| "协同请求的参数无效。".to_string())?;
    if request.method() == reqwest::Method::GET && is_pending_sld_path(request.url().path()) {
        return request_pending_sld(request, request_name).await;
    }
    // The QR status endpoint consumes a confirmed login when serving its response.
    let safe_idempotent = (request.method() == reqwest::Method::GET
        && !request.url().path().starts_with("/api/auth/qr/status/"))
        || is_idempotent_desktop_git_grant(&request);
    let retry = safe_idempotent.then(|| request.try_clone()).flatten();
    let quick = retry.is_some() && quick_read(request.url().path());
    let can_retry = retry.is_some();
    let deadline = quick.then(|| Instant::now() + QUICK_RESPONSE_TOTAL);
    if quick {
        let limit = QUICK_FIRST_ATTEMPT;
        *request.timeout_mut() = Some(request.timeout().copied().unwrap_or(limit).min(limit));
    }
    let negotiate_first = quick && prefer_negotiated_api(request.url());
    let preferred = if negotiate_first { Client::negotiated() } else { client };
    let active = Client::for_url(preferred, request.url().as_str());
    let using_system_route = std::ptr::eq(active, preferred);
    let target = request.url().clone();
    match send_json(
        active, request, request_name, quick.then_some(QUICK_RESPONSE_HEADERS), can_retry, using_system_route,
    ).await {
        Ok(value) => {
            if quick && using_system_route {
                remember_api_route(&target, negotiate_first);
            }
            Ok(value)
        }
        Err(failure) => match retry {
            Some(mut request) if failure.retryable => {
                let remaining = deadline
                    .map(|end| end.saturating_duration_since(Instant::now()))
                    .unwrap_or(Duration::from_secs(30));
                if remaining.is_zero() {
                    return Err(failure.error);
                }
                let retry_headers = quick.then_some(remaining.min(QUICK_RETRY_HEADERS));
                if let Some(proxy) = failure.local_proxy {
                    crate::devlog::log_event(
                        "WARN", "api", "本机代理拒绝连接，尝试直连 MTGit", proxy.to_string(), None,
                    );
                    let limit = if quick {
                        remaining
                    } else {
                        remaining.min(Duration::from_secs(10))
                    };
                    *request.timeout_mut() = Some(limit);
                    return match send_json(Client::direct(), request, request_name, retry_headers, false, false).await {
                        Ok(value) => {
                            remember_direct_connection(proxy);
                            Ok(value)
                        }
                        Err(error) if error.error.status == 0 => Err(format!(
                            "本机代理 {proxy} 拒绝连接，直连 MTGit 也未成功。请启动代理程序，或检查 Windows 的代理设置。"
                        ).into()),
                        Err(error) => Err(error.error),
                    };
                }
                let negotiate_backup = using_system_route && !negotiate_first;
                let route = match (using_system_route, negotiate_backup) {
                    (false, _) => "direct HTTP/1.1",
                    (true, true) => "ALPN",
                    (true, false) => "HTTP/1.1",
                };
                crate::devlog::log_event("INFO", "api", format!("{request_name} 使用备用连接重试"), route, None);
                let fresh_client;
                let backup = if quick {
                    let mut builder = if negotiate_backup {
                        Client::negotiated_builder()
                    } else {
                        Client::builder()
                    };
                    if !using_system_route {
                        builder = builder.no_proxy();
                    }
                    fresh_client = builder
                        .connect_timeout(QUICK_RETRY_HEADERS)
                        .build()
                        .map_err(|_| "无法创建协同请求的备用连接。".to_string())?;
                    &fresh_client
                } else if using_system_route {
                    Client::negotiated()
                } else {
                    active
                };
                *request.timeout_mut() = Some(remaining);
                let value = send_json(backup, request, request_name, retry_headers, false, using_system_route)
                    .await
                    .map_err(|failure| failure.error)?;
                if quick && using_system_route {
                    remember_api_route(&target, negotiate_backup);
                }
                Ok(value)
            }
            _ => Err(failure.error),
        },
    }
}

async fn send_json(
    client: &reqwest::Client,
    request: reqwest::Request,
    request_name: &str,
    header_timeout: Option<Duration>,
    can_retry: bool,
    detect_proxy: bool,
) -> Result<Value, ApiFailure> {
    let started = Instant::now();
    let level = if can_retry { "WARN" } else { "ERROR" };
    let safe_read = (request.method() == reqwest::Method::GET
        && !request.url().path().starts_with("/api/auth/qr/status/"))
        || is_idempotent_desktop_git_grant(&request);
    let target = request.url().clone();
    let send = client.execute(request);
    let response = if let Some(header_timeout) = header_timeout {
        tokio::time::timeout(header_timeout, send).await.map_err(|_| {
            crate::devlog::log_event(
                level, "api", format!("{request_name} 等待响应头超时"), "",
                Some(started.elapsed().as_millis() as u64),
            );
            ApiFailure { error: "等待协同服务器响应超时，请重试。".to_string().into(), retryable: true, local_proxy: None }
        })?
    } else {
        send.await
    }.map_err(|e| {
        let timed_out = e.is_timeout();
        let stage = if e.is_connect() { "建立连接失败" } else { "获取响应头失败" };
        let local_proxy = if detect_proxy { refused_local_proxy(&target, &e) } else { None };
        crate::devlog::log_event(
            level,
            "api",
            format!("{request_name} {stage}"),
            format!("{:?}", e.without_url()),
            Some(started.elapsed().as_millis() as u64),
        );
        let message = if let Some(proxy) = local_proxy {
            format!("本机代理 {proxy} 拒绝连接。请启动代理程序，或检查 Windows 的代理设置。")
        } else if timed_out {
            "等待协同服务器响应超时，请重试。".to_string()
        } else {
            "无法连接到 MTGit 服务器，请检查网络设置或确认服务运行正常。".to_string()
        };
        ApiFailure { error: message.into(), retryable: true, local_proxy }
    })?;
    let idle = if is_pending_sld_path(target.path()) {
        PENDING_BODY_IDLE
    } else {
        JSON_BODY_IDLE
    };
    read_api_response(response, request_name, started, safe_read.then_some(idle), level).await
}

fn http_error_message(status: u16) -> String {
    match status {
        401 => "登录已失效，请重新登录。".into(),
        403 => "协同服务器拒绝了该请求，请检查操作权限。".into(),
        413 => "请求上传的文件超出服务器大小限制。".into(),
        429 => "请求过于频繁，请稍后重试。".into(),
        500..=599 => format!("协同服务器或网关暂不可用（HTTP {status}），请稍后重试。"),
        _ => format!("协同操作未成功（HTTP {status}），请稍后重试。"),
    }
}

pub(crate) fn response_trace(response: &reqwest::Response) -> String {
    ["cf-ray", "x-mtgit-request-id"].iter()
        .filter_map(|&key| response.headers().get(key).and_then(|v| v.to_str().ok()).map(|v| format!("{key}={v}")))
        .collect::<Vec<_>>().join(", ")
}

async fn read_api_response(
    mut response: reqwest::Response,
    request_name: &str,
    started: Instant,
    body_idle: Option<Duration>,
    level: &str,
) -> Result<Value, ApiFailure> {
    use reqwest::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING};

    let status = response.status();
    let headers = response.headers();
    // The edge may deliver every declared byte before it closes the response stream.
    let content_length = if headers.get(CONTENT_ENCODING).is_none_or(|value| value == "identity")
        && !headers.contains_key(TRANSFER_ENCODING)
    {
        headers.get(CONTENT_LENGTH).and_then(|value| value.to_str().ok())
            .and_then(|length| length.parse::<usize>().ok()).filter(|&length| length > 0)
    } else {
        None
    };
    let response_info = format!(
        "protocol={:?}, headers={}ms, Content-Type={:?}, Content-Encoding={:?}, Content-Length={:?}, {}",
        response.version(),
        started.elapsed().as_millis(),
        headers.get(CONTENT_TYPE),
        headers.get(CONTENT_ENCODING),
        headers.get(CONTENT_LENGTH),
        response_trace(&response),
    );
    let mut body = Vec::new();
    let read_failure = |timed_out: bool, detail: String, received: usize| {
        let message = if !status.is_success() {
            http_error_message(status.as_u16())
        } else if timed_out {
            "读取协同服务器响应超时，请重试。".into()
        } else {
            "协同服务器响应传输中断，请检查网络后重试。".into()
        };
        crate::devlog::log_event(
            level,
            "api",
            format!("{request_name} 读取响应失败 ({})", status.as_u16()),
            format!("{response_info}, bodyBytes={received}, {detail}"),
            Some(started.elapsed().as_millis() as u64),
        );
        ApiFailure {
            error: ApiError { status: status.as_u16(), message },
            retryable: status.is_success() || retryable_http_status(status.as_u16()),
            local_proxy: None,
        }
    };
    loop {
        let read = response.chunk();
        let next = if let Some(idle) = body_idle {
            tokio::time::timeout(idle, read).await.map_err(|_| {
                read_failure(true, "响应体停止传输".into(), body.len())
            })?
        } else {
            read.await
        }.map_err(|e| read_failure(e.is_timeout(), format!("{:?}", e.without_url()), body.len()))?;
        match next {
            Some(chunk) => {
                body.extend_from_slice(&chunk);
                if let Some(length) = content_length {
                    if body.len() == length { break; }
                    if body.len() > length {
                        return Err(read_failure(false, "响应体超过声明长度".into(), body.len()));
                    }
                }
            }
            None => break,
        }
    }
    if content_length.is_some_and(|length| body.len() != length) {
        return Err(read_failure(false, "响应体短于声明长度".into(), body.len()));
    }
    let elapsed = started.elapsed().as_millis() as u64;
    let value = serde_json::from_slice::<Value>(&body).map_err(|e| {
        crate::devlog::log_event(
            level,
            "api",
            format!("{request_name} JSON 解析失败 ({})", status.as_u16()),
            format!("{response_info}, bytes={}, {e}", body.len()),
            Some(elapsed),
        );
        let message = if status.is_success() {
            format!("协同服务器响应格式无效（HTTP {}），请重试。", status.as_u16())
        } else {
            http_error_message(status.as_u16())
        };
        ApiFailure {
            error: ApiError { status: status.as_u16(), message },
            retryable: status.is_success() || retryable_http_status(status.as_u16()),
            local_proxy: None,
        }
    })?;
    if !status.is_success() {
        let message = value["message"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| http_error_message(status.as_u16()));
        crate::devlog::log_event(
            "WARN",
            "api",
            format!("{request_name} -> HTTP {}", status.as_u16()),
            message.clone(),
            Some(elapsed),
        );
        return Err(ApiFailure {
            error: ApiError { status: status.as_u16(), message },
            retryable: retryable_http_status(status.as_u16()),
            local_proxy: None,
        });
    }
    if crate::devlog::is_enabled()
        && !request_name.ends_with("/notifications")
        && !request_name.ends_with("/qr/status")
    {
        crate::devlog::log_event(
            "INFO",
            "api",
            format!("{request_name} -> {}", status.as_u16()),
            response_info,
            Some(elapsed),
        );
    }
    Ok(value)
}

fn token(state: &DesktopState) -> Result<String, ApiError> {
    state
        .sessions
        .lock()
        .map_err(|e| e.to_string())?
        .account
        .clone()
        .ok_or_else(|| ApiError {
            status: 401,
            message: "请先登录 MTGit 账号。".into(),
        })
}

fn apply_auth_success(
    state: &DesktopState,
    token_str: &str,
    user_val: &Value,
    remember_me: bool,
) -> Result<(), String> {
    {
        let mut sessions = state.sessions.lock().map_err(|e| e.to_string())?;
        sessions.projects.clear();
        sessions.account = Some(token_str.to_owned());
        sessions.remember_me = remember_me;
        sessions.user = parse_cached_user(user_val);
    }
    state.clear_identity_cache();
    state.save_disk();
    Ok(())
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn authorize(
    client: &reqwest::Client,
    state: &DesktopState,
    id: u64,
) -> Result<(String, bool), ApiError> {
    let account = token(state)?;
    let data = api(
        client,
        Some(&account),
        reqwest::Method::POST,
        &format!("/api/projects/{id}/desktop-git"),
        None,
        None,
    )
    .await?;
    let git_token = data["token"]
        .as_str()
        .ok_or_else(|| "服务器没有返回 Git 访问授权。".to_string())?
        .to_owned();
    let writable = data["writable"].as_bool().unwrap_or(false);
    let expires_at = data["expiresAt"]
        .as_u64()
        .unwrap_or_else(|| now_epoch_secs().saturating_add(7 * 3600));
    let origin = server_origin();
    let mut sessions = state.sessions.lock().map_err(|e| e.to_string())?;
    if sessions.account.as_deref() != Some(&account) {
        return Err("登录状态已切换，请重试。".to_string().into());
    }
    sessions.projects.insert(
        format!("{origin}/api/git/{id}.git"),
        crate::desktop_git::ProjectGrant {
            token: git_token.clone(),
            expires_at,
            writable,
        },
    );
    Ok((git_token, writable))
}

pub(crate) async fn grant_cached(
    state: &DesktopState,
    id: u64,
    require_write: bool,
) -> Result<(String, bool), ApiError> {
    let key = format!("{}/api/git/{id}.git", server_origin());
    let now = now_epoch_secs();
    if let Ok(sessions) = state.sessions.lock() {
        if let Some(grant) = sessions.projects.get(&key) {
            if grant.expires_at > now.saturating_add(300) && (!require_write || grant.writable) {
                return Ok((grant.token.clone(), grant.writable));
            }
        }
    }
    authorize(&Client::default().0, state, id).await
}

pub(crate) fn invalidate_project_grant(state: &DesktopState, id: u64) {
    let key = format!("{}/api/git/{id}.git", server_origin());
    if let Ok(mut sessions) = state.sessions.lock() {
        sessions.projects.remove(&key);
    }
}

fn infer_mime(file_path: &Path) -> &'static str {
    match file_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        _ => "application/octet-stream",
    }
}

#[tauri::command]
pub async fn collaborate(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, DesktopState>,
    client: State<'_, Client>,
    request: Request,
) -> Result<Value, ApiError> {
    use reqwest::Method;
    const GET: Method = Method::GET;
    const POST: Method = Method::POST;
    const PATCH: Method = Method::PATCH;
    const PUT: Method = Method::PUT;
    const DELETE: Method = Method::DELETE;

    local(&window)?;
    let origin = server_origin();

    match request {
        Request::Session { local_only } => {
            let sw_available = tauri::async_runtime::spawn_blocking(
                crate::sw_companion::detect_solidworks_installed,
            )
            .await
            .unwrap_or(false);
            let (saved_token, cached_user, mut session) = {
                let s = state.sessions.lock().map_err(|e| e.to_string())?;
                (
                    s.account.clone(),
                    s.user.clone(),
                    json!({
                        "authenticated": false,
                        "offline": false,
                        "user": null,
                        "repoPaths": s.repo_paths,
                        "recentPaths": s.recent_paths,
                        "serverOrigin": origin,
                        "swAvailable": sw_available,
                        "autoSwPreview": s.auto_sw_preview,
                    }),
                )
            };
            let Some(saved_tok) = saved_token else {
                return Ok(session);
            };
            if local_only {
                session["checking"] = json!(true);
                session["authenticated"] = json!(cached_user.is_some());
                session["user"] = json!(cached_user);
                return Ok(session);
            }

            let response = api(&client.0, Some(&saved_tok), GET, "/api/auth/me", None, None).await;
            let mut s = state.sessions.lock().map_err(|e| e.to_string())?;
            if s.account.as_deref() != Some(saved_tok.as_str()) {
                return Ok(json!({"superseded": true}));
            }
            match response {
                Ok(data) => {
                    s.user = parse_cached_user(&data["user"]);
                    session["authenticated"] = json!(true);
                    session["user"] = data["user"].clone();
                    crate::notifier::start_or_update_listener(app.clone(), Some(saved_tok));
                    drop(s);
                    state.save_disk();
                }
                Err(err) if matches!(err.status, 401 | 403) => {
                    s.projects.clear();
                    s.account = None;
                    s.user = None;
                    session["expired"] = json!(true);
                    crate::notifier::start_or_update_listener(app.clone(), None);
                    drop(s);
                    state.clear_identity_cache();
                    state.save_disk();
                }
                Err(_) => {
                    session["offline"] = json!(true);
                    session["authenticated"] = json!(cached_user.is_some());
                    session["user"] = json!(cached_user);
                }
            }
            Ok(session)
        }
        Request::SetAutoSwPreview { enabled } => {
            {
                let mut s = state.sessions.lock().map_err(|e| e.to_string())?;
                s.auto_sw_preview = enabled;
            }
            state.save_disk();
            Ok(json!({ "ok": true, "autoSwPreview": enabled }))
        }
        Request::Login {
            username,
            password,
            remember_me,
        } => {
            let data = api(
                &client.0,
                None,
                POST,
                "/api/auth/login",
                Some(json!({
                    "username": username,
                    "password": password,
                    "rememberMe": remember_me,
                })),
                None,
            )
            .await?;
            let account = data["token"]
                .as_str()
                .ok_or_else(|| "服务器没有返回有效登录会话。".to_string())?;
            apply_auth_success(&state, account, &data["user"], remember_me)?;
            crate::notifier::start_or_update_listener(app.clone(), Some(account.to_owned()));
            Ok(data["user"].clone())
        }
        Request::Register {
            username,
            name,
            password,
            invite_code,
            remember_me,
        } => {
            let data = api(
                &client.0,
                None,
                POST,
                "/api/auth/register",
                Some(json!({
                    "username": username,
                    "name": name,
                    "password": password,
                    "inviteCode": invite_code,
                    "rememberMe": remember_me,
                })),
                None,
            )
            .await?;
            let account = data["token"]
                .as_str()
                .ok_or_else(|| "注册成功但服务器未返回有效会话。".to_string())?;
            apply_auth_success(&state, account, &data["user"], remember_me)?;
            crate::notifier::start_or_update_listener(app.clone(), Some(account.to_owned()));
            Ok(json!({
                "user": data["user"],
                "message": data["message"],
            }))
        }
        Request::QrCreate => {
            api(&client.0, None, POST, "/api/auth/qr/create", None, None).await
        }
        Request::QrPoll { qr_token } => {
            let mut data = api(
                &client.0,
                None,
                GET,
                &format!("/api/auth/qr/status/{qr_token}"),
                None,
                None,
            )
            .await?;
            if data["status"].as_str() == Some("confirmed") {
                if let Some(tok) = data["token"].as_str() {
                    apply_auth_success(&state, tok, &data["user"], true)?;
                    crate::notifier::start_or_update_listener(app.clone(), Some(tok.to_owned()));
                }
                if let Some(obj) = data.as_object_mut() {
                    obj.remove("token");
                }
            }
            Ok(data)
        }
        Request::Logout => {
            let account = {
                let mut sessions = state.sessions.lock().map_err(|e| e.to_string())?;
                sessions.projects.clear();
                sessions.user = None;
                sessions.account.take()
            };
            state.clear_identity_cache();
            state.save_disk();
            crate::notifier::start_or_update_listener(app.clone(), None);
            if let Some(account) = account {
                let _ = api(&client.0, Some(&account), POST, "/api/auth/logout", None, None).await;
            }
            Ok(Value::Null)
        }
        Request::BindRepo { project_id, path } => {
            {
                let mut s = state.sessions.lock().map_err(|e| e.to_string())?;
                s.repo_paths.insert(project_id, path.clone());
                s.recent_paths.retain(|p| p != &path);
                s.recent_paths.insert(0, path);
                s.recent_paths.truncate(15);
            }
            state.save_disk();
            Ok(json!({ "ok": true }))
        }
        Request::UnbindRepo { project_id } => {
            {
                let mut s = state.sessions.lock().map_err(|e| e.to_string())?;
                s.repo_paths.remove(&project_id);
            }
            state.save_disk();
            Ok(json!({ "ok": true }))
        }
        Request::OpenExternalUrl { url } => {
            let trimmed = url.trim();
            if !crate::updater::is_allowed_external_download_url(trimmed) {
                return Err("不允许打开未授权的外部下载链接。".to_string().into());
            }
            #[cfg(target_os = "windows")]
            {
                std::process::Command::new("rundll32.exe")
                    .args(["url.dll,FileProtocolHandler", trimmed])
                    .spawn()
                    .map_err(|e| format!("无法打开默认浏览器：{e}"))?;
            }
            #[cfg(not(target_os = "windows"))]
            {
                std::process::Command::new("xdg-open")
                    .arg(trimmed)
                    .spawn()
                    .map_err(|e| format!("无法打开默认浏览器：{e}"))?;
            }
            Ok(json!({ "ok": true }))
        }
        Request::GitProject { id, name } => {
            let (_, writable) = authorize(&client.0, &state, id).await?;
            let bound_path = state
                .sessions
                .lock()
                .ok()
                .and_then(|s| s.repo_paths.get(&id).cloned());
            Ok(json!(Project {
                url: format!("{origin}/api/git/{id}.git"),
                name,
                directory_name: format!("mtgit-{id}"),
                writable,
                bound_path,
            }))
        }
        Request::UploadProgressMedia { file_path } => {
            let account = token(&state)?;
            let path = Path::new(&file_path);
            let meta = std::fs::metadata(path)
                .map_err(|_| "无法读取所选本地文件，请确认文件未被移动或占用。".to_string())?;
            if meta.len() > 200 * 1024 * 1024 {
                return Err("进度附图或短视频单文件请控制在 200 MiB 以内。".to_string().into());
            }
            let bytes = std::fs::read(path)
                .map_err(|e| format!("读取文件失败：{e}"))?;
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("attachment.bin")
                .replace(['"', '\r', '\n'], "_");
            let mime = infer_mime(path);
            let boundary = format!(
                "----MTGitDesktopBoundary{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(1)
            );
            let mut body = Vec::with_capacity(bytes.len() + 512);
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"file\"; filename=\"{fname}\"\r\nContent-Type: {mime}\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(&bytes);
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

            let resp = client
                .0
                .post(format!("{origin}/api/progress/media"))
                .bearer_auth(&account)
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .timeout(std::time::Duration::from_secs(120))
                .body(body)
                .send()
                .await
                .map_err(|_| "上传进度照片/视频时连接中断，请检查网络重试。".to_string())?;
            let status = resp.status();
            let val = resp.json::<Value>().await.map_err(|_| ApiError {
                status: status.as_u16(),
                message: "服务器返回了无效的媒体上传响应。".into(),
            })?;
            if !status.is_success() {
                return Err(ApiError {
                    status: status.as_u16(),
                    message: val["message"].as_str().unwrap_or("上传媒体文件失败。").into(),
                });
            }
            Ok(val)
        }
        other => {
            let account = token(&state)?;
            let mut query_pairs: Vec<(&'static str, String)> = Vec::new();
            let mut sync_role_after = false;

            let (method, path, body): (Method, String, Option<Value>) = match other {
                Request::ChangePassword {
                    current_password,
                    password,
                } => (
                    POST,
                    "/api/auth/change-password".into(),
                    Some(json!({
                        "currentPassword": current_password,
                        "newPassword": password,
                    })),
                ),
                Request::Projects => (GET, "/api/projects".into(), None),
                Request::Project { id } => (GET, format!("/api/projects/{id}"), None),
                Request::CreateProject {
                    name,
                    code,
                    description,
                    progress_rule_mode,
                    progress_cutoff_time,
                    visible_to_empty,
                    client_request_id,
                } => {
                    sync_role_after = true;
                    (
                        POST,
                        "/api/projects".into(),
                        Some(json!({
                            "name": name,
                            "code": code,
                            "description": description,
                            "progress_rule_mode": progress_rule_mode,
                            "progress_cutoff_time": progress_cutoff_time,
                            "visible_to_empty": visible_to_empty,
                            "clientRequestId": client_request_id,
                        })),
                    )
                }
                Request::MyInvitations => (GET, "/api/invitations/my".into(), None),
                Request::RespondInvitation { id, accept } => {
                    sync_role_after = accept;
                    (
                        POST,
                        format!("/api/invitations/{id}/respond"),
                        Some(json!({ "accept": accept })),
                    )
                }
                Request::RequestAccess { id, message } => (
                    POST,
                    format!("/api/projects/{id}/join-requests"),
                    Some(json!({ "message": message })),
                ),
                Request::FinishProject { id, confirmed } => {
                    sync_role_after = confirmed;
                    (
                        POST,
                        format!("/api/projects/{id}/finish"),
                        Some(json!({ "confirmed": confirmed })),
                    )
                }
                Request::Files { id, path } => {
                    query_pairs.push(("path", path));
                    (GET, format!("/api/projects/{id}/tree"), None)
                }
                Request::FilePreview { id, path, ref_name } => {
                    query_pairs.push(("path", path));
                    if let Some(r) = ref_name {
                        query_pairs.push(("ref", r));
                    }
                    (GET, format!("/api/projects/{id}/file-preview"), None)
                }
                Request::DownloadCheck { id, path, ref_name } => {
                    query_pairs.push(("path", path));
                    query_pairs.push(("checkOnly", "1".into()));
                    if let Some(r) = ref_name {
                        query_pairs.push(("ref", r));
                    }
                    (GET, format!("/api/projects/{id}/download-folder"), None)
                }
                Request::ProjectCommits { id } => (GET, format!("/api/projects/{id}/commits"), None),
                Request::CommitDiff { id, sha, path } => {
                    query_pairs.push(("sha", sha));
                    if let Some(p) = path {
                        query_pairs.push(("path", p));
                    }
                    (GET, format!("/api/projects/{id}/commit-diff"), None)
                }
                Request::RestoreProject {
                    id,
                    commit_sha,
                    confirmed,
                } => (
                    POST,
                    format!("/api/projects/{id}/restore"),
                    Some(json!({ "commitSha": commit_sha, "confirmed": confirmed })),
                ),
                Request::DeleteProjectPath {
                    id,
                    path,
                    confirmed,
                } => (
                    DELETE,
                    format!("/api/projects/{id}/path"),
                    Some(json!({ "path": path, "confirmed": confirmed })),
                ),
                Request::Tasks { id } => (GET, format!("/api/projects/{id}/tasks"), None),
                Request::MyTasks => (GET, "/api/tasks/my".into(), None),
                Request::CreateTask {
                    id,
                    title,
                    description,
                    assignee_id,
                    priority,
                    due_date,
                    required_specialty,
                    auto_assign,
                } => (
                    POST,
                    format!("/api/projects/{id}/tasks"),
                    Some(json!({
                        "title": title,
                        "description": description,
                        "assigneeId": assignee_id,
                        "priority": priority,
                        "dueDate": due_date,
                        "requiredSpecialty": required_specialty,
                        "autoAssign": auto_assign.unwrap_or(false),
                    })),
                ),
                Request::RecommendTaskAssignee {
                    id,
                    title,
                    description,
                    required_specialty,
                } => (
                    POST,
                    format!("/api/projects/{id}/tasks/recommend-assignee"),
                    Some(json!({
                        "title": title,
                        "description": description,
                        "requiredSpecialty": required_specialty,
                    })),
                ),
                Request::AutoAssignTasks {
                    id,
                    tasks,
                    assign_existing_open,
                    task_ids,
                } => (
                    POST,
                    format!("/api/projects/{id}/tasks/auto-assign"),
                    Some(json!({
                        "tasks": tasks,
                        "assignExistingOpen": assign_existing_open.unwrap_or(false),
                        "taskIds": task_ids,
                    })),
                ),
                Request::Claim { id } => (POST, format!("/api/tasks/{id}/claim"), None),
                Request::Comment {
                    id,
                    body,
                    commit_sha,
                } => (
                    POST,
                    format!("/api/tasks/{id}/comments"),
                    Some(json!({ "content": body, "commitSha": commit_sha.unwrap_or_default() })),
                ),
                Request::Task { id } => (GET, format!("/api/tasks/{id}/detail"), None),
                Request::LinkCommit { id, sha } => (
                    POST,
                    format!("/api/tasks/{id}/link-commit"),
                    Some(json!({ "commitSha": sha })),
                ),
                Request::TaskStatus { id, status } => (
                    PATCH,
                    format!("/api/tasks/{id}"),
                    Some(json!({ "status": status })),
                ),
                Request::Notifications => (GET, "/api/notifications".into(), None),
                Request::MarkNotificationRead { id } => {
                    (POST, format!("/api/notifications/{id}/read"), None)
                }
                Request::ReadNotifications => (POST, "/api/notifications/read-all".into(), None),
                Request::Progress { id } => (GET, format!("/api/projects/{id}/progress"), None),
                Request::ProgressStatus { id } => {
                    (GET, format!("/api/projects/{id}/progress-status"), None)
                }
                Request::PublishProgress {
                    id,
                    content,
                    report_date,
                    is_draft,
                    media,
                } => (
                    POST,
                    format!("/api/projects/{id}/progress"),
                    Some(json!({
                        "content": content,
                        "reportDate": report_date,
                        "isDraft": is_draft.unwrap_or(false),
                        "media": media.unwrap_or_default(),
                    })),
                ),
                Request::DeleteProgress { id } => (DELETE, format!("/api/progress/{id}"), None),
                Request::UrgeLogs { id } => (GET, format!("/api/projects/{id}/urge-logs"), None),
                Request::Urge {
                    id,
                    target_user_id,
                    task_id,
                    report_date,
                    message,
                } => (
                    POST,
                    format!("/api/projects/{id}/urge"),
                    Some(json!({
                        "targetUserId": target_user_id,
                        "taskId": task_id,
                        "reportDate": report_date,
                        "message": message,
                    })),
                ),
                Request::ConvertModel { id, path, sha } => (
                    POST,
                    format!("/api/projects/{id}/cad/trigger"),
                    Some(json!({ "filePath": path, "commitSha": sha })),
                ),
                Request::ReconvertModel { job_id } => {
                    (POST, format!("/api/cad/jobs/{job_id}/reconvert"), None)
                }
                Request::Annotations {
                    id,
                    model_path,
                    commit_sha,
                } => {
                    if let Some(mp) = model_path {
                        query_pairs.push(("modelPath", mp));
                    }
                    if let Some(cs) = commit_sha {
                        query_pairs.push(("commitSha", cs));
                    }
                    (GET, format!("/api/projects/{id}/annotations"), None)
                }
                Request::AddAnnotation {
                    id,
                    model_path,
                    commit_sha,
                    part_name,
                    local_pos,
                    world_pos,
                    normal,
                    camera_state,
                    content,
                } => (
                    POST,
                    format!("/api/projects/{id}/annotations"),
                    Some(json!({
                        "modelPath": model_path,
                        "commitSha": commit_sha,
                        "partName": part_name,
                        "localPos": local_pos,
                        "worldPos": world_pos,
                        "normal": normal,
                        "cameraState": camera_state,
                        "content": content,
                    })),
                ),
                Request::DeleteAnnotation { id } => {
                    (DELETE, format!("/api/annotations/{id}"), None)
                }
                Request::PublicAiShares => (GET, "/api/ai-shares/public".into(), None),
                Request::ProjectAiShares { id, part_path } => {
                    if let Some(pp) = part_path {
                        query_pairs.push(("partPath", pp));
                    }
                    (GET, format!("/api/projects/{id}/ai-shares"), None)
                }
                Request::AiShareDetail { id } => (GET, format!("/api/ai-shares/{id}"), None),
                Request::CreateAiShare {
                    id,
                    title,
                    platform,
                    source_url,
                    snapshot_raw,
                    visibility_scope,
                    linked_part_path,
                    linked_task_id,
                } => (
                    POST,
                    format!("/api/projects/{id}/ai-shares"),
                    Some(json!({
                        "title": title,
                        "platform": platform,
                        "sourceUrl": source_url,
                        "snapshotRaw": snapshot_raw,
                        "visibilityScope": visibility_scope,
                        "linkedPartPath": linked_part_path,
                        "linkedTaskId": linked_task_id,
                    })),
                ),
                Request::ReviewAiShare {
                    id,
                    decision,
                    visibility_scope,
                } => (
                    POST,
                    format!("/api/ai-shares/{id}/review"),
                    Some(json!({
                        "decision": decision,
                        "visibilityScope": visibility_scope,
                    })),
                ),
                Request::UpdateAiShareVisibility {
                    id,
                    visibility_scope,
                    locked,
                } => (
                    PATCH,
                    format!("/api/ai-shares/{id}/visibility"),
                    Some(json!({
                        "visibilityScope": visibility_scope,
                        "locked": locked,
                    })),
                ),
                Request::UpdateAiShareSnapshot {
                    id,
                    snapshot_raw,
                    title,
                } => (
                    PATCH,
                    format!("/api/ai-shares/{id}/snapshot"),
                    Some(json!({
                        "snapshotRaw": snapshot_raw,
                        "title": title,
                    })),
                ),
                Request::DeleteAiShare { id } => (DELETE, format!("/api/ai-shares/{id}"), None),
                Request::UserDirectory => (GET, "/api/users/directory".into(), None),
                Request::InviteMember {
                    id,
                    invitee_id,
                    specialties,
                } => (
                    POST,
                    format!("/api/projects/{id}/invitations"),
                    Some(json!({ "inviteeId": invitee_id, "specialties": specialties })),
                ),
                Request::AddProjectMember {
                    id,
                    user_id,
                    role,
                    specialties,
                } => (
                    POST,
                    format!("/api/projects/{id}/members"),
                    Some(json!({ "userId": user_id, "role": role, "specialties": specialties })),
                ),
                Request::UpdateMemberSpecialties {
                    id,
                    user_id,
                    specialties,
                } => (
                    PUT,
                    format!("/api/projects/{id}/members/{user_id}/specialties"),
                    Some(json!({ "specialties": specialties })),
                ),
                Request::AddProjectSpecialty {
                    id,
                    name,
                    code,
                    icon,
                    description,
                } => (
                    POST,
                    format!("/api/projects/{id}/specialties"),
                    Some(json!({ "name": name, "code": code, "icon": icon, "description": description })),
                ),
                Request::DeleteProjectSpecialty { id, code } => (
                    DELETE,
                    format!("/api/projects/{id}/specialties/{code}"),
                    None,
                ),
                Request::ApiTokens => (GET, "/api/auth/tokens".into(), None),
                Request::CreateApiToken {
                    name,
                    expires_in_days,
                } => (
                    POST,
                    "/api/auth/tokens".into(),
                    Some(json!({ "name": name, "expiresInDays": expires_in_days })),
                ),
                Request::DeleteApiToken { id } => {
                    (DELETE, format!("/api/auth/tokens/{id}"), None)
                }
                Request::AgentDocs => (GET, "/api/agent/docs".into(), None),
                Request::DevApiCall {
                    method: raw_m,
                    path: raw_p,
                    body: raw_b,
                } => {
                    if !raw_p.starts_with("/api/") || raw_p.contains("..") {
                        return Err("调试请求路径必须以 /api/ 开头且不能包含 ..".to_string().into());
                    }
                    let m = match raw_m.trim().to_ascii_uppercase().as_str() {
                        "GET" => GET,
                        "POST" => POST,
                        "PUT" => PUT,
                        "PATCH" => PATCH,
                        "DELETE" => DELETE,
                        _ => return Err("不支持的 HTTP 请求方法。".to_string().into()),
                    };
                    (m, raw_p, raw_b)
                }
                Request::RemoveProjectMember { id, user_id } => {
                    (DELETE, format!("/api/projects/{id}/members/{user_id}"), None)
                }
                Request::ProjectJoinRequests { id } => {
                    (GET, format!("/api/projects/{id}/join-requests"), None)
                }
                Request::ReviewJoinRequest { id, decision } => (
                    POST,
                    format!("/api/join-requests/{id}/review"),
                    Some(json!({ "decision": decision })),
                ),
                Request::UpdateProjectSettings { id, settings } => {
                    (PATCH, format!("/api/projects/{id}/settings"), Some(settings))
                }
                Request::ProjectSettingLogs { id } => {
                    (GET, format!("/api/projects/{id}/setting-logs"), None)
                }
                Request::AdminProjects => (GET, "/api/admin/overview".into(), None),
                Request::AdminUsers => (GET, "/api/admin/users".into(), None),
                Request::AdminInviteCodes => (GET, "/api/admin/invite-codes".into(), None),
                Request::AdminCreateInviteCode {
                    code,
                    note,
                    max_uses,
                } => (
                    POST,
                    "/api/admin/invite-codes".into(),
                    Some(json!({
                        "code": code,
                        "note": note,
                        "maxUses": max_uses.unwrap_or(0),
                    })),
                ),
                Request::AdminUpdateInviteCode {
                    id,
                    code,
                    note,
                    max_uses,
                    is_active,
                } => (
                    PATCH,
                    format!("/api/admin/invite-codes/{id}"),
                    Some(json!({
                        "code": code,
                        "note": note,
                        "maxUses": max_uses,
                        "isActive": is_active,
                    })),
                ),
                Request::AdminDeleteInviteCode { id } => {
                    (DELETE, format!("/api/admin/invite-codes/{id}"), None)
                }
                Request::AdminJoinRequests => (GET, "/api/admin/join-requests".into(), None),
                Request::AdminAiShares => (GET, "/api/admin/ai-shares".into(), None),
                Request::AdminSettingLogs => (GET, "/api/admin/setting-logs".into(), None),
                Request::AdminCreateUser {
                    username,
                    name,
                    password,
                    role,
                    must_change_password,
                } => (
                    POST,
                    "/api/admin/users".into(),
                    Some(json!({
                        "username": username,
                        "name": name,
                        "password": password,
                        "role": role,
                        "mustChangePassword": must_change_password,
                    })),
                ),
                Request::AdminBatchCreateUsers {
                    items,
                    default_password,
                    default_role,
                    must_change_password,
                } => (
                    POST,
                    "/api/admin/users/batch-create".into(),
                    Some(json!({
                        "items": items,
                        "defaultPassword": default_password,
                        "defaultRole": default_role,
                        "mustChangePassword": must_change_password,
                    })),
                ),
                Request::AdminUpdateUser {
                    id,
                    name,
                    new_username,
                    role,
                    is_active,
                    must_change_password,
                } => (
                    PATCH,
                    format!("/api/admin/users/{id}"),
                    Some(json!({
                        "name": name,
                        "newUsername": new_username,
                        "role": role,
                        "isActive": is_active,
                        "mustChangePassword": must_change_password,
                    })),
                ),
                Request::AdminResetUserPassword {
                    id,
                    password,
                    force_change,
                } => (
                    PATCH,
                    format!("/api/admin/users/{id}/password"),
                    Some(json!({
                        "password": password,
                        "forceChange": force_change,
                    })),
                ),
                Request::AdminDeleteUser { id } => (DELETE, format!("/api/admin/users/{id}"), None),
                Request::AdminDeleteProject { id, confirmed } => (
                    DELETE,
                    format!("/api/admin/projects/{id}"),
                    Some(json!({ "confirmed": confirmed })),
                ),
                Request::AdminProjectGc { id } => {
                    (POST, format!("/api/admin/projects/{id}/gc"), None)
                }
                Request::AdminUpdateSettings { settings } => {
                    (PUT, "/api/admin/settings".into(), Some(settings))
                }
                Request::BatchProjects {
                    ids,
                    operation,
                    value,
                    confirmed,
                } => (
                    POST,
                    "/api/admin/projects/batch".into(),
                    Some(json!({
                        "projectIds": ids,
                        "action": operation,
                        "value": value,
                        "confirmed": confirmed,
                    })),
                ),
                Request::BatchUsers {
                    ids,
                    operation,
                    role,
                    password,
                    force_change,
                    projects,
                    confirmed,
                } => {
                    let mut b = json!({
                        "userIds": ids,
                        "action": operation,
                        "confirmed": confirmed,
                    });
                    if let Some(role) = role {
                        let key = if operation == "assign_project" {
                            "projectRole"
                        } else {
                            "role"
                        };
                        b[key] = json!(role);
                    }
                    if let Some(pw) = password {
                        b["password"] = json!(pw);
                    }
                    if let Some(fc) = force_change {
                        b["forceChange"] = json!(fc);
                    }
                    if let Some(projects) = projects {
                        b["projectIds"] = json!(projects);
                    }
                    (POST, "/api/admin/users/batch".into(), Some(b))
                }
                Request::Session { .. }
                | Request::SetAutoSwPreview { .. }
                | Request::Login { .. }
                | Request::Register { .. }
                | Request::QrCreate
                | Request::QrPoll { .. }
                | Request::Logout
                | Request::BindRepo { .. }
                | Request::UnbindRepo { .. }
                | Request::OpenExternalUrl { .. }
                | Request::GitProject { .. }
                | Request::UploadProgressMedia { .. } => unreachable!(),
            };

            let result = api(
                &client.0,
                Some(&account),
                method,
                &path,
                body,
                if query_pairs.is_empty() {
                    None
                } else {
                    Some(query_pairs.as_slice())
                },
            )
            .await;

            if result.as_ref().is_err_and(|error| error.status == 401)
                || path == "/api/auth/change-password"
            {
                {
                    let mut sessions = state.sessions.lock().map_err(|e| e.to_string())?;
                    if sessions.account.as_deref() == Some(&account) {
                        if let Ok(data) = &result {
                            if let Some(updated) = data["token"].as_str() {
                                sessions.account = Some(updated.to_owned());
                            }
                            if let Some(u) = sessions.user.as_mut() {
                                u.must_change_password = false;
                            }
                        } else if result.as_ref().is_err_and(|error| error.status == 401) {
                            sessions.account = None;
                            sessions.user = None;
                        }
                        sessions.projects.clear();
                    }
                }
                state.save_disk();
            } else if sync_role_after {
                if let Ok(data) = &result {
                    if let Some(next_role) = data["updatedRole"].as_str() {
                        if let Ok(mut s) = state.sessions.lock() {
                            if let Some(u) = s.user.as_mut() {
                                u.role = next_role.to_string();
                            }
                        }
                        state.save_disk();
                    }
                }
            }

            result.map(|mut data| {
                if let Some(object) = data.as_object_mut() {
                    object.remove("token");
                }
                data
            })
        }
    }
}

#[tauri::command]
pub async fn load_cad_preview(
    window: WebviewWindow,
    state: State<'_, DesktopState>,
    client: State<'_, Client>,
    job: u64,
) -> Result<tauri::ipc::Response, ApiError> {
    local(&window)?;
    let origin = server_origin();
    let account = token(&state)?;
    let mut response = client
        .0
        .get(format!("{origin}/api/cad/jobs/{job}/glb"))
        .bearer_auth(account)
        .timeout(std::time::Duration::from_secs(90))
        .send()
        .await
        .map_err(|_| "读取三维模型失败，请检查网络连接。".to_string())?;
    if !response.status().is_success() {
        return Err(ApiError {
            status: response.status().as_u16(),
            message: "该模型尚未生成三维预览，或当前账号无权限查看。".into(),
        });
    }
    const LIMIT: usize = 64 * 1024 * 1024;
    if response
        .content_length()
        .is_some_and(|length| length > LIMIT as u64)
    {
        return Err("模型体积超出桌面端 64 MiB 快速预览上限，请同步本地仓库后使用专业软件打开。"
            .to_string()
            .into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "三维模型数据传输中断。".to_string())?
    {
        if bytes.len() + chunk.len() > LIMIT {
            return Err("模型体积超出桌面端 64 MiB 快速预览上限。".to_string().into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if !bytes.starts_with(b"glTF") {
        return Err("服务器未返回有效的 GLB 三维网格文件。".to_string().into());
    }
    Ok(tauri::ipc::Response::new(bytes))
}

#[tauri::command]
pub async fn load_binary_asset(
    window: WebviewWindow,
    state: State<'_, DesktopState>,
    client: State<'_, Client>,
    asset_path: String,
) -> Result<tauri::ipc::Response, ApiError> {
    local(&window)?;
    if !asset_path.starts_with("/api/")
        || asset_path.contains("..")
        || asset_path.contains('\r')
        || asset_path.contains('\n')
    {
        return Err("无效的内部资源路径。".to_string().into());
    }
    let account = token(&state)?;
    let origin = server_origin();
    let mut response = client
        .0
        .get(format!("{origin}{asset_path}"))
        .bearer_auth(account)
        .timeout(std::time::Duration::from_secs(45))
        .send()
        .await
        .map_err(|_| "读取图片或附件资源失败，请检查网络连接。".to_string())?;
    if !response.status().is_success() {
        return Err(ApiError {
            status: response.status().as_u16(),
            message: "无法加载该图片或附件资源。".into(),
        });
    }
    const LIMIT: usize = 32 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "资源下载传输中断。".to_string())?
    {
        if bytes.len() + chunk.len() > LIMIT {
            return Err("附件超过 32 MiB 应用内预览限制，请使用「下载到本地」查看。".to_string().into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(tauri::ipc::Response::new(bytes))
}

#[tauri::command]
pub async fn download_project_file(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, DesktopState>,
    client: State<'_, Client>,
    url_path: String,
    suggested_name: String,
    on_progress: Channel<String>,
) -> Result<Option<String>, ApiError> {
    use crate::parallel_download::{download_to_temp, prepare_file, probe_file};
    use std::sync::Arc;

    local(&window)?;
    if !url_path.starts_with("/api/") || url_path.contains("..") {
        return Err("无效的下载地址。".to_string().into());
    }
    let account = token(&state)?;
    let url = reqwest::Url::parse(&format!("{}{url_path}", server_origin()))
        .map_err(|_| "下载地址无效。".to_string())?;
    let segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
    let prepare = match segments.as_slice() {
        ["api", "projects", id, "raw-file"] => Some(format!("/api/projects/{id}/download-file/prepare")),
        ["api", "projects", id, "download-folder"] => Some(format!("/api/projects/{id}/download-folder/prepare")),
        _ => None,
    };
    let prepared = if let Some(endpoint) = prepare {
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        let args = json!({ "path": query.get("path").map(String::as_str).unwrap_or(""),
            "ref": query.get("ref").map(String::as_str).unwrap_or("HEAD") });
        let _ = on_progress.send("服务器正在准备下载文件…".into());
        let prepare_url = url.join(&endpoint).map_err(|e| e.to_string())?;
        match prepare_file(&client.0, prepare_url, &account, &args, |done, total| {
            if total > 0 { let _ = on_progress.send(format!("正在准备文件 {done}/{total}…")); }
        }).await {
            Ok(file) => Some(file),
            Err(error) if error.status == 404 => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };

    let save_entry = app
        .dialog()
        .file()
        .set_parent(&window)
        .set_title("保存到本地电脑")
        .set_file_name(prepared.as_ref().map(|item| item.filename.as_str()).unwrap_or(&suggested_name))
        .blocking_save_file();
    let Some(entry) = save_entry else { return Ok(None); };
    let dest = entry.into_path().map_err(|e| format!("无效的保存路径：{e}"))?;
    let parent = dest.parent().ok_or_else(|| "无效的保存目录。".to_string())?;
    let file = match prepared {
        Some(item) => Some(item.file),
        None => probe_file(&url, Some(&account)).await?,
    };
    let progress: crate::parallel_download::Progress = Arc::new(move |received, total, lanes| {
        let amount = if total > 0 { format!("{:.2} / {:.2} MB", received as f64 / 1e6, total as f64 / 1e6) }
            else { format!("{:.2} MB", received as f64 / 1e6) };
        let _ = on_progress.send(format!("{lanes} 路下载 · 已接收 {amount}"));
    });
    let transfer_url = file.as_ref().map(|file| &file.url).unwrap_or(&url);
    let temporary = download_to_temp(transfer_url, file.as_ref(), Some(&account), parent, progress, &mut None).await?;

    temporary.persist(&dest).map_err(|e| format!("无法保存下载文件：{}", e.error))?;
    Ok(Some(dest.to_string_lossy().into_owned()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwPreviewTarget {
    file_path: String,
    commit_sha: String,
}

struct SwPreviewRun;

static SW_PREVIEW_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Drop for SwPreviewRun {
    fn drop(&mut self) {
        SW_PREVIEW_RUNNING.store(false, std::sync::atomic::Ordering::Release);
    }
}

async fn upload_sw_step(
    client: &reqwest::Client,
    account: &str,
    job_id: u64,
    revision: &str,
    step_path: &Path,
) -> Result<(), ApiError> {
    let step_bytes = tokio::fs::read(step_path).await
        .map_err(|error| format!("无法读取导出的临时 STEP 文件：{error}"))?;
    let path = format!("/api/worker/sld-tasks/{job_id}/upload-step");
    let request = client.post(format!("{}{path}", server_origin()))
        .bearer_auth(account)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header("X-MTGIT-Source-Commit", revision)
        .timeout(Duration::from_secs(180))
        .body(step_bytes);
    let result = request_json(client, request, &format!("POST {path}")).await?;
    if result["ok"].as_bool() != Some(true) {
        return Err("云端响应缺少转换成功确认。".to_string().into());
    }
    Ok(())
}

#[tauri::command]
pub async fn sync_sw_previews(
    window: WebviewWindow,
    state: State<'_, DesktopState>,
    client: State<'_, Client>,
    project_id: u64,
    target: Option<SwPreviewTarget>,
    on_progress: Channel<String>,
) -> Result<Value, ApiError> {
    use crate::sw_companion::{companion_rel_path, export_step_batch_detailed, is_solidworks_assembly, ExportBatchItem};
    use crate::sw_snapshot::{snapshot_file, SwSnapshot};

    local(&window)?;
    if SW_PREVIEW_RUNNING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return Err("三维预览任务正在处理，请等待当前任务完成。".to_string().into());
    }
    let _run = SwPreviewRun;
    let started = Instant::now();
    if !crate::sw_companion::detect_solidworks_installed() {
        return Err("未检测到 SolidWorks。请在安装了 SolidWorks 的 Windows 电脑上生成预览。"
            .to_string().into());
    }

    let account = token(&state)?;
    let local_repo = state.sessions.lock().ok()
        .and_then(|session| session.repo_paths.get(&project_id).cloned());
    let mut query = vec![("limit", "1".to_string()), ("compact", "1".to_string())];
    if let Some(target) = &target {
        query.push(("filePath", target.file_path.clone()));
        query.push(("commitSha", target.commit_sha.clone()));
    } else {
        query.push(("scope", "assembly".to_string()));
    }

    let _ = on_progress.send("正在核对云端预览任务…".into());
    let pending = api(
        &client.0,
        Some(&account),
        reqwest::Method::GET,
        &format!("/api/projects/{project_id}/pending-sld-jobs"),
        None,
        Some(&query),
    ).await.map_err(|error| ApiError {
        status: error.status,
        message: format!("获取待转换模型失败。{}", error.message),
    })?;
    let revision = pending["commitSha"].as_str().filter(|sha| {
        matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    }).ok_or_else(|| "服务端返回了无效的模型提交编号。".to_string())?;
    let model = if let Some(target) = &target {
        if revision != target.commit_sha {
            return Err(ApiError {
                status: 409,
                message: "项目版本已更新，请刷新文件列表后重试三维转换。".into(),
            });
        }
        target.file_path.as_str()
    } else {
        let assemblies = pending["assemblyCandidates"].as_array().ok_or_else(|| {
            "请从项目文件列表选择装配体，再点「本机 SolidWorks 转三维」。".to_string()
        })?;
        let assemblies = assemblies.iter().map(|assembly| {
            assembly.as_str().filter(|name| is_solidworks_assembly(name))
                .ok_or_else(|| "服务端返回了无效的装配体文件名。".to_string())
        }).collect::<Result<Vec<_>, _>>()?;
        match assemblies.as_slice() {
            [] => return Ok(json!({
                "ok": true,
                "converted": 0,
                "message": "当前提交没有 SolidWorks 装配体。可在文件列表按需生成单个零件预览。",
            })),
            [assembly] => *assembly,
            _ => return Ok(json!({
                "ok": true,
                "converted": 0,
                "assemblyChoices": assemblies,
                "commitSha": revision,
                "message": "请选择要生成预览的总装配体。",
            })),
        }
    };

    let tasks = pending["tasks"].as_array()
        .ok_or_else(|| "服务端返回了无效的模型任务列表。".to_string())?;
    let Some(task) = tasks.iter().find(|task| task["file_path"].as_str() == Some(model)) else {
        return Ok(json!({ "ok": true, "converted": 0, "message": "该模型已有三维预览。" }));
    };
    let job_id = task["id"].as_u64().filter(|id| *id > 0)
        .ok_or_else(|| "模型任务缺少有效编号。".to_string())?;
    if task["commit_sha"].as_str().is_some_and(|sha| sha != revision) {
        return Err("模型任务与指定的提交不一致。".to_string().into());
    }

    let scratch = tempfile::Builder::new().prefix("mtgit-sw-sync-").tempdir().map_err(|e| e.to_string())?;
    if snapshot_file(scratch.path(), model).is_none() {
        return Err("模型文件路径在 Windows 上无效。".to_string().into());
    }
    let snapshot = SwSnapshot { project: project_id, job_id, revision, model, local_repo: local_repo.as_deref() };
    let is_assembly = is_solidworks_assembly(model);
    let mut dependencies = is_assembly;
    let step = loop {
        let tree = snapshot.materialize(&client.0, &account, dependencies, scratch.path(), &on_progress).await?;
        // The assembly's dependencies can change while an older companion stays in Git.
        if !is_assembly {
            if let Some(companion) = snapshot_file(&tree, &companion_rel_path(model)) {
                if std::fs::metadata(&companion).is_ok_and(|m| m.is_file() && m.len() > 32) {
                    break companion;
                }
            }
        }
        let src_abs = snapshot_file(&tree, model).filter(|path| path.is_file())
            .ok_or_else(|| "任务提交中缺少待转换模型。".to_string())?;
        let dst_abs = scratch.path().join("preview.step");
        let item = ExportBatchItem {
            src_abs,
            dst_abs: dst_abs.clone(),
            rel_companion: model.to_string(),
            snapshot_root: Some(tree),
            selected_files_only: !dependencies,
        };
        let _ = on_progress.send(format!("SolidWorks 正在导出 {model}…"));
        let report = tauri::async_runtime::spawn_blocking(move || export_step_batch_detailed(&[item]))
            .await.map_err(|error| error.to_string())??;
        let item = report.item_results.first();
        if item.is_some_and(|result| result.ok) && dst_abs.is_file() {
            break dst_abs;
        }
        if !dependencies && item.is_some_and(|result| result.stage == "needs_dependencies") {
            dependencies = true;
            continue;
        }
        let reason = item.map(|item| item.error.as_str()).filter(|error| !error.is_empty())
            .or_else(|| (!report.global_error.is_empty()).then_some(report.global_error.as_str()))
            .unwrap_or("SolidWorks 未生成有效的 STEP 文件。");
        return Err(format!("模型 {model} 转换失败。{reason}").into());
    };

    let _ = on_progress.send("正在上传 STEP 并生成在线预览…".into());
    upload_sw_step(&client.0, &account, job_id, revision, &step).await?;
    crate::devlog::log_event(
        "INFO",
        "sw_preview",
        format!("项目 #{project_id} 已生成 SolidWorks 三维预览"),
        format!("job={job_id}, commit={}, {model}", &revision[..8]),
        Some(started.elapsed().as_millis() as u64),
    );
    Ok(json!({ "ok": true, "converted": 1, "message": "已生成该模型的三维预览。" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    #[test]
    fn detects_a_refused_loopback_proxy_for_the_mtgit_origin() {
        use hyper_util::client::proxy::matcher::Matcher;

        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let proxy = format!("http://{address}");
        let matcher = Matcher::builder().https(proxy.as_str()).build();
        let origin = reqwest::Url::parse("https://mtgit.zxymiku.top/api/notifications").unwrap();
        assert_eq!(local_proxy_address(&origin, &matcher), Some(address));
        assert!(local_proxy_address(&reqwest::Url::parse("https://example.com/").unwrap(), &matcher).is_none());
        drop(socket);
        let client = Client::builder().no_proxy()
            .proxy(reqwest::Proxy::https(&proxy).unwrap()).build().unwrap();
        let result = tauri::async_runtime::block_on(async {
            client.get(origin).timeout(Duration::from_secs(5)).send().await
        });
        assert!(connection_refused(&result.unwrap_err()));
    }

    #[test]
    fn api_response_distinguishes_incomplete_body_invalid_json_and_http_error() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (status, body, missing_bytes, expected) in [
            ("200 OK", r#"{"message":"模型"}"#, 0, "模型"),
            ("200 OK", r#"{"tasks":"#, 10, "传输中断"),
            ("200 OK", "<html>", 0, "响应格式无效"),
            ("502 Bad Gateway", "<html>", 0, "网关暂不可用"),
            ("409 Conflict", r#"{"message":"项目版本已更新"}"#, 0, "项目版本已更新"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/pending", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut line = String::new();
                while request.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let length = body.len() + missing_bytes;
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                )
                .unwrap();
            });
            let result = tauri::async_runtime::block_on(async {
                let started = Instant::now();
                let response = client.get(url).timeout(Duration::from_secs(5)).send().await.unwrap();
                read_api_response(response, "GET /pending", started, None, "ERROR").await
            });
            server.join().unwrap();
            match result {
                Ok(value) => assert_eq!(value["message"], expected),
                Err(failure) => {
                    assert_eq!(failure.error.status.to_string(), &status[..3]);
                    assert!(failure.error.message.contains(expected), "{}", failure.error.message);
                }
            }
        }
    }

    #[test]
    fn complete_content_length_succeeds_without_waiting_for_http2_end_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/notifications", listener.local_addr().unwrap());
        let (release, hold) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut preface = [0; 24];
            stream.read_exact(&mut preface).unwrap();
            assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
            stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).unwrap(); // SETTINGS
            loop {
                let mut frame = [0; 9];
                stream.read_exact(&mut frame).unwrap();
                let length = u32::from_be_bytes([0, frame[0], frame[1], frame[2]]) as usize;
                stream.read_exact(&mut vec![0; length]).unwrap();
                if frame[3] == 1 {
                    assert_eq!(&frame[5..], &[0, 0, 0, 1]);
                    break;
                }
                if frame[3] == 4 && frame[4] == 0 {
                    stream.write_all(&[0, 0, 0, 4, 1, 0, 0, 0, 0]).unwrap(); // SETTINGS ACK
                }
            }
            // Send :status 200 and content-length 11, followed by data without END_STREAM.
            stream.write_all(&[0, 0, 6, 1, 4, 0, 0, 0, 1, 0x88, 0x0f, 0x0d, 2, b'1', b'1']).unwrap();
            stream.write_all(&[0, 0, 11, 0, 0, 0, 0, 0, 1]).unwrap();
            stream.write_all(b"{\"ok\":true}").unwrap();
            hold.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let client = Client::negotiated_builder().no_proxy().http2_prior_knowledge().build().unwrap();
        let result = tauri::async_runtime::block_on(async {
            let started = Instant::now();
            let response = client.get(url).timeout(Duration::from_secs(3)).send().await.unwrap();
            read_api_response(response, "GET /api/notifications", started, None, "ERROR").await
        });
        release.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(result.map_err(|failure| failure.error).unwrap()["ok"], true);
    }

    #[test]
    fn notifications_can_finish_reading_after_slow_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/notifications", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            std::thread::sleep(Duration::from_secs(4));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{")
                .unwrap();
            std::thread::sleep(Duration::from_secs(6));
            stream.write_all(b"\"ok\":true}").unwrap();
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let response = tauri::async_runtime::block_on(request_json(
            &client,
            client.get(url),
            "GET /api/notifications",
        ));
        server.join().unwrap();
        assert_eq!(response.unwrap()["ok"], true);
    }

    #[test]
    fn stalled_success_body_retries_before_the_request_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/notifications", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            fn read_headers(stream: &mut std::net::TcpStream) {
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
            }

            let (mut stalled, _) = listener.accept().unwrap();
            read_headers(&mut stalled);
            write!(stalled, "HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{{").unwrap();
            // Keep the first connection open without delivering the rest of the body.
            let (mut retry, _) = listener.accept().unwrap();
            read_headers(&mut retry);
            write!(retry, "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{{\"ok\":true}}").unwrap();
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let started = Instant::now();
        let response = tauri::async_runtime::block_on(request_json(
            &client, client.get(url).timeout(Duration::from_secs(15)), "GET /api/notifications",
        )).unwrap_or_else(|error| panic!("{}", error.message));
        server.join().unwrap();
        assert_eq!(response["ok"], true);
        assert!(started.elapsed() < Duration::from_secs(12));
    }

    #[test]
    fn pending_models_retry_after_two_incomplete_success_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/projects/21/pending-sld-jobs?compact=1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for attempt in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut header = String::new();
                while request.read_line(&mut header).unwrap() > 0 && header != "\r\n" {
                    header.clear();
                }
                let body = if attempt == 2 { "{\"ok\":true}" } else { "{" };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{body}").unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let response = tauri::async_runtime::block_on(request_json(&client, client.get(url), "fixture pending models"));
        assert_eq!(response.unwrap()["ok"], true);
        server.join().unwrap();
    }

    #[test]
    fn project_details_retry_when_headers_stall() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/projects/21", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut stalled = None;
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut header = String::new();
                while request.read_line(&mut header).unwrap() > 0 && header != "\r\n" {
                    header.clear();
                }
                if attempt == 0 {
                    stalled = Some(stream);
                } else {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}").unwrap();
                }
            }
            drop(stalled);
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let started = Instant::now();
        let result = tauri::async_runtime::block_on(request_json(
            &client, client.get(url).timeout(Duration::from_secs(12)), "GET /api/projects/21",
        ));
        server.join().unwrap();
        assert_eq!(result.unwrap_or_else(|error| panic!("{}", error.message))["ok"], true);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn interrupted_get_retries_but_writes_and_qr_poll_do_not() {
        let client = Client::builder().no_proxy().build().unwrap();
        for (method, path, retries) in [
            (reqwest::Method::GET, "/api/notifications", true),
            (reqwest::Method::POST, "/api/notifications/read-all", false),
            (reqwest::Method::GET, "/api/auth/qr/status/fixture", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}{path}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                for attempt in 0..=usize::from(retries) {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut reader = BufReader::new(&mut stream);
                    let mut header = String::new();
                    let mut authenticated = false;
                    while reader.read_line(&mut header).unwrap() > 0 && header != "\r\n" {
                        authenticated |= header.to_ascii_lowercase() == "authorization: bearer fixture\r\n";
                        header.clear();
                    }
                    assert!(authenticated);
                    let response = if attempt == 0 {
                        "HTTP/1.1 200 OK\r\nContent-Length: 25\r\nConnection: close\r\n\r\n{\"ok\":"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                    };
                    stream.write_all(response.as_bytes()).unwrap();
                }
            });
            let request = client.request(method, url).bearer_auth("fixture").timeout(Duration::from_secs(2));
            let result = tauri::async_runtime::block_on(request_json(&client, request, "fixture"));
            server.join().unwrap();
            if retries {
                assert_eq!(result.ok().unwrap()["ok"], true);
            } else {
                assert!(result.err().unwrap().message.contains("传输中断"));
            }
        }
    }
}
