use calloop::channel::Sender;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub mod icons;
pub mod niri;

/// Agnostic representation of a window in the dock.
/// This struct is independent of the underlying Window Manager (e.g., Niri, Hyprland).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockWindowData {
    pub id: u64,
    pub workspace_id: Option<u64>,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub is_focused: bool,
    pub is_floating: bool,
    pub is_urgent: bool,
}

/// Agnostic representation of a workspace in the dock.
/// This struct is independent of the underlying Window Manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockWorkspaceData {
    pub id: u64,
    pub idx: u64,
    pub name: Option<String>,
    pub output: Option<String>,
    pub is_active: bool,
    pub is_focused: bool,
}

/// Consolidated agnostic data payload sent to the dock frontend.
/// Contains pre-filtered and pre-sorted windows and workspaces for a specific output.
/// Derives `PartialEq` and `Eq` to enable structural dirty-checking in the backend,
/// preventing redundant redraws when the data hasn't actually changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DockData {
    pub windows: Vec<DockWindowData>,
    pub workspaces: BTreeMap<u64, DockWorkspaceData>,
}

/// Callback payload storing the communication channel to the frontend
/// and the specific output monitor this dock is tied to.
/// Also stores the last data sent to enable dirty-checking.
pub struct DockCB {
    pub sender: Sender<Arc<DockData>>,
    pub output: String,
    pub icon_size: u32,
    pub icon_theme: Option<String>,
    pub icon_fallback: Option<String>,
    last_data: Option<Arc<DockData>>,
}

impl DockCB {
    pub fn new(
        sender: Sender<Arc<DockData>>,
        output: String,
        icon_size: u32,
        icon_theme: Option<String>,
        icon_fallback: Option<String>,
    ) -> Self {
        Self {
            sender,
            output,
            icon_size,
            icon_theme,
            icon_fallback,
            last_data: None,
        }
    }
}

pub(crate) type ID = u32;

/// Registry that manages all active dock frontend callbacks.
/// This allows the backend to broadcast updates to all active dock widgets.
/// Uses structural dirty-checking (`PartialEq`) to avoid sending redundant
/// updates that would cause unnecessary CPU usage in the frontend.
pub(crate) struct DockRegistry {
    id_cache: ID,
    cb: HashMap<ID, DockCB>,
}

impl DockRegistry {
    pub fn new() -> Self {
        Self {
            cb: HashMap::new(),
            id_cache: 0,
        }
    }
    pub fn add_cb(&mut self, cb: DockCB) -> ID {
        let id = self.id_cache;
        self.cb.insert(id, cb);
        self.id_cache += 1;
        id
    }
    pub fn remove_cb(&mut self, id: ID) {
        self.cb.remove(&id);
    }
    pub fn is_empty(&self) -> bool {
        self.cb.is_empty()
    }
    pub fn active_icons(&self) -> std::collections::HashSet<icons::IconKey> {
        let mut keys = std::collections::HashSet::new();
        for cb in self.cb.values().filter(|cb| cb.icon_size > 0) {
            let Some(data) = &cb.last_data else { continue };
            keys.extend(data.windows.iter().map(|win| icons::IconKey {
                app_id: win.app_id.clone().unwrap_or_default(),
                size: cb.icon_size,
                theme: cb.icon_theme.clone(),
                fallback: cb.icon_fallback.clone(),
            }));
        }
        keys
    }
    /// Broadcasts updated dock data to all registered frontends.
    /// Performs a structural comparison (dirty check) against the last sent data.
    /// If the data is identical, the channel message is suppressed, preventing
    /// unnecessary redraws.
    pub fn call(&mut self, mut data_func: impl FnMut(&str) -> DockData) {
        for cb in self.cb.values_mut() {
            let data = data_func(&cb.output);
            if cb.last_data.as_deref() == Some(&data) {
                continue;
            }
            let data = Arc::new(data);
            cb.last_data = Some(data.clone());
            cb.sender
                .send(data)
                .unwrap_or_else(|e| log::error!("Failed to send dock data: {e}"));
        }
    }

    // Reuse the latest snapshot: icon completion changes pixels, not window state.
    pub fn icon_ready(&self, key: &icons::IconKey) {
        for cb in self.cb.values() {
            let Some(data) = &cb.last_data else { continue };
            if cb.icon_size == key.size
                && cb.icon_theme == key.theme
                && cb.icon_fallback == key.fallback
                && data
                    .windows
                    .iter()
                    .any(|w| w.app_id.as_deref().unwrap_or_default() == key.app_id)
            {
                cb.sender
                    .send(data.clone())
                    .unwrap_or_else(|e| log::error!("Failed to refresh dock icon: {e}"));
            }
        }
    }
}

/// Abstraction for Window Manager specific actions (e.g., focus, close).
/// Allows the agnostic frontend to trigger WM-specific IPC commands.
#[derive(Debug)]
pub enum DockHandler {
    Niri(niri::NiriDockHandler),
}

impl DockHandler {
    pub fn focus_window(&self, window_id: u64) {
        match self {
            DockHandler::Niri(h) => h.focus_window(window_id),
        }
    }
    pub fn close_window(&self, window_id: u64) {
        match self {
            DockHandler::Niri(h) => h.close_window(window_id),
        }
    }
    pub fn move_window_to_workspace(&self, window_id: u64, workspace_id: u64, target_index: usize) {
        match self {
            DockHandler::Niri(h) => {
                h.move_window_to_workspace(window_id, workspace_id, target_index)
            }
        }
    }
    /// Returns a reference to the shared icon pixel cache.
    /// The cache is managed by the agnostic `icons` module and shared across
    /// all dock widgets via `Arc`.
    pub fn icon_cache(
        &self,
    ) -> &std::sync::Arc<std::sync::RwLock<HashMap<icons::IconKey, icons::IconStatus>>> {
        match self {
            DockHandler::Niri(h) => &h.icon_cache,
        }
    }
}
