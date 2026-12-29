//! `.tex` texture reader (see docs/formats/tex.md).

use serde_json::Value;
use std::io::{self, Cursor, Read};

pub const FLAG_NO_INTERP: u32 = 1;
pub const FLAG_CLAMP: u32 = 2;
pub const FLAG_GIF: u32 = 4;
pub const FLAG_VIDEO: u32 = 32;
pub const FLAG_VOLUME: u32 = 64;
/// Smallest width and height allowed for the new top mip when skipping mip 0.
const MIN_SKIP_DIM: u32 = 4;
/// Upper bound on an LZ4-decompressed mip payload (1 GiB).
const MAX_MIP_BYTES: u32 = 1 << 30;
/// Orthographic `auto` multiplier (`wallpaper64.exe` `0x140492848`).
const AUTO_ORTHO_AREA_RATIO: f32 = 3.9;
/// Output area below which `auto` halves perspective scenes (`wallpaper64.exe` `0x140492970`,
/// `1920.0 * 1080.0 * 0.95 = 1_969_920.0`).
const AUTO_PERSP_MAX_AREA: f32 = 1_969_920.0;

/// Wallpaper Engine's Texture resolution setting (`resolution` in `config.json`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextureResolution {
    /// High Quality (`"full"`): load mip 0 unchanged.
    #[default]
    Full,
    /// High Performance (`"half"`): skip mip 0 on eligible multi-mip textures.
    Half,
    /// Automatic (`"auto"`): skip mip 0 using WE's orthographic or perspective area rule.
    Auto,
}

