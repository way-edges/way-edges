use config::def::widgets::slide::base::SlideConfig;
use cosmic_text::Color;
use smithay_client_toolkit::shell::wlr_layer::Anchor;
use util::color::{cairo_set_color, COLOR_BLACK};
use util::text::TextConfig;

use std::f64::consts::PI;

use cairo::{self, Context, ImageSurface, Path};
use util::draw::new_surface;
use util::Z;

#[derive(Debug)]
pub struct DrawConfig {
    length: i32,
    thickness: i32,
    border_width: i32,

    obtuse_angle: f64,
    radius: f64,

    bg_color: Color,
    pub fg_color: Color,
    // if None we want to use half fg and bg and split at the seam
    pub fg_text_color: Option<Color>,
    pub bg_text_color: Option<Color>,
    border_color: Color,

    func: fn(&DrawConfig, f64) -> ImageSurface,
}
impl DrawConfig {
    pub fn new(edge: Anchor, slide_conf: &SlideConfig) -> Self {
        let content_size = slide_conf.size().unwrap();

        let func = match edge {
            Anchor::LEFT => draw_left,
            Anchor::RIGHT => draw_right,
            Anchor::TOP => draw_top,
            Anchor::BOTTOM => draw_bottom,
            _ => unreachable!(),
        };

        Self {
            length: content_size.1.ceil() as i32,
            thickness: content_size.0.ceil() as i32,
            border_width: slide_conf.border_width,
            obtuse_angle: slide_conf.obtuse_angle,
            radius: slide_conf.radius,
            bg_color: slide_conf.bg_color,
            fg_color: slide_conf.fg_color,
            border_color: slide_conf.border_color,
            fg_text_color: slide_conf.fg_text_color,
            bg_text_color: slide_conf.bg_text_color,
            func,
        }
    }
    pub fn inner_size(&self) -> (f64, f64) {
        (
            (self.length - self.border_width * 2).max(1) as f64,
            (self.thickness - self.border_width).max(1) as f64,
        )
    }
    /// Horizontal inset on each end needed to stay inside the slanted side edges
    /// (for `obtuse_angle > 90°`).
    pub fn safe_side_inset(&self) -> f64 {
        let (w, h) = self.inner_size();
        let rotate_angle = (180.0 - self.obtuse_angle).clamp(1.0, 90.0);
        let tan = rotate_angle.to_radians().tan();
        if !tan.is_finite() || tan <= 0.0 || rotate_angle >= 89.99 {
            return 0.0;
        }
        // Account for the slanted edge across the vertical span occupied by text/icons
        // (up to ~88% of inner height) plus a tiny corner margin.
        let slant = (h * 0.88) / tan;
        slant.clamp(0.0, (w * 0.45).max(0.0))
    }
    pub fn border_width(&self) -> i32 {
        self.border_width
    }
    pub fn length(&self) -> i32 {
        self.length
    }
    pub fn thickness(&self) -> i32 {
        self.thickness
    }
    fn new_horizontal_surf(&self) -> (ImageSurface, Context) {
        let surf = new_surface((self.length, self.thickness));
        let ctx = cairo::Context::new(&surf).unwrap();
        (surf, ctx)
    }
    fn new_vertical_surf(&self) -> (ImageSurface, Context) {
        let surf = new_surface((self.thickness, self.length));
        let ctx = cairo::Context::new(&surf).unwrap();
        (surf, ctx)
    }
    pub fn draw(&self, p: f64) -> ImageSurface {
        (self.func)(self, p)
    }
    pub fn draw_with_overlay(
        &self,
        edge: Anchor,
        p: f64,
        overlay_mask: &ImageSurface,
    ) -> ImageSurface {
        match edge {
            Anchor::TOP => draw_top_overlay(self, p, overlay_mask),
            Anchor::BOTTOM => draw_bottom_overlay(self, p, overlay_mask),
            Anchor::LEFT => draw_left_overlay(self, p, overlay_mask),
            Anchor::RIGHT => draw_right_overlay(self, p, overlay_mask),
            _ => unreachable!(),
        }
    }
}

fn draw_text(progress: f64, progress_thickness: i32) -> ImageSurface {
    let height = (progress_thickness as f64 * 0.8).ceil() as i32;
    let text = format!("{:.2}%", progress * 100.);
    util::text::draw_text(
        &text,
        TextConfig::new(
            cosmic_text::Family::Name(util::text::slide_font::FAMILY_NAME),
            Some(500),
            COLOR_BLACK,
            height,
        ),
    )
    .to_image_surface()
}

