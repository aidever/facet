//! Routes recorded documents by privileged native-widget pipeline IDs.
//! Unattributed records stay private until the matching widget is published.
mod retired;
use crate::{hub::Shared, images, video::Video};
use facet_proto::{frame, KIND_EVENT};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use webrender::api::DocumentId;
use webrender::nvr::{Record, SceneOp};

static NEXT: AtomicU64 = AtomicU64::new(1);
const MAX_PENDING: usize = 64 << 20;

pub struct Stream {
    pub shared: Arc<Shared>,
    pub epoch: AtomicU64,
    pub human: AtomicBool,
    pub inputs: Mutex<HashMap<String, TcpStream>>,
    pub generation: u64,
    video: Arc<Video>,
    audio: Mutex<Option<opus::Encoder>>,
    refiner: Mutex<images::Refiner>,
    events: Mutex<HashMap<String, Value>>,
}
impl Stream {
    fn new() -> Arc<Self> {
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        let cap = std::env::var("FACET_WORKSPACE_REPLAY_KIB").ok()
            .and_then(|s| s.parse::<usize>().ok()).unwrap_or(65536).clamp(128, 65536) << 10;
        let shared = Arc::new(Shared::workspace(cap));
        shared.new_generation(generation);
        Arc::new(Self {
            video: Video::new(shared.clone()),
            audio: Mutex::default(),
            refiner: Mutex::new(images::Refiner::spawn(shared.clone(), generation)),
            shared,
            generation,
            epoch: AtomicU64::new(0),
            human: AtomicBool::new(false),
            inputs: Mutex::default(),
            events: Mutex::default(),
        })
    }
    pub fn audio(&self, msg: &Value) {
        use base64::Engine;
        if msg["epoch"].as_u64() != Some(self.epoch.load(Ordering::SeqCst))
            || !self.human.load(Ordering::SeqCst)
            || self.shared.closed()
            || self.shared.lock().viewers.is_empty()
        {
            return;
        }
        let Some(encoded) = msg["pcm"].as_str().filter(|s| s.len() == 5120) else { return };
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded) else { return };
        if raw.len() != 3840 { return; }
        let mut pcm = [0i16; 1920];
        for (sample, pair) in pcm.iter_mut().zip(raw.chunks_exact(2)) {
            *sample = i16::from_le_bytes([pair[0], pair[1]]);
        }
        let mut audio = self.audio.lock().unwrap();
        if audio.is_none() {
            *audio = opus::Encoder::new(48000, opus::Channels::Stereo, opus::Application::Audio).ok();
        }
        if let Some(encoder) = audio.as_mut() {
            let mut packet = [0u8;4000];
            if let Ok(n) = encoder.encode(&pcm, &mut packet) {
                self.shared.broadcast(Arc::new(frame(facet_proto::KIND_AUDIO, &packet[..n])), true);
            }
        }
    }
    fn event(&self, value: Value) {
        let key = value["t"].as_str().unwrap_or_default().to_owned();
        let mut events = self.events.lock().unwrap();
        if events.get(&key) == Some(&value) {
            return;
        }
        events.insert(key, value.clone());
        drop(events);
        let packet = frame(KIND_EVENT, value.to_string().as_bytes());
        if value["t"] == "workspace-control" {
            // New viewers receive current ownership in the handshake. Existing
            // viewers need the change even while drawing credit is exhausted.
            self.shared.broadcast(Arc::new(packet), false);
        } else {
            self.shared.log(self.generation, packet);
        }
    }
    pub fn close_inputs(&self) {
        for (_, sock) in self.inputs.lock().unwrap().drain() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }
    fn close(&self) {
        self.close_inputs();
        self.shared.close();
    }
    fn record(&self, buf: &[u8]) {
        // Invalid records never reach another workspace as a raw fallback.
        self.enqueue(images::rewrite(buf));
    }
    fn enqueue(&self, rewritten: std::io::Result<images::Rewritten>) {
        if self.shared.closed() {
            return;
        }
        if let Ok(r) = rewritten {
            for (hash, data) in &r.fonts {
                self.shared.add_font(self.generation, *hash, data.clone());
            }
            self.refiner
                .lock()
                .unwrap()
                .log_and_enqueue(&self.shared, self.generation, r);
            self.shared.schedule(self.generation);
        } else {
            self.close();
        }
    }
}

