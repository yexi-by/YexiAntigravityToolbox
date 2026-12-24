# yexi 个人反重力工具箱（YexiAntigravityToolbox）

适用于 **Windows x64** 版 **Antigravity App**（当前适配 **2.43.1**）的离线静态工具箱，集成**简体中文汉化**、**图片无损粘贴**与**验证码 / 反机器人规则放开**。

基于 Rust（Edition 2024 + `oxc_parser`）编写，单文件原生 `.exe`（约 2.7 MB），零运行时依赖、无联网行为、无后台常驻进程，支持自动检测安装目录、原版备份与一键逐字节恢复。

## 目录

- [功能简介](#功能简介)
- [环境要求](#环境要求)
- [新手零基础教程（推荐）](#新手零基础教程推荐)
- [日常使用与卸载恢复](#日常使用与卸载恢复)
- [修改了哪些文件（安全边界）](#修改了哪些文件安全边界)
- [常见问题排查（FAQ）](#常见问题排查faq)
- [命令行进阶用法](#命令行进阶用法)
- [从源码构建与词库维护](#从源码构建与词库维护)

---

## 功能简介

1. **简体中文汉化**
   - **官方 i18n 激活与漏译补齐（2.41+）**：自动通过 AST 激活官方内置 `i18n/zh-CN.json`（绕开 `enable-i18n` 实验开关与系统语言限制，锁定 2.43+ 响应式控制器防 Mendel 运行期回退英文，同步启用中文 `Intl` 日期/复数格式），并基于官方 `i18n/en.json` 逐条校验 `$PLACEHOLDER$` 与 ICU 复数结构，无损补齐官方语言包中保留英文的 **38 处漏译**（总计 **7,526 / 7,577**，未译 0）。
   - **静态 AST 汉化**：基于 `oxc_parser` 精确改写桌面壳（`resources/app.asar`）与前端 Web UI 尚未迁入 `i18n` 的静态文案（通过 `language_server.exe` 原生 `--web_bundle_path` 挂载，覆盖菜单、子菜单、托盘、弹窗与提示等），写入前强制复验 JS 语法。
   - **定向动态 RPC 汉化**：轻量包装插件市场、引导角色、配额/订阅方案与远端界面布局等 RPC 展示字段，补齐 **10 个插件市场货架**、**130 个官方/合作插件中文简介**、**界面布局卡片**（知识工作 / 软件工程）及**配额动态刷新时长**；不触碰代码、终端、模型名、对话正文与任意 DOM。
   - 内置词库共 **5,754 条**（精确 4,784 / 模板 775 / 动态 195），适配 Antigravity App **2.43.1**（官方 i18n 7,577 条 + 桌面 105 处 + 前端静态 849 处，并向下兼容 2.38～2.43 旧版）。
2. **图片无损粘贴**
   - **前端 AST 直通**：取消聊天框文件粘贴/上传（2.42+ `2000 px / 3.75 MiB`，旧版 `1024 px / 1 MiB`）与截图 `dataUrl` 通道的 Canvas 降采样与转码，PNG / JPEG / WebP / GIF 原字节直通；保留 SVG 转 PNG 与 `320 px` 缩略图生成。
   - **后端 32 字节配置补丁**：原地修改 `language_server.exe` 中的 `DefaultCompressConfig`（文件长度严格不变），默认上限 `MaxBytes = 20 MiB (Base64)`、`MaxSide = 100000 px`、`JPEGQuality = 100`、`TranscodeMinBytes = 0`（禁用 PNG 强转 JPEG），支持 **50 MiB 探测模式**与自定义参数。
3. **验证码 / 反机器人规则放开**
   - **等长原地改写**：把编译在 `language_server.exe` 提示词模板里的 6 组「禁止处理验证码」规则（共 8 处二进制副本）改写为明确允许的表述——主系统提示词、其转义副本、浏览器子代理、浏览器操作、浏览器委托、桌面操作策略（含 3 处编译副本，文件长度严格不变）。
   - **按内容定位**：每组规则以官方原文精确匹配，命中数需在限定上限内且无原文/替换混态；官方更新导致部分措辞变化时自动跳过未命中条目并提示（与其他功能同开时不阻断其他功能；仅单独启用规则放开且全部未命中时中止并不写入）；超出上限或状态混杂则中止，不会误改。
   - **可单独开关**：菜单 `[7]` 或 `--no-prompt-rules` 单独开/关，不改动其他功能；仅启用规则放开时不改动 `app.asar` 与 `Antigravity.exe`；关闭或恢复官方原版时逐字节还原官方原文。
   - **说明**：规则放开只是移除了提示词层面的限制，模型仍可能因自身训练而拒绝；是否生效取决于所用模型。
4. **统一覆写，互不冲突**
   - 汉化、无损粘贴与规则放开共用同一前端覆写目录与 `language_server.exe` 哈希校验，可自由组合（全开 / 仅汉化 / 仅无损 / 仅规则放开）或随时切换。
   - 切回“仅汉化”时会自动把后端 32 字节还原为官方默认（保持当前规则放开状态）；自动重启时会自动沿用 Antigravity 快捷方式里的启动参数（例如 `--remote-debugging-port=0`）。

---

## 环境要求

| 项目 | 要求 |
| --- | --- |
| 操作系统 | Windows 10 / 11（64 位 x64） |
| 目标软件 | Google Antigravity App 桌面客户端（当前适配 **2.43.1**；不适用于 macOS / Linux 或 IDE 插件） |
| 额外依赖 | **无需**安装 Rust、Python、Node.js 或 .NET |
| 权限要求 | 默认用户目录安装无需管理员权限（若安装在 `Program Files`，请右键「以管理员身份运行」） |

---

## 新手零基础教程（推荐）

全程无需输入任何命令，按下面 5 步即可完成。

### 第 1 步：下载程序

前往 [Releases 页面](https://github.com/yexi-by/YexiAntigravityToolbox/releases) 下载最新版本：

- **直接下载单文件**：`YexiAntigravityToolbox.exe`（放到一个固定的文件夹中长期保存，方便日后官方更新后再次运行或恢复原版）。
- **或下载压缩包**：`YexiAntigravityToolbox-win-x64.zip`（内含 `.exe`、说明文档与许可证），**右键解压后再运行**，不要在压缩包预览窗口里直接双击。

*(可选)* 核验文件完整性：在 PowerShell 中执行 `Get-FileHash YexiAntigravityToolbox.exe -Algorithm SHA256`，与 Release 中的 `SHA256SUMS.txt` 对比一致即可。

### 第 2 步：双击运行（如遇安全提示请放行）

双击 `YexiAntigravityToolbox.exe` 打开终端菜单窗口。

> **若弹出「Windows 已保护你的电脑」（SmartScreen 提示）**  
> 本工具为开源个人项目，未购买商业代码签名证书，首次运行可能被 Windows 拦截。点击弹窗中的 **「更多信息」** → **「仍要运行」** 即可继续；如不放心，也可参考文末自行[从源码构建](#从源码构建与词库维护)。

### 第 3 步：选择要启用的功能

打开后会显示当前检测到的 Antigravity 版本与补丁状态，以及如下菜单：

| 选项 | 说明 | 适用人群 |
| :---: | --- | --- |
| **`1`（默认直接回车）** | **一键全开**：简体中文汉化 + 图片无损粘贴（20 MiB）+ 验证码规则放开 | **绝大多数用户推荐** |
| **`2`** | **仅简体中文汉化**（关闭/还原无损粘贴，保持当前规则放开状态） | 只需要中文界面 |
| **`3`** | **仅图片无损粘贴**（20 MiB，保持英文界面与当前规则放开状态） | 习惯英文界面但需要原图粘贴 |
| **`4`** | **自定义无损粘贴参数 / 50 MiB 探测模式**（按提示输入 `P` 即选 50 MiB，可选汉化，保持当前规则放开状态） | 需要调整体积上限或测试更高上限 |
| **`5`** | **恢复官方原版**（逐字节还原全部修改；仅在已有备份时显示） | 需要撤销补丁或卸载前还原 |
| **`6`** | **校验词库覆盖率、无损位点与规则副本**（只读检查，不改任何文件） | 官方更新后想先预览适配情况 |
| **`7`** | **单独切换验证码规则放开**（不改动其他功能；若当前仅启用了规则放开，关闭时自动恢复原版） | 单独开启或关闭规则放开 |
| **`0`（或 `Q`）** | 退出程序 | — |

**新手直接按一次回车键即可**（默认选中 `[1]`）。

### 第 4 步：关闭正在运行的 Antigravity

应用补丁前必须先退出 Antigravity，否则文件会被系统占用。

- 如果工具箱提示 **「Antigravity 正在运行（N 个进程）」**：
  - **方式 A（推荐）**：手动保存工作后退出 Antigravity（注意检查屏幕右下角**系统托盘**图标，右键完全退出），回到工具箱窗口**按回车**重新检测。
  - **方式 B（快捷）**：直接在工具箱窗口输入 **`K`** 并回车，自动结束运行中的 Antigravity 进程（请先确保没有未保存内容）。
  - 输入 **`C`** 并回车可取消并返回菜单。

> 注意：请勿在 **Antigravity 内置终端**中运行带自动关闭（`K` / `--kill`）的操作，否则关闭宿主时会连带终止当前终端。

### 第 5 步：等待完成并重启验证

几秒钟后屏幕会显示 `[完成] Antigravity 2.43.1 补丁处理完成` 及命中统计：

1. 看到 **`是否立即启动 Antigravity App？[Y/n]:`** 时直接**按回车**重启（会自动沿用桌面/开始菜单/任务栏快捷方式中的启动参数，例如 `--remote-debugging-port=0`）。
2. **如何确认已生效**：
   - **汉化生效**：主界面侧栏、设置页、右键菜单与插件市场简介变为简体中文。
   - **无损粘贴生效**：粘贴一张大于 `2000 px` 或 `3.75 MiB` 的高分辨率 PNG / JPEG 截图，不再被前端模糊降采样或被后端强转 JPEG；如需确认详细状态，重新打开工具箱即可看到 `已启用项：汉化 (...) + 无损粘贴 (file=1, dataUrl=1) + 验证码规则放开（6 处）`。
   - **验证码规则放开生效**：重新打开工具箱或运行 `status`，可看到 `验证码规则：已放开（6/6 处）`（若新版中仅部分规则命中，会显示 `部分已放开`）。

---

## 日常使用与卸载恢复

### 1. Antigravity 官方更新后怎么办？

官方更新会覆盖安装目录中的原版文件，使界面变回英文。只需**重新双击 `YexiAntigravityToolbox.exe` 并按回车**即可重新应用。

- 若新版客户端仅调整了少量文案，已收录词条会自动继续生效，未识别的新文案安全保留英文原文。
- 如发现新版补丁提示位点变化或出现大量漏译，可等待本仓库发布适配新版词库的 Release。

### 2. 切换功能组合或调整无损上限

无需先恢复原版，直接再次运行工具箱选择 `[1]`、`[2]`、`[3]` 或 `[4]` 即可原地切换。只需单独开/关「验证码规则放开」时选择 `[7]`，不会改动其他功能：

- **Gemini 模型** inline 整包上限约 `20 MB`（默认 `20 MiB Base64` 预设即针对此上限）。
- **Claude（Vertex AI）模型**单图仍受上游服务端 `5 MB Base64` 限制，调高本地上限无法突破上游服务端拒绝阈值。

### 3. 恢复官方原版 / 彻底卸载工具箱

如需彻底恢复为官方未修改状态，请按以下顺序操作：

1. 运行 `YexiAntigravityToolbox.exe`，输入 **`5`** 并回车，按提示确认 `y`（如 Antigravity 正在运行，先退出或输入 `K`）。
2. 看到 `[完成] 已逐字节恢复 Antigravity ... 官方原版` 后，即可确认文件已按 SHA-256 精确还原。
3. *(如需彻底卸载)* 恢复完成后，再删除 `YexiAntigravityToolbox.exe` 与备份目录 `%LOCALAPPDATA%\YexiAntigravityToolbox`。

> **重要**：在未恢复官方原版之前，**请勿手动删除** `%LOCALAPPDATA%\YexiAntigravityToolbox\backups` 目录，否则无法离线还原原版 `app.asar`。

---

## 修改了哪些文件（安全边界）

| 路径 | 改动内容 | 能否逐字节恢复 |
| --- | --- | :---: |
| `resources/app.asar` | 启用汉化或无损粘贴时汉化桌面壳菜单/弹窗脚本，并注入轻量 `--web_bundle_path` 启动钩子（`yexi-antigravity-toolbox.js`）；仅启用规则放开时不修改 | 是（从 `app.asar.orig` 还原） |
| `resources/yexi-antigravity-toolbox/` | 展开的前端覆写目录（汉化/无损改写后的 `main.js`、补齐漏译后的 `i18n/zh-CN.json`、`index.html`）与 `meta.json` 哈希校验文件 | 是（恢复时整目录删除） |
| `resources/bin/language_server.exe` | 启用无损粘贴时原地改写唯一匹配的 32 字节 `DefaultCompressConfig`；启用验证码规则放开时原地等长改写 6 组内置提示词规则（共 8 处副本，文件大小严格不变） | 是（还原为官方默认 32 字节与官方规则原文并校验 SHA-256） |
| `Antigravity.exe` | 当 Electron ASAR 完整性 fuse 未开启（或仅启用规则放开未修改 `app.asar`）时**完全不修改**，保留原始数字签名；仅当修改了 `app.asar` 且 fuse 开启或显式指定 `--force-exe-hash` 时同步更新哈希 | 是（从 `Antigravity.exe.orig` 还原） |
| `%LOCALAPPDATA%\YexiAntigravityToolbox\` | 存放原版文件备份与 `receipt.json` 校验清单 | — |

---

## 常见问题排查（FAQ）

<details>
<summary><strong>1. 提示「检测到 Antigravity 正在运行」或「无法写入 language_server.exe」</strong></summary>

Antigravity 关闭主窗口后可能仍驻留在系统托盘或后台。请右键任务栏右下角托盘图标完全退出，或在工具箱提示时输入 `K`（命令行加 `--kill`）自动结束进程后重试。若仍有残留，可在任务管理器中结束 `Antigravity.exe` 与 `language_server.exe`。

</details>

<details>
<summary><strong>2. 提示「未能自动检测到 Antigravity 安装目录」</strong></summary>

工具箱默认扫描 `%LOCALAPPDATA%\Programs\antigravity` 与 `%ProgramFiles%\Antigravity`。若你安装到了自定义路径，请在 PowerShell 中通过 `--app-dir` 指定包含 `Antigravity.exe` 的目录：

```powershell
.\YexiAntigravityToolbox.exe --app-dir "你的安装目录" apply
```

</details>

<details>
<summary><strong>3. 官方更新后点击「恢复原版」提示未找到匹配备份并被拒绝</strong></summary>

这是内置的**官方更新保护机制**：工具箱检测到当前 `app.asar` 已是官方新版，拒绝用旧版备份覆盖它以免损坏新版本（同时会自动清理残留的前端覆写目录）。此时直接重新执行应用补丁（`[1]`）即可。

</details>

<details>
<summary><strong>4. 为什么模型名、部分快捷键、技术术语或个别新上架插件仍是英文？</strong></summary>

- 品牌名、模型名、快捷键与常用技术术语（如 `Agent`、`MCP`、`Skill`、`Google AI Ultra`）按约定保留原文，避免影响检索与对照文档。
- 插件市场由远端动态下发：已内置全部 130 个官方/合作插件与 10 个货架的中文简介；若官方后续新上架未收录插件或改写了英文原句，会安全回退显示英文原文，不会错译。

</details>

<details>
<summary><strong>5. 重启后依赖调试端口的第三方插件（如顶栏胶囊）没有出现</strong></summary>

自动重启时会读取桌面、开始菜单与任务栏中指向当前 `Antigravity.exe` 的快捷方式参数（优先保留 `--remote-debugging-port=...`）。若未生效，请检查对应快捷方式「属性 → 目标」末尾是否已保留 `--remote-debugging-port=0`，并在完全退出后通过该快捷方式重新启动。

</details>

<details>
<summary><strong>6. 从旧版 AntigravityChinese / antigravity-lossless-paste 迁移</strong></summary>

若已将旧版备份迁移至 `%LOCALAPPDATA%\YexiAntigravityToolbox\backups\` 与 `%LOCALAPPDATA%\YexiAntigravityToolbox\legacy-lossless\`，首次运行 `apply` 或 `restore` 时会自动将旧版无损补丁改写的 `language_server.exe` 内嵌 ZIP 逐字节还原为官方原版，并自动清理旧的 `resources/antigravity-zh` 目录。

</details>

---

## 命令行进阶用法

请在**外部 PowerShell / Windows Terminal** 中运行：

```powershell
# 应用补丁
.\YexiAntigravityToolbox.exe apply                                             # 同时应用汉化 + 无损粘贴（默认 20 MiB）+ 验证码规则放开
.\YexiAntigravityToolbox.exe apply --no-prompt-rules                           # 应用汉化 + 无损粘贴，关闭/还原验证码规则放开
.\YexiAntigravityToolbox.exe apply --no-lossless --no-prompt-rules             # 仅应用简体中文汉化（自动还原后端 32B 配置与规则原文）
.\YexiAntigravityToolbox.exe apply --no-zh --no-prompt-rules                   # 仅应用图片无损粘贴（保持英文界面，关闭规则放开）
.\YexiAntigravityToolbox.exe apply --no-zh --no-lossless                       # 仅应用验证码规则放开（不改动 app.asar 与 Antigravity.exe）
.\YexiAntigravityToolbox.exe apply --no-zh --no-lossless --no-prompt-rules     # 三项全关时拒绝执行，请改用 restore
.\YexiAntigravityToolbox.exe apply --probe                                     # 探测预设：Base64 上限设为 50 MiB
.\YexiAntigravityToolbox.exe apply --max-bytes-mb 18 --max-side 100000 --jpeg-quality 100 --transcode-min-bytes 0
.\YexiAntigravityToolbox.exe apply --yes --kill --relaunch                     # 无人值守：关闭 -> 打补丁 -> 重启
.\YexiAntigravityToolbox.exe apply --dry-run                                   # 仅演练解析与匹配，不写入任何文件

# 状态、校验与恢复
.\YexiAntigravityToolbox.exe status                 # 查看安装版本、补丁、后端配置与验证码规则状态
.\YexiAntigravityToolbox.exe verify                 # 校验词库覆盖率、无损位点、规则副本与叠加回写 JS 语法
.\YexiAntigravityToolbox.exe restore --yes --kill   # 一键逐字节恢复官方原版
```

### 全局选项

| 参数 | 说明 |
| --- | --- |
| `--app-dir <DIR>` | 手动指定 Antigravity 安装目录 |
| `--data-dir <DIR>` | 自定义备份数据目录（默认 `%LOCALAPPDATA%\YexiAntigravityToolbox`） |
| `--dict <FILE>` | 指定外部词库 JSON 文件（默认使用内置词库） |
| `--force-exe-hash` | 即使 Electron ASAR 校验 fuse 未开启也强制同步更新 `Antigravity.exe` 哈希（`apply` 子命令） |
| `-h, --help` / `-V, --version` | 查看帮助 / 版本号 |

---

## 从源码构建与词库维护

需要 Rust 稳定版工具链（Edition 2024，Windows x64）：

```powershell
# 运行测试与静态检查
cargo test
cargo clippy --all-targets -- -D warnings

# 校验当前本机安装适配情况
cargo run -- status
cargo run -- verify

# 官方更新后仅提取新增未译文案（用于维护 dict/zh-CN.json）
cargo run -- extract --missing-only --out .local/missing.json

# 构建发布版单文件 .exe
cargo build --release
```

发布产物位于 `target/release/YexiAntigravityToolbox.exe`。汉化词库位于 [dict/zh-CN.json](dict/zh-CN.json)（包含 `exact` / `templates` / `contextual` / `skip` / `dynamic` 五段，编译时由 `build.rs` 压缩嵌入可执行文件）；验证码规则文本位于 [dict/prompt_rules.json](dict/prompt_rules.json)（编译时直接内嵌）。

> 旧版 C#（.NET / WPF）实现已通过 Git 标签 `legacy-csharp` 归档保留。

---

## Android 移动端汉化模块（KernelSU RRO）

仓内 [android-rro/](android-rro/README.md) 另提供适用于已 Root（KernelSU / Magisk）Android 14～16 手机/平板端官方 **Google Antigravity**（`com.google.android.apps.antigravity`）的原生 RRO 简体中文汉化模块，不改动原版 APK 与签名，内置 1,506 条业务词条（1,490 字符串 + 16 复数资源）及一键编译打包脚本，详见 [android-rro/README.md](android-rro/README.md)。

---

本项目基于 [MIT 许可证](LICENSE) 开源。
