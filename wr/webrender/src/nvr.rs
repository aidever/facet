/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! NVR (network vector rendering) transaction recorder.
//!
//! When `MOZ_NVR_PIPE` (a FIFO to write to) or `MOZ_NVR_DUMP_DIR`
//! (a directory to write `nvr-<pid>.bin` into) is set, every transaction sent
//! through `RenderApi::send_transaction` is also serialized, so that a
//! standalone WebRender built from the same source can render what this
//! process renders, on another machine.
//!
//! Stream: `MAGIC`, then per transaction a little-endian `u32` length followed
//! (video planes: the length has `VIDEO_FLAG` set and a `VideoPlane` follows)
//! by a bincode-encoded `Record`. Display lists travel as their raw payload
//! plus the bincode interner delta (what `BuiltDisplayList::from_data` takes),
//! so records must be replayed in order from the start of the stream.
//!
//! What the replaying side cannot reproduce is resolved here:
//! - blob images are rasterized by the embedder's rasterizer right away and the
//!   resulting tiles travel in `Record::blob_tiles`, in request order; the blob
//!   commands themselves are dropped;
//! - external images are read back through the embedder's reader (see
//!   `set_external_image_reader`) and sent as raw pixels, except the planes
//!   of video frames: those leave the record (it keeps a neutral placeholder
//!   per image key) and follow it as separate `VideoPlane` messages, which
//!   the server encodes as a video stream (see `VIDEO_FLAG`);
//! - input: before a record whose transaction shows the result of input
//!   events (see `note_input`), a message with `INPUT_FLAG` set in its
//!   length word gives the newest such event's time (u64 LE, wall-clock ns);
//! - font files are sent once in `Record::font_blobs` and referenced by id;
//!   platform font options are dropped because their layout differs per OS
//!   and the receiver rasterizes glyphs with its own platform's backend.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::api::{BlobImageRequest, BlobTilePool, BuiltDisplayList, BuiltDisplayListDescriptor};
use crate::api::{DisplayListPayload, DocumentId, DynamicProperties, Epoch, ExternalImageId};
use crate::api::{ExternalScrollId, FontInstanceKey, FontInstanceOptions, FontKey, FontVariation};
use crate::api::{IdNamespace, ImageData, ImageDescriptor, ImageKey, PipelineId};
use crate::api::{PropertyBindingId, PropertyValue, QualitySettings, SampledScrollOffset};
use crate::api::units::{DeviceIntRect, LayoutTransform};
use crate::render_api::{AddFont, FrameMsg, ResourceUpdate, SceneMsg, TransactionMsg};

/// File / stream header; bump the last byte whenever `Record` changes shape.
pub const MAGIC: &[u8; 8] = b"WRNVR\0\0\x03";

#[derive(Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    pub time_ns: u64,
    pub document_id: DocumentId,
    pub scene_ops: Vec<SceneOp>,
    pub frame_ops: Vec<FrameOp>,
    pub resource_updates: Vec<ResourceUpdate>,
    /// Font files first used by this record: (id, bytes).
    pub font_blobs: Vec<(u64, Vec<u8>)>,
    /// `AddFont::Raw` entries in `resource_updates` carry no bytes; this maps
    /// their key to a font blob id.
    pub font_refs: Vec<(FontKey, u64)>,
    /// Blob tiles rasterized for this transaction, in request order.
    pub blob_tiles: Vec<BlobTile>,
    pub generate_frame: bool,
    pub invalidate_rendered_frame: bool,
}

#[derive(Serialize, Deserialize)]
pub struct BlobTile {
    pub request: BlobImageRequest,
    /// Rasterized area relative to the tile; empty with no data on failure.
    pub rect: DeviceIntRect,
    pub data: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
pub struct DisplayListData {
    pub items_data: Vec<u8>,
    pub spatial_tree: Vec<u8>,
    pub interner_delta: Vec<u8>,
    pub descriptor: BuiltDisplayListDescriptor,
}

impl DisplayListData {
    fn capture(dl: &BuiltDisplayList) -> Self {
        DisplayListData {
            items_data: dl.items_data().to_vec(),
            spatial_tree: dl.spatial_tree_data().to_vec(),
            interner_delta: bincode::serialize(dl.delta()).expect("encode interner delta"),
            descriptor: *dl.descriptor(),
        }
    }