enum Packet {
    Record(Vec<u8>),
    Video(Vec<u8>),
}
#[derive(Default)]
struct Document {
    pipeline: Option<String>,
    owner: Option<String>,
    fonts: HashSet<u64>,
    poisoned: bool,
    pending: Vec<Packet>,
}
struct View {
    stream: Arc<Stream>,
    manifest: Value,
    main: Option<DocumentId>,
}
#[derive(Default)]
pub struct Registry {
    generation: u64,
    fonts: HashMap<u64, Vec<u8>>,
    font_bytes: usize,
    docs: HashMap<DocumentId, Document>,
    pipelines: HashMap<String, String>,
    views: HashMap<String, View>,
    pending_bytes: usize,
    last: Option<DocumentId>,
    retired: retired::Retired,
}
fn video_limit(cpu: u8, human: bool) -> u32 {
    match (cpu, human) {
        (0, _) => 0,
        (1, true) => 24,
        (1, false) => 15,
        (_, true) => 15,
        (_, false) => 8,
    }
}
const FLOOR: usize = 64 << 10;

// Split the incremental replay budget. A complete baseline must always survive.
// Redistribute unused shares when a stream hits its own ceiling.
fn allocate(pool: usize, demands: &[(usize, usize)]) -> Vec<usize> {
    let mut targets = vec![FLOOR; demands.len()];
    let mut left = pool.saturating_sub(FLOOR.saturating_mul(demands.len()));
    let mut active: Vec<_> = (0..demands.len()).collect();
    active.sort_unstable_by_key(|&i| {
        let (weight, cap) = demands[i];
        (cap - FLOOR) * (4 / weight)
    });
    let mut weights: usize = demands.iter().map(|d| d.0).sum();
    for i in active {
        let (weight, cap) = demands[i];
        let extra = (left * weight / weights).min(cap - FLOOR);
        targets[i] += extra;
        left -= extra;
        weights -= weight;
    }
    targets
}

// Each profile competes at its highest active priority, not the sum of all
// its windows. A background profile cannot multiply its share by opening tabs.
fn profile_budgets(pool: usize, groups: &[Vec<(usize, usize)>]) -> Vec<Vec<usize>> {
    let floors: Vec<usize> = groups.iter().map(|g| g.len() * FLOOR).collect();
    let spare = pool.saturating_sub(floors.iter().sum());
    let demands: Vec<_> = groups.iter().map(|g| {
        let weight = g.iter().map(|d| d.0).max().unwrap_or(1);
        let extra: usize = g.iter().map(|d| d.1 - FLOOR).sum();
        (weight, FLOOR + extra)
    }).collect();
    let quotas = allocate(spare + groups.len() * FLOOR, &demands);
    groups.iter().enumerate().map(|(i, group)| {
        allocate(floors[i] + (quotas[i] - FLOOR), group)
    }).collect()
}

pub fn rebalance(groups: Vec<Vec<Arc<Stream>>>, total: u64, pressure: u8, cpu: u8) {
    if groups.is_empty() { return; }
    let default_kib = if total == 0 { 65536 } else { (total >> 17).clamp(1024, 65536) as usize };
    let pool = std::env::var("FACET_WORKSPACE_POOL_KIB").ok()
        .and_then(|s| s.parse::<usize>().ok()).unwrap_or(default_kib)
        .clamp(64, 262144) << 10;
    let demands: Vec<_> = groups.iter().map(|streams| streams.iter().map(|s| {
        let idle = s.shared.lock().viewers.is_empty();
        let human = s.human.load(Ordering::Relaxed);
        s.shared.video_fps_limit.store(video_limit(cpu, human), Ordering::Relaxed);
        let weight = if idle { 1 } else if human { 4 } else { 2 };
        (weight, s.shared.ceiling(pressure + u8::from(idle)))
    }).collect()).collect();
    let targets = profile_budgets(pool >> pressure, &demands);
    for (s, target) in groups.iter().flatten().zip(targets.into_iter().flatten()) {
        s.shared.set_budget(target);
        s.shared.schedule(s.generation);
    }
}

