use crate::collaboration::{
    refused_local_proxy, remember_direct_connection, request_json, response_trace,
    retryable_http_status, ApiError, Client,
};
use reqwest::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
    IF_RANGE, RANGE,
};
use reqwest::{Response, StatusCode, Url};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::task::JoinSet;

const MIN_PART_SIZE: u64 = 256 * 1024;
const MAX_CONNECTIONS: u64 = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(11);
const HEADER_TIMEOUT: Duration = Duration::from_secs(14);
const BODY_IDLE: Duration = Duration::from_secs(15);
const MAX_PARALLEL_FAILURES: usize = 2;
const MAX_CONSECUTIVE_FAILURES: usize = 4;
const RETRY_PROGRESS_BYTES: u64 = 32 * 1024;
const DISK_BUFFER_BYTES: usize = 512 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DownloadFile {
    pub url: Url,
    pub size: u64,
    pub etag: String,
    pub commit: Option<String>,
}

pub(crate) type Progress = Arc<dyn Fn(u64, u64, u64) + Send + Sync>;

pub(crate) struct PreparedFile {
    pub filename: String,
    pub file: DownloadFile,
}

#[derive(Debug)]
pub(crate) enum TransferError {
    RangeUnavailable,
    Interrupted(ApiError),
    Request(ApiError),
}

impl From<ApiError> for TransferError {
    fn from(error: ApiError) -> Self {
        Self::Request(error)
    }
}

impl From<TransferError> for ApiError {
    fn from(error: TransferError) -> Self {
        match error {
            TransferError::RangeUnavailable => {
                "服务器未返回有效的分段下载响应。".to_string().into()
            }
            TransferError::Interrupted(error) | TransferError::Request(error) => error,
        }
    }
}

pub(crate) async fn prepare_file(
    client: &reqwest::Client,
    url: Url,
    token: &str,
    body: &Value,
    on_prepare: impl Fn(u64, u64),
) -> Result<PreparedFile, ApiError> {
    let name = format!("POST {}", url.path());
    let request = |transport: &reqwest::Client| {
        transport
            .post(url.clone())
            .bearer_auth(token)
            .json(body)
            .timeout(Duration::from_secs(18))
    };
    let pinned = body["commitSha"]
        .as_str()
        .or_else(|| body["ref"].as_str())
        .is_some_and(|commit| {
            matches!(commit.len(), 40 | 64) && commit.bytes().all(|ch| ch.is_ascii_hexdigit())
        });
    let mut data = match request_json(client, request(client), &name).await {
        Err(error) if pinned && is_transient(error.status) => {
            let alternate = Client::negotiated();
            request_json(alternate, request(alternate), &name).await?
        }
        result => result?,
    };
    let id = data["job"]["id"]
        .as_str()
        .filter(|id| {
            id.strip_prefix("dl_")
                .and_then(|suffix| suffix.split_once('_'))
                .is_some_and(|(timestamp, nonce)| {
                    !timestamp.is_empty()
                        && timestamp.len() <= 20
                        && timestamp.bytes().all(|ch| ch.is_ascii_digit())
                        && matches!(nonce.len(), 8 | 24)
                        && nonce.bytes().all(|ch| ch.is_ascii_hexdigit())
                })
        })
        .ok_or_else(|| "服务器返回了无效的下载任务编号。".to_string())?
        .to_owned();
    let status_url = url
        .join(&format!("/api/downloads/jobs/{id}"))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(900);
    let mut failures = 0;
    let mut poll_interval_ms = 225;
    loop {
        let job = &data["job"];
        match job["status"].as_str() {
            Some("ready") => {
                return Ok(PreparedFile {
                    filename: job["filename"]
                        .as_str()
                        .or_else(|| job["zipFileName"].as_str())
                        .unwrap_or("下载文件")
                        .to_owned(),
                    file: DownloadFile {
                        url: status_url
                            .join(&format!("/api/downloads/jobs/{id}/file"))
                            .map_err(|e| e.to_string())?,
                        size: job["size"]
                            .as_u64()
                            .ok_or_else(|| "服务器未返回已准备文件的大小。".to_string())?,
                        etag: format!("\"{id}\""),
                        commit: job["sourceCommit"].as_str().map(str::to_owned),
                    },
                })
            }
            Some("failed") => {
                return Err(job["error"]
                    .as_str()
                    .unwrap_or("服务器准备下载失败。")
                    .to_owned()
                    .into())
            }
            Some("packing") => on_prepare(
                job["processedFiles"].as_u64().unwrap_or(0),
                job["totalFiles"].as_u64().unwrap_or(0),
            ),
            _ => return Err("服务器返回了无效的下载任务状态。".to_string().into()),
        }
        if Instant::now() >= deadline {
            return Err("服务器准备文件超时，请稍后重试。".to_string().into());
        }
        tokio::time::sleep(Duration::from_millis(if failures == 0 {
            poll_interval_ms
        } else {
            2_500
        }))
        .await;
        poll_interval_ms = (poll_interval_ms * 2).min(900);
        let request = client.get(status_url.clone()).bearer_auth(token);
        match request_json(client, request, "GET /api/downloads/jobs/:id").await {
            Ok(value) => {
                data = value;
                failures = 0;
            }
            Err(error) if is_transient(error.status) && failures < 3 => failures += 1,
            Err(error) => return Err(error),
        }
    }
}

