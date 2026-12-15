//! The candidate bar: a small topmost popup that mirrors a mobile IME's
//! suggestion strip — `128+256 = 384   Tab 上屏` — floating near the caret
//! (or fixed at the bottom of the screen in resident mode).
//!
//! Layout (history list on top — oldest first, newest adjacent to the live
//! row — live row at the bottom):
//! ```text
//! ┌──────────────────────────┐
//! │ 12*4=48                  │ ← older history
//! │ 1+2=3                    │ ← newest history
//! │ 128+256 = 384   Tab 上屏 │ ← live row
//! └──────────────────────────┘
//! ```
//! History list items support hover highlighting and a persistent
//! "selected" mark on the last resumed entry. Click semantics:
//! - **left**: types the expression at the caret (`1+2`) and restores the
//!   tracking buffer — continue typing `+3`, Tab → `6`;
//! - **right**: types nothing, only restores the tracking buffer — for
//!   resuming in place, where `1+2` still sits before the caret.
//!
//! The window is WS_EX_NOACTIVATE so it never steals focus from the
//! application the user is typing into, WS_EX_TOOLWINDOW so it never
//! appears in the taskbar or Alt+Tab, and WS_EX_LAYERED with a color key so
//! DWM composites it directly — moving/resizing never leaves ghost frames.

use crate::history;
use crate::util::wide;
use crate::{replace, win_hook};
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
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow, GetGUIThreadInfo,
    GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, LoadCursorW,
    RegisterClassW, SetCursor, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
    GUITHREADINFO, HWND_TOPMOST, IDC_ARROW, IDC_HAND, LWA_COLORKEY, SM_CXSCREEN, SM_CYSCREEN,
    SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, WM_CONTEXTMENU,
    WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WNDCLASSW,
};

static CAND_HWND: AtomicIsize = AtomicIsize::new(0);
static LAST_DPI: AtomicU32 = AtomicU32::new(0);
static FONT_REG: AtomicIsize = AtomicIsize::new(0);
static FONT_BOLD: AtomicIsize = AtomicIsize::new(0);
static FONT_SMALL: AtomicIsize = AtomicIsize::new(0);
static CONTENT: Mutex<(String, String, String)> = Mutex::new((String::new(), String::new(), String::new()));
/// Clickable rectangles (window-local) of the history list, set while painting.
static HISTORY_RECTS: Mutex<Vec<(RECT, String)>> = Mutex::new(Vec::new());
/// History entry currently under the mouse (hover highlight).
static HISTORY_HOVER: Mutex<Option<String>> = Mutex::new(None);
/// History entry last resumed via click (persistent selection mark).
static HISTORY_SELECTED: Mutex<Option<String>> = Mutex::new(None);
static LEAVE_TRACKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const CLASS_NAME: &str = "QuickCalcCandidate";
const FONT_FAMILY: &str = "Microsoft YaHei UI";
const BG: u32 = rgb(252, 252, 252);
const BORDER: u32 = rgb(203, 203, 203);
const C_EXPR: u32 = rgb(96, 96, 96);
const C_RESULT: u32 = rgb(16, 16, 16);
const C_HINT: u32 = rgb(165, 165, 165);
const C_HISTORY: u32 = rgb(130, 130, 130);
const C_HISTORY_HOVER: u32 = rgb(60, 60, 60);
const C_HISTORY_SELECTED: u32 = rgb(16, 90, 178);
const HOVER_BG: u32 = rgb(238, 240, 244);
const SELECTED_BG: u32 = rgb(222, 234, 252);
/// Fill color of the non-panel area; made transparent via a layered-window
/// color key so the bar can have rounded corners without SetWindowRgn
/// (which interacts badly with frequent move+resize).
const KEYCOLOR: u32 = rgb(255, 0, 254);
const HIST_ITEM_GAP: i32 = 8; // vertical gap between history rows
const HIST_CLICK_PAD: i32 = 6; // extra clickable padding around each entry
const HIST_MAX_CHARS: usize = 24; // display truncation per entry

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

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

/// Whether a screen-space point lies inside the visible candidate bar.
/// The mouse hook uses this to exempt panel clicks from "discard on click".
pub fn contains_point(pt: POINT) -> bool {
    let hwnd = CAND_HWND.load(Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            return false;
        }
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetWindowRect(hwnd, &mut r) == 0 {
            return false;
        }
        pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
    }
}

