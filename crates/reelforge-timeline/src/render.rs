//! `Renderer`: loads resources once, executes draw lists, and renders frame ranges
//! in parallel with deterministic, ordered delivery.

use crate::pixels;
use crate::tree::{device_scale, Timeline};
use crate::{DrawOp, Group, ResourceId, ResourceReq};
use rayon::prelude::*;
use reelforge_raster::{Affine, DecodeOptions, Frame, IRect, PaintSample, Plane, Plate, PlateRequest, PlaneI420, RgbaPremul, Sampling, ShapeSample};
use reelforge_spec::{BlendMode, ColorTags, Error, MaskMode, MatteMode, Result};
use reelforge_text::{TextPlate, TextState};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::Path;
use std::sync::mpsc::{channel, sync_channel};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// The pixel operations the renderer needs. `RasterBackend` forwards to
/// reelforge-raster and reelforge-text; tests and alternative engines (GPU) supply
/// their own.
#[allow(clippy::too_many_arguments)]
pub trait Backend: Send + Sync {
    /// See `reelforge_raster::decode_image`.
    fn decode_image(&self, path: &Path, opts: &DecodeOptions) -> Result<RgbaPremul>;
    /// See `reelforge_raster::prepare_plate`.
    fn prepare_plate(&self, src: &RgbaPremul, req: &PlateRequest) -> Result<Plate>;
    /// See `reelforge_raster::draw_image`.
    fn draw_image(&self, dst: &mut RgbaPremul, src: &RgbaPremul, src_to_dst: &Affine, opacity: f32, blend: BlendMode, sampling: Sampling, clip: Option<IRect>);
    /// See `reelforge_raster::composite`.
    fn composite(&self, dst: &mut RgbaPremul, src: &RgbaPremul, x: i32, y: i32, opacity: f32, blend: BlendMode);
    /// See `reelforge_raster::fill`.
    fn fill(&self, dst: &mut RgbaPremul, shape: &ShapeSample, paint: &PaintSample, to_dst: &Affine, opacity: f32, blend: BlendMode);
    /// See `reelforge_raster::coverage`.
    fn coverage(&self, w: u32, h: u32, shape: &ShapeSample, to_dst: &Affine, feather: f32) -> Plane;
    /// See `reelforge_raster::apply_mask`.
    fn apply_mask(&self, img: &mut RgbaPremul, mask: &Plane);
    /// See `reelforge_raster::to_i420`.
    fn to_i420(&self, src: &RgbaPremul, dst: &mut PlaneI420, color: &ColorTags);
    /// Rasterise a text state at `device_scale` (fonts come from the timeline).
    fn render_text(&self, timeline: &Timeline, state: &TextState, device_scale: f32) -> Result<TextPlate>;
}

/// The production backend: reelforge-raster and reelforge-text.
pub struct RasterBackend;

impl Backend for RasterBackend {
    fn decode_image(&self, path: &Path, opts: &DecodeOptions) -> Result<RgbaPremul> {
        reelforge_raster::decode_image(path, opts)
    }
    fn prepare_plate(&self, src: &RgbaPremul, req: &PlateRequest) -> Result<Plate> {
        reelforge_raster::prepare_plate(src, req)
    }
    fn draw_image(&self, dst: &mut RgbaPremul, src: &RgbaPremul, m: &Affine, opacity: f32, blend: BlendMode, sampling: Sampling, clip: Option<IRect>) {
        reelforge_raster::draw_image(dst, src, m, opacity, blend, sampling, clip)
    }
    fn composite(&self, dst: &mut RgbaPremul, src: &RgbaPremul, x: i32, y: i32, opacity: f32, blend: BlendMode) {
        reelforge_raster::composite(dst, src, x, y, opacity, blend)
    }
    fn fill(&self, dst: &mut RgbaPremul, shape: &ShapeSample, paint: &PaintSample, to_dst: &Affine, opacity: f32, blend: BlendMode) {
        reelforge_raster::fill(dst, shape, paint, to_dst, opacity, blend)
    }
    fn coverage(&self, w: u32, h: u32, shape: &ShapeSample, to_dst: &Affine, feather: f32) -> Plane {
        reelforge_raster::coverage(w, h, shape, to_dst, feather)
    }
    fn apply_mask(&self, img: &mut RgbaPremul, mask: &Plane) {
        reelforge_raster::apply_mask(img, mask)
    }
    fn to_i420(&self, src: &RgbaPremul, dst: &mut PlaneI420, color: &ColorTags) {
        reelforge_raster::to_i420(src, dst, color)
    }
    fn render_text(&self, timeline: &Timeline, state: &TextState, device_scale: f32) -> Result<TextPlate> {
        reelforge_text::render(timeline.fonts()?, state, device_scale)
    }
}

