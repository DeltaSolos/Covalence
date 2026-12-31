//! Crisp 0px 2D vector mathematical function plotter shared by the live Wayland canvas
//! (`src/render/canvas.rs`) and WYSIWYG vector PDF export (`src/storage/exporter.rs`).

use std::fmt::Write as _;

use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke as SkiaStroke, Transform};

use crate::engine::math_eval::{sample_plot_curves, SampledPlotCurve};
use crate::model::{FontFamilyHint, MathPlotSpec, Point, Rect};
use crate::render::text::{draw_text_rgba, measure_text_width, FontAtlas};
use crate::render::theme::Theme;

/// Splits a unified `FillableField` bounding box (`outer`) into `(header_rect, plot_rect)`:
/// - `header_rect`: top band holding the rendered LaTeX equation (or live Insert-mode editor)
/// - `plot_rect`: lower band holding the 2D coordinate plot directly beneath the crisp divider
#[inline]
pub fn unified_plot_rects(outer: Rect) -> (Rect, Rect) {
    let min_h = (outer.h * 0.18).min(24.0);
    let max_h = (outer.h * 0.38).max(min_h);
    let header_h = (outer.h * 0.21).clamp(min_h, max_h);
    let header = Rect::new(outer.x, outer.y, outer.w, header_h);
    let plot = Rect::new(
        outer.x,
        outer.y + header_h,
        outer.w,
        (outer.h - header_h).max(1.0),
    );
    (header, plot)
}

/// Distinct high-contrast color palette for single and multi-curve plots (Light & Dark Invert).
pub fn plot_curve_color(index: usize, dark: bool) -> [u8; 4] {
    const LIGHT: [[u8; 4]; 6] = [
        [26, 95, 180, 255],  // Cobalt blue
        [192, 42, 54, 255],  // Crimson red
        [24, 134, 72, 255],  // Emerald green
        [124, 54, 184, 255], // Violet
        [196, 106, 16, 255], // Amber orange
        [16, 130, 146, 255], // Teal
    ];
    const DARK: [[u8; 4]; 6] = [
        [104, 178, 255, 255], // Sky blue
        [255, 118, 122, 255], // Coral red
        [94, 220, 142, 255],  // Mint green
        [196, 144, 255, 255], // Lavender
        [255, 182, 86, 255],  // Warm amber
        [88, 218, 228, 255],  // Cyan teal
    ];
    if dark {
        DARK[index % DARK.len()]
    } else {
        LIGHT[index % LIGHT.len()]
    }
}

/// Computes a clean human-readable tick spacing (`1, 2, 2.5, 5 * 10^k`) for `span`.
pub fn nice_tick_step(span: f64, target_ticks: usize) -> f64 {
    if !span.is_finite() || span <= 0.0 {
        return 1.0;
    }
    let raw = span / target_ticks.max(2) as f64;
    let mag = 10.0_f64.powf(raw.log10().floor());
    let norm = raw / mag;
    let mult = if norm <= 1.25 {
        1.0
    } else if norm <= 2.25 {
        2.0
    } else if norm <= 3.5 {
        2.5
    } else if norm <= 7.0 {
        5.0
    } else {
        10.0
    };
    (mult * mag).max(1e-9)
}

pub fn generate_ticks(lo: f64, hi: f64, step: f64) -> Vec<f64> {
    if !lo.is_finite() || !hi.is_finite() || hi <= lo || !step.is_finite() || step <= 0.0 {
        return Vec::new();
    }
    let k0 = (lo / step).ceil() as i64;
    let k1 = (hi / step).floor() as i64;
    if k1 < k0 || (k1 - k0) > 64 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((k1 - k0 + 1) as usize);
    for k in k0..=k1 {
        let mut v = k as f64 * step;
        if v.abs() < step * 1e-6 {
            v = 0.0;
        }
        out.push(v);
    }
    out
}

pub fn format_tick_label(v: f64) -> String {
    if v.abs() < 1e-9 {
        return "0".into();
    }
    if (v - v.round()).abs() < 1e-7 && v.abs() < 1e7 {
        return format!("{}", v.round() as i64);
    }
    let s = format!("{:.3}", v);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".into()
    } else {
        trimmed.to_string()
    }
}

