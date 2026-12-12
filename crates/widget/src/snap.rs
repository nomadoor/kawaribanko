//! The window sticks to the edges and corners of the screen's work area (the screen less the
//! taskbar) as soon as a drag brings it near them, and comes off when pulled further (`magnet`,
//! through Windows' WM_MOVING); where it is let go, it is set once more. The window has no frame, so Windows' own snapping does
//! not apply. Stuck to the right or the bottom, it stays there when the card changes size
//! (folding, settings), instead of growing away from the edge. The page is told which edges it
//! is stuck to, and squares the corners there, so no gap shows between the card and the edge.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use tauri::{Emitter, PhysicalPosition, PhysicalSize, WebviewWindow};

/// How near an edge, in logical pixels, the window sticks to it.
const NEAR: f64 = 16.0;

static STUCK: Mutex<Stuck> = Mutex::new(Stuck { left: false, top: false, right: false, bottom: false });
static WATCHING: AtomicBool = AtomicBool::new(false);

/// Which edges of the screen the window is stuck to.
#[derive(Debug, PartialEq, Clone, Copy, serde::Serialize)]
pub struct Stuck {
    pub left: bool,
    pub top: bool,
    pub right: bool,
    pub bottom: bool,
}

#[derive(Debug, PartialEq)]
pub struct Place {
    pub x: i32,
    pub y: i32,
    pub stuck: Stuck,
}

/// Where a window at (x, y) of size (w, h) goes within the area (ax, ay, aw, ah), given how near
/// counts, all in physical pixels.
pub fn place(x: i32, y: i32, w: i32, h: i32, area: (i32, i32, i32, i32), near: i32) -> Place {
    let (ax, ay, aw, ah) = area;
    // (where, stuck at the start, stuck at the end)
    let axis = |p: i32, size: i32, start: i32, len: i32| -> (i32, bool, bool) {
        let end = start + len;
        if (p - start).abs() <= near {
            (start, true, false)
        } else if (p + size - end).abs() <= near {
            (end - size, false, true)
        } else {
            (p, false, false)
        }
    };
    let (x, left, right) = axis(x, w, ax, aw);
    let (y, top, bottom) = axis(y, h, ay, ah);
    Place { x, y, stuck: Stuck { left, top, right, bottom } }
}

fn area_of(window: &WebviewWindow) -> Option<((i32, i32, i32, i32), f64)> {
    let m = window.current_monitor().ok()??;
    let a = m.work_area();
    Some(((a.position.x, a.position.y, a.size.width as i32, a.size.height as i32), m.scale_factor()))
}

fn stick(window: &WebviewWindow) {
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else { return };
    let Some((area, scale)) = area_of(window) else { return };
    let p = place(pos.x, pos.y, size.width as i32, size.height as i32, area, (NEAR * scale).round() as i32);
    if (p.x, p.y) != (pos.x, pos.y) {
        let _ = window.set_position(PhysicalPosition::new(p.x, p.y));
    }
    *STUCK.lock().unwrap_or_else(|e| e.into_inner()) = p.stuck;
    let _ = window.emit("stuck", p.stuck);
}

/// Stuck to nothing: out of the tray it floats off the edges, with all its corners round.
pub fn clear(window: &WebviewWindow) {
    let none = Stuck { left: false, top: false, right: false, bottom: false };
    *STUCK.lock().unwrap_or_else(|e| e.into_inner()) = none;
    let _ = window.emit("stuck", none);
}

/// The edges the window is stuck to now, for the page when it starts.
pub fn stuck() -> Stuck {
    *STUCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(windows)]
fn button_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    // SAFETY: a plain query of the button's state.
    unsafe { GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000 != 0 }
}

#[cfg(not(windows))]
fn button_down() -> bool {
    false
}

/// On every move: once the button is up and the window has stood still a moment, stick it.
/// One watcher at a time; the moves while it watches only keep it watching.
pub fn moved(window: &WebviewWindow) {
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let window = window.clone();
    std::thread::spawn(move || {
        let mut last = window.outer_position().ok();
        loop {
            std::thread::sleep(Duration::from_millis(80));
            let now = window.outer_position().ok();
            if !button_down() && now == last {
                break;
            }
            last = now;
        }
        crate::pop::let_go(&window);
        WATCHING.store(false, Ordering::SeqCst);
        stick(&window);
        crate::pop::settled(&window);
    });
}

/// Where a dragged window at `at` of `size` goes, given the padding toward the taskbar (the card
/// is what sticks, not the clear padding around it): the window's place and the stuck edges.
pub fn pull(
    at: (i32, i32),
    size: (i32, i32),
    pad: Option<(crate::pop::Side, i32)>,
    area: (i32, i32, i32, i32),
    near: i32,
) -> Place {
    use crate::pop::Side;
    let (ox, oy, dw, dh) = match pad {
        Some((Side::Left, g)) => (g, 0, g, 0),
        Some((Side::Right, g)) => (0, 0, g, 0),
        Some((Side::Top, g)) => (0, g, 0, g),
        Some((Side::Bottom, g)) => (0, 0, 0, g),
        None => (0, 0, 0, 0),
    };
    let p = place(at.0 + ox, at.1 + oy, size.0 - dw, size.1 - dh, area, near);
    Place { x: p.x - ox, y: p.y - oy, stuck: p.stuck }
}

