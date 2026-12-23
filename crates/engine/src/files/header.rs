//! Describing a photo without reading all of it. A folder that is browsed, or reviewed before an import, needs each
//! file's size, date, camera and lens; reading whole raws for that made the review of a network folder wait for
//! hundreds of gigabytes. What is learnt here has no content hash, so an import still reads the files it adds.

use super::fs::{fs_probe, modified_iso, read_prefix_at};
use super::probe::describe;
use super::{Arc, FileProbe, ProbeInfo};
use lightcraft_raw::sparse::{HeaderPlan, Ranges, header_plan};

/// Read first: a camera JPEG's segments and most raws' first directories.
const PREFIX: u64 = 256 * 1024;
/// The end of a JPEG, where its end-of-image marker shows that it is all there.
const JPEG_TAIL: u64 = 64 * 1024;
/// A camera's own JPEG inside a raw is left out past its first part when it is larger than this: a newer body stores
/// one of 3 to 11 MB, most of what the plan would load, and nothing here looks at it.
const CAMERA_JPEG: u64 = 1024 * 1024;
const CAMERA_JPEG_HEAD: u64 = 64 * 1024;
/// How often a plan may ask for more before the file is read whole.
const ROUNDS: usize = 16;
/// The most of a file that is worth reading in parts, in percent.
const SHARE: u64 = 50;
/// Larger files are read as before: the buffer has the file's length, though only the parts read take memory.
const MAX_BYTES: u64 = 1 << 30;

/// The filesystem's [`crate::media::MediaCache::header_probe`]: [`from_headers`], or the whole file where its headers
/// can't be told apart from its data, or don't describe it.
pub(super) fn fs_header_probe() -> FileProbe {
    Arc::new(|path: &str| match crate::read_turn::unhurried(|| from_headers(path)) {
        Some(info) => Ok(info),
        None => fs_probe(path),
    })
}

/// Describe `path` from its headers. `None`: read it whole, which also gives the reason for a file that can't be read.
pub(crate) fn from_headers(path: &str) -> Option<ProbeInfo> {
    let mut file = crate::read_file::open_regular(path).ok()?;
    let meta = file.metadata().ok()?;
    let total = meta.len();
    if total <= PREFIX * 2 || total > MAX_BYTES {
        return None;
    }
    let prefix = read_prefix_at(&mut file, path, PREFIX).ok()?;
    // (the metadata reader copies a raw's buffer)
    let _permit = crate::memory::work_gate().acquire(usize::try_from(total).ok()?);
    let mut parts = Parts { file, bytes: crate::read_file::zeroed(total).ok()?, loaded: Ranges::new() };
    parts.bytes.get_mut(..prefix.len())?.copy_from_slice(&prefix);
    parts.loaded.insert(0, prefix.len() as u64);
    if prefix.starts_with(&[0xff, 0xd8]) {
        parts.load_jpeg()?;
    } else {
        parts.load_raw()?;
    }
    let mut info = describe(path, &parts.bytes).ok()?;
    // (one shown from its embedded preview: whether that is so can depend on the data)
    if info.preview_only.is_some() {
        return None;
    }
    info.header_hash = Some(parts.hash()?);
    info.file_modified = modified_iso(&meta);
    if lightcraft_pipeline::profiling() {
        eprintln!("[profile] headers {path}: read {} of {total} bytes", parts.loaded.total());
    }
    Some(info)
}

/// A file of which only `loaded` is in `bytes`; the rest is zeros.
struct Parts {
    file: std::fs::File,
    bytes: Vec<u8>,
    loaded: Ranges,
}

impl Parts {
    fn load(&mut self, start: u64, end: u64) -> Option<()> {
        use std::io::{Read, Seek, SeekFrom};
        let wanted = self.loaded.gaps(start, end);
        if self.loaded.total().saturating_add(wanted.total()).saturating_mul(100) > (self.bytes.len() as u64).saturating_mul(SHARE) {
            return None;
        }
        for &(a, b) in wanted.spans() {
            let to = self.bytes.get_mut(usize::try_from(a).ok()?..usize::try_from(b).ok()?)?;
            self.file.seek(SeekFrom::Start(a)).ok()?;
            crate::read_turn::GivingWay::new(&mut self.file, crate::read_turn::turns()).read_exact(to).ok()?;
        }
        self.loaded.extend(wanted.spans().iter().copied());
        Some(())
    }

