use backend::tray::item::{MenuItem, RootMenu, Tray};
use cairo::{Context, ImageSurface};

use config::def::widgets::wrapbox::tray::{HeaderMenuAlign, HeaderMenuStack, TrayConfig};
use util::{binary_search_end, draw::new_surface, Z};

use crate::animation::{AnimationList, ToggleDirection};

use super::{
    draw::{HeaderDrawArg, MenuDrawArg},
    item::{MenuState, TrayState},
};

#[derive(Debug)]
pub enum HoveringItem {
    TrayIcon,
    MenuItem(i32),
}

#[derive(Default, Debug)]
struct TrayHeadLayout {
    header_size: (i32, i32),
}
impl TrayHeadLayout {
    fn draw_and_create(state: &TrayState, tray: &Tray, conf: &TrayConfig) -> (ImageSurface, Self) {
        let draw_arg = HeaderDrawArg::create_from_config(conf);

        let img = draw_arg.draw_header(state, tray, conf);
        let header_size = (img.width(), img.height());

        (img, Self { header_size })
    }
}

#[derive(Debug)]
struct MenuCol {
    height_range: Vec<f64>,
    id_vec: Vec<i32>,
}
impl MenuCol {
    fn draw_and_create_from_menu(
        menu_items: &[MenuItem],
        state: &mut MenuState,
        conf: &TrayConfig,
        menu_arg: &mut MenuDrawArg,
        animations: &mut AnimationList,
        depth: usize,
    ) -> Vec<(ImageSurface, Self)> {
        let (surf, height_range) = menu_arg.draw_menu(menu_items, state, conf);
        let id_vec: Vec<i32> = menu_items.iter().map(|item| item.id).collect();

        let mut res = vec![(
            surf,
            Self {
                height_range,
                id_vec,
            },
        )];

        if let Some(slot) = state.submenu_slots().get(depth) {
            let parent_id = slot.parent_id;
            if let Some(next_col) = menu_items
                .iter()
                .find(|item| item.id == parent_id)
                .and_then(|item| item.submenu.as_deref())
                .filter(|submenu| !submenu.is_empty())
            {
                let next_cols = Self::draw_and_create_from_menu(
                    next_col,
                    state,
                    conf,
                    menu_arg,
                    animations,
                    depth + 1,
                );
                res.extend(next_cols);
            } else {
                state.prune_missing_submenu_from(depth, animations);
            }
        }

        res
    }
    fn get_hovering(&self, pos: (f64, f64)) -> Option<i32> {
        if pos.0 < Z || pos.1 < Z {
            return None;
        }
        let row_index = binary_search_end(&self.height_range, pos.1);

        if row_index == -1 {
            None
        } else {
            self.id_vec.get(row_index as usize).copied()
        }
    }
}

