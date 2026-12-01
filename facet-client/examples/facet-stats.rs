//! Where the bytes of a recorder dump go, and how much of it a joining
//! viewer would not need (resources deleted or replaced before the end).
//!
//! cargo run --release -p facet-client --example facet-stats -- dump.bin[.zst]

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;

use facet::webrender::api::{ImageData, ImageKey};
use facet::webrender::render_api::ResourceUpdate;
use facet::SceneOp;

fn main() {
    let path = std::env::args().nth(1).expect("dump file");
    let file = File::open(&path).expect("open");
    let mut r: Box<dyn std::io::BufRead> = if path.ends_with(".zst") {
        Box::new(BufReader::new(zstd::stream::read::Decoder::new(file).unwrap()))
    } else {
        Box::new(BufReader::new(file))
    };
    facet::read_magic(&mut r).expect("header");
    let (mut total, mut n) = (0usize, 0usize);
    let mut cat: HashMap<&str, usize> = HashMap::new();
    // Live bytes per image key: what is dropped when it is deleted/replaced.
    let mut image_live: HashMap<ImageKey, usize> = HashMap::new();
    let mut blob_live: HashMap<(u64, i32, i32), usize> = HashMap::new();
    let (mut dead_img, mut dead_blob) = (0usize, 0usize);
    // Each category as its own zstd stream (level 3), like the wire.
    let mut z: HashMap<&str, zstd::stream::write::Encoder<'static, Vec<u8>>> = HashMap::new();
    let mut put = |k: &'static str, b: &[u8]| {
        use std::io::Write;
        z.entry(k).or_insert_with(|| zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap()).write_all(b).unwrap();
    };
    let mut font_sizes: Vec<usize> = Vec::new();
    let raw = |d: &ImageData| match d {
        ImageData::Raw(v) => v.len(),
        _ => 0,
    };
    while let Some(bytes) = facet::read_chunk(&mut r).expect("read") {
        total += bytes.len() + 4;
        n += 1;
        let rec = facet::decode_record(&bytes).expect("decode");
        for op in &rec.scene_ops {
            if let SceneOp::SetDisplayList { display_list: d, .. } = op {
                *cat.entry("display lists").or_default() += d.items_data.len() + d.spatial_tree.len() + d.interner_delta.len();
                put("display lists", &d.items_data);
                put("display lists", &d.spatial_tree);
            }
        }
        for (_, b) in &rec.font_blobs {
            *cat.entry("font files").or_default() += b.len();
            put("font files", b);
            font_sizes.push(b.len());
        }
        for t in &rec.blob_tiles {
            *cat.entry("blob tiles").or_default() += t.data.len();
            put("blob tiles", &t.data);
            let k = (facet::image_key_u64(t.request.key.as_image()), t.request.tile.x, t.request.tile.y);
            if let Some(old) = blob_live.insert(k, t.data.len()) {
                dead_blob += old;
            }
        }
        for u in &rec.resource_updates {
            match u {
                ResourceUpdate::AddImage(a) => {
                    *cat.entry("images (add)").or_default() += raw(&a.data);
                    if let ImageData::Raw(v) = &a.data { put("images", v); }
                    image_live.insert(a.key, raw(&a.data));
                }
                ResourceUpdate::UpdateImage(a) => {
                    *cat.entry("images (update)").or_default() += raw(&a.data);
                    if let ImageData::Raw(v) = &a.data { put("images", v); }
                    if let Some(old) = image_live.insert(a.key, raw(&a.data)) {
                        dead_img += old;
                    }
                }
                ResourceUpdate::DeleteImage(k) => dead_img += image_live.remove(k).unwrap_or(0),
                ResourceUpdate::DeleteBlobImage(k) => {
                    let id = facet::image_key_u64(k.as_image());
                    blob_live.retain(|kk, v| {
                        if kk.0 == id {
                            dead_blob += *v;
                            false
                        } else {
                            true
                        }
                    });
                }
                _ => {}
            }
        }
    }
    let mb = |b: usize| b as f64 / 1048576.0;
    for (k, e) in z {
        println!("  zstd {k:16} {:8.1} MiB", mb(e.finish().unwrap().len()));
    }
    font_sizes.sort();
    font_sizes.reverse();
    println!("{} font files, largest: {:?}", font_sizes.len(), &font_sizes[..font_sizes.len().min(12)]);
    println!("{n} records, {:.1} MiB", mb(total));
    let mut v: Vec<_> = cat.into_iter().collect();
    v.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    for (k, b) in v {
        println!("  {k:16} {:8.1} MiB", mb(b));
    }
    println!("droppable: images {:.1} MiB, blob tiles {:.1} MiB", mb(dead_img), mb(dead_blob));
    println!("live at the end: images {:.1} MiB, blob tiles {:.1} MiB", mb(image_live.values().sum()), mb(blob_live.values().sum()));
}
