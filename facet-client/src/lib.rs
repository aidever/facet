/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Rendering side of Facet: turns `webrender::nvr::Record`s recorded in the
//! browser back into WebRender transactions and renders them with SWGL.
//!
//! Every document of the browser (one per window or popup widget) gets its own
//! WebRender instance, as in Gecko. Records carry everything the browser
//! resolved locally: font files (sent once, referenced by id), blob image
//! tiles (rasterized by Gecko), and external image pixels.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

pub use webrender;
use webrender::api::units::*;
use webrender::api::*;
pub use webrender::nvr::{FrameOp, Record, SceneOp, MAGIC};
use webrender::render_api::*;

pub mod gpu;
pub mod scroll;

/// Latest measured round trip to the server (ms), for the scroll predictor.
pub static RTT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);

/// Server -> client frame kinds (see facet-server).
pub const KIND_RECORD: u8 = 0;
pub const KIND_EVENT: u8 = 1;

pub fn read_magic(r: &mut impl Read) -> io::Result<()> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not an Facet stream, or one from a different version (rebuild browser, server and client together)",
        ));
    }
    Ok(())
}

/// Reads `len: u32 LE, payload`; `None` at a clean end of stream.
pub fn read_chunk(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// A WebP image (`KIND_IMAGE`) as tight BGRA pixels.
pub fn decode_webp_bgra(webp: &[u8]) -> Option<Vec<u8>> {
    let mut d = image_webp::WebPDecoder::new(io::Cursor::new(webp)).ok()?;
    let (w, h) = d.dimensions();
    let alpha = d.has_alpha();
    let mut buf = vec![0u8; d.output_buffer_size()?];
    d.read_image(&mut buf).ok()?;
    let n = w as usize * h as usize;
    if alpha {
        for p in buf.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        Some(buf)
    } else {
        let mut out = vec![0u8; n * 4];
        for (dst, src) in out.chunks_exact_mut(4).zip(buf.chunks_exact(3)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
        Some(out)
    }
}

pub fn decode_record(bytes: &[u8]) -> io::Result<Record> {
    bincode::deserialize(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

type TileQueue = HashMap<BlobImageRequest, VecDeque<(DeviceIntRect, Arc<Vec<u8>>)>>;

/// Blob tiles rasterized by the browser, queued per request until WebRender
/// asks for them.
#[derive(Clone, Default)]
pub struct BlobTiles(Arc<Mutex<TileQueue>>);

struct BlobReplay(BlobTiles);

impl BlobImageHandler for BlobReplay {
    fn create_similar(&self) -> Box<dyn BlobImageHandler> {
        Box::new(BlobReplay(self.0.clone()))
    }
    fn add(&mut self, _: BlobImageKey, _: Arc<BlobImageData>, _: &DeviceIntRect, _: TileSize) {}
    fn update(&mut self, _: BlobImageKey, _: Arc<BlobImageData>, _: &DeviceIntRect, _: &BlobDirtyRect) {}
    fn delete(&mut self, key: BlobImageKey) {
        self.0 .0.lock().unwrap().retain(|r, _| r.key != key);
    }
    fn delete_font(&mut self, _: FontKey) {}
    fn delete_font_instance(&mut self, _: FontInstanceKey) {}
    fn clear_namespace(&mut self, ns: IdNamespace) {
        self.0 .0.lock().unwrap().retain(|r, _| r.key.0.0 != ns);
    }
    fn prepare_resources(&mut self, _: &dyn BlobImageResources, _: &[BlobImageParams]) {}
    fn create_blob_rasterizer(&mut self) -> Box<dyn AsyncBlobImageRasterizer> {
        Box::new(BlobReplay(self.0.clone()))
    }
    fn enable_multithreading(&mut self, _: bool) {}
}

impl AsyncBlobImageRasterizer for BlobReplay {
    fn rasterize(
        &mut self,
        requests: &[BlobImageParams],
        _low_priority: bool,
        _tile_pool: &mut BlobTilePool,
    ) -> Vec<(BlobImageRequest, BlobImageResult)> {
        let mut tiles = self.0 .0.lock().unwrap();
        requests
            .iter()
            .map(|p| {
                let tile = tiles.get_mut(&p.request).and_then(|q| q.pop_front());
                let result = match tile {
                    Some((rect, data)) if !data.is_empty() => fit_tile(p, rect, data),
                    // Not rasterized by the browser (or it failed): transparent.
                    _ => {
                        let r = p.descriptor.rect;
                        let bpp = p.descriptor.format.bytes_per_pixel() as usize;
                        RasterizedBlobImage {
                            rasterized_rect: r.size().cast_unit().into(),
                            data: Arc::new(vec![0u8; r.area() as usize * bpp]),
                        }
                    }
                };
                (p.request, Ok(result))
            })
            .collect()
    }
}

/// WebRender needs a blob tile's pixels to cover the whole tile it asked for
/// (`rasterized_rect` only marks the changed part). A tile the browser drew
/// for an earlier size of the image (the queue can run out of step when an
/// element is resized) is copied into a buffer of the requested size instead
/// of tripping the texture cache's length assertion.
fn fit_tile(p: &BlobImageParams, rect: DeviceIntRect, data: Arc<Vec<u8>>) -> RasterizedBlobImage {
    let bpp = p.descriptor.format.bytes_per_pixel() as usize;
    let size = p.descriptor.rect.size();
    let (w, h) = (size.width.max(0) as usize, size.height.max(0) as usize);
    let tile_rect = DeviceIntRect::from_size(size.cast_unit());
    if data.len() == w * h * bpp && tile_rect.contains_box(&rect) {
        return RasterizedBlobImage { rasterized_rect: rect, data };
    }
    // The browser's tile: `data` covers its own whole tile; when the rect
    // accounts for all of it, that is the rect's size.
    let src_w = if rect.height() > 0 && data.len() == rect.area() as usize * bpp {
        rect.width() as usize
    } else if h > 0 && data.len() % (h * bpp) == 0 {
        data.len() / (h * bpp)
    } else {
        w
    };
    let mut out = vec![0u8; w * h * bpp];
    let row = w.min(src_w) * bpp;
    for y in 0..h {
        let src = y * src_w * bpp;
        if src + row > data.len() {
            break;
        }
        out[y * w * bpp..y * w * bpp + row].copy_from_slice(&data[src..src + row]);
    }
    if std::env::var_os("FACET_DEBUG").is_some() {
        eprintln!("facet: blob tile {rect:?} ({} bytes) refitted to {w}x{h}", data.len());
    }
    RasterizedBlobImage { rasterized_rect: tile_rect, data: Arc::new(out) }
}

static LOGGER: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

/// Where diagnostics from the library go (the client's log file).
pub fn set_logger(f: fn(&str)) {
    let _ = LOGGER.set(f);
}

static SUBPIXEL_TEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(cfg!(windows));

/// Subpixel (ClearType-style) text instead of the grayscale anti-aliasing the
/// browser asks for. On by default on Windows, where browsers use ClearType.
/// Glyphs are rasterized locally, so this does not change what pages see.
/// Set before the first document is created.
pub fn set_subpixel_text(on: bool) {
    SUBPIXEL_TEXT.store(on, std::sync::atomic::Ordering::Relaxed);
    // Text items carry the browser's render mode too; see webrender::nvr.
    webrender::nvr::set_subpixel_text(on);
}

fn subpixel_text() -> bool {
    SUBPIXEL_TEXT.load(std::sync::atomic::Ordering::Relaxed)
}

fn note(s: &str) {
    match LOGGER.get() {
        Some(f) => f(s),
        None => eprintln!("facet: {s}"),
    }
}

/// Stateful record -> transaction conversion (font table, blob tile queue).
#[derive(Default)]
pub struct Decoder {
    fonts: HashMap<u64, Arc<Vec<u8>>>,
    /// Fonts the server loaded as a named instance of a variable font
    /// (see `named_instance`), with that instance's axis values.
    named: HashMap<FontKey, Vec<FontVariation>>,
    pub tiles: BlobTiles,
    /// (font id, face index) pairs already checked against the local font
    /// rasterizer, and how many loaded / failed.
    checked_fonts: std::collections::HashSet<(u64, u32)>,
    fonts_ok: usize,
    fonts_failed: usize,
    logged_flags: bool,
    /// Video plane images (by `image_key_u64`) backed by a texture
    /// (`VideoTextures`), with the size and format of that texture. Records
    /// only carry placeholders for them, which are replaced by the texture.
    video: HashMap<u64, (DeviceIntSize, ImageFormat)>,
    /// Of those, the ones WebRender currently has as external images.
    external: std::collections::HashSet<u64>,
    /// Pixels of the next record's images that it carries without data.
    images: HashMap<u64, Arc<Vec<u8>>>,
    /// Local scroll prediction (see `scroll`).
    pub scroll: scroll::Predictor,
}

fn video_external(key: u64) -> ImageData {
    ImageData::External(ExternalImageData {
        id: ExternalImageId(key),
        channel_index: 0,
        image_type: ExternalImageType::TextureHandle(ImageBufferKind::TextureRect),
        normalized_uvs: false,
    })
}

/// An image key as one number (`namespace << 32 | key`), as in video frames.
pub fn image_key_u64(k: ImageKey) -> u64 {
    (k.0 .0 as u64) << 32 | k.1 as u64
}

/// Font instance flags as the local glyph rasterizer should see them. The
/// server is Linux, so instances carry FreeType flags; WebRender gives the
/// platform flags the same bits (FreeType FORCE_AUTOHINT == Windows FORCE_GDI,
/// NO_AUTOHINT == FORCE_SYMMETRIC, ...), so they are dropped elsewhere. Linux
/// Gecko also sets EMBEDDED_BITMAPS on every font, which on Windows means
/// "colour bitmap font" and forces GDI-classic rendering for all text.
fn local_font_flags(flags: FontInstanceFlags) -> FontInstanceFlags {
    #[cfg(target_os = "linux")]
    {
        flags
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut flags = flags;
        flags.remove(
            FontInstanceFlags::FORCE_AUTOHINT
                | FontInstanceFlags::NO_AUTOHINT
                | FontInstanceFlags::VERTICAL_LAYOUT
                | FontInstanceFlags::LCD_VERTICAL,
        );
        #[cfg(windows)]
        flags.remove(FontInstanceFlags::EMBEDDED_BITMAPS);
        flags
    }
}

/// Whether the local rasterizer can load this font. WebRender silently falls
/// back to Arial when DirectWrite rejects a font, and the server's glyph ids
/// then show up as boxes, so failures are logged.
#[cfg(windows)]
fn font_loads(bytes: &Arc<Vec<u8>>, index: u32) -> bool {
    let data: Arc<dyn AsRef<[u8]> + Sync + Send> = bytes.clone();
    match dwrote::FontFile::new_from_buffer(data) {
        Some(file) => file.create_face(index, dwrote::DWRITE_FONT_SIMULATIONS_NONE).is_ok(),
        None => false,
    }
}
#[cfg(not(windows))]
fn font_loads(_bytes: &Arc<Vec<u8>>, _index: u32) -> bool {
    true
}

/// The axis values of named instance `instance` (0-based) of face `face`,
/// from the font's `fvar` table.
fn named_instance(data: &[u8], face: u32, instance: u32) -> Option<Vec<FontVariation>> {
    let u16_at = |o: usize| Some(u16::from_be_bytes(data.get(o..o + 2)?.try_into().ok()?) as usize);
    let u32_at = |o: usize| Some(u32::from_be_bytes(data.get(o..o + 4)?.try_into().ok()?));
    let mut sfnt = 0usize;
    if data.get(..4)? == b"ttcf" {
        if face >= u32_at(8)? {
            return None;
        }
        sfnt = u32_at(12 + 4 * face as usize)? as usize;
    }
    let tables = u16_at(sfnt + 4)?;
    let fvar = (0..tables)
        .map(|i| sfnt + 12 + 16 * i)
        .find(|&r| data.get(r..r + 4) == Some(b"fvar"))
        .and_then(|r| u32_at(r + 8))? as usize;
    let (axes, axis_count, axis_size) = (fvar + u16_at(fvar + 4)?, u16_at(fvar + 8)?, u16_at(fvar + 10)?);
    let (instance_count, instance_size) = (u16_at(fvar + 12)?, u16_at(fvar + 14)?);
    if instance as usize >= instance_count || instance_size < 4 + 4 * axis_count {
        return None;
    }
    let coords = axes + axis_count * axis_size + instance as usize * instance_size + 4;
    let mut v = (0..axis_count)
        .map(|i| {
            let value = u32_at(coords + 4 * i)? as i32 as f32 / 65536.0;
            Some(FontVariation { tag: u32_at(axes + i * axis_size)?, value })
        })
        .collect::<Option<Vec<_>>>()?;
    v.sort_by_key(|a| a.tag);
    Some(v)
}

impl Decoder {
    /// `data` for image `key`, or its video texture in place of the
    /// placeholder the record carries.
    fn video_or(&mut self, key: ImageKey, d: &mut ImageDescriptor, data: ImageData) -> ImageData {
        let k = image_key_u64(key);
        if self.video.get(&k) == Some(&(d.size, d.format)) {
            d.stride = None;
            d.offset = 0;
            self.external.insert(k);
            return video_external(k);
        }
        self.external.remove(&k);
        image_data(d, data)
    }

    /// An image the record carries without data: the pixels that came in a
    /// `KIND_IMAGE` frame before it.
    fn fill_image(&mut self, key: ImageKey, d: &mut ImageDescriptor, data: &mut ImageData) {
        if !matches!(data, ImageData::Raw(b) if b.is_empty()) {
            return;
        }
        if let Some(px) = self.images.remove(&image_key_u64(key)) {
            d.stride = None;
            d.offset = 0;
            *data = ImageData::Raw(px);
        }
    }

    pub fn transaction(&mut self, rec: Record) -> Transaction {
        let server_doc = rec.document_id;
        let now = std::time::Instant::now();
        for (id, bytes) in rec.font_blobs {
            self.fonts.insert(id, Arc::new(bytes));
        }
        let font_refs: HashMap<FontKey, u64> = rec.font_refs.into_iter().collect();
        if !rec.blob_tiles.is_empty() {
            let mut tiles = self.tiles.0.lock().unwrap();
            for t in rec.blob_tiles {
                let q = tiles.entry(t.request).or_default();
                // Requests WebRender never makes here must not pile up and
                // shift later tiles out of step.
                if q.len() >= 4 {
                    q.pop_front();
                }
                q.push_back((t.rect, Arc::new(t.data)));
            }
        }

        let mut txn = Transaction::new();
        txn.update_resources(
            rec.resource_updates
                .into_iter()
                .map(|u| match u {
                    ResourceUpdate::AddFont(AddFont::Raw(key, bytes, mut index)) => {
                        let id = font_refs.get(&key).copied();
                        let bytes = id.and_then(|id| self.fonts.get(&id)).cloned().unwrap_or(bytes);
                        // Fontconfig lists each named instance of a variable
                        // font ("Segoe UI Variable Semibold Text") as face
                        // `instance << 16 | face`. Only FreeType takes that;
                        // DirectWrite and Core Text reject it and WebRender
                        // falls back to another font, so the server's glyph
                        // ids show the wrong letters. Load the plain face and
                        // give its instances the named instance's axis values.
                        if index > 0xffff {
                            let (face, instance) = (index & 0xffff, index >> 16);
                            match named_instance(&bytes, face, instance - 1) {
                                Some(v) => {
                                    if self.checked_fonts.insert((id.unwrap_or(u64::MAX), index)) {
                                        note(&format!("font {key:?}: named instance {instance} of face {face}: {v:?}"));
                                    }
                                    self.named.insert(key, v);
                                }
                                None => note(&format!("font {key:?}: named instance {instance} of face {face} not found")),
                            }
                            index = face;
                        } else {
                            self.named.remove(&key);
                        }
                        if bytes.is_empty() {
                            note(&format!("font {key:?}: no data from the server (font id {id:?})"));
                        } else if self.checked_fonts.insert((id.unwrap_or(u64::MAX), index)) {
                            if font_loads(&bytes, index) {
                                self.fonts_ok += 1;
                                if self.fonts_ok == 1 {
                                    note("font check: first font loaded by the local rasterizer");
                                }
                            } else {
                                self.fonts_failed += 1;
                                if self.fonts_failed <= 20 {
                                    note(&format!(
                                        "font check: local rasterizer REJECTED font id {id:?} face {index} \
                                         ({} bytes, header {:02x?}); its text will use a fallback font ({} ok, {} failed so far)",
                                        bytes.len(),
                                        &bytes[..bytes.len().min(4)],
                                        self.fonts_ok,
                                        self.fonts_failed
                                    ));
                                }
                            }
                        }
                        ResourceUpdate::AddFont(AddFont::Raw(key, bytes, index))
                    }
                    ResourceUpdate::AddFontInstance(mut inst) => {
                        if let Some(named) = self.named.get(&inst.font_key) {
                            // The browser's own variations win over the
                            // named instance's defaults.
                            for a in named {
                                if !inst.variations.iter().any(|b| b.tag == a.tag) {
                                    inst.variations.push(*a);
                                }
                            }
                            inst.variations.sort_by_key(|a| a.tag);
                        }
                        if let Some(o) = inst.options.as_mut() {
                            let local = local_font_flags(o.flags);
                            // WebRender still drops to grayscale where text
                            // sits on a transparent background.
                            let mode = match o.render_mode {
                                FontRenderMode::Alpha if subpixel_text() => FontRenderMode::Subpixel,
                                m => m,
                            };
                            if !self.logged_flags {
                                self.logged_flags = true;
                                note(&format!(
                                    "font instance: server flags {:?} -> local {:?}, mode {:?} -> {:?}",
                                    o.flags, local, o.render_mode, mode
                                ));
                            }
                            o.flags = local;
                            o.render_mode = mode;
                        }
                        ResourceUpdate::AddFontInstance(inst)
                    }
                    // The browser could not read these (video, canvas, ...):
                    // a flat stand-in keeps key lifetimes consistent.
                    ResourceUpdate::AddImage(mut a) => {
                        self.fill_image(a.key, &mut a.descriptor, &mut a.data);
                        a.data = self.video_or(a.key, &mut a.descriptor, a.data);
                        ResourceUpdate::AddImage(a)
                    }
                    ResourceUpdate::UpdateImage(mut a) => {
                        self.fill_image(a.key, &mut a.descriptor, &mut a.data);
                        a.data = self.video_or(a.key, &mut a.descriptor, a.data);
                        ResourceUpdate::UpdateImage(a)
                    }
                    ResourceUpdate::DeleteImage(k) => {
                        self.video.remove(&image_key_u64(k));
                        self.external.remove(&image_key_u64(k));
                        ResourceUpdate::DeleteImage(k)
                    }
                    u => u,
                })
                .collect(),
        );
        for op in rec.scene_ops {
            match op {
                // update_epoch pushes the frame-side epoch too; the recorded frame op covers it.
                SceneOp::UpdateEpoch(..) => {}
                SceneOp::SetRootPipeline(p) => txn.set_root_pipeline(p),
                SceneOp::RemovePipeline(p) => txn.remove_pipeline(p),
                SceneOp::SetDisplayList { display_list, epoch, pipeline_id, namespace } => {
                    txn.set_display_list(epoch, namespace, (pipeline_id, display_list.into_display_list()))
                }
                SceneOp::RenderOffscreen(p) => txn.render_offscreen(p),
                SceneOp::SetDocumentView { device_rect } => txn.set_document_view(device_rect),
                SceneOp::SetQualitySettings(s) => txn.set_quality_settings(s),
            }
        }
        for op in rec.frame_ops {
            match op {
                FrameOp::UpdateEpoch(p, e) => txn.update_epoch(p, e),
                FrameOp::SetScrollOffsets(id, o) => {
                    let o = self.scroll.server((server_doc, id), o, now);
                    txn.set_scroll_offsets(id, o)
                }
                FrameOp::ResetDynamicProperties => txn.reset_dynamic_properties(),
                FrameOp::AppendDynamicProperties(p) => txn.append_dynamic_properties(p),
                FrameOp::AppendDynamicTransformProperties(t) => txn.append_dynamic_transform_properties(t),
                FrameOp::SetIsTransformAsyncZooming(z, id) => txn.set_is_transform_async_zooming(z, id),
            }
        }
        if rec.invalidate_rendered_frame {
            txn.invalidate_rendered_frame(RenderReasons::TESTING);
        }
        if rec.generate_frame {
            txn.generate_frame(rec.seq, true, false, RenderReasons::TESTING);
        }
        self.images.clear();
        txn
    }
}

fn plane_len(d: &ImageDescriptor) -> usize {
    d.size.width.max(0) as usize * d.size.height.max(0) as usize * d.format.bytes_per_pixel() as usize
}

/// Image data WebRender can upload for `d`. External images the browser could
/// not read become a flat grey stand-in (keeping key lifetimes consistent), and
/// raw data shorter than its descriptor needs (stride/offset/size mismatch on
/// the browser side) is repacked tightly instead of tripping WebRender's
/// length assertion in the texture cache.
fn image_data(d: &mut ImageDescriptor, data: ImageData) -> ImageData {
    let (w, h) = (d.size.width.max(0) as usize, d.size.height.max(0) as usize);
    let row = w * d.format.bytes_per_pixel() as usize;
    match data {
        ImageData::External(..) => {
            d.stride = None;
            d.offset = 0;
            ImageData::new(vec![160u8; row * h])
        }
        ImageData::Raw(bytes) => {
            if w == 0 || h == 0 {
                return ImageData::Raw(bytes);
            }
            let (stride, offset) = (d.compute_stride().max(0) as usize, d.offset.max(0) as usize);
            if bytes.len() >= offset + (h - 1) * stride + row {
                return ImageData::Raw(bytes);
            }
            if std::env::var_os("FACET_DEBUG").is_some() {
                eprintln!(
                    "facet: short image data: {} bytes for {w}x{h} stride {stride} offset {offset}; repacking",
                    bytes.len()
                );
            }
            let mut out = vec![160u8; row * h];
            for y in 0..h {
                let src = offset + y * stride;
                if src >= bytes.len() {
                    break;
                }
                let n = row.min(bytes.len() - src);
                out[y * row..y * row + n].copy_from_slice(&bytes[src..src + n]);
            }
            d.stride = None;
            d.offset = 0;
            ImageData::new(out)
        }
    }
}

/// Messages to the thread that owns the renderers.
pub enum EngineMsg {
    Record(Record),
    /// The pixels (tight BGRA) of an image of the next record (`KIND_IMAGE`).
    Image(u64, Arc<Vec<u8>>),
    /// A font file of the following records, by font blob id (`KIND_FONT`).
    Font(u64, Arc<Vec<u8>>),
    /// Decoded video planes: (image key as `image_key_u64`, tight pixels).
    Video(Vec<(u64, Arc<Vec<u8>>)>),
    Event(String),
    /// A browser document (server-side id) has a frame ready to render.
    FrameReady(DocumentId, std::time::Instant),
    /// A wheel turn sent to the browser (for local scroll prediction).
    Wheel(f32, f32, usize),
    /// A keyboard scroll (PageUp/PageDown/Space/Arrows) in layout pixels.
    KeyScroll(f32),
    /// Draw the window again (it was resized or uncovered); see
    /// `Session::compose`.
    Repaint,
    /// On-demand readback of the main document's FBO (used for Ctrl+Alt+S
    /// screenshots in direct GPU present mode).
    Screenshot(Sender<Option<Frame>>),
    Closed(Option<String>),
}

struct Notifier {
    tx: Sender<EngineMsg>,
    doc: DocumentId,
    /// Frames published since the document was last rendered.
    published: Arc<std::sync::atomic::AtomicU32>,
}

impl RenderNotifier for Notifier {
    fn clone(&self) -> Box<dyn RenderNotifier> {
        Box::new(Notifier { tx: self.tx.clone(), doc: self.doc, published: self.published.clone() })
    }
    fn wake_up(&self, _composite_needed: bool) {}
    fn new_frame_ready(&self, _: DocumentId, _: FramePublishId, _: &FrameReadyParams) {
        self.published.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = self.tx.send(EngineMsg::FrameReady(self.doc, std::time::Instant::now()));
    }
}

/// A rendered frame: top-down rows of 0x00RRGGBB.
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Vec<u32>>,
}

/// Video planes as SWGL rectangle textures, by `image_key_u64`. Handing them
/// to WebRender as external images lets SWGL use its fast YUV paths (as for
/// video in Firefox); as ordinary images they take a generic per-pixel path
/// that costs ~40 ms for a 720p frame.
#[derive(Default, Clone)]
struct VideoTextures(Arc<Mutex<HashMap<u64, VideoTexture>>>);

#[derive(Clone, Copy)]
struct VideoTexture {
    id: u32,
    size: DeviceIntSize,
    format: ImageFormat,
}

impl ExternalImageHandler for VideoTextures {
    fn lock(&mut self, key: ExternalImageId, _channel: u8, _composited: bool) -> ExternalImage<'_> {
        match self.0.lock().unwrap().get(&key.0) {
            Some(t) => ExternalImage {
                uv: TexelRect::new(0.0, 0.0, t.size.width as f32, t.size.height as f32),
                source: ExternalImageSource::NativeTexture(ExternalTextureHandle(t.id as u64)),
            },
            None => ExternalImage { uv: TexelRect::new(0.0, 0.0, 0.0, 0.0), source: ExternalImageSource::Invalid },
        }
    }
    fn unlock(&mut self, _key: ExternalImageId, _channel: u8) {}
}

/// Where a document's WebRender instance draws.
enum Backend {
    /// SWGL: into `DocRenderer::fb` directly.
    Swgl(swgl::Context),
    /// The GPU context (current on this thread): into a framebuffer object
    /// with color and depth renderbuffers (0 until sized), read back into
    /// `DocRenderer::fb` where it changed.
    Gl { _gpu: Rc<gpu::Gpu>, fbo: u32, color: u32, depth: u32 },
}

impl Backend {
    fn make_current(&self) {
        if let Backend::Swgl(ctx) = self {
            ctx.make_current();
        }
    }
}

/// One browser document mirrored by a WebRender instance, on the GPU or
/// SWGL.
struct DocRenderer {
    backend: Backend,
    gl: Rc<dyn gleam::gl::Gl>,
    renderer: Option<webrender::Renderer>,
    api: RenderApi,
    doc: DocumentId,
    fb: Vec<u32>,
    fb_size: DeviceIntSize,
    /// Reusable ping-pong output buffers to avoid per-frame multi-MB allocations.
    out_pool: [Arc<Vec<u32>>; 2],
    video: VideoTextures,
    /// Video textures whose images were deleted; freed after the next render.
    video_unused: Vec<u64>,
    /// Shared with the notifier: frames published since the last render.
    published: Arc<std::sync::atomic::AtomicU32>,
}

impl DocRenderer {
    fn new(size: DeviceIntSize, notifier: Notifier, tiles: BlobTiles, gpu: Option<Rc<gpu::Gpu>>) -> Self {
        let (backend, gl): (Backend, Rc<dyn gleam::gl::Gl>) = match gpu {
            Some(g) => {
                let gl = g.gl.clone();
                (Backend::Gl { _gpu: g, fbo: 0, color: 0, depth: 0 }, gl)
            }
            None => {
                let ctx = swgl::Context::create();
                ctx.make_current();
                (Backend::Swgl(ctx), Rc::new(ctx))
            }
        };
        let video = VideoTextures::default();
        let published = notifier.published.clone();
        let opts = webrender::WebRenderOptions {
            blob_image_handler: Some(Box::new(BlobReplay(tiles))),
            clear_caches_with_quads: false,
            allow_advanced_blend_equation: true,
            surface_origin_is_top_left: true,
            clear_color: ColorF::WHITE,
            enable_subpixel_aa: subpixel_text(),
            // Only the changed part of the window is composited again: the
            // framebuffer keeps the previous frame. Compositing the whole
            // window costs ~25 ms at 1500x950, too much next to video.
            compositor_config: webrender::CompositorConfig::Draw {
                max_partial_present_rects: 1,
                draw_previous_partial_present_regions: false,
                partial_present: None,
            },
            ..Default::default()
        };
        let (renderer, sender) = webrender::create_webrender_instance(
            webrender::GpuBackendConfig::Gl(webrender::GlBackendConfig::new(gl.clone())),
            Box::new(notifier),
            opts,
            None,
        )
        .expect("create WebRender instance");
        let api = sender.create_api();
        let doc = api.add_document(size);
        let mut renderer = renderer;
        renderer.set_external_image_handler(Box::new(video.clone()));
        DocRenderer {
            backend,
            gl,
            renderer: Some(renderer),
            api,
            doc,
            fb: Vec::new(),
            fb_size: DeviceIntSize::zero(),
            out_pool: [Arc::new(Vec::new()), Arc::new(Vec::new())],
            video,
            video_unused: Vec::new(),
            published,
        }
    }

    /// Uploads a video plane into its texture (made or remade as needed).
    fn upload_video(&mut self, key: u64, size: DeviceIntSize, format: ImageFormat, px: &[u8]) -> bool {
        use gleam::gl;
        let (internal, fmt, ty) = match format {
            ImageFormat::R8 => (gl::R8, gl::RED, gl::UNSIGNED_BYTE),
            ImageFormat::R16 => (gl::R16, gl::RED, gl::UNSIGNED_SHORT),
            ImageFormat::RG8 => (gl::RG8, gl::RG, gl::UNSIGNED_BYTE),
            ImageFormat::RG16 => (gl::RG16, gl::RG, gl::UNSIGNED_SHORT),
            _ => return false,
        };
        self.backend.make_current();
        let mut map = self.video.0.lock().unwrap();
        let id = match map.get(&key) {
            Some(t) if t.size == size && t.format == format => t.id,
            old => {
                if let Some(t) = old {
                    self.gl.delete_textures(&[t.id]);
                }
                let id = self.gl.gen_textures(1)[0];
                self.gl.bind_texture(gl::TEXTURE_RECTANGLE, id);
                self.gl.tex_parameter_i(gl::TEXTURE_RECTANGLE, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32);
                self.gl.tex_parameter_i(gl::TEXTURE_RECTANGLE, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32);
                self.gl.tex_image_2d(gl::TEXTURE_RECTANGLE, 0, internal as i32, size.width, size.height, 0, fmt, ty, None);
                map.insert(key, VideoTexture { id, size, format });
                id
            }
        };
        drop(map);
        self.gl.bind_texture(gl::TEXTURE_RECTANGLE, id);
        self.gl.tex_sub_image_2d(gl::TEXTURE_RECTANGLE, 0, 0, 0, size.width, size.height, fmt, ty, px);
        self.gl.bind_texture(gl::TEXTURE_RECTANGLE, 0);
        true
    }

    fn free_unused_video(&mut self) {
        if self.video_unused.is_empty() {
            return;
        }
        let mut map = self.video.0.lock().unwrap();
        let ids: Vec<u32> = self
            .video_unused
            .drain(..)
            .filter_map(|k| map.remove(&k))
            .map(|t| t.id)
            .collect();
        drop(map);
        if !ids.is_empty() {
            self.backend.make_current();
            self.gl.delete_textures(&ids);
        }
    }

    fn update(&mut self) {
        self.backend.make_current();
        self.renderer.as_mut().unwrap().update();
    }

    /// Renders the current frame. With `readback` (always for SWGL) the
    /// returned frame has its pixels; without, only its size (the picture
    /// stays in the framebuffer object, see `Session::compose`).
    fn render(&mut self, size: DeviceIntSize, readback: bool) -> Frame {
        let readback = readback || matches!(self.backend, Backend::Swgl(_));
        self.backend.make_current();
        // Partial present only redraws what changed between the last two
        // frames. A frame replaced before it was rendered (frames came faster
        // than we draw, or the document was not shown) takes its changes
        // with it, so then the whole window is drawn. Counted before
        // update(): every frame counted here is consumed by it; one published
        // in between is counted next time, which redraws everything then.
        let frames = self.published.swap(0, std::sync::atomic::Ordering::SeqCst);
        let mut full = frames != 1;
        if size != self.fb_size {
            full = true;
            self.fb = if readback { vec![0u32; size.area() as usize] } else { Vec::new() };
            self.fb_size = size;
            match &mut self.backend {
                Backend::Swgl(ctx) => {
                    ctx.init_default_framebuffer(0, 0, size.width, size.height, size.width * 4, self.fb.as_mut_ptr() as *mut _)
                }
                Backend::Gl { fbo, color, depth, .. } => {
                    use gleam::gl;
                    let g = &self.gl;
                    if *fbo != 0 {
                        g.delete_framebuffers(&[*fbo]);
                        g.delete_renderbuffers(&[*color, *depth]);
                    }
                    let rb = g.gen_renderbuffers(2);
                    (*color, *depth) = (rb[0], rb[1]);
                    g.bind_renderbuffer(gl::RENDERBUFFER, *color);
                    g.renderbuffer_storage(gl::RENDERBUFFER, gl::RGBA8, size.width, size.height);
                    g.bind_renderbuffer(gl::RENDERBUFFER, *depth);
                    g.renderbuffer_storage(gl::RENDERBUFFER, gl::DEPTH_COMPONENT24, size.width, size.height);
                    g.bind_renderbuffer(gl::RENDERBUFFER, 0);
                    *fbo = g.gen_framebuffers(1)[0];
                    g.bind_framebuffer(gl::FRAMEBUFFER, *fbo);
                    g.framebuffer_renderbuffer(gl::FRAMEBUFFER, gl::COLOR_ATTACHMENT0, gl::RENDERBUFFER, *color);
                    g.framebuffer_renderbuffer(gl::FRAMEBUFFER, gl::DEPTH_ATTACHMENT, gl::RENDERBUFFER, *depth);
                }
            }
        }
        // WebRender draws into the framebuffer bound when a frame starts.
        if let Backend::Gl { fbo, .. } = &self.backend {
            self.gl.bind_framebuffer(gleam::gl::FRAMEBUFFER, *fbo);
        }
        let t0 = std::time::Instant::now();
        let renderer = self.renderer.as_mut().unwrap();
        renderer.update();
        if full {
            renderer.force_redraw();
        }
        let t1 = std::time::Instant::now();
        let results = renderer.render(size, 0);
        if let Err(e) = &results {
            eprintln!("render error: {e:?}");
        }
        if readback && self.fb.len() != size.area() as usize {
            // Was presented directly until now.
            self.fb = vec![0u32; size.area() as usize];
            full = true;
        }
        match &self.backend {
            Backend::Swgl(_) => {
                self.gl.finish();
                // Mask alpha only in the dirty region(s) instead of scanning the entire frame.
                let full_rect = DeviceIntRect::from_size(size);
                let rects: &[DeviceIntRect] = match &results {
                    Ok(r) if !full && !r.dirty_rects.is_empty() => &r.dirty_rects,
                    _ => std::slice::from_ref(&full_rect),
                };
                let stride = size.width as usize;
                for r in rects {
                    let Some(r) = r.intersection(&full_rect) else { continue };
                    let (x0, x1) = (r.min.x as usize, r.max.x as usize);
                    for y in r.min.y..r.max.y {
                        let at = y as usize * stride;
                        for px in &mut self.fb[at + x0..at + x1] {
                            *px &= 0x00ff_ffff;
                        }
                    }
                }
            }
            Backend::Gl { .. } if !readback => {}
            Backend::Gl { fbo, .. } => {
                // Rows come top-down (surface_origin_is_top_left).
                let rects: Vec<DeviceIntRect> = match &results {
                    Ok(r) if !full => r.dirty_rects.clone(),
                    _ => vec![DeviceIntRect::from_size(size)],
                };
                self.gl.bind_framebuffer(gleam::gl::READ_FRAMEBUFFER, *fbo);
                for r in rects {
                    let Some(r) = r.intersection(&DeviceIntRect::from_size(size)) else { continue };
                    let px = self.gl.read_pixels(r.min.x, r.min.y, r.width(), r.height(), gleam::gl::BGRA, gleam::gl::UNSIGNED_BYTE);
                    let w = r.width() as usize;
                    for (row, y) in (r.min.y..r.max.y).enumerate() {
                        let src = &px[row * w * 4..(row + 1) * w * 4];
                        let at = y as usize * size.width as usize + r.min.x as usize;
                        for (d, s) in self.fb[at..at + w].iter_mut().zip(src.chunks_exact(4)) {
                            *d = u32::from_le_bytes([s[0], s[1], s[2], 0]);
                        }
                    }
                }
            }
        }
        self.free_unused_video();
        if std::env::var_os("FACET_PROFILE").is_some() {
            if let Ok(r) = &results {
                eprintln!(
                    "facet: update {:.1} ms render {:.1} ms, {} draw calls, {} color targets, upload {:.2} MB, dirty {:?}",
                    (t1 - t0).as_secs_f64() * 1e3,
                    t1.elapsed().as_secs_f64() * 1e3,
                    r.stats.total_draw_calls,
                    r.stats.color_target_count,
                    r.stats.texture_upload_mb,
                    r.dirty_rects
                );
            }
            use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
            static N: AtomicU64 = AtomicU64::new(0);
            static US: AtomicU64 = AtomicU64::new(0);
            let us = US.fetch_add(t0.elapsed().as_micros() as u64, Relaxed) + t0.elapsed().as_micros() as u64;
            if N.fetch_add(1, Relaxed) % 60 == 59 {
                eprintln!("facet: render avg {} ms ({}x{})", us / 60 / 1000, size.width, size.height);
                US.store(0, Relaxed);
            }
        }
        // BGRA8 with top byte cleared (0x00RRGGBB). Reuse a ping-pong buffer
        // when unshared to avoid multi-megabyte allocations every frame.
        let pixels = if readback {
            let slot = if Arc::strong_count(&self.out_pool[0]) == 1 {
                Some(&mut self.out_pool[0])
            } else if Arc::strong_count(&self.out_pool[1]) == 1 {
                Some(&mut self.out_pool[1])
            } else {
                None
            };
            if let Some(arc) = slot {
                let v = Arc::make_mut(arc);
                v.resize(self.fb.len(), 0);
                v.copy_from_slice(&self.fb);
                arc.clone()
            } else {
                Arc::new(self.fb.clone())
            }
        } else {
            Arc::new(Vec::new())
        };
        Frame { width: size.width as u32, height: size.height as u32, pixels }
    }

    /// The framebuffer object holding the last picture rendered, and its size.
    fn picture(&self) -> Option<(u32, DeviceIntSize)> {
        match &self.backend {
            Backend::Gl { fbo, .. } if *fbo != 0 => Some((*fbo, self.fb_size)),
            _ => None,
        }
    }
}

impl Drop for DocRenderer {
    fn drop(&mut self) {
        // Unregister from the (shared) render backend first and wait for it:
        // a backend still holding this window would send results to the
        // dropped renderer and panic.
        self.api.shut_down(true);
        self.backend.make_current();
        if let Some(r) = self.renderer.take() {
            r.deinit();
        }
        match &self.backend {
            Backend::Swgl(ctx) => ctx.destroy(),
            Backend::Gl { fbo, color, depth, .. } => {
                if *fbo != 0 {
                    self.gl.delete_framebuffers(&[*fbo]);
                    self.gl.delete_renderbuffers(&[*color, *depth]);
                }
            }
        }
    }
}

/// All documents of one browser, replayed.
pub struct Session {
    decoder: Decoder,
    docs: HashMap<DocumentId, DocRenderer>,
    views: HashMap<DocumentId, DeviceIntRect>,
    /// Record count at each document's latest record (recency for matching popups).
    activity: HashMap<DocumentId, u64>,
    tx: Sender<EngineMsg>,
    pub records: u64,
    /// Image keys (`image_key_u64`): owning document and latest descriptor.
    images: HashMap<u64, (DocumentId, ImageDescriptor)>,
    /// Latest record sequence number per document.
    seqs: HashMap<DocumentId, u64>,
    /// Render on the GPU (else SWGL).
    gpu: Option<Rc<gpu::Gpu>>,
    /// Hardware-blended overlay pipeline (avoids `glReadPixels` pipeline stalls).
    overlay_gl: Option<OverlayGl>,
    /// Separate GL overlay slots for window-space HUD widgets so each widget
    /// caches its own GPU texture independently.
    hud_gl: Vec<OverlayGl>,
}

impl Session {
    /// `tx` receives `EngineMsg::FrameReady` when a document can be rendered.
    pub fn new(tx: Sender<EngineMsg>) -> Self {
        Self::with_gpu(tx, None)
    }

    /// Renders on `gpu` (its context current on this thread), or SWGL.
    pub fn with_gpu(tx: Sender<EngineMsg>, gpu: Option<Rc<gpu::Gpu>>) -> Self {
        Session {
            gpu,
            overlay_gl: None,
            hud_gl: Vec::new(),
            decoder: Decoder::default(),
            docs: HashMap::new(),
            views: HashMap::new(),
            activity: HashMap::new(),
            tx,
            records: 0,
            images: HashMap::new(),
            seqs: HashMap::new(),
        }
    }

    pub fn apply(&mut self, rec: Record) {
        self.records += 1;
        let server_doc = rec.document_id;
        self.activity.insert(server_doc, self.records);
        self.seqs.insert(server_doc, rec.seq);
        for u in &rec.resource_updates {
            match u {
                ResourceUpdate::AddImage(a) => {
                    self.images.insert(image_key_u64(a.key), (server_doc, a.descriptor));
                }
                ResourceUpdate::UpdateImage(a) => {
                    self.images.insert(image_key_u64(a.key), (server_doc, a.descriptor));
                }
                ResourceUpdate::DeleteImage(k) => {
                    if let Some((doc, _)) = self.images.remove(&image_key_u64(*k)) {
                        if let Some(d) = self.docs.get_mut(&doc) {
                            d.video_unused.push(image_key_u64(*k));
                        }
                    }
                }
                _ => {}
            }
        }
        for op in &rec.scene_ops {
            if let SceneOp::SetDocumentView { device_rect } = op {
                self.views.insert(server_doc, *device_rect);
            }
        }
        if !self.docs.contains_key(&server_doc) {
            let size = self.views.get(&server_doc).map_or(DeviceIntSize::new(1920, 1080), |r| r.size());
            if std::env::var_os("FACET_DEBUG").is_some() { eprintln!("facet: new document {}:{} {}x{}", server_doc.namespace_id.0, server_doc.id, size.width, size.height); }
            let notifier = Notifier { tx: self.tx.clone(), doc: server_doc, published: Default::default() };
            self.docs.insert(server_doc, DocRenderer::new(size, notifier, self.decoder.tiles.clone(), self.gpu.clone()));
        }
        let txn = self.decoder.transaction(rec);
        let d = self.docs.get_mut(&server_doc).unwrap();
        let doc = d.doc;
        d.api.send_transaction(doc, txn);
        self.flush_scroll();
    }

    /// A wheel turn sent to the browser (`mode` 0: pixels, 1: lines):
    /// scrolls locally right away when the predictor knows how.
    pub fn wheel(&mut self, dx: f32, dy: f32, mode: usize) {
        self.decoder.scroll.wheel(dx, dy, mode, std::time::Instant::now());
        self.flush_scroll();
    }

    /// A keyboard scroll (PageUp/PageDown/Space/Arrows) in layout pixels.
    pub fn key_scroll(&mut self, dy: f32) {
        self.decoder.scroll.key_scroll(dy, std::time::Instant::now());
        self.flush_scroll();
    }

    /// Whether `scroll_tick` should be called (about every 50 ms).
    pub fn scroll_active(&self) -> bool {
        self.decoder.scroll.active()
    }

    /// Whether a smooth discrete-wheel animation is stepping (needs ~8 ms cadence).
    pub fn scroll_animating(&self) -> bool {
        self.decoder.scroll.animating()
    }

    pub fn scroll_tick(&mut self) {
        let rtt = std::time::Duration::from_millis(RTT_MS.load(std::sync::atomic::Ordering::Relaxed));
        self.decoder.scroll.tick(std::time::Instant::now(), rtt);
        self.flush_scroll();
    }

    /// Sends the predictor's offsets and renders the documents again.
    fn flush_scroll(&mut self) {
        let updates = self.decoder.scroll.take_updates();
        if updates.is_empty() {
            return;
        }
        let mut txns: HashMap<DocumentId, Transaction> = HashMap::new();
        for ((doc, id), o) in updates {
            txns.entry(doc).or_insert_with(Transaction::new).set_scroll_offsets(id, o);
        }
        for (doc, mut txn) in txns {
            let Some(d) = self.docs.get_mut(&doc) else { continue };
            txn.generate_frame(self.seqs.get(&doc).copied().unwrap_or(0), true, false, RenderReasons::TESTING);
            let wr_doc = d.doc;
            d.api.send_transaction(wr_doc, txn);
        }
    }

    /// Shows decoded video planes: updates their images in the documents
    /// that own them and renders those documents again. Planes whose image
    /// is gone or has another size are skipped.
    pub fn video(&mut self, planes: Vec<(u64, Arc<Vec<u8>>)>) {
        let mut txns: HashMap<DocumentId, Transaction> = HashMap::new();
        for (key, px) in planes {
            let Some(&(doc, mut descriptor)) = self.images.get(&key) else { continue };
            let Some(d) = self.docs.get_mut(&doc) else { continue };
            if px.len() != plane_len(&descriptor) || !d.upload_video(key, descriptor.size, descriptor.format, &px) {
                if std::env::var_os("FACET_DEBUG").is_some() {
                    eprintln!("facet: video plane {key:x}: {} bytes for {:?}", px.len(), descriptor);
                }
                continue;
            }
            descriptor.stride = None;
            descriptor.offset = 0;
            self.decoder.video.insert(key, (descriptor.size, descriptor.format));
            let image_key = ImageKey(IdNamespace((key >> 32) as u32), key as u32);
            let txn = txns.entry(doc).or_insert_with(Transaction::new);
            if self.decoder.external.insert(key) {
                // WebRender has it as an ordinary image: make it external.
                txn.delete_image(image_key);
                txn.add_image(image_key, descriptor, video_external(key), None);
            } else {
                txn.update_image(image_key, descriptor, video_external(key), &DirtyRect::All);
            }
        }
        for (doc, mut txn) in txns {
            let Some(d) = self.docs.get_mut(&doc) else { continue };
            txn.generate_frame(self.seqs.get(&doc).copied().unwrap_or(0), true, false, RenderReasons::TESTING);
            let wr_doc = d.doc;
            d.api.send_transaction(wr_doc, txn);
        }
    }

    /// Pixels for an image of the next record (see `EngineMsg::Image`).
    pub fn image(&mut self, key: u64, px: Arc<Vec<u8>>) {
        self.decoder.images.insert(key, px);
    }

    /// A font file the next records refer to by `id`.
    pub fn font(&mut self, id: u64, data: Arc<Vec<u8>>) {
        self.decoder.fonts.insert(id, data);
    }

    pub fn docs(&self) -> Vec<DocumentId> {
        self.docs.keys().copied().collect()
    }

    /// The browser window: the document with the largest view.
    pub fn main_doc(&self) -> Option<DocumentId> {
        self.views
            .iter()
            .filter(|(d, _)| self.docs.contains_key(d))
            .max_by_key(|(d, r)| (r.area(), std::cmp::Reverse((d.namespace_id.0, d.id))))
            .map(|(d, _)| *d)
    }

    pub fn view(&self, doc: DocumentId) -> Option<DeviceIntRect> {
        self.views.get(&doc).copied()
    }

    pub fn debug_views(&self) -> Vec<(DocumentId, DeviceIntRect, u64)> {
        self.views.iter().map(|(d, r)| (*d, *r, self.activity.get(d).copied().unwrap_or(0))).collect()
    }

    /// The most recently active non-main document whose view is `w` x `h`
    /// (within a pixel or two of rounding), skipping `taken`.
    pub fn find_popup_doc(&self, w: i32, h: i32, taken: &[DocumentId]) -> Option<DocumentId> {
        let main = self.main_doc();
        self.views
            .iter()
            .filter(|(d, r)| {
                Some(**d) != main
                    && !taken.contains(d)
                    && self.docs.contains_key(d)
                    && (r.width() - w).abs() <= 2
                    && (r.height() - h).abs() <= 2
            })
            .max_by_key(|(d, _)| self.activity.get(d).copied().unwrap_or(0))
            .map(|(d, _)| *d)
    }

    /// Renders `doc`'s current frame if `wanted`; otherwise only consumes
    /// the pending one.
    /// With `presents()` the frame carries no pixels: see `compose`.
    pub fn frame_ready(&mut self, doc: DocumentId, wanted: bool) -> Option<Frame> {
        let presents = self.presents();
        let size = self.views.get(&doc).map(|r| r.size());
        let d = self.docs.get_mut(&doc)?;
        match size {
            Some(size) if wanted && !size.is_empty() => Some(d.render(size, !presents)),
            _ => {
                d.update();
                None
            }
        }
    }
}

/// Something the client draws over the browser's picture (e.g. typing it
/// echoes before the page does): premultiplied 0xAARRGGBB pixels, top-down,
/// with the top-left corner at (`x`, `y`) in the browser's window pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u32>,
}

/// `src` (premultiplied 0xAARRGGBB) over `dst` (0x..RRGGBB).
pub fn blend_premultiplied(src: u32, dst: u32) -> u32 {
    let a = src >> 24;
    if a == 0 {
        return dst;
    }
    let ch = |s: u32, d: u32| (s + (d * (255 - a) + 127) / 255).min(255);
    ch((src >> 16) & 0xff, (dst >> 16) & 0xff) << 16 | ch((src >> 8) & 0xff, (dst >> 8) & 0xff) << 8 | ch(src & 0xff, dst & 0xff)
}

/// Where a document's picture goes in the window: its top-left corner at
/// `(ox, oy)`, scaled by `scale` (≤ 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub scale: f64,
    pub ox: f64,
    pub oy: f64,
}

