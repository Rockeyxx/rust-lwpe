//! `scene.pkg` reader (see docs/formats/pkg.md). Reads the file index up front and
//! file bodies on demand, so a 364 MB package costs only its index in RAM.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub struct Entry {
    pub name: String,
    pub offset: u64,
    pub len: u32,
}

pub struct Pkg {
    path: PathBuf,
    pub version: String,
    pub entries: Vec<Entry>,
    data_start: u64,
}

fn u32le(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn sized_string(r: &mut impl Read, max: u32) -> io::Result<String> {
    let n = u32le(r)?;
    if n > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("string length {n} too large")));
    }
    let mut b = vec![0; n as usize];
    r.read_exact(&mut b)?;
    String::from_utf8(b).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

impl Pkg {
    pub fn open(path: &Path) -> io::Result<Pkg> {
        let mut f = io::BufReader::new(File::open(path)?);
        let version = sized_string(&mut f, 64)?;
        if !version.starts_with("PKGV") {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("not a PKGV package: {version:?}")));
        }
        let count = u32le(&mut f)?;
        if count > 1_000_000 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "implausible file count"));
        }
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let name = sized_string(&mut f, 4096)?;
            let offset = u32le(&mut f)? as u64;
            let len = u32le(&mut f)?;
            entries.push(Entry { name, offset, len });
        }
        let data_start = f.stream_position()?;
        let file_len = f.get_ref().metadata()?.len();
        for e in &entries {
            if data_start + e.offset + e.len as u64 > file_len {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} runs past end of package", e.name)));
            }
        }
        Ok(Pkg { path: path.to_owned(), version, entries, data_start })
    }

    pub fn locate(&self, name: &str) -> Option<(PathBuf, u64)> {
        self.entries.iter().find(|e| e.name == name).map(|e| (self.path.clone(), self.data_start + e.offset))
    }

    pub fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let e = self
            .entries
            .iter()
            .find(|e| e.name == name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{name} not in package")))?;
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(self.data_start + e.offset))?;
        let mut b = vec![0; e.len as usize];
        f.read_exact(&mut b)?;
        Ok(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = vec![];
        let s = |o: &mut Vec<u8>, t: &str| {
            o.extend((t.len() as u32).to_le_bytes());
            o.extend(t.as_bytes());
        };
        s(&mut out, "PKGV0022");
        out.extend((files.len() as u32).to_le_bytes());
        let mut off = 0u32;
        for (n, d) in files {
            s(&mut out, n);
            out.extend(off.to_le_bytes());
            out.extend((d.len() as u32).to_le_bytes());
            off += d.len() as u32;
        }
        for (_, d) in files {
            out.extend(*d);
        }
        out
    }

    #[test]
    fn reads_index_and_bodies() {
        let dir = std::env::temp_dir().join(format!("lwpe-pkg-{}", std::process::id()));
        std::fs::write(&dir, build(&[("scene.json", b"{}"), ("a/b.tex", b"xyz")])).unwrap();
        let p = Pkg::open(&dir).unwrap();
        assert_eq!(p.version, "PKGV0022");
        assert_eq!(p.read("a/b.tex").unwrap(), b"xyz");
        assert_eq!(p.read("scene.json").unwrap(), b"{}");
        assert!(p.read("missing").is_err());
        let (path, at) = p.locate("a/b.tex").unwrap();
        assert_eq!(&std::fs::read(&path).unwrap()[at as usize..at as usize + 3], b"xyz");
        assert!(p.locate("missing").is_none());
        std::fs::remove_file(dir).unwrap();
    }

    #[test]
    fn rejects_truncated() {
        let mut b = build(&[("x", b"12345")]);
        b.truncate(b.len() - 2);
        let dir = std::env::temp_dir().join(format!("lwpe-pkg-t-{}", std::process::id()));
        std::fs::write(&dir, b).unwrap();
        assert!(Pkg::open(&dir).is_err());
        std::fs::remove_file(dir).unwrap();
    }
}