/// Text plates kept across frames and workers. Bounded: when the bytes exceed the
/// cap the least recently used plates are dropped (plates are pure functions of their
/// key, so eviction never changes pixels). Reads take only the shared lock; recency is
/// an atomic stamp per entry.
struct TextCache {
    plates: HashMap<(u64, u32), TextEntry>,
    bytes: usize,
}

struct TextEntry {
    plate: Arc<TextPlate>,
    used: AtomicU64,
}

impl TextCache {
    /// Drop least recently used plates until `incoming` more bytes fit under the cap.
    fn make_room(&mut self, incoming: usize, cap: usize) {
        if self.bytes + incoming <= cap {
            return;
        }
        let mut by_age: Vec<((u64, u32), u64)> = self.plates.iter().map(|(k, e)| (*k, e.used.load(Ordering::Relaxed))).collect();
        by_age.sort_unstable_by_key(|&(_, t)| t);
        for (k, _) in by_age {
            if self.bytes + incoming <= cap {
                break;
            }
            if let Some(e) = self.plates.remove(&k) {
                self.bytes -= e.plate.image.data.len();
            }
        }
    }
}

const TEXT_CACHE_CAP: usize = 512 << 20;

/// Decoded image plates, bounded. Plates are pure functions of their resource, so a
/// plate dropped here is decoded again on its next use and pixels never change.
/// `Renderer::new` decodes every plate once (so a bad image fails before the first
/// frame) and keeps those that fit, earliest first; the rest load on demand and the
/// least recently used are dropped to stay under the cap. A cap is soft by one plate.
struct PlateCache {
    entries: RwLock<(HashMap<u32, PlateEntry>, usize)>,
    /// One lock per resource: concurrent misses on a plate decode it once.
    loading: Vec<Mutex<()>>,
    cap: usize,
    tick: AtomicU64,
}

struct PlateEntry {
    plate: Arc<Plate>,
    used: AtomicU64,
}

/// Plate cache cap in MiB; override with `REELFORGE_PLATE_CACHE_MB`.
const PLATE_CACHE_MB: usize = 1024;