#[test]
fn multiple_profiles_cannot_compete_by_window_count() {
    let groups = vec![vec![(1, 32*FLOOR); 4], vec![(1, 32*FLOOR)]];
    let fair = profile_budgets(21*FLOOR, &groups);
    assert_eq!(fair, vec![vec![3*FLOOR;4], vec![9*FLOOR]]);
    let viewer = vec![groups[0].clone(),vec![(4, 32*FLOOR)]];
    let fair = profile_budgets(25*FLOOR, &viewer);
    assert_eq!(fair, vec![vec![2*FLOOR;4], vec![17*FLOOR]]);
    let capped = vec![groups[0].clone(), vec![(4, 2*FLOOR)]];
    let fair = profile_budgets(22*FLOOR, &capped);
    assert_eq!(fair, vec![vec![5*FLOOR;4], vec![2*FLOOR]]);
}

#[test]
fn shared_budget_prioritizes_viewers_and_recovers() {
    let streams = [(1, 16*FLOOR), (2, 16*FLOOR), (4, 16*FLOOR)];
    let normal = allocate(10*FLOOR, &streams);
    assert_eq!(normal, vec![2*FLOOR, 3*FLOOR, 5*FLOOR]);
    assert_eq!(allocate(2*FLOOR, &streams), vec![FLOOR; 3]);
    assert_eq!(allocate(10*FLOOR, &streams), normal);
    assert_eq!(allocate(8*FLOOR, &[(1, 9*FLOOR), (4, 2*FLOOR)]), vec![6*FLOOR, 2*FLOOR]);
    assert_eq!(allocate(10*FLOOR, &streams[..1]), vec![10*FLOOR]);
}

