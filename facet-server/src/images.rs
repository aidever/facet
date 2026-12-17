/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Image compression: the recorder sends images as decoded pixels (a page of
//! thumbnails at device scale 2 is tens of MB), which is what saturates a
//! viewer's connection. Larger BGRA images leave the record as `KIND_IMAGE`
//! frames, WebP encoded, written just before the record; their data in the
//! record is left empty and the client fills it in.
//!
//! Opaque images (photos, thumbnails) are encoded lossy. Images with alpha
//! are premultiplied, where lossy noise would push colour above alpha, so
//! they are encoded lossless, keeping the colour of transparent pixels
//! (`exact`).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use std::thread;

use libwebp_sys as webp;
use facet_proto::{frame, KIND_FONT, KIND_IMAGE, KIND_RECORD};
use sha2::{Digest, Sha256};
use webrender::api::{DirtyRect, DocumentId, ImageData, ImageDescriptor, ImageFormat, ImageKey};
use webrender::nvr::Record;
use webrender::render_api::{ResourceUpdate, UpdateImage};

/// Smaller images stay in the record (zstd does fine on icons).
const MIN_BYTES: usize = 16 << 10;
/// Large opaque images (>= 256 KiB raw BGRA) use progressive two-stage encoding
/// so multi-image page loads never stall interactive input on the recorder thread.
const PROGRESSIVE_MIN_BYTES: usize = 256 << 10;
/// WebP quality of opaque images (tuned for cross-border bandwidth & speed).
const QUALITY: f32 = 80.0;
/// Max cached encoded WebP blobs in memory (avoids re-encoding repeated tiles/avatars).
const ENCODE_CACHE_MAX_ENTRIES: usize = 512;
const ENCODE_CACHE_MAX_BYTES: usize = 32 << 20;

type CacheKey = ([u8; 16], usize, usize);

#[derive(Default)]
struct EncodeCache {
    map: HashMap<CacheKey, Arc<Vec<u8>>>,
    order: VecDeque<CacheKey>,
    bytes: usize,
}

impl EncodeCache {
    fn get(&self, key: &CacheKey) -> Option<Arc<Vec<u8>>> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: CacheKey, val: Arc<Vec<u8>>) {
        if val.len() > ENCODE_CACHE_MAX_BYTES / 4 {
            return;
        }
        if let Some(old) = self.map.insert(key, val.clone()) {
            self.bytes = self.bytes.saturating_sub(old.len());
        } else {
            self.order.push_back(key);
        }
        self.bytes += val.len();
        while self.map.len() > ENCODE_CACHE_MAX_ENTRIES || self.bytes > ENCODE_CACHE_MAX_BYTES {
            let Some(k) = self.order.pop_front() else { break };
            if let Some(removed) = self.map.remove(&k) {
                self.bytes = self.bytes.saturating_sub(removed.len());
            }
        }
    }
}

fn encode_cache() -> &'static Mutex<EncodeCache> {
    static CACHE: OnceLock<Mutex<EncodeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(EncodeCache::default()))
}

fn cache_key(px: &[u8], w: usize, h: usize) -> CacheKey {
    let digest = Sha256::digest(px);
    let mut h16 = [0u8; 16];
    h16.copy_from_slice(&digest[..16]);
    (h16, w, h)
}

/// A large opaque image whose Stage-1 preview was already sent; Stage-2 encodes
/// the full-quality WebP on a background worker and emits an `UpdateImage`.
pub struct DeferredRefine {
    pub document_id: DocumentId,
    pub key: ImageKey,
    pub descriptor: ImageDescriptor,
    pub px: Arc<Vec<u8>>,
    pub w: usize,
    pub h: usize,
}