impl PlateCache {
    fn new(resources: usize) -> Self {
        let mb = std::env::var("REELFORGE_PLATE_CACHE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(PLATE_CACHE_MB);
        PlateCache { entries: RwLock::new((HashMap::new(), 0)), loading: (0..resources).map(|_| Mutex::new(())).collect(), cap: mb << 20, tick: AtomicU64::new(0) }
    }

    fn get(&self, id: u32) -> Option<Arc<Plate>> {
        let now = self.tick.fetch_add(1, Ordering::Relaxed);
        let g = self.entries.read().ok()?;
        g.0.get(&id).map(|e| {
            e.used.store(now, Ordering::Relaxed);
            e.plate.clone()
        })
    }

    /// Insert `plate`, dropping least recently used plates to make room. With `evict`
    /// false, a plate that does not fit is not kept.
    fn put(&self, id: u32, plate: Arc<Plate>, evict: bool) {
        let bytes = plate.image.data.len();
        let now = self.tick.fetch_add(1, Ordering::Relaxed);
        let Ok(mut g) = self.entries.write() else { return };
        let (map, total) = &mut *g;
        if map.contains_key(&id) {
            return;
        }
        if *total + bytes > self.cap {
            if !evict {
                return;
            }
            let mut by_age: Vec<(u32, u64)> = map.iter().map(|(k, e)| (*k, e.used.load(Ordering::Relaxed))).collect();
            by_age.sort_unstable_by_key(|&(_, t)| t);
            for (k, _) in by_age {
                if *total + bytes <= self.cap {
                    break;
                }
                if let Some(e) = map.remove(&k) {
                    *total -= e.plate.image.data.len();
                }
            }
        }
        map.insert(id, PlateEntry { plate, used: AtomicU64::new(now) });
        *total += bytes;
    }
}

/// Loaded resources plus the draw-list executor. `Sync`: one per render, shared by
/// all workers; per-thread state lives in `Scratch`.
pub struct Renderer {
    timeline: Arc<Timeline>,
    plates: PlateCache,
    backend: Arc<dyn Backend>,
    text: RwLock<TextCache>,
    /// Recency clock of `text`.
    tick: AtomicU64,
    /// Identifies this renderer's per-thread `Scratch` (see `with_worker_scratch`).
    id: u64,
}

thread_local! {
    /// The scratch of the renderer this worker thread last rendered for.
    static WORKER_SCRATCH: std::cell::RefCell<Option<(u64, Scratch)>> = const { std::cell::RefCell::new(None) };
}
static NEXT_RENDERER: AtomicU64 = AtomicU64::new(0);

/// Per-worker buffers (offscreen group stack, the RGBA frame). Reused across
/// frames; never shared between threads.
pub struct Scratch {
    pool: Vec<RgbaPremul>,
    rgba: RgbaPremul,
}

struct Level {
    buf: RgbaPremul,
    group: Option<Group>,
    /// A finished matte group waiting for the next group at this level.
    matte: Option<(RgbaPremul, MatteMode)>,
}

impl Renderer {
    /// Decode every image, load fonts and LUTs. Decoding runs on the current rayon
    /// pool, at most `decode_parallelism` at a time (bounds peak memory).
    pub fn new(timeline: Arc<Timeline>, decode_parallelism: usize) -> Result<Renderer> {
        Self::with_backend(timeline, decode_parallelism, Arc::new(RasterBackend))
    }

    /// `new` with another pixel backend.
    pub fn with_backend(timeline: Arc<Timeline>, decode_parallelism: usize, backend: Arc<dyn Backend>) -> Result<Renderer> {
        // Each asset is decoded once, then every plate cut from it; the source is
        // dropped before the next batch.
        let mut by_asset: BTreeMap<&str, Vec<(usize, &PlateRequest)>> = BTreeMap::new();
        let mut frames = 0usize;
        for (i, r) in timeline.resources().iter().enumerate() {
            match r {
                ResourceReq::Image { asset, plate } => by_asset.entry(asset).or_default().push((i, plate)),
                // Sequence frames load when drawn; a missing one fails here, before frame 0.
                ResourceReq::Frame { path, .. } => {
                    if !path.is_file() {
                        return Err(Error::io(path.clone(), std::io::Error::new(std::io::ErrorKind::NotFound, "image-sequence frame not found")));
                    }
                    frames += 1;
                }
                other => return Err(Error::Unsupported(format!("resource {other:?} is not implemented in v0.1"))),
            }
        }
        let mut jobs: Vec<(&str, Vec<(usize, &PlateRequest)>)> = by_asset.into_iter().collect();
        // Earliest use first: those are the plates kept when not all fit the cache.
        jobs.sort_by_key(|(_, reqs)| reqs.iter().map(|r| r.0).min());
        let plates = PlateCache::new(timeline.resources().len());
        let mut prepared = 0usize;
        for batch in jobs.chunks(decode_parallelism.max(1)) {
            let done: Vec<Vec<(usize, Plate)>> = batch
                .par_iter()
                .map(|(asset, reqs)| {
                    let path = timeline.asset_path(asset).ok_or_else(|| Error::Internal(format!("asset {asset:?} vanished")))?;
                    let src = backend.decode_image(&path, &DecodeOptions::default())?;
                    reqs.iter().map(|&(i, req)| Ok((i, backend.prepare_plate(&src, req)?))).collect::<Result<Vec<_>>>()
                })
                .collect::<Result<_>>()?;
            for (i, p) in done.into_iter().flatten() {
                plates.put(i as u32, Arc::new(p), false);
                prepared += 1;
            }
        }
        if prepared + frames != timeline.resources().len() {
            return Err(Error::Internal("plate not prepared".into()));
        }
        if !timeline.spec().fonts.is_empty() {
            timeline.fonts()?;
        }
        Ok(Renderer { timeline, plates, backend, text: RwLock::new(TextCache { plates: HashMap::new(), bytes: 0 }), tick: AtomicU64::new(0), id: NEXT_RENDERER.fetch_add(1, Ordering::Relaxed) })
    }

