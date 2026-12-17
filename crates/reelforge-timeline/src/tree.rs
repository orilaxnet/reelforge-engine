//! `Timeline`: the composition tree compiled once, then flattened per frame into a
//! draw list.

use crate::{DrawList, DrawOp, Effect, EmitCtx, Group, LayerSource, Registry, ResourceCtx, ResourceId, ResourceReq, Transition, TransitionDir};
use reelforge_raster::{Affine, PaintSample, RectF, ShapeSample};
use reelforge_spec::{Anim, BlendMode, Color, Composition, Ease, Error, Mask, MatteMode, Rational, Result, Spec, Transform};
use reelforge_text::{FontDb, TextState};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// A validated spec, ready to answer per-frame questions. Immutable and `Sync`.
pub struct Timeline {
    spec: Spec,
    base_dir: PathBuf,
    size: (u32, u32),
    fps: Rational,
    frame_count: u64,
    /// 0 is the root; the rest follow `Spec::compositions` in key order.
    comps: Vec<CompNode>,
    comp_index: BTreeMap<String, usize>,
    resources: Vec<ResourceReq>,
    fonts: OnceLock<std::result::Result<Arc<FontDb>, String>>,
    measured: Mutex<HashMap<u64, (f32, f32)>>,
}

struct CompNode {
    size: (f32, f32),
    background: Option<Anim<Color>>,
    layers: Vec<LayerNode>,
}

struct LayerNode {
    src: Box<dyn LayerSource>,
    start: f64,
    speed: f64,
    in_point: f64,
    out_point: f64,
    /// Loop period in layer-local seconds.
    loop_period: Option<f64>,
    visible: bool,
    parent: Option<usize>,
    transform: Transform,
    opacity: Anim<f32>,
    blend: BlendMode,
    effects: Vec<Arc<dyn Effect>>,
    masks: Vec<Mask>,
    matte: Option<(usize, MatteMode)>,
    is_matte_source: bool,
    transition_in: Option<TransitionNode>,
    transition_out: Option<TransitionNode>,
    resources: Vec<ResourceId>,
}

struct TransitionNode {
    imp: Arc<dyn Transition>,
    duration: f64,
    ease: Ease,
}

impl LayerNode {
    fn active(&self, comp_t: f64) -> bool {
        self.visible && comp_t >= self.in_point && comp_t < self.out_point
    }
    fn local_time(&self, comp_t: f64) -> f64 {
        let t = (comp_t - self.start) * self.speed;
        match self.loop_period {
            Some(p) => t.rem_euclid(p),
            None => t,
        }
    }
    /// The running transition at `comp_t`: (implementation, eased progress, direction).
    fn transition(&self, comp_t: f64) -> Option<(Arc<dyn Transition>, f32, TransitionDir)> {
        if let Some(tr) = &self.transition_in {
            let p = (comp_t - self.in_point) / tr.duration;
            if p < 1.0 {
                return Some((tr.imp.clone(), tr.ease.apply(p as f32), TransitionDir::In));
            }
        }
        if let Some(tr) = &self.transition_out {
            let p = (comp_t - (self.out_point - tr.duration)) / tr.duration;
            if p >= 0.0 {
                return Some((tr.imp.clone(), tr.ease.apply(p as f32), TransitionDir::Out));
            }
        }
        None
    }
}

/// Largest singular value of the linear part: how many device pixels one content
/// pixel spans at most.
pub(crate) fn device_scale(m: &Affine) -> f32 {
    let [a, b, c, d, _, _] = m.0;
    let s = a * a + b * b + c * c + d * d;
    let det = a * d - b * c;
    (((s + (s * s - 4.0 * det * det).max(0.0).sqrt()) / 2.0).sqrt()) as f32
}

fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

