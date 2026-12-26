//! Pictures a sender hands over as pixels (the `image-data` hint, `iiibiiay`)
//! are written out as PNG files, named by their content, so the drawer can
//! show them and the history can point at them. The same picture sent twice
//! (an app's avatar) is one file.

use anyhow::{Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
/// Saved PNGs are downscaled to fit within this side length.
pub const MAX_SAVED_SIDE: i32 = 256;
/// How long an in-memory cache entry skips disk stat/touch calls.
pub const TOUCH_EVERY: Duration = Duration::from_secs(86_400);
/// Maximum number of hashes kept in the daemon's in-memory image cache.
pub const CACHE_LIMIT: usize = 512;
/// Maximum total raw pixel bytes allowed in pending image-write jobs.
pub const MAX_IMAGE_QUEUE_BYTES: usize = 64 * 1024 * 1024;

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

impl Pixels {
    /// Checks the fields against each other and the data, as a sender can
    /// send anything.
    pub fn check(&self) -> Result<()> {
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
        if self.rowstride < 0 || (self.rowstride as usize) < row {
            return Err(anyhow!("rowstride {} under {row}", self.rowstride));
        }
        // The last row need not be padded to the stride.
        let need = self.rowstride as usize * (self.height as usize - 1) + row;
        if self.data.len() < need {
            return Err(anyhow!("{} bytes, {need} needed", self.data.len()));
        }
        Ok(())
    }

    /// Streaming FNV-1a over each unpadded row slice plus `(width, height,
    /// alpha)` with zero intermediate allocations. Call after [`Self::check`].
    pub fn content_hash(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
            }
        };
        let row = self.width as usize * self.channels as usize;
        for y in 0..self.height as usize {
            let start = y * self.rowstride as usize;
            feed(&self.data[start..start + row]);
        }
        feed(&self.width.to_le_bytes());
        feed(&self.height.to_le_bytes());
        feed(&[u8::from(self.alpha)]);
        h
    }

    /// Validates the pixel layout and returns its content hash.
    pub fn validated_hash(&self) -> Result<u64> {
        self.check()?;
        Ok(self.content_hash())
    }
}

/// Result of looking up a content hash in [`ImageCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheState {
    /// Confirmed present on disk and touched recently enough to skip I/O.
    Fresh,
    /// Seen before, but its mtime should be refreshed for pruning.
    NeedsTouch,
    /// Not currently known to be on disk.
    Miss,
}

/// Result of reserving a pending write slot in [`ImageCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserve {
    /// Freshly confirmed on disk or already queued/in-flight.
    Skip,
    /// Slot reserved; caller must release it via [`ImageCache::finish`].
    Enqueue,
    /// Pending byte cap would be exceeded; job was not reserved.
    Full,
}

/// Bounded in-memory index of cached avatar hashes, pending writes, and when
/// each file's mtime was last confirmed or refreshed.
pub struct ImageCache {
    known: HashMap<u64, Instant>,
    in_flight: HashSet<u64>,
    queued_bytes: usize,
    touch_every: Duration,
    limit: usize,
    max_queue_bytes: usize,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new(CACHE_LIMIT, TOUCH_EVERY)
    }
}

impl ImageCache {
    pub fn new(limit: usize, touch_every: Duration) -> Self {
        Self::with_queue_cap(limit, touch_every, MAX_IMAGE_QUEUE_BYTES)
    }

    pub fn with_queue_cap(limit: usize, touch_every: Duration, max_queue_bytes: usize) -> Self {
        Self {
            known: HashMap::new(),
            in_flight: HashSet::new(),
            queued_bytes: 0,
            touch_every,
            limit: limit.max(1),
            max_queue_bytes,
        }
    }

    pub fn lookup(&self, hash: u64, now: Instant) -> CacheState {
        match self.known.get(&hash) {
            Some(&last) if now.saturating_duration_since(last) < self.touch_every => {
                CacheState::Fresh
            }
            Some(_) => CacheState::NeedsTouch,
            None => CacheState::Miss,
        }
    }

