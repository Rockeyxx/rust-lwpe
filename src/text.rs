//! Global font fallback, HarfBuzz (`rustybuzz`) shaping, UAX #9 BiDi (`unicode-bidi`), and RGBA glyph rasterization (`swash`) for WE `Text` objects (`CText`).

use crate::scene::Assets;
use rustybuzz::ttf_parser::Face as TtfFace;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use swash::proxy::CharmapProxy;
use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::{CacheKey, FontRef};
use unicode_bidi::{BidiInfo, Level};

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
    pub block_align: bool,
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
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/gnu-free/FreeSans.ttf",
];

const SYSTEM_MONO_FONTS: &[&str] = &[
    "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
];

const SYSTEM_SERIF_FONTS: &[&str] = &[
    "/usr/share/fonts/liberation/LiberationSerif-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSerif.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
    "/usr/share/fonts/noto/NotoSerif-Regular.ttf",
];

const WE_ASSET_FALLBACKS: &[&str] = &[
    "fonts/NotoSans-Regular.ttf",
    "fonts/TwemojiMozilla.ttf",
];

pub type SharedFontBank = Arc<Mutex<FontBank>>;
type FontId = usize;

struct LoadedFont {
    data: Arc<Vec<u8>>,
    index: u32,
    offset: u32,
    key: CacheKey,
    charmap: CharmapProxy,
    is_color: bool,
    ascent: f32,
    descent: f32,
    line_gap: f32,
    units_per_em: f32,
}

impl LoadedFont {
    fn from_shared_bytes(data: Arc<Vec<u8>>, index: u32) -> Option<Self> {
        let fref = FontRef::from_index(&data, index as usize)?;
        let face = TtfFace::parse(&data, index).ok()?;
        let t = face.tables();
        let is_color = t.colr.is_some() || t.cbdt.is_some() || t.sbix.is_some();
        let upem = face.units_per_em().max(1) as f32;
        Some(Self {
            offset: fref.offset,
            key: fref.key,
            charmap: CharmapProxy::from_font(&fref),
            is_color,
            ascent: face.ascender() as f32,
            descent: face.descender() as f32,
            line_gap: face.line_gap() as f32,
            units_per_em: upem,
            data,
            index,
        })
    }

    fn font_ref(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }

    fn glyph_id(&self, ch: char) -> u16 {
        self.charmap.materialize(&self.font_ref()).map(ch)
    }

    fn line_metrics(&self, px: f32) -> (f32, f32, f32) {
        let s = px / self.units_per_em;
        (self.ascent * s, self.descent * s, self.line_gap * s)
    }
}

/// Shared lazy font cache and fontconfig fallback resolver across all text layers in a scene.
pub struct FontBank {
    fonts: Vec<LoadedFont>,
    by_key: HashMap<(String, u32), FontId>,
    file_bytes: HashMap<String, Arc<Vec<u8>>>,
    pattern_cache: HashMap<String, Option<FontId>>,
    we_assets: Option<PathBuf>,
    we_fallback_tried: HashSet<&'static str>,
    general_fallbacks: Vec<FontId>,
    color_fallbacks: Vec<FontId>,
    fallback_cache: HashMap<char, Option<FontId>>,
    emoji_cache: HashMap<char, Option<FontId>>,
    scale_ctx: ScaleContext,
}

impl FontBank {
    pub fn new(we_assets: Option<PathBuf>) -> Self {
        Self {
            fonts: Vec::new(),
            by_key: HashMap::new(),
            file_bytes: HashMap::new(),
            pattern_cache: HashMap::new(),
            we_assets,
            we_fallback_tried: HashSet::new(),
            general_fallbacks: Vec::new(),
            color_fallbacks: Vec::new(),
            fallback_cache: HashMap::new(),
            emoji_cache: HashMap::new(),
            scale_ctx: ScaleContext::new(),
        }
    }

    pub fn shared(we_assets: Option<PathBuf>) -> SharedFontBank {
        Arc::new(Mutex::new(Self::new(we_assets)))
    }

    fn insert_font(&mut self, cache_key: &str, index: u32, data: Arc<Vec<u8>>) -> Option<FontId> {
        let k = (cache_key.to_owned(), index);
        if let Some(&id) = self.by_key.get(&k) {
            return Some(id);
        }
        let loaded = LoadedFont::from_shared_bytes(data, index)?;
        let id = self.fonts.len();
        self.fonts.push(loaded);
        self.by_key.insert(k, id);
        Some(id)
    }

    fn load_file(&mut self, path: &Path, index: u32) -> Option<FontId> {
        let key = path.to_string_lossy().into_owned();
        if let Some(&id) = self.by_key.get(&(key.clone(), index)) {
            return Some(id);
        }
        let bytes = if let Some(b) = self.file_bytes.get(&key) {
            b.clone()
        } else {
            let raw = std::fs::read(path).ok()?;
            let arc = Arc::new(raw);
            self.file_bytes.insert(key.clone(), arc.clone());
            arc
        };
        self.insert_font(&key, index, bytes)
    }

    fn match_fontconfig(&mut self, pattern: &str) -> Option<FontId> {
        if let Some(cached) = self.pattern_cache.get(pattern) {
            return *cached;
        }
        let fid = query_fontconfig(pattern).and_then(|(path, idx)| self.load_file(&path, idx));
        self.pattern_cache.insert(pattern.to_owned(), fid);
        fid
    }

    fn load_we_fallback(&mut self, rel: &'static str) -> Option<FontId> {
        if let Some(&id) = self.by_key.get(&(format!("we:{rel}"), 0)) {
            return Some(id);
        }
        if !self.we_fallback_tried.insert(rel) {
            return None;
        }
        let p = self.we_assets.as_ref()?.join(rel);
        let raw = std::fs::read(p).ok()?;
        let fid = self.insert_font(&format!("we:{rel}"), 0, Arc::new(raw))?;
        self.record_fallback(fid);
        Some(fid)
    }

    fn record_fallback(&mut self, fid: FontId) {
        if self.fonts[fid].is_color {
            if !self.color_fallbacks.contains(&fid) {
                self.color_fallbacks.push(fid);
            }
        } else if !self.general_fallbacks.contains(&fid) {
            self.general_fallbacks.push(fid);
        }
    }

