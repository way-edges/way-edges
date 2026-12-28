use std::f64::consts::PI;

use cairo::{Context, ImageSurface, LineCap, LineJoin, Matrix};
use util::{
    color::COLOR_BLACK,
    draw::new_surface,
    text::{draw_text, slide_font, TextConfig},
};

#[derive(Debug, Clone, Copy)]
pub struct AudioOverlayState<'a> {
    pub is_input: bool,
    pub is_muted: bool,
    pub has_device: bool,
    pub can_switch: bool,
    pub device_label: &'a str,
    pub device_index: Option<usize>,
    pub device_count: usize,
    pub progress: f64,
    pub reveal_progress: f64,
    pub dial_progress: f64,
    pub hot_progress: f64,
    pub turn_progress: f64,
}

#[derive(Default)]
pub struct AliasCache {
    key: Option<(String, i32, i32)>,
    surface: Option<ImageSurface>,
    #[cfg(test)]
    pub misses: usize,
}

impl std::fmt::Debug for AliasCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AliasCache")
            .field("key", &self.key)
            .field("has_surface", &self.surface.is_some())
            .finish()
    }
}

impl AliasCache {
    fn get_or_render(
        &mut self,
        text: &str,
        font_size: i32,
        max_width: f64,
    ) -> Option<&ImageSurface> {
        let max_w_px = max_width.floor().max(0.0) as i32;
        let hit = self.key.as_ref().is_some_and(|(k_text, k_size, k_w)| {
            *k_size == font_size && *k_w == max_w_px && k_text == text
        });
        if !hit {
            #[cfg(test)]
            {
                self.misses += 1;
            }
            let upper = text.to_uppercase();
            self.surface = render_truncated_alias(&upper, font_size, max_w_px as f64);
            self.key = Some((text.to_string(), font_size, max_w_px));
        }
        self.surface.as_ref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayLayout {
    pub content_left: f64,
    pub content_right: f64,
    pub lead: f64,
    pub right_pad: f64,
    pub compact_gap: f64,
    pub readout_font_size: i32,
    pub show_icon: bool,
    pub show_name: bool,
    pub show_scale: bool,
    pub name_x: f64,
    pub max_name_w: f64,
    pub readout_rest_x: f64,
    pub readout_center_x: f64,
}

impl OverlayLayout {
    pub fn readout_x_positions(&self, readout_w: f64) -> (f64, f64) {
        let usable_w = (self.content_right - self.content_left).max(0.0);
        let center_x = (self.content_left + (usable_w - readout_w) * 0.5).clamp(
            self.content_left,
            (self.content_right - readout_w).max(self.content_left),
        );
        let rest_x = if self.show_name {
            (self.content_right - self.right_pad - readout_w).max(self.content_left)
        } else if self.show_icon {
            (self.content_right - (self.right_pad * 0.5) - readout_w)
                .max(self.content_left + self.lead + self.compact_gap)
        } else {
            center_x
        };
        (rest_x, center_x)
    }
}

pub fn lead_width(inner_size: (f64, f64), side_inset: f64) -> f64 {
    let (w, h) = inner_size;
    let usable_w = (w - 2.0 * side_inset).max(0.0);
    let base = (h * 1.05).max(16.0);
    base.min((usable_w * 0.28).max(h * 0.54))
}

pub fn resolve_overlay_layout(inner_size: (f64, f64), side_inset: f64) -> OverlayLayout {
    let w = inner_size.0.ceil().max(1.0);
    let h = inner_size.1.ceil().max(1.0);
    let inset = side_inset.clamp(0.0, (w * 0.45).max(0.0));
    let usable_w = (w - 2.0 * inset).max(0.0);
    let lead = lead_width((w, h), inset);
    let compact_gap = (h * 0.11).max(2.0);
    let (readout_font_size, max_readout_w) =
        fit_readout_font_size("188.88%", h, usable_w, lead + compact_gap * 2.0);
    compute_layout((w, h), inset, max_readout_w, readout_font_size)
}

pub fn compute_layout(
    inner_size: (f64, f64),
    side_inset: f64,
    readout_w: f64,
    readout_font_size: i32,
) -> OverlayLayout {
    let (w, h) = inner_size;
    let inset = side_inset.clamp(0.0, (w * 0.45).max(0.0));
    let content_left = inset;
    let content_right = (w - inset).max(content_left);
    let usable_w = (content_right - content_left).max(0.0);

    let lead = lead_width(inner_size, inset);
    let right_pad = if inset > 0.5 {
        (h * 0.12).max(2.0)
    } else {
        (h * 0.28).max(4.0)
    };
    let name_gap = (h * 0.22).max(3.0);
    let compact_gap = (h * 0.11).max(2.0);
    let min_name_w = (h * 0.65).max(16.0);

    let readout_center_x = (content_left + (usable_w - readout_w) * 0.5)
        .clamp(content_left, (content_right - readout_w).max(content_left));
    let readout_right_x = (content_right - right_pad - readout_w).max(content_left);

    let name_x = content_left + lead;
    let full_name_w = readout_right_x - name_x - name_gap;

    if full_name_w >= min_name_w {
        OverlayLayout {
            content_left,
            content_right,
            lead,
            right_pad,
            compact_gap,
            readout_font_size,
            show_icon: true,
            show_name: true,
            show_scale: usable_w >= h * 2.15,
            name_x,
            max_name_w: full_name_w,
            readout_rest_x: readout_right_x,
            readout_center_x,
        }
    } else if content_left + lead + compact_gap + readout_w <= content_right {
        OverlayLayout {
            content_left,
            content_right,
            lead,
            right_pad,
            compact_gap,
            readout_font_size,
            show_icon: true,
            show_name: false,
            show_scale: false,
            name_x,
            max_name_w: 0.0,
            readout_rest_x: (content_right - (right_pad * 0.5) - readout_w)
                .max(content_left + lead + compact_gap),
            readout_center_x,
        }
    } else {
        OverlayLayout {
            content_left,
            content_right,
            lead,
            right_pad,
            compact_gap,
            readout_font_size,
            show_icon: false,
            show_name: false,
            show_scale: false,
            name_x: content_left,
            max_name_w: 0.0,
            readout_rest_x: readout_center_x,
            readout_center_x,
        }
    }
}

fn render_readout_at_size(text: &str, size: i32) -> ImageSurface {
    draw_text(
        text,
        TextConfig::new(
            cosmic_text::Family::Name(slide_font::FAMILY_NAME),
            Some(500),
            COLOR_BLACK,
            size,
        ),
    )
    .to_image_surface()
}

fn fit_readout_font_size(text: &str, h: f64, usable_w: f64, icon_budget: f64) -> (i32, f64) {
    let base_size = (h * 0.78).round().max(10.0) as i32;
    let surf = render_readout_at_size(text, base_size);
    let surf_w = surf.width() as f64;

    // If the full-size readout doesn't fit alongside the icon on a medium-short bar,
    // shrink moderately (down to ~48% of height) so icon + readout still fit cleanly.
    let target_with_icon = (usable_w - icon_budget).max(0.0);
    if surf_w > target_with_icon && target_with_icon >= (h * 0.75).max(20.0) {
        let ratio = (target_with_icon / surf_w).clamp(0.55, 1.0);
        let shrunk = ((base_size as f64) * ratio).floor().max(9.0) as i32;
        if shrunk < base_size && shrunk >= ((h * 0.48).round() as i32).max(9) {
            let candidate = render_readout_at_size(text, shrunk);
            let candidate_w = candidate.width() as f64;
            if candidate_w <= target_with_icon {
                return (shrunk, candidate_w);
            }
        }
    }

    // If even the standalone readout exceeds usable_w, scale it down to fit usable_w.
    if surf_w > usable_w && usable_w > 8.0 {
        let ratio = (usable_w / surf_w).clamp(0.25, 1.0);
        let shrunk = ((base_size as f64) * ratio).floor().max(8.0) as i32;
        if shrunk < base_size {
            let candidate = render_readout_at_size(text, shrunk);
            return (shrunk, candidate.width() as f64);
        }
    }

    (base_size, surf_w)
}

pub fn draw_audio_overlay(
    inner_size: (f64, f64),
    layout: &OverlayLayout,
    state: &AudioOverlayState<'_>,
    alias_cache: &mut AliasCache,
) -> ImageSurface {
    let width = inner_size.0.ceil().max(1.0) as i32;
    let height = inner_size.1.ceil().max(1.0) as i32;
    let h = height as f64;

    let surf = new_surface((width, height));
    let reveal = state.reveal_progress.clamp(0.0, 1.0);
    if reveal <= 0.005 {
        return surf;
    }

    let ctx = Context::new(&surf).unwrap();

    let dial = state.dial_progress.clamp(0.0, 1.0);
    let can_switch_now = state.has_device && state.can_switch && state.device_count > 1;
    let hot = if can_switch_now {
        state.hot_progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let turn = state.turn_progress.clamp(0.0, 1.0);
    let roll_y = -(h * 0.70) * (1.0 - turn);

    let usable_w = (layout.content_right - layout.content_left).max(0.0);

    let readout_text = if state.has_device {
        format!("{:.2}%", state.progress * 100.0)
    } else {
        "0.00%".to_string()
    };
    let mut readout_surf = render_readout_at_size(&readout_text, layout.readout_font_size);
    if (readout_surf.width() as f64) > usable_w && usable_w > 8.0 {
        let ratio = (usable_w / (readout_surf.width() as f64)).clamp(0.25, 1.0);
        let shrunk = ((layout.readout_font_size as f64) * ratio).floor().max(8.0) as i32;
        if shrunk < layout.readout_font_size {
            readout_surf = render_readout_at_size(&readout_text, shrunk);
        }
    }
    let readout_w = readout_surf.width() as f64;
    let readout_h = readout_surf.height() as f64;
    let (readout_rest_x, readout_center_x) = layout.readout_x_positions(readout_w);

    // 1. Scale ticks along the top edge inside the usable span.
    let scale_alpha = 0.33 * (1.0 - dial) * reveal;
    if layout.show_scale && scale_alpha > 0.005 {
        ctx.save().unwrap();
        ctx.set_source_rgba(0.0, 0.0, 0.0, scale_alpha);
        let tick_w = (h / 37.0).max(1.0).round();
        let tick_h = (h * 0.08).max(2.0);
        let mid_tick_h = (h * 0.14).max(3.0);
        let span = layout.content_right - layout.content_left;
        for i in 1..=9 {
            let x = (layout.content_left + span * (i as f64) / 10.0).round();
            let th = if i == 5 { mid_tick_h } else { tick_h };
            ctx.rectangle(x, 0.0, tick_w, th);
        }
        ctx.fill().unwrap();
        ctx.restore().unwrap();
    }

    // 2. Leading icon (role icon cross-fading to swap arrows on hover).
    let base_symbol_alpha = if !state.has_device {
        0.45 * (1.0 - dial)
    } else if state.is_muted {
        1.0
    } else {
        1.0 - dial
    } * reveal;
    if layout.show_icon && base_symbol_alpha > 0.005 {
        let icon_size = (h * 0.54).max(10.0);
        let cx = layout.content_left + layout.lead * 0.5;
        let cy = h * 0.5;

        let role_alpha = base_symbol_alpha * (1.0 - hot);
        if role_alpha > 0.005 {
            let role_scale = 1.0 - 0.25 * hot;
            draw_icon_in_box(&ctx, cx, cy, icon_size * role_scale, 0.0, role_alpha, |c| {
                let muted_glyph = state.is_muted || !state.has_device;
                match (state.is_input, muted_glyph) {
                    (false, false) => draw_speaker_glyph(c),
                    (false, true) => draw_speaker_mute_glyph(c),
                    (true, false) => draw_mic_glyph(c),
                    (true, true) => draw_mic_off_glyph(c),
                }
            });
        }

        let swap_alpha = base_symbol_alpha * hot;
        if swap_alpha > 0.005 {
            let swap_scale = 0.8 + 0.2 * hot;
            let swap_rot = (-40.0 * (1.0 - hot)).to_radians();
            draw_icon_in_box(
                &ctx,
                cx,
                cy,
                icon_size * swap_scale,
                swap_rot,
                swap_alpha,
                draw_swap_glyph,
            );
        }
    }

    // 3. Percentage readout (WayEdges-Slide font, right-aligned at rest, centered while dialing).
    let readout_x = lerp(readout_rest_x, readout_center_x, dial);
    let readout_y = (h - readout_h) * 0.5 + roll_y;
    let readout_rest_alpha = if !state.has_device {
        0.45
    } else if state.is_muted {
        0.56
    } else {
        0.91
    };
    let readout_alpha = lerp(readout_rest_alpha, 0.78, dial) * turn * reveal;

    if readout_alpha > 0.005 {
        ctx.save().unwrap();
        ctx.set_source_surface(&readout_surf, readout_x, readout_y)
            .unwrap();
        ctx.paint_with_alpha(readout_alpha).unwrap();
        ctx.restore().unwrap();
    }

    // 4. Device name (uppercase, slightly skewed, truncated to fit before the readout).
    let show_marks = can_switch_now && layout.show_icon;
    let name_alpha = (if state.is_muted { 0.71 } else { 0.94 }) * (1.0 - dial) * turn * reveal;
    if state.has_device
        && layout.show_name
        && name_alpha > 0.005
        && layout.max_name_w > 8.0
        && !state.device_label.is_empty()
    {
        let alias_size = (h * 0.40).round().max(9.0) as i32;
        if let Some(alias_surf) =
            alias_cache.get_or_render(state.device_label, alias_size, layout.max_name_w)
        {
            let alias_h = alias_surf.height() as f64;
            let name_x = layout.name_x - (h * 0.38) * dial;
            let vertical_nudge = if show_marks { -(h * 0.04) } else { 0.0 };
            let name_y = (h - alias_h) * 0.5 + vertical_nudge + roll_y;

            ctx.save().unwrap();
            ctx.translate(name_x, name_y);
            let skew = (-8.0_f64).to_radians().tan();
            let cy = alias_h * 0.5;
            ctx.translate(0.0, cy);
            ctx.transform(Matrix::new(1.0, 0.0, skew, 1.0, 0.0, 0.0));
            ctx.translate(0.0, -cy);
            ctx.set_source_surface(alias_surf, 0.0, 0.0).unwrap();
            ctx.paint_with_alpha(name_alpha).unwrap();
            ctx.restore().unwrap();
        }
    }

    // 5. Device position marks (under the name in full layout, or under the icon in compact layout).
    if show_marks && (1.0 - dial) * reveal > 0.005 {
        let count = state.device_count;
        let gap = (h * 0.08).max(2.0);
        let mark_h = (h * 0.055).max(1.5);
        let mark_y = h - mark_h - (h * 0.07).max(2.0);
        let compact_pad = (h * 0.055).max(2.0);
        let (marks_x, marks_max_w) = if layout.show_name && layout.max_name_w > 8.0 {
            (layout.name_x, layout.max_name_w)
        } else {
            (
                layout.content_left + compact_pad,
                (layout.lead - compact_pad * 2.0).max(8.0),
            )
        };
        let mark_w = ((marks_max_w - gap * (count.saturating_sub(1) as f64)) / (count as f64))
            .clamp((h * 0.068).max(2.0), (h * 0.22).max(6.0));
        let skew = (-11.0_f64).to_radians().tan();

        ctx.save().unwrap();
        ctx.translate(marks_x, mark_y);
        ctx.transform(Matrix::new(1.0, 0.0, skew, 1.0, 0.0, 0.0));
        for i in 0..count {
            let alpha = if state.device_index == Some(i) {
                0.90
            } else {
                0.24
            } * (1.0 - dial)
                * reveal;
            ctx.set_source_rgba(0.0, 0.0, 0.0, alpha);
            let x = (i as f64) * (mark_w + gap);
            ctx.rectangle(x, 0.0, mark_w, mark_h);
            ctx.fill().unwrap();
        }
        ctx.restore().unwrap();
    }

    surf
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn render_truncated_alias(text: &str, font_size: i32, max_width: f64) -> Option<ImageSurface> {
    let config = TextConfig::new(
        cosmic_text::Family::SansSerif,
        Some(700),
        COLOR_BLACK,
        font_size,
    );
    let full = draw_text(text, config);
    if full.width == 0 || full.height == 0 {
        return None;
    }
    if (full.width as f64) <= max_width {
        return Some(full.to_image_surface());
    }

    let chars: Vec<char> = text.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    let mut best: Option<ImageSurface> = None;

    while low < high {
        let mid = (low + high).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        while candidate.ends_with(' ') {
            candidate.pop();
        }
        candidate.push('…');
        let canvas = draw_text(&candidate, config);
        if (canvas.width as f64) <= max_width {
            best = Some(canvas.to_image_surface());
            low = mid;
        } else {
            high = mid - 1;
        }
    }

    best.or_else(|| {
        let ellipsis = draw_text("…", config);
        if ellipsis.width > 0 && (ellipsis.width as f64) <= max_width {
            Some(ellipsis.to_image_surface())
        } else {
            None
        }
    })
}

fn draw_icon_in_box(
    ctx: &Context,
    cx: f64,
    cy: f64,
    size: f64,
    rotation: f64,
    alpha: f64,
    draw_fn: impl FnOnce(&Context),
) {
    let scale = size / 24.0;
    ctx.save().unwrap();
    ctx.translate(cx, cy);
    if rotation.abs() > f64::EPSILON {
        ctx.rotate(rotation);
    }
    ctx.scale(scale, scale);
    ctx.translate(-12.0, -12.0);
    ctx.set_source_rgba(0.0, 0.0, 0.0, alpha);
    ctx.set_line_width(1.8);
    ctx.set_line_cap(LineCap::Round);
    ctx.set_line_join(LineJoin::Round);
    draw_fn(ctx);
    ctx.restore().unwrap();
}

fn draw_speaker_body(ctx: &Context) {
    ctx.new_sub_path();
    ctx.move_to(2.5, 8.0);
    ctx.line_to(6.5, 8.0);
    ctx.line_to(13.0, 3.0);
    ctx.line_to(13.0, 21.0);
    ctx.line_to(6.5, 16.0);
    ctx.line_to(2.5, 16.0);
    ctx.arc(2.5, 14.5, 1.5, PI * 0.5, PI);
    ctx.line_to(1.0, 9.5);
    ctx.arc(2.5, 9.5, 1.5, PI, PI * 1.5);
    ctx.close_path();
    ctx.fill().unwrap();
}

fn draw_speaker_glyph(ctx: &Context) {
    draw_speaker_body(ctx);

    let r1 = 6.0_f64;
    let dx1 = (r1 * r1 - 16.0_f64).sqrt();
    let a1 = (4.0_f64).atan2(dx1);
    ctx.new_sub_path();
    ctx.arc(16.0 - dx1, 12.0, r1, -a1, a1);
    ctx.stroke().unwrap();

    let r2 = 10.0_f64;
    let dx2 = (r2 * r2 - 49.0_f64).sqrt();
    let a2 = (7.0_f64).atan2(dx2);
    ctx.new_sub_path();
    ctx.arc(19.0 - dx2, 12.0, r2, -a2, a2);
    ctx.stroke().unwrap();
}

fn draw_speaker_mute_glyph(ctx: &Context) {
    draw_speaker_body(ctx);

    ctx.move_to(16.5, 9.5);
    ctx.line_to(21.5, 14.5);
    ctx.move_to(21.5, 9.5);
    ctx.line_to(16.5, 14.5);
    ctx.stroke().unwrap();
}

fn draw_mic_glyph(ctx: &Context) {
    ctx.new_sub_path();
    ctx.arc(12.0, 5.5, 3.5, PI, 2.0 * PI);
    ctx.arc(12.0, 11.5, 3.5, 0.0, PI);
    ctx.close_path();
    ctx.fill().unwrap();

    ctx.new_sub_path();
    ctx.move_to(5.0, 11.0);
    ctx.line_to(5.0, 12.0);
    ctx.arc_negative(12.0, 12.0, 7.0, PI, 0.0);
    ctx.line_to(19.0, 11.0);
    ctx.stroke().unwrap();

    ctx.move_to(12.0, 19.0);
    ctx.line_to(12.0, 22.0);
    ctx.move_to(9.0, 22.0);
    ctx.line_to(15.0, 22.0);
    ctx.stroke().unwrap();
}

fn draw_mic_off_glyph(ctx: &Context) {
    ctx.new_sub_path();
    ctx.arc(12.0, 5.0, 3.0, PI, 2.0 * PI);
    ctx.line_to(15.0, 11.0);
    ctx.stroke().unwrap();

    ctx.new_sub_path();
    ctx.move_to(9.0, 9.0);
    ctx.line_to(9.0, 12.0);
    ctx.arc_negative(12.0, 12.0, 3.0, PI, (2.4_f64).atan2(1.8));
    ctx.stroke().unwrap();

    ctx.new_sub_path();
    ctx.move_to(5.0, 11.0);
    ctx.line_to(5.0, 12.0);
    ctx.arc_negative(12.0, 12.0, 7.0, PI, (5.2_f64).atan2(4.7));
    ctx.stroke().unwrap();

    ctx.move_to(19.0, 11.0);
    ctx.line_to(19.0, 12.0);
    ctx.line_to(18.8, 13.6);
    ctx.stroke().unwrap();

    ctx.move_to(12.0, 19.0);
    ctx.line_to(12.0, 22.0);
    ctx.move_to(9.0, 22.0);
    ctx.line_to(15.0, 22.0);
    ctx.move_to(2.0, 2.0);
    ctx.line_to(22.0, 22.0);
    ctx.stroke().unwrap();
}

fn draw_swap_glyph(ctx: &Context) {
    ctx.new_sub_path();
    ctx.arc(
        12.0,
        12.0,
        8.0,
        (195.0_f64).to_radians(),
        (325.0_f64).to_radians(),
    );
    ctx.line_to(20.4, 9.5);
    ctx.stroke().unwrap();
    ctx.move_to(20.4, 4.0);
    ctx.line_to(20.4, 9.5);
    ctx.line_to(15.0, 9.5);
    ctx.stroke().unwrap();

    ctx.new_sub_path();
    ctx.arc(
        12.0,
        12.0,
        8.0,
        (15.0_f64).to_radians(),
        (145.0_f64).to_radians(),
    );
    ctx.line_to(3.6, 14.5);
    ctx.stroke().unwrap();
    ctx.move_to(3.6, 20.0);
    ctx.line_to(3.6, 14.5);
    ctx.line_to(9.0, 14.5);
    ctx.stroke().unwrap();
}
