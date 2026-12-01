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
use webrender::render_api::{AddBlobImage, AddFont, AddFontInstance, AddImage, AddSnapshotImage, ResourceUpdate};

/// Entries remember when they were last set (`n`), so the output keeps the
/// order of the log where it matters (display lists, resources).
type Ordered<K, V> = HashMap<K, (u64, V)>;

fn sorted<K, V>(m: Ordered<K, V>) -> impl Iterator<Item = V> {
    let mut v: Vec<_> = m.into_values().collect();
    v.sort_by_key(|(n, _)| *n);
    v.into_iter().map(|(_, v)| v)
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
    images: Ordered<ImageKey, (AddImage, Option<Vec<u8>>)>,
    blobs: Ordered<BlobImageKey, AddBlobImage>,
    snapshots: Ordered<SnapshotImageKey, AddSnapshotImage>,
}

#[derive(Default)]
pub struct Compactor {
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
    pub frames_in: usize,
}

impl Compactor {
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
                self.events.insert(t, (self.n, payload.to_vec()));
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

    fn record(&mut self, rec: Record) {
        self.n += 1;
        let n = self.n;
        let first = self.docs.len() as u64;
        let doc = self.docs.entry(rec.document_id).or_insert_with(|| Doc { first, ..Default::default() });
        doc.seq = rec.seq;
        doc.time_ns = rec.time_ns;
        self.font_blobs.extend(rec.font_blobs);
        let refs: HashMap<FontKey, u64> = rec.font_refs.into_iter().collect();
        let mut pending = std::mem::take(&mut self.pending_images);
        let mut image_frame = |key: ImageKey| pending.remove(&image_key_u64(key));

        for u in rec.resource_updates {
            match u {
                ResourceUpdate::AddImage(a) => {
                    let f = image_frame(a.key);
                    doc.images.insert(a.key, (n, (a, f)));
                }
                ResourceUpdate::UpdateImage(u) => {
                    let f = image_frame(u.key);
                    match doc.images.get_mut(&u.key) {
                        Some((_, (a, frame))) => {
                            a.descriptor = u.descriptor;
                            a.data = u.data;
                            *frame = f;
                        }
                        None => {
                            let a = AddImage { key: u.key, descriptor: u.descriptor, data: u.data, tiling: None };
                            doc.images.insert(u.key, (n, (a, f)));
                        }
                    }
                }
                ResourceUpdate::DeleteImage(k) => {
                    doc.images.remove(&k);
                }
                ResourceUpdate::AddBlobImage(a) => {
                    // A new blob under a known key: its old tiles are void.
                    self.tiles.retain(|r, _| r.key != a.key);
                    doc.blobs.insert(a.key, (n, a));
                }
                ResourceUpdate::UpdateBlobImage(u) => {
                    if let Some((_, a)) = doc.blobs.get_mut(&u.key) {
                        a.descriptor = u.descriptor;
                        a.data = u.data;
                        a.visible_rect = u.visible_rect;
                    }
                }
                ResourceUpdate::DeleteBlobImage(k) => {
                    doc.blobs.remove(&k);
                    self.tiles.retain(|r, _| r.key != k);
                }
                ResourceUpdate::SetBlobImageVisibleArea(k, r) => {
                    if let Some((_, a)) = doc.blobs.get_mut(&k) {
                        a.visible_rect = r;
                    }
                }
                ResourceUpdate::AddSnapshotImage(a) => {
                    doc.snapshots.insert(a.key, (n, a));
                }
                ResourceUpdate::DeleteSnapshotImage(k) => {
                    doc.snapshots.remove(&k);
                }
                ResourceUpdate::AddFont(f) => {
                    let key = match &f {
                        AddFont::Raw(k, ..) | AddFont::Native(k, _) => *k,
                    };
                    doc.fonts.insert(key, (n, (f, refs.get(&key).copied())));
                }
                ResourceUpdate::DeleteFont(k) => {
                    doc.fonts.remove(&k);
                }
                ResourceUpdate::AddFontInstance(i) => {
                    doc.instances.insert(i.key, (n, i));
                }
                ResourceUpdate::DeleteFontInstance(k) => {
                    doc.instances.remove(&k);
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
    /// also carries every font file), then the events.
    pub fn finish(self) -> Vec<Vec<u8>> {
        let mut docs: Vec<_> = self.docs.into_iter().collect();
        docs.sort_by_key(|(_, d)| d.first);
        let mut tiles: Vec<BlobTile> = sorted(self.tiles).collect();
        let mut font_blobs = Some(self.font_blobs);
        let mut out = self.font_frames;
        for (id, d) in docs {
            let mut font_refs = Vec::new();
            let mut updates = Vec::new();
            for (f, r) in sorted(d.fonts) {
                if let (AddFont::Raw(k, ..), Some(r)) = (&f, r) {
                    font_refs.push((*k, r));
                }
                updates.push(ResourceUpdate::AddFont(f));
            }
            updates.extend(sorted(d.instances).map(ResourceUpdate::AddFontInstance));
            for (a, f) in sorted(d.images) {
                out.extend(f);
                updates.push(ResourceUpdate::AddImage(a));
            }
            let blobs: Vec<AddBlobImage> = sorted(d.blobs).collect();
            let (mine, rest): (Vec<_>, Vec<_>) =
                tiles.into_iter().partition(|t| blobs.iter().any(|b| b.key == t.request.key));
            tiles = rest;
            updates.extend(blobs.into_iter().map(ResourceUpdate::AddBlobImage));
            updates.extend(sorted(d.snapshots).map(ResourceUpdate::AddSnapshotImage));

            let mut scene_ops = Vec::new();
            if let Some(r) = d.view {
                scene_ops.push(SceneOp::SetDocumentView { device_rect: r });
            }
            if let Some(q) = d.quality {
                scene_ops.push(SceneOp::SetQualitySettings(q));
            }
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
                invalidate_rendered_frame: false,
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
