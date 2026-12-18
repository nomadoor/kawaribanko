//! The kawaribanko widget: a small always-on-top window on the Windows desktop.
//!
//! It keeps one `kwb feed` running in WSL (through `wsl.exe`) and passes its JSON lines to the
//! page as `feed` events; the page's buttons go back down the same line. It reads this PC's CPU
//! and RAM itself, since WSL sees only its own share of them.
//!
//! It lives in the tray: the icon's dots say whether work runs, waits, is paused or the GPU is
//! used outside the window; a left click shows or hides the window, the menu pauses and quits.
//! Hiding or closing the window keeps the feed running.
//!
//! `KAWARIBANKO_FEED` replaces the feed's command line, as a JSON list of words.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod lang;
mod news;
mod ontop;
mod pop;
mod record;
#[cfg(windows)]
mod revive;
mod snap;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalSize, State, WebviewWindow, Wry};
use tauri_plugin_autostart::ManagerExt;

use lang::tr;

/// The line to the running feed, and the last thing it said (for a page that loads late).
#[derive(Default)]
struct Feed {
    orders: Mutex<Option<SyncSender<String>>>,
    last: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn feed_words() -> Vec<String> {
    std::env::var("KAWARIBANKO_FEED")
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .filter(|w| !w.is_empty())
        // A login shell, so the PATH that `cargo install` set up holds `kwb`.
        .unwrap_or_else(|| ["wsl.exe", "-e", "sh", "-lc", "exec kwb feed"].map(String::from).to_vec())
}

fn feed_command() -> Command {
    let words = feed_words();
    let mut c = Command::new(&words[0]);
    c.args(&words[1..]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Puts this process in a job that kills everything in it when the widget ends, however it
/// ends (closed, crashed, killed): `wsl.exe` is never left behind, and its end closes the
/// feed's stdin in WSL, which ends `kwb feed`.
#[cfg(windows)]
fn end_children_with_us() {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain Win32 calls on handles we own; the job handle is kept open for the life of
    // the process on purpose (its closing at exit is what ends the children).
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        AssignProcessToJobObject(job, GetCurrentProcess());
    }
}

#[cfg(not(windows))]
fn end_children_with_us() {}

fn tell(app: &AppHandle, line: String) {
    *lock(&app.state::<Feed>().last) = Some(line.clone());
    if !line.starts_with("{\"reply\"") {
        show_in_tray(app, &line);
        notify_if_stuck(app, &line);
    }
    let _ = app.emit("feed", line);
}

static NEWS: Mutex<Option<news::News>> = Mutex::new(None);

/// A Windows notification when something is stuck (see `news`).
fn notify_if_stuck(app: &AppHandle, line: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return };
    let Some(st) = v.get("status") else { return };
    let told = lock(&NEWS).get_or_insert_with(news::News::default).see(st, lang::ja());
    for (title, body) in told {
        toast(app, &title, &body);
    }
}

/// The name notifications come under, registered for this user so they say "kawaribanko"
/// with its icon instead of an unknown app.
#[cfg(windows)]
const APP_ID: &str = "local.kawaribanko.widget";

#[cfg(windows)]
fn toast(app: &AppHandle, title: &str, body: &str) {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| register_app_id(app.path().app_config_dir().ok().map(|d| d.join("notify.png"))));
    let _ = tauri_winrt_notification::Toast::new(APP_ID).title(title).text1(body).show();
}

#[cfg(not(windows))]
fn toast(_app: &AppHandle, _title: &str, _body: &str) {}

/// HKCU\Software\Classes\AppUserModelId\<APP_ID>: DisplayName and IconUri, Windows' way for
/// an app without an installer to name its notifications.
#[cfg(windows)]
fn register_app_id(icon: Option<std::path::PathBuf>) {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_SZ,
    };
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let icon = icon.filter(|p| {
        p.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok())
            && std::fs::write(p, include_bytes!("../icons/icon.png")).is_ok()
    });
    let key_path = wide(&format!("Software\\Classes\\AppUserModelId\\{APP_ID}"));
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: plain registry calls with NUL-terminated wide strings that outlive them.
    unsafe {
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key_path.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        ) != 0
        {
            return;
        }
        let set = |name: &str, value: &str| {
            let (n, v) = (wide(name), wide(value));
            RegSetValueExW(key, n.as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32);
        };
        set("DisplayName", "kawaribanko");
        if let Some(p) = icon {
            set("IconUri", &p.to_string_lossy());
        }
        RegCloseKey(key);
    }
}

