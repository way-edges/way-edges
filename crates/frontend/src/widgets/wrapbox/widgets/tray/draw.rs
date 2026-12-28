use std::f64::consts::PI;

use backend::tray::item::{MenuItem, MenuType, Tray};
use cairo::{Context, ImageSurface};

use config::def::widgets::wrapbox::tray::{MenuDrawConfig, TrayConfig};
use util::{
    color::cairo_set_color,
    draw::new_surface,
    text::{draw_text, TextConfig},
    Z,
};

use super::item::{MenuState, TrayState};

pub struct HeaderDrawArg<'a> {
    text_conf: TextConfig<'a>,
}
impl<'a> HeaderDrawArg<'a> {
    pub fn create_from_config(conf: &'a TrayConfig) -> Self {
        let draw_config = &conf.header_draw_config;
        let text_conf = TextConfig::new(
            conf.font_family.as_family(),
            None,
            draw_config.text_color,
            draw_config.font_pixel_height,
        );

        Self { text_conf }
    }
    pub fn draw_header(
        &self,
        tray_state: &TrayState,
        tray: &Tray,
        conf: &TrayConfig,
    ) -> ImageSurface {
        let icon_surf = tray.icon.draw_icon(
            conf.icon_size,
            conf.icon_theme.as_deref(),
            tray.icon_theme_path.as_deref(),
        );
        let p = tray_state.open_progress();
        if p <= 0.0 {
            return icon_surf;
        }

        let Some(title) = tray.display_title() else {
            return icon_surf;
        };

        let text_surf = self.draw_text(title);

        static ICON_TEXT_GAP: i32 = 4;

        let (icon_w, icon_h) = (icon_surf.width(), icon_surf.height());
        let (text_w, text_h) = (text_surf.width(), text_surf.height());
        if text_w <= 0 || text_h <= 0 {
            return icon_surf;
        }

        if p >= 1.0 {
            return combine_horizonal_center(&[icon_surf, text_surf], Some(ICON_TEXT_GAP));
        }

        let extra_w = ((ICON_TEXT_GAP + text_w) as f64 * p).round() as i32;
        let target_h = icon_h.max(text_h);
        let header_h = icon_h + ((target_h - icon_h) as f64 * p).round() as i32;
        if extra_w <= 0 && header_h == icon_h {
            return icon_surf;
        }

        let surf = new_surface((icon_w + extra_w, header_h));
        let ctx = Context::new(&surf).unwrap();
        ctx.set_source_surface(&icon_surf, Z, ((header_h - icon_h) / 2) as f64)
            .unwrap();
        ctx.paint().unwrap();

        if extra_w > 0 {
            ctx.save().unwrap();
            ctx.rectangle(icon_w as f64, Z, extra_w as f64, header_h as f64);
            ctx.clip();
            ctx.set_source_surface(
                &text_surf,
                (icon_w + ICON_TEXT_GAP) as f64,
                ((header_h - text_h) / 2) as f64,
            )
            .unwrap();
            ctx.paint_with_alpha(p).unwrap();
            ctx.restore().unwrap();
        }

        surf
    }
    fn draw_text(&self, text: &str) -> ImageSurface {
        draw_text(text, self.text_conf).to_image_surface()
    }
}

pub fn apply_presence_transition(src: &ImageSurface, progress: f64) -> ImageSurface {
    let p = progress.clamp(0.0, 1.0);
    if p >= 1.0 {
        return src.clone();
    }
    let full_w = src.width();
    let full_h = src.height();
    if full_w <= 0 || full_h <= 0 || p <= 0.0 {
        return new_surface((0, 0));
    }
    let w = (full_w as f64 * p).round() as i32;
    let h = (full_h as f64 * p).round() as i32;
    if w <= 0 || h <= 0 {
        return new_surface((0, 0));
    }
    let surf = new_surface((w, h));
    let ctx = Context::new(&surf).unwrap();
    ctx.scale(w as f64 / full_w as f64, h as f64 / full_h as f64);
    ctx.set_source_surface(src, Z, Z).unwrap();
    ctx.paint_with_alpha(p).unwrap();
    surf
}

