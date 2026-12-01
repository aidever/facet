/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Decodes `KIND_VIDEO` frames (H.264) back into the image planes the
//! browser's WebRender had (see `facet_proto::video`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use facet_proto::video::{i420_to_plane, VideoHeader, I420};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

/// Streams decoded at most at once (more are unusual; the least recently
/// used one is dropped).
const MAX_STREAMS: usize = 8;

struct Stream {
    decoder: Decoder,
    /// Got a keyframe since the decoder was created or failed.
    synced: bool,
    used: Instant,
}

#[derive(Default)]
pub struct Videos {
    streams: HashMap<u64, Stream>,
    asked: Option<Instant>,
    failures: u32,
}

impl Videos {
    /// The planes of a frame, or `None` (not decodable yet). `ask_keyframe`
    /// is called (at most once a second) when a keyframe is needed.
    pub fn handle(&mut self, payload: &[u8], ask_keyframe: impl FnOnce()) -> Option<Vec<(u64, Arc<Vec<u8>>)>> {
        let (head, h264) = VideoHeader::decode(payload)?;
        if !self.streams.contains_key(&head.stream) {
            if self.streams.len() >= MAX_STREAMS {
                let oldest = *self.streams.iter().min_by_key(|(_, s)| s.used)?.0;
                self.streams.remove(&oldest);
            }
            let decoder = Decoder::new().ok()?;
            self.streams.insert(head.stream, Stream { decoder, synced: false, used: Instant::now() });
        }
        let s = self.streams.get_mut(&head.stream)?;
        s.used = Instant::now();
        if head.keyframe {
            s.synced = true;
        }
        let mut need_keyframe = !s.synced;
        let mut planes = None;
        if s.synced {
            match s.decoder.decode(h264) {
                Ok(Some(pic)) => {
                    let (w, h) = pic.dimensions();
                    let (ys, us, _) = pic.strides();
                    if (w, h) == (head.width as usize, head.height as usize) {
                        let i420 = I420 { width: w, height: h, y: pic.y(), u: pic.u(), v: pic.v(), y_stride: ys, uv_stride: us };
                        planes = Some(
                            head.planes.iter().enumerate().map(|(i, p)| (p.key, Arc::new(i420_to_plane(&i420, p, i)))).collect(),
                        );
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    self.failures += 1;
                    if self.failures <= 5 {
                        crate::log(&format!("video decode: {e}"));
                    }
                    s.synced = false;
                    need_keyframe = true;
                }
            }
        }
        if need_keyframe && self.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            self.asked = Some(Instant::now());
            ask_keyframe();
        }
        planes
    }
}