    pub fn into_display_list(self) -> BuiltDisplayList {
        BuiltDisplayList::from_data(
            DisplayListPayload {
                items_data: self.items_data,
                spatial_tree: self.spatial_tree,
                interner_delta: self.interner_delta,
            },
            self.descriptor,
        )
    }
}

#[derive(Serialize, Deserialize)]
pub enum SceneOp {
    UpdateEpoch(PipelineId, Epoch),
    SetRootPipeline(PipelineId),
    RemovePipeline(PipelineId),
    SetDisplayList {
        display_list: DisplayListData,
        epoch: Epoch,
        pipeline_id: PipelineId,
        namespace: IdNamespace,
    },
    RenderOffscreen(PipelineId),
    SetDocumentView { device_rect: DeviceIntRect },
    SetQualitySettings(QualitySettings),
}

/// Frame ops that only carry a reply channel (hit tests) or debug data
/// (minimap) are not recorded: they do not change what is drawn.
#[derive(Serialize, Deserialize)]
pub enum FrameOp {
    UpdateEpoch(PipelineId, Epoch),
    SetScrollOffsets(ExternalScrollId, Vec<SampledScrollOffset>),
    ResetDynamicProperties,
    AppendDynamicProperties(DynamicProperties),
    AppendDynamicTransformProperties(Vec<PropertyValue<LayoutTransform>>),
    SetIsTransformAsyncZooming(bool, PropertyBindingId),
}

/// Pixels of one channel (plane) of an external image.
pub struct ExternalPixels {
    pub bytes: Vec<u8>,
    pub stride: i32,
    pub width: i32,
    pub height: i32,
    /// Planes of the whole image: more than one for a YUV video frame.
    pub plane_count: u8,
    /// Bytes per sample: 1, or 2 for high bit depth video.
    pub sample_bytes: u8,
}

/// Reads an external image's channel.
pub type ExternalImageReader = fn(ExternalImageId, u8) -> Option<ExternalPixels>;

/// Set in a stream length word: the message is a `VideoPlane`, not a
/// `Record`.
pub const VIDEO_FLAG: u32 = 0x8000_0000;

/// One plane of a video frame, written after the record that updates its
/// image key. Fixed little-endian layout so the server can read it without
/// WebRender: key u64 (namespace << 32 | key), external image id u64,
/// channel u8, plane count u8, sample bytes u8, 0 u8, width u32, height u32,
/// then `height` tight rows of `width` texels (1 or 2 samples of `sample
/// bytes` each).
pub struct VideoPlane {
    pub key: ImageKey,
    pub external_id: u64,
    pub channel: u8,
    pub plane_count: u8,
    pub sample_bytes: u8,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub const VIDEO_PLANE_HEADER: usize = 28;

/// Set in a stream length word: the message is an input time (8 bytes, u64
/// LE wall-clock ns), and the next record shows that input's result.
pub const INPUT_FLAG: u32 = 0x4000_0000;

/// The newest input not yet written out (0: none).
static INPUT_NS: AtomicU64 = AtomicU64::new(0);

/// The embedder's compositor got a paint that follows input made at
/// `wall_ns` (Gecko: an eNvrInput composition payload). The next recorded
/// transaction carries it.
pub fn note_input(wall_ns: u64) {
    INPUT_NS.fetch_max(wall_ns, Ordering::Relaxed);
}

impl VideoPlane {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VIDEO_PLANE_HEADER + self.data.len());
        out.extend_from_slice(&(((self.key.0 .0 as u64) << 32) | self.key.1 as u64).to_le_bytes());
        out.extend_from_slice(&self.external_id.to_le_bytes());
        out.extend_from_slice(&[self.channel, self.plane_count, self.sample_bytes, 0]);
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.data);
        out
    }
}

