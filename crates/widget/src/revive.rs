//! The page lives in WebView2's own processes. When the one that draws it dies (out of memory,
//! killed, stuck), WebView2 shows its error page ("このページには問題があります") in the window
//! and nothing redraws it: the widget looks broken until it is restarted. WebView2 says when one
//! of its processes failed; when the one drawing the page has exited, the page is loaded again.
//! A renderer only slow to answer is left alone (it is raised again and again while it swaps), and
//! a dead browser process is only written down: restarting from here would take the new widget
//! down with this one's job object.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager, WebviewWindow};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
};
use webview2_com::ProcessFailedEventHandler;

use crate::lang::{ja, tr};

/// Reloads closer together than this wait: a page that dies at once again is not reloaded in a
/// tight loop, which would only eat the memory it died for.
const SPACING: Duration = Duration::from_secs(10);

/// What to do about a failed process of the given kind.
#[derive(Debug, PartialEq)]
enum Fix {
    Reload,
    Note,
    Nothing,
}

fn fix_for(kind: COREWEBVIEW2_PROCESS_FAILED_KIND) -> Fix {
    match kind {
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => Fix::Note,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
        | COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => Fix::Reload,
        // The GPU process and the helpers come back by themselves; the page goes on.
        _ => Fix::Nothing,
    }
}

static LAST: Mutex<Option<Instant>> = Mutex::new(None);

/// Watches the window's WebView2 and brings the page back when its process fails.
pub fn watch(window: &WebviewWindow) {
    let app = window.app_handle().clone();
    let _ = window.with_webview(move |pw| {
        // SAFETY: COM calls on the webview's own thread, which with_webview runs this on.
        unsafe {
            let Ok(core) = pw.controller().CoreWebView2() else { return };
            let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let kind = match args {
                    Some(a) => {
                        let mut k = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                        a.ProcessFailedKind(&mut k)?;
                        k
                    }
                    None => return Ok(()),
                };
                act(&app, fix_for(kind), kind.0);
                Ok(())
            }));
            let mut token = 0i64;
            if core.add_ProcessFailed(&handler, &mut token).is_err() {
                crate::record::write(tr("描画の見張りを付けられなかった", "Could not watch the renderer"));
            }
        }
    });
}

fn act(app: &AppHandle, fix: Fix, kind: i32) {
    match fix {
        Fix::Nothing => {}
        Fix::Note => {
            crate::record::write(&if ja() {
                format!("WebView2 が落ちた（種類 {kind}）。窓は起こし直すまで描けない")
            } else {
                format!("WebView2 failed (kind {kind}); the window cannot draw until the widget restarts")
            });
        }
        Fix::Reload => {
            let wait = {
                let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
                // One already waiting covers this one too.
                if last.is_some_and(|t| t > Instant::now()) {
                    return;
                }
                let wait = last.map(|t| SPACING.saturating_sub(t.elapsed())).unwrap_or_default();
                *last = Some(Instant::now() + wait);
                wait
            };
            crate::record::write(&if ja() {
                format!("描画のプロセスが落ちた（種類 {kind}）。読み直す")
            } else {
                format!("The renderer process failed (kind {kind}); reloading")
            });
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                if let Some(w) = app.get_webview_window("main") {
                    if w.reload().is_err() {
                        crate::record::write(tr("読み直せなかった", "Could not reload"));
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_page_is_reloaded_and_nothing_else_is() {
        assert_eq!(fix_for(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED), Fix::Reload);
        assert_eq!(fix_for(COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED), Fix::Note);
        assert_eq!(
            fix_for(webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED),
            Fix::Nothing
        );
    }
}