impl Registry {
    // Only a fresh, positive no-viewer sample can put a window to sleep.
    // An incomplete registry sample cannot be interpreted as an empty one.
    pub fn collect_streams(&self, groups: &mut Vec<Vec<Arc<Stream>>>) -> Vec<String> {
        let mut out = Vec::new();
        let mut idle = Vec::new();
        for (ws, view) in &self.views {
            if view.stream.shared.closed() { continue; }
            if view.main.is_some() && view.stream.shared.lock().viewers.is_empty() {
                idle.push(ws.clone());
            }
            out.push(view.stream.clone());
        }
        if !out.is_empty() { groups.push(out); }
        idle
    }
    pub fn reset(&mut self, generation: u64) {
        for v in self.views.values() {
            v.stream.close();
        }
        *self = Self {
            generation,
            ..Default::default()
        };
    }
    pub fn get(&self, ws: &str) -> Option<Arc<Stream>> {
        self.views
            .get(ws)
            .filter(|v| {
                v.main.is_some()
                    && !v.stream.shared.closed()
                    && !v.stream.shared.lock().truncated

            })
            .map(|v| v.stream.clone())
    }
    pub fn remove(&mut self, ws: &str) {
        if let Some(view) = self.views.remove(ws) {
            view.stream.close();
        }
        self.retired.insert(("ws", ws));
        self.retire_routes(ws);
    }
    fn retire_routes(&mut self, ws: &str) {
        self.pipelines.retain(|pipeline, owner| {
            if owner != ws { return true; }
            self.retired.insert(("pipeline", pipeline.as_str()));
            false
        });
        let docs: Vec<_> = self.docs.iter()
            .filter(|(_, d)| d.owner.as_deref() == Some(ws))
            .map(|(&id, _)| id)
            .collect();
        for id in docs {
            self.retire_doc(id);
        }
    }
    fn retire_doc(&mut self, id: DocumentId) {
        self.retired.insert(("doc", id));
        if self.last == Some(id) { self.last = None; }
        if let Some(doc) = self.docs.remove(&id) {
            for p in doc.pending {
                self.pending_bytes -= match p {
                    Packet::Record(b) | Packet::Video(b) => b.len(),
                };
            }
        }
    }
    pub fn metrics(&self) -> Value {
        json!({
            "views": self.views.len(),
            "documents": self.docs.len(),
            "pipelines": self.pipelines.len(),
            "unowned": self.docs.values().filter(|d| d.owner.is_none()).count(),
            "pending_bytes": self.pending_bytes,
            "font_bytes": self.font_bytes,
            "retired_fill_per_mille": self.retired.fill_per_mille(),
        })
    }
    pub fn manifest(&mut self, generation: u64, msg: Value) {
        if generation != self.generation {
            return;
        }
        let Some(ws) = msg["ws"]
            .as_str()
            .filter(|w| facet_proto::valid_profile_id(w))
            .map(str::to_owned)
        else {
            return;
        };
        if !self.views.contains_key(&ws) && self.retired.contains(("ws", ws.as_str())) {
            return;
        }
        let Some(list) = msg["surfaces"].as_array().filter(|a| a.len() <= 32) else {
            return;
        };
        let Some(main) = list
            .iter()
            .find(|s| s["kind"] == "main")
            .and_then(|s| s["pipeline"].as_str())
        else {
            return;
        };
        if main.split(':').count() != 2 || main.split(':').any(|p| p.parse::<u32>().is_err()) {
            return;
        }
        for surface in list {
            let Some(key) = surface["pipeline"].as_str() else {
                return;
            };
            if !self.pipelines.contains_key(key) && self.retired.contains(("pipeline", key)) {
                self.remove(&ws);
                return;
            }
            if let Some(other) = self.pipelines.get(key) {
                if other != &ws {
                    let other = other.clone();
                    self.remove(&other);
                    self.remove(&ws);
                    return;
                }
            }
        }
        let root_changed = self.views.get(&ws).is_some_and(|v| {
            v.manifest["surfaces"]
                .as_array()
                .and_then(|a| a.iter().find(|s| s["kind"] == "main"))
                .map(|s| s["pipeline"].as_str())
                != Some(Some(main))
        });
        if root_changed {
            if let Some(v) = self.views.remove(&ws) {
                v.stream.close();
            }
            self.retire_routes(&ws);
        }
        for surface in list {
            if let Some(key) = surface["pipeline"].as_str() {
                self.pipelines.insert(key.to_owned(), ws.clone());
            }
        }
        let view = self.views.entry(ws.clone()).or_insert_with(|| View {
            stream: Stream::new(),
            manifest: Value::Null,
            main: None,
        });
        let epoch = msg["epoch"].as_u64().unwrap_or(0);
        {
            let mut inputs = view.stream.inputs.lock().unwrap();
            view.stream.human.store(false, Ordering::SeqCst);
            if view.stream.epoch.swap(epoch, Ordering::SeqCst) != epoch {
                *view.stream.audio.lock().unwrap() = None;
                for v in view.stream.shared.lock().viewers.values_mut() { v.live.clear(); }
                for (_, socket) in inputs.drain() {
                    let _ = socket.shutdown(Shutdown::Both);
                }
            }
            view.stream
                .human
                .store(msg["owner"] == "human", Ordering::SeqCst);
        }
        view.manifest = msg;
        self.attach_documents();
        self.publish(&ws);
    }
    fn attach_documents(&mut self) {
        let keys: Vec<_> = self.docs.keys().copied().collect();
        for key in keys {
            let doc = self.docs.get_mut(&key).unwrap();
            let owner = doc
                .pipeline
                .as_ref()
                .and_then(|p| self.pipelines.get(p))
                .cloned();
            if let Some(owner) = owner {
                if doc.owner.as_ref().is_some_and(|old| old != &owner) {
                    continue;
                }
                if doc.poisoned {
                    continue;
                }
                if doc.owner.as_ref() == Some(&owner) && doc.pending.is_empty() {
                    continue;
                }
                doc.owner = Some(owner.clone());
                let Some(view) = self.views.get_mut(&owner) else {
                    continue;
                };
                if view.manifest["surfaces"]
                    .as_array()
                    .is_some_and(|surfaces| {
                        surfaces.iter().any(|s| {
                            s["kind"] == "main" && s["pipeline"].as_str() == doc.pipeline.as_deref()
                        })
                    })
                {
                    view.main = Some(key);
                    view.stream
                        .event(json!({"t":"workspace-main","doc":[key.namespace_id.0,key.id]}));
                }
                for packet in doc.pending.drain(..) {
                    match packet {
                        Packet::Record(b) => {
                            self.pending_bytes -= b.len();
                            view.stream.record(&b);
                        }
                        Packet::Video(b) => {
                            self.pending_bytes -= b.len();
                            view.stream.video.push(view.stream.generation, &b);
                        }
                    }
                }
            }
        }
    }
    fn publish(&self, ws: &str) {
        let Some(view) = self.views.get(ws) else {
            return;
        };
        let Some(main) = view.main else { return };
        let pair = |d: DocumentId| json!([d.namespace_id.0, d.id]);
        view.stream
            .event(json!({"t":"workspace-main","doc":pair(main)}));
        view.stream
            .event(json!({"t":"title","s":view.manifest["title"]}));
        let popups: Vec<_> = view.manifest["surfaces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["kind"] == "popup")
            .filter_map(|s| {
                let (id, _) = self.docs.iter().find(|(_, d)| {
                    d.owner.as_deref() == Some(ws)
                        && d.pipeline.as_deref() == s["pipeline"].as_str()
                })?;
                Some(json!({"x":s["x"],"y":s["y"],"w":s["w"],"h":s["h"],"doc":pair(*id)}))
            })
            .collect();
        view.stream.event(json!({"t":"popups","list":popups}));
        view.stream.event(json!({"t":"workspace-control","human":view.stream.human.load(Ordering::SeqCst),"epoch":view.stream.epoch.load(Ordering::SeqCst),"workspace":ws}));
    }
    fn poison(&mut self, id: DocumentId) {
        let doc = self.docs.entry(id).or_default();
        doc.poisoned = true;
        for p in doc.pending.drain(..) {
            self.pending_bytes -= match p {
                Packet::Record(b) | Packet::Video(b) => b.len(),
            };
        }
        if let Some(v) = doc.owner.as_ref().and_then(|w| self.views.get(w)) {
            v.stream.close();
        }
    }
    // One recorder thread supplies records and video in wire order. Decode
    // before taking the routing lock. Pin the original stream while encoding
    // so a window replacement cannot redirect bytes to its successor.
    pub fn ingest(registry: &Mutex<Self>, generation: u64, raw: &[u8]) {
        let decoded = bincode::deserialize::<Record>(raw).ok();
        let routed = registry.lock().unwrap().route(generation, decoded, raw.len());
        if let Some((stream, record, publish)) = routed {
            if !stream.shared.closed() {
                stream.enqueue(images::rewrite_record(record, raw));
            }
            if publish {
                let registry = registry.lock().unwrap();
                if registry.generation == generation {
                    for ws in registry.views.keys() {
                        registry.publish(ws);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn record(&mut self, generation: u64, raw: &[u8]) {
        let registry = Mutex::new(std::mem::take(self));
        Self::ingest(&registry, generation, raw);
        *self = registry.into_inner().unwrap();
    }

    fn route(&mut self, generation: u64, decoded: Option<Record>, size: usize)
        -> Option<(Arc<Stream>, Record, bool)>
    {
        if generation != self.generation {
            return None;
        }
        self.last = None;
        let Some(mut rec) = decoded else {
            for view in self.views.values() {
                view.stream.close();
            }
            return None;
        };
        let id = rec.document_id;
        if !self.docs.contains_key(&id) && self.retired.contains(("doc", id)) {
            return None;
        }
        if self.docs.get(&id).is_some_and(|d| d.poisoned) {
            return None;
        }
        let root = rec.scene_ops.iter().find_map(|op| {
            if let SceneOp::SetRootPipeline(p) = op {
                Some(format!("{}:{}", p.0, p.1))
            } else {
                None
            }
        });
        let old = self.docs.get(&id).and_then(|d| d.pipeline.as_ref());
        if old.is_some() && root.as_ref().is_some_and(|p| Some(p) != old) {
            self.poison(id);
            return None;
        }
        let pipeline = root.as_ref().or(old);
        let owner = pipeline.and_then(|p| self.pipelines.get(p)).cloned();
        if owner.is_none() && pipeline.is_some_and(|p| self.retired.contains(("pipeline", p.as_str()))) {
            self.retire_doc(id);
            return None;
        }
        if !self.docs.contains_key(&id) && self.docs.len() >= 1024 {
            if let Some(ws) = owner {
                self.remove(&ws);
            }
            return None;
        }
        if size > MAX_PENDING {
            self.poison(id);
            return None;
        }
        let doc = self.docs.entry(id).or_default();
        let newly_mapped = doc.pipeline.is_none() && root.is_some();
        if let Some(root) = root {
            doc.pipeline = Some(root);
        }
        // Attach a known native widget before testing the unknown-buffer budget.
        // This keeps an unrelated unowned window from blocking a valid stream.
        if newly_mapped || (doc.owner.is_none() && owner.is_some()) {
            self.attach_documents();
        }
        for (font, bytes) in &rec.font_blobs {
            if !self.fonts.contains_key(font) {
                if self.font_bytes + bytes.len() > MAX_PENDING {
                    self.poison(id);
                    return None;
                }
                self.font_bytes += bytes.len();
                self.fonts.insert(*font, bytes.clone());
            }
        }
        let doc = self.docs.get_mut(&id).unwrap();
        for (font, _) in &rec.font_blobs {
            doc.fonts.insert(*font);
        }
        for (_, font) in &rec.font_refs {
            if !doc.fonts.contains(font) {
                let Some(bytes) = self.fonts.get(font) else {
                    self.poison(id);
                    return None;
                };
                rec.font_blobs.push((*font, bytes.clone()));
                doc.fonts.insert(*font);
            }
        }
        let doc = self.docs.get_mut(&id).unwrap();
        if let Some(view) = doc.owner.as_ref().and_then(|w| self.views.get(w)) {
            self.last = Some(id);
            return Some((view.stream.clone(), rec, newly_mapped));
        }
        let Ok(buf) = bincode::serialize(&rec) else {
            self.poison(id);
            return None;
        };
        if self.pending_bytes + buf.len() > MAX_PENDING {
            self.poison(id);
            return None;
        }
        self.pending_bytes += buf.len();
        doc.pending.push(Packet::Record(buf));
        self.last = Some(id);
        None
    }
    pub fn video(&mut self, generation: u64, buf: Vec<u8>) {
        if generation != self.generation {
            return;
        }
        let Some(doc) = self.last.and_then(|d| self.docs.get_mut(&d)) else {
            return;
        };
        if doc.poisoned {
            return;
        }
        if let Some(view) = doc.owner.as_ref().and_then(|w| self.views.get(w)) {
            view.stream.video.push(view.stream.generation, &buf);
        } else if self.pending_bytes + buf.len() <= MAX_PENDING {
            self.pending_bytes += buf.len();
            doc.pending.push(Packet::Video(buf));
        } else if let Some(id) = self.last {
            self.poison(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrender::api::{FontKey, IdNamespace, PipelineId};
    fn record(id: u32, pipeline: u32, seq: u64) -> Record {
        Record {
            seq,
            time_ns: seq,
            document_id: DocumentId::new(IdNamespace(1), id),
            scene_ops: vec![SceneOp::SetRootPipeline(PipelineId(1, pipeline))],
            frame_ops: vec![],
            resource_updates: vec![],
            font_blobs: vec![],
            font_refs: vec![],
            blob_tiles: vec![],
            generate_frame: true,
            invalidate_rendered_frame: false,
        }
    }
    fn send(r: &mut Registry, rec: &Record) {
        r.record(7, &bincode::serialize(rec).unwrap());
    }
    fn manifest(r: &mut Registry, ws: &str, pipeline: u32, epoch: u64, owner: &str) {
        r.manifest(
            7,
            json!({"ws":ws,"epoch":epoch,"owner":owner,"title":ws,
            "surfaces":[{"kind":"main","pipeline":format!("1:{pipeline}")}]}),
        );
    }
    fn docs(s: &Stream) -> Vec<DocumentId> {
        s.shared
            .lock()
            .frames
            .iter()
            .filter(|f| f[0] == facet_proto::KIND_RECORD)
            .map(|f| bincode::deserialize::<Record>(&f[5..]).unwrap().document_id)
            .collect()
    }
    #[test]
    fn unknown_quarantine_cannot_block_a_known_native_surface() {
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(99, 999, 1));
        let fill = MAX_PENDING - r.pending_bytes;
        r.video(7, vec![0; fill]);
        assert_eq!(r.pending_bytes, MAX_PENDING);
        manifest(&mut r, "a", 91, 1, "human");
        send(&mut r, &record(11, 91, 2));
        let stream = r.get("a").expect("known window bypasses unowned buffering");
        assert_eq!(docs(&stream), vec![DocumentId::new(IdNamespace(1), 11)]);
        assert!(!r.docs[&DocumentId::new(IdNamespace(1), 11)].poisoned);
    }
    #[test]
    fn closed_surfaces_do_not_recreate_unowned_teardown_queues() {
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(11, 91, 1));
        manifest(&mut r, "a", 91, 1, "human");
        r.remove("a");
        for seq in 2..40 {
            send(&mut r, &record(11, 91, seq));
            send(&mut r, &record(12, 91, seq));
        }
        assert_eq!(r.pending_bytes, 0);
        assert!(r.docs.is_empty());
        assert!(r.pipelines.is_empty());
        assert!(r.get("a").is_none());
        manifest(&mut r, "b", 91, 1, "human");
        assert!(r.get("b").is_none());
        send(&mut r, &record(11, 92, 99));
        manifest(&mut r, "c", 92, 1, "human");
        assert!(r.get("c").is_none());
        send(&mut r, &record(13, 92, 100));
        assert!(r.get("c").is_some());
    }
    #[test]
    fn closed_windows_do_not_count_against_live_document_limit() {
        let mut r = Registry::default();
        r.reset(7);
        for n in 1..=4096 {
            let ws = format!("ws-{n}");
            let key = format!("1:{n}");
            let id = record(n, n, 1).document_id;
            r.pipelines.insert(key.clone(), ws.clone());
            r.docs.insert(id, Document {
                pipeline: Some(key), owner: Some(ws.clone()), ..Default::default()
            });
            r.remove(&ws);
            assert!(r.docs.is_empty() && r.pipelines.is_empty());
        }
        send(&mut r, &record(5000, 5000, 1));
        manifest(&mut r, "fresh", 5000, 1, "human");
        assert!(r.get("fresh").is_some());
        r.remove("fresh");
    }

    #[test]
    fn unowned_documents_do_not_amplify_other_workspaces_state_events() {
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(11, 91, 1));
        manifest(&mut r, "a", 91, 1, "human");
        let a = r.get("a").unwrap();
        let count = a.shared.lock().frames.len();
        for i in 100..200 {
            send(&mut r, &record(i, i, 1));
        }
        assert_eq!(a.shared.lock().frames.len(), count);
    }
    #[test]
    fn unknown_documents_wait_and_matching_is_independent_of_arrival_order() {
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(11, 91, 1));
        send(&mut r, &record(12, 92, 2));
        assert!(r.get("a").is_none());
        manifest(&mut r, "b", 92, 1, "human");
        manifest(&mut r, "a", 91, 1, "agent");
        let a = r.get("a").unwrap();
        let b = r.get("b").unwrap();
        assert_eq!(docs(&a), vec![DocumentId::new(IdNamespace(1), 11)]);
        assert_eq!(docs(&b), vec![DocumentId::new(IdNamespace(1), 12)]);
        assert!(!a.human.load(Ordering::SeqCst));
        assert!(b.human.load(Ordering::SeqCst));
        assert_eq!(r.pending_bytes, 0);
    }
    #[test]
    fn conflicting_widget_ownership_closes_both_scopes() {
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(11, 91, 1));
        manifest(&mut r, "a", 91, 1, "human");
        let a = r.get("a").unwrap();
        manifest(&mut r, "b", 91, 1, "human");
        assert!(a.shared.closed());
        assert!(r.get("a").is_none());
        assert!(r.get("b").is_none());
        manifest(&mut r, "a", 91, 2, "human");
        assert!(r.get("a").is_none());
    }
    #[test]
    fn generations_and_closed_workspaces_cannot_resume_old_streams() {
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(11, 91, 1));
        manifest(&mut r, "a", 91, 1, "human");
        let old = r.get("a").unwrap();
        r.remove("a");
        assert!(old.shared.closed());
        manifest(&mut r, "a", 91, 2, "human");
        assert!(r.get("a").is_none());
        r.reset(8);
        manifest(&mut r, "b", 91, 1, "human");
        assert!(r.get("b").is_none());
        r.record(7, &bincode::serialize(&record(11, 91, 2)).unwrap());
        assert!(r.docs.is_empty());
    }
    #[test]
    fn delayed_encoding_cannot_follow_a_reused_pipeline() {
        let mut r = Registry::default();
        r.reset(7);
        manifest(&mut r, "a", 91, 1, "human");
        let rec = record(11, 91, 1);
        let wire = bincode::serialize(&rec).unwrap();
        let (old, decoded, _) = r.route(7, Some(rec), wire.len()).unwrap();
        r.reset(8);
        r.manifest(8, json!({"ws":"b","epoch":1,"owner":"human",
            "surfaces":[{"kind":"main","pipeline":"1:91"}]}));
        let registry = Mutex::new(r);
        Registry::ingest(&registry, 8, &bincode::serialize(&record(12, 91, 2)).unwrap());
        old.enqueue(images::rewrite_record(decoded, &wire));
        assert!(old.shared.closed());
        let current = registry.lock().unwrap().get("b").unwrap();
        assert_eq!(docs(&current), vec![record(12, 91, 2).document_id]);
    }

    #[test]
    fn cross_document_font_dedup_preserves_only_referenced_blobs() {
        let mut r = Registry::default();
        r.reset(7);
        let mut one = record(11, 91, 1);
        one.font_blobs = vec![(41, vec![1, 2, 3]), (42, vec![4, 5, 6])];
        send(&mut r, &one);
        let mut two = record(12, 92, 2);
        two.font_refs = vec![(FontKey::new(IdNamespace(1), 3), 41)];
        send(&mut r, &two);
        let doc = &r.docs[&two.document_id];
        let Packet::Record(b) = &doc.pending[0] else {
            panic!()
        };
        let resolved: Record = bincode::deserialize(b).unwrap();
        assert_eq!(resolved.font_blobs, vec![(41, vec![1, 2, 3])]);
        two.seq = 3;
        two.font_refs = vec![(FontKey::new(IdNamespace(1), 4), 99)];
        send(&mut r, &two);
        assert!(r.docs[&two.document_id].poisoned);
        manifest(&mut r, "b", 92, 1, "human");
        assert!(r.get("b").is_none());
    }
    #[test]
    fn malformed_record_drops_video_attribution_and_root_mutation_is_rejected() {
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(11, 91, 1));
        r.record(7, b"malformed");
        r.video(7, vec![0; 30]);
        assert_eq!(r.docs.values().next().unwrap().pending.len(), 1);
        send(&mut r, &record(11, 92, 2));
        assert!(r.docs.values().next().unwrap().poisoned);
    }
    #[test]
    fn takeover_invalidates_connected_input_and_publishes_readonly() {
        use std::net::TcpListener;
        let mut r = Registry::default();
        r.reset(7);
        send(&mut r, &record(11, 91, 1));
        manifest(&mut r, "a", 91, 1, "human");
        let stream = r.get("a").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        stream.inputs.lock().unwrap().insert("input".into(), server);
        stream.shared.lock().viewers.insert(42, Default::default());
        let head = stream.shared.lock().end();
        manifest(&mut r, "a", 91, 2, "agent");
        assert!(stream.inputs.lock().unwrap().is_empty());
        assert_eq!(stream.epoch.load(Ordering::SeqCst), 2);
        assert!(!stream.human.load(Ordering::SeqCst));
        {
            let hub = stream.shared.lock();
            assert_eq!(hub.end(), head, "ownership must not enter replay history");
            let packet = hub.viewers[&42].queue.front().unwrap();
            let event: Value = serde_json::from_slice(&packet[5..]).unwrap();
            assert_eq!(event["t"], "workspace-control");
            assert_eq!(event["epoch"], 2);
            assert_eq!(event["human"], false);
        }
        let mut b = [0];
        assert_eq!(std::io::Read::read(&mut &client, &mut b).unwrap(), 0);
    }
}

#[test]
fn cpu_budget_prioritizes_human_control() {
    assert_eq!(video_limit(0, false), 0);
    assert_eq!(video_limit(0, true), 0);
    for level in [1, 2] {
        assert!(video_limit(level, true) > video_limit(level, false));
    }
    assert!(video_limit(2, true) < video_limit(1, true));
}
