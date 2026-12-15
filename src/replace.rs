//! Committing a result into whatever control currently has focus.
//!
//! This is the "candidate selection" step, mirroring how a mobile IME commits
//! a suggestion: delete the keystrokes we tracked (they sit directly before
//! the caret by construction — any unrelated key press or mouse click resets
//! the buffer) and type the result characters in their place.
//!
//! `SendInput` is blocked by UIPI when the foreground window is elevated, and
//! the low-level hook never even sees keystrokes aimed at elevated windows,
//! so elevated apps are naturally out of scope and never damaged.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    VK_BACK,
};

/// Replace the `char_count` characters before the caret with `replacement`.
pub fn replace_preceding_text(char_count: usize, replacement: &str) -> Result<(), &'static str> {
    if char_count == 0 && replacement.is_empty() {
        return Ok(());
    }

    let mut inputs: Vec<INPUT> = Vec::with_capacity(char_count * 2 + replacement.len() * 2);

    for _ in 0..char_count {
        inputs.push(key(VK_BACK, 0, 0));
        inputs.push(key(VK_BACK, 0, KEYEVENTF_KEYUP));
    }

    for unit in replacement.encode_utf16() {
        inputs.push(key(0, unit, KEYEVENTF_UNICODE));
        inputs.push(key(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
    }

    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_mut_ptr(), size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err("SendInput was blocked (an elevated window may hold focus)");
    }
    Ok(())
}

fn key(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