fn tell_error(app: &AppHandle, text: String) {
    tell(app, json!({ "error": text }).to_string());
}

/// The feed says something every second; this long without a word, it is taken as stuck.
const SILENT: Duration = Duration::from_secs(20);

/// Gives a feed whose stdin was closed a moment to end by itself, then kills it.
fn stop(child: &mut Child) {
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs one feed until it ends. Returns whether it ever sent a status.
fn feed_once(app: &AppHandle) -> bool {
    let mut child = match feed_command().spawn() {
        Ok(c) => c,
        Err(e) => {
            let what = &feed_words()[0];
            tell_error(
                app,
                if lang::ja() {
                    format!("{what} を起動できません: {e}")
                } else {
                    format!("Can't start {what}: {e}")
                },
            );
            return false;
        }
    };
    // Writes go through their own thread, so a feed that does not read never blocks the page.
    let (tx, rx) = mpsc::sync_channel::<String>(16);
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            for line in rx {
                let wrote = stdin.write_all(line.as_bytes()).and_then(|_| stdin.write_all(b"\n"));
                if wrote.and_then(|_| stdin.flush()).is_err() {
                    break;
                }
            }
            // stdin drops here: the feed sees the end of its input.
        });
    }
    *lock(&app.state::<Feed>().orders) = Some(tx);
    let said = Arc::new(Mutex::new(String::new()));
    if let Some(err) = child.stderr.take() {
        let said = said.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    *lock(&said) = line;
                }
            }
        });
    }
    let (mut got_status, mut got_error) = (false, false);
    if let Some(out) = child.stdout.take() {
        // Read on a thread, so a feed that goes silent (WSL hung, a socket that never answers)
        // is noticed here and killed, instead of holding the widget on a read for good.
        let (lines_tx, lines) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
        loop {
            match lines.recv_timeout(SILENT) {
                Ok(line) => {
                    got_status |= line.starts_with("{\"status\"");
                    got_error |= line.starts_with("{\"error\"");
                    tell(app, line);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = child.kill();
                    tell_error(
                        app,
                        tr("窓口から応答がないので再接続します", "No answer from the queue; reconnecting").into(),
                    );
                    got_error = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    *lock(&app.state::<Feed>().orders) = None; // ends the writer thread, which closes stdin
    stop(&mut child);
    if !got_error {
        // Say why if the feed could not (kwb missing, WSL stopped); else that the line broke.
        let why = lock(&said).clone();
        tell_error(
            app,
            if why.is_empty() {
                tr("窓口との接続が切れました", "Lost the connection to the queue").into()
            } else {
                why
            },
        );
    }
    got_status
}

/// Runs the feed for as long as the widget lives, starting it again when it ends: soon after a
/// good run (the daemon restarted), more and more slowly while it keeps failing.
fn keep_feeding(app: AppHandle) {
    const WAITS: [u64; 5] = [1, 2, 5, 15, 30];
    let mut failures = 0;
    loop {
        failures = if feed_once(&app) { 0 } else { (failures + 1).min(WAITS.len() - 1) };
        std::thread::sleep(Duration::from_secs(WAITS[failures]));
    }
}

// ---- the tray ----

/// What the tray icon says, read from the feed's last status or error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mood {
    Off,
    Idle,
    Run,
    Wait,
    Paused,
    Outside,
}

/// The mood, the words for the tooltip, whether held, and what the icon writes while running:
/// the minutes until the GPU is free (None when some running job's time left is unknown).
type Shown = (Mood, String, bool, Option<String>);

fn mood_of(line: &str) -> Shown {
    let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        return (Mood::Off, format!("{}: {e}", tr("未接続", "Not connected")), false, None);
    }
    let Some(st) = v.get("status") else { return (Mood::Off, tr("接続中…", "Connecting…").into(), false, None) };
    let count = |k: &str| st.get(k).and_then(|a| a.as_array()).map_or(0, |a| a.len());
    let (run, wait) = (count("running"), count("queue"));
    let hold = st.get("hold").and_then(|h| h.as_bool()).unwrap_or(false);
    let ready = st.get("ready").and_then(|h| h.as_bool()).unwrap_or(true);
    let gpu = st.pointer("/gpu/state").and_then(|g| g.as_str()).unwrap_or("");
    let counts =
        if lang::ja() { format!("実行中 {run}・待ち {wait}") } else { format!("{run} running, {wait} waiting") };
    let (mood, words) = if hold {
        (Mood::Paused, if lang::ja() { format!("一時停止中（{counts}）") } else { format!("Paused ({counts})") })
    } else if run > 0 {
        (Mood::Run, counts)
    } else if !ready {
        (Mood::Idle, tr("記録を照合中…", "Checking records…").into())
    } else if gpu == "outside" {
        (
            Mood::Outside,
            if lang::ja() {
                format!("窓口の外でGPU使用中（待ち {wait}）")
            } else {
                format!("In use outside the queue ({wait} waiting)")
            },
        )
    } else if wait > 0 {
        (Mood::Wait, counts)
    } else {
        (Mood::Idle, tr("空き", "Free").into())
    };
    let free_in = st.get("running").and_then(|r| r.as_array()).and_then(|runs| {
        // The GPU is free when the last running job ends; unknown if any one is.
        runs.iter().map(|r| r.get("remaining").and_then(|l| l.as_f64())).try_fold(0.0_f64, |m, l| Some(m.max(l?)))
    });
    (mood, words, hold, if mood == Mood::Run { free_in.map(minutes_text) } else { None })
}

/// Minutes in at most two characters: 1 to 99, then hours as "2h" up to "9h". Whole minutes
/// cut down, as `kwb status` and `kwb line` say them; under a minute is 1.
fn minutes_text(seconds: f64) -> String {
    let m = (seconds / 60.0).floor().max(1.0) as u64;
    if m < 100 {
        m.to_string()
    } else {
        format!("{}h", (m / 60).min(9))
    }
}

const ORANGE: [u8; 3] = [0xff, 0x5a, 0x2e];
const WHITE: [u8; 3] = [0xf2, 0xf2, 0xf2];
const GREY: [u8; 3] = [0x9a, 0x99, 0xa1];
/// Lighter than GREY: alone and small, the idle disc has to show on a dark taskbar.
const IDLE_GREY: [u8; 3] = [0xc9, 0xc8, 0xce];

/// Digits and "h" in 3x5 cells, for the number on the icon.
fn glyph(c: char) -> [&'static str; 5] {
    match c {
        '0' => ["111", "101", "101", "101", "111"],
        '1' => ["010", "110", "010", "010", "111"],
        '2' => ["111", "001", "111", "100", "111"],
        '3' => ["111", "001", "111", "001", "111"],
        '4' => ["101", "101", "111", "001", "001"],
        '5' => ["111", "100", "111", "001", "111"],
        '6' => ["111", "100", "111", "101", "111"],
        '7' => ["111", "001", "010", "010", "010"],
        '8' => ["111", "101", "111", "101", "111"],
        '9' => ["111", "101", "111", "001", "111"],
        'h' => ["100", "100", "111", "101", "101"],
        _ => ["000", "000", "010", "000", "000"],
    }
}

/// The number in square cells as large as fit, sharp: the tray shows the icon at 16 to 24
/// pixels, where round dots would blur together.
/// A filled disc in the middle of the 32 px icon, `radius` a fraction of the side.
fn disc(radius: f64, rgb: [u8; 3]) -> Image<'static> {
    const SIZE: usize = 32;
    let (c, r) = (SIZE as f64 / 2.0, radius * SIZE as f64);
    let mut px = vec![0u8; SIZE * SIZE * 4];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut cover = 0.0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let (fx, fy) = (x as f64 + (sx as f64 + 0.5) / 4.0, y as f64 + (sy as f64 + 0.5) / 4.0);
                    if (fx - c).powi(2) + (fy - c).powi(2) <= r * r {
                        cover += 1.0 / 16.0;
                    }
                }
            }
            let i = (y * SIZE + x) * 4;
            px[i..i + 3].copy_from_slice(&rgb);
            px[i + 3] = (cover * 255.0_f64).round() as u8;
        }
    }
    Image::new_owned(px, SIZE as u32, SIZE as u32)
}

