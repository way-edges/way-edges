pub mod draw;
mod focus;
mod hover;
pub mod layout;

use crate::animation::ToggleAnimationRc;
use crate::mouse_state::{MouseEvent, MouseStateData};
use crate::wayland::app::WidgetBuilder;
use backend::dock::icons::{IconKey, IconStatus};
use backend::dock::{DockCB, DockData, DockHandler};
use cairo::{Format, ImageSurface};
use config::def::widgets::dock::{DockConfig, ShowTitles};
use cosmic_text::{FontSystem, SwashCache};
use smithay_client_toolkit::output::OutputInfo;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use super::WidgetContext;
use layout::DockLayout;

#[derive(Debug, Default)]
struct DockState {
    data: Arc<DockData>,
    layout_dirty: bool,
    icons_dirty: bool,
}

#[derive(Debug)]
pub struct DockCtx {
    pub config: DockConfig,
    pub last_layout: DockLayout,
    transition: Option<(DockLayout, DockLayout)>,
    text_cache: draw::TextCache,
    layout_transition: ToggleAnimationRc,
    hover_transition: ToggleAnimationRc,
    hover: hover::HoverState,
    pub font_system: FontSystem,
    pub swash_cache: SwashCache,
    pub icon_surface_cache: HashMap<IconKey, ImageSurface>,
    pub glyph_cache: HashMap<cosmic_text::CacheKey, ImageSurface>,
    dock_data: Rc<RefCell<DockState>>,
    pub handler: DockHandler,
    pub is_vertical: bool,
    focus_requests: focus::FocusRequests,
    pointer_position: Option<(f64, f64)>,
}

impl DockCtx {
    /// RECONCILIATION: Transforms the backend cache (`DockHandler.icon_cache`)
    /// into Cairo `ImageSurface`s and populates the frontend cache (`icon_surface_cache`).
    /// This keeps the UI rendering detached from backend image fetching logic.
    fn reconcile_icons(&mut self, windows: &[backend::dock::DockWindowData]) -> bool {
        if self.config.windows.show_titles == ShowTitles::Only
            || self.config.windows.icon_size <= 0.0
        {
            return false;
        }
        let mut resized = false;
        let backend_cache = self.handler.icon_cache().read().unwrap();
        let config = &self.config.windows;

        for win in windows {
            let app_id = win.app_id.clone().unwrap_or_default();
            let key = IconKey {
                app_id,
                theme: config.icon_theme.clone(),
                size: config.icon_size as u32,
                fallback: config.icon_fallback.clone(),
            };

            if self.icon_surface_cache.contains_key(&key) {
                continue;
            }

            if let Some(IconStatus::Ready {
                pixels,
                width,
                height,
                ..
            }) = backend_cache.get(&key)
            {
                if let Ok(mut surface) = ImageSurface::create(Format::ARgb32, *width, *height) {
                    let stride = surface.stride() as usize;
                    if let Ok(mut data) = surface.data() {
                        let w_bytes = (*width * 4) as usize;
                        for (dest_row, src_row) in data
                            .chunks_exact_mut(stride)
                            .zip(pixels.chunks_exact(w_bytes))
                        {
                            dest_row[..w_bytes].copy_from_slice(src_row);
                        }
                    }
                    surface.mark_dirty();
                    resized |=
                        *width as f64 != config.icon_size || *height as f64 != config.icon_size;
                    self.icon_surface_cache.insert(key, surface);
                }
            }
        }
        resized
    }

    fn update_layout(&mut self) {
        let state = self.dock_data.clone();
        let mut state = state.borrow_mut();
        if std::mem::take(&mut state.icons_dirty) && self.reconcile_icons(&state.data.windows) {
            state.layout_dirty = true;
        }
        if std::mem::take(&mut state.layout_dirty) {
            let data = &state.data;
            self.focus_requests.reconcile(&data.windows);
            let target = DockLayout::calculate(
                data,
                &self.config,
                &self.icon_surface_cache,
                &mut self.font_system,
                self.is_vertical,
            );
            let previous = self
                .transition
                .as_ref()
                .map_or(&self.last_layout, |(_, to)| to);
            if target.same_geometry(previous) {
                // Title or icon changes can arrive while geometry is still moving.
                if let Some((_, to)) = &mut self.transition {
                    *to = target;
                } else {
                    self.last_layout = target;
                }
            } else if self.last_layout.workspaces.is_empty() {
                self.transition = None;
                self.last_layout = target;
            } else {
                self.layout_transition.borrow_mut().restart();
                let from = std::mem::replace(&mut self.last_layout, DockLayout::new());
                self.transition = Some((from, target));
            }
        }

        if let Some((from, to)) = self.transition.take() {
            let progress = self.layout_transition.borrow().progress_abs();
            if progress >= 1.0 {
                self.last_layout = to;
            } else {
                self.last_layout = DockLayout::interpolate(&from, &to, progress);
                self.transition = Some((from, to));
            }
        }
    }
}

impl WidgetContext for DockCtx {
    fn redraw(&mut self) -> ImageSurface {
        self.update_layout();
        self.last_layout.update_hover(self.pointer_position);
        let progress = self.hover_transition.borrow().progress_abs();
        if self
            .hover
            .retarget(self.last_layout.hovered_window, progress)
        {
            self.hover_transition.borrow_mut().restart();
        }
        let progress = self.hover_transition.borrow().progress_abs();
        for window in self
            .last_layout
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.windows)
        {
            window.hover_opacity = self.hover.opacity(window.id, progress);
        }

