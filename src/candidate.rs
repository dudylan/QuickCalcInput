//! The candidate bar: a small topmost popup that mirrors a mobile IME's
//! suggestion strip — `128+256 = 384   Tab 上屏` — floating near the caret
//! (or at the bottom of the screen when the focused control exposes no
//! caret via the classic Win32 caret API).
//!
//! The window is WS_EX_NOACTIVATE so it never steals focus from the
//! application the user is typing into, and WS_EX_TOOLWINDOW so it never
//! appears in the taskbar or Alt+Tab.

use crate::util::wide;
use std::sync::{
    atomic::{AtomicIsize, AtomicU32, Ordering},
    Mutex,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush,
    DeleteObject, EndPaint, FillRgn, FillRect, GetDC, GetMonitorInfoW, GetStockObject,
    GetTextExtentPoint32W, InvalidateRect,
    MonitorFromPoint, ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor,
    TextOutW, COLOR_WINDOW, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, FW_BOLD, FW_NORMAL, MONITORINFO, MONITOR_DEFAULTTONEAREST, NULL_BRUSH,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, TRANSPARENT, HDC, HFONT,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow, GetGUIThreadInfo,
    GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, LoadCursorW, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowPos, ShowWindow, GUITHREADINFO, HWND_TOPMOST, IDC_ARROW,
    LWA_COLORKEY, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, WM_PAINT,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WNDCLASSW,
};

static CAND_HWND: AtomicIsize = AtomicIsize::new(0);
static LAST_DPI: AtomicU32 = AtomicU32::new(0);
static FONT_REG: AtomicIsize = AtomicIsize::new(0);
static FONT_BOLD: AtomicIsize = AtomicIsize::new(0);
static CONTENT: Mutex<(String, String, String)> = Mutex::new((String::new(), String::new(), String::new()));

const CLASS_NAME: &str = "QuickCalcCandidate";
/// Same name as UTF-16, so startup can find stale bars from older instances.
pub const CLASS_NAME_UTF16: [u16; 18] = {
    let src = b"QuickCalcCandidate";
    let mut out = [0u16; 18];
    let mut i = 0;
    while i < src.len() {
        out[i] = src[i] as u16;
        i += 1;
    }
    out
};
const FONT_FAMILY: &str = "Microsoft YaHei UI";
const BG: u32 = rgb(252, 252, 252);
const BORDER: u32 = rgb(203, 203, 203);
/// Fill color of the non-panel area; made transparent via a layered-window
/// color key so the bar can have rounded corners without SetWindowRgn
/// (which interacts badly with frequent move+resize — see repaint notes).
const KEYCOLOR: u32 = rgb(255, 0, 254);
const C_EXPR: u32 = rgb(96, 96, 96);
const C_RESULT: u32 = rgb(16, 16, 16);
const C_HINT: u32 = rgb(165, 165, 165);

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

/// Create (but do not show) the candidate window.
pub fn create(hinstance: isize) -> Result<(), String> {
    unsafe {
        let cls = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(cand_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance as _,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: ((COLOR_WINDOW + 1) as isize) as _,
            lpszMenuName: std::ptr::null(),
            lpszClassName: cls.as_ptr(),
        };
        if RegisterClassW(&wc) == 0 {
            return Err("RegisterClassW(candidate) failed".into());
        }

        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
            cls.as_ptr(),
            std::ptr::null(),
            WS_POPUP,
            0,
            0,
            10,
            10,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance as _,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err("CreateWindowExW(candidate) failed".into());
        }
        // Everything painted in KEYCOLOR becomes see-through: layered windows
        // are composited by DWM directly, so moving/resizing them never leaves
        // ghost frames of previous states on the desktop.
        SetLayeredWindowAttributes(hwnd, KEYCOLOR, 0, LWA_COLORKEY);
        CAND_HWND.store(hwnd as isize, Ordering::SeqCst);
        ShowWindow(hwnd, SW_HIDE);
    }
    Ok(())
}

pub fn destroy() {
    let hwnd = CAND_HWND.swap(0, Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            DestroyWindow(hwnd as HWND);
        }
    }
}

