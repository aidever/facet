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
//! by a bincode-encoded `Record`. Display lists travel as their raw payload
//! plus the bincode interner delta (what `BuiltDisplayList::from_data` takes),
//! so records must be replayed in order from the start of the stream.
//!
//! What the replaying side cannot reproduce is resolved here:
//! - blob images are rasterized by the embedder's rasterizer right away and the
//!   resulting tiles travel in `Record::blob_tiles`, in request order; the blob
//!   commands themselves are dropped;
//! - external images are read back through the embedder's reader (see
//!   `set_external_image_reader`) and sent as raw pixels;
//! - font files are sent once in `Record::font_blobs` and referenced by id;
//!   platform font options are dropped because their layout differs per OS
//!   and the receiver rasterizes glyphs with its own platform's backend.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::api::{BlobImageRequest, BlobTilePool, BuiltDisplayList, BuiltDisplayListDescriptor};
use crate::api::{DisplayListPayload, DocumentId, DynamicProperties, Epoch, ExternalImageId};
use crate::api::{ExternalScrollId, FontInstanceKey, FontInstanceOptions, FontKey, FontVariation};
use crate::api::{IdNamespace, ImageData, ImageDescriptor, PipelineId};
use crate::api::{PropertyBindingId, PropertyValue, QualitySettings, SampledScrollOffset};
use crate::api::units::{DeviceIntRect, LayoutTransform};
use crate::render_api::{AddFont, FrameMsg, ResourceUpdate, SceneMsg, TransactionMsg};

/// File / stream header; bump the last byte whenever `Record` changes shape.
pub const MAGIC: &[u8; 8] = b"WRNVR\0\0\x02";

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

/// Reads an external image's pixels: returns the bytes and the row stride.
pub type ExternalImageReader = fn(ExternalImageId, u8) -> Option<(Vec<u8>, i32)>;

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

/// External image data as raw pixels, if the embedder can read it.
fn resolve_external(data: &ImageData, descriptor: &mut ImageDescriptor) -> ImageData {
    if let ImageData::External(ext) = data {
        if let Some(read) = EXTERNAL_IMAGE_READER.get().filter(|_| std::env::var_os("MOZ_NVR_NO_EXTERNAL").is_none()) {
            if let Some((bytes, stride)) = read(ext.id, ext.channel_index) {
                descriptor.stride = Some(stride);
                descriptor.offset = 0;
                return ImageData::new(bytes);
            }
        }
    }
    data.clone()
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

    fn resource(&mut self, update: &ResourceUpdate, record: &mut Record, fonts: &FontInstanceExtras) -> ResourceUpdate {
        match update {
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
                img.data = resolve_external(&img.data, &mut img.descriptor);
                ResourceUpdate::AddImage(img)
            }
            ResourceUpdate::UpdateImage(img) => {
                let mut img = img.clone();
                img.data = resolve_external(&img.data, &mut img.descriptor);
                ResourceUpdate::UpdateImage(img)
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
        }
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
    let updates = txn.resource_updates.iter().map(|u| rec.resource(u, &mut record, &fonts)).collect();
    record.resource_updates = updates;
    record.seq = rec.seq;
    rec.seq += 1;

    let bytes = bincode::serialize(&record).expect("encode NVR record");
    let out = rec.out.as_mut().unwrap();
    let ok = out.write_all(&(bytes.len() as u32).to_le_bytes()).is_ok()
        && out.write_all(&bytes).is_ok()
        && out.flush().is_ok();
    if !ok {
        // The reader went away; stop recording rather than stall rendering.
        error!("NVR: write failed at record {}, recording stopped", record.seq);
        rec.out = None;
    }
}
