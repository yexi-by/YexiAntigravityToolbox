# AntigravityChinese

适用于 Windows x64 的 Antigravity App 离线简体中文静态汉化工具。单文件原生程序，零运行时依赖，无常驻进程，支持自动检测安装、备份与一键恢复。

## 下载与使用

从 [Releases](https://github.com/yexi-by/AntigravityChinese-OpenSource/releases) 下载 `AntigravityChinese.exe`。

### 双击运行（推荐）

1. 完全退出 Antigravity App（包括系统托盘图标）。
2. 双击运行 `AntigravityChinese.exe`。
3. 按屏幕提示按回车开始汉化，完成后重新启动 App。
4. 如需撤销，退出 App 后再次运行并选择“恢复原版”。

### 命令行用法

```powershell
AntigravityChinese.exe apply              # 应用汉化（已汉化时自动基于原版备份刷新）
AntigravityChinese.exe restore            # 恢复原版文件
AntigravityChinese.exe status             # 查看当前安装与汉化状态
AntigravityChinese.exe verify             # 校验词库占位符与当前版本覆盖率（不改文件）
AntigravityChinese.exe apply --dict custom.json   # 使用外部词库文件
```

常用参数：`--app-dir <目录>` 指定安装路径，`--yes` 跳过确认，`--dry-run` 仅模拟不写入。

## 说明

- 当前适配 **Antigravity App 2.38.0**，官方更新后未识别的新文案自动保留英文原文；官方更新覆盖文件后重新运行一次即可。
- 基于 JS AST 精确修改界面显示文本，回写前自动复验语法，不影响代码、终端、模型名称与用户对话内容。
- 前端资源通过 `language_server.exe` 原生 `--web_bundle_path` 覆写，不修改 `language_server.exe`；桌面壳修改 `resources/app.asar` 并自动同步分块哈希（若启用 Electron 完整性校验 fuse 则同步更新 `Antigravity.exe`）。
- 原始备份保存在 `%LOCALAPPDATA%\AntigravityChinese\backups`，请保留以便恢复。

## 从源码构建

需要 Rust 稳定版工具链（Edition 2024）：

```powershell
cargo test
cargo build --release
```

产物位于 `target/release/AntigravityChinese.exe`。

[MIT 许可证](LICENSE)
