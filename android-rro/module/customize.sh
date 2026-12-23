#!/system/bin/sh
# KernelSU / Magisk 模块安装脚本

TARGET_PKG="com.google.android.apps.antigravity"
OVERLAY_APK="YexiAntigravityZhOverlay.apk"
SYS_OVERLAY="$MODPATH/system/product/overlay/$OVERLAY_APK"

ui_print "********************************************"
ui_print " Yexi Antigravity 移动端简体中文汉化 (RRO)"
ui_print "********************************************"

if pm path "$TARGET_PKG" >/dev/null 2>&1; then
  VER=$(dumpsys package "$TARGET_PKG" 2>/dev/null | grep -m1 'versionName=' | sed 's/.*versionName=//')
  ui_print "- 已检测到目标应用：$TARGET_PKG ($VER)"
else
  ui_print "! 尚未检测到 $TARGET_PKG，模块安装后安装应用并重启即可生效"
fi

if [ ! -f "$SYS_OVERLAY" ]; then
  abort "! 缺少覆盖包：$SYS_OVERLAY"
fi

# 兼容 KernelSU meta-overlayfs：当 /system/product 为独立 /product 分区符号链接时，
# 同步提供模块根 product/overlay/ 以确保 /product 分区 overlay 正确挂载
if [ -L /system/product ] && [ -d /product ]; then
  mkdir -p "$MODPATH/product/overlay"
  cp -f "$SYS_OVERLAY" "$MODPATH/product/overlay/$OVERLAY_APK"
  set_perm_recursive "$MODPATH/product" 0 0 0755 0644 u:object_r:system_file:s0
  ui_print "- 已同步映射独立 /product 分区覆盖目录"
fi

set_perm_recursive "$MODPATH/system" 0 0 0755 0644 u:object_r:system_file:s0
set_perm "$MODPATH/service.sh" 0 0 0755

ui_print "- 已就绪：重启设备后自动激活 RRO 资源覆盖"
