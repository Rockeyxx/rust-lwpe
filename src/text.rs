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
    pub max_width: f32,
    /// `Some(maxrows)` when Limit rows is on.
    pub max_rows: Option<usize>,
    pub ellipsis: bool,
    pub opaque_bg: bool,
    pub bg_color: [f32; 3],
}

impl TextSpec {
    /// Where the center of a `size` text quad sits from the layer origin: the text alignment is also the pivot, so left-aligned text starts at the origin and grows right.
    pub fn pivot_offset(&self, size: [f32; 2]) -> [f32; 2] {
        let x = match self.halign {
            HAlign::Left => size[0] / 2.0,
            HAlign::Center => 0.0,
            HAlign::Right => -size[0] / 2.0,
        };
        let y = match self.valign {
            VAlign::Top => -size[1] / 2.0,
            VAlign::Center => 0.0,
            VAlign::Bottom => size[1] / 2.0,
        };
        [x, y]
    }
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
            // a word wider than the limit breaks at the limit
            while measure_line(font, cur.trim_end(), px) > limit {
                let mut end = 0;
                for (i, c) in cur.char_indices() {
                    let next = i + c.len_utf8();
                    if end > 0 && measure_line(font, &cur[..next], px) > limit {
                        break;
                    }
                    end = next;
                }
                if end >= cur.trim_end().len() {
                    break; // one glyph wider than the limit
                }
                out.push(cur[..end].to_string());
                cur = cur[end..].to_string();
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

/// The lines of `text` as the layer draws them.
fn fit_lines(font: &Font, spec: &TextSpec, text: &str, px: f32) -> Vec<String> {
    let wrap_w = spec.limit_width.then_some(spec.max_width.max(1.0));
    let mut lines = wrap_lines(font, text, px, wrap_w);
    if let Some(rows) = spec.max_rows.filter(|&n| lines.len() > n) {
        lines.truncate(rows);
        if let (true, Some(last)) = (spec.ellipsis, lines.last_mut()) {
            let dots = if font.has_glyph('…') { "…" } else { "..." };
            let mut kept = last.trim_end().to_string();
            while !kept.is_empty() && wrap_w.is_some_and(|w| measure_line(font, &format!("{kept}{dots}"), px) > w) {
                kept.pop();
                kept.truncate(kept.trim_end().len());
            }
            *last = format!("{kept}{dots}");
        }
    }
    lines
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
    let lines = fit_lines(font, spec, text, px);
    let (ascent, descent, line_gap) = match font.horizontal_line_metrics(px) {
        Some(lm) => (lm.ascent, lm.descent, lm.line_gap),
        None => (px * 0.85, -px * 0.2, px * 0.05),
    };
    let line_h = (ascent - descent + line_gap).ceil().max(px * 1.15);

    let widths: Vec<f32> = lines.iter().map(|l| measure_line(font, l, px)).collect();
    let max_w = widths.iter().copied().fold(0.0f32, f32::max);
    let content_h = lines.len() as f32 * line_h;

    let w = (max_w.ceil() + 2.0 * pad_x).clamp(4.0, 4096.0).round() as u32;
    let h = (content_h.ceil() + 2.0 * pad_y).clamp(4.0, 4096.0).round() as u32;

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
            max_width: 500.0,
            max_rows: None,
            ellipsis: false,
            opaque_bg: false,
            bg_color: [0.0; 3],
        };
        let (w1, h1, p1) = rasterize(Some(&font), &spec, "TUESDAY");
        assert!(w1 > 100 && (150..=260).contains(&h1), "got {w1}x{h1}");
        assert_eq!(p1.len(), (w1 * h1 * 4) as usize);
        assert!(p1.chunks_exact(4).any(|px| px[3] > 200), "no inked glyph pixels");

        let (w2, h2, _) = rasterize(Some(&font), &spec, "GOOD\nAFTERNOON");
        assert!(h2 > h1 + 40 && w2 > 100, "multiline {w2}x{h2} vs single {w1}x{h1}");
    }

    fn system_font() -> Option<Font> {
        SYSTEM_FONTS.iter().find_map(|p| std::fs::read(p).ok()).and_then(|b| Font::from_bytes(b, FontSettings::default()).ok())
    }

    const TITLE: &str = "This Is An Extremely Long Song Title That Should Never Fit On One Line Of The Media Widget (Extended Remix Version 2026)";
    const PX: f32 = 10.0 * 300.0 / 72.0;

    /// A left-aligned media title layer like 3451208575's, with Max width 500.
    fn limited(max_rows: Option<usize>, ellipsis: bool) -> TextSpec {
        TextSpec {
            font_path: String::new(),
            point_size: 10.0,
            halign: HAlign::Left,
            valign: VAlign::Center,
            padding: [32.0; 2],
            limit_width: true,
            max_width: 500.0,
            max_rows,
            ellipsis,
            opaque_bg: false,
            bg_color: [0.0; 3],
        }
    }

    #[test]
    fn limit_width_wraps_at_max_width() {
        let Some(font) = system_font() else { return };
        let lines = fit_lines(&font, &limited(None, false), TITLE, PX);
        assert!(lines.len() > 2, "{lines:?}");
        assert!(lines.iter().all(|l| measure_line(&font, l, PX) <= 500.0), "{lines:?}");
        assert_eq!(lines.join(" "), TITLE);
    }

    #[test]
    fn limit_rows_keeps_max_rows_and_the_ellipsis_marks_the_cut() {
        let Some(font) = system_font() else { return };
        let lines = fit_lines(&font, &limited(Some(1), true), TITLE, PX);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("This Is") && lines[0].ends_with('…'), "{lines:?}");
        assert!(measure_line(&font, &lines[0], PX) <= 500.0, "{lines:?}");

        let cut = fit_lines(&font, &limited(Some(2), false), TITLE, PX);
        assert_eq!(cut.len(), 2, "{cut:?}");
        assert!(!cut[1].ends_with('…'), "{cut:?}");
    }

    #[test]
    fn a_word_longer_than_max_width_breaks_at_max_width() {
        let Some(font) = system_font() else { return };
        let word = "Supercalifragilisticexpialidocious";
        let mut spec = limited(None, false);
        spec.max_width = 200.0;
        let lines = fit_lines(&font, &spec, word, PX);
        assert!(lines.len() > 1 && lines.iter().all(|l| measure_line(&font, l, PX) <= 200.0), "{lines:?}");
        assert_eq!(lines.concat(), word);
    }

    #[test]
    fn text_alignment_is_the_pivot() {
        let mut spec = limited(None, false);
        assert_eq!(spec.pivot_offset([502.0, 100.0]), [251.0, 0.0]);
        spec.halign = HAlign::Right;
        spec.valign = VAlign::Top;
        assert_eq!(spec.pivot_offset([502.0, 102.0]), [-251.0, -51.0]);
        spec.halign = HAlign::Center;
        spec.valign = VAlign::Bottom;
        assert_eq!(spec.pivot_offset([502.0, 102.0]), [0.0, 51.0]);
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
            max_width: 188.0,
            max_rows: None,
            ellipsis: false,
            opaque_bg: false,
            bg_color: [0.0; 3],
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
