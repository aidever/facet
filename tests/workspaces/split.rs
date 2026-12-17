// Build as facet-client/src/bin/workspace-split.rs in the disposable remote source tree.
// Produces offline test traces. No filtering by document is a permission boundary.
use facet::webrender::nvr::{INPUT_FLAG, VIDEO_FLAG};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};

#[path = "../../../facet-server/src/compact.rs"]
mod compact;
mod images {
    pub use facet::image_key_u64;
}
use facet_proto::{frame, KIND_RECORD};
use webrender::api::ImageData;
use webrender::render_api::ResourceUpdate;
struct Stream {
    compact: compact::Compactor,
    video: HashMap<u64, Vec<u8>>,
    name: String,
    raw: BufWriter<File>,
    resolved: BufWriter<File>,
    late: BufWriter<File>,
    fonts: HashSet<u64>,
    imported: usize,
    count: usize,
}

fn open(path: String) -> BufWriter<File> {
    let mut f = BufWriter::new(File::create(path).unwrap());
    f.write_all(facet::MAGIC).unwrap();
    f
}

fn put(out: &mut BufWriter<File>, bytes: &[u8]) {
    out.write_all(&(bytes.len() as u32).to_le_bytes()).unwrap();
    out.write_all(bytes).unwrap();
}

fn main() {
    let path = std::env::args().nth(1).unwrap();
    let mut reader = BufReader::new(File::open(path).unwrap());
    facet::read_magic(&mut reader).unwrap();
    let mut all_fonts = HashMap::new();
    let mut streams: HashMap<webrender::api::DocumentId, Stream> = HashMap::new();
    let mut previous = None;
    let mut hdr = [0; 4];
    while reader.read_exact(&mut hdr).is_ok() {
        let n = u32::from_le_bytes(hdr);
        let flags = n & (INPUT_FLAG | VIDEO_FLAG);
        let size = n ^ flags;
        assert!(size < 128 * 1024 * 1024);
        let mut bytes = vec![0; size as usize];
        if reader.read_exact(&mut bytes).is_err() {
            break;
        }
        // The recorder emits video planes immediately after the owning transaction.
        if flags == VIDEO_FLAG {
            let key = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            streams
                .get_mut(&previous.unwrap())
                .unwrap()
                .video
                .insert(key, bytes[28..].to_vec());
        }
        if flags != 0 {
            continue;
        }
        let mut rec = facet::decode_record(&bytes).unwrap();
        let doc = rec.document_id;
        previous = Some(doc);
        let s = streams.entry(doc).or_insert_with(|| {
            let name = format!("{}.{}", doc.namespace_id.0, doc.id);
            Stream {
                compact: Default::default(),
                video: Default::default(),
                raw: open(format!("{name}-raw.bin")),
                resolved: open(format!("{name}-resolved.bin")),
                late: open(format!("{name}-late.bin")),
                name,
                fonts: HashSet::new(),
                imported: 0,
                count: 0,
            }
        });
        put(&mut s.raw, &bytes);
        if s.count >= 100 {
            put(&mut s.late, &bytes);
        }
        s.count += 1;
        for (id, blob) in &rec.font_blobs {
            s.fonts.insert(*id);
            all_fonts.insert(*id, blob.clone());
        }
        for (_, id) in &rec.font_refs {
            if s.fonts.insert(*id) {
                rec.font_blobs.push((*id, all_fonts[id].clone()));
                s.imported += 1;
            }
        }
        let resolved = bincode::serialize(&rec).unwrap();
        put(&mut s.resolved, &resolved);
        s.compact.frame(&frame(KIND_RECORD, &resolved)).unwrap();
    }
    for s in streams.into_values() {
        let mut baseline = open(format!("{}-baseline.bin", s.name));
        let mut planes = 0;
        for f in s.compact.finish() {
            assert_eq!(f[0], KIND_RECORD);
            let mut rec = facet::decode_record(&f[5..]).unwrap();
            for u in &mut rec.resource_updates {
                if let ResourceUpdate::AddImage(img) = u {
                    if let Some(data) = s.video.get(&facet::image_key_u64(img.key)) {
                        assert_eq!(
                            data.len(),
                            (img.descriptor.size.width
                                * img.descriptor.size.height
                                * img.descriptor.format.bytes_per_pixel())
                                as usize
                        );
                        img.data = ImageData::new(data.clone());
                        planes += 1;
                    }
                }
            }
            put(&mut baseline, &bincode::serialize(&rec).unwrap());
        }
        print!("planes={planes} ");
        println!(
            "{} records={} imported_fonts={}",
            s.name, s.count, s.imported
        );
    }
}
