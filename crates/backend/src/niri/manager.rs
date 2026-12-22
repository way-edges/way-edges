use config::def::widgets::workspace::NiriConf;
use niri_ipc::{Window, Workspace};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once, OnceLock, RwLock};

use crate::dock::icons::{ensure_icon_loaded, IconKey, IconStatus};
use crate::dock::{DockCB, DockData, DockRegistry, DockWindowData, DockWorkspaceData, ID};
use crate::runtime::get_backend_runtime_handle;
use crate::workspace::{WorkspaceCB, WorkspaceCtx, WorkspaceData};

use super::connection::{Connection, Event};

// ==========================================
// DATA CACHE
// ==========================================

/// Central unified cache storing the raw Niri IPC structures.
/// This prevents redundant requests from different widgets (Dock, Workspace).
#[derive(Default, Debug)]
pub struct DataCache {
    pub windows: BTreeMap<u64, Window>,
    pub workspaces: BTreeMap<u64, Workspace>,
}

// ==========================================
// NIRI MANAGER
// ==========================================

/// The Central Niri Hub (Manager).
/// It handles the Niri IPC connection, manages the unified DataCache,
/// owns all widget registries (dock and workspace), and dynamically tracks
/// the demand for windows and workspaces from frontend widgets.
pub struct NiriManager {
    pub cache: RwLock<DataCache>,
    needs_windows: AtomicBool,

    // Widget registries — centralized here to avoid separate unsafe global contexts.
    dock_registry: RwLock<DockRegistry>,
    workspace_registry: RwLock<WorkspaceCtx<NiriConf>>,

    // Icon pixel cache — shared across all dock widgets via Arc.
    icon_cache: Arc<RwLock<HashMap<IconKey, IconStatus>>>,
}

