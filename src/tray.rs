//! Tray icon: left click toggles enabled/paused, right click opens the menu
//! (enabled, autostart, exit). Autostart is persisted in
//! HKCU\Software\Microsoft\Windows\CurrentVersion\Run — that registry value
//! *is* the setting, so no extra config file is needed.

use crate::history;
use crate::util::wide;
use crate::win_hook;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NOTIFYICONDATAW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, DestroyMenu, DestroyWindow, GetCursorPos,
    LoadImageW, PostMessageW, SetForegroundWindow, TrackPopupMenu, HICON, IMAGE_ICON,
    MF_BYCOMMAND, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
};

static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

const ICON_ID: u32 = 1;
const ID_ENABLE: usize = 100;
const ID_AUTOSTART: usize = 101;
const ID_EXIT: usize = 102;
const ID_MODE_ALWAYS: usize = 110;
const ID_MODE_HOTKEY: usize = 111;
const ID_MODE_OPERATOR: usize = 112;
const ID_FORMAT_RESULT: usize = 120;
const ID_FORMAT_FULL: usize = 121;
const ID_HIST_1: usize = 130;
const ID_HIST_3: usize = 131;
const ID_HIST_5: usize = 132;
const ID_HIST_10: usize = 133;

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const CONFIG_SUBKEY: &str = "Software\\QuickCalcInput";
const VALUE_NAME: &str = "QuickCalcInput";
const MODE_VALUE_NAME: &str = "Mode";
const FORMAT_VALUE_NAME: &str = "CommitFormat";
const HISTMAX_VALUE_NAME: &str = "HistoryMax";

pub fn init(hwnd: HWND, hinstance: HINSTANCE) -> Result<(), String> {
    // Restore persisted settings before the hook starts.
    win_hook::set_mode(load_mode());
    win_hook::set_commit_format(load_commit_format());
    history::set_max(load_history_max());
    unsafe {
        let icon = create_calc_icon(hinstance);
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = ICON_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = crate::WM_APP_TRAY;
        nid.hIcon = icon;
        copy_tip(&tip_text(), &mut nid.szTip);

        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            return Err("Shell_NotifyIconW(NIM_ADD) failed".into());
        }
        TRAY_HWND.store(hwnd as isize, Ordering::SeqCst);
    }
    Ok(())
}

