use std::time::{Duration, Instant};

use base64::Engine;
use tauri::{Manager, webview_version};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::{app::get_app_handle, error::Result};

use super::IntegrityError;

pub fn validate_webview_runtime() -> std::result::Result<(), IntegrityError> {
    match webview_version() {
        Ok(version) => {
            let major: u32 = version
                .split('.')
                .next()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            if major < 110 {
                Err(IntegrityError::WebviewRuntimeOutdated)
            } else {
                Ok(())
            }
        }
        Err(_) => Err(IntegrityError::WebviewRuntimeNotInstalled),
    }
}

pub fn show_not_installed_dialog(app: &tauri::AppHandle) -> Result<()> {
    let ok_pressed = app
        .dialog()
        .message(t!("runtime.not_found_description"))
        .title(t!("runtime.not_found"))
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCustom(
            t!("runtime.download").to_string(),
        ))
        .blocking_show();
    if ok_pressed {
        open_webview2_download()?;
    }
    Ok(())
}

pub fn show_outdated_dialog(app: &tauri::AppHandle) -> Result<()> {
    let ok_pressed = app
        .dialog()
        .message(t!("runtime.outdated_description", min_version = "110"))
        .title(t!("runtime.outdated"))
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCustom(
            t!("runtime.download").to_string(),
        ))
        .blocking_show();
    if ok_pressed {
        open_webview2_download()?;
    }
    Ok(())
}

fn open_webview2_download() -> Result<()> {
    let url = "https://developer.microsoft.com/en-us/microsoft-edge/webview2/?form=MA13LH#download";
    crate::windows_api::WindowsApi::execute(url.to_string(), None, None, false)
}

/// How long a single probe is allowed to take before it is judged as failed.
/// Creating a webview window dispatches to the event loop and can take seconds
/// on a busy system (the widget manager documents multi-second creations even
/// in debug builds), so this must be generous — a too-tight timeout turned an
/// intermittent slow start into a hard setup failure.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// Probes are retried before giving up: WebView2 initialization can be slow on
/// a busy system but recovers on the next attempt (all three logged setup
/// failures in the field succeeded right after a restart).
const PROBE_MAX_ATTEMPTS: u32 = 3;
/// Pause between probe attempts, letting the event loop drain whatever stalled
/// the previous one.
const PROBE_RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long `cleanup_stale_probe_window` waits for a leftover probe window to
/// leave the manager before giving up (destroy dispatches to the event loop).
const PROBE_LABEL_FREE_WAIT: Duration = Duration::from_secs(2);
const PROBE_LABEL_FREE_POLL: Duration = Duration::from_millis(20);

/// Destroys a leftover probe window from a previous attempt (a stalled or
/// panicked probe leaves its label registered in the manager), then waits for
/// the manager to drop it so the next `build` cannot fail with
/// `WebviewLabelAlreadyExists`. Runs on the async context thread; `destroy`
/// dispatches to the event loop, so it never blocks the caller on UI work.
fn cleanup_stale_probe_window(label: &str) {
    let handle = get_app_handle();
    if let Some(stale) = handle.get_webview_window(label) {
        log::warn!("Destroying stale integrity probe window from a previous attempt.");
        let _ = stale.destroy();
        let deadline = Instant::now() + PROBE_LABEL_FREE_WAIT;
        while handle.get_webview_window(label).is_some() {
            if Instant::now() >= deadline {
                log::error!("Stale integrity probe window did not close in time.");
                return;
            }
            std::thread::sleep(PROBE_LABEL_FREE_POLL);
        }
    }
}

/// Try creating a webview window, tauri for some reason could panic stopping the setup hook and for some reason
/// the panic hook is not catching this so this implementation is a workaround for that.
///
/// The probe outcome is always reported through the channel — including build
/// errors and panics. A dropped channel (sender gone without sending) means
/// the probe thread stalled inside `build` and must be judged as a failure,
/// never as a success.
pub async fn check_for_webview_optimal_state() -> bool {
    log::info!("Testing webview optimal state...");

    let label = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("@dockbar/integrity");

    for attempt in 1..=PROBE_MAX_ATTEMPTS {
        // A stalled or panicked attempt leaves the label registered (or the
        // probe thread still inside `build`); clear the leftover before
        // spawning a new probe so it cannot trip over the previous one.
        cleanup_stale_probe_window(&label);
        tokio::time::sleep(PROBE_RETRY_DELAY).await;

        let probe_label = label.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();

        std::thread::spawn(move || {
            let report = |ok: bool| {
                // The receiver may already be gone (timeout of a previous
                // attempt); a failed send is fine, the thread just exits.
                let _ = tx.send(ok);
            };

            let result = std::panic::catch_unwind(|| {
                let window = tauri::WebviewWindowBuilder::new(
                    get_app_handle(),
                    &probe_label,
                    tauri::WebviewUrl::App("vanilla/integrity/index.html".into()),
                )
                .visible(false)
                .build()?;
                window.hwnd()?; // build could not fail so we check for the handle.
                window.destroy()?; // close the fake window
                Ok::<(), crate::error::AppError>(())
            });

            match result {
                Ok(Ok(())) => report(true),
                Ok(Err(err)) => {
                    log::error!("Webview optimal state probe failed: {err:?}");
                    report(false)
                }
                Err(_panic) => {
                    log::error!("Webview optimal state probe panicked.");
                    report(false)
                }
            }
        });

        let attempt_result = match tokio::time::timeout(PROBE_TIMEOUT, rx).await {
            // success report from the probe thread
            Ok(Ok(true)) => Ok(true),
            // failure report (build error or panic inside the probe)
            Ok(Ok(false)) => Err(false),
            // probe thread stalled past the timeout: its late report lands on a
            // dropped receiver and is ignored
            Ok(Err(_)) | Err(_) => Err(true),
        };

        if attempt_result.is_ok() {
            log::info!("Webview optimal state confirmed.");
            return true;
        }

        let stalled = matches!(attempt_result, Err(true));
        if attempt < PROBE_MAX_ATTEMPTS {
            log::warn!(
                "Webview optimal state check {} (attempt {attempt}/{PROBE_MAX_ATTEMPTS}), retrying...",
                if stalled { "timed out" } else { "failed" }
            );
        } else {
            log::error!("Webview optimal state check failed after {PROBE_MAX_ATTEMPTS} attempts.");
        }
    }

    false
}
