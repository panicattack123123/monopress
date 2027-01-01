use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GlobalFree, POINT};
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows_sys::Win32::System::Ole::CF_HDROP;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
    OPENFILENAMEW,
};
use windows_sys::Win32::UI::Shell::{
    BROWSEINFOW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, DROPFILES, SHBrowseForFolderW,
    SHGetPathFromIDListW,
};

pub use mono_core::win::{
    apply_dwm_style_for_theme, get_system_dpi, hide_hwnd, hide_window_and_restore_focus,
    is_window_visible, park_hwnd_offscreen, position_hwnd_on_cursor_monitor,
    should_hide_child_tray, show_window_fullscreen_aware, to_wide, wake_hidden_hwnd, MonitorTarget,
    RevealOptions, WindowAnchor,
};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MUTEX_NAME: &str = "Local\\MonopressSingleInstanceMutex";
const SHOW_EVENT_NAME: &str = "Local\\MonopressShowWindowEvent";
const AUTOSTART_VAL: &str = "Monopress";

pub const SUPPORTED_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "flv"];

static GALLERY_TEST_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn init_gallery_test(root: PathBuf) {
    let _ = GALLERY_TEST_ROOT.set(root);
}
pub fn gallery_test_root() -> Option<&'static Path> {
    GALLERY_TEST_ROOT.get().map(PathBuf::as_path)
}
pub struct SingleInstanceGuard(mono_core::win::SingleInstanceGuard);

impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        if let Some(root) = gallery_test_root() {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            root.hash(&mut hash);
            let id = hash.finish();
            let mutex = format!("{}-gallery-{:016x}", MUTEX_NAME, id);
            let event = format!("{}-gallery-{:016x}", SHOW_EVENT_NAME, id);
            mono_core::win::SingleInstanceGuard::acquire(&mutex, &event).map(Self)
        } else {
            mono_core::win::SingleInstanceGuard::acquire(MUTEX_NAME, SHOW_EVENT_NAME).map(Self)
        }
    }

    pub fn wait_show_until_stopped(&self) -> bool {
        self.0.wait_show_until_stopped()
    }

    pub fn signal_waiter(&self) {
        self.0.signal_waiter();
    }
}

pub fn is_autostart_enabled() -> bool {
    mono_core::win::is_autostart_enabled(AUTOSTART_VAL)
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    mono_core::win::set_autostart(AUTOSTART_VAL, enable)
}

// ---------------------------------------------------------------------------
// Single-instance IPC inbox (%TEMP%\monopress_ipc)
// ---------------------------------------------------------------------------

const MAX_IPC_BYTES: u64 = 256 * 1024;
const MAX_IPC_PATHS: usize = 512;

fn ipc_dir() -> PathBuf {
    // Preserve the established per-user TEMP inbox for installed versions.
    gallery_test_root().map(|root| root.join("ipc")).unwrap_or_else(|| std::env::temp_dir().join("monopress_ipc"))
}

pub fn stage_ipc_paths(paths: &[PathBuf]) -> std::io::Result<Option<PathBuf>> {
    stage_ipc_paths_in(&ipc_dir(), paths)
}
fn stage_ipc_paths_in(dir: &Path, paths: &[PathBuf]) -> std::io::Result<Option<PathBuf>> {
    use std::io::Write;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if paths.is_empty() { return Ok(None); }
    std::fs::create_dir_all(dir)?;
    let mut content = String::new();
    for p in paths.iter().take(MAX_IPC_PATHS) {
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        let Some(s) = abs.to_str() else { continue; };
        if !abs.is_absolute() || s.contains(['\r', '\n']) { continue; }
        if content.len() + s.len() + 1 > MAX_IPC_BYTES as usize { break; }
        content.push_str(s); content.push('\n');
    }
    if content.is_empty() { return Ok(None); }
    let pid = std::process::id();
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("drop_{}_{}_{}.tmp", pid, ts, seq));
    let final_path = dir.join(format!("drop_{}_{}_{}.txt", pid, ts, seq));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = file.write_all(content.as_bytes()).and_then(|_| file.sync_all());
    drop(file);
    match result.and_then(|_| std::fs::rename(&tmp, &final_path)) {
        Ok(()) => Ok(Some(final_path)),
        Err(e) => { let _ = std::fs::remove_file(&tmp); Err(e) }
    }
}

pub fn drain_ipc_paths() -> Vec<PathBuf> { drain_ipc_paths_in(&ipc_dir()) }