pub fn remove() {
    let hwnd = TRAY_HWND.swap(0, Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = ICON_ID;
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Handle the tray callback message (`lparam` carries the mouse event).
pub fn handle_callback(hwnd: HWND, mouse_msg: u32) {
    match mouse_msg {
        WM_LBUTTONUP => {
            win_hook::set_enabled(!win_hook::is_enabled());
            update_tip();
        }
        WM_RBUTTONUP => popup_menu(hwnd),
        _ => {}
    }
}

fn tip_text() -> String {
    if win_hook::is_enabled() {
        let mode_hint = match win_hook::mode() {
            win_hook::MODE_HOTKEY => "Ctrl+Alt+Q 开启计算会话",
            win_hook::MODE_OPERATOR => "输入运算符后显示候选",
            _ => "输入算式后按 Tab 或 = 上屏",
        };
        format!("QuickCalc Input 运行中：{mode_hint}")
    } else {
        "QuickCalc Input 已暂停（左键点击图标恢复）".into()
    }
}

fn update_tip() {
    let hwnd = TRAY_HWND.load(Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = ICON_ID;
        nid.uFlags = NIF_TIP;
        copy_tip(&tip_text(), &mut nid.szTip);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn copy_tip(text: &str, dest: &mut [u16]) {
    let chars: Vec<u16> = text.encode_utf16().take(dest.len() - 1).collect();
    dest[..chars.len()].copy_from_slice(&chars);
    dest[chars.len()] = 0;
}

fn popup_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let enabled = win_hook::is_enabled();
        let autostart = autostart_enabled();
        let mode = win_hook::mode();
        let fmt = win_hook::commit_format();

        AppendMenuW(menu, MF_STRING | MF_BYCOMMAND | flag_if(enabled), ID_ENABLE, wide("启用").as_ptr());

        // 唤起方式 submenu.
        let submenu = CreatePopupMenu();
        if !submenu.is_null() {
            AppendMenuW(submenu, MF_STRING | MF_BYCOMMAND | flag_if(mode == win_hook::MODE_ALWAYS), ID_MODE_ALWAYS, wide("常驻").as_ptr());
            AppendMenuW(submenu, MF_STRING | MF_BYCOMMAND | flag_if(mode == win_hook::MODE_HOTKEY), ID_MODE_HOTKEY, wide("快捷键唤起 (Ctrl+Alt+Q)").as_ptr());
            AppendMenuW(submenu, MF_STRING | MF_BYCOMMAND | flag_if(mode == win_hook::MODE_OPERATOR), ID_MODE_OPERATOR, wide("按运算符唤起").as_ptr());
            AppendMenuW(menu, MF_POPUP | MF_BYCOMMAND, submenu as usize, wide("唤起方式").as_ptr());
        }

        // 上屏格式 submenu.
        let fmt_menu = CreatePopupMenu();
        if !fmt_menu.is_null() {
            AppendMenuW(fmt_menu, MF_STRING | MF_BYCOMMAND | flag_if(fmt == win_hook::COMMIT_FORMAT_RESULT), ID_FORMAT_RESULT, wide("仅结果（1+2 → 3）").as_ptr());
            AppendMenuW(fmt_menu, MF_STRING | MF_BYCOMMAND | flag_if(fmt == win_hook::COMMIT_FORMAT_FULL), ID_FORMAT_FULL, wide("算式=结果（1+2 → 1+2=3）").as_ptr());
            AppendMenuW(menu, MF_POPUP | MF_BYCOMMAND, fmt_menu as usize, wide("上屏格式").as_ptr());
        }

        // 历史条数 submenu.
        let hist_menu = CreatePopupMenu();
        if !hist_menu.is_null() {
            let cur = history::max_entries();
            AppendMenuW(hist_menu, MF_STRING | MF_BYCOMMAND | flag_if(cur == 1), ID_HIST_1, wide("1 条").as_ptr());
            AppendMenuW(hist_menu, MF_STRING | MF_BYCOMMAND | flag_if(cur == 3), ID_HIST_3, wide("3 条").as_ptr());
            AppendMenuW(hist_menu, MF_STRING | MF_BYCOMMAND | flag_if(cur == 5), ID_HIST_5, wide("5 条").as_ptr());
            AppendMenuW(hist_menu, MF_STRING | MF_BYCOMMAND | flag_if(cur == 10), ID_HIST_10, wide("10 条").as_ptr());
            AppendMenuW(menu, MF_POPUP | MF_BYCOMMAND, hist_menu as usize, wide("历史条数").as_ptr());
        }

        AppendMenuW(
            menu,
            MF_STRING | MF_BYCOMMAND | flag_if(autostart),
            ID_AUTOSTART,
            wide("开机自启").as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR | MF_BYCOMMAND, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING | MF_BYCOMMAND, ID_EXIT, wide("退出").as_ptr());

        // A tray-created window is not foreground: TrackPopupMenu dismisses
        // instantly unless we claim foreground first (and settle with WM_NULL).
        SetForegroundWindow(hwnd);
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);

        match cmd as usize {
            ID_ENABLE => {
                win_hook::set_enabled(!win_hook::is_enabled());
                update_tip();
            }
            ID_MODE_ALWAYS | ID_MODE_HOTKEY | ID_MODE_OPERATOR => {
                let new_mode = match cmd as usize {
                    ID_MODE_HOTKEY => win_hook::MODE_HOTKEY,
                    ID_MODE_OPERATOR => win_hook::MODE_OPERATOR,
                    _ => win_hook::MODE_ALWAYS,
                };
                win_hook::set_mode(new_mode);
                save_mode(new_mode);
                update_tip();
            }
            ID_FORMAT_RESULT | ID_FORMAT_FULL => {
                let new_fmt = match cmd as usize {
                    ID_FORMAT_FULL => win_hook::COMMIT_FORMAT_FULL,
                    _ => win_hook::COMMIT_FORMAT_RESULT,
                };
                win_hook::set_commit_format(new_fmt);
                save_commit_format(new_fmt);
            }
            ID_HIST_1 | ID_HIST_3 | ID_HIST_5 | ID_HIST_10 => {
                let n = match cmd as usize {
                    ID_HIST_1 => 1,
                    ID_HIST_3 => 3,
                    ID_HIST_5 => 5,
                    _ => 10,
                };
                history::set_max(n);
                write_reg_string(CONFIG_SUBKEY, HISTMAX_VALUE_NAME, &n.to_string());
            }
            ID_AUTOSTART => {
                let new_state = !autostart_enabled();
                set_autostart(new_state);
                update_tip();
            }
            ID_EXIT => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

fn flag_if(on: bool) -> u32 {
    if on {
        MF_CHECKED
    } else {
        0
    }
}

/// The app icon: loaded from the exe's embedded resources (build.rs puts
/// assets/app.ico at resource ID 1), DPI-scaled for the tray. Falls back to
/// a tiny monochrome "=" if resource loading fails.
unsafe fn create_calc_icon(hinstance: HINSTANCE) -> HICON {
    load_embedded_icon(hinstance).unwrap_or_else(|| draw_fallback_icon(hinstance))
}

unsafe fn load_embedded_icon(hinstance: HINSTANCE) -> Option<HICON> {
    let dpi = GetDpiForSystem();
    let size: i32 = if dpi >= 144 {
        32
    } else if dpi >= 120 {
        24
    } else {
        16
    };
    let h = LoadImageW(hinstance, 1 as _, IMAGE_ICON, size, size, 0);
    if h.is_null() {
        None
    } else {
        Some(h as HICON)
    }
}

/// A tiny monochrome "=" icon, drawn at runtime.
unsafe fn draw_fallback_icon(hinstance: HINSTANCE) -> HICON {
    let and_bits = [0u8; 32]; // fully opaque XOR plane
    let mut xor_bits = [0u8; 32];
    for row in [4usize, 5, 6, 9, 10, 11] {
        xor_bits[row * 2] = 0x3E; // columns 2..8
        xor_bits[row * 2 + 1] = 0xFC; // columns 8..14
    }
    CreateIcon(hinstance, 16, 16, 1, 1, and_bits.as_ptr(), xor_bits.as_ptr())
}

fn autostart_enabled() -> bool {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let subkey = wide(RUN_SUBKEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return false;
        }
        let name = wide(VALUE_NAME);
        let mut ty = 0u32;
        let mut buf = [0u16; 128];
        let mut cb = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            &mut ty,
            buf.as_mut_ptr() as *mut u8,
            &mut cb,
        ) == 0;
        RegCloseKey(key);
        ok
    }
}

fn set_autostart(on: bool) {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let subkey = wide(RUN_SUBKEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut key) != 0 {
            return;
        }
        let name = wide(VALUE_NAME);
        if on {
            if let Some(path) = current_exe_path() {
                let data = wide(&path);
                RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr() as *const u8,
                    (data.len() * 2) as u32,
                );
            }
        } else {
            // Missing value is fine when disabling.
            RegDeleteValueW(key, name.as_ptr());
        }
        RegCloseKey(key);
    }
}