impl Session {
    /// The GPU draws the window itself (`compose`), without reading
    /// pictures back.
    pub fn presents(&self) -> bool {
        self.gpu.as_ref().is_some_and(|g| g.presents())
    }

    /// Reads back the latest rendered main document FBO on demand (for
    /// screenshots in direct GPU mode where frames are not copied to CPU).
    pub fn snapshot(&self, main: DocumentId) -> Option<Frame> {
        let gpu = self.gpu.as_ref()?;
        let (fbo, size) = self.docs.get(&main)?.picture()?;
        if size.width <= 0 || size.height <= 0 {
            return None;
        }
        let g = &gpu.gl;
        g.bind_framebuffer(gleam::gl::READ_FRAMEBUFFER, fbo);
        let px = g.read_pixels(0, 0, size.width, size.height, gleam::gl::BGRA, gleam::gl::UNSIGNED_BYTE);
        g.bind_framebuffer(gleam::gl::READ_FRAMEBUFFER, 0);
        let mut pixels = Vec::with_capacity((size.width as usize) * (size.height as usize));
        for s in px.chunks_exact(4) {
            pixels.push(u32::from_le_bytes([s[0], s[1], s[2], 0]));
        }
        Some(Frame { width: size.width as u32, height: size.height as u32, pixels: Arc::new(pixels) })
    }

