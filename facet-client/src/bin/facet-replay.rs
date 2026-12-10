//! Offline check of a recorder dump (`MOZ_NVR_DUMP_DIR`): replays it and
//! writes every Nth frame of the browser window as PNG.
//!
//! facet-replay <facet-PID.bin> <out-dir> [--every N]
//!
//! The last frame is always written as `last.png`.

use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use facet::{EngineMsg, Frame, Session};

fn save_png(path: &Path, f: &Frame) {
    let mut enc = png::Encoder::new(BufWriter::new(File::create(path).unwrap()), f.width, f.height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let rgb: Vec<u8> = f.pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    enc.write_header().unwrap().write_image_data(&rgb).unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: facet-replay <facet-PID.bin[.zst]> <out-dir> [--every N] [--list]");
        std::process::exit(2);
    }
    let out = Path::new(&args[2]);
    std::fs::create_dir_all(out).unwrap();
    let every: u64 = match args.get(3).map(String::as_str) {
        Some("--every") => args[4].parse().expect("--every N"),
        _ => 1,
    };
    let list = args.iter().any(|a| a == "--list");
    let file = File::open(&args[1]).expect("open dump");
    let mut r: Box<dyn std::io::BufRead> = if args[1].ends_with(".zst") {
        Box::new(BufReader::new(zstd::stream::read::Decoder::new(file).expect("zstd")))
    } else {
        Box::new(BufReader::new(file))
    };
    facet::read_magic(&mut r).expect("header");

    let (tx, rx) = mpsc::channel();
    let mut session = Session::new(tx);
    let (mut frames, mut written) = (0u64, 0);
    let mut last: Option<facet::Frame> = None;
    while let Some(bytes) = facet::read_chunk(&mut r).expect("read") {
        let rec = facet::decode_record(&bytes).expect("decode");
        let (doc, seq, generate) = (rec.document_id, rec.seq, rec.generate_frame);
        if list {
            let dls = rec.scene_ops.iter().filter(|o| matches!(o, facet::SceneOp::SetDisplayList { .. })).count();
            println!(
                "#{seq} t={:.3} doc {}:{} scene_ops {} (dl {dls}) frame_ops {} res {} fonts {} tiles {} gen {}",
                rec.time_ns as f64 / 1e9 % 1000.0, doc.namespace_id.0, doc.id, rec.scene_ops.len(), rec.frame_ops.len(),
                rec.resource_updates.len(), rec.font_blobs.len(), rec.blob_tiles.len(), generate
            );
        }
        session.apply(rec);
        if !generate || session.main_doc() != Some(doc) {
            continue;
        }
        // Wait for this document's frame; other documents' frames are consumed.
        let mut got = None;
        while got.is_none() {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(EngineMsg::FrameReady(d, _)) if d == doc => {
                    frames += 1;
                    got = Some(session.frame_ready(d, true));
                }
                Ok(EngineMsg::FrameReady(d, _)) => {
                    session.frame_ready(d, false);
                }
                Ok(_) => {}
                Err(_) => {
                    eprintln!("record {seq}: no frame from WebRender");
                    break;
                }
            }
        }
        if let Some(Some(f)) = got {
            if frames % every == 0 {
                save_png(&out.join(format!("frame-{seq:06}.png")), &f);
                written += 1;
            }
            last = Some(f);
        }
    }
    if let Some(f) = &last {
        save_png(&out.join("last.png"), f);
    }
    let main = session.main_doc();
    println!("{} records; main document {:?} {:?}; wrote {written} PNG(s)", session.records, main, main.and_then(|d| session.view(d)));
}