fn is_transient(status: u16) -> bool {
    status == 0 || (200..300).contains(&status) || status == 429 || retryable_http_status(status)
}

fn http_failure(status: StatusCode) -> ApiError {
    ApiError {
        status: status.as_u16(),
        message: format!(
            "服务器返回 HTTP {}，请检查下载权限或重试。",
            status.as_u16()
        ),
    }
}

async fn connect(
    url: &Url,
    method: reqwest::Method,
    token: Option<&str>,
    range: Option<(u64, u64, &str)>,
    attempt: usize,
) -> Result<Response, ApiError> {
    // Give each segment its own pool so a stalled connection cannot block all segments.
    let (builder, mut route) = if attempt % 2 == 0 {
        (Client::builder(), "HTTP/1.1")
    } else {
        (Client::negotiated_builder(), "ALPN")
    };
    let client = builder
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|_| "无法创建下载连接。".to_string())?;
    let request = |transport: &reqwest::Client| {
        let mut builder = transport
            .request(method.clone(), url.clone())
            .header(ACCEPT_ENCODING, "identity");
        if let Some(token) = token {
            builder = builder.bearer_auth(token);
        }
        if let Some((start, end, etag)) = range {
            builder = builder
                .header(RANGE, format!("bytes={start}-{end}"))
                .header(IF_RANGE, etag);
        }
        builder.send()
    };
    let started = Instant::now();
    let preferred = Client::for_url(&client, url.as_str());
    let mut result = tokio::time::timeout(HEADER_TIMEOUT, request(preferred)).await;
    if !std::ptr::eq(preferred, &client) {
        route = "direct HTTP/1.1";
    } else if let Ok(Err(error)) = &result {
        if let Some(proxy) = refused_local_proxy(url, error) {
            route = "direct HTTP/1.1";
            result = tokio::time::timeout(HEADER_TIMEOUT, request(Client::direct())).await;
            if matches!(result, Ok(Ok(_))) {
                remember_direct_connection(proxy);
            }
        }
    }
    let elapsed = Some(started.elapsed().as_millis() as u64);
    let range = range.map_or_else(|| "none".into(), |(start, end, _)| format!("{start}-{end}"));
    let request_info = format!(
        "{method}, route={route}, attempt={}, range={range}",
        attempt + 1
    );
    match result {
        Ok(Ok(response)) => {
            if crate::devlog::is_enabled() {
                crate::devlog::log_event(
                    "INFO",
                    "download",
                    "收到下载响应头",
                    format!(
                        "{request_info}, status={}, protocol={:?}, {}",
                        response.status().as_u16(),
                        response.version(),
                        response_trace(&response)
                    ),
                    elapsed,
                );
            }
            Ok(response)
        }
        Ok(Err(error)) => {
            let message = if error.is_timeout() {
                "等待下载连接或响应超时。"
            } else {
                "下载连接中断，请检查网络后重试。"
            };
            crate::devlog::log_event(
                "WARN",
                "download",
                "获取下载响应头失败",
                format!("{request_info}, {:?}", error.without_url()),
                elapsed,
            );
            Err(message.to_string().into())
        }
        Err(_) => {
            crate::devlog::log_event(
                "WARN",
                "download",
                "等待下载响应头超时",
                request_info,
                elapsed,
            );
            Err("等待下载响应超时。".to_string().into())
        }
    }
}

