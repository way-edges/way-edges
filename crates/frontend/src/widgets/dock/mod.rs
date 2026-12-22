pub mod draw;
mod drag;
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
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use super::WidgetContext;
use layout::{DockLayout, Transition, WidthCache};

// All Docks on the Wayland event loop share one font database.
thread_local! {
    static FONTS: RefCell<FontSystem> = RefCell::new(FontSystem::new());
}

#[derive(Debug, Default)]
struct FrameBuffers([Option<ImageSurface>; 2]);

impl FrameBuffers {
    fn next(&mut self, width: i32, height: i32) -> ImageSurface {
        // The previous frame is still owned by the widget buffer during redraw.
        self.0.swap(0, 1);
        if let Some(surface) = &mut self.0[0] {
            if surface.width() == width && surface.height() == height {
                // Cairo grants mutable data only when no external reader holds this frame.
                if surface.data().map(|mut data| data.fill(0)).is_ok() {
                    return surface.clone();
                }
            }
        }
        let surface = ImageSurface::create(Format::ARgb32, width, height)
            .expect("Failed to allocate dock surface");
        self.0[0] = Some(surface.clone());
        surface
    }
}

#[derive(Debug, Default)]
struct DockState {
    data: Arc<DockData>,
    layout_dirty: bool,
    titles_dirty: bool,
    icons_dirty: bool,
}

impl DockState {
    fn receive(&mut self, next: Arc<DockData>) {
        if Arc::ptr_eq(&self.data, &next) {
            self.icons_dirty = true;
            return;
        }
        let same_items = self.data.windows.len() == next.windows.len()
            && self.data.windows.iter().zip(&next.windows).all(|(a, b)| {
                a.id == b.id && a.workspace_id == b.workspace_id && a.app_id == b.app_id
            });
        self.icons_dirty |= !same_items;
        self.layout_dirty |= !same_items
            || self.data.workspaces != next.workspaces
            || self
                .data
                .windows
                .iter()
                .zip(&next.windows)
                .any(|(a, b)| a.is_focused != b.is_focused);
        self.titles_dirty = !self.layout_dirty;
        self.data = next;
    }
}

#[derive(Debug)]
pub struct DockCtx {
    pub config: DockConfig,
    pub last_layout: DockLayout,
    transition: Option<Transition>,
    widths: WidthCache,
    frames: FrameBuffers,
    text_cache: draw::TextCache,
    layout_transition: ToggleAnimationRc,
    hover_transition: ToggleAnimationRc,
    hover: hover::HoverState,
    drag: drag::DragState,
    pub swash_cache: SwashCache,
    pub icon_surface_cache: HashMap<IconKey, ImageSurface>,
    glyph_cache: draw::GlyphCache,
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
        let active: HashSet<_> = windows
            .iter()
            .map(|win| win.app_id.as_deref().unwrap_or_default())
            .collect();
        self.icon_surface_cache
            .retain(|key, _| active.contains(key.app_id.as_str()));
        let mut resized = false;
        let backend_cache = self.handler.icon_cache().read().unwrap();
        let config = &self.config.windows;

