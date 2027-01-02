//! How a monitor is split into regions: an equal grid, or lines that each divide a region in two.
//! The desktop app compiles this file as well, so both number, bound and edit splits the same way.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

pub const MAX_SPLIT_AXIS: u8 = 4;
/// The most regions one monitor is split into, as in a 4x4 grid.
pub const MAX_REGIONS: usize = 16;
/// The most lines around one region.
pub const MAX_DEPTH: usize = 8;
pub const MIN_POSITION: f64 = 0.05;
pub const MAX_POSITION: f64 = 0.95;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// A line from top to bottom: its sides are left and right.
    Vertical,
    /// A line from left to right: its sides are top and bottom.
    Horizontal,
}

impl Direction {
    fn axis(self) -> usize {
        match self {
            Direction::Vertical => 0,
            Direction::Horizontal => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Direction::Vertical => "vertical",
            Direction::Horizontal => "horizontal",
        }
    }
}

/// What is on one side of a line: another line, or a region.
pub type Side = Option<Box<Line>>;

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub direction: Direction,
    /// Where the line is, as a fraction of the region it divides.
    pub position: f64,
    /// Left and right of a vertical line, top and bottom of a horizontal one.
    pub sides: [Side; 2],
}

/// Regions are numbered along the lines, first side first; that is row by row for a grid.
#[derive(Clone, Debug, PartialEq)]
pub enum Split {
    Grid { cols: u8, rows: u8 },
    /// Shared, as the regions are copied for each frame that is put together on a monitor.
    Lines(Arc<Line>),
}

impl Default for Split {
    fn default() -> Self {
        Self::unsplit()
    }
}

impl Split {
    pub const fn unsplit() -> Self {
        Split::Grid { cols: 1, rows: 1 }
    }

    pub fn grid(cols: u8, rows: u8) -> Option<Self> {
        ((1..=MAX_SPLIT_AXIS).contains(&cols) && (1..=MAX_SPLIT_AXIS).contains(&rows)).then_some(Split::Grid { cols, rows })
    }

    pub fn is_active(&self) -> bool {
        *self != Self::unsplit()
    }

    /// `off` or an equal grid such as `2x1`.
    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("none") {
            return Some(Self::unsplit());
        }
        let (c, r) = t.split_once(['x', 'X', '×'])?;
        Self::grid(c.trim().parse().ok()?, r.trim().parse().ok()?)
    }

    /// `off`, `2x1`, or the lines with the regions they divide, such as `v30%(#1, h50%(#2, #3))`.
    pub fn format_short(&self) -> String {
        fn show(side: &Side, region: &mut usize) -> String {
            match side {
                None => {
                    *region += 1;
                    format!("#{region}")
                }
                Some(l) => {
                    let [first, second] = [0, 1].map(|i| show(&l.sides[i], region));
                    format!("{}{}({first}, {second})", &l.direction.name()[..1], percent(l.position))
                }
            }
        }
        match self {
            Split::Grid { cols: 1, rows: 1 } => "off".into(),
            Split::Grid { cols, rows } => format!("{cols}x{rows}"),
            Split::Lines(_) => show(&self.lines(), &mut 0),
        }
    }

    /// Reads a saved split: `{"cols", "rows"}`, or a line `{"direction", "position", "first", "second"}` whose
    /// sides are lines too, or absent for a region. None for no split and for one that is out of bounds.
    pub fn from_json(v: &Value) -> Option<Self> {
        if v.get("direction").is_some() {
            let root = Some(Box::new(Line::from_json(v, MAX_DEPTH)?));
            return (count(&root) <= MAX_REGIONS).then(|| Self::from_lines(root));
        }
        let axis = |k: &str| v.get(k)?.as_u64().and_then(|n| u8::try_from(n).ok());
        Self::grid(axis("cols")?, axis("rows")?).filter(Self::is_active)
    }

    pub fn to_json(&self) -> Value {
        match self {
            Split::Grid { cols, rows } => json!({"cols": cols, "rows": rows}),
            Split::Lines(l) => l.to_json(),
        }
    }

    pub fn regions(&self) -> usize {
        match self {
            Split::Grid { cols, rows } => usize::from(*cols) * usize::from(*rows),
            Split::Lines(l) => l.sides.iter().map(count).sum(),
        }
    }

    /// The split as lines. None when there are none.
    pub fn lines(&self) -> Side {
        fn even(n: u8, direction: Direction, cell: &dyn Fn() -> Side) -> Side {
            if n <= 1 {
                return cell();
            }
            let first = n / 2;
            Some(Box::new(Line {
                direction,
                position: f64::from(first) / f64::from(n),
                sides: [even(first, direction, cell), even(n - first, direction, cell)],
            }))
        }
        match self {
            Split::Grid { cols, rows } => even(*rows, Direction::Horizontal, &|| even(*cols, Direction::Vertical, &|| None)),
            Split::Lines(l) => Some(Box::new(Line::clone(l))),
        }
    }

    /// Lines that form an equal grid become one, which older versions can read as well.
    fn from_lines(root: Side) -> Self {
        fn same(a: &Side, b: &Side) -> bool {
            match (a, b) {
                (None, None) => true,
                (Some(a), Some(b)) => a.direction == b.direction && (a.position - b.position).abs() < 1e-9 && a.sides.iter().zip(&b.sides).all(|(a, b)| same(a, b)),
                _ => false,
            }
        }
        let regions = count(&root);
        let mut grids = (1..=MAX_SPLIT_AXIS).flat_map(|cols| (1..=MAX_SPLIT_AXIS).map(move |rows| Split::Grid { cols, rows }));
        grids.find(|g| g.regions() == regions && same(&g.lines(), &root)).unwrap_or_else(|| root.map_or_else(Self::unsplit, |l| Split::Lines(Arc::from(l))))
    }

    /// The smallest monitor `[width, height]` in pixels that can tile every region at least 1x1 without overlapping.
    pub fn min_extent(&self) -> [u32; 2] {
        match *self {
            Split::Grid { cols, rows } => [u32::from(cols.max(1)), u32::from(rows.max(1))],
            Split::Lines(_) => {
                let root = self.lines();
                [least(&root, 0), least(&root, 1)]
            }
        }
    }

    /// Whether `extent` has room to tile every region at least 1x1 pixel without overlapping.
    pub fn fits(&self, extent: [u32; 2]) -> bool {
        let min = self.min_extent();
        extent[0] >= min[0] && extent[1] >= min[1]
    }

    /// Region `index`'s exact `[x, y, w, h]` within `extent`. Neighbours share their edges, so regions leave no gap
    /// and do not overlap, and each is at least a pixel wide and high as long as `extent` has room for that.
    pub fn rect(&self, mut index: usize, extent: [u32; 2]) -> [u32; 4] {
        let root: &Line = match self {
            &Split::Grid { cols, rows } => {
                let (cols, rows) = (cols.max(1), rows.max(1));
                let index = index.min(usize::from(cols) * usize::from(rows) - 1);
                let edge = |i: usize, n: u8, size: u32| (i as u64 * u64::from(size) / u64::from(n)) as u32;
                let (col, row) = (index % usize::from(cols), index / usize::from(cols));
                let ([x0, x1], [y0, y1]) = ([col, col + 1].map(|i| edge(i, cols, extent[0])), [row, row + 1].map(|i| edge(i, rows, extent[1])));
                return [
                    x0.min(extent[0].saturating_sub(1)),
                    y0.min(extent[1].saturating_sub(1)),
                    x1.saturating_sub(x0).max(1),
                    y1.saturating_sub(y0).max(1),
                ];
            }
            Split::Lines(l) => l,
        };
        // Positions are followed as fractions of the monitor, so that rounding does not add up over the lines.
        let mut part = [[0.0, 1.0]; 2];
        let mut pixels = [[0, extent[0]], [0, extent[1]]];
        let mut line = root;
        loop {
            let k = line.direction.axis();
            let ([from, to], [lo, hi]) = (part[k], pixels[k]);
            let at = from + (to - from) * line.position;
            // The margin is for a position such as 2/3, which can come out just below its pixel.
            let edge = (at * f64::from(extent[k]) + 1e-6) as u32;
            let [before, after] = [0, 1].map(|i| least(&line.sides[i], k));
            let edge = if hi - lo >= before + after { edge.clamp(lo + before, hi - after) } else { edge.clamp(lo, hi) };
            let first = count(&line.sides[0]);
            let side = usize::from(index >= first);
            index -= first * side;
            part[k][1 - side] = at;
            pixels[k][1 - side] = edge;
            match &line.sides[side] {
                Some(next) => line = next,
                None => break,
            }
        }
        let [[x, w], [y, h]] = [0, 1].map(|k| [pixels[k][0].min(extent[k].saturating_sub(1)), (pixels[k][1] - pixels[k][0]).max(1)]);
        [x, y, w, h]
    }

    /// The sides that lead to region `index`, such as `/L/R`.
    pub fn path(&self, index: usize) -> String {
        region_path(&self.lines(), index).unwrap_or_default().iter().map(|&i| ["/L", "/R"][i]).collect()
    }

    /// Apply `edit` at `target`. Also says how the regions' numbers move.
    pub fn edit(&self, target: &Target, edit: &Edit) -> Result<(Split, Moved), String> {
        let mut root = self.lines();
        let mut path = match target {
            Target::Monitor => Vec::new(),
            Target::Region(i) => region_path(&root, *i).ok_or_else(|| format!("there is no region #{} (have {})", i + 1, self.regions()))?,
            Target::Path(p) => p.clone(),
        };
        if let Edit::Set(split) = edit {
            if *target != Target::Monitor {
                return Err("a grid or off applies to a whole monitor; use v, h, move or remove on a region".into());
            }
            let moved = match (self.is_active(), split.is_active()) {
                (false, true) => Moved::Added { region: 0 },
                (true, false) => Moved::Removed { first: 0, count: self.regions() },
                (true, true) if self.regions() != split.regions() => Moved::Resized { regions: split.regions() },
                _ => Moved::Kept,
            };
            return Ok((split.clone(), moved));
        }
        let mut side = &mut root;
        // Regions before the target.
        let mut first = 0;
        for &i in &path {
            let line = side.as_mut().ok_or("there is no line or region there")?;
            first += if i == 1 { count(&line.sides[0]) } else { 0 };
            side = &mut line.sides[i];
        }
        if let Edit::Add(direction, position) = edit {
            if side.is_some() {
                return Err("already split there; add the line to one of its regions instead".into());
            }
            if path.len() >= MAX_DEPTH {
                return Err(format!("a region can have at most {MAX_DEPTH} split lines around it"));
            }
            if self.regions() >= MAX_REGIONS {
                return Err(format!("a monitor can have at most {MAX_REGIONS} regions"));
            }
            *side = Some(Box::new(Line { direction: *direction, position: *position, sides: [None, None] }));
            return Ok((Self::from_lines(root), Moved::Added { region: first }));
        }
        if side.is_none() {
            // A region stands for the line beside it.
            let i = path.pop().ok_or("it has no split lines")?;
            side = &mut root;
            for &i in &path {
                side = &mut side.as_mut().ok_or("there is no line or region there")?.sides[i];
            }
            first -= side.as_ref().filter(|_| i == 1).map_or(0, |l| count(&l.sides[0]));
        }
        let moved = match edit {
            Edit::Move(position) => {
                side.as_mut().ok_or("there is no line there")?.position = *position;
                Moved::Kept
            }
            _ => Moved::Removed { first, count: count(&side.take()) },
        };
        Ok((Self::from_lines(root), moved))
    }
}