fn header<'a>(response: &'a Response, name: reqwest::header::HeaderName) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

fn check_bytes(response: &Response, commit: Option<&str>) -> Result<(), ApiError> {
    if header(response, CONTENT_ENCODING).is_some_and(|encoding| encoding != "identity") {
        return Err("服务器响应编码与原始文件不符。".to_string().into());
    }
    if let Some(commit) = commit {
        if header(
            response,
            reqwest::header::HeaderName::from_static("x-mtgit-source-commit"),
        ) != Some(commit)
        {
            return Err("服务器文件与指定提交不一致，请刷新项目后重试。"
                .to_string()
                .into());
        }
    }
    Ok(())
}

pub(crate) async fn probe_file(
    url: &Url,
    token: Option<&str>,
) -> Result<Option<DownloadFile>, ApiError> {
    for attempt in 0..2 {
        let response = match connect(url, reqwest::Method::HEAD, token, None, attempt).await {
            Ok(response) => response,
            Err(_) if attempt == 0 => continue,
            Err(error) => return Err(error),
        };
        if matches!(response.status().as_u16(), 405 | 501) {
            return Ok(None);
        }
        if !response.status().is_success() {
            if attempt == 0 && is_transient(response.status().as_u16()) {
                continue;
            }
            return Err(http_failure(response.status()));
        }
        let size = header(&response, CONTENT_LENGTH).and_then(|size| size.parse().ok());
        let etag =
            header(&response, ETAG).filter(|value| value.starts_with('"') && value.ends_with('"'));
        return Ok(match (size, etag) {
            (Some(size), Some(etag)) if header(&response, ACCEPT_RANGES) == Some("bytes") => {
                Some(DownloadFile {
                    url: url.clone(),
                    size,
                    etag: etag.to_owned(),
                    commit: header(
                        &response,
                        reqwest::header::HeaderName::from_static("x-mtgit-source-commit"),
                    )
                    .map(str::to_owned),
                })
            }
            _ => None,
        });
    }
    unreachable!()
}

struct Report {
    progress: Progress,
    parts: u64,
    size: u64,
    received: Mutex<(u64, Instant)>,
}

impl Report {
    fn add(&self, bytes: u64) {
        if let Ok(mut data) = self.received.lock() {
            data.0 += bytes;
            if data.0 == self.size || data.1.elapsed() >= Duration::from_millis(200) {
                (self.progress)(data.0, self.size, self.parts);
                data.1 = Instant::now();
            }
        }
    }
}

struct Segment {
    start: u64,
    end: u64,
    next: AtomicU64,
}

pub(crate) struct RangeDownload {
    file: DownloadFile,
    staging: tempfile::NamedTempFile,
    segments: Vec<Arc<Segment>>,
    serial: bool,
}

impl RangeDownload {
    pub(crate) fn new(file: &DownloadFile, directory: &Path) -> Result<Self, ApiError> {
        let count = file.size.div_ceil(MIN_PART_SIZE).min(MAX_CONNECTIONS);
        let stride = file.size.div_ceil(count.max(1));
        let segments = (0..count)
            .map(|index| {
                let start = index * stride;
                let end = start.saturating_add(stride).min(file.size) - 1;
                Arc::new(Segment {
                    start,
                    end,
                    next: AtomicU64::new(start),
                })
            })
            .collect();
        Ok(Self {
            file: file.clone(),
            staging: temporary_download(directory)?,
            segments,
            serial: false,
        })
    }

    pub(crate) fn matches(&self, file: &DownloadFile) -> bool {
        &self.file == file
    }

    pub(crate) fn into_file(self) -> tempfile::NamedTempFile {
        self.staging
    }

    pub(crate) fn received(&self) -> u64 {
        self.segments
            .iter()
            .map(|segment| segment.next.load(Ordering::Relaxed) - segment.start)
            .sum()
    }

