//! Out of the tray: clicking the tray icon slides the window out from the taskbar, the way
//! Windows' own flyouts (quick settings, notifications) come out, and the next click of the icon
//! or a click anywhere else slides it back in. Made for a desktop full of maximized windows,
//! where no corner is free for a window that stays.
//!
//! Where, as Windows does it (measured on Windows 11 at 96 dpi): 12 pixels off the taskbar and
//! off the screen's edge. A taskbar at the left or the right puts it at the bottom of the screen;
//! one at the bottom or the top puts it over the icon. How: from the taskbar's side, out in about
//! 270 ms slowing to a stop, back in about 170 ms speeding up, with no fade. The page does the
//! sliding inside the window (see `pop` and `unpop` in app.js); the window itself stays put. The
//! window reaches over the gap to the taskbar (see `PADDED`), the gap left clear in the page.
//!
//! Dragged off, it floats: a click elsewhere no longer puts it back, it sticks to the screen's
//! edges like the desktop placement (`snap`), shows a close button, and stays where it was put
//! when the card changes size (settings, folding). The close button or the tray icon puts it
//! back in, and it comes out there again, even after a restart, at once when the widget starts.
//! The close button forgets the place: the next time it comes out, it is beside the taskbar.
//!
//! The other placement, on the desktop, keeps the window where it was put (with `snap`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow};

/// Off the taskbar and the screen's edge, in logical pixels, as Windows' flyouts are.
const GAP: f64 = 12.0;
/// How long the page takes to slide it back in, and a little over.
const GOING_IN: Duration = Duration::from_millis(190);
/// How long to wait for the page to be ready before showing the window anyway.
const READY_WAIT: Duration = Duration::from_millis(300);

static FROM_TRAY: AtomicBool = AtomicBool::new(true);
/// The tray icon's last place, physical: (x, y, width, height).
static ICON: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);
/// When it last went away because something else was clicked. A click on the tray icon takes
/// the focus first; without this, that click would bring it straight back.
static LEFT_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// Where it was last put beside the taskbar, to tell a drag from its own placing.
static PLACED: Mutex<Option<(i32, i32)>> = Mutex::new(None);
static DRAGGED: AtomicBool = AtomicBool::new(false);
/// Sliding back in: still visible, but going.
static GOING: AtomicBool = AtomicBool::new(false);
/// Asked to come out, waiting for the page to be ready.
static COMING: AtomicBool = AtomicBool::new(false);
static SIDE: Mutex<Side> = Mutex::new(Side::Bottom);
/// The window is wider (or taller) than the card by the gap, on the taskbar's side, so the card
/// slides out from right beside the taskbar rather than from the air past the gap: the side and
/// the gap in physical pixels, or none.
static PADDED: Mutex<Option<(Side, i32)>> = Mutex::new(None);
/// The card's size the page last measured, logical. The window's own size is not read back for
/// it: a minimized window reports Windows' 160 by 28, and the page, its card unchanged, would
/// never send the size again. Logical, so a move to a screen at another scale still fits.
static CARD: Mutex<Option<(f64, f64)>> = Mutex::new(None);
/// Where it was last left floating, physical, kept across runs (see `spot_file`).
static SPOT: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// The taskbar's side of the screen, which the window slides out from.
#[derive(Debug, PartialEq, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("placement"))
}

fn spot_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("floating"))
}

/// "x y", the place it was left floating; nothing when it is not.
fn read_spot(text: &str) -> Option<(i32, i32)> {
    let mut it = text.split_whitespace().map(str::parse::<i32>);
    match (it.next(), it.next(), it.next()) {
        (Some(Ok(x)), Some(Ok(y)), None) => Some((x, y)),
        _ => None,
    }
}

