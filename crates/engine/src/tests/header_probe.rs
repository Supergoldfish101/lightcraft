//! Browsing a folder and reviewing it before an import read files' headers where that is enough (a network share takes
//! minutes for whole raws); what decides about a photo of the library still reads the whole file.

use std::path::{Path, PathBuf};

use lightcraft_catalog::{Photo, PhotoId};
use serde_json::json;

use crate::Session;
use crate::files::header::from_headers;
use crate::media::ProbeInfo;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-headers-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Noise, so that the files stay larger than the part that is always read.
fn noise(n: usize, seed: u32) -> impl Iterator<Item = u32> {
    let mut x = seed.wrapping_mul(2_654_435_761).max(1);
    (0..n).map(move |_| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    })
}

fn metadata(captured: &str) -> lightcraft_meta::Metadata {
    lightcraft_meta::Metadata {
        make: Some("LightCraft".into()),
        model: Some("Test Body".into()),
        capture_time: lightcraft_meta::DateTime::parse_iso(captured),
        ..Default::default()
    }
}

fn jpeg(captured: &str, seed: u32) -> Vec<u8> {
    let (w, h) = (1200usize, 900usize);
    let img =
        lightcraft_raster::Rgba8 { width: w, height: h, data: noise(w * h, seed).map(|v| [v as u8, (v >> 8) as u8, (v >> 16) as u8, 255]).collect() };
    let exif = lightcraft_meta::write_exif(&metadata(captured));
    let meta = lightcraft_codecs::EncodeMeta { exif: Some(&exif), ..Default::default() };
    lightcraft_codecs::encode_jpeg(&lightcraft_codecs::EncodeImage::rgba8(&img), 90, Default::default(), &meta).unwrap()
}

fn dng(captured: &str, seed: u32) -> Vec<u8> {
    let (w, h) = (1200usize, 900usize);
    super::xmp::synthetic_dng_of(w, h, "RGGB", noise(w * h, seed).map(|v| 256 + (v % 12_000) as u16).collect(), None, metadata(captured))
}

/// `bytes` with one byte of the picture data changed: another file of the same size, date and headers.
fn other_data(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let at = (bytes.len() / 2..).find(|&i| bytes[i - 1] != 0xff && (1..0xf0).contains(&bytes[i])).unwrap();
    out[at] += 1;
    out
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn write(p: &Path, bytes: &[u8]) -> String {
    std::fs::write(p, bytes).unwrap();
    text(p)
}

fn photo_at<'a>(s: &'a Session, path: &str) -> &'a Photo {
    s.catalog
        .photos()
        .find(|p| p.library_file() == Some(path) || matches!(&p.source, lightcraft_catalog::Source::File { path: f } if f == path))
        .unwrap()
}