enum MenuItemDrawResult {
    Item(ImageSurface),
    Separator(i32),
}
impl MenuItemDrawResult {
    fn get_size(&self) -> (i32, i32) {
        match self {
            MenuItemDrawResult::Item(surf) => (surf.width(), surf.height()),
            MenuItemDrawResult::Separator(height) => (0, *height),
        }
    }
}

static GAP_BETWEEN_MARKER_AND_TEXT: i32 = 5;

// TODO: ICON FOR MENU ITEM
pub struct MenuDrawArg<'a> {
    draw_config: &'a MenuDrawConfig,
    text_conf: TextConfig<'a>,
}
impl<'a> MenuDrawArg<'a> {
    pub fn create_from_config(conf: &'a TrayConfig) -> Self {
        let draw_config = &conf.menu_draw_config;
        let text_conf = TextConfig::new(
            conf.font_family.as_family(),
            None,
            draw_config.text_color,
            draw_config.font_pixel_height,
        );

        Self {
            draw_config,
            text_conf,
        }
    }

    pub fn draw_menu(
        &self,
        menu: &[MenuItem],
        menu_state: &MenuState,
        conf: &TrayConfig,
    ) -> (ImageSurface, Vec<f64>) {
        if menu.is_empty() {
            return (new_surface((0, 0)), vec![]);
        }

        // this should be in config, or?
        static MENU_ITEM_BORDER_WIDTH: i32 = 4;

        let last_menu_index = menu.len() - 1;
        let mut max_width = 0;
        let mut total_height = 0;
        let menu_draw_res: Vec<MenuItemDrawResult> = menu
            .iter()
            .enumerate()
            .map(|(index, item)| {
                // current_item
                let menu_res = self.draw_menu_item(item, conf);

                // count size
                let size = menu_res.get_size();
                max_width = max_width.max(size.0);
                total_height += size.1;

                // count in menu border
                if index != last_menu_index {
                    total_height += MENU_ITEM_BORDER_WIDTH;
                }

                menu_res
            })
            .collect();

        // context and surface
        let size = (
            max_width + MENU_ITEM_BORDER_WIDTH * 2,
            total_height + MENU_ITEM_BORDER_WIDTH * 2,
        );
        let surf = new_surface(size);
        let ctx = Context::new(&surf).unwrap();
        cairo_set_color(&ctx, self.draw_config.border_color);
        ctx.set_line_width(MENU_ITEM_BORDER_WIDTH as f64);

        // outline of the menu
        let half_line = MENU_ITEM_BORDER_WIDTH as f64 / 2.;
        ctx.rectangle(
            half_line,
            half_line,
            half_line + max_width as f64,
            half_line + total_height as f64,
        );
        ctx.stroke().unwrap();
        ctx.translate(half_line, half_line);

        // menu item draw func
        let draw_menu_border = || {
            // draw a bottom border line
            cairo_set_color(&ctx, self.draw_config.border_color);
            ctx.move_to(Z, half_line);
            ctx.rel_line_to(max_width as f64, Z);
            ctx.stroke().unwrap();

            // translate
            ctx.translate(Z, MENU_ITEM_BORDER_WIDTH as f64);
        };
        let draw_menu_img = |index: usize, img: ImageSurface| {
            let height = img.height() as f64;

            ctx.set_source_surface(&img, Z, Z).unwrap();
            ctx.paint().unwrap();

            // menu state
            let menu_item = &menu[index];
            if !menu_item.enabled {
                // not enable
                ctx.save().unwrap();
                ctx.set_source_rgba(0., 0., 0., 0.2);
                ctx.rectangle(Z, Z, max_width as f64, height);
                ctx.fill().unwrap();
                ctx.restore().unwrap();
            } else {
                let hover_opacity = menu_state.hover_opacity(menu_item.id);
                if hover_opacity > 0.0 {
                    // hover
                    ctx.save().unwrap();
                    ctx.set_source_rgba(1., 1., 1., 0.2 * hover_opacity);
                    ctx.rectangle(Z, Z, max_width as f64, height);
                    ctx.fill().unwrap();
                    ctx.restore().unwrap();
                }
            }

            if index < last_menu_index {
                ctx.translate(Z, height);
                draw_menu_border();
            }
        };
        let draw_menu_sep = |index: usize, height: i32| {
            cairo_set_color(&ctx, self.draw_config.border_color);
            ctx.rectangle(Z, Z, max_width as f64, height as f64);
            ctx.fill().unwrap();

            ctx.translate(Z, height as f64);
            if index < last_menu_index {
                draw_menu_border();
            }
        };

        // y map for layout
        let mut y_map = vec![];
        let mut y_count = 0.;
        let mut count_y_map = |index, height: i32| {
            if index == last_menu_index {
                y_count = size.1 as f64;
            } else if index == 0 {
                y_count += half_line + MENU_ITEM_BORDER_WIDTH as f64 + height as f64;
            } else {
                y_count += MENU_ITEM_BORDER_WIDTH as f64 + height as f64;
            }

            y_map.push(y_count);
        };

        // iter menu item and draw
        menu_draw_res
            .into_iter()
            .enumerate()
            .for_each(|(index, res)| match res {
                MenuItemDrawResult::Item(img) => {
                    let height = img.height();
                    draw_menu_img(index, img);
                    count_y_map(index, height);
                }
                MenuItemDrawResult::Separator(height) => {
                    draw_menu_sep(index, height);
                    count_y_map(index, height);
                }
            });

        (surf, y_map)
    }

