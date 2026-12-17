# reelforge — design (v0, 2026-10-28)

A fast, native, in-memory renderer for short vertical "photo reels": a declarative ReelSpec
(JSON) in, an MP4 out. No browser, no screenshots, no disk round-trips. Open source (Apache-2.0).
Its first user is a channel of short photo reels (fed by a thin adapter on that side), but the engine is generic.

## Goals
- Speed: compositing is a few ms per 1080x1920 frame; the encoder is the only heavy stage.
- Memory: bounded and predictable. Decoded photo plates (~7 MB each at (1+kb) x frame), text
  plates cached per distinct state, a bounded ring of frames between compositor and encoder.
- Scalable: stateless CLI; deterministic output for a fixed config; frame compositing parallel
  across cores (rayon); encoding parallel by splitting at hard scene cuts (free IDR points) into
  independently encoded segments that are concatenated without re-encode — across cores now,
  across processes/machines later (same spec + segment range = same bytes).
- Licence-clean: Apache-2.0 code; built-in encoders are BSD (OpenH264 for H.264, rav1e for AV1).
  An optional `ffmpeg` pipe backend (x264, run as a separate process, never linked) for higher
  quality per bit.

## What a typical photo reel contains (audited from the first user's previous browser template)
- Scene kinds: photo (cover = fill, or fit = whole photo on a blurred backdrop) and close card.
- Photo motion: LINEAR Ken Burns scale 1 -> 1+kb (or reverse), kb 0.08 cover / 0.03 fit, origin
  centre (cover) or bottom-centre (fit). Shots inside a scene crossfade linearly over 0.34 s.
  Scene boundaries are hard cuts.
- Static per shot: CSS contrast/saturate or monochrome, backdrop crop with blur(3px) or
  blur(56px), gradient scrims.
- Text (Archivo variable font, weights 100/200/600/800, woff2 split into 3 unicode-range files):
  caption block (red rule + kicker, size fitted to width) entering over the first 14% of a scene
  and leaving over the last 14% with easeOut/InCubic and +22px / -10px y offsets; timed spoken
  lines fading in linearly over 0.12 s with an 8px slide (fixed caption height for the reel);
  close card (question fitted 124->56 px, handle) on black, 12%/10% cubic ramps.
- No springs, no per-letter animation. ~25-45 text states and ~20-30 shots per reel.
- Shot splitting (shotsFor/borrowRing) and line re-splitting are that channel's editorial logic:
  they live in the ADAPTER, not the engine.

## Nothing is hard-coded (a design rule): a general declarative video compositor
The engine renders whatever the spec describes. No product concept (kicker, reel, beat, close
card, channel names) exists in the engine; those live in consumer adapters.
- Canvas: any width/height/aspect, any fps (incl. fractional), any duration, background.
- Composition model: a tree of compositions (nested, reusable, time-remapped), each with layers on
  a timeline (in/out, offset, speed, loop).
- Layer types (extensible trait): image, video clip (decoded frames; trim, speed, loop),
  solid/rect/ellipse/path shapes, gradient (linear/radial/conic), text (below), nested
  composition, adjustment layer, null/group.
- Animation: every numeric/colour property is keyframable (position, anchor, scale, rotation,
  skew, opacity, crop, colour, blur radius, text size...), with easing (linear, cubic-bezier,
  named eases, spring, steps, hold) and motion paths; expressions are a later extension.
- Compositing: premultiplied RGBA, blend modes (normal, multiply, screen, overlay, add,
  darken/lighten...), masks and track mattes (alpha/luma, inverted), clipping, opacity.
- Effects (extensible trait, chainable per layer): gaussian/box blur, colour matrix (contrast,
  saturate, grayscale, hue), levels/curves, 3D LUT (.cube), vignette, drop shadow, sharpen,
  noise/grain.
- Transitions (extensible): cut, crossfade, dip-to-colour, wipe, slide/push, zoom, custom via
  effect stack.
- Audio: any number of tracks/clips, trims, gain envelopes, fades, ducking, resample, mixdown.
- Output: container/codec chosen in the spec or CLI (MP4/H.264 via OpenH264 or ffmpeg-pipe x264,
  WebM/MKV/AV1 via rav1e, image sequence PNG/JPEG, GIF later), bitrate/quality, pixel format,
  colour tags (BT.709 default, explicit range), chapters/metadata.
