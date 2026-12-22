use std::collections::{HashMap, VecDeque};

use backend::dock::icons::IconKey;
use cairo::{Context, ImageSurface, Rectangle, SurfaceType};
use config::def::widgets::dock::{DockConfig, ShowTitles};
use cosmic_text::{CacheKey, Color, FontSystem, SwashCache};
use util::color::cairo_set_color;

use super::drag::ActiveDrag;
use super::layout::{DockLayout, DockPlaceholder};

fn scale_alpha(color: Color, factor: f64) -> Color {
    Color::rgba(
        color.r(),
        color.g(),
        color.b(),
        (color.a() as f64 * factor.clamp(0.0, 1.0)).round() as u8,
    )
}

fn rounded_rect_path(cr: &Context, x: f64, y: f64, w: f64, h: f64, radius: f64) {
    let r = radius.clamp(0.0, (w / 2.0).min(h / 2.0).max(0.0));
    let degrees = std::f64::consts::PI / 180.0;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -90.0 * degrees, 0.0 * degrees);
    cr.arc(x + w - r, y + h - r, r, 0.0 * degrees, 90.0 * degrees);
    cr.arc(x + r, y + h - r, r, 90.0 * degrees, 180.0 * degrees);
    cr.arc(x + r, y + r, r, 180.0 * degrees, 270.0 * degrees);
    cr.close_path();
}

fn draw_rounded_rect(
    cr: &Context,
    rect: &Rectangle,
    radius: f64,
    border_width: f64,
    border_color: Color,
    bg_color: Color,
) {
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width(), rect.height());
    if w <= 0.0 || h <= 0.0 {
        return;
    }

    rounded_rect_path(cr, x, y, w, h, radius);
    cairo_set_color(cr, bg_color);
    cr.fill().unwrap();

    if border_width > 0.0 && w > border_width && h > border_width {
        let half_border = border_width / 2.0;
        rounded_rect_path(
            cr,
            x + half_border,
            y + half_border,
            w - border_width,
            h - border_width,
            (radius - half_border).max(0.0),
        );
        cr.set_line_width(border_width);
        cairo_set_color(cr, border_color);
        cr.stroke().unwrap();
    } else {
        cr.new_path();
    }
}

fn draw_dashed_placeholder(
    cr: &Context,
    placeholder: DockPlaceholder,
    workspace_opacity: f64,
    config: &DockConfig,
) {
    let opacity = (placeholder.opacity * workspace_opacity).clamp(0.0, 1.0);
    if opacity <= 0.001 {
        return;
    }
    let inset = 2.0;
    let x = placeholder.rect.x() + inset;
    let y = placeholder.rect.y() + inset;
    let w = placeholder.rect.width() - inset * 2.0;
    let h = placeholder.rect.height() - inset * 2.0;
    if w <= 4.0 || h <= 4.0 {
        return;
    }

    let radius = config.windows.border_radius.max(config.border_radius.min(6.0));
    let (base_color, fill_alpha, stroke_alpha, line_width, dash): (
        Color,
        u8,
        u8,
        f64,
        &[f64],
    ) = if placeholder.active {
        (config.workspaces.active_fg_color, 30, 220, 2.0, &[6.0, 4.0])
    } else {
        (config.workspaces.fg_color, 12, 115, 1.5, &[5.0, 5.0])
    };
    let bg_color = Color::rgba(
        base_color.r(),
        base_color.g(),
        base_color.b(),
        (fill_alpha as f64 * opacity).round() as u8,
    );
    let border_color = Color::rgba(
        base_color.r(),
        base_color.g(),
        base_color.b(),
        (stroke_alpha as f64 * opacity).round() as u8,
    );

    rounded_rect_path(cr, x, y, w, h, radius);
    cairo_set_color(cr, bg_color);
    cr.fill().unwrap();

    let half = line_width / 2.0;
    rounded_rect_path(
        cr,
        x + half,
        y + half,
        (w - line_width).max(0.0),
        (h - line_width).max(0.0),
        (radius - half).max(0.0),
    );
    cr.set_line_width(line_width);
    cr.set_dash(dash, 0.0);
    cairo_set_color(cr, border_color);
    cr.stroke().unwrap();
    cr.set_dash(&[], 0.0);
}

#[derive(Clone, Copy)]
enum TextOverflow {
    Clip,
    Ellipsis,
}