    /// Atomically checks freshness and in-flight deduplication, then reserves
    /// `bytes` against the pending queue budget.
    pub fn try_reserve(&mut self, hash: u64, bytes: usize, now: Instant) -> Reserve {
        if self.lookup(hash, now) == CacheState::Fresh || self.in_flight.contains(&hash) {
            return Reserve::Skip;
        }
        match self.queued_bytes.checked_add(bytes) {
            Some(total) if total <= self.max_queue_bytes => {
                self.in_flight.insert(hash);
                self.queued_bytes = total;
                Reserve::Enqueue
            }
            _ => Reserve::Full,
        }
    }

    /// Releases an in-flight reservation, recording `hash` as fresh only when
    /// `ok` is true.
    pub fn finish(&mut self, hash: u64, bytes: usize, ok: bool, now: Instant) {
        self.in_flight.remove(&hash);
        self.queued_bytes = self.queued_bytes.saturating_sub(bytes);
        if ok {
            self.record(hash, now);
        }
    }

    pub fn record(&mut self, hash: u64, now: Instant) {
        if self.known.len() >= self.limit
            && !self.known.contains_key(&hash)
            && let Some((&oldest, _)) = self.known.iter().min_by_key(|(_, t)| **t)
        {
            self.known.remove(&oldest);
        }
        self.known.insert(hash, now);
    }

    /// Drops confirmed hash timestamps (for example after pruning deleted
    /// files on disk) without disturbing in-flight reservations.
    pub fn clear_known(&mut self) {
        self.known.clear();
    }

    pub fn len(&self) -> usize {
        self.known.len()
    }

    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }
}

/// Deterministic PNG path for `hash` inside `dir`.
pub fn image_path(dir: &Path, hash: u64) -> PathBuf {
    dir.join(format!("{hash:016x}.png"))
}

/// Renews a cached picture's modification time so pruning keeps it.
pub fn touch(path: &Path) -> std::io::Result<()> {
    std::fs::File::options()
        .append(true)
        .open(path)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()))
}

/// Box-averages `px` down to fit within `max_side x max_side` while keeping
/// aspect ratio. Call after [`Pixels::check`].
pub fn downscale(px: &Pixels, max_side: i32) -> (u32, u32, Vec<u8>) {
    let w = px.width as usize;
    let h = px.height as usize;
    let max = max_side.max(1) as usize;
    let (tw, th) = if w >= h {
        (max, (h * max + w / 2) / w)
    } else {
        ((w * max + h / 2) / h, max)
    };
    let tw = tw.clamp(1, max);
    let th = th.clamp(1, max);
    let ch = px.channels as usize;
    let stride = px.rowstride as usize;
    let mut out = vec![0u8; tw * th * ch];
    for dy in 0..th {
        let y0 = (dy * h) / th;
        let y1 = (((dy + 1) * h) / th).max(y0 + 1).min(h);
        for dx in 0..tw {
            let x0 = (dx * w) / tw;
            let x1 = (((dx + 1) * w) / tw).max(x0 + 1).min(w);
            let mut sums = [0u64; 4];
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = sy * stride;
                for sx in x0..x1 {
                    let i = row + sx * ch;
                    for (sum, &b) in sums[..ch].iter_mut().zip(&px.data[i..i + ch]) {
                        *sum += b as u64;
                    }
                    count += 1;
                }
            }
            let dst = (dy * tw + dx) * ch;
            let half = count / 2;
            for (d, &sum) in out[dst..dst + ch].iter_mut().zip(&sums[..ch]) {
                *d = ((sum + half) / count) as u8;
            }
        }
    }
    (tw as u32, th as u32, out)
}

