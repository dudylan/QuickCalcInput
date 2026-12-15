//! Low-level keyboard and mouse hooks.
//!
//! The keyboard hook classifies keystrokes against the US keyboard layout
//! (see `classify`) and maintains an arithmetic expression buffer. While the
//! buffer holds a valid expression the UI thread shows the candidate bar;
//! Tab (or an unshifted `=`) commits it. Every key the hook cannot
//! confidently attribute to the expression — letters, space, Enter, arrows,
//! any Ctrl/Alt/Win combination, mouse clicks — resets the buffer, so a
//! commit can never delete text the user typed outside of it.
//!
//! Three activation modes govern when the candidate bar may appear:
//! - `MODE_ALWAYS`   (常驻): track keys everywhere, as fast as possible.
//! - `MODE_HOTKEY`   (快捷键唤起): only after the user presses Ctrl+Alt+Q,
//!   which opens a one-shot "calculation session" (ended by commit, Esc,
//!   any unrelated key or another Ctrl+Alt+Q).
//! - `MODE_OPERATOR` (按运算符唤起): the bar first appears the moment an
//!   operator is pressed (`128+` shows `128+ = …`), and fills in the result
//!   as the expression becomes valid.
//!
//! The hook never calls SendInput, UIA or anything slow synchronously: it
//! only mutates the buffer and posts a message to the UI thread, then calls
//! the next hook immediately. Show requests are coalesced: at most one
//! WM_APP_SHOW is queued at a time and its payload slot always holds the
//! newest content, so fast typing can never stack up redraws.

use crate::calc;
use crate::history;
use crate::input_buffer::InputBuffer;
use crate::{WM_APP_COMMIT, WM_APP_HIDE, WM_APP_SHOW};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_ADD, VK_BACK, VK_CAPITAL, VK_CONTROL, VK_DECIMAL, VK_DIVIDE, VK_ESCAPE,
    VK_LSHIFT, VK_LWIN, VK_MENU, VK_MULTIPLY, VK_NUMLOCK, VK_NUMPAD0, VK_NUMPAD9, VK_OEM_2,
    VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_RSHIFT, VK_RWIN, VK_SCROLL, VK_SHIFT, VK_SUBTRACT,
    VK_TAB,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSLLHOOKSTRUCT, PostMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
};

pub const MODE_ALWAYS: u8 = 0;
pub const MODE_HOTKEY: u8 = 1;
pub const MODE_OPERATOR: u8 = 2;

/// Commit format: what gets typed into the text field on Tab/=.
pub const COMMIT_FORMAT_RESULT: u8 = 0; // 1+2  -> 3
pub const COMMIT_FORMAT_FULL: u8 = 1; // 1+2 -> 1+2=3

const DEFAULT_HINT: &str = "Tab 上屏";
const SESSION_HINT: &str = "Esc 退出";
const SESSION_PROMPT: &str = "计算模式：直接输入算式";
const IDLE_EXPR: &str = "输入算式，如 128+256";
const IDLE_HINT: &str = "Esc 清空";
const HOTKEY_VK: u16 = 0x51; // 'Q'

static ENABLED: AtomicBool = AtomicBool::new(true);
static MODE: AtomicU8 = AtomicU8::new(MODE_ALWAYS);
static COMMIT_FORMAT: AtomicU8 = AtomicU8::new(COMMIT_FORMAT_RESULT);
static SESSION: AtomicBool = AtomicBool::new(false);
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static KB_HOOK: AtomicIsize = AtomicIsize::new(0);
static MOUSE_HOOK: AtomicIsize = AtomicIsize::new(0);
static BUF: Mutex<InputBuffer> = Mutex::new(InputBuffer::new());

/// Newest candidate-bar content not yet picked up by the UI thread.
static SHOW_PENDING: Mutex<Option<(String, String, String)>> = Mutex::new(None);
static SHOW_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// Commit payload handed to the UI thread (one at a time).
static COMMIT: Mutex<Option<(usize, String)>> = Mutex::new(None);

/// What the hook should do with a key press.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum KeyAction {
    /// Character belongs to the expression.
    Append(char),
    /// Erase the last buffered character (real Backspace).
    Backspace,
    /// Esc: drop the candidate, pass the key through untouched.
    Cancel,
    /// Tab / `=`: commit if a valid candidate exists (swallow the key),
    /// otherwise drop the buffer and let the key through.
    Commit,
    /// Key can never be part of an expression: drop the buffer, pass through.
    Reset,
    /// Modifier-only key: neither part of the expression nor a reset.
    Ignore,
}

