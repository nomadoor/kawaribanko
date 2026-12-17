//! The page lives in WebView2's own processes. When the one that draws it dies (out of memory,
//! killed, stuck), WebView2 shows its error page ("このページには問題があります") in the window
//! and nothing redraws it: the widget looks broken until it is restarted. WebView2 says when one
//! of its processes failed; the page is loaded again, or the whole widget restarted when the
//! browser process itself is gone.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager, WebviewWindow};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
};
use webview2_com::ProcessFailedEventHandler;

/// Reloads closer together than this wait: a page that dies at once again is not reloaded in a
/// tight loop, which would only eat the memory it died for.
const SPACING: Duration = Duration::from_secs(10);

/// What to do about a failed process of the given kind.
#[derive(Debug, PartialEq)]
enum Fix {
    Reload,
    Restart,
    Nothing,
}

fn fix_for(kind: COREWEBVIEW2_PROCESS_FAILED_KIND) -> Fix {
    match kind {
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => Fix::Restart,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
        | COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED
        | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => Fix::Reload,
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
                crate::record::write("描画の見張りを付けられなかった");
            }
        }
    });
}

fn act(app: &AppHandle, fix: Fix, kind: i32) {
    match fix {
        Fix::Nothing => {}
        Fix::Restart => {
            crate::record::write(&format!("WebView2 が落ちた（種類 {kind}）。窓を起こし直す"));
            app.restart();
        }
        Fix::Reload => {
            let wait = {
                let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
                let wait = last.map(|t| SPACING.saturating_sub(t.elapsed())).unwrap_or_default();
                *last = Some(Instant::now() + wait);
                wait
            };
            crate::record::write(&format!("描画のプロセスが落ちた（種類 {kind}）。読み直す"));
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                if let Some(w) = app.get_webview_window("main") {
                    if w.reload().is_err() {
                        crate::record::write("読み直せなかった");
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
    fn a_dead_page_is_reloaded_and_a_dead_browser_restarts_the_widget() {
        assert_eq!(fix_for(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED), Fix::Reload);
        assert_eq!(fix_for(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE), Fix::Reload);
        assert_eq!(fix_for(COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED), Fix::Restart);
        assert_eq!(fix_for(webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED), Fix::Nothing);
    }
}