/// Show the candidate bar for `expr` = `result`, positioned near the caret
/// (transient modes) or fixed at the bottom center (resident mode).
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
        let gap = (6.0 * scale) as i32;

        let hdc = GetDC(hwnd);
        // History block on top (one row per entry, vertical list).
        let (hist_h, hist_rects) = layout_history(hdc, pad_x, pad_y);
        let hist_widest = hist_rects.iter().map(|r| r.0.right).max().unwrap_or(0);

        // Live row at the bottom.
        let live_y = pad_y + hist_h + if hist_h > 0 { gap } else { 0 };
        let mut live_w = pad_x * 2;
        let mut live_h = 0;
        for (text, _color, bold) in segments(&expr, &result, hint) {
            let (cx, cy) = measure(hdc, text, font_for(bold));
            live_w += cx;
            live_h = live_h.max(cy);
        }

        let width = live_w.max(hist_widest + pad_x);
        let height = live_y - pad_y + live_h + pad_y;
        let _ = (hist_rects, hist_widest); // rects are (re)computed while painting
        ReleaseDC(hwnd, hdc);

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

fn font_small() -> isize {
    FONT_SMALL.load(Ordering::Relaxed)
}

fn ensure_fonts(dpi: u32) {
    if LAST_DPI.load(Ordering::Relaxed) == dpi && FONT_REG.load(Ordering::Relaxed) != 0 {
        return;
    }
    unsafe {
        let height = -((dpi as i32 * 15) / 72); // 15 pt, negative = char height
        let small = -((dpi as i32 * 12) / 72); // 12 pt for the history row
        let face = wide(FONT_FAMILY);
        let old_reg = FONT_REG.swap(make_font(height, FW_NORMAL as i32, face.as_ptr()) as isize, Ordering::Relaxed);
        let old_bold = FONT_BOLD.swap(make_font(height, FW_BOLD as i32, face.as_ptr()) as isize, Ordering::Relaxed);
        let old_small = FONT_SMALL.swap(make_font(small, FW_NORMAL as i32, face.as_ptr()) as isize, Ordering::Relaxed);
        for old in [old_reg, old_bold, old_small] {
            if old != 0 {
                DeleteObject(old as _);
            }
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

/// `1+2` displayed as `1+2=3`, truncated to `HIST_MAX_CHARS` for layout.
fn display_text(expr: &str) -> String {
    let full = match crate::calc::evaluate(expr).map(crate::calc::format_result) {
        Some(r) => format!("{expr}={r}"),
        None => expr.to_string(),
    };
    let chars: Vec<char> = full.chars().collect();
    if chars.len() > HIST_MAX_CHARS {
        let head: String = chars[..HIST_MAX_CHARS - 1].iter().collect();
        format!("{head}…")
    } else {
        full
    }
}

/// Lay out history entries as a vertical list starting at (x, y) with the
/// small font, oldest at the top and the newest adjacent to the live row.
/// Returns (total block height, clickable rects with the full expressions).
unsafe fn layout_history(hdc: HDC, x: i32, y: i32) -> (i32, Vec<(RECT, String)>) {
    let mut entries = history::snapshot(); // newest first
    entries.reverse(); // display oldest first
    let mut rects = Vec::new();
    let mut cy = y;
    let mut block_h = 0;
    for expr in entries {
        let disp = display_text(&expr);
        let (w, h) = measure(hdc, &disp, font_small());
        rects.push((
            RECT { left: x - HIST_CLICK_PAD, top: cy, right: x + w + HIST_CLICK_PAD, bottom: cy + h },
            expr,
        ));
        cy += h + HIST_ITEM_GAP;
        block_h += h + HIST_ITEM_GAP;
    }
    (block_h, rects)
}

/// Anchor below the caret when available, else fixed at the bottom-center of
/// the screen like a resident IME bar (常驻). Clamped into the nearest
/// monitor's work area either way.
unsafe fn locate(width: i32, height: i32) -> (i32, i32) {
    let resident = win_hook::mode() == win_hook::MODE_ALWAYS;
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
    // Left click: type the expression at the caret and resume tracking.
    // Right click: restore tracking without typing anything (resume in
    // place, where the expression still sits before the caret).
    if msg == WM_LBUTTONDOWN {
        handle_history_click(lparam, true);
        return 0;
    }
    if msg == WM_RBUTTONDOWN || msg == WM_CONTEXTMENU {
        if msg == WM_RBUTTONDOWN {
            handle_history_click(lparam, false);
        }
        return 0; // suppress the default context menu
    }
    if msg == WM_MOUSEMOVE {
        handle_mouse_move(hwnd, lparam);
        return 0;
    }
    if msg == WM_MOUSELEAVE {
        LEAVE_TRACKED.store(false, Ordering::SeqCst);
        if HISTORY_HOVER.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_ARROW));
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Hover tracking for the history list: highlight the entry under the
/// mouse and switch to a hand cursor while over clickable rows.
unsafe fn handle_mouse_move(hwnd: HWND, lparam: LPARAM) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    let hit = HISTORY_RECTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|(_, expr)| expr.clone());

    let changed = {
        let mut hover = HISTORY_HOVER.lock().unwrap_or_else(|e| e.into_inner());
        let same = hover.as_ref() == hit.as_ref();
        *hover = hit.clone();
        !same
    };
    if changed {
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }

    let over_list = hit.is_some();
    SetCursor(LoadCursorW(
        std::ptr::null_mut(),
        if over_list { IDC_HAND } else { IDC_ARROW },
    ));

    if over_list && !LEAVE_TRACKED.swap(true, Ordering::SeqCst) {
        let mut tme: TRACKMOUSEEVENT = std::mem::zeroed();
        tme.cbSize = size_of::<TRACKMOUSEEVENT>() as u32;
        tme.dwFlags = TME_LEAVE;
        tme.hwndTrack = hwnd;
        TrackMouseEvent(&mut tme);
    }
}

/// Click on a history entry:
/// - left button: type `1+2` at the caret and restore the tracking buffer
///   to continue the calculation;
/// - right button: restore the tracking buffer without typing anything
///   (resume in place, where `1+2` still sits before the caret).
unsafe fn handle_history_click(lparam: LPARAM, type_at_caret: bool) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    let hit = HISTORY_RECTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|(_, expr)| expr.clone());
    let Some(expr) = hit else { return };

    let typed_ok = !type_at_caret || replace::replace_preceding_text(0, &expr).is_ok();
    if typed_ok {
        win_hook::restore_buffer(&expr);
        *HISTORY_SELECTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(expr);
    }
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

    // 3. History block on top (vertical list, hover + selection styles).
    let pad_x = 12;
    let pad_y = 9;
    let gap = 6;
    let (hist_h, hist_rects) = layout_history(hdc, pad_x, pad_y);
    let hover = HISTORY_HOVER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let selected = HISTORY_SELECTED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (r, expr) in &hist_rects {
        let is_selected = selected.as_ref() == Some(expr);
        let is_hovered = hover.as_ref() == Some(expr);
        if is_selected || is_hovered {
            let bg = CreateSolidBrush(if is_selected { SELECTED_BG } else { HOVER_BG });
            FillRect(hdc, r, bg);
            DeleteObject(bg as _);
        }
        let text_color = if is_selected {
            C_HISTORY_SELECTED
        } else if is_hovered {
            C_HISTORY_HOVER
        } else {
            C_HISTORY
        };
        let disp = display_text(expr);
        SelectObject(hdc, font_small() as _);
        SetTextColor(hdc, text_color);
        let wchars: Vec<u16> = disp.encode_utf16().collect();
        TextOutW(hdc, r.left + HIST_CLICK_PAD, r.top, wchars.as_ptr(), wchars.len() as i32);
    }
    *HISTORY_RECTS.lock().unwrap_or_else(|e| e.into_inner()) = hist_rects;

    // 4. Live row at the bottom.
    let live_y = pad_y + hist_h + if hist_h > 0 { gap } else { 0 };
    let mut x = pad_x;
    for (text, color, bold) in segments(&expr, &result, &hint) {
        let font = font_for(bold);
        let (cx, _cy) = measure(hdc, text, font);
        SelectObject(hdc, font as _);
        SetTextColor(hdc, color);
        let wchars: Vec<u16> = text.encode_utf16().collect();
        TextOutW(hdc, x, live_y, wchars.as_ptr(), wchars.len() as i32);
        x += cx;
    }

    // 5. Thin rounded border on top of the flat background.
    let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    let pen = CreatePen(PS_SOLID, 1, BORDER);
    let old_pen = SelectObject(hdc, pen);
    RoundRect(hdc, 0, 0, w - 1, h - 1, radius, radius);
    SelectObject(hdc, old_pen);
    DeleteObject(pen as _);
    SelectObject(hdc, old_brush);

    EndPaint(hwnd, &ps);
}
