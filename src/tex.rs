//! `.tex` texture reader (see docs/formats/tex.md).

use std::io::{self, Cursor, Read};

pub const FLAG_NO_INTERP: u32 = 1;
pub const FLAG_CLAMP: u32 = 2;
pub const FLAG_GIF: u32 = 4;
pub const FLAG_VIDEO: u32 = 32;
pub const FLAG_VOLUME: u32 = 64;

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

/// Like `parse`, but hands each image's mips to `on_image` as soon as it is decoded,
/// so only one image is in memory at a time. The returned `Tex` has no images.
pub fn parse_each(buf: &[u8], mut on_image: impl FnMut(&Tex, Vec<Mip>) -> io::Result<()>) -> io::Result<Tex> {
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
    let mut t = Tex { format, flags, tex_width, tex_height, width, height, fif, images: vec![], frames: vec![], video: None };
    for _ in 0..image_count {
        let mip_count = r.u32()?;
        if mip_count > 32 {
            return Err(bad(format!("implausible mip count {mip_count}")));
        }
        let mut mips = Vec::with_capacity(mip_count as usize);
        for _ in 0..mip_count {
            if ver == 4 {
                r.u32()?;
                r.u32()?;
                r.cstr()?;
                r.u32()?;
            }
            let (w, h) = (r.u32()?, r.u32()?);
            if flags & FLAG_VOLUME != 0 {
                r.u32()?;
            }
            let (lz4, raw_size) = if ver >= 2 { (r.u32()? == 1, r.u32()?) } else { (false, 0) };
            let stored = r.u32()?;
            if flags & FLAG_VIDEO != 0 {
                let at = r.0.position() as usize;
                if at + stored as usize > buf.len() {
                    return Err(bad(format!("video of {stored} bytes runs past the texture")));
                }
                r.0.set_position((at + stored as usize) as u64);
                t.video.get_or_insert((at, stored as usize));
                mips.push(Mip { width: w, height: h, data: vec![] });
                continue;
            }
            let bytes = r.bytes(stored)?;
            let data = if lz4 {
                if raw_size > 1 << 30 {
                    return Err(bad(format!("implausible mip size {raw_size}")));
                }
                lz4_flex::block::decompress(&bytes, raw_size as usize).map_err(|e| bad(format!("lz4: {e}")))?
            } else {
                bytes
            };
            mips.push(Mip { width: w, height: h, data });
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