    /// The timeline being rendered.
    pub fn timeline(&self) -> &Timeline {
        &self.timeline
    }

    /// A plate, decoded now if the cache dropped it. Ids come from this renderer's timeline.
    pub fn plate(&self, id: ResourceId) -> Result<Arc<Plate>> {
        let i = id.0 as usize;
        if let Some(p) = self.plates.get(id.0) {
            return Ok(p);
        }
        let lock = self.plates.loading.get(i).ok_or_else(|| Error::Internal(format!("no plate {}", id.0)))?;
        let _one_at_a_time = lock.lock().map_err(|_| Error::Internal("plate lock poisoned".into()))?;
        if let Some(p) = self.plates.get(id.0) {
            return Ok(p);
        }
        let (path, plate) = match &self.timeline.resources()[i] {
            ResourceReq::Image { asset, plate } => {
                (self.timeline.asset_path(asset).ok_or_else(|| Error::Internal(format!("asset {asset:?} vanished")))?, plate)
            }
            ResourceReq::Frame { path, plate } => (path.clone(), plate),
            _ => return Err(Error::Internal(format!("resource {i} is not an image"))),
        };
        let src = self.backend.decode_image(&path, &DecodeOptions::default())?;
        let p = Arc::new(self.backend.prepare_plate(&src, plate)?);
        self.plates.put(id.0, p.clone(), true);
        Ok(p)
    }

    /// Run `f` with this thread's scratch for this renderer: created on first use, kept
    /// for the thread's lifetime. No lock, one scratch per worker (rayon's `map_init`
    /// would build one per split, each a full frame).
    fn with_worker_scratch<T>(&self, f: impl FnOnce(&mut Scratch) -> T) -> T {
        let mut sc = match WORKER_SCRATCH.with(|c| c.borrow_mut().take()) {
            Some((id, sc)) if id == self.id => sc,
            _ => self.scratch(),
        };
        let r = f(&mut sc);
        WORKER_SCRATCH.with(|c| *c.borrow_mut() = Some((self.id, sc)));
        r
    }

    /// Fresh per-worker buffers.
    pub fn scratch(&self) -> Scratch {
        let (w, h) = self.timeline.size();
        Scratch { pool: Vec::new(), rgba: RgbaPremul::new(w, h) }
    }

    /// Composite frame `i` (opaque, over the canvas background) into `out`.
    pub fn render_rgba(&self, frame: u64, scratch: &mut Scratch, out: &mut RgbaPremul) -> Result<()> {
        self.render_rgba_with(frame, scratch, out, false)
    }

    /// [`Self::render_rgba`]; with `keep_alpha` a canvas background that is not opaque
    /// stays transparent in `out` (premultiplied) instead of being flattened onto black.
    pub fn render_rgba_with(&self, frame: u64, scratch: &mut Scratch, out: &mut RgbaPremul, keep_alpha: bool) -> Result<()> {
        let (w, h) = self.timeline.size();
        if out.w != w || out.h != h {
            *out = RgbaPremul::new(w, h);
        }
        let list = self.timeline.draw_list(frame)?;
        let base = std::mem::replace(out, RgbaPremul::new(0, 0));
        let mut stack = vec![Level { buf: base, group: None, matte: None }];
        let result = self.execute(&list.ops, scratch, &mut stack);
        // Hand the base buffer back even on error.
        while stack.len() > 1 {
            if let Some(l) = stack.pop() {
                scratch.pool.push(l.buf);
            }
        }
        if let Some(l) = stack.pop() {
            *out = l.buf;
        }
        result?;
        if !keep_alpha && self.timeline.spec().canvas.background[3] < 1.0 {
            pixels::flatten_black(out);
        }
        Ok(())
    }