fn skia_paint(rgba: [u8; 4]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
    p.anti_alias = true;
    p
}

fn draw_seg(pixmap: &mut Pixmap, a: Point, b: Point, color: [u8; 4], width: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(a.x, a.y);
    pb.line_to(b.x, b.y);
    if let Some(path) = pb.finish() {
        let paint = skia_paint(color);
        let stroke = SkiaStroke {
            width,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            ..SkiaStroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn fill_tri(pixmap: &mut Pixmap, p0: Point, p1: Point, p2: Point, color: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.move_to(p0.x, p0.y);
    pb.line_to(p1.x, p1.y);
    pb.line_to(p2.x, p2.y);
    pb.close();
    if let Some(path) = pb.finish() {
        let paint = skia_paint(color);
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

/// Renders the lower 2D coordinate plot band of a unified equation+plot `FillableField` onto `pixmap`.
#[allow(clippy::too_many_arguments)]
pub fn draw_math_plot_2d(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    expr_value: &str,
    spec: &MathPlotSpec,
    plot_rect: Rect,
    s: f32,
    sf: f32,
    dark: bool,
    theme: &Theme,
) {
    if plot_rect.w < 16.0 || plot_rect.h < 16.0 {
        return;
    }

    // Palette tailored cleanly to Light Paper vs Dark Invert
    let bg_col = if dark {
        let b = theme.paper_dark_bg();
        [
            b[0].saturating_add(6),
            b[1].saturating_add(6),
            b[2].saturating_add(8),
            245,
        ]
    } else {
        [252, 253, 255, 245]
    };
    let divider_col = if dark {
        [theme.border[0], theme.border[1], theme.border[2], 190]
    } else {
        [185, 192, 204, 210]
    };
    let grid_col = if dark {
        [210, 218, 232, 34]
    } else {
        [40, 52, 72, 32]
    };
    let axis_col = if dark {
        [218, 224, 236, 220]
    } else {
        [42, 48, 60, 225]
    };
    let tick_fg = if dark {
        [186, 194, 208, 230]
    } else {
        [72, 80, 96, 235]
    };

    // 1. Subtle 0px plot surface fill + top divider separating LaTeX header from coordinate plot
    if let Some(tr) = tiny_skia::Rect::from_xywh(plot_rect.x, plot_rect.y, plot_rect.w, plot_rect.h)
    {
        let paint = skia_paint(bg_col);
        pixmap.fill_rect(tr, &paint, Transform::identity(), None);
    }
    draw_seg(
        pixmap,
        Point::new(plot_rect.x, plot_rect.y),
        Point::new(plot_rect.right(), plot_rect.y),
        divider_col,
        (1.0 * sf).max(1.0),
    );

    // 2. Sample curve(s) with discontinuity / vertical asymptote splitting
    let num_samples = (plot_rect.w * 0.85).round().clamp(160.0, 520.0) as usize;
    let sampled = sample_plot_curves(
        expr_value,
        spec.x_min,
        spec.x_max,
        spec.y_min,
        spec.y_max,
        num_samples,
    );
    let (curves, y_min, y_max) = match sampled {
        Some(v) => v,
        None => (
            Vec::new(),
            spec.y_min.unwrap_or(-5.0),
            spec.y_max.unwrap_or(5.0),
        ),
    };

    let x_min = spec.x_min;
    let x_max = spec.x_max;
    let x_span = (x_max - x_min).max(1e-6);
    let y_span = (y_max - y_min).max(1e-6);

    // Inner plotting viewport inside `plot_rect`
    let pad_l = (24.0 * s).clamp(14.0 * sf, 32.0 * sf);
    let pad_r = (12.0 * s).clamp(8.0 * sf, 18.0 * sf);
    let pad_t = (12.0 * s).clamp(8.0 * sf, 18.0 * sf);
    let pad_b = (18.0 * s).clamp(12.0 * sf, 24.0 * sf);
    let inner = Rect::new(
        plot_rect.x + pad_l,
        plot_rect.y + pad_t,
        (plot_rect.w - pad_l - pad_r).max(12.0),
        (plot_rect.h - pad_t - pad_b).max(12.0),
    );

    let map_x = |x: f64| -> f32 { inner.x + ((x - x_min) / x_span) as f32 * inner.w };
    let map_y = |y: f64| -> f32 { inner.bottom() - ((y - y_min) / y_span) as f32 * inner.h };

    // 3. Crisp coordinate gridlines
    let x_target = ((inner.w / (44.0 * sf)).floor() as usize).clamp(3, 10);
    let y_target = ((inner.h / (36.0 * sf)).floor() as usize).clamp(3, 8);
    let x_step = nice_tick_step(x_span, x_target);
    let y_step = nice_tick_step(y_span, y_target);
    let x_ticks = generate_ticks(x_min, x_max, x_step);
    let y_ticks = generate_ticks(y_min, y_max, y_step);

    let grid_w = (0.85 * sf).max(0.75);
    if spec.show_grid {
        for &tx in &x_ticks {
            let sx = map_x(tx).round() + 0.5;
            if sx >= inner.x && sx <= inner.right() {
                draw_seg(
                    pixmap,
                    Point::new(sx, inner.y),
                    Point::new(sx, inner.bottom()),
                    grid_col,
                    grid_w,
                );
            }
        }
        for &ty in &y_ticks {
            let sy = map_y(ty).round() + 0.5;
            if sy >= inner.y && sy <= inner.bottom() {
                draw_seg(
                    pixmap,
                    Point::new(inner.x, sy),
                    Point::new(inner.right(), sy),
                    grid_col,
                    grid_w,
                );
            }
        }
    }

    // 4. Axes (at 0 when visible, else along inner frame border) + crisp arrowheads + tick labels
    let has_y_zero = y_min <= 0.0 && y_max >= 0.0;
    let has_x_zero = x_min <= 0.0 && x_max >= 0.0;
    let x_axis_y = if has_y_zero {
        map_y(0.0).clamp(inner.y, inner.bottom())
    } else {
        inner.bottom()
    };
    let y_axis_x = if has_x_zero {
        map_x(0.0).clamp(inner.x, inner.right())
    } else {
        inner.x
    };

    let axis_w = (1.15 * sf).max(1.0);
    // Horizontal x-axis
    draw_seg(
        pixmap,
        Point::new(inner.x, x_axis_y),
        Point::new(inner.right(), x_axis_y),
        axis_col,
        axis_w,
    );
    // Vertical y-axis
    draw_seg(
        pixmap,
        Point::new(y_axis_x, inner.bottom()),
        Point::new(y_axis_x, inner.y),
        axis_col,
        axis_w,
    );

    // Arrowheads
    let ah = (5.0 * sf).clamp(3.5, 8.0);
    let aw = ah * 0.55;
    fill_tri(
        pixmap,
        Point::new(inner.right() + ah * 0.4, x_axis_y),
        Point::new(inner.right() - ah * 0.7, x_axis_y - aw),
        Point::new(inner.right() - ah * 0.7, x_axis_y + aw),
        axis_col,
    );
    fill_tri(
        pixmap,
        Point::new(y_axis_x, inner.y - ah * 0.4),
        Point::new(y_axis_x - aw, inner.y + ah * 0.7),
        Point::new(y_axis_x + aw, inner.y + ah * 0.7),
        axis_col,
    );

    // Axis ticks (marks drawn before curves; numeric labels drawn AFTER curves with an opaque
    // paper-colored halo pad so curves like `1/x` never obscure tick numerals!)
    let tick_px = (7.8 * s).clamp(6.5 * sf, 10.5 * sf);
    let (asc, desc, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, tick_px);
    let tick_len = (3.2 * sf).max(2.5);

    for &tx in &x_ticks {
        let sx = map_x(tx);
        if sx < inner.x + 2.0 * sf || sx > inner.right() - ah - 2.0 * sf {
            continue;
        }
        draw_seg(
            pixmap,
            Point::new(sx, x_axis_y - tick_len * 0.5),
            Point::new(sx, x_axis_y + tick_len),
            axis_col,
            axis_w * 0.85,
        );
    }
    for &ty in &y_ticks {
        let sy = map_y(ty);
        if sy < inner.y + ah + 2.0 * sf || sy > inner.bottom() - 2.0 * sf {
            continue;
        }
        draw_seg(
            pixmap,
            Point::new(y_axis_x - tick_len, sy),
            Point::new(y_axis_x + tick_len * 0.5, sy),
            axis_col,
            axis_w * 0.85,
        );
    }

    // 5. Crisp anti-aliased vector curve(s)
    if curves.is_empty() {
        let hint = "Enter f(x) to plot";
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, hint, tick_px * 1.1);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            hint,
            inner.x + (inner.w - tw) * 0.5,
            inner.y + (inner.h + asc) * 0.5,
            tick_px * 1.1,
            tick_fg,
        );
    } else {
        let curve_w = (1.85 * s).clamp(1.25 * sf, 3.2 * sf);
        let curve_stroke = SkiaStroke {
            width: curve_w,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..SkiaStroke::default()
        };

        for (ci, curve) in curves.iter().enumerate() {
            let col = plot_curve_color(ci, dark);
            let paint = skia_paint(col);
            let mut pb = PathBuilder::new();
            let mut any = false;
            for seg in &curve.segments {
                if seg.len() < 2 {
                    continue;
                }
                pb.move_to(map_x(seg[0].0), map_y(seg[0].1));
                for &(x, y) in &seg[1..] {
                    pb.line_to(map_x(x), map_y(y));
                }
                any = true;
            }
            if any {
                if let Some(path) = pb.finish() {
                    pixmap.stroke_path(&path, &paint, &curve_stroke, Transform::identity(), None);
                }
            }
        }
    }

    // 6. Axis tick numerals & `x`/`y` labels drawn AFTER curves with an opaque paper-colored halo
    // pad so plotted branches NEVER paint over tick labels (e.g. `y = 1/x` near `-4`)!
    let halo_col = [bg_col[0], bg_col[1], bg_col[2], 248];
    let halo_px = 2.0 * sf;
    let halo_py = 1.0 * sf;
    let desc_abs = desc.abs().max(tick_px * 0.20);

    for &tx in &x_ticks {
        let sx = map_x(tx);
        if sx < inner.x + 2.0 * sf || sx > inner.right() - ah - 2.0 * sf {
            continue;
        }
        if has_x_zero && has_y_zero && (sx - y_axis_x).abs() < 12.0 * sf {
            continue;
        }
        let lbl = format_tick_label(tx);
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, &lbl, tick_px);
        let lx = (sx - tw * 0.5).clamp(plot_rect.x + 2.0 * sf, plot_rect.right() - tw - 2.0 * sf);
        let ly = if x_axis_y + tick_len + asc + 2.0 * sf <= plot_rect.bottom() - 1.5 * sf {
            x_axis_y + tick_len + asc + 1.0 * sf
        } else {
            x_axis_y - tick_len - 2.0 * sf
        };
        if let Some(hr) = tiny_skia::Rect::from_xywh(
            lx - halo_px,
            ly - asc - halo_py,
            tw + halo_px * 2.0,
            asc + desc_abs + halo_py * 2.0,
        ) {
            let hp = skia_paint(halo_col);
            pixmap.fill_rect(hr, &hp, Transform::identity(), None);
        }
        let mut pm = pixmap.as_mut();
        draw_text_rgba(&mut pm, font_atlas, FontFamilyHint::Sans, &lbl, lx, ly, tick_px, tick_fg);
    }

    for &ty in &y_ticks {
        let sy = map_y(ty);
        if sy < inner.y + ah + 2.0 * sf || sy > inner.bottom() - 2.0 * sf {
            continue;
        }
        if has_x_zero && has_y_zero && (sy - x_axis_y).abs() < 10.0 * sf {
            continue;
        }
        let lbl = format_tick_label(ty);
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, &lbl, tick_px);
        let lx = if y_axis_x - tick_len - tw - 2.5 * sf >= plot_rect.x + 2.0 * sf {
            y_axis_x - tick_len - tw - 2.5 * sf
        } else {
            y_axis_x + tick_len + 2.5 * sf
        };
        let ly = (sy + asc * 0.38).clamp(plot_rect.y + asc + 1.0 * sf, plot_rect.bottom() - 2.0 * sf);
        if let Some(hr) = tiny_skia::Rect::from_xywh(
            lx - halo_px,
            ly - asc - halo_py,
            tw + halo_px * 2.0,
            asc + desc_abs + halo_py * 2.0,
        ) {
            let hp = skia_paint(halo_col);
            pixmap.fill_rect(hr, &hp, Transform::identity(), None);
        }
        let mut pm = pixmap.as_mut();
        draw_text_rgba(&mut pm, font_atlas, FontFamilyHint::Sans, &lbl, lx, ly, tick_px, tick_fg);
    }

    {
        let mut pm = pixmap.as_mut();
        let xw = measure_text_width(font_atlas, FontFamilyHint::Serif, "x", tick_px * 1.08);
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Serif,
            "x",
            (inner.right() - xw).min(plot_rect.right() - xw - 2.0 * sf),
            (x_axis_y - aw - 2.5 * sf).max(plot_rect.y + asc + 1.0 * sf),
            tick_px * 1.08,
            axis_col,
        );
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Serif,
            "y",
            (y_axis_x + aw + 3.0 * sf).min(plot_rect.right() - 10.0 * sf),
            (inner.y + asc).min(plot_rect.bottom() - 2.0 * sf),
            tick_px * 1.08,
            axis_col,
        );
    }

    // 7. Compact 0px legend pill when plotting 2+ curves
    if curves.len() >= 2 && inner.w >= 110.0 * sf && inner.h >= 60.0 * sf {
        draw_plot_legend(pixmap, font_atlas, &curves, inner, dark, tick_px, sf);
    }
}

