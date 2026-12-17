# reelforge — cross-crate contract (v0.1)

The signatures below are in the crates as compiling stubs (`todo!("<owner>: ...")`).
They are stable: changing a public signature needs the workspace owner's agreement and a
note here in the same commit. Adding is free (new functions, new enum variants on
`#[non_exhaustive]` types, new registered names). DESIGN.md says *what*; this file says
*where and in which shape*.

## Crates and owners

| crate | owns | depends on |
|---|---|---|
| `reelforge-spec` | spec types (serde + JSON schema), `Error`/`Result`, `Anim` sampling, eases | — |
| `reelforge-raster` | pixel buffers, `Affine`, decode, plates, draw/blend/fill/mask, effects' pixel kernels, RGB→I420 | spec |
| `reelforge-text` | `FontDb`, `TextState`, shaping/bidi/line breaking/layout, `TextPlate` | spec, raster |
| `reelforge-timeline` | registries and traits (`LayerKind`, `Effect`, `Transition`), `Timeline` (spec → `DrawList`), `Renderer` (executes draw lists) | spec, raster, text |
| `reelforge-encode` | `Encoder` trait, `EncoderRegistry`, backends openh264 / rav1e / ffmpeg / null, `AudioEncoder` | spec, raster |
| `reelforge-mux` | `Muxer` (MP4 first), `remux_with_audio` | spec, encode |
| `reelforge-cli` | the `reelforge` binary: the render driver (threading model below) | all |

Shared dependency versions are in the root `[workspace.dependencies]`; use `foo.workspace = true`.

## The engine is generic

No type or trait names a product concept (reel, scene kind, photo, kicker, close card,
Ken Burns). A Ken Burns move is `transform.scale` and `transform.position` keyframes on an
`image` layer; a caption block is a `text` layer with keyframed `opacity` and `position`;
a scene is a nested `composition` layer or a time range of layers. The adapter decides.

## Spec (`reelforge-spec`, `src/lib.rs`, `src/builtin.rs`)

`Spec { schema_version: "0.1", canvas{w,h,fps: Rational,duration?,background}, output,
fonts[FontFace], font_fallback[], assets{key→path}, compositions{id→Composition},
root: Composition, audio[AudioTrack], metadata }`

- `Composition { size?, duration, background?, layers[] }`, bottom layer first.
- `Layer` = common fields + `type` + free `params` (flattened). Common: `id, start,
  in_point, out_point, speed, loop, visible, parent, transform, opacity, blend, effects[],
  masks[], matte, transition_in, transition_out`. Layer-local time
  `t = (comp_t - start) * speed`; visible in `[in_point, out_point)`.
- `Transform`: `p_parent = position + R(rotation)·K(skew)·S(scale)·(p - anchor⊙size)`;
  anchor is a fraction of the content box (default centre), position defaults to the
  parent's centre.
- Every numeric/colour property is `Anim<T>`: a plain value or `{"keys":[{t,v,ease}]}`.
  `ease` belongs to the segment that *starts* at that key; values hold outside the keys.
  `Ease`: linear, hold, CSS eases, in/out quad/cubic/quart/expo, `cubic-bezier`, `spring`,
  `steps`. `Lerp` is implemented for `f32`, `f64`, `[f32; N]` (Vec2, Color, rects).
- `EffectSpec` / `TransitionSpec`: `type` + free params, parsed by the registered kind.
- Typed params of built-in kinds: `builtin::{ImageParams, VideoParams, SolidParams,
  ShapeParams, GradientParams, CompositionParams, TextParams, BlurParams,
  ColorMatrixParams, DropShadowParams, Lut3dParams, VignetteParams, DipParams,
  WipeParams, SlideParams}`.
- `Output { container, video{encoder, bitrate, quality (alias `crf`), codec?, preset?, keyframe_interval, pixel_format,
  color: ColorTags, params{}}, audio?, faststart, chapters[{start, title}] }`. `chapters` are
  ascending by `start` (validated, `/output/chapters/i/start`) and become container chapters. `ColorTags` default BT.709 limited;
  matching a browser render uses BT.601 limited (what ffmpeg assumes for its untagged RGB input).