    /// Draws the window (`w`x`h`, filled with `background`, 0xRRGGBB): the
    /// last rendered picture of `main` at `place`, with `popups` (document,
    /// x, y in `main`'s pixels) over it, clipped to it; then presents it.
    pub fn compose(
        &mut self,
        w: u32,
        h: u32,
        background: u32,
        main: Option<DocumentId>,
        place: Place,
        popups: &[(DocumentId, i32, i32)],
        overlay: Option<&Overlay>,
        hud: &[Overlay],
    ) -> Result<(), String> {
        use gleam::gl;
        let Some(gpu) = self.gpu.clone().filter(|g| g.presents()) else { return Ok(()) };
        if w == 0 || h == 0 {
            return Ok(());
        }
        let g = &gpu.gl;
        gpu.size_window(w, h);
        g.bind_framebuffer(gl::FRAMEBUFFER, 0);
        g.disable(gl::SCISSOR_TEST);
        g.color_mask(true, true, true, true);
        g.viewport(0, 0, w as i32, h as i32);
        let base = main.and_then(|m| self.docs.get(&m)).and_then(|d| d.picture());
        let wh = h as i32;
        let to_window = |x: i32, y: i32| {
            ((place.ox + x as f64 * place.scale).round() as i32, wh - (place.oy + y as f64 * place.scale).round() as i32)
        };
        let covers_window = base.is_some_and(|(_, size)| {
            let (d0, d1) = (to_window(0, 0), to_window(size.width, size.height));
            d0.0 <= 0 && d1.0 >= w as i32 && d1.1 <= 0 && d0.1 >= wh
        });
        if !covers_window {
            let c = |shift: u32| ((background >> shift) & 0xff) as f32 / 255.0;
            g.clear_color(c(16), c(8), c(0), 1.0);
            g.clear(gl::COLOR_BUFFER_BIT);
        }
        if let Some((fbo, size)) = base {
            let filter = if (place.scale - 1.0).abs() > 1e-4 { gl::LINEAR } else { gl::NEAREST };
            let blit = |fbo: u32, src: (i32, i32, i32, i32), at: (i32, i32)| {
                // `src` in the picture; `at`: where its (0, 0) is in `main`.
                let (d0, d1) = (to_window(at.0 + src.0, at.1 + src.1), to_window(at.0 + src.2, at.1 + src.3));
                g.bind_framebuffer(gl::READ_FRAMEBUFFER, fbo);
                g.bind_framebuffer(gl::DRAW_FRAMEBUFFER, 0);
                g.blit_framebuffer(src.0, src.1, src.2, src.3, d0.0, d0.1, d1.0, d1.1, gl::COLOR_BUFFER_BIT, filter);
            };
            blit(fbo, (0, 0, size.width, size.height), (0, 0));
            for &(doc, x, y) in popups {
                let Some((pfbo, ps)) = self.docs.get(&doc).and_then(|d| d.picture()) else { continue };
                let (x0, y0) = (x.max(0), y.max(0));
                let (x1, y1) = ((x + ps.width).min(size.width), (y + ps.height).min(size.height));
                if x0 < x1 && y0 < y1 {
                    blit(pfbo, (x0 - x, y0 - y, x1 - x, y1 - y), (x, y));
                }
            }
            g.bind_framebuffer(gl::FRAMEBUFFER, 0);
            if let Some(o) = overlay {
                let gl_pipe = self.overlay_gl.get_or_insert_with(|| OverlayGl::new(g));
                let ox = place.ox + o.x as f64 * place.scale;
                let oy = place.oy + o.y as f64 * place.scale;
                let ow = o.w as f64 * place.scale;
                let oh = o.h as f64 * place.scale;
                gl_pipe.draw(g, w as f32, h as f32, o, ox as f32, oy as f32, ow as f32, oh as f32);
            }
        }
        if !hud.is_empty() {
            g.bind_framebuffer(gl::FRAMEBUFFER, 0);
            while self.hud_gl.len() < hud.len() {
                self.hud_gl.push(OverlayGl::new(g));
            }
            for (gl_pipe, o) in self.hud_gl.iter_mut().zip(hud.iter()) {
                gl_pipe.draw(g, w as f32, h as f32, o, o.x as f32, o.y as f32, o.w as f32, o.h as f32);
            }
        }
        gpu.swap()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(gpu) = &self.gpu {
            if let Some(ov) = self.overlay_gl.take() {
                ov.destroy(&gpu.gl);
            }
            for ov in self.hud_gl.drain(..) {
                ov.destroy(&gpu.gl);
            }
        }
    }
}

