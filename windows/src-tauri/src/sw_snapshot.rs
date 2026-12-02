use crate::collaboration::ApiError;
use crate::desktop_git::{
    git_command, is_internal_metadata, parse_lfs_pointer, run, server_origin,
};
use crate::parallel_download::{download_to_temp, prepare_file, Progress, RangeDownload};
use crate::sw_companion::{companion_rel_path, is_solidworks_assembly};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::ipc::Channel;

static SNAPSHOT_DOWNLOAD: Mutex<Option<RangeDownload>> = Mutex::new(None);

pub(crate) fn snapshot_file(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = root.to_owned();
    for segment in relative.split('/') {
        let name = segment.split('.').next()?.trim_end().to_ascii_uppercase();
        let reserved = matches!(
            name.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|&prefix| {
            name.strip_prefix(prefix).is_some_and(|number| {
                matches!(
                    number,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
        if segment.is_empty()
            || segment.eq_ignore_ascii_case(".git")
            || segment.ends_with(['.', ' '])
            || segment.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
            || segment.chars().any(char::is_control)
            || reserved
        {
            return None;
        }
        path.push(segment);
    }
    Some(path)
}

fn local_git(repo: &Path) -> Result<Command, String> {
    let mut command = git_command(repo)?;
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    Ok(command)
}

struct CommitFile<'a> {
    path: &'a str,
    oid: &'a str,
}

fn local_lfs_objects(repo: &Path) -> Option<PathBuf> {
    let mut command = local_git(repo).ok()?;
    let env = run(command.args(["lfs", "env"]), None, false).ok();
    if let Some(env) = env.as_ref().and_then(|env| std::str::from_utf8(env).ok()) {
        if let Some(path) = env
            .lines()
            .find_map(|line| line.strip_prefix("LocalMediaDir="))
        {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                return Some(path);
            }
        }
    }
    let common = run(
        local_git(repo)
            .ok()?
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"]),
        None,
        false,
    )
    .ok()?;
    let common = std::str::from_utf8(&common)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    Some(Path::new(common).join("lfs").join("objects"))
}

fn copy_lfs_file(source: &Path, dest: &Path, oid: &str, size: u64) -> io::Result<bool> {
    let Ok(metadata) = fs::metadata(source) else {
        return Ok(false);
    };
    if !metadata.is_file() || metadata.len() != size {
        return Ok(false);
    }
    let Ok(input) = File::open(source) else {
        return Ok(false);
    };
    let mut reader = input.take(size);
    let mut output = File::create_new(dest)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if reader.limit() == 0 && digest == oid {
        return Ok(true);
    }
    drop(output);
    fs::remove_file(dest)?;
    Ok(false)
}

fn copy_commit_files(repo: &Path, root: &Path, files: &[CommitFile<'_>]) -> Result<(), String> {
    let mut git = local_git(repo)?
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut requests = git.stdin.take().expect("Git stdin is piped");
    let mut replies = BufReader::new(git.stdout.take().expect("Git stdout is piped"));
    let result = (|| -> Result<(), String> {
        let repo_root = fs::canonicalize(repo).map_err(|error| error.to_string())?;
        let mut lfs_objects = None;
        let mut header = String::new();
        for file in files {
            let dest = snapshot_file(root, file.path)
                .ok_or_else(|| format!("模型路径在 Windows 上无效。{}", file.path))?;
            fs::create_dir_all(dest.parent().ok_or("模型路径无效。")?)
                .map_err(|error| error.to_string())?;
            writeln!(requests, "{}", file.oid).map_err(|error| error.to_string())?;
            header.clear();
            replies
                .read_line(&mut header)
                .map_err(|error| error.to_string())?;
            let mut fields = header.split_whitespace();
            let size = match (fields.next(), fields.next(), fields.next()) {
                (Some(oid), Some("blob"), Some(size)) if oid == file.oid => {
                    size.parse::<u64>().ok()
                }
                _ => None,
            }
            .ok_or_else(|| format!("本地 Git 缺少提交中的文件。{}", file.path))?;
            let mut blob = (&mut replies).take(size);
            if size <= 512 {
                let mut contents = Vec::new();
                blob.read_to_end(&mut contents)
                    .map_err(|error| error.to_string())?;
                if let Some((oid, size)) = parse_lfs_pointer(&contents) {
                    let objects = lfs_objects.get_or_insert_with(|| local_lfs_objects(repo));
                    let local_object = objects
                        .as_ref()
                        .map(|dir| dir.join(&oid[..2]).join(&oid[2..4]).join(&oid));
                    let worktree_file = snapshot_file(repo, file.path)
                        .and_then(|path| fs::canonicalize(path).ok())
                        .filter(|path| path.starts_with(&repo_root));
                    let mut copied = false;
                    for source in local_object.iter().chain(worktree_file.iter()) {
                        if copy_lfs_file(source, &dest, &oid, size)
                            .map_err(|error| error.to_string())?
                        {
                            copied = true;
                            break;
                        }
                    }
                    if !copied {
                        return Err(format!("本地缺少或未完整拉取 Git LFS 文件。{}", file.path));
                    }
                } else {
                    File::create_new(&dest)
                        .and_then(|mut output| output.write_all(&contents))
                        .map_err(|error| error.to_string())?;
                }
            } else {
                let mut output = File::create_new(&dest).map_err(|error| error.to_string())?;
                io::copy(&mut blob, &mut output).map_err(|error| error.to_string())?;
            }
            let mut delimiter = [0];
            if blob.limit() != 0
                || replies.read_exact(&mut delimiter).is_err()
                || delimiter != [b'\n']
            {
                return Err(format!("本地 Git 对象读取不完整。{}", file.path));
            }
        }
        Ok(())
    })();
    drop(requests);
    drop(replies);
    if result.is_err() {
        let _ = git.kill();
    }
    let status = git.wait().map_err(|error| error.to_string())?;
    result?;
    if !status.success() {
        return Err("读取本地 Git 提交内容失败。".into());
    }
    Ok(())
}

fn prepare_local_snapshot(
    bound_path: &str,
    project: u64,
    revision: &str,
    model: &str,
    dependencies: bool,
    root: &Path,
) -> Result<usize, String> {
    let repo = crate::desktop_git::preview_repository(bound_path, project)?;
    let commit_target = format!("{revision}^{{commit}}");
    let commit = run(
        local_git(&repo)?.args(["rev-parse", "--verify", "--end-of-options", &commit_target]),
        None,
        false,
    )
    .map_err(|_| "本地 Git 尚未拉取任务指定的提交。".to_string())?;
    if !String::from_utf8_lossy(&commit)
        .trim()
        .eq_ignore_ascii_case(revision)
    {
        return Err("本地 Git 对象与任务指定的提交不一致。".into());
    }
    let tree = run(
        local_git(&repo)?.args(["ls-tree", "-r", "-z", revision]),
        None,
        false,
    )
    .map_err(|_| "本地 Git 缺少任务提交的文件清单。".to_string())?;
    let companion = (!is_solidworks_assembly(model)).then(|| companion_rel_path(model));
    let mut files = Vec::new();
    let tree = std::str::from_utf8(&tree).map_err(|_| "本地提交包含无法读取的文件名。")?;
    for record in tree.split('\0').filter(|record| !record.is_empty()) {
        let (info, path) = record.split_once('\t').ok_or("本地文件清单格式有误。")?;
        let selected = path == model || companion.as_deref() == Some(path);
        if !(selected || dependencies && !is_internal_metadata(path)) {
            continue;
        }
        let mut fields = info.split_whitespace();
        let (Some("100644" | "100755"), Some("blob"), Some(oid)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        files.push(CommitFile { path, oid });
    }
    if !files.iter().any(|file| file.path == model) {
        return Err("任务指定的模型在本地提交中缺失。".into());
    }
    fs::create_dir(root).map_err(|error| error.to_string())?;
    if let Err(error) = copy_commit_files(&repo, root, &files) {
        let _ = fs::remove_dir_all(root);
        return Err(error);
    }
    Ok(files.len())
}

pub(crate) struct SwSnapshot<'a> {
    pub project: u64,
    pub revision: &'a str,
    pub job_id: u64,
    pub model: &'a str,
    pub local_repo: Option<&'a str>,
}

impl SwSnapshot<'_> {
    pub(crate) async fn materialize(
        &self,
        client: &reqwest::Client,
        account: &str,
        dependencies: bool,
        scratch: &Path,
        progress: &Channel<String>,
    ) -> Result<PathBuf, ApiError> {
        let mode = if dependencies {
            "dependencies"
        } else {
            "model"
        };
        let local = scratch.join(format!("{mode}-local"));
        let project = self.project;
        let started = Instant::now();
        let local_result = if let Some(repo) = self.local_repo {
            let _ = progress.send(format!(
                "正在从本地 Git 读取提交 {} 中的模型…",
                &self.revision[..8]
            ));
            let repo = repo.to_owned();
            let revision = self.revision.to_owned();
            let model = self.model.to_owned();
            let root = local.clone();
            tauri::async_runtime::spawn_blocking(move || {
                prepare_local_snapshot(&repo, project, &revision, &model, dependencies, &root)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result)
        } else {
            Err("当前项目尚未绑定本地 Git 仓库。".into())
        };
        match local_result {
            Ok(files) => {
                crate::devlog::log_event(
                    "INFO",
                    "sw_preview",
                    format!("项目 #{project} 已复用本地 Git 模型"),
                    format!("commit={}, files={files}", &self.revision[..8]),
                    Some(started.elapsed().as_millis() as u64),
                );
                Ok(local)
            }
            Err(reason) => {
                crate::devlog::log_event(
                    "INFO",
                    "sw_preview",
                    format!("项目 #{project} 使用云端模型包"),
                    reason,
                    None,
                );
                let cloud = scratch.join(format!("{mode}-cloud"));
                download_snapshot(client, account, self, dependencies, &cloud, progress).await?;
                Ok(cloud)
            }
        }
    }
}

fn unpack_snapshot(zip_path: &Path, root: &Path) -> Result<(), String> {
    let input = File::open(zip_path).map_err(|err| err.to_string())?;
    let mut archive =
        zip::ZipArchive::new(input).map_err(|err| format!("模型压缩包读取失败：{err}"))?;
    fs::create_dir(root).map_err(|err| err.to_string())?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|err| err.to_string())?;
        if !entry.is_file() || entry.enclosed_name().is_none() {
            return Err("模型压缩包包含无效的文件条目。".into());
        }
        let path = snapshot_file(root, entry.name())
            .ok_or_else(|| format!("模型路径在 Windows 上无效：{}", entry.name()))?;
        fs::create_dir_all(path.parent().ok_or("模型路径无效。")?)
            .map_err(|err| err.to_string())?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| format!("无法保存模型文件 {}：{err}", entry.name()))?;
        io::copy(&mut entry, &mut output).map_err(|err| format!("解压模型文件失败：{err}"))?;
    }
    Ok(())
}

async fn download_snapshot(
    client: &reqwest::Client,
    account: &str,
    snapshot: &SwSnapshot<'_>,
    dependencies: bool,
    root: &Path,
    progress: &Channel<String>,
) -> Result<(), ApiError> {
    let project = snapshot.project;
    let revision = snapshot.revision;
    let url = reqwest::Url::parse(&format!(
        "{}/api/projects/{project}/sld-snapshot/prepare",
        server_origin()
    ))
    .map_err(|_| "模型下载地址无效。".to_string())?;
    let label = if dependencies {
        "模型与依赖"
    } else {
        "待转换模型"
    };
    let started = Instant::now();
    let _ = progress.send(format!("正在准备{label} · 提交 {}", &revision[..8]));
    let prepared = prepare_file(
        client,
        url,
        account,
        &serde_json::json!({
            "commitSha": revision,
            "jobIds": snapshot.job_id.to_string(),
            "dependencies": if dependencies { "1" } else { "0" },
            "includeCompanions": if is_solidworks_assembly(snapshot.model) { "0" } else { "1" },
        }),
        |done, total| {
            if total > 0 {
                let _ = progress.send(format!("服务器正在打包{label} {done}/{total}…"));
            }
        },
    )
    .await
    .map_err(|error| ApiError {
        status: error.status,
        message: format!("准备{label}失败。{}", error.message),
    })?;
    if prepared.file.commit.as_deref() != Some(revision) {
        return Err("准备好的模型包与指定提交不一致，请刷新项目后重试。"
            .to_string()
            .into());
    }
    let channel = progress.clone();
    let report: Progress = Arc::new(move |received, total, lanes| {
        let _ = channel.send(format!(
            "{lanes} 路下载{label} · {:.2} / {:.2} MB",
            received as f64 / 1e6,
            total as f64 / 1e6
        ));
    });
    let mut checkpoint = SNAPSHOT_DOWNLOAD
        .lock()
        .ok()
        .and_then(|mut saved| saved.take());
    let result = download_to_temp(
        &prepared.file.url,
        Some(&prepared.file),
        Some(account),
        &std::env::temp_dir(),
        report,
        &mut checkpoint,
    )
    .await;
    let received = checkpoint.as_ref().map_or(0, RangeDownload::received);
    if let Ok(mut saved) = SNAPSHOT_DOWNLOAD.lock() {
        *saved = checkpoint;
    }
    let zip_file = result.map_err(|mut error| {
        error.message = format!("下载{label}失败。{}", error.message);
        crate::devlog::log_event(
            "WARN",
            "sw_preview",
            format!("项目 #{project} 下载{label}失败"),
            format!(
                "commit={}, received={received}, total={}, {}",
                &revision[..8],
                prepared.file.size,
                error.message
            ),
            Some(started.elapsed().as_millis() as u64),
        );
        if received > 0 {
            error
                .message
                .push_str(" 再次生成同一模型的预览时可继续下载。");
        }
        error
    })?;
    crate::devlog::log_event(
        "INFO",
        "sw_preview",
        format!("项目 #{project} 下载{label}完成"),
        format!("commit={}, bytes={}", &revision[..8], prepared.file.size),
        Some(started.elapsed().as_millis() as u64),
    );
    let _ = progress.send(format!(
        "已接收 {:.2} MB，正在解包{label}…",
        prepared.file.size as f64 / 1e6
    ));
    let tree = root.to_owned();
    tauri::async_runtime::spawn_blocking(move || unpack_snapshot(zip_file.path(), &tree))
        .await
        .map_err(|error| error.to_string())??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_revision_paths_from_a_stored_snapshot() {
        let scratch = tempfile::tempdir().unwrap();
        let zip_path = scratch.path().join("snapshot.zip");
        let mut zip = zip::ZipWriter::new(File::create(&zip_path).unwrap());
        let path = "装配件/零件 A.SLDPRT";
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"fixture part").unwrap();
        zip.finish().unwrap();
        let root = scratch.path().join("snapshot");
        unpack_snapshot(&zip_path, &root).unwrap();
        assert_eq!(fs::read(root.join(path)).unwrap(), b"fixture part");
        for invalid in [
            "../part",
            "a/../part",
            "C:/part",
            ".git/config",
            "a\\part",
            "a/CON.txt",
            "a/trailing.",
        ] {
            assert!(snapshot_file(&root, invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn local_snapshot_reuses_commit_and_verified_lfs_without_editing_the_worktree() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let project = 71;
        let git = |args: &[&str]| {
            let result = run(local_git(&repo).unwrap().args(args), None, false).unwrap();
            String::from_utf8(result).unwrap().trim_end().to_owned()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Preview fixture"]);
        git(&["config", "user.email", "fixture@example.test"]);
        git(&[
            "remote",
            "add",
            "origin",
            &format!("{}/api/git/{project}.git", server_origin()),
        ]);
        let model = "models/整机.SLDASM";
        let part = "models/轴.SLDPRT";
        let assembly_step = companion_rel_path(model);
        let part_step = companion_rel_path(part);
        let assembly = vec![b'A'; 1024];
        let lfs = b"committed part geometry";
        let oid: String = Sha256::digest(lfs)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
            lfs.len()
        );
        fs::create_dir(repo.join("models")).unwrap();
        fs::create_dir_all(repo.join(&assembly_step).parent().unwrap()).unwrap();
        fs::write(repo.join(model), &assembly).unwrap();
        fs::write(repo.join(part), pointer).unwrap();
        fs::write(repo.join(&assembly_step), b"older assembly STEP").unwrap();
        fs::write(repo.join(&part_step), b"committed part STEP").unwrap();
        git(&["add", "--all"]);
        git(&["commit", "--no-gpg-sign", "-m", "source commit"]);
        let revision = git(&["rev-parse", "HEAD"]);

        // The running workstation may be on another commit with uncommitted model edits.
        fs::write(repo.join(model), b"new HEAD assembly").unwrap();
        git(&["add", "--", model]);
        git(&["commit", "--no-gpg-sign", "-m", "newer commit"]);
        let head = git(&["rev-parse", "HEAD"]);
        fs::write(repo.join(model), b"local assembly edit").unwrap();
        fs::write(repo.join(part), vec![0; lfs.len()]).unwrap();
        let status = git(&["status", "--porcelain"]);
        let cached = local_lfs_objects(&repo)
            .unwrap()
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid);
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, lfs).unwrap();

        let root = scratch.path().join("assembly");
        let bound = repo.to_str().unwrap();
        assert_eq!(
            prepare_local_snapshot(bound, project, &revision, model, true, &root).unwrap(),
            2
        );
        assert_eq!(fs::read(root.join(model)).unwrap(), assembly);
        assert_eq!(fs::read(root.join(part)).unwrap(), lfs);
        assert!(!root.join(&assembly_step).exists());
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        assert_eq!(git(&["status", "--porcelain"]), status);

        fs::write(&cached, vec![0; lfs.len()]).unwrap();
        let incomplete = scratch.path().join("incomplete");
        let error = prepare_local_snapshot(bound, project, &revision, model, true, &incomplete)
            .unwrap_err();
        assert!(error.contains("Git LFS"));
        assert!(!incomplete.exists());

        fs::write(repo.join(part), lfs).unwrap();
        let part_root = scratch.path().join("part");
        assert_eq!(
            prepare_local_snapshot(bound, project, &revision, part, false, &part_root).unwrap(),
            2
        );
        assert_eq!(fs::read(part_root.join(part)).unwrap(), lfs);
        assert_eq!(
            fs::read(part_root.join(&part_step)).unwrap(),
            b"committed part STEP"
        );
        assert!(!part_root.join(model).exists());
        assert!(
            prepare_local_snapshot(bound, project + 1, &revision, model, true, &incomplete)
                .is_err()
        );
    }
}