    /// `render_rgba` then `to_i420` with the output colour tags.
    pub fn render_frame(&self, frame: u64, scratch: &mut Scratch, out: &mut Frame) -> Result<()> {
        let mut rgba = std::mem::replace(&mut scratch.rgba, RgbaPremul::new(0, 0));
        let r = self.render_rgba(frame, scratch, &mut rgba);
        if r.is_ok() {
            let (w, h) = self.timeline.size();
            if out.image.w != w || out.image.h != h {
                out.image = PlaneI420::new(w, h);
            }
            out.color = self.timeline.spec().output.video.color;
            out.index = frame;
            self.backend.to_i420(&rgba, &mut out.image, &out.color);
        }
        scratch.rgba = rgba;
        r
    }

    /// Render `frames` on `threads` workers (a private rayon pool) in batches of
    /// `2 * threads` consecutive frames, and hand them to `sink` in index order on the
    /// calling thread. At most `2 * threads` finished frames wait in the bounded
    /// channel (back-pressure); frame buffers are recycled. Stops at the first error
    /// from either side.
    pub fn render_ordered(&self, frames: Range<u64>, threads: usize, mut sink: impl FnMut(&Frame) -> Result<()>) -> Result<()> {
        let threads = threads.max(1);
        let batch = 2 * threads;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .map_err(|e| Error::Internal(format!("thread pool: {e}")))?;
        let (w, h) = self.timeline.size();
        let color = self.timeline.spec().output.video.color;
        let (tx, rx) = sync_channel::<Result<Frame>>(batch);
        let (recycle_tx, recycle_rx) = channel::<Frame>();
        std::thread::scope(|s| {
            s.spawn(move || {
                let mut next = frames.start;
                while next < frames.end {
                    let end = frames.end.min(next + batch as u64);
                    let mut bufs: Vec<Frame> = (next..end)
                        .map(|i| {
                            let mut f = recycle_rx.try_recv().unwrap_or_else(|_| Frame { index: i, image: PlaneI420::new(w, h), color });
                            f.index = i;
                            f
                        })
                        .collect();
                    let results: Vec<Result<()>> = pool.install(|| {
                        bufs.par_iter_mut()
                            .map(|f| {
                                self.with_worker_scratch(|sc| self.render_frame(f.index, sc, f))
                            })
                            .collect()
                    });
                    for (f, r) in bufs.into_iter().zip(results) {
                        let failed = r.is_err();
                        if tx.send(r.map(|_| f)).is_err() || failed {
                            return;
                        }
                    }
                    next = end;
                }
            });
            for item in rx {
                let frame = item?;
                sink(&frame)?;
                let _ = recycle_tx.send(frame);
            }
            Ok(())
        })
    }