    pub(crate) async fn resume(
        &mut self,
        token: Option<&str>,
        progress: Progress,
    ) -> Result<(), TransferError> {
        if self.segments.is_empty() {
            return Err(TransferError::RangeUnavailable);
        }
        let size = self.file.size;
        let output = tokio::fs::OpenOptions::new()
            .write(true)
            .open(self.staging.path())
            .await
            .map_err(|error| ApiError::from(error.to_string()))?;
        output
            .set_len(size)
            .await
            .map_err(|error| ApiError::from(format!("无法分配本地磁盘空间：{error}")))?;
        drop(output);

        let result = self.receive_pending(token, progress.clone()).await;
        if matches!(result, Err(TransferError::Interrupted(_)))
            && !self.serial
            && self.segments.len() > 1
            && self.received() > 0
        {
            self.serial = true;
            crate::devlog::log_event(
                "INFO",
                "download",
                "并行下载中断，切换单连接续传",
                format!("received={}, total={size}", self.received()),
                None,
            );
            return self.receive_pending(token, progress).await;
        }
        result
    }

    async fn receive_pending(
        &self,
        token: Option<&str>,
        progress: Progress,
    ) -> Result<(), TransferError> {
        let received = self.received();
        let pending: Vec<_> = self
            .segments
            .iter()
            .filter(|segment| segment.next.load(Ordering::Relaxed) <= segment.end)
            .collect();
        let parts = if self.serial {
            1
        } else {
            pending.len().max(1) as u64
        };
        let size = self.file.size;
        progress(received, size, parts);
        let report = Arc::new(Report {
            progress,
            parts,
            size,
            received: Mutex::new((received, Instant::now())),
        });
        let max_failures = if parts > 1 {
            MAX_PARALLEL_FAILURES
        } else {
            MAX_CONSECUTIVE_FAILURES
        };
        let download = |segment: &Arc<Segment>| {
            download_segment(
                self.file.clone(),
                self.staging.path().to_owned(),
                token.map(str::to_owned),
                segment.clone(),
                report.clone(),
                max_failures,
            )
        };
        if parts == 1 {
            for segment in pending {
                download(segment).await?;
            }
            return Ok(());
        }
        let mut tasks = JoinSet::new();
        for segment in pending {
            tasks.spawn(download(segment));
        }

        let mut interrupted = None;
        while let Some(result) = tasks.join_next().await {
            match result.unwrap_or_else(|error| Err(ApiError::from(error.to_string()).into())) {
                Ok(()) => {}
                Err(TransferError::Interrupted(error)) => {
                    interrupted.get_or_insert(error);
                }
                Err(error) => {
                    tasks.shutdown().await;
                    return Err(error);
                }
            }
        }
        interrupted.map_or(Ok(()), |error| Err(TransferError::Interrupted(error)))
    }
}

async fn download_segment(
    file: DownloadFile,
    path: PathBuf,
    token: Option<String>,
    segment: Arc<Segment>,
    report: Arc<Report>,
    max_failures: usize,
) -> Result<(), TransferError> {
    let mut offset = segment.next.load(Ordering::Relaxed);
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .map_err(|error| ApiError::from(format!("打开临时下载文件失败：{error}")))?;
    output
        .seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|error| ApiError::from(error.to_string()))?;
    let mut output = BufWriter::with_capacity(DISK_BUFFER_BYTES, output);
    let mut retries_without_progress = 0;
    let mut last_progress = offset;
    let mut attempt = 0;
    loop {
        let started_at = offset;
        let result = receive_segment(
            &file,
            token.as_deref(),
            &mut output,
            &mut offset,
            segment.end,
            attempt,
            &report,
        )
        .await;
        if offset > started_at {
            output
                .flush()
                .await
                .map_err(|error| ApiError::from(error.to_string()))?;
            segment.next.store(offset, Ordering::Relaxed);
        }
        let error = match result {
            Err(TransferError::Interrupted(error)) => error,
            result => return result,
        };
        crate::devlog::log_event(
            "WARN",
            "download",
            "分段下载中断",
            format!(
                "attempt={}, range={started_at}-{}, next={offset}, {}",
                attempt + 1,
                segment.end,
                error.message
            ),
            None,
        );
        if offset - last_progress >= RETRY_PROGRESS_BYTES {
            last_progress = offset;
            retries_without_progress = 0;
        } else {
            retries_without_progress += 1;
            if retries_without_progress == max_failures {
                return Err(TransferError::Interrupted(error));
            }
        }
        tokio::time::sleep(Duration::from_millis(
            250 * retries_without_progress.max(1) as u64,
        ))
        .await;
        attempt += 1;
    }
}