impl NiriManager {
    fn new() -> Self {
        Self {
            cache: RwLock::new(DataCache::default()),
            needs_windows: AtomicBool::new(false),
            dock_registry: RwLock::new(DockRegistry::new()),
            workspace_registry: RwLock::new(WorkspaceCtx::new()),
            icon_cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    // ==========================================
    // DOCK REGISTRATION
    // ==========================================

    /// Registers a new dock widget callback with the centralized registry.
    /// Also flips the `needs_windows` flag and triggers initial data sync.
    pub fn register_dock_callback(&self, cb: DockCB) -> ID {
        let cache = self.cache.write().unwrap();
        let mut registry = self.dock_registry.write().unwrap();
        let cb_id = registry.add_cb(cb);
        let fetch_windows = !self.needs_windows.swap(true, Ordering::Relaxed);
        drop(registry);
        drop(cache);

        if fetch_windows {
            get_backend_runtime_handle().spawn(async move {
                if let Ok(mut conn) = Connection::make_connection().await {
                    if let Ok(Ok(niri_ipc::Response::Windows(wins))) =
                        conn.push_request(niri_ipc::Request::Windows).await
                    {
                        process_event_internal(Event::WindowsChanged { windows: wins }).await;
                    }
                }
            });
        }
        self.notify(Changes {
            dock: true,
            icons: true,
            ..Default::default()
        });

        cb_id
    }

    /// Unregisters a dock widget callback from the centralized registry.
    pub fn unregister_dock_callback(&self, id: ID) {
        let mut cache = self.cache.write().unwrap();
        let mut dock_registry = self.dock_registry.write().unwrap();
        dock_registry.remove_cb(id);
        if dock_registry.is_empty() {
            self.needs_windows.store(false, Ordering::Relaxed);
            cache.windows.clear();
        }
        self.sync_icons(&dock_registry);
    }

    // ==========================================
    // WORKSPACE REGISTRATION
    // ==========================================

    /// Registers a new workspace widget callback with the centralized registry.
    /// Sends initial data if the cache is already populated.
    pub fn register_workspace_callback(&self, cb: WorkspaceCB<NiriConf>) -> ID {
        let cache = self.cache.read().unwrap();
        if !cache.workspaces.is_empty() {
            let data = get_workspace_data(&cache, &cb.output, cb.data.preserve_empty);
            cb.sender
                .send(data)
                .unwrap_or_else(|e| log::error!("Error sending initial workspace data: {e}"));
        }
        self.workspace_registry.write().unwrap().add_cb(cb)
    }

    /// Unregisters a workspace widget callback from the centralized registry.
    pub fn unregister_workspace_callback(&self, id: ID) {
        self.workspace_registry.write().unwrap().remove_cb(id);
    }

    // ==========================================
    // NOTIFICATIONS (called after IPC events)
    // ==========================================

    /// Notifies all registered widgets (workspaces and docks) of updated Niri IPC state.
    /// Performs a single unified read lock on the cache and groups workspaces/windows
    /// by output, avoiding redundant linear searches and vector allocations.
    fn notify(&self, changes: Changes) {
        if !changes.workspaces && !changes.dock {
            return;
        }
        let cache = self.cache.read().unwrap();
        let workspaces_by_output = sort_workspaces_by_outputs(&cache.workspaces);

        if changes.workspaces {
            let focused_output = cache
                .workspaces
                .values()
                .find(|w| w.is_focused)
                .and_then(|w| w.output.as_deref());

            self.workspace_registry
                .write()
                .unwrap()
                .call(|output, conf, focused_only| {
                    if focused_only && focused_output != Some(output) {
                        return None;
                    }

                    let wps = workspaces_by_output
                        .get(output)
                        .map(|v| v.as_slice())
                        .unwrap_or(&[]);

                    Some(get_workspace_data_from_slice(wps, conf.preserve_empty))
                });
        }
        if !changes.dock || !self.needs_windows.load(Ordering::Relaxed) {
            return;
        }
        let windows_by_output = sort_windows_by_outputs(&cache.workspaces, &cache.windows);
        let mut registry = self.dock_registry.write().unwrap();
        registry.call(|output| {
            let wps = workspaces_by_output
                .get(output)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let wins = windows_by_output
                .get(output)
                .map(Vec::as_slice)
                .unwrap_or_default();
            self.build_dock_data(wps, wins)
        });
        if changes.icons {
            self.sync_icons(&registry);
        }
    }

    // The registry lock keeps the union of all outputs stable through eviction.
    fn sync_icons(&self, registry: &DockRegistry) {
        let mut keys = registry.active_icons();
        self.icon_cache
            .write()
            .unwrap()
            .retain(|key, _| keys.remove(key));
        for key in keys {
            ensure_icon_loaded(&self.icon_cache, key, |key| {
                get_manager().dock_registry.read().unwrap().icon_ready(key);
            });
        }
    }

    /// Optimized pure translation from pre-filtered slices of Workspaces and Windows.
    fn build_dock_data(
        &self,
        wps_for_output: &[&Workspace],
        wins_for_output: &[&Window],
    ) -> DockData {
        let workspaces: BTreeMap<u64, DockWorkspaceData> = wps_for_output
            .iter()
            .map(|w| {
                (
                    w.id,
                    DockWorkspaceData {
                        id: w.id,
                        idx: w.idx as u64,
                        name: w.name.clone(),
                        output: w.output.clone(),
                        is_active: w.is_active,
                        is_focused: w.is_focused,
                    },
                )
            })
            .collect();

        let windows: Vec<DockWindowData> = wins_for_output
            .iter()
            .map(|w| DockWindowData {
                id: w.id,
                workspace_id: w.workspace_id,
                app_id: w.app_id.clone(),
                title: w.title.clone(),
                is_focused: w.is_focused,
                is_floating: w.is_floating,
                is_urgent: w.is_urgent,
            })
            .collect();

        DockData {
            windows,
            workspaces,
        }
    }

    // ==========================================
    // ACTIONS
    // ==========================================

    /// Pushes an Action payload back to the Niri IPC socket (e.g. FocusWindow, CloseWindow).
    pub fn execute_action(&self, action: niri_ipc::Action) {
        get_backend_runtime_handle().spawn(async move {
            if let Ok(mut conn) = Connection::make_connection().await {
                let _ = conn.push_request(niri_ipc::Request::Action(action)).await;
            }
        });
    }

    /// Moves `window_id` to `workspace_id` at the 0-based `target_index` among the workspace's
    /// remaining windows, executing the Niri IPC actions sequentially on one connection.
    pub fn move_window_to_workspace_position(
        &self,
        window_id: u64,
        workspace_id: u64,
        target_index: usize,
    ) {
        let (workspace_changed, target_col_index) = {
            let cache = self.cache.read().unwrap();
            let current_ws = cache.windows.get(&window_id).and_then(|w| w.workspace_id);
            let workspace_changed = current_ws != Some(workspace_id);
            let col_index = compute_target_column_index(&cache, window_id, workspace_id, target_index);
            (workspace_changed, col_index)
        };

        get_backend_runtime_handle().spawn(async move {
            let Ok(mut conn) = Connection::make_connection().await else {
                return;
            };
            let _ = conn
                .push_request(niri_ipc::Request::Action(niri_ipc::Action::FocusWindow {
                    id: window_id,
                }))
                .await;
            if workspace_changed {
                let _ = conn
                    .push_request(niri_ipc::Request::Action(
                        niri_ipc::Action::MoveWindowToWorkspace {
                            window_id: Some(window_id),
                            reference: niri_ipc::WorkspaceReferenceArg::Id(workspace_id),
                            focus: true,
                        },
                    ))
                    .await;
            }
            if let Some(index) = target_col_index {
                let _ = conn
                    .push_request(niri_ipc::Request::Action(
                        niri_ipc::Action::MoveColumnToIndex { index },
                    ))
                    .await;
            }
        });
    }

    /// Returns a clone of the shared icon cache `Arc` for the dock frontend.
    pub fn icon_cache(&self) -> Arc<RwLock<HashMap<IconKey, IconStatus>>> {
        Arc::clone(&self.icon_cache)
    }

    /// Returns a read guard to the workspace registry.
    /// Used by `NiriWorkspaceHandler` to look up callback info for workspace switching.
    pub(crate) fn workspace_registry_ref(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, WorkspaceCtx<NiriConf>> {
        self.workspace_registry.read().unwrap()
    }
}

fn compute_target_column_index(
    cache: &DataCache,
    window_id: u64,
    workspace_id: u64,
    target_index: usize,
) -> Option<usize> {
    let mut remaining: Vec<&Window> = cache
        .windows
        .values()
        .filter(|w| w.workspace_id == Some(workspace_id) && w.id != window_id && !w.is_floating)
        .collect();
    if remaining.is_empty() {
        return None;
    }
    remaining.sort_by_key(|w| (w.layout.pos_in_scrolling_layout, w.id));
    let mut distinct_cols = std::collections::HashSet::new();
    for win in remaining.iter().take(target_index) {
        if let Some((col, _)) = win.layout.pos_in_scrolling_layout {
            distinct_cols.insert(col);
        }
    }
    Some(distinct_cols.len() + 1)
}

// ==========================================
// WORKSPACE TRANSLATION (reused from workspace/niri)
// ==========================================

fn filter_empty_workspace<'a>(
    workspaces: impl Iterator<Item = &'a Workspace>,
) -> Vec<&'a Workspace> {
    workspaces
        .filter(|w| w.is_focused || w.active_window_id.is_some() || w.name.is_some())
        .collect()
}

fn get_workspace_data_from_slice(
    wps_for_output: &[&Workspace],
    preserve_empty: bool,
) -> WorkspaceData {
    let v = if preserve_empty {
        wps_for_output.to_vec()
    } else {
        filter_empty_workspace(wps_for_output.iter().copied())
    };

    let focus = v
        .iter()
        .position(|w| w.is_focused)
        .map(|i| i as i32)
        .unwrap_or(-1);
    let active = v
        .iter()
        .position(|w| w.is_active)
        .map(|i| i as i32)
        .unwrap_or(-1);
    let workspace_count = v.len() as i32;

    WorkspaceData {
        workspace_count,
        focus,
        active,
    }
}

fn get_workspace_data(cache: &DataCache, output: &str, preserve_empty: bool) -> WorkspaceData {
    let mut wps_for_output: Vec<&Workspace> = cache
        .workspaces
        .values()
        .filter(|w| w.output.as_deref().unwrap_or_default() == output)
        .collect();

    wps_for_output.sort_by_key(|w| w.idx);

    get_workspace_data_from_slice(&wps_for_output, preserve_empty)
}

fn map_workspaces_to_outputs(workspaces: &BTreeMap<u64, Workspace>) -> HashMap<u64, &str> {
    workspaces
        .iter()
        .map(|(&id, w)| (id, w.output.as_deref().unwrap_or_default()))
        .collect()
}

fn sort_windows_by_outputs<'w>(
    workspaces: &BTreeMap<u64, Workspace>,
    windows: &'w BTreeMap<u64, Window>,
) -> HashMap<String, Vec<&'w Window>> {
    let workspace_to_output = map_workspaces_to_outputs(workspaces);
    let mut windows_by_outputs: HashMap<String, Vec<&Window>> = HashMap::new();

    for window in windows.values() {
        if let Some(ws_id) = window.workspace_id {
            if let Some(&window_output) = workspace_to_output.get(&ws_id) {
                windows_by_outputs
                    .entry(window_output.to_string())
                    .or_default()
                    .push(window);
            }
        }
    }

    // Sorts windows by layout position
    for wins in windows_by_outputs.values_mut() {
        wins.sort_by_key(|w| {
            (
                w.workspace_id
                    .and_then(|id| workspaces.get(&id).map(|ws| ws.idx)),
                w.layout.pos_in_scrolling_layout,
                w.id,
            )
        });
    }

    windows_by_outputs
}