/// Persistent GL 3.2 hardware-blended quad for drawing `Overlay` directly
/// over framebuffer 0 with premultiplied alpha — zero `glReadPixels` stalls
/// and zero per-frame texture/FBO allocations.
struct OverlayGl {
    program: u32,
    vao: u32,
    tex: u32,
    u_rect: i32,
    tex_size: (u32, u32),
    uploaded: Option<(u32, u32, Vec<u32>)>,
}

impl OverlayGl {
    fn new(g: &Rc<dyn gleam::gl::Gl>) -> Self {
        use gleam::gl;
        let compile = |kind: u32, src: &str| {
            let s = g.create_shader(kind);
            g.shader_source(s, &[src.as_bytes()]);
            g.compile_shader(s);
            s
        };
        let vs = compile(
            gl::VERTEX_SHADER,
            "#version 150\n\
             uniform vec4 u_rect;\n\
             out vec2 v_uv;\n\
             void main() {\n\
                 vec2 p = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));\n\
                 gl_Position = vec4(mix(u_rect.x, u_rect.z, p.x), mix(u_rect.y, u_rect.w, p.y), 0.0, 1.0);\n\
                 v_uv = vec2(p.x, 1.0 - p.y);\n\
             }\n",
        );
        let fs = compile(
            gl::FRAGMENT_SHADER,
            "#version 150\n\
             uniform sampler2D u_tex;\n\
             in vec2 v_uv;\n\
             out vec4 o_color;\n\
             void main() {\n\
                 o_color = texture(u_tex, v_uv);\n\
             }\n",
        );
        let program = g.create_program();
        g.attach_shader(program, vs);
        g.attach_shader(program, fs);
        g.link_program(program);
        g.delete_shader(vs);
        g.delete_shader(fs);
        let u_rect = g.get_uniform_location(program, "u_rect");
        let u_tex = g.get_uniform_location(program, "u_tex");
        g.use_program(program);
        g.uniform_1i(u_tex, 0);
        g.use_program(0);
        let vao = g.gen_vertex_arrays(1)[0];
        let tex = g.gen_textures(1)[0];
        g.bind_texture(gl::TEXTURE_2D, tex);
        g.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32);
        g.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);
        g.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32);
        g.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32);
        g.bind_texture(gl::TEXTURE_2D, 0);
        OverlayGl { program, vao, tex, u_rect, tex_size: (0, 0), uploaded: None }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(&mut self, g: &Rc<dyn gleam::gl::Gl>, w: f32, h: f32, o: &Overlay, x: f32, y: f32, ow: f32, oh: f32) {
        use gleam::gl;
        if o.w == 0 || o.h == 0 || ow <= 0.0 || oh <= 0.0 || w <= 0.0 || h <= 0.0 {
            return;
        }
        g.active_texture(gl::TEXTURE0);
        g.bind_texture(gl::TEXTURE_2D, self.tex);
        let changed = self.uploaded.as_ref().is_none_or(|(uw, uh, up)| *uw != o.w || *uh != o.h || *up != o.pixels);
        if changed {
            // Safety: `o.pixels` is little-endian 0xAARRGGBB = BGRA byte order.
            let bytes = unsafe {
                std::slice::from_raw_parts(o.pixels.as_ptr() as *const u8, o.pixels.len() * std::mem::size_of::<u32>())
            };
            g.pixel_store_i(gl::UNPACK_ALIGNMENT, 4);
            if self.tex_size != (o.w, o.h) {
                g.tex_image_2d(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, o.w as i32, o.h as i32, 0, gl::BGRA, gl::UNSIGNED_BYTE, Some(bytes));
                self.tex_size = (o.w, o.h);
            } else {
                g.tex_sub_image_2d(gl::TEXTURE_2D, 0, 0, 0, o.w as i32, o.h as i32, gl::BGRA, gl::UNSIGNED_BYTE, bytes);
            }
            self.uploaded = Some((o.w, o.h, o.pixels.clone()));
        }
        // Convert top-down window pixels to NDC (-1..1, bottom-up).
        let x0 = (x / w) * 2.0 - 1.0;
        let x1 = ((x + ow) / w) * 2.0 - 1.0;
        let y_top = 1.0 - (y / h) * 2.0;
        let y_bot = 1.0 - ((y + oh) / h) * 2.0;
        g.disable(gl::DEPTH_TEST);
        g.enable(gl::BLEND);
        g.blend_func_separate(gl::ONE, gl::ONE_MINUS_SRC_ALPHA, gl::ONE, gl::ONE_MINUS_SRC_ALPHA);
        g.use_program(self.program);
        g.uniform_4f(self.u_rect, x0, y_bot, x1, y_top);
        g.bind_vertex_array(self.vao);
        g.draw_arrays(gl::TRIANGLE_STRIP, 0, 4);
        g.bind_vertex_array(0);
        g.use_program(0);
        g.disable(gl::BLEND);
        g.bind_texture(gl::TEXTURE_2D, 0);
    }

    fn destroy(self, g: &Rc<dyn gleam::gl::Gl>) {
        g.delete_textures(&[self.tex]);
        g.delete_vertex_arrays(&[self.vao]);
        g.delete_program(self.program);
    }
}

