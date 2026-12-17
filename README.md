# reelforge-engine

A native video compositor: describe a video as a JSON spec (layers on timelines, keyframes,
text, effects, transitions, audio) and `reelforge` renders it to an MP4. Written in Rust,
in memory, no browser and no screenshots. Apache-2.0.

It was built to render short vertical photo reels every day, unattended, on a small shared
server, and it is generic: nothing about reels, brands or fonts is hard-coded.

```
cargo build --release
target/release/reelforge render examples/hello.json -o hello.mp4
```

## What it does

- **Layers:** `image`, `image-sequence` (numbered frames from another renderer, e.g. a ray
  tracer, played at any fps), `solid`, `shape` (rect, ellipse, SVG path; fill, stroke, dashes),
  `gradient` (linear, radial, conic), `text`, `composition` (nested, reusable, time-remapped),
  `null` (for parenting) and `adjustment` (effects on everything below).
- **Animation:** every property can be keyframed with easing; motion paths; parenting; layer
  in/out points, speed and looping; masks, track mattes and blend modes.
- **Effects and transitions:** blur, colour matrix, drop shadow; cut, crossfade, dip, wipe,
  slide, push, zoom.
- **Text:** real layout, not a single line stamped on a frame. Any TTF/OTF/TTC/WOFF/WOFF2,
  variable fonts, per-codepoint fallback, wrapping, fixed boxes, max lines with an ellipsis,
  right-to-left and mixed scripts (Persian and Arabic shaping and bidi, CJK), tracking, stroke,
  shadows and a background box. `reelforge measure` returns text metrics so a caller can fit
  text before it writes the spec.
- **Audio:** clips placed on the timeline and mixed, then muxed with the video.
- **Output:** H.264 with the built-in OpenH264, AV1 with the built-in rav1e, x264 through an
  `ffmpeg` pipe, or a PNG sequence.
- **Checked before rendering:** `reelforge validate` reports the first error with its JSON
  pointer (`spec /root/layers/3/transform/scale: ...`); `reelforge schema` prints the JSON
  Schema of the spec and of every registered layer, effect and transition.

## Commands

```
reelforge render SPEC -o OUT.mp4 [--encoder openh264|rav1e|ffmpeg|null] [--threads N]
                                 [--bitrate BPS] [--quality Q] [--param key=value]
                                 [--range 0..900] [--no-audio]
reelforge validate SPEC
reelforge schema > reelforge.schema.json
reelforge probe SPEC [--frame N]     # the resolved timeline, or one frame's draw list
reelforge measure < lines.jsonl      # text metrics with the spec's fonts
reelforge bench SPEC
```

A minimal spec (`examples/hello.json` is a slightly fuller one that renders as is):

```json
{
  "schema_version": "0.1",
  "canvas": { "w": 1080, "h": 1920, "fps": 30 },
  "fonts": [{ "family": "Archivo", "files": ["Archivo.ttf"] }],
  "root": {
    "duration": 4,
    "layers": [
      { "type": "solid", "color": [0.1, 0.12, 0.3, 1] },
      { "type": "text", "runs": [{ "text": "Hello, reelforge" }],
        "font": { "family": "Archivo", "weight": 800 }, "size": { "px": 96 },
        "align": "center", "start": 0.6, "in_point": 0.6,
        "opacity": { "keys": [{ "t": 0, "v": 0 }, { "t": 0.5, "v": 1 }] },
        "transform": { "anchor": [0.5, 0.5], "position": [540, 1300] } }
    ]
  },
  "output": { "video": { "encoder": "openh264", "bitrate": 6000000 } }
}
```

Layers are listed bottom first. Times are seconds; a layer's keyframe times are local to the
layer (0 = its `start`). Relative asset and font paths resolve against the spec's directory.
`DESIGN.md` explains the model and `INTERFACES.md` the crates.

## How it compares with ffmpeg

Measured with `bench/compare.py`: one 30 s, 1080x1920, 30 fps photo reel (6 photos of
1152-2500 px, a slow Ken Burns zoom and a fading caption each, a stereo audio track), made
once as a single ffmpeg filter graph (`zoompan`, `drawtext`, `concat`, libx264) and once as a
reelforge spec. 6 vCPU AMD EPYC shared with other jobs (load 8-10), ffmpeg 4.2, two rounds.

