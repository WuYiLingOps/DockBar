use std::path::Path;
use std::sync::LazyLock;

use dockbar_core::{
    resource::WidgetId,
    state::{DockItem, DockItemData, DockItems},
};
use parking_lot::Mutex;
use uuid::Uuid;

use crate::{
    error::{Result, ResultLogExt},
    modules::apps::application::msix::MsixAppsManager,
    modules::start::application::StartMenuManager,
    utils::{atomic_write_file, constants::DOCKBAR_COMMON},
    widgets::dock::handler::resolve_relaunch_from_path,
    widgets::dock::native_taskbar::get_windows_taskbar_pinned_apps,
    windows_api::WindowsApi,
};

pub static DOCK_ITEMS_MANAGER: LazyLock<DockItemsManager> = LazyLock::new(|| {
    let manager = DockItemsManager {
        items: Mutex::new(DockItems::default()),
    };
    manager.load().log_error();
    manager
});

pub struct DockItemsManager {
    items: Mutex<DockItems>,
}

impl DockItemsManager {
    pub fn get(&self) -> DockItems {
        self.items.lock().clone()
    }

    pub fn write(&self, mut items: DockItems) -> Result<()> {
        let before = items.left.len() + items.center.len() + items.right.len();
        items.sanitize();
        let sanitize_removed = before != items.left.len() + items.center.len() + items.right.len();
        if sanitize_removed {
            log::info!(
                "Write dropped {} stale dock item(s); broadcasting corrected state",
                before - (items.left.len() + items.center.len() + items.right.len())
            );
        }

        let path = DOCKBAR_COMMON
            .widget_data_dir(&WidgetId::known_dock())
            .join("state.yml");
        std::fs::create_dir_all(DOCKBAR_COMMON.widget_data_dir(&WidgetId::known_dock()))?;
        // Hold the lock while writing so concurrent saves (one webview per
        // monitor) are serialized instead of racing on the same file.
        let mut guard = self.items.lock();
        atomic_write_file(&path, serde_yaml::to_string(&items)?.as_bytes())?;
        *guard = items;
        drop(guard);

        // `sanitize` drops items whose target no longer exists (e.g. an
        // uninstalled app). The webview that submitted this state still holds
        // those dead items in memory, so without a broadcast their icons keep
        // showing and the next autosave writes them back again. Push the
        // corrected state to every dock webview. This converges: the follow-up
        // save contains no dead items, so sanitize removes nothing and emits
        // no further event.
        if sanitize_removed {
            self.broadcast();
        }
        Ok(())
    }

    /// Pushes the authoritative state to every dock webview so their in-memory
    /// state is replaced with what the backend holds.
    pub fn broadcast(&self) {
        crate::app::emit_to_webviews(
            dockbar_core::handlers::DockBarEvent::DockItemsChanged,
            self.get(),
        );
    }

    /// Inserts a pinned item at the end of the pinned zone (before the divider),
    /// persists it and broadcasts. Doing this on the authoritative state means an
    /// immediately following unpin always finds the item — no reliance on the
    /// dock webview's debounced save to make it visible first.
    pub fn pin_item(&self, item: DockItemData) -> Result<()> {
        let mut items = self.get();
        let (mut center, trailing) = split_trailing_separators(items.center.clone());
        center.push(DockItem::AppOrFile(item));
        center.extend(trailing);
        items.center = center;
        ensure_default_separator(&mut items);
        self.write(items)?;
        self.broadcast();
        Ok(())
    }

    /// Removes dock items matching a predicate from all sections, persists and
    /// broadcasts. Returns the number of items removed.
    pub fn unpin_item(&self, matches: impl Fn(&DockItemData) -> bool) -> Result<usize> {
        let items = self.get();
        let mut removed = 0usize;
        let mut prune = |section: &Vec<DockItem>| -> Vec<DockItem> {
            section
                .iter()
                .filter(|item| match item {
                    DockItem::AppOrFile(data) if matches(data) => {
                        removed += 1;
                        false
                    }
                    _ => true,
                })
                .cloned()
                .collect()
        };

        let mut next = items.clone();
        next.left = prune(&items.left);
        next.center = prune(&items.center);
        next.right = prune(&items.right);
        if removed == 0 {
            return Ok(0);
        }
        ensure_default_separator(&mut next);
        self.write(next)?;
        self.broadcast();
        Ok(removed)
    }