fn number_icon(text: &str) -> Image<'static> {
    const SIZE: usize = 32;
    let n = text.chars().count().max(1);
    let (w, h) = (4 * n - 1, 5);
    let cell = (SIZE / w).min(SIZE / h).max(1);
    let (ox, oy) = ((SIZE - w * cell) / 2, (SIZE - h * cell) / 2);
    let mut px = vec![0u8; SIZE * SIZE * 4];
    for (i, c) in text.chars().enumerate() {
        for (gy, row) in glyph(c).iter().enumerate() {
            for (gx, b) in row.bytes().enumerate() {
                if b != b'1' {
                    continue;
                }
                let (x0, y0) = (ox + (i * 4 + gx) * cell, oy + gy * cell);
                for y in y0..(y0 + cell).min(SIZE) {
                    for x in x0..(x0 + cell).min(SIZE) {
                        let k = (y * SIZE + x) * 4;
                        px[k..k + 3].copy_from_slice(&ORANGE);
                        px[k + 3] = 255;
                    }
                }
            }
        }
    }
    Image::new_owned(px, SIZE as u32, SIZE as u32)
}

/// The icon in round dots on a 7x7 grid, like the window's own buttons. Running with a known
/// time left, it writes the minutes until the GPU is free instead.
fn icon_of(mood: Mood, number: Option<&str>) -> Image<'static> {
    if let Some(text) = number {
        return number_icon(text);
    }
    if mood == Mood::Idle {
        // One soft grey disc: a grid of small dots blurs into a checker at tray size.
        return disc(0.22, IDLE_GREY);
    }
    let (rows, rgb): ([&str; 7], [u8; 3]) = match mood {
        Mood::Run => (["0011100", "0111110", "1111111", "1111111", "1111111", "0111110", "0011100"], ORANGE),
        Mood::Wait => (["0011100", "0100010", "1000001", "1000001", "1000001", "0100010", "0011100"], ORANGE),
        Mood::Paused => (["0110110"; 7], ORANGE),
        Mood::Outside => (["0011100", "0011100", "0011100", "0011100", "0000000", "0011100", "0011100"], WHITE),
        Mood::Idle => (["0000000"; 7], GREY), // drawn as a disc above
        Mood::Off => (["0011100", "0100010", "1000001", "1000001", "1000001", "0100010", "0011100"], GREY),
    };
    // The colour of each dot; None where there is none.
    let mut dot: [[Option<[u8; 3]>; 7]; 7] = [[None; 7]; 7];
    for (y, row) in rows.iter().enumerate() {
        for (x, b) in row.bytes().enumerate() {
            if b == b'1' {
                dot[y][x] = Some(rgb);
            }
        }
    }
    const SIZE: usize = 32;
    let pitch = SIZE as f64 / 7.0;
    let r = pitch * 0.4;
    let mut px = vec![0u8; SIZE * SIZE * 4];
    for y in 0..SIZE {
        for x in 0..SIZE {
            // 4x4 samples per pixel, for soft edges
            let mut cover: f64 = 0.0;
            let mut color = rgb;
            for sy in 0..4 {
                for sx in 0..4 {
                    let (fx, fy) = (x as f64 + (sx as f64 + 0.5) / 4.0, y as f64 + (sy as f64 + 0.5) / 4.0);
                    let (gx, gy) = ((fx / pitch) as usize, (fy / pitch) as usize);
                    if let Some(c) = dot.get(gy).and_then(|row| row.get(gx)).copied().flatten() {
                        let (cx, cy) = ((gx as f64 + 0.5) * pitch, (gy as f64 + 0.5) * pitch);
                        if (fx - cx).powi(2) + (fy - cy).powi(2) <= r * r {
                            cover += 1.0 / 16.0;
                            color = c;
                        }
                    }
                }
            }
            let i = (y * SIZE + x) * 4;
            px[i..i + 3].copy_from_slice(&color);
            px[i + 3] = (cover * 255.0).round() as u8;
        }
    }
    Image::new_owned(px, SIZE as u32, SIZE as u32)
}

