use std::{
    sync::{Arc, atomic::AtomicU8},
    time::Duration,
};

use dockbar_core::state::{Widget, WidgetInstanceMode, WidgetStatus};
use tauri::{Emitter, Listener};
use uuid::Uuid;

use crate::{
    app::get_app_handle,
    get_tokio_handle,
    modules::monitors::MonitorManager,
    state::application::FULL_STATE,
    utils::lock_free::SyncHashMap,
    widgets::{
        WidgetWebviewLabel, env_recovery,
        manager::WIDGET_MANAGER,
        notify_widget_statuses_change,
        webview::{self, WidgetWebview},
    },
    windows_api::event_window::IS_INTERACTIVE_SESSION,
};

pub enum PodSource {
    Static,
    Runtime,
}

const LIVENESS_PROVE_INTERVAL: Duration = Duration::from_secs(5);
const LIVENESS_PROVE_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
const LIVENESS_PROVE_MAX_RETRIES: u8 = 5;
// Grace period after session resume, a soft_restart or a liveness respawn to let
// the webview finish reloading.
const LIVENESS_RELOAD_GRACE_PERIOD: Duration = Duration::from_secs(10);
// Widgets sit occluded/background almost all the time, so the OS never signals real
// memory pressure to their renderer and the JS heap balloons unchecked. Simulating it
// periodically forces WebView2 to actually release freed pages back to the OS.
const MEMORY_PRESSURE_INTERVAL: Duration = Duration::from_secs(30);
// Webview creation failures are retried with exponential backoff (1s, 2s, 4s...);
// without this the pod would be stuck in `CrashedOnCreation` forever and every
// trigger for it would queue a pending payload that never fires.
const MAX_CREATION_RETRIES: u8 = 5;
const CREATION_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);

pub struct WidgetDeployment {
    pub definition: Arc<Widget>,
    pub pods: SyncHashMap<WidgetWebviewLabel, WidgetPod>,
}

impl WidgetDeployment {
    pub fn new(definition: Arc<Widget>) -> Self {
        log::trace!("Registering widget: {}", definition.id);
        Self {
            definition,
            pods: SyncHashMap::new(),
        }
    }

    /// Will revaluate all widget instances and remove or add them based on current user settings
    pub fn reconcile(&self) {
        match self.definition.instances {
            WidgetInstanceMode::Single => {
                if self.pods.is_empty() {
                    let label = WidgetWebviewLabel::new(&self.definition.id, None, None);
                    let instance = WidgetPod::create(label, None, PodSource::Static);
                    self.pods.upsert(instance.label.clone(), instance);
                }
            }
            WidgetInstanceMode::Multiple => {
                let nil_id = Uuid::nil();
                if !self.definition.lazy && self.pods.is_empty() {
                    let label = WidgetWebviewLabel::new(&self.definition.id, None, Some(&nil_id));
                    let instance = WidgetPod::create(label, None, PodSource::Static);
                    self.pods.upsert(instance.label.clone(), instance);
                }

                let replicas_ids = FULL_STATE
                    .load()
                    .get_widget_instances_ids(&self.definition.id);

                // Remove deleted static instances; runtime pods are never evicted by reconcile.
                self.pods.retain(|(label, pod)| {
                    if matches!(pod.source, PodSource::Runtime) {
                        return true;
                    }
                    let instance_id = label.instance_id.expect("Missing instance id");
                    instance_id == nil_id || replicas_ids.contains(&instance_id)
                });

                // Add new instances
                for replica_id in replicas_ids {
                    if !self
                        .pods
                        .any(|(label, _)| label.instance_id == Some(replica_id))
                    {
                        let label =
                            WidgetWebviewLabel::new(&self.definition.id, None, Some(&replica_id));
                        let instance = WidgetPod::create(label, None, PodSource::Static);
                        self.pods.upsert(instance.label.clone(), instance);
                    }
                }
            }
            WidgetInstanceMode::ReplicaByMonitor => {
                let configs = FULL_STATE.load();
                // Full snapshots (not just ids) are needed to resolve the dock's
                // "default monitor" (primary fallback) on every reconcile.
                let connected = MonitorManager::instance().get_cached_data();

                // Remove disabled, disconnected or no-longer-default instances
                self.pods.retain(|(label, _)| {
                    let monitor_id = label.monitor_id.as_ref().expect("Missing monitor id");
                    connected.iter().any(|m| &m.id == monitor_id)
                        && configs.is_widget_instance_allowed(
                            &self.definition.id,
                            monitor_id,
                            &connected,
                        )
                });

                // Add new/enabled instances
                for monitor in &connected {
                    let monitor_id = &monitor.id;
                    if self
                        .pods
                        .any(|(label, _)| label.monitor_id.as_ref() == Some(monitor_id))
                    {
                        continue;
                    }

                    if !configs.is_widget_instance_allowed(
                        &self.definition.id,
                        monitor_id,
                        &connected,
                    ) {
                        continue;
                    }

                    let label =
                        WidgetWebviewLabel::new(&self.definition.id, Some(monitor_id), None);
                    let instance = WidgetPod::create(label, None, PodSource::Static);
                    self.pods.upsert(instance.label.clone(), instance);
                }
            }
        }
    }

