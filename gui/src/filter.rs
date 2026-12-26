//! Library metadata parsing, filters, and sorting for the desktop app.

use crate::model::{Item, read_json};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const UNSPECIFIED_TAG: &str = "Unspecified";
pub const UNKNOWN_RESOLUTION: &str = "Unknown";

/// Wallpaper Engine's resolution filter categories (`config.json` `filterinfo.installed.resolutiontags`),
/// plus `7680 x 4320` (`ui_workshop_tags_7680_x_4320`).
pub const RESOLUTION_ORDER: &[&str] = &[
    "1280 x 720",
    "1366 x 768",
    "1920 x 1080",
    "2560 x 1440",
    "3840 x 2160",
    "7680 x 4320",
    "Standard Definition",
    "Ultrawide 2560 x 1080",
    "Ultrawide 3440 x 1440",
    "Ultrawide Standard Definition",
    "Dual 3840 x 1080",
    "Dual 5120 x 1440",
    "Dual 7680 x 2160",
    "Dual Standard Definition",
    "Triple 4096 x 768",
    "Triple 5760 x 1080",
    "Triple 7680 x 1440",
    "Triple 11520 x 2160",
    "Triple Standard Definition",
    "Portrait 720 x 1280",
    "Portrait 1080 x 1920",
    "Portrait 1440 x 2560",
    "Portrait 2160 x 3840",
    "Portrait Standard Definition",
    "Dynamic resolution",
    "Other resolution",
];

const MAX_PKG_FILES: u32 = 100_000;
const MAX_PKG_INDEX_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROJECT_JSON_BYTES: u64 = 1024 * 1024;
const MAX_SCENE_JSON_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MP4_BOXES: usize = 4096;
const MAX_MP4_DEPTH: usize = 4;