// Each slot has fixed typography for the lifetime of this Dock config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TextSlot {
    Workspace(Option<u64>),
    Status,
    Icon(u64),
    Title(u64),
    DragIcon,
    DragTitle,
}

#[derive(Debug)]
struct CachedText {
    text: String,
    width: f64,
    height: f64,
    buffer: cosmic_text::Buffer,
    used: bool,
}

#[derive(Debug, Default)]
pub(super) struct TextCache(HashMap<TextSlot, CachedText>);

#[derive(Debug)]
struct Glyph {
    mask: ImageSurface,
    left: i32,
    top: i32,
}

// Keep only the Cairo mask, not a second copy of every bitmap in Swash.
#[derive(Debug, Default)]
pub(super) struct GlyphCache {
    entries: HashMap<CacheKey, Option<Glyph>>,
    order: VecDeque<CacheKey>,
}

impl GlyphCache {
    const LIMIT: usize = 2048;

    fn get(
        &mut self,
        fonts: &mut FontSystem,
        swash: &mut SwashCache,
        key: CacheKey,
    ) -> Option<&Glyph> {
        if self.entries.len() == Self::LIMIT && !self.entries.contains_key(&key) {
            self.entries.remove(&self.order.pop_front().unwrap());
        }
        self.entries
            .entry(key)
            .or_insert_with(|| {
                self.order.push_back(key);
                let image = swash.get_image_uncached(fonts, key)?;
                if image.data.is_empty() || image.content != cosmic_text::SwashContent::Mask {
                    return None;
                }
                let p = image.placement;
                let width = p.width as usize;
                let mut mask =
                    ImageSurface::create(cairo::Format::A8, p.width as i32, p.height as i32)
                        .ok()?;
                let stride = mask.stride() as usize;
                for (dst, src) in mask
                    .data()
                    .ok()?
                    .chunks_exact_mut(stride)
                    .zip(image.data.chunks_exact(width))
                {
                    dst[..width].copy_from_slice(src);
                }
                Some(Glyph {
                    mask,
                    left: p.left,
                    top: p.top,
                })
            })
            .as_ref()
    }
}

fn paint_text(
    cache: &mut TextCache,
    slot: TextSlot,
    cr: &Context,
    text: &str,
    rect: &Rectangle,
    color: Color,
    font_size: i32,
    line_height: f64,
    font_family: &cosmic_text::Family,
    wrap: bool,
    align_center: bool,
    overflow: TextOverflow,
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    glyph_cache: &mut GlyphCache,
) -> () {
    let (x, y, w_limit, h_limit) = (rect.x(), rect.y(), rect.width(), rect.height());

    if text.is_empty() || w_limit <= 0.0 {
        return;
    }

    cr.save().unwrap();
    cr.rectangle(x, y, w_limit, h_limit);
    cr.clip();

    let font_height = font_size as f64 * line_height;
    let width = if wrap || matches!(overflow, TextOverflow::Ellipsis) {
        w_limit
    } else {
        0.0
    };
    let mut shape = || {
        let mut buffer = cosmic_text::Buffer::new(
            font_system,
            cosmic_text::Metrics::new(font_size as f32, font_height as f32),
        );

        let buffer_width = if wrap { Some(w_limit as f32) } else { None };
        buffer.set_size(font_system, buffer_width, Some(h_limit as f32));

        let attrs = cosmic_text::Attrs::new().family(*font_family);
        buffer.set_text(font_system, text, &attrs, cosmic_text::Shaping::Advanced);
        buffer.shape_until_scroll(font_system, true);

        if !wrap
            && matches!(overflow, TextOverflow::Ellipsis)
            && buffer.layout_runs().any(|run| run.line_w > w_limit as f32)
        {
            let boundaries: Vec<_> = text
                .char_indices()
                .map(|(offset, _)| offset)
                .chain(std::iter::once(text.len()))
                .collect();
            let mut low = 0;
            let mut high = boundaries.len() - 1;
            while low < high {
                let middle = (low + high + 1) / 2;
                let candidate = format!("{}…", &text[..boundaries[middle]]);
                buffer.set_text(
                    font_system,
                    &candidate,
                    &attrs,
                    cosmic_text::Shaping::Advanced,
                );
                buffer.shape_until_scroll(font_system, true);
                if buffer.layout_runs().all(|run| run.line_w <= w_limit as f32) {
                    low = middle;
                } else {
                    high = middle - 1;
                }
            }
            let candidate = format!("{}…", &text[..boundaries[low]]);
            buffer.set_text(
                font_system,
                &candidate,
                &attrs,
                cosmic_text::Shaping::Advanced,
            );
            buffer.shape_until_scroll(font_system, true);
        }

        CachedText {
            text: text.to_owned(),
            width,
            height: h_limit,
            buffer,
            used: true,
        }
    };
    let entry = cache.0.entry(slot);
    let cached = match entry {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let old = entry.get();
            if old.text != text || old.width != width || old.height != h_limit {
                entry.insert(shape());
            }
            entry.into_mut()
        }
        std::collections::hash_map::Entry::Vacant(entry) => entry.insert(shape()),
    };
    cached.used = true;
    let buffer = &cached.buffer;

    let max_lines = if wrap {
        ((h_limit / font_height).round() as usize).max(1)
    } else {
        1
    };

    let visible_lines = buffer.layout_runs().count().min(max_lines);
    if visible_lines > 0 {
        let total_text_height = visible_lines as f64 * font_height;
        let center_offset_y = (h_limit - total_text_height) / 2.0;

        for run in buffer.layout_runs().take(visible_lines) {
            let center_offset_x = if align_center {
                (w_limit - run.line_w as f64) / 2.0
            } else {
                0.0
            };

            cairo_set_color(cr, color);

            for glyph in run.glyphs.iter() {
                let line_start_x = (x + center_offset_x) as f32;
                let line_start_y = (y + center_offset_y) as f32 + run.line_y;

                let physical_glyph = glyph.physical((line_start_x, line_start_y), 1.0);
                if let Some(glyph) =
                    glyph_cache.get(font_system, swash_cache, physical_glyph.cache_key)
                {
                    let x = (physical_glyph.x + glyph.left) as f64;
                    let y = (physical_glyph.y - glyph.top) as f64;
                    cr.mask_surface(&glyph.mask, x, y).unwrap();
                }
            }
        }
    }
    cr.restore().unwrap();
}