    fn execute(&self, ops: &[DrawOp], scratch: &mut Scratch, stack: &mut Vec<Level>) -> Result<()> {
        let (w, h) = self.timeline.size();
        for op in ops {
            match op {
                DrawOp::Clear(c) => pixels::fill(&mut top(stack)?.buf, pixels::premul(*c)),
                DrawOp::Image { plate, plate_to_device, opacity, blend, sampling } => {
                    let p = self.plate(*plate)?;
                    let m = p.to_content.then(plate_to_device);
                    self.backend.draw_image(&mut top(stack)?.buf, &p.image, &m, *opacity, *blend, *sampling, None);
                }
                DrawOp::Text { state, content_to_device, opacity, blend } => {
                    self.draw_text(state, content_to_device, *opacity, *blend, &mut top(stack)?.buf)?;
                }
                DrawOp::Fill { shape, paint, content_to_device, opacity, blend } => {
                    self.backend.fill(&mut top(stack)?.buf, shape, paint, content_to_device, *opacity, *blend);
                }
                DrawOp::BeginGroup(g) => {
                    let mut buf = scratch.pool.pop().filter(|b| b.w == w && b.h == h).unwrap_or_else(|| RgbaPremul::new(w, h));
                    if g.adjustment {
                        buf.data.copy_from_slice(&top(stack)?.buf.data);
                    } else {
                        buf.data.fill(0);
                    }
                    stack.push(Level { buf, group: Some(g.clone()), matte: None });
                }
                DrawOp::EndGroup => {
                    if stack.len() < 2 {
                        return Err(Error::Internal("EndGroup without BeginGroup".into()));
                    }
                    let Some(Level { mut buf, group: Some(g), matte }) = stack.pop() else {
                        return Err(Error::Internal("EndGroup without BeginGroup".into()));
                    };
                    if let Some((m, _)) = matte {
                        scratch.pool.push(m);
                    }
                    self.finish_group(&g, &mut buf)?;
                    let parent = top(stack)?;
                    if let Some(mode) = g.is_matte {
                        if let Some((old, _)) = parent.matte.replace((buf, mode)) {
                            scratch.pool.push(old);
                        }
                        continue;
                    }
                    if let Some((m, mode)) = parent.matte.take() {
                        pixels::apply_matte(&mut buf, &m, mode);
                        scratch.pool.push(m);
                    }
                    match &g.transition {
                        Some((tr, p, dir)) => {
                            pixels::scale(&mut buf, g.opacity);
                            tr.apply(*p, *dir, &buf, &mut parent.buf)?;
                        }
                        None => self.backend.composite(&mut parent.buf, &buf, 0, 0, g.opacity, if g.adjustment { BlendMode::Normal } else { g.blend }),
                    }
                    scratch.pool.push(buf);
                }
            }
        }
        if stack.len() != 1 {
            return Err(Error::Internal("unbalanced groups in draw list".into()));
        }
        Ok(())
    }

    /// Effects, then masks, on a finished group buffer.
    fn finish_group(&self, g: &Group, buf: &mut RgbaPremul) -> Result<()> {
        for e in &g.effects {
            e.apply(g.t, buf, g.device_scale)?;
        }
        if g.masks.is_empty() {
            return Ok(());
        }
        let (w, h) = (buf.w, buf.h);
        let mut acc: Option<Plane> = None;
        for (shape, feather, invert, mode) in &g.masks {
            let mut m = self.backend.coverage(w, h, shape, &g.mask_to_device, *feather);
            if *invert {
                m.data.iter_mut().for_each(|v| *v = 255 - *v);
            }
            let a = acc.get_or_insert_with(|| Plane::new(w, h, if *mode == MaskMode::Add { 0 } else { 255 }));
            for (d, s) in a.data.iter_mut().zip(&m.data) {
                let (dv, sv) = (*d as u32, *s as u32);
                *d = match mode {
                    MaskMode::Add => (dv + sv - (dv * sv + 127) / 255).min(255),
                    MaskMode::Subtract => (dv * (255 - sv) + 127) / 255,
                    MaskMode::Intersect => (dv * sv + 127) / 255,
                } as u8;
            }
        }
        if let Some(a) = acc {
            self.backend.apply_mask(buf, &a);
        }
        Ok(())
    }