/// Neutral (black) content for a video plane's image until the client has
/// decoded a frame: luma 16, chroma 128 (scaled for 16-bit samples).
pub fn video_placeholder(descriptor: &ImageDescriptor, channel: u8) -> Vec<u8> {
    let (w, h) = (descriptor.size.width.max(0) as usize, descriptor.size.height.max(0) as usize);
    let bpp = descriptor.format.bytes_per_pixel() as usize;
    let mut out = vec![0u8; w * h * bpp];
    let luma = channel == 0;
    match bpp {
        2 => {
            // R16 (10/12-bit video) or RG8 (interleaved chroma).
            let v: [u8; 2] = if descriptor.format == crate::api::ImageFormat::RG8 {
                [128, 128]
            } else {
                (if luma { 16u16 << 2 } else { 128 << 2 }).to_le_bytes()
            };
            for px in out.chunks_exact_mut(2) {
                px.copy_from_slice(&v);
            }
        }
        _ => out.fill(if luma { 16 } else { 128 }),
    }
    out
}

static EXTERNAL_IMAGE_READER: OnceLock<ExternalImageReader> = OnceLock::new();

/// Lets the embedder resolve external images, which otherwise only exist in
/// its own memory.
pub fn set_external_image_reader(reader: ExternalImageReader) {
    let _ = EXTERNAL_IMAGE_READER.set(reader);
}

static SUBPIXEL_TEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Replay side only (never set in the browser): render text the browser
/// marked grayscale with subpixel AA, as a Windows browser would. The browser
/// decides per text item from its own (Linux) font settings; WebRender still
/// falls back to grayscale where the background is not opaque.
pub fn set_subpixel_text(on: bool) {
    SUBPIXEL_TEXT.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn subpixel_text() -> bool {
    SUBPIXEL_TEXT.load(std::sync::atomic::Ordering::Relaxed)
}

enum FontSource {
    Path(PathBuf),
    /// Keyed by the address of the shared bytes; the `Arc` is kept so the
    /// address cannot be reused by another font.
    Bytes(usize),
}

struct Recorder {
    /// Image keys of video planes and the descriptor last recorded for them.
    video_keys: HashMap<ImageKey, ImageDescriptor>,
    /// Video planes to write after the current record.
    video_out: Vec<VideoPlane>,
    out: Option<BufWriter<Box<dyn Write + Send>>>,
    seq: u64,
    font_ids: HashMap<PathBuf, u64>,
    raw_font_ids: HashMap<usize, (u64, Arc<Vec<u8>>)>,
    next_font_id: u64,
}

static RECORDER: OnceLock<Option<Mutex<Recorder>>> = OnceLock::new();

fn open_output() -> Option<Box<dyn Write + Send>> {
    // A FIFO created by nvr-server. Gecko's rust code may not use sockets
    // (check_networking), and a pipe needs nothing but write().
    if let Some(pipe) = std::env::var_os("MOZ_NVR_PIPE") {
        return match std::fs::OpenOptions::new().write(true).open(&pipe) {
            Ok(file) => {
                warn!("NVR: streaming transactions to {:?}", pipe);
                Some(Box::new(file))
            }
            Err(e) => {
                error!("NVR: cannot open {:?}: {}", pipe, e);
                None
            }
        };
    }
    let dir = std::env::var_os("MOZ_NVR_DUMP_DIR")?;
    let path = PathBuf::from(dir).join(format!("nvr-{}.bin", std::process::id()));
    match File::create(&path) {
        Ok(file) => {
            warn!("NVR: recording transactions to {:?}", path);
            Some(Box::new(file))
        }
        Err(e) => {
            error!("NVR: cannot create {:?}: {}", path, e);
            None
        }
    }
}

fn recorder() -> Option<&'static Mutex<Recorder>> {
    RECORDER
        .get_or_init(|| {
            let mut out = BufWriter::with_capacity(1 << 20, open_output()?);
            out.write_all(MAGIC).ok()?;
            Some(Mutex::new(Recorder {
                video_keys: HashMap::new(),
                video_out: Vec::new(),
                out: Some(out),
                seq: 0,
                font_ids: HashMap::new(),
                raw_font_ids: HashMap::new(),
                next_font_id: 1,
            }))
        })
        .as_ref()
}