impl Timeline {
    /// Parse every layer, effect and transition with the registry, resolve ids,
    /// check composition references, measure device scales and list resources.
    pub fn build(spec: Spec, base_dir: &Path, registry: &Registry) -> Result<Timeline> {
        spec.validate()?;
        let fps = spec.canvas.fps;
        let mut comp_index = BTreeMap::new();
        for (i, id) in spec.compositions.keys().enumerate() {
            comp_index.insert(id.clone(), i + 1);
        }
        let mut tl = Timeline {
            size: (spec.canvas.w, spec.canvas.h),
            fps,
            frame_count: spec.frame_count(),
            comps: Vec::new(),
            comp_index,
            resources: Vec::new(),
            fonts: OnceLock::new(),
            measured: Mutex::new(HashMap::new()),
            base_dir: base_dir.to_path_buf(),
            spec,
        };
        let canvas = (tl.size.0 as f32, tl.size.1 as f32);
        let mut comps = vec![tl.compile_comp(&tl.spec.root, "/root", canvas, registry)?];
        for (id, c) in &tl.spec.compositions {
            comps.push(tl.compile_comp(c, &format!("/compositions/{}", escape(id)), canvas, registry)?);
        }
        tl.comps = comps;
        tl.check_nesting()?;

        // Pass 1: provisional resources (one id per request, scale 1) to measure the
        // device scale of every image over every frame.
        let mut provisional = Vec::new();
        let mut owner = Vec::new();
        for ci in 0..tl.comps.len() {
            for li in 0..tl.comps[ci].layers.len() {
                let reqs = tl.layer_resources(ci, li, 1.0);
                let ids = (0..reqs.len()).map(|k| ResourceId((provisional.len() + k) as u32)).collect();
                for r in reqs {
                    provisional.push(r);
                    owner.push((ci, li));
                }
                tl.comps[ci].layers[li].resources = ids;
            }
        }
        for (k, r) in provisional.iter().enumerate() {
            let (ci, li) = owner[k];
            // A sequence frame is a resolved file path, checked by `Renderer::new`.
            if !matches!(r, ResourceReq::Frame { .. }) && !tl.spec.assets.contains_key(r.asset()) {
                return Err(Error::spec(tl.layer_path(ci, li), format!("unknown asset {:?}", r.asset())));
            }
        }
        let mut scale = vec![0f32; provisional.len()];
        if !provisional.is_empty() {
            for f in 0..tl.frame_count {
                let mut ops = Vec::new();
                tl.emit_root(tl.time(f), &mut ops, true)?;
                for op in &ops {
                    if let DrawOp::Image { plate, plate_to_device, .. } = op {
                        let s = &mut scale[plate.0 as usize];
                        *s = s.max(device_scale(plate_to_device));
                    }
                }
            }
        }
        // Pass 2: final requests with the measured scales, deduplicated.
        let mut per_layer: BTreeMap<(usize, usize), f32> = BTreeMap::new();
        for (k, &(ci, li)) in owner.iter().enumerate() {
            let e = per_layer.entry((ci, li)).or_insert(0.0);
            *e = e.max(scale[k]);
        }
        let mut resources: Vec<ResourceReq> = Vec::new();
        for ((ci, li), s) in per_layer {
            let s = if s > 0.0 { s } else { 1.0 };
            let mut ids = Vec::new();
            for r in tl.layer_resources(ci, li, s) {
                let id = match resources.iter().position(|x| *x == r) {
                    Some(i) => i,
                    None => {
                        resources.push(r);
                        resources.len() - 1
                    }
                };
                ids.push(ResourceId(id as u32));
            }
            tl.comps[ci].layers[li].resources = ids;
        }
        tl.resources = resources;
        Ok(tl)
    }

    fn layer_path(&self, ci: usize, li: usize) -> String {
        let base = if ci == 0 {
            "/root".to_string()
        } else {
            let id = self.comp_index.iter().find(|(_, i)| **i == ci).map(|(k, _)| k.as_str()).unwrap_or("?");
            format!("/compositions/{}", escape(id))
        };
        format!("{base}/layers/{li}")
    }

    fn layer_resources(&self, ci: usize, li: usize, max_device_scale: f32) -> Vec<ResourceReq> {
        let ctx = ResourceCtx {
            spec: &self.spec,
            base_dir: &self.base_dir,
            comp_size: self.comps[ci].size,
            max_device_scale,
        };
        self.comps[ci].layers[li].src.resources(&ctx)
    }