impl Line {
    fn from_json(v: &Value, depth: usize) -> Option<Self> {
        let depth = depth.checked_sub(1)?;
        let direction = match v.get("direction")?.as_str()? {
            "vertical" => Direction::Vertical,
            "horizontal" => Direction::Horizontal,
            _ => return None,
        };
        let position = v.get("position")?.as_f64().filter(|p| *p > 0.0 && *p < 1.0)?.clamp(MIN_POSITION, MAX_POSITION);
        let side = |k: &str| match v.get(k) {
            None | Some(Value::Null) => Some(None),
            Some(v) => Some(Some(Box::new(Self::from_json(v, depth)?))),
        };
        Some(Line { direction, position, sides: [side("first")?, side("second")?] })
    }

    fn to_json(&self) -> Value {
        let mut v = json!({"direction": self.direction.name(), "position": self.position});
        for (k, side) in ["first", "second"].into_iter().zip(&self.sides) {
            if let Some(l) = side {
                v[k] = l.to_json();
            }
        }
        v
    }
}

pub fn count(side: &Side) -> usize {
    side.as_ref().map_or(1, |l| l.sides.iter().map(count).sum())
}

/// The fewest pixels along `axis` that give every region of `side` one.
fn least(side: &Side, axis: usize) -> u32 {
    side.as_ref().map_or(1, |l| {
        let [a, b] = [0, 1].map(|i| least(&l.sides[i], axis));
        if l.direction.axis() == axis { a + b } else { a.max(b) }
    })
}

fn region_path(root: &Side, mut index: usize) -> Option<Vec<usize>> {
    if index >= count(root) {
        return None;
    }
    let (mut path, mut side) = (Vec::new(), root);
    while let Some(l) = side {
        let first = count(&l.sides[0]);
        let i = usize::from(index >= first);
        index -= first * i;
        path.push(i);
        side = &l.sides[i];
    }
    Some(path)
}

/// `30%`, or `33.3%`.
pub fn percent(position: f64) -> String {
    let s = format!("{:.1}", position * 100.0);
    format!("{}%", s.strip_suffix(".0").unwrap_or(&s))
}

/// What an edit is aimed at on a monitor.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// The whole monitor.
    Monitor,
    Region(usize),
    /// A line or region by the sides that lead to it: 0 for left or top, 1 for right or bottom.
    Path(Vec<usize>),
}

impl Target {
    /// `DP-1`, region `DP-1#2`, or the sides that lead to a line or region, `DP-1/L/R`, as a monitor name and target.
    pub fn parse(s: &str) -> Option<(&str, Target)> {
        let (name, target) = if let Some((name, n)) = s.rsplit_once('#') {
            (name, Target::Region(n.parse::<usize>().ok()?.checked_sub(1)?))
        } else if let Some((name, path)) = s.split_once('/') {
            let sides = path.split('/').map(|p| ["L", "R"].iter().position(|s| s.eq_ignore_ascii_case(p)));
            (name, Target::Path(sides.collect::<Option<_>>()?))
        } else {
            (s, Target::Monitor)
        };
        (!name.is_empty()).then_some((name, target))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    /// Replace the whole split with a grid, or with none.
    Set(Split),
    /// Divide a region.
    Add(Direction, f64),
    /// Move a line, or the one that divides a region from its neighbour.
    Move(f64),
    /// Join everything around a line back into one region.
    Remove,
}

pub const EDIT_USAGE: &str = "off, CxR, v <position>, h <position>, move <position> or remove";

impl Edit {
    pub fn parse(words: &[&str]) -> Result<Self, String> {
        let position = |s: &str| {
            let p = match s.strip_suffix('%') {
                Some(n) => n.parse::<f64>().map(|n| n / 100.0),
                None => s.parse(),
            };
            p.ok().filter(|p| (MIN_POSITION..=MAX_POSITION).contains(p)).ok_or_else(|| format!("invalid split position {s:?} (expected {MIN_POSITION} to {MAX_POSITION}, or 5% to 95%)"))
        };
        match words {
            ["v" | "vertical", p] => Ok(Edit::Add(Direction::Vertical, position(p)?)),
            ["h" | "horizontal", p] => Ok(Edit::Add(Direction::Horizontal, position(p)?)),
            ["move" | "set", p] => Ok(Edit::Move(position(p)?)),
            ["remove"] => Ok(Edit::Remove),
            [spec] => Split::parse(spec).map(Edit::Set).ok_or_else(|| format!("invalid split {spec:?} (expected {EDIT_USAGE}, with 1..={MAX_SPLIT_AXIS} columns and rows, e.g. 2x1)")),
            _ => Err(format!("invalid split {:?} (expected {EDIT_USAGE})", words.join(" "))),
        }
    }
}

impl std::fmt::Display for Edit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Edit::Set(split) => f.write_str(&split.format_short()),
            Edit::Add(direction, p) => write!(f, "{} {p}", &direction.name()[..1]),
            Edit::Move(p) => write!(f, "move {p}"),
            Edit::Remove => f.write_str("remove"),
        }
    }
}

/// How an edit changed the regions' numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    Kept,
    /// Region `region` was divided: the new one comes right after it.
    Added { region: usize },
    /// `count` regions from `first` on became one.
    Removed { first: usize, count: usize },
    /// Replaced the whole split with `regions` regions (e.g. shrinking `2x2` to `2x1` or growing `2x1` to `2x2`).
    Resized { regions: usize },
}

/// Moves what is saved for a monitor's regions, under `<monitor key>#<number>`, to their new numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct Renumber {
    keys: Vec<String>,
    regions: usize,
    moved: Moved,
    /// The joined region whose wallpaper and mode stay.
    keep: usize,
    /// During a grid shrink (`Moved::Resized`), `(surviving_dst, dropped_src)` pairs where `dst` followed
    /// `src` (directly or through dropped regions) and therefore promotes `src`'s wallpaper, playlist, and mode.
    promoted: Vec<(usize, usize)>,
    /// During a grid shrink, maps each dropped region index to the surviving region index its followers re-point to.
    dropped_target: Vec<(usize, usize)>,
}

