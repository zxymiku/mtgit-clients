use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

#[cfg(target_os = "windows")]
static SW_AUTOMATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone, Debug)]
pub struct ExportBatchItem {
    pub src_abs: PathBuf,
    pub dst_abs: PathBuf,
    pub rel_companion: String,
    pub snapshot_root: Option<PathBuf>,
    pub selected_files_only: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CompanionCommitOutcome {
    pub companion_rels_to_include: Vec<String>,
    pub exported_count: usize,
    pub reused_count: usize,
    pub sw_available: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwItemDiagnostic {
    pub rel: String,
    pub ok: bool,
    pub step_bytes: u64,
    pub open_err: i64,
    pub open_warn: i64,
    pub activate_err: i64,
    pub save_err: i64,
    pub save_warn: i64,
    pub stage: String,
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwBatchReport {
    pub exported: Vec<String>,
    pub item_results: Vec<SwItemDiagnostic>,
    pub sw_revision: String,
    pub used_active_instance: bool,
    pub global_error: String,
    pub powershell_stderr: String,
    pub duration_ms: u64,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PsReportPayload {
    #[serde(default)]
    sw_revision: String,
    #[serde(default)]
    used_active_instance: bool,
    #[serde(default)]
    global_error: String,
    #[serde(default)]
    items: Vec<SwItemDiagnostic>,
}

/// Convert any mixed `/` or `\` path into a clean Windows COM path (and strip verbatim `\\?\`).
pub fn normalize_win_com_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(target_os = "windows")]
    {
        let backslash = raw.replace('/', "\\");
        backslash
            .strip_prefix(r"\\?\")
            .unwrap_or(&backslash)
            .to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        raw.into_owned()
    }
}

pub fn is_solidworks_part_or_assembly(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    if norm.starts_with(".__mtgit_companion/") || norm.contains("/.__mtgit_companion/") {
        return false;
    }
    let lower = norm.to_ascii_lowercase();
    lower.ends_with(".sldprt") || lower.ends_with(".sldasm")
}

pub(crate) fn is_solidworks_assembly(path: &str) -> bool {
    Path::new(path).extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sldasm"))
}

pub fn companion_rel_path(rel_path: &str) -> String {
    let clean = rel_path.replace('\\', "/").trim_start_matches('/').to_string();
    format!(".__mtgit_companion/{clean}.step")
}

pub fn detect_solidworks_installed() -> bool {
    if std::env::var_os("MTGIT_MOCK_SW_COMPANION_STEP")
        .is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        use std::sync::OnceLock;
        static DETECTED: OnceLock<bool> = OnceLock::new();
        *DETECTED.get_or_init(|| {
            Command::new("reg")
                .args(["query", r"HKCR\SldWorks.Application", "/ve"])
                .creation_flags(0x08000000)
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Checks the same installed API and COM interface used by the exporter.
pub fn probe_solidworks_com() -> serde_json::Value {
    let installed = detect_solidworks_installed();
    #[cfg(not(target_os = "windows"))]
    {
        serde_json::json!({
            "installed": installed,
            "ok": false,
            "message": "当前非 Windows 系统环境（无法调用本机 SolidWorks COM 组件）。",
        })
    }
    #[cfg(target_os = "windows")]
    {
        let result = SW_AUTOMATION
            .try_lock()
            .map_err(|_| "SolidWorks 正在执行另一项预览任务。".to_string())
            .and_then(|_guard| run_automation(None, std::time::Duration::from_secs(60)));
        match result {
            Ok((payload, stderr)) => serde_json::json!({
                "installed": installed,
                "ok": payload.global_error.is_empty() && !payload.sw_revision.is_empty(),
                "revision": payload.sw_revision,
                "hasActive": payload.used_active_instance,
                "error": payload.global_error,
                "stderr": stderr,
            }),
            Err(error) => serde_json::json!({ "installed": installed, "ok": false, "error": error }),
        }
    }
}

#[cfg(target_os = "windows")]
fn run_automation(
    jobs: Option<&[serde_json::Value]>,
    timeout: std::time::Duration,
) -> Result<(PsReportPayload, String), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let work = tempfile::Builder::new().prefix("mtgit-sw-api-").tempdir().map_err(|e| e.to_string())?;
    let script = work.path().join("export.ps1");
    let source = work.path().join("SolidWorksSession.cs");
    let manifest = work.path().join("jobs.json");
    let result = work.path().join("result.json");
    let stderr = work.path().join("stderr.log");
    // Windows PowerShell 5.1 needs a BOM to read UTF-8 source containing Chinese.
    for (path, content) in [
        (&script, include_bytes!("sw_export.ps1").as_slice()),
        (&source, include_bytes!("sw_automation.cs").as_slice()),
    ] {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(content);
        std::fs::write(path, bytes).map_err(|e| e.to_string())?;
    }
    let mut command = Command::new("powershell.exe");
    command
        .args(["-STA", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(normalize_win_com_path(&script))
        .arg("-SourcePath")
        .arg(normalize_win_com_path(&source))
        .arg("-ResultPath")
        .arg(normalize_win_com_path(&result));
    if let Some(jobs) = jobs {
        let bytes = serde_json::to_vec(jobs).map_err(|e| e.to_string())?;
        std::fs::write(&manifest, bytes).map_err(|e| e.to_string())?;
        command.arg("-ManifestPath").arg(normalize_win_com_path(&manifest));
    } else {
        command.arg("-Probe");
    }
    let mut child = command
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr).map_err(|e| e.to_string())?)
        .creation_flags(0x08000000)
        .spawn()
        .map_err(|e| format!("无法启动 PowerShell 调用 SolidWorks COM：{e}"))?;

    let started = Instant::now();
    let timed_out = loop {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            break false;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break true;
        }
        std::thread::sleep(Duration::from_millis(150));
    };

    let raw_stderr = std::fs::read(&stderr).unwrap_or_default();
    let stderr = String::from_utf8_lossy(&raw_stderr).trim().to_owned();
    if timed_out {
        return Err("等待 SolidWorks COM 操作超时。请处理 SolidWorks 中的弹窗或重新打开 SolidWorks 后重试。".into());
    }
    let payload = std::fs::read_to_string(&result)
        .ok()
        .and_then(|s| serde_json::from_str::<PsReportPayload>(s.trim_start_matches('\u{feff}')).ok())
        .ok_or_else(|| format!("未收到有效的 SolidWorks COM 诊断结果。{stderr}"))?;
    Ok((payload, stderr))
}

fn file_mtime_nanos(path: &Path) -> Option<u128> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

fn has_fresh_sibling_step(cwd: &Path, rel_model: &str, model_mtime: u128) -> bool {
    let norm = rel_model.replace('\\', "/");
    let Some(dot) = norm.rfind('.') else {
        return false;
    };
    let stem = &norm[..dot];
    for ext in ["step", "STEP", "stp", "STP"] {
        let sibling = cwd.join(format!("{stem}.{ext}"));
        if let Ok(meta) = std::fs::metadata(&sibling) {
            if meta.len() > 32 {
                let sib_mtime = file_mtime_nanos(&sibling).unwrap_or(0);
                if sib_mtime >= model_mtime {
                    return true;
                }
            }
        }
    }
    false
}

/// Export multiple `.sldprt`/`.sldasm` models into `.step` companions using one warm SolidWorks COM session,
/// returning detailed per-item COM diagnostics for Developer Mode and caller error reporting.
pub fn export_step_batch_detailed(items: &[ExportBatchItem]) -> Result<SwBatchReport, String> {
    let started = Instant::now();
    let mut report = SwBatchReport::default();
    if items.is_empty() {
        return Ok(report);
    }

    if let Ok(mock_step) = std::env::var("MTGIT_MOCK_SW_COMPANION_STEP") {
        if !mock_step.is_empty() {
            for item in items {
                if !item.src_abs.is_file() {
                    report.item_results.push(SwItemDiagnostic {
                        rel: item.rel_companion.clone(),
                        ok: false,
                        stage: "precheck".into(),
                        error: format!("本地模型文件不存在：{}", item.src_abs.display()),
                        ..SwItemDiagnostic::default()
                    });
                    continue;
                }
                if let Some(parent) = item.dst_abs.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                std::fs::write(&item.dst_abs, mock_step.as_bytes()).map_err(|e| e.to_string())?;
                report.exported.push(item.rel_companion.clone());
                report.item_results.push(SwItemDiagnostic {
                    rel: item.rel_companion.clone(),
                    ok: true,
                    step_bytes: mock_step.len() as u64,
                    stage: "mock".into(),
                    ..SwItemDiagnostic::default()
                });
            }
            report.sw_revision = "mock".into();
            report.duration_ms = started.elapsed().as_millis() as u64;
            return Ok(report);
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        for item in items {
            report.item_results.push(SwItemDiagnostic {
                rel: item.rel_companion.clone(),
                ok: false,
                stage: "unsupported_os".into(),
                error: "仅 Windows 环境可调用 SolidWorks COM 导出 STEP".into(),
                ..SwItemDiagnostic::default()
            });
        }
        report.global_error = "非 Windows 环境不支持 SolidWorks COM".into();
        report.duration_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }

    #[cfg(target_os = "windows")]
    {
        let _guard = SW_AUTOMATION.try_lock().map_err(|_| "SolidWorks 正在执行另一项预览任务。".to_string())?;
        let mut jobs = Vec::with_capacity(items.len());
        for item in items {
            let src = normalize_win_com_path(&item.src_abs);
            if !item.src_abs.is_file() {
                report.item_results.push(SwItemDiagnostic {
                    rel: item.rel_companion.clone(),
                    stage: "precheck".into(),
                    error: format!("磁盘源文件不存在：{src}"),
                    ..SwItemDiagnostic::default()
                });
                continue;
            }
            let doc_type = if src.to_ascii_lowercase().ends_with(".sldasm") { 2 } else { 1 };
            jobs.push(serde_json::json!({
                "rel": item.rel_companion,
                "snapshotRoot": item.snapshot_root.as_deref().map(normalize_win_com_path),
                "selectedFilesOnly": item.selected_files_only,
                "src": src,
                "dst": normalize_win_com_path(&item.dst_abs),
                "docType": doc_type,
            }));
        }
        if !jobs.is_empty() {
            let timeout = std::time::Duration::from_secs(120 + 45 * jobs.len() as u64);
            match run_automation(Some(&jobs), timeout) {
                Ok((payload, stderr)) => {
                    report.sw_revision = payload.sw_revision;
                    report.used_active_instance = payload.used_active_instance;
                    report.global_error = payload.global_error;
                    report.powershell_stderr = stderr;
                    report.exported = payload.items.iter().filter(|item| item.ok)
                        .map(|item| item.rel.clone()).collect();
                    report.item_results.extend(payload.items);
                }
                Err(error) => report.global_error = error,
            }
        }
        report.duration_ms = started.elapsed().as_millis() as u64;
        crate::devlog::log_event(
            if report.exported.is_empty() { "WARN" } else { "INFO" },
            "sw_preview",
            format!("SolidWorks 批量 STEP 导出：请求 {} 个，成功 {} 个", items.len(), report.exported.len()),
            serde_json::to_string(&report).unwrap_or_default(),
            Some(report.duration_ms),
        );
        Ok(report)
    }
}

/// Export multiple `.sldprt`/`.sldasm` models into `.step` companions using one warm SolidWorks COM session.
pub fn export_step_batch(items: &[ExportBatchItem]) -> Result<Vec<String>, String> {
    export_step_batch_detailed(items).map(|r| r.exported)
}

/// Ensures `.sldprt`/`.sldasm` files in a commit have companion `.step` files under `.__mtgit_companion/`.
pub fn prepare_companions_for_commit(
    cwd: &Path,
    candidate_rels: &[String],
    auto_enabled: bool,
) -> CompanionCommitOutcome {
    let mut outcome = CompanionCommitOutcome {
        sw_available: detect_solidworks_installed(),
        ..CompanionCommitOutcome::default()
    };

    let mut to_export = Vec::new();
    for rel in candidate_rels {
        if !is_solidworks_part_or_assembly(rel) {
            continue;
        }
        let src_abs = cwd.join(rel);
        if !src_abs.is_file() {
            continue;
        }
        let src_mtime = file_mtime_nanos(&src_abs).unwrap_or(0);
        if has_fresh_sibling_step(cwd, rel, src_mtime) {
            continue;
        }
        let rel_companion = companion_rel_path(rel);
        let dst_abs = cwd.join(&rel_companion);
        if std::fs::metadata(&dst_abs).is_ok_and(|m| m.len() > 32) {
            let comp_mtime = file_mtime_nanos(&dst_abs).unwrap_or(0);
            if comp_mtime >= src_mtime {
                outcome.reused_count += 1;
                outcome.companion_rels_to_include.push(rel_companion);
                continue;
            }
        }
        if auto_enabled && outcome.sw_available {
            to_export.push(ExportBatchItem {
                src_abs,
                dst_abs,
                rel_companion,
                snapshot_root: None,
                selected_files_only: false,
            });
        }
    }

    if !to_export.is_empty() {
        if let Ok(exported) = export_step_batch(&to_export) {
            outcome.exported_count = exported.len();
            outcome.companion_rels_to_include.extend(exported);
        }
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_batch_export_detailed_and_path_normalization() {
        let p = Path::new("C:\\repo\\swmodels/sub\\part [1].SLDPRT");
        let norm = normalize_win_com_path(p);
        assert!(!norm.starts_with(r"\\?\"));

        let tmp = std::env::temp_dir().join(format!("mtgit-sw-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let src = tmp.join("a.SLDPRT");
        let dst = tmp.join("out.step");
        std::fs::write(&src, b"SOLIDWORKS_DUMMY").unwrap();

        std::env::set_var("MTGIT_MOCK_SW_COMPANION_STEP", "ISO-10303-21;\nEND-ISO-10303-21;\n");
        let report = export_step_batch_detailed(&[ExportBatchItem {
            src_abs: src,
            dst_abs: dst.clone(),
            rel_companion: "a.SLDPRT".into(),
            snapshot_root: None,
            selected_files_only: false,
        }])
        .unwrap();
        std::env::remove_var("MTGIT_MOCK_SW_COMPANION_STEP");

        assert_eq!(report.exported, vec!["a.SLDPRT".to_string()]);
        assert_eq!(report.item_results.len(), 1);
        assert!(report.item_results[0].ok);
        assert!(dst.is_file());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