        // Allocate the main ImageSurface for Cairo rendering.
        let width = self.last_layout.rect.width().ceil().max(1.0) as i32;
        let height = self.last_layout.rect.height().ceil().max(1.0) as i32;
        let surface = ImageSurface::create(Format::ARgb32, width, height)
            .expect("Failed to allocate dock surface");

        // Draws the dock
        draw::paint(
            &surface,
            &self.last_layout,
            &self.config,
            &self.icon_surface_cache,
            &mut self.font_system,
            &mut self.swash_cache,
            &mut self.glyph_cache,
            &mut self.text_cache,
        );

        surface
    }

    fn on_mouse_event(&mut self, _data: &MouseStateData, event: MouseEvent) -> bool {
        match event {
            MouseEvent::Enter(position) | MouseEvent::Motion(position) => {
                self.pointer_position = Some(position);
                self.last_layout.update_hover(self.pointer_position)
            }
            MouseEvent::Leave => {
                self.pointer_position = None;
                self.last_layout.update_hover(None)
            }

            MouseEvent::Press((x, y), button) => {
                self.pointer_position = Some((x, y));
                self.last_layout.update_hover(self.pointer_position);
                let is_left = button == 272;
                let is_middle = button == 274;

                if let Some(item) = self.last_layout.find_clicked_item(x, y) {
                    if is_left {
                        self.focus_requests.request(item.id);
                        self.handler.focus_window(item.id);
                        return true;
                    } else if is_middle {
                        self.handler.close_window(item.id);
                        return true;
                    }
                }
                false
            }
            MouseEvent::Scroll(h, v) => {
                let mut delta = v.discrete;
                if delta == 0 {
                    delta = h.discrete;
                }
                if delta == 0 {
                    // Fallback to absolute for smooth scrolling (touchpads)
                    if v.absolute > 5.0 || h.absolute > 5.0 {
                        delta = 1;
                    } else if v.absolute < -5.0 || h.absolute < -5.0 {
                        delta = -1;
                    } else {
                        return false;
                    }
                }

                let dock_data = self.dock_data.borrow();
                let windows = &dock_data.data.windows;

                if windows.is_empty() {
                    return false;
                }

                let Some(window_id) = self.focus_requests.next(windows, delta) else {
                    return false;
                };
                drop(dock_data);
                self.handler.focus_window(window_id);
                return true;
            }
            _ => false,
        }
    }
}

/// Initializes the Dock Widget state context.
/// Establishes the communication channel (`calloop`) with the agnostic backend.
pub fn init_widget(
    builder: &mut WidgetBuilder,
    _size: (i32, i32),
    config: DockConfig,
    output: &OutputInfo,
) -> impl WidgetContext {
    builder.window_pop_state.hide_delay = Duration::from_millis(config.pop_duration);
    let output_name = output.name.clone().unwrap_or_default();

    let edge = builder.common_config.edge;
    let is_vertical = edge.contains(smithay_client_toolkit::shell::wlr_layer::Anchor::LEFT)
        || edge.contains(smithay_client_toolkit::shell::wlr_layer::Anchor::RIGHT);

    let dock_data = Rc::new(RefCell::new(DockState {
        layout_dirty: true,
        ..Default::default()
    }));
    let dock_data_weak = Rc::downgrade(&dock_data);
    let pop_ping = config
        .pop_on_focus_change
        .then(|| builder.make_pop_ping(config.pop_duration));
    let mut focus_changes = focus::FocusChangeTracker::default();

    // `make_redraw_channel` creates a `calloop::channel` internally.
    // The provided closure runs in the main Wayland Event Loop when data is pushed from the backend.
    // We update the local `RefCell` so that `WidgetContext::redraw()` can draw the new state.
    let sender = builder.make_redraw_channel(move |_app, msg: Arc<DockData>| {
        if let Some(data) = dock_data_weak.upgrade() {
            let mut state = data.borrow_mut();
            state.icons_dirty = true;
            // Icon completions resend the current snapshot. Preserve any pending layout change.
            if Arc::ptr_eq(&state.data, &msg) {
                return;
            }
            state.layout_dirty = true;
            state.data = msg;
            if focus_changes.update(&state.data) {
                if let Some(ping) = &pop_ping {
                    ping.ping();
                }
            }
        }
    });

    let cb = DockCB::new(
        sender,
        output_name,
        if config.windows.show_titles == ShowTitles::Only {
            0
        } else {
            config.windows.icon_size as u32
        },
        config.windows.icon_theme.clone(),
        config.windows.icon_fallback.clone(),
    );
    let handler = backend::dock::niri::register_dock_callback(cb);

    let layout_transition = builder.new_animation(
        config.focus_transition_duration,
        config.focus_animation_curve,
    );
    let hover_transition = builder.new_animation(
        config.hover_transition_duration,
        config.hover_animation_curve,
    );
    DockCtx {
        config,
        last_layout: DockLayout::new(),
        transition: None,
        text_cache: draw::TextCache::default(),
        layout_transition,
        hover_transition,
        hover: hover::HoverState::default(),
        font_system: cosmic_text::FontSystem::new(),
        swash_cache: cosmic_text::SwashCache::new(),
        icon_surface_cache: HashMap::new(),
        glyph_cache: HashMap::new(),
        dock_data,
        handler,
        is_vertical,
        focus_requests: focus::FocusRequests::default(),
        pointer_position: None,
    }
}