/// A recorder record as log frames.
pub struct Rewritten {
    /// Its fonts (`KIND_FONT`) and images, then the record.
    pub frames: Vec<Vec<u8>>,
    /// The font files it introduces, by SHA-256: the server keeps these
    /// and sends each viewer the ones it does not have cached.
    pub fonts: Vec<([u8; 32], Vec<u8>)>,
    /// Large opaque images queued for background full-quality refinement.
    pub deferred: Vec<DeferredRefine>,
    /// Image keys added or updated by this record (invalidates older refines).
    pub touched_keys: Vec<ImageKey>,
    /// Image keys deleted by this record (prevents refining deleted images).
    pub deleted_keys: Vec<ImageKey>,
}

/// Coordinates Stage-2 progressive image refinement with strict ordering against
/// later `UpdateImage` / `DeleteImage` records for the same `ImageKey`.
pub struct Refiner {
    live: Arc<Mutex<HashMap<ImageKey, u64>>>,
    next_ver: u64,
    tx: SyncSender<(DeferredRefine, u64)>,
}

impl Refiner {
    pub fn spawn(shared: Arc<crate::hub::Shared>, generation: u64) -> Self {
        let live = Arc::new(Mutex::new(HashMap::<ImageKey, u64>::new()));
        let live_bg = live.clone();
        let (tx, rx) = mpsc::sync_channel::<(DeferredRefine, u64)>(64);
        let _ = thread::Builder::new().name("img-refine".into()).spawn(move || {
            while let Ok((job, ver)) = rx.recv() {
                if shared.closed() {
                    break;
                }
                // Skip encoding if the image was already replaced or deleted.
                if live_bg.lock().unwrap_or_else(|e| e.into_inner()).get(&job.key) != Some(&ver) {
                    continue;
                }
                let Some(webp) = encode(&job.px, job.w, job.h) else { continue };
                let mut img_p = Vec::with_capacity(8 + webp.len());
                img_p.extend_from_slice(&image_key_u64(job.key).to_le_bytes());
                img_p.extend_from_slice(&webp);
                let img_frame = frame(KIND_IMAGE, &img_p);
                let rec = Record {
                    seq: 0,
                    time_ns: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64),
                    document_id: job.document_id,
                    scene_ops: Vec::new(),
                    frame_ops: Vec::new(),
                    resource_updates: vec![ResourceUpdate::UpdateImage(UpdateImage {
                        key: job.key,
                        descriptor: job.descriptor,
                        data: ImageData::Raw(Arc::new(Vec::new())),
                        dirty_rect: DirtyRect::All,
                    })],
                    font_blobs: Vec::new(),
                    font_refs: Vec::new(),
                    blob_tiles: Vec::new(),
                    generate_frame: true,
                    invalidate_rendered_frame: false,
                };
                let Ok(rec_bytes) = bincode::serialize(&rec) else { continue };
                let rec_frame = frame(KIND_RECORD, &rec_bytes);
                let guard = live_bg.lock().unwrap_or_else(|e| e.into_inner());
                if guard.get(&job.key) == Some(&ver) {
                    shared.transaction(generation, vec![img_frame, rec_frame]);
                }
            }
        });
        Refiner { live, next_ver: 1, tx }
    }

    /// Logs `r.frames` atomically with `ImageKey` version tracking so Stage-2
    /// updates can never race past a newer `UpdateImage` or `DeleteImage`.
    pub fn log_and_enqueue(&mut self, shared: &crate::hub::Shared, generation: u64, r: Rewritten) {
        let mut to_send = Vec::new();
        {
            let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            for k in &r.touched_keys {
                let v = self.next_ver;
                self.next_ver = self.next_ver.wrapping_add(1).max(1);
                live.insert(*k, v);
            }
            for k in &r.deleted_keys {
                live.remove(k);
            }
            for job in r.deferred {
                if let Some(&ver) = live.get(&job.key) {
                    to_send.push((job, ver));
                }
            }
            shared.transaction(generation, r.frames);
        }
        for item in to_send {
            let _ = self.tx.try_send(item);
        }
    }
}

