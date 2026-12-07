# 项目维护约定

Antigravity App 的 Windows x64 离线静态汉化 CLI 工具（Rust Edition 2024，MIT 协议）。

## 核心原则

- **只改已确认的界面显示位**：基于 `oxc_parser` AST 精确提取和按字节区间回写；内部标识、枚举值、协议字段、条件比较、代码、终端、用户内容和第三方网页保持原样，不做全局字符串替换或模糊匹配。
- **回写后必做语法复验**：每个修改过的 JS 文件写入磁盘前必须经 `oxc_parser` 重新解析且零语法错误。
- **保留专有名词**：品牌、产品、模型名、快捷键、CLI 标志及无成熟中文译法的术语保留原文；通用操作词与界面说明使用自然、简洁、一致的简体中文。
- **人工/模型直接维护词库**：词库位于 `dict/zh-CN.json`（`exact` / `templates` / `contextual` / `skip`），直接提取增量文案并审校合入，不接入外部机翻流水线。
- **协议干净**：本项目为 MIT 协议，严禁复制 GPL 等不兼容协议项目的代码或词库。
- **安全验证**：测试补丁必须使用隔离副本，不直接强杀或污染正在运行的宿主实例。
- **文档边界**：`README.md` 只写用途、下载、使用与说明，不写内部调试细节或本机私人路径。

## 常用命令

```powershell
# 运行单元测试
cargo test

# 检查当前安装状态与词库覆盖率
cargo run -- status
cargo run -- verify

# 官方更新后仅提取新增未译文案
cargo run -- extract --missing-only --out .local/missing.json

# 构建发布版单文件 .exe
cargo build --release
```