    fn draw_text(&self, state: &Arc<TextState>, to_dev: &Affine, opacity: f32, blend: BlendMode, dst: &mut RgbaPremul) -> Result<()> {
        // Rasterise at the device scale, quantised to 1/64 so slow zooms reuse plates.
        let scale = ((device_scale(to_dev) * 64.0).round() / 64.0).max(1.0 / 64.0);
        let key = (state.key(), scale.to_bits());
        let now = self.tick.fetch_add(1, Ordering::Relaxed);
        let cached = self.text.read().map_err(|_| Error::Internal("text cache poisoned".into()))?.plates.get(&key).map(|e| {
            e.used.store(now, Ordering::Relaxed);
            e.plate.clone()
        });
        let plate = match cached {
            Some(p) => p,
            None => {
                let p = Arc::new(self.backend.render_text(&self.timeline, state, scale)?);
                let mut c = self.text.write().map_err(|_| Error::Internal("text cache poisoned".into()))?;
                let bytes = p.image.data.len();
                // Another worker may have rendered the same plate meanwhile; keep one.
                if !c.plates.contains_key(&key) {
                    c.make_room(bytes, TEXT_CACHE_CAP);
                    c.plates.insert(key, TextEntry { plate: p.clone(), used: AtomicU64::new(now) });
                    c.bytes += bytes;
                }
                p
            }
        };
        let lb = plate.layout_box;
        let inv = 1.0 / scale as f64;
        let m = Affine::scale(inv, inv)
            .then(&Affine::translate((plate.origin.0 - lb.x) as f64, (plate.origin.1 - lb.y) as f64))
            .then(to_dev);
        let [a, b, c, d, e, f] = m.0;
        let integral = |v: f64| (v - v.round()).abs() < 1e-3;
        if (a - 1.0).abs() < 1e-6 && (d - 1.0).abs() < 1e-6 && b.abs() < 1e-9 && c.abs() < 1e-9 && integral(e) && integral(f) {
            self.backend.composite(dst, &plate.image, e.round() as i32, f.round() as i32, opacity, blend);
        } else {
            self.backend.draw_image(dst, &plate.image, &m, opacity, blend, Sampling::Bilinear, None);
        }
        Ok(())
    }
}

fn top(stack: &mut [Level]) -> Result<&mut Level> {
    stack.last_mut().ok_or_else(|| Error::Internal("empty group stack".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(bytes: usize, used: u64) -> TextEntry {
        let rect = reelforge_raster::RectF { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
        let plate = TextPlate { image: RgbaPremul::new(bytes as u32 / 4, 1), origin: (0.0, 0.0), layout_box: rect, ink_box: rect, size_px: 1.0, lines: 1 };
        TextEntry { plate: Arc::new(plate), used: AtomicU64::new(used) }
    }

    #[test]
    fn text_cache_drops_least_recently_used_first() {
        let mut c = TextCache { plates: HashMap::new(), bytes: 0 };
        let n = entry(400, 0).plate.image.data.len();
        for (k, used) in [(1u64, 5u64), (2, 1), (3, 9), (4, 3)] {
            c.plates.insert((k, 0), entry(400, used));
            c.bytes += n;
        }
        // Four held, one incoming, room for three: the two oldest (keys 2 and 4) go, not everything.
        c.make_room(n, 3 * n);
        let mut keys: Vec<u64> = c.plates.keys().map(|k| k.0).collect();
        keys.sort();
        assert_eq!(keys, [1, 3]);
        assert_eq!(c.bytes, 2 * n);
        c.make_room(n, 3 * n);
        assert_eq!(c.plates.len(), 2, "fits: nothing dropped");
    }

    #[test]
    fn plate_cache_is_bounded_and_keeps_the_recent() {
        let plate = || Arc::new(Plate { image: RgbaPremul::new(100, 1), to_content: Affine::scale(1.0, 1.0) });
        let n = plate().image.data.len();
        let mut c = PlateCache::new(8);
        c.cap = 3 * n;
        // Startup fill: keeps what fits, drops the rest without evicting.
        for id in 0..5 {
            c.put(id, plate(), false);
        }
        assert!((0..5).all(|id| c.get(id).is_some() == (id < 3)));
        // On demand: id 0 is touched, so 1 is the oldest and goes.
        c.get(0);
        c.put(5, plate(), true);
        assert!(c.get(1).is_none() && c.get(0).is_some() && c.get(2).is_some() && c.get(5).is_some());
        assert_eq!(c.entries.read().unwrap().1, 3 * n);
    }
}
