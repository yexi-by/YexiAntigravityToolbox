use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::asar::AsarArchive;

pub const OVERRIDE_DIR_NAME: &str = "yexi-antigravity-toolbox";
pub const LEGACY_OVERRIDE_DIR_NAME: &str = "antigravity-zh";

#[derive(Debug, Clone)]
pub struct Installation {
    pub root: PathBuf,
    pub executable: PathBuf,
    pub asar: PathBuf,
    pub server: PathBuf,
    pub version: String,
}

impl Installation {
    pub fn from_root(root: impl AsRef<Path>) -> Result<Self> {
        let root = fs::canonicalize(root.as_ref())
            .unwrap_or_else(|_| root.as_ref().to_path_buf());
        let root = strip_verbatim_prefix(root);
        let executable = root.join("Antigravity.exe");
        let asar = root.join("resources").join("app.asar");
        let server = root.join("resources").join("bin").join("language_server.exe");

        if !executable.is_file() {
            bail!("未在 {} 找到 Antigravity.exe", root.display());
        }
        if !asar.is_file() {
            bail!("未在 {} 找到 resources\\app.asar", root.display());
        }
        if !server.is_file() {
            bail!("未在 {} 找到 resources\\bin\\language_server.exe", root.display());
        }

        let version = read_version(&root, &asar).unwrap_or_else(|| "unknown".into());
        Ok(Self {
            root,
            executable,
            asar,
            server,
            version,
        })
    }

    pub fn detect(explicit: Option<&Path>) -> Result<Self> {
        if let Some(dir) = explicit {
            return Self::from_root(dir);
        }
        for candidate in candidate_roots() {
            if candidate.join("Antigravity.exe").is_file()
                && candidate.join("resources").join("app.asar").is_file()
            {
                return Self::from_root(&candidate);
            }
        }
        bail!("未能自动检测到 Antigravity 安装目录，请使用 --app-dir <目录> 手动指定")
    }

    pub fn override_root(&self) -> PathBuf {
        self.root.join("resources").join(OVERRIDE_DIR_NAME)
    }

    pub fn legacy_override_root(&self) -> PathBuf {
        self.root.join("resources").join(LEGACY_OVERRIDE_DIR_NAME)
    }

    pub fn override_web_dir(&self) -> PathBuf {
        self.override_root().join("web")
    }

    pub fn override_meta_path(&self) -> PathBuf {
        self.override_root().join("meta.json")
    }

    pub fn running_pids(&self) -> Vec<u32> {
        find_running_pids_under(&self.root)
    }

    pub fn launch_detached(&self) -> Result<Option<String>> {
        let inherited_args = resolve_shortcut_args(&self.executable);
        let mut cmd = Command::new(&self.executable);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            if let Some(ref args) = inherited_args {
                cmd.raw_arg(args);
            }
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        cmd.spawn()
            .with_context(|| format!("启动 {} 失败", self.executable.display()))?;
        Ok(inherited_args)
    }
}

pub fn default_data_root() -> Result<PathBuf> {
    if let Ok(local) = env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return Ok(PathBuf::from(local).join("YexiAntigravityToolbox"));
    }
    if let Ok(home) = env::var("USERPROFILE").or_else(|_| env::var("HOME")) {
        return Ok(PathBuf::from(home).join(".yexi-antigravity-toolbox"));
    }
    bail!("无法确定本地备份目录（LOCALAPPDATA 未设置）")
}

fn candidate_roots() -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Ok(local) = env::var("LOCALAPPDATA") {
        let base = PathBuf::from(&local).join("Programs");
        list.push(base.join("antigravity"));
        list.push(base.join("Antigravity"));
    }
    if let Ok(pf) = env::var("ProgramFiles") {
        list.push(PathBuf::from(&pf).join("Antigravity"));
        list.push(PathBuf::from(&pf).join("antigravity"));
    }
    list
}