fn keep_spot(app: &AppHandle, spot: Option<(i32, i32)>) {
    *lock(&SPOT) = spot;
    let Some(f) = spot_file(app) else { return };
    match spot {
        Some((x, y)) => {
            if let Some(d) = f.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(f, format!("{x} {y}"));
        }
        None => {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// The place it was left floating, if that is still on a screen.
fn spot_on_screen(w: &WebviewWindow) -> Option<(i32, i32)> {
    let (x, y) = (*lock(&SPOT))?;
    let monitors = w.available_monitors().ok()?;
    monitors
        .iter()
        .any(|m| {
            let (p, s) = (m.position(), m.size());
            x >= p.x && y >= p.y - 16 && x < p.x + s.width as i32 && y < p.y + s.height as i32
        })
        .then_some((x, y))
}

/// Reads the placement kept from the last run: out of the tray unless set to the desktop.
pub fn load(app: &AppHandle) -> bool {
    *lock(&SPOT) = spot_file(app).and_then(|f| std::fs::read_to_string(f).ok()).and_then(|t| read_spot(&t));
    let tray = file(app).and_then(|f| std::fs::read_to_string(f).ok()).is_none_or(|s| s.trim() != "desktop");
    FROM_TRAY.store(tray, Ordering::SeqCst);
    tray
}

pub fn from_tray() -> bool {
    FROM_TRAY.load(Ordering::SeqCst)
}

pub fn set(app: &AppHandle, tray: bool) {
    FROM_TRAY.store(tray, Ordering::SeqCst);
    if let Some(f) = file(app) {
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(f, if tray { "tray" } else { "desktop" });
    }
}

/// Where the window goes beside the taskbar, and the taskbar's side. `bounds` is the whole
/// screen, `work` the screen less the taskbar, all (x, y, width, height) in physical pixels, and
/// `gap` how far off the taskbar and the screen's edge.
pub fn beside(
    icon: (i32, i32, i32, i32),
    size: (i32, i32),
    bounds: (i32, i32, i32, i32),
    work: (i32, i32, i32, i32),
    gap: i32,
) -> (Side, (i32, i32)) {
    let cx = icon.0 + icon.2 / 2;
    let (wx, wy, ww, wh) = work;
    let (w, h) = size;
    let (left, right) = (wx + gap, wx + ww - w - gap);
    let (top, bottom) = (wy + gap, wy + wh - h - gap);
    // Over the icon, kept on the screen.
    let over_icon = (cx - w / 2).min(right).max(left);
    let side = side_of(icon, bounds, work);
    let at = match side {
        Side::Left => (left, bottom),
        Side::Right => (right, bottom),
        Side::Top => (over_icon, top),
        Side::Bottom => (over_icon, bottom),
    };
    (side, at)
}

/// The taskbar's side: the side the work area is short of. A taskbar that hides itself takes
/// nothing, and then the screen edge nearest the icon tells.
pub fn side_of(icon: (i32, i32, i32, i32), bounds: (i32, i32, i32, i32), work: (i32, i32, i32, i32)) -> Side {
    let (cx, cy) = (icon.0 + icon.2 / 2, icon.1 + icon.3 / 2);
    let (bx, by, bw, bh) = bounds;
    let (wx, wy, ww, wh) = work;
    let short = [
        (wx - bx, Side::Left),
        (bx + bw - wx - ww, Side::Right),
        (wy - by, Side::Top),
        (by + bh - wy - wh, Side::Bottom),
    ];
    let near = [(cx - bx, Side::Left), (bx + bw - cx, Side::Right), (cy - by, Side::Top), (by + bh - cy, Side::Bottom)];
    match short.iter().max_by_key(|s| s.0) {
        Some(&(n, side)) if n > 0 => side,
        _ => near.iter().min_by_key(|n| n.0).map_or(Side::Bottom, |n| n.1),
    }
}

/// The window's size for a card of `card`, padded by `pad` on `side`.
pub fn padded(card: (i32, i32), pad: Option<(Side, i32)>) -> (i32, i32) {
    match pad {
        Some((Side::Left | Side::Right, g)) => (card.0 + g, card.1),
        Some((Side::Top | Side::Bottom, g)) => (card.0, card.1 + g),
        None => card,
    }
}

/// The window's place for a card at `card_at`: reaching over the gap to the taskbar.
pub fn reaching(card_at: (i32, i32), pad: Option<(Side, i32)>) -> (i32, i32) {
    match pad {
        Some((Side::Left, g)) => (card_at.0 - g, card_at.1),
        Some((Side::Top, g)) => (card_at.0, card_at.1 - g),
        _ => card_at,
    }
}

/// The window's size for the card the page measured, physical.
pub fn window_size(card: (u32, u32)) -> (u32, u32) {
    let (w, h) = padded((card.0 as i32, card.1 as i32), *lock(&PADDED));
    (w as u32, h as u32)
}

/// The page measured the card (logical pixels), in either placement: kept for when it comes out.
pub fn measured(width: f64, height: f64) {
    *lock(&CARD) = Some((width.ceil(), height.ceil()));
}

/// The card's size, physical at the window's scale now: as the page last measured it, else from
/// the window before the page has.
fn card_now(window: &WebviewWindow) -> Option<(i32, i32)> {
    if let (Some((w, h)), Ok(scale)) = (*lock(&CARD), window.scale_factor()) {
        let s: tauri::PhysicalSize<u32> = tauri::LogicalSize::new(w, h).to_physical(scale);
        return Some((s.width as i32, s.height as i32));
    }
    window.outer_size().ok().map(|s| card_of((s.width as i32, s.height as i32)))
}

fn card_of(window: (i32, i32)) -> (i32, i32) {
    match *lock(&PADDED) {
        Some((Side::Left | Side::Right, g)) => (window.0 - g, window.1),
        Some((Side::Top | Side::Bottom, g)) => (window.0, window.1 - g),
        None => window,
    }
}

fn pad(window: &WebviewWindow, to: Option<(Side, i32)>) {
    let Some(card) = card_now(window) else { return };
    *lock(&PADDED) = to;
    let (w, h) = padded(card, to);
    let _ = window.set_size(tauri::PhysicalSize::new(w as u32, h as u32));
    let _ = window.emit("pad", to.map(|p| p.0));
}

/// The padding toward the taskbar now: the side and the gap in physical pixels.
pub fn padding() -> Option<(Side, i32)> {
    *lock(&PADDED)
}

/// No padding, the card left where it is: back on the desktop, or floating.
pub fn unpad(window: &WebviewWindow) {
    let Some((side, g)) = *lock(&PADDED) else { return };
    let pos = window.outer_position().ok();
    pad(window, None);
    if let Some(p) = pos {
        let (dx, dy) = match side {
            Side::Left => (g, 0),
            Side::Top => (0, g),
            _ => (0, 0),
        };
        if (dx, dy) != (0, 0) {
            let _ = window.set_position(PhysicalPosition::new(p.x + dx, p.y + dy));
        }
    }
}

/// Puts the window beside the taskbar, at its current size.
pub fn place(window: &WebviewWindow) {
    let Some(icon) = *lock(&ICON) else { return };
    let Ok(Some(m)) =
        window.app_handle().monitor_from_point((icon.0 + icon.2 / 2) as f64, (icon.1 + icon.3 / 2) as f64)
    else {
        return;
    };
    let (p, s, a) = (m.position(), m.size(), m.work_area());
    let bounds = (p.x, p.y, s.width as i32, s.height as i32);
    let work = (a.position.x, a.position.y, a.size.width as i32, a.size.height as i32);
    let gap = (GAP * m.scale_factor()).round() as i32;
    let side = side_of(icon, bounds, work);
    if *lock(&PADDED) != Some((side, gap)) {
        pad(window, Some((side, gap)));
    }
    let Some(card) = card_now(window) else { return };
    let (side, card_at) = beside(icon, card, bounds, work, gap);
    let at = reaching(card_at, Some((side, gap)));
    *lock(&SIDE) = side;
    *lock(&PLACED) = Some(at);
    let _ = window.set_position(PhysicalPosition::new(at.0, at.1));
}

/// The card changed size while out: beside the taskbar again at the new size, or, once
/// dragged, where it was dragged (kept on the screen).
pub fn refit(window: &WebviewWindow) {
    if !DRAGGED.load(Ordering::SeqCst) {
        place(window);
        return;
    }
    let (Ok(pos), Ok(size), Ok(Some(m))) = (window.outer_position(), window.outer_size(), window.current_monitor())
    else {
        return;
    };
    let a = m.work_area();
    let (ax, ay, aw, ah) = (a.position.x, a.position.y, a.size.width as i32, a.size.height as i32);
    let x = pos.x.min(ax + aw - size.width as i32).max(ax);
    let y = pos.y.min(ay + ah - size.height as i32).max(ay);
    if (x, y) != (pos.x, pos.y) {
        let _ = window.set_position(PhysicalPosition::new(x, y));
    }
}

/// The window moved: by a drag, unless it is where it was last put.
pub fn moved(at: (i32, i32)) {
    if *lock(&PLACED) != Some(at) {
        DRAGGED.store(true, Ordering::SeqCst);
    }
}

/// Dragged off the taskbar: floating.
pub fn floating() -> bool {
    from_tray() && DRAGGED.load(Ordering::SeqCst)
}

/// A drag ended (from `snap`, before it sticks the window): floating from now on, without the
/// padding toward the taskbar, so it sticks to the edges with the card itself.
pub fn let_go(window: &WebviewWindow) {
    if floating() {
        unpad(window);
        let _ = window.emit("float", true);
    }
}

/// Stuck where it was let go (from `snap`): the place to come out next time.
pub fn settled(window: &WebviewWindow) {
    if floating() {
        if let Ok(at) = window.outer_position() {
            keep_spot(window.app_handle(), Some((at.x, at.y)));
        }
    }
}

/// The close button: back in, and next time beside the taskbar.
pub fn put_away(window: &WebviewWindow) {
    keep_spot(window.app_handle(), None);
    go_in(window);
}

/// At start: out at once where it was left floating, if it was.
pub fn start(window: &WebviewWindow) {
    if from_tray() && spot_on_screen(window).is_some() {
        show(window);
    }
}

pub fn seen(icon: (i32, i32, i32, i32)) {
    *lock(&ICON) = Some(icon);
}

/// Minimized (Win+D, Win+M) counts as in: the next click brings it out.
fn out(w: &WebviewWindow) -> bool {
    w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false) && !GOING.load(Ordering::SeqCst)
}

/// A click on the tray icon: out, or back in when it is out.
pub fn clicked(app: &AppHandle, icon: (i32, i32, i32, i32)) {
    seen(icon);
    let Some(w) = app.get_webview_window("main") else { return };
    let just_left = lock(&LEFT_AT).is_some_and(|t| t.elapsed() < Duration::from_millis(400));
    if out(&w) {
        go_in(&w);
    } else if !just_left && !GOING.load(Ordering::SeqCst) {
        show(&w);
    }
}

/// Out beside the taskbar (the menu's 表示 comes here too). The page is told the side to slide
/// from and calls `ready` once it has the card out of sight; the window shows then.
pub fn show(w: &WebviewWindow) {
    if out(w) {
        let _ = w.set_focus();
        return;
    }
    let spot = spot_on_screen(w);
    DRAGGED.store(spot.is_some(), Ordering::SeqCst);
    let _ = w.emit("float", spot.is_some());
    crate::snap::clear(w);
    // Only when minimized: restoring a hidden window shows it at once, before the slide.
    if w.is_minimized().unwrap_or(false) {
        let _ = w.unminimize();
    }
    if let Some(card) = card_now(w) {
        let (cw, ch) = padded(card, *lock(&PADDED));
        let _ = w.set_size(tauri::PhysicalSize::new(cw as u32, ch as u32));
    }
    if let Some(at) = spot {
        // Where it was left: no padding toward the taskbar, and it fades in instead of sliding.
        unpad(w);
        *lock(&PLACED) = Some(at);
        let _ = w.set_position(PhysicalPosition::new(at.0, at.1));
    } else {
        place(w);
    }
    COMING.store(true, Ordering::SeqCst);
    let _ = w.emit("pop", if spot.is_some() { None } else { Some(*lock(&SIDE)) });
    let w = w.clone();
    std::thread::spawn(move || {
        std::thread::sleep(READY_WAIT);
        ready(&w); // the page did not answer: out anyway, without the slide
    });
}

/// The page has the card out of sight, ready to slide it out.
pub fn ready(w: &WebviewWindow) {
    if COMING.swap(false, Ordering::SeqCst) {
        let _ = w.emit("float", floating()); // again: at start the page may not have heard it
        let _ = w.set_always_on_top(true);
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// Slides back in, then hides.
pub fn go_in(w: &WebviewWindow) {
    if GOING.swap(true, Ordering::SeqCst) {
        return;
    }
    // Floating, it is away from the taskbar: it fades instead of sliding.
    let side = if floating() { None } else { Some(*lock(&SIDE)) };
    let _ = w.emit("unpop", side);
    let w = w.clone();
    std::thread::spawn(move || {
        std::thread::sleep(GOING_IN);
        if GOING.swap(false, Ordering::SeqCst) {
            let _ = w.hide();
        }
    });
}

/// Something else was clicked: back in, unless floating.
pub fn lost_focus(w: &WebviewWindow) {
    if from_tray() && !floating() && out(w) {
        *lock(&LEFT_AT) = Some(Instant::now());
        go_in(w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_place_is_read_back_and_anything_else_is_none() {
        assert_eq!(read_spot("4200 -5"), Some((4200, -5)));
        assert_eq!(read_spot("4200 -5\n"), Some((4200, -5)));
        assert_eq!(read_spot(""), None);
        assert_eq!(read_spot("4200"), None);
        assert_eq!(read_spot("a b"), None);
        assert_eq!(read_spot("1 2 3"), None);
    }

    const BOUNDS: (i32, i32, i32, i32) = (0, 0, 1920, 1080);
    const SIZE: (i32, i32) = (320, 260);

    #[test]
    fn a_bottom_taskbar_puts_it_over_the_icon_off_the_taskbar() {
        let work = (0, 0, 1920, 1032);
        assert_eq!(beside((1700, 1040, 24, 24), SIZE, BOUNDS, work, 12), (Side::Bottom, (1552, 760)));
        // Near the screen's corner it stays off the edge too.
        assert_eq!(beside((1890, 1040, 24, 24), SIZE, BOUNDS, work, 12), (Side::Bottom, (1588, 760)));
    }

    #[test]
    fn a_left_taskbar_puts_it_at_the_bottom_as_windows_does() {
        let work = (48, 0, 1872, 1080);
        // Wherever the icon is on the taskbar, at the bottom of the screen.
        for y in [10, 500, 900, 1050] {
            assert_eq!(beside((12, y, 24, 24), SIZE, BOUNDS, work, 12), (Side::Left, (60, 808)));
        }
    }

    #[test]
    fn right_and_top_taskbars_too() {
        assert_eq!(beside((1890, 500, 24, 24), SIZE, BOUNDS, (0, 0, 1872, 1080), 12), (Side::Right, (1540, 808)));
        assert_eq!(beside((1700, 12, 24, 24), SIZE, BOUNDS, (0, 48, 1920, 1032), 12), (Side::Top, (1552, 60)));
    }

    #[test]
    fn a_screen_away_from_the_origin() {
        // A tall screen to the right, its taskbar on the left.
        let (bounds, work) = ((3440, -5, 1080, 1920), (3488, -5, 1032, 1920));
        assert_eq!(beside((3452, 1800, 24, 24), SIZE, bounds, work, 12), (Side::Left, (3500, 1643)));
    }

    #[test]
    fn a_taskbar_that_hides_itself_goes_by_the_icon() {
        assert_eq!(beside((12, 900, 24, 24), SIZE, BOUNDS, BOUNDS, 12), (Side::Left, (12, 808)));
        assert_eq!(beside((1700, 1060, 24, 24), SIZE, BOUNDS, BOUNDS, 12), (Side::Bottom, (1552, 808)));
    }

    #[test]
    fn the_window_reaches_over_the_gap_to_the_taskbar() {
        // A left taskbar: 12 wider, starting at the taskbar's edge.
        let pad = Some((Side::Left, 12));
        assert_eq!(padded(SIZE, pad), (332, 260));
        assert_eq!(reaching((60, 808), pad), (48, 808));
        // A bottom taskbar: 12 taller, the card at the top of the window, the gap below.
        let pad = Some((Side::Bottom, 12));
        assert_eq!(padded(SIZE, pad), (320, 272));
        assert_eq!(reaching((1552, 760), pad), (1552, 760));
        assert_eq!(padded(SIZE, None), SIZE);
    }

    #[test]
    fn its_own_placing_is_not_a_drag() {
        *lock(&PLACED) = Some((60, 808));
        DRAGGED.store(false, Ordering::SeqCst);
        moved((60, 808));
        assert!(!DRAGGED.load(Ordering::SeqCst));
        moved((300, 400));
        assert!(DRAGGED.load(Ordering::SeqCst));
    }
}