fn sort_workspaces_by_outputs(
    workspaces: &BTreeMap<u64, Workspace>,
) -> HashMap<String, Vec<&Workspace>> {
    let mut workspaces_by_outputs: HashMap<String, Vec<&Workspace>> = HashMap::new();
    for w in workspaces.values() {
        let out = w.output.clone().unwrap_or_default();
        workspaces_by_outputs.entry(out).or_default().push(w);
    }
    for wps in workspaces_by_outputs.values_mut() {
        wps.sort_by_key(|w| w.idx);
    }
    workspaces_by_outputs
}

pub fn get_workspace_by_index<'a>(
    cache: &'a DataCache,
    output: &str,
    preserve_empty: bool,
    index: usize,
) -> Option<&'a Workspace> {
    let mut wps_for_output: Vec<&Workspace> = cache
        .workspaces
        .values()
        .filter(|w| w.output.as_deref().unwrap_or_default() == output)
        .collect();

    wps_for_output.sort_by_key(|w| w.idx);

    let v = if preserve_empty {
        wps_for_output
    } else {
        filter_empty_workspace(wps_for_output.into_iter())
    };

    v.get(index).copied()
}

// ==========================================
// GLOBAL SINGLETON
// ==========================================

static MANAGER: OnceLock<NiriManager> = OnceLock::new();
static LISTENER: Once = Once::new();

