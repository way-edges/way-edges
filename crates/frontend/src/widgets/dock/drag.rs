use backend::dock::{icons::IconKey, DockWindowData, DockWorkspaceData};
use cairo::Rectangle;
use std::collections::BTreeMap;

use super::layout::{DockLayout, DockWindow, DragLayoutInfo, DragTarget};

pub(super) const DRAG_THRESHOLD: f64 = 6.0;

#[derive(Debug, Clone)]
pub(super) struct DragItem {
    pub window_id: u64,
    pub origin_workspace_id: Option<u64>,
    pub origin_index: usize,
    pub size: (f64, f64),
    pub icon_offset: (f64, f64),
    pub icon_size: (f64, f64),
    pub title_offset: (f64, f64),
    pub title_size: (f64, f64),
    pub title: Option<String>,
    pub icon_key: IconKey,
    pub fallback_char: String,
}

impl DragItem {
    pub fn from_window(window: &DockWindow, workspace_id: Option<u64>, origin_index: usize) -> Self {
        Self {
            window_id: window.id,
            origin_workspace_id: workspace_id,
            origin_index,
            size: (window.rect.width(), window.rect.height()),
            icon_offset: (
                window.icon_rect.x() - window.rect.x(),
                window.icon_rect.y() - window.rect.y(),
            ),
            icon_size: (window.icon_rect.width(), window.icon_rect.height()),
            title_offset: (
                window.title_rect.x() - window.rect.x(),
                window.title_rect.y() - window.rect.y(),
            ),
            title_size: (window.title_rect.width(), window.title_rect.height()),
            title: window.title.clone(),
            icon_key: window.icon_key.clone(),
            fallback_char: window.fallback_char.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ActiveDrag {
    pub item: DragItem,
    pub grab_offset: (f64, f64),
    pub raw_pointer: (f64, f64),
    pub pointer: (f64, f64),
    pub press_layout_size: (f64, f64),
    pub target: Option<DragTarget>,
}

impl ActiveDrag {
    pub fn ghost_rect(&self) -> Rectangle {
        Rectangle::new(
            self.pointer.0 - self.grab_offset.0,
            self.pointer.1 - self.grab_offset.1,
            self.item.size.0,
            self.item.size.1,
        )
    }
}

#[derive(Debug, Default)]
enum DragPhase {
    #[default]
    Idle,
    Pending {
        item: DragItem,
        press_pos: (f64, f64),
        grab_offset: (f64, f64),
        press_layout_size: (f64, f64),
    },
    Active(ActiveDrag),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct MotionOutcome {
    pub redraw: bool,
    pub layout_dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseOutcome {
    None,
    Click(u64),
    Drop {
        window_id: u64,
        target_workspace: u64,
        target_index: usize,
    },
    Cancel,
}

#[derive(Debug, Default)]
pub(super) struct DragState {
    phase: DragPhase,
    /// Fraction of surface size growth that shifts the surface top-left origin
    /// during a layer-shell resize (0.0 for leading-edge anchor, 0.5 for centered,
    /// 1.0 for trailing-edge anchor). Compensates for Smithay/Niri's implicit pointer
    /// grab keeping the grab-start surface origin fixed while the surface resizes.
    anchor_shift: (f64, f64),
}

impl DragState {
    pub fn with_anchor_shift(anchor_shift: (f64, f64)) -> Self {
        Self {
            phase: DragPhase::Idle,
            anchor_shift,
        }
    }

    pub fn sync_layout_size(&mut self, current_layout_size: (f64, f64)) {
        let anchor_shift = self.anchor_shift;
        if let DragPhase::Active(active) = &mut self.phase {
            active.pointer = (
                active.raw_pointer.0
                    + (current_layout_size.0 - active.press_layout_size.0) * anchor_shift.0,
                active.raw_pointer.1
                    + (current_layout_size.1 - active.press_layout_size.1) * anchor_shift.1,
            );
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self.phase, DragPhase::Active(_))
    }

    pub fn active(&self) -> Option<&ActiveDrag> {
        match &self.phase {
            DragPhase::Active(active) => Some(active),
            _ => None,
        }
    }

    pub fn layout_info(&self) -> Option<DragLayoutInfo> {
        self.active().map(|active| DragLayoutInfo {
            dragged_window_id: active.item.window_id,
            target: active.target,
        })
    }

    pub fn press(
        &mut self,
        window: &DockWindow,
        workspace_id: Option<u64>,
        origin_index: usize,
        press_pos: (f64, f64),
        layout_size: (f64, f64),
    ) {
        let item = DragItem::from_window(window, workspace_id, origin_index);
        let grab_offset = (
            press_pos.0 - window.rect.x(),
            press_pos.1 - window.rect.y(),
        );
        self.phase = DragPhase::Pending {
            item,
            press_pos,
            grab_offset,
            press_layout_size: layout_size,
        };
    }

    pub fn motion(
        &mut self,
        raw_pos: (f64, f64),
        layout: &DockLayout,
        is_transitioning: bool,
    ) -> MotionOutcome {
        let layout_size = (layout.rect.width(), layout.rect.height());
        let anchor_shift = self.anchor_shift;
        match &mut self.phase {
            DragPhase::Idle => MotionOutcome::default(),
            DragPhase::Pending {
                item,
                press_pos,
                grab_offset,
                press_layout_size,
            } => {
                let dx = raw_pos.0 - press_pos.0;
                let dy = raw_pos.1 - press_pos.1;
                if dx * dx + dy * dy < DRAG_THRESHOLD * DRAG_THRESHOLD {
                    return MotionOutcome::default();
                }
                let pos = (
                    raw_pos.0 + (layout_size.0 - press_layout_size.0) * anchor_shift.0,
                    raw_pos.1 + (layout_size.1 - press_layout_size.1) * anchor_shift.1,
                );
                let target = item.origin_workspace_id.map(|workspace_id| DragTarget {
                    workspace_id,
                    index: item.origin_index,
                });
                let active = ActiveDrag {
                    item: item.clone(),
                    grab_offset: *grab_offset,
                    raw_pointer: raw_pos,
                    pointer: pos,
                    press_layout_size: *press_layout_size,
                    target,
                };
                self.phase = DragPhase::Active(active);
                MotionOutcome {
                    redraw: true,
                    layout_dirty: true,
                }
            }
            DragPhase::Active(active) => {
                let prev_pointer = active.pointer;
                active.raw_pointer = raw_pos;
                let pos = (
                    raw_pos.0 + (layout_size.0 - active.press_layout_size.0) * anchor_shift.0,
                    raw_pos.1 + (layout_size.1 - active.press_layout_size.1) * anchor_shift.1,
                );
                active.pointer = pos;
                let candidate = layout.find_drop_target(pos.0, pos.1);
                let mut layout_dirty = false;
                if candidate != active.target {
                    let allow_switch = match (active.target, candidate) {
                        (Some(cur), Some(next))
                            if is_transitioning && cur.workspace_id != next.workspace_id =>
                        {
                            let current_center = layout.workspace_main_center(cur.workspace_id);
                            let next_center = layout.workspace_main_center(next.workspace_id);
                            match (current_center, next_center) {
                                (Some(cur_c), Some(next_c)) => {
                                    let delta = if layout.is_vertical {
                                        pos.1 - prev_pointer.1
                                    } else {
                                        pos.0 - prev_pointer.0
                                    };
                                    (next_c - cur_c) * delta > 0.0
                                }
                                _ => true,
                            }
                        }
                        _ => true,
                    };

                    if allow_switch {
                        active.target = candidate;
                        layout_dirty = true;
                    }
                }
                MotionOutcome {
                    redraw: true,
                    layout_dirty,
                }
            }
        }
    }

    pub fn release(&mut self, raw_pos: (f64, f64), layout: &DockLayout) -> ReleaseOutcome {
        let layout_size = (layout.rect.width(), layout.rect.height());
        let anchor_shift = self.anchor_shift;
        match std::mem::take(&mut self.phase) {
            DragPhase::Idle => ReleaseOutcome::None,
            DragPhase::Pending { item, .. } => ReleaseOutcome::Click(item.window_id),
            DragPhase::Active(mut active) => {
                let pos = (
                    raw_pos.0 + (layout_size.0 - active.press_layout_size.0) * anchor_shift.0,
                    raw_pos.1 + (layout_size.1 - active.press_layout_size.1) * anchor_shift.1,
                );
                active.raw_pointer = raw_pos;
                active.pointer = pos;
                let target = layout.find_drop_target(pos.0, pos.1).or(active.target);
                match target {
                    Some(t)
                        if Some(t.workspace_id) != active.item.origin_workspace_id
                            || t.index != active.item.origin_index =>
                    {
                        ReleaseOutcome::Drop {
                            window_id: active.item.window_id,
                            target_workspace: t.workspace_id,
                            target_index: t.index,
                        }
                    }
                    _ => ReleaseOutcome::Cancel,
                }
            }
        }
    }

    /// Cancels any pending or active drag. Returns `true` if an active drag was cancelled
    /// (meaning the layout should revert from drag mode).
    pub fn cancel(&mut self) -> bool {
        let was_active = self.is_active();
        self.phase = DragPhase::Idle;
        was_active
    }

    /// Reconciles drag state against fresh backend data.
    /// Returns `true` if the drag state changed and requires layout recalculation.
    pub fn reconcile(
        &mut self,
        windows: &[DockWindowData],
        workspaces: &BTreeMap<u64, DockWorkspaceData>,
    ) -> bool {
        match &mut self.phase {
            DragPhase::Idle => false,
            DragPhase::Pending { item, .. } => {
                if !windows.iter().any(|w| w.id == item.window_id) {
                    self.phase = DragPhase::Idle;
                }
                false
            }
            DragPhase::Active(active) => {
                if !windows.iter().any(|w| w.id == active.item.window_id) {
                    self.phase = DragPhase::Idle;
                    return true;
                }
                if let Some(target) = active.target {
                    if !workspaces.is_empty() && !workspaces.contains_key(&target.workspace_id) {
                        active.target = None;
                        return true;
                    }
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::dock::DockData;
    use config::def::widgets::dock::DockConfig;
    use cosmic_text::FontSystem;
    use std::collections::HashMap;

    fn sample_data() -> DockData {
        DockData {
            workspaces: [(1, 1), (2, 2), (3, 3)]
                .into_iter()
                .map(|(id, idx)| {
                    (
                        id,
                        DockWorkspaceData {
                            id,
                            idx,
                            name: None,
                            output: Some("eDP-1".into()),
                            is_active: id == 1,
                            is_focused: id == 1,
                        },
                    )
                })
                .collect(),
            windows: vec![
                DockWindowData {
                    id: 10,
                    workspace_id: Some(1),
                    app_id: None,
                    title: Some("Terminal".into()),
                    is_focused: true,
                    is_floating: false,
                    is_urgent: false,
                },
                DockWindowData {
                    id: 30,
                    workspace_id: Some(3),
                    app_id: None,
                    title: Some("Browser".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                },
            ],
        }
    }

    #[test]
    fn small_movement_counts_as_click_and_large_movement_starts_drag() {
        let data = sample_data();
        let config = DockConfig::default();
        let mut fonts = FontSystem::new();
        let layout = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, false);
        let win = &layout.workspaces[0].windows[0];
        let start = (
            win.rect.x() + win.rect.width() / 2.0,
            win.rect.y() + win.rect.height() / 2.0,
        );

        let base_size = (layout.rect.width(), layout.rect.height());
        let mut drag = DragState::default();
        drag.press(win, layout.workspaces[0].id, 0, start, base_size);
        assert!(!drag.is_active());
        assert_eq!(
            drag.motion((start.0 + 2.0, start.1 + 2.0), &layout, false),
            MotionOutcome::default()
        );
        assert_eq!(
            drag.release((start.0 + 2.0, start.1 + 2.0), &layout),
            ReleaseOutcome::Click(10)
        );

        drag.press(win, layout.workspaces[0].id, 0, start, base_size);
        let outcome = drag.motion((start.0 + DRAG_THRESHOLD + 2.0, start.1), &layout, false);
        assert!(outcome.redraw && outcome.layout_dirty);
        assert!(drag.is_active());
        assert_eq!(drag.layout_info().unwrap().dragged_window_id, 10);
    }

    #[test]
    fn dropping_on_another_workspace_returns_drop_and_same_workspace_cancels() {
        let data = sample_data();
        let config = DockConfig::default();
        let mut fonts = FontSystem::new();
        let base = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, false);
        let win = &base.workspaces[0].windows[0];
        let start = (
            win.rect.x() + win.rect.width() / 2.0,
            win.rect.y() + win.rect.height() / 2.0,
        );

        let base_size = (base.rect.width(), base.rect.height());
        let mut drag = DragState::default();
        drag.press(win, Some(1), 0, start, base_size);
        drag.motion((start.0 + 20.0, start.1), &base, false);

        // Compute drag layout showing all 3 workspaces (including empty WS 2).
        let drag_layout = DockLayout::calculate_with_drag(
            &data,
            &config,
            &HashMap::new(),
            &mut fonts,
            false,
            drag.layout_info(),
        );
        assert_eq!(drag_layout.workspaces.len(), 3);
        let ws2 = &drag_layout.workspaces[1];
        assert_eq!(ws2.id, Some(2));
        let ws2_center = (
            ws2.rect.x() + ws2.rect.width() / 2.0,
            ws2.rect.y() + ws2.rect.height() / 2.0,
        );

        let outcome = drag.motion(ws2_center, &drag_layout, false);
        assert!(outcome.layout_dirty);
        assert_eq!(
            drag.layout_info().unwrap().target,
            Some(DragTarget {
                workspace_id: 2,
                index: 0,
            })
        );
        assert_eq!(
            drag.release(ws2_center, &drag_layout),
            ReleaseOutcome::Drop {
                window_id: 10,
                target_workspace: 2,
                target_index: 0,
            }
        );
        assert!(!drag.is_active());

        // Dropping back at the original (workspace, index) cancels.
        drag.press(win, Some(1), 0, start, base_size);
        drag.motion((start.0 + 20.0, start.1), &base, false);
        assert_eq!(drag.release(start, &drag_layout), ReleaseOutcome::Cancel);
    }

    #[test]
    fn reordering_within_same_workspace_targets_precise_insertion_index() {
        let mut data = sample_data();
        data.windows = (10..=12)
            .map(|id| DockWindowData {
                id,
                workspace_id: Some(1),
                app_id: None,
                title: Some(format!("Win {id}")),
                is_focused: id == 10,
                is_floating: false,
                is_urgent: false,
            })
            .collect();
        let config = DockConfig::default();
        let mut fonts = FontSystem::new();
        let base = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, true);
        let win = &base.workspaces[0].windows[0];
        let start = (
            win.rect.x() + win.rect.width() / 2.0,
            win.rect.y() + win.rect.height() / 2.0,
        );

        let mut drag = DragState::default();
        drag.press(win, Some(1), 0, start, (base.rect.width(), base.rect.height()));
        drag.motion((start.0, start.1 + 10.0), &base, false);

        let drag_layout = DockLayout::calculate_with_drag(
            &data,
            &config,
            &HashMap::new(),
            &mut fonts,
            true,
            drag.layout_info(),
        );
        // Dragged window 10 is lifted out; remaining windows in WS 1 are [11, 12].
        let ws1 = &drag_layout.workspaces[0];
        assert_eq!(ws1.windows.len(), 2);
        let after_11 = (
            ws1.windows[0].rect.x() + ws1.windows[0].rect.width() / 2.0,
            ws1.windows[0].rect.y() + ws1.windows[0].rect.height() - 2.0,
        );
        drag.motion(after_11, &drag_layout, false);
        assert_eq!(
            drag.release(after_11, &drag_layout),
            ReleaseOutcome::Drop {
                window_id: 10,
                target_workspace: 1,
                target_index: 1,
            }
        );
    }

    #[test]
    fn closing_dragged_window_cancels_active_drag() {
        let mut data = sample_data();
        let config = DockConfig::default();
        let mut fonts = FontSystem::new();
        let layout = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, false);
        let win = &layout.workspaces[0].windows[0];
        let start = (win.rect.x() + 5.0, win.rect.y() + 5.0);

        let mut drag = DragState::default();
        drag.press(
            win,
            Some(1),
            0,
            start,
            (layout.rect.width(), layout.rect.height()),
        );
        drag.motion((start.0 + 20.0, start.1), &layout, false);
        assert!(drag.is_active());

        data.windows.retain(|w| w.id != 10);
        assert!(drag.reconcile(&data.windows, &data.workspaces));
        assert!(!drag.is_active());
    }

    #[test]
    fn bottom_anchored_resize_compensates_pointer_and_ghost_coordinates() {
        let data = sample_data();
        let config = DockConfig::default();
        let mut fonts = FontSystem::new();
        let base = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, true);
        let win = &base.workspaces[0].windows[0];
        let press_pos = (
            win.rect.x() + win.rect.width() / 2.0,
            win.rect.y() + win.rect.height() / 2.0,
        );
        let base_size = (base.rect.width(), base.rect.height());

        // RIGHT | BOTTOM anchored vertical dock: surface grows upward, shifting Y by +dh.
        let mut drag = DragState::with_anchor_shift((1.0, 1.0));
        drag.press(win, Some(1), 0, press_pos, base_size);
        drag.motion((press_pos.0, press_pos.1 + 10.0), &base, false);

        let expanded = DockLayout::calculate_with_drag(
            &data,
            &config,
            &HashMap::new(),
            &mut fonts,
            true,
            drag.layout_info(),
        );
        let dh = expanded.rect.height() - base_size.1;
        assert!(dh > 0.0);

        // Even without new mouse motion, syncing layout size keeps the ghost under the cursor.
        drag.sync_layout_size((expanded.rect.width(), expanded.rect.height()));
        let active = drag.active().unwrap();
        assert!((active.pointer.1 - (press_pos.1 + 10.0 + dh)).abs() < 1e-6);
    }
}