- Output combinations (`Spec::validate_output`, run at load and again after CLI overrides): `png-sequence` /
  `jpeg-sequence` need encoder `image` and no `output.audio` (refused, no sidecar); `mkv`/`webm` need encoder
  `ffmpeg`; `webm` also a VP8/VP9/AV1 `codec` and no audio; `pixel_format` other than `yuv420p` and `codec`/`preset`
  need `ffmpeg`; `yuva444p10le` needs codec `prores_ks` or `ffv1` and not `mp4`. Pixel formats: `yuv420p`
  (default), `yuv444p`, `yuv420p10le`, `yuv444p10le`, `yuva444p10le`. `codec`/`preset` default libx264/veryfast;
  `params.codec`/`params.preset` win; `params.profile` is ffmpeg `-profile:v` (`4444`). A transparent PNG needs
  `canvas.background` with alpha 0 (the default stays opaque black).
- Units: seconds (f64); pixels of the parent composition; colours straight sRGB 0..1.
- `Spec::from_json` parses, migrates `schema_version`, validates, and reports errors as
  `Error::Spec { path: JSON pointer, msg }`. Never panics on user input.

## Error (`reelforge_spec::Error`, used by every crate)

`Spec{path,msg} | Io{path,source} | Decode{what,msg} | Font{family,msg} |
Encode{backend,msg} | Mux(String) | Unsupported(String) | Internal(String)`,
`#[non_exhaustive]`, `thiserror`. `Result<T> = Result<T, Error>`. No `anyhow` in libraries.
Panics are bugs; user input never panics.

## Buffers (`reelforge-raster`)

- `RgbaPremul { w, h, stride, data: Vec<u8> }`: 8-bit **premultiplied** RGBA, byte order
  R,G,B,A, sRGB-encoded (blending in sRGB like browsers). Rows top→bottom, `stride =
  aligned_stride(w*4)` (multiple of `ROW_ALIGN` = 64 bytes), `data.len() = stride*h`,
  padding zero. No base-pointer alignment guarantee: use unaligned SIMD loads.
- `Plane { w, h, stride = aligned_stride(w), data }`, 8-bit.
- `PlaneI420 { w, h, y, u, v }`: chroma `ceil(w/2) x ceil(h/2)`, centre-sited.
- `Frame { index: u64, image: PlaneI420, color: ColorTags }`: what encoders receive.
- `Affine([a,b,c,d,e,f])`: `x' = a x + c y + e`, `y' = b x + d y + f`; `then` composes
  (self first), `invert`.

## Raster API

- `decode_image(path, &DecodeOptions{exif, to_srgb, min_size}) -> Result<RgbaPremul>`.
- `prepare_plate(&RgbaPremul, &PlateRequest{content, fit, object_position,
  max_device_scale, visible}) -> Result<Plate{image, to_content: Affine}>`: fit, crop to
  what can ever be seen, area-scale once to the largest device scale it will be drawn at.
- `draw_image(dst, src, src_to_dst, opacity, blend, sampling, clip)`: sub-pixel affine.
- `composite(dst, src, x, y, opacity, blend)`: axis-aligned 1:1.
- `fill(dst, &ShapeSample, &PaintSample, to_dst, opacity, blend)`; `coverage(...) ->
  Plane`; `apply_mask(img, &Plane)`.
- `ShapeSample::Stroke { base, stroke: StrokeSample }`: the outline of a stroke along
  `base`, filled like any shape (so masks and `path_bounds` work on it). `StrokeSample`:
  `width` (content px), `cap` (butt|round|square), `join`, `miter_limit` (4), `dash`
  (on/off px, odd length repeats), `dash_offset` (px), `trim: Option<(start, end)>`
  (fractions of the total length over all subpaths; `end <= start` draws nothing;
  applied before dashing, so dashes restart at the trim start). Curves are flattened
  for the device scale of the affine given to `fill`/`coverage`.
- Effect kernels: `gaussian_blur(img, sigma)`, `color_matrix(img, &[f32;20])`, more by
  addition.
- `to_i420(src, dst, &ColorTags)`: src opaque; 2x2-mean chroma.

## Text API (`reelforge-text`)

- `FontDb::load(faces, fallback, resolve) -> Result<FontDb>`: all formats, shared, `Sync`.
- `TextState::from_params(&TextParams, t) -> TextState`: every animated value sampled;
  plain data; `key() -> u64` for caching (equal state ⇒ identical plate).
- `render(&FontDb, &TextState, device_scale) -> Result<TextPlate{image: RgbaPremul,
  origin, layout_box, ink_box, size_px, lines}>`: `origin` is the plate's top-left in
  layer content pixels; `layout_box` is the layer's content box (anchoring uses it).
- `measure(&FontDb, &TextState) -> Result<(RectF, f32)>`.
- `FontDb::line_metrics(family, weight) -> Option<LineMetrics{upm, asc, desc, gap}>`: raw
  `hhea` font units of the upright face the family resolves to (`desc` negative).