fn scene_op(op: &SceneMsg) -> SceneOp {
    match op {
        SceneMsg::UpdateEpoch(p, e) => SceneOp::UpdateEpoch(*p, *e),
        SceneMsg::SetRootPipeline(p) => SceneOp::SetRootPipeline(*p),
        SceneMsg::RemovePipeline(p) => SceneOp::RemovePipeline(*p),
        SceneMsg::SetDisplayList { display_list, epoch, pipeline_id, namespace } => SceneOp::SetDisplayList {
            display_list: DisplayListData::capture(display_list),
            epoch: *epoch,
            pipeline_id: *pipeline_id,
            namespace: *namespace,
        },
        SceneMsg::RenderOffscreen(p) => SceneOp::RenderOffscreen(*p),
        SceneMsg::SetDocumentView { device_rect } => SceneOp::SetDocumentView { device_rect: *device_rect },
        SceneMsg::SetQualitySettings { settings } => SceneOp::SetQualitySettings(*settings),
    }
}

fn frame_op(op: &FrameMsg) -> Option<FrameOp> {
    Some(match op {
        FrameMsg::UpdateEpoch(p, e) => FrameOp::UpdateEpoch(*p, *e),
        FrameMsg::SetScrollOffsets(id, offsets) => FrameOp::SetScrollOffsets(*id, offsets.clone()),
        FrameMsg::ResetDynamicProperties => FrameOp::ResetDynamicProperties,
        FrameMsg::AppendDynamicProperties(p) => FrameOp::AppendDynamicProperties(p.clone()),
        FrameMsg::AppendDynamicTransformProperties(t) => FrameOp::AppendDynamicTransformProperties(t.clone()),
        FrameMsg::SetIsTransformAsyncZooming(z, id) => FrameOp::SetIsTransformAsyncZooming(*z, *id),
        FrameMsg::HitTest(..) | FrameMsg::RequestHitTester(..) | FrameMsg::SetMinimapData(..) => return None,
    })
}

/// What to record for an image's data.
enum Resolved {
    Data(ImageData),
    /// A video plane: diverted to `video_out`; the record gets a placeholder
    /// (`true`) or nothing at all (`false`: same key and size as before).
    Video(bool),
}

/// Copies `height` rows of `row` bytes out of a strided plane.
fn tight_rows(bytes: &[u8], stride: usize, row: usize, height: usize) -> Option<Vec<u8>> {
    if row == 0 || height == 0 || stride < row || bytes.len() < (height - 1) * stride + row {
        return None;
    }
    let mut out = Vec::with_capacity(row * height);
    for y in 0..height {
        out.extend_from_slice(&bytes[y * stride..y * stride + row]);
    }
    Some(out)
}

impl Recorder {
    /// Font bytes are sent once per file and referenced by id afterwards.
    fn font(&mut self, key: FontKey, source: FontSource, bytes: impl FnOnce() -> Arc<Vec<u8>>, index: u32,
            record: &mut Record) -> ResourceUpdate {
        let known = match &source {
            FontSource::Path(p) => self.font_ids.get(p).copied(),
            FontSource::Bytes(addr) => self.raw_font_ids.get(addr).map(|(id, _)| *id),
        };
        let id = known.unwrap_or_else(|| {
            let id = self.next_font_id;
            self.next_font_id += 1;
            let bytes = bytes();
            record.font_blobs.push((id, bytes.to_vec()));
            match source {
                FontSource::Path(p) => { self.font_ids.insert(p, id); }
                FontSource::Bytes(addr) => { self.raw_font_ids.insert(addr, (id, bytes)); }
            }
            id
        });
        record.font_refs.push((key, id));
        ResourceUpdate::AddFont(AddFont::Raw(key, Arc::new(Vec::new()), index))
    }