/// Show the candidate bar for `expr` = `result`, positioned near the caret.
pub fn show(expr: &str, result: &str, hint: &str) {
    let hwnd = CAND_HWND.load(Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        return;
    }
    *CONTENT.lock().unwrap_or_else(|e| e.into_inner()) =
        (expr.to_string(), result.to_string(), hint.to_string());

    unsafe {
        let dpi = {
            let d = GetDpiForWindow(hwnd);
            if d == 0 { 96 } else { d }
        };
        ensure_fonts(dpi);
        let scale = dpi as f32 / 96.0;
        let pad_x = (12.0 * scale) as i32;
        let pad_y = (9.0 * scale) as i32;

        let hdc = GetDC(hwnd);
        let mut width = pad_x * 2;
        let mut text_h = 0;
        for (text, _color, bold) in segments(&expr, &result, hint) {
            let (cx, cy) = measure(hdc, text, font_for(bold));
            width += cx;
            text_h = text_h.max(cy);
        }
        ReleaseDC(hwnd, hdc);
        let height = text_h + pad_y * 2;

        let (x, y) = locate(width, height);
        SetWindowPos(hwnd, HWND_TOPMOST, x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

pub fn hide() {
    let hwnd = CAND_HWND.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Visual segments of the bar; empty segments are omitted entirely.
fn segments<'a>(expr: &'a str, result: &'a str, hint: &'a str) -> Vec<(&'a str, u32, bool)> {
    let mut segs = vec![(expr, C_EXPR, false)];
    if !result.is_empty() {
        segs.push(("  =  ", C_HINT, false));
        segs.push((result, C_RESULT, true));
    }
    if !hint.is_empty() {
        segs.push(("      ", C_HINT, false));
        segs.push((hint, C_HINT, false));
    }
    segs
}

fn font_for(bold: bool) -> isize {
    if bold {
        FONT_BOLD.load(Ordering::Relaxed)
    } else {
        FONT_REG.load(Ordering::Relaxed)
    }
}

fn ensure_fonts(dpi: u32) {
    if LAST_DPI.load(Ordering::Relaxed) == dpi && FONT_REG.load(Ordering::Relaxed) != 0 {
        return;
    }
    unsafe {
        let height = -((dpi as i32 * 15) / 72); // 15 pt, negative = char height
        let face = wide(FONT_FAMILY);
        let old_reg = FONT_REG.swap(make_font(height, FW_NORMAL as i32, face.as_ptr()) as isize, Ordering::Relaxed);
        let old_bold = FONT_BOLD.swap(make_font(height, FW_BOLD as i32, face.as_ptr()) as isize, Ordering::Relaxed);
        if old_reg != 0 {
            DeleteObject(old_reg as _);
        }
        if old_bold != 0 {
            DeleteObject(old_bold as _);
        }
        LAST_DPI.store(dpi, Ordering::Relaxed);
    }
}

unsafe fn make_font(height: i32, weight: i32, face: *const u16) -> HFONT {
    CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        DEFAULT_PITCH as u32,
        face,
    )
}

unsafe fn measure(hdc: HDC, text: &str, font: isize) -> (i32, i32) {
    let w: Vec<u16> = text.encode_utf16().collect();
    let mut size = SIZE { cx: 0, cy: 0 };
    let old = SelectObject(hdc, font as _);
    GetTextExtentPoint32W(hdc, w.as_ptr(), w.len() as i32, &mut size);
    SelectObject(hdc, old);
    (size.cx, size.cy)
}

/// Anchor: below the caret for transient (唤起) modes, else fixed at the
/// bottom-center of the screen like a resident IME bar (常驻). Clamped into
/// the nearest monitor's work area either way.
unsafe fn locate(width: i32, height: i32) -> (i32, i32) {
    let resident = crate::win_hook::mode() == crate::win_hook::MODE_ALWAYS;
    let mut anchor = None;
    if !resident {
        anchor = caret_anchor().map(|(x, y)| POINT { x, y: y + 3 });
    }
    let mut anchor = anchor.unwrap_or_else(|| {
        let cx = GetSystemMetrics(SM_CXSCREEN);
        let cy = GetSystemMetrics(SM_CYSCREEN);
        POINT { x: (cx - width) / 2, y: cy - height - 64 }
    });

    let hmon = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(hmon, &mut mi) != 0 {
        anchor.x = anchor.x.max(mi.rcWork.left).min(mi.rcWork.right - width);
        anchor.y = anchor.y.max(mi.rcWork.top).min(mi.rcWork.bottom - height);
    }
    (anchor.x, anchor.y)
}

/// Caret position of the foreground thread, in screen coordinates, if the
/// focused control uses the classic Win32 caret (most native edit controls).
unsafe fn caret_anchor() -> Option<(i32, i32)> {
    let fg = GetForegroundWindow();
    if fg.is_null() {
        return None;
    }
    let mut pid = 0u32;
    let tid = GetWindowThreadProcessId(fg, &mut pid);
    if tid == 0 {
        return None;
    }
    let mut gti: GUITHREADINFO = std::mem::zeroed();
    gti.cbSize = size_of::<GUITHREADINFO>() as u32;
    if GetGUIThreadInfo(tid, &mut gti) == 0 || gti.hwndCaret.is_null() {
        return None;
    }
    let mut pt = POINT { x: gti.rcCaret.left, y: gti.rcCaret.bottom };
    if ClientToScreen(gti.hwndCaret, &mut pt) == 0 {
        return None;
    }
    Some((pt.x, pt.y))
}

unsafe extern "system" fn cand_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_PAINT {
        paint(hwnd);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }

    let (expr, result, hint) = CONTENT.lock().unwrap_or_else(|e| e.into_inner()).clone();

    let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetWindowRect(hwnd, &mut rect);
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;

    // 1. Fill everything with the color key — those pixels become invisible.
    let key_brush = CreateSolidBrush(KEYCOLOR);
    FillRect(hdc, &rect, key_brush);
    DeleteObject(key_brush as _);

    // 2. Rounded white panel over it (radius ~12pt at 96 dpi).
    let dpi = GetDpiForWindow(hwnd);
    let radius = ((if dpi == 0 { 96 } else { dpi }) * 12 / 96) as i32;
    let panel = CreateRoundRectRgn(0, 0, w, h, radius, radius);
    let bg = CreateSolidBrush(BG);
    FillRgn(hdc, panel, bg);
    DeleteObject(bg as _);
    DeleteObject(panel as _);

    SetBkMode(hdc, TRANSPARENT as i32);

    let mut x = 12;
    for (text, color, bold) in segments(&expr, &result, &hint) {
        let font = font_for(bold);
        let (cx, cy) = measure(hdc, text, font);
        SelectObject(hdc, font as _);
        SetTextColor(hdc, color);
        let wchars: Vec<u16> = text.encode_utf16().collect();
        TextOutW(hdc, x, (h - cy) / 2, wchars.as_ptr(), wchars.len() as i32);
        x += cx;
    }

    // Thin rounded border on top of the flat background.
    let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    let pen = CreatePen(PS_SOLID, 1, BORDER);
    let old_pen = SelectObject(hdc, pen);
    RoundRect(hdc, 0, 0, w - 1, h - 1, radius, radius);
    SelectObject(hdc, old_pen);
    DeleteObject(pen as _);
    SelectObject(hdc, old_brush);

    EndPaint(hwnd, &ps);
}