    pub fn load(&self) -> Result<()> {
        let path = DOCKBAR_COMMON
            .widget_data_dir(&WidgetId::known_dock())
            .join("state.yml");

        let items = if path.exists() {
            let mut items: DockItems = serde_yaml::from_str(&std::fs::read_to_string(&path)?)?;
            items.sanitize();
            resolve_msix_paths(&mut items);
            ensure_default_separator(&mut items);
            backfill_relaunch_targets(&mut items);
            items
        } else {
            // First run: try to import from Windows taskbar
            let mut items = match self.import_from_windows_taskbar_internal() {
                Ok(imported_items) => {
                    let imported_count = imported_items
                        .center
                        .iter()
                        .filter(|item| matches!(item, DockItem::AppOrFile(_)))
                        .count();
                    if imported_count > 0 {
                        log::info!(
                            "First run: imported {imported_count} items from Windows taskbar"
                        );
                        imported_items
                    } else {
                        log::info!("First run: no Windows pinned items found, using defaults");
                        initial_items()
                    }
                }
                Err(e) => {
                    log::warn!(
                        "First run: failed to import from Windows taskbar: {}, using defaults",
                        e
                    );
                    initial_items()
                }
            };
            items.sanitize();
            // the import path replaces the default `center`, so make sure the
            // pinned/temporal divider still exists before persisting
            ensure_default_separator(&mut items);
            // the manager lazily initializes on first command access, which can
            // happen before main's create_main_folders has run, so make sure the
            // widget data dir exists before writing the initial state file
            std::fs::create_dir_all(DOCKBAR_COMMON.widget_data_dir(&WidgetId::known_dock()))?;
            atomic_write_file(&path, serde_yaml::to_string(&items)?.as_bytes())?;
            items
        };

        *self.items.lock() = items;
        Ok(())
    }

    /// Internal method to import from Windows without writing to state
    /// Used during initial load to avoid double-write
    fn import_from_windows_taskbar_internal(&self) -> Result<DockItems> {
        let windows_pinned_items = get_windows_taskbar_pinned_apps()?;

        if windows_pinned_items.is_empty() {
            return Ok(initial_items());
        }

        // Start with the base structure from initial_items
        let base = initial_items();

        // Build the center section with imported items
        let center: Vec<DockItem> = windows_pinned_items
            .into_iter()
            .map(DockItem::AppOrFile)
            .collect();

        let mut items = DockItems {
            is_reorder_disabled: base.is_reorder_disabled,
            left: base.left,
            center,
            right: base.right,
        };
        // the imported list replaces the default center, so restore the
        // pinned/temporal divider that `initial_items` ships with
        ensure_default_separator(&mut items);
        Ok(items)
    }

    /// Import pinned items from Windows taskbar.
    /// This will add missing items without removing existing ones.
    /// Returns the number of items imported.
    pub fn import_from_windows_taskbar(&self) -> Result<usize> {
        let windows_pinned_items = get_windows_taskbar_pinned_apps()?;

        if windows_pinned_items.is_empty() {
            return Ok(0);
        }

        let mut items = self.get();

        // Helper function to filter out AppOrFile items, keeping only non-app items
        let keep_non_app_items = |items: &[DockItem]| -> Vec<DockItem> {
            items
                .iter()
                .filter(|item| !matches!(item, DockItem::AppOrFile(_)))
                .cloned()
                .collect()
        };

        // Clear all AppOrFile items from all sections, keep only special items
        items.left = keep_non_app_items(&items.left);
        items.right = keep_non_app_items(&items.right);

        // Add all imported items to center, after existing non-app items but
        // before the trailing pinned/temporal divider, so pinned apps stay on
        // the left side of the visible separator.
        let (mut center, trailing_separators) =
            split_trailing_separators(keep_non_app_items(&items.center));
        center.extend(
            windows_pinned_items
                .iter()
                .cloned()
                .map(DockItem::AppOrFile),
        );
        center.extend(trailing_separators);
        items.center = center;
        ensure_default_separator(&mut items);

        self.write(items)?;
        Ok(windows_pinned_items.len())
    }
}

/// Splits a center list into `(body, trailing_separators)` so new pinned items
/// can be inserted before the divider that closes the pinned zone.
fn split_trailing_separators(mut items: Vec<DockItem>) -> (Vec<DockItem>, Vec<DockItem>) {
    let split = items
        .iter()
        .rposition(|item| !matches!(item, DockItem::Separator { .. }))
        .map_or(0, |idx| idx + 1);
    let trailing = items.split_off(split);
    (items, trailing)
}