/// Load the persisted activation mode (default: 常驻).
fn load_mode() -> u8 {
    match read_reg_string(CONFIG_SUBKEY, MODE_VALUE_NAME).as_deref() {
        Some("hotkey") => win_hook::MODE_HOTKEY,
        Some("operator") => win_hook::MODE_OPERATOR,
        _ => win_hook::MODE_ALWAYS,
    }
}

fn save_mode(mode: u8) {
    let text = match mode {
        win_hook::MODE_HOTKEY => "hotkey",
        win_hook::MODE_OPERATOR => "operator",
        _ => "always",
    };
    write_reg_string(CONFIG_SUBKEY, MODE_VALUE_NAME, text);
}

/// Load the persisted commit format (default: 仅结果).
fn load_commit_format() -> u8 {
    match read_reg_string(CONFIG_SUBKEY, FORMAT_VALUE_NAME).as_deref() {
        Some("full") => win_hook::COMMIT_FORMAT_FULL,
        _ => win_hook::COMMIT_FORMAT_RESULT,
    }
}

fn save_commit_format(fmt: u8) {
    let text = match fmt {
        win_hook::COMMIT_FORMAT_FULL => "full",
        _ => "result",
    };
    write_reg_string(CONFIG_SUBKEY, FORMAT_VALUE_NAME, text);
}

/// Load the persisted history capacity (default: 3).
fn load_history_max() -> usize {
    match read_reg_string(CONFIG_SUBKEY, HISTMAX_VALUE_NAME).as_deref().and_then(|s| s.parse::<usize>().ok()) {
        Some(n @ 1..=10) => n,
        _ => 3,
    }
}

fn read_reg_string(subkey: &str, value_name: &str) -> Option<String> {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let subkey_w = wide(subkey);
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return None;
        }
        let name = wide(value_name);
        let mut ty = 0u32;
        let mut buf = [0u16; 64];
        let mut cb = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            &mut ty,
            buf.as_mut_ptr() as *mut u8,
            &mut cb,
        ) == 0;
        RegCloseKey(key);
        if !ok || cb < 2 {
            return None;
        }
        let chars = &buf[..(cb as usize / 2).min(buf.len())];
        let len = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
        Some(String::from_utf16_lossy(&chars[..len]))
    }
}

fn write_reg_string(subkey: &str, value_name: &str, data: &str) {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let subkey_w = wide(subkey);
        let mut disposition = 0u32;
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            0, // REG_OPTION_NON_BACKUP
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            &mut disposition,
        ) != 0
        {
            return;
        }
        let name = wide(value_name);
        let payload = wide(data);
        RegSetValueExW(
            key,
            name.as_ptr(),
            0,
            REG_SZ,
            payload.as_ptr() as *const u8,
            (payload.len() * 2) as u32,
        );
        RegCloseKey(key);
    }
}

fn current_exe_path() -> Option<String> {
    let mut buf = [0u16; 1024];
    let len =
        unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len == buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len]))
}