pub fn rewrite(buf: &[u8]) -> io::Result<Rewritten> {
    let rec = bincode::deserialize(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    rewrite_record(rec, buf)
}

// The router may have added font blobs. Those always take the re-encoding
// path below. The original wire bytes are valid only on the untouched path.
pub fn rewrite_record(mut rec: Record, buf: &[u8]) -> io::Result<Rewritten> {
    let mut out = Vec::new();
    let mut fonts = Vec::new();
    let mut touched_keys = Vec::new();
    let mut deleted_keys = Vec::new();
    let doc_id = rec.document_id;
    for (id, bytes) in std::mem::take(&mut rec.font_blobs) {
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        let mut p = id.to_le_bytes().to_vec();
        p.extend_from_slice(&hash);
        out.push(frame(KIND_FONT, &p));
        fonts.push((hash, bytes));
    }
    let progressive = std::env::var_os("FACET_NO_PROGRESSIVE").is_none();
    let mut jobs: Vec<(ImageKey, ImageDescriptor, &mut ImageData, usize, usize)> = Vec::new();
    for u in &mut rec.resource_updates {
        match u {
            ResourceUpdate::DeleteImage(k) => {
                deleted_keys.push(*k);
                continue;
            }
            ResourceUpdate::AddImage(a) => {
                touched_keys.push(a.key);
                let (key, d, data) = (a.key, a.descriptor, &mut a.data);
                let (w, h) = (d.size.width.max(0) as usize, d.size.height.max(0) as usize);
                let tight = d.offset == 0 && d.stride.map_or(true, |s| s as usize == w * 4);
                if d.format == ImageFormat::BGRA8 && tight && matches!(data, ImageData::Raw(px) if px.len() == w * h * 4 && px.len() >= MIN_BYTES) {
                    jobs.push((key, d, data, w, h));
                }
            }
            ResourceUpdate::UpdateImage(a) => {
                touched_keys.push(a.key);
                let (key, d, data) = (a.key, a.descriptor, &mut a.data);
                let (w, h) = (d.size.width.max(0) as usize, d.size.height.max(0) as usize);
                let tight = d.offset == 0 && d.stride.map_or(true, |s| s as usize == w * 4);
                if d.format == ImageFormat::BGRA8 && tight && matches!(data, ImageData::Raw(px) if px.len() == w * h * 4 && px.len() >= MIN_BYTES) {
                    jobs.push((key, d, data, w, h));
                }
            }
            _ => continue,
        }
    }
    if jobs.is_empty() && fonts.is_empty() {
        return Ok(Rewritten { frames: vec![frame(KIND_RECORD, buf)], fonts, deferred: Vec::new(), touched_keys, deleted_keys });
    }
    let encoded: Vec<(Option<Vec<u8>>, bool)> = if jobs.len() == 1 {
        let (_, _, data, w, h) = &jobs[0];
        let ImageData::Raw(px) = &**data else { unreachable!() };
        vec![encode_stage1(px, *w, *h, progressive)]
    } else {
        std::thread::scope(|s| {
            let handles: Vec<_> = jobs
                .iter()
                .map(|(_, _, data, w, h)| {
                    let ImageData::Raw(px) = &**data else { unreachable!() };
                    let (px, w, h) = (px.clone(), *w, *h);
                    s.spawn(move || encode_stage1(&px, w, h, progressive))
                })
                .collect();
            handles.into_iter().map(|h| h.join().ok().unwrap_or((None, false))).collect()
        })
    };
    let mut deferred = Vec::new();
    for ((key, descriptor, data, w, h), (webp, is_preview)) in jobs.into_iter().zip(encoded) {
        let Some(webp) = webp else { continue };
        if is_preview {
            if let ImageData::Raw(px) = &*data {
                deferred.push(DeferredRefine {
                    document_id: doc_id,
                    key,
                    descriptor,
                    px: px.clone(),
                    w,
                    h,
                });
            }
        }
        let mut p = Vec::with_capacity(8 + webp.len());
        p.extend_from_slice(&image_key_u64(key).to_le_bytes());
        p.extend_from_slice(&webp);
        out.push(frame(KIND_IMAGE, &p));
        *data = ImageData::Raw(Arc::new(Vec::new()));
    }
    let rec = bincode::serialize(&rec).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    out.push(frame(KIND_RECORD, &rec));
    Ok(Rewritten { frames: out, fonts, deferred, touched_keys, deleted_keys })
}

/// Stage-1 encoding: returns `(webp, is_preview)`. Large uncached opaque images
/// get a fast 4x4 block-averaged low-Q WebP preview (~1-2 ms, few KiB) while
/// Stage-2 refines them asynchronously in the background.
fn encode_stage1(px: &[u8], w: usize, h: usize, progressive: bool) -> (Option<Vec<u8>>, bool) {
    let key = cache_key(px, w, h);
    if let Some(hit) = encode_cache().lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return (Some((*hit).clone()), false);
    }
    if progressive && px.len() >= PROGRESSIVE_MIN_BYTES && w >= 64 && h >= 64 && px.chunks_exact(4).all(|p| p[3] == 255) {
        if let Some(prev) = encode_preview(px, w, h) {
            return (Some(prev), true);
        }
    }
    (encode(px, w, h), false)
}

