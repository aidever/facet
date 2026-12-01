/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Rendering side of NVR: turns `webrender::nvr::Record`s recorded in the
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

/// Server -> client frame kinds (see nvr-server).
pub const KIND_RECORD: u8 = 0;
pub const KIND_EVENT: u8 = 1;

pub fn read_magic(r: &mut impl Read) -> io::Result<()> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not an NVR stream, or one from a different version (rebuild browser, server and client together)",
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
    if std::env::var_os("NVR_DEBUG").is_some() {
        eprintln!("nvr: blob tile {rect:?} ({} bytes) refitted to {w}x{h}", data.len());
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
        None => eprintln!("nvr: {s}"),
    }
}

/// Stateful record -> transaction conversion (font table, blob tile queue).
#[derive(Default)]
pub struct Decoder {
    fonts: HashMap<u64, Arc<Vec<u8>>>,
    pub tiles: BlobTiles,
    /// (font id, face index) pairs already checked against the local font
    /// rasterizer, and how many loaded / failed.
    checked_fonts: std::collections::HashSet<(u64, u32)>,
    fonts_ok: usize,
    fonts_failed: usize,
    logged_flags: bool,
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

impl Decoder {
    pub fn transaction(&mut self, rec: Record) -> Transaction {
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
                    ResourceUpdate::AddFont(AddFont::Raw(key, bytes, index)) => {
                        let id = font_refs.get(&key).copied();
                        let bytes = id.and_then(|id| self.fonts.get(&id)).cloned().unwrap_or(bytes);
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
                        a.data = image_data(&mut a.descriptor, a.data);
                        ResourceUpdate::AddImage(a)
                    }
                    ResourceUpdate::UpdateImage(mut a) => {
                        a.data = image_data(&mut a.descriptor, a.data);
                        ResourceUpdate::UpdateImage(a)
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
                FrameOp::SetScrollOffsets(id, o) => txn.set_scroll_offsets(id, o),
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
        txn
    }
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
            if std::env::var_os("NVR_DEBUG").is_some() {
                eprintln!(
                    "nvr: short image data: {} bytes for {w}x{h} stride {stride} offset {offset}; repacking",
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
    Event(String),
    /// A browser document (server-side id) has a frame ready to render.
    FrameReady(DocumentId),
    Closed(Option<String>),
}

struct Notifier {
    tx: Sender<EngineMsg>,
    doc: DocumentId,
}

impl RenderNotifier for Notifier {
    fn clone(&self) -> Box<dyn RenderNotifier> {
        Box::new(Notifier { tx: self.tx.clone(), doc: self.doc })
    }
    fn wake_up(&self, _composite_needed: bool) {}
    fn new_frame_ready(&self, _: DocumentId, _: FramePublishId, _: &FrameReadyParams) {
        let _ = self.tx.send(EngineMsg::FrameReady(self.doc));
    }
}

/// A rendered frame: top-down rows of 0x00RRGGBB.
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

/// One browser document mirrored by a WebRender instance on SWGL.
struct DocRenderer {
    ctx: swgl::Context,
    gl: Rc<dyn gleam::gl::Gl>,
    renderer: Option<webrender::Renderer>,
    api: RenderApi,
    doc: DocumentId,
    fb: Vec<u32>,
    fb_size: DeviceIntSize,
}

impl DocRenderer {
    fn new(size: DeviceIntSize, notifier: Notifier, tiles: BlobTiles) -> Self {
        let ctx = swgl::Context::create();
        ctx.make_current();
        let gl: Rc<dyn gleam::gl::Gl> = Rc::new(ctx);
        let opts = webrender::WebRenderOptions {
            blob_image_handler: Some(Box::new(BlobReplay(tiles))),
            clear_caches_with_quads: false,
            allow_advanced_blend_equation: true,
            surface_origin_is_top_left: true,
            clear_color: ColorF::WHITE,
            enable_subpixel_aa: subpixel_text(),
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
        DocRenderer { ctx, gl, renderer: Some(renderer), api, doc, fb: Vec::new(), fb_size: DeviceIntSize::zero() }
    }

    fn update(&mut self) {
        self.ctx.make_current();
        self.renderer.as_mut().unwrap().update();
    }

    fn render(&mut self, size: DeviceIntSize) -> Frame {
        self.ctx.make_current();
        if size != self.fb_size {
            self.fb = vec![0u32; size.area() as usize];
            self.fb_size = size;
            self.ctx.init_default_framebuffer(0, 0, size.width, size.height, size.width * 4, self.fb.as_mut_ptr() as *mut _);
        }
        let renderer = self.renderer.as_mut().unwrap();
        renderer.update();
        if let Err(e) = renderer.render(size, 0) {
            eprintln!("render error: {e:?}");
        }
        self.gl.finish();
        // SWGL writes BGRA8, i.e. 0xAARRGGBB little-endian words.
        Frame {
            width: size.width as u32,
            height: size.height as u32,
            pixels: self.fb.iter().map(|p| p & 0x00ff_ffff).collect(),
        }
    }
}

impl Drop for DocRenderer {
    fn drop(&mut self) {
        // Unregister from the (shared) render backend first and wait for it:
        // a backend still holding this window would send results to the
        // dropped renderer and panic.
        self.api.shut_down(true);
        self.ctx.make_current();
        if let Some(r) = self.renderer.take() {
            r.deinit();
        }
        self.ctx.destroy();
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
}

impl Session {
    /// `tx` receives `EngineMsg::FrameReady` when a document can be rendered.
    pub fn new(tx: Sender<EngineMsg>) -> Self {
        Session {
            decoder: Decoder::default(),
            docs: HashMap::new(),
            views: HashMap::new(),
            activity: HashMap::new(),
            tx,
            records: 0,
        }
    }

    pub fn apply(&mut self, rec: Record) {
        self.records += 1;
        let server_doc = rec.document_id;
        self.activity.insert(server_doc, self.records);
        for op in &rec.scene_ops {
            if let SceneOp::SetDocumentView { device_rect } = op {
                self.views.insert(server_doc, *device_rect);
            }
        }
        if !self.docs.contains_key(&server_doc) {
            let size = self.views.get(&server_doc).map_or(DeviceIntSize::new(1920, 1080), |r| r.size());
            if std::env::var_os("NVR_DEBUG").is_some() { eprintln!("nvr: new document {}:{} {}x{}", server_doc.namespace_id.0, server_doc.id, size.width, size.height); }
            let notifier = Notifier { tx: self.tx.clone(), doc: server_doc };
            self.docs.insert(server_doc, DocRenderer::new(size, notifier, self.decoder.tiles.clone()));
        }
        let txn = self.decoder.transaction(rec);
        let d = self.docs.get_mut(&server_doc).unwrap();
        let doc = d.doc;
        d.api.send_transaction(doc, txn);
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
    pub fn frame_ready(&mut self, doc: DocumentId, wanted: bool) -> Option<Frame> {
        let size = self.views.get(&doc).map(|r| r.size());
        let d = self.docs.get_mut(&doc)?;
        match size {
            Some(size) if wanted && !size.is_empty() => Some(d.render(size)),
            _ => {
                d.update();
                None
            }
        }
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