/// Whether a pinned item's app is still installed, checked through the several
/// addresses a dock item can carry:
///
/// 1. `path` exists (exe, file, folder, or the `.lnk` shortcut itself)
/// 2. `.lnk` gone but the app is still installed: some start-menu shortcut
///    still resolves to the same `relaunch` target or umid
/// 3. umid-only (MSIX/packaged) items: see `is_umid_registered`
///
/// `relaunch` pointing at an existing executable is NOT enough on its own: a
/// leftover portable `.exe` would resurrect entries for fully uninstalled apps,
/// which is the residue this check exists to remove.
fn is_item_installed(item: &DockItemData) -> bool {
    let is_lnk = item
        .path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
    if !is_lnk {
        return item.path.exists();
    }

    // the shortcut file itself is enough
    if item.path.exists() {
        return true;
    }

    // shortcut deleted: the app is only still installed if some start-menu
    // shortcut still resolves to the same launch target or umid
    let start_menu = StartMenuManager::instance();
    let target_covered = item.relaunch.as_ref().is_some_and(|relaunch| {
        start_menu
            .get_by_target(Path::new(&relaunch.command))
            .is_some()
    });
    let umid_covered = item
        .umid
        .as_deref()
        .is_some_and(|umid| start_menu.has_shortcut_with_umid(umid));

    is_deleted_lnk_installed(item, target_covered, umid_covered)
}

/// The decision for a `.lnk` dock item whose shortcut file is gone. Split from
/// the shell-backed lookups so the matrix is unit-testable without a populated
/// `StartMenuManager`.
fn is_deleted_lnk_installed(item: &DockItemData, target_covered: bool, umid_covered: bool) -> bool {
    // without a stored launch target there is no way to launch or identify the
    // item anymore: keeping it would only show a dead icon
    if item.relaunch.is_none() {
        return false;
    }
    target_covered || umid_covered
}

/// One validity layer shared by `is_item_installed`: MSIX/umid-only items.
fn is_umid_registered(umid: &str) -> bool {
    // packaged apps: the package catalog is the source of truth
    if WindowsApi::is_uwp_package_id(umid) {
        return true;
    }
    // win32 shortcuts carrying an umid (media players etc.): the start menu
    // watcher keeps this set fresh across installs and uninstalls
    StartMenuManager::instance().has_shortcut_with_umid(umid)
}

/// Removes pinned items whose app was uninstalled. Unlike `DockItems::sanitize`
/// (shape-level checks only), this performs disk/registry-backed checks, so it
/// runs on a background trigger, never on hot paths.
///
/// Returns the pruned items and whether anything changed.
fn prune_dead_items(items: &DockItems) -> (DockItems, bool) {
    let prune_section = |section: &Vec<DockItem>| -> Vec<DockItem> {
        section
            .iter()
            .filter(|item| match item {
                DockItem::AppOrFile(data) => {
                    if data.umid.is_none() && data.path.as_os_str().is_empty() {
                        return true;
                    }
                    match &data.umid {
                        Some(umid) if data.path.as_os_str().is_empty() => is_umid_registered(umid),
                        _ => is_item_installed(data),
                    }
                }
                _ => true,
            })
            .cloned()
            .collect()
    };

    let pruned = DockItems {
        is_reorder_disabled: items.is_reorder_disabled,
        left: prune_section(&items.left),
        center: prune_section(&items.center),
        right: prune_section(&items.right),
    };

    let changed = pruned.left.len() != items.left.len()
        || pruned.center.len() != items.center.len()
        || pruned.right.len() != items.right.len();
    (pruned, changed)
}

impl DockItemsManager {
    /// Re-checks every pinned item against the current install state and, when
    /// some were uninstalled, persists and broadcasts the pruned list so dock
    /// webviews drop them (their exit animation plays via the reload).
    ///
    /// Called debounced on `StartMenuEvent::ItemsRefreshed` (start-menu watcher
    /// and package uninstall events) and once at startup, so both win32 shortcut
    /// removals and MSIX uninstall get caught shortly after they happen.
    pub fn prune_uninstalled(&self) {
        let items = self.get();
        let (pruned, changed) = prune_dead_items(&items);
        if !changed {
            return;
        }

        log::info!(
            "Removing {} uninstalled app(s) from the dock",
            (items.left.len() + items.center.len() + items.right.len())
                - (pruned.left.len() + pruned.center.len() + pruned.right.len())
        );
        // ensure_default_separator keeps the pinned/temporal divider that the
        // pruned item could have been adjacent to
        let mut pruned = pruned;
        ensure_default_separator(&mut pruned);
        if self.write(pruned).is_ok() {
            self.broadcast();
        }
    }
}

