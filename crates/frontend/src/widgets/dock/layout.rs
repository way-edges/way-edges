use std::collections::HashMap;

use backend::dock::icons::IconKey;
use backend::dock::DockData;
use cairo::{ImageSurface, Rectangle};
use config::def::shared::NumMargins;
use config::def::widgets::dock::{DockConfig, ShowTitles};
use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping};

#[derive(Debug, Clone, Copy)]
pub struct MarginsF64 {
    pub left: f64,
    pub right: f64,
    pub top: f64,
    pub bottom: f64,
}

impl From<&NumMargins> for MarginsF64 {
    fn from(m: &NumMargins) -> Self {
        Self {
            left: m.left as f64,
            right: m.right as f64,
            top: m.top as f64,
            bottom: m.bottom as f64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragTarget {
    pub workspace_id: u64,
    /// 0-based insertion index among the non-dragged windows of `workspace_id`.
    pub index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragLayoutInfo {
    pub dragged_window_id: u64,
    pub target: Option<DragTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DockPlaceholder {
    pub rect: Rectangle,
    pub active: bool,
    pub opacity: f64,
}

#[derive(Debug, Clone)]
pub struct DockWindow {
    pub rect: Rectangle,
    pub icon_rect: Rectangle,
    pub title_rect: Rectangle,
    pub separator_rect: Rectangle,
    pub id: u64,
    pub title: Option<String>,
    pub is_focused: bool,
    pub is_dragged: bool,
    pub hover_opacity: f64,
    pub icon_key: IconKey,
    pub fallback_char: String,
}

impl DockWindow {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.rect.x()
            && px < (self.rect.x() + self.rect.width())
            && py >= self.rect.y()
            && py < (self.rect.y() + self.rect.height())
    }
}

#[derive(Debug, Clone)]
pub struct DockWorkspace {
    pub id: Option<u64>,
    pub rect: Rectangle,
    pub tag_rect: Rectangle,
    pub tag_text_rect: Rectangle,
    pub tag_name: Option<String>,
    pub status_rect: Rectangle,
    pub rail_rect: Rectangle,
    pub is_focused: bool,
    pub opacity: f64,
    pub separator_rect: Rectangle,
    pub windows: Vec<DockWindow>,
    pub placeholder: Option<DockPlaceholder>,
}

impl DockWorkspace {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.rect.x()
            && px < (self.rect.x() + self.rect.width())
            && py >= self.rect.y()
            && py < (self.rect.y() + self.rect.height())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FocusOutline {
    pub rect: Rectangle,
    pub marker: Option<(f64, f64)>,
    pub opacity: f64,
}

#[derive(Debug, Clone)]
pub struct DockLayout {
    pub rect: Rectangle,
    pub workspaces: Vec<DockWorkspace>,
    pub departing_workspaces: Vec<DockWorkspace>,
    pub is_vertical: bool,
    pub selection: Option<FocusOutline>,
    pub hovered_window: Option<u64>,
}

// A Dock's font settings are immutable; only the text of a slot can change.
#[derive(Debug, Hash, PartialEq, Eq)]
enum WidthSlot {
    Status,
    Workspace(u64),
    Title(u64),
}

#[derive(Debug, Default)]
pub(super) struct WidthCache(HashMap<WidthSlot, (String, f64, bool)>);

impl WidthCache {
    // Slots absent from the last layout have hidden titles. A clipped title can
    // change without moving its neighbours as long as it still fills the slot.
    pub fn titles_fit(
        &mut self,
        data: &DockData,
        config: &DockConfig,
        fonts: &mut FontSystem,
    ) -> bool {
        let cfg = &config.windows;
        for win in &data.windows {
            let Some((old, width, _)) = self.0.get_mut(&WidthSlot::Title(win.id)) else {
                continue;
            };
            let text = win.title.as_deref().unwrap_or_default();
            if old == text {
                continue;
            }
            let previous = width.min(cfg.title_width);
            *width = measure_text(
                fonts,
                text,
                cfg.font_size as f32,
                cfg.font_family.as_family(),
            )
            .0;
            text.clone_into(old);
            if previous != width.min(cfg.title_width) {
                return false;
            }
        }
        true
    }

    fn width(
        &mut self,
        slot: WidthSlot,
        fonts: &mut FontSystem,
        text: &str,
        size: f32,
        family: Family,
    ) -> f64 {
        let (old, width, used) = self.0.entry(slot).or_default();
        *used = true;
        if old != text {
            *width = measure_text(fonts, text, size, family).0;
            text.clone_into(old);
        }
        *width
    }
}

impl DockLayout {
    pub fn new() -> Self {
        DockLayout {
            rect: Rectangle::new(0.0, 0.0, 0.0, 0.0),
            workspaces: Vec::new(),
            departing_workspaces: Vec::new(),
            is_vertical: false,
            selection: None,
            hovered_window: None,
        }
    }

    #[cfg(test)]
    pub fn calculate(
        data: &DockData,
        config: &DockConfig,
        icons: &HashMap<IconKey, ImageSurface>,
        fonts: &mut FontSystem,
        vertical: bool,
    ) -> Self {
        Self::calculate_with_drag(data, config, icons, fonts, vertical, None)
    }

    #[cfg(test)]
    pub fn calculate_with_drag(
        data: &DockData,
        config: &DockConfig,
        icons: &HashMap<IconKey, ImageSurface>,
        fonts: &mut FontSystem,
        vertical: bool,
        drag: Option<DragLayoutInfo>,
    ) -> Self {
        Self::calculate_cached(
            data,
            config,
            icons,
            fonts,
            vertical,
            drag,
            &mut WidthCache::default(),
        )
    }

    pub(super) fn calculate_cached(
        dock_data: &DockData,
        config: &DockConfig,
        icon_surface_cache: &HashMap<IconKey, ImageSurface>,
        font_system: &mut FontSystem,
        is_vertical: bool,
        drag: Option<DragLayoutInfo>,
        widths: &mut WidthCache,
    ) -> Self {
        let dock_border = config.border_width;
        let dm: MarginsF64 = (&config.margins).into();
        let wb = config.workspaces.border_width;
        let wm: MarginsF64 = (&config.workspaces.margins).into();
        let win_border = config.windows.border_width;
        let win_m: MarginsF64 = (&config.windows.margins).into();
        let icon_size = config.windows.icon_size;
        let icons_enabled = config.windows.show_titles != ShowTitles::Only && icon_size > 0.0;
        let has_title = |window: &backend::dock::DockWindowData| {
            config.windows.title_width > 0.0
                && match config.windows.show_titles {
                    ShowTitles::Always | ShowTitles::Only => true,
                    ShowTitles::Focused => window.is_focused,
                    ShowTitles::Never => false,
                }
        };
        let icon_key = |window: &backend::dock::DockWindowData| IconKey {
            app_id: window.app_id.clone().unwrap_or_default(),
            theme: config.windows.icon_theme.clone(),
            size: icon_size as u32,
            fallback: config.windows.icon_fallback.clone(),
        };
        let icon_dimensions = |window: &backend::dock::DockWindowData| {
            if !icons_enabled {
                return (0.0, 0.0);
            }
            icon_surface_cache
                .get(&icon_key(window))
                .map(|surface| (surface.width() as f64, surface.height() as f64))
                .unwrap_or((icon_size, icon_size))
        };
        let title_gap = win_m.left.max(8.0);
        let title_widths: HashMap<_, _> = dock_data
            .windows
            .iter()
            .filter(|window| has_title(window))
            .map(|window| {
                let width = widths.width(
                    WidthSlot::Title(window.id),
                    font_system,
                    window.title.as_deref().unwrap_or(""),
                    config.windows.font_size as f32,
                    config.windows.font_family.as_family(),
                );
                (window.id, width.min(config.windows.title_width))
            })
            .collect();
        let window_width = |window: &backend::dock::DockWindowData| {
            let icon_width = icon_dimensions(window).0;
            let title_width = title_widths.get(&window.id).copied().unwrap_or(0.0);
            (win_border * 2.0
                + win_m.left
                + win_m.right
                + icon_width
                + title_width
                + if icon_width > 0.0 && title_width > 0.0 {
                    title_gap
                } else {
                    0.0
                })
            .ceil()
        };
        let text_height = if dock_data.windows.iter().any(has_title) {
            config.windows.font_size as f64 * config.windows.line_height
        } else {
            0.0
        };
        let row_height =
            (icon_size.max(text_height) + win_border * 2.0 + win_m.top + win_m.bottom).ceil();
        let header_font = config.workspaces.font_size as f32;
        let status_font = (config.workspaces.font_size as f64 * 0.75)
            .round()
            .max(10.0) as f32;
        let status_width = widths.width(
            WidthSlot::Status,
            font_system,
            "FOCUS",
            status_font,
            config.workspaces.font_family.as_family(),
        );
        let empty_slot_width = (win_border * 2.0
            + win_m.left
            + win_m.right
            + if icons_enabled {
                icon_size
            } else {
                row_height.max(48.0)
            })
        .ceil();
        let raw_groups: Vec<(Option<u64>, Vec<&backend::dock::DockWindowData>)> =
            if let Some(drag_info) = drag {
                if !dock_data.workspaces.is_empty() {
                    let mut by_ws: HashMap<Option<u64>, Vec<&backend::dock::DockWindowData>> =
                        HashMap::new();
                    for window in &dock_data.windows {
                        if window.id == drag_info.dragged_window_id {
                            continue;
                        }
                        by_ws.entry(window.workspace_id).or_default().push(window);
                    }
                    let mut sorted_ws: Vec<_> = dock_data.workspaces.values().collect();
                    sorted_ws.sort_by_key(|ws| (ws.idx, ws.id));
                    let mut result = Vec::with_capacity(sorted_ws.len());
                    for ws in sorted_ws {
                        let wins = by_ws.remove(&Some(ws.id)).unwrap_or_default();
                        result.push((Some(ws.id), wins));
                    }
                    for window in &dock_data.windows {
                        if let Some(wins) = by_ws.remove(&window.workspace_id) {
                            result.push((window.workspace_id, wins));
                        }
                    }
                    result
                } else {
                    dock_data
                        .windows
                        .chunk_by(|a, b| a.workspace_id == b.workspace_id)
                        .map(|windows| {
                            let ws_id = windows[0].workspace_id;
                            let kept = windows
                                .iter()
                                .filter(|w| w.id != drag_info.dragged_window_id)
                                .collect();
                            (ws_id, kept)
                        })
                        .collect()
                }
            } else {
                dock_data
                    .windows
                    .chunk_by(|a, b| a.workspace_id == b.workspace_id)
                    .map(|windows| (windows[0].workspace_id, windows.iter().collect()))
                    .collect()
            };
        let groups: Vec<_> = raw_groups
            .into_iter()
            .map(|(ws_id, windows)| {
                let workspace = ws_id.and_then(|id| dock_data.workspaces.get(&id));
                let label = workspace
                    .map(workspace_label)
                    .filter(|_| config.workspaces.show_titles);
                let focused = windows.iter().any(|win| win.is_focused)
                    || workspace.is_some_and(|workspace| workspace.is_focused);
                let label_width = label
                    .as_deref()
                    .zip(workspace)
                    .map(|(label, ws)| {
                        widths.width(
                            WidthSlot::Workspace(ws.id),
                            font_system,
                            label,
                            header_font,
                            config.workspaces.font_family.as_family(),
                        )
                    })
                    .unwrap_or(0.0);
                let header_width = label_width
                    + if focused && label.is_some() {
                        status_width + 16.0
                    } else {
                        0.0
                    };
                (ws_id, windows, label, focused, header_width)
            })
            .collect();
        widths.0.retain(|_, (_, _, used)| std::mem::take(used));
        let header_height = if groups.iter().any(|(_, _, label, _, _)| label.is_some()) {
            header_font as f64 + 18.0 + config.workspaces.rail_width.max(0.0)
        } else {
            0.0
        };
        let dragged_window_width = drag
            .and_then(|d| dock_data.windows.iter().find(|w| w.id == d.dragged_window_id))
            .map(window_width)
            .unwrap_or(0.0);
        let active_placeholder_width = dragged_window_width.max(empty_slot_width);
        let inner_cross = if is_vertical {
            groups
                .iter()
                .map(|(_, windows, _, _, header_width)| {
                    windows
                        .iter()
                        .copied()
                        .map(window_width)
                        .fold(header_width.max(empty_slot_width), f64::max)
                })
                .fold(row_height.max(dragged_window_width), f64::max)
        } else {
            header_height + row_height
        };
        let cross_size = inner_cross
            + wb * 2.0
            + if is_vertical {
                wm.left + wm.right
            } else {
                wm.top + wm.bottom
            };
        let mut main = dock_border + if is_vertical { dm.top } else { dm.left };
        let mut workspaces = Vec::new();
        for (index, (ws_id, windows, label, focused, header_width)) in groups.into_iter().enumerate()
        {
            let active_insert_index = drag
                .and_then(|d| d.target)
                .filter(|t| Some(t.workspace_id) == ws_id)
                .map(|t| t.index.min(windows.len()));
            let is_empty_drop_slot =
                drag.is_some() && windows.is_empty() && active_insert_index.is_none();
            let has_placeholder = active_insert_index.is_some() || is_empty_drop_slot;
            let slot_count = windows.len() + usize::from(has_placeholder);
            let window_extent = if is_vertical {
                row_height * slot_count as f64
            } else {
                windows.iter().copied().map(window_width).sum::<f64>()
                    + if active_insert_index.is_some() {
                        active_placeholder_width
                    } else if is_empty_drop_slot {
                        empty_slot_width
                    } else {
                        0.0
                    }
            };
            let window_extent =
                window_extent + config.windows.gap * slot_count.saturating_sub(1) as f64;
            let inner_width = if is_vertical {
                inner_cross
            } else {
                window_extent.max(header_width)
            };
            let group_width = if is_vertical {
                cross_size
            } else {
                inner_width + wb * 2.0 + wm.left + wm.right
            };
            let group_height = if is_vertical {
                header_height + window_extent + wb * 2.0 + wm.top + wm.bottom
            } else {
                cross_size
            };
            let group_x = if is_vertical {
                dock_border + dm.left
            } else {
                main
            };
            let group_y = if is_vertical {
                main
            } else {
                dock_border + dm.top
            };
            let rect = Rectangle::new(group_x, group_y, group_width.ceil(), group_height.ceil());
            let inner_x = group_x + wb + wm.left;
            let inner_y = group_y + wb + wm.top;
            let tag_rect = if label.is_some() {
                Rectangle::new(
                    inner_x,
                    inner_y,
                    header_width - if focused { status_width + 16.0 } else { 0.0 },
                    header_font as f64,
                )
            } else {
                Rectangle::new(0.0, 0.0, 0.0, 0.0)
            };
            let status_rect = if label.is_some() && focused {
                Rectangle::new(
                    inner_x + inner_width - status_width,
                    inner_y + (header_font as f64 - status_font as f64) / 2.0,
                    status_width,
                    status_font as f64,
                )
            } else {
                Rectangle::new(0.0, 0.0, 0.0, 0.0)
            };
            let rail_rect = if label.is_some() {
                Rectangle::new(
                    inner_x,
                    inner_y + header_font as f64 + 7.0,
                    inner_width,
                    config.workspaces.rail_width.max(0.0),
                )
            } else {
                Rectangle::new(0.0, 0.0, 0.0, 0.0)
            };
            let mut cursor = 0.0;
            let mut slot_index = 0usize;
            let mut laid_out_windows = Vec::new();
            let mut placeholder = None;
            let place_active_placeholder = |cursor: &mut f64, slot_index: &mut usize| {
                let px = inner_x + if is_vertical { 0.0 } else { *cursor };
                let py = inner_y + header_height + if is_vertical { *cursor } else { 0.0 };
                let pw = if is_vertical || windows.is_empty() {
                    inner_width
                } else {
                    active_placeholder_width
                };
                *cursor += if is_vertical { row_height } else { pw };
                *cursor += config.windows.gap;
                *slot_index += 1;
                DockPlaceholder {
                    rect: Rectangle::new(px, py, pw, row_height),
                    active: true,
                    opacity: 1.0,
                }
            };
            for (win_index, window) in windows.iter().copied().enumerate() {
                if active_insert_index == Some(win_index) {
                    placeholder = Some(place_active_placeholder(&mut cursor, &mut slot_index));
                }
                let x = inner_x + if is_vertical { 0.0 } else { cursor };
                let y = inner_y + header_height + if is_vertical { cursor } else { 0.0 };
                let width = if is_vertical {
                    inner_width
                } else {
                    window_width(window)
                };
                let leading = if slot_index > 0 {
                    config.windows.gap.max(0.0) / 2.0
                } else {
                    0.0
                };
                let trailing = if slot_index + 1 < slot_count {
                    config.windows.gap.max(0.0) / 2.0
                } else {
                    0.0
                };
                // Adjacent cells meet at the midpoint of the space between their contents.
                let win_rect = if is_vertical {
                    Rectangle::new(x, y - leading, width, row_height + leading + trailing)
                } else {
                    Rectangle::new(x - leading, y, width + leading + trailing, row_height)
                };
                let (icon_width, icon_height) = icon_dimensions(window);
                let icon_rect = Rectangle::new(
                    x + win_border + win_m.left,
                    y + (row_height - icon_height) / 2.0,
                    icon_width,
                    icon_height,
                );
                let title_rect = if has_title(window) {
                    let title_x =
                        icon_rect.x() + icon_width + if icon_width > 0.0 { title_gap } else { 0.0 };
                    Rectangle::new(
                        title_x,
                        y + win_border + win_m.top,
                        title_widths[&window.id]
                            .min(x + width - win_border - win_m.right - title_x),
                        row_height - win_border * 2.0 - win_m.top - win_m.bottom,
                    )
                } else {
                    Rectangle::new(0.0, 0.0, 0.0, 0.0)
                };
                let separator = config.windows.separator_width;
                let separator_margin = config.windows.separator_margin;
                let separator_rect =
                    if slot_index > 0 && separator > 0.0 && separator < config.windows.gap {
                        if is_vertical {
                            Rectangle::new(
                                x + separator_margin,
                                y - (separator + config.windows.gap) / 2.0,
                                (width - separator_margin * 2.0).max(0.0),
                                separator,
                            )
                        } else {
                            Rectangle::new(
                                x - (separator + config.windows.gap) / 2.0,
                                y + separator_margin,
                                separator,
                                (row_height - separator_margin * 2.0).max(0.0),
                            )
                        }
                    } else {
                        Rectangle::new(0.0, 0.0, 0.0, 0.0)
                    };
                let key = icon_key(window);
                laid_out_windows.push(DockWindow {
                    rect: win_rect,
                    icon_rect,
                    title_rect,
                    separator_rect,
                    id: window.id,
                    title: window.title.clone(),
                    is_focused: window.is_focused,
                    is_dragged: false,
                    hover_opacity: 0.0,
                    icon_key: key,
                    fallback_char: config
                        .windows
                        .icon_fallback
                        .as_deref()
                        .filter(|s| s.chars().count() == 1)
                        .unwrap_or("")
                        .to_string(),
                });
                cursor += if is_vertical { row_height } else { width };
                cursor += config.windows.gap;
                slot_index += 1;
            }
            if active_insert_index == Some(windows.len()) {
                placeholder = Some(place_active_placeholder(&mut cursor, &mut slot_index));
            } else if is_empty_drop_slot {
                let rect = Rectangle::new(inner_x, inner_y + header_height, inner_width, row_height);
                placeholder = Some(DockPlaceholder {
                    rect,
                    active: false,
                    opacity: 1.0,
                });
            }
            let separator = config.workspaces.separator_width;
            let separator_margin = config.workspaces.separator_margin;
            let separator_rect =
                if index > 0 && separator > 0.0 && separator < config.workspaces.gap {
                    if is_vertical {
                        Rectangle::new(
                            group_x + separator_margin,
                            group_y - (separator + config.workspaces.gap) / 2.0,
                            (group_width - separator_margin * 2.0).max(0.0),
                            separator,
                        )
                    } else {
                        Rectangle::new(
                            group_x - (separator + config.workspaces.gap) / 2.0,
                            group_y + separator_margin,
                            separator,
                            (group_height - separator_margin * 2.0).max(0.0),
                        )
                    }
                } else {
                    Rectangle::new(0.0, 0.0, 0.0, 0.0)
                };
            workspaces.push(DockWorkspace {
                id: ws_id,
                rect,
                tag_rect,
                tag_text_rect: tag_rect,
                tag_name: label,
                status_rect,
                rail_rect,
                is_focused: focused,
                opacity: 1.0,
                separator_rect,
                windows: laid_out_windows,
                placeholder,
            });
            main += if is_vertical {
                group_height
            } else {
                group_width
            };
            main += config.workspaces.gap;
        }
        if !workspaces.is_empty() {
            main -= config.workspaces.gap;
        }
        main += dock_border + if is_vertical { dm.bottom } else { dm.right };
        let cross = cross_size
            + dock_border * 2.0
            + if is_vertical {
                dm.left + dm.right
            } else {
                dm.top + dm.bottom
            };
        let selection = workspaces.iter().find_map(|workspace| {
            workspace
                .windows
                .iter()
                .find(|window| window.is_focused)
                .map(|window| {
                    let marker = if is_vertical {
                        Some((
                            (window.rect.x() - 6.0).max(workspace.rect.x() + 4.0),
                            window.rect.y() + window.rect.height() / 2.0,
                        ))
                    } else if workspace.rail_rect.width() > 0.0
                        && workspace.rail_rect.height() > 0.0
                    {
                        Some((
                            if window.icon_rect.width() > 0.0 {
                                window.icon_rect.x() + window.icon_rect.width() / 2.0
                            } else {
                                window.rect.x() + window.rect.width() / 2.0
                            },
                            workspace.rail_rect.y() + workspace.rail_rect.height() / 2.0,
                        ))
                    } else {
                        None
                    };
                    FocusOutline {
                        rect: window.rect,
                        marker,
                        opacity: if window.is_dragged { 0.3 } else { 1.0 },
                    }
                })
        });
        Self {
            rect: Rectangle::new(
                0.0,
                0.0,
                if is_vertical {
                    cross.ceil()
                } else {
                    main.ceil()
                },
                if is_vertical {
                    main.ceil()
                } else {
                    cross.ceil()
                },
            ),
            workspaces,
            departing_workspaces: Vec::new(),
            is_vertical,
            selection,
            hovered_window: None,
        }
    }

    pub fn update_titles(&mut self, data: &DockData) {
        let titles: HashMap<u64, &Option<String>> =
            data.windows.iter().map(|w| (w.id, &w.title)).collect();
        for win in self
            .workspaces
            .iter_mut()
            .flat_map(|ws| &mut ws.windows)
        {
            if let Some(&next_title) = titles.get(&win.id) {
                if &win.title != next_title {
                    win.title.clone_from(next_title);
                }
            }
        }
    }

    pub fn same_geometry(&self, other: &Self) -> bool {
        self.rect == other.rect
            && self.selection == other.selection
            && self.is_vertical == other.is_vertical
            && self.departing_workspaces.is_empty()
            && other.departing_workspaces.is_empty()
            && self.workspaces.len() == other.workspaces.len()
            && self.workspaces.iter().zip(&other.workspaces).all(|(a, b)| {
                a.id == b.id
                    && a.rect == b.rect
                    && a.tag_rect == b.tag_rect
                    && a.tag_text_rect == b.tag_text_rect
                    && a.status_rect == b.status_rect
                    && a.rail_rect == b.rail_rect
                    && a.separator_rect == b.separator_rect
                    && a.placeholder == b.placeholder
                    && a.windows.len() == b.windows.len()
                    && a.windows.iter().zip(&b.windows).all(|(a, b)| {
                        a.id == b.id
                            && a.is_dragged == b.is_dragged
                            && a.rect == b.rect
                            && a.icon_rect == b.icon_rect
                            && a.title_rect == b.title_rect
                            && a.separator_rect == b.separator_rect
                    })
            })
    }

    #[cfg(test)]
    fn interpolate(from: &Self, to: &Self, progress: f64) -> Self {
        let mut frame = to.clone();
        if progress < 1.0 {
            Transition::new(from.clone(), to.clone()).sample(&mut frame, progress);
        }
        frame
    }

    pub fn update_hover(&mut self, position: Option<(f64, f64)>) -> bool {
        let hovered =
            position.and_then(|(x, y)| self.find_clicked_item(x, y).map(|window| window.id));
        let changed = self.hovered_window != hovered;
        self.hovered_window = hovered;
        for window in self
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.windows)
        {
            window.hover_opacity = if hovered == Some(window.id) { 1.0 } else { 0.0 };
        }
        changed
    }

    pub fn find_clicked_item(&self, x: f64, y: f64) -> Option<&DockWindow> {
        self.find_clicked_item_with_workspace(x, y)
            .map(|(_, _, win)| win)
    }

    pub fn find_clicked_item_with_workspace(
        &self,
        x: f64,
        y: f64,
    ) -> Option<(Option<u64>, usize, &DockWindow)> {
        self.workspaces
            .iter()
            .find(|ws| ws.contains(x, y))
            .and_then(|ws| {
                ws.windows
                    .iter()
                    .enumerate()
                    .find(|(_, win)| win.contains(x, y))
                    .map(|(index, win)| (ws.id, index, win))
            })
    }

    pub fn find_drop_target(&self, x: f64, y: f64) -> Option<DragTarget> {
        let workspace_id = self.find_drop_workspace(x, y)?;
        let ws = self
            .workspaces
            .iter()
            .find(|ws| ws.id == Some(workspace_id))?;
        let pointer_main = if self.is_vertical { y } else { x };
        let index = ws
            .windows
            .iter()
            .filter(|win| {
                let mid = if self.is_vertical {
                    win.rect.y() + win.rect.height() / 2.0
                } else {
                    win.rect.x() + win.rect.width() / 2.0
                };
                mid < pointer_main
            })
            .count();
        Some(DragTarget {
            workspace_id,
            index,
        })
    }

    pub fn find_drop_workspace(&self, x: f64, y: f64) -> Option<u64> {
        if let Some(ws) = self.workspaces.iter().find(|ws| ws.contains(x, y)) {
            return ws.id;
        }
        let inside_dock = x >= self.rect.x()
            && x <= self.rect.x() + self.rect.width()
            && y >= self.rect.y()
            && y <= self.rect.y() + self.rect.height();
        if !inside_dock {
            return None;
        }
        let pointer_main = if self.is_vertical { y } else { x };
        self.workspaces
            .iter()
            .filter_map(|ws| {
                let id = ws.id?;
                let (start, end) = if self.is_vertical {
                    (ws.rect.y(), ws.rect.y() + ws.rect.height())
                } else {
                    (ws.rect.x(), ws.rect.x() + ws.rect.width())
                };
                let dist = if pointer_main < start {
                    start - pointer_main
                } else if pointer_main > end {
                    pointer_main - end
                } else {
                    0.0
                };
                Some((id, dist))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
    }

    pub fn workspace_main_center(&self, workspace_id: u64) -> Option<f64> {
        self.workspaces
            .iter()
            .find(|ws| ws.id == Some(workspace_id))
            .map(|ws| {
                if self.is_vertical {
                    ws.rect.y() + ws.rect.height() / 2.0
                } else {
                    ws.rect.x() + ws.rect.width() / 2.0
                }
            })
    }
}

fn collapse_rect_to_anchor(child: Rectangle, anchor: Rectangle, is_vertical: bool) -> Rectangle {
    if is_vertical {
        Rectangle::new(child.x(), anchor.y(), child.width(), 0.0)
    } else {
        Rectangle::new(anchor.x(), child.y(), 0.0, child.height())
    }
}

fn collapse_workspace_edge(rect: Rectangle, is_vertical: bool, at_end: bool) -> Rectangle {
    if is_vertical {
        let y = if at_end {
            rect.y() + rect.height()
        } else {
            rect.y()
        };
        Rectangle::new(rect.x(), y, rect.width(), 0.0)
    } else {
        let x = if at_end {
            rect.x() + rect.width()
        } else {
            rect.x()
        };
        Rectangle::new(x, rect.y(), 0.0, rect.height())
    }
}

fn collapse_separator(rect: Rectangle, is_vertical: bool) -> Rectangle {
    if is_vertical {
        Rectangle::new(rect.x() + rect.width() / 2.0, rect.y(), 0.0, rect.height())
    } else {
        Rectangle::new(rect.x(), rect.y() + rect.height() / 2.0, rect.width(), 0.0)
    }
}

fn interpolate_separator(
    previous: Rectangle,
    target: Rectangle,
    is_vertical: bool,
    progress: f64,
) -> Rectangle {
    let had_prev = previous.width() > 0.0 && previous.height() > 0.0;
    let has_target = target.width() > 0.0 && target.height() > 0.0;
    match (had_prev, has_target) {
        (true, true) => interpolate_rect(previous, target, progress),
        (false, true) => {
            interpolate_rect(collapse_separator(target, is_vertical), target, progress)
        }
        (true, false) => {
            interpolate_rect(previous, collapse_separator(previous, is_vertical), progress)
        }
        (false, false) => Rectangle::new(0.0, 0.0, 0.0, 0.0),
    }
}

fn interpolate_placeholder(
    previous: Option<DockPlaceholder>,
    target: Option<DockPlaceholder>,
    is_vertical: bool,
    progress: f64,
) -> Option<DockPlaceholder> {
    match (previous, target) {
        (Some(old), Some(new)) => Some(DockPlaceholder {
            rect: interpolate_rect(old.rect, new.rect, progress),
            active: new.active,
            opacity: interpolate_value(old.opacity, new.opacity, progress),
        }),
        (None, Some(new)) => {
            let start = collapse_workspace_edge(new.rect, is_vertical, false);
            Some(DockPlaceholder {
                rect: interpolate_rect(start, new.rect, progress),
                active: new.active,
                opacity: new.opacity * progress,
            })
        }
        (Some(old), None) => {
            let end = collapse_workspace_edge(old.rect, is_vertical, false);
            Some(DockPlaceholder {
                rect: interpolate_rect(old.rect, end, progress),
                active: old.active,
                opacity: old.opacity * (1.0 - progress),
            })
        }
        (None, None) => None,
    }
}

#[derive(Debug)]
pub(super) struct Transition {
    source_rect: Rectangle,
    source_selection: Option<FocusOutline>,
    workspaces: HashMap<Option<u64>, DockWorkspace>,
    appearing_anchors: HashMap<Option<u64>, Rectangle>,
    departing_workspaces: Vec<(DockWorkspace, Rectangle)>,
    windows: HashMap<u64, DockWindow>,
    pub target: DockLayout,
}

impl Transition {
    pub fn new(from: DockLayout, target: DockLayout) -> Self {
        let is_vertical = target.is_vertical;
        let mut windows = HashMap::new();
        let target_rects: HashMap<Option<u64>, Rectangle> = target
            .workspaces
            .iter()
            .map(|ws| (ws.id, ws.rect))
            .collect();

        // Preserve order of `from.workspaces` so departing workspaces can find their neighbor anchor.
        let from_order: Vec<(Option<u64>, Rectangle)> = from
            .workspaces
            .iter()
            .map(|ws| (ws.id, ws.rect))
            .collect();

        let mut workspaces: HashMap<Option<u64>, DockWorkspace> = HashMap::new();
        let mut departing_workspaces = Vec::new();
        for (idx, mut ws) in from.workspaces.into_iter().enumerate() {
            windows.extend(
                std::mem::take(&mut ws.windows)
                    .into_iter()
                    .map(|win| (win.id, win)),
            );
            if target_rects.contains_key(&ws.id) {
                workspaces.insert(ws.id, ws);
            } else {
                // Find the closest surviving neighbor to collapse toward.
                let anchor = from_order[..idx]
                    .iter()
                    .rev()
                    .find_map(|(id, _)| target_rects.get(id).copied())
                    .map(|r| collapse_workspace_edge(r, is_vertical, true))
                    .or_else(|| {
                        from_order[idx + 1..]
                            .iter()
                            .find_map(|(id, _)| target_rects.get(id).copied())
                            .map(|r| collapse_workspace_edge(r, is_vertical, false))
                    })
                    .unwrap_or_else(|| collapse_workspace_edge(ws.rect, is_vertical, false));
                departing_workspaces.push((ws, anchor));
            }
        }
        // If a previously departing workspace is re-appearing mid-flight, resume from it seamlessly.
        for ws in from.departing_workspaces {
            if target_rects.contains_key(&ws.id) {
                workspaces.entry(ws.id).or_insert(ws);
            }
        }

        let mut appearing_anchors = HashMap::new();
        for (idx, ws) in target.workspaces.iter().enumerate() {
            if workspaces.contains_key(&ws.id) {
                continue;
            }
            let anchor = target.workspaces[..idx]
                .iter()
                .rev()
                .find_map(|prev| workspaces.get(&prev.id))
                .map(|prev| collapse_workspace_edge(prev.rect, is_vertical, true))
                .or_else(|| {
                    target.workspaces[idx + 1..]
                        .iter()
                        .find_map(|next| workspaces.get(&next.id))
                        .map(|next| collapse_workspace_edge(next.rect, is_vertical, false))
                })
                .unwrap_or_else(|| collapse_workspace_edge(ws.rect, is_vertical, false));
            appearing_anchors.insert(ws.id, anchor);
        }

        Self {
            source_rect: from.rect,
            source_selection: from.selection,
            workspaces,
            appearing_anchors,
            departing_workspaces,
            windows,
            target,
        }
    }

    // The frame starts as a copy of the target. Only geometry changes during animation.
    pub fn sample(&self, layout: &mut DockLayout, progress: f64) {
        let progress = progress.clamp(0.0, 1.0);
        let is_vertical = self.target.is_vertical;
        layout.rect = interpolate_rect(self.source_rect, self.target.rect, progress);
        for (workspace, target) in layout.workspaces.iter_mut().zip(&self.target.workspaces) {
            if let Some(previous) = self.workspaces.get(&workspace.id) {
                workspace.status_rect = target.status_rect;
                workspace.rect = interpolate_rect(previous.rect, target.rect, progress);
                workspace.tag_rect = interpolate_rect(previous.tag_rect, target.tag_rect, progress);
                workspace.tag_text_rect =
                    interpolate_rect(previous.tag_text_rect, target.tag_text_rect, progress);
                workspace.rail_rect =
                    interpolate_rect(previous.rail_rect, target.rail_rect, progress);
                workspace.opacity = interpolate_value(previous.opacity, target.opacity, progress);
                workspace.placeholder = interpolate_placeholder(
                    previous.placeholder,
                    target.placeholder,
                    is_vertical,
                    progress,
                );
                if workspace.status_rect.width() > 0.0
                    && workspace.rail_rect.width()
                        < workspace.tag_text_rect.width() + workspace.status_rect.width() + 16.0
                {
                    workspace.status_rect = Rectangle::new(0.0, 0.0, 0.0, 0.0);
                }
                if workspace.status_rect.width() > 0.0 {
                    workspace.status_rect.set_x(
                        workspace.rail_rect.x() + workspace.rail_rect.width()
                            - workspace.status_rect.width(),
                    );
                    workspace.status_rect.set_y(
                        workspace.tag_rect.y()
                            + (workspace.tag_rect.height() - workspace.status_rect.height()) / 2.0,
                    );
                }
                workspace.separator_rect = interpolate_separator(
                    previous.separator_rect,
                    target.separator_rect,
                    is_vertical,
                    progress,
                );
            } else if let Some(&anchor) = self.appearing_anchors.get(&workspace.id) {
                workspace.rect = interpolate_rect(anchor, target.rect, progress);
                workspace.tag_rect = interpolate_rect(
                    collapse_rect_to_anchor(target.tag_rect, anchor, is_vertical),
                    target.tag_rect,
                    progress,
                );
                workspace.tag_text_rect = interpolate_rect(
                    collapse_rect_to_anchor(target.tag_text_rect, anchor, is_vertical),
                    target.tag_text_rect,
                    progress,
                );
                workspace.rail_rect = interpolate_rect(
                    collapse_rect_to_anchor(target.rail_rect, anchor, is_vertical),
                    target.rail_rect,
                    progress,
                );
                workspace.status_rect = if target.status_rect.width() > 0.0 {
                    interpolate_rect(
                        collapse_rect_to_anchor(target.status_rect, anchor, is_vertical),
                        target.status_rect,
                        progress,
                    )
                } else {
                    Rectangle::new(0.0, 0.0, 0.0, 0.0)
                };
                workspace.separator_rect = if target.separator_rect.width() > 0.0 {
                    interpolate_rect(
                        collapse_rect_to_anchor(target.separator_rect, anchor, is_vertical),
                        target.separator_rect,
                        progress,
                    )
                } else {
                    Rectangle::new(0.0, 0.0, 0.0, 0.0)
                };
                workspace.opacity = target.opacity * progress;
                workspace.placeholder = target.placeholder.map(|ph| DockPlaceholder {
                    rect: interpolate_rect(
                        collapse_rect_to_anchor(ph.rect, anchor, is_vertical),
                        ph.rect,
                        progress,
                    ),
                    active: ph.active,
                    opacity: ph.opacity * progress,
                });
            }
            for (window, target) in workspace.windows.iter_mut().zip(&target.windows) {
                if let Some(previous) = self.windows.get(&window.id) {
                    let target_icon = target.icon_rect;
                    let target_title = target.title_rect;
                    window.rect = interpolate_rect(previous.rect, target.rect, progress);
                    window.icon_rect =
                        interpolate_rect(previous.icon_rect, target.icon_rect, progress);
                    window.title_rect = if target_title.width() <= 0.0 {
                        Rectangle::new(0.0, 0.0, 0.0, 0.0)
                    } else if previous.title_rect.width() <= 0.0 {
                        Rectangle::new(
                            window.icon_rect.x() + window.icon_rect.width() + target_title.x()
                                - target_icon.x()
                                - target_icon.width(),
                            window.icon_rect.y() + target_title.y() - target_icon.y(),
                            target_title.width() * progress,
                            target_title.height(),
                        )
                    } else {
                        interpolate_rect(previous.title_rect, target_title, progress)
                    };
                    window.separator_rect = interpolate_separator(
                        previous.separator_rect,
                        target.separator_rect,
                        is_vertical,
                        progress,
                    );
                }
            }
        }
        layout.departing_workspaces.clear();
        for (source, dest) in &self.departing_workspaces {
            let mut ws = source.clone();
            ws.rect = interpolate_rect(source.rect, *dest, progress);
            ws.tag_rect = interpolate_rect(
                source.tag_rect,
                collapse_rect_to_anchor(source.tag_rect, *dest, is_vertical),
                progress,
            );
            ws.tag_text_rect = interpolate_rect(
                source.tag_text_rect,
                collapse_rect_to_anchor(source.tag_text_rect, *dest, is_vertical),
                progress,
            );
            ws.rail_rect = interpolate_rect(
                source.rail_rect,
                collapse_rect_to_anchor(source.rail_rect, *dest, is_vertical),
                progress,
            );
            ws.status_rect = Rectangle::new(0.0, 0.0, 0.0, 0.0);
            ws.separator_rect = if source.separator_rect.width() > 0.0 {
                interpolate_rect(
                    source.separator_rect,
                    collapse_rect_to_anchor(source.separator_rect, *dest, is_vertical),
                    progress,
                )
            } else {
                Rectangle::new(0.0, 0.0, 0.0, 0.0)
            };
            ws.opacity = source.opacity * (1.0 - progress);
            ws.placeholder = source.placeholder.map(|ph| DockPlaceholder {
                rect: interpolate_rect(
                    ph.rect,
                    collapse_rect_to_anchor(ph.rect, *dest, is_vertical),
                    progress,
                ),
                active: ph.active,
                opacity: ph.opacity * (1.0 - progress),
            });
            layout.departing_workspaces.push(ws);
        }
        layout.selection = match (self.source_selection, self.target.selection) {
            (Some(old), Some(new)) => Some(FocusOutline {
                rect: interpolate_rect(old.rect, new.rect, progress),
                marker: match (old.marker, new.marker) {
                    (Some(a), Some(b)) => Some((
                        interpolate_value(a.0, b.0, progress),
                        interpolate_value(a.1, b.1, progress),
                    )),
                    (_, target) => target,
                },
                opacity: interpolate_value(old.opacity, new.opacity, progress),
            }),
            (Some(mut old), None) => {
                old.opacity *= 1.0 - progress;
                Some(old)
            }
            (None, Some(mut new)) => {
                new.opacity *= progress;
                Some(new)
            }
            (None, None) => None,
        };
    }
}

fn interpolate_value(from: f64, to: f64, progress: f64) -> f64 {
    from + (to - from) * progress
}

fn interpolate_rect(from: Rectangle, to: Rectangle, progress: f64) -> Rectangle {
    Rectangle::new(
        interpolate_value(from.x(), to.x(), progress),
        interpolate_value(from.y(), to.y(), progress),
        interpolate_value(from.width(), to.width(), progress),
        interpolate_value(from.height(), to.height(), progress),
    )
}

fn workspace_label(workspace: &backend::dock::DockWorkspaceData) -> String {
    match workspace.name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => format!(
            "WS {:02} / {}",
            workspace.idx,
            name.split_whitespace().collect::<Vec<_>>().join(" ")
        ),
        None => format!("WS {:02}", workspace.idx),
    }
}

pub fn measure_text(
    font_system: &mut FontSystem,
    text: &str,
    font_size: f32,
    font_family: Family,
) -> (f64, f64) {
    let metrics = Metrics::new(font_size, font_size);
    let mut buffer = Buffer::new(font_system, metrics);

    let attrs = Attrs::new().family(font_family);
    buffer.set_text(font_system, text, &attrs, Shaping::Advanced);
    buffer.shape_until_scroll(font_system, false);

    let width = buffer
        .layout_runs()
        .map(|run| run.line_w)
        .max_by(|a, b| a.partial_cmp(b).unwrap())
        .unwrap_or(0.0);

    let height = buffer.layout_runs().count() as f32 * font_size;

    ((width as f64).ceil(), (height as f64).ceil())
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::dock::{DockWindowData, DockWorkspaceData};

    #[test]
    fn empty_dock_keeps_its_margins_in_both_orientations() {
        let config = DockConfig::default();
        let mut fonts = FontSystem::new();
        let icons = HashMap::new();
        for vertical in [false, true] {
            let layout =
                DockLayout::calculate(&DockData::default(), &config, &icons, &mut fonts, vertical);
            let main_axis = if vertical {
                layout.rect.height()
            } else {
                layout.rect.width()
            };
            assert_eq!(
                main_axis,
                (config.margins.left + config.margins.right) as f64
            );
            assert!(layout.rect.width() > 0.0 && layout.rect.height() > 0.0);
            assert!(layout.find_clicked_item(0.0, 0.0).is_none());
        }
    }

    #[test]
    fn hit_testing_preserves_full_window_and_workspace_ids() {
        let mut config = DockConfig::default();
        config.workspaces.show_titles = true;
        config.windows.icon_fallback = Some("?".into());
        let workspace_id = u64::MAX - 1;
        let data = DockData {
            windows: vec![DockWindowData {
                id: u64::MAX,
                workspace_id: Some(workspace_id),
                app_id: None,
                title: Some("A window".into()),
                is_focused: true,
                is_floating: false,
                is_urgent: false,
            }],
            workspaces: [(
                workspace_id,
                DockWorkspaceData {
                    id: workspace_id,
                    idx: 1,
                    name: Some("Workspace".into()),
                    output: Some("A".into()),
                    is_active: true,
                    is_focused: true,
                },
            )]
            .into(),
        };
        let mut fonts = FontSystem::new();
        for vertical in [false, true] {
            let layout =
                DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
            assert_eq!(
                layout.workspaces[0].tag_name.as_deref(),
                Some("WS 01 / Workspace")
            );
            let workspace = &layout.workspaces[0];
            let (text_width, text_height) = measure_text(
                &mut fonts,
                workspace.tag_name.as_deref().unwrap(),
                config.workspaces.font_size as f32,
                config.workspaces.font_family.as_family(),
            );
            assert!(workspace.tag_text_rect.width() >= text_width);
            assert!(workspace.tag_text_rect.height() >= text_height);
            assert!(workspace.tag_rect.x() >= workspace.rect.x());
            assert!(
                workspace.tag_rect.x() + workspace.tag_rect.width()
                    <= workspace.rect.x() + workspace.rect.width()
            );
            let win = &workspace.windows[0];
            assert!(workspace.tag_rect.y() + workspace.tag_rect.height() < win.rect.y());
            let clicked = layout
                .find_clicked_item(
                    win.rect.x() + win.rect.width() / 2.0,
                    win.rect.y() + win.rect.height() / 2.0,
                )
                .unwrap();
            assert_eq!(clicked.id, u64::MAX);
            assert_eq!(clicked.fallback_char, "?");

            let surface = ImageSurface::create(
                cairo::Format::ARgb32,
                layout.rect.width() as i32,
                layout.rect.height() as i32,
            )
            .unwrap();
            crate::widgets::dock::draw::paint(
                &surface,
                &layout,
                None,
                &config,
                &HashMap::new(),
                &mut fonts,
                &mut cosmic_text::SwashCache::new(),
                &mut Default::default(),
                &mut Default::default(),
            );
            surface.status().unwrap();
        }
    }

    #[test]
    fn focus_switches_between_distinct_workspace_groups() {
        let mut config = DockConfig::default();
        config.workspaces.show_titles = true;
        let mut data = DockData {
            workspaces: [(1, "code"), (2, "browser")]
                .into_iter()
                .map(|(id, name)| {
                    (
                        id,
                        DockWorkspaceData {
                            id,
                            idx: id,
                            name: Some(name.into()),
                            output: Some("A".into()),
                            is_active: false,
                            is_focused: false,
                        },
                    )
                })
                .collect(),
            windows: [(10, 1), (11, 1), (20, 2)]
                .into_iter()
                .map(|(id, workspace)| DockWindowData {
                    id,
                    workspace_id: Some(workspace),
                    app_id: None,
                    title: Some("Window".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                })
                .collect(),
        };
        let mut fonts = FontSystem::new();
        for vertical in [false, true] {
            for (focus, workspace_id) in [(11, 1), (20, 2)] {
                for window in &mut data.windows {
                    window.is_focused = window.id == focus;
                }
                for workspace in data.workspaces.values_mut() {
                    workspace.is_focused = workspace.id == workspace_id;
                }
                let layout =
                    DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
                assert_eq!(
                    layout.workspaces.iter().filter(|ws| ws.is_focused).count(),
                    1
                );
                let selected_group = layout.workspaces.iter().find(|ws| ws.is_focused).unwrap();
                assert!(selected_group.status_rect.width() > 0.0);
                assert!(
                    selected_group.tag_text_rect.x() + selected_group.tag_text_rect.width()
                        < selected_group.status_rect.x()
                );
                for workspace in &layout.workspaces {
                    for window in &workspace.windows {
                        assert!(window.rect.y() > workspace.rail_rect.y());
                        assert!(
                            window.rect.x() + window.rect.width()
                                <= workspace.rect.x() + workspace.rect.width()
                        );
                        assert!(
                            window.rect.y() + window.rect.height()
                                <= workspace.rect.y() + workspace.rect.height()
                        );
                        assert_eq!(
                            layout
                                .find_clicked_item(
                                    window.rect.x() + window.rect.width() / 2.0,
                                    window.rect.y() + window.rect.height() / 2.0
                                )
                                .unwrap()
                                .id,
                            window.id
                        );
                    }
                }
                let selected = selected_group
                    .windows
                    .iter()
                    .find(|win| win.is_focused)
                    .unwrap();
                assert_eq!(selected.id, focus);
                assert!(selected.title_rect.width() > 0.0);
                assert!(layout
                    .workspaces
                    .iter()
                    .flat_map(|ws| &ws.windows)
                    .filter(|win| !win.is_focused)
                    .all(|win| win.title_rect.width() == 0.0));
                let first = &layout.workspaces[0].rect;
                let second = &layout.workspaces[1].rect;
                if vertical {
                    assert!(first.y() + first.height() < second.y());
                } else {
                    assert!(first.x() + first.width() < second.x());
                }
            }
        }
    }

    #[test]
    fn selection_resizes_and_retargets_from_the_displayed_frame() {
        let mut config = DockConfig::default();
        config.workspaces.show_titles = true;
        let mut data = DockData {
            workspaces: [(
                1,
                DockWorkspaceData {
                    id: 1,
                    idx: 1,
                    name: Some("code".into()),
                    output: Some("A".into()),
                    is_active: true,
                    is_focused: true,
                },
            )]
            .into(),
            windows: [(10, "A long terminal window title"), (11, "Music")]
                .into_iter()
                .map(|(id, title)| DockWindowData {
                    id,
                    workspace_id: Some(1),
                    app_id: None,
                    title: Some(title.into()),
                    is_focused: id == 10,
                    is_floating: false,
                    is_urgent: false,
                })
                .collect(),
        };
        let mut other_workspace = data.workspaces[&1].clone();
        other_workspace.id = 2;
        other_workspace.idx = 2;
        other_workspace.name = Some("music".into());
        other_workspace.is_focused = false;
        data.workspaces.insert(2, other_workspace);
        data.windows[1].workspace_id = Some(2);
        let mut fonts = FontSystem::new();
        for vertical in [false, true] {
            data.windows[0].is_focused = true;
            data.windows[1].is_focused = false;
            data.workspaces.get_mut(&1).unwrap().is_focused = true;
            data.workspaces.get_mut(&2).unwrap().is_focused = false;
            let from = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
            data.windows[0].is_focused = false;
            data.windows[1].is_focused = true;
            data.workspaces.get_mut(&1).unwrap().is_focused = false;
            data.workspaces.get_mut(&2).unwrap().is_focused = true;
            let to = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
            if !vertical {
                assert!(from.selection.unwrap().rect.width() > to.selection.unwrap().rect.width());
            }
            let mut halfway = to.clone();
            let transition = Transition::new(from.clone(), to.clone());
            transition.sample(&mut halfway, 0.1);
            transition.sample(&mut halfway, 0.5);
            assert!(halfway.same_geometry(&DockLayout::interpolate(&from, &to, 0.5)));
            let rect = halfway.selection.unwrap().rect;
            let start = from.selection.unwrap().rect;
            let end = to.selection.unwrap().rect;
            assert_eq!(rect.x(), (start.x() + end.x()) / 2.0);
            assert_eq!(rect.y(), (start.y() + end.y()) / 2.0);
            assert_eq!(rect.width(), (start.width() + end.width()) / 2.0);
            for workspace in &halfway.workspaces {
                if workspace.status_rect.width() > 0.0 {
                    assert!(
                        workspace.tag_text_rect.x() + workspace.tag_text_rect.width()
                            < workspace.status_rect.x()
                    );
                }
            }
            for window in halfway
                .workspaces
                .iter()
                .flat_map(|workspace| &workspace.windows)
            {
                if window.is_focused {
                    assert!(window.title_rect.x() >= window.rect.x());
                    assert!(window.title_rect.y() >= window.rect.y());
                    assert!(
                        window.title_rect.x() + window.title_rect.width()
                            <= window.rect.x() + window.rect.width() + 0.001
                    );
                }
                assert_eq!(
                    halfway
                        .find_clicked_item(
                            window.rect.x() + window.rect.width() / 2.0,
                            window.rect.y() + window.rect.height() / 2.0
                        )
                        .unwrap()
                        .id,
                    window.id
                );
            }
            assert!(DockLayout::interpolate(&from, &to, 1.0).same_geometry(&to));
            let retargeted = DockLayout::interpolate(&halfway, &from, 0.0);
            assert_eq!(retargeted.selection, halfway.selection);
            assert_eq!(retargeted.rect, halfway.rect);
            data.windows
                .iter_mut()
                .for_each(|window| window.is_focused = false);
            let unfocused =
                DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
            assert_eq!(
                DockLayout::interpolate(&to, &unfocused, 0.5)
                    .selection
                    .unwrap()
                    .opacity,
                0.5
            );
            assert!(DockLayout::interpolate(&to, &unfocused, 1.0)
                .selection
                .is_none());
        }
    }
    #[test]
    fn adjacent_window_cells_have_no_click_dead_zones_and_hover_tracks_the_cell() {
        let mut config = DockConfig::default();
        config.workspaces.show_titles = true;
        let mut data = DockData {
            workspaces: [(
                1,
                DockWorkspaceData {
                    id: 1,
                    idx: 1,
                    name: Some("code".into()),
                    output: Some("A".into()),
                    is_active: true,
                    is_focused: true,
                },
            )]
            .into(),
            windows: (1..=3)
                .map(|id| DockWindowData {
                    id,
                    workspace_id: Some(1),
                    app_id: None,
                    title: Some(format!("Window {id}")),
                    is_focused: id == 1,
                    is_floating: false,
                    is_urgent: false,
                })
                .collect(),
        };
        let mut fonts = FontSystem::new();
        for vertical in [false, true] {
            for gap in [0.0, 14.0] {
                config.windows.gap = gap;
                let mut layout =
                    DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
                let windows = &layout.workspaces[0].windows;
                for pair in windows.windows(2) {
                    let a = pair[0].rect;
                    let b = pair[1].rect;
                    let (end, start) = if vertical {
                        (a.y() + a.height(), b.y())
                    } else {
                        (a.x() + a.width(), b.x())
                    };
                    assert!((end - start).abs() < 0.0001);
                    for (offset, expected) in
                        [(-0.1, pair[0].id), (0.0, pair[1].id), (0.1, pair[1].id)]
                    {
                        let (x, y) = if vertical {
                            (a.x() + a.width() / 2.0, start + offset)
                        } else {
                            (start + offset, a.y() + a.height() / 2.0)
                        };
                        assert_eq!(layout.find_clicked_item(x, y).unwrap().id, expected);
                    }
                }
                let first = windows[0].rect;
                let last = windows[2].rect;
                let start = if vertical { first.y() } else { first.x() } as i32;
                let end = if vertical {
                    last.y() + last.height()
                } else {
                    last.x() + last.width()
                } as i32;
                for position in start..end {
                    let point = if vertical {
                        (first.x() + first.width() / 2.0, position as f64)
                    } else {
                        (position as f64, first.y() + first.height() / 2.0)
                    };
                    let id = layout.find_clicked_item(point.0, point.1).unwrap().id;
                    layout.update_hover(Some(point));
                    assert_eq!(layout.hovered_window, Some(id));
                }
                assert!(!layout.update_hover(Some((
                    last.x() + last.width() / 2.0,
                    last.y() + last.height() / 2.0
                ))));
                assert!(layout.update_hover(None));
                assert!(layout.hovered_window.is_none());
                data.windows[0].is_focused = false;
                data.windows[2].is_focused = true;
                let target =
                    DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
                let mut moving = DockLayout::interpolate(&layout, &target, 0.5);
                let point = (
                    first.x() + first.width() / 2.0,
                    first.y() + first.height() / 2.0,
                );
                let expected = moving
                    .find_clicked_item(point.0, point.1)
                    .map(|window| window.id);
                moving.update_hover(Some(point));
                assert_eq!(moving.hovered_window, expected);
                data.windows[0].is_focused = true;
                data.windows[2].is_focused = false;
            }
        }
    }

    #[test]
    fn drag_reveals_empty_workspaces_with_placeholders_and_animates_transitions() {
        let mut config = DockConfig::default();
        config.workspaces.show_titles = true;
        let data = DockData {
            workspaces: [
                (10, 1, Some("code")),
                (20, 2, None),
                (30, 3, Some("web")),
                (40, 4, None),
            ]
            .into_iter()
            .map(|(id, idx, name)| {
                (
                    id,
                    DockWorkspaceData {
                        id,
                        idx,
                        name: name.map(Into::into),
                        output: Some("A".into()),
                        is_active: id == 10,
                        is_focused: id == 10,
                    },
                )
            })
            .collect(),
            windows: vec![
                DockWindowData {
                    id: 1,
                    workspace_id: Some(10),
                    app_id: None,
                    title: Some("Editor".into()),
                    is_focused: true,
                    is_floating: false,
                    is_urgent: false,
                },
                DockWindowData {
                    id: 2,
                    workspace_id: Some(30),
                    app_id: None,
                    title: Some("Browser".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                },
            ],
        };
        let mut fonts = FontSystem::new();
        for vertical in [false, true] {
            // Normal mode hides empty workspaces (20 and 40).
            let idle = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
            assert_eq!(
                idle.workspaces.iter().map(|ws| ws.id).collect::<Vec<_>>(),
                vec![Some(10), Some(30)]
            );

            // Drag mode reveals all 4 workspaces in idx order, with active placeholder on target 20.
            let dragging_empty = DockLayout::calculate_with_drag(
                &data,
                &config,
                &HashMap::new(),
                &mut fonts,
                vertical,
                Some(DragLayoutInfo {
                    dragged_window_id: 1,
                    target: Some(DragTarget {
                        workspace_id: 20,
                        index: 0,
                    }),
                }),
            );
            assert_eq!(
                dragging_empty
                    .workspaces
                    .iter()
                    .map(|ws| ws.id)
                    .collect::<Vec<_>>(),
                vec![Some(10), Some(20), Some(30), Some(40)]
            );
            // Dragged window 1 is lifted out of workspace 10; empty target 20 is active, 40 is inactive.
            assert!(dragging_empty.workspaces[0].windows.is_empty());
            let ws20 = &dragging_empty.workspaces[1];
            let ws40 = &dragging_empty.workspaces[3];
            assert!(ws20.placeholder.unwrap().active);
            assert!(!ws40.placeholder.unwrap().active);

            // Transition from idle -> drag animates appearing workspaces (opacity 0 -> 1, growing rect).
            let appear_mid = DockLayout::interpolate(&idle, &dragging_empty, 0.5);
            assert!((appear_mid.workspaces[1].opacity - 0.5).abs() < 1e-6);
            assert!(
                if vertical {
                    appear_mid.workspaces[1].rect.height() < ws20.rect.height()
                } else {
                    appear_mid.workspaces[1].rect.width() < ws20.rect.width()
                }
            );

            // Hovering non-empty workspace 30 at index 0 inserts an active placeholder before its window.
            let dragging_non_empty = DockLayout::calculate_with_drag(
                &data,
                &config,
                &HashMap::new(),
                &mut fonts,
                vertical,
                Some(DragLayoutInfo {
                    dragged_window_id: 1,
                    target: Some(DragTarget {
                        workspace_id: 30,
                        index: 0,
                    }),
                }),
            );
            let ws30 = &dragging_non_empty.workspaces[2];
            let ph30 = ws30.placeholder.unwrap();
            assert!(ph30.active);
            assert!(if vertical {
                ph30.rect.y() < ws30.windows[0].rect.y()
            } else {
                ph30.rect.x() < ws30.windows[0].rect.x()
            });
            assert!(!dragging_non_empty.workspaces[1].placeholder.unwrap().active);

            // Transition from drag -> idle keeps departing empty workspaces fading out until completion.
            let depart_mid = DockLayout::interpolate(&dragging_non_empty, &idle, 0.5);
            assert_eq!(depart_mid.departing_workspaces.len(), 2);
            assert!(depart_mid
                .departing_workspaces
                .iter()
                .all(|ws| (ws.opacity - 0.5).abs() < 1e-6));
            let depart_end = DockLayout::interpolate(&dragging_non_empty, &idle, 1.0);
            assert!(depart_end.departing_workspaces.is_empty());
        }
    }

    #[test]
    fn dragging_focused_window_preserves_vertical_dock_width() {
        let mut config = DockConfig::default();
        config.windows.show_titles = ShowTitles::Focused;
        config.windows.title_width = 240.0;
        let data = DockData {
            workspaces: std::collections::BTreeMap::from([(
                10,
                DockWorkspaceData {
                    id: 10,
                    idx: 1,
                    name: Some("chat".into()),
                    output: None,
                    is_focused: true,
                    is_active: true,
                },
            )]),
            windows: vec![
                DockWindowData {
                    id: 1,
                    workspace_id: Some(10),
                    app_id: None,
                    title: Some("A very long focused window title for dock width".into()),
                    is_focused: true,
                    is_floating: false,
                    is_urgent: false,
                },
                DockWindowData {
                    id: 2,
                    workspace_id: Some(10),
                    app_id: None,
                    title: Some("Other".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                },
            ],
        };
        let mut fonts = FontSystem::new();
        let idle = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, true);
        let dragging = DockLayout::calculate_with_drag(
            &data,
            &config,
            &HashMap::new(),
            &mut fonts,
            true,
            Some(DragLayoutInfo {
                dragged_window_id: 1,
                target: Some(DragTarget {
                    workspace_id: 10,
                    index: 0,
                }),
            }),
        );
        assert_eq!(dragging.rect.width(), idle.rect.width());
    }

    #[test]
    fn rapid_focus_retarget_keeps_title_anchored_to_its_window() {
        let mut config = DockConfig::default();
        config.workspaces.show_titles = true;
        config.windows.show_titles = ShowTitles::Focused;
        let mut data = DockData {
            workspaces: [(1, "code"), (2, "browser"), (3, "chat")]
                .into_iter()
                .map(|(id, name)| {
                    (
                        id,
                        DockWorkspaceData {
                            id,
                            idx: id,
                            name: Some(name.into()),
                            output: Some("A".into()),
                            is_active: id == 3,
                            is_focused: id == 3,
                        },
                    )
                })
                .collect(),
            windows: vec![
                DockWindowData {
                    id: 1,
                    workspace_id: Some(1),
                    app_id: None,
                    title: Some("Editor".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                },
                DockWindowData {
                    id: 2,
                    workspace_id: Some(2),
                    app_id: None,
                    title: Some("Browser".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                },
                DockWindowData {
                    id: 3,
                    workspace_id: Some(3),
                    app_id: None,
                    title: Some("QQ".into()),
                    is_focused: true,
                    is_floating: false,
                    is_urgent: false,
                },
                DockWindowData {
                    id: 4,
                    workspace_id: Some(3),
                    app_id: None,
                    title: Some("DingTalk".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                },
            ],
        };
        let mut fonts = FontSystem::new();
        for vertical in [false, true] {
            data.windows[2].is_focused = true;
            data.windows[3].is_focused = false;
            let on_qq = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
            let target_qq = &on_qq.workspaces[2].windows[0];

            data.windows[2].is_focused = false;
            data.windows[3].is_focused = true;
            let on_dt = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);

            // Mid-flight away from QQ: unfocused title must not drift toward (0, 0).
            let mid_away = DockLayout::interpolate(&on_qq, &on_dt, 0.8);
            assert_eq!(mid_away.workspaces[2].windows[0].title_rect.width(), 0.0);

            // Rapidly switching back to QQ mid-flight must keep QQ's title anchored inside QQ's row.
            for progress in [0.0, 0.25, 0.5, 0.75] {
                let returning = DockLayout::interpolate(&mid_away, &on_qq, progress);
                let qq = &returning.workspaces[2].windows[0];
                assert!(qq.title_rect.x() >= qq.icon_rect.x() + qq.icon_rect.width());
                assert!(qq.title_rect.y() >= qq.rect.y());
                assert!(
                    qq.title_rect.y() + qq.title_rect.height()
                        <= qq.rect.y() + qq.rect.height() + 0.001
                );
                assert!(
                    qq.title_rect.x() + qq.title_rect.width()
                        <= qq.rect.x() + qq.rect.width() + 0.001
                );
                assert_eq!(qq.title_rect.height(), target_qq.title_rect.height());
            }
        }
    }

    #[test]
    fn appearing_and_disappearing_separators_stay_anchored_in_place() {
        let mut config = DockConfig::default();
        config.windows.gap = 12.0;
        config.windows.separator_width = 2.0;
        let data_two = DockData {
            workspaces: [(
                1,
                DockWorkspaceData {
                    id: 1,
                    idx: 1,
                    name: Some("code".into()),
                    output: Some("A".into()),
                    is_active: true,
                    is_focused: true,
                },
            )]
            .into(),
            windows: vec![
                DockWindowData {
                    id: 1,
                    workspace_id: Some(1),
                    app_id: None,
                    title: Some("One".into()),
                    is_focused: true,
                    is_floating: false,
                    is_urgent: false,
                },
                DockWindowData {
                    id: 2,
                    workspace_id: Some(1),
                    app_id: None,
                    title: Some("Two".into()),
                    is_focused: false,
                    is_floating: false,
                    is_urgent: false,
                },
            ],
        };
        let mut data_one = data_two.clone();
        data_one.windows.remove(0);
        data_one.windows[0].is_focused = true;

        let mut fonts = FontSystem::new();
        for vertical in [false, true] {
            let one =
                DockLayout::calculate(&data_one, &config, &HashMap::new(), &mut fonts, vertical);
            let two =
                DockLayout::calculate(&data_two, &config, &HashMap::new(), &mut fonts, vertical);
            let target_sep = two.workspaces[0].windows[1].separator_rect;
            assert!(target_sep.width() > 0.0 && target_sep.height() > 0.0);

            // Appearing separator (slot 0 -> slot 1) expands in place instead of flying from (0, 0).
            let appear = DockLayout::interpolate(&one, &two, 0.5);
            let sep = appear.workspaces[0].windows[1].separator_rect;
            if vertical {
                assert_eq!(sep.y(), target_sep.y());
                assert!(sep.x() >= target_sep.x());
                assert!(sep.x() + sep.width() <= target_sep.x() + target_sep.width() + 0.001);
            } else {
                assert_eq!(sep.x(), target_sep.x());
                assert!(sep.y() >= target_sep.y());
                assert!(sep.y() + sep.height() <= target_sep.y() + target_sep.height() + 0.001);
            }

            // Disappearing separator (slot 1 -> slot 0) collapses in place instead of flying to (0, 0).
            let disappear = DockLayout::interpolate(&two, &one, 0.5);
            let sep = disappear.workspaces[0].windows[0].separator_rect;
            if vertical {
                assert_eq!(sep.y(), target_sep.y());
                assert!(sep.x() >= target_sep.x());
            } else {
                assert_eq!(sep.x(), target_sep.x());
                assert!(sep.y() >= target_sep.y());
            }
        }
    }
}