    fn resolve_system_font(&mut self, font_path: &str) -> Option<FontId> {
        let (fc_pat, static_list): (&str, &[&str]) = match font_path {
            "systemfont_consolas" => ("Consolas:monospace", SYSTEM_MONO_FONTS),
            "systemfont_cambria" => ("Cambria:serif", SYSTEM_SERIF_FONTS),
            "systemfont_calibri" => ("Calibri:sans-serif", SYSTEM_FONTS),
            "systemfont_comicsans" => ("Comic Sans MS:sans-serif", SYSTEM_FONTS),
            "systemfont_sansserif" => ("Microsoft Sans Serif:sans-serif", SYSTEM_FONTS),
            "systemfont_segoe" => ("Segoe UI:sans-serif", SYSTEM_FONTS),
            "systemfont_verdana" => ("Verdana:sans-serif", SYSTEM_FONTS),
            _ => ("Arial:sans-serif", SYSTEM_FONTS),
        };
        if let Some(fid) = self.match_fontconfig(fc_pat) {
            return Some(fid);
        }
        for p in static_list {
            if let Some(fid) = self.load_file(Path::new(p), 0) {
                return Some(fid);
            }
        }
        if let Some(fid) = self.load_we_fallback(WE_ASSET_FALLBACKS[0]) {
            return Some(fid);
        }
        for p in SYSTEM_FONTS {
            if let Some(fid) = self.load_file(Path::new(p), 0) {
                return Some(fid);
            }
        }
        None
    }

    fn has_glyph(&self, fid: FontId, ch: char) -> bool {
        self.fonts[fid].glyph_id(ch) != 0
    }

    fn resolve_char_font(&mut self, primary: Option<FontId>, ch: char, force_emoji: bool) -> Option<FontId> {
        if force_emoji {
            if let Some(p) = primary.filter(|&fid| self.fonts[fid].is_color && self.has_glyph(fid, ch)) {
                return Some(p);
            }
            if let Some(cached) = self.emoji_cache.get(&ch).copied() {
                if cached.is_some() {
                    return cached;
                }
            } else {
                let found = self.find_emoji_fallback(ch);
                self.emoji_cache.insert(ch, found);
                if found.is_some() {
                    return found;
                }
            }
        }

        if let Some(p) = primary.filter(|&fid| self.has_glyph(fid, ch)) {
            return Some(p);
        }
        if let Some(cached) = self.fallback_cache.get(&ch) {
            return (*cached).or(primary);
        }
        let found = self.find_general_fallback(ch);
        self.fallback_cache.insert(ch, found);
        found.or(primary)
    }

    fn find_emoji_fallback(&mut self, ch: char) -> Option<FontId> {
        for &fid in &self.color_fallbacks {
            if self.has_glyph(fid, ch) {
                return Some(fid);
            }
        }
        let q = format!("emoji:charset={:x}", ch as u32);
        if let Some(fid) = self.match_fontconfig(&q) {
            if self.fonts[fid].is_color && self.has_glyph(fid, ch) {
                self.record_fallback(fid);
                return Some(fid);
            }
        }
        if let Some(fid) = self.load_we_fallback("fonts/TwemojiMozilla.ttf") {
            if self.has_glyph(fid, ch) {
                return Some(fid);
            }
        }
        None
    }

    fn find_general_fallback(&mut self, ch: char) -> Option<FontId> {
        for &fid in &self.general_fallbacks {
            if self.has_glyph(fid, ch) {
                return Some(fid);
            }
        }
        let q = format!(":charset={:x}", ch as u32);
        if let Some(fid) = self.match_fontconfig(&q) {
            if self.has_glyph(fid, ch) {
                self.record_fallback(fid);
                return Some(fid);
            }
        }
        for rel in WE_ASSET_FALLBACKS {
            if let Some(fid) = self.load_we_fallback(rel) {
                if self.has_glyph(fid, ch) {
                    return Some(fid);
                }
            }
        }
        for p in SYSTEM_FONTS {
            if let Some(fid) = self.load_file(Path::new(p), 0) {
                if self.has_glyph(fid, ch) {
                    self.record_fallback(fid);
                    return Some(fid);
                }
            }
        }
        None
    }
}

/// Handle to a text layer's primary font plus shared scene fallback bank.
#[derive(Clone)]
pub struct TextFont {
    bank: SharedFontBank,
    primary: Option<FontId>,
}

fn query_fontconfig(pattern: &str) -> Option<(PathBuf, u32)> {
    let out = Command::new("fc-match")
        .args(["-f", "%{file}\t%{index}\n", pattern])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = std::str::from_utf8(&out.stdout).ok()?;
    let line = s.lines().next()?.trim();
    let (file, idx_str) = line.split_once('\t')?;
    let file = file.trim();
    if file.is_empty() {
        return None;
    }
    let index = idx_str.trim().parse::<u32>().unwrap_or(0);
    Some((PathBuf::from(file), index))
}

pub fn load_font_shared(bank: &SharedFontBank, assets: &Assets, font_path: &str) -> Option<TextFont> {
    let mut b = bank.lock().ok()?;
    if !font_path.is_empty() && !font_path.starts_with("systemfont_") {
        if let Some(bytes) = assets.read(font_path) {
            if let Some(fid) = b.insert_font(&format!("asset:{font_path}"), 0, Arc::new(bytes)) {
                return Some(TextFont {
                    bank: bank.clone(),
                    primary: Some(fid),
                });
            }
        }
    }
    let fid = b.resolve_system_font(font_path)?;
    Some(TextFont {
        bank: bank.clone(),
        primary: Some(fid),
    })
}

#[cfg(test)]
pub fn load_font(assets: &Assets, font_path: &str) -> Option<TextFont> {
    let bank = FontBank::shared(assets.global.clone());
    load_font_shared(&bank, assets, font_path)
}

fn is_emoji_codepoint(ch: char) -> bool {
    let c = ch as u32;
    matches!(
        c,
        0x1F000..=0x1FAFF
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0x2B00..=0x2BFF
            | 0x231A..=0x231B
            | 0x23E9..=0x23FA
            | 0x25AA..=0x25FE
    )
}

fn is_default_ignorable(ch: char) -> bool {
    let c = ch as u32;
    matches!(
        c,
        0x061C
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2069
            | 0xFE00..=0xFE0F
            | 0xFEFF
    )
}