fn read_json_capped(path: &Path, max_bytes: u64) -> Value {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= max_bytes => read_json(path),
        _ => Value::Null,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rating {
    Everyone,
    Questionable,
    Mature,
}

impl Rating {
    pub const ALL: [Rating; 3] = [Self::Everyone, Self::Questionable, Self::Mature];

    pub fn parse(raw: Option<&str>) -> Option<Self> {
        let s = raw?.trim();
        if s.eq_ignore_ascii_case("everyone") {
            Some(Self::Everyone)
        } else if s.eq_ignore_ascii_case("questionable") {
            Some(Self::Questionable)
        } else if s.eq_ignore_ascii_case("mature") {
            Some(Self::Mature)
        } else {
            None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Everyone => "Everyone",
            Self::Questionable => "Questionable",
            Self::Mature => "Mature",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RatingFilter {
    #[default]
    All,
    Rated(Rating),
    Unrated,
}

impl RatingFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Rated(r) => r.label(),
            Self::Unrated => "Unrated",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    #[default]
    Workshop,
    Local,
    Official,
}

impl Source {
    pub const ALL: [Source; 3] = [Self::Workshop, Self::Local, Self::Official];

    pub fn label(self) -> &'static str {
        match self {
            Self::Workshop => "Workshop",
            Self::Local => "Local",
            Self::Official => "Official",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResolutionInfo {
    Dynamic,
    Dimensions(u32, u32),
}

impl ResolutionInfo {
    pub fn category(self) -> &'static str {
        match self {
            Self::Dynamic => "Dynamic resolution",
            Self::Dimensions(w, h) => match (w, h) {
                (1280, 720) => "1280 x 720",
                (1366, 768) => "1366 x 768",
                (1920, 1080) => "1920 x 1080",
                (2560, 1440) => "2560 x 1440",
                (3840, 2160) => "3840 x 2160",
                (7680, 4320) => "7680 x 4320",
                (2560, 1080) => "Ultrawide 2560 x 1080",
                (3440, 1440) => "Ultrawide 3440 x 1440",
                (3840, 1080) => "Dual 3840 x 1080",
                (5120, 1440) => "Dual 5120 x 1440",
                (7680, 2160) => "Dual 7680 x 2160",
                (4096, 768) => "Triple 4096 x 768",
                (5760, 1080) => "Triple 5760 x 1080",
                (7680, 1440) => "Triple 7680 x 1440",
                (11520, 2160) => "Triple 11520 x 2160",
                (720, 1280) => "Portrait 720 x 1280",
                (1080, 1920) => "Portrait 1080 x 1920",
                (1440, 2560) => "Portrait 1440 x 2560",
                (2160, 3840) => "Portrait 2160 x 3840",
                _ => classify_sd_or_other(w, h),
            },
        }
    }

    pub fn display_label(self) -> String {
        match self {
            Self::Dynamic => "Dynamic".to_string(),
            Self::Dimensions(w, h) => format!("{w} × {h}"),
        }
    }
}

fn classify_sd_or_other(w: u32, h: u32) -> &'static str {
    if w == 0 || h == 0 {
        return "Other resolution";
    }
    let r = f64::from(w) / f64::from(h);
    if h > w && w < 720 && h < 1280 && (r - 9.0 / 16.0).abs() < 0.05 {
        "Portrait Standard Definition"
    } else if w < 1280 && h < 720 && (r - 16.0 / 9.0).abs() < 0.05 {
        "Standard Definition"
    } else if w < 2560 && h < 1080 && (r - 21.0 / 9.0).abs() < 0.15 {
        "Ultrawide Standard Definition"
    } else if w < 3840 && h < 1080 && (r - 32.0 / 9.0).abs() < 0.15 {
        "Dual Standard Definition"
    } else if w < 5760 && h < 1080 && (r - 48.0 / 9.0).abs() < 0.25 {
        "Triple Standard Definition"
    } else {
        "Other resolution"
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemMeta {
    pub rating: Option<Rating>,
    pub tags: Vec<String>,
    pub source: Source,
    pub resolution: Option<ResolutionInfo>,
    /// Whether resolution loading has completed (distinguishes pending scans from `Unknown`).
    pub resolution_done: bool,
    /// Modification time of `project.json` (or the item folder), in seconds since Unix epoch.
    pub modified: Option<u64>,
}

impl ItemMeta {
    /// Reads cheap `project.json` metadata and file mtime; deeper scene/MP4 resolution is loaded off the UI thread via [`load_resolution`].
    pub fn from_dir(dir: &Path) -> Self {
        let project = read_json_capped(&dir.join("project.json"), MAX_PROJECT_JSON_BYTES);
        let dep = preset_dir(dir, &project).map(|d| read_json_capped(&d.join("project.json"), MAX_PROJECT_JSON_BYTES));
        let mut meta = parse_meta_from_json(&project, dir, mtime_secs(dir));
        if let Some(dep_proj) = dep.as_ref() {
            if meta.rating.is_none() {
                meta.rating = Rating::parse(dep_proj.get("contentrating").and_then(Value::as_str));
            }
            if project.get("tags").is_none() {
                meta.tags = parse_tags(dep_proj);
            }
            if meta.resolution.is_none() {
                meta.resolution = dep_proj.get("resolution").and_then(Value::as_str).and_then(parse_resolution_str);
            }
        }
        meta.resolution_done = meta.resolution.is_some();
        meta
    }
}

fn parse_meta_from_json(project: &Value, path: &Path, modified: Option<u64>) -> ItemMeta {
    let resolution = project.get("resolution").and_then(Value::as_str).and_then(parse_resolution_str);
    ItemMeta {
        rating: Rating::parse(project.get("contentrating").and_then(Value::as_str)),
        tags: parse_tags(project),
        source: parse_source(project, path),
        resolution,
        resolution_done: resolution.is_some(),
        modified,
    }
}

fn parse_tags(project: &Value) -> Vec<String> {
    let Some(arr) = project.get("tags").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for v in arr {
        let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if !out.iter().any(|x| x.eq_ignore_ascii_case(s)) {
            out.push(s.to_string());
        }
    }
    out
}

fn has_workshop_id(project: &Value) -> bool {
    match project.get("workshopid") {
        Some(Value::String(s)) => {
            let t = s.trim();
            !t.is_empty() && t != "0"
        }
        Some(Value::Number(n)) => n.as_u64().is_some_and(|v| v > 0),
        _ => false,
    }
}

fn under_workshop_dir(path: &Path) -> bool {
    let parts: Vec<Option<&str>> = path
        .components()
        .map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();
    parts.windows(3).any(|w| {
        w[0].is_some_and(|s| s.eq_ignore_ascii_case("workshop"))
            && w[1].is_some_and(|s| s.eq_ignore_ascii_case("content"))
            && w[2] == Some("431960")
    })
}

fn parse_source(project: &Value, path: &Path) -> Source {
    if project.get("official").and_then(Value::as_bool) == Some(true) {
        Source::Official
    } else if has_workshop_id(project) || under_workshop_dir(path) {
        Source::Workshop
    } else {
        Source::Local
    }
}

fn parse_resolution_str(raw: &str) -> Option<ResolutionInfo> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("dynamic resolution") || s.eq_ignore_ascii_case("dynamic") {
        return Some(ResolutionInfo::Dynamic);
    }
    let tail = ["ultrawide ", "dual ", "triple ", "portrait "]
        .iter()
        .find_map(|p| s.get(..p.len()).filter(|h| h.eq_ignore_ascii_case(p)).map(|_| &s[p.len()..]))
        .unwrap_or(s);
    let (ws, hs) = tail.split_once('x').or_else(|| tail.split_once('X'))?;
    let w: u32 = ws.trim().parse().ok().filter(|&v: &u32| v > 0)?;
    let h: u32 = hs.trim().parse().ok().filter(|&v: &u32| v > 0)?;
    Some(ResolutionInfo::Dimensions(w, h))
}

fn mtime_secs(dir: &Path) -> Option<u64> {
    let meta = std::fs::metadata(dir.join("project.json"))
        .or_else(|_| std::fs::metadata(dir))
        .ok()?;
    meta.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

fn safe_rel_path(base: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains(['\\', '\0']) {
        return None;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return None;
    }
    for c in p.components() {
        if !matches!(c, Component::Normal(_)) {
            return None;
        }
    }
    Some(base.join(p))
}

fn preset_dir(dir: &Path, project: &Value) -> Option<PathBuf> {
    if project.get("preset").and_then(Value::as_object).is_none() {
        return None;
    }
    let dep = project.get("dependency")?.as_str()?;
    if dep.is_empty() || dep.contains(['/', '\\', '.', '\0']) {
        return None;
    }
    Some(dir.with_file_name(dep))
}

fn json_dim(v: Option<&Value>) -> Option<u32> {
    let v = v?;
    let n = v.as_u64().or_else(|| {
        let f = v.as_f64()?;
        (f.is_finite() && f > 0.0 && f.fract() == 0.0 && f <= u32::MAX as f64).then_some(f as u64)
    })?;
    (n > 0 && n <= u32::MAX as u64).then_some(n as u32)
}

fn parse_scene_ortho(scene: &Value) -> Option<ResolutionInfo> {
    let ortho = scene.get("general")?.get("orthogonalprojection")?;
    if ortho.get("auto").and_then(Value::as_bool) == Some(true) {
        return Some(ResolutionInfo::Dynamic);
    }
    Some(ResolutionInfo::Dimensions(json_dim(ortho.get("width"))?, json_dim(ortho.get("height"))?))
}

fn read_u32_le(r: &mut impl Read) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn read_sized_string(r: &mut impl Read, max: u32) -> Option<String> {
    let n = read_u32_le(r)?;
    if n > max {
        return None;
    }
    let mut b = vec![0u8; n as usize];
    r.read_exact(&mut b).ok()?;
    String::from_utf8(b).ok()
}

fn pkg_scene_resolution(pkg_path: &Path, scene_name: &str) -> Option<ResolutionInfo> {
    let file = File::open(pkg_path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut r = BufReader::new(file);
    let version = read_sized_string(&mut r, 64)?;
    if !version.starts_with("PKGV") {
        return None;
    }
    let count = read_u32_le(&mut r)?;
    if count > MAX_PKG_FILES {
        return None;
    }
    let mut exact: Option<(u64, u64)> = None;
    let mut fallback: Option<(u64, u64)> = None;
    let mut index_bytes = 0usize;
    for _ in 0..count {
        let name = read_sized_string(&mut r, 4096)?;
        index_bytes = index_bytes.checked_add(name.len().saturating_add(12))?;
        if index_bytes > MAX_PKG_INDEX_BYTES {
            return None;
        }
        let offset = u64::from(read_u32_le(&mut r)?);
        let len = u64::from(read_u32_le(&mut r)?);
        if !scene_name.is_empty() && name == scene_name {
            exact = Some((offset, len));
        } else if fallback.is_none() && (name == "scene.json" || name == "gifscene.json") {
            fallback = Some((offset, len));
        }
    }
    let data_start = r.stream_position().ok()?;
    let (offset, len) = exact.or(fallback)?;
    let start = data_start.checked_add(offset)?;
    let end = start.checked_add(len)?;
    if end > file_len || len > MAX_SCENE_JSON_BYTES {
        return None;
    }
    let mut file = r.into_inner();
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).ok()?;
    let raw = buf.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&buf);
    let scene: Value = serde_json::from_slice(raw).ok()?;
    parse_scene_ortho(&scene)
}

fn parse_tkhd(buf: &[u8]) -> Option<(u32, u32)> {
    let ver = *buf.first()?;
    let (mat_off, dim_off) = match ver {
        0 => (40usize, 76usize),
        1 => (52usize, 88usize),
        _ => return None,
    };
    if buf.len() < dim_off + 8 {
        return None;
    }
    let be = |off: usize| u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
    let (w, h) = (be(dim_off) >> 16, be(dim_off + 4) >> 16);
    if w == 0 || h == 0 {
        return None;
    }
    let (a, b, c, d) = (be(mat_off), be(mat_off + 4), be(mat_off + 12), be(mat_off + 16));
    if a == 0 && d == 0 && (b != 0 || c != 0) {
        Some((h, w))
    } else {
        Some((w, h))
    }
}

fn scan_mp4_boxes(f: &mut File, mut pos: u64, end: u64, depth: usize, seen: &mut usize) -> Option<(u32, u32)> {
    if depth > MAX_MP4_DEPTH {
        return None;
    }
    while pos.checked_add(8).is_some_and(|p| p <= end) {
        if *seen >= MAX_MP4_BOXES {
            return None;
        }
        *seen += 1;
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 8];
        f.read_exact(&mut hdr).ok()?;
        let raw_size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, hdr_len) = match raw_size {
            0 => (end - pos, 8u64),
            1 => {
                if pos.checked_add(16).is_none_or(|p| p > end) {
                    return None;
                }
                let mut ext = [0u8; 8];
                f.read_exact(&mut ext).ok()?;
                (u64::from_be_bytes(ext), 16u64)
            }
            n => (u64::from(n), 8u64),
        };
        if box_size < hdr_len {
            return None;
        }
        let next = pos.checked_add(box_size)?;
        if next > end {
            return None;
        }
        if kind == *b"moov" || kind == *b"trak" {
            if let Some(dim) = scan_mp4_boxes(f, pos + hdr_len, next, depth + 1, seen) {
                return Some(dim);
            }
        } else if kind == *b"tkhd" {
            let want = (box_size - hdr_len).min(96) as usize;
            let mut buf = [0u8; 96];
            f.read_exact(&mut buf[..want]).ok()?;
            if let Some(dim) = parse_tkhd(&buf[..want]) {
                return Some(dim);
            }
        }
        pos = next;
    }
    None
}

fn mp4_video_size(path: &Path) -> Option<(u32, u32)> {
    let ext = path.extension().and_then(|e| e.to_str())?;
    if !["mp4", "m4v", "mov"].iter().any(|x| ext.eq_ignore_ascii_case(x)) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let mut seen = 0;
    scan_mp4_boxes(&mut file, 0, end, 0, &mut seen)
}

/// Reads resolution without spawning external tools: `project.json`, scene `orthogonalprojection` (loose or in `.pkg`), or MP4 `tkhd`.
pub fn load_resolution(dir: &Path, kind: &str) -> Option<ResolutionInfo> {
    let project = read_json_capped(&dir.join("project.json"), MAX_PROJECT_JSON_BYTES);
    if let Some(r) = project.get("resolution").and_then(Value::as_str).and_then(parse_resolution_str) {
        return Some(r);
    }
    let content_dir = preset_dir(dir, &project).unwrap_or_else(|| dir.to_path_buf());
    let content_proj = if content_dir == dir { project } else { read_json_capped(&content_dir.join("project.json"), MAX_PROJECT_JSON_BYTES) };
    if let Some(r) = content_proj.get("resolution").and_then(Value::as_str).and_then(parse_resolution_str) {
        return Some(r);
    }
    let eff_kind = if !kind.is_empty() {
        kind.to_lowercase()
    } else {
        content_proj.get("type").and_then(Value::as_str).unwrap_or("").to_lowercase()
    };
    let file_name = content_proj.get("file").and_then(Value::as_str).unwrap_or("");
    match eff_kind.as_str() {
        "scene" => {
            if let Some(rel_path) = safe_rel_path(&content_dir, file_name) {
                if rel_path.is_file()
                    && rel_path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json"))
                    && let Some(r) = parse_scene_ortho(&read_json_capped(&rel_path, MAX_SCENE_JSON_BYTES))
                {
                    return Some(r);
                }
                let pkg = rel_path.with_extension("pkg");
                if pkg.is_file()
                    && let Some(r) = pkg_scene_resolution(&pkg, file_name)
                {
                    return Some(r);
                }
            }
            ["scene.pkg", "gifscene.pkg"]
                .iter()
                .map(|n| content_dir.join(n))
                .find(|p| p.is_file())
                .and_then(|p| pkg_scene_resolution(&p, file_name))
        }
        "video" => {
            let video_path = safe_rel_path(&content_dir, file_name)?;
            let (w, h) = mp4_video_size(&video_path)?;
            Some(ResolutionInfo::Dimensions(w, h))
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortBy {
    #[default]
    Name,
    Modified,
    Rating,
    Type,
}

impl SortBy {
    pub const ALL: [SortBy; 4] = [Self::Name, Self::Modified, Self::Rating, Self::Type];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Modified => "Modified",
            Self::Rating => "Age rating",
            Self::Type => "Type",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    pub search: String,
    pub kind: &'static str,
    pub rating: RatingFilter,
    pub tag: Option<String>,
    pub resolution: Option<String>,
    pub source: Option<Source>,
    pub sort: SortBy,
    pub descending: bool,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            search: String::new(),
            kind: "All",
            rating: RatingFilter::All,
            tag: None,
            resolution: None,
            source: None,
            sort: SortBy::Name,
            descending: false,
        }
    }
}

impl Filter {
    pub fn is_filtered(&self) -> bool {
        !self.search.is_empty()
            || self.kind != "All"
            || self.rating != RatingFilter::All
            || self.tag.is_some()
            || self.resolution.is_some()
            || self.source.is_some()
    }

    pub fn reset_filters(&mut self) {
        self.search.clear();
        self.kind = "All";
        self.rating = RatingFilter::All;
        self.tag = None;
        self.resolution = None;
        self.source = None;
    }
}

fn matches_item(item: &Item, meta: &ItemMeta, filter: &Filter, query_lower: &str) -> bool {
    if filter.kind != "All" && !item.kind.eq_ignore_ascii_case(filter.kind) {
        return false;
    }
    if !query_lower.is_empty()
        && !item.title.to_lowercase().contains(query_lower)
        && !item.id.to_lowercase().contains(query_lower)
    {
        return false;
    }
    let rating_ok = match filter.rating {
        RatingFilter::All => true,
        RatingFilter::Rated(r) => meta.rating == Some(r),
        RatingFilter::Unrated => meta.rating.is_none(),
    };
    if !rating_ok {
        return false;
    }
    let tag_ok = match filter.tag.as_deref() {
        None => true,
        Some(UNSPECIFIED_TAG) => {
            meta.tags.is_empty() || meta.tags.iter().any(|t| t.eq_ignore_ascii_case(UNSPECIFIED_TAG))
        }
        Some(want) => meta.tags.iter().any(|t| t.eq_ignore_ascii_case(want)),
    };
    if !tag_ok {
        return false;
    }
    let res_ok = match filter.resolution.as_deref() {
        None => true,
        Some(UNKNOWN_RESOLUTION) => meta.resolution_done && meta.resolution.is_none(),
        Some(cat) => meta.resolution.is_some_and(|r| r.category() == cat),
    };
    if !res_ok {
        return false;
    }
    filter.source.is_none_or(|s| meta.source == s)
}

fn cmp_opt_ord<T: Ord>(a: Option<T>, b: Option<T>, desc: bool) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            let ord = x.cmp(&y);
            if desc { ord.reverse() } else { ord }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_items(a: &Item, ma: &ItemMeta, b: &Item, mb: &ItemMeta, sort: SortBy, desc: bool) -> Ordering {
    let tie = || a.title.to_lowercase().cmp(&b.title.to_lowercase()).then_with(|| a.id.cmp(&b.id));
    let primary = match sort {
        SortBy::Name => {
            let ord = a.title.to_lowercase().cmp(&b.title.to_lowercase());
            if desc { ord.reverse() } else { ord }
        }
        SortBy::Modified => cmp_opt_ord(ma.modified, mb.modified, desc),
        SortBy::Rating => cmp_opt_ord(ma.rating, mb.rating, desc),
        SortBy::Type => {
            let ord = a.kind.to_lowercase().cmp(&b.kind.to_lowercase());
            if desc { ord.reverse() } else { ord }
        }
    };
    primary.then_with(tie)
}

pub fn apply<'a>(items: &'a [Item], metas: &HashMap<String, ItemMeta>, filter: &Filter) -> Vec<&'a Item> {
    let default_meta = ItemMeta::default();
    let q = filter.search.to_lowercase();
    let mut out: Vec<&'a Item> = items
        .iter()
        .filter(|it| {
            let meta = metas.get(&it.id).unwrap_or(&default_meta);
            matches_item(it, meta, filter, &q)
        })
        .collect();
    out.sort_by(|a, b| {
        let ma = metas.get(&a.id).unwrap_or(&default_meta);
        let mb = metas.get(&b.id).unwrap_or(&default_meta);
        cmp_items(a, ma, b, mb, filter.sort, filter.descending)
    });
    out
}

pub fn available_tags(items: &[Item], metas: &HashMap<String, ItemMeta>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut has_empty = false;
    for it in items {
        let Some(m) = metas.get(&it.id) else {
            has_empty = true;
            continue;
        };
        if m.tags.is_empty() {
            has_empty = true;
        }
        for t in &m.tags {
            if !seen.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                seen.push(t.clone());
            }
        }
    }
    seen.sort_by_key(|t| t.to_lowercase());
    if has_empty && !seen.iter().any(|x| x.eq_ignore_ascii_case(UNSPECIFIED_TAG)) {
        seen.push(UNSPECIFIED_TAG.to_string());
    }
    seen
}