fn read_version(root: &Path, asar_path: &Path) -> Option<String> {
    if let Ok(asar) = AsarArchive::open(asar_path)
        && let Ok(pkg) = asar.read_text("package.json")
        && let Ok(val) = serde_json::from_str::<Value>(&pkg)
        && let Some(ver) = val
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(ver.to_string());
    }
    let ver_file = root.join("version");
    if let Ok(text) = fs::read_to_string(&ver_file) {
        let trimmed = text.trim();
        if !trimmed.is_empty() && trimmed.len() <= 32 {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[cfg(windows)]
fn find_running_pids_under(root: &Path) -> Vec<u32> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    let norm_root = root
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
        + "\\";
    let mut pids = Vec::new();
    let self_pid = std::process::id();

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return pids;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snap, &mut entry) != 0 {
            let mut buf = vec![0u16; 1024];
            loop {
                let pid = entry.th32ProcessID;
                if pid != 0 && pid != self_pid {
                    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                    if !handle.is_null() {
                        let mut len = buf.len() as u32;
                        if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) != 0 {
                            let img = OsString::from_wide(&buf[..len as usize])
                                .to_string_lossy()
                                .to_ascii_lowercase();
                            if img.starts_with(&norm_root) {
                                pids.push(pid);
                            }
                        }
                        CloseHandle(handle);
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    pids
}

#[cfg(not(windows))]
fn find_running_pids_under(_root: &Path) -> Vec<u32> {
    Vec::new()
}

/// Enable UTF-8 console output on Windows so double-clicking under legacy conhost renders Chinese properly.
#[cfg(windows)]
pub fn init_console() {
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        SetConsoleCP, SetConsoleMode, SetConsoleOutputCP,
    };
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        if !stdout.is_null() {
            let mut mode = 0u32;
            if GetConsoleMode(stdout, &mut mode) != 0 {
                let _ = SetConsoleMode(stdout, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn init_console() {}

/// Terminate Antigravity processes rooted in `install.root` when explicitly requested.
pub fn stop_running_processes(install: &Installation) -> Result<()> {
    let pids = install.running_pids();
    if pids.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::thread;
        use std::time::{Duration, Instant};

        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };

        for pid in &pids {
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, 0, *pid);
                if !h.is_null() {
                    let _ = TerminateProcess(h, 0);
                    CloseHandle(h);
                }
            }
        }
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if install.running_pids().is_empty() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(120));
        }
        let remaining = install.running_pids();
        if !remaining.is_empty() {
            bail!(
                "仍有 Antigravity 进程未退出（PID: {:?}），请手动关闭后重试",
                remaining
            );
        }
    }
    Ok(())
}

pub fn file_mtime_ms(path: &Path) -> Result<(u64, f64)> {
    let meta = fs::metadata(path).with_context(|| format!("无法读取文件信息：{}", path.display()))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
    Ok((meta.len(), mtime))
}

fn normalize_path_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(resolved)
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn select_shortcut_args<'a>(candidates: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut first_non_empty: Option<String> = None;
    for raw in candidates {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed
            .to_ascii_lowercase()
            .contains("--remote-debugging-port=")
        {
            return Some(trimmed.to_string());
        }
        if first_non_empty.is_none() {
            first_non_empty = Some(trimmed.to_string());
        }
    }
    first_non_empty
}

/// Inspect standard Windows `Antigravity.lnk` shortcuts targeting `executable` via `IShellLinkW`
/// and return inherited command-line arguments (preferring `--remote-debugging-port=...`).
#[cfg(windows)]
pub fn resolve_shortcut_args(executable: &Path) -> Option<String> {
    let want_key = normalize_path_key(executable);
    let mut matched_args = Vec::new();
    for lnk in candidate_shortcuts() {
        if !lnk.is_file() {
            continue;
        }
        if let Some((target, args)) = read_shortcut_target_and_args(&lnk)
            && !target.is_empty()
            && normalize_path_key(Path::new(&target)) == want_key
        {
            matched_args.push(args);
        }
    }
    select_shortcut_args(matched_args.iter().map(String::as_str))
}

#[cfg(not(windows))]
pub fn resolve_shortcut_args(_executable: &Path) -> Option<String> {
    None
}

#[cfg(windows)]
fn candidate_shortcuts() -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Ok(appdata) = env::var("APPDATA") {
        let base = PathBuf::from(&appdata);
        list.push(
            base.join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar\Antigravity.lnk"),
        );
        list.push(base.join(r"Microsoft\Windows\Start Menu\Programs\Antigravity.lnk"));
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        list.push(PathBuf::from(profile).join(r"Desktop\Antigravity.lnk"));
    }
    if let Ok(public) = env::var("PUBLIC") {
        list.push(PathBuf::from(public).join(r"Desktop\Antigravity.lnk"));
    }
    if let Ok(progdata) = env::var("ProgramData") {
        list.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs\Antigravity.lnk"));
    }
    list
}