        for app_id in active {
            let key = IconKey {
                app_id: app_id.to_owned(),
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

    fn update_layout(&mut self, fonts: &mut FontSystem) {
        let state = self.dock_data.clone();
        let mut state = state.borrow_mut();
        if self
            .drag
            .reconcile(&state.data.windows, &state.data.workspaces)
        {
            state.layout_dirty = true;
        }
        if std::mem::take(&mut state.icons_dirty) && self.reconcile_icons(&state.data.windows) {
            state.layout_dirty = true;
        }
        if std::mem::take(&mut state.titles_dirty) && !state.layout_dirty {
            if self.widths.titles_fit(&state.data, &self.config, fonts) {
                self.last_layout.update_titles(&state.data);
                if let Some(transition) = &mut self.transition {
                    transition.target.update_titles(&state.data);
                }
            } else {
                state.layout_dirty = true;
            }
        }
        if std::mem::take(&mut state.layout_dirty) {
            let data = &state.data;
            self.focus_requests.reconcile(&data.windows);
            let target = DockLayout::calculate_cached(
                data,
                &self.config,
                &self.icon_surface_cache,
                fonts,
                self.is_vertical,
                self.drag.layout_info(),
                &mut self.widths,
            );
            let previous = self
                .transition
                .as_ref()
                .map_or(&self.last_layout, |transition| &transition.target);
            if target.same_geometry(previous) {
                // Title or icon changes can arrive while geometry is still moving.
                if let Some(transition) = &mut self.transition {
                    self.last_layout = target.clone();
                    transition.target = target;
                } else {
                    self.last_layout = target;
                }
            } else if self.last_layout.workspaces.is_empty() {
                self.transition = None;
                self.last_layout = target;
            } else {
                self.layout_transition.borrow_mut().restart();
                let from = std::mem::replace(&mut self.last_layout, target.clone());
                self.transition = Some(Transition::new(from, target));
            }
        }

        if let Some(transition) = &self.transition {
            let progress = self.layout_transition.borrow().progress_abs();
            if progress >= 1.0 {
                self.last_layout = self.transition.take().unwrap().target;
            } else {
                transition.sample(&mut self.last_layout, progress);
            }
        }
    }

    fn render(&mut self, fonts: &mut FontSystem) -> ImageSurface {
        self.update_layout(fonts);
        self.drag
            .sync_layout_size((self.last_layout.rect.width(), self.last_layout.rect.height()));
        let hover_pos = (!self.drag.is_active())
            .then_some(self.pointer_position)
            .flatten();
        self.last_layout.update_hover(hover_pos);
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

        let width = self.last_layout.rect.width().ceil().max(1.0) as i32;
        let height = self.last_layout.rect.height().ceil().max(1.0) as i32;
        let surface = self.frames.next(width, height);
        draw::paint(
            &surface,
            &self.last_layout,
            self.drag.active(),
            &self.config,
            &self.icon_surface_cache,
            fonts,
            &mut self.swash_cache,
            &mut self.glyph_cache,
            &mut self.text_cache,
        );

        surface
    }
}

impl WidgetContext for DockCtx {
    fn redraw(&mut self) -> ImageSurface {
        FONTS.with_borrow_mut(|fonts| self.render(fonts))
    }

    fn on_mouse_event(&mut self, _data: &MouseStateData, event: MouseEvent) -> bool {
        match event {
            MouseEvent::Enter(position) => {
                self.pointer_position = Some(position);
                if self.drag.is_active() {
                    false
                } else {
                    self.last_layout.update_hover(self.pointer_position)
                }
            }
            MouseEvent::Motion(position) => {
                self.pointer_position = Some(position);
                let outcome =
                    self.drag
                        .motion(position, &self.last_layout, self.transition.is_some());
                if outcome.layout_dirty {
                    self.dock_data.borrow_mut().layout_dirty = true;
                }
                if self.drag.is_active() {
                    outcome.redraw
                } else {
                    self.last_layout.update_hover(self.pointer_position) || outcome.redraw
                }
            }
            MouseEvent::Leave => {
                self.pointer_position = None;
                let was_dragging = self.drag.cancel();
                if was_dragging {
                    self.dock_data.borrow_mut().layout_dirty = true;
                }
                self.last_layout.update_hover(None) || was_dragging
            }

            MouseEvent::Press((x, y), button) => {
                self.pointer_position = Some((x, y));
                let hover_changed = if self.drag.is_active() {
                    false
                } else {
                    self.last_layout.update_hover(self.pointer_position)
                };
                let is_left = button == 272;
                let is_middle = button == 274;

                if let Some((ws_id, win_idx, item)) =
                    self.last_layout.find_clicked_item_with_workspace(x, y)
                {
                    if is_left {
                        self.drag.press(
                            item,
                            ws_id,
                            win_idx,
                            (x, y),
                            (self.last_layout.rect.width(), self.last_layout.rect.height()),
                        );
                        return hover_changed;
                    } else if is_middle && !self.drag.is_active() {
                        self.handler.close_window(item.id);
                        return true;
                    }
                }
                hover_changed
            }
            MouseEvent::Release((x, y), button) => {
                self.pointer_position = Some((x, y));
                if button == 272 {
                    match self.drag.release((x, y), &self.last_layout) {
                        drag::ReleaseOutcome::Click(id) => {
                            self.focus_requests.request(id);
                            self.handler.focus_window(id);
                            return true;
                        }
                        drag::ReleaseOutcome::Drop {
                            window_id,
                            target_workspace,
                            target_index,
                        } => {
                            self.handler.move_window_to_workspace(
                                window_id,
                                target_workspace,
                                target_index,
                            );
                            self.dock_data.borrow_mut().layout_dirty = true;
                            return true;
                        }
                        drag::ReleaseOutcome::Cancel => {
                            self.dock_data.borrow_mut().layout_dirty = true;
                            return true;
                        }
                        drag::ReleaseOutcome::None => {}
                    }
                }
                false
            }
            MouseEvent::Scroll(h, v) => {
                if self.drag.is_active() {
                    return false;
                }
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
                true
            }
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
    let anchor = edge | builder.common_config.position.unwrap_or(edge);
    use smithay_client_toolkit::shell::wlr_layer::Anchor;
    let is_vertical = edge.contains(Anchor::LEFT) || edge.contains(Anchor::RIGHT);
    let anchor_shift = (
        match (anchor.contains(Anchor::LEFT), anchor.contains(Anchor::RIGHT)) {
            (true, false) => 0.0,
            (false, true) => 1.0,
            _ => 0.5,
        },
        match (anchor.contains(Anchor::TOP), anchor.contains(Anchor::BOTTOM)) {
            (true, false) => 0.0,
            (false, true) => 1.0,
            _ => 0.5,
        },
    );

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
            state.receive(msg);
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
        drag: drag::DragState::with_anchor_shift(anchor_shift),
        widths: WidthCache::default(),
        frames: FrameBuffers::default(),
        swash_cache: cosmic_text::SwashCache::new(),
        icon_surface_cache: HashMap::new(),
        glyph_cache: draw::GlyphCache::default(),
        dock_data,
        handler,
        is_vertical,
        focus_requests: focus::FocusRequests::default(),
        pointer_position: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_frames_are_clear_and_never_overwrite_outstanding_readers() {
        let mut frames = FrameBuffers::default();
        let first = frames.next(12, 10);
        let ptr = first.to_raw_none();
        let cr = cairo::Context::new(&first).unwrap();
        cr.set_source_rgb(1.0, 0.0, 0.0);
        cr.paint().unwrap();
        drop(cr);
        drop(first);
        let held = frames.next(12, 10);
        let reused = frames.next(12, 10);
        assert_eq!(reused.to_raw_none(), ptr);
        reused
            .with_data(|data| assert!(data.iter().all(|b| *b == 0)))
            .unwrap();
        assert_ne!(frames.next(12, 10).to_raw_none(), held.to_raw_none());
        assert_eq!(frames.next(24, 10).width(), 24);
    }

    #[test]
    fn title_changes_coalesce_with_icon_completion_and_focus_changes() {
        let mut data = DockData::default();
        data.windows.push(backend::dock::DockWindowData {
            id: 1,
            workspace_id: Some(1),
            app_id: None,
            title: Some("a long title".into()),
            is_focused: true,
            is_floating: false,
            is_urgent: false,
        });
        let mut state = DockState {
            data: Arc::new(data.clone()),
            ..Default::default()
        };
        let mut cfg = DockConfig::default();
        cfg.windows.show_titles = ShowTitles::Always;
        cfg.windows.title_width = 12.0;
        let mut fonts = FontSystem::new();
        let mut widths = WidthCache::default();
        let mut frame = DockLayout::calculate_cached(
            &data,
            &cfg,
            &HashMap::new(),
            &mut fonts,
            false,
            None,
            &mut widths,
        );
        data.windows[0].title = Some("another long title".into());
        let next = Arc::new(data.clone());
        state.receive(next.clone());
        assert!(state.titles_dirty && !state.layout_dirty && !state.icons_dirty);
        state.receive(next);
        assert!(state.titles_dirty && state.icons_dirty && !state.layout_dirty);
        assert!(widths.titles_fit(&state.data, &cfg, &mut fonts));
        frame.update_titles(&state.data);
        assert_eq!(frame.workspaces[0].windows[0].title, data.windows[0].title);
        data.windows[0].title = None;
        assert!(!widths.titles_fit(&data, &cfg, &mut fonts));
        data.windows[0].is_focused = false;
        state.receive(Arc::new(data));
        state.receive(state.data.clone());
        assert!(state.layout_dirty && !state.titles_dirty);
    }
}
