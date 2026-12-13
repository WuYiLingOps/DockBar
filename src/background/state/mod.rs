pub mod application;
pub mod infrastructure;

use application::AppSettings;
use dockbar_core::{
    resource::WidgetId,
    system_state::{MonitorId, PhysicalMonitor},
};
use uuid::Uuid;

impl AppSettings {
    pub fn is_widget_enabled(&self, widget_id: &WidgetId) -> bool {
        self.settings.is_widget_enabled(widget_id)
    }

    /// Whether a `ReplicaByMonitor` instance may exist on the given monitor,
    /// accounting for both the per-monitor enable switch and the dock's
    /// "default monitor" selection.
    pub fn is_widget_instance_allowed(
        &self,
        widget_id: &WidgetId,
        monitor_id: &MonitorId,
        connected: &[PhysicalMonitor],
    ) -> bool {
        self.settings
            .is_widget_instance_allowed(widget_id, monitor_id, connected)
    }

    pub fn is_dock_enabled(&self) -> bool {
        self.is_widget_enabled(&WidgetId::known_dock())
    }

    pub fn get_widget_instances_ids(&self, widget_id: &WidgetId) -> Vec<Uuid> {
        let config = self.settings.by_widget.others.get(widget_id);
        match config {
            Some(config) => config
                .instances
                .as_ref()
                .map_or_else(Default::default, |i| i.keys().cloned().collect()),
            None => Vec::new(),
        }
    }

    pub fn locale(&self) -> &String {
        &self.settings.language
    }
}
