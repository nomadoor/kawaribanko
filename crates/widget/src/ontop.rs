//! Keeps the window over the others. Windows sometimes lets a window that comes to the front (an
//! Explorer window, Photos) above one marked always-on-top while the mark stays set, and the
//! widget looks gone though it is still out. Each time another window comes to the front, it is
//! put back on top, unless always-on-top was turned off.

use tauri::WebviewWindow;

#[cfg(windows)]
static OURS: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[cfg(windows)]
pub fn keep(window: &WebviewWindow) {
    use windows_sys::Win32::UI::Accessibility::SetWinEventHook;
    use windows_sys::Win32::UI::WindowsAndMessaging::{EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT};
    let Ok(hwnd) = window.hwnd() else { return };
    OURS.store(hwnd.0 as isize, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: a hook for the whole session, called on this thread, which runs the message loop
    // for as long as the app; it is never removed.
    unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            std::ptr::null_mut(),
            Some(front_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
    }
}

#[cfg(not(windows))]
pub fn keep(_window: &WebviewWindow) {}

#[cfg(windows)]
unsafe extern "system" fn front_changed(
    _hook: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK,
    _event: u32,
    front: windows_sys::Win32::Foundation::HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    let ours = OURS.load(std::sync::atomic::Ordering::SeqCst);
    if ours == 0 || front as isize == ours {
        return;
    }
    back_on_top(ours);
    // Once more a moment later: the window that came to the front may still be settling.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        back_on_top(ours);
    });
}

#[cfg(windows)]
fn back_on_top(ours: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, IsWindowVisible, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOOWNERZORDER, SWP_NOSIZE, WS_EX_TOPMOST,
    };
    let hwnd = ours as windows_sys::Win32::Foundation::HWND;
    // SAFETY: plain calls on our own window's handle, which lives as long as the app.
    unsafe {
        if IsWindowVisible(hwnd) == 0 || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST == 0 {
            return;
        }
        SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
    }
}