- Shape layer `stroke` (`reelforge-spec` `Stroke`): `width`, `paint`, `join`, `cap`
  (`butt` default), `dash: [f32]`, and animatable `dash_offset` (0), `trim_start` (0),
  `trim_end` (1). Emitted as a second `Fill` after the shape's fill. Text honours only
  `width`/`paint`/`join`; `cap`, `dash`, `dash_offset` and trim are shape-only.
- `TextState.stroke = Some((width, paint, LineJoin))`: the join (miter/round/bevel) is honoured.

### CLI: `reelforge measure SPEC`

Single-line text metrics from the spec's fonts (`fonts`, `font_fallback`, `assets`; the
rest of SPEC must still be valid). One process per batch: stdin JSONL, one stdout line per
non-blank input line, same order.

- in: `{"text": str, "family": str, "weight": number, "size": number > 0}`; no tracking.
- out: `{"w", "asc", "desc", "gap"}` in px at `size`. `w` is the unwrapped advance width
  (kerning on, `0` for empty text); `asc`, `desc` (positive), `gap` are `hhea` values times
  `size / upm`.
- error: first bad line or unknown family: message on stderr, exit 1; stdout holds the
  rows before it.
- Faces of one family merge by coverage and ties go to the earlier file, so list a
  unicode-range split's basic-Latin file first (Google Fonts' Archivo: `archivo-2` first),
  otherwise pairs like `AV` lose kerning.

## Timeline API (`reelforge-timeline`)

- Traits, registered by name in `Registry { layers, effects, transitions }`
  (`Registry::builtin()`, `register_*`, `schema()`):
  - `LayerKind::parse(params, path) -> Box<dyn LayerSource>`; `LayerSource::{resources,
    intrinsic_duration, content_size, emit(t, to_device, ctx, out), is_adjustment}`.
  - `EffectKind::parse -> Arc<dyn Effect>`; `Effect::{margin(t), apply(t, img, device_scale)}`.
  - `TransitionKind::parse -> Arc<dyn Transition>`; `Transition::apply(progress, dir,
    layer, under)`.
- `Timeline::build(spec, base_dir, &Registry) -> Result<Timeline>` (immutable, `Sync`;
  validates the spec); `base_dir()` is what relative asset paths resolve against;
  `size, fps, frame_count, resources() -> &[ResourceReq]` (`ResourceId(i)` = index i),
  `draw_list(frame) -> Result<DrawList>`, `cut_points()`, `segments(max_len)`.
- `DrawList { frame, t, ops: Vec<DrawOp> }`, `DrawOp = Clear | Image{plate,
  plate_to_device,..} (`plate_to_device` maps the layer's content pixels; the renderer
  prepends `Plate::to_content`) | Text{state: Arc<TextState>, content_to_device,..} | Fill{..} |
  BeginGroup(Group{bounds, opacity, blend, t (layer-local time), device_scale (content to
  device, scales effect sizes), effects, masks, mask_to_device (content to device map of
  the masks), is_matte, transition, adjustment}) | EndGroup`. Groups render offscreen, then effects → masks → matte →
  transition → blend down. Draw lists depend only on the spec and the frame index.
  `DrawList`, `DrawOp` and `Group` implement `Debug` (effects print as a count, a
  transition as direction and progress).
- `Renderer::new(Arc<Timeline>, decode_parallelism)` loads every resource once;
  `scratch() -> Scratch` (one per worker); `render_rgba(frame, &mut Scratch, &mut
  RgbaPremul)`; `render_frame(frame, &mut Scratch, &mut Frame)` (= render + `to_i420`).
  Text plates are cached by `TextState::key()` across frames and workers.
- Audio is not in this crate: `reelforge_audio::mix_spec(spec, base_dir, sample_rate, channels) -> Pcm` (interleaved f32).

## Encoder API (`reelforge-encode`)

- `trait Encoder: Send { caps() -> EncoderCaps{codec, segmentable}; init(&EncoderConfig);
  push(&Frame, &mut Vec<Packet>); finish(&mut Vec<Packet>) -> EncodedStream }`.
- `EncoderConfig { width, height, fps, bitrate, quality, keyint, threads, color, params,
  out }`.
- `Packet { data, pts, dts, duration, key }`: H.264 as 4-byte length-prefixed NALs
  without SPS/PPS; AV1 as a temporal unit without the temporal delimiter. pts/dts in
  frame units, absolute (segment offset included).
- `EncodedStream = Packets(CodecConfig{codec, extradata: avcC|av1C body}) |
  SelfMuxed(path) | Frames{pattern, count} | Discarded`.
