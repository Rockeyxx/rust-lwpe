//! Font loading (`fontdue`) and RGBA glyph rasterization for WE `Text` objects (`CText`).

use crate::scene::Assets;
use fontdue::{Font, FontSettings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VAlign {
    Top,
    Center,
    Bottom,
}

#[derive(Clone, Debug)]
pub struct TextSpec {
    pub font_path: String,
    pub point_size: f32,
    pub halign: HAlign,
    pub valign: VAlign,
    pub padding: [f32; 2],
    pub limit_width: bool,
    pub opaque_bg: bool,
    pub bg_color: [f32; 3],
    pub initial_size: [f32; 2],
}

const SYSTEM_FONTS: &[&str] = &[
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/gnu-free/FreeSans.ttf",
];

pub fn load_font(assets: &Assets, font_path: &str) -> Option<Font> {
    if !font_path.is_empty() && !font_path.starts_with("systemfont_") {
        if let Some(bytes) = assets.read(font_path) {
            if let Ok(f) = Font::from_bytes(bytes, FontSettings::default()) {
                return Some(f);
            }
        }
    }
    for p in SYSTEM_FONTS {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(f) = Font::from_bytes(bytes, FontSettings::default()) {
                return Some(f);
            }
        }
    }
    None
}

fn measure_line(font: &Font, line: &str, px: f32) -> f32 {
    let mut w = 0.0f32;
    let mut prev: Option<char> = None;
    for ch in line.chars() {
        if let Some(p) = prev {
            w += font.horizontal_kern(p, ch, px).unwrap_or(0.0);
        }
        w += font.metrics(ch, px).advance_width;
        prev = Some(ch);
    }
    w
}

