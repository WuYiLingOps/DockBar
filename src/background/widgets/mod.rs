pub mod cli;
pub mod dock;
pub mod env_recovery;
pub mod loader;
pub mod manager;
pub mod permissions;
pub mod popups;
pub mod webview;

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

use dockbar_core::{
    Rect,
    handlers::DockBarEvent,
    resource::ResourceId,
    state::{
        Alignment, WidgetDebugInfo, WidgetInstanceMode, WidgetStatus, WidgetTriggerPayload,
        context_menu::ContextMenu, dialog::Dialog,
    },
    system_state::{AppBarEdge, ZOrder},
};
use tauri::{Emitter, Manager};
use windows::Win32::Foundation::{HWND, RECT};

use crate::{
    app::{emit_to_webviews, get_app_handle},
    error::Result,
    resources::RESOURCES,
    state::application::FULL_STATE,
    utils::{atomic_write_file, constants::DOCKBAR_COMMON, lock_free::SyncHashMap},
    widgets::{manager::WIDGET_MANAGER, webview::WidgetWebviewLabel},
    windows_api::{
        AppBarData, WindowsApi,
        input::{Keyboard, Mouse},
    },
};

static PENDING_TRIGGERS: LazyLock<
    SyncHashMap<WidgetWebviewLabel, (WidgetTriggerPayload, Instant)>,
> = LazyLock::new(SyncHashMap::new);

/// Whether `hwnd` still refers to a live window. Shell bar (appbar) calls with
/// a destroyed handle fail with `0x80070578` (invalid window handle).
fn is_valid_window(hwnd: HWND) -> bool {
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
}

/// The invoking webview's hwnd, or `None` when the window is already gone
/// (either `hwnd()` errors or the handle fails `IsWindow`). Used for owner
/// hwnds so a dead owner degrades to "no owner" instead of failing the popup.
fn self_hwnd_if_valid(webview: &tauri::WebviewWindow) -> Option<isize> {
    let hwnd = webview.hwnd().ok()?.0;
    if is_valid_window(HWND(hwnd)) {
        Some(hwnd as isize)
    } else {
        None
    }
}

/// How long a queued trigger stays valid. It covers the time a lazy webview needs
/// to boot and report ready; older payloads are dropped instead of firing late.
const PENDING_TRIGGER_TTL: Duration = Duration::from_secs(30);

fn trigger_widget_inner(payload: WidgetTriggerPayload, owner_hwnd: Option<isize>) -> Result<()> {
    trigger_widget_inner_ex(payload, owner_hwnd, false)
}

/// `internal: true` skips the setup guard: the corrupted-settings dialog can
/// fire from `read_settings` while setup is still in progress and must not be
/// turned away with "DockBar is still initializing". User-facing CLI/tray
/// requests keep the guard so they get an honest error instead of a misleading
/// "Widget deployment not found".
fn trigger_widget_inner_ex(
    mut payload: WidgetTriggerPayload,
    owner_hwnd: Option<isize>,
    internal: bool,
) -> Result<()> {
    // Deployments only exist once setup finished; reporting them as "not found"
    // while the app is still booting (or died booting) sends users chasing the
    // wrong problem. Fail with the actual state instead.
    if !internal && !crate::is_setup_completed() {
        return Err(if crate::is_setup_failed() {
            "DockBar failed to initialize; restart the application".to_string()
        } else {
            "DockBar is still initializing; try again in a moment".to_string()
        }
        .into());
    }

    let state = FULL_STATE.load();
    if !state.is_widget_enabled(&payload.id) {
        return Err("Can't trigger a disabled widget".into());
    }

    let widget = RESOURCES
        .widgets
        .read_sync(&payload.id, |_, w| w.clone())
        .ok_or("Widget not found")?;

    let monitor_id = payload.monitor_id.as_ref().map(|id| id.to_string());
    let label = WidgetWebviewLabel::new(
        &payload.id,
        monitor_id.as_deref(),
        payload.instance_id.as_ref(),
    );

    let Some(deployment) = WIDGET_MANAGER.deployment(&payload.id) else {
        return Err(format!("Widget deployment not found: {}", payload.id).into());
    };

    match widget.instances {
        WidgetInstanceMode::Single => {}
        WidgetInstanceMode::ReplicaByMonitor => {
            if payload.monitor_id.is_none() {
                return Err("Monitor id is required for replica by monitor widgets".into());
            }
        }
        WidgetInstanceMode::Multiple => {
            let Some(instance_id) = &payload.instance_id else {
                return Err("Instance id is required for multiple instance widgets".into());
            };

            if !deployment.pods.contains_key(&label) {
                deployment.create_runtime_instance(instance_id, owner_hwnd);
            }
        }
    }

    match &mut payload.desired_position {
        None => payload.desired_position = Some(Mouse::get_cursor_pos()?),
        // `i32::MIN` marks an axis as unset, so it falls back to the cursor position on
        // that axis while keeping the caller-provided value on the other.
        Some(pos) if pos.x == i32::MIN || pos.y == i32::MIN => {
            let cursor = Mouse::get_cursor_pos()?;
            if pos.x == i32::MIN {
                pos.x = cursor.x;
            }
            if pos.y == i32::MIN {
                pos.y = cursor.y;
            }
        }
        Some(_) => {}
    }

    if !WIDGET_MANAGER.is_ready(&label) {
        log::trace!("Trigger postponed, because widget instance is not ready: {label}");
        PENDING_TRIGGERS.upsert(label.clone(), (payload, Instant::now()));

        deployment.start_webview(&label);
        return Ok(());
    }

    get_app_handle().emit_to(label.raw, DockBarEvent::WidgetTriggered, &payload)?;
    Ok(())
}