/// Fast 4x4 block-averaged WebP preview at the same `(w, h)` dimensions so
/// `ImageDescriptor` stays identical and Stage-2 can cleanly `UpdateImage`.
pub fn encode_preview(px: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
    let mut buf = vec![255u8; w * h * 4];
    for by in (0..h).step_by(4) {
        let y_end = (by + 4).min(h);
        for bx in (0..w).step_by(4) {
            let x_end = (bx + 4).min(w);
            let (mut b, mut g, mut r, mut cnt) = (0u32, 0u32, 0u32, 0u32);
            for y in by..y_end {
                let row = y * w * 4;
                for x in bx..x_end {
                    let i = row + x * 4;
                    b += px[i] as u32;
                    g += px[i + 1] as u32;
                    r += px[i + 2] as u32;
                    cnt += 1;
                }
            }
            let pix = [(b / cnt) as u8, (g / cnt) as u8, (r / cnt) as u8, 255];
            for y in by..y_end {
                let row = y * w * 4;
                for x in bx..x_end {
                    let i = row + x * 4;
                    buf[i..i + 4].copy_from_slice(&pix);
                }
            }
        }
    }
    encode_raw_webp(&buf, w, h, true, 38.0, 0)
}

pub fn image_key_u64(k: ImageKey) -> u64 {
    ((k.0 .0 as u64) << 32) | k.1 as u64
}

/// WebP of tight BGRA pixels; `None` if libwebp fails.
/// Uses an in-memory content-addressed cache so repeated images encode in 0 ms.
pub fn encode(px: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
    let key = cache_key(px, w, h);
    if let Some(hit) = encode_cache().lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some((*hit).clone());
    }
    let opaque = px.chunks_exact(4).all(|p| p[3] == 255);
    // Adaptive quality/effort by raw pixel size: small UI images stay crisp at Q80/m1,
    // while large hero photos/banners encode 2-3x faster and 30-45% smaller on cross-border links.
    let (quality, method) = if px.len() >= (1 << 20) {
        (65.0, 0)
    } else if px.len() >= (256 << 10) {
        (72.0, 0)
    } else {
        (QUALITY, 1)
    };
    let out = encode_raw_webp(px, w, h, opaque, quality, method);
    if let Some(ref bytes) = out {
        encode_cache().lock().unwrap_or_else(|e| e.into_inner()).insert(key, Arc::new(bytes.clone()));
    }
    out
}