fn wrap_lines(font: &Font, text: &str, px: f32, max_w: Option<f32>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let Some(limit) = max_w else {
            out.push(raw.to_string());
            continue;
        };
        if raw.is_empty() || measure_line(font, raw, px) <= limit {
            out.push(raw.to_string());
            continue;
        }
        let mut cur = String::new();
        for word in raw.split_inclusive(' ') {
            let cand = format!("{cur}{word}");
            if !cur.is_empty() && measure_line(font, cand.trim_end(), px) > limit {
                out.push(cur.trim_end().to_string());
                cur = word.trim_start().to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() || out.is_empty() {
            out.push(cur.trim_end().to_string());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

pub fn rasterize(font: Option<&Font>, spec: &TextSpec, text: &str) -> (u32, u32, Vec<u8>) {
    let Some(font) = font else {
        return (4, 4, vec![0; 64]);
    };
    if text.is_empty() && !spec.opaque_bg {
        return (4, 4, vec![0; 64]);
    }
    let px = (spec.point_size * (300.0 / 72.0)).clamp(6.0, 512.0);
    let pad_x = spec.padding[0].max(0.0);
    let pad_y = spec.padding[1].max(0.0);
    let wrap_w = if spec.limit_width && spec.initial_size[0] > 2.0 * pad_x + 4.0 {
        Some(spec.initial_size[0] - 2.0 * pad_x)
    } else {
        None
    };

    let lines = wrap_lines(font, text, px, wrap_w);
    let (ascent, descent, line_gap) = match font.horizontal_line_metrics(px) {
        Some(lm) => (lm.ascent, lm.descent, lm.line_gap),
        None => (px * 0.85, -px * 0.2, px * 0.05),
    };
    let line_h = (ascent - descent + line_gap).ceil().max(px * 1.15);

    let widths: Vec<f32> = lines.iter().map(|l| measure_line(font, l, px)).collect();
    let max_w = widths.iter().copied().fold(0.0f32, f32::max);
    let content_h = lines.len() as f32 * line_h;

    let min_w = if spec.halign != HAlign::Center { spec.initial_size[0] } else { 4.0 };
    let min_h = if spec.valign != VAlign::Center { spec.initial_size[1] } else { 4.0 };
    let w = (max_w.ceil() + 2.0 * pad_x).max(min_w).clamp(4.0, 4096.0).round() as u32;
    let h = (content_h.ceil() + 2.0 * pad_y).max(min_h).clamp(4.0, 4096.0).round() as u32;

    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let bg_r = (spec.bg_color[0].clamp(0.0, 1.0) * 255.0).round() as u8;
    let bg_g = (spec.bg_color[1].clamp(0.0, 1.0) * 255.0).round() as u8;
    let bg_b = (spec.bg_color[2].clamp(0.0, 1.0) * 255.0).round() as u8;
    for px_out in rgba.chunks_exact_mut(4) {
        if spec.opaque_bg {
            px_out.copy_from_slice(&[bg_r, bg_g, bg_b, 255]);
        } else {
            px_out.copy_from_slice(&[255, 255, 255, 0]);
        }
    }

    let block_top = match spec.valign {
        VAlign::Top => pad_y,
        VAlign::Center => 0.5 * (h as f32 - content_h),
        VAlign::Bottom => h as f32 - pad_y - content_h,
    };

    for (li, (line, &lw)) in lines.iter().zip(widths.iter()).enumerate() {
        let mut pen_x = match spec.halign {
            HAlign::Left => pad_x,
            HAlign::Center => 0.5 * (w as f32 - lw),
            HAlign::Right => w as f32 - pad_x - lw,
        };
        let baseline_y = (block_top + li as f32 * line_h + ascent).round() as i32;
        let mut prev: Option<char> = None;

        for ch in line.chars() {
            if let Some(p) = prev {
                pen_x += font.horizontal_kern(p, ch, px).unwrap_or(0.0);
            }
            let (m, cov) = font.rasterize(ch, px);
            let gx = pen_x.round() as i32 + m.xmin;
            let gy = baseline_y - m.ymin - m.height as i32;

            for row in 0..m.height {
                let dy = gy + row as i32;
                if dy < 0 || dy >= h as i32 {
                    continue;
                }
                for col in 0..m.width {
                    let dx = gx + col as i32;
                    if dx < 0 || dx >= w as i32 {
                        continue;
                    }
                    let c = cov[row * m.width + col];
                    if c == 0 {
                        continue;
                    }
                    let o = ((dy as u32 * w + dx as u32) * 4) as usize;
                    if spec.opaque_bg {
                        let a = c as u16;
                        let inv = 255 - a;
                        rgba[o] = ((255 * a + rgba[o] as u16 * inv) / 255) as u8;
                        rgba[o + 1] = ((255 * a + rgba[o + 1] as u16 * inv) / 255) as u8;
                        rgba[o + 2] = ((255 * a + rgba[o + 2] as u16 * inv) / 255) as u8;
                        rgba[o + 3] = 255;
                    } else {
                        rgba[o + 3] = rgba[o + 3].max(c);
                    }
                }
            }
            pen_x += m.advance_width;
            prev = Some(ch);
        }
    }

    (w, h, rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws_assets(wid: &str) -> Option<Assets> {
        let dir = crate::ctl::workshop().unwrap_or_default().join(wid);
        let we = crate::ctl::assets().unwrap_or_default();
        dir.exists().then(|| Assets::open(&dir, we.exists().then_some(we)).ok()).flatten()
    }

    #[test]
    fn load_and_rasterize_workshop_fonts() {
        let Some(a) = ws_assets("3451208575") else { return };
        let font = load_font(&a, "fonts/workshop/2981960200/Anurati-Regular.otf").expect("Anurati");
        let spec = TextSpec {
            font_path: "fonts/workshop/2981960200/Anurati-Regular.otf".into(),
            point_size: 32.0,
            halign: HAlign::Center,
            valign: VAlign::Center,
            padding: [32.0, 32.0],
            limit_width: false,
            opaque_bg: false,
            bg_color: [0.0; 3],
            initial_size: [368.0, 224.0],
        };
        let (w1, h1, p1) = rasterize(Some(&font), &spec, "TUESDAY");
        assert!(w1 > 100 && (150..=260).contains(&h1), "got {w1}x{h1}");
        assert_eq!(p1.len(), (w1 * h1 * 4) as usize);
        assert!(p1.chunks_exact(4).any(|px| px[3] > 200), "no inked glyph pixels");

        let (w2, h2, _) = rasterize(Some(&font), &spec, "GOOD\nAFTERNOON");
        assert!(h2 > h1 + 40 && w2 > 100, "multiline {w2}x{h2} vs single {w1}x{h1}");
    }

    #[test]
    fn wrap_and_empty_text() {
        let a = ws_assets("2818536820");
        let font = a.as_ref().and_then(|x| load_font(x, "fonts/8bitOperatorPlus8-Regular.ttf"));
        let mut spec = TextSpec {
            font_path: String::new(),
            point_size: 16.0,
            halign: HAlign::Left,
            valign: VAlign::Top,
            padding: [16.0, 16.0],
            limit_width: true,
            opaque_bg: false,
            bg_color: [0.0; 3],
            initial_size: [220.0, 120.0],
        };
        let (we, he, pe) = rasterize(font.as_ref(), &spec, "");
        assert!(we >= 4 && he >= 4 && pe.len() == (we * he * 4) as usize);
        if let Some(ref f) = font {
            spec.limit_width = true;
            let (ww, hw, _) = rasterize(Some(f), &spec, "Looking Cool Joker! Time to wrap long line");
            assert!(hw > 90 && ww >= 200, "wrapped {ww}x{hw}");
        }
    }
}