/// Map a virtual key (plus shift state) to a buffer action, assuming a
/// standard US layout for the shifted punctuation on the number row.
fn classify(vk: u16, shift: bool) -> KeyAction {
    match vk {
        v if v == VK_TAB => KeyAction::Commit,
        v if v == VK_BACK => KeyAction::Backspace,
        v if v == VK_ESCAPE => KeyAction::Cancel,
        v if v == VK_SHIFT
            || v == VK_LSHIFT
            || v == VK_RSHIFT
            || v == VK_CAPITAL
            || v == VK_NUMLOCK
            || v == VK_SCROLL =>
        {
            KeyAction::Ignore
        }

        // Number row (US layout shifted punctuation).
        v if (0x30..=0x39).contains(&v) => {
            let d = (v - 0x30) as u8;
            match (shift, d) {
                (false, _) => KeyAction::Append((b'0' + d) as char),
                (true, 8) => KeyAction::Append('*'),
                (true, 9) => KeyAction::Append('('),
                (true, 0) => KeyAction::Append(')'),
                (true, _) => KeyAction::Reset, // ! @ # $ % ^ & — never part of an expression
            }
        }

        // Numeric keypad.
        v if (VK_NUMPAD0..=VK_NUMPAD9).contains(&v)
            || v == VK_MULTIPLY
            || v == VK_ADD
            || v == VK_SUBTRACT
            || v == VK_DIVIDE
            || v == VK_DECIMAL =>
        {
            KeyAction::Append(match v {
                v if (VK_NUMPAD0..=VK_NUMPAD9).contains(&v) => (b'0' as u16 + v - VK_NUMPAD0) as u8 as char,
                v if v == VK_MULTIPLY => '*',
                v if v == VK_ADD => '+',
                v if v == VK_SUBTRACT => '-',
                v if v == VK_DIVIDE => '/',
                _ => '.',
            })
        }

        // Main-row punctuation used by expressions (US layout).
        v if v == VK_OEM_MINUS => if shift { KeyAction::Reset } else { KeyAction::Append('-') },
        v if v == VK_OEM_PERIOD => if shift { KeyAction::Reset } else { KeyAction::Append('.') },
        v if v == VK_OEM_2 => if shift { KeyAction::Reset } else { KeyAction::Append('/') },
        // Unshifted is `=`: treat it as a commit trigger, like a calculator's equals key.
        v if v == VK_OEM_PLUS => if shift { KeyAction::Append('+') } else { KeyAction::Commit },

        // Letters, space, Enter, arrows, function keys … anything else ends
        // the expression but passes through.
        _ => KeyAction::Reset,
    }
}

pub fn install(main_hwnd: HWND) -> Result<(), String> {
    MAIN_HWND.store(main_hwnd as isize, Ordering::SeqCst);
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), module, 0);
        if kb.is_null() {
            return Err("SetWindowsHookExW(WH_KEYBOARD_LL) failed".into());
        }
        KB_HOOK.store(kb as isize, Ordering::SeqCst);

        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
        if mouse.is_null() {
            UnhookWindowsHookEx(kb);
            KB_HOOK.store(0, Ordering::SeqCst);
            return Err("SetWindowsHookExW(WH_MOUSE_LL) failed".into());
        }
        MOUSE_HOOK.store(mouse as isize, Ordering::SeqCst);
    }
    // In resident mode the panel is always on screen, starting now.
    if MODE.load(Ordering::SeqCst) == MODE_ALWAYS {
        push_show_idle();
    }
    Ok(())
}

pub fn uninstall() {
    unsafe {
        let kb = KB_HOOK.swap(0, Ordering::SeqCst);
        if kb != 0 {
            UnhookWindowsHookEx(kb as _);
        }
        let mouse = MOUSE_HOOK.swap(0, Ordering::SeqCst);
        if mouse != 0 {
            UnhookWindowsHookEx(mouse as _);
        }
    }
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
    if !on {
        SESSION.store(false, Ordering::SeqCst);
        drop_candidate();
    } else if MODE.load(Ordering::SeqCst) == MODE_ALWAYS {
        push_show_idle();
    }
}