    fn compile_comp(&self, c: &Composition, path: &str, canvas: (f32, f32), registry: &Registry) -> Result<CompNode> {
        let size = c.size.map(|[w, h]| (w as f32, h as f32)).unwrap_or(canvas);
        let ids: BTreeMap<&str, usize> =
            c.layers.iter().enumerate().filter_map(|(i, l)| l.id.as_deref().map(|id| (id, i))).collect();
        let mut layers = Vec::with_capacity(c.layers.len());
        for (i, l) in c.layers.iter().enumerate() {
            let lp = format!("{path}/layers/{i}");
            let kind = registry.layers.get(&l.kind).ok_or_else(|| {
                Error::Unsupported(format!(
                    "{lp}/type: layer type {:?} is not registered ({})",
                    l.kind,
                    registry.layers.keys().cloned().collect::<Vec<_>>().join(", ")
                ))
            })?;
            let src = kind.parse(&l.params, &lp)?;
            let rctx = ResourceCtx { spec: &self.spec, base_dir: &self.base_dir, comp_size: size, max_device_scale: 1.0 };
            let intrinsic = src.intrinsic_duration_in(&rctx).filter(|d| d.is_finite() && *d > 0.0);
            let loop_period = if l.looping { intrinsic } else { None };
            let in_point = l.in_point.unwrap_or(l.start);
            let out_point = l.out_point.unwrap_or(match (intrinsic, l.looping) {
                (Some(d), false) => l.start + d / l.speed,
                _ => c.duration,
            });
            if out_point <= in_point {
                return Err(Error::spec(format!("{lp}/out_point"), format!("layer ends ({out_point}) before it starts ({in_point})")));
            }
            let mut effects = Vec::new();
            for (k, e) in l.effects.iter().enumerate() {
                if !e.enabled {
                    continue;
                }
                let ep = format!("{lp}/effects/{k}");
                let ek = registry.effects.get(&e.kind).ok_or_else(|| {
                    Error::Unsupported(format!("{ep}/type: effect {:?} is not registered", e.kind))
                })?;
                effects.push(ek.parse(&e.params, &ep)?);
            }
            let transition = |which: &str, t: &Option<reelforge_spec::TransitionSpec>| -> Result<Option<TransitionNode>> {
                let Some(t) = t else { return Ok(None) };
                let tp = format!("{lp}/{which}");
                let tk = registry.transitions.get(&t.kind).ok_or_else(|| {
                    Error::Unsupported(format!("{tp}/type: transition {:?} is not registered", t.kind))
                })?;
                Ok(Some(TransitionNode { imp: tk.parse(&t.params, &tp)?, duration: t.duration, ease: t.ease }))
            };
            let transition_in = transition("transition_in", &l.transition_in)?;
            let transition_out = transition("transition_out", &l.transition_out)?;
            layers.push(LayerNode {
                src,
                start: l.start,
                speed: l.speed,
                in_point,
                out_point,
                loop_period,
                visible: l.visible,
                parent: l.parent.as_deref().and_then(|p| ids.get(p).copied()),
                transform: l.transform.clone(),
                opacity: l.opacity.clone(),
                blend: l.blend,
                effects,
                masks: l.masks.clone(),
                matte: l.matte.as_ref().and_then(|m| ids.get(m.layer.as_str()).map(|&j| (j, m.mode))),
                is_matte_source: false,
                transition_in,
                transition_out,
                resources: Vec::new(),
            });
        }
        for i in 0..layers.len() {
            if let Some((j, _)) = layers[i].matte {
                layers[j].is_matte_source = true;
            }
        }
        Ok(CompNode { size, background: c.background.clone(), layers })
    }

    /// Every referenced composition exists; nesting is acyclic.
    fn check_nesting(&self) -> Result<()> {
        let refs = |ci: usize| -> Result<Vec<usize>> {
            let mut out = Vec::new();
            for (li, l) in self.comps[ci].layers.iter().enumerate() {
                for id in l.src.compositions() {
                    match self.comp_index.get(&id) {
                        Some(&j) => out.push(j),
                        None => {
                            return Err(Error::spec(self.layer_path(ci, li), format!("no composition {id:?} in compositions")));
                        }
                    }
                }
            }
            Ok(out)
        };
        // 0 = unvisited, 1 = on the stack, 2 = done.
        let mut state = vec![0u8; self.comps.len()];
        fn visit(ci: usize, state: &mut [u8], refs: &dyn Fn(usize) -> Result<Vec<usize>>, path: &mut Vec<usize>) -> Result<Option<Vec<usize>>> {
            state[ci] = 1;
            path.push(ci);
            for j in refs(ci)? {
                if state[j] == 1 {
                    path.push(j);
                    return Ok(Some(path.clone()));
                }
                if state[j] == 0
                    && let Some(cycle) = visit(j, state, refs, path)?
                {
                    return Ok(Some(cycle));
                }
            }
            path.pop();
            state[ci] = 2;
            Ok(None)
        }
        for ci in 0..self.comps.len() {
            if state[ci] == 0
                && let Some(cycle) = visit(ci, &mut state, &refs, &mut Vec::new())?
            {
                let names: Vec<&str> = cycle
                    .iter()
                    .map(|&i| if i == 0 { "root" } else { self.comp_index.iter().find(|(_, v)| **v == i).map(|(k, _)| k.as_str()).unwrap_or("?") })
                    .collect();
                let at = *cycle.last().unwrap_or(&0);
                let path = if at == 0 { "/root".to_string() } else { format!("/compositions/{}", escape(names[names.len() - 1])) };
                return Err(Error::spec(path, format!("compositions nest in a cycle: {}", names.join(" -> "))));
            }
        }
        Ok(())
    }