fn drain_ipc_paths_in(dir: &Path) -> Vec<PathBuf> {
    use std::io::Read;
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new(); };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        if !name.starts_with("drop_") || !name.ends_with(".txt") { continue; }
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue; };
        if !meta.file_type().is_file() { continue; }
        // Old drops from a crashed sender should never queue indefinitely.
        if meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 900) {
            let _ = std::fs::remove_file(&p); continue;
        }
        if meta.len() <= MAX_IPC_BYTES {
            let mut text = String::new();
            if std::fs::File::open(&p).and_then(|f| f.take(MAX_IPC_BYTES + 1).read_to_string(&mut text)).is_ok()
                && text.len() <= MAX_IPC_BYTES as usize {
                for line in text.lines().take(MAX_IPC_PATHS) {
                    // Do not trim paths: spaces and Unicode are meaningful.
                    let path = PathBuf::from(line);
                    if path.is_absolute() && path.exists() {
                        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
                        if seen.insert(canonical.to_string_lossy().to_lowercase()) { out.push(canonical); }
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&p);
    }
    out
}

#[cfg(test)]
mod gallery_ipc_tests {
    use super::*;
    #[test]
    fn exact_unicode_path_and_repeated_ipc_requests() {
        let root = std::env::temp_dir().join(format!("mono_press_ipc_test_{}", std::process::id()));
        let inbox = root.join("inbox"); std::fs::create_dir_all(&root).unwrap();
        let p = root.join("Replay тест с пробелами.mp4"); std::fs::write(&p, b"fixture").unwrap();
        let canonical = std::fs::canonicalize(&p).unwrap();
        let first = stage_ipc_paths_in(&inbox, &[p.clone()]).unwrap().unwrap();
        let second = stage_ipc_paths_in(&inbox, &[p.clone()]).unwrap().unwrap();
        assert_ne!(first, second);
        assert_eq!(drain_ipc_paths_in(&inbox), vec![canonical]);
        assert!(drain_ipc_paths_in(&inbox).is_empty());
        assert_eq!(std::fs::read(&p).unwrap(), b"fixture");
        assert!(!first.exists() && !second.exists());
        std::fs::remove_file(p).unwrap(); std::fs::remove_dir(inbox).unwrap(); std::fs::remove_dir(root).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Explorer shell helpers & context menu (HKCU, no UAC)
// ---------------------------------------------------------------------------

pub fn open_in_explorer(path: &Path) {
    if path.exists() && path.is_file() {
        let arg = format!("/select,\"{}\"", path.display());
        let _ = std::process::Command::new("explorer")
            .raw_arg(arg)
            .spawn();
    } else if let Some(parent) = path.parent() {
        if parent.exists() {
            let _ = std::process::Command::new("explorer").arg(parent).spawn();
        }
    }
}

pub fn open_folder(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
}

/// Copies a real file reference (`CF_HDROP`) to the Windows clipboard so `Ctrl+V`
/// directly uploads/pastes the file into Discord, Telegram, or Explorer.
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("File not found".to_string());
    }
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path_str = abs.to_string_lossy();
    let clean = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);

    // Double-NUL terminated UTF-16LE file list for DROPFILES (fWide = 1)
    let mut wide: Vec<u16> = clean.encode_utf16().collect();
    wide.push(0);
    wide.push(0);

    let header_size = std::mem::size_of::<DROPFILES>();
    let data_bytes = wide.len() * std::mem::size_of::<u16>();
    let total_bytes = header_size + data_bytes;

    unsafe {
        let mut opened = false;
        for _ in 0..3 {
            if OpenClipboard(null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !opened {
            return Err("OpenClipboard failed".to_string());
        }

        if EmptyClipboard() == 0 {
            CloseClipboard();
            return Err("EmptyClipboard failed".to_string());
        }

        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes);
        if hmem.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc failed".to_string());
        }

        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("GlobalLock failed".to_string());
        }

        let df = DROPFILES {
            pFiles: header_size as u32,
            pt: POINT { x: 0, y: 0 },
            fNC: 0,
            fWide: 1,
        };
        std::ptr::write(ptr as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr() as *const u8,
            ptr.add(header_size),
            data_bytes,
        );
        GlobalUnlock(hmem);

        if SetClipboardData(CF_HDROP as u32, hmem).is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("SetClipboardData failed".to_string());
        }

        CloseClipboard();
        Ok(())
    }
}

pub fn is_context_menu_enabled() -> bool {
    let subkey = to_wide("Software\\Classes\\SystemFileAssociations\\.mp4\\shell\\monopress");
    unsafe {
        let mut hkey = null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey);
        if rc == 0 {
            RegCloseKey(hkey);
            true
        } else {
            false
        }
    }
}