#[derive(Debug)]
struct MenuLayout {
    visible_size: (i32, i32),
    content_offset: (i32, i32),
    // end pixel index of each visible col
    menu_each_col_x_end: Vec<i32>,
    // same index of `menu_each_col_x_end`
    menu_cols: Vec<MenuCol>,
}
impl MenuLayout {
    fn draw_and_create(
        root_menu: &RootMenu,
        state: &mut MenuState,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) -> Option<(ImageSurface, Self)> {
        if root_menu.submenus.is_empty() {
            state.prune_missing_submenu_from(0, animations);
            return None;
        }

        let mut menu_arg = MenuDrawArg::create_from_config(conf);

        let cols = MenuCol::draw_and_create_from_menu(
            &root_menu.submenus,
            state,
            conf,
            &mut menu_arg,
            animations,
            0,
        );

        #[allow(clippy::drop_non_drop)]
        drop(menu_arg);

        let mut cols_iter = cols.into_iter();
        let (root_img, root_col) = cols_iter.next()?;
        let mut surface_h = root_img.height() as f64;
        let mut total_width = root_img.width().max(0);

        struct ColRender {
            img: ImageSurface,
            col: MenuCol,
            vis_w: i32,
            alpha: f64,
        }

        let mut col_renders = vec![ColRender {
            vis_w: root_img.width().max(0),
            img: root_img,
            col: root_col,
            alpha: 1.0,
        }];

        let slots = state.submenu_slots_mut();
        for (depth, (img, col)) in cols_iter.enumerate() {
            let Some(slot) = slots.get_mut(depth) else {
                break;
            };
            let (p, direction) = {
                let anim = slot.animation.borrow();
                (anim.progress().clamp(0.0, 1.0), anim.direction)
            };
            let target_w = img.width() as f64;
            let target_h = img.height() as f64;
            let is_switch = direction == ToggleDirection::Forward
                && (slot.from_size.0 > 0.0 || slot.from_size.1 > 0.0);

            let (vis_w_f, anim_h) = if is_switch {
                let w = slot.from_size.0 + (target_w - slot.from_size.0) * p;
                let h = slot.from_size.1 + (target_h - slot.from_size.1) * p;
                surface_h = surface_h.max(h);
                (w, h)
            } else {
                let w = target_w * p;
                if target_h > surface_h {
                    surface_h += (target_h - surface_h) * p;
                }
                (w, target_h * p)
            };

            let vis_w = (vis_w_f.round() as i32).max(0);
            slot.last_size = (vis_w_f, anim_h);

            total_width += vis_w;
            col_renders.push(ColRender {
                img,
                col,
                vis_w,
                alpha: p,
            });
        }

        let final_h = surface_h.round().max(0.0) as i32;
        if total_width <= 0 || final_h <= 0 {
            return None;
        }

        let surf = new_surface((total_width, final_h));
        let ctx = Context::new(&surf).unwrap();

        let mut x = 0;
        let mut menu_each_col_x_end = Vec::new();
        let mut menu_cols = Vec::new();
        for ColRender {
            img,
            col,
            vis_w,
            alpha,
        } in col_renders
        {
            if vis_w > 0 {
                ctx.save().unwrap();
                ctx.rectangle(x as f64, Z, vis_w as f64, final_h as f64);
                ctx.clip();
                ctx.set_source_surface(&img, x as f64, Z).unwrap();
                if alpha >= 1.0 {
                    ctx.paint().unwrap();
                } else if alpha > 0.0 {
                    ctx.paint_with_alpha(alpha).unwrap();
                }
                ctx.restore().unwrap();

                x += vis_w;
                menu_each_col_x_end.push(x);
                menu_cols.push(col);
            }
        }

        let menu_size = (surf.width(), surf.height());
        Some((
            surf,
            Self {
                visible_size: menu_size,
                content_offset: (0, 0),
                menu_each_col_x_end,
                menu_cols,
            },
        ))
    }
    fn get_hovering(&self, pos: (f64, f64)) -> Option<i32> {
        if pos.0 < Z || pos.1 < Z {
            return None;
        }
        let col_index = binary_search_end(&self.menu_each_col_x_end, pos.0 as i32);
        if col_index == -1 {
            None
        } else {
            let col_index = col_index as usize;
            let new_pos_width = if col_index == 0 {
                pos.0
            } else {
                pos.0 - self.menu_each_col_x_end[col_index - 1] as f64
            };
            self.menu_cols[col_index].get_hovering((new_pos_width, pos.1))
        }
    }
}

static GAP_HEADER_MENU: i32 = 6;

#[derive(Default, Debug)]
pub struct TrayLayout {
    total_size: (i32, i32),
    gap_header_menu: i32,

    header_menu_stack: HeaderMenuStack,
    header_menu_align: HeaderMenuAlign,