impl Renumber {
    /// None when nothing moves. `before` is the split that was edited, `key` the monitor's, and `follows` tells
    /// which key a region duplicates or extends.
    pub fn new(key: &str, output: &str, before: &Split, moved: Moved, follows: impl Fn(usize) -> Option<String>) -> Option<Self> {
        let regions = before.regions();
        let mut new = Renumber {
            keys: owned_key_forms(key, output),
            regions,
            moved,
            keep: 0,
            promoted: Vec::new(),
            dropped_target: Vec::new(),
        };
        match moved {
            Moved::Kept => return None,
            Moved::Removed { count, .. } if regions <= 1 || count == 0 => return None,
            Moved::Resized { regions: next } if next <= 1 || regions <= 1 => return None,
            Moved::Added { .. } => {}
            Moved::Resized { regions: next } => {
                if next < regions {
                    for i in 0..next {
                        let Some(first_of) = follows(i).and_then(|of| new.region(&of)) else { continue };
                        if first_of < next {
                            continue;
                        }
                        let mut chain = vec![first_of];
                        let mut cur = first_of;
                        let mut surviving_target = None;
                        loop {
                            match follows(cur).and_then(|of| new.region(&of)) {
                                Some(n) if n < next => {
                                    surviving_target = Some(n);
                                    break;
                                }
                                Some(n) if !chain.contains(&n) => {
                                    chain.push(n);
                                    cur = n;
                                }
                                _ => break,
                            }
                        }
                        let target = if let Some(s) = surviving_target {
                            s
                        } else if let Some(&(dst, _)) = new.promoted.iter().find(|&&(_, src)| src == cur) {
                            dst
                        } else {
                            new.promoted.push((i, cur));
                            i
                        };
                        for d in chain {
                            if !new.dropped_target.iter().any(|&(k, _)| k == d) {
                                new.dropped_target.push((d, target));
                            }
                        }
                    }
                }
            }
            Moved::Removed { first, count } => {
                let joined = first..first + count;
                // One that shows another's wallpaper has none of its own to keep.
                let follows_inside = |i: usize| follows(i).and_then(|of| new.region(&of)).is_some_and(|r| joined.contains(&r));
                new.keep = joined.clone().find(|&i| !follows_inside(i)).unwrap_or(first);
            }
        }
        Some(new)
    }

    /// The canonical key of the monitor being renumbered.
    pub fn monitor_key(&self) -> &str {
        &self.keys[0]
    }

    /// Surviving region keys that promoted a dropped source during a grid shrink.
    pub fn promoted_keys(&self) -> impl Iterator<Item = String> + '_ {
        self.promoted.iter().map(|&(dst, _)| self.key(dst))
    }

    /// Splitting an unsplit monitor into regions (`1 -> N`).
    pub fn splits_whole(&self) -> bool {
        self.regions == 1 && matches!(self.moved, Moved::Added { .. })
    }

    /// Joining every region back into one unsplit monitor (`N -> 1`).
    pub fn joins_all(&self) -> bool {
        matches!(self.moved, Moved::Removed { first: 0, count } if count == self.regions)
    }

    /// Which region `key` is for, among those before the edit.
    fn region(&self, key: &str) -> Option<usize> {
        let (monitor, n) = key.rsplit_once('#')?;
        let i = n.parse::<usize>().ok()?.checked_sub(1)?;
        (i < self.regions && self.keys.iter().any(|k| k == monitor)).then_some(i)
    }

    fn key(&self, index: usize) -> String {
        format!("{}#{}", self.keys[0], index + 1)
    }

    /// The new number of region `index`, from 0. None when it was joined into another, dropped, or became unsplit.
    pub fn index(&self, index: usize) -> Option<usize> {
        if self.joins_all() {
            return None;
        }
        match self.moved {
            Moved::Removed { first, count } if (first..first + count).contains(&index) => (index == self.keep).then_some(first),
            Moved::Removed { first, count } if index > first => Some(index + 1 - count),
            Moved::Added { region } if index > region => Some(index + 1),
            Moved::Resized { regions } => {
                if let Some(&(dst, _)) = self.promoted.iter().find(|&&(_, src)| src == index) {
                    return Some(dst);
                }
                if self.promoted.iter().any(|&(dst, _)| dst == index) {
                    return None;
                }
                (index < self.regions.min(regions)).then_some(index)
            }
            _ => Some(index),
        }
    }

    /// The new key for a region's (or monitor's) `key`; the region it was joined into counts. None for any other key.
    pub fn rename(&self, key: &str) -> Option<String> {
        if self.splits_whole() {
            return self.keys.iter().any(|k| k == key).then(|| self.key(0));
        }
        let r = self.region(key)?;
        if self.joins_all() {
            return Some(self.keys[0].clone());
        }
        if let Some(index) = self.index(r) {
            return Some(self.key(index));
        }
        Some(self.key(match self.moved {
            Moved::Removed { first, .. } => first,
            Moved::Resized { regions } if r < self.regions.min(regions) => r,
            Moved::Resized { .. } => self.dropped_target.iter().find(|&&(d, _)| d == r).map_or(0, |&(_, t)| t),
            _ => 0,
        }))
    }

    /// Takes each region's entry out with `remove` and returns them under their new keys.
    fn take<T>(&self, mut remove: impl FnMut(&str) -> Option<T>) -> Vec<(String, T)> {
        let mut out: Vec<(String, T)> = Vec::new();
        if self.splits_whole() {
            // Purge any stale region entries left from an earlier split, and move the monitor's own entry to #1.
            for monitor in &self.keys {
                if let Some(entry) = remove(monitor) && out.is_empty() {
                    out.push((self.key(0), entry));
                }
                for i in 0..MAX_REGIONS {
                    let _ = remove(&format!("{monitor}#{}", i + 1));
                }
            }
            return out;
        }
        if self.joins_all() {
            // Promote the kept region to the unsplit monitor key and purge all region entries.
            for monitor in &self.keys {
                let _ = remove(monitor);
                for i in 0..MAX_REGIONS {
                    let Some(entry) = remove(&format!("{monitor}#{}", i + 1)) else { continue };
                    if i == self.keep && out.is_empty() {
                        out.push((self.keys[0].clone(), entry));
                    }
                }
            }
            return out;
        }
        for monitor in &self.keys {
            for i in 0..MAX_REGIONS {
                let Some(entry) = remove(&format!("{monitor}#{}", i + 1)) else { continue };
                // Numbers past the last region are left from an older split and would come back as another region's.
                let Some(key) = self.index(i).filter(|_| i < self.regions).map(|n| self.key(n)) else { continue };
                if !out.iter().any(|(k, _)| *k == key) {
                    out.push((key, entry));
                }
            }
        }
        out
    }

    /// Moves the regions' entries to their new keys.
    pub fn entries<T>(&self, map: &mut HashMap<String, T>) {
        let moved = self.take(|k| map.remove(k));
        map.extend(moved);
    }

    /// The same for `displays` in `settings.json`, and for the screens there that follow one of the regions.
    pub fn displays(&self, displays: &mut Value) {
        let Some(map) = displays.as_object_mut() else { return };
        for (key, mut entry) in self.take(|k| map.remove(k)) {
            if self.splits_whole()
                && let Some(obj) = entry.as_object_mut()
            {
                obj.remove("split");
            }
            map.insert(key, entry);
        }
        if self.joins_all() && !map.contains_key(&self.keys[0]) {
            map.insert(self.keys[0].clone(), json!({"mode": "own"}));
        }
        for key in self.promoted_keys() {
            map.entry(key).or_insert_with(|| json!({"mode": "own"}));
        }
        for (key, entry) in map.iter_mut().filter_map(|(k, e)| Some((k, e.as_object_mut()?))) {
            let Some(of) = entry.get("of").and_then(Value::as_str).and_then(|of| self.rename(of)) else { continue };
            if of == *key {
                entry.insert("mode".into(), json!("own"));
                entry.remove("of");
                entry.remove("flip");
            } else {
                entry.insert("of".into(), json!(of));
            }
        }
    }
}

/// All forms a monitor's entry may be read from, in lookup order: `key`, `plain`, `plain (<output>)`.
pub fn lookup_key_forms(key: &str, output: &str) -> Vec<String> {
    if output.is_empty() {
        return vec![key.to_string()];
    }
    let suffix = format!(" ({output})");
    let plain = key.strip_suffix(suffix.as_str()).unwrap_or(key);
    let mut forms = vec![key.to_string()];
    for form in [plain.to_string(), format!("{plain}{suffix}")] {
        if !forms.contains(&form) {
            forms.push(form);
        }
    }
    forms
}

/// A monitor's key with any other form that belongs exclusively to it, in lookup order.
/// When `key` already carries ` (<output>)`, twin monitors share the same make and model,
/// so the bare plain key belongs to no single twin and must not be migrated or deleted.
pub fn owned_key_forms(key: &str, output: &str) -> Vec<String> {
    let suffix = format!(" ({output})");
    if output.is_empty() || key.ends_with(&suffix) {
        vec![key.to_string()]
    } else {
        vec![key.to_string(), format!("{key}{suffix}")]
    }
}

/// Returns the bare plain monitor key (without `" (<output>)"`) when `key` carries that connector suffix.
pub fn plain_key_of<'a>(key: &'a str, output: &str) -> Option<&'a str> {
    if output.is_empty() {
        return None;
    }
    let suffix = format!(" ({output})");
    key.strip_suffix(suffix.as_str()).filter(|p| !p.is_empty())
}

/// If `target` is `plain` or `plain#<1..=MAX_REGIONS>`, rewrites its monitor prefix to `replacement`.
pub fn rewrite_plain_ref(target: &str, plain: &str, replacement: &str) -> Option<String> {
    if target == plain {
        return Some(replacement.to_string());
    }
    let rest = target.strip_prefix(plain)?.strip_prefix('#')?;
    let n: usize = rest.parse().ok()?;
    (1..=MAX_REGIONS).contains(&n).then(|| format!("{replacement}#{n}"))
}