impl TextureResolution {
    pub fn parse(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("half") => Self::Half,
            Some("auto") => Self::Auto,
            _ => Self::Full,
        }
    }

    /// Orthographic shorthand for [`Self::should_halve_for`] with `is_perspective = false`.
    pub fn should_halve(self, scene_size: [f32; 2], out_size: [f32; 2]) -> bool {
        self.should_halve_for(scene_size, out_size, false)
    }

    /// Matches Wallpaper Engine (`wallpaper64.exe` `0x14017e6f0`):
    /// - `full` keeps mip 0, `half` skips mip 0.
    /// - `auto` on orthographic scenes (`[rcx+0x118]` bit `0x400` set) skips mip 0 when
    ///   `scene_w * scene_h > out_w * out_h * 3.9` (`0x140492848`).
    /// - `auto` on perspective scenes (`[rcx+0x118]` bit `0x400` clear) skips mip 0 when
    ///   `out_w * out_h < 1_969_920.0` (`0x140492970`, `1920 * 1080 * 0.95`).
    pub fn should_halve_for(self, scene_size: [f32; 2], out_size: [f32; 2], is_perspective: bool) -> bool {
        match self {
            Self::Full => false,
            Self::Half => true,
            Self::Auto => {
                if !out_size[0].is_finite() || !out_size[1].is_finite() || out_size[0] <= 0.0 || out_size[1] <= 0.0 {
                    return false;
                }
                let out_area = out_size[0] * out_size[1];
                if !out_area.is_finite() || out_area <= 0.0 {
                    return false;
                }
                if is_perspective {
                    out_area < AUTO_PERSP_MAX_AREA
                } else {
                    if !scene_size[0].is_finite() || !scene_size[1].is_finite() || scene_size[0] <= 0.0 || scene_size[1] <= 0.0 {
                        return false;
                    }
                    let scene_area = scene_size[0] * scene_size[1];
                    scene_area.is_finite() && scene_area > out_area * AUTO_ORTHO_AREA_RATIO
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Rgba8,
    Dxt5,
    Dxt3,
    Dxt1,
    Rg8,
    R8,
    Other(u32),
}

impl Format {
    pub fn is_supported(self) -> bool {
        !matches!(self, Self::Other(_))
    }

    pub fn block_size(self) -> u32 {
        match self {
            Self::Dxt1 | Self::Dxt3 | Self::Dxt5 => 4,
            _ => 1,
        }
    }

    pub fn expected_mip_bytes(self, width: u32, height: u32) -> Option<usize> {
        let (w, h) = (width as u64, height as u64);
        let bytes = match self {
            Self::Dxt1 => w.div_ceil(4).checked_mul(h.div_ceil(4))?.checked_mul(8)?,
            Self::Dxt3 | Self::Dxt5 => w.div_ceil(4).checked_mul(h.div_ceil(4))?.checked_mul(16)?,
            Self::Rgba8 => w.checked_mul(h)?.checked_mul(4)?,
            Self::Rg8 => w.checked_mul(h)?.checked_mul(2)?,
            Self::R8 => w.checked_mul(h)?,
            Self::Other(_) => return None,
        };
        usize::try_from(bytes).ok()
    }
}

pub struct Mip {
    pub width: u32,
    pub height: u32,
    /// Raw texels, or an encoded image file when `Tex::fif >= 0`.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct Frame {
    pub image: u32,
    pub time: f32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub struct Tex {
    pub format: Format,
    pub flags: u32,
    pub tex_width: u32,
    pub tex_height: u32,
    pub width: u32,
    pub height: u32,
    /// FreeImage format id of embedded files (2 JPEG, 13 PNG, ...), -1 for raw texels.
    pub fif: i32,
    pub images: Vec<Vec<Mip>>,
    pub frames: Vec<Frame>,
    pub video: Option<(usize, usize)>,
    /// Mip 0 dimensions from the header of image 0 (0 when no image was decoded).
    pub base_width: u32,
    pub base_height: u32,
    /// Number of top mip levels skipped for image 0 (0 or 1).
    pub skipped_mips: u32,
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

struct Rd<'a>(Cursor<&'a [u8]>);

impl Rd<'_> {
    fn u32(&mut self) -> io::Result<u32> {
        let mut b = [0; 4];
        self.0.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_bits(self.u32()?))
    }
    fn magic(&mut self) -> io::Result<[u8; 8]> {
        let mut b = [0; 9];
        self.0.read_exact(&mut b)?;
        Ok(b[..8].try_into().unwrap())
    }
    fn bytes(&mut self, n: u32) -> io::Result<Vec<u8>> {
        let left = self.0.get_ref().len() as u64 - self.0.position();
        if n as u64 > left {
            return Err(bad(format!("{n} bytes requested, {left} left")));
        }
        let mut b = vec![0; n as usize];
        self.0.read_exact(&mut b)?;
        Ok(b)
    }
    fn cstr(&mut self) -> io::Result<()> {
        let mut b = [0];
        loop {
            self.0.read_exact(&mut b)?;
            if b[0] == 0 {
                return Ok(());
            }
        }
    }
}

pub fn parse(buf: &[u8]) -> io::Result<Tex> {
    let mut images = vec![];
    let mut t = parse_each(buf, |_, mips| {
        images.push(mips);
        Ok(())
    })?;
    t.images = images;
    Ok(t)
}

pub fn video_range(buf: &[u8]) -> io::Result<Option<Tex>> {
    if buf.get(22..26).is_none_or(|f| u32::from_le_bytes(f.try_into().unwrap()) & FLAG_VIDEO == 0) {
        return Ok(None);
    }
    parse_each(buf, |_, _| Ok(())).map(|t| t.video.is_some().then_some(t))
}

fn can_skip_flags(flags: u32) -> bool {
    // Keep pixel-art (no interpolation), sprite sheets/atlases (GIF), video, volume/LUT,
    // and PBR mask maps (bits 20+) at full resolution.
    flags & (FLAG_NO_INTERP | FLAG_GIF | FLAG_VIDEO | FLAG_VOLUME) == 0 && (flags >> 20) == 0
}

struct MipHeader {
    width: u32,
    height: u32,
    lz4: bool,
    raw_size: u32,
    stored: u32,
    data_pos: u64,
    data_end: u64,
}

fn read_mip_header(r: &mut Rd<'_>, buf_len: usize, ver: u32, flags: u32) -> io::Result<MipHeader> {
    if ver == 4 {
        r.u32()?;
        r.u32()?;
        r.cstr()?;
        r.u32()?;
    }
    let (width, height) = (r.u32()?, r.u32()?);
    if flags & FLAG_VOLUME != 0 {
        r.u32()?;
    }
    let (lz4, raw_size) = if ver >= 2 { (r.u32()? == 1, r.u32()?) } else { (false, 0) };
    let stored = r.u32()?;
    let data_pos = r.0.position();
    let data_end = data_pos
        .checked_add(stored as u64)
        .ok_or_else(|| bad(format!("mip offset overflow for {stored} bytes")))?;
    if data_end > buf_len as u64 {
        return Err(bad(format!("mip of {stored} bytes runs past the texture")));
    }
    Ok(MipHeader { width, height, lz4, raw_size, stored, data_pos, data_end })
}

fn read_mip_data(r: &mut Rd<'_>, h: &MipHeader) -> io::Result<Mip> {
    let bytes = r.bytes(h.stored)?;
    let data = if h.lz4 {
        if h.raw_size > MAX_MIP_BYTES {
            return Err(bad(format!("implausible mip size {}", h.raw_size)));
        }
        lz4_flex::block::decompress(&bytes, h.raw_size as usize).map_err(|e| bad(format!("lz4: {e}")))?
    } else {
        bytes
    };
    Ok(Mip { width: h.width, height: h.height, data })
}

fn can_skip_mip(format: Format, fif: i32, h0: &MipHeader, h1: &MipHeader) -> bool {
    if h0.width == 0 || h0.height == 0 || h1.width < MIN_SKIP_DIM || h1.height < MIN_SKIP_DIM || h1.stored == 0 {
        return false;
    }
    if h1.lz4 && h1.raw_size > MAX_MIP_BYTES {
        return false;
    }
    let block = format.block_size();
    if h1.width % block != 0 || h1.height % block != 0 {
        return false;
    }
    if h1.width != (h0.width / 2).max(1) || h1.height != (h0.height / 2).max(1) {
        return false;
    }
    if fif < 0 {
        let Some(want) = format.expected_mip_bytes(h1.width, h1.height) else {
            return false;
        };
        let decoded = if h1.lz4 { h1.raw_size as usize } else { h1.stored as usize };
        if decoded < want {
            return false;
        }
    }
    true
}

/// Like `parse`, but hands each image's mips to `on_image` as soon as it is decoded,
/// so only one image is in memory at a time. The returned `Tex` has no images.
pub fn parse_each(buf: &[u8], on_image: impl FnMut(&Tex, Vec<Mip>) -> io::Result<()>) -> io::Result<Tex> {
    parse_each_with_skip(buf, false, on_image)
}

/// Like `parse_each`, but when `skip_top_mip` is true, skips mip 0 on eligible
/// multi-mip textures without reading or decompressing its payload.
pub fn parse_each_with_skip(
    buf: &[u8],
    skip_top_mip: bool,
    mut on_image: impl FnMut(&Tex, Vec<Mip>) -> io::Result<()>,
) -> io::Result<Tex> {
    let mut r = Rd(Cursor::new(buf));
    if &r.magic()? != b"TEXV0005" || &r.magic()? != b"TEXI0001" {
        return Err(bad("not a TEXV0005/TEXI0001 texture".into()));
    }
    let format = match r.u32()? {
        0 => Format::Rgba8,
        4 => Format::Dxt5,
        6 => Format::Dxt3,
        7 => Format::Dxt1,
        8 => Format::Rg8,
        9 => Format::R8,
        n => Format::Other(n),
    };
    let flags = r.u32()?;
    let (tex_width, tex_height, width, height) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
    if flags & FLAG_VOLUME != 0 {
        r.u32()?;
    }
    r.u32()?; // unknown
    let container = r.magic()?;
    let image_count = r.u32()?;
    let mut fif = -1;
    let ver = match &container {
        b"TEXB0004" => {
            fif = r.u32()? as i32;
            if r.u32()? != 0 { 4 } else { 3 }
        }
        b"TEXB0003" => {
            fif = r.u32()? as i32;
            3
        }
        b"TEXB0002" => 2,
        b"TEXB0001" => 1,
        m => return Err(bad(format!("unknown container {:?}", String::from_utf8_lossy(m)))),
    };
    if image_count > 4096 {
        return Err(bad(format!("implausible image count {image_count}")));
    }
    let mut t = Tex {
        format,
        flags,
        tex_width,
        tex_height,
        width,
        height,
        fif,
        images: vec![],
        frames: vec![],
        video: None,
        base_width: 0,
        base_height: 0,
        skipped_mips: 0,
    };
    let mut first_image = true;
    for _ in 0..image_count {
        let mip_count = r.u32()?;
        if mip_count > 32 {
            return Err(bad(format!("implausible mip count {mip_count}")));
        }
        let allow_skip = skip_top_mip && mip_count > 1 && can_skip_flags(flags) && format.is_supported();
        let mut mips = Vec::with_capacity(mip_count as usize);
        let mut start_idx = 0u32;
        let mut base_size = None;
        let mut skipped = 0u32;
        if mip_count > 0 {
            let h0 = read_mip_header(&mut r, buf.len(), ver, flags)?;
            base_size = Some((h0.width, h0.height));
            if allow_skip {
                r.0.set_position(h0.data_end);
                let h1 = read_mip_header(&mut r, buf.len(), ver, flags)?;
                let mut chain_ok = can_skip_mip(format, fif, &h0, &h1);
                if chain_ok && mip_count > 2 {
                    let saved = r.0.position();
                    let mut prev_pos = h1.data_end;
                    for i in 2..mip_count {
                        r.0.set_position(prev_pos);
                        let Ok(hi) = read_mip_header(&mut r, buf.len(), ver, flags) else {
                            chain_ok = false;
                            break;
                        };
                        let want_w = (h1.width >> (i - 1)).max(1);
                        let want_h = (h1.height >> (i - 1)).max(1);
                        let decoded = if hi.lz4 { hi.raw_size as usize } else { hi.stored as usize };
                        let size_ok = if fif < 0 {
                            format.expected_mip_bytes(want_w, want_h).is_some_and(|want| decoded >= want)
                        } else {
                            true
                        };
                        if hi.width != want_w
                            || hi.height != want_h
                            || hi.stored == 0
                            || (hi.lz4 && hi.raw_size > MAX_MIP_BYTES)
                            || !size_ok
                        {
                            chain_ok = false;
                            break;
                        }
                        prev_pos = hi.data_end;
                    }
                    r.0.set_position(saved);
                }
                if chain_ok {
                    mips.push(read_mip_data(&mut r, &h1)?);
                    start_idx = 2;
                    skipped = 1;
                } else {
                    r.0.set_position(h0.data_pos);
                    mips.push(read_mip_data(&mut r, &h0)?);
                    start_idx = 1;
                }
            } else if flags & FLAG_VIDEO != 0 {
                r.0.set_position(h0.data_end);
                t.video.get_or_insert((h0.data_pos as usize, h0.stored as usize));
                mips.push(Mip { width: h0.width, height: h0.height, data: vec![] });
                start_idx = 1;
            } else {
                mips.push(read_mip_data(&mut r, &h0)?);
                start_idx = 1;
            }
        }
        for _ in start_idx..mip_count {
            let h = read_mip_header(&mut r, buf.len(), ver, flags)?;
            if flags & FLAG_VIDEO != 0 {
                r.0.set_position(h.data_end);
                t.video.get_or_insert((h.data_pos as usize, h.stored as usize));
                mips.push(Mip { width: h.width, height: h.height, data: vec![] });
            } else {
                mips.push(read_mip_data(&mut r, &h)?);
            }
        }
        if first_image {
            if let Some((bw, bh)) = base_size {
                t.base_width = bw;
                t.base_height = bh;
            }
            t.skipped_mips = skipped;
            first_image = false;
        }
        on_image(&t, mips)?;
    }
    let mut frames = vec![];
    if flags & FLAG_GIF != 0 {
        let anim = r.magic()?;
        let v = match &anim {
            b"TEXS0001" => 1,
            b"TEXS0002" => 2,
            b"TEXS0003" => 3,
            m => return Err(bad(format!("unknown animation block {:?}", String::from_utf8_lossy(m)))),
        };
        let n = r.u32()?;
        if v == 3 {
            r.u32()?;
            r.u32()?;
        }
        for _ in 0..n.min(65536) {
            let (image, time) = (r.u32()?, r.f32()?);
            let f = if v == 1 {
                let (x, y, w) = (r.u32()? as f32, r.u32()? as f32, r.u32()? as f32);
                r.u32()?;
                r.u32()?;
                Frame { image, time, x, y, w, h: r.u32()? as f32 }
            } else {
                let (x, y, w) = (r.f32()?, r.f32()?, r.f32()?);
                r.f32()?;
                r.f32()?;
                Frame { image, time, x, y, w, h: r.f32()? }
            };
            frames.push(f);
        }
    }
    t.frames = frames;
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(container: &[u8; 8], format: u32) -> Vec<u8> {
        let mut b = vec![];
        b.extend(b"TEXV0005\0TEXI0001\0");
        for v in [format, 0, 4, 2, 3, 2, 0] {
            b.extend((v as u32).to_le_bytes());
        }
        b.extend(container);
        b.push(0);
        b
    }

    #[test]
    fn raw_and_lz4_mips() {
        let pixels: Vec<u8> = (0..32).collect();
        let comp = lz4_flex::block::compress(&pixels);
        let mut b = header(b"TEXB0003", 0);
        b.extend(1u32.to_le_bytes()); // images
        b.extend((-1i32).to_le_bytes()); // fif
        b.extend(2u32.to_le_bytes()); // mips
        for (lz4, data) in [(1u32, &comp[..]), (0, &pixels[..8])] {
            b.extend([4u32, 2].iter().flat_map(|v| v.to_le_bytes()));
            b.extend(lz4.to_le_bytes());
            b.extend((if lz4 == 1 { 32u32 } else { 0 }).to_le_bytes());
            b.extend((data.len() as u32).to_le_bytes());
            b.extend(data);
        }
        let t = parse(&b).unwrap();
        assert_eq!(t.format, Format::Rgba8);
        assert_eq!((t.width, t.height, t.tex_width), (3, 2, 4));
        assert_eq!(t.fif, -1);
        assert_eq!(t.images[0][0].data, pixels);
        assert_eq!(t.images[0][1].data, &pixels[..8]);
    }

    #[test]
    fn video_textures_point_at_the_mp4_in_both_containers() {
        let mp4 = b"\0\0\0\x20ftypisom";
        for (container, extra) in [(b"TEXB0004", Some(0u32)), (b"TEXB0003", None)] {
            let mut b = header(container, 0);
            b[22..26].copy_from_slice(&0x22u32.to_le_bytes());
            b.extend(1u32.to_le_bytes());
            b.extend((-1i32).to_le_bytes());
            b.extend(extra.iter().flat_map(|v| v.to_le_bytes()));
            b.extend(1u32.to_le_bytes());
            b.extend([3u32, 2, 0, 0, mp4.len() as u32].iter().flat_map(|v| v.to_le_bytes()));
            let at = b.len();
            b.extend(mp4);
            let t = video_range(&b).unwrap().unwrap();
            assert_eq!(t.video, Some((at, mp4.len())));
            assert_eq!(&b[at + 4..at + 8], b"ftyp");
        }
        assert!(video_range(&header(b"TEXB0003", 0)).unwrap().is_none());
    }

    #[test]
    fn rejects_overrun() {
        let mut b = header(b"TEXB0002", 0);
        b.extend(1u32.to_le_bytes());
        b.extend(1u32.to_le_bytes());
        b.extend([1u32, 1, 0, 0, 999].iter().flat_map(|v| v.to_le_bytes()));
        assert!(parse(&b).is_err());
    }

    fn build_tex(
        container: &[u8; 8],
        format: u32,
        flags: u32,
        tex_size: (u32, u32),
        img_size: (u32, u32),
        fif: i32,
        ext_mips: bool,
        mips: &[(u32, u32, bool, u32, Vec<u8>)],
    ) -> Vec<u8> {
        let mut b = vec![];
        b.extend(b"TEXV0005\0TEXI0001\0");
        for v in [format, flags, tex_size.0, tex_size.1, img_size.0, img_size.1, 0] {
            b.extend(v.to_le_bytes());
        }
        if flags & FLAG_VOLUME != 0 {
            b.extend(1u32.to_le_bytes());
        }
        b.extend(container);
        b.push(0);
        b.extend(1u32.to_le_bytes()); // image_count
        if container == b"TEXB0003" || container == b"TEXB0004" {
            b.extend(fif.to_le_bytes());
        }
        if container == b"TEXB0004" {
            b.extend(u32::from(ext_mips).to_le_bytes());
        }
        b.extend((mips.len() as u32).to_le_bytes());
        for (w, h, lz4, raw_size, data) in mips {
            if container == b"TEXB0004" && ext_mips {
                b.extend([0u32, 0].iter().flat_map(|v| v.to_le_bytes()));
                b.extend(b"{}\0");
                b.extend(0u32.to_le_bytes());
            }
            b.extend([*w, *h].iter().flat_map(|v| v.to_le_bytes()));
            if flags & FLAG_VOLUME != 0 {
                b.extend(1u32.to_le_bytes());
            }
            if container != b"TEXB0001" {
                b.extend(u32::from(*lz4).to_le_bytes());
                b.extend(raw_size.to_le_bytes());
            }
            b.extend((data.len() as u32).to_le_bytes());
            b.extend(data);
        }
        b
    }

    fn parse_with_skip(buf: &[u8], skip: bool) -> io::Result<Tex> {
        let mut images = vec![];
        let mut t = parse_each_with_skip(buf, skip, |_, mips| {
            images.push(mips);
            Ok(())
        })?;
        t.images = images;
        Ok(t)
    }

    #[test]
    fn texture_resolution_parses_we_values_and_decides_auto_threshold() {
        use serde_json::json;
        for (v, want) in [
            (json!("full"), TextureResolution::Full),
            (json!("half"), TextureResolution::Half),
            (json!("auto"), TextureResolution::Auto),
            (json!("nope"), TextureResolution::Full),
            (json!(2), TextureResolution::Full),
        ] {
            assert_eq!(TextureResolution::parse(Some(&v)), want, "{v}");
        }
        assert_eq!(TextureResolution::parse(None), TextureResolution::Full);
        assert!(!TextureResolution::Full.should_halve([7680.0, 4320.0], [1280.0, 720.0]));
        assert!(!TextureResolution::Full.should_halve_for([7680.0, 4320.0], [1280.0, 720.0], true));
        assert!(TextureResolution::Half.should_halve([1920.0, 1080.0], [3840.0, 2160.0]));
        assert!(TextureResolution::Half.should_halve_for([1920.0, 1080.0], [3840.0, 2160.0], true));
        // Orthographic auto: scene_area > out_area * 3.9
        assert!(TextureResolution::Auto.should_halve([3840.0, 2160.0], [1920.0, 1080.0]));
        assert!(TextureResolution::Auto.should_halve([7680.0, 4320.0], [1920.0, 1080.0]));
        assert!(!TextureResolution::Auto.should_halve([2560.0, 1440.0], [1920.0, 1080.0]));
        assert!(!TextureResolution::Auto.should_halve([1920.0, 1080.0], [1920.0, 1080.0]));
        assert!(!TextureResolution::Auto.should_halve([3840.0, 2160.0], [3840.0, 2160.0]));
        assert!(!TextureResolution::Auto.should_halve([1920.0, 1080.0], [1280.0, 720.0]));
        assert!(TextureResolution::Auto.should_halve([1920.0, 1080.0], [640.0, 360.0]));
        assert!(!TextureResolution::Auto.should_halve([3900.0, 1000.0], [1000.0, 1000.0]));
        assert!(TextureResolution::Auto.should_halve([3901.0, 1000.0], [1000.0, 1000.0]));
        // Perspective auto: out_area < 1_969_920.0 (1920 * 1080 * 0.95), ignoring scene_size
        assert!(!TextureResolution::Auto.should_halve_for([7680.0, 4320.0], [1920.0, 1080.0], true));
        assert!(!TextureResolution::Auto.should_halve_for([1920.0, 1080.0], [1920.0, 1026.0], true));
        assert!(TextureResolution::Auto.should_halve_for([1920.0, 1080.0], [1920.0, 1025.0], true));
        assert!(TextureResolution::Auto.should_halve_for([1920.0, 1080.0], [1600.0, 900.0], true));
        assert!(TextureResolution::Auto.should_halve_for([0.0, 0.0], [1366.0, 768.0], true));
        assert!(TextureResolution::Auto.should_halve_for([1920.0, 1080.0], [1280.0, 720.0], true));
        assert!(!TextureResolution::Auto.should_halve_for([1920.0, 1080.0], [2560.0, 1440.0], true));
        assert!(!TextureResolution::Auto.should_halve_for([1920.0, 1080.0], [3840.0, 2160.0], true));
        assert!(TextureResolution::Auto.should_halve_for([f32::NAN, 0.0], [1280.0, 720.0], true));
        assert!(!TextureResolution::Auto.should_halve_for([f32::INFINITY, -1.0], [1920.0, 1080.0], true));
        // Invalid or non-finite dimensions never halve
        for bad in [
            [0.0, 1080.0],
            [1920.0, 0.0],
            [-1280.0, 720.0],
            [1280.0, -720.0],
            [f32::NAN, 720.0],
            [1280.0, f32::NAN],
            [f32::INFINITY, 720.0],
            [1280.0, f32::NEG_INFINITY],
            [f32::MAX, f32::MAX],
        ] {
            assert!(!TextureResolution::Auto.should_halve_for([3840.0, 2160.0], bad, false), "ortho out {bad:?}");
            assert!(!TextureResolution::Auto.should_halve_for([3840.0, 2160.0], bad, true), "persp out {bad:?}");
            assert!(!TextureResolution::Auto.should_halve_for(bad, [1280.0, 720.0], false), "ortho scene {bad:?}");
        }
    }

    #[test]
    fn skips_top_mip_without_decompressing_uncompressed_lz4_mip0() {
        let mip1_raw = vec![0x5Au8; 4 * 4 * 4];
        let b = build_tex(
            b"TEXB0003",
            0,
            FLAG_CLAMP,
            (8, 8),
            (6, 6),
            -1,
            false,
            &[
                // Invalid LZ4 bytes in mip 0 prove skip mode never decompresses mip 0.
                (8, 8, true, 8 * 8 * 4, vec![0xFF, 0xFF, 0xFF]),
                (4, 4, false, 0, mip1_raw.clone()),
            ],
        );
        let t = parse_with_skip(&b, true).unwrap();
        assert_eq!(t.skipped_mips, 1);
        assert_eq!((t.base_width, t.base_height), (8, 8));
        assert_eq!(t.images[0].len(), 1);
        assert_eq!((t.images[0][0].width, t.images[0][0].height), (4, 4));
        assert_eq!(t.images[0][0].data, mip1_raw);
        assert!(parse_with_skip(&b, false).is_err());
    }

    #[test]
    fn skips_top_mip_for_bc_formats_only_when_block_aligned() {
        // DXT5 16x16 -> 8x8 -> 4x4 skips mip 0 cleanly.
        let dxt5_aligned = build_tex(
            b"TEXB0003",
            4,
            FLAG_CLAMP,
            (16, 16),
            (16, 16),
            -1,
            false,
            &[
                (16, 16, false, 0, vec![1; 4 * 4 * 16]),
                (8, 8, false, 0, vec![2; 2 * 2 * 16]),
                (4, 4, false, 0, vec![3; 16]),
            ],
        );
        let t = parse_with_skip(&dxt5_aligned, true).unwrap();
        assert_eq!(t.skipped_mips, 1);
        assert_eq!((t.base_width, t.base_height), (16, 16));
        assert_eq!(t.images[0].len(), 2);
        assert_eq!((t.images[0][0].width, t.images[0][0].height), (8, 8));
        assert_eq!(t.images[0][0].data[0], 2);

        // Full keeps mip 0 byte-identical.
        let full = parse_with_skip(&dxt5_aligned, false).unwrap();
        assert_eq!(full.skipped_mips, 0);
        assert_eq!(full.images[0].len(), 3);
        assert_eq!(full.images[0][0].data[0], 1);

        // DXT1 8x8 -> 4x4 skips mip 0.
        let dxt1 = build_tex(
            b"TEXB0003",
            7,
            0,
            (8, 8),
            (8, 8),
            -1,
            false,
            &[(8, 8, false, 0, vec![4; 2 * 2 * 8]), (4, 4, false, 0, vec![5; 8])],
        );
        let t1 = parse_with_skip(&dxt1, true).unwrap();
        assert_eq!(t1.skipped_mips, 1);
        assert_eq!((t1.images[0][0].width, t1.images[0][0].height), (4, 4));

        // DXT3 12x12 -> 6x6 and DXT5 4x4 -> 2x2 are not 4x4 block-aligned / below floor.
        for (fmt, w0, h0, w1, h1) in [(6, 12, 12, 6, 6), (4, 4, 4, 2, 2), (4, 1000, 500, 500, 250)] {
            let b = build_tex(
                b"TEXB0003",
                fmt,
                FLAG_CLAMP,
                (w0, h0),
                (w0, h0),
                -1,
                false,
                &[
                    (w0, h0, false, 0, vec![0; (w0.div_ceil(4) * h0.div_ceil(4) * 16) as usize]),
                    (w1, h1, false, 0, vec![9; (w1.div_ceil(4) * h1.div_ceil(4) * 16) as usize]),
                ],
            );
            let t = parse_with_skip(&b, true).unwrap();
            assert_eq!(t.skipped_mips, 0, "fmt={fmt} {w0}x{h0}->{w1}x{h1}");
            assert_eq!(t.images[0].len(), 2);
            assert_eq!((t.images[0][0].width, t.images[0][0].height), (w0, h0));
        }
    }

    #[test]
    fn skips_embedded_fif_multi_mip_and_keeps_single_mip() {
        let fif = build_tex(
            b"TEXB0004",
            0,
            FLAG_CLAMP,
            (16, 16),
            (16, 16),
            13,
            true,
            &[(16, 16, false, 0, vec![1, 2, 3, 4]), (8, 8, false, 0, vec![5, 6, 7])],
        );
        let t = parse_with_skip(&fif, true).unwrap();
        assert_eq!(t.skipped_mips, 1);
        assert_eq!((t.base_width, t.base_height), (16, 16));
        assert_eq!(t.images[0].len(), 1);
        assert_eq!(t.images[0][0].data, vec![5, 6, 7]);

        let single = build_tex(b"TEXB0003", 0, FLAG_CLAMP, (16, 16), (16, 16), -1, false, &[(16, 16, false, 0, vec![7; 16 * 16 * 4])]);
        let ts = parse_with_skip(&single, true).unwrap();
        assert_eq!(ts.skipped_mips, 0);
        assert_eq!(ts.images[0].len(), 1);
    }

    #[test]
    fn preserves_atlas_lut_pixel_art_pbr_mask_and_video_flags() {
        for flags in [FLAG_NO_INTERP, FLAG_GIF, FLAG_VOLUME, FLAG_VIDEO, 0x80_0000] {
            let mut b = build_tex(
                b"TEXB0003",
                0,
                flags,
                (16, 16),
                (16, 16),
                -1,
                false,
                &[(16, 16, false, 0, vec![1; 16 * 16 * 4]), (8, 8, false, 0, vec![2; 8 * 8 * 4])],
            );
            if flags & FLAG_GIF != 0 {
                b.extend(b"TEXS0002\0");
                b.extend(1u32.to_le_bytes()); // frame count
                b.extend(0u32.to_le_bytes()); // image
                for v in [0.1f32, 0.0, 0.0, 8.0, 0.0, 0.0, 8.0] {
                    b.extend(v.to_le_bytes());
                }
            }
            let t = parse_with_skip(&b, true).unwrap();
            assert_eq!(t.skipped_mips, 0, "flags=0x{flags:x}");
            assert_eq!(t.images[0].len(), 2, "flags=0x{flags:x}");
            assert_eq!((t.images[0][0].width, t.images[0][0].height), (16, 16), "flags=0x{flags:x}");
        }
    }

    #[test]
    fn rejects_corrupt_or_degenerate_mip1_safely() {
        // Too-short mip 1 falls back to mip 0 instead of silently skipping it.
        let short = build_tex(
            b"TEXB0003",
            0,
            FLAG_CLAMP,
            (8, 8),
            (8, 8),
            -1,
            false,
            &[(8, 8, false, 0, vec![1; 8 * 8 * 4]), (4, 4, false, 0, vec![2; 10])],
        );
        let t = parse_with_skip(&short, true).unwrap();
        assert_eq!(t.skipped_mips, 0);
        assert_eq!(t.images[0].len(), 2);

        // Repeated dimensions keep mip 0.
        let same = build_tex(
            b"TEXB0003",
            0,
            FLAG_CLAMP,
            (8, 8),
            (8, 8),
            -1,
            false,
            &[(8, 8, false, 0, vec![1; 8 * 8 * 4]), (8, 8, false, 0, vec![2; 8 * 8 * 4])],
        );
        let ts = parse_with_skip(&same, true).unwrap();
        assert_eq!(ts.skipped_mips, 0);
        assert_eq!(ts.images[0].len(), 2);

        // ver == 4 metadata fallback works cleanly when mip 1 is too small.
        let v4_fallback = build_tex(
            b"TEXB0004",
            4,
            FLAG_CLAMP,
            (4, 4),
            (4, 4),
            -1,
            true,
            &[(4, 4, false, 0, vec![1; 16]), (2, 2, false, 0, vec![2; 16])],
        );
        let tv4 = parse_with_skip(&v4_fallback, true).unwrap();
        assert_eq!(tv4.skipped_mips, 0);
        assert_eq!(tv4.images[0].len(), 2);
        assert_eq!(tv4.images[0][0].data[0], 1);
        assert_eq!(tv4.images[0][1].data[0], 2);

        // Overflowing mip length is rejected cleanly.
        let mut bad_len = header(b"TEXB0002", 0);
        bad_len.extend(1u32.to_le_bytes());
        bad_len.extend(2u32.to_le_bytes());
        bad_len.extend([8u32, 8, 0, 0, u32::MAX].iter().flat_map(|v| v.to_le_bytes()));
        assert!(parse_with_skip(&bad_len, true).is_err());

        // Truncated mip 1 header is rejected cleanly.
        let mut trunc = build_tex(b"TEXB0003", 0, FLAG_CLAMP, (8, 8), (8, 8), -1, false, &[(8, 8, false, 0, vec![1; 8 * 8 * 4])]);
        let mip_count_off = 18 + 7 * 4 + 9 + 4 + 4;
        trunc[mip_count_off..mip_count_off + 4].copy_from_slice(&2u32.to_le_bytes());
        assert!(parse_with_skip(&trunc, true).is_err());

        // Non-standard halved mip chain (8x8 -> 7x7 -> 2x2) keeps mip 0 instead of reading past staging data.
        let non_half = build_tex(
            b"TEXB0002",
            0,
            FLAG_CLAMP,
            (8, 8),
            (8, 8),
            -1,
            false,
            &[
                (8, 8, false, 0, vec![1; 8 * 8 * 4]),
                (7, 7, false, 0, vec![2; 7 * 7 * 4]),
                (2, 2, false, 0, vec![3; 2 * 2 * 4]),
            ],
        );
        let t_nh = parse_with_skip(&non_half, true).unwrap();
        assert_eq!(t_nh.skipped_mips, 0);
        assert_eq!(t_nh.images[0].len(), 3);

        // Bad later mip (16x16 -> 8x8 -> 3x3) also falls back to keeping mip 0.
        let bad_tail = build_tex(
            b"TEXB0002",
            0,
            FLAG_CLAMP,
            (16, 16),
            (16, 16),
            -1,
            false,
            &[
                (16, 16, false, 0, vec![1; 16 * 16 * 4]),
                (8, 8, false, 0, vec![2; 8 * 8 * 4]),
                (3, 3, false, 0, vec![3; 3 * 3 * 4]),
            ],
        );
        let t_bt = parse_with_skip(&bad_tail, true).unwrap();
        assert_eq!(t_bt.skipped_mips, 0);
        assert_eq!(t_bt.images[0].len(), 3);
    }
}

#[cfg(test)]
mod lut_tests {
    #[test]
    fn wallpaper_engine_luts_are_a_png_strip_of_32_blue_slices() {
        let Some(p) = crate::ctl::assets().map(|a| a.join("materials/lut/neutral.tex")).filter(|p| p.is_file()) else { return };
        let t = super::parse(&std::fs::read(p).unwrap()).unwrap();
        assert_eq!(t.fif, 13);
        let img = image::load_from_memory(&t.images[0][0].data).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (32, 1024));
        assert_eq!(img.get_pixel(31, 0).0, [255, 0, 0]);
        assert_eq!(img.get_pixel(0, 31).0, [0, 255, 0]);
        assert_eq!(img.get_pixel(0, 31 * 32).0, [0, 0, 255]);
    }
}