/// Lets the window stick while it is dragged, not only when it is let go.
#[cfg(windows)]
pub fn magnet(window: &WebviewWindow) {
    use windows_sys::Win32::UI::Shell::SetWindowSubclass;
    let Ok(hwnd) = window.hwnd() else { return };
    // Lives as long as the window, which is as long as the app.
    let data = Box::into_raw(Box::new(window.clone())) as usize;
    // SAFETY: the window is ours and lives on this thread; `moving` only reads `data`.
    unsafe {
        SetWindowSubclass(hwnd.0 as _, Some(moving), 1, data);
    }
}

#[cfg(not(windows))]
pub fn magnet(_window: &WebviewWindow) {}

#[cfg(windows)]
unsafe extern "system" fn moving(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
    _id: usize,
    data: usize,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::Shell::DefSubclassProc;
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_MOVING;
    if msg == WM_MOVING && lparam != 0 {
        // SAFETY: WM_MOVING's lparam is the RECT the window is about to take, ours to change.
        let r = unsafe { &mut *(lparam as *mut RECT) };
        let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        // SAFETY: plain queries with a valid RECT and a sized MONITORINFO.
        let ok = unsafe { GetMonitorInfoW(MonitorFromRect(r, MONITOR_DEFAULTTONEAREST), &mut info) } != 0;
        if ok {
            let w = info.rcWork;
            let area = (w.left, w.top, w.right - w.left, w.bottom - w.top);
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
            let near = (NEAR * dpi as f64 / 96.0).round() as i32;
            let pad = if crate::pop::from_tray() { crate::pop::padding() } else { None };
            let size = (r.right - r.left, r.bottom - r.top);
            let p = pull((r.left, r.top), size, pad, area, near);
            r.left = p.x;
            r.top = p.y;
            r.right = p.x + size.0;
            r.bottom = p.y + size.1;
            let mut stuck = STUCK.lock().unwrap_or_else(|e| e.into_inner());
            if *stuck != p.stuck {
                *stuck = p.stuck;
                // SAFETY: `data` is the window boxed in `magnet`, never freed.
                let window = unsafe { &*(data as *const WebviewWindow) };
                let _ = window.emit("stuck", p.stuck);
            }
            return 1;
        }
    }
    // SAFETY: passes the rest on, as a subclass must.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Resizes the window, keeping the right and bottom edges where it is stuck to them.
pub fn resize(window: &WebviewWindow, size: PhysicalSize<u32>) -> tauri::Result<()> {
    let Stuck { right, bottom, .. } = stuck();
    let (pos, old) = (window.outer_position()?, window.outer_size()?);
    window.set_size(size)?;
    if right || bottom {
        let new = window.outer_size()?;
        let x = if right { pos.x + old.width as i32 - new.width as i32 } else { pos.x };
        let y = if bottom { pos.y + old.height as i32 - new.height as i32 } else { pos.y };
        window.set_position(PhysicalPosition::new(x, y))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: (i32, i32, i32, i32) = (0, 0, 1920, 1040);

    fn edges(left: u8, top: u8, right: u8, bottom: u8) -> Stuck {
        Stuck { left: left == 1, top: top == 1, right: right == 1, bottom: bottom == 1 }
    }

    #[test]
    fn near_an_edge_or_corner_it_sticks() {
        let p = place(10, 500, 320, 200, AREA, 16);
        assert_eq!((p.x, p.y, p.stuck), (0, 500, edges(1, 0, 0, 0)));
        let p = place(1590, 830, 320, 200, AREA, 16);
        assert_eq!((p.x, p.y, p.stuck), (1600, 840, edges(0, 0, 1, 1)));
        let p = place(-12, -5, 320, 200, AREA, 16);
        assert_eq!((p.x, p.y, p.stuck), (0, 0, edges(1, 1, 0, 0)));
    }

    #[test]
    fn a_drag_sticks_the_card_not_its_padding() {
        use crate::pop::Side;
        // Padded 12 toward a left taskbar: the card's edge meets the work area's edge.
        let p = pull((-2, 500), (332, 200), Some((Side::Left, 12)), AREA, 16);
        assert_eq!((p.x, p.y, p.stuck), (-12, 500, edges(1, 0, 0, 0)));
        // Unpadded, the window itself.
        let p = pull((1590, 500), (320, 200), None, AREA, 16);
        assert_eq!((p.x, p.y, p.stuck), (1600, 500, edges(0, 0, 1, 0)));
        // Padded below: the card's bottom meets the bottom edge.
        let p = pull((400, 830), (320, 212), Some((Side::Bottom, 12)), AREA, 16);
        assert_eq!((p.x, p.y, p.stuck), (400, 840, edges(0, 0, 0, 1)));
    }

    #[test]
    fn away_from_the_edges_it_stays() {
        assert_eq!(place(400, 300, 320, 200, AREA, 16), Place { x: 400, y: 300, stuck: edges(0, 0, 0, 0) });
    }

    #[test]
    fn a_second_screen_has_its_own_edges() {
        let right_screen = (1920, 0, 2560, 1400);
        assert_eq!(place(1930, 10, 320, 200, right_screen, 16), Place { x: 1920, y: 0, stuck: edges(1, 1, 0, 0) });
    }
}