fn draw_slide_path(
    obtuse_angle: f64,
    radius: f64,
    size: (f64, f64),
    close_path: bool,
) -> Result<Path, String> {
    let ctx =
        cairo::Context::new(new_surface((size.0.ceil() as i32, size.1.ceil() as i32))).unwrap();

    #[allow(dead_code)]
    struct BigTrangle {
        height: f64,
        width: f64,
        left_angle: f64,
        top_angle: f64,
    }

    #[allow(dead_code)]
    struct TrangleForRotation {
        rotate_angle: f64,
        height: f64,
        width: f64,
        max_line: f64,
    }

    fn from_angle(a: f64) -> f64 {
        a / 180. * PI
    }

    // get trangle for rotation
    let rotate_angle = 180. - obtuse_angle;
    let height = size.1;
    let width = size.1 / from_angle(rotate_angle).tan();
    let max_line = height / from_angle(rotate_angle).sin();
    let trangle_for_rotation = TrangleForRotation {
        rotate_angle,
        height,
        width,
        max_line,
    };

    // get big angle data
    let height = radius;
    let left_angle = obtuse_angle / 2.;
    let top_angle = 90. - left_angle;
    let width = radius / from_angle(left_angle).tan();
    let big_trangle = BigTrangle {
        height,
        width,
        left_angle,
        top_angle,
    };

    // move
    let percentage =
        (trangle_for_rotation.max_line - big_trangle.width) / trangle_for_rotation.max_line;
    ctx.move_to(Z, Z);
    ctx.rel_line_to(
        trangle_for_rotation.width * percentage,
        trangle_for_rotation.height * percentage,
    );

    // rounded corner left
    let origin = (
        trangle_for_rotation.width + big_trangle.width,
        size.1 - big_trangle.height,
    );
    let angle_from_to = (
        from_angle(90. + 2. * big_trangle.top_angle),
        from_angle(90.),
    );
    ctx.arc_negative(origin.0, origin.1, radius, angle_from_to.0, angle_from_to.1);

    // next straight line
    let origin_x = origin.0;
    let line_length = size.0 - 2. * origin_x;
    ctx.rel_line_to(line_length, Z);

    // rounded corner right
    let origin = (size.0 - origin.0, origin.1);
    let angle_from_to = (
        from_angle(90.),
        from_angle(90. - 2. * big_trangle.top_angle),
    );
    ctx.arc_negative(origin.0, origin.1, radius, angle_from_to.0, angle_from_to.1);

    // final rotate line
    ctx.line_to(size.0, Z);

    if close_path {
        ctx.line_to(Z, Z);
        ctx.close_path();
    }

    let path = ctx.copy_path().unwrap();

    Ok(path)
}

fn new_a8_surface(size: (i32, i32)) -> ImageSurface {
    ImageSurface::create(cairo::Format::A8, size.0, size.1).unwrap()
}