pub fn get_manager() -> &'static NiriManager {
    let manager = MANAGER.get_or_init(NiriManager::new);
    LISTENER.call_once(start_listener);
    manager
}

// ==========================================
// IPC LISTENER
// ==========================================

fn start_listener() {
    get_backend_runtime_handle().spawn(async move {
        let mut connection = match Connection::make_connection().await {
            Ok(c) => c,
            Err(e) => {
                log::error!("Failed to connect to Niri IPC on initialization {e}");
                return;
            }
        };

        // Initial workspace sync
        if let Ok(Ok(niri_ipc::Response::Workspaces(ws))) =
            connection.push_request(niri_ipc::Request::Workspaces).await
        {
            let event = Event::WorkspacesChanged { workspaces: ws };
            process_event_internal(event).await;
        }

        // If a dock was registered before the listener started, fetch windows immediately.
        let manager = get_manager();
        if manager.needs_windows.load(Ordering::Relaxed) {
            if let Ok(Ok(niri_ipc::Response::Windows(wins))) =
                connection.push_request(niri_ipc::Request::Windows).await
            {
                let event = Event::WindowsChanged { windows: wins };
                process_event_internal(event).await;
            }
        }

        start_central_listener_loop(connection).await;
    });
}

async fn start_central_listener_loop(connection: Connection) {
    let mut listener = match connection.to_listener().await {
        Ok(l) => l,
        Err(e) => {
            log::error!("Failed to start Niri EventStream {e}");
            return;
        }
    };

    let mut buf = String::new();

    loop {
        match listener.next_event(&mut buf).await {
            Ok(Some(e)) => {
                process_event_internal(e).await;
            }
            Ok(None) => {}
            Err(err) => {
                log::error!("Error reading Niri EventStream {err}");
                break;
            }
        }
        buf.clear();
    }
}

