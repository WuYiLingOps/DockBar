use std::{collections::HashMap, sync::LazyLock, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use dockbar_core::system_state::UserAppWindowPreview;
use dockbar_utils::{Debounce, debounce};
use image::{DynamicImage, RgbaImage};
use win_screenshot::prelude::capture_window;

use crate::{
    error::{Result, ResultLogExt},
    event_manager,
    hook::HookManager,
    modules::apps::application::{USER_APPS_MANAGER, UserAppWinEvent, UserAppsManager},
    utils::lock_free::SyncHashMap,
    windows_api::{
        WindowsApi,
        event_window::IS_INTERACTIVE_SESSION,
        window::{Window, event::WinEvent},
    },
};

const CAPTURE_WINDOW_INTERVAL: Duration = Duration::from_millis(200);

static WINDOWS_PREVIEWS: LazyLock<WinPreviewManager> = LazyLock::new(WinPreviewManager::create);

/// One-by-one capture queue: sender side, receiver processes in a dedicated thread.
static CAPTURE_TX: LazyLock<crossbeam_channel::Sender<isize>> = LazyLock::new(|| {
    let (tx, rx) = crossbeam_channel::unbounded::<isize>();
    std::thread::Builder::new()
        .name("win-capture-queue".into())
        .spawn(move || {
            for addr in rx {
                if !IS_INTERACTIVE_SESSION.load(std::sync::atomic::Ordering::Acquire) {
                    continue;
                }

                // catch_unwind keeps the queue thread alive when a single capture
                // panics (e.g. a torn window rect racing the capture buffer):
                // a dead thread here disconnected the channel and permanently
                // killed every future preview capture (seen in the 10-31 logs).
                let result = std::panic::catch_unwind(|| {
                    let window = Window::from(addr);
                    if window.is_manageable_from_unelevated() {
                        WINDOWS_PREVIEWS.do_capture(&window).log_error();
                    }
                });
                if let Err(panic) = result {
                    log::error!(
                        "Preview capture for window ({addr:x}) panicked: {}",
                        panic_message(&panic)
                    );
                }
            }
        })
        .log_error();
    tx
});

/// Extracts a printable message from a panic payload without assuming its type.
fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = panic.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = panic.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

struct UserAppWindowPreviewWrap {
    preview: Option<UserAppWindowPreview>,
    capture: Debounce<()>,
}

pub struct WinPreviewManager {
    previews: SyncHashMap<isize, UserAppWindowPreviewWrap>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum WinPreviewEvent {
    Captured(isize),
    Cleaned(isize),
}

event_manager!(WinPreviewManager, WinPreviewEvent);

impl WinPreviewManager {
    pub fn instance() -> &'static Self {
        &WINDOWS_PREVIEWS
    }

    fn create() -> Self {
        let manager = Self {
            previews: SyncHashMap::new(),
        };
        manager.init().log_error();
        manager
    }

    fn init(&self) -> Result<()> {
        // Force initialization of the capture queue thread before any enqueue.
        let _ = &*CAPTURE_TX;

        let windows = UserAppsManager::instance()
            .interactable_windows
            .map(|w| w.hwnd);

        for hwnd in windows {
            self.register_window(hwnd);
        }

        UserAppsManager::subscribe(|e| match e {
            UserAppWinEvent::Added(addr) => {
                WINDOWS_PREVIEWS.register_window(addr);
            }
            UserAppWinEvent::Updated(_) => {}
            UserAppWinEvent::Removed(addr) => {
                if WINDOWS_PREVIEWS.previews.remove(&addr).is_some() {
                    Self::send(WinPreviewEvent::Cleaned(addr));
                }
            }
        });

        HookManager::subscribe(|(event, window)| {
            if !USER_APPS_MANAGER.contains_win(&window) {
                return;
            }
            let addr = window.address();
            match event {
                WinEvent::ObjectNameChange | WinEvent::SynDebouncedRectChange => {
                    WINDOWS_PREVIEWS.enqueue_capture(addr);
                }
                WinEvent::SystemMinimizeEnd => {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(300));
                        WINDOWS_PREVIEWS.enqueue_capture(addr);
                    });
                }
                _ => {}
            }
        });

        Ok(())
    }

    fn register_window(&self, addr: isize) {
        let capture = debounce(
            move |_| {
                if let Err(e) = CAPTURE_TX.send(addr) {
                    log::error!("Failed to enqueue capture: {e}");
                }
            },
            CAPTURE_WINDOW_INTERVAL,
        );
        self.previews.upsert(
            addr,
            UserAppWindowPreviewWrap {
                preview: None,
                capture,
            },
        );
        self.enqueue_capture(addr);
    }

    fn enqueue_capture(&self, addr: isize) {
        self.previews.get(&addr, |wrap| {
            wrap.capture.call(());
        });
    }

    fn do_capture(&self, window: &Window) -> Result<()> {
        if window.is_minimized() {
            return Ok(());
        }

        let addr = window.address();
        log::trace!("capturing window ({addr:x})");

        let buf = capture_window(window.address()).map_err(|_| "Failed to capture window")?;
        let raw = RgbaImage::from_raw(buf.width, buf.height, buf.pixels)
            .ok_or("Failed to create image")?;

        let shadow = WindowsApi::shadow_rect(window.hwnd())?;
        // `crop_imm` clamps the region to the buffer itself, but keep the
        // arithmetic saturating: a window racing across monitors between the
        // GetWindowRect behind `shadow_rect` and the capture can produce a
        // shadow bigger than the buffer, which used to subtract-with-overflow
        // and panic (v1.0.1).
        let crop_x = shadow.left.unsigned_abs();
        let crop_y = shadow.top.unsigned_abs();
        let crop_w = buf
            .width
            .saturating_sub(shadow.left.unsigned_abs() + shadow.right.unsigned_abs());
        let crop_h = buf
            .height
            .saturating_sub(shadow.top.unsigned_abs() + shadow.bottom.unsigned_abs());

        let cropped: RgbaImage =
            image::imageops::crop_imm(&raw, crop_x, crop_y, crop_w, crop_h).to_image();
        let image: RgbaImage = if crop_w > 1024 || crop_h > 1024 {
            image::imageops::thumbnail(&cropped, crop_w / 2, crop_h / 2)
        } else {
            cropped
        };

        let image_hash = image_to_hash(&image);

        let mut unchanged = false;
        self.previews.get(&addr, |wrap| {
            unchanged = wrap
                .preview
                .as_ref()
                .map(|p| p.hash == image_hash)
                .unwrap_or(false);
        });

        if !unchanged {
            let dynamic = DynamicImage::ImageRgba8(image);
            let webp_bytes = webp::Encoder::from_image(&dynamic)
                .map_err(|e| e.to_string())?
                .encode(75.0);
            let data = STANDARD.encode(&*webp_bytes);

            self.previews.get(&addr, |wrap| {
                wrap.preview = Some(UserAppWindowPreview {
                    hash: image_hash,
                    data,
                    width: dynamic.width(),
                    height: dynamic.height(),
                });
            });
            Self::send(WinPreviewEvent::Captured(addr));
        }

        Ok(())
    }

    pub fn get_previews(&self) -> HashMap<isize, UserAppWindowPreview> {
        let mut map = HashMap::new();
        self.previews.for_each(|(k, v)| {
            if let Some(preview) = &v.preview {
                map.insert(*k, preview.clone());
            }
        });
        map
    }
}

fn image_to_hash(icon_image: &image::RgbaImage) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    icon_image.as_raw().hash(&mut hasher);
    format!("{:x}", hasher.finish())
}