#[cfg(test)]
mod tile_tests {
    use super::*;

    fn params(w: i32, h: i32) -> BlobImageParams {
        BlobImageParams {
            request: BlobImageRequest {
                key: BlobImageKey(ImageKey::new(IdNamespace(1), 1)),
                tile: TileOffset::new(0, 0),
            },
            descriptor: BlobImageDescriptor {
                rect: LayoutIntRect::from_origin_and_size(LayoutIntPoint::new(40, 8), LayoutIntSize::new(w, h)),
                format: ImageFormat::BGRA8,
            },
            dirty_rect: DirtyRect::All,
        }
    }

    #[test]
    fn matching_tile_is_kept() {
        let data = Arc::new(vec![7u8; 20 * 17 * 4]);
        let rect = DeviceIntRect::from_origin_and_size(DeviceIntPoint::new(2, 3), DeviceIntSize::new(5, 5));
        let out = fit_tile(&params(20, 17), rect, data.clone());
        assert_eq!(out.rasterized_rect, rect);
        assert!(Arc::ptr_eq(&out.data, &data));
    }

    #[test]
    fn tile_for_an_older_size_is_refitted() {
        // The browser drew 19x17; WebRender now asks for 20x17.
        let data = Arc::new(vec![9u8; 19 * 17 * 4]);
        let rect = DeviceIntRect::from_size(DeviceIntSize::new(19, 17));
        let out = fit_tile(&params(20, 17), rect, data);
        assert_eq!(out.data.len(), 20 * 17 * 4);
        assert_eq!(out.rasterized_rect, DeviceIntRect::from_size(DeviceIntSize::new(20, 17)));
        assert_eq!(&out.data[..19 * 4], &[9u8; 19 * 4][..]);
        assert_eq!(&out.data[19 * 4..20 * 4], &[0u8; 4][..]);
        // A bigger old tile is cropped.
        let big = fit_tile(&params(10, 10), DeviceIntRect::from_size(DeviceIntSize::new(12, 12)), Arc::new(vec![1u8; 12 * 12 * 4]));
        assert_eq!(big.data.len(), 10 * 10 * 4);
    }
}
