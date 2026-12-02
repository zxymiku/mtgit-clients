# MTGit 机械设计协同系统 · 客户端源码仓库

本仓库包含 MTGit 机械设计协同系统的双端客户端源码，并通过 GitHub Actions 自动编译及发布 Release 安装包：

- `windows/`：基于 Tauri v2 + Rust 的 Windows 桌面工作台（支持 Git/LFS 同步、SolidWorks 三维预览与桌面通知）。
- `android/`：基于 Kotlin + 原生 WebView + 前台长连接保活的 Android 移动端客户端。

## 自动构建与发布流程

每当向 `main` 分支推送提交（或手动触发工作流）时，`.github/workflows/build-and-release.yml` 会自动完成：
1. 在 `windows-latest` 上编译 Windows x64 NSIS 安装包（`MTGit-Windows-x64-v<version>-setup.exe`）。
2. 在 `ubuntu-latest` 上编译并签名 Android Release 安装包（`MTGit-Android-v<version>.apk`）。
3. 自动收集自上次发布以来的 Git Commit 提交记录生成更新日志、计算 `SHA256SUMS.txt` 并发布最新 GitHub Release。