/// The tray's moving parts: the pause item's words change with the hold.
struct Tray {
    pause: MenuItem<Wry>,
    shown: Mutex<Option<Shown>>,
}

/// Orders from the tray go down the same line as the page's, with ids the page never uses.
static TRAY_IDS: AtomicI64 = AtomicI64::new(1_000_000_000);

fn show_in_tray(app: &AppHandle, line: &str) {
    let Some(tray) = app.try_state::<Tray>() else { return };
    let now = mood_of(line);
    let mut shown = lock(&tray.shown);
    if shown.as_ref() == Some(&now) {
        return;
    }
    let (mood, words, hold, number) = now.clone();
    if shown.as_ref().map(|s| (s.0, s.3.clone())) != Some((mood, number.clone())) {
        if let Some(icon) = app.tray_by_id("main") {
            let _ = icon.set_icon(Some(icon_of(mood, number.as_deref())));
        }
    }
    if let Some(icon) = app.tray_by_id("main") {
        let _ = icon.set_tooltip(Some(format!("kawaribanko — {words}")));
    }
    let _ = tray.pause.set_text(if hold { tr("再開", "Resume") } else { tr("一時停止", "Pause") });
    let _ = tray.pause.set_enabled(mood != Mood::Off);
    *shown = Some(now);
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        if pop::from_tray() {
            pop::show(&w);
            return;
        }
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn toggle_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
        } else {
            show_window(app);
        }
    }
}