/// Returns which connected twin in `twins` owns `key` (as either `<twin>` or `<twin>#<1..=MAX_REGIONS>`).
pub fn owner_twin<'a>(key: &str, twins: &'a [String]) -> Option<&'a str> {
    twins.iter().find_map(|twin| {
        if key == twin {
            return Some(twin.as_str());
        }
        let rest = key.strip_prefix(twin.as_str())?.strip_prefix('#')?;
        let n: usize = rest.parse().ok()?;
        (1..=MAX_REGIONS).contains(&n).then_some(twin.as_str())
    })
}

/// Copies plain monitor (`plain` and, when `include_regions`, `plain#1..#MAX_REGIONS`) entries onto
/// each connected twin key in `twins` that does not already have its own entry, then removes the plain keys.
/// Returns whether `map` changed.
pub fn materialize_plain_map<T: Clone>(map: &mut HashMap<String, T>, plain: &str, twins: &[String], include_regions: bool) -> bool {
    if twins.is_empty() || twins.iter().all(|t| t == plain) {
        return false;
    }
    let mut changed = false;
    if let Some(val) = map.remove(plain) {
        changed = true;
        for twin in twins {
            if twin != plain {
                map.entry(twin.clone()).or_insert_with(|| val.clone());
            }
        }
    }
    if include_regions {
        for n in 1..=MAX_REGIONS {
            let plain_region = format!("{plain}#{n}");
            if let Some(val) = map.remove(&plain_region) {
                changed = true;
                for twin in twins {
                    if twin != plain {
                        map.entry(format!("{twin}#{n}")).or_insert_with(|| val.clone());
                    }
                }
            }
        }
    }
    changed
}

/// Rewrites a plain `"of"` reference (`plain` or `plain#k`) for an entry at `entry_key`.
/// Uses `entry_key`'s owning twin for distinct intra-monitor region links (`twin#a` -> `twin#b`),
/// another connected twin when targeting the owning twin would self-reference (same key, or
/// whole-monitor entry/target on the same twin), and the first connected twin for non-twin entries.
pub fn rewrite_plain_ref_for_key(target: &str, entry_key: &str, plain: &str, twins: &[String]) -> Option<String> {
    let fallback = twins.iter().find(|t| t.as_str() != plain).map(String::as_str)?;
    let replacement = match owner_twin(entry_key, twins) {
        Some(owner) => {
            let candidate = rewrite_plain_ref(target, plain, owner)?;
            let self_ref = candidate == entry_key || entry_key == owner || candidate == owner;
            if self_ref {
                twins
                    .iter()
                    .find(|t| t.as_str() != owner && t.as_str() != plain)
                    .map(String::as_str)
                    .unwrap_or(owner)
            } else {
                return Some(candidate);
            }
        }
        None => fallback,
    };
    rewrite_plain_ref(target, plain, replacement)
}

fn rewrite_json_of(entry: &mut Value, entry_key: &str, plain: &str, twins: &[String]) -> bool {
    let Some(obj) = entry.as_object_mut() else { return false };
    if let Some(of) = obj.get("of").and_then(Value::as_str)
        && let Some(new_of) = rewrite_plain_ref_for_key(of, entry_key, plain, twins)
    {
        obj.insert("of".into(), json!(new_of));
        return true;
    }
    false
}

fn valid_display_mode(obj: &serde_json::Map<String, Value>) -> Option<&str> {
    match obj.get("mode").and_then(Value::as_str)? {
        "own" => Some("own"),
        mode @ ("duplicate" | "extend") if obj.get("of").and_then(Value::as_str).is_some() => Some(mode),
        _ => None,
    }
}

fn merge_plain_display_entry(
    existing: &mut serde_json::Map<String, Value>,
    plain_obj: &serde_json::Map<String, Value>,
    entry_key: &str,
    plain: &str,
    twins: &[String],
    include_split: bool,
) {
    if include_split
        && existing.get("split").and_then(Split::from_json).is_none()
        && let Some(split) = plain_obj.get("split").and_then(Split::from_json)
    {
        existing.insert("split".into(), split.to_json());
    }
    if valid_display_mode(existing).is_none()
        && let Some(mode) = valid_display_mode(plain_obj)
    {
        existing.insert("mode".into(), json!(mode));
        if mode == "own" {
            existing.remove("of");
        } else if let Some(of) = plain_obj.get("of").and_then(Value::as_str) {
            let rewritten = rewrite_plain_ref_for_key(of, entry_key, plain, twins).unwrap_or_else(|| of.to_string());
            existing.insert("of".into(), json!(rewritten));
        }
    }
    let plain_flip = plain_obj.get("mode").and_then(Value::as_str) == Some("duplicate")
        && plain_obj.get("flip").and_then(Value::as_bool) == Some(true);
    if valid_display_mode(existing) == Some("duplicate")
        && existing.get("flip").and_then(Value::as_bool) != Some(true)
        && plain_flip
    {
        existing.insert("flip".into(), json!(true));
    }
    if existing.get("muted").and_then(Value::as_bool) != Some(true)
        && plain_obj.get("muted").and_then(Value::as_bool) == Some(true)
    {
        existing.insert("muted".into(), json!(true));
    }
}

/// Copies or merges plain monitor (`plain` and `plain#1..#MAX_REGIONS`) display entries (including
/// `"split"`, `"mode"`/`"of"`, `"flip"`, and `"muted"`) onto every connected twin in `twins`,
/// rewrites `"of"` references so each twin stays self-consistent and external followers do not
/// dangle, and removes the materialized plain entries. Returns whether `displays` changed.
pub fn materialize_plain_displays(displays: &mut Value, plain: &str, twins: &[String]) -> bool {
    if !twins.iter().any(|t| t.as_str() != plain) {
        return false;
    }
    let Some(map) = displays.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(plain_entry) = map.remove(plain) {
        changed = true;
        if let Some(plain_obj) = plain_entry.as_object() {
            for twin in twins {
                if twin == plain {
                    continue;
                }
                if let Some(existing) = map.get_mut(twin).and_then(Value::as_object_mut) {
                    merge_plain_display_entry(existing, plain_obj, twin, plain, twins, true);
                } else {
                    let mut copy = plain_entry.clone();
                    rewrite_json_of(&mut copy, twin, plain, twins);
                    map.insert(twin.clone(), copy);
                }
            }
        }
    }
    for n in 1..=MAX_REGIONS {
        let plain_region = format!("{plain}#{n}");
        if let Some(plain_entry) = map.remove(&plain_region) {
            changed = true;
            if let Some(plain_obj) = plain_entry.as_object() {
                for twin in twins {
                    if twin == plain {
                        continue;
                    }
                    let twin_region = format!("{twin}#{n}");
                    if let Some(existing) = map.get_mut(&twin_region).and_then(Value::as_object_mut) {
                        merge_plain_display_entry(existing, plain_obj, &twin_region, plain, twins, false);
                    } else {
                        let mut copy = plain_entry.clone();
                        rewrite_json_of(&mut copy, &twin_region, plain, twins);
                        map.insert(twin_region, copy);
                    }
                }
            }
        }
    }
    for (key, entry) in map.iter_mut() {
        if rewrite_json_of(entry, key, plain, twins) {
            changed = true;
        }
    }
    changed
}

/// Reads the saved split for monitor `(key, output)` from `displays` JSON using the daemon's lookup order.
pub fn lookup_display_split(displays: &Value, key: &str, output: &str) -> Option<Split> {
    lookup_key_forms(key, output)
        .into_iter()
        .find_map(|form| displays.get(&form)?.get("split").and_then(Split::from_json))
}