| run | wall time | CPU time | peak memory |
|---|---|---|---|
| ffmpeg filter graph, x264 medium crf 18 | 98-130 s | 160-179 s | 691 MB |
| reelforge, same x264 settings (ffmpeg pipe) | 113-121 s | 168-173 s | **504 MB** |
| reelforge, built-in OpenH264 at 8 Mb/s | **22-29 s** | **37-38 s** | **347 MB** |
| compositing only, no encoding: ffmpeg / reelforge | 5.6-6.1 s / 6.1-6.7 s | 5.3-5.8 s / 9.4-9.5 s | 167 / 165-178 MB |

What this says, plainly:

- **Speed is the encoder.** Compositing 900 frames takes about 6 s either way; with the same
  x264 settings the two runs take the same time. reelforge is not faster than ffmpeg at the
  same job and the same encoder.
- **Memory is lower:** 27% less at peak with x264, half with OpenH264. Decoded photos and
  text are kept in bounded caches (`REELFORGE_PLATE_CACHE_MB`, default 1024) and frames are
  streamed to the encoder, so memory does not grow with the length of the video.
  `image-sequence` frames are decoded when first drawn, not all up front.
- **The built-in encoder is 4-5x faster** end to end, and a video without audio needs no
  ffmpeg at all. The price: OpenH264 is a Constrained Baseline encoder, so at the same quality
  the file is larger (here 30.6 MB at 8 Mb/s against 17-26 MB with x264 crf 18). Use the
  `ffmpeg` backend when file size matters.
- **What a filter graph cannot do well:** reelforge places layers with sub-pixel transforms
  from the full-resolution photo, while `zoompan` moves its crop on whole pixels over an image
  already scaled to the frame (the usual cause of shaking slow zooms). `drawtext` draws one
  line with no wrapping, fitting or fallback fonts, and only recent ffmpeg builds shape
  Persian or Arabic. A spec is also data: it is validated, diffable, generated by any
  language, and the same spec gives the same frames.

Against a Python pipeline that draws each frame with Pillow and pipes it to ffmpeg, the same
120-frame segment of a reel composed 2.6x faster (8.0 against 3.1 frames/s).

Run it on your machine:

```
python3 bench/compare.py PHOTO_DIR FONT.ttf AUDIO.wav --reelforge target/release/reelforge
```

## Building

- Rust: the toolchain pinned in `rust-toolchain.toml` (installed by `rustup` on first build).
- NASM 2.15 or newer on `PATH` (or `NASM=/path/to/nasm`): rav1e's assembly needs it, and the
  build fails loudly rather than dropping it. OpenH264 also uses NASM when it is found.
- `ffmpeg` on `PATH` only for audio (decoding and AAC) and for the optional x264 backend.

```
cargo build --release
cargo test --release
```

OpenH264 is compiled from source by the `openh264-sys2` crate. Cisco's H.264 patent licence
covers only Cisco's own binary releases, not builds from source: check what applies to you
before you ship H.264 you encoded yourself (see `NOTICE`).

## Status and limits

Version 0.1, used daily in production for photo reels.

- No video-clip layer yet (`video` is in the spec but returns `Unsupported`); use
  `image-sequence` with extracted frames.
- No LUTs and no image crop yet.
- Audio goes through ffmpeg.

## Crates

`reelforge-spec` (the spec types, validation, schema), `reelforge-raster` (pixels, plates,
warps, effects), `reelforge-text` (fonts, shaping, bidi, layout), `reelforge-timeline`
(layer registry, timeline to draw lists, the renderer), `reelforge-encode` (OpenH264, rav1e,
ffmpeg pipe, PNG sequence), `reelforge-audio`, `reelforge-mux`, `reelforge-cli` (the
`reelforge` binary).

## Licence

Apache-2.0 (`LICENSE`, `NOTICE`). Test fonts are under the SIL Open Font License 1.1, with
their licences beside them in `crates/reelforge-text/tests/fixtures/fonts/`.
