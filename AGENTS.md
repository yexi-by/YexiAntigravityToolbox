# 项目维护约定

**yexi 个人反重力工具箱（YexiAntigravityToolbox）**——Antigravity App 的 Windows x64 离线静态工具箱（Rust Edition 2024，MIT 协议），集成简体中文汉化、图片无损粘贴与验证码规则放开。

## 核心原则

- **纯 Rust 单文件实现**：全部功能在 Rust 仓内用原生代码与 `oxc_parser` AST 实现，不引入 Python/PowerShell/VBS 运行时包装脚本或后台常驻进程。
- **只改已确认的 AST 位点**：汉化仅修改已确认的界面显示位；无损粘贴前端仅改写已知全图压缩调用（`1048576 / 1024` 与 2.42+ `3932160 / 2000`，不动 `320px` 缩略图与 SVG 转 PNG），后端仅原地修改唯一匹配的 32 字节 `DefaultCompressConfig`（不修改文件长度）。
- **规则放开按内容定位、等长改写**：验证码规则原文与替换文字存放在 `dict/prompt_rules.json`（编译时内嵌），每组规则按内容精确匹配（默认全文唯一命中，可显式声明多副本上限 `max_hits`），且新旧文字字节长度严格一致；找不到则跳过并提示（仅单独启用规则放开且全部未找到时中止，与其他功能同开时不阻断其他功能），超出上限或状态混杂则中止。
- **回写后必做语法复验**：每个修改过的 JS 文件写入磁盘前必须经 `oxc_parser` 重新解析且零语法错误。
- **统一前端覆写不冲突**：汉化与无损粘贴共用 `resources/yexi-antigravity-toolbox/web`（通过 `language_server.exe --web_bundle_path` 挂载）；先完成后端 32 字节与规则副本改写再计算 `meta.json` 中的 `server_sha256` 与 `mtimeMs`；仅启用规则放开时不重打包 `app.asar`。
- **人工/模型直接维护词库**：词库位于 `dict/zh-CN.json`（`exact` / `templates` / `contextual` / `skip`），保留品牌/模型名/快捷键/技术术语原文，直接提取增量文案并审校合入，不接入外部机翻流水线。
- **协议干净**：本项目为 MIT 协议，严禁复制 GPL 等不兼容协议项目的代码或词库。
- **安全验证**：测试补丁必须使用隔离副本，不直接强杀或污染正在运行的宿主实例。

## 常用命令

```powershell
# 运行单元测试与集成测试
cargo test
cargo clippy --all-targets -- -D warnings

# 检查当前安装状态、词库覆盖率、无损位点与规则副本
cargo run -- status
cargo run -- verify

# 官方更新后仅提取新增未译文案
cargo run -- extract --missing-only --out .local/missing.json

# 构建发布版单文件 .exe
cargo build --release
```