pub fn mode() -> u8 {
    MODE.load(Ordering::SeqCst)
}

/// What Tab/= writes: just the result, or the whole `1+2=3` equation.
pub fn commit_format() -> u8 {
    COMMIT_FORMAT.load(Ordering::SeqCst)
}

/// Switch commit format. Persisting the choice is the caller's job (tray).
pub fn set_commit_format(fmt: u8) {
    COMMIT_FORMAT.store(fmt, Ordering::SeqCst);
}

/// Switch activation mode. Persisting the choice is the caller's job (tray).
///
/// Resident mode keeps the panel permanently visible (fixed at the bottom of
/// the screen); the transient modes hide it until唤起 (hotkey / operator).
pub fn set_mode(new_mode: u8) {
    MODE.store(new_mode, Ordering::SeqCst);
    SESSION.store(false, Ordering::SeqCst);
    BUF.lock().unwrap_or_else(|e| e.into_inner()).reset();
    if new_mode == MODE_ALWAYS {
        push_show_idle();
    } else {
        post_to_main(WM_APP_HIDE, 0, 0);
    }
}

/// Take the newest show payload (UI thread). Clears the in-flight flag so
/// the hook can queue the next one.
pub fn take_pending_show() -> Option<(String, String, String)> {
    let data = SHOW_PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    SHOW_IN_FLIGHT.store(false, Ordering::SeqCst);
    data
}