    tray_head_layout: TrayHeadLayout,
    menu_layout: Option<MenuLayout>,
}
impl TrayLayout {
    pub fn draw_and_create(
        tray_state: &mut TrayState,
        tray: &Tray,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) -> (ImageSurface, TrayLayout) {
        let (header_img, header_layout) = TrayHeadLayout::draw_and_create(tray_state, tray, conf);

        macro_rules! done_with_only_header {
            ($tray_config:expr, $header_img:expr, $header_layout:expr) => {{
                let header_menu_stack = $tray_config.header_menu_stack.clone();
                let header_menu_align = $tray_config.header_menu_align.clone();
                let total_size = ($header_img.width(), $header_img.height());
                let content = $header_img;
                let layout = TrayLayout {
                    tray_head_layout: $header_layout,
                    menu_layout: None,
                    gap_header_menu: 0,

                    total_size,

                    header_menu_stack,
                    header_menu_align,
                };
                (content, layout)
            }};
        }

        let open_progress = tray_state.open_progress();
        if open_progress <= 0.0 {
            return done_with_only_header!(conf, header_img, header_layout);
        }

        let Some(root_menu) = tray.menu.as_ref() else {
            return done_with_only_header!(conf, header_img, header_layout);
        };

        let Some((full_menu_img, mut menu_layout)) =
            MenuLayout::draw_and_create(root_menu, &mut tray_state.menu_state, conf, animations)
        else {
            return done_with_only_header!(conf, header_img, header_layout);
        };

        let (menu_img, gap_header_menu) = if open_progress < 1.0 {
            let full_w = full_menu_img.width();
            let full_h = full_menu_img.height();
            let vis_w = (full_w as f64 * open_progress).round() as i32;
            let vis_h = (full_h as f64 * open_progress).round() as i32;
            let gap = (GAP_HEADER_MENU as f64 * open_progress).round() as i32;
            if vis_w <= 0 || vis_h <= 0 {
                return done_with_only_header!(conf, header_img, header_layout);
            }

            let offset_x = if conf.header_menu_align.is_left() {
                0
            } else {
                vis_w - full_w
            };
            let offset_y = match conf.header_menu_stack {
                HeaderMenuStack::HeaderTop => 0,
                HeaderMenuStack::MenuTop => vis_h - full_h,
            };

            let clipped = new_surface((vis_w, vis_h));
            let ctx = Context::new(&clipped).unwrap();
            ctx.set_source_surface(&full_menu_img, offset_x as f64, offset_y as f64)
                .unwrap();
            ctx.paint_with_alpha(open_progress).unwrap();

            menu_layout.visible_size = (vis_w, vis_h);
            menu_layout.content_offset = (offset_x, offset_y);
            (clipped, gap)
        } else {
            (full_menu_img, GAP_HEADER_MENU)
        };

        // combine header and menu
        let imgs = match conf.header_menu_stack {
            HeaderMenuStack::HeaderTop => [header_img, menu_img],
            HeaderMenuStack::MenuTop => [menu_img, header_img],
        };
        let combined = combine_vertcal(
            &imgs,
            Some(gap_header_menu),
            conf.header_menu_align.is_left(),
        );

        let total_size = (combined.width(), combined.height());
        let header_menu_stack = conf.header_menu_stack.clone();
        let header_menu_align = conf.header_menu_align.clone();

        let content = combined;
        let layout = TrayLayout {
            tray_head_layout: header_layout,
            menu_layout: Some(menu_layout),
            gap_header_menu,

            total_size,
            header_menu_stack,
            header_menu_align,
        };
        (content, layout)
    }

    pub fn get_hovering(&self, pos: (f64, f64)) -> Option<HoveringItem> {
        if pos.0 < Z
            || pos.0 >= self.total_size.0 as f64
            || pos.1 < Z
            || pos.1 >= self.total_size.1 as f64
        {
            return None;
        }

        let (header_w, header_h) = self.tray_head_layout.header_size;
        let header_x = if self.header_menu_align.is_left() {
            Z
        } else {
            (self.total_size.0 - header_w) as f64
        };
        let header_y = match (&self.header_menu_stack, &self.menu_layout) {
            (HeaderMenuStack::HeaderTop, _) | (_, None) => Z,
            (HeaderMenuStack::MenuTop, Some(menu_layout)) => {
                (menu_layout.visible_size.1 + self.gap_header_menu) as f64
            }
        };

        if pos.0 >= header_x
            && pos.0 < header_x + header_w as f64
            && pos.1 >= header_y
            && pos.1 < header_y + header_h as f64
        {
            return Some(HoveringItem::TrayIcon);
        }

        let menu_layout = self.menu_layout.as_ref()?;

        let menu_x = if self.header_menu_align.is_left() {
            Z
        } else {
            (self.total_size.0 - menu_layout.visible_size.0) as f64
        };
        let menu_y = match self.header_menu_stack {
            HeaderMenuStack::HeaderTop => (header_h + self.gap_header_menu) as f64,
            HeaderMenuStack::MenuTop => Z,
        };

        let local_x = pos.0 - menu_x;
        let local_y = pos.1 - menu_y;
        if local_x < Z
            || local_x >= menu_layout.visible_size.0 as f64
            || local_y < Z
            || local_y >= menu_layout.visible_size.1 as f64
        {
            return None;
        }

        let full_x = local_x - menu_layout.content_offset.0 as f64;
        let full_y = local_y - menu_layout.content_offset.1 as f64;
        menu_layout
            .get_hovering((full_x, full_y))
            .map(HoveringItem::MenuItem)
    }