async fn receive_segment(
    file: &DownloadFile,
    token: Option<&str>,
    output: &mut BufWriter<tokio::fs::File>,
    offset: &mut u64,
    end: u64,
    attempt: usize,
    report: &Report,
) -> Result<(), TransferError> {
    let mut response = connect(
        &file.url,
        reqwest::Method::GET,
        token,
        Some((*offset, end, &file.etag)),
        attempt,
    )
    .await
    .map_err(TransferError::Interrupted)?;
    let status = response.status();
    if !status.is_success() {
        let error = http_failure(status);
        return Err(if is_transient(error.status) {
            TransferError::Interrupted(error)
        } else {
            error.into()
        });
    }
    if status == StatusCode::OK && header(&response, ETAG).is_none_or(|etag| etag == file.etag) {
        return Err(TransferError::RangeUnavailable);
    }
    let expected_range = format!("bytes {offset}-{end}/{}", file.size);
    if status != StatusCode::PARTIAL_CONTENT
        || header(&response, ETAG) != Some(file.etag.as_str())
        || header(&response, CONTENT_RANGE) != Some(expected_range.as_str())
        || response
            .content_length()
            .is_some_and(|length| length != end - *offset + 1)
    {
        return Err(
            ApiError::from("分段响应与文件版本不符，请重新获取下载文件。".to_string()).into(),
        );
    }
    check_bytes(&response, file.commit.as_deref())?;
    while *offset <= end {
        let chunk = match tokio::time::timeout(BODY_IDLE, response.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            failure => {
                let detail = match failure {
                    Ok(Err(error)) => format!("{:?}", error.without_url()),
                    Ok(Ok(None)) => "响应提前结束".into(),
                    Err(_) => "响应体停止传输".into(),
                    Ok(Ok(Some(_))) => unreachable!(),
                };
                crate::devlog::log_event(
                    "WARN",
                    "download",
                    "读取分段响应失败",
                    format!(
                        "protocol={:?}, next={offset}, {}, {detail}",
                        response.version(),
                        response_trace(&response)
                    ),
                    None,
                );
                return Err(TransferError::Interrupted(
                    "分段传输中断，请重试下载。".to_string().into(),
                ));
            }
        };
        let bytes = chunk.len() as u64;
        if bytes > end - *offset + 1 {
            return Err(ApiError::from("分段长度超过服务器声明的大小。".to_string()).into());
        }
        output
            .write_all(&chunk)
            .await
            .map_err(|error| ApiError::from(format!("写入本地磁盘失败：{error}")))?;
        *offset += bytes;
        report.add(bytes);
    }
    Ok(())
}