fn pause_from_tray(app: &AppHandle) {
    let hold = app.try_state::<Tray>().and_then(|t| lock(&t.shown).as_ref().map(|s| s.2)).unwrap_or(false);
    let op = if hold { "release" } else { "hold" };
    let id = TRAY_IDS.fetch_add(1, Ordering::Relaxed);
    if let Some(tx) = lock(&app.state::<Feed>().orders).as_ref() {
        let _ = tx.try_send(json!({ "id": id, "op": op }).to_string());
    }
}

fn make_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", tr("表示", "Show"), true, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", tr("一時停止", "Pause"), false, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", tr("終了", "Quit"), true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&show, &pause, &sep, &quit])?;
    TrayIconBuilder::with_id("main")
        .icon(icon_of(Mood::Off, None))
        .tooltip(format!("kawaribanko — {}", tr("接続中…", "Connecting…")))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "show" => show_window(app),
            "pause" => pause_from_tray(app),
            "quit" => {
                record::write(tr("トレイの「終了」が押された", "Quit chosen from the tray"));
                app.exit(0)
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            // Where the icon is, from any event that says, for the menu's 表示 before a click.
            if let TrayIconEvent::Enter { rect, .. } | TrayIconEvent::Move { rect, .. } = &ev {
                let (p, s) = (rect.position.to_physical::<i32>(1.0), rect.size.to_physical::<i32>(1.0));
                pop::seen((p.x, p.y, s.width, s.height));
            }
            if let TrayIconEvent::Click {
                button: MouseButton::Left, button_state: MouseButtonState::Up, rect, ..
            } = ev
            {
                if pop::from_tray() {
                    let (p, s) = (rect.position.to_physical::<i32>(1.0), rect.size.to_physical::<i32>(1.0));
                    pop::clicked(tray.app_handle(), (p.x, p.y, s.width, s.height));
                } else {
                    toggle_window(tray.app_handle());
                }
            }
        })
        .build(app)?;
    app.manage(Tray { pause, shown: Mutex::new(None) });
    Ok(())
}

/// This PC's CPU and RAM, in percent, once a second.
fn keep_measuring(app: AppHandle) {
    let mut sys = match sysinfo::System::new() {
        Ok(s) => s,
        Err(_) => return, // the bars stay empty
    };
    loop {
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let ram = match sys.total_memory() {
            0 => None,
            total => Some(100.0 * sys.used_memory() as f64 / total as f64),
        };
        let _ = app.emit("pc", json!({ "cpu": sys.global_cpu_usage(), "ram": ram }));
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// One order from the page down to the feed, rebuilt here from typed fields.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn send(
    id: i64,
    op: String,
    ids: Option<Vec<i64>>,
    before: Option<i64>,
    version: Option<i64>,
    order: Option<Vec<i64>>,
    feed: State<Feed>,
) -> Result<(), String> {
    let line = match op.as_str() {
        "hold" | "release" | "auto" => json!({ "id": id, "op": op }),
        "move" => json!({
            "id": id,
            "op": op,
            "ids": ids.ok_or("ids missing")?,
            "before": before,
            "version": version.ok_or("version missing")?,
            "order": order,
        }),
        _ => return Err("unknown op".into()),
    };
    let guard = lock(&feed.orders);
    let tx = guard.as_ref().ok_or(tr("窓口に接続していません", "Not connected to the queue"))?;
    tx.try_send(line.to_string()).map_err(|e| match e {
        TrySendError::Full(_) => tr("窓口が混み合っています", "The queue is busy").to_string(),
        TrySendError::Disconnected(_) => tr("窓口に接続していません", "Not connected to the queue").to_string(),
    })
}

/// What the feed said last, for the page when it loads.
#[tauri::command]
fn last(feed: State<Feed>) -> Option<String> {
    lock(&feed.last).clone()
}

#[tauri::command]
fn set_on_top(on: bool, window: WebviewWindow) -> Result<(), String> {
    window.set_always_on_top(on).map_err(|e| e.to_string())
}

/// Starting with Windows' login: sets it when `on` is given, and says whether it is on.
#[tauri::command]
fn autostart(on: Option<bool>, app: AppHandle) -> Result<bool, String> {
    let launch = app.autolaunch();
    match on {
        Some(true) => launch.enable().map_err(|e| e.to_string())?,
        Some(false) => launch.disable().map_err(|e| e.to_string())?,
        None => {}
    }
    launch.is_enabled().map_err(|e| e.to_string())
}

/// Starting with the login is on by default: set once, on the first start, and marked done so
/// that the owner turning it off in the settings is not undone at the next start.
fn start_with_login_once(app: &AppHandle) {
    let Ok(dir) = app.path().app_config_dir() else { return };
    let mark = dir.join("autostart-set");
    if mark.exists() {
        return;
    }
    if app.autolaunch().enable().is_ok() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&mark, "");
    }
}