fn is_non_breaking_mark(ch: char) -> bool {
    let c = ch as u32;
    is_default_ignorable(ch)
        || matches!(
            c,
            0x0300..=0x036F
                | 0x0483..=0x0489
                | 0x0591..=0x05BD
                | 0x05BF
                | 0x05C1..=0x05C2
                | 0x05C4..=0x05C7
                | 0x0610..=0x061A
                | 0x064B..=0x065F
                | 0x0670
                | 0x06D6..=0x06ED
                | 0x0900..=0x0903
                | 0x093A..=0x094F
                | 0x0951..=0x0957
                | 0x0962..=0x0963
                | 0x0E31
                | 0x0E34..=0x0E3A
                | 0x0E47..=0x0E4E
                | 0x1160..=0x11FF
                | 0x1AB0..=0x1AFF
                | 0x1DC0..=0x1DFF
                | 0x20D0..=0x20FF
                | 0x1F3FB..=0x1F3FF
                | 0xFE20..=0xFE2F
        )
}

fn pop_cluster(s: &mut String) {
    while let Some(c) = s.pop() {
        if !is_non_breaking_mark(c) {
            break;
        }
    }
}

struct ShapedGlyph {
    fid: FontId,
    glyph_id: u16,
    x_adv: f32,
    y_adv: f32,
    x_off: f32,
    y_off: f32,
    is_justify_space: bool,
}

struct FittedLine {
    text: String,
    para_level: Option<Level>,
    /// True only when the line auto-wrapped at `max_width` (matching WE's `[line+0x20]`).
    wrapped: bool,
}

struct ShapedLine {
    glyphs: Vec<ShapedGlyph>,
    width: f32,
    ascent: f32,
    descent: f32,
    line_gap: f32,
}

fn itemize_font_runs(
    bank: &mut FontBank,
    primary: Option<FontId>,
    slice: &str,
) -> Vec<(std::ops::Range<usize>, Option<FontId>)> {
    let mut runs: Vec<(std::ops::Range<usize>, Option<FontId>)> = Vec::new();
    let mut cur_font: Option<FontId> = None;
    let mut run_start = 0usize;
    let mut iter = slice.char_indices().peekable();

    while let Some((idx, ch)) = iter.next() {
        let next_ch = iter.peek().map(|&(_, c)| c);
        let sticky = is_non_breaking_mark(ch)
            || ((ch == ' ' || ch == '\t') && cur_font.is_some_and(|fid| bank.has_glyph(fid, ch)));
        let target = if sticky && cur_font.is_some() {
            cur_font
        } else {
            let force_emoji = next_ch == Some('\u{FE0F}')
                || (is_emoji_codepoint(ch) && !primary.is_some_and(|p| bank.fonts[p].is_color && bank.has_glyph(p, ch)));
            bank.resolve_char_font(primary, ch, force_emoji)
        };
        if idx == 0 {
            cur_font = target;
        } else if target != cur_font {
            runs.push((run_start..idx, cur_font));
            run_start = idx;
            cur_font = target;
        }
    }
    if run_start < slice.len() {
        runs.push((run_start..slice.len(), cur_font));
    }
    runs
}

fn shape_line_in_bank(
    bank: &mut FontBank,
    primary: Option<FontId>,
    line: &str,
    para_level: Option<Level>,
    px: f32,
) -> ShapedLine {
    let (mut ascent, mut descent, mut line_gap) = match primary {
        Some(fid) => bank.fonts[fid].line_metrics(px),
        None => (px * 0.85, -px * 0.2, px * 0.05),
    };
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.is_empty() {
        return ShapedLine {
            glyphs: Vec::new(),
            width: 0.0,
            ascent,
            descent,
            line_gap,
        };
    }

    let bidi = BidiInfo::new(line, para_level);
    let para = &bidi.paragraphs[0];
    let (levels, visual_runs) = if bidi.has_rtl() {
        bidi.visual_runs(para, 0..line.len())
    } else {
        (Vec::new(), vec![0..line.len()])
    };

    let mut glyphs = Vec::new();
    let mut width = 0.0f32;

    for vrun in visual_runs {
        let is_rtl = !levels.is_empty() && levels[vrun.start].is_rtl();
        let mut subruns = itemize_font_runs(bank, primary, &line[vrun.clone()]);
        if is_rtl {
            subruns.reverse();
        }
        for (sub_range, opt_fid) in subruns {
            let Some(fid) = opt_fid else {
                continue;
            };
            let sub_str = &line[vrun.start + sub_range.start..vrun.start + sub_range.end];
            let (fa, fd, fg) = bank.fonts[fid].line_metrics(px);
            ascent = ascent.max(fa);
            descent = descent.min(fd);
            line_gap = line_gap.max(fg);

            let Some(face) = rustybuzz::Face::from_slice(&bank.fonts[fid].data, bank.fonts[fid].index) else {
                continue;
            };
            let scale = px / bank.fonts[fid].units_per_em;
            let mut buf = rustybuzz::UnicodeBuffer::new();
            buf.push_str(sub_str);
            buf.guess_segment_properties();
            buf.set_direction(if is_rtl {
                rustybuzz::Direction::RightToLeft
            } else {
                rustybuzz::Direction::LeftToRight
            });
            let shaped = rustybuzz::shape(&face, &[], buf);
            for (info, pos) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
                let Ok(gid) = u16::try_from(info.glyph_id) else {
                    continue;
                };
                let orig_ch = sub_str.get(info.cluster as usize..).and_then(|s| s.chars().next());
                if gid == 0 && orig_ch.is_some_and(is_default_ignorable) {
                    continue;
                }
                let is_justify_space = matches!(orig_ch, Some(' ' | '\t' | '\r'));
                let x_adv = pos.x_advance as f32 * scale;
                let y_adv = pos.y_advance as f32 * scale;
                let x_off = pos.x_offset as f32 * scale;
                let y_off = pos.y_offset as f32 * scale;
                width += x_adv;
                glyphs.push(ShapedGlyph {
                    fid,
                    glyph_id: gid,
                    x_adv,
                    y_adv,
                    x_off,
                    y_off,
                    is_justify_space,
                });
            }
        }
    }

    ShapedLine {
        glyphs,
        width,
        ascent,
        descent,
        line_gap,
    }
}

fn measure_line_in_bank(
    bank: &mut FontBank,
    primary: Option<FontId>,
    line: &str,
    para_level: Option<Level>,
    px: f32,
) -> f32 {
    shape_line_in_bank(bank, primary, line, para_level, px).width
}

#[cfg(test)]
fn measure_line(font: &TextFont, line: &str, px: f32) -> f32 {
    let Ok(mut bank) = font.bank.lock() else {
        return 0.0;
    };
    measure_line_in_bank(&mut bank, font.primary, line, None, px)
}