    /// The spec this timeline was built from.
    pub fn spec(&self) -> &Spec {
        &self.spec
    }
    /// Directory relative asset paths resolve against.
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }
    /// Canvas size in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }
    /// Output frame rate.
    pub fn fps(&self) -> Rational {
        self.fps
    }
    /// Number of output frames.
    pub fn frame_count(&self) -> u64 {
        self.frame_count
    }
    /// Root-composition time of frame `i`.
    pub fn time(&self, frame: u64) -> f64 {
        self.fps.frame_time(frame)
    }
    /// Every resource any frame needs, deduplicated; `ResourceId(i)` is index i.
    pub fn resources(&self) -> &[ResourceReq] {
        &self.resources
    }
    /// Path of an asset key (relative paths resolve against the spec's directory).
    pub fn asset_path(&self, key: &str) -> Option<PathBuf> {
        self.spec.assets.get(key).map(|p| self.base_dir.join(p))
    }

    /// The spec's fonts, loaded on first use and shared.
    pub fn fonts(&self) -> Result<&FontDb> {
        let r = self.fonts.get_or_init(|| {
            let resolve = |f: &str| -> PathBuf { self.asset_path(f).unwrap_or_else(|| self.base_dir.join(f)) };
            FontDb::load(&self.spec.fonts, &self.spec.font_fallback, &resolve).map(Arc::new).map_err(|e| e.to_string())
        });
        match r {
            Ok(db) => Ok(db),
            Err(msg) => Err(Error::Font { family: String::new(), msg: msg.clone() }),
        }
    }

    /// Layout-box size of a text state, measured once per distinct state.
    pub fn measure_text(&self, state: &TextState) -> Result<(f32, f32)> {
        let key = state.key();
        if let Some(&s) = self.measured.lock().map_err(|_| Error::Internal("measure cache poisoned".into()))?.get(&key) {
            return Ok(s);
        }
        let (rect, _) = reelforge_text::measure(self.fonts()?, state)?;
        let s = (rect.w, rect.h);
        self.measured.lock().map_err(|_| Error::Internal("measure cache poisoned".into()))?.insert(key, s);
        Ok(s)
    }

    /// Size of a composition of `Spec::compositions`.
    pub fn composition_size(&self, id: &str) -> Option<(f32, f32)> {
        self.comp_index.get(id).map(|&i| self.comps[i].size)
    }

    /// Append the drawing of composition `id` at its time `t`, mapped by `to_device`.
    /// Used by the `composition` layer kind.
    pub fn emit_composition(&self, id: &str, t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        let ci = *self.comp_index.get(id).ok_or_else(|| Error::Internal(format!("composition {id:?} vanished")))?;
        self.emit_comp(ci, t, to_device, ctx.scan, out)
    }

    /// What frame `i` draws. Depends only on the spec and `i` (deterministic).
    pub fn draw_list(&self, frame: u64) -> Result<DrawList> {
        if frame >= self.frame_count {
            return Err(Error::spec("", format!("frame {frame} is past the end ({} frames)", self.frame_count)));
        }
        let t = self.time(frame);
        let mut ops = Vec::with_capacity(16);
        self.emit_root(t, &mut ops, false)?;
        Ok(DrawList { frame, t, ops })
    }

    fn emit_root(&self, t: f64, out: &mut Vec<DrawOp>, scan: bool) -> Result<()> {
        if !scan {
            out.push(DrawOp::Clear(self.spec.canvas.background));
        }
        self.emit_comp(0, t, &Affine::IDENTITY, scan, out)
    }

    fn emit_comp(&self, ci: usize, t: f64, to_device: &Affine, scan: bool, out: &mut Vec<DrawOp>) -> Result<()> {
        let comp = &self.comps[ci];
        if let Some(bg) = &comp.background
            && !scan
        {
            out.push(DrawOp::Fill {
                shape: ShapeSample::Rect { rect: RectF { x: 0.0, y: 0.0, w: comp.size.0, h: comp.size.1 }, radius: 0.0 },
                paint: PaintSample::Solid(bg.sample(t)),
                content_to_device: *to_device,
                opacity: 1.0,
                blend: BlendMode::Normal,
            });
        }
        let mut mats: Vec<Option<(Affine, (f32, f32))>> = vec![None; comp.layers.len()];
        for (li, l) in comp.layers.iter().enumerate() {
            if l.is_matte_source || !l.active(t) {
                continue;
            }
            if scan && l.resources.is_empty() && l.src.compositions().is_empty() {
                continue;
            }
            if let Some((mi, mode)) = l.matte {
                out.push(DrawOp::BeginGroup(self.plain_group(Some(mode))));
                if comp.layers[mi].active(t) {
                    self.emit_layer(ci, mi, t, to_device, scan, &mut mats, false, out)?;
                }
                out.push(DrawOp::EndGroup);
            }
            self.emit_layer(ci, li, t, to_device, scan, &mut mats, l.matte.is_some(), out)?;
        }
        Ok(())
    }

    fn plain_group(&self, is_matte: Option<MatteMode>) -> Group {
        Group {
            bounds: None,
            opacity: 1.0,
            blend: BlendMode::Normal,
            t: 0.0,
            device_scale: 1.0,
            effects: Vec::new(),
            masks: Vec::new(),
            mask_to_device: Affine::IDENTITY,
            is_matte,
            transition: None,
            adjustment: false,
        }
    }

    /// Layer content -> composition pixels at composition time `t`, with parents,
    /// plus the layer's content size. Memoised per frame in `mats`.
    fn layer_matrix(&self, ci: usize, li: usize, t: f64, mats: &mut [Option<(Affine, (f32, f32))>], scan: bool) -> Result<(Affine, (f32, f32))> {
        if let Some(m) = mats[li] {
            return Ok(m);
        }
        let comp = &self.comps[ci];
        let l = &comp.layers[li];
        let lt = l.local_time(t);
        let ctx = EmitCtx { timeline: self, comp_size: comp.size, resources: &l.resources, scan };
        let size = l.src.content_size(lt, &ctx);
        let (parent_m, parent_size) = match l.parent {
            Some(p) => {
                let (m, s) = self.layer_matrix(ci, p, t, mats, scan)?;
                (Some(m), s)
            }
            None => (None, comp.size),
        };
        let tr = &l.transform;
        let [ax, ay] = tr.anchor.sample(lt);
        let [px, py] = tr.position.as_ref().map(|p| p.sample(lt)).unwrap_or([parent_size.0 / 2.0, parent_size.1 / 2.0]);
        let [sx, sy] = tr.scale.sample(lt);
        let rot = tr.rotation.sample(lt) as f64;
        let skew = tr.skew.sample(lt) as f64;
        let mut m = Affine::translate(-(ax * size.0) as f64, -(ay * size.1) as f64).then(&Affine::scale(sx as f64, sy as f64));
        if skew != 0.0 {
            let axis = tr.skew_axis.sample(lt) as f64;
            let shear = Affine([1.0, 0.0, skew.to_radians().tan(), 1.0, 0.0, 0.0]);
            m = m.then(&Affine::rotate(-axis)).then(&shear).then(&Affine::rotate(axis));
        }
        if rot != 0.0 {
            m = m.then(&Affine::rotate(rot));
        }
        m = m.then(&Affine::translate(px as f64, py as f64));
        if let Some(pm) = parent_m {
            m = m.then(&pm);
        }
        mats[li] = Some((m, size));
        Ok((m, size))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_layer(
        &self,
        ci: usize,
        li: usize,
        t: f64,
        to_device: &Affine,
        scan: bool,
        mats: &mut [Option<(Affine, (f32, f32))>],
        force_group: bool,
        out: &mut Vec<DrawOp>,
    ) -> Result<()> {
        let comp = &self.comps[ci];
        let l = &comp.layers[li];
        let lt = l.local_time(t);
        let (to_comp, _) = self.layer_matrix(ci, li, t, mats, scan)?;
        let to_dev = to_comp.then(to_device);
        let opacity = l.opacity.sample(lt).clamp(0.0, 1.0);
        let transition = l.transition(t);
        if opacity <= 0.0 && transition.is_none() && !force_group {
            return Ok(());
        }
        let ctx = EmitCtx { timeline: self, comp_size: comp.size, resources: &l.resources, scan };
        let adjustment = l.src.is_adjustment();
        let mut ops = Vec::new();
        if !adjustment {
            l.src.emit(lt, &to_dev, &ctx, &mut ops)?;
        }
        if scan {
            out.append(&mut ops);
            return Ok(());
        }
        let grouped = force_group || adjustment || transition.is_some() || !l.effects.is_empty() || !l.masks.is_empty();
        if !grouped {
            if opacity >= 1.0 && l.blend == BlendMode::Normal {
                out.append(&mut ops);
                return Ok(());
            }
            if let [op] = ops.as_mut_slice()
                && let Some((op_opacity, op_blend)) = primitive_paint(op)
                && *op_blend == BlendMode::Normal
            {
                *op_opacity *= opacity;
                *op_blend = l.blend;
                out.append(&mut ops);
                return Ok(());
            }
        }
        let scale = device_scale(&to_dev);
        let masks = l
            .masks
            .iter()
            .map(|m| (shape_sample(&m.shape, lt), m.feather.sample(lt).max(0.0) * scale, m.invert, m.mode))
            .collect();
        out.push(DrawOp::BeginGroup(Group {
            bounds: None,
            opacity,
            blend: l.blend,
            t: lt,
            device_scale: scale,
            effects: l.effects.clone(),
            masks,
            mask_to_device: to_dev,
            is_matte: None,
            transition,
            adjustment,
        }));
        out.append(&mut ops);
        out.push(DrawOp::EndGroup);
        Ok(())
    }

    /// Frames at which nothing on screen continues from the previous frame (hard
    /// cuts), ascending, excluding 0: free keyframe points for segment encoding.
    ///
    /// A cut is a frame where the set of visible root layers changes and no root layer
    /// is visible on both sides, ignoring layers that span the whole output (a static
    /// background does not prevent a cut).
    pub fn cut_points(&self) -> Vec<u64> {
        let root = &self.comps[0];
        let total = self.spec.duration();
        let relevant: Vec<&LayerNode> = root
            .layers
            .iter()
            .filter(|l| !l.is_matte_source && l.visible && !(l.in_point <= 0.0 && l.out_point >= total))
            .collect();
        let mut cuts = Vec::new();
        let mut prev: Vec<bool> = relevant.iter().map(|l| l.active(self.time(0))).collect();
        for f in 1..self.frame_count {
            let now: Vec<bool> = relevant.iter().map(|l| l.active(self.time(f))).collect();
            let continues = prev.iter().zip(&now).any(|(a, b)| *a && *b);
            if !continues && now != prev {
                cuts.push(f);
            }
            prev = now;
        }
        cuts
    }

    /// Split `0..frame_count` into segments for parallel encoding: at cut points,
    /// further split so no segment exceeds `max_len` frames. Inside a scene, splits fall
    /// on multiples of the keyframe interval from the scene start, so the GOP layout
    /// matches a single-pass encode. `max_len = 0` means unbounded.
    pub fn segments(&self, max_len: u64) -> Vec<Range<u64>> {
        let mut bounds = vec![0];
        bounds.extend(self.cut_points());
        bounds.push(self.frame_count);
        let keyint = ((self.spec.output.video.keyframe_interval * self.fps.as_f64()).round() as u64).max(1);
        let chunk = match max_len {
            0 => u64::MAX,
            m if m >= keyint => m / keyint * keyint,
            m => m,
        };
        let mut out = Vec::new();
        for w in bounds.windows(2) {
            let (mut a, b) = (w[0], w[1]);
            while a < b {
                let e = b.min(a.saturating_add(chunk));
                out.push(a..e);
                a = e;
            }
        }
        out
    }
}

fn primitive_paint(op: &mut DrawOp) -> Option<(&mut f32, &mut BlendMode)> {
    match op {
        DrawOp::Image { opacity, blend, .. } | DrawOp::Text { opacity, blend, .. } | DrawOp::Fill { opacity, blend, .. } => {
            Some((opacity, blend))
        }
        _ => None,
    }
}

/// A spec shape sampled at `t`.
pub fn shape_sample(shape: &reelforge_spec::Shape, t: f64) -> ShapeSample {
    use reelforge_spec::Shape;
    let rect = |r: &Anim<[f32; 4]>| {
        let [x, y, w, h] = r.sample(t);
        RectF { x, y, w, h }
    };
    match shape {
        Shape::Rect { rect: r, radius } => ShapeSample::Rect { rect: rect(r), radius: radius.sample(t).max(0.0) },
        Shape::Ellipse { rect: r } => ShapeSample::Ellipse { rect: rect(r) },
        Shape::Path { d } => ShapeSample::Path(d.clone()),
    }
}