    pub fn start_all_webviews(&self) {
        self.pods.for_each(|(_k, pod)| {
            pod.run(&self.definition);
        });
    }

    pub fn start_webview(&self, label: &WidgetWebviewLabel) {
        self.pods.get(label, |pod| {
            // A pod that exhausted its creation retries stays in `CrashedOnCreation`
            // forever, silently swallowing every later trigger queued for it. An
            // explicit start attempt (user trigger, environment recovery) is a new
            // chance: reset it to Pending so run() can create the webview again.
            if pod.status() == &WidgetStatus::CrashedOnCreation {
                pod.set_status(WidgetStatus::Pending);
            }
            pod.run(&self.definition);
        });
    }

    pub fn create_runtime_instance(&self, instance_id: &Uuid, owner_hwnd: Option<isize>) {
        let label = WidgetWebviewLabel::new(&self.definition.id, None, Some(instance_id));
        let instance = WidgetPod::create(label, owner_hwnd, PodSource::Runtime);
        self.pods.upsert(instance.label.clone(), instance);
    }

    pub fn kill_pod(&self, label: &WidgetWebviewLabel) {
        self.pods.remove(label);
    }
}

pub struct WidgetPod {
    pub label: WidgetWebviewLabel,
    pub source: PodSource,

    window: Option<WidgetWebview>,
    _status: WidgetStatus,
    owner_hwnd: Option<isize>,

    live: Arc<tokio::sync::Notify>,
    liveness_prove_handle: Option<tokio::task::JoinHandle<()>>,
    memory_pressure_handle: Option<tokio::task::JoinHandle<()>>,
    retries: Arc<AtomicU8>,
    creation_retries: u8,
}

impl WidgetPod {
    fn create(label: WidgetWebviewLabel, owner_hwnd: Option<isize>, source: PodSource) -> Self {
        Self {
            label,
            source,
            window: None,
            _status: WidgetStatus::Pending,
            owner_hwnd,
            live: Arc::new(tokio::sync::Notify::new()),
            liveness_prove_handle: None,
            memory_pressure_handle: None,
            retries: Arc::new(AtomicU8::new(0)),
            creation_retries: 0,
        }
    }

    pub fn status(&self) -> &WidgetStatus {
        &self._status
    }

    pub fn hwnd(&self) -> Option<isize> {
        self.window.as_ref()?.0.hwnd().ok().map(|h| h.0 as isize)
    }

    pub fn set_status(&mut self, status: WidgetStatus) {
        log::trace!(target: &self.label.decoded, "status changed to: {status:?}");
        self._status = status;
        notify_widget_statuses_change();
    }

    pub fn is_ready(&self) -> bool {
        self.window.is_some() && self.status() == &WidgetStatus::Ready
    }

    pub fn soft_restart(&mut self) {
        if self.window.is_none() {
            // Pod was never started; leave it in Pending so run() can initialize it.
            return;
        }
        self.set_status(WidgetStatus::Restarting);
        if let Some(window) = &self.window {
            window.reload();
        }
    }

    fn run(&mut self, definition: &Widget) {
        if self.status() != &WidgetStatus::Pending {
            return;
        }

        self.set_status(WidgetStatus::Creating);
        let window = match WidgetWebview::create(definition, &self.label, self.owner_hwnd) {
            Ok(window) => window,
            Err(err) => {
                log::error!("Failed to create webview: {}", err);
                // A `RPC_E_DISCONNECTED` (0x80010108) here means the whole WebView2
                // environment is dead (e.g. the runtime auto-updated while running):
                // per-pod retries can never succeed, recovery has to be process-wide.
                env_recovery::notify_webview_creation_failure(&err);
                self.set_status(WidgetStatus::CrashedOnCreation);
                self.schedule_creation_retry();
                return;
            }
        };
        self.creation_retries = 0;
        self.set_status(WidgetStatus::Mounting);

        let label = self.label.clone();
        window.0.on_window_event(move |event| {
            if let tauri::WindowEvent::Destroyed = event {
                // Defer window creation off the UI message-loop thread.
                // Calling start_all_webviews() (→ WidgetWebview::create → builder.build)
                // synchronously here triggers a re-entrant ZwUserDestroyWindow while the
                // message pump is still inside the destruction handler, which causes the
                // APPLICATION_HANG_ENDTASK_HungThreadIsIdle crash.
                let label = label.clone();
                std::thread::spawn(move || {
                    WIDGET_MANAGER.respawn_pod(&label);
                });
            }
        });

        if definition.debug {
            window.0.open_devtools();
        }

        self.window = Some(window);
        notify_widget_statuses_change();
        self.start_liveness_prove();
        self.start_memory_pressure_simulation();
    }

