#!/system/bin/sh
# 开机后幂等检查 RRO 覆盖状态：若系统未按 static 自动启用，则主动启用覆盖包

OVERLAY_PKG="com.yexi.antigravity.overlay.zh"
TARGET_PKG="com.google.android.apps.antigravity"

# 等待系统启动完毕
i=0
while [ "$(getprop sys.boot_completed)" != "1" ] && [ "$i" -lt 60 ]; do
  sleep 2
  i=$((i + 1))
done

# 仅在目标应用已安装且覆盖包处于禁用态时兜底启用
if pm path "$TARGET_PKG" >/dev/null 2>&1; then
  STATE=$(cmd overlay list "$TARGET_PKG" 2>/dev/null | grep "$OVERLAY_PKG" || true)
  case "$STATE" in
    *"[ ] $OVERLAY_PKG"*)
      cmd overlay enable --user 0 "$OVERLAY_PKG" >/dev/null 2>&1 || true
      ;;
  esac
fi