    /// External image data as raw pixels, if the embedder can read it.
    fn resolve_external(&mut self, key: ImageKey, data: &ImageData, descriptor: &mut ImageDescriptor) -> Resolved {
        let ImageData::External(ext) = data else { return Resolved::Data(data.clone()) };
        let Some(read) = EXTERNAL_IMAGE_READER.get().filter(|_| std::env::var_os("MOZ_NVR_NO_EXTERNAL").is_none()) else {
            return Resolved::Data(data.clone());
        };
        let Some(px) = read(ext.id, ext.channel_index) else { return Resolved::Data(data.clone()) };
        if px.plane_count > 1 && std::env::var_os("MOZ_NVR_NO_VIDEO").is_none() {
            // Interleaved planes (NV12's UV) have two samples per texel.
            let row = px.width.max(0) as usize * descriptor.format.bytes_per_pixel() as usize;
            if let Some(tight) = tight_rows(&px.bytes, px.stride.max(0) as usize, row, px.height.max(0) as usize) {
                self.video_out.push(VideoPlane {
                    key,
                    external_id: ext.id.0,
                    channel: ext.channel_index,
                    plane_count: px.plane_count,
                    sample_bytes: px.sample_bytes,
                    width: px.width as u32,
                    height: px.height as u32,
                    data: tight,
                });
                let mut placeholder = *descriptor;
                placeholder.stride = None;
                placeholder.offset = 0;
                let changed = self.video_keys.insert(key, placeholder) != Some(placeholder);
                *descriptor = placeholder;
                return Resolved::Video(changed);
            }
        }
        descriptor.stride = Some(px.stride);
        descriptor.offset = 0;
        Resolved::Data(ImageData::new(px.bytes))
    }

    fn resource(&mut self, update: &ResourceUpdate, record: &mut Record, fonts: &FontInstanceExtras) -> Option<ResourceUpdate> {
        Some(match update {
            ResourceUpdate::AddFont(AddFont::Raw(key, bytes, index)) => {
                let addr = Arc::as_ptr(bytes) as usize;
                self.font(*key, FontSource::Bytes(addr), || bytes.clone(), *index, record)
            }
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            ResourceUpdate::AddFont(AddFont::Native(key, handle)) => {
                let path = handle.path.clone();
                self.font(*key, FontSource::Path(path.clone()), || {
                    Arc::new(std::fs::read(&path).unwrap_or_else(|e| {
                        error!("NVR: cannot read font {:?}: {}", path, e);
                        Vec::new()
                    }))
                }, handle.index, record)
            }
            ResourceUpdate::AddFontInstance(instance) => {
                let mut instance = instance.clone();
                // Platform options are for the browser's platform, not the client's.
                instance.platform_options = None;
                if let Some((_, options, variations)) = fonts.iter().find(|(k, ..)| *k == instance.key) {
                    instance.options = options.clone();
                    instance.variations = variations.clone();
                }
                ResourceUpdate::AddFontInstance(instance)
            }
            ResourceUpdate::AddImage(img) => {
                let mut img = img.clone();
                match self.resolve_external(img.key, &img.data, &mut img.descriptor) {
                    Resolved::Data(d) => img.data = d,
                    Resolved::Video(_) => {
                        let channel = match &img.data { ImageData::External(e) => e.channel_index, _ => 0 };
                        img.data = ImageData::new(video_placeholder(&img.descriptor, channel));
                    }
                }
                ResourceUpdate::AddImage(img)
            }
            ResourceUpdate::UpdateImage(img) => {
                let mut img = img.clone();
                match self.resolve_external(img.key, &img.data, &mut img.descriptor) {
                    Resolved::Data(d) => img.data = d,
                    Resolved::Video(false) => return None,
                    Resolved::Video(true) => {
                        let channel = match &img.data { ImageData::External(e) => e.channel_index, _ => 0 };
                        img.data = ImageData::new(video_placeholder(&img.descriptor, channel));
                        img.dirty_rect = crate::api::DirtyRect::All;
                    }
                }
                ResourceUpdate::UpdateImage(img)
            }
            ResourceUpdate::DeleteImage(key) => {
                self.video_keys.remove(key);
                ResourceUpdate::DeleteImage(*key)
            }
            ResourceUpdate::AddBlobImage(img) => {
                let mut img = img.clone();
                img.data = Arc::new(Vec::new());
                ResourceUpdate::AddBlobImage(img)
            }
            ResourceUpdate::UpdateBlobImage(img) => {
                let mut img = img.clone();
                img.data = Arc::new(Vec::new());
                ResourceUpdate::UpdateBlobImage(img)
            }
            other => other.clone(),
        })
    }
}