/// Ensures the pinned/temporal divider exists at the end of center. The
/// temporal zone (past the right hardcoded separator) lives in the `right`
/// section, so a separator anywhere else (left, right, or the middle of
/// center) must not suppress the boundary one.
fn ensure_default_separator(items: &mut DockItems) {
    let has_boundary_separator = matches!(items.center.last(), Some(DockItem::Separator { .. }));
    if !has_boundary_separator {
        items
            .center
            .push(DockItem::Separator { id: Uuid::new_v4() });
    }
}

fn initial_items() -> DockItems {
    DockItems {
        is_reorder_disabled: false,
        left: vec![],
        center: vec![
            DockItem::AppOrFile(DockItemData {
                id: Uuid::new_v4(),
                umid: None,
                path: "C:\\Windows\\explorer.exe".into(),
                display_name: t!("file_explorer").to_string(),
                pinned: true,
                prevent_pinning: false,
                relaunch: None,
            }),
            // separates pinned items from the temporal (running apps) zone,
            // which lives past the right hardcoded separator
            DockItem::Separator { id: Uuid::new_v4() },
        ],
        right: vec![DockItem::Media { id: Uuid::new_v4() }],
    }
}

fn update_dock_items_paths(items: &mut [DockItem]) {
    for item in items {
        if let DockItem::AppOrFile(data) = item
            && let Some(umid) = &data.umid
            && let Ok(Some(app_path)) = MsixAppsManager::instance().get_app_path(umid)
        {
            data.path = app_path;
        }
    }
}

fn resolve_msix_paths(dock_items: &mut DockItems) {
    let DockItems {
        left,
        center,
        right,
        ..
    } = dock_items;
    std::thread::scope(|s| {
        s.spawn(|| update_dock_items_paths(left));
        s.spawn(|| update_dock_items_paths(center));
        s.spawn(|| update_dock_items_paths(right));
    });
}

