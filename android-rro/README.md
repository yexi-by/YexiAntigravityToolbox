# Yexi Antigravity 移动端简体中文汉化（KernelSU RRO 模块）

适用于 **Android 14～16（已 Root，推荐 KernelSU / Magisk）** 上官方 **Google Antigravity** 客户端（`com.google.android.apps.antigravity`，当前适配 `2026.12.18.1048586977`）的原生简体中文汉化模块。

## 工作原理与优势

- **原生 RRO（Runtime Resource Overlay）零侵入覆盖**：将纯资源覆盖包 `YexiAntigravityZhOverlay.apk` 通过 KernelSU 模块挂载至 `/product/overlay/`，由 Android 系统框架在运行时按资源名覆盖 `com.google.android.apps.antigravity` 的 `values-zh-rCN` 字符串与复数资源。
- **不改动原版 APK**：保留 Google Play 原始数字签名、Google 账号登录与 Play Integrity，官方通过 Play 商店更新后，只要资源名不变即可自动继续生效。
- **随系统语言自动切换**：资源位于 `values-zh-rCN`，平板/手机在简体中文系统下自动生效，切回英文系统时自动回退官方英文。
- **独立 MIT 词库**：全部 1,500+ 条业务界面词条维护于 [dict/zh-CN.json](dict/zh-CN.json)，纯 MIT 协议，不复制任何官方闭源语言包。

## 目录结构

```text
android-rro/
├── dict/
│   └── zh-CN.json               # 移动端简体中文词库（strings / plurals / skip）
├── module/
│   ├── module.prop              # KernelSU / Magisk 模块元信息
│   ├── customize.sh             # 安装时权限与 SELinux 上下文设置
│   └── service.sh               # 开机后幂等兜底启用 RRO
├── rro/
│   ├── AndroidManifest.xml      # RRO 声明（targetPackage=com.google.android.apps.antigravity）
│   └── res/values-zh-rCN/
│       └── strings.xml          # 由构建脚本自动生成的标准 Android 字符串资源
└── scripts/
    ├── extract.py               # 官方更新后提取 base.apk 新增未译资源
    └── build.py                 # 校验词库 -> 编译签名 RRO APK -> 打包 KernelSU 模块 ZIP
```

## 从源码构建与部署

需要本机已安装 **Android SDK**（含 `build-tools` 与 `platforms`，配置 `ANDROID_HOME`）以及 **JDK**（`keytool`）与 **Python 3.10+**。

```powershell
# 1. 编译 RRO APK 并打包 KernelSU 模块（输出到仓库根 .local/android-rro-out/）
python android-rro/scripts/build.py

# 2. 构建并直接通过 ADB + KernelSU 安装到已连接的设备（随后重启设备生效）
python android-rro/scripts/build.py --install --device <设备序列号>

# 3. 若官方更新了客户端，可先从设备拉取 base.apk 与 split_config.zh.apk 提取新增未译词条
python android-rro/scripts/extract.py --base-apk base.apk --zh-apk split_config.zh.apk --missing-only --out .local/android-missing.json
```

> 签名密钥默认首次构建时自动生成至 `.local/android-rro-debug.keystore`（已加入 `.gitignore`，不会提交至仓库）。

## 手动刷入与卸载

1. 将构建产物 `YexiAntigravityZhRRO-ksu.zip` 传至手机/平板，在 **KernelSU 管理器**（或 Magisk）的「模块 → 安装」中刷入，**重启设备**即可加载 RRO。
2. **KernelSU 必做一步（关闭目标应用的模块卸载）**：KernelSU 默认对非 Root 应用开启「卸载模块（Umount modules）」，会导致 Antigravity 进程自己的挂载命名空间看不到 `/product/overlay/YexiAntigravityZhOverlay.apk`。打开 **KernelSU 管理器 → 超级用户 → Google Antigravity**，保持**不授予 Root**，切换到**自定义配置**并将 **「卸载模块 / Umount modules」关闭**，然后重启 Antigravity 进程即可生效（无需重启设备）。
3. 确认生效状态（ADB Shell）：
   ```sh
   su -c "cmd overlay list com.google.android.apps.antigravity"
   ```
   看到 `[x] com.yexi.antigravity.overlay.zh` 即已激活。
4. 卸载：在 KernelSU 管理器中移除 `Yexi Antigravity 简体中文汉化 (RRO)` 并重启设备即可彻底恢复原版。