/// Whether the window comes out of the tray (true) or stays on the desktop (false).
#[tauri::command]
fn placement() -> bool {
    pop::from_tray()
}

#[tauri::command]
fn set_placement(tray: bool, window: WebviewWindow) {
    pop::set(window.app_handle(), tray);
    if !tray {
        pop::unpad(&window);
    }
    if tray && window.is_visible().unwrap_or(false) {
        snap::clear(&window);
        pop::place(&window);
    }
}

/// The close button of a floating window: back into the tray.
#[tauri::command]
fn close(window: WebviewWindow) {
    pop::put_away(&window);
}

/// The page has the card out of sight and is ready to slide it out of the tray.
#[tauri::command]
fn ready(window: WebviewWindow) {
    pop::ready(&window);
}

/// The page's language, "ja" or "en", the same as the tray's.
#[tauri::command]
fn language() -> &'static str {
    lang::code()
}

/// The taskbar's side the page keeps clear, and whether the card floats (its close button
/// shows): for a page loaded again, which missed the events that set them.
#[tauri::command]
fn shape() -> serde_json::Value {
    json!({ "pad": pop::padding().map(|p| p.0), "float": pop::floating() })
}

/// The edges of the screen the window is stuck to, so the page squares its corners there.
#[tauri::command]
fn stuck() -> snap::Stuck {
    snap::stuck()
}

/// The window follows the card's size (folded, full, settings).
#[tauri::command]
fn fit(width: f64, height: f64, window: WebviewWindow) -> Result<(), String> {
    if !(width.is_finite() && height.is_finite()) || width < 40.0 || height < 20.0 || width > 2000.0 || height > 2000.0
    {
        return Err("size out of range".into());
    }
    pop::measured(width, height);
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let card: PhysicalSize<u32> = LogicalSize::new(width.ceil(), height.ceil()).to_physical(scale);
    // Out of the tray the window also holds the gap to the taskbar.
    let (w, h) = if pop::from_tray() { pop::window_size((card.width, card.height)) } else { (card.width, card.height) };
    snap::resize(&window, PhysicalSize::new(w, h)).map_err(|e| e.to_string())?;
    if pop::from_tray() && window.is_visible().unwrap_or(false) {
        pop::refit(&window); // beside the taskbar at the new size, or where it was dragged
    }
    Ok(())
}

