fn main() {
    let commands = tauri_build::AppManifest::new().commands(&[
        "collaborate",
        "load_cad_preview",
        "load_binary_asset",
        "download_project_file",
        "sync_sw_previews",
        "choose_git_directory",
        "choose_local_files",
        "desktop_git",
        "check_app_update",
        "apply_app_update",
        "get_pending_popup_notifications",
        "open_notification_target",
        "dismiss_notification_popup",
        "consume_notification_nav",
        "test_desktop_notification",
        "get_dev_mode_state",
        "set_dev_mode",
        "get_dev_logs",
        "clear_dev_logs",
        "export_dev_logs",
        "open_dev_log_dir",
        "append_client_dev_log",
        "run_dev_diagnostics",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(commands))
        .expect("生成 MTGit 桌面命令权限失败");
}