- `Encoder::input(&EncoderConfig) -> Input{I420 | Rgba{keep_alpha}}` (pure, callable before `init`; default I420)
  and `push_rgba(index, &RgbaPremul, out)`. `ffmpeg` with `params.pix_fmt` other than yuv420p, and `image`, take RGBA:
  ffmpeg gets straight-alpha rgba and converts with the spec's matrix/range; such encoders run frame-parallel.
  `image` writes `out` as a printf pattern (`frames/%05d.png`), frames numbered by absolute index, params `format`
  = png (RGBA) | jpeg (RGB, `quality` default 90). `FrameSource::render_rgba(frame, scratch, out, keep_alpha)` feeds them.
- openh264 default bitrate = 8 Mb/s x (w x h x fps) / (1080 x 1920 x 30), minimum 100 kb/s.
- `EncoderRegistry::builtin()` → `null`, `image`, `openh264`, `rav1e`, `ffmpeg` (by feature);
  `create(name)`. `AudioEncoder` mirrors `Encoder` for interleaved f32 PCM.

## Mux API (`reelforge-mux`)

- `Muxer::create(path, Container, n_tracks, MuxOptions{faststart, metadata, chapters})`,
  `write(track, &Packet)` (per-track decode order, tracks interleave freely),
  `finish(&[TrackInfo])` (`Video{config, width, height, fps, color}` |
  `Audio{config, sample_rate, channels}`). Deterministic bytes: no wall-clock times.
- `remux_with_audio(video, audio, out)`: the ffmpeg `-c:v copy` route for self-muxed video.

## Threading model (implemented by the CLI driver)

1. Prepare: `Timeline::build`, then `Renderer::new` decodes resources on a rayon pool of
   `--threads` workers, at most `decode_parallelism` decodes in flight (peak memory).
2. Segment-parallel (encoder `caps().segmentable`): `timeline.segments(max_len)` gives
   contiguous frame ranges that start at cut points or keyframe boundaries. K = `threads`
   workers each take the next segment, render its frames in order with their own
   `Scratch` and their own `Encoder` instance (internal threads = 1), and return a
   `Segment`. The driver writes segments to the `Muxer` in frame order; at most K
   finished-but-unwritten segments are held (bounded memory). Segments' `CodecConfig`
   must be equal; each starts with a keyframe.
3. Frame-parallel (not segmentable, e.g. `ffmpeg`, or one segment): workers render
   batches of `2*threads` consecutive indices in parallel; frames go in index order
   through `std::sync::mpsc::sync_channel(2*threads)` to one encoder thread, which pushes
   and writes packets to the `Muxer`. Back-pressure is the bounded channel.
4. Audio: `reelforge_audio::mix_spec` in parallel with video; encoded by an `AudioEncoder` (or the ffmpeg
   remux route) and written as track 1.
5. Determinism: the frame index alone determines pixels; same spec + config + segment
   range ⇒ same bytes, so segments can later run in separate processes or machines.

`Timeline`, `Renderer`, `FontDb` are `Sync` and shared by `&`/`Arc`; `Scratch` and
`Encoder` are per worker. No global mutable state.

`reelforge render` ends by printing ONE JSON line to stdout (bench/run.sh reads it):
`{"encoder","frames","threads","prepare_s","frames_s","wall_s","fps",
"compose_ms_per_frame_cpu","encoder_busy_s","bytes"}`; diagnostics go to stderr.

## v0.1 scope (photo reels)

Implemented first: canvas any size/fps; `root` + nested `composition`; layers `image`
(cover/contain), `solid`, `shape` (rect), `gradient` (linear), `text`; transform
(position, anchor, scale; rotation optional), opacity, keyframes with linear/cubic eases;
effects `color-matrix` (contrast, saturate, grayscale, brightness), `blur`,
`drop-shadow`; transitions `crossfade`; encoders `openh264`, `ffmpeg`, `null`; MP4 mux;
audio: one track, mixdown + ffmpeg AAC remux. Everything else in the types returns
`Error::Unsupported` until implemented — never silently ignored.

## Prior art in this repo

M0 prototype implementations (working, benchmarked) at commit `851658a`:
`crates/reelforge-raster/src/lib.rs` (separable bilinear warp ~9.5 ms/frame, BT.601 I420,
CSS filter matrices), `crates/reelforge-text/src/lib.rs` (rustybuzz + tiny-skia, wrap,
shadow), `crates/reelforge-mux/src/lib.rs` (MP4 writer, avcC/av1C), `crates/reelforge/
src/compose.rs`. `git show 851658a:<path>`. Benchmarks: `bench/README.md`.