/// Take the pending commit payload (UI thread).
pub fn take_pending_commit() -> Option<(usize, String)> {
    COMMIT.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Clear the buffer and hide the candidate bar (transient modes / disable).
fn drop_candidate() {
    let mut buf = BUF.lock().unwrap_or_else(|e| e.into_inner());
    let had = !buf.is_empty();
    buf.reset();
    drop(buf);
    if had {
        post_to_main(WM_APP_HIDE, 0, 0);
    }
}

/// Remember a valid expression in the panel history before it is dropped or
/// committed, so it can be resumed with one click later.
fn stash_if_valid(buf: &InputBuffer) {
    if let Some((expr, _)) = buf.candidate() {
        history::push(expr);
    }
}

/// Restore a history entry: the buffer is reloaded so typing continues from
/// it. (With the left button the expression was also typed at the caret by
/// the click handler in `candidate.rs`, keeping buffer and text field
/// consistent; the right button resumes in place without typing.)
pub fn restore_buffer(expr: &str) {
    let candidate_state = {
        let mut buf = BUF.lock().unwrap_or_else(|e| e.into_inner());
        buf.restore_from(expr);
        buf.candidate()
    };
    let mode = MODE.load(Ordering::SeqCst);
    match candidate_state {
        Some((e, v)) => push_show(e, calc::format_result(v), DEFAULT_HINT),
        None => {
            if mode == MODE_ALWAYS {
                push_show(expr.to_string(), "…".to_string(), DEFAULT_HINT);
            } else {
                post_to_main(WM_APP_HIDE, 0, 0);
            }
        }
    }
}

/// Show the resident panel's idle state (always-on bar, no expression yet).
fn push_show_idle() {
    push_show(IDLE_EXPR.to_string(), String::new(), IDLE_HINT);
}

/// End a hotkey session if one is running; returns whether it was active.
fn end_session_if_hotkey(mode: u8) -> bool {
    if mode == MODE_HOTKEY {
        SESSION.swap(false, Ordering::SeqCst)
    } else {
        false
    }
}

/// Handle one raw key-down. Returns `true` if the key must be swallowed.
fn handle_key(vk_code: u32) -> bool {
    handle_key_with(
        vk_code,
        pressed(VK_SHIFT as i32),
        pressed(VK_CONTROL as i32),
        pressed(VK_MENU as i32),
    )
}

fn handle_key_with(vk_code: u32, shift: bool, ctrl: bool, alt: bool) -> bool {
    let mode = MODE.load(Ordering::SeqCst);
    let vk = vk_code as u16;
    let hwnd = MAIN_HWND.load(Ordering::SeqCst) as HWND;

    // In hotkey mode everything is gated on the Ctrl+Alt+Q session toggle.
    if mode == MODE_HOTKEY {
        if vk == HOTKEY_VK && ctrl && alt {
            let was_active = SESSION.load(Ordering::SeqCst);
            let activate = !was_active;
            SESSION.store(activate, Ordering::SeqCst);
            BUF.lock().unwrap_or_else(|e| e.into_inner()).reset();
            if activate {
                push_show(SESSION_PROMPT.to_string(), String::new(), SESSION_HINT);
            } else {
                post_to_main(WM_APP_HIDE, 0, 0);
            }
            return true; // swallow the hotkey
        }
        if !SESSION.load(Ordering::SeqCst) {
            return false; // outside a session: do not track anything
        }
    }

    let mut buf = BUF.lock().unwrap_or_else(|e| e.into_inner());

    // Any modifier combination we cannot track reliably (IME candidate
    // selection with Ctrl+number, copy/paste shortcuts, Alt+Tab …) must not
    // leave a stale buffer behind.
    if ctrl || alt || vk == VK_LWIN || vk == VK_RWIN {
        if !buf.is_empty() {
            stash_if_valid(&buf);
            buf.reset();
            end_session_if_hotkey(mode);
            if mode == MODE_ALWAYS {
                push_show_idle();
            } else {
                post_to_main(WM_APP_HIDE, 0, 0);
            }
        }
        return false;
    }

    match classify(vk, shift) {
        KeyAction::Ignore => {}
        KeyAction::Reset | KeyAction::Cancel => {
            let had_buffer = !buf.is_empty();
            stash_if_valid(&buf);
            buf.reset();
            let session_was = end_session_if_hotkey(mode);
            if mode == MODE_ALWAYS {
                if had_buffer {
                    push_show_idle(); // the resident bar returns to its idle state
                }
            } else if had_buffer || session_was {
                post_to_main(WM_APP_HIDE, 0, 0);
            }
        }
        KeyAction::Backspace => {
            buf.backspace();
            after_change(&buf, mode);
        }
        KeyAction::Append(ch) => {
            buf.push(ch);
            after_change(&buf, mode);
        }
        KeyAction::Commit => {
            if let Some((expr, value)) = buf.candidate() {
                let result = calc::format_result(value);
                let len = expr.chars().count();
                history::push(expr.clone());
                // What gets typed: the result alone, or the full equation.
                let typed = match COMMIT_FORMAT.load(Ordering::SeqCst) {
                    COMMIT_FORMAT_FULL => format!("{expr}={result}"),
                    _ => result,
                };
                buf.reset();
                end_session_if_hotkey(mode);
                *COMMIT.lock().unwrap_or_else(|e| e.into_inner()) = Some((len, typed));
                unsafe { PostMessageW(hwnd, WM_APP_COMMIT, 0, 0) };
                if mode == MODE_ALWAYS {
                    push_show_idle(); // resident bar goes back to idle after committing
                }
                return true; // swallow the commit key, like an IME selecting a candidate
            }
            // No valid candidate: let Tab / `=` do its normal job, but forget
            // the stale buffer so it can never match a later commit.
            if !buf.is_empty() {
                buf.reset();
                end_session_if_hotkey(mode);
                if mode == MODE_ALWAYS {
                    push_show_idle();
                } else {
                    post_to_main(WM_APP_HIDE, 0, 0);
                }
            }
        }
    }
    false
}

/// After a buffer mutation, update the panel accordingly.
///
/// - Resident mode: the bar never goes away — it shows the in-progress form
///   (`123 = …`), the live result, or the idle prompt when empty.
/// - Operator mode: the bar appears from the first operator (`128+ = …`).
/// - Hotkey mode: only valid results are shown while a session is active.
fn after_change(buf: &InputBuffer, mode: u8) {
    if let Some((expr, value)) = buf.candidate() {
        push_show(expr, calc::format_result(value), DEFAULT_HINT);
        return;
    }
    match mode {
        MODE_ALWAYS => {
            if buf.is_empty() {
                push_show_idle();
            } else {
                push_show(buf.text().to_string(), "…".to_string(), DEFAULT_HINT);
            }
        }
        MODE_OPERATOR => {
            if buf.text().chars().any(|c| matches!(c, '+' | '-' | '*' | '/')) {
                push_show(buf.text().to_string(), "…".to_string(), DEFAULT_HINT);
            } else {
                post_to_main(WM_APP_HIDE, 0, 0);
            }
        }
        _ => post_to_main(WM_APP_HIDE, 0, 0),
    }
}

/// Queue the newest bar content; coalesces while one WM_APP_SHOW is still
/// in flight so fast typing can never pile up window updates.
fn push_show(expr: String, result: String, hint: &str) {
    let hwnd = MAIN_HWND.load(Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        // UI window not ready yet (startup: tray init runs before hook
        // install). install() re-pushes once the window exists, so dropping
        // here also avoids wedging the in-flight flag.
        return;
    }
    *SHOW_PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((expr, result, hint.to_string()));
    if !SHOW_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        unsafe {
            PostMessageW(hwnd, WM_APP_SHOW, 0, 0);
        }
    }
}