- Inputs: images (JPEG/PNG/WebP/AVIF/HEIC where decodable), video via pure-Rust decoders where
  available (AV1 dav1d BSD; H.264 OpenH264 decoder) and an optional ffmpeg decode pipe for
  everything else; EXIF orientation and ICC colour management throughout.
- Robustness: strict schema validation with precise error paths; never panics on user input;
  deterministic output for a fixed spec + config; bounded memory independent of duration;
  segment-parallel rendering (by keyframe-aligned ranges) across cores now, machines later.
- Extensibility: layer types, effects, transitions and encoders are traits registered by name;
  the spec is versioned (`schema_version`) with migration.
- Delivery: a library crate + CLI + JSON Schema; golden-frame tests per feature; benchmarks.

## Text is fully generic (a design rule: no hard-coded font or mode)
Archivo is only the first user's font; the engine hard-codes nothing:
- Fonts: any TTF/OTF/TTC/WOFF/WOFF2 declared in the spec (family -> files), variable fonts with
  any axes (wght, wdth, opsz, slnt, ital, custom), named instances, per-codepoint fallback chains
  across several fonts (scripts, symbols, emoji incl. colour emoji COLR/CBDT where feasible).
- Scripts and direction: full HarfBuzz-level shaping (rustybuzz) for Latin, Arabic/Persian
  (joining, marks, ZWNJ), Hebrew, CJK, Devanagari etc.; Unicode bidi (UAX#9) for mixed RTL/LTR;
  line breaking per UAX#14 (+ ZWNJ/ZWJ correctness); OpenType features on/off per run (liga,
  kern, smcp, tnum, ss01...).
- Layout: size, line height, tracking, alignment (start/end/center/justify), direction,
  max lines, ellipsis, wrap, min/max size and fitting modes (fixed, fit-width, fit-box with
  binary search on size), vertical alignment, rich runs (mixed font/weight/colour in one block).
- Paint: solid/gradient fill, stroke/outline, multiple shadows (offset, blur, colour), background
  box with padding/radius, per-run opacity; all rendered antialiased into premultiplied RGBA.
- Golden tests across fonts and scripts (incl. Persian and mixed bidi) are part of the crate.

## ReelSpec v0 (engine knows nothing about kickers)
`{canvas{w,h,fps}, fonts[{family,files,axes}], assets, audio{path,pad}, scenes[{id,dur,layers[],transition_in: cut|crossfade(d)}]}`
Layer types: image (fit cover/contain, position %, filters, keyframed scale/opacity with ease and
origin), rect, gradient, text (runs, weight, size or {fit:max_w,min}, tracking, wrap,
min_height, shadow, keyframed opacity/dy).

## Pipeline
1. Load spec, resolve fonts (woff2 -> TTF once if needed), decode each photo once (EXIF
   orientation, ICC -> sRGB, filters baked), pre-scale once (area filter) to (1+kb) x frame.
2. Text plates: shape with rustybuzz (HarfBuzz port), rasterize (swash or tiny-skia), shadow blur;
   cache premultiplied RGBA per distinct state.
3. Per frame: sub-pixel affine warp of the active shot(s) (bilinear), crossfade blend, scrim,
   premultiplied text blend over its box only, convert to I420 (explicit BT.601/709 matching the
   reference), hand to the encoder via a bounded channel.
4. Encode: OpenH264 (default H.264), rav1e (AV1), or `ffmpeg -f rawvideo` pipe (x264).
5. Mux MP4 (H.264/AV1 + audio). Audio: see open questions.

## Parity (Chromium only in tests, never in production)
~24 sampled frames per reel (scene midpoints, boundaries +/-1 frame, crossfade and ramp middles,
line changes), luma SSIM vs the current browser render: >= 0.98 frame, >= 0.95 caption box.
The gate must first be seen to fail (perturb kb).

## Open questions
- AAC audio has no mature pure-Rust/BSD encoder. Options: an optional ffmpeg mux step for audio
  only (`-c:v copy -c:a aac`), the fdk-aac crate (FDK licence, optional feature), or Opus-in-MP4
  (check platform acceptance). Instagram needs H.264/AAC.
- OpenH264 is a baseline-profile encoder: needs more bitrate than x264 for equal quality; verify
  Instagram/YouTube re-encode tolerance at the chosen bitrate.
- rav1e is slow at high quality presets; AV1 upload support differs per platform (YouTube yes).
