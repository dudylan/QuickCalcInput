#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! QuickCalc Input — a desktop counterpart to the "type math, get the result"
//! behaviour of mobile IMEs. While you type an arithmetic expression into any
//! text field, a candidate bar shows the live result; Tab (or `=`) commits it
//! in place of the expression, exactly like picking a suggestion.

mod calc;
#[cfg(target_os = "windows")]
mod candidate;
#[cfg(target_os = "windows")]
mod history;
#[cfg(target_os = "windows")]
mod input_buffer;
#[cfg(target_os = "windows")]
mod replace;
#[cfg(target_os = "windows")]
mod tray;
#[cfg(target_os = "windows")]
mod util;
#[cfg(target_os = "windows")]
mod win_hook;

// Custom window messages shared between the hook thread and the UI thread.
#[cfg(target_os = "windows")]
pub const WM_APP_TRAY: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 1;
#[cfg(target_os = "windows")]
pub const WM_APP_SHOW: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 2;
#[cfg(target_os = "windows")]
pub const WM_APP_HIDE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 3;
#[cfg(target_os = "windows")]
pub const WM_APP_COMMIT: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 4;

#[cfg(target_os = "windows")]
fn main() {
    win_main();
}

#[cfg(not(target_os = "windows"))]
fn main() {
    use std::io::{self, Write};
    println!("QuickCalc Input is a Windows-only application.");
    print!("Try an expression (e.g. (128+256)*2): ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_ok() {
        match calc::evaluate(line.trim()) {
            Some(v) => println!("= {}", calc::format_result(v)),
            None => println!("Invalid expression"),
        }
    }
}

#[cfg(target_os = "windows")]
mod app {
    use crate::util::wide;
    use crate::{candidate, replace, tray, win_hook, WM_APP_COMMIT, WM_APP_HIDE, WM_APP_SHOW, WM_APP_TRAY};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, INVALID_HANDLE_VALUE, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT,
        WPARAM,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, GetCurrentProcessId, OpenProcess, TerminateProcess, PROCESS_TERMINATE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumWindows, GetClassNameW,
        GetMessageW, GetWindowThreadProcessId, MessageBoxW,
        PostQuitMessage, RegisterClassW, SendMessageW, TranslateMessage,
        MB_ICONINFORMATION, MB_OK, MB_TOPMOST, CW_USEDEFAULT, MSG, WM_CLOSE, WM_DESTROY, WNDCLASSW,
    };

    const CLASS_NAME: &str = "QuickCalcMain";
    const INSTANCE_MUTEX: &str = "QuickCalcInput_Instance_Mutex";

    pub fn run() {
        unsafe {
            // Per-monitor-v2 so the candidate bar measures itself correctly
            // on any display without an embedded manifest.
            let _ = windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );

            // Single instance: two copies would install two keyboard hooks and
            // draw two candidate bars on top of each other.
            let mutex_name = crate::util::wide(INSTANCE_MUTEX);
            let mutex = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
            if !mutex.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
                MessageBoxW(
                    std::ptr::null_mut(),
                    wide("QuickCalc Input 已在运行（请查看系统托盘图标）。").as_ptr(),
                    wide("QuickCalc Input").as_ptr(),
                    MB_OK | MB_ICONINFORMATION | MB_TOPMOST,
                );
                return;
            }

            // No v2 instance holds the lock, so any other quickcalc-input
            // process out there is a stale build (pre-single-instance) whose
            // keyboard hooks and candidate bars corrupt input and stack up
            // panels. Shut them all down before installing ours.
            kill_stale_instances();
            close_stale_candidate_windows();
        }

        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let hwnd = match create_message_window(hinstance as isize) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("QuickCalc Input: {e}");
                return;
            }
        };

        if let Err(e) = candidate::create(hinstance as isize) {
            eprintln!("QuickCalc Input: candidate bar unavailable: {e}");
            return;
        }
        if let Err(e) = tray::init(hwnd, hinstance) {
            eprintln!("QuickCalc Input: tray icon unavailable: {e}");
        }
        if let Err(e) = win_hook::install(hwnd) {
            eprintln!("QuickCalc Input: {e}");
            tray::remove();
            return;
        }

        #[cfg(debug_assertions)]
        println!("QuickCalc Input running: type an expression anywhere, Tab or = commits, Esc cancels.");

        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        win_hook::uninstall();
        tray::remove();
        candidate::destroy();
    }

    /// Terminate every other `quickcalc-input.exe` process. Only reachable
    /// when this is the sole v2 instance (mutex check above passed), so the
    /// only possible victims are stale builds left running from before the
    /// single-instance lock existed.
    fn kill_stale_instances() {
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
                return;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
                    if name == "quickcalc-input.exe" && entry.th32ProcessID != GetCurrentProcessId() {
                        let h = OpenProcess(PROCESS_TERMINATE, 0, entry.th32ProcessID);
                        if !h.is_null() {
                            TerminateProcess(h, 0);
                            CloseHandle(h);
                        }
                    }
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);
        }
    }

    /// Close candidate-bar windows left behind by older app instances
    /// (same window class, different process). Their hooks may still run,
    /// but with the bar gone they can no longer draw over ours.
    fn close_stale_candidate_windows() {
        unsafe extern "system" fn enum_proc(hwnd: HWND, _lparam: LPARAM) -> i32 {
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(), 64);
            if n > 0 && &class[..n as usize] == &crate::candidate::CLASS_NAME_UTF16[..] {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                if pid != GetCurrentProcessId() {
                    SendMessageW(hwnd, WM_CLOSE, 0, 0);
                }
            }
            1 // continue enumeration
        }
        unsafe {
            EnumWindows(Some(enum_proc), 0);
        }
    }

    fn create_message_window(hinstance: isize) -> Result<HWND, String> {
        unsafe {
            let cls = crate::util::wide(CLASS_NAME);
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(main_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance as _,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: cls.as_ptr(),
            };
            if RegisterClassW(&wc) == 0 {
                return Err("RegisterClassW failed".into());
            }
            let hwnd = CreateWindowExW(
                0,
                cls.as_ptr(),
                std::ptr::null(),
                0,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance as _,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return Err("CreateWindowExW failed".into());
            }
            Ok(hwnd)
        }
    }

    unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_APP_SHOW => {
                if let Some((expr, result, hint)) = win_hook::take_pending_show() {
                    candidate::show(&expr, &result, &hint);
                }
                0
            }
            WM_APP_HIDE => {
                candidate::hide();
                0
            }
            WM_APP_COMMIT => {
                if let Some((len, result)) = win_hook::take_pending_commit() {
                    candidate::hide();
                    if let Err(e) = replace::replace_preceding_text(len, &result) {
                        #[cfg(debug_assertions)]
                        eprintln!("QuickCalc commit failed: {e}");
                        let _ = e;
                    }
                }
                0
            }
            WM_APP_TRAY => {
                tray::handle_callback(hwnd, lparam as u32);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(target_os = "windows")]
use app::run as win_main;