fn main() {
    record::catch_panics();
    end_children_with_us();
    tauri::Builder::default()
        // A second start shows the window of the first, instead of a second tray and feed.
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_window(app)))
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                // The page sets the size; only where the window stood is kept.
                .with_state_flags(tauri_plugin_window_state::StateFlags::POSITION)
                .build(),
        )
        .manage(Feed::default())
        .invoke_handler(tauri::generate_handler![
            send,
            last,
            set_on_top,
            fit,
            autostart,
            stuck,
            shape,
            language,
            placement,
            set_placement,
            ready,
            close
        ])
        .on_window_event(|window, event| {
            // Closing (Alt+F4) only hides: the widget ends from the tray's menu.
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = window.hide();
                }
                tauri::WindowEvent::Focused(false) => {
                    if let Some(w) = window.app_handle().get_webview_window(window.label()) {
                        pop::lost_focus(&w);
                    }
                }
                tauri::WindowEvent::Moved(at) => {
                    // Out of the tray, a drag sets it floating; floating or on the desktop, it
                    // sticks to the edges.
                    if pop::from_tray() {
                        pop::moved((at.x, at.y));
                    }
                    if !pop::from_tray() || pop::floating() {
                        if let Some(w) = window.app_handle().get_webview_window(window.label()) {
                            snap::moved(&w);
                        }
                    }
                }
                _ => {}
            }
        })
        .setup(|app| {
            // Here, not first thing: a second start ends inside the single-instance plugin, and
            // must not write a start (and a "vanished" line) over the running one.
            record::started();
            make_tray(app)?;
            if let Some(w) = app.get_webview_window("main") {
                snap::magnet(&w);
                ontop::keep(&w);
                #[cfg(windows)]
                revive::watch(&w);
            }
            // Out of the tray, it starts hidden and comes out on a click, or where it was left
            // floating; on the desktop it starts where it was left.
            let tray = pop::load(app.handle());
            if let Some(w) = app.get_webview_window("main") {
                if tray {
                    pop::start(&w); // out at once if it was left floating
                } else {
                    let _ = w.show();
                }
            }
            start_with_login_once(app.handle());
            let handle = app.handle().clone();
            std::thread::spawn(move || keep_feeding(handle));
            let handle = app.handle().clone();
            std::thread::spawn(move || keep_measuring(handle));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("the widget could not start")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                // Close the feed's stdin: it ends by itself in WSL, and wsl.exe with it. The job
                // object above is for the ends that skip this (a crash, a kill).
                *lock(&app.state::<Feed>().orders) = None;
                std::thread::sleep(Duration::from_millis(300));
                record::ended_by(tr("窓が閉じた", "the window closed"));
            }
        });
}

#[cfg(test)]
mod tests {

    /// Shows one notification, to see that Windows names it kawaribanko: `cargo test -- --ignored toast`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn toast_shows() {
        register_app_id(Some(std::env::temp_dir().join("kawaribanko-notify.png")));
        tauri_winrt_notification::Toast::new(APP_ID)
            .title("GPUが窓口の外で使われています")
            .text1("2件が待っています（最長3分）。外の作業が終われば順に始まります")
            .show()
            .expect("the notification shows");
    }
    use super::*;

    #[test]
    fn minutes_fit_in_two_characters() {
        assert_eq!(minutes_text(5.0), "1");
        assert_eq!(minutes_text(61.0), "1");
        assert_eq!(minutes_text(146.0), "2");
        assert_eq!(minutes_text(99.0 * 60.0), "99");
        assert_eq!(minutes_text(150.0 * 60.0), "2h");
        assert_eq!(minutes_text(30.0 * 3600.0), "9h");
    }

    #[test]
    fn the_icon_writes_when_the_gpu_frees_up() {
        let line = |runs: &str| {
            format!(
                r#"{{"status":{{"running":[{runs}],"queue":[],"hold":false,"ready":true,"gpu":{{"state":"free"}}}}}}"#
            )
        };
        assert_eq!(mood_of(&line(r#"{"remaining":30},{"remaining":200}"#)).3.as_deref(), Some("3"));
        assert_eq!(mood_of(&line(r#"{"remaining":30},{"remaining":null}"#)).3, None);
        assert_eq!(mood_of(&line("")).3, None);
    }

    /// Writes the icons as PPM on the taskbar's grey, to look at: `cargo test -- --ignored dump`.
    #[test]
    #[ignore]
    fn dump_icons() {
        let dir = std::env::var("ICON_DIR").unwrap_or_else(|_| ".".into());
        let all = [
            ("n4", icon_of(Mood::Run, Some("4"))),
            ("n12", icon_of(Mood::Run, Some("12"))),
            ("n2h", icon_of(Mood::Run, Some("2h"))),
            ("run", icon_of(Mood::Run, None)),
            ("idle", icon_of(Mood::Idle, None)),
        ];
        for (name, img) in all {
            let mut out = b"P6 32 32 255\n".to_vec();
            for p in img.rgba().chunks(4) {
                let a = p[3] as u32;
                for &c in &p[..3] {
                    out.push(((c as u32 * a + 0x1c * (255 - a)) / 255) as u8);
                }
            }
            std::fs::write(format!("{dir}/{name}.ppm"), out).unwrap();
        }
    }
}