struct DrawData {
    bar: ImageSurface,
    fg_mask: ImageSurface,
    bg_path: Path,
    bg_size: (f64, f64),
    normal_text_surf: ImageSurface,
}
impl DrawData {
    fn new_surface_bar(&self) -> (cairo::ImageSurface, cairo::Context) {
        let surf = new_surface((self.bar.width(), self.bar.height()));
        let ctx = cairo::Context::new(&surf).unwrap();
        (surf, ctx)
    }
    fn new_a8_surface_bar(&self) -> (cairo::ImageSurface, cairo::Context) {
        let surf = new_a8_surface((self.bar.width(), self.bar.height()));
        let ctx = cairo::Context::new(&surf).unwrap();
        (surf, ctx)
    }
    fn composite_split_mask(&self, ctx: &cairo::Context, conf: &DrawConfig, mask: &ImageSurface) {
        let fg_color = conf.fg_text_color.unwrap_or(conf.bg_color);
        let bg_color = conf.bg_text_color.unwrap_or(conf.fg_color);

        // Filled region: fg_color masked by `mask` and intersected with opaque geometric `fg_mask`.
        let (fg_part, fg_ctx) = self.new_surface_bar();
        cairo_set_color(&fg_ctx, fg_color);
        fg_ctx.mask_surface(mask, Z, Z).unwrap();
        fg_ctx.set_operator(cairo::Operator::DestIn);
        fg_ctx.set_source_surface(&self.fg_mask, Z, Z).unwrap();
        fg_ctx.paint().unwrap();

        // Unfilled region: bg_color masked by `mask` minus opaque geometric `fg_mask`.
        let (bg_part, bg_ctx) = self.new_surface_bar();
        cairo_set_color(&bg_ctx, bg_color);
        bg_ctx.mask_surface(mask, Z, Z).unwrap();
        bg_ctx.set_operator(cairo::Operator::DestOut);
        bg_ctx.set_source_surface(&self.fg_mask, Z, Z).unwrap();
        bg_ctx.paint().unwrap();

        ctx.set_source_surface(&bg_part, Z, Z).unwrap();
        ctx.paint().unwrap();
        ctx.set_source_surface(&fg_part, Z, Z).unwrap();
        ctx.paint().unwrap();
    }
    fn draw_text_on_ctx(&self, ctx: &cairo::Context, conf: &DrawConfig) {
        let normal_text_surf = &self.normal_text_surf;
        let text_start_pos = (
            ((self.bar.width() - normal_text_surf.width()) as f64 / 2.).floor(),
            ((self.bg_size.1 - normal_text_surf.height() as f64) / 2.).floor(),
        );

        let (text_mask, mask_ctx) = self.new_a8_surface_bar();
        mask_ctx
            .set_source_surface(normal_text_surf, text_start_pos.0, text_start_pos.1)
            .unwrap();
        mask_ctx.paint().unwrap();

        self.composite_split_mask(ctx, conf, &text_mask);
    }
    fn draw_overlay_on_ctx(
        &self,
        ctx: &cairo::Context,
        conf: &DrawConfig,
        overlay_mask: &ImageSurface,
        is_bottom: bool,
    ) {
        let offset_x = conf.border_width as f64;
        let (clipped_mask, mask_ctx) = self.new_a8_surface_bar();
        mask_ctx.save().unwrap();
        if is_bottom {
            mask_ctx.translate(self.bar.width() as f64 - offset_x, self.bg_size.1);
            mask_ctx.rotate(180.0_f64.to_radians());
            mask_ctx.append_path(&self.bg_path);
            mask_ctx.clip();
            mask_ctx.identity_matrix();
        } else {
            mask_ctx.translate(offset_x, Z);
            mask_ctx.append_path(&self.bg_path);
            mask_ctx.clip();
            mask_ctx.identity_matrix();
        }
        mask_ctx
            .set_source_surface(overlay_mask, offset_x, Z)
            .unwrap();
        mask_ctx.paint().unwrap();
        mask_ctx.restore().unwrap();

        self.composite_split_mask(ctx, conf, &clipped_mask);
    }
    fn rotate_fg_mask_bottom(&mut self, border_width: i32) {
        let (surf, ctx) = self.new_a8_surface_bar();
        ctx.rotate(180.0_f64.to_radians());
        ctx.translate(-surf.width() as f64, -surf.height() as f64);
        ctx.translate(Z, border_width as f64);
        ctx.set_source_surface(&self.fg_mask, Z, Z).unwrap();
        ctx.paint().unwrap();
        self.fg_mask = surf;
    }
}