/// Writes `px` to `path` (atomically via a unique temp file) if `path` does
/// not already exist; otherwise renews its mtime. Returns `Ok(true)` when a
/// new file was written, or `Ok(false)` when an existing file was reused.
pub fn write_if_missing(dir: &Path, path: &Path, px: &Pixels) -> Result<bool> {
    if path.exists() {
        let _ = touch(path);
        return Ok(false);
    }
    px.check()?;
    crate::paths::private_dir(dir)?;
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let f = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        let (out_w, out_h, scaled) = if px.width > MAX_SAVED_SIDE || px.height > MAX_SAVED_SIDE {
            let (tw, th, buf) = downscale(px, MAX_SAVED_SIDE);
            (tw, th, Some(buf))
        } else {
            (px.width as u32, px.height as u32, None)
        };
        let mut enc = png::Encoder::new(f, out_w, out_h);
        enc.set_color(if px.alpha {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut w = enc.write_header()?;
        if let Some(buf) = scaled {
            w.write_image_data(&buf)?;
        } else {
            let row = px.width as usize * px.channels as usize;
            if px.rowstride as usize == row {
                let need = row * px.height as usize;
                w.write_image_data(&px.data[..need])?;
            } else {
                let mut sw = w.stream_writer()?;
                for y in 0..px.height as usize {
                    let start = y * px.rowstride as usize;
                    sw.write_all(&px.data[start..start + row])?;
                }
                sw.finish()?;
            }
        }
        w.finish()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(true)
}

/// Writes the picture to `dir` as PNG and returns its path. A picture
/// already there is reused, and its time is renewed so pruning keeps it.
pub fn save(dir: &Path, px: &Pixels) -> Result<PathBuf> {
    let hash = px.validated_hash()?;
    let path = image_path(dir, hash);
    write_if_missing(dir, &path, px)?;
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
        const IEND: &[u8] = b"\x00\x00\x00\x00IEND\xae\x42\x60\x82";
        assert!(bytes.ends_with(IEND), "PNG must end with IEND chunk");
        let dec = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut r = dec.read_info().unwrap();
        assert_eq!((r.info().width, r.info().height), (2, 2));
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!(
            &buf[..info.buffer_size()],
            &[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]
        );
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
                rowstride: -4,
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

    /// Reference byte-slice FNV-1a over a flattened `packed + width + height + alpha` buffer.
    fn legacy_fnv(px: &Pixels) -> u64 {
        let row = px.width as usize * px.channels as usize;
        let mut key = Vec::new();
        for y in 0..px.height as usize {
            let start = y * px.rowstride as usize;
            key.extend_from_slice(&px.data[start..start + row]);
        }
        key.extend_from_slice(&px.width.to_le_bytes());
        key.extend_from_slice(&px.height.to_le_bytes());
        key.push(u8::from(px.alpha));
        key.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3)
        })
    }

    #[test]
    fn streaming_hash_matches_packed_key_and_separates_shapes() {
        // Padded RGB rows where the last row is unpadded.
        let padded = Pixels {
            width: 2,
            height: 2,
            rowstride: 8,
            alpha: false,
            bits: 8,
            channels: 3,
            data: vec![255, 0, 0, 0, 255, 0, 99, 77, 0, 0, 255, 10, 20, 30],
        };
        assert_eq!(padded.validated_hash().unwrap(), legacy_fnv(&padded));

        // Changing padding bytes must not alter the hash.
        let mut other_pad = padded.clone();
        other_pad.data[6] = 1;
        other_pad.data[7] = 2;
        assert_eq!(padded.content_hash(), other_pad.validated_hash().unwrap());

        // Same packed byte count (48 bytes) and width (4), different height and alpha.
        let rgb = Pixels {
            width: 4,
            height: 4,
            rowstride: 12,
            alpha: false,
            bits: 8,
            channels: 3,
            data: vec![42; 48],
        };
        let rgba = Pixels {
            width: 4,
            height: 3,
            rowstride: 16,
            alpha: true,
            bits: 8,
            channels: 4,
            data: vec![42; 48],
        };
        assert_eq!(rgb.validated_hash().unwrap(), legacy_fnv(&rgb));
        assert_eq!(rgba.validated_hash().unwrap(), legacy_fnv(&rgba));
        assert_ne!(rgb.content_hash(), rgba.content_hash());
    }

    #[test]
    fn downscales_oversized_images_preserving_aspect() {
        let px = Pixels {
            width: 512,
            height: 256,
            rowstride: 512 * 4,
            alpha: true,
            bits: 8,
            channels: 4,
            data: [10u8, 20, 30, 255].repeat(512 * 256),
        };
        let (tw, th, scaled) = downscale(&px, MAX_SAVED_SIDE);
        assert_eq!((tw, th), (256, 128));
        assert_eq!(scaled.len(), 256 * 128 * 4);
        assert_eq!(&scaled[..4], &[10, 20, 30, 255]);

        let d = dir("scale");
        let p = save(&d, &px).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        let r = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        assert_eq!((r.info().width, r.info().height), (256, 128));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn image_cache_respects_ttl_and_limit() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(60);
        let mut cache = ImageCache::new(2, ttl);

        assert_eq!(cache.lookup(1, t0), CacheState::Miss);
        cache.record(1, t0);
        assert_eq!(cache.lookup(1, t0), CacheState::Fresh);
        assert_eq!(
            cache.lookup(1, t0 + Duration::from_secs(59)),
            CacheState::Fresh
        );
        assert_eq!(cache.lookup(1, t0 + ttl), CacheState::NeedsTouch);

        cache.record(2, t0 + Duration::from_secs(10));
        cache.record(3, t0 + Duration::from_secs(20));
        assert_eq!(cache.len(), 2);
        assert_eq!(
            cache.lookup(1, t0 + Duration::from_secs(20)),
            CacheState::Miss
        );
        assert_eq!(
            cache.lookup(2, t0 + Duration::from_secs(20)),
            CacheState::Fresh
        );
        assert_eq!(
            cache.lookup(3, t0 + Duration::from_secs(20)),
            CacheState::Fresh
        );
    }

    #[test]
    fn image_cache_dedups_in_flight_and_caps_queued_bytes() {
        let t0 = Instant::now();
        let mut cache = ImageCache::with_queue_cap(8, Duration::from_secs(60), 100);

        // Single job at the exact cap fits.
        assert_eq!(cache.try_reserve(10, 100, t0), Reserve::Enqueue);
        assert_eq!(cache.queued_bytes(), 100);
        assert_eq!(cache.in_flight_len(), 1);

        // Duplicate hash skips without adding bytes.
        assert_eq!(cache.try_reserve(10, 100, t0), Reserve::Skip);
        assert_eq!(cache.queued_bytes(), 100);
        assert_eq!(cache.in_flight_len(), 1);

        // Distinct hash past byte cap is rejected without polluting state.
        assert_eq!(cache.try_reserve(20, 1, t0), Reserve::Full);
        assert_eq!(cache.queued_bytes(), 100);
        assert_eq!(cache.in_flight_len(), 1);
        assert_eq!(cache.lookup(20, t0), CacheState::Miss);

        // Failure releases reservation without marking hash fresh.
        cache.finish(10, 100, false, t0);
        assert_eq!(cache.queued_bytes(), 0);
        assert_eq!(cache.in_flight_len(), 0);
        assert_eq!(cache.lookup(10, t0), CacheState::Miss);

        // Retry succeeds and marks hash fresh.
        assert_eq!(cache.try_reserve(10, 60, t0), Reserve::Enqueue);
        assert_eq!(cache.try_reserve(20, 40, t0), Reserve::Enqueue);
        cache.finish(10, 60, true, t0);
        assert_eq!(cache.queued_bytes(), 40);
        assert_eq!(cache.in_flight_len(), 1);
        assert_eq!(cache.lookup(10, t0), CacheState::Fresh);
        assert_eq!(cache.try_reserve(10, 60, t0), Reserve::Skip);

        // clear_known drops confirmed hashes while keeping in-flight accounting.
        cache.clear_known();
        assert_eq!(cache.lookup(10, t0), CacheState::Miss);
        assert_eq!(cache.queued_bytes(), 40);
        assert_eq!(cache.in_flight_len(), 1);
        cache.finish(20, 40, true, t0);
        assert_eq!(cache.queued_bytes(), 0);
        assert_eq!(cache.in_flight_len(), 0);
    }
}