fn post_to_main(msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let hwnd = MAIN_HWND.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        unsafe {
            PostMessageW(hwnd, msg, wparam, lparam);
        }
    }
}

fn pressed(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let msg = wparam as u32;
        let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if down || up {
            let info = &*(lparam as *const KBDLLHOOKSTRUCT);
            // Ignore our own SendInput output and anything other software injects.
            if info.flags & LLKHF_INJECTED == 0
                && down
                && ENABLED.load(Ordering::SeqCst)
                && handle_key(info.vkCode)
            {
                return 1;
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        match wparam as u32 {
            // A click moves the caret: the tracked expression no longer sits
            // before it, so the buffer must die before it becomes dangerous.
            // Clicks on the panel itself are exempt — they drive the history UI.
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                let info = &*(lparam as *const MSLLHOOKSTRUCT);
                if crate::candidate::contains_point(info.pt) {
                    return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
                }
                if ENABLED.load(Ordering::SeqCst)
                    && !BUF.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
                {
                    SESSION.store(false, Ordering::SeqCst);
                    let mut buf = BUF.lock().unwrap_or_else(|e| e.into_inner());
                    stash_if_valid(&buf);
                    buf.reset();
                    drop(buf);
                    if MODE.load(Ordering::SeqCst) == MODE_ALWAYS {
                        push_show_idle(); // resident bar stays, buffer dies
                    } else {
                        post_to_main(WM_APP_HIDE, 0, 0);
                    }
                }
            }
            _ => {}
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        VK_0, VK_1, VK_2, VK_5, VK_8, VK_9, VK_NUMPAD2, VK_NUMPAD4, VK_NUMPAD6, VK_OEM_PLUS,
    };

    fn feed(vks: &[u16], shift_keys: &[u16]) -> String {
        let mut b = InputBuffer::new();
        for &vk in vks {
            let shift = shift_keys.contains(&vk);
            match classify(vk, shift) {
                KeyAction::Append(c) => b.push(c),
                KeyAction::Backspace => b.backspace(),
                _ => {}
            }
        }
        b.text().to_string()
    }

    #[test]
    fn number_row_digits() {
        assert_eq!(feed(&[VK_1, VK_2, VK_8], &[]), "128");
    }

    #[test]
    fn plus_via_shift_equals() {
        assert_eq!(classify(VK_OEM_PLUS, true), KeyAction::Append('+'));
        assert_eq!(feed(&[VK_1, VK_OEM_PLUS, VK_2], &[VK_OEM_PLUS]), "1+2");
    }

    #[test]
    fn numpad_full_expression() {
        assert_eq!(
            feed(&[VK_NUMPAD2, VK_ADD, VK_NUMPAD4, VK_MULTIPLY, VK_NUMPAD6], &[]),
            "2+4*6"
        );
    }

    #[test]
    fn parentheses_and_multiply_on_main_row() {
        assert_eq!(classify(VK_9, true), KeyAction::Append('('));
        assert_eq!(classify(VK_0, true), KeyAction::Append(')'));
        assert_eq!(classify(VK_8, true), KeyAction::Append('*'));
    }

    #[test]
    fn shifted_symbols_that_are_not_operators_reset() {
        // Shift+2 is '@' on US layout: must not be appended.
        assert_eq!(classify(VK_2, true), KeyAction::Reset);
        // Shift+minus is '_'.
        assert_eq!(classify(VK_OEM_MINUS, true), KeyAction::Reset);
    }

    #[test]
    fn plain_minus_and_decimal_point() {
        assert_eq!(classify(VK_OEM_MINUS, false), KeyAction::Append('-'));
        assert_eq!(classify(VK_DECIMAL, false), KeyAction::Append('.'));
        assert_eq!(classify(0xBE, false), KeyAction::Append('.')); // VK_OEM_PERIOD
    }

    #[test]
    fn letters_reset() {
        assert_eq!(classify(0x41, false), KeyAction::Reset); // 'A'
        assert_eq!(classify(0x5A, true), KeyAction::Reset); // 'Z'
    }

    #[test]
    fn escape_cancels_and_tab_commits() {
        assert_eq!(classify(VK_ESCAPE, false), KeyAction::Cancel);
        assert_eq!(classify(VK_TAB, false), KeyAction::Commit);
    }

    #[test]
    fn full_typing_session_reaches_candidate() {
        let mut b = InputBuffer::new();
        let seq = [VK_1, VK_2, VK_8, VK_OEM_PLUS, VK_2, VK_5, 0x36 /* VK_6 */];
        for (i, &vk) in seq.iter().enumerate() {
            let shift = vk == VK_OEM_PLUS;
            if let KeyAction::Append(c) = classify(vk, shift) {
                b.push(c);
            }
            if i == 3 {
                // "128+" is still incomplete: no candidate yet.
                assert!(b.candidate().is_none());
            }
        }
        assert_eq!(b.text(), "128+256");
        assert_eq!(b.candidate(), Some(("128+256".into(), 384.0)));
    }

    #[test]
    fn backspace_recovers_invalid_tail() {
        let mut b = InputBuffer::new();
        for c in "12+*".chars() {
            b.push(c);
        }
        assert!(b.candidate().is_none());
        b.backspace();
        b.push('3');
        assert_eq!(b.candidate(), Some(("12+3".into(), 15.0)));
    }

    #[test]
    fn plain_five_is_never_committable() {
        let mut b = InputBuffer::new();
        b.push('5');
        assert!(b.candidate().is_none());
        assert_eq!(classify(VK_5, false), KeyAction::Append('5'));
    }

    // ---- mode / session behaviour -----------------------------------------
    //
    // These scenarios drive `handle_key_with` directly (no real keyboard
    // state needed) and share the global statics, so they MUST run in one
    // #[test] — parallel test threads would corrupt each other's state.

    const DIGIT_1: u32 = 0x31;
    const DIGIT_2: u32 = 0x32;
    const DIGIT_3: u32 = 0x33;
    const DIGIT_7: u32 = 0x37;
    const DIGIT_8: u32 = 0x38;
    const LETTER_A: u32 = 0x41;

    fn reset_globals() {
        MODE.store(MODE_ALWAYS, Ordering::SeqCst);
        COMMIT_FORMAT.store(COMMIT_FORMAT_RESULT, Ordering::SeqCst);
        SESSION.store(false, Ordering::SeqCst);
        BUF.lock().unwrap_or_else(|e| e.into_inner()).reset();
        SHOW_PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
        COMMIT.lock().unwrap_or_else(|e| e.into_inner()).take();
        SHOW_IN_FLIGHT.store(false, Ordering::SeqCst);
        // Fake handle so push_show takes the queueing path (PostMessageW to
        // an invalid handle is a harmless no-op failure in tests).
        MAIN_HWND.store(0x1, Ordering::SeqCst);
    }

    fn buffer_text() -> String {
        BUF.lock().unwrap_or_else(|e| e.into_inner()).text().to_string()
    }

    fn scenario_hotkey_session() {
        set_mode(MODE_HOTKEY);

        // Outside a session nothing is tracked and nothing is swallowed.
        assert!(!handle_key_with(DIGIT_1, false, false, false));
        assert_eq!(buffer_text(), "");

        // Ctrl+Alt+Q opens the session and is swallowed.
        assert!(handle_key_with(HOTKEY_VK as u32, false, true, true));
        assert!(SESSION.load(Ordering::SeqCst));

        // Now digits are tracked and a valid expression commits + ends the session.
        assert!(!handle_key_with(DIGIT_1, false, false, false));
        assert_eq!(buffer_text(), "1");
        assert!(!handle_key_with(VK_OEM_PLUS as u32, true, false, false));
        assert!(!handle_key_with(DIGIT_2, false, false, false));
        assert_eq!(buffer_text(), "1+2");
        assert!(handle_key_with(VK_TAB as u32, false, false, false)); // commit swallowed
        assert_eq!(buffer_text(), "");
        assert!(!SESSION.load(Ordering::SeqCst), "session ends after commit");

        // A fresh session dies on the first unrelated key.
        assert!(handle_key_with(HOTKEY_VK as u32, false, true, true));
        assert!(!handle_key_with(LETTER_A, false, false, false)); // passes through
        assert!(!SESSION.load(Ordering::SeqCst));

        // Ctrl+Alt+Q toggles again: open, then close.
        assert!(handle_key_with(HOTKEY_VK as u32, false, true, true));
        assert!(SESSION.load(Ordering::SeqCst));
        let (e, _, h) = take_pending_show().expect("session prompt should be queued");
        assert_eq!((e.as_str(), h.as_str()), (SESSION_PROMPT, SESSION_HINT));
        assert!(handle_key_with(HOTKEY_VK as u32, false, true, true));
        assert!(!SESSION.load(Ordering::SeqCst));
    }

    fn scenario_operator_mode() {
        set_mode(MODE_OPERATOR);

        // Digits alone leave no visible candidate (candidate() is None).
        assert!(!handle_key_with(DIGIT_1, false, false, false));
        assert!(!handle_key_with(DIGIT_2, false, false, false));
        assert_eq!(buffer_text(), "12");
        assert!(take_pending_show().is_none());

        // The first operator surfaces the in-progress form.
        assert!(!handle_key_with(VK_OEM_PLUS as u32, true, false, false));
        assert_eq!(buffer_text(), "12+");
        let shown = take_pending_show();
        assert_eq!(shown.as_ref().map(|(e, r, _)| (e.as_str(), r.as_str())), Some(("12+", "…")));

        // Completing the expression yields the real result.
        assert!(!handle_key_with(DIGIT_3, false, false, false));
        let shown = take_pending_show();
        assert_eq!(shown.as_ref().map(|(e, r, _)| (e.as_str(), r.as_str())), Some(("12+3", "15")));
    }

    fn scenario_resident_mode() {
        set_mode(MODE_ALWAYS); // switching to resident immediately shows the idle bar
        let shown = take_pending_show();
        assert_eq!(shown.map(|(e, _, _)| e), Some(IDLE_EXPR.to_string()));

        // Typing digits shows the in-progress form (no result yet).
        assert!(!handle_key_with(DIGIT_7, false, false, false));
        let shown = take_pending_show();
        assert_eq!(shown.map(|(e, r, _)| (e, r)), Some(("7".into(), "…".into())));

        // An unrelated key clears the buffer; the resident bar stays (idle text).
        assert!(!handle_key_with(LETTER_A, false, false, false));
        let shown = take_pending_show();
        assert_eq!(shown.map(|(e, _, _)| e), Some(IDLE_EXPR.to_string()));

        // Commit resets the bar to idle as well.
        *COMMIT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        for vk in [DIGIT_7, VK_OEM_PLUS as u32, DIGIT_8] {
            handle_key_with(vk, vk == VK_OEM_PLUS as u32, false, false);
        }
        assert!(handle_key_with(VK_TAB as u32, false, false, false));
        assert_eq!(take_pending_commit(), Some((3, "15".to_string())));
        let shown = take_pending_show();
        assert_eq!(shown.map(|(e, _, _)| e), Some(IDLE_EXPR.to_string()));

        // Full-equation format: same keystrokes, `7+8=15` is typed instead.
        set_commit_format(COMMIT_FORMAT_FULL);
        for vk in [DIGIT_7, VK_OEM_PLUS as u32, DIGIT_8] {
            handle_key_with(vk, vk == VK_OEM_PLUS as u32, false, false);
        }
        assert!(handle_key_with(VK_TAB as u32, false, false, false));
        // Backspace count is unchanged (3 = the typed expression), but the
        // replacement text now carries the whole equation.
        assert_eq!(take_pending_commit(), Some((3, "7+8=15".to_string())));
        let _ = take_pending_show(); // drain the idle update
    }

    #[test]
    fn modes_and_sessions_run_serially() {
        reset_globals();
        scenario_hotkey_session();
        reset_globals();
        scenario_operator_mode();
        reset_globals();
        scenario_resident_mode();
        reset_globals();
    }
}