    fn draw_menu_item(&self, item: &MenuItem, conf: &TrayConfig) -> MenuItemDrawResult {
        let mut imgs = Vec::with_capacity(4);

        // marker
        match item.menu_type {
            MenuType::Radio(state) => imgs.push(self.draw_marker_radio(state)),
            MenuType::Check(state) => imgs.push(self.draw_marker_check(state)),
            // empty marker
            MenuType::Normal => imgs.push(new_surface((
                self.draw_config.marker_size,
                self.draw_config.marker_size,
            ))),
            // do not draw anything
            MenuType::Separator => {
                return MenuItemDrawResult::Separator(self.draw_config.separator_height)
            }
        }

        // icon
        if let Some(icon) = item.icon.as_ref() {
            // NOTE: SHOULD THEME PATH BE USED?
            imgs.push(icon.draw_icon(
                conf.menu_draw_config.icon_size,
                conf.icon_theme.as_deref(),
                None,
            ));
        }

        // text
        if let Some(label) = item.label.as_ref() {
            imgs.push(self.draw_text(label))
        }

        // submenu marker
        if item.submenu.is_some() {
            imgs.push(self.draw_marker_parent());
        }

        // combined
        let combined = combine_horizonal_center(&imgs, Some(GAP_BETWEEN_MARKER_AND_TEXT));

        // margin
        let surf = new_surface((
            combined.width() + self.draw_config.margin.left + self.draw_config.margin.right,
            combined.height() + self.draw_config.margin.top + self.draw_config.margin.bottom,
        ));
        let ctx = Context::new(&surf).unwrap();
        ctx.set_source_surface(
            &combined,
            self.draw_config.margin.left as f64,
            self.draw_config.margin.top as f64,
        )
        .unwrap();
        ctx.paint().unwrap();

        MenuItemDrawResult::Item(surf)
    }
}