/// Trigger a dialog from backend code (no owner webview; button events are emitted globally).
pub fn trigger_dialog_backend(dialog: Dialog) -> Result<()> {
    let mut payload = WidgetTriggerPayload::new("@dockbar/dialog".into());
    payload.instance_id = Some(dialog.identifier);
    payload.align_x = Some(Alignment::Center);
    payload.align_y = Some(Alignment::Center);

    payload.add_custom_arg("dialog", serde_json::to_value(&dialog)?);

    // Internal dialog: skips the setup guard, because the corrupted-settings
    // dialog fires from `read_settings` while setup is still in progress.
    trigger_widget_inner_ex(payload, None, true)
}

pub fn show_settings() -> Result<()> {
    crate::tauri_handlers::Handlers::trigger_widget(WidgetTriggerPayload::new(
        "@dockbar/settings".into(),
    ))
}

fn widget_data_dir(webview: &tauri::WebviewWindow) -> Result<PathBuf> {
    let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
    let data_dir = DOCKBAR_COMMON.app_data_dir().join("data");

    let folder = match &*label.widget_id {
        ResourceId::Local(id) => id.trim_start_matches("@").replace("/", "-"),
        ResourceId::Remote(uuid) => uuid.to_string(),
    };

    let path = data_dir.join(folder);
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

pub fn notify_widget_statuses_change() {
    std::thread::spawn(|| {
        let mut result = Vec::new();
        WIDGET_MANAGER.deployments.for_each(|(_, deployment)| {
            deployment.pods.for_each(|(_, pod)| {
                result.push(WidgetDebugInfo {
                    label: pod.label.raw.clone(),
                    widget_id: pod.label.widget_id.to_string(),
                    monitor_id: pod.label.monitor_id.as_ref().map(|m| m.to_string()),
                    instance_id: pod.label.instance_id.map(|id| id.to_string()),
                    status: *pod.status(),
                    webview_window_id: pod.hwnd(),
                });
            });
        });
        emit_to_webviews(DockBarEvent::WidgetDebugInfoChanged, result);
    });
}

fn resolve_safe_path(base: &Path, filename: &str) -> Result<PathBuf> {
    let filename_path = PathBuf::from(filename);

    if filename_path.is_absolute() {
        return Err("Absolute paths are not allowed".into());
    }

    let joined = base.join(filename_path);
    let base_canon = base.canonicalize()?;

    let target_canon = joined.canonicalize().or_else(|_| {
        // if file does not exist, canonicalize the parent
        let parent = joined.parent().ok_or("Invalid path")?;
        let parent_canon = parent.canonicalize()?;
        Result::Ok(parent_canon.join(joined.file_name().ok_or("Invalid filename")?))
    })?;

    if !target_canon.starts_with(&base_canon) {
        return Err("Path traversal attempt detected >:(".into());
    }

    Ok(target_canon)
}

impl crate::tauri_handlers::Handlers {
    pub fn set_current_widget_status(
        webview: tauri::WebviewWindow,
        status: WidgetStatus,
    ) -> Result<()> {
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        WIDGET_MANAGER.set_status(&label, status);

        if let Some((pending, queued_at)) = PENDING_TRIGGERS.remove(&label) {
            if queued_at.elapsed() <= PENDING_TRIGGER_TTL {
                log::info!("Emitting pending trigger for {label}");
                get_app_handle().emit_to(label.raw, DockBarEvent::WidgetTriggered, &pending)?;
            } else {
                log::warn!(
                    "Dropping pending trigger for {label}: it was queued longer than {PENDING_TRIGGER_TTL:?}"
                );
            }
        }
        Ok(())
    }

    pub fn trigger_widget(payload: WidgetTriggerPayload) -> Result<()> {
        trigger_widget_inner(payload, None)
    }

    pub fn trigger_context_menu(
        webview: tauri::WebviewWindow,
        menu: ContextMenu,
        forward_to: Option<String>,
    ) -> Result<()> {
        let owner = WidgetWebviewLabel::try_from_raw(webview.label())?;
        // A destroyed owner (window rebuilt between the click and this handler)
        // must not become the owner hwnd of the new popup: Win32 would refuse
        // to create it with `0x80070578`. Popping up unowned is harmless.
        let owner_hwnd = self_hwnd_if_valid(&webview);

        let mut payload = WidgetTriggerPayload::new("@dockbar/context-menu".into());
        payload.instance_id = Some(menu.identifier);
        payload.align_x = menu.align_x;
        payload.align_y = menu.align_y;

        payload.add_custom_arg("menu", serde_json::to_value(menu)?);
        payload.add_custom_arg("owner", serde_json::to_value(&owner.raw)?);
        payload.add_custom_arg(
            "forwardTo",
            serde_json::to_value(forward_to.unwrap_or(owner.raw))?,
        );
        trigger_widget_inner(payload, owner_hwnd)
    }

    /// Trigger a dialog from within a widget (the owner webview is used for event routing).
    pub fn trigger_dialog(webview: tauri::WebviewWindow, dialog: Dialog) -> Result<()> {
        let owner = WidgetWebviewLabel::try_from_raw(webview.label())?;
        let owner_hwnd = self_hwnd_if_valid(&webview);

        let mut payload = WidgetTriggerPayload::new("@dockbar/dialog".into());
        payload.instance_id = Some(dialog.identifier);

        payload.add_custom_arg("dialog", serde_json::to_value(&dialog)?);
        payload.add_custom_arg("owner", serde_json::to_value(&owner.raw)?);

        trigger_widget_inner(payload, owner_hwnd)
    }

    pub fn get_self_window_handle(webview: tauri::WebviewWindow) -> Result<isize> {
        Ok(webview.hwnd()?.0 as isize)
    }

    pub fn normalize_self_device_pixel_ratio(webview: tauri::WebviewWindow) -> Result<()> {
        webview::lock_rasterization_scale_to_one(&webview)
    }

    pub fn set_self_position(webview: tauri::WebviewWindow, rect: Rect) -> Result<()> {
        use windows::Win32::Graphics::Gdi::*;
        use windows::Win32::UI::WindowsAndMessaging::SWP_ASYNCWINDOWPOS;

        let hwnd = HWND(webview.hwnd()?.0);
        if !is_valid_window(hwnd) {
            // The webview was destroyed while this invoke was in flight
            // (liveness rebuild, env recovery); moving a dead handle just
            // spams `0x80070578 无效的窗口句柄` into the logs.
            log::warn!("Skipping set_self_position: window handle is gone.");
            return Ok(());
        }
        let rect = RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };

        // pre set position for resize in case of multiples dpi
        WindowsApi::move_window(hwnd, &rect)?;
        WindowsApi::set_position(hwnd, None, &rect, SWP_ASYNCWINDOWPOS)?;
        // ensure child windows are redrawn
        unsafe {
            let _ = RedrawWindow(
                Some(hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_FRAME | RDW_ERASE,
            );
        }
        Ok(())
    }

    pub fn set_self_z_order(webview: tauri::WebviewWindow, z_order: ZOrder) -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST,
        };
        let hwnd = HWND(webview.hwnd()?.0);
        if !is_valid_window(hwnd) {
            log::warn!("Skipping set_self_z_order: window handle is gone.");
            return Ok(());
        }

        WindowsApi::set_z_order(
            hwnd,
            match z_order {
                ZOrder::TopMost => HWND_TOPMOST,
                ZOrder::NoTopMost => HWND_NOTOPMOST,
                ZOrder::Top => HWND_TOP,
                ZOrder::Bottom => HWND_BOTTOM,
            },
        )?;

        Ok(())
    }

    pub fn show_start_menu() -> Result<()> {
        // trick for showing the native start menu (the apps-menu widget was removed)
        Keyboard::new().send_keys("{win}")
    }

    pub fn write_data_file(
        webview: tauri::WebviewWindow,
        filename: String,
        content: String,
    ) -> Result<()> {
        let base_path = widget_data_dir(&webview)?;
        let path = resolve_safe_path(&base_path, &filename)?;
        atomic_write_file(&path, content.as_bytes())?;
        Ok(())
    }

    pub fn read_data_file(webview: tauri::WebviewWindow, filename: String) -> Result<String> {
        let base_path = widget_data_dir(&webview)?;
        let path = resolve_safe_path(&base_path, &filename)?;
        Ok(std::fs::read_to_string(path)?)
    }

    pub fn debug_get_widgets_statuses() -> Vec<WidgetDebugInfo> {
        let mut result = Vec::new();
        WIDGET_MANAGER.deployments.for_each(|(_, deployment)| {
            deployment.pods.for_each(|(_, pod)| {
                result.push(WidgetDebugInfo {
                    label: pod.label.raw.clone(),
                    widget_id: pod.label.widget_id.to_string(),
                    monitor_id: pod.label.monitor_id.as_ref().map(|m| m.to_string()),
                    instance_id: pod.label.instance_id.map(|id| id.to_string()),
                    status: *pod.status(),
                    webview_window_id: pod.hwnd(),
                });
            });
        });
        result
    }

    pub fn debug_open_dev_tools(label: String) -> Result<()> {
        let window = get_app_handle()
            .get_webview_window(&label)
            .ok_or("Widget window not found")?;
        window.open_devtools();
        Ok(())
    }

    /// Registers the window as a Shell AppBar and returns the rect the shell
    /// approved for it (which may differ from the requested one when other bars
    /// occupy the same edge, e.g. the native taskbar).
    pub fn register_app_bar(
        webview: tauri::WebviewWindow,
        rect: Rect,
        edge: AppBarEdge,
    ) -> Result<Rect> {
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        log::info!(target: &label.decoded, "Registering as Shell Bar");

        let hwnd = HWND(webview.hwnd()?.0);
        if !is_valid_window(hwnd) {
            // The webview was destroyed (liveness rebuild, env recovery) while
            // this invoke was in flight; registering with a dead handle is what
            // spammed `0x80070578 无效的窗口句柄` in the logs. Nothing to do.
            log::warn!(target: &label.decoded, "Skipping shell bar registration: window handle is gone.");
            return Ok(rect);
        }
        let rect = RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        let mut app_bar = AppBarData::from_handle(hwnd);
        app_bar.set_rect(rect);
        app_bar.set_edge(edge);
        let approved = app_bar.register_as_new_bar()?;
        Ok(Rect {
            left: approved.left,
            top: approved.top,
            right: approved.right,
            bottom: approved.bottom,
        })
    }

    pub fn unregister_app_bar(webview: tauri::WebviewWindow) -> Result<()> {
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        log::info!(target: &label.decoded, "Unregistering as Shell Bar");

        let hwnd = HWND(webview.hwnd()?.0);
        if !is_valid_window(hwnd) {
            log::warn!(target: &label.decoded, "Skipping shell bar unregistration: window handle is gone.");
            return Ok(());
        }
        let mut app_bar = AppBarData::from_handle(hwnd);
        app_bar.unregister_bar()?;
        Ok(())
    }
}