// ==========================================
// EVENT PROCESSING
// ==========================================

/// Processes raw IPC events.
/// Updates the central cache and notifies the appropriate registries.
/// Conditionally processes window events based on the `needs_windows` flag,
/// avoiding unnecessary CPU load when no Dock widget is active.
pub async fn process_event_internal(e: Event) {
    let manager = get_manager();
    let changes = manager
        .cache
        .write()
        .unwrap()
        .apply_event(e, manager.needs_windows.load(Ordering::Relaxed));
    manager.notify(changes);
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Changes {
    workspaces: bool,
    dock: bool,
    icons: bool,
}

// Window geometry and timestamps are noisy; the Dock only consumes ordering and display fields.
fn same_dock_window(a: &Window, b: &Window) -> bool {
    a.workspace_id == b.workspace_id
        && a.app_id == b.app_id
        && a.title == b.title
        && a.is_focused == b.is_focused
        && a.is_floating == b.is_floating
        && a.is_urgent == b.is_urgent
        && a.layout.pos_in_scrolling_layout == b.layout.pos_in_scrolling_layout
}

impl DataCache {
    fn apply_event(&mut self, e: Event, needs_windows: bool) -> Changes {
        let mut dirty = Changes::default();
        match e {
            Event::WorkspacesChanged { workspaces } => {
                let next = workspaces.into_iter().map(|w| (w.id, w)).collect();
                if self.workspaces != next {
                    self.workspaces = next;
                    dirty.workspaces = true;
                    dirty.dock = needs_windows;
                    dirty.icons = needs_windows;
                }
            }
            Event::WorkspaceActivated { id, focused } => {
                if let Some(output) = self.workspaces.get(&id).map(|w| w.output.clone()) {
                    for (&ws_id, ws) in &mut self.workspaces {
                        let before = (ws.is_focused, ws.is_active);
                        if focused {
                            ws.is_focused = ws_id == id;
                        }
                        if ws.output == output {
                            ws.is_active = ws_id == id;
                            if !ws.is_active {
                                ws.is_focused = false;
                            }
                        }
                        dirty.workspaces |= before != (ws.is_focused, ws.is_active);
                    }
                    dirty.dock = dirty.workspaces && needs_windows;
                }
            }
            Event::WorkspaceActiveWindowChanged {
                workspace_id,
                active_window_id,
            } => {
                if let Some(ws) = self.workspaces.get_mut(&workspace_id) {
                    dirty.workspaces = ws.active_window_id != active_window_id;
                    ws.active_window_id = active_window_id;
                }
            }
            _ if !needs_windows => {}
            Event::WindowsChanged { windows } => {
                let next: BTreeMap<_, _> = windows.into_iter().map(|w| (w.id, w)).collect();
                dirty.dock = next.len() != self.windows.len()
                    || next.iter().any(|(id, w)| {
                        self.windows
                            .get(id)
                            .is_none_or(|old| !same_dock_window(old, w))
                    });
                dirty.icons = dirty.dock;
                self.windows = next;
            }
            Event::WindowOpenedOrChanged { window } => {
                let old = self.windows.get(&window.id);
                dirty.icons = old.is_none_or(|old| {
                    old.app_id != window.app_id || old.workspace_id != window.workspace_id
                });
                dirty.dock = old.is_none_or(|old| !same_dock_window(old, &window));
                if window.is_focused && !old.is_some_and(|old| old.is_focused) {
                    for w in self.windows.values_mut() {
                        w.is_focused = false;
                    }
                }
                self.windows.insert(window.id, window);
            }
            Event::WindowClosed { id } => {
                dirty.dock = self.windows.remove(&id).is_some();
                dirty.icons = dirty.dock;
            }
            Event::WindowFocusChanged { id } => {
                for (&win_id, win) in &mut self.windows {
                    let focused = Some(win_id) == id;
                    dirty.dock |= win.is_focused != focused;
                    win.is_focused = focused;
                }
            }
            Event::WindowUrgencyChanged { id, is_urgent } => {
                if let Some(win) = self.windows.get_mut(&id) {
                    dirty.dock = win.is_urgent != is_urgent;
                    win.is_urgent = is_urgent;
                }
            }
            Event::WindowLayoutsChanged { changes, .. } => {
                for (id, layout) in changes {
                    if let Some(win) = self.windows.get_mut(&id) {
                        dirty.dock |=
                            win.layout.pos_in_scrolling_layout != layout.pos_in_scrolling_layout;
                        win.layout = layout;
                    }
                }
            }
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::channel::channel;

    fn workspace(id: u64, idx: u8, output: &str, focused: bool) -> Workspace {
        Workspace {
            id,
            idx,
            name: None,
            output: Some(output.into()),
            is_urgent: false,
            is_active: true,
            is_focused: focused,
            active_window_id: None,
        }
    }

    fn window(id: u64, workspace_id: u64, focused: bool) -> Window {
        Window {
            id,
            title: Some("Window".into()),
            app_id: None,
            pid: None,
            workspace_id: Some(workspace_id),
            is_focused: focused,
            is_floating: false,
            is_urgent: false,
            layout: niri_ipc::WindowLayout {
                pos_in_scrolling_layout: Some((1, 1)),
                tile_size: (100.0, 100.0),
                window_size: (100, 100),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
        }
    }

    #[test]
    fn duplicate_events_and_pixel_resizes_skip_dock_dispatch() {
        let mut cache = DataCache::default();
        let win = window(1, 1, true);
        cache.windows.insert(1, win.clone());
        let mut layout = win.layout.clone();
        layout.tile_size.0 += 10.0;
        for event in [
            Event::WindowFocusChanged { id: Some(1) },
            Event::WindowUrgencyChanged {
                id: 1,
                is_urgent: false,
            },
            Event::WindowClosed { id: 99 },
            Event::WindowsChanged {
                windows: vec![win.clone()],
            },
            Event::WindowOpenedOrChanged { window: win },
            Event::WindowLayoutsChanged {
                changes: vec![(1, layout.clone())],
                _payload: None,
            },
        ] {
            assert_eq!(cache.apply_event(event, true), Changes::default());
        }
        assert_eq!(cache.windows[&1].layout.tile_size, layout.tile_size);
        layout.pos_in_scrolling_layout = Some((2, 1));
        let changes = cache.apply_event(
            Event::WindowLayoutsChanged {
                changes: vec![(1, layout)],
                _payload: None,
            },
            true,
        );
        assert_eq!(
            changes,
            Changes {
                dock: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn icons_live_until_the_last_consumer_disappears() {
        let manager = NiriManager::new();
        manager.needs_windows.store(true, Ordering::Relaxed);
        let mut cache = manager.cache.write().unwrap();
        let docks = [(1, "A"), (2, "B")].map(|(id, output)| {
            cache
                .workspaces
                .insert(id, workspace(id, 1, output, id == 1));
            cache.windows.insert(id, window(id, id, id == 1));
            let (tx, rx) = channel();
            let cb = manager.dock_registry.write().unwrap().add_cb(DockCB::new(
                tx,
                output.into(),
                16,
                None,
                None,
            ));
            (cb, rx)
        });
        drop(cache);
        let key = IconKey {
            app_id: String::new(),
            size: 16,
            theme: None,
            fallback: None,
        };
        manager
            .icon_cache
            .write()
            .unwrap()
            .insert(key.clone(), IconStatus::NotFound);
        manager.notify(Changes {
            dock: true,
            icons: true,
            workspaces: false,
        });
        let changes = manager
            .cache
            .write()
            .unwrap()
            .apply_event(Event::WindowClosed { id: 1 }, true);
        manager.notify(changes);
        assert!(manager.icon_cache.read().unwrap().contains_key(&key));
        manager.unregister_dock_callback(docks[1].0);
        assert!(manager.icon_cache.read().unwrap().is_empty());
    }

    #[test]
    fn icon_completion_refreshes_only_matching_docks_with_the_latest_snapshot() {
        let manager = NiriManager::new();
        manager.needs_windows.store(true, Ordering::Relaxed);
        let mut cache = manager.cache.write().unwrap();
        cache.workspaces.insert(1, workspace(1, 1, "A", true));
        let mut win = window(10, 1, true);
        win.app_id = Some("app".into());
        cache.windows.insert(10, win.clone());
        win.title = Some("renamed".into());
        assert!(
            !cache
                .apply_event(Event::WindowOpenedOrChanged { window: win }, true)
                .icons
        );
        drop(cache);

        let receivers = [("A", 16), ("A", 32), ("B", 16)].map(|(output, size)| {
            let (tx, rx) = calloop::channel::channel();
            manager.dock_registry.write().unwrap().add_cb(DockCB::new(
                tx,
                output.into(),
                size,
                None,
                None,
            ));
            rx
        });
        manager.notify(Changes {
            workspaces: true,
            dock: true,
            icons: false,
        });
        let initial = receivers.each_ref().map(|rx| rx.try_recv().unwrap());
        manager.notify(Changes {
            workspaces: true,
            dock: true,
            icons: false,
        });
        manager.dock_registry.read().unwrap().icon_ready(&IconKey {
            app_id: "app".into(),
            size: 16,
            theme: None,
            fallback: None,
        });
        let refreshed = receivers[0].try_recv().unwrap();
        assert!(Arc::ptr_eq(&initial[0], &refreshed));
        assert_eq!(refreshed.windows[0].title.as_deref(), Some("renamed"));
        assert!(receivers.iter().all(|rx| rx.try_recv().is_err()));
    }

    #[test]
    fn focus_moves_between_outputs_and_can_leave_all_windows() {
        let mut cache = DataCache::default();
        cache.apply_event(
            Event::WorkspacesChanged {
                workspaces: vec![workspace(1, 1, "A", true), workspace(2, 1, "B", false)],
            },
            true,
        );
        cache.apply_event(
            Event::WindowsChanged {
                windows: vec![window(10, 1, true), window(20, 2, false)],
            },
            true,
        );
        cache.apply_event(
            Event::WorkspaceActivated {
                id: 2,
                focused: true,
            },
            true,
        );
        assert!(!cache.workspaces[&1].is_focused);
        assert!(cache.workspaces[&1].is_active);
        assert!(cache.workspaces[&2].is_focused);
        cache.apply_event(Event::WindowFocusChanged { id: Some(20) }, true);
        assert!(!cache.windows[&10].is_focused);
        assert!(cache.windows[&20].is_focused);
        cache.apply_event(Event::WindowFocusChanged { id: None }, true);
        assert!(cache.windows.values().all(|win| !win.is_focused));
    }

    #[test]
    fn active_window_events_update_empty_workspace_filter_without_a_dock() {
        let mut cache = DataCache::default();
        cache.apply_event(
            Event::WorkspacesChanged {
                workspaces: vec![workspace(1, 1, "A", true), workspace(2, 2, "A", false)],
            },
            false,
        );
        assert_eq!(get_workspace_data(&cache, "A", false).workspace_count, 1);
        cache.apply_event(
            Event::WorkspaceActiveWindowChanged {
                workspace_id: 2,
                active_window_id: Some(10),
            },
            false,
        );
        assert_eq!(get_workspace_data(&cache, "A", false).workspace_count, 2);
        cache.apply_event(
            Event::WorkspaceActiveWindowChanged {
                workspace_id: 2,
                active_window_id: None,
            },
            false,
        );
        assert_eq!(get_workspace_data(&cache, "A", false).workspace_count, 1);
    }

    #[test]
    fn dock_windows_follow_workspace_positions_and_output_assignment() {
        let mut cache = DataCache::default();
        cache.apply_event(
            Event::WorkspacesChanged {
                workspaces: vec![
                    workspace(100, 1, "A", true),
                    workspace(2, 2, "A", false),
                    workspace(3, 1, "B", false),
                ],
            },
            true,
        );
        cache.apply_event(
            Event::WindowsChanged {
                windows: vec![
                    window(1, 2, false),
                    window(2, 100, true),
                    window(3, 3, false),
                ],
            },
            true,
        );
        let by_output = sort_windows_by_outputs(&cache.workspaces, &cache.windows);
        assert_eq!(
            by_output["A"].iter().map(|win| win.id).collect::<Vec<_>>(),
            [2, 1]
        );
        assert_eq!(
            by_output["B"].iter().map(|win| win.id).collect::<Vec<_>>(),
            [3]
        );
    }

    #[test]
    fn focused_only_widgets_receive_initial_state_on_every_output() {
        let manager = NiriManager::new();
        let mut receivers = Vec::new();
        for output in ["A", "B"] {
            let (sender, receiver) = channel();
            manager.register_workspace_callback(WorkspaceCB::new(
                sender,
                output.into(),
                NiriConf {
                    preserve_empty: true,
                },
                true,
            ));
            receivers.push(receiver);
        }
        manager.cache.write().unwrap().apply_event(
            Event::WorkspacesChanged {
                workspaces: vec![workspace(1, 1, "A", true), workspace(2, 1, "B", false)],
            },
            false,
        );
        manager.notify(Changes {
            workspaces: true,
            dock: true,
            icons: false,
        });
        assert_eq!(receivers[0].try_recv().unwrap().focus, 0);
        assert_eq!(receivers[1].try_recv().unwrap().focus, -1);
        manager.notify(Changes {
            workspaces: true,
            dock: true,
            icons: false,
        });
        assert!(receivers
            .iter()
            .all(|receiver| receiver.try_recv().is_err()));
    }

    #[test]
    fn urgency_events_use_the_niri_wire_field() {
        let mut cache = DataCache::default();
        cache.windows.insert(1, window(1, 1, false));
        let event: Event =
            serde_jsonrc::from_str(r#"{"WindowUrgencyChanged":{"id":1,"urgent":true}}"#).unwrap();
        cache.apply_event(event, true);
        assert!(cache.windows[&1].is_urgent);
    }
}