fn make_draw_data(conf: &DrawConfig, progress: f64, is_forward: bool, with_text: bool) -> DrawData {
    let (surf, ctx) = conf.new_horizontal_surf();

    // bg
    let bg_size = (
        (conf.length - conf.border_width * 2) as f64,
        (conf.thickness - conf.border_width) as f64,
    );
    let radius = conf.radius;
    let bg_path = draw_slide_path(conf.obtuse_angle, radius, bg_size, true).unwrap();
    ctx.save().unwrap();
    ctx.translate(conf.border_width as f64, Z);
    ctx.append_path(&bg_path);
    cairo_set_color(&ctx, conf.bg_color);
    ctx.fill().unwrap();
    ctx.restore().unwrap();

    // fg: decouple geometric fill coverage [0.0, 1.0] from fg_color opacity and displayed progress.
    let fill_progress = progress.clamp(0.0, 1.0);
    let fg_mask = new_a8_surface((surf.width(), surf.height()));
    if fill_progress > 0.0 {
        let fg_size = ((bg_size.0 * fill_progress).ceil(), bg_size.1);
        let translate_x = match is_forward {
            true => -(bg_size.0 - fg_size.0),
            false => bg_size.0 - fg_size.0,
        };
        let fg_ctx = Context::new(&fg_mask).unwrap();
        fg_ctx.save().unwrap();
        fg_ctx.translate(conf.border_width as f64, Z);
        fg_ctx.append_path(&bg_path);
        fg_ctx.clip();
        fg_ctx.identity_matrix();
        fg_ctx.translate(conf.border_width as f64 + translate_x, Z);
        fg_ctx.append_path(&bg_path);
        fg_ctx.set_source_rgba(0.0, 0.0, 0.0, 1.0);
        fg_ctx.fill().unwrap();
        fg_ctx.restore().unwrap();

        cairo_set_color(&ctx, conf.fg_color);
        ctx.mask_surface(&fg_mask, Z, Z).unwrap();
    }

    // border
    let border_size = (
        (conf.length - conf.border_width) as f64,
        (conf.thickness as f64 - conf.border_width as f64 / 2.),
    );
    let radius = conf.radius + conf.border_width as f64 / 2.;
    let path = draw_slide_path(conf.obtuse_angle, radius, border_size, false).unwrap();
    ctx.save().unwrap();
    ctx.translate(conf.border_width as f64 / 2., Z);
    ctx.append_path(&path);
    cairo_set_color(&ctx, conf.border_color);
    ctx.set_line_width(conf.border_width as f64);
    ctx.stroke().unwrap();
    ctx.restore().unwrap();

    // text: display raw progress (e.g. 125.00% when volume > 100%)
    let normal_text_surf = if with_text {
        draw_text(progress, bg_size.1 as i32)
    } else {
        new_surface((1, 1))
    };

    DrawData {
        bar: surf,
        fg_mask,
        bg_path,
        bg_size,
        normal_text_surf,
    }
}

fn draw_top(conf: &DrawConfig, progress: f64) -> ImageSurface {
    let (surf, ctx) = conf.new_horizontal_surf();
    let draw_data = make_draw_data(conf, progress, true, true);

    ctx.set_source_surface(&draw_data.bar, Z, Z).unwrap();
    ctx.paint().unwrap();

    draw_data.draw_text_on_ctx(&ctx, conf);

    surf
}

fn draw_left(conf: &DrawConfig, progress: f64) -> ImageSurface {
    let top = draw_top(conf, progress);
    let (surf, ctx) = conf.new_vertical_surf();

    ctx.rotate(-90.0_f64.to_radians());
    ctx.translate(-surf.height() as f64, Z);

    ctx.set_source_surface(top, Z, Z).unwrap();
    ctx.paint().unwrap();

    surf
}

fn draw_right(conf: &DrawConfig, progress: f64) -> ImageSurface {
    let (surf, ctx) = conf.new_vertical_surf();
    let draw_data = make_draw_data(conf, progress, false, true);

    ctx.rotate(90.0_f64.to_radians());
    ctx.translate(Z, -conf.thickness as f64);

    ctx.set_source_surface(&draw_data.bar, Z, Z).unwrap();
    ctx.paint().unwrap();
    draw_data.draw_text_on_ctx(&ctx, conf);

    surf
}

fn draw_bottom(conf: &DrawConfig, progress: f64) -> ImageSurface {
    let (surf, ctx) = conf.new_horizontal_surf();
    let mut draw_data = make_draw_data(conf, progress, false, true);

    ctx.save().unwrap();
    ctx.rotate(180.0_f64.to_radians());
    ctx.translate(-surf.width() as f64, -surf.height() as f64);
    ctx.set_source_surface(&draw_data.bar, Z, Z).unwrap();
    ctx.paint().unwrap();
    ctx.restore().unwrap();

    draw_data.rotate_fg_mask_bottom(conf.border_width);

    ctx.translate(Z, conf.border_width as f64);
    draw_data.draw_text_on_ctx(&ctx, conf);

    surf
}

fn draw_top_overlay(conf: &DrawConfig, progress: f64, overlay_mask: &ImageSurface) -> ImageSurface {
    let (surf, ctx) = conf.new_horizontal_surf();
    let draw_data = make_draw_data(conf, progress, true, false);

    ctx.set_source_surface(&draw_data.bar, Z, Z).unwrap();
    ctx.paint().unwrap();

    draw_data.draw_overlay_on_ctx(&ctx, conf, overlay_mask, false);

    surf
}