fn draw_plot_legend(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    curves: &[SampledPlotCurve],
    inner: Rect,
    dark: bool,
    tick_px: f32,
    sf: f32,
) {
    let pad = 4.0 * sf;
    let sw = 10.0 * sf;
    let row_h = (tick_px + 3.5 * sf).max(11.0 * sf);
    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, tick_px);
    let labels: Vec<String> = curves
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let t = c.label.trim();
            if t.len() <= 14 {
                t.to_string()
            } else {
                format!("f{}(x)", i + 1)
            }
        })
        .collect();
    let max_tw = labels
        .iter()
        .map(|l| measure_text_width(font_atlas, FontFamilyHint::Sans, l, tick_px))
        .fold(0.0_f32, f32::max);
    let box_w = (pad * 2.0 + sw + 4.0 * sf + max_tw).min(inner.w * 0.45);
    let box_h = pad * 2.0 + row_h * labels.len() as f32;
    let bx = inner.right() - box_w - 4.0 * sf;
    let by = inner.y + 4.0 * sf;
    let lbg = if dark {
        [24, 28, 36, 224]
    } else {
        [255, 255, 255, 228]
    };
    let lbd = if dark {
        [100, 110, 128, 190]
    } else {
        [170, 178, 192, 200]
    };
    let lfg = if dark {
        [232, 236, 244, 255]
    } else {
        [28, 34, 44, 255]
    };
    if let Some(r) = tiny_skia::Rect::from_xywh(bx, by, box_w, box_h) {
        let p = skia_paint(lbg);
        pixmap.fill_rect(r, &p, Transform::identity(), None);
        let mut pb = PathBuilder::new();
        pb.move_to(bx, by);
        pb.line_to(bx + box_w, by);
        pb.line_to(bx + box_w, by + box_h);
        pb.line_to(bx, by + box_h);
        pb.close();
        if let Some(path) = pb.finish() {
            let sp = skia_paint(lbd);
            let st = SkiaStroke {
                width: (0.8 * sf).max(0.75),
                ..SkiaStroke::default()
            };
            pixmap.stroke_path(&path, &sp, &st, Transform::identity(), None);
        }
    }
    for (ci, lbl) in labels.iter().enumerate() {
        let ry = by + pad + ci as f32 * row_h;
        let cy = ry + row_h * 0.5;
        draw_seg(
            pixmap,
            Point::new(bx + pad, cy),
            Point::new(bx + pad + sw, cy),
            plot_curve_color(ci, dark),
            (2.0 * sf).max(1.5),
        );
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            lbl,
            bx + pad + sw + 4.0 * sf,
            ry + (row_h + asc) * 0.5 - 1.0 * sf,
            tick_px,
            lfg,
        );
    }
}

