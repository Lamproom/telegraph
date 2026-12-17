//! Pictures a sender hands over as pixels (the `image-data` hint, `iiibiiay`)
//! are written out as PNG files, named by their content, so the drawer can
//! show them and the history can point at them. The same picture sent twice
//! (an app's avatar) is one file.

use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};

/// The `image-data` hint: width, height, rowstride, has alpha, bits per
/// sample, channels, data.
#[derive(Debug, Clone, PartialEq)]
pub struct Pixels {
    pub width: i32,
    pub height: i32,
    pub rowstride: i32,
    pub alpha: bool,
    pub bits: i32,
    pub channels: i32,
    pub data: Vec<u8>,
}

/// Larger pictures are refused: a popup shows them at 48 to 100 pixels.
pub const MAX_SIDE: i32 = 4096;

impl Pixels {
    /// Checks the fields against each other and the data, as a sender can
    /// send anything.
    fn check(&self) -> Result<()> {
        if self.bits != 8 {
            return Err(anyhow!("{} bits per sample", self.bits));
        }
        let want = if self.alpha { 4 } else { 3 };
        if self.channels != want {
            return Err(anyhow!(
                "{} channels with alpha {}",
                self.channels,
                self.alpha
            ));
        }
        if !(1..=MAX_SIDE).contains(&self.width) || !(1..=MAX_SIDE).contains(&self.height) {
            return Err(anyhow!("{}x{}", self.width, self.height));
        }
        let row = self.width as usize * self.channels as usize;
        if (self.rowstride as usize) < row {
            return Err(anyhow!("rowstride {} under {row}", self.rowstride));
        }
        // The last row need not be padded to the stride.
        let need = self.rowstride as usize * (self.height as usize - 1) + row;
        if self.data.len() < need {
            return Err(anyhow!("{} bytes, {need} needed", self.data.len()));
        }
        Ok(())
    }

    /// The rows without their padding.
    fn packed(&self) -> Vec<u8> {
        let row = self.width as usize * self.channels as usize;
        (0..self.height as usize)
            .flat_map(|y| {
                let start = y * self.rowstride as usize;
                self.data[start..start + row].iter().copied()
            })
            .collect()
    }
}

/// FNV-1a, for a file name that is the same for the same picture.
fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Writes the picture to `dir` as PNG and returns its path. A picture
/// already there is reused, and its time is renewed so pruning keeps it.
pub fn save(dir: &Path, px: &Pixels) -> Result<PathBuf> {
    px.check()?;
    let packed = px.packed();
    let mut key = packed.clone();
    key.extend_from_slice(&px.width.to_le_bytes());
    let path = dir.join(format!("{:016x}.png", fnv(&key)));
    if path.exists() {
        let _ = std::fs::File::options()
            .append(true)
            .open(&path)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        return Ok(path);
    }
    crate::paths::private_dir(dir)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let f = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        let mut enc = png::Encoder::new(f, px.width as u32, px.height as u32);
        enc.set_color(if px.alpha {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header()?;
        w.write_image_data(&packed)?;
        w.finish()?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Removes pictures nobody has sent for `keep_days`.
pub fn prune(dir: &Path, keep_days: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let keep = std::time::Duration::from_secs(keep_days as u64 * 86400);
    let mut removed = 0;
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > keep);
        if old && std::fs::remove_file(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("telegraph-img-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn writes_a_png_once() {
        let d = dir("once");
        // 2x2 RGB with a 2 byte pad on each row but the last.
        let px = Pixels {
            width: 2,
            height: 2,
            rowstride: 8,
            alpha: false,
            bits: 8,
            channels: 3,
            data: vec![255, 0, 0, 0, 255, 0, 9, 9, 0, 0, 255, 255, 255, 255],
        };
        let a = save(&d, &px).unwrap();
        let b = save(&d, &px).unwrap();
        assert_eq!(a, b);
        let bytes = std::fs::read(&a).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let dec = png::Decoder::new(std::io::Cursor::new(bytes));
        let r = dec.read_info().unwrap();
        assert_eq!((r.info().width, r.info().height), (2, 2));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_what_does_not_add_up() {
        let d = dir("bad");
        let ok = Pixels {
            width: 1,
            height: 1,
            rowstride: 4,
            alpha: true,
            bits: 8,
            channels: 4,
            data: vec![0; 4],
        };
        assert!(save(&d, &ok).is_ok());
        for bad in [
            Pixels {
                data: vec![0; 3],
                ..ok.clone()
            },
            Pixels {
                channels: 3,
                ..ok.clone()
            },
            Pixels {
                bits: 16,
                ..ok.clone()
            },
            Pixels {
                width: 0,
                ..ok.clone()
            },
            Pixels {
                rowstride: 2,
                ..ok.clone()
            },
            Pixels {
                width: MAX_SIDE + 1,
                ..ok.clone()
            },
        ] {
            assert!(save(&d, &bad).is_err(), "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