fn draw_left_overlay(
    conf: &DrawConfig,
    progress: f64,
    overlay_mask: &ImageSurface,
) -> ImageSurface {
    let top = draw_top_overlay(conf, progress, overlay_mask);
    let (surf, ctx) = conf.new_vertical_surf();

    ctx.rotate(-90.0_f64.to_radians());
    ctx.translate(-surf.height() as f64, Z);

    ctx.set_source_surface(top, Z, Z).unwrap();
    ctx.paint().unwrap();

    surf
}

fn draw_right_overlay(
    conf: &DrawConfig,
    progress: f64,
    overlay_mask: &ImageSurface,
) -> ImageSurface {
    let (surf, ctx) = conf.new_vertical_surf();
    let draw_data = make_draw_data(conf, progress, false, false);

    ctx.rotate(90.0_f64.to_radians());
    ctx.translate(Z, -conf.thickness as f64);

    ctx.set_source_surface(&draw_data.bar, Z, Z).unwrap();
    ctx.paint().unwrap();
    draw_data.draw_overlay_on_ctx(&ctx, conf, overlay_mask, false);

    surf
}

fn draw_bottom_overlay(
    conf: &DrawConfig,
    progress: f64,
    overlay_mask: &ImageSurface,
) -> ImageSurface {
    let (surf, ctx) = conf.new_horizontal_surf();
    let mut draw_data = make_draw_data(conf, progress, false, false);

    ctx.save().unwrap();
    ctx.rotate(180.0_f64.to_radians());
    ctx.translate(-surf.width() as f64, -surf.height() as f64);
    ctx.set_source_surface(&draw_data.bar, Z, Z).unwrap();
    ctx.paint().unwrap();
    ctx.restore().unwrap();

    draw_data.rotate_fg_mask_bottom(conf.border_width);

    ctx.translate(Z, conf.border_width as f64);
    draw_data.draw_overlay_on_ctx(&ctx, conf, overlay_mask, true);

    surf
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::def::{
        shared::{CommonSize, NumOrRelative},
        widgets::slide::preset::Preset,
    };
    use util::color::parse_color;

    fn make_conf(edge: Anchor, fg_hex: &str, fg_text: &str, bg_text: &str) -> DrawConfig {
        let mut conf = SlideConfig {
            size: CommonSize {
                thickness: NumOrRelative::Num(40.0),
                length: NumOrRelative::Num(320.0),
            },
            border_width: 3,
            obtuse_angle: 120.0,
            radius: 11.5,
            bg_color: parse_color("#101925").unwrap(),
            fg_color: parse_color(fg_hex).unwrap(),
            border_color: parse_color("#18a558").unwrap(),
            fg_text_color: Some(parse_color(fg_text).unwrap()),
            bg_text_color: Some(parse_color(bg_text).unwrap()),
            redraw_only_on_internal_update: false,
            scroll_unit: 0.02,
            preset: Preset::default(),
        };
        conf.size.calculate_relative((1920, 1080), edge);
        DrawConfig::new(edge, &conf)
    }

    fn pixel_rgba(surf: &mut ImageSurface, x: i32, y: i32) -> (u8, u8, u8, u8) {
        let stride = surf.stride() as usize;
        let data = surf.data().unwrap();
        let idx = (y as usize) * stride + (x as usize) * 4;
        // Cairo ARGB32 on little-endian is stored as [B, G, R, A] (premultiplied).
        (data[idx + 2], data[idx + 1], data[idx], data[idx + 3])
    }

    fn solid_overlay_mask(size: (f64, f64)) -> ImageSurface {
        let surf = new_surface((size.0.ceil() as i32, size.1.ceil() as i32));
        let ctx = Context::new(&surf).unwrap();
        ctx.set_source_rgba(0.0, 0.0, 0.0, 1.0);
        ctx.paint().unwrap();
        surf
    }

    #[test]
    fn semi_transparent_fill_does_not_bleed_into_opaque_fg_or_bg_text_all_edges() {
        for edge in [Anchor::TOP, Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT] {
            for fg_hex in ["#18a558ff", "#18a558cc", "#18a55880"] {
                let conf = make_conf(edge, fg_hex, "#ff0000", "#0000ff");
                let mask = solid_overlay_mask(conf.inner_size());

                // 100% progress: interior overlay pixel must be pure opaque red regardless of fill alpha.
                let mut full = conf.draw_with_overlay(edge, 1.0, &mask);
                let center = (full.width() / 2, full.height() / 2);
                assert_eq!(
                    pixel_rgba(&mut full, center.0, center.1),
                    (255, 0, 0, 255),
                    "edge={edge:?} fg={fg_hex} p=1.0"
                );

                // 0% progress: interior overlay pixel must be pure opaque blue.
                let mut empty = conf.draw_with_overlay(edge, 0.0, &mask);
                assert_eq!(
                    pixel_rgba(&mut empty, center.0, center.1),
                    (0, 0, 255, 255),
                    "edge={edge:?} fg={fg_hex} p=0.0"
                );

                // 50% progress: filled half is pure red, unfilled half is pure blue.
                let mut half = conf.draw_with_overlay(edge, 0.5, &mask);
                let (filled_pt, unfilled_pt) = match edge {
                    Anchor::TOP | Anchor::BOTTOM => ((80, 20), (240, 20)),
                    Anchor::LEFT => ((20, 240), (20, 80)),
                    Anchor::RIGHT => ((20, 240), (20, 80)),
                    _ => unreachable!(),
                };
                assert_eq!(
                    pixel_rgba(&mut half, filled_pt.0, filled_pt.1),
                    (255, 0, 0, 255),
                    "edge={edge:?} fg={fg_hex} p=0.5 filled"
                );
                assert_eq!(
                    pixel_rgba(&mut half, unfilled_pt.0, unfilled_pt.1),
                    (0, 0, 255, 255),
                    "edge={edge:?} fg={fg_hex} p=0.5 unfilled"
                );
            }
        }
    }

    #[test]
    fn normal_draw_text_is_pure_fg_color_at_full_progress_under_semi_transparent_fill() {
        for fg_hex in ["#18a558ff", "#18a558cc", "#18a55880"] {
            let conf = make_conf(Anchor::TOP, fg_hex, "#ff0000", "#0000ff");
            let mut surf = conf.draw(1.0);
            let stride = surf.stride() as usize;
            let w = surf.width() as usize;
            let h = surf.height() as usize;
            let data = surf.data().unwrap();
            let mut pure_red_pixels = 0usize;
            for y in 4..(h - 4) {
                for x in 40..(w - 40) {
                    let idx = y * stride + x * 4;
                    if (data[idx + 2], data[idx + 1], data[idx], data[idx + 3]) == (255, 0, 0, 255)
                    {
                        pure_red_pixels += 1;
                    }
                }
            }
            assert!(
                pure_red_pixels > 50,
                "expected opaque red text pixels for fg={fg_hex}, got {pure_red_pixels}"
            );
        }
    }

    #[test]
    fn over_100_and_negative_progress_clamp_geometric_fill_on_all_edges() {
        for edge in [Anchor::TOP, Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT] {
            let conf = make_conf(edge, "#18a558cc", "#ff0000", "#0000ff");
            let mask = solid_overlay_mask(conf.inner_size());

            let mut p100 = conf.draw_with_overlay(edge, 1.0, &mask);
            let mut p125 = conf.draw_with_overlay(edge, 1.25, &mask);
            let mut p150 = conf.draw_with_overlay(edge, 1.50, &mask);
            assert_eq!(
                &*p100.data().unwrap(),
                &*p125.data().unwrap(),
                "125% fill must match 100% fill on {edge:?}"
            );
            assert_eq!(
                &*p100.data().unwrap(),
                &*p150.data().unwrap(),
                "150% fill must match 100% fill on {edge:?}"
            );

            let mut p0 = conf.draw_with_overlay(edge, 0.0, &mask);
            let mut pneg = conf.draw_with_overlay(edge, -0.35, &mask);
            assert_eq!(
                &*p0.data().unwrap(),
                &*pneg.data().unwrap(),
                "negative fill must match 0% fill on {edge:?}"
            );

            // Normal draw at 125% still displays real "125.00%" text (differs from 100.00%).
            let mut n100 = conf.draw(1.0);
            let mut n125 = conf.draw(1.25);
            assert_ne!(
                &*n100.data().unwrap(),
                &*n125.data().unwrap(),
                "normal draw must still display 125.00% instead of 100.00% on {edge:?}"
            );
        }
    }
}