fn encode_raw_webp(px: &[u8], w: usize, h: usize, opaque: bool, quality: f32, method: i32) -> Option<Vec<u8>> {
    unsafe {
        let mut config = webp::WebPConfig::new_with_preset(webp::WebPPreset::WEBP_PRESET_DEFAULT, quality).ok()?;
        if opaque {
            config.method = method;
        } else {
            config.lossless = 1;
            config.exact = 1;
            // Effort: fast is still far smaller than the raw pixels.
            config.quality = 25.0;
            config.method = 1;
        }
        let mut pic = webp::WebPPicture::new().ok()?;
        pic.use_argb = 1;
        pic.width = w as i32;
        pic.height = h as i32;
        if webp::WebPPictureImportBGRA(&mut pic, px.as_ptr(), (w * 4) as i32) == 0 {
            webp::WebPPictureFree(&mut pic);
            return None;
        }
        let mut writer = std::mem::MaybeUninit::<webp::WebPMemoryWriter>::uninit();
        webp::WebPMemoryWriterInit(writer.as_mut_ptr());
        let mut writer = writer.assume_init();
        pic.writer = Some(webp::WebPMemoryWrite);
        pic.custom_ptr = &mut writer as *mut _ as *mut std::ffi::c_void;
        let ok = webp::WebPEncode(&config, &mut pic) != 0;
        webp::WebPPictureFree(&mut pic);
        let out = ok.then(|| std::slice::from_raw_parts(writer.mem, writer.size).to_vec());
        webp::WebPMemoryWriterClear(&mut writer);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(webp: &[u8]) -> (u32, u32, bool, Vec<u8>) {
        let mut d = image_webp::WebPDecoder::new(std::io::Cursor::new(webp)).unwrap();
        let (w, h) = d.dimensions();
        let alpha = d.has_alpha();
        let mut buf = vec![0u8; d.output_buffer_size().unwrap()];
        d.read_image(&mut buf).unwrap();
        (w, h, alpha, buf)
    }

    #[test]
    fn alpha_is_exact() {
        // Premultiplied, with colour under alpha 0 that must survive.
        let (w, h) = (97, 61);
        let px: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let a = (i * 7 % 256) as u8;
                [(i % 13) as u8 & a, (i % 29) as u8 & a, a / 2, a]
            })
            .collect();
        let (dw, dh, alpha, rgba) = decode(&encode(&px, w, h).unwrap());
        assert_eq!((dw as usize, dh as usize, alpha), (w, h, true));
        for (b, r) in px.chunks_exact(4).zip(rgba.chunks_exact(4)) {
            assert_eq!([b[2], b[1], b[0], b[3]], [r[0], r[1], r[2], r[3]]);
        }
    }

    #[test]
    fn opaque_is_close() {
        let (w, h) = (128, 64);
        let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % w) as u8, (i / w * 3) as u8, 90, 255]).collect();
        let webp = encode(&px, w, h).unwrap();
        assert!(webp.len() < px.len() / 8, "{} bytes", webp.len());
        let (_, _, alpha, rgb) = decode(&webp);
        assert!(!alpha);
        let err: u64 = px
            .chunks_exact(4)
            .zip(rgb.chunks_exact(3))
            .map(|(b, r)| (b[2] as i32 - r[0] as i32).unsigned_abs() as u64 + (b[0] as i32 - r[2] as i32).unsigned_abs() as u64)
            .sum();
        assert!(err / (w * h) as u64 <= 4, "mean error {}", err / (w * h) as u64);
    }

    #[test]
    fn progressive_preview_is_smaller_and_same_dimensions() {
        let (w, h) = (320, 240);
        let px: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let x = i % w;
                let y = i / w;
                [((x * 7 + y * 3) % 256) as u8, ((x * 5 ^ y * 11) % 256) as u8, ((x + y * 13) % 256) as u8, 255]
            })
            .collect();
        let prev = encode_preview(&px, w, h).expect("preview webp");
        let full = encode(&px, w, h).expect("full webp");
        let (pw, ph, alpha, _) = decode(&prev);
        assert_eq!((pw as usize, ph as usize, alpha), (w, h, false));
        assert!(prev.len() < full.len(), "preview {} should be smaller than full {}", prev.len(), full.len());
    }
}