#[test]
fn headers_describe_a_file_as_reading_it_whole_does() {
    let dir = temp_dir("same");
    for (name, bytes) in [("a.jpg", jpeg("2026-02-03T04:05:06", 1)), ("b.dng", dng("2026-02-03T04:05:07", 2))] {
        let path = write(&dir.join(name), &bytes);
        let quick = from_headers(&path).unwrap_or_else(|| panic!("{name}: its headers are enough"));
        let whole = (Session::new().with_fs().media.file_probe.unwrap())(&path).unwrap();
        assert!(quick.header_hash.is_some() && quick.content_hash.is_none(), "{name}: {quick:?}");
        assert!(whole.captured.is_some() && whole.width > 0, "{name}: {whole:?}");
        assert_eq!(format!("{:?}", ProbeInfo { header_hash: None, ..quick }), format!("{:?}", ProbeInfo { content_hash: None, ..whole }), "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A raw with a large camera JPEG named by a directory of its own, as newer bodies store it: `(file, where the JPEG is)`.
fn raw_with_camera_jpeg() -> (Vec<u8>, usize) {
    let mut out = dng("2026-02-03T04:05:07", 2);
    let camera = jpeg("2026-02-03T04:05:07", 4);
    let at = out.len().next_multiple_of(4);
    out.resize(at, 0);
    out.extend_from_slice(&camera);
    out.resize(out.len().next_multiple_of(4), 0);
    let directory = out.len();
    // (a little-endian TIFF: tag, type LONG, one value)
    out.extend_from_slice(&3u16.to_le_bytes());
    for (tag, value) in [(254u16, 1), (513, at), (514, camera.len())] {
        out.extend([tag, 4].iter().flat_map(|v: &u16| v.to_le_bytes()));
        out.extend([1, value as u32].iter().flat_map(|v| v.to_le_bytes()));
    }
    out.extend_from_slice(&[0; 4]);
    // chained after the last directory of the file
    let long = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    let mut next = 4;
    while long(&out, next) != 0 {
        let ifd = long(&out, next);
        next = ifd + 2 + 12 * usize::from(u16::from_le_bytes([out[ifd], out[ifd + 1]]));
    }
    out[next..next + 4].copy_from_slice(&(directory as u32).to_le_bytes());
    (out, at)
}

#[test]
fn a_raws_large_camera_jpeg_is_left_out() {
    let dir = temp_dir("camera-jpeg");
    let (bytes, jpeg_at) = raw_with_camera_jpeg();
    let path = write(&dir.join("a.dng"), &bytes);
    let quick = from_headers(&path).unwrap();
    let whole = (Session::new().with_fs().media.file_probe.unwrap())(&path).unwrap();
    assert_eq!(format!("{:?}", ProbeInfo { header_hash: None, ..quick.clone() }), format!("{:?}", ProbeInfo { content_hash: None, ..whole }));
    // what was read is the same whatever the JPEG's picture data are
    let mut other = bytes.clone();
    other[jpeg_at + 500_000] ^= 1;
    let changed = from_headers(&write(&dir.join("b.dng"), &other)).unwrap();
    assert_eq!(quick.header_hash, changed.header_hash);
    // a directory that names something else there has it read
    let mut no_jpeg = bytes;
    no_jpeg[jpeg_at] = 0;
    let first = from_headers(&write(&dir.join("c.dng"), &no_jpeg)).and_then(|i| i.header_hash);
    no_jpeg[jpeg_at + 500_000] ^= 1;
    let second = from_headers(&write(&dir.join("d.dng"), &no_jpeg)).and_then(|i| i.header_hash);
    assert!(first.is_none() || first != second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A copy that was cut off, or damaged in its headers, gets the same verdict as from reading it whole.
#[test]
fn a_damaged_file_is_judged_by_all_of_it() {
    let dir = temp_dir("damaged");
    let media = Session::new().with_fs().media;
    let (headers, whole) = (media.header_probe().unwrap(), media.file_probe.clone().unwrap());
    for (name, bytes) in [("a.jpg", jpeg("2026-02-03T04:05:06", 1)), ("b.dng", dng("2026-02-03T04:05:07", 2))] {
        let mut no_headers = bytes.clone();
        no_headers[..4096].fill(0xff);
        for (how, bad) in [("cut", bytes[..bytes.len() * 3 / 4].to_vec()), ("no headers", no_headers), ("zeros", vec![0; bytes.len()])] {
            let path = write(&dir.join(name), &bad);
            let shown = |r: Result<ProbeInfo, String>| format!("{:?}", r.map(|i| ProbeInfo { content_hash: None, header_hash: None, ..i }));
            assert_eq!(shown(headers(&path)), shown(whole(&path)), "{name} {how}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file is called a duplicate only by its whole content, in the library or among the reviewed files, and the files
/// nothing points at are not read whole.
#[test]
fn a_review_reads_whole_only_what_may_be_a_duplicate() {
    let dir = temp_dir("review");
    let (have, new) = (dir.join("have"), dir.join("new"));
    std::fs::create_dir_all(&have).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    let known = jpeg("2026-02-03T04:05:06", 1);
    let twins = dng("2026-02-03T04:05:07", 2);
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [write(&have.join("known.jpg"), &known)]})).unwrap();
    for (name, bytes) in [
        ("1-copy.jpg", known.clone()),
        ("2-same-size.jpg", other_data(&known)),
        ("3-twin.dng", twins.clone()),
        ("4-twin.dng", twins.clone()),
        ("5-like-a-twin.dng", other_data(&twins)),
        ("6-alone.jpg", jpeg("2026-02-03T04:05:08", 3)),
    ] {
        write(&new.join(name), &bytes);
    }
    let found = crate::import::scan(&mut s, &[text(&new)]);
    let verdicts: Vec<(&str, Option<&str>)> = found.iter().map(|c| (c.name.as_str(), c.duplicate.as_deref())).collect();
    let duplicate = |name: &str| verdicts.iter().find(|(n, _)| *n == name).unwrap().1;
    assert_eq!(verdicts.len(), 6, "{verdicts:?}");
    for (name, expected) in [
        ("1-copy.jpg", true),
        ("2-same-size.jpg", false),
        ("3-twin.dng", false),
        ("4-twin.dng", true),
        ("5-like-a-twin.dng", false),
        ("6-alone.jpg", false),
    ] {
        assert_eq!(duplicate(name).is_some(), expected, "{name}: {verdicts:?}");
    }
    let read_whole = |name: &str| s.import_probes[&text(&new.join(name))].content_hash.is_some();
    assert!(!read_whole("6-alone.jpg"), "nothing is like it");
    // the import reads what it adds, whatever the review knew
    let r = s.execute("library.import", &json!({"paths": [text(&new)]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(4), "{r}");
    assert!(s.catalog.photos().all(|p| p.content_hash.is_some()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Browse `dir`; its photos are known by their headers alone.
fn browse(s: &mut Session, dir: &Path) {
    s.execute("library.browse", &json!({"path": text(dir)})).unwrap();
    assert!(s.catalog.photos().filter(|p| p.local).all(|p| p.content_hash.is_none()), "only headers were read");
}

fn rate(s: &mut Session, id: PhotoId) {
    s.execute("photo.rate", &json!({"ids": [id.0], "rating": 4})).unwrap();
}

#[test]
fn a_browsed_photo_is_compared_with_the_library_when_it_is_imported() {
    let dir = temp_dir("browse-import");
    let (have, new) = (dir.join("have"), dir.join("new"));
    std::fs::create_dir_all(&have).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    let known = jpeg("2026-02-03T04:05:06", 1);
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [write(&have.join("known.jpg"), &known)]})).unwrap();
    let copy = write(&new.join("copy.jpg"), &known);
    let fresh = write(&new.join("fresh.dng"), &dng("2026-02-03T04:05:07", 2));
    browse(&mut s, &new);
    let id = photo_at(&s, &fresh).id;
    rate(&mut s, id);
    // the review knows the copy too
    let review = crate::import::scan(&mut s, &[text(&new)]);
    assert_eq!(review.iter().filter(|c| c.duplicate.is_some()).map(|c| c.path.as_str()).collect::<Vec<_>>(), [copy.as_str()], "{review:?}");
    let r = s.execute("library.import", &json!({"paths": [text(&new)]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
    let p = photo_at(&s, &fresh);
    assert!(p.id == id && !p.local && p.rating == 4, "the browsed photo joined the library with its rating: {p:?}");
    assert_eq!(p.content_hash, Some(lightcraft_preview::hash_bytes(&std::fs::read(&fresh).unwrap()).to_string()));
    assert!(photo_at(&s, &copy).local, "the copy stays out");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_photo_added_from_browsing_gets_its_content_read_afterwards() {
    let dir = temp_dir("browse-add");
    let file = write(&dir.join("a.jpg"), &jpeg("2026-02-03T04:05:06", 1));
    let mut s = Session::new().with_fs();
    browse(&mut s, &dir);
    let id = photo_at(&s, &file).id;
    assert!(crate::cmd::recheck::stale(&mut s, false).is_empty(), "browsing alone asks for nothing more");
    rate(&mut s, id);
    s.execute("photo.addToLibrary", &json!({"ids": [id.0]})).unwrap();
    assert!(s.added_unread, "the app is told");
    s.execute("library.recheckPreviewOnly", &json!({})).unwrap();
    let p = s.catalog.photo(id).unwrap();
    assert_eq!(p.content_hash, Some(lightcraft_preview::hash_bytes(&std::fs::read(&file).unwrap()).to_string()));
    assert_eq!(p.rating, 4);
    assert!(crate::cmd::recheck::stale(&mut s, false).is_empty(), "read once");
    // and a copy of it is found from now on
    let copy = write(&dir.join("b.jpg"), &std::fs::read(&file).unwrap());
    assert!(crate::import::scan(&mut s, &[copy]).iter().all(|c| c.duplicate.is_some()));
    let _ = std::fs::remove_dir_all(&dir);
}
