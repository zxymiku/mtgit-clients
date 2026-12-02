#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod collaboration;
mod desktop_git;
mod devlog;
mod notifier;
mod parallel_download;
mod sw_companion;
mod sw_snapshot;
mod updater;

use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager, WindowEvent,
};

fn main() {
    updater::cleanup_old_binary();

    tauri::Builder::default()
        .manage(desktop_git::DesktopState::default())
        .manage(collaboration::Client::default())
        .manage(notifier::NotifierState::default())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            collaboration::collaborate,
            collaboration::load_cad_preview,
            collaboration::load_binary_asset,
            collaboration::download_project_file,
            collaboration::sync_sw_previews,
            desktop_git::desktop_git,
            desktop_git::choose_git_directory,
            desktop_git::choose_local_files,
            updater::check_app_update,
            updater::apply_app_update,
            notifier::get_pending_popup_notifications,
            notifier::open_notification_target,
            notifier::dismiss_notification_popup,
            notifier::consume_notification_nav,
            notifier::test_desktop_notification,
            devlog::get_dev_mode_state,
            devlog::set_dev_mode,
            devlog::get_dev_logs,
            devlog::clear_dev_logs,
            devlog::export_dev_logs,
            devlog::open_dev_log_dir,
            devlog::append_client_dev_log,
            devlog::run_dev_diagnostics,
        ])
        .setup(|app| {
            if let Ok(data_dir) = app.path().app_data_dir() {
                devlog::init(data_dir.clone());
                let saved_tok = {
                    let state = app.state::<desktop_git::DesktopState>();
                    state.init_persistence(data_dir);
                    let tok = state.sessions.lock().ok().and_then(|g| g.account.clone());
                    tok
                };
                if let Some(tok) = saved_tok {
                    notifier::start_or_update_listener(app.handle().clone(), Some(tok));
                }
            }
            let show = MenuItem::with_id(app, "show", "打开 MTGit 工作台", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "彻底退出 MTGit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .tooltip("MTGit 机械设计桌面工作台")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("git") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "git" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    if window.hide().is_ok() {
                        api.prevent_close();
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("启动 MTGit 桌面端失败");
}