    #[cfg(test)]
    pub(super) fn test_metrics(&self) -> TrayLayoutTestMetrics {
        let (visible_size, content_offset) = self
            .menu_layout
            .as_ref()
            .map(|m| (m.visible_size, m.content_offset))
            .unwrap_or(((0, 0), (0, 0)));
        TrayLayoutTestMetrics {
            total_size: self.total_size,
            header_size: self.tray_head_layout.header_size,
            visible_size,
            content_offset,
            gap_header_menu: self.gap_header_menu,
        }
    }

    #[cfg(test)]
    pub(super) fn menu_col_x_ends(&self) -> &[i32] {
        &self.menu_layout.as_ref().unwrap().menu_each_col_x_end
    }

    #[cfg(test)]
    pub(super) fn menu_col_row_y_ends(&self, col: usize) -> &[f64] {
        &self.menu_layout.as_ref().unwrap().menu_cols[col].height_range
    }
}

#[cfg(test)]
pub(super) struct TrayLayoutTestMetrics {
    pub total_size: (i32, i32),
    pub header_size: (i32, i32),
    pub visible_size: (i32, i32),
    pub content_offset: (i32, i32),
    pub gap_header_menu: i32,
}

pub fn combine_vertcal(imgs: &[ImageSurface], gap: Option<i32>, align_left: bool) -> ImageSurface {
    let last_index = imgs.len() - 1;

    let mut max_width = 0;
    let mut total_height = 0;
    imgs.iter().enumerate().for_each(|(index, img)| {
        max_width = max_width.max(img.width());
        total_height += img.height();

        // count in gap
        if index != last_index {
            if let Some(gap) = gap {
                total_height += gap;
            }
        }
    });

    let surf = new_surface((max_width, total_height));
    let ctx = Context::new(&surf).unwrap();

    imgs.iter().enumerate().for_each(|(index, img)| {
        if align_left {
            ctx.set_source_surface(img, Z, Z).unwrap();
        } else {
            ctx.set_source_surface(img, (surf.width() - img.width()) as f64, Z)
                .unwrap();
        }
        ctx.paint().unwrap();
        ctx.translate(Z, img.height() as f64);

        // translate for gap
        if index != last_index {
            if let Some(gap) = gap {
                ctx.translate(Z, gap as f64);
            }
        }
    });

    surf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mouse_state::MouseEvent;
    use backend::tray::item::{IconHandle, MenuType};
    use config::def::shared::Curve;
    use smithay_client_toolkit::seat::pointer::BTN_RIGHT;
    use std::{sync::Arc, time::Duration};

    #[test]
    fn get_hovering_tracks_header_menu_and_bounds_mid_animation_for_all_alignments() {
        let tray = Tray {
            id: String::new(),
            title: None,
            tooltip_title: None,
            app_name: None,
            icon: IconHandle::new(None),
            icon_theme_path: None,
            menu_path: None,
            menu: Some(RootMenu {
                id: 0,
                submenus: vec![
                    MenuItem {
                        id: 1,
                        enabled: true,
                        label: Some("Top Menu Entry".into()),
                        icon: None,
                        menu_type: MenuType::Normal,
                        submenu: None,
                    },
                    MenuItem {
                        id: 2,
                        enabled: true,
                        label: Some("Bottom Menu Entry".into()),
                        icon: None,
                        menu_type: MenuType::Normal,
                        submenu: None,
                    },
                ],
            }),
        };

        let combos = [
            (HeaderMenuStack::HeaderTop, HeaderMenuAlign::Left),
            (HeaderMenuStack::HeaderTop, HeaderMenuAlign::Right),
            (HeaderMenuStack::MenuTop, HeaderMenuAlign::Left),
            (HeaderMenuStack::MenuTop, HeaderMenuAlign::Right),
        ];

        for (stack, align) in combos {
            let conf = TrayConfig {
                transition_duration: 200,
                animation_curve: Curve::Linear,
                header_menu_stack: stack.clone(),
                header_menu_align: align.clone(),
                ..TrayConfig::default()
            };
            let mut animations = AnimationList::new();
            let mut state =
                TrayState::new(Arc::new("tray".into()), &tray, &conf, &mut animations, false);
            let _ = state.draw(&tray, &conf, &mut animations);
            assert!(state.on_mouse_event(
                MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
                &conf,
                &mut animations,
            ));

            // Mid-animation at 50%
            state.set_open_elapsed_for_test(Duration::from_millis(100));
            let _ = state.draw(&tray, &conf, &mut animations);
            let layout = state.layout();
            let m = layout.test_metrics();
            let total = m.total_size;
            let header = m.header_size;
            let vis = m.visible_size;
            let offset = m.content_offset;
            let gap = m.gap_header_menu;

            // Out-of-bounds always rejected
            assert!(layout.get_hovering((-1.0, 5.0)).is_none());
            assert!(layout.get_hovering((total.0 as f64, 5.0)).is_none());
            assert!(layout.get_hovering((5.0, -1.0)).is_none());
            assert!(layout.get_hovering((5.0, total.1 as f64)).is_none());

            let header_x = if align.is_left() {
                0.0
            } else {
                (total.0 - header.0) as f64
            };
            let header_y = match stack {
                HeaderMenuStack::HeaderTop => 0.0,
                HeaderMenuStack::MenuTop => (vis.1 + gap) as f64,
            };
            assert!(matches!(
                layout.get_hovering((header_x + 5.0, header_y + 5.0)),
                Some(HoveringItem::TrayIcon)
            ));

            // Empty space beside narrow header in the header band should return None
            if total.0 > header.0 + 4 {
                let empty_x = if align.is_left() {
                    total.0 as f64 - 2.0
                } else {
                    1.0
                };
                assert!(layout.get_hovering((empty_x, header_y + 5.0)).is_none());
            }

            let menu_x = if align.is_left() {
                0.0
            } else {
                (total.0 - vis.0) as f64
            };
            let menu_y = match stack {
                HeaderMenuStack::HeaderTop => (header.1 + gap) as f64,
                HeaderMenuStack::MenuTop => 0.0,
            };

            // Pick a visible point inside row 0 for HeaderTop or row 1 for MenuTop
            let row_ends = layout.menu_col_row_y_ends(0);
            let (expected_id, full_y) = match stack {
                HeaderMenuStack::HeaderTop => (1, row_ends[0] / 2.0),
                HeaderMenuStack::MenuTop => (2, (row_ends[0] + row_ends[1]) / 2.0),
            };
            let local_y = full_y + offset.1 as f64;
            let visible_x_in_menu = if align.is_left() {
                (vis.0 as f64 * 0.5).clamp(2.0, vis.0 as f64 - 2.0)
            } else {
                vis.0 as f64 * 0.5
            };
            assert!(
                local_y >= 0.0 && local_y < vis.1 as f64,
                "expected visible menu point for {stack:?}/{align:?}, local_y={local_y}, vis={vis:?}"
            );
            assert!(matches!(
                layout.get_hovering((menu_x + visible_x_in_menu, menu_y + local_y)),
                Some(HoveringItem::MenuItem(id)) if id == expected_id
            ));
        }
    }
}