// supports: markers, text
impl MenuDrawArg<'_> {
    fn draw_text(&self, text: &str) -> ImageSurface {
        draw_text(text, self.text_conf).to_image_surface()
    }
    fn get_marker_surf_context(&self) -> (ImageSurface, Context) {
        let size = self.draw_config.marker_size;
        let color = self
            .draw_config
            .marker_color
            .unwrap_or(self.draw_config.text_color);

        let surf = new_surface((size, size));
        let ctx = Context::new(&surf).unwrap();
        cairo_set_color(&ctx, color);

        (surf, ctx)
    }
    fn draw_marker_radio(&self, state: bool) -> ImageSurface {
        let (surf, ctx) = self.get_marker_surf_context();

        let size = self.draw_config.marker_size;

        let center = size as f64 / 2.;
        let line_width = (size as f64 / 10.).ceil();
        let radius = center - line_width / 2.;
        ctx.set_line_width(line_width);
        ctx.arc(center, center, radius, Z, 2. * PI);
        ctx.stroke().unwrap();

        if state {
            let radius = size as f64 / 5.;
            ctx.arc(center, center, radius, Z, 2. * PI);
            ctx.fill().unwrap();
        }

        surf
    }
    fn draw_marker_check(&self, state: bool) -> ImageSurface {
        let (surf, ctx) = self.get_marker_surf_context();

        let size = self.draw_config.marker_size;

        ctx.rectangle(Z, Z, size as f64, size as f64);
        ctx.set_line_width((size as f64 / 5.).ceil());
        ctx.stroke().unwrap();

        if state {
            let inner_size = (size as f64 * 0.5).ceil();
            let start = (size as f64 - inner_size) / 2.;
            ctx.rectangle(start, start, inner_size, inner_size);
            ctx.fill().unwrap();
        }

        surf
    }
    fn draw_marker_parent(&self) -> ImageSurface {
        let (surf, ctx) = self.get_marker_surf_context();
        let size = self.draw_config.marker_size;
        ctx.move_to(Z, Z);
        ctx.line_to(size as f64, size as f64 / 2.);
        ctx.line_to(Z, size as f64);
        ctx.close_path();
        ctx.fill().unwrap();
        surf
    }
}

pub fn combine_horizonal_center(imgs: &[ImageSurface], gap: Option<i32>) -> ImageSurface {
    let last_index = imgs.len() - 1;

    let mut max_height = 0;
    let mut total_width = 0;
    imgs.iter().enumerate().for_each(|(index, img)| {
        max_height = max_height.max(img.height());
        total_width += img.width();

        // count in gap
        if index != last_index {
            if let Some(gap) = gap {
                total_width += gap;
            }
        }
    });

    let surf = new_surface((total_width, max_height));
    let ctx = Context::new(&surf).unwrap();

    imgs.iter().enumerate().for_each(|(index, img)| {
        let height = img.height();
        let y = (max_height - height) / 2;
        ctx.set_source_surface(img, Z, y as f64).unwrap();
        ctx.paint().unwrap();
        ctx.translate(img.width() as f64, Z);

        // translate for gap
        if index != last_index {
            if let Some(gap) = gap {
                ctx.translate(gap as f64, Z);
            }
        }
    });

    surf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{animation::AnimationList, mouse_state::MouseEvent};
    use backend::tray::item::IconHandle;
    use config::def::shared::Curve;
    use smithay_client_toolkit::seat::pointer::BTN_RIGHT;
    use std::sync::Arc;

    #[test]
    fn draw_header_renders_fallback_title_when_sni_title_is_empty() {
        let conf = TrayConfig {
            icon_size: 24,
            transition_duration: 0,
            animation_curve: Curve::Linear,
            ..TrayConfig::default()
        };
        let tray = Tray {
            id: "chrome_status_icon_1".into(),
            title: Some(String::new()),
            tooltip_title: Some(String::new()),
            app_name: Some("QQ".into()),
            icon: IconHandle::new(None),
            icon_theme_path: None,
            menu_path: None,
            menu: None,
        };
        let mut animations = AnimationList::new();
        let mut state = TrayState::new(Arc::new("tray".into()), &tray, &conf, &mut animations, false);
        let closed = state.draw(&tray, &conf, &mut animations);
        assert_eq!((closed.width(), closed.height()), (24, 24));

        assert!(state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        let opened = state.draw(&tray, &conf, &mut animations);
        assert!(opened.width() > closed.width());
    }
}