async fn download_whole(
    url: &Url,
    token: Option<&str>,
    dest: &Path,
    expected: Option<&DownloadFile>,
    progress: Progress,
) -> Result<(), ApiError> {
    let mut last_error = ApiError::from("下载未完成，请重试。".to_string());
    for attempt in 0..2 {
        let mut response = match connect(url, reqwest::Method::GET, token, None, attempt).await {
            Ok(response) => response,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        if response.status() != StatusCode::OK {
            let error = http_failure(response.status());
            if is_transient(error.status) {
                last_error = error;
                continue;
            }
            return Err(error);
        }
        check_bytes(&response, expected.and_then(|file| file.commit.as_deref()))?;
        let declared = response.content_length();
        if let Some(file) = expected {
            if header(&response, ETAG) != Some(file.etag.as_str())
                || declared.is_some_and(|length| length != file.size)
            {
                return Err("文件版本或大小发生变化，请重新获取下载文件。"
                    .to_string()
                    .into());
            }
        }
        let size = expected.map(|f| f.size).or(declared);
        let output = tokio::fs::File::create(dest).await.map_err(|e| e.to_string())?;
        let mut output = BufWriter::with_capacity(DISK_BUFFER_BYTES, output);
        let mut received = 0;
        let mut last_progress = Instant::now();
        progress(received, size.unwrap_or(0), 1);
        loop {
            if size == Some(received) {
                output.flush().await.map_err(|e| e.to_string())?;
                progress(received, received, 1);
                return Ok(());
            }
            match tokio::time::timeout(BODY_IDLE, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    received += chunk.len() as u64;
                    if size.is_some_and(|total| received > total) {
                        return Err("下载超出服务器声明的文件大小。".to_string().into());
                    }
                    output.write_all(&chunk).await.map_err(|e| e.to_string())?;
                    if last_progress.elapsed() >= Duration::from_millis(200) {
                        progress(received, size.unwrap_or(0), 1);
                        last_progress = Instant::now();
                    }
                }
                Ok(Ok(None)) if size.is_none_or(|total| total == received) => {
                    output.flush().await.map_err(|e| e.to_string())?;
                    progress(received, size.unwrap_or(received), 1);
                    return Ok(());
                }
                failure => {
                    let detail = match failure {
                        Ok(Err(error)) => format!("{:?}", error.without_url()),
                        Ok(Ok(None)) => "响应提前结束".into(),
                        Err(_) => "响应体停止传输".into(),
                        Ok(Ok(Some(_))) => unreachable!(),
                    };
                    crate::devlog::log_event(
                        "WARN",
                        "download",
                        "读取完整文件响应失败",
                        format!(
                            "protocol={:?}, received={received}, expected={size:?}, {}, {detail}",
                            response.version(),
                            response_trace(&response)
                        ),
                        None,
                    );
                    last_error = ApiError::from("下载传输中断，请重试。".to_string());
                    break;
                }
            }
        }
        output.flush().await.map_err(|e| e.to_string())?;
    }
    Err(last_error)
}

fn temporary_download(directory: &Path) -> Result<tempfile::NamedTempFile, ApiError> {
    tempfile::Builder::new()
        .prefix(".mtgit-download-")
        .tempfile_in(directory)
        .map_err(|e| ApiError::from(format!("无法创建临时下载文件：{e}")))
}

