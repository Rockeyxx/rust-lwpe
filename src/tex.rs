//! `.tex` texture reader (see docs/formats/tex.md).

use std::io::{self, Cursor, Read};

pub const FLAG_NO_INTERP: u32 = 1;
pub const FLAG_CLAMP: u32 = 2;
pub const FLAG_GIF: u32 = 4;
pub const FLAG_VIDEO: u32 = 32;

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
    r.u32()?; // unknown
    let container = r.magic()?;
    let image_count = r.u32()?;
    let mut fif = -1;
    let ver = match &container {
        b"TEXB0004" => {
            fif = r.u32()? as i32;
            let mp4 = r.u32()? == 1;
            if mp4 { 4 } else { 3 } // only MP4 payloads keep the v4 mip header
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
    let mut t = Tex { format, flags, tex_width, tex_height, width, height, fif, images: vec![], frames: vec![] };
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
            let (lz4, raw_size) = if ver >= 2 { (r.u32()? == 1, r.u32()?) } else { (false, 0) };
            let stored = r.u32()?;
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
    fn rejects_overrun() {
        let mut b = header(b"TEXB0002", 0);
        b.extend(1u32.to_le_bytes());
        b.extend(1u32.to_le_bytes());
        b.extend([1u32, 1, 0, 0, 999].iter().flat_map(|v| v.to_le_bytes()));
        assert!(parse(&b).is_err());
    }
}