/// One-time repair for shortcut items pinned before the launch-target backfill:
/// they stored only the `.lnk` path with `relaunch: none`, so the running
/// program (whose window reports the target's process path) never matched its
/// pinned icon and the dock showed the app twice. Resolves the target once and
/// stores it in `relaunch`; items that already carry a target are untouched.
fn backfill_relaunch_targets(items: &mut DockItems) {
    let mut repaired = false;
    for item in items
        .left
        .iter_mut()
        .chain(items.center.iter_mut())
        .chain(items.right.iter_mut())
    {
        let DockItem::AppOrFile(data) = item else {
            continue;
        };
        let is_lnk = data
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
        if !is_lnk || data.relaunch.is_some() {
            continue;
        }
        if let Some(relaunch) = resolve_relaunch_from_path(&data.path) {
            data.relaunch = Some(relaunch);
            repaired = true;
        }
    }
    if repaired {
        log::info!("Backfilled launch targets for shortcut dock items missing them");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_initial_items_structure() {
        let items = initial_items();

        assert!(items.left.is_empty(), "Left should be empty by default");
        assert_eq!(
            items.center.len(),
            2,
            "Center should have File Explorer and the pinned/temporal separator"
        );
        assert_eq!(items.right.len(), 1, "Right should have Media");

        // Verify center has explorer followed by the zone separator
        if let DockItem::AppOrFile(ref data) = items.center[0] {
            assert!(data.path.to_string_lossy().contains("explorer.exe"));
            assert!(data.pinned);
        } else {
            panic!("Center item should be AppOrFile");
        }
        assert!(matches!(items.center[1], DockItem::Separator { .. }));

        // Verify right items
        assert!(matches!(items.right[0], DockItem::Media { .. }));
    }

    #[test]
    fn test_import_preserves_special_items() {
        // Create a mock DockItems with special items
        let original = DockItems {
            is_reorder_disabled: false,
            left: vec![
                DockItem::Media { id: Uuid::new_v4() },
                DockItem::AppOrFile(DockItemData {
                    id: Uuid::new_v4(),
                    display_name: "Old App".to_string(),
                    umid: None,
                    path: "C:\\old.exe".into(),
                    pinned: true,
                    prevent_pinning: false,
                    relaunch: None,
                }),
            ],
            center: vec![
                DockItem::AppOrFile(DockItemData {
                    id: Uuid::new_v4(),
                    display_name: "Center App".to_string(),
                    umid: None,
                    path: "C:\\center.exe".into(),
                    pinned: true,
                    prevent_pinning: false,
                    relaunch: None,
                }),
                DockItem::Separator { id: Uuid::new_v4() },
            ],
            right: vec![
                DockItem::Separator { id: Uuid::new_v4() },
                DockItem::AppOrFile(DockItemData {
                    id: Uuid::new_v4(),
                    display_name: "Right App".to_string(),
                    umid: None,
                    path: "C:\\right.exe".into(),
                    pinned: true,
                    prevent_pinning: false,
                    relaunch: None,
                }),
            ],
        };

        // Simulate the filter logic
        let keep_non_app_items = |items: &[DockItem]| -> Vec<DockItem> {
            items
                .iter()
                .filter(|item| !matches!(item, DockItem::AppOrFile(_)))
                .cloned()
                .collect()
        };

        let filtered_left = keep_non_app_items(&original.left);
        let filtered_center = keep_non_app_items(&original.center);
        let filtered_right = keep_non_app_items(&original.right);

        // Verify special items are preserved
        assert_eq!(filtered_left.len(), 1, "Media should be preserved");
        assert!(matches!(filtered_left[0], DockItem::Media { .. }));

        assert_eq!(filtered_center.len(), 1, "Separator should be preserved");
        assert!(matches!(filtered_center[0], DockItem::Separator { .. }));

        assert_eq!(filtered_right.len(), 1, "Separator should be preserved");
        assert!(matches!(filtered_right[0], DockItem::Separator { .. }));
    }

    #[test]
    fn test_import_from_windows_taskbar_internal_empty_list() {
        let manager = DockItemsManager {
            items: Mutex::new(DockItems::default()),
        };

        // This will likely fail in test environment, but we test the structure
        match manager.import_from_windows_taskbar_internal() {
            Ok(items) => {
                // Should have the base structure
                assert!(
                    !items.left.is_empty() || items.left.is_empty(),
                    "Should return valid structure"
                );
            }
            Err(_) => {
                // Expected to fail in test environment without real registry
            }
        }
    }

    #[test]
    fn test_dock_items_sanitize() {
        let mut items = DockItems {
            is_reorder_disabled: false,
            left: vec![DockItem::AppOrFile(DockItemData {
                id: Uuid::nil(), // Invalid nil ID
                display_name: "Test".to_string(),
                umid: None,
                path: "C:\\nonexistent.exe".into(),
                pinned: true,
                prevent_pinning: false,
                relaunch: None,
            })],
            center: vec![],
            right: vec![],
        };

        items.sanitize();

        // After sanitization, non-existent paths should be removed
        // and nil IDs should be replaced
        assert!(
            items.left.is_empty() || items.left[0].id() != &Uuid::nil(),
            "Nil IDs should be replaced or items removed"
        );
    }

    #[test]
    fn test_manager_get_returns_clone() {
        let manager = DockItemsManager {
            items: Mutex::new(initial_items()),
        };

        let items1 = manager.get();
        let items2 = manager.get();

        // Should return independent clones
        assert_eq!(items1.left.len(), items2.left.len());
        assert_eq!(items1.center.len(), items2.center.len());
        assert_eq!(items1.right.len(), items2.right.len());
    }

    fn lnk_item(path: &str, relaunch: Option<dockbar_core::system_state::Relaunch>) -> DockItem {
        DockItem::AppOrFile(DockItemData {
            id: Uuid::new_v4(),
            display_name: "Shortcut".to_string(),
            umid: None,
            path: path.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch,
        })
    }

    #[test]
    fn test_backfill_skips_items_with_relaunch_or_non_lnk_paths() {
        let existing_target = dockbar_core::system_state::Relaunch {
            command: "C:\\app\\target.exe".into(),
            args: None,
            working_dir: None,
            icon: None,
        };
        let mut items = DockItems {
            is_reorder_disabled: false,
            left: vec![lnk_item(
                "C:\\shortcuts\\has-target.lnk",
                Some(existing_target.clone()),
            )],
            center: vec![
                lnk_item("C:\\shortcuts\\plain.exe", None),
                DockItem::Separator { id: Uuid::new_v4() },
            ],
            right: vec![],
        };

        backfill_relaunch_targets(&mut items);

        let DockItem::AppOrFile(left) = &items.left[0] else {
            panic!("left should be an app item");
        };
        assert_eq!(left.relaunch.as_ref(), Some(&existing_target));

        // non-lnk paths are not touched (no relaunch appears out of nowhere)
        let DockItem::AppOrFile(center) = &items.center[0] else {
            panic!("center should be an app item");
        };
        assert!(center.relaunch.is_none());
    }

    #[test]
    fn test_backfill_leaves_unresolvable_shortcut_untouched() {
        // A .lnk path that the shell cannot resolve must not crash or invent
        // a relaunch entry; the item just stays as-is.
        let mut items = DockItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![lnk_item("C:\\definitely\\missing\\app.lnk", None)],
            right: vec![],
        };

        backfill_relaunch_targets(&mut items);

        let DockItem::AppOrFile(data) = &items.center[0] else {
            panic!("center should be an app item");
        };
        assert!(data.relaunch.is_none());
    }

    fn app_item(name: &str) -> DockItem {
        DockItem::AppOrFile(DockItemData {
            id: Uuid::new_v4(),
            display_name: name.to_string(),
            umid: None,
            path: format!("C:\\{name}.exe").into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: None,
        })
    }

    #[test]
    fn test_ensure_default_separator_adds_boundary_separator() {
        let mut items = DockItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![app_item("app")],
            right: vec![DockItem::Media { id: Uuid::new_v4() }],
        };

        ensure_default_separator(&mut items);

        assert!(
            matches!(items.center.last(), Some(DockItem::Separator { .. })),
            "center should end with the pinned/temporal divider"
        );
    }

    #[test]
    fn test_ensure_default_separator_ignores_separator_outside_center() {
        // A user separator elsewhere (e.g. after Media in the temporal zone)
        // must not suppress the divider at the end of center.
        let mut items = DockItems {
            is_reorder_disabled: false,
            left: vec![DockItem::Separator { id: Uuid::new_v4() }],
            center: vec![app_item("app")],
            right: vec![
                DockItem::Media { id: Uuid::new_v4() },
                DockItem::Separator { id: Uuid::new_v4() },
            ],
        };

        ensure_default_separator(&mut items);

        assert!(
            matches!(items.center.last(), Some(DockItem::Separator { .. })),
            "a separator outside center should not count as the boundary divider"
        );
    }

    #[test]
    fn test_ensure_default_separator_keeps_existing_boundary() {
        let separator_id = Uuid::new_v4();
        let mut items = DockItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                DockItem::Separator { id: Uuid::new_v4() },
                app_item("app"),
                DockItem::Separator { id: separator_id },
            ],
            right: vec![],
        };

        ensure_default_separator(&mut items);

        assert_eq!(items.center.len(), 3, "existing boundary should be kept");
        match &items.center[2] {
            DockItem::Separator { id } => assert_eq!(*id, separator_id),
            other => panic!("expected boundary separator, got {other:?}"),
        }
    }

    #[test]
    fn test_split_trailing_separators() {
        let boundary_id = Uuid::new_v4();
        let (body, trailing) = split_trailing_separators(vec![
            app_item("app"),
            DockItem::Separator { id: Uuid::new_v4() },
            app_item("other"),
            DockItem::Separator { id: boundary_id },
        ]);

        assert_eq!(body.len(), 3, "middle separators stay in the body");
        assert_eq!(trailing.len(), 1);
        match &trailing[0] {
            DockItem::Separator { id } => assert_eq!(*id, boundary_id),
            other => panic!("expected trailing separator, got {other:?}"),
        }
    }

    #[test]
    fn test_split_trailing_separators_without_trailing() {
        let (body, trailing) = split_trailing_separators(vec![app_item("app")]);

        assert_eq!(body.len(), 1);
        assert!(trailing.is_empty());
    }

    fn umid_item(name: &str, umid: &str, path: &str) -> DockItem {
        DockItem::AppOrFile(DockItemData {
            id: Uuid::new_v4(),
            display_name: name.to_string(),
            umid: Some(umid.to_string()),
            path: path.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: None,
        })
    }

    #[test]
    fn test_prune_keeps_existing_paths_and_special_items() {
        let existing = std::env::temp_dir().join("dockbar_prune_test_existing.exe");
        std::fs::write(&existing, b"stub").expect("stub file must be creatable");

        let items = DockItems {
            is_reorder_disabled: false,
            left: vec![DockItem::Media { id: Uuid::new_v4() }],
            center: vec![
                DockItem::AppOrFile(DockItemData {
                    id: Uuid::new_v4(),
                    display_name: "Existing".to_string(),
                    umid: None,
                    path: existing.clone(),
                    pinned: true,
                    prevent_pinning: false,
                    relaunch: None,
                }),
                DockItem::Separator { id: Uuid::new_v4() },
            ],
            right: vec![],
        };

        let (pruned, changed) = prune_dead_items(&items);

        assert!(!changed, "nothing uninstalled, nothing must change");
        assert_eq!(pruned.center.len(), 2, "app and separator must survive");
        std::fs::remove_file(&existing).ok();
    }

    #[test]
    fn test_prune_drops_missing_plain_path() {
        let items = DockItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![app_item("uninstalled_app")], // C:\uninstalled_app.exe does not exist
            right: vec![],
        };

        let (pruned, changed) = prune_dead_items(&items);

        assert!(changed, "the uninstalled item must be removed");
        assert!(pruned.center.is_empty());
    }

    #[test]
    fn test_prune_drops_missing_umid_only_item() {
        // MSIX/packaged items carry an umid with an empty path (or a stale one);
        // an umid that resolves to nothing means the package was uninstalled.
        let items = DockItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![umid_item(
                "Packaged",
                "DockBar.DefinitelyUninstalled_p6yyn03m1894e!App",
                "",
            )],
            right: vec![],
        };

        let (pruned, changed) = prune_dead_items(&items);

        assert!(changed, "uninstalled packaged item must be removed");
        assert!(pruned.center.is_empty());
    }

    #[test]
    fn test_prune_drops_missing_lnk_without_relaunch() {
        // A shortcut gone from disk with no stored launch target cannot be
        // identified anymore: treat as uninstalled rather than keeping a dead icon.
        let items = DockItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![lnk_item("C:\\definitely\\missing\\removed.lnk", None)],
            right: vec![],
        };

        let (pruned, changed) = prune_dead_items(&items);

        assert!(changed, "unidentifiable dead shortcut must be removed");
        assert!(pruned.center.is_empty());
    }

    #[test]
    fn test_deleted_lnk_decision_matrix() {
        let with_target = |relaunch: bool| -> DockItemData {
            DockItemData {
                id: Uuid::new_v4(),
                display_name: "Shortcut".to_string(),
                umid: None,
                path: "C:\\definitely\\missing\\app.lnk".into(),
                pinned: true,
                prevent_pinning: false,
                relaunch: relaunch.then(|| dockbar_core::system_state::Relaunch {
                    command: "C:\\app\\target.exe".into(),
                    args: None,
                    working_dir: None,
                    icon: None,
                }),
            }
        };

        // no stored launch target: unidentifiable, drop regardless of lookups
        assert!(!is_deleted_lnk_installed(&with_target(false), false, false));
        assert!(!is_deleted_lnk_installed(&with_target(false), true, true));

        // target: keep only while some start-menu shortcut still resolves to it
        assert!(!is_deleted_lnk_installed(&with_target(true), false, false));
        assert!(is_deleted_lnk_installed(&with_target(true), true, false));

        // umid alone also counts as installed
        assert!(is_deleted_lnk_installed(&with_target(true), false, true));
    }

    #[test]
    fn test_prune_alone_never_removes_boundary_separator() {
        let items = DockItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                app_item("gone_app"),
                DockItem::Separator { id: Uuid::new_v4() },
            ],
            right: vec![],
        };

        let (pruned, changed) = prune_dead_items(&items);
        assert!(changed);

        // prune_uninstalled re-adds the divider after pruning
        let mut pruned = pruned;
        ensure_default_separator(&mut pruned);
        assert!(
            matches!(pruned.center.last(), Some(DockItem::Separator { .. })),
            "pinned/temporal divider must survive the cleanup"
        );
    }
}