/// Removes `"split"` from any owned alias entry of `(key, output)` so an old alias split cannot resurrect.
pub fn clear_alias_splits(displays: &mut Value, key: &str, output: &str) {
    let Some(map) = displays.as_object_mut() else { return };
    for form in owned_key_forms(key, output) {
        if form != key
            && let Some(obj) = map.get_mut(&form).and_then(Value::as_object_mut)
        {
            obj.remove("split");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(direction: Direction, position: f64, first: Side, second: Side) -> Side {
        Some(Box::new(Line { direction, position, sides: [first, second] }))
    }

    fn v(position: f64, first: Side, second: Side) -> Side {
        line(Direction::Vertical, position, first, second)
    }

    fn h(position: f64, first: Side, second: Side) -> Side {
        line(Direction::Horizontal, position, first, second)
    }

    fn lines(side: Side) -> Split {
        Split::Lines(side.unwrap().into())
    }

    /// `#1` on the left, `#2` over `#3` on the right.
    fn sample() -> Split {
        lines(v(0.3, None, h(0.6, None, None)))
    }

    fn edit(split: &Split, target: &str, words: &str) -> Result<(Split, Moved), String> {
        let (name, target) = Target::parse(target).unwrap();
        assert_eq!(name, "DP-1");
        split.edit(&target, &Edit::parse(&words.split(' ').collect::<Vec<_>>())?)
    }

    fn assert_tiles(split: &Split, [w, h]: [u32; 2]) {
        let rects: Vec<[u32; 4]> = (0..split.regions()).map(|i| split.rect(i, [w, h])).collect();
        for (i, a) in rects.iter().enumerate() {
            assert!(a[2] >= 1 && a[3] >= 1 && a[0] + a[2] <= w && a[1] + a[3] <= h, "{split:?} {w}x{h} {a:?}");
            for b in &rects[i + 1..] {
                assert!(a[0] + a[2] <= b[0] || b[0] + b[2] <= a[0] || a[1] + a[3] <= b[1] || b[1] + b[3] <= a[1], "{split:?} {w}x{h} {a:?} {b:?}");
            }
        }
        assert_eq!(rects.iter().map(|r| u64::from(r[2]) * u64::from(r[3])).sum::<u64>(), u64::from(w) * u64::from(h), "{split:?} {w}x{h}");
    }

    #[test]
    fn split_lines_round_trip_through_json() {
        let saved = json!({"direction": "vertical", "position": 0.3, "second": {"direction": "horizontal", "position": 0.6}});
        assert_eq!(Split::from_json(&saved), Some(sample()));
        assert_eq!(sample().to_json(), saved);
        let text = serde_json::to_string(&saved).unwrap();
        assert_eq!(Split::from_json(&serde_json::from_str(&text).unwrap()), Some(sample()));
        let null = json!({"direction": "vertical", "position": 0.3, "first": null, "second": {"direction": "horizontal", "position": 0.6}});
        assert_eq!(Split::from_json(&null), Some(sample()));
        // Grids keep the form they always had.
        let grid = json!({"cols": 3, "rows": 2});
        assert_eq!(Split::from_json(&grid), Some(Split::Grid { cols: 3, rows: 2 }));
        assert_eq!(Split::Grid { cols: 3, rows: 2 }.to_json(), grid);
    }

    #[test]
    fn split_json_from_strangers_is_bounded() {
        let at = |p: Value| Split::from_json(&json!({"direction": "vertical", "position": p}));
        // Too close to an edge is moved off it; not inside the region at all is refused.
        assert_eq!(at(json!(0.01)), Some(lines(v(MIN_POSITION, None, None))));
        assert_eq!(at(json!(0.999)), Some(lines(v(MAX_POSITION, None, None))));
        for bad in [json!(0), json!(1), json!(-0.3), json!(1e300), json!(f64::NAN), json!(f64::INFINITY), json!("0.3"), json!(null)] {
            assert_eq!(at(bad.clone()), None, "{bad}");
        }
        for bad in [
            json!({"direction": "diagonal", "position": 0.3}),
            json!({"position": 0.3}),
            json!({"direction": "vertical"}),
            json!({"direction": "vertical", "position": 0.3, "first": 3}),
            json!({"direction": "vertical", "position": 0.3, "first": {"cols": 2, "rows": 1}}),
            json!({"cols": 5, "rows": 1}),
            json!({"cols": 1, "rows": 1}),
            json!("2x1"),
        ] {
            assert_eq!(Split::from_json(&bad), None, "{bad}");
        }

        let deep = |n: usize| (1..n).fold(json!({"direction": "vertical", "position": 0.4}), |inner, _| json!({"direction": "vertical", "position": 0.4, "second": inner}));
        assert!(Split::from_json(&deep(MAX_DEPTH)).is_some());
        assert_eq!(Split::from_json(&deep(MAX_DEPTH + 1)), None);
        assert_eq!(Split::from_json(&deep(100)), None);
        fn full(depth: usize) -> Value {
            let mut line = json!({"direction": "horizontal", "position": 0.4});
            if depth > 1 {
                line["first"] = full(depth - 1);
                line["second"] = full(depth - 1);
            }
            line
        }
        assert_eq!(Split::from_json(&full(4)).map(|s| s.regions()), Some(MAX_REGIONS));
        let mut over = full(4);
        over["first"]["first"]["first"]["first"] = full(1);
        assert_eq!(Split::from_json(&over), None);
    }

    #[test]
    fn split_regions_tile_the_monitor_exactly() {
        let s = sample();
        assert_eq!(s.regions(), 3);
        assert_eq!([0, 1, 2].map(|i| s.rect(i, [1920, 1080])), [[0, 0, 576, 1080], [576, 0, 1344, 648], [576, 648, 1344, 432]]);
        let crooked = lines(v(0.37, h(0.05, None, v(0.71, None, None)), h(0.95, v(0.33, None, None), v(0.05, None, h(0.5, None, None)))));
        // Sixteen regions in one row, each line close to the left edge.
        let narrow = Split::from_json(&json!({"direction": "vertical", "position": 0.05})).unwrap();
        let narrow = (1..MAX_DEPTH).fold(narrow, |s, _| s.edit(&Target::Region(0), &Edit::Add(Direction::Vertical, 0.05)).unwrap().0);
        for split in [s, crooked, narrow] {
            for size in [[1920, 1080], [1366, 768], [2561, 1439], [3440, 1440], [101, 53], [9, 9], [16384, 16384]] {
                assert_tiles(&split, size);
            }
            // No room for a pixel each, as before the compositor sends a size: still inside the monitor.
            for size in [[1, 1], [2, 1], [0, 0]] {
                for i in 0..split.regions() {
                    let [x, y, w, h] = split.rect(i, size);
                    assert!(w >= 1 && h >= 1 && x + w <= size[0].max(1) && y + h <= size[1].max(1), "{split:?} {size:?}");
                }
            }
        }
    }

    #[test]
    fn a_grid_as_lines_has_the_same_regions() {
        for (cols, rows) in (1..=4).flat_map(|c| (1..=4).map(move |r| (c, r))).filter(|&g| g != (1, 1)) {
            let grid = Split::Grid { cols, rows };
            let as_lines = Split::Lines(grid.lines().unwrap().into());
            assert_eq!(as_lines.regions(), grid.regions());
            for size in [[1920, 1080], [1366, 768], [2561, 1439], [1707, 961], [7, 5]] {
                for i in 0..grid.regions() {
                    assert_eq!(as_lines.rect(i, size), grid.rect(i, size), "{cols}x{rows} {size:?} {i}");
                }
                assert_tiles(&grid, size);
            }
            // Lines that form a grid are saved as one, for versions that know only grids.
            assert_eq!(Split::from_json(&as_lines.to_json()), Some(grid));
        }
    }

    #[test]
    fn split_lines_are_added_moved_and_removed() {
        let (one, moved) = edit(&Split::unsplit(), "DP-1", "v 30%").unwrap();
        assert_eq!((&one, moved), (&lines(v(0.3, None, None)), Moved::Added { region: 0 }));
        let (two, moved) = edit(&one, "DP-1#2", "h 0.6").unwrap();
        assert_eq!((&two, moved), (&sample(), Moved::Added { region: 1 }));

        // A monitor means its first line; a region the line beside it; sides name any line.
        assert_eq!(edit(&two, "DP-1", "move 0.4").unwrap(), (lines(v(0.4, None, h(0.6, None, None))), Moved::Kept));
        assert_eq!(edit(&two, "DP-1#3", "set 25%").unwrap(), (lines(v(0.3, None, h(0.25, None, None))), Moved::Kept));
        assert_eq!(edit(&two, "DP-1/R", "move 0.25"), edit(&two, "DP-1#3", "move 0.25"));
        assert_eq!(edit(&two, "DP-1/r/l", "move 0.25"), edit(&two, "DP-1#3", "move 0.25"));

        assert_eq!(edit(&two, "DP-1#2", "remove").unwrap(), (one.clone(), Moved::Removed { first: 1, count: 2 }));
        // The line beside #1 has the other line on its far side: both go.
        assert_eq!(edit(&two, "DP-1#1", "remove").unwrap(), (Split::unsplit(), Moved::Removed { first: 0, count: 3 }));
        assert_eq!(edit(&two, "DP-1", "off").unwrap(), (Split::unsplit(), Moved::Removed { first: 0, count: 3 }));
        assert_eq!(edit(&Split::unsplit(), "DP-1", "off").unwrap(), (Split::unsplit(), Moved::Kept));
        assert_eq!(edit(&Split::unsplit(), "DP-1", "2x2").unwrap(), (Split::Grid { cols: 2, rows: 2 }, Moved::Added { region: 0 }));
        assert_eq!(edit(&two, "DP-1", "2x2").unwrap(), (Split::Grid { cols: 2, rows: 2 }, Moved::Resized { regions: 4 }));
        assert_eq!(edit(&Split::Grid { cols: 2, rows: 2 }, "DP-1", "2x1").unwrap(), (Split::Grid { cols: 2, rows: 1 }, Moved::Resized { regions: 2 }));
        assert_eq!(edit(&Split::Grid { cols: 2, rows: 1 }, "DP-1", "1x2").unwrap(), (Split::Grid { cols: 1, rows: 2 }, Moved::Kept));

        for (split, target, words) in [
            (&two, "DP-1", "v 0.5"),
            (&two, "DP-1/R", "v 0.5"),
            (&two, "DP-1#4", "v 0.5"),
            (&two, "DP-1/L/L", "v 0.5"),
            (&two, "DP-1#1", "2x1"),
            (&two, "DP-1#1", "off"),
            (&Split::unsplit(), "DP-1", "move 0.5"),
            (&Split::unsplit(), "DP-1", "remove"),
        ] {
            assert!(edit(split, target, words).is_err(), "{target} {words}");
        }
    }

    #[test]
    fn a_grid_cell_can_be_divided_and_joined_again() {
        let grid = Split::Grid { cols: 2, rows: 2 };
        let (split, moved) = edit(&grid, "DP-1#2", "h 0.5").unwrap();
        assert_eq!(moved, Moved::Added { region: 1 });
        assert_eq!((0..5).map(|i| split.rect(i, [1000, 800])).collect::<Vec<_>>(), [[0, 0, 500, 400], [500, 0, 500, 200], [500, 200, 500, 200], [0, 400, 500, 400], [500, 400, 500, 400]]);
        assert_eq!(edit(&split, "DP-1#3", "remove").unwrap(), (grid, Moved::Removed { first: 1, count: 2 }));
    }

    #[test]
    fn split_edits_stay_within_the_limits() {
        assert!(edit(&Split::Grid { cols: 4, rows: 4 }, "DP-1#1", "v 0.5").unwrap_err().contains("16"));
        let mut split = Split::unsplit();
        for _ in 0..MAX_DEPTH {
            split = split.edit(&Target::Path(split.path(0).split('/').skip(1).map(|_| 0).collect()), &Edit::Add(Direction::Vertical, 0.4)).unwrap().0;
        }
        assert_eq!(split.regions(), MAX_DEPTH + 1);
        assert!(edit(&split, "DP-1#1", "v 0.5").unwrap_err().contains('8'));
        assert!(edit(&split, "DP-1#9", "v 0.5").is_ok());
    }

    #[test]
    fn split_edits_parse_and_print() {
        let parse = |s: &str| Edit::parse(&s.split_whitespace().collect::<Vec<_>>());
        assert_eq!(parse("2x1"), Ok(Edit::Set(Split::Grid { cols: 2, rows: 1 })));
        assert_eq!(parse("off"), Ok(Edit::Set(Split::unsplit())));
        assert_eq!(parse("v 0.3"), Ok(Edit::Add(Direction::Vertical, 0.3)));
        assert_eq!(parse("horizontal 12.5%"), Ok(Edit::Add(Direction::Horizontal, 0.125)));
        assert_eq!(parse("move 5%"), Ok(Edit::Move(0.05)));
        assert_eq!(parse("set 95%"), Ok(Edit::Move(0.95)));
        assert_eq!(parse("remove"), Ok(Edit::Remove));
        for s in ["3x2", "off", "v 0.3", "h 0.125", "move 0.95", "remove"] {
            assert_eq!(parse(s).unwrap().to_string(), s);
        }
        for bad in ["", "5x1", "v", "v 0.04", "v 0.96", "v 30", "v 96%", "v nan", "v inf", "v x", "v 0.3 0.4", "move", "remove 0.3", "2x1 2x1", "diagonal 0.3"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(Target::parse("DP-1"), Some(("DP-1", Target::Monitor)));
        assert_eq!(Target::parse("DP-1#2"), Some(("DP-1", Target::Region(1))));
        assert_eq!(Target::parse("DP-1/L/R"), Some(("DP-1", Target::Path(vec![0, 1]))));
        for bad in ["", "#1", "DP-1#0", "DP-1#x", "DP-1/", "DP-1/X", "/L"] {
            assert_eq!(Target::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn split_prints_its_lines_and_regions() {
        assert_eq!(sample().format_short(), "v30%(#1, h60%(#2, #3))");
        assert_eq!(lines(h(1.0 / 3.0, None, None)).format_short(), "h33.3%(#1, #2)");
        assert_eq!([0, 1, 2].map(|i| sample().path(i)), ["/L", "/R/L", "/R/R"]);
        assert_eq!(Split::Grid { cols: 2, rows: 2 }.path(1), "/L/R");
        assert_eq!(Split::unsplit().path(0), "");
    }

    #[test]
    fn what_regions_have_saved_moves_with_them() {
        let none = |_: usize| None;
        let apply = |r: &Renumber, entries: &[(&str, &str)]| {
            let mut map: HashMap<String, String> = entries.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            r.entries(&mut map);
            let mut out: Vec<_> = map.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
            out.sort();
            out.join(" ")
        };
        let added = Renumber::new("M", "DP-1", &sample(), Moved::Added { region: 0 }, none).unwrap();
        // The new region #2 starts empty, #4 was left from an older split, and other monitors are not touched.
        assert_eq!(apply(&added, &[("M", "m"), ("M#1", "a"), ("M#2", "b"), ("M#3", "c"), ("M#4", "old"), ("N#2", "n")]), "M#1=a M#3=b M#4=c M=m N#2=n");
        // An entry saved under another form of the key moves too, and the current key wins.
        assert_eq!(apply(&added, &[("M (DP-1)#2", "b"), ("M#3", "c"), ("M (DP-1)#3", "x")]), "M#3=b M#4=c");

        let removed = Renumber::new("M", "DP-1", &Split::Grid { cols: 4, rows: 1 }, Moved::Removed { first: 1, count: 2 }, none).unwrap();
        assert_eq!(apply(&removed, &[("M#1", "a"), ("M#2", "b"), ("M#3", "c"), ("M#4", "d")]), "M#1=a M#2=b M#3=d");
        assert_eq!(["M#1", "M#2", "M#3", "M#4", "M", "N#1"].map(|k| removed.rename(k)), [Some("M#1"), Some("M#2"), Some("M#2"), Some("M#3"), None, None].map(|k| k.map(String::from)));

        // #2 shows #3's wallpaper, so that is the one to keep.
        let follower = Renumber::new("M", "DP-1", &Split::Grid { cols: 4, rows: 1 }, Moved::Removed { first: 1, count: 2 }, |i| (i == 1).then(|| "M#3".into())).unwrap();
        assert_eq!(apply(&follower, &[("M#2", "b"), ("M#3", "c")]), "M#2=c");

        // Nothing to move when a line only moved.
        assert_eq!(Renumber::new("M", "DP-1", &sample(), Moved::Kept, none), None);
    }

    #[test]
    fn removing_last_split_line_and_resplitting_migrates_and_purges_stale_state() {
        let grid2 = Split::Grid { cols: 2, rows: 1 };
        // 2 -> 1 where #1 follows #2: #2's wallpaper promotes to M, #1 and #2 are purged, followers re-point to M.
        let r_unsplit = Renumber::new("M", "DP-1", &grid2, Moved::Removed { first: 0, count: 2 }, |i| (i == 0).then(|| "M#2".into())).unwrap();
        assert!(r_unsplit.joins_all());
        assert_eq!(r_unsplit.index(0), None);
        assert_eq!(r_unsplit.index(1), None);
        assert_eq!(r_unsplit.rename("M#1"), Some("M".into()));
        assert_eq!(r_unsplit.rename("M#2"), Some("M".into()));
        assert_eq!(r_unsplit.rename("M"), None);

        let mut saved: HashMap<String, String> = [("M", "ancient"), ("M#1", "w1"), ("M#2", "w2"), ("M#5", "stale"), ("N#1", "other")]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        r_unsplit.entries(&mut saved);
        assert_eq!(saved, HashMap::from([("M".into(), "w2".into()), ("N#1".into(), "other".into())]));

        let mut d = json!({
            "M": {"mode": "own", "split": {"cols": 2, "rows": 1}},
            "M#1": {"mode": "duplicate", "of": "M#2", "flip": true},
            "M#2": {"mode": "own", "muted": true},
            "M#4": {"mode": "own", "muted": true},
            "N": {"mode": "extend", "of": "M#1"}
        });
        r_unsplit.displays(&mut d);
        assert_eq!(d, json!({
            "M": {"mode": "own", "muted": true},
            "N": {"mode": "extend", "of": "M"}
        }));

        // 2 -> 1 -> 2 round-trip: even if stale M#1/M#2 existed before 1 -> 2, they are purged and M moves to M#1.
        saved.insert("M#1".into(), "stale1".into());
        saved.insert("M#2".into(), "stale2".into());
        d["M#2"] = json!({"mode": "duplicate", "of": "N", "flip": true, "muted": true});
        let r_split = Renumber::new("M", "DP-1", &Split::unsplit(), Moved::Added { region: 0 }, |_| None).unwrap();
        assert!(r_split.splits_whole());
        assert_eq!(r_split.rename("M"), Some("M#1".into()));
        assert_eq!(r_split.rename("M#1"), None);

        r_split.entries(&mut saved);
        assert_eq!(saved, HashMap::from([("M#1".into(), "w2".into()), ("N#1".into(), "other".into())]));

        r_split.displays(&mut d);
        assert_eq!(d, json!({
            "M#1": {"mode": "own", "muted": true},
            "N": {"mode": "extend", "of": "M#1"}
        }));

        // 2 -> 1 where both regions followed each other collapses to Own and clears flip.
        let mut loop_d = json!({
            "M": {"mode": "own", "split": {"cols": 2, "rows": 1}},
            "M#1": {"mode": "duplicate", "of": "M#2", "flip": true},
            "M#2": {"mode": "extend", "of": "M#1"},
            "N": {"mode": "duplicate", "of": "M#2"}
        });
        let r_loop = Renumber::new("M", "DP-1", &grid2, Moved::Removed { first: 0, count: 2 }, |i| ["M#2", "M#1"].get(i).map(|s| s.to_string())).unwrap();
        r_loop.displays(&mut loop_d);
        assert_eq!(loop_d, json!({
            "M": {"mode": "own"},
            "N": {"mode": "duplicate", "of": "M"}
        }));
    }

    #[test]
    fn twin_monitor_renumber_does_not_clobber_shared_plain_key_entries() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let r = Renumber::new("Acme UW (DP-1)", "DP-1", &grid, Moved::Added { region: 0 }, |_| None).unwrap();
        let mut saved: HashMap<String, String> = [
            ("Acme UW (DP-1)#1", "dp1_a"),
            ("Acme UW (DP-1)#2", "dp1_b"),
            ("Acme UW (DP-2)#1", "dp2_a"),
            ("Acme UW (DP-2)#2", "dp2_b"),
            ("Acme UW#1", "shared_a"),
            ("Acme UW#2", "shared_b"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        r.entries(&mut saved);
        assert_eq!(saved.get("Acme UW (DP-1)#1").map(String::as_str), Some("dp1_a"));
        assert_eq!(saved.get("Acme UW (DP-1)#2"), None);
        assert_eq!(saved.get("Acme UW (DP-1)#3").map(String::as_str), Some("dp1_b"));
        assert_eq!(saved.get("Acme UW (DP-2)#1").map(String::as_str), Some("dp2_a"));
        assert_eq!(saved.get("Acme UW (DP-2)#2").map(String::as_str), Some("dp2_b"));
        assert_eq!(saved.get("Acme UW#1").map(String::as_str), Some("shared_a"));
        assert_eq!(saved.get("Acme UW#2").map(String::as_str), Some("shared_b"));

        let mut d = json!({
            "Acme UW (DP-1)#2": {"mode": "own", "muted": true},
            "Acme UW#2": {"mode": "own", "muted": true},
            "Other1": {"mode": "duplicate", "of": "Acme UW (DP-1)#2"},
            "Other2": {"mode": "duplicate", "of": "Acme UW#2"}
        });
        r.displays(&mut d);
        assert_eq!(d, json!({
            "Acme UW (DP-1)#3": {"mode": "own", "muted": true},
            "Acme UW#2": {"mode": "own", "muted": true},
            "Other1": {"mode": "duplicate", "of": "Acme UW (DP-1)#3"},
            "Other2": {"mode": "duplicate", "of": "Acme UW#2"}
        }));
    }

    #[test]
    fn grid_rect_clamps_out_of_bounds_index_and_min_extent_checks_fit() {
        let g = Split::Grid { cols: 2, rows: 2 };
        assert_eq!(g.min_extent(), [2, 2]);
        assert!(g.fits([2, 2]));
        assert!(!g.fits([1, 2]));
        assert!(!g.fits([2, 1]));
        // Out-of-bounds index clamps to the last cell instead of escaping extent.
        assert_eq!(g.rect(99, [100, 80]), g.rect(3, [100, 80]));
        assert_eq!(g.rect(99, [0, 0]), [0, 0, 1, 1]);
        assert_eq!(sample().min_extent(), [2, 2]);
        assert!(sample().fits([2, 2]));
        assert!(!sample().fits([1, 2]));
        assert!(!sample().fits([2, 1]));
    }

    #[test]
    fn saved_displays_follow_their_regions() {
        let grid = Split::Grid { cols: 3, rows: 1 };
        let mut d = json!({
            "M": {"mode": "own", "split": {"cols": 3, "rows": 1}},
            "M#1": {"mode": "extend", "of": "M#2"},
            "M#2": {"mode": "own", "muted": true},
            "M#3": {"mode": "duplicate", "of": "M#2", "flip": true},
            "N": {"mode": "duplicate", "of": "M#3"}
        });
        Renumber::new("M", "DP-1", &grid, Moved::Added { region: 0 }, |_| None).unwrap().displays(&mut d);
        assert_eq!(d, json!({
            "M": {"mode": "own", "split": {"cols": 3, "rows": 1}},
            "M#1": {"mode": "extend", "of": "M#3"},
            "M#3": {"mode": "own", "muted": true},
            "M#4": {"mode": "duplicate", "of": "M#3", "flip": true},
            "N": {"mode": "duplicate", "of": "M#4"}
        }));

        // Two screens that followed each other cannot once they are one.
        let mut d = json!({"M#1": {"mode": "duplicate", "of": "M#2", "flip": true}, "M#2": {"mode": "extend", "of": "M#1"}, "N": {"mode": "extend", "of": "M#2"}});
        let of = |i: usize| ["M#2", "M#1"].get(i).map(|s| s.to_string());
        Renumber::new("M", "DP-1", &grid, Moved::Removed { first: 0, count: 2 }, of).unwrap().displays(&mut d);
        assert_eq!(d, json!({"M#1": {"mode": "own"}, "N": {"mode": "extend", "of": "M#1"}}));
    }

    #[test]
    fn grid_set_off_to_on_and_shrink_to_grow_purge_stale_regions_and_fix_followers() {
        let g22 = Split::Grid { cols: 2, rows: 2 };
        let g21 = Split::Grid { cols: 2, rows: 1 };

        // Shrink 2x2 -> 2x1: #3 and #4 are purged; followers of #3/#4 re-point to #1; #1 following #3 collapses to Own.
        let (_, moved_shrink) = g22.edit(&Target::Monitor, &Edit::Set(g21.clone())).unwrap();
        assert_eq!(moved_shrink, Moved::Resized { regions: 2 });
        let r_shrink = Renumber::new("M", "DP-1", &g22, moved_shrink, |_| None).unwrap();
        let mut saved: HashMap<String, String> = [("M#1", "a"), ("M#2", "b"), ("M#3", "c"), ("M#4", "d"), ("N#3", "keep")]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        r_shrink.entries(&mut saved);
        assert_eq!(saved, HashMap::from([("M#1".into(), "a".into()), ("M#2".into(), "b".into()), ("N#3".into(), "keep".into())]));

        let mut d = json!({
            "M": {"mode": "own", "split": g22.to_json()},
            "M#1": {"mode": "duplicate", "of": "M#3", "flip": true},
            "M#2": {"mode": "extend", "of": "M#4"},
            "M#3": {"mode": "own", "muted": true},
            "M#4": {"mode": "own", "muted": true},
            "N": {"mode": "duplicate", "of": "M#4"}
        });
        r_shrink.displays(&mut d);
        assert_eq!(d, json!({
            "M": {"mode": "own", "split": g22.to_json()},
            "M#1": {"mode": "own"},
            "M#2": {"mode": "extend", "of": "M#1"},
            "N": {"mode": "duplicate", "of": "M#1"}
        }));

        // Grow 2x1 -> 2x2: even if stale #3/#4 were injected beforehand, growing purges them so #3/#4 start fresh.
        saved.insert("M#3".into(), "stale_c".into());
        d["M#4"] = json!({"mode": "own", "muted": true});
        let (_, moved_grow) = g21.edit(&Target::Monitor, &Edit::Set(g22.clone())).unwrap();
        assert_eq!(moved_grow, Moved::Resized { regions: 4 });
        let r_grow = Renumber::new("M", "DP-1", &g21, moved_grow, |_| None).unwrap();
        r_grow.entries(&mut saved);
        assert_eq!(saved, HashMap::from([("M#1".into(), "a".into()), ("M#2".into(), "b".into()), ("N#3".into(), "keep".into())]));
        r_grow.displays(&mut d);
        assert!(d.get("M#3").is_none() && d.get("M#4").is_none());

        // Off -> On via Set(unsplit) then Set(2x1): off promotes #1 -> M and purges #1..#4; on moves M -> #1 with fresh #2.
        let (_, moved_off) = g22.edit(&Target::Monitor, &Edit::Set(Split::unsplit())).unwrap();
        let r_off = Renumber::new("M", "DP-1", &g22, moved_off, |_| None).unwrap();
        r_off.entries(&mut saved);
        assert_eq!(saved, HashMap::from([("M".into(), "a".into()), ("N#3".into(), "keep".into())]));
        r_off.displays(&mut d);
        assert_eq!(d, json!({"M": {"mode": "own"}, "N": {"mode": "duplicate", "of": "M"}}));

        saved.insert("M#2".into(), "ghost".into());
        let (_, moved_on) = Split::unsplit().edit(&Target::Monitor, &Edit::Set(g21)).unwrap();
        let r_on = Renumber::new("M", "DP-1", &Split::unsplit(), moved_on, |_| None).unwrap();
        r_on.entries(&mut saved);
        assert_eq!(saved, HashMap::from([("M#1".into(), "a".into()), ("N#3".into(), "keep".into())]));
        r_on.displays(&mut d);
        assert_eq!(d, json!({"M#1": {"mode": "own"}, "N": {"mode": "duplicate", "of": "M#1"}}));
    }

    #[test]
    fn grid_shrink_promotes_dropped_source_onto_surviving_follower() {
        let g22 = Split::Grid { cols: 2, rows: 2 };
        let g21 = Split::Grid { cols: 2, rows: 1 };
        let (_, moved) = g22.edit(&Target::Monitor, &Edit::Set(g21)).unwrap();

        // #1 duplicates #3 (dropped); #3 has wallpaper/playlist/mute. Shrinking promotes #3 onto #1.
        let r = Renumber::new("M", "DP-1", &g22, moved, |i| (i == 0).then(|| "M#3".into())).unwrap();
        let mut saved: HashMap<String, String> = [("M#1", "stale"), ("M#2", "w2"), ("M#3", "w3"), ("M#4", "w4")]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        let mut playlists: HashMap<String, String> = [("M#3", "pl3")].into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        let mut muted: HashMap<String, bool> = [("M#3", true)].into_iter().map(|(k, v)| (k.into(), v)).collect();
        let mut flips: HashMap<String, bool> = [("M#1", true)].into_iter().map(|(k, v)| (k.into(), v)).collect();
        r.entries(&mut saved);
        r.entries(&mut playlists);
        r.entries(&mut muted);
        r.entries(&mut flips);
        assert_eq!(saved, HashMap::from([("M#1".into(), "w3".into()), ("M#2".into(), "w2".into())]));
        assert_eq!(playlists, HashMap::from([("M#1".into(), "pl3".into())]));
        assert_eq!(muted, HashMap::from([("M#1".into(), true)]));
        assert!(flips.is_empty());

        let mut d = json!({
            "M": {"mode": "own", "split": g22.to_json()},
            "M#1": {"mode": "duplicate", "of": "M#3", "flip": true},
            "M#3": {"mode": "own", "muted": true},
            "N": {"mode": "extend", "of": "M#3"}
        });
        r.displays(&mut d);
        assert_eq!(d, json!({
            "M": {"mode": "own", "split": g22.to_json()},
            "M#1": {"mode": "own", "muted": true},
            "N": {"mode": "extend", "of": "M#1"}
        }));

        // When #3 had no explicit displays entry (default Own), #1 still collapses to explicit Own without flip.
        let mut d_implicit = json!({
            "M#1": {"mode": "duplicate", "of": "M#3", "flip": true},
        });
        r.displays(&mut d_implicit);
        assert_eq!(d_implicit, json!({"M#1": {"mode": "own"}}));

        // When both #1 and #2 follow #3, #3 promotes to #1 and #2 stays a follower pointing to #1.
        let r_both = Renumber::new("M", "DP-1", &g22, moved, |i| (i == 0 || i == 1).then(|| "M#3".into())).unwrap();
        let mut d_both = json!({
            "M#1": {"mode": "duplicate", "of": "M#3", "flip": true},
            "M#2": {"mode": "extend", "of": "M#3"},
            "M#3": {"mode": "own", "muted": true}
        });
        r_both.displays(&mut d_both);
        assert_eq!(d_both, json!({
            "M#1": {"mode": "own", "muted": true},
            "M#2": {"mode": "extend", "of": "M#1"}
        }));

        // Chain #1 -> #3 -> #4 promotes #4 onto #1; #2 -> #4 while #1 is Own promotes #4 onto #2.
        let r_chain = Renumber::new("M", "DP-1", &g22, moved, |i| match i {
            0 => Some("M#3".into()),
            2 => Some("M#4".into()),
            _ => None,
        })
        .unwrap();
        let mut s_chain: HashMap<String, String> = [("M#2", "w2"), ("M#4", "w4")].into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        r_chain.entries(&mut s_chain);
        assert_eq!(s_chain, HashMap::from([("M#1".into(), "w4".into()), ("M#2".into(), "w2".into())]));
        assert_eq!(r_chain.rename("M#3"), Some("M#1".into()));
        assert_eq!(r_chain.rename("M#4"), Some("M#1".into()));
    }

    #[test]
    fn materialize_plain_displays_copies_to_all_twins_and_rewrites_references() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let twins = vec!["Acme UW (DP-1)".to_string(), "Acme UW (DP-2)".to_string()];
        let mut d = json!({
            "Acme UW": {"mode": "own", "split": grid.to_json()},
            "Acme UW#1": {"mode": "duplicate", "of": "Acme UW#2", "flip": true},
            "Acme UW#2": {"mode": "own", "muted": true},
            "Dell B": {"mode": "extend", "of": "Acme UW#2"}
        });
        assert!(materialize_plain_displays(&mut d, "Acme UW", &twins));
        assert_eq!(d, json!({
            "Acme UW (DP-1)": {"mode": "own", "split": grid.to_json()},
            "Acme UW (DP-1)#1": {"mode": "duplicate", "of": "Acme UW (DP-1)#2", "flip": true},
            "Acme UW (DP-1)#2": {"mode": "own", "muted": true},
            "Acme UW (DP-2)": {"mode": "own", "split": grid.to_json()},
            "Acme UW (DP-2)#1": {"mode": "duplicate", "of": "Acme UW (DP-2)#2", "flip": true},
            "Acme UW (DP-2)#2": {"mode": "own", "muted": true},
            "Dell B": {"mode": "extend", "of": "Acme UW (DP-1)#2"}
        }));
        // Second call is a no-op once plain keys are materialized.
        assert!(!materialize_plain_displays(&mut d, "Acme UW", &twins));
    }

    #[test]
    fn materialize_plain_displays_merges_absent_fields_into_existing_twin_entries() {
        let grid = Split::Grid { cols: 2, rows: 1 };
        let twins = vec!["Acme UW (DP-1)".to_string(), "Acme UW (DP-2)".to_string()];
        let mut d = json!({
            "Acme UW": {"muted": true, "split": grid.to_json()},
            "Acme UW#1": {"mode": "duplicate", "of": "Acme UW#2", "flip": true, "muted": true},
            "Acme UW#2": {"mode": "duplicate", "of": "Acme UW#1", "flip": true},
            "Acme UW#3": {"mode": "duplicate", "of": "Acme UW#2", "flip": true, "muted": true},
            "Acme UW (DP-2)": {"mode": "own"},
            "Acme UW (DP-2)#1": {"mode": "duplicate", "of": "Acme UW (DP-2)#2"},
            "Acme UW (DP-2)#2": {"muted": true},
            "Acme UW (DP-2)#3": {"mode": "own"}
        });
        assert!(materialize_plain_displays(&mut d, "Acme UW", &twins));
        assert_eq!(d["Acme UW (DP-1)"], json!({"muted": true, "split": grid.to_json()}));
        assert_eq!(d["Acme UW (DP-1)#1"], json!({"mode": "duplicate", "of": "Acme UW (DP-1)#2", "flip": true, "muted": true}));
        assert_eq!(d["Acme UW (DP-2)"], json!({"mode": "own", "muted": true, "split": grid.to_json()}));
        assert_eq!(d["Acme UW (DP-2)#1"], json!({"mode": "duplicate", "of": "Acme UW (DP-2)#2", "flip": true, "muted": true}));
        assert_eq!(d["Acme UW (DP-2)#2"], json!({"mode": "duplicate", "of": "Acme UW (DP-2)#1", "flip": true, "muted": true}));
        // Own mode on existing twin#3 inherits muted, never flip.
        assert_eq!(d["Acme UW (DP-2)#3"], json!({"mode": "own", "muted": true}));
        assert!(d.get("Acme UW").is_none() && d.get("Acme UW#1").is_none() && d.get("Acme UW#2").is_none() && d.get("Acme UW#3").is_none());
        assert!(!materialize_plain_displays(&mut d, "Acme UW", &twins));
    }

    #[test]
    fn materialize_plain_displays_avoids_self_referencing_twin_rewrites() {
        let twins = vec!["Acme UW (DP-1)".to_string(), "Acme UW (DP-2)".to_string()];
        let mut d = json!({
            "Acme UW (DP-1)": {"mode": "extend", "of": "Acme UW#2"},
            "Acme UW (DP-2)": {"mode": "duplicate", "of": "Acme UW", "flip": true},
            "Acme UW (DP-1)#1": {"mode": "duplicate", "of": "Acme UW#2"},
            "Acme UW (DP-2)#1": {"mode": "duplicate", "of": "Acme UW#1"},
            "Acme UW (DP-2)#2": {"mode": "extend", "of": "Acme UW"}
        });
        assert!(materialize_plain_displays(&mut d, "Acme UW", &twins));
        assert_eq!(d["Acme UW (DP-1)"], json!({"mode": "extend", "of": "Acme UW (DP-2)#2"}));
        assert_eq!(d["Acme UW (DP-2)"], json!({"mode": "duplicate", "of": "Acme UW (DP-1)", "flip": true}));
        // Distinct intra-monitor region link stays on the owning twin.
        assert_eq!(d["Acme UW (DP-1)#1"], json!({"mode": "duplicate", "of": "Acme UW (DP-1)#2"}));
        // Same-region or whole-monitor self-reference retargets to the other twin.
        assert_eq!(d["Acme UW (DP-2)#1"], json!({"mode": "duplicate", "of": "Acme UW (DP-1)#1"}));
        assert_eq!(d["Acme UW (DP-2)#2"], json!({"mode": "extend", "of": "Acme UW (DP-1)"}));
        assert!(!materialize_plain_displays(&mut d, "Acme UW", &twins));
    }
}