#[cfg(windows)]
fn read_shortcut_target_and_args(lnk_path: &Path) -> Option<(String, String)> {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr;

    use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, STGM_READ,
    };
    use windows_sys::Win32::UI::Shell::ShellLink;
    use windows_sys::core::{GUID, HRESULT};

    const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

    #[repr(C)]
    struct ComObj {
        vtbl: *const *const c_void,
    }

    type QueryInterfaceFn = unsafe extern "system" fn(*mut ComObj, *const GUID, *mut *mut c_void) -> HRESULT;
    type ReleaseFn = unsafe extern "system" fn(*mut ComObj) -> u32;
    type PersistLoadFn = unsafe extern "system" fn(*mut ComObj, *const u16, u32) -> HRESULT;
    type GetPathFn = unsafe extern "system" fn(*mut ComObj, *mut u16, i32, *mut c_void, u32) -> HRESULT;
    type GetArgsFn = unsafe extern "system" fn(*mut ComObj, *mut u16, i32) -> HRESULT;

    unsafe fn release(obj: *mut ComObj) {
        if !obj.is_null() {
            unsafe {
                let f: ReleaseFn = std::mem::transmute(*(*obj).vtbl.add(2));
                f(obj);
            }
        }
    }

    fn decode_wide_z(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..len]).to_string_lossy().into_owned()
    }

    let wide_path: Vec<u16> = lnk_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let hr_init = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let should_uninit = hr_init == S_OK || hr_init == S_FALSE;
        if !should_uninit && hr_init != RPC_E_CHANGED_MODE {
            return None;
        }

        let result = (|| {
            let mut shell_link_raw: *mut c_void = ptr::null_mut();
            let hr = CoCreateInstance(
                &ShellLink,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_ISHELL_LINK_W,
                &mut shell_link_raw,
            );
            if hr < 0 || shell_link_raw.is_null() {
                return None;
            }
            let sl = shell_link_raw as *mut ComObj;

            let mut pf_raw: *mut c_void = ptr::null_mut();
            let qi: QueryInterfaceFn = std::mem::transmute(*(*sl).vtbl);
            let hr_qi = qi(sl, &IID_IPERSIST_FILE, &mut pf_raw);
            if hr_qi < 0 || pf_raw.is_null() {
                release(sl);
                return None;
            }
            let pf = pf_raw as *mut ComObj;

            let load: PersistLoadFn = std::mem::transmute(*(*pf).vtbl.add(5));
            let hr_load = load(pf, wide_path.as_ptr(), STGM_READ);
            release(pf);
            if hr_load < 0 {
                release(sl);
                return None;
            }

            let mut target_buf = vec![0u16; 1024];
            let get_path: GetPathFn = std::mem::transmute(*(*sl).vtbl.add(3));
            let hr_path = get_path(sl, target_buf.as_mut_ptr(), target_buf.len() as i32, ptr::null_mut(), 0);

            let mut args_buf = vec![0u16; 4096];
            let get_args: GetArgsFn = std::mem::transmute(*(*sl).vtbl.add(10));
            let hr_args = get_args(sl, args_buf.as_mut_ptr(), args_buf.len() as i32);

            release(sl);

            if hr_path < 0 || hr_args < 0 {
                return None;
            }
            Some((decode_wide_z(&target_buf), decode_wide_z(&args_buf)))
        })();

        if should_uninit {
            CoUninitialize();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_remote_debugging_port_among_shortcut_args() {
        assert_eq!(select_shortcut_args(["", "   "]), None);
        assert_eq!(
            select_shortcut_args(["", "--proxy-server=http://127.0.0.1:7890"]),
            Some("--proxy-server=http://127.0.0.1:7890".into())
        );
        assert_eq!(
            select_shortcut_args([
                "--proxy-server=http://127.0.0.1:7890",
                "  --remote-debugging-port=0  ",
            ]),
            Some("--remote-debugging-port=0".into())
        );
    }

    #[cfg(windows)]
    #[test]
    fn reads_existing_antigravity_shortcut_without_error() {
        assert_eq!(
            read_shortcut_target_and_args(Path::new(r"C:\nonexistent-antigravity-shortcut.lnk")),
            None
        );
        if let Ok(profile) = env::var("USERPROFILE") {
            let desktop_lnk = PathBuf::from(profile).join(r"Desktop\Antigravity.lnk");
            if desktop_lnk.is_file() {
                let (target, _args) = read_shortcut_target_and_args(&desktop_lnk)
                    .expect("existing Desktop Antigravity.lnk should parse via IShellLinkW");
                assert!(
                    target.to_ascii_lowercase().ends_with("antigravity.exe"),
                    "unexpected shortcut target: {target}"
                );
            }
        }
    }
}
