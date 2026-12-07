# yexi 个人反重力工具箱（YexiAntigravityToolbox）

适用于 Windows x64 的 Antigravity App 离线静态工具箱。基于 Rust（Edition 2024 + `oxc_parser`）编写，单文件原生 `.exe`，零运行时依赖，无后台常驻进程，支持自动检测安装、原版备份与一键逐字节恢复。

## 内置功能

1. **简体中文汉化**：基于 JS AST 精确改写桌面壳（`resources/app.asar`）与前端 Web UI（通过 `language_server.exe` 原生 `--web_bundle_path` 覆写），回写前自动复验语法，不触碰代码、终端、模型名称与用户内容。
2. **图片无损粘贴**：
   - **前端 AST 直通**：取消聊天框粘贴/上传的 `1024px / 1 MiB` Canvas 降采样与转码，PNG / JPEG / WebP / GIF 原字节直通（保留 SVG 转 PNG 与 `320px` 缩略图）。
   - **后端 32 字节配置补丁**：原地修改 `language_server.exe` 中的 `DefaultCompressConfig`（文件大小严格不变），默认 `MaxBytes = 20 MiB (Base64)`、`MaxSide = 100000 px`、`JPEGQuality = 100`、`TranscodeMinBytes = 0`（禁用 PNG 强转 JPEG），支持 `--probe`（50 MiB 探测预设）及自定义上限。
   - 两个功能共用同一前端覆写目录与 `language_server.exe` 哈希校验，可自由组合或单独开关，互不冲突。

## 下载与使用

从 [Releases](https://github.com/yexi-by/YexiAntigravityToolbox/releases) 下载 `YexiAntigravityToolbox.exe`。

### 双击运行（推荐）

1. 双击运行 `YexiAntigravityToolbox.exe`（若 Antigravity 正在运行，按提示手动退出或输入 `K` 自动关闭）。
2. 默认直接回车即可同时应用**简体中文汉化 + 无损粘贴**，也可按菜单选择仅汉化、仅无损粘贴、自定义无损参数 / 50 MiB 探测、校验或恢复原版。
3. 完成后可按提示直接重启 Antigravity App。

### 命令行用法

```powershell
YexiAntigravityToolbox.exe apply                  # 同时应用汉化 + 无损粘贴（默认 20 MiB）
YexiAntigravityToolbox.exe apply --no-lossless    # 仅应用简体中文汉化
YexiAntigravityToolbox.exe apply --no-zh          # 仅应用无损粘贴
YexiAntigravityToolbox.exe apply --probe          # 探测模式：MaxBytes 设为 50 MiB
YexiAntigravityToolbox.exe apply --max-bytes-mb 18 --max-side 100000
YexiAntigravityToolbox.exe apply --yes --kill --relaunch
YexiAntigravityToolbox.exe restore                # 一键逐字节恢复官方原版
YexiAntigravityToolbox.exe status                 # 查看当前安装与各项补丁状态
YexiAntigravityToolbox.exe verify                 # 校验词库覆盖率、无损位点与回写语法（不改文件）
```

常用参数：`--app-dir <目录>` 指定安装路径，`--dict <文件>` 指定外部词库 JSON，`--dry-run` 仅演练不写入，`--yes` 跳过确认，`--kill` 自动关闭运行中进程，`--relaunch` 完成后重启 App。

## 说明

- 当前适配 **Antigravity App 2.38.0**，官方更新覆盖安装文件后重新运行一次即可，未识别的新文案自动保留英文原文。
- Electron ASAR 完整性 fuse 未开启时默认不修改 `Antigravity.exe`，保留原始数字签名；若开启则自动同步更新哈希（也支持 `--force-exe-hash`）。
- 原始备份保存在 `%LOCALAPPDATA%\YexiAntigravityToolbox\backups`，请保留以便恢复。
- Gemini 模型 inline 整包上限约 `20 MB`；若切换 Claude（Vertex AI）模型，单图仍受上游 `5 MB Base64` 限制。

## 从源码构建

需要 Rust 稳定版工具链（Edition 2024）：

```powershell
cargo test
cargo build --release
```

产物位于 `target/release/YexiAntigravityToolbox.exe`。

[MIT 许可证](LICENSE)