pub fn set_context_menu(enable: bool, label: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {}", e))?;
    let exe_str = exe.display().to_string();
    let cmd_str = format!("\"{}\" \"%1\"", exe_str);
    let icon_str = format!("\"{}\",0", exe_str);

    for ext in SUPPORTED_EXTENSIONS {
        let base_key = format!(
            "Software\\Classes\\SystemFileAssociations\\.{}\\shell\\monopress",
            ext
        );
        if enable {
            reg_set_sz(&base_key, None, label)?;
            reg_set_sz(&base_key, Some("Icon"), &icon_str)?;
            let cmd_key = format!("{}\\command", base_key);
            reg_set_sz(&cmd_key, None, &cmd_str)?;
        } else {
            let wide = to_wide(&base_key);
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr());
            }
        }
    }
    Ok(())
}

fn reg_set_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let data_w = to_wide(data);
    let name_w = value_name.map(to_wide);
    unsafe {
        let mut hkey = null_mut();
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            null(),
            &mut hkey,
            null_mut(),
        );
        if rc != 0 {
            return Err(format!("RegCreateKeyExW({}) failed: {}", subkey, rc));
        }
        let rc2 = RegSetValueExW(
            hkey,
            name_w.as_ref().map(|v| v.as_ptr()).unwrap_or(null()),
            0,
            REG_SZ,
            data_w.as_ptr() as *const u8,
            (data_w.len() * 2) as u32,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return Err(format!("RegSetValueExW({}) failed: {}", subkey, rc2));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Native Win32 file & folder pickers (zero external crate bloat)
// ---------------------------------------------------------------------------

pub fn pick_video_files(owner_hwnd: isize, title: &str) -> Vec<PathBuf> {
    // Filter string must be double-NUL terminated
    let filter_str =
        "Video files (*.mp4;*.mkv;*.mov;*.avi;*.webm;*.flv)\0*.mp4;*.mkv;*.mov;*.avi;*.webm;*.flv\0All files (*.*)\0*.*\0\0";
    let filter_w: Vec<u16> = filter_str.encode_utf16().collect();
    let title_w = to_wide(title);
    let mut file_buf = vec![0u16; 32768];

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner_hwnd as _;
    ofn.lpstrFilter = filter_w.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = title_w.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return Vec::new();
    }

    // Parse single-file or multi-file double-NUL buffer
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0usize;
    while start < file_buf.len() {
        let mut end = start;
        while end < file_buf.len() && file_buf[end] != 0 {
            end += 1;
        }
        if end == start {
            break;
        }
        parts.push(String::from_utf16_lossy(&file_buf[start..end]));
        start = end + 1;
    }

    if parts.is_empty() {
        Vec::new()
    } else if parts.len() == 1 {
        vec![PathBuf::from(&parts[0])]
    } else {
        let dir = PathBuf::from(&parts[0]);
        parts[1..].iter().map(|name| dir.join(name)).collect()
    }
}

pub fn pick_folder(owner_hwnd: isize, title: &str) -> Option<PathBuf> {
    let title_w = to_wide(title);
    unsafe {
        let hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let did_init = hr == 0 || hr == 1;

        let mut bi: BROWSEINFOW = std::mem::zeroed();
        bi.hwndOwner = owner_hwnd as _;
        bi.lpszTitle = title_w.as_ptr();
        bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;

        let pidl = SHBrowseForFolderW(&mut bi);
        let result = if !pidl.is_null() {
            let mut path_buf = [0u16; 1024];
            let ok = SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr());
            CoTaskMemFree(pidl as *const _);
            if ok != 0 {
                let len = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
                if len > 0 {
                    Some(PathBuf::from(String::from_utf16_lossy(&path_buf[..len])))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        if did_init {
            CoUninitialize();
        }
        result
    }
}

/// Checks whether a file path has a supported video container extension.
pub fn is_supported_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            let lower = ext.to_ascii_lowercase();
            SUPPORTED_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// Expands dropped paths (files or folders) into a flat list of supported video files.
pub fn collect_video_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        collect_rec(p, 0, &mut out);
    }
    out
}

fn collect_rec(path: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    if path.is_file() {
        if is_supported_video(path) {
            out.push(path.to_path_buf());
        }
    } else if path.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            let mut sub: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            sub.sort();
            for item in sub {
                collect_rec(&item, depth + 1, out);
            }
        }
    }
}