/// Font instance options and variations. `ApiResources::update` moves them
/// out of the transaction (into the shared font instance map), so they are
/// copied before it runs and put back into the recorded updates.
pub(crate) type FontInstanceExtras = Vec<(FontInstanceKey, Option<FontInstanceOptions>, Vec<FontVariation>)>;

/// Call before `ApiResources::update`.
pub(crate) fn font_instance_extras(txn: &TransactionMsg) -> FontInstanceExtras {
    if recorder().is_none() {
        return Vec::new();
    }
    txn.resource_updates
        .iter()
        .filter_map(|u| match u {
            ResourceUpdate::AddFontInstance(i) => Some((i.key, i.options.clone(), i.variations.clone())),
            _ => None,
        })
        .collect()
}

/// Records `txn` after `ApiResources::update` has prepared its blob requests.
pub(crate) fn record(txn: &mut TransactionMsg, fonts: FontInstanceExtras) {
    let Some(rec) = recorder() else { return };

    // Rasterize the blob tiles now (instead of on the scene builder thread)
    // so the result can travel with this transaction. The scene builder then
    // uses these results as if it had produced them.
    let mut blob_tiles = Vec::new();
    if !txn.blob_requests.is_empty() && std::env::var_os("MOZ_NVR_NO_BLOBS").is_none() {
        if let Some(rasterizer) = txn.blob_rasterizer.as_mut() {
            let results = rasterizer.rasterize(&txn.blob_requests, false, &mut BlobTilePool::new());
            for (request, result) in &results {
                blob_tiles.push(match result {
                    Ok(img) => BlobTile { request: *request, rect: img.rasterized_rect, data: img.data.to_vec() },
                    Err(_) => BlobTile { request: *request, rect: DeviceIntRect::zero(), data: Vec::new() },
                });
            }
            txn.rasterized_blobs.extend(results);
            txn.blob_requests = Vec::new();
        }
    }

    let mut record = Record {
        seq: 0,
        time_ns: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64),
        document_id: txn.document_id,
        scene_ops: txn.scene_ops.iter().map(scene_op).collect(),
        frame_ops: txn.frame_ops.iter().filter_map(frame_op).collect(),
        resource_updates: Vec::new(),
        font_blobs: Vec::new(),
        font_refs: Vec::new(),
        blob_tiles,
        generate_frame: txn.generate_frame.as_bool(),
        invalidate_rendered_frame: txn.invalidate_rendered_frame,
    };

    let mut rec = rec.lock().unwrap();
    if rec.out.is_none() {
        return;
    }
    let updates = txn.resource_updates.iter().filter_map(|u| rec.resource(u, &mut record, &fonts)).collect();
    record.resource_updates = updates;
    record.seq = rec.seq;
    rec.seq += 1;

    let bytes = bincode::serialize(&record).expect("encode NVR record");
    let video = std::mem::take(&mut rec.video_out);
    let out = rec.out.as_mut().unwrap();
    let mut ok = true;
    let input = INPUT_NS.swap(0, Ordering::Relaxed);
    if input != 0 {
        ok = out.write_all(&(8 | INPUT_FLAG).to_le_bytes()).is_ok() && out.write_all(&input.to_le_bytes()).is_ok();
    }
    ok = ok && out.write_all(&(bytes.len() as u32).to_le_bytes()).is_ok() && out.write_all(&bytes).is_ok();
    for plane in &video {
        let msg = plane.encode();
        ok = ok
            && msg.len() < VIDEO_FLAG as usize
            && out.write_all(&(msg.len() as u32 | VIDEO_FLAG).to_le_bytes()).is_ok()
            && out.write_all(&msg).is_ok();
    }
    ok = ok && out.flush().is_ok();
    if !ok {
        // The reader went away; stop recording rather than stall rendering.
        error!("NVR: write failed at record {}, recording stopped", record.seq);
        rec.out = None;
    }
}