pub(super) fn paint(
    surface: &ImageSurface,
    layout: &DockLayout,
    drag: Option<&ActiveDrag>,
    config: &DockConfig,
    icon_surface_cache: &HashMap<IconKey, ImageSurface>,
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    glyph_cache: &mut GlyphCache,
    text_cache: &mut TextCache,
) {
    text_cache
        .0
        .retain(|_, entry| std::mem::take(&mut entry.used));
    let wk_font_size = config.workspaces.font_size;
    let wk_show_titles = config.workspaces.show_titles;

    let win_show_titles = config.windows.show_titles;
    let win_title_width = config.windows.title_width as f64;
    let win_wrap_titles = config.windows.wrap_titles;
    let win_font_size = config.windows.font_size;
    let win_line_height = config.windows.line_height;

    let icon_size = config.windows.icon_size as f64;
    let has_icon = win_show_titles != ShowTitles::Only;

    let cr = Context::new(surface).expect("Failed to create Cairo context");

    draw_rounded_rect(
        &cr,
        &layout.rect,
        config.border_radius,
        config.border_width,
        config.border_color,
        config.color,
    );

    for wksp in layout.workspaces.iter().chain(&layout.departing_workspaces) {
        if wksp.opacity <= 0.001 {
            continue;
        }
        let (wk_bg_color, wk_border_color) = if wksp.is_focused {
            (
                scale_alpha(config.workspaces.active_bg_color, wksp.opacity),
                scale_alpha(config.workspaces.active_border_color, wksp.opacity),
            )
        } else {
            (
                scale_alpha(config.workspaces.bg_color, wksp.opacity),
                scale_alpha(config.workspaces.border_color, wksp.opacity),
            )
        };

        if wksp.separator_rect.width() > 0.0 {
            let sep_color = scale_alpha(config.workspaces.separator_color, wksp.opacity);
            draw_rounded_rect(
                &cr,
                &wksp.separator_rect,
                config.workspaces.separator_radius,
                0.0,
                sep_color,
                sep_color,
            );
        }

        draw_rounded_rect(
            &cr,
            &wksp.rect,
            config.workspaces.border_radius,
            config.workspaces.border_width,
            wk_border_color,
            wk_bg_color,
        );

        for win in &wksp.windows {
            let (win_bg_color, win_border_color) = (
                scale_alpha(config.windows.bg_color, wksp.opacity),
                scale_alpha(config.windows.border_color, wksp.opacity),
            );

            if win.separator_rect.width() > 0.0 {
                let sep_color = scale_alpha(config.windows.separator_color, wksp.opacity);
                draw_rounded_rect(
                    &cr,
                    &win.separator_rect,
                    config.windows.separator_radius,
                    0.0,
                    sep_color,
                    sep_color,
                );
            }

            // Window Button paint
            draw_rounded_rect(
                &cr,
                &win.rect,
                config.windows.border_radius as f64,
                config.windows.border_width as f64,
                win_border_color,
                win_bg_color,
            );

            if win.hover_opacity > 0.0 && drag.is_none() {
                let color = config.windows.hover_bg_color;
                let color = Color::rgba(
                    color.r(),
                    color.g(),
                    color.b(),
                    (color.a() as f64 * win.hover_opacity.clamp(0.0, 1.0) * wksp.opacity) as u8,
                );
                draw_rounded_rect(
                    &cr,
                    &win.rect,
                    config.windows.border_radius,
                    0.0,
                    color,
                    color,
                );
            }
        }
    }
    if let Some(selection) = layout.selection {
        let color = |value: Color| {
            Color::rgba(
                value.r(),
                value.g(),
                value.b(),
                (value.a() as f64 * selection.opacity) as u8,
            )
        };
        draw_rounded_rect(
            &cr,
            &selection.rect,
            config.windows.border_radius,
            config.windows.border_width,
            color(config.windows.active_border_color),
            color(config.windows.active_bg_color),
        );
    }

    for wksp in layout.workspaces.iter().chain(&layout.departing_workspaces) {
        if wksp.opacity <= 0.001 {
            continue;
        }
        let clip_workspace = wksp.opacity < 0.999;
        if clip_workspace {
            cr.save().unwrap();
            cr.rectangle(
                wksp.rect.x(),
                wksp.rect.y(),
                wksp.rect.width().max(0.0),
                wksp.rect.height().max(0.0),
            );
            cr.clip();
        }
        let wk_fg_color = scale_alpha(
            if wksp.is_focused {
                config.workspaces.active_fg_color
            } else {
                config.workspaces.fg_color
            },
            wksp.opacity,
        );
        if wk_show_titles && wksp.tag_name.is_some() && wksp.tag_rect.width() > 0.0 {
            paint_text(
                text_cache,
                TextSlot::Workspace(wksp.id),
                &cr,
                wksp.tag_name.as_deref().unwrap(),
                &wksp.tag_text_rect,
                wk_fg_color,
                wk_font_size,
                1.0,
                &config.workspaces.font_family.as_family(),
                false,
                false,
                TextOverflow::Clip,
                font_system,
                swash_cache,
                glyph_cache,
            );
        }

        if wksp.rail_rect.width() > 0.0 {
            cairo_set_color(
                &cr,
                Color::rgba(
                    wk_fg_color.r(),
                    wk_fg_color.g(),
                    wk_fg_color.b(),
                    if wksp.is_focused {
                        wk_fg_color.a() / 2
                    } else {
                        wk_fg_color.a() / 4
                    },
                ),
            );
            cr.rectangle(
                wksp.rail_rect.x(),
                wksp.rail_rect.y(),
                wksp.rail_rect.width(),
                wksp.rail_rect.height(),
            );
            cr.fill().unwrap();
        }
        if wksp.status_rect.width() > 0.0 {
            paint_text(
                text_cache,
                TextSlot::Status,
                &cr,
                "FOCUS",
                &wksp.status_rect,
                wk_fg_color,
                (wk_font_size as f64 * 0.75).round().max(10.0) as i32,
                1.0,
                &config.workspaces.font_family.as_family(),
                false,
                false,
                TextOverflow::Clip,
                font_system,
                swash_cache,
                glyph_cache,
            );
        }

        for win in &wksp.windows {
            // If an active placeholder sits directly over this dragged window's slot,
            // let the dashed placeholder represent the slot cleanly.
            let covered_by_placeholder = win.is_dragged
                && wksp
                    .placeholder
                    .is_some_and(|p| p.active && p.rect == win.rect);
            if covered_by_placeholder {
                continue;
            }
            let drag_dim = if win.is_dragged { 0.25 } else { 1.0 };
            let opacity_scale = wksp.opacity * drag_dim;

            // Draw the resolved icon or a character fallback.
            let icon_opacity = if win.is_focused {
                config.windows.active_icon_opacity
            } else {
                config.windows.icon_opacity
            } * opacity_scale;

            let base_color = scale_alpha(
                if win.is_focused {
                    config.windows.active_fg_color
                } else {
                    config.windows.fg_color
                },
                opacity_scale,
            );

            let text_color = cosmic_text::Color::rgba(
                base_color.r(),
                base_color.g(),
                base_color.b(),
                (icon_opacity * 255.0) as u8,
            );

            if has_icon && win.icon_rect.width() > 0.0 {
                if let Some(icon_surface) = icon_surface_cache.get(&win.icon_key) {
                    cr.save().unwrap();
                    if icon_surface.type_() == SurfaceType::Image {
                        cr.set_source_surface(icon_surface, win.icon_rect.x(), win.icon_rect.y())
                            .unwrap();
                        cr.paint_with_alpha(icon_opacity).unwrap();
                    } else {
                        cairo_set_color(&cr, text_color);
                        cr.mask_surface(icon_surface, win.icon_rect.x(), win.icon_rect.y())
                            .unwrap();
                    }
                    cr.restore().unwrap();
                } else {
                    let char_icon: String = if !win.fallback_char.is_empty() {
                        win.fallback_char.to_uppercase()
                    } else {
                        win.title
                            .as_deref()
                            .and_then(|t| t.chars().next())
                            .unwrap_or('?')
                            .to_uppercase()
                            .to_string()
                    };

                    paint_text(
                        text_cache,
                        TextSlot::Icon(win.id),
                        &cr,
                        &char_icon,
                        &win.icon_rect,
                        base_color,
                        icon_size as i32,
                        1.0,
                        &config.windows.font_family.as_family(),
                        false,
                        true,
                        TextOverflow::Clip,
                        font_system,
                        swash_cache,
                        glyph_cache,
                    );
                }
            }

            let has_title = match &config.windows.show_titles {
                ShowTitles::Always | ShowTitles::Only => true,
                ShowTitles::Focused if win.is_focused => true,
                _ => false,
            };

            // skip if not showing titles
            if !has_title {
                continue;
            }

            let title = win.title.as_deref().unwrap_or("");

            if title.is_empty() || win_title_width <= 0.0 {
                continue;
            }

            paint_text(
                text_cache,
                TextSlot::Title(win.id),
                &cr,
                title,
                &win.title_rect,
                base_color,
                win_font_size,
                win_line_height,
                &config.windows.font_family.as_family(),
                win_wrap_titles,
                false,
                TextOverflow::Ellipsis,
                font_system,
                swash_cache,
                glyph_cache,
            );
        }

        if let Some(placeholder) = wksp.placeholder {
            draw_dashed_placeholder(&cr, placeholder, wksp.opacity, config);
        }

        if clip_workspace {
            cr.restore().unwrap();
        }
    }
    if let Some(selection) = layout.selection {
        let alpha_color = |color: Color| {
            Color::rgba(
                color.r(),
                color.g(),
                color.b(),
                (color.a() as f64 * selection.opacity) as u8,
            )
        };
        cairo_set_color(&cr, alpha_color(config.workspaces.active_fg_color));
        let rect = selection.rect;
        let inset = 1.5;
        let x = rect.x() + inset;
        let y = rect.y() + inset;
        let right = rect.x() + rect.width() - inset;
        let bottom = rect.y() + rect.height() - inset;
        let corner = 12.0_f64.min(rect.width() / 3.0).min(rect.height() / 3.0);
        cr.set_line_width(3.0);
        cr.move_to(x, y + corner);
        cr.line_to(x, y);
        cr.line_to(x + corner, y);
        cr.move_to(right - corner, bottom);
        cr.line_to(right, bottom);
        cr.line_to(right, bottom - corner);
        cr.stroke().unwrap();
        if let Some((x, y)) = selection.marker {
            if !layout.is_vertical {
                cr.set_line_width(2.0);
                cr.move_to(x, y + 4.0);
                cr.line_to(x, rect.y() - 3.0);
                cr.stroke().unwrap();
            }
            cr.move_to(x, y - 4.0);
            cr.line_to(x + 4.0, y);
            cr.line_to(x, y + 4.0);
            cr.line_to(x - 4.0, y);
            cr.close_path();
            cr.fill().unwrap();
        }
    }

    if let Some(active_drag) = drag {
        let ghost = active_drag.ghost_rect();
        let item = &active_drag.item;
        let radius = config.windows.border_radius.max(config.border_radius.min(6.0));
        let bg = Color::rgba(config.color.r(), config.color.g(), config.color.b(), 220);
        let border = scale_alpha(config.workspaces.active_fg_color, 0.85);
        draw_rounded_rect(&cr, &ghost, radius, 1.5, border, bg);
        let tint = scale_alpha(config.workspaces.active_fg_color, 0.08);
        draw_rounded_rect(&cr, &ghost, radius, 0.0, tint, tint);

        let icon_opacity = config.windows.active_icon_opacity * 0.9;
        let fg_color = scale_alpha(config.windows.active_fg_color, 0.95);
        if has_icon && item.icon_size.0 > 0.0 && item.icon_size.1 > 0.0 {
            let icon_rect = Rectangle::new(
                ghost.x() + item.icon_offset.0,
                ghost.y() + item.icon_offset.1,
                item.icon_size.0,
                item.icon_size.1,
            );
            if let Some(icon_surface) = icon_surface_cache.get(&item.icon_key) {
                cr.save().unwrap();
                if icon_surface.type_() == SurfaceType::Image {
                    cr.set_source_surface(icon_surface, icon_rect.x(), icon_rect.y())
                        .unwrap();
                    cr.paint_with_alpha(icon_opacity).unwrap();
                } else {
                    cairo_set_color(&cr, fg_color);
                    cr.mask_surface(icon_surface, icon_rect.x(), icon_rect.y())
                        .unwrap();
                }
                cr.restore().unwrap();
            } else {
                let char_icon: String = if !item.fallback_char.is_empty() {
                    item.fallback_char.to_uppercase()
                } else {
                    item.title
                        .as_deref()
                        .and_then(|t| t.chars().next())
                        .unwrap_or('?')
                        .to_uppercase()
                        .to_string()
                };
                paint_text(
                    text_cache,
                    TextSlot::DragIcon,
                    &cr,
                    &char_icon,
                    &icon_rect,
                    fg_color,
                    icon_size as i32,
                    1.0,
                    &config.windows.font_family.as_family(),
                    false,
                    true,
                    TextOverflow::Clip,
                    font_system,
                    swash_cache,
                    glyph_cache,
                );
            }
        }
        if item.title_size.0 > 0.0 && item.title_size.1 > 0.0 {
            if let Some(title) = item.title.as_deref().filter(|t| !t.is_empty()) {
                let title_rect = Rectangle::new(
                    ghost.x() + item.title_offset.0,
                    ghost.y() + item.title_offset.1,
                    item.title_size.0,
                    item.title_size.1,
                );
                paint_text(
                    text_cache,
                    TextSlot::DragTitle,
                    &cr,
                    title,
                    &title_rect,
                    fg_color,
                    win_font_size,
                    win_line_height,
                    &config.windows.font_family.as_family(),
                    win_wrap_titles,
                    false,
                    TextOverflow::Ellipsis,
                    font_system,
                    swash_cache,
                    glyph_cache,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::dock::layout::measure_text;

    #[test]
    fn glyph_eviction_preserves_rendering_without_a_second_bitmap_cache() {
        let mut fonts = FontSystem::new();
        let mut swash = SwashCache::new();
        let mut glyphs = GlyphCache::default();
        let mut buffer =
            cosmic_text::Buffer::new(&mut fonts, cosmic_text::Metrics::new(14.0, 16.0));
        buffer.set_text(
            &mut fonts,
            "A",
            &cosmic_text::Attrs::new(),
            cosmic_text::Shaping::Advanced,
        );
        let key = buffer.layout_runs().next().unwrap().glyphs[0]
            .physical((0.0, 0.0), 1.0)
            .cache_key;
        let pixels = |glyph: &Glyph| {
            let mut bytes = Vec::new();
            glyph
                .mask
                .with_data(|data| bytes.extend_from_slice(data))
                .unwrap();
            bytes
        };
        let original = pixels(glyphs.get(&mut fonts, &mut swash, key).unwrap());
        for n in 1..=GlyphCache::LIMIT {
            let variant = CacheKey {
                font_size_bits: (14.0 + n as f32 / 256.0).to_bits(),
                ..key
            };
            glyphs.get(&mut fonts, &mut swash, variant);
        }
        assert_eq!(glyphs.entries.len(), GlyphCache::LIMIT);
        assert!(!glyphs.entries.contains_key(&key));
        assert_eq!(
            pixels(glyphs.get(&mut fonts, &mut swash, key).unwrap()),
            original
        );
        assert!(swash.image_cache.is_empty());
    }

    #[test]
    fn long_unicode_titles_render_a_visible_ellipsis() {
        let mut fonts = FontSystem::new();
        let expected = "αβγ…";
        let (width, height) =
            measure_text(&mut fonts, expected, 18.0, cosmic_text::Family::Monospace);
        let rect = Rectangle::new(0.0, 0.0, width, height);
        let mut cache = TextCache::default();
        let mut render = |text: &str, overflow| {
            let mut surface =
                ImageSurface::create(cairo::Format::ARgb32, width as i32, height as i32).unwrap();
            {
                let cr = Context::new(&surface).unwrap();
                paint_text(
                    &mut cache,
                    TextSlot::Title(1),
                    &cr,
                    text,
                    &rect,
                    Color::rgb(255, 255, 255),
                    18,
                    1.0,
                    &cosmic_text::Family::Monospace,
                    false,
                    false,
                    overflow,
                    &mut fonts,
                    &mut SwashCache::new(),
                    &mut GlyphCache::default(),
                );
            }
            let data = surface.data().unwrap().to_vec();
            assert!(data.iter().any(|byte| *byte > 0));
            data
        };
        let truncated = render("αβγδεζηθ", TextOverflow::Ellipsis);
        assert_eq!(truncated, render("αβγδεζηθ", TextOverflow::Ellipsis));
        assert_ne!(truncated, render("δεζηθαβγ", TextOverflow::Ellipsis));
        assert_eq!(truncated, render(expected, TextOverflow::Clip));
    }

    #[test]
    fn hover_changes_the_entire_item_background_including_padding() {
        use backend::dock::{DockData, DockWindowData};
        let mut config = DockConfig::default();
        config.windows.border_width = 0.0;
        config.windows.border_radius = 0.0;
        let data = DockData {
            windows: vec![DockWindowData {
                id: 1,
                workspace_id: Some(1),
                app_id: None,
                title: Some("Window".into()),
                is_focused: false,
                is_floating: false,
                is_urgent: false,
            }],
            ..DockData::default()
        };
        for vertical in [false, true] {
            let mut fonts = FontSystem::new();
            let mut layout =
                DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, vertical);
            let item = layout.workspaces[0].windows[0].rect;
            let mut render = |layout: &DockLayout| {
                let mut surface = ImageSurface::create(
                    cairo::Format::ARgb32,
                    layout.rect.width().ceil() as i32,
                    layout.rect.height().ceil() as i32,
                )
                .unwrap();
                paint(
                    &surface,
                    layout,
                    None,
                    &config,
                    &HashMap::new(),
                    &mut fonts,
                    &mut SwashCache::new(),
                    &mut GlyphCache::default(),
                    &mut TextCache::default(),
                );
                let stride = surface.stride() as usize;
                let bytes = surface.data().unwrap().to_vec();
                (bytes, stride)
            };
            let (normal, stride) = render(&layout);
            layout.update_hover(Some((item.x() + 1.0, item.y() + 1.0)));
            let (hovered, _) = render(&layout);
            let pixel = (item.y() as usize + 1) * stride + (item.x() as usize + 1) * 4;
            assert_ne!(&normal[pixel..pixel + 4], &hovered[pixel..pixel + 4]);
            assert_eq!(&normal[..4], &hovered[..4]);
            layout.workspaces[0].windows[0].hover_opacity = 0.5;
            let (middle, _) = render(&layout);
            assert!(normal[pixel] < middle[pixel]);
            assert!(middle[pixel] < hovered[pixel]);
            layout.update_hover(None);
            assert_eq!(render(&layout).0, normal);
        }
    }

    #[test]
    fn opaque_selected_background_keeps_icons_and_titles_visible() {
        use backend::dock::{DockData, DockWindowData};
        let mut config = DockConfig::default();
        config.windows.icon_size = 16.0;
        config.windows.active_bg_color = Color::rgb(0, 0, 200);
        config.windows.active_fg_color = Color::rgb(255, 255, 255);
        let data = DockData {
            windows: vec![DockWindowData {
                id: 1,
                workspace_id: Some(1),
                app_id: Some("app".into()),
                title: Some("Window".into()),
                is_focused: true,
                is_floating: false,
                is_urgent: false,
            }],
            ..DockData::default()
        };
        let icon = ImageSurface::create(cairo::Format::ARgb32, 16, 16).unwrap();
        {
            let cr = Context::new(&icon).unwrap();
            cr.set_source_rgb(1.0, 0.0, 0.0);
            cr.paint().unwrap();
        }
        let icons = [(
            IconKey {
                app_id: "app".into(),
                size: 16,
                theme: None,
                fallback: None,
            },
            icon,
        )]
        .into();
        let mut fonts = FontSystem::new();
        // Icon finishes loading after layout; painting must pick it up immediately.
        let layout = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, false);
        let window = &layout.workspaces[0].windows[0];
        let mut surface = ImageSurface::create(
            cairo::Format::ARgb32,
            layout.rect.width() as i32,
            layout.rect.height() as i32,
        )
        .unwrap();
        paint(
            &surface,
            &layout,
            None,
            &config,
            &icons,
            &mut fonts,
            &mut SwashCache::new(),
            &mut GlyphCache::default(),
            &mut TextCache::default(),
        );
        let stride = surface.stride() as usize;
        let bytes = surface.data().unwrap();
        let pixel = |x: usize, y: usize| {
            u32::from_ne_bytes(
                bytes[y * stride + x * 4..y * stride + x * 4 + 4]
                    .try_into()
                    .unwrap(),
            )
        };
        let x = (window.icon_rect.x() + 8.0) as usize;
        let y = (window.icon_rect.y() + 8.0) as usize;
        assert_eq!(pixel(x, y) & 0x00ff_ffff, 0x00ff_0000);
        assert!((window.title_rect.y() as usize
            ..(window.title_rect.y() + window.title_rect.height()) as usize)
            .any(|y| (window.title_rect.x() as usize
                ..(window.title_rect.x() + window.title_rect.width()) as usize)
                .any(|x| {
                    let color = pixel(x, y);
                    ((color >> 16) & 255) > 220 && ((color >> 8) & 255) > 220 && (color & 255) > 220
                })));
    }

    #[test]
    fn drag_paints_dashed_placeholder_and_floating_ghost() {
        use crate::widgets::dock::drag::{ActiveDrag, DragItem};
        use crate::widgets::dock::layout::{DragLayoutInfo, DragTarget};
        use backend::dock::{DockData, DockWindowData, DockWorkspaceData};

        let config = DockConfig::default();
        let data = DockData {
            workspaces: [1, 2]
                .into_iter()
                .map(|id| {
                    (
                        id,
                        DockWorkspaceData {
                            id,
                            idx: id,
                            name: None,
                            output: Some("A".into()),
                            is_active: id == 1,
                            is_focused: id == 1,
                        },
                    )
                })
                .collect(),
            windows: vec![DockWindowData {
                id: 1,
                workspace_id: Some(1),
                app_id: None,
                title: Some("Window".into()),
                is_focused: true,
                is_floating: false,
                is_urgent: false,
            }],
        };
        let mut fonts = FontSystem::new();
        let base = DockLayout::calculate(&data, &config, &HashMap::new(), &mut fonts, false);
        let win = &base.workspaces[0].windows[0];
        let layout = DockLayout::calculate_with_drag(
            &data,
            &config,
            &HashMap::new(),
            &mut fonts,
            false,
            Some(DragLayoutInfo {
                dragged_window_id: 1,
                target: Some(DragTarget {
                    workspace_id: 2,
                    index: 0,
                }),
            }),
        );
        let ws2_ph = layout.workspaces[1].placeholder.unwrap();
        let active_drag = ActiveDrag {
            item: DragItem::from_window(win, Some(1), 0),
            grab_offset: (10.0, 10.0),
            raw_pointer: (
                ws2_ph.rect.x() + ws2_ph.rect.width() / 2.0,
                ws2_ph.rect.y() + ws2_ph.rect.height() / 2.0,
            ),
            pointer: (
                ws2_ph.rect.x() + ws2_ph.rect.width() / 2.0,
                ws2_ph.rect.y() + ws2_ph.rect.height() / 2.0,
            ),
            press_layout_size: (base.rect.width(), base.rect.height()),
            target: Some(DragTarget {
                workspace_id: 2,
                index: 0,
            }),
        };
        let mut surface = ImageSurface::create(
            cairo::Format::ARgb32,
            layout.rect.width().ceil() as i32,
            layout.rect.height().ceil() as i32,
        )
        .unwrap();
        paint(
            &surface,
            &layout,
            Some(&active_drag),
            &config,
            &HashMap::new(),
            &mut fonts,
            &mut SwashCache::new(),
            &mut GlyphCache::default(),
            &mut TextCache::default(),
        );
        surface.status().unwrap();
        let bytes = surface.data().unwrap();
        assert!(bytes.iter().any(|&b| b > 0));
    }
}