fn wrap_lines_in_bank(
    bank: &mut FontBank,
    primary: Option<FontId>,
    text: &str,
    px: f32,
    max_w: Option<f32>,
    max_rows: Option<usize>,
) -> (Vec<FittedLine>, bool) {
    let mut out: Vec<FittedLine> = Vec::new();
    let max_rows = max_rows.filter(|&n| n > 0);
    let mut paragraphs = text.split('\n').peekable();

    while let Some(raw) = paragraphs.next() {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let para_level = if raw.is_empty() {
            None
        } else {
            BidiInfo::new(raw, None).paragraphs.first().map(|p| p.level)
        };
        let Some(limit) = max_w else {
            out.push(FittedLine { text: raw.to_string(), para_level, wrapped: false });
            if max_rows.is_some_and(|m| out.len() >= m) {
                return (out, paragraphs.peek().is_some());
            }
            continue;
        };
        if raw.is_empty() || measure_line_in_bank(bank, primary, raw, para_level, px) <= limit {
            out.push(FittedLine { text: raw.to_string(), para_level, wrapped: false });
            if max_rows.is_some_and(|m| out.len() >= m) {
                return (out, paragraphs.peek().is_some());
            }
            continue;
        }
        let mut cur = String::new();
        let mut words = raw.split_inclusive(' ').peekable();
        while let Some(word) = words.next() {
            let cand = format!("{cur}{word}");
            if !cur.is_empty() && measure_line_in_bank(bank, primary, cand.trim_end(), para_level, px) > limit {
                out.push(FittedLine { text: cur.trim_end().to_string(), para_level, wrapped: true });
                if max_rows.is_some_and(|m| out.len() >= m) {
                    return (out, true);
                }
                cur = word.trim_start().to_string();
            } else {
                cur = cand;
            }
            // break single over-wide tokens at cluster boundaries without hanging on tall glyphs
            while measure_line_in_bank(bank, primary, cur.trim_end(), para_level, px) > limit {
                let mut end = 0usize;
                let mut it = cur.char_indices().peekable();
                while let Some((i, ch)) = it.next() {
                    let mut next = i + ch.len_utf8();
                    while let Some(&(_, nc)) = it.peek() {
                        if !is_non_breaking_mark(nc) {
                            break;
                        }
                        it.next();
                        next += nc.len_utf8();
                    }
                    if end > 0 && measure_line_in_bank(bank, primary, &cur[..next], para_level, px) > limit {
                        break;
                    }
                    end = next;
                }
                if end == 0 || end >= cur.trim_end().len() {
                    break;
                }
                out.push(FittedLine { text: cur[..end].to_string(), para_level, wrapped: true });
                if max_rows.is_some_and(|m| out.len() >= m) {
                    return (out, true);
                }
                cur = cur[end..].to_string();
            }
        }
        if !cur.is_empty() || out.is_empty() {
            out.push(FittedLine { text: cur.trim_end().to_string(), para_level, wrapped: false });
            if max_rows.is_some_and(|m| out.len() >= m) {
                return (out, paragraphs.peek().is_some());
            }
        }
    }
    if out.is_empty() {
        out.push(FittedLine { text: String::new(), para_level: None, wrapped: false });
    }
    (out, false)
}

/// The lines of `text` as the layer draws them.
#[cfg(test)]
fn fit_lines(font: &TextFont, spec: &TextSpec, text: &str, px: f32) -> Vec<String> {
    let Ok(mut bank) = font.bank.lock() else {
        return vec![String::new()];
    };
    fit_lines_in_bank(&mut bank, font.primary, spec, text, px)
        .into_iter()
        .map(|l| l.text)
        .collect()
}

fn fit_lines_in_bank(
    bank: &mut FontBank,
    primary: Option<FontId>,
    spec: &TextSpec,
    text: &str,
    px: f32,
) -> Vec<FittedLine> {
    let wrap_w = spec.limit_width.then_some(spec.max_width.max(1.0));
    let (mut lines, was_cut) = wrap_lines_in_bank(bank, primary, text, px, wrap_w, spec.max_rows);
    if let Some(rows) = spec.max_rows.filter(|&n| lines.len() > n) {
        lines.truncate(rows);
    }
    if spec.ellipsis && (was_cut || spec.max_rows.is_some_and(|r| text.split('\n').count() > r)) {
        if let Some(last) = lines.last_mut() {
            let dots = if bank.resolve_char_font(primary, '…', false).is_some_and(|fid| bank.has_glyph(fid, '…')) {
                "…"
            } else {
                "..."
            };
            let mut kept = last.text.trim_end().to_string();
            while !kept.is_empty()
                && wrap_w.is_some_and(|w| {
                    measure_line_in_bank(bank, primary, &format!("{kept}{dots}"), last.para_level, px) > w
                })
            {
                pop_cluster(&mut kept);
                kept.truncate(kept.trim_end().len());
            }
            last.text = format!("{kept}{dots}");
        }
    }
    if let Some(last) = lines.last_mut() {
        last.wrapped = false;
    }
    lines
}

fn unpremultiply_color_outline(src: swash::scale::Source, px: [u8; 4]) -> [u8; 4] {
    if matches!(src, Source::ColorOutline(_)) && px[3] > 0 && px[3] < 255 {
        let a = px[3] as u16;
        [
            ((px[0] as u16 * 255) / a).min(255) as u8,
            ((px[1] as u16 * 255) / a).min(255) as u8,
            ((px[2] as u16 * 255) / a).min(255) as u8,
            px[3],
        ]
    } else {
        px
    }
}

fn blend_mask_pixel(dst: &mut [u8], o: usize, cov: u8, opaque_bg: bool) {
    if opaque_bg {
        let a = cov as u16;
        let inv = 255 - a;
        dst[o] = ((255 * a + dst[o] as u16 * inv) / 255) as u8;
        dst[o + 1] = ((255 * a + dst[o + 1] as u16 * inv) / 255) as u8;
        dst[o + 2] = ((255 * a + dst[o + 2] as u16 * inv) / 255) as u8;
        dst[o + 3] = 255;
    } else if dst[o + 3] == 0 || (dst[o] == 255 && dst[o + 1] == 255 && dst[o + 2] == 255) {
        dst[o + 3] = dst[o + 3].max(cov);
    } else {
        let sa = cov as u32;
        let da = dst[o + 3] as u32;
        let inv = 255 - sa;
        let out_a = (sa * 255 + da * inv + 127) / 255;
        if out_a > 0 {
            let da_inv = (da * inv + 127) / 255;
            for c in 0..3 {
                dst[o + c] = ((255 * sa + dst[o + c] as u32 * da_inv + out_a / 2) / out_a).min(255) as u8;
            }
            dst[o + 3] = out_a.min(255) as u8;
        }
    }
}