pub fn has_unrated(items: &[Item], metas: &HashMap<String, ItemMeta>) -> bool {
    items.iter().any(|it| metas.get(&it.id).and_then(|m| m.rating).is_none())
}

pub fn available_resolutions(items: &[Item], metas: &HashMap<String, ItemMeta>) -> Vec<&'static str> {
    let mut present: HashSet<&'static str> = HashSet::new();
    let mut has_unknown = false;
    for it in items {
        match metas.get(&it.id) {
            Some(m) => match m.resolution {
                Some(r) => {
                    present.insert(r.category());
                }
                None if m.resolution_done => has_unknown = true,
                None => {}
            },
            None => {}
        }
    }
    let mut out: Vec<&'static str> = RESOLUTION_ORDER.iter().copied().filter(|c| present.contains(c)).collect();
    if has_unknown {
        out.push(UNKNOWN_RESOLUTION);
    }
    out
}

pub fn available_sources(items: &[Item], metas: &HashMap<String, ItemMeta>) -> Vec<Source> {
    let mut present = Vec::new();
    for s in Source::ALL {
        if items.iter().any(|it| metas.get(&it.id).map_or(Source::Workshop, |m| m.source) == s) {
            present.push(s);
        }
    }
    present
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(id: &str, kind: &str, title: &str) -> Item {
        Item {
            id: id.into(),
            kind: kind.into(),
            title: title.into(),
            supported: true,
            path: PathBuf::from(format!("/steam/steamapps/workshop/content/431960/{id}")),
            sound: true,
            mouse: true,
            particles: false,
            audio: false,
            aspect: None,
            align: true,
        }
    }

    fn meta(rating: Option<Rating>, tags: &[&str], source: Source, resolution: Option<ResolutionInfo>, modified: Option<u64>) -> ItemMeta {
        ItemMeta {
            rating,
            tags: tags.iter().map(|s| (*s).to_string()).collect(),
            source,
            resolution,
            resolution_done: true,
            modified,
        }
    }

    fn build_pkg(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let push_str = |o: &mut Vec<u8>, s: &str| {
            o.extend((s.len() as u32).to_le_bytes());
            o.extend(s.as_bytes());
        };
        push_str(&mut out, "PKGV0022");
        out.extend((files.len() as u32).to_le_bytes());
        let mut off = 0u32;
        for (name, data) in files {
            push_str(&mut out, name);
            out.extend(off.to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            off += data.len() as u32;
        }
        for (_, data) in files {
            out.extend(*data);
        }
        out
    }

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend(((8 + payload.len()) as u32).to_be_bytes());
        out.extend(kind);
        out.extend(payload);
        out
    }

    fn tkhd_box(version: u8, w: u32, h: u32, rotated_90: bool) -> Vec<u8> {
        let (mat_off, dim_off, len) = if version == 0 { (40, 76, 84) } else { (52, 88, 96) };
        let mut payload = vec![0u8; len];
        payload[0] = version;
        if rotated_90 {
            payload[mat_off + 4..mat_off + 8].copy_from_slice(&0x0001_0000u32.to_be_bytes());
            payload[mat_off + 12..mat_off + 16].copy_from_slice(&0xffff_0000u32.to_be_bytes());
        } else {
            payload[mat_off..mat_off + 4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
            payload[mat_off + 16..mat_off + 20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        }
        payload[dim_off..dim_off + 4].copy_from_slice(&(w << 16).to_be_bytes());
        payload[dim_off + 4..dim_off + 8].copy_from_slice(&(h << 16).to_be_bytes());
        mp4_box(b"tkhd", &payload)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_filter_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rating_parses_case_insensitively_and_handles_missing_or_unknown() {
        assert_eq!(Rating::parse(Some("Everyone")), Some(Rating::Everyone));
        assert_eq!(Rating::parse(Some(" questionable ")), Some(Rating::Questionable));
        assert_eq!(Rating::parse(Some("MATURE")), Some(Rating::Mature));
        assert_eq!(Rating::parse(Some("")), None);
        assert_eq!(Rating::parse(Some("Other")), None);
        assert_eq!(Rating::parse(None), None);
    }

    #[test]
    fn tags_parse_trim_deduplicate_and_handle_missing_or_non_array() {
        let m = parse_meta_from_json(&json!({"tags": [" Anime ", "anime", "", 42, "Game"]}), Path::new("/local/1"), None);
        assert_eq!(m.tags, ["Anime", "Game"]);
        assert!(parse_meta_from_json(&json!({"tags": "Anime"}), Path::new("/local/1"), None).tags.is_empty());
        assert!(parse_meta_from_json(&json!({}), Path::new("/local/1"), None).tags.is_empty());
    }

    #[test]
    fn source_classifies_official_workshop_and_local() {
        assert_eq!(parse_source(&json!({"official": true, "workshopid": "123"}), Path::new("/w/1")), Source::Official);
        assert_eq!(parse_source(&json!({"workshopid": "123"}), Path::new("/custom/123")), Source::Workshop);
        assert_eq!(parse_source(&json!({"workshopid": 921617616}), Path::new("/custom/921617616")), Source::Workshop);
        assert_eq!(parse_source(&json!({}), Path::new("/home/u/.local/share/Steam/steamapps/workshop/content/431960/1704451349")), Source::Workshop);
        assert_eq!(parse_source(&json!({"workshopid": "0"}), Path::new("/custom/my_wallpaper")), Source::Local);
        assert_eq!(parse_source(&json!({"workshopid": ""}), Path::new("/custom/my_workshop_431960")), Source::Local);
    }

    #[test]
    fn meta_from_dir_reads_project_json_mtime_and_preset_fallbacks() {
        let ws = temp_dir("preset");
        let (dep, pre, evil) = (ws.join("111"), ws.join("222"), ws.join("333"));
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::create_dir_all(&pre).unwrap();
        std::fs::create_dir_all(&evil).unwrap();
        std::fs::write(dep.join("project.json"), r#"{"contentrating":"Questionable","tags":["Relaxing"],"resolution":"1920 x 1080"}"#).unwrap();
        std::fs::write(pre.join("project.json"), r#"{"dependency":"111","preset":{},"tags":["Anime"]}"#).unwrap();
        std::fs::write(evil.join("project.json"), r#"{"dependency":"../outside","preset":{},"contentrating":"Mature"}"#).unwrap();
        let stray = ws.join("444");
        std::fs::create_dir_all(&stray).unwrap();
        std::fs::write(stray.join("project.json"), r#"{"dependency":"111","contentrating":"Mature"}"#).unwrap();

        let m = ItemMeta::from_dir(&pre);
        assert_eq!(m.rating, Some(Rating::Questionable));
        assert_eq!(m.tags, ["Anime"]);
        assert_eq!(m.resolution, Some(ResolutionInfo::Dimensions(1920, 1080)));
        assert!(m.resolution_done);
        assert!(m.modified.is_some());

        let m_stray = ItemMeta::from_dir(&stray);
        assert_eq!(m_stray.rating, Some(Rating::Mature));
        assert_eq!(m_stray.resolution, None);
        assert!(!m_stray.resolution_done);
        assert!(preset_dir(&stray, &json!({"dependency": "111"})).is_none());

        let m_evil = ItemMeta::from_dir(&evil);
        assert_eq!(m_evil.rating, Some(Rating::Mature));
        assert!(preset_dir(&evil, &json!({"dependency": "../outside", "preset": {}})).is_none());

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn resolution_str_and_categories_match_wallpaper_engine() {
        assert_eq!(parse_resolution_str("1920x1080"), Some(ResolutionInfo::Dimensions(1920, 1080)));
        assert_eq!(parse_resolution_str("Dual 7680 x 2160"), Some(ResolutionInfo::Dimensions(7680, 2160)));
        assert_eq!(parse_resolution_str("Dynamic resolution"), Some(ResolutionInfo::Dynamic));
        assert_eq!(parse_resolution_str("0x1080"), None);
        assert_eq!(parse_resolution_str("日本語"), None);

        let cases = [
            (ResolutionInfo::Dimensions(1920, 1080), "1920 x 1080"),
            (ResolutionInfo::Dimensions(2560, 1440), "2560 x 1440"),
            (ResolutionInfo::Dimensions(3840, 2160), "3840 x 2160"),
            (ResolutionInfo::Dimensions(7680, 4320), "7680 x 4320"),
            (ResolutionInfo::Dimensions(1024, 576), "Standard Definition"),
            (ResolutionInfo::Dimensions(3440, 1440), "Ultrawide 3440 x 1440"),
            (ResolutionInfo::Dimensions(1280, 540), "Ultrawide Standard Definition"),
            (ResolutionInfo::Dimensions(7680, 2160), "Dual 7680 x 2160"),
            (ResolutionInfo::Dimensions(2560, 720), "Dual Standard Definition"),
            (ResolutionInfo::Dimensions(5760, 1080), "Triple 5760 x 1080"),
            (ResolutionInfo::Dimensions(3840, 720), "Triple Standard Definition"),
            (ResolutionInfo::Dimensions(1080, 1920), "Portrait 1080 x 1920"),
            (ResolutionInfo::Dimensions(540, 960), "Portrait Standard Definition"),
            (ResolutionInfo::Dimensions(1922, 1080), "Other resolution"),
            (ResolutionInfo::Dimensions(2480, 1396), "Other resolution"),
            (ResolutionInfo::Dimensions(770, 370), "Other resolution"),
            (ResolutionInfo::Dynamic, "Dynamic resolution"),
        ];
        for (info, want) in cases {
            assert_eq!(info.category(), want, "{info:?}");
            assert!(RESOLUTION_ORDER.contains(&info.category()), "{want} missing from RESOLUTION_ORDER");
        }
    }

    #[test]
    fn scene_ortho_and_pkg_resolution_parse_safely_and_reject_bad_packages() {
        assert_eq!(parse_scene_ortho(&json!({"general": {"orthogonalprojection": {"width": 1920, "height": 1080}}})), Some(ResolutionInfo::Dimensions(1920, 1080)));
        assert_eq!(parse_scene_ortho(&json!({"general": {"orthogonalprojection": {"width": 2560.0, "height": 1440.0}}})), Some(ResolutionInfo::Dimensions(2560, 1440)));
        assert_eq!(parse_scene_ortho(&json!({"general": {"orthogonalprojection": {"auto": true}}})), Some(ResolutionInfo::Dynamic));
        assert_eq!(parse_scene_ortho(&json!({"general": {"orthogonalprojection": {"width": 0, "height": 1080}}})), None);

        let dir = temp_dir("pkg");
        let bom_scene = b"\xef\xbb\xbf{\"general\":{\"orthogonalprojection\":{\"width\":3840,\"height\":2160}}}";
        let pkg_path = dir.join("scene.pkg");
        std::fs::write(&pkg_path, build_pkg(&[("scene.json", bom_scene)])).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type":"scene","file":"scene.json"}"#).unwrap();
        assert_eq!(load_resolution(&dir, "scene"), Some(ResolutionInfo::Dimensions(3840, 2160)));

        std::fs::write(dir.join("gifscene.pkg"), build_pkg(&[("gifscene.json", br#"{"general":{"orthogonalprojection":{"auto":true}}}"#)])).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type":"scene","file":"gifscene.json"}"#).unwrap();
        assert_eq!(load_resolution(&dir, "scene"), Some(ResolutionInfo::Dynamic));

        let loose = dir.join("loose.json");
        std::fs::write(&loose, r#"{"general":{"orthogonalprojection":{"width":1080,"height":1920}}}"#).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type":"scene","file":"loose.json"}"#).unwrap();
        assert_eq!(load_resolution(&dir, "scene"), Some(ResolutionInfo::Dimensions(1080, 1920)));

        let bad_magic = dir.join("bad.pkg");
        std::fs::write(&bad_magic, b"\x04\x00\x00\x00NOPE").unwrap();
        assert_eq!(pkg_scene_resolution(&bad_magic, "scene.json"), None);

        let mut bad_bounds = Vec::new();
        bad_bounds.extend(8u32.to_le_bytes());
        bad_bounds.extend(b"PKGV0022");
        bad_bounds.extend(1u32.to_le_bytes());
        bad_bounds.extend(10u32.to_le_bytes());
        bad_bounds.extend(b"scene.json");
        bad_bounds.extend(100u32.to_le_bytes());
        bad_bounds.extend(50u32.to_le_bytes());
        let bad_bounds_path = dir.join("bounds.pkg");
        std::fs::write(&bad_bounds_path, bad_bounds).unwrap();
        assert_eq!(pkg_scene_resolution(&bad_bounds_path, "scene.json"), None);

        assert!(safe_rel_path(&dir, "../escape.json").is_none());
        assert!(safe_rel_path(&dir, "/abs/scene.json").is_none());
        assert!(safe_rel_path(&dir, "a\\b.json").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mp4_tkhd_reads_v0_v1_rotation_audio_first_and_moov_after_mdat() {
        let dir = temp_dir("mp4");

        let audio_trak = mp4_box(b"trak", &tkhd_box(0, 0, 0, false));
        let video_trak = mp4_box(b"trak", &tkhd_box(0, 1920, 1080, false));
        let moov = mp4_box(b"moov", &[audio_trak, video_trak].concat());
        let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00");
        let mdat = mp4_box(b"mdat", &[0u8; 64]);

        let p_after = dir.join("after.mp4");
        std::fs::write(&p_after, [&ftyp[..], &mdat[..], &moov[..]].concat()).unwrap();
        assert_eq!(mp4_video_size(&p_after), Some((1920, 1080)));

        let v1_moov = mp4_box(b"moov", &mp4_box(b"trak", &tkhd_box(1, 2560, 1440, false)));
        let p_v1 = dir.join("v1.mp4");
        std::fs::write(&p_v1, [&ftyp[..], &v1_moov[..], &mdat[..]].concat()).unwrap();
        assert_eq!(mp4_video_size(&p_v1), Some((2560, 1440)));

        let rot_moov = mp4_box(b"moov", &mp4_box(b"trak", &tkhd_box(0, 1920, 1080, true)));
        let p_rot = dir.join("rot.mp4");
        std::fs::write(&p_rot, [&ftyp[..], &rot_moov[..]].concat()).unwrap();
        assert_eq!(mp4_video_size(&p_rot), Some((1080, 1920)));

        let p_bad = dir.join("bad.mp4");
        std::fs::write(&p_bad, b"\x00\x00\x00\x02ftyp").unwrap();
        assert_eq!(mp4_video_size(&p_bad), None);

        let p_webm = dir.join("skip.webm");
        std::fs::write(&p_webm, [&ftyp[..], &moov[..]].concat()).unwrap();
        assert_eq!(mp4_video_size(&p_webm), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fixture() -> (Vec<Item>, HashMap<String, ItemMeta>) {
        let items = vec![
            item("1", "scene", "Zeta"),
            item("2", "video", "Alpha"),
            item("3", "web", "Middle"),
            item("4", "scene", "alpha"),
            item("5", "video", "Unrated Clip"),
        ];
        let metas = HashMap::from([
            ("1".into(), meta(Some(Rating::Everyone), &["Anime", "Relaxing"], Source::Workshop, Some(ResolutionInfo::Dimensions(3840, 2160)), Some(300))),
            ("2".into(), meta(Some(Rating::Questionable), &["Cyberpunk"], Source::Local, Some(ResolutionInfo::Dimensions(1920, 1080)), Some(100))),
            ("3".into(), meta(Some(Rating::Mature), &[], Source::Official, Some(ResolutionInfo::Dynamic), None)),
            ("4".into(), meta(Some(Rating::Everyone), &["anime", "Game"], Source::Workshop, Some(ResolutionInfo::Dimensions(1080, 1920)), Some(200))),
            ("5".into(), meta(None, &["Unspecified"], Source::Local, None, Some(150))),
        ]);
        (items, metas)
    }

    fn ids(v: Vec<&Item>) -> Vec<&str> {
        v.into_iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn filter_by_each_dimension_and_combined() {
        let (items, metas) = fixture();

        let by_type = Filter { kind: "Video", ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_type)), ["2", "5"]);

        let by_search = Filter { search: "ALPHA".into(), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_search)), ["2", "4"]);

        let by_id = Filter { search: "3".into(), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_id)), ["3"]);

        let by_rating = Filter { rating: RatingFilter::Rated(Rating::Everyone), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_rating)), ["4", "1"]);

        let by_unrated = Filter { rating: RatingFilter::Unrated, ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_unrated)), ["5"]);

        let by_tag = Filter { tag: Some("Anime".into()), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_tag)), ["4", "1"]);

        let by_unspecified = Filter { tag: Some(UNSPECIFIED_TAG.into()), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_unspecified)), ["3", "5"]);

        let by_res = Filter { resolution: Some("Portrait 1080 x 1920".into()), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_res)), ["4"]);

        let by_unknown_res = Filter { resolution: Some(UNKNOWN_RESOLUTION.into()), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_unknown_res)), ["5"]);

        let by_source = Filter { source: Some(Source::Local), ..Default::default() };
        assert_eq!(ids(apply(&items, &metas, &by_source)), ["2", "5"]);

        let mut combined = Filter {
            kind: "Scene",
            rating: RatingFilter::Rated(Rating::Everyone),
            tag: Some("Game".into()),
            resolution: Some("Portrait 1080 x 1920".into()),
            source: Some(Source::Workshop),
            ..Default::default()
        };
        assert!(combined.is_filtered());
        assert_eq!(ids(apply(&items, &metas, &combined)), ["4"]);

        combined.sort = SortBy::Modified;
        combined.descending = true;
        combined.reset_filters();
        assert!(!combined.is_filtered());
        assert_eq!(combined.sort, SortBy::Modified);
        assert!(combined.descending);
        assert_eq!(apply(&items, &metas, &combined).len(), 5);
    }

    #[test]
    fn sort_modes_order_asc_and_desc_with_missing_values_last() {
        let (items, metas) = fixture();

        let sort = |s: SortBy, descending: bool| {
            let f = Filter { sort: s, descending, ..Default::default() };
            ids(apply(&items, &metas, &f))
        };

        assert_eq!(sort(SortBy::Name, false), ["2", "4", "3", "5", "1"]);
        assert_eq!(sort(SortBy::Name, true), ["1", "5", "3", "2", "4"]);

        assert_eq!(sort(SortBy::Modified, false), ["2", "5", "4", "1", "3"]);
        assert_eq!(sort(SortBy::Modified, true), ["1", "4", "5", "2", "3"]);

        assert_eq!(sort(SortBy::Rating, false), ["4", "1", "2", "3", "5"]);
        assert_eq!(sort(SortBy::Rating, true), ["3", "2", "4", "1", "5"]);

        assert_eq!(sort(SortBy::Type, false), ["4", "1", "2", "5", "3"]);
        assert_eq!(sort(SortBy::Type, true), ["3", "2", "5", "4", "1"]);
    }

    #[test]
    fn available_helpers_list_only_present_values_in_order() {
        let (items, metas) = fixture();
        assert_eq!(available_tags(&items, &metas), ["Anime", "Cyberpunk", "Game", "Relaxing", "Unspecified"]);
        assert!(has_unrated(&items, &metas));
        assert_eq!(available_resolutions(&items, &metas), ["1920 x 1080", "3840 x 2160", "Portrait 1080 x 1920", "Dynamic resolution", "Unknown"]);
        assert_eq!(available_sources(&items, &metas), [Source::Workshop, Source::Local, Source::Official]);

        let mut pending = metas.clone();
        pending.get_mut("5").unwrap().resolution_done = false;
        assert!(!available_resolutions(&items, &pending).contains(&UNKNOWN_RESOLUTION));
        let unk = Filter { resolution: Some(UNKNOWN_RESOLUTION.into()), ..Default::default() };
        assert!(apply(&items, &pending, &unk).is_empty());
    }
}