/// Emits 100% sharp native PDF vector commands for the 2D coordinate plot band of a unified
/// equation+plot `FillableField` (divider, gridlines, axes + arrowheads, numeric tick labels,
/// vector curve polylines clipped to the inner box, and optional multi-curve legend).
#[allow(clippy::too_many_arguments)]
pub fn emit_math_plot_pdf_vectors(
    out: &mut String,
    expr_value: &str,
    spec: &MathPlotSpec,
    plot_pt: Rect,
    to_pdf_xy: impl Fn(f32, f32) -> (f32, f32),
    dark: bool,
) {
    if plot_pt.w < 12.0 || plot_pt.h < 12.0 {
        return;
    }

    let sampled = sample_plot_curves(
        expr_value,
        spec.x_min,
        spec.x_max,
        spec.y_min,
        spec.y_max,
        280,
    );
    let (curves, y_min, y_max) = match sampled {
        Some(v) => v,
        None => (
            Vec::new(),
            spec.y_min.unwrap_or(-5.0),
            spec.y_max.unwrap_or(5.0),
        ),
    };

    let x_min = spec.x_min;
    let x_max = spec.x_max;
    let x_span = (x_max - x_min).max(1e-6);
    let y_span = (y_max - y_min).max(1e-6);

    let pad_l = 22.0_f32.min(plot_pt.w * 0.18);
    let pad_r = 10.0_f32.min(plot_pt.w * 0.10);
    let pad_t = 10.0_f32.min(plot_pt.h * 0.12);
    let pad_b = 16.0_f32.min(plot_pt.h * 0.18);
    let inner = Rect::new(
        plot_pt.x + pad_l,
        plot_pt.y + pad_t,
        (plot_pt.w - pad_l - pad_r).max(8.0),
        (plot_pt.h - pad_t - pad_b).max(8.0),
    );

    let map_x = |x: f64| -> f32 { inner.x + ((x - x_min) / x_span) as f32 * inner.w };
    let map_y = |y: f64| -> f32 { inner.bottom() - ((y - y_min) / y_span) as f32 * inner.h };

    let rgb_str = |c: [u8; 4]| -> (f32, f32, f32) {
        (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0)
    };
    let (bg_r, bg_g, bg_b) = if dark {
        (0.14, 0.15, 0.18)
    } else {
        (0.988, 0.992, 1.0)
    };
    let (div_r, div_g, div_b) = if dark {
        (0.45, 0.48, 0.54)
    } else {
        (0.72, 0.75, 0.80)
    };
    let (grid_r, grid_g, grid_b) = if dark {
        (0.26, 0.28, 0.33)
    } else {
        (0.87, 0.89, 0.92)
    };
    let (ax_r, ax_g, ax_b) = if dark {
        (0.84, 0.87, 0.92)
    } else {
        (0.16, 0.19, 0.24)
    };
    let (tk_r, tk_g, tk_b) = if dark {
        (0.72, 0.76, 0.82)
    } else {
        (0.28, 0.31, 0.38)
    };

    out.push_str("q\n");

    // 1. Subtle plot background + crisp top divider + outer frame
    let (px0, py_bot) = to_pdf_xy(plot_pt.x, plot_pt.bottom());
    let (px1, py_top) = to_pdf_xy(plot_pt.right(), plot_pt.y);
    let _ = writeln!(
        out,
        "{bg_r:.3} {bg_g:.3} {bg_b:.3} rg {:.3} {:.3} {:.3} {:.3} re f",
        px0,
        py_bot,
        px1 - px0,
        py_top - py_bot
    );
    let _ = writeln!(
        out,
        "{div_r:.3} {div_g:.3} {div_b:.3} RG 0.75 w {:.3} {:.3} m {:.3} {:.3} l S",
        px0, py_top, px1, py_top
    );

    // 2. Gridlines
    let x_target = ((inner.w / 42.0).floor() as usize).clamp(3, 10);
    let y_target = ((inner.h / 32.0).floor() as usize).clamp(3, 8);
    let x_step = nice_tick_step(x_span, x_target);
    let y_step = nice_tick_step(y_span, y_target);
    let x_ticks = generate_ticks(x_min, x_max, x_step);
    let y_ticks = generate_ticks(y_min, y_max, y_step);

    if spec.show_grid {
        let _ = writeln!(out, "{grid_r:.3} {grid_g:.3} {grid_b:.3} RG 0.45 w");
        for &tx in &x_ticks {
            let sx = map_x(tx);
            let (gx, gy0) = to_pdf_xy(sx, inner.bottom());
            let (_, gy1) = to_pdf_xy(sx, inner.y);
            let _ = writeln!(out, "{gx:.3} {gy0:.3} m {gx:.3} {gy1:.3} l S");
        }
        for &ty in &y_ticks {
            let sy = map_y(ty);
            let (gx0, gy) = to_pdf_xy(inner.x, sy);
            let (gx1, _) = to_pdf_xy(inner.right(), sy);
            let _ = writeln!(out, "{gx0:.3} {gy:.3} m {gx1:.3} {gy:.3} l S");
        }
    }

    // 3. Axes + arrowheads
    let has_y_zero = y_min <= 0.0 && y_max >= 0.0;
    let has_x_zero = x_min <= 0.0 && x_max >= 0.0;
    let x_axis_y = if has_y_zero {
        map_y(0.0).clamp(inner.y, inner.bottom())
    } else {
        inner.bottom()
    };
    let y_axis_x = if has_x_zero {
        map_x(0.0).clamp(inner.x, inner.right())
    } else {
        inner.x
    };

    let (xal0, xal_y) = to_pdf_xy(inner.x, x_axis_y);
    let (xal1, _) = to_pdf_xy(inner.right(), x_axis_y);
    let (yal_x, yal0) = to_pdf_xy(y_axis_x, inner.bottom());
    let (_, yal1) = to_pdf_xy(y_axis_x, inner.y);
    let _ = writeln!(
        out,
        "{ax_r:.3} {ax_g:.3} {ax_b:.3} RG {ax_r:.3} {ax_g:.3} {ax_b:.3} rg 0.9 w\n\
         {xal0:.3} {xal_y:.3} m {xal1:.3} {xal_y:.3} l S\n\
         {yal_x:.3} {yal0:.3} m {yal_x:.3} {yal1:.3} l S"
    );
    let ah = 4.2_f32;
    let aw = 2.3_f32;
    let _ = writeln!(
        out,
        "{:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l h f\n\
         {:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l h f",
        xal1 + ah * 0.35,
        xal_y,
        xal1 - ah * 0.7,
        xal_y + aw,
        xal1 - ah * 0.7,
        xal_y - aw,
        yal_x,
        yal1 + ah * 0.35,
        yal_x - aw,
        yal1 - ah * 0.7,
        yal_x + aw,
        yal1 - ah * 0.7
    );

    // 4. Tick marks (emitted before curves)
    for &tx in &x_ticks {
        let sx = map_x(tx);
        if sx < inner.x + 2.0 || sx > inner.right() - ah - 2.0 {
            continue;
        }
        let (txp, typ) = to_pdf_xy(sx, x_axis_y);
        let _ = writeln!(out, "{txp:.3} {:.3} m {txp:.3} {:.3} l S", typ - 2.5, typ + 1.5);
    }
    for &ty in &y_ticks {
        let sy = map_y(ty);
        if sy < inner.y + ah + 2.0 || sy > inner.bottom() - 2.0 {
            continue;
        }
        let (txp, typ) = to_pdf_xy(y_axis_x, sy);
        let _ = writeln!(out, "{:.3} {typ:.3} m {:.3} {typ:.3} l S", txp - 2.5, txp + 1.5);
    }

    // 5. Clipped vector curve paths
    let (ix0, iy_bot) = to_pdf_xy(inner.x, inner.bottom());
    let (ix1, iy_top) = to_pdf_xy(inner.right(), inner.y);
    let _ = writeln!(
        out,
        "q {:.3} {:.3} {:.3} {:.3} re W n 1 J 1 j 1.5 w",
        ix0,
        iy_bot,
        ix1 - ix0,
        iy_top - iy_bot
    );
    for (ci, curve) in curves.iter().enumerate() {
        let (cr, cg, cb) = rgb_str(plot_curve_color(ci, dark));
        let _ = writeln!(out, "{cr:.3} {cg:.3} {cb:.3} RG");
        for seg in &curve.segments {
            if seg.len() < 2 {
                continue;
            }
            let (sx0, sy0) = to_pdf_xy(map_x(seg[0].0), map_y(seg[0].1));
            let _ = write!(out, "{sx0:.3} {sy0:.3} m");
            for &(x, y) in &seg[1..] {
                let (sx, sy) = to_pdf_xy(map_x(x), map_y(y));
                let _ = write!(out, " {sx:.3} {sy:.3} l");
            }
            out.push_str(" S\n");
        }
    }
    out.push_str("Q\n"); // end clip

    // 6. Numeric tick labels & `x`/`y` axis labels drawn AFTER curves with opaque background pads
    // so curves never paint over tick numerals!
    let tick_pt = 6.8_f32;
    for &tx in &x_ticks {
        let sx = map_x(tx);
        if sx < inner.x + 2.0 || sx > inner.right() - ah - 2.0 {
            continue;
        }
        if has_x_zero && has_y_zero && (sx - y_axis_x).abs() < 11.0 {
            continue;
        }
        let (txp, typ) = to_pdf_xy(sx, x_axis_y);
        let lbl = format_tick_label(tx);
        let tw = lbl.len() as f32 * tick_pt * 0.54;
        let lx = txp - tw * 0.5;
        let ly = (typ - tick_pt - 2.8).max(py_bot + 1.5);
        let _ = writeln!(
            out,
            "{bg_r:.3} {bg_g:.3} {bg_b:.3} rg {:.2} {:.2} {:.2} {:.2} re f\n\
             {tk_r:.3} {tk_g:.3} {tk_b:.3} rg BT 0 Tr /CovSans {tick_pt:.2} Tf 1 0 0 1 {lx:.2} {ly:.2} Tm ({lbl}) Tj ET",
            lx - 1.5,
            ly - 1.2,
            tw + 3.0,
            tick_pt + 2.0
        );
    }
    for &ty in &y_ticks {
        let sy = map_y(ty);
        if sy < inner.y + ah + 2.0 || sy > inner.bottom() - 2.0 {
            continue;
        }
        if has_x_zero && has_y_zero && (sy - x_axis_y).abs() < 9.0 {
            continue;
        }
        let (txp, typ) = to_pdf_xy(y_axis_x, sy);
        let lbl = format_tick_label(ty);
        let tw = lbl.len() as f32 * tick_pt * 0.54;
        let lx = if txp - tw - 4.0 >= px0 + 1.5 {
            txp - tw - 4.0
        } else {
            txp + 4.0
        };
        let ly = typ - tick_pt * 0.32;
        let _ = writeln!(
            out,
            "{bg_r:.3} {bg_g:.3} {bg_b:.3} rg {:.2} {:.2} {:.2} {:.2} re f\n\
             {tk_r:.3} {tk_g:.3} {tk_b:.3} rg BT 0 Tr /CovSans {tick_pt:.2} Tf 1 0 0 1 {lx:.2} {ly:.2} Tm ({lbl}) Tj ET",
            lx - 1.5,
            ly - 1.2,
            tw + 3.0,
            tick_pt + 2.0
        );
    }
    let _ = writeln!(
        out,
        "{ax_r:.3} {ax_g:.3} {ax_b:.3} rg\n\
         BT 0 Tr /CovSerif 7.5 Tf 1 0 0 1 {:.2} {:.2} Tm (x) Tj ET\n\
         BT 0 Tr /CovSerif 7.5 Tf 1 0 0 1 {:.2} {:.2} Tm (y) Tj ET",
        xal1 - 5.0,
        xal_y + 4.0,
        yal_x + 4.5,
        yal1 - 6.0
    );

    out.push_str("Q\n");
}
