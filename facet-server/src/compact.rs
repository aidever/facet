/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Replay log compaction: turns the log of a browser run (every transaction
//! since the browser started) into the few frames that produce the same
//! picture: per document one record with its live resources, the newest
//! display list of each pipeline and the current frame state, then the
//! newest of each replayed event.
//!
//! Without this a joining viewer downloads the whole run, mostly display
//! lists that were replaced long ago (Gecko sends a complete one per paint).
//!
//! The state is kept per document, as the client keeps it (one WebRender
//! per document). Font files are deduplicated by the recorder for the whole
//! run and may be referenced again later, so all of them are kept.
//! Display lists can be dropped because nothing is interned across them
//! (`enumerate_dl_interned_types!` is empty), so every delta is empty and
//! the receiver does not check build numbers.
//!
//! [`Compactor::delta`] does the same for a stretch of the log that a viewer
//! applies on top of what it already has (one that fell behind skips the
//! pictures in between): resources and pipelines from before the stretch
//! may be updated or deleted in it, so those operations are kept. A blob
//! tile only stands in for an earlier one of the same request when it
//! covers at least the same area (a tile's data is valid only within its
//! rect); otherwise the output is cut there into one more round of records.

use std::collections::HashMap;
use std::io;

use facet_proto::{frame, KIND_EVENT, KIND_FONT, KIND_IMAGE, KIND_RECORD};

use crate::images::image_key_u64;
use webrender::api::units::DeviceIntRect;
use webrender::api::{
    BlobImageKey, BlobImageRequest, DocumentId, Epoch, ExternalScrollId, FontInstanceKey, FontKey, ImageKey,
    PipelineId, PropertyBindingId, QualitySettings, SnapshotImageKey,
};
use webrender::nvr::{BlobTile, FrameOp, Record, SceneOp};
use webrender::render_api::{
    AddBlobImage, AddFont, AddFontInstance, AddImage, AddSnapshotImage, ResourceUpdate, UpdateBlobImage, UpdateImage,
};

/// Entries remember when they were last set (`n`), so the output keeps the
/// order of the log where it matters (display lists, resources).
type Ordered<K, V> = HashMap<K, (u64, V)>;

fn sorted<K, V>(m: Ordered<K, V>) -> impl Iterator<Item = V> {
    let mut v: Vec<_> = m.into_values().collect();
    v.sort_by_key(|(n, _)| *n);
    v.into_iter().map(|(_, v)| v)
}

/// An image as the output sets it: added in the compacted stretch, or (in
/// a delta) updated when the receiver already has it.
enum Img {
    Add(AddImage),
    Update(UpdateImage),
}

/// A blob image as the output sets it (see `Img`); `Visible` is a delta's
/// visible area change of a blob the receiver has.
enum Blob {
    Add(AddBlobImage),
    Update(UpdateBlobImage),
    Visible(BlobImageKey, DeviceIntRect),
}

#[derive(Default)]
struct Doc {
    first: u64,
    seq: u64,
    time_ns: u64,
    view: Option<DeviceIntRect>,
    quality: Option<QualitySettings>,
    root: Option<PipelineId>,
    display_lists: Ordered<PipelineId, SceneOp>,
    offscreen: Vec<PipelineId>,
    epochs: HashMap<PipelineId, Epoch>,
    scrolls: Ordered<ExternalScrollId, FrameOp>,
    /// Dynamic properties since the last reset.
    dynamic: Vec<FrameOp>,
    zooming: HashMap<PropertyBindingId, bool>,
    fonts: Ordered<FontKey, (AddFont, Option<u64>)>,
    instances: Ordered<FontInstanceKey, AddFontInstance>,
    /// With the `KIND_IMAGE` frame that fills in its data, if any.
    images: Ordered<ImageKey, (Img, Option<Vec<u8>>)>,
    blobs: Ordered<BlobImageKey, Blob>,
    snapshots: Ordered<SnapshotImageKey, AddSnapshotImage>,
    /// Delta: deletions of resources the receiver may have, in log order.
    deleted: Vec<ResourceUpdate>,
    /// Delta: pipelines removed (the receiver may have them).
    removed: Vec<PipelineId>,
    invalidate: bool,
}

#[derive(Default)]
pub struct Compactor {
    /// Output applies on top of the receiver's state (see `delta`).
    delta: bool,
    n: u64,
    docs: HashMap<DocumentId, Doc>,
    font_blobs: Vec<(u64, Vec<u8>)>,
    /// `KIND_FONT` frames: all of them, since a font file is announced once
    /// per run and may be used again by a later record.
    font_frames: Vec<Vec<u8>>,
    tiles: Ordered<BlobImageRequest, BlobTile>,
    /// Newest replayed event of each type ("title", "popups").
    events: Ordered<String, Vec<u8>>,
    /// `KIND_IMAGE` frames for the next record.
    pending_images: HashMap<u64, Vec<u8>>,
    /// Delta: output of the rounds already cut off (see `split`).
    done: Vec<Vec<u8>>,
    pub frames_in: usize,
    /// Delta: records merged into the output (each output round counts the
    /// records it holds).
    pub records_in: usize,
    /// Delta: times the output was cut because of a blob tile.
    pub cuts: usize,
}

impl Compactor {
    /// A compactor for a stretch of the log that the receiver applies on
    /// top of the state it already has.
    pub fn delta() -> Self {
        Compactor { delta: true, ..Default::default() }
    }

    /// Feeds one log frame (kind, length, payload).
    pub fn frame(&mut self, f: &[u8]) -> io::Result<()> {
        if f.len() < 5 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short log frame"));
        }
        self.frames_in += 1;
        let payload = &f[5..];
        match f[0] {
            KIND_RECORD => {
                let rec: Record = bincode::deserialize(payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                self.record(rec);
            }
            KIND_FONT => self.font_frames.push(f.to_vec()),
            KIND_IMAGE if payload.len() >= 8 => {
                let key = u64::from_le_bytes(payload[..8].try_into().unwrap());
                self.pending_images.insert(key, f.to_vec());
            }
            KIND_EVENT => {
                let t = serde_json::from_slice::<serde_json::Value>(payload)
                    .ok()
                    .and_then(|v| v["t"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                self.n += 1;
                // A delta passes on every log line; only state is collapsed.
                let key = if self.delta && t == "log" { format!("log#{}", self.n) } else { t };
                self.events.insert(key, (self.n, payload.to_vec()));
            }
            k => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unexpected log frame kind {k}"))),
        }
        Ok(())
    }

    /// Feeds concatenated log frames.
    pub fn frames(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if data.len() < 5 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated log frame"));
            }
            let len = 5 + u32::from_le_bytes(data[1..5].try_into().unwrap()) as usize;
            if data.len() < len {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated log frame"));
            }
            self.frame(&data[..len])?;
            data = &data[len..];
        }
        Ok(())
    }

    /// Whether a tile of `rec` would replace a kept one that covers area it
    /// does not: the old tile's pixels outside the new rect would be lost.
    fn tile_conflict(&self, rec: &Record) -> bool {
        rec.blob_tiles.iter().any(|t| {
            let readded = rec
                .resource_updates
                .iter()
                .any(|u| matches!(u, ResourceUpdate::AddBlobImage(a) if a.key == t.request.key));
            !readded && self.tiles.get(&t.request).is_some_and(|(_, old)| !t.rect.contains_box(&old.rect))
        })
    }

    /// Delta: ends the current round of output; what follows is merged into
    /// a new one, which the receiver applies after it.
    fn split(&mut self) {
        let fresh = Compactor {
            delta: true,
            n: self.n,
            frames_in: self.frames_in,
            pending_images: std::mem::take(&mut self.pending_images),
            cuts: self.cuts + 1,
            ..Default::default()
        };
        let round = std::mem::replace(self, fresh);
        self.records_in = round.records_in;
        self.done = round.finish();
    }

    fn record(&mut self, rec: Record) {
        if self.delta && self.tile_conflict(&rec) {
            self.split();
        }
        self.records_in += 1;
        self.n += 1;
        let n = self.n;
        let delta = self.delta;
        let first = self.docs.len() as u64;
        let doc = self.docs.entry(rec.document_id).or_insert_with(|| Doc { first, ..Default::default() });
        doc.seq = rec.seq;
        doc.time_ns = rec.time_ns;
        doc.invalidate |= rec.invalidate_rendered_frame;
        self.font_blobs.extend(rec.font_blobs);
        let refs: HashMap<FontKey, u64> = rec.font_refs.into_iter().collect();
        let mut pending = std::mem::take(&mut self.pending_images);
        let mut image_frame = |key: ImageKey| pending.remove(&image_key_u64(key));

        for u in rec.resource_updates {
            match u {
                ResourceUpdate::AddImage(a) => {
                    let f = image_frame(a.key);
                    doc.images.insert(a.key, (n, (Img::Add(a), f)));
                }
                ResourceUpdate::UpdateImage(u) => {
                    let f = image_frame(u.key);
                    match doc.images.get_mut(&u.key) {
                        Some((_, (Img::Add(a), frame))) => {
                            a.descriptor = u.descriptor;
                            a.data = u.data;
                            *frame = f;
                        }
                        Some((_, (Img::Update(old), frame))) => {
                            old.dirty_rect = old.dirty_rect.union(&u.dirty_rect);
                            old.descriptor = u.descriptor;
                            old.data = u.data;
                            *frame = f;
                        }
                        None if delta => {
                            doc.images.insert(u.key, (n, (Img::Update(u), f)));
                        }
                        None => {
                            let a = AddImage { key: u.key, descriptor: u.descriptor, data: u.data, tiling: None };
                            doc.images.insert(u.key, (n, (Img::Add(a), f)));
                        }
                    }
                }
                ResourceUpdate::DeleteImage(k) => {
                    let had = doc.images.remove(&k);
                    if delta && !matches!(had, Some((_, (Img::Add(_), _)))) {
                        doc.deleted.push(ResourceUpdate::DeleteImage(k));
                    }
                }
                ResourceUpdate::AddBlobImage(a) => {
                    // A new blob under a known key: its old tiles are void.
                    self.tiles.retain(|r, _| r.key != a.key);
                    doc.blobs.insert(a.key, (n, Blob::Add(a)));
                }
                ResourceUpdate::UpdateBlobImage(u) => match doc.blobs.get_mut(&u.key) {
                    Some((_, Blob::Add(a))) => {
                        a.descriptor = u.descriptor;
                        a.data = u.data;
                        a.visible_rect = u.visible_rect;
                    }
                    Some((_, Blob::Update(old))) => {
                        old.dirty_rect = old.dirty_rect.union(&u.dirty_rect);
                        old.descriptor = u.descriptor;
                        old.data = u.data;
                        old.visible_rect = u.visible_rect;
                    }
                    Some((_, b @ Blob::Visible(..))) => *b = Blob::Update(u),
                    None if delta => {
                        doc.blobs.insert(u.key, (n, Blob::Update(u)));
                    }
                    None => {}
                },
                ResourceUpdate::DeleteBlobImage(k) => {
                    let had = doc.blobs.remove(&k);
                    self.tiles.retain(|r, _| r.key != k);
                    if delta && !matches!(had, Some((_, Blob::Add(_)))) {
                        doc.deleted.push(ResourceUpdate::DeleteBlobImage(k));
                    }
                }
                ResourceUpdate::SetBlobImageVisibleArea(k, r) => match doc.blobs.get_mut(&k) {
                    Some((_, Blob::Add(a))) => a.visible_rect = r,
                    Some((_, Blob::Update(u))) => u.visible_rect = r,
                    Some((_, Blob::Visible(_, v))) => *v = r,
                    None if delta => {
                        doc.blobs.insert(k, (n, Blob::Visible(k, r)));
                    }
                    None => {}
                },
                ResourceUpdate::AddSnapshotImage(a) => {
                    doc.snapshots.insert(a.key, (n, a));
                }
                ResourceUpdate::DeleteSnapshotImage(k) => {
                    if doc.snapshots.remove(&k).is_none() && delta {
                        doc.deleted.push(ResourceUpdate::DeleteSnapshotImage(k));
                    }
                }
                ResourceUpdate::AddFont(f) => {
                    let key = match &f {
                        AddFont::Raw(k, ..) | AddFont::Native(k, _) => *k,
                    };
                    doc.fonts.insert(key, (n, (f, refs.get(&key).copied())));
                }
                ResourceUpdate::DeleteFont(k) => {
                    if doc.fonts.remove(&k).is_none() && delta {
                        doc.deleted.push(ResourceUpdate::DeleteFont(k));
                    }
                }
                ResourceUpdate::AddFontInstance(i) => {
                    doc.instances.insert(i.key, (n, i));
                }
                ResourceUpdate::DeleteFontInstance(k) => {
                    if doc.instances.remove(&k).is_none() && delta {
                        doc.deleted.push(ResourceUpdate::DeleteFontInstance(k));
                    }
                }
            }
        }
        // After the resources: a blob added by this record keeps its tiles.
        for t in rec.blob_tiles {
            self.tiles.insert(t.request, (n, t));
        }

        for op in rec.scene_ops {
            match op {
                SceneOp::UpdateEpoch(..) => {} // the client ignores it (the frame op covers it)
                SceneOp::SetRootPipeline(p) => doc.root = Some(p),
                SceneOp::RemovePipeline(p) => {
                    doc.display_lists.remove(&p);
                    doc.epochs.remove(&p);
                    doc.offscreen.retain(|o| *o != p);
                    if delta && !doc.removed.contains(&p) {
                        doc.removed.push(p);
                    }
                }
                SceneOp::SetDisplayList { pipeline_id, .. } => {
                    doc.display_lists.insert(pipeline_id, (n, op));
                }
                SceneOp::RenderOffscreen(p) => {
                    if !doc.offscreen.contains(&p) {
                        doc.offscreen.push(p);
                    }
                }
                SceneOp::SetDocumentView { device_rect } => doc.view = Some(device_rect),
                SceneOp::SetQualitySettings(q) => doc.quality = Some(q),
            }
        }
        for op in rec.frame_ops {
            match op {
                FrameOp::UpdateEpoch(p, e) => {
                    doc.epochs.insert(p, e);
                }
                FrameOp::SetScrollOffsets(id, o) => {
                    doc.scrolls.insert(id, (n, FrameOp::SetScrollOffsets(id, o)));
                }
                FrameOp::ResetDynamicProperties => {
                    doc.dynamic.clear();
                    doc.dynamic.push(FrameOp::ResetDynamicProperties);
                }
                op @ (FrameOp::AppendDynamicProperties(_) | FrameOp::AppendDynamicTransformProperties(_)) => {
                    doc.dynamic.push(op)
                }
                FrameOp::SetIsTransformAsyncZooming(z, id) => {
                    doc.zooming.insert(id, z);
                }
            }
        }
    }

    /// The compacted log: one record per document (oldest first; the first
    /// also carries every font file), then the events. A delta's earlier
    /// rounds (see `split`) come first.
    pub fn finish(self) -> Vec<Vec<u8>> {
        let delta = self.delta;
        let mut docs: Vec<_> = self.docs.into_iter().collect();
        docs.sort_by_key(|(_, d)| d.first);
        let mut tiles: Vec<BlobTile> = sorted(self.tiles).collect();
        let mut font_blobs = Some(self.font_blobs);
        let mut out = self.done;
        out.extend(self.font_frames);
        let last = docs.len().saturating_sub(1);
        for (i, (id, d)) in docs.into_iter().enumerate() {
            let mut font_refs = Vec::new();
            let mut updates = d.deleted;
            for (f, r) in sorted(d.fonts) {
                if let (AddFont::Raw(k, ..), Some(r)) = (&f, r) {
                    font_refs.push((*k, r));
                }
                updates.push(ResourceUpdate::AddFont(f));
            }
            updates.extend(sorted(d.instances).map(ResourceUpdate::AddFontInstance));
            for (img, f) in sorted(d.images) {
                out.extend(f);
                updates.push(match img {
                    Img::Add(a) => ResourceUpdate::AddImage(a),
                    Img::Update(u) => ResourceUpdate::UpdateImage(u),
                });
            }
            let blobs: Vec<Blob> = sorted(d.blobs).collect();
            let key = |b: &Blob| match b {
                Blob::Add(a) => a.key,
                Blob::Update(u) => u.key,
                Blob::Visible(k, _) => *k,
            };
            let (mut mine, rest): (Vec<_>, Vec<_>) =
                tiles.into_iter().partition(|t| blobs.iter().any(|b| key(b) == t.request.key));
            tiles = rest;
            // A delta's tiles of blobs it does not touch (scrolled into view)
            // are for blobs the receiver has; the tile queue is shared, so
            // any record may carry them.
            if delta && i == last {
                mine.append(&mut tiles);
            }
            updates.extend(blobs.into_iter().map(|b| match b {
                Blob::Add(a) => ResourceUpdate::AddBlobImage(a),
                Blob::Update(u) => ResourceUpdate::UpdateBlobImage(u),
                Blob::Visible(k, r) => ResourceUpdate::SetBlobImageVisibleArea(k, r),
            }));
            updates.extend(sorted(d.snapshots).map(ResourceUpdate::AddSnapshotImage));

            let mut scene_ops = Vec::new();
            if let Some(r) = d.view {
                scene_ops.push(SceneOp::SetDocumentView { device_rect: r });
            }
            if let Some(q) = d.quality {
                scene_ops.push(SceneOp::SetQualitySettings(q));
            }
            scene_ops.extend(d.removed.into_iter().map(SceneOp::RemovePipeline));
            scene_ops.extend(sorted(d.display_lists));
            if let Some(p) = d.root {
                scene_ops.push(SceneOp::SetRootPipeline(p));
            }
            scene_ops.extend(d.offscreen.into_iter().map(SceneOp::RenderOffscreen));

            let mut frame_ops: Vec<FrameOp> = d.epochs.into_iter().map(|(p, e)| FrameOp::UpdateEpoch(p, e)).collect();
            frame_ops.extend(sorted(d.scrolls));
            frame_ops.extend(d.dynamic);
            frame_ops.extend(d.zooming.into_iter().map(|(id, z)| FrameOp::SetIsTransformAsyncZooming(z, id)));

            let rec = Record {
                seq: d.seq,
                time_ns: d.time_ns,
                document_id: id,
                scene_ops,
                frame_ops,
                resource_updates: updates,
                font_blobs: font_blobs.take().unwrap_or_default(),
                font_refs,
                blob_tiles: mine,
                generate_frame: true,
                invalidate_rendered_frame: delta && d.invalidate,
            };
            out.push(frame(KIND_RECORD, &bincode::serialize(&rec).expect("encode record")));
        }
        for e in sorted(self.events) {
            out.push(frame(KIND_EVENT, &e));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// The records of the recorded session in `tests/`, as log frames.
    fn session() -> Vec<Vec<u8>> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/session.bin.zst");
        let mut r = zstd::stream::read::Decoder::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, webrender::nvr::MAGIC);
        let mut out = Vec::new();
        let mut len = [0u8; 4];
        while r.read_exact(&mut len).is_ok() {
            let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
            r.read_exact(&mut buf).unwrap();
            out.push(frame(KIND_RECORD, &buf));
        }
        out
    }

    /// A compaction's output in a form that does not depend on the order of
    /// things that have none (hash maps, entries set by one record).
    fn normalized(frames: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        fn bytes<T: serde::Serialize>(v: &T) -> Vec<u8> {
            bincode::serialize(v).unwrap()
        }
        frames
            .into_iter()
            .map(|f| {
                if f[0] != KIND_RECORD {
                    return f;
                }
                let mut rec: Record = bincode::deserialize(&f[5..]).unwrap();
                rec.resource_updates.sort_by_cached_key(|u| bytes(u));
                rec.scene_ops.sort_by_cached_key(|o| bytes(o));
                // Dynamic properties keep their order; the rest is per key.
                let (dynamic, mut keyed): (Vec<FrameOp>, Vec<FrameOp>) = rec.frame_ops.into_iter().partition(|o| {
                    matches!(
                        o,
                        FrameOp::ResetDynamicProperties
                            | FrameOp::AppendDynamicProperties(_)
                            | FrameOp::AppendDynamicTransformProperties(_)
                    )
                });
                keyed.sort_by_cached_key(|o| bytes(o));
                keyed.extend(dynamic);
                rec.frame_ops = keyed;
                rec.font_refs.sort();
                rec.blob_tiles.sort_by_cached_key(|t| bytes(&t.request));
                frame(KIND_RECORD, &bincode::serialize(&rec).unwrap())
            })
            .collect()
    }

    fn full(frames: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let mut c = Compactor::default();
        for f in frames {
            c.frame(f).unwrap();
        }
        normalized(c.finish())
    }

    /// The log with `cuts` (ascending frame indices): everything up to the
    /// first cut as is, every stretch after it merged by a delta.
    fn with_deltas(frames: &[Vec<u8>], cuts: &[usize]) -> (Vec<Vec<u8>>, usize) {
        let mut out = frames[..cuts[0]].to_vec();
        let mut split = 0;
        for (i, &a) in cuts.iter().enumerate() {
            let b = cuts.get(i + 1).copied().unwrap_or(frames.len());
            let mut d = Compactor::delta();
            for f in &frames[a..b] {
                d.frame(f).unwrap();
            }
            split += d.cuts;
            assert_eq!(d.records_in, b - a);
            out.extend(d.finish());
        }
        (out, split)
    }

    /// Applying a delta on top of what the receiver has gives the state the
    /// whole log gives: checked by compacting both.
    #[test]
    fn delta_matches_the_log() {
        let frames = session();
        assert!(frames.len() > 20, "{} records", frames.len());
        let expected = full(&frames);
        let n = frames.len();
        let mut tile_cuts = 0;
        let schedules: Vec<Vec<usize>> = vec![
            vec![0],
            vec![1],
            vec![n / 2],
            vec![n - 1],
            (1..n).step_by(2).collect(),
            (n / 3..n).step_by(7).collect(),
            (0..n).step_by(25).collect(),
            vec![n / 4, n / 4 + 1, n / 2, 3 * n / 4],
        ];
        for cuts in schedules {
            let (log, split) = with_deltas(&frames, &cuts);
            tile_cuts += split;
            assert!(full(&log) == expected, "state differs with deltas from {:?}…", &cuts[..cuts.len().min(5)]);
        }
        eprintln!("{n} records; blob tile cuts across schedules: {tile_cuts}");
    }

    /// Random but valid transaction sequences over a few keys of every kind,
    /// so that each case of a delta (updates and deletions of what the
    /// receiver has, add-then-delete, re-adds, removed pipelines, dynamic
    /// properties with and without a reset, tiles that cover less than the
    /// one they replace) comes up many times.
    mod random {
        use super::*;
        use std::collections::HashSet;
        use std::sync::Arc;
        use webrender::api::units::{BlobDirtyRect, DeviceIntPoint, ImageDirtyRect, LayoutPixel, TileOffset};
        use webrender::api::{
            DirtyRect, DynamicProperties, IdNamespace, ImageData, ImageDescriptor, ImageDescriptorFlags, ImageFormat,
        };
        use webrender::nvr::DisplayListData;
        use webrender::render_api::{UpdateBlobImage, UpdateImage};

        pub struct Rng(u64);
        impl Rng {
            pub fn new(seed: u64) -> Self {
                Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
            }
            pub fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            pub fn next_index(&mut self, n: usize) -> usize {
                self.below(n as u64) as usize
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
            fn chance(&mut self, percent: u64) -> bool {
                self.below(100) < percent
            }
            fn bytes(&mut self) -> Vec<u8> {
                (0..1 + self.below(6)).map(|_| self.next() as u8).collect()
            }
        }

        const KEYS: u32 = 4;

        /// What a receiver holds, per document (resources are per document
        /// here, as the client keeps one WebRender per document).
        #[derive(Default, Clone)]
        pub struct Model {
            images: HashSet<(u32, u32)>,
            blobs: HashSet<(u32, u32)>,
            snapshots: HashSet<(u32, u32)>,
            fonts: HashSet<(u32, u32)>,
            instances: HashSet<(u32, u32)>,
        }

        fn ns(doc: DocumentId) -> u32 {
            doc.id
        }

        fn image(doc: u32, k: u32) -> ImageKey {
            ImageKey::new(IdNamespace(100 + doc), k)
        }

        fn rect(r: &mut Rng) -> DeviceIntRect {
            let (x0, y0) = (r.below(8) as i32, r.below(8) as i32);
            DeviceIntRect::new(DeviceIntPoint::new(x0, y0), DeviceIntPoint::new(x0 + 1 + r.below(8) as i32, y0 + 1 + r.below(8) as i32))
        }

        fn desc() -> ImageDescriptor {
            ImageDescriptor::new(16, 16, ImageFormat::BGRA8, ImageDescriptorFlags::empty())
        }

        /// Applies `rec`'s resource updates to `m`; an error names an
        /// update that does not fit what the receiver holds.
        pub fn apply(m: &mut Model, rec: &Record) -> Result<(), String> {
            let d = ns(rec.document_id);
            let k = |key: ImageKey| (d, key.1);
            for u in &rec.resource_updates {
                let ok = match u {
                    ResourceUpdate::AddImage(a) => m.images.insert(k(a.key)),
                    ResourceUpdate::UpdateImage(a) => m.images.contains(&k(a.key)),
                    ResourceUpdate::DeleteImage(key) => m.images.remove(&k(*key)),
                    ResourceUpdate::AddBlobImage(a) => m.blobs.insert(k(a.key.0)),
                    ResourceUpdate::UpdateBlobImage(a) => m.blobs.contains(&k(a.key.0)),
                    ResourceUpdate::SetBlobImageVisibleArea(key, _) => m.blobs.contains(&k(key.0)),
                    ResourceUpdate::DeleteBlobImage(key) => m.blobs.remove(&k(key.0)),
                    ResourceUpdate::AddSnapshotImage(a) => m.snapshots.insert(k(a.key.0)),
                    ResourceUpdate::DeleteSnapshotImage(key) => m.snapshots.remove(&k(key.0)),
                    ResourceUpdate::AddFont(AddFont::Raw(key, ..)) => m.fonts.insert((d, key.1)),
                    ResourceUpdate::AddFont(AddFont::Native(key, _)) => m.fonts.insert((d, key.1)),
                    ResourceUpdate::DeleteFont(key) => m.fonts.remove(&(d, key.1)),
                    ResourceUpdate::AddFontInstance(i) => m.instances.insert((d, i.key.1)),
                    ResourceUpdate::DeleteFontInstance(key) => m.instances.remove(&(d, key.1)),
                };
                if !ok {
                    return Err(format!("{} does not fit the receiver", update_name(u)));
                }
            }
            for t in &rec.blob_tiles {
                if !m.blobs.iter().any(|b| *b == (t.request.key.0 .0 .0 - 100, t.request.key.0 .1)) {
                    return Err("a tile of a blob the receiver does not have".into());
                }
            }
            Ok(())
        }

        fn update_name(u: &ResourceUpdate) -> &'static str {
            match u {
                ResourceUpdate::AddImage(_) => "AddImage",
                ResourceUpdate::UpdateImage(_) => "UpdateImage",
                ResourceUpdate::DeleteImage(_) => "DeleteImage",
                ResourceUpdate::AddBlobImage(_) => "AddBlobImage",
                ResourceUpdate::UpdateBlobImage(_) => "UpdateBlobImage",
                ResourceUpdate::SetBlobImageVisibleArea(..) => "SetBlobImageVisibleArea",
                ResourceUpdate::DeleteBlobImage(_) => "DeleteBlobImage",
                ResourceUpdate::AddSnapshotImage(_) => "AddSnapshotImage",
                ResourceUpdate::DeleteSnapshotImage(_) => "DeleteSnapshotImage",
                ResourceUpdate::AddFont(_) => "AddFont",
                ResourceUpdate::DeleteFont(_) => "DeleteFont",
                ResourceUpdate::AddFontInstance(_) => "AddFontInstance",
                ResourceUpdate::DeleteFontInstance(_) => "DeleteFontInstance",
            }
        }

        /// A valid next transaction for a receiver holding `m` (updated).
        pub fn record(r: &mut Rng, m: &mut Model, seq: u64) -> Record {
            let doc = r.below(2) as u32;
            let document_id = DocumentId { namespace_id: IdNamespace(1), id: doc };
            let mut updates = Vec::new();
            let mut tiles = Vec::new();
            for _ in 0..r.below(5) {
                let key = r.below(KEYS as u64) as u32;
                let ik = image(doc, key);
                match r.below(5) {
                    0 => {
                        if !m.images.contains(&(doc, key)) {
                            updates.push(ResourceUpdate::AddImage(AddImage {
                                key: ik,
                                descriptor: desc(),
                                data: ImageData::new(r.bytes()),
                                tiling: None,
                            }));
                        } else if r.chance(60) {
                            let dirty: ImageDirtyRect = if r.chance(50) { DirtyRect::All } else { rect(r).into() };
                            updates.push(ResourceUpdate::UpdateImage(UpdateImage {
                                key: ik,
                                descriptor: desc(),
                                data: ImageData::new(r.bytes()),
                                dirty_rect: dirty,
                            }));
                        } else {
                            updates.push(ResourceUpdate::DeleteImage(ik));
                        }
                    }
                    1 => {
                        let bk = BlobImageKey(ik);
                        if !m.blobs.contains(&(doc, key)) {
                            updates.push(ResourceUpdate::AddBlobImage(AddBlobImage {
                                key: bk,
                                descriptor: desc(),
                                data: Arc::new(r.bytes()),
                                visible_rect: rect(r),
                                tile_size: 8,
                            }));
                        } else {
                            match r.below(4) {
                                0 => updates.push(ResourceUpdate::DeleteBlobImage(bk)),
                                1 => updates.push(ResourceUpdate::SetBlobImageVisibleArea(bk, rect(r))),
                                _ => {
                                    let dirty: BlobDirtyRect = if r.chance(50) { DirtyRect::All } else { rect(r).cast_unit::<LayoutPixel>().into() };
                                    updates.push(ResourceUpdate::UpdateBlobImage(UpdateBlobImage {
                                        key: bk,
                                        descriptor: desc(),
                                        data: Arc::new(r.bytes()),
                                        visible_rect: rect(r),
                                        dirty_rect: dirty,
                                    }))
                                }
                            }
                        }
                    }
                    2 => {
                        let sk = SnapshotImageKey(ik);
                        if m.snapshots.contains(&(doc, key)) {
                            updates.push(ResourceUpdate::DeleteSnapshotImage(sk));
                        } else {
                            updates.push(ResourceUpdate::AddSnapshotImage(AddSnapshotImage { key: sk }));
                        }
                    }
                    3 => {
                        let fk = FontKey(IdNamespace(100 + doc), key);
                        if m.fonts.contains(&(doc, key)) {
                            updates.push(ResourceUpdate::DeleteFont(fk));
                        } else {
                            updates.push(ResourceUpdate::AddFont(AddFont::Raw(fk, Arc::new(r.bytes()), 0)));
                        }
                    }
                    _ => {
                        let ik = FontInstanceKey(IdNamespace(100 + doc), key);
                        if m.instances.contains(&(doc, key)) {
                            updates.push(ResourceUpdate::DeleteFontInstance(ik));
                        } else {
                            updates.push(ResourceUpdate::AddFontInstance(AddFontInstance {
                                key: ik,
                                font_key: FontKey(IdNamespace(100 + doc), key),
                                glyph_size: 12.0,
                                options: None,
                                platform_options: None,
                                variations: Vec::new(),
                            }));
                        }
                    }
                }
                // Keep the model in step so the next pick is valid too.
                let one = Record { resource_updates: vec![updates.pop().unwrap()], ..empty(document_id, seq) };
                apply(m, &one).unwrap();
                updates.extend(one.resource_updates);
            }
            // Tiles of blobs the receiver has after this transaction: some
            // cover more than the last tile of their request, some less.
            let mut blobs: Vec<(u32, u32)> = m.blobs.iter().copied().filter(|(d, _)| *d == doc).collect();
            blobs.sort();
            for (d, key) in blobs {
                if r.chance(40) {
                    tiles.push(BlobTile {
                        request: BlobImageRequest { key: BlobImageKey(image(d, key)), tile: TileOffset::new(r.below(2) as i32, 0) },
                        rect: rect(r),
                        data: r.bytes(),
                    });
                }
            }
            let mut scene_ops = Vec::new();
            for _ in 0..r.below(3) {
                let p = PipelineId(doc, r.below(3) as u32);
                if r.chance(20) {
                    scene_ops.push(SceneOp::RemovePipeline(p));
                } else {
                    scene_ops.push(SceneOp::SetDisplayList {
                        display_list: DisplayListData {
                            items_data: r.bytes(),
                            spatial_tree: r.bytes(),
                            interner_delta: Vec::new(),
                            descriptor: Default::default(),
                        },
                        epoch: Epoch(seq as u32),
                        pipeline_id: p,
                        namespace: IdNamespace(100 + doc),
                    });
                }
            }
            if r.chance(10) {
                scene_ops.push(SceneOp::SetRootPipeline(PipelineId(doc, 0)));
            }
            if r.chance(10) {
                scene_ops.push(SceneOp::RenderOffscreen(PipelineId(doc, r.below(3) as u32)));
            }
            if r.chance(5) {
                scene_ops.push(SceneOp::SetDocumentView { device_rect: rect(r) });
            }
            let mut frame_ops = Vec::new();
            if r.chance(50) {
                frame_ops.push(FrameOp::UpdateEpoch(PipelineId(doc, r.below(3) as u32), Epoch(seq as u32)));
            }
            if r.chance(30) {
                frame_ops.push(FrameOp::ResetDynamicProperties);
            }
            for _ in 0..r.below(3) {
                frame_ops.push(FrameOp::AppendDynamicProperties(DynamicProperties {
                    transforms: Vec::new(),
                    floats: vec![webrender::api::PropertyValue { key: webrender::api::PropertyBindingKey::new(r.below(4)), value: r.below(100) as f32 }],
                    colors: Vec::new(),
                }));
            }
            if r.chance(10) {
                frame_ops.push(FrameOp::SetIsTransformAsyncZooming(r.chance(50), PropertyBindingId::new(r.below(3))));
            }
            Record { resource_updates: updates, blob_tiles: tiles, scene_ops, frame_ops, ..empty(document_id, seq) }
        }

        fn empty(document_id: DocumentId, seq: u64) -> Record {
            Record {
                seq,
                time_ns: seq * 1000,
                document_id,
                scene_ops: Vec::new(),
                frame_ops: Vec::new(),
                resource_updates: Vec::new(),
                font_blobs: Vec::new(),
                font_refs: Vec::new(),
                blob_tiles: Vec::new(),
                generate_frame: true,
                invalidate_rendered_frame: false,
            }
        }
    }

    /// Which tile's data each pixel of each blob tile shows after `frames`
    /// (a tile writes its rect; adding or deleting a blob voids its tiles).
    fn tile_pixels(frames: &[Vec<u8>]) -> std::collections::BTreeMap<(Vec<u8>, i32, i32), Vec<u8>> {
        let mut px = std::collections::BTreeMap::new();
        for f in frames {
            let rec: Record = bincode::deserialize(&f[5..]).unwrap();
            for u in &rec.resource_updates {
                let k = match u {
                    ResourceUpdate::AddBlobImage(a) => a.key,
                    ResourceUpdate::DeleteBlobImage(k) => *k,
                    _ => continue,
                };
                let kb = bincode::serialize(&k).unwrap();
                px.retain(|(r, _, _): &(Vec<u8>, i32, i32), _| !r.starts_with(&kb));
            }
            for t in &rec.blob_tiles {
                let r = bincode::serialize(&t.request).unwrap();
                for y in t.rect.min.y..t.rect.max.y {
                    for x in t.rect.min.x..t.rect.max.x {
                        px.insert((r.clone(), x, y), t.data.clone());
                    }
                }
            }
        }
        px
    }

    #[test]
    fn delta_matches_random_logs() {
        let mut tile_cuts = 0;
        for seed in 1..=300u64 {
            let mut r = random::Rng::new(seed);
            let mut truth = random::Model::default();
            let recs: Vec<Record> = (0..60).map(|i| random::record(&mut r, &mut truth, i)).collect();
            let frames: Vec<Vec<u8>> = recs.iter().map(|rec| frame(KIND_RECORD, &bincode::serialize(rec).unwrap())).collect();
            let expected = full(&frames);
            // A few schedules per log: the receiver got the first part one by
            // one, the rest as deltas.
            for s in 0..4u64 {
                let mut cuts = vec![r.next_index(frames.len())];
                while let Some(&c) = cuts.last() {
                    let step = 1 + r.next_index(12 + s as usize * 8);
                    if c + step >= frames.len() {
                        break;
                    }
                    cuts.push(c + step);
                }
                let (log, split) = with_deltas(&frames, &cuts);
                tile_cuts += split;
                // Every delta fits what the receiver holds at that point.
                let mut model = random::Model::default();
                for (i, f) in log.iter().enumerate() {
                    let rec: Record = bincode::deserialize(&f[5..]).unwrap();
                    if let Err(e) = random::apply(&mut model, &rec) {
                        panic!("seed {seed}, cuts {cuts:?}: frame {i}: {e}");
                    }
                }
                assert!(full(&log) == expected, "seed {seed}, cuts {cuts:?}: state differs");
                // A tile's data is valid only within its rect: every pixel of
                // every blob tile ends up drawn by the same tile either way.
                assert!(tile_pixels(&log) == tile_pixels(&frames), "seed {seed}, cuts {cuts:?}: blob tile pixels differ");
            }
        }
        eprintln!("blob tile cuts: {tile_cuts}");
        assert!(tile_cuts > 0, "the tile cut never came up");
    }

    /// A delta of a busy stretch is much smaller than the stretch.
    #[test]
    fn delta_drops_replaced_display_lists() {
        let frames = session();
        let n = frames.len();
        let mut d = Compactor::delta();
        for f in &frames[n / 2..] {
            d.frame(f).unwrap();
        }
        let out = d.finish();
        let size = |v: &[Vec<u8>]| v.iter().map(Vec::len).sum::<usize>();
        let records = out.iter().filter(|f| f[0] == KIND_RECORD).count();
        eprintln!("delta of {} records: {} -> {} bytes in {records} records", n - n / 2, size(&frames[n / 2..]), size(&out));
        assert!(records < (n - n / 2) / 2);
    }

    /// A recorder dump as a viewer that keeps falling behind gets it: every
    /// `FACET_DELTA_EVERY` records after the first merged by a delta, written
    /// as a dump for facet-replay (whose last frame must not change):
    /// FACET_COMPACT_IN=tests/session.bin.zst FACET_DELTA_EVERY=5 FACET_COMPACT_OUT=out.bin \
    ///   cargo test -p facet-server --release delta_dump -- --ignored
    #[test]
    #[ignore]
    fn delta_dump() {
        let path = std::env::var("FACET_COMPACT_IN").expect("FACET_COMPACT_IN");
        let every: usize = std::env::var("FACET_DELTA_EVERY").expect("FACET_DELTA_EVERY").parse().unwrap();
        let out = std::env::var("FACET_COMPACT_OUT").expect("FACET_COMPACT_OUT");
        let file = std::fs::File::open(&path).unwrap();
        let mut r: Box<dyn Read> = if path.ends_with(".zst") {
            Box::new(zstd::stream::read::Decoder::new(file).unwrap())
        } else {
            Box::new(std::io::BufReader::new(file))
        };
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic).unwrap();
        let mut frames = Vec::new();
        let mut len = [0u8; 4];
        while r.read_exact(&mut len).is_ok() {
            let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
            r.read_exact(&mut buf).unwrap();
            frames.push(frame(KIND_RECORD, &buf));
        }
        let cuts: Vec<usize> = (1..frames.len()).step_by(every).collect();
        let (log, split) = with_deltas(&frames, &cuts);
        let mut w = std::io::BufWriter::new(std::fs::File::create(out).unwrap());
        w.write_all(&magic).unwrap();
        for f in log.iter().filter(|f| f[0] == KIND_RECORD) {
            w.write_all(&f[1..]).unwrap();
        }
        eprintln!("{} records -> {} ({} tile cuts)", frames.len(), log.len(), split);
    }

    /// Sizes of a recorder dump (`FACET_SERVER_DUMP`, optionally .zst) as the
    /// server's log, with images WebP encoded, and of its compaction:
    /// FACET_COMPACT_IN=dump.bin.zst cargo test -p facet-server --release compact_dump -- --ignored --nocapture
    #[test]
    #[ignore]
    fn compact_dump() {
        let path = std::env::var("FACET_COMPACT_IN").expect("FACET_COMPACT_IN");
        let file = std::fs::File::open(&path).unwrap();
        let mut r: Box<dyn Read> = if path.ends_with(".zst") {
            Box::new(zstd::stream::read::Decoder::new(file).unwrap())
        } else {
            Box::new(std::io::BufReader::new(file))
        };
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, webrender::nvr::MAGIC);
        let mut c = Compactor::default();
        // FACET_COMPACT_OUT: write the compaction of the plain records as a
        // dump, for facet-replay (which knows no image or font frames).
        let plain = std::env::var_os("FACET_COMPACT_OUT");
        let mut wire = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        let (mut raw, mut logged, mut images) = (0, 0, 0);
        let t = std::time::Instant::now();
        let mut len = [0u8; 4];
        while r.read_exact(&mut len).is_ok() {
            let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
            r.read_exact(&mut buf).unwrap();
            raw += buf.len() + 5;
            if plain.is_some() {
                c.frame(&frame(KIND_RECORD, &buf)).unwrap();
                continue;
            }
            for f in crate::images::rewrite(&buf).unwrap().frames {
                logged += f.len();
                if f[0] == KIND_IMAGE {
                    images += f.len();
                }
                wire.write_all(&f).unwrap();
                c.frame(&f).unwrap();
            }
        }
        let wire = wire.finish().unwrap().len();
        eprintln!(
            "{} frames: raw {} MiB -> logged {} MiB (WebP images {} MiB), zstd stream {} MiB; encoding took {:?}",
            c.frames_in, raw >> 20, logged >> 20, images >> 20, wire >> 20, t.elapsed()
        );
        let t = std::time::Instant::now();
        let out = c.finish();
        let size: usize = out.iter().map(Vec::len).sum();
        let z = zstd::bulk::compress(&out.concat(), 3).unwrap().len();
        eprintln!("compacted: {} frames, {} MiB ({} MiB zstd) in {:?}", out.len(), size >> 20, z >> 20, t.elapsed());
        if let Some(p) = plain {
            let mut w = std::io::BufWriter::new(std::fs::File::create(p).unwrap());
            w.write_all(webrender::nvr::MAGIC).unwrap();
            for f in out.iter().filter(|f| f[0] == KIND_RECORD) {
                w.write_all(&f[1..]).unwrap();
            }
        }
    }
}