fn blend_color_pixel(dst: &mut [u8], o: usize, src: [u8; 4], opaque_bg: bool) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if opaque_bg {
        let inv = 255 - sa;
        for c in 0..3 {
            dst[o + c] = ((src[c] as u32 * sa + dst[o + c] as u32 * inv + 127) / 255) as u8;
        }
        dst[o + 3] = 255;
    } else if dst[o + 3] == 0 {
        dst[o..o + 4].copy_from_slice(&src);
    } else {
        let da = dst[o + 3] as u32;
        let da_inv = (da * (255 - sa) + 127) / 255;
        let out_a = sa + da_inv;
        if out_a > 0 {
            for c in 0..3 {
                dst[o + c] = ((src[c] as u32 * sa + dst[o + c] as u32 * da_inv + out_a / 2) / out_a).min(255) as u8;
            }
            dst[o + 3] = out_a.min(255) as u8;
        }
    }
}

pub fn rasterize(font: Option<&TextFont>, spec: &TextSpec, text: &str) -> (u32, u32, Vec<u8>) {
    let Some(font) = font else {
        return (4, 4, vec![0; 64]);
    };
    if text.is_empty() && !spec.opaque_bg {
        return (4, 4, vec![0; 64]);
    }
    let Ok(mut bank) = font.bank.lock() else {
        return (4, 4, vec![0; 64]);
    };
    let px = (spec.point_size * (300.0 / 72.0)).clamp(6.0, 512.0);
    let pad_x = spec.padding[0].max(0.0);
    let pad_y = spec.padding[1].max(0.0);

    let fitted = fit_lines_in_bank(&mut bank, font.primary, spec, text, px);
    let mut shaped_lines: Vec<ShapedLine> = Vec::with_capacity(fitted.len());
    let (mut ascent, mut descent, mut line_gap) = match font.primary {
        Some(fid) => bank.fonts[fid].line_metrics(px),
        None => (px * 0.85, -px * 0.2, px * 0.05),
    };
    for fl in &fitted {
        let mut sl = shape_line_in_bank(&mut bank, font.primary, &fl.text, fl.para_level, px);
        if spec.block_align && spec.limit_width && fl.wrapped {
            let spaces = sl.glyphs.iter().filter(|g| g.is_justify_space).count();
            if spaces > 0 {
                let target_w = spec.max_width.max(1.0);
                let extra = (target_w - sl.width) / spaces as f32;
                for g in &mut sl.glyphs {
                    if g.is_justify_space {
                        g.x_adv += extra;
                    }
                }
                sl.width = target_w;
            }
        }
        ascent = ascent.max(sl.ascent);
        descent = descent.min(sl.descent);
        line_gap = line_gap.max(sl.line_gap);
        shaped_lines.push(sl);
    }
    let line_h = (ascent - descent + line_gap).ceil().max(px * 1.15);

    let max_w = shaped_lines.iter().map(|l| l.width).fold(0.0f32, f32::max);
    let content_h = shaped_lines.len() as f32 * line_h;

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

    const SOURCES: &[Source] = &[
        Source::ColorOutline(0),
        Source::ColorBitmap(StrikeWith::BestFit),
        Source::Outline,
        Source::Bitmap(StrikeWith::BestFit),
    ];

    let mut image = swash::scale::image::Image::new();
    let FontBank {
        ref fonts,
        ref mut scale_ctx,
        ..
    } = *bank;

    for (li, sl) in shaped_lines.iter().enumerate() {
        let mut pen_x = match spec.halign {
            HAlign::Left => pad_x,
            HAlign::Center => 0.5 * (w as f32 - sl.width),
            HAlign::Right => w as f32 - pad_x - sl.width,
        };
        let mut pen_y = block_top + li as f32 * line_h + ascent;

        for g in &sl.glyphs {
            let fref = fonts[g.fid].font_ref();
            let mut scaler = scale_ctx.builder(fref).size(px).hint(true).build();
            image.clear();
            let rendered = Render::new(SOURCES)
                .default_color([255, 255, 255, 255])
                .render_into(&mut scaler, g.glyph_id, &mut image);
            if rendered && image.placement.width > 0 && image.placement.height > 0 {
                let gx = (pen_x + g.x_off).round() as i32 + image.placement.left;
                let gy = (pen_y - g.y_off).round() as i32 - image.placement.top;
                let mw = image.placement.width as usize;
                let mh = image.placement.height as usize;

                for row in 0..mh {
                    let dy = gy + row as i32;
                    if dy < 0 || dy >= h as i32 {
                        continue;
                    }
                    for col in 0..mw {
                        let dx = gx + col as i32;
                        if dx < 0 || dx >= w as i32 {
                            continue;
                        }
                        let o = ((dy as u32 * w + dx as u32) * 4) as usize;
                        match image.content {
                            Content::Mask => {
                                let c = image.data[row * mw + col];
                                if c > 0 {
                                    blend_mask_pixel(&mut rgba, o, c, spec.opaque_bg);
                                }
                            }
                            Content::Color => {
                                let i = (row * mw + col) * 4;
                                let src = unpremultiply_color_outline(
                                    image.source,
                                    [image.data[i], image.data[i + 1], image.data[i + 2], image.data[i + 3]],
                                );
                                blend_color_pixel(&mut rgba, o, src, spec.opaque_bg);
                            }
                            Content::SubpixelMask => {
                                let i = (row * mw + col) * 4;
                                let c = image.data[i].max(image.data[i + 1]).max(image.data[i + 2]);
                                if c > 0 {
                                    blend_mask_pixel(&mut rgba, o, c, spec.opaque_bg);
                                }
                            }
                        }
                    }
                }
            }
            pen_x += g.x_adv;
            pen_y -= g.y_adv;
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
            block_align: false,
        };
        let (w1, h1, p1) = rasterize(Some(&font), &spec, "TUESDAY");
        assert!(w1 > 100 && (150..=260).contains(&h1), "got {w1}x{h1}");
        assert_eq!(p1.len(), (w1 * h1 * 4) as usize);
        assert!(p1.chunks_exact(4).any(|px| px[3] > 200), "no inked glyph pixels");

        let (w2, h2, _) = rasterize(Some(&font), &spec, "GOOD\nAFTERNOON");
        assert!(h2 > h1 + 40 && w2 > 100, "multiline {w2}x{h2} vs single {w1}x{h1}");
    }

    fn system_font() -> Option<TextFont> {
        load_font(&default_test_assets(), "systemfont_arial")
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
            block_align: false,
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
            block_align: false,
        };
        let (we, he, pe) = rasterize(font.as_ref(), &spec, "");
        assert!(we >= 4 && he >= 4 && pe.len() == (we * he * 4) as usize);
        if let Some(ref f) = font {
            spec.limit_width = true;
            let (ww, hw, _) = rasterize(Some(f), &spec, "Looking Cool Joker! Time to wrap long line");
            assert!(hw > 90 && ww >= 200, "wrapped {ww}x{hw}");
        }
    }

    fn default_test_assets() -> Assets {
        Assets {
            pkg: None,
            scene_file: "scene.json".into(),
            dir: std::env::temp_dir(),
            global: crate::ctl::assets().filter(|p| p.exists()),
        }
    }

    fn base_spec(font_path: &str) -> TextSpec {
        TextSpec {
            font_path: font_path.into(),
            point_size: 18.0,
            halign: HAlign::Left,
            valign: VAlign::Center,
            padding: [4.0, 4.0],
            limit_width: false,
            max_width: 500.0,
            max_rows: None,
            ellipsis: false,
            opaque_bg: false,
            bg_color: [0.0; 3],
            block_align: false,
        }
    }

    fn has_ink(rgba: &[u8]) -> bool {
        rgba.chunks_exact(4).any(|px| px[3] > 32)
    }

    fn diff_x_centroid(w: u32, a: &[u8], b: &[u8], min_w: u32) -> f32 {
        let mut sum_x = 0.0f64;
        let mut weight = 0.0f64;
        let ha = a.len() / (4 * w as usize);
        let hb = b.len() / (4 * min_w as usize);
        let rows = ha.min(hb);
        let cols = (w as usize).min(min_w as usize);
        for y in 0..rows {
            for x in 0..cols {
                let ia = (y * w as usize + x) * 4;
                let ib = (y * min_w as usize + x) * 4;
                let da = (a[ia + 3] as i32 - b[ib + 3] as i32).abs() as f64;
                let dr = (a[ia] as i32 - b[ib] as i32).abs() as f64;
                let d = da + dr;
                if d > 10.0 {
                    sum_x += x as f64 * d;
                    weight += d;
                }
            }
        }
        assert!(weight > 100.0, "expected visible pixel diff between rasters");
        (sum_x / weight) as f32
    }

    #[test]
    fn multilingual_fallback_renders_distinct_glyphs_not_tofu() {
        let a = default_test_assets();
        let font = load_font(&a, "systemfont_arial");
        let spec = base_spec("systemfont_arial");
        let pairs = [
            ("Arabic", "ب", "ي"),
            ("Hebrew", "א", "ש"),
            ("Japanese", "日", "語"),
            ("Korean", "한", "글"),
            ("Devanagari", "क", "म"),
            ("Thai", "ก", "ข"),
            ("Cyrillic", "Б", "Ж"),
        ];
        for (script, ch_a, ch_b) in pairs {
            let (wa, ha, pa) = rasterize(font.as_ref(), &spec, ch_a);
            let (wb, hb, pb) = rasterize(font.as_ref(), &spec, ch_b);
            assert!(has_ink(&pa), "{script} char '{ch_a}' rendered empty");
            assert!(has_ink(&pb), "{script} char '{ch_b}' rendered empty");
            assert!(
                wa != wb || ha != hb || pa != pb,
                "{script} rendered identical tofu/placeholder for '{ch_a}' and '{ch_b}'"
            );
        }
    }

    #[test]
    fn arabic_shaping_forms_ligature_and_joining() {
        let a = default_test_assets();
        let font = load_font(&a, "systemfont_arial");
        let spec = base_spec("systemfont_arial");
        let (w_lig, _, p_lig) = rasterize(font.as_ref(), &spec, "لا");
        let (w_sep, _, p_sep) = rasterize(font.as_ref(), &spec, "ل\u{200C}ا");
        assert!(has_ink(&p_lig) && has_ink(&p_sep));
        assert!(
            w_lig < w_sep && p_lig != p_sep,
            "expected shaped Arabic Lam-Alef ligature narrower than unjoined ل+ZWNJ+ا (got {w_lig} vs {w_sep})"
        );
    }

    #[test]
    fn bidi_mixed_rtl_ltr_and_digits_order_correctly() {
        let a = default_test_assets();
        let font = load_font(&a, "systemfont_arial");
        let spec = base_spec("systemfont_arial");

        // RTL paragraph: "بدر 10000" -> digits LTR on the left, Arabic RTL on the right
        let (w1, _, p1) = rasterize(font.as_ref(), &spec, "بدر 10000");
        let (w2, _, p2) = rasterize(font.as_ref(), &spec, "بدر 90000");
        let (w3, _, p3) = rasterize(font.as_ref(), &spec, "بدر 00001");
        let (w4, _, p4) = rasterize(font.as_ref(), &spec, "بدر 00009");
        let (w5, _, p5) = rasterize(font.as_ref(), &spec, "قاع 00000");
        let (w6, _, p6) = rasterize(font.as_ref(), &spec, "بدر 00000");

        let x_first_digit = diff_x_centroid(w1, &p1, &p2, w2);
        let x_last_digit = diff_x_centroid(w3, &p3, &p4, w4);
        let x_arabic = diff_x_centroid(w5, &p5, &p6, w6);
        assert!(
            x_first_digit < x_last_digit && x_last_digit < x_arabic,
            "expected LTR digits to the left of RTL Arabic (first_digit={x_first_digit}, last_digit={x_last_digit}, arabic={x_arabic})"
        );
    }

    #[test]
    fn limit_width_and_ellipsis_work_for_rtl_and_cjk() {
        let a = default_test_assets();
        let font = load_font(&a, "systemfont_arial");
        let mut spec = base_spec("systemfont_arial");
        spec.limit_width = true;
        spec.max_width = 300.0;
        spec.max_rows = Some(1);
        spec.ellipsis = true;
        let (w_rtl, _, p_rtl) = rasterize(
            font.as_ref(),
            &spec,
            "بدر اليوتيوبي | البث التجريبي | قاع الإنترنت",
        );
        assert!(has_ink(&p_rtl));
        assert!(w_rtl <= 320, "limited RTL width should respect max_width=300+pad (got {w_rtl})");

        spec.max_rows = None;
        spec.ellipsis = false;
        let (w_wrap, h_wrap, _) = rasterize(
            font.as_ref(),
            &spec,
            "日本語の長いタイトルをテストしていますこれは折り返されるべきです",
        );
        let (_, h_single, _) = rasterize(font.as_ref(), &base_spec("systemfont_arial"), "日本語");
        assert!(w_wrap <= 320, "wrapped CJK width {w_wrap} exceeded limit");
        assert!(h_wrap > h_single + 10, "expected unspaced long CJK to wrap (h_wrap={h_wrap}, single={h_single})");
    }

    #[test]
    fn systemfont_consolas_is_monospace_distinct_from_arial() {
        let a = default_test_assets();
        let arial = load_font(&a, "systemfont_arial");
        let consolas = load_font(&a, "systemfont_consolas");

        let (wa_i, _, _) = rasterize(arial.as_ref(), &base_spec("systemfont_arial"), "iiiiii");
        let (wa_w, _, _) = rasterize(arial.as_ref(), &base_spec("systemfont_arial"), "WWWWWW");
        let (wc_i, _, _) = rasterize(consolas.as_ref(), &base_spec("systemfont_consolas"), "iiiiii");
        let (wc_w, _, _) = rasterize(consolas.as_ref(), &base_spec("systemfont_consolas"), "WWWWWW");

        assert!(wa_i < wa_w, "expected proportional sans 'iiiiii' ({wa_i}) < 'WWWWWW' ({wa_w})");
        assert!(
            (wc_i as i32 - wc_w as i32).abs() <= 2,
            "expected monospace systemfont_consolas 'iiiiii' ({wc_i}) ~= 'WWWWWW' ({wc_w})"
        );
    }

    #[test]
    fn emoji_renders_colored_pixels() {
        let a = default_test_assets();
        let font = load_font(&a, "systemfont_arial");
        let spec = base_spec("systemfont_arial");
        let (_, _, rgba) = rasterize(font.as_ref(), &spec, "🔥");
        assert!(has_ink(&rgba), "emoji rendered empty");
        assert!(
            rgba.chunks_exact(4)
                .any(|px| px[3] > 64 && (px[0] != px[1] || px[1] != px[2])),
            "expected colored emoji RGBA pixels, got monochrome/white"
        );
    }

    #[test]
    fn zwj_and_variation_selector_emoji_have_no_trailing_tofu() {
        let a = default_test_assets();
        let font = load_font(&a, "systemfont_arial");
        let spec = base_spec("systemfont_arial");
        let (w_heart, _, p_heart) = rasterize(font.as_ref(), &spec, "❤\u{FE0F}");
        let (w_zwj, _, p_zwj) = rasterize(font.as_ref(), &spec, "👨\u{200D}👩\u{200D}👧");
        let (w_single, _, _) = rasterize(font.as_ref(), &spec, "👩");
        assert!(has_ink(&p_heart) && has_ink(&p_zwj));
        // ❤ + VS16 should fit ~1 emoji width, not heart + separate .notdef box
        assert!(w_heart <= w_single + 16, "variation selector left trailing glyph ({w_heart} vs {w_single})");
        // ZWJ sequence should ligature or avoid giant unjoined 5-glyph expansion when color emoji font supports it
        assert!(w_zwj < w_single * 4, "unexpectedly wide ZWJ sequence ({w_zwj} vs single {w_single})");
    }

    #[test]
    fn workshop_3451208575_monofur_renders_arabic_and_mixed_titles() {
        let Some(a) = ws_assets("3451208575") else { return };
        let font = load_font(&a, "fonts/Monofur-PK7og.ttf").expect("Monofur");
        let mut spec = base_spec("fonts/Monofur-PK7og.ttf");
        spec.point_size = 10.0;
        spec.padding = [32.0, 32.0];
        spec.limit_width = true;
        spec.max_width = 500.0;
        spec.max_rows = Some(1);
        spec.ellipsis = true;

        let (wa, ha, pa) = rasterize(Some(&font), &spec, "بدر اليوتيوبي | البث التجريبي | قاع الإنترنت");
        let (wb, hb, pb) = rasterize(Some(&font), &spec, "برنامج بدر اليوتيوبي BadersShow");
        assert!(has_ink(&pa) && has_ink(&pb));
        assert!(wa <= 600 && wb <= 600);
        assert!(wa != wb || ha != hb || pa != pb);
    }

    fn line_ink_span(w: u32, h: u32, rgba: &[u8], y0: u32, y1: u32) -> (u32, u32) {
        let mut min_x = w;
        let mut max_x = 0u32;
        for y in y0.min(h)..y1.min(h) {
            for x in 0..w {
                let a = rgba[((y * w + x) * 4 + 3) as usize];
                if a > 32 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        assert!(min_x <= max_x, "no inked pixels in rows {y0}..{y1}");
        (min_x, max_x)
    }

    fn ink_row_bands(w: u32, h: u32, rgba: &[u8]) -> Vec<(u32, u32)> {
        let mut bands = Vec::new();
        let mut start: Option<u32> = None;
        for y in 0..h {
            let inked = (0..w).any(|x| rgba[((y * w + x) * 4 + 3) as usize] > 32);
            match (start, inked) {
                (None, true) => start = Some(y),
                (Some(s), false) => {
                    bands.push((s, y));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            bands.push((s, h));
        }
        bands
    }

    #[test]
    fn blockalign_justifies_wrapped_lines_and_keeps_last_line_halign() {
        let Some(font) = system_font() else { return };
        let sample = "alpha beta gamma delta epsilon";
        let mut spec = limited(None, false);
        spec.point_size = 10.0;
        spec.padding = [16.0, 16.0];
        spec.max_width = 360.0;
        spec.block_align = false;
        let (wu, hu, pu) = rasterize(Some(&font), &spec, sample);
        let bands_u = ink_row_bands(wu, hu, &pu);
        assert_eq!(bands_u.len(), 2, "expected 2 wrapped lines for sample, got {bands_u:?}");
        let (u0_l, u0_r) = line_ink_span(wu, hu, &pu, bands_u[0].0, bands_u[0].1);
        let (u1_l, u1_r) = line_ink_span(wu, hu, &pu, bands_u[1].0, bands_u[1].1);

        // Verify with blockalign=true across left, center, right
        for halign in [HAlign::Left, HAlign::Center, HAlign::Right] {
            spec.halign = halign;
            spec.block_align = true;
            let (wj, hj, pj) = rasterize(Some(&font), &spec, sample);
            assert_eq!(hj, hu, "height must not change for {halign:?}");
            let expected_w = (spec.max_width.ceil() + 2.0 * spec.padding[0]).round() as u32;
            assert_eq!(wj, expected_w, "quad width should equal max_width + padding for {halign:?}");

            let bands = ink_row_bands(wj, hj, &pj);
            assert_eq!(bands.len(), 2, "expected 2 bands for {halign:?}, got {bands:?}");
            let (j0_l, j0_r) = line_ink_span(wj, hj, &pj, bands[0].0, bands[0].1);
            let (j1_l, j1_r) = line_ink_span(wj, hj, &pj, bands[1].0, bands[1].1);

            // First (wrapped) line stretches past its unjustified right edge to fill max_width
            assert!(
                j0_r > u0_r + 10 && j0_l <= spec.padding[0] as u32 + 6 && j0_r >= wj - spec.padding[0] as u32 - 8,
                "{halign:?}: first line ({j0_l}..{j0_r}) should justify across max_width (unjustified {u0_l}..{u0_r}, w={wj})"
            );
            // Last (non-wrapped) line preserves its natural width and aligns per halign within wj
            let u1_w = u1_r - u1_l;
            let j1_w = j1_r - j1_l;
            assert!((j1_w as i32 - u1_w as i32).abs() <= 2, "{halign:?}: last line width changed ({j1_w} vs {u1_w})");
            match halign {
                HAlign::Left => assert!(j1_l <= j0_l + 4, "left last line {j1_l}..{j1_r} vs {j0_l}..{j0_r}"),
                HAlign::Center => {
                    let c1 = (j1_l + j1_r) as i32 / 2;
                    let cw = wj as i32 / 2;
                    assert!((c1 - cw).abs() <= 4, "center last line midpoint {c1} vs {cw}");
                }
                HAlign::Right => assert!((j1_r as i32 - j0_r as i32).abs() <= 4, "right last line {j1_l}..{j1_r} vs {j0_l}..{j0_r}"),
            }
        }
    }

    #[test]
    fn blockalign_noop_without_limitwidth_newlines_single_line_or_spaces() {
        let Some(font) = system_font() else { return };
        // Without limitwidth
        let mut s = base_spec("systemfont_arial");
        s.point_size = 10.0;
        s.padding = [16.0, 16.0];
        s.limit_width = false;
        s.max_width = 500.0;
        s.block_align = false;
        let a = rasterize(Some(&font), &s, "one two\nthree four five six");
        s.block_align = true;
        let b = rasterize(Some(&font), &s, "one two\nthree four five six");
        assert_eq!(a, b, "blockalign must be a no-op when limitwidth is false");

        // Hard newline inside limitwidth (short line before \n does not wrap)
        s.limit_width = true;
        s.max_width = 400.0;
        s.block_align = false;
        let a = rasterize(Some(&font), &s, "short line\nsecond short");
        s.block_align = true;
        let b = rasterize(Some(&font), &s, "short line\nsecond short");
        assert_eq!(a, b, "blockalign must not justify hard-newline or final lines");

        // Unbreakable single token without spaces
        s.max_width = 180.0;
        s.block_align = false;
        let a = rasterize(Some(&font), &s, "Supercalifragilisticexpialidocious");
        s.block_align = true;
        let b = rasterize(Some(&font), &s, "Supercalifragilisticexpialidocious");
        assert_eq!(a, b, "blockalign must be a no-op on wrapped lines with zero spaces");
    }

    #[test]
    fn blockalign_with_limitrows_ellipsis_and_bidi_wrapped_line() {
        let Some(font) = system_font() else { return };
        // limitrows=2, ellipsis=true: first line wrapped -> justified; second line truncated with ellipsis -> not justified
        let sample = "alpha beta gamma delta epsilon zeta eta theta";
        let mut s = limited(Some(2), true);
        s.point_size = 10.0;
        s.padding = [16.0, 16.0];
        s.max_width = 360.0;
        s.block_align = false;
        let (wu, hu, pu) = rasterize(Some(&font), &s, sample);
        let bands_u = ink_row_bands(wu, hu, &pu);
        assert_eq!(bands_u.len(), 2);
        let (_, u0_r) = line_ink_span(wu, hu, &pu, bands_u[0].0, bands_u[0].1);

        s.block_align = true;
        let (wj, hj, pj) = rasterize(Some(&font), &s, sample);
        let bands_j = ink_row_bands(wj, hj, &pj);
        assert_eq!(bands_j.len(), 2);
        let (_, j0_r) = line_ink_span(wj, hj, &pj, bands_j[0].0, bands_j[0].1);
        assert!(j0_r > u0_r + 10, "wrapped line before ellipsis cut should justify ({j0_r} vs {u0_r})");
        assert_eq!(s.pivot_offset([wj as f32, hj as f32]), [wj as f32 / 2.0, 0.0]);

        // limitrows=2, ellipsis=false: WE clears wrapped on the final displayed row (never justifies it)
        s.ellipsis = false;
        s.halign = HAlign::Center;
        s.block_align = false;
        let (wu2, hu2, pu2) = rasterize(Some(&font), &s, sample);
        let b_u2 = ink_row_bands(wu2, hu2, &pu2);
        let (u2_l, u2_r) = line_ink_span(wu2, hu2, &pu2, b_u2[1].0, b_u2[1].1);
        s.block_align = true;
        let (wj2, hj2, pj2) = rasterize(Some(&font), &s, sample);
        let b_j2 = ink_row_bands(wj2, hj2, &pj2);
        let (j2_l, j2_r) = line_ink_span(wj2, hj2, &pj2, b_j2[1].0, b_j2[1].1);
        let (u2_w, j2_w) = (u2_r - u2_l, j2_r - j2_l);
        assert!(
            (j2_w as i32 - u2_w as i32).abs() <= 2,
            "limitrows-truncated last row (ellipsis=false) must not justify ({j2_w} vs {u2_w})"
        );

        // Mixed BiDi / RTL wrapped line should stretch to max_width without collapsing
        let bidi = "بدر اليوتيوبي | البث التجريبي | قاع الإنترنت";
        let mut sb = base_spec("systemfont_arial");
        sb.point_size = 12.0;
        sb.padding = [16.0, 16.0];
        sb.limit_width = true;
        sb.max_width = 420.0;
        sb.block_align = false;
        let (w_bu, h_bu, _) = rasterize(Some(&font), &sb, bidi);
        sb.block_align = true;
        let (w_bj, h_bj, p_bj) = rasterize(Some(&font), &sb, bidi);
        assert!(has_ink(&p_bj));
        assert_eq!(h_bj, h_bu);
        let expected_bw = (sb.max_width.ceil() + 2.0 * sb.padding[0]).round() as u32;
        assert_eq!(w_bj, expected_bw, "bidi wrapped line should expand to max_width (got {w_bj} vs {w_bu})");
    }
}