pub(crate) async fn download_to_temp(
    url: &Url,
    known_file: Option<&DownloadFile>,
    token: Option<&str>,
    directory: &Path,
    progress: Progress,
    checkpoint: &mut Option<RangeDownload>,
) -> Result<tempfile::NamedTempFile, ApiError> {
    if let Some(file) = known_file {
        let mut transfer = match checkpoint.take().filter(|transfer| transfer.matches(file)) {
            Some(transfer) => transfer,
            None => RangeDownload::new(file, directory)?,
        };
        match transfer.resume(token, progress.clone()).await {
            Ok(()) => return Ok(transfer.into_file()),
            Err(TransferError::Interrupted(error)) => {
                if transfer.received() > 0 {
                    *checkpoint = Some(transfer);
                    return Err(error);
                }
                crate::devlog::log_event(
                    "INFO",
                    "download",
                    "分段未收到文件内容，切换单连接完整下载",
                    error.message,
                    None,
                );
            }
            Err(TransferError::RangeUnavailable) => {}
            Err(error) => return Err(error.into()),
        }
    }
    // Use a fresh path for a full download, as canceled async writes may still be finishing.
    let staging = temporary_download(directory)?;
    download_whole(url, token, staging.path(), known_file, progress).await?;
    Ok(staging)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    fn incoming(listener: &TcpListener) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match listener.accept() {
                Ok((stream, _)) => return stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("missing concurrent range request: {error}"),
            }
        }
    }

    fn request_range(stream: &mut TcpStream) -> Option<(usize, usize)> {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut result = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some(range) = line.trim().strip_prefix("range: bytes=") {
                let (start, end) = range.split_once('-').unwrap();
                result = Some((start.parse().unwrap(), end.parse().unwrap()));
            }
        }
        result
    }

    fn read_range(stream: &mut TcpStream) -> (usize, usize) {
        request_range(stream).expect("expected a Range header")
    }

    fn send_range(stream: &mut TcpStream, data: &[u8], start: usize, end: usize, stop: usize) {
        write!(
            stream,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: \"fixture\"\r\nConnection: close\r\n\r\n",
            data.len(), end - start + 1,
        ).unwrap();
        stream.write_all(&data[start..stop]).unwrap();
    }

    #[test]
    fn four_ranges_share_no_connection_and_resume_only_the_interrupted_part() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!(
            "http://{}/fixture",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let data = Arc::new(
            (0..1024 * 1024)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>(),
        );
        let fixture = data.clone();
        let server = std::thread::spawn(move || {
            let mut parts = (0..4)
                .map(|_| {
                    let mut connection = incoming(&listener);
                    let (start, end) = read_range(&mut connection);
                    (start, end, connection)
                })
                .collect::<Vec<_>>();
            parts.sort_by_key(|part| part.0);
            for (index, (start, end, mut connection)) in parts.into_iter().enumerate() {
                assert_eq!(start, index * MIN_PART_SIZE as usize);
                assert_eq!(end, start + MIN_PART_SIZE as usize - 1);
                if index == 0 {
                    send_range(&mut connection, &fixture, start, end, 65_536);
                    std::thread::sleep(Duration::from_millis(160));
                } else {
                    send_range(&mut connection, &fixture, start, end, end + 1);
                }
            }
            let mut resumed = incoming(&listener);
            let (start, end) = read_range(&mut resumed);
            assert_eq!((start, end), (65_536, MIN_PART_SIZE as usize - 1));
            send_range(&mut resumed, &fixture, start, end, end + 1);
        });
        let file = DownloadFile {
            url,
            size: data.len() as u64,
            etag: "\"fixture\"".into(),
            commit: None,
        };
        let mut download = RangeDownload::new(&file, &std::env::temp_dir()).unwrap();
        tauri::async_runtime::block_on(download.resume(None, Arc::new(|_, _, _| {}))).unwrap();
        server.join().unwrap();
        assert_eq!(std::fs::read(download.into_file().path()).unwrap(), *data);
    }

    #[test]
    fn exhausted_parallel_ranges_resume_serially_without_repeating_downloaded_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!(
            "http://{}/fixture",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let stride = MIN_PART_SIZE as usize;
        let partial = 8 * 1024;
        let data = Arc::new((0..4 * stride).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let fixture = data.clone();
        let server = std::thread::spawn(move || {
            let unavailable = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let parts = (0..4)
                .map(|_| {
                    let mut stream = incoming(&listener);
                    (read_range(&mut stream), stream)
                })
                .collect::<Vec<_>>();
            for ((start, end), mut stream) in parts {
                match start {
                    0 => send_range(&mut stream, &fixture, start, end, end + 1),
                    start if start == stride => {
                        send_range(&mut stream, &fixture, start, end, start + partial)
                    }
                    _ => stream.write_all(unavailable).unwrap(),
                }
            }
            let missing = [
                (stride + partial, 2 * stride - 1),
                (2 * stride, 3 * stride - 1),
                (3 * stride, 4 * stride - 1),
            ];
            for _ in 1..MAX_PARALLEL_FAILURES {
                let mut retried = Vec::new();
                for _ in missing {
                    let mut stream = incoming(&listener);
                    retried.push(read_range(&mut stream));
                    stream.write_all(unavailable).unwrap();
                }
                retried.sort_unstable();
                assert_eq!(retried, missing);
            }
            for range in missing {
                let mut stream = incoming(&listener);
                assert_eq!(read_range(&mut stream), range);
                send_range(&mut stream, &fixture, range.0, range.1, range.1 + 1);
            }
        });
        let file = DownloadFile {
            url,
            size: data.len() as u64,
            etag: "\"fixture\"".into(),
            commit: None,
        };
        let scratch = tempfile::tempdir().unwrap();
        let mut checkpoint = None;
        let complete = tauri::async_runtime::block_on(download_to_temp(
            &file.url,
            Some(&file),
            None,
            scratch.path(),
            Arc::new(|_, _, _| {}),
            &mut checkpoint,
        ));
        server.join().unwrap();
        assert!(checkpoint.is_none());
        assert_eq!(std::fs::read(complete.unwrap().path()).unwrap(), *data);
    }

    #[test]
    fn a_prepared_file_with_no_range_progress_checks_the_commit_on_full_download() {
        let data = Arc::new(vec![0x5a; 2 * MIN_PART_SIZE as usize]);
        let commit = "0123456789abcdef0123456789abcdef01234567";
        for served_commit in [commit, "1123456789abcdef0123456789abcdef01234567"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = Url::parse(&format!(
                "http://{}/fixture",
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let fixture = data.clone();
            let server = std::thread::spawn(move || {
                for _ in 0..2 * MAX_PARALLEL_FAILURES {
                    let mut stream = incoming(&listener);
                    read_range(&mut stream);
                    stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
                let mut stream = incoming(&listener);
                assert!(request_range(&mut stream).is_none());
                write!(stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"fixture\"\r\nX-MTGIT-Source-Commit: {served_commit}\r\nConnection: close\r\n\r\n",
                    fixture.len(),
                ).unwrap();
                if served_commit == commit {
                    stream.write_all(&fixture).unwrap();
                }
            });
            let file = DownloadFile {
                url,
                size: data.len() as u64,
                etag: "\"fixture\"".into(),
                commit: Some(commit.into()),
            };
            let scratch = tempfile::tempdir().unwrap();
            let mut checkpoint = None;
            let complete = tauri::async_runtime::block_on(download_to_temp(
                &file.url,
                Some(&file),
                None,
                scratch.path(),
                Arc::new(|_, _, _| {}),
                &mut checkpoint,
            ));
            server.join().unwrap();
            assert!(checkpoint.is_none());
            if served_commit == commit {
                assert_eq!(std::fs::read(complete.unwrap().path()).unwrap(), *data);
            } else {
                assert!(complete.unwrap_err().message.contains("与指定提交不一致"));
            }
        }
    }

    #[test]
    fn retries_while_a_segment_advances_and_keeps_the_offset_for_a_new_download_attempt() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!(
            "http://{}/fixture",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let data: Arc<Vec<u8>> = Arc::new((0..MIN_PART_SIZE).map(|i| (i % 251) as u8).collect());
        let end = data.len() - 1;
        let block = RETRY_PROGRESS_BYTES as usize;
        let checkpoint_at = 5 * block;
        let fixture = data.clone();
        let server = std::thread::spawn(move || {
            for index in 0..5 {
                let mut stream = incoming(&listener);
                assert_eq!(read_range(&mut stream), (index * block, end));
                send_range(
                    &mut stream,
                    &fixture,
                    index * block,
                    end,
                    (index + 1) * block,
                );
            }
            for _ in 0..MAX_CONSECUTIVE_FAILURES {
                let mut stream = incoming(&listener);
                assert_eq!(read_range(&mut stream), (checkpoint_at, end));
                stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
            let mut stream = incoming(&listener);
            assert_eq!(read_range(&mut stream), (checkpoint_at, end));
            send_range(&mut stream, &fixture, checkpoint_at, end, end + 1);
        });
        let file = DownloadFile {
            url,
            size: data.len() as u64,
            etag: "\"fixture\"".into(),
            commit: None,
        };
        let scratch = tempfile::tempdir().unwrap();
        let mut checkpoint = None;
        let progress: Progress = Arc::new(|_, _, _| {});
        let first = tauri::async_runtime::block_on(download_to_temp(
            &file.url,
            Some(&file),
            None,
            scratch.path(),
            progress.clone(),
            &mut checkpoint,
        ));
        assert!(first.is_err());
        assert_eq!(
            checkpoint.as_ref().unwrap().received(),
            checkpoint_at as u64
        );
        let complete = tauri::async_runtime::block_on(download_to_temp(
            &file.url,
            Some(&file),
            None,
            scratch.path(),
            progress,
            &mut checkpoint,
        ))
        .unwrap();
        server.join().unwrap();
        assert!(checkpoint.is_none());
        assert_eq!(std::fs::read(complete.path()).unwrap(), *data);
    }
}
