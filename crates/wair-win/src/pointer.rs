//! Where the mouse pointer is.

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// The pointer in physical pixels of the virtual screen; `None` while another desktop (the lock
/// screen) has it.
pub fn position() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: `p` is a valid POINT for the call to fill.
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

/// Only consulted while the non-activating tray card is visible.
pub fn button_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON, VK_MBUTTON};
    // SAFETY: queries only the current state of three mouse buttons.
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|&key| unsafe { GetAsyncKeyState(key.into()) < 0 })
}

pub fn outside_window(title: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{WindowFromPoint, GetWindowThreadProcessId, GetWindowTextW};
    let Some((x, y)) = position() else { return false };
    let mut pid = 0;
    let mut name = [0u16; 128];
    // SAFETY: handles are borrowed, both buffers are valid for the calls.
    unsafe {
        let hwnd = WindowFromPoint(POINT { x, y });
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != std::process::id() { return true; }
        let n = GetWindowTextW(hwnd, name.as_mut_ptr(), name.len() as i32);
        n > 0 && !name[..n as usize].iter().copied().eq(title.encode_utf16())
    }
}