    /// Retries webview creation with exponential backoff on a detached thread.
    /// Only a pod still in `CrashedOnCreation` is restarted, so a fresh pod created
    /// by `reconcile` in the meantime is never started twice.
    fn schedule_creation_retry(&mut self) {
        let attempt = self.creation_retries + 1;
        self.creation_retries = attempt;

        if attempt > MAX_CREATION_RETRIES {
            log::error!(
                "Giving up on creating the webview for {} after {attempt} attempts.",
                self.label
            );
            return;
        }

        let label = self.label.clone();
        let delay = CREATION_RETRY_BASE_DELAY * (1 << (attempt - 1));
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let Some(deploy) = WIDGET_MANAGER.deployment(&label.widget_id) else {
                return;
            };
            let restarted = deploy.pods.get(&label, |pod| {
                if pod.status() == &WidgetStatus::CrashedOnCreation {
                    pod.set_status(WidgetStatus::Pending);
                    true
                } else {
                    false
                }
            });
            if restarted.unwrap_or(false) {
                log::info!("Retrying webview creation for {label} (attempt {attempt}).");
                deploy.start_webview(&label);
            }
        });
    }

    fn start_memory_pressure_simulation(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let webview = window.handle();

        let handle = get_tokio_handle().spawn(async move {
            loop {
                tokio::time::sleep(MEMORY_PRESSURE_INTERVAL).await;
                webview::simulate_memory_pressure(&webview);
            }
        });

        self.memory_pressure_handle = Some(handle);
    }

    fn start_liveness_prove(&mut self) {
        if let Some(window) = &self.window {
            let live = self.live.clone();
            // `notify_one` (unlike `notify_waiters`) stores a permit when no waiter is
            // parked yet, so a pong arriving between the ping and the `select!` below
            // is not lost and does not produce a false timeout.
            window.0.listen("internal::liveness-pong", move |_event| {
                live.notify_one();
            });
        }

        let live = self.live.clone();
        let label = self.label.clone();
        let retries = self.retries.clone();

        let handle = get_tokio_handle().spawn(async move {
            let app = get_app_handle();
            let mut was_suspended = false;

            loop {
                tokio::time::sleep(LIVENESS_PROVE_INTERVAL).await;
                if !IS_INTERACTIVE_SESSION.load(std::sync::atomic::Ordering::Acquire) {
                    was_suspended = true;
                    continue;
                }

                // After session resume, reset state and wait for webview to finish reloading.
                if was_suspended {
                    was_suspended = false;
                    retries.store(0, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(LIVENESS_RELOAD_GRACE_PERIOD).await;
                    continue;
                }

                let _ = app.emit_to(&label.raw, "internal::liveness-ping", ());

                tokio::select! {
                    _ = live.notified() => {
                        // Widget is healthy: reset consecutive failure counter.
                        retries.store(0, std::sync::atomic::Ordering::SeqCst);
                    }
                    _ = tokio::time::sleep(LIVENESS_PROVE_WAIT_TIMEOUT) => {
                        let attempt = retries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                        if attempt < LIVENESS_PROVE_MAX_RETRIES {
                            log::warn!("Liveness prove failed for {label} (attempt {}/{LIVENESS_PROVE_MAX_RETRIES}), reloading webview.", attempt + 1);
                            if let Some(deploy) = WIDGET_MANAGER.deployment(&label.widget_id) {
                                deploy.pods.get(&label, |pod| {
                                    pod.soft_restart();
                                });
                            }
                            // Let the webview finish reloading before judging it again.
                            tokio::time::sleep(LIVENESS_RELOAD_GRACE_PERIOD).await;
                        } else {
                            // A reload could not recover the widget: the window (or its
                            // renderer) is wedged. Destroying the pod and respawning it is
                            // the only way back to a working state — previously the loop
                            // just gave up, leaving the pod in `Restarting` forever, which
                            // made every later trigger queue a payload that never fired.
                            log::error!("Liveness prove failed for {label} too many times, recreating its window.");
                            WIDGET_MANAGER.respawn_pod(&label);
                            break;
                        }
                    }
                }
            }
        });

        self.liveness_prove_handle = Some(handle);
    }
}

impl Drop for WidgetPod {
    fn drop(&mut self) {
        log::trace!(target: &self.label.decoded, "dropped");
        if let Some(handle) = self.liveness_prove_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.memory_pressure_handle.take() {
            handle.abort();
        }
    }
}