    fn load_raw(&mut self) -> Option<()> {
        // what the plan counts as loaded: that, and the camera JPEGs left out
        let mut known = self.loaded.clone();
        let mut left_out = Ranges::new();
        for _ in 0..ROUNDS {
            match header_plan(&self.bytes, &known) {
                HeaderPlan::Ready => return Some(()),
                HeaderPlan::Whole(_) => return None,
                HeaderPlan::Need(ranges) => {
                    // (by now the directories are loaded: the plan asks for them first, in small parts)
                    if left_out.is_empty() && ranges.total() > CAMERA_JPEG {
                        left_out = self.camera_jpegs();
                    }
                    for &(start, end) in ranges.minus(&left_out).spans() {
                        self.load(start, end)?;
                    }
                }
            }
            known = self.loaded.clone();
            known.extend(left_out.spans().iter().copied());
        }
        None
    }

    /// The large camera JPEGs a TIFF-based raw's directories name, each without its first part. (The ones stored as an
    /// image's strips are left out by the plan itself.)
    fn camera_jpegs(&mut self) -> Ranges {
        use craft_tiff::tags::{JPEG_INTERCHANGE_FORMAT, JPEG_INTERCHANGE_FORMAT_LENGTH};
        let named: Vec<(u64, u64)> = craft_tiff::Tiff::parse(&self.bytes)
            .iter()
            .flat_map(|tiff| tiff.all_ifds())
            .filter_map(|ifd| {
                let start = ifd.u64(JPEG_INTERCHANGE_FORMAT)?;
                Some((start, start.checked_add(ifd.u64(JPEG_INTERCHANGE_FORMAT_LENGTH)?)?))
            })
            .filter(|&(start, end)| end <= self.bytes.len() as u64 && end - start > CAMERA_JPEG)
            .collect();
        let mut out = Ranges::new();
        for (start, end) in named {
            let head = start.saturating_add(CAMERA_JPEG_HEAD);
            let is_jpeg =
                |bytes: &[u8]| usize::try_from(start).ok().and_then(|at| bytes.get(at..)).is_some_and(|b| b.starts_with(&[0xff, 0xd8, 0xff]));
            if self.load(start, head).is_some() && is_jpeg(&self.bytes) {
                out.insert(head, end);
            }
        }
        out
    }

    /// The segments before the picture data, and the end of the file. The data between stays zeros, which hold no
    /// marker, so the header reader finds the end-of-image marker only if the end of the file has one.
    fn load_jpeg(&mut self) -> Option<()> {
        let mut at = 2u64;
        loop {
            self.load(at, at.saturating_add(4))?;
            let i = usize::try_from(at).ok()?;
            let &[0xff, marker, high, low] = self.bytes.get(i..i.checked_add(4)?)? else { return None };
            // (fill bytes and markers without a length are rare before the data: such a file is read whole)
            if !matches!(marker, 0xc0..=0xcf | 0xda..=0xef | 0xfe) {
                return None;
            }
            let end = at.checked_add(2)?.checked_add(u64::from(u16::from_be_bytes([high, low])))?;
            self.load(at, end)?;
            at = end;
            if marker == 0xda {
                break;
            }
        }
        let total = self.bytes.len() as u64;
        self.load(total.saturating_sub(JPEG_TAIL).max(at), total)
    }

    fn hash(&self) -> Option<String> {
        let mut hasher = lightcraft_preview::Hasher128::new();
        hasher.u64(self.bytes.len() as u64);
        for &(a, b) in self.loaded.spans() {
            hasher.update(self.bytes.get(usize::try_from(a).ok()?..usize::try_from(b).ok()?)?);
        }
        Some(hasher.finish().to_string())
    }
}
