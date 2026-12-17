#!/usr/bin/env python3
"""Render the same photo reel two ways and compare wall time, CPU time and peak memory:

  ffmpeg      one ffmpeg process: scale+crop each photo to cover, zoompan (Ken Burns),
              drawtext with a fade, concat, the audio track, libx264.
  reelforge   one spec: image layers with a keyframed scale, text layers with an opacity
              key, the audio track; encoded with the same x264 settings through the ffmpeg
              pipe backend, and with the built-in OpenH264 (video without ffmpeg;
              the audio is still decoded and AAC-encoded by ffmpeg).

usage: bench/compare.py PHOTO_DIR FONT.ttf AUDIO [--reelforge PATH] [--seconds-per-photo 5]
PHOTO_DIR holds the photos (jpg/png, any size); the first 6 are used.
Prints one line per run and writes bench-out/results.json. Needs GNU time (/usr/bin/time).
"""
import argparse, glob, json, os, re, subprocess, sys

W, H, FPS, KB = 1080, 1920, 30, 0.08
CAPTIONS = ["The first photo", "A second look", "Closer now", "Another angle", "Almost there", "The last one"]


def timed(cmd):
    """Run cmd under GNU time: wall s, CPU s (user+sys, children included), peak RSS MB of the largest process."""
    p = subprocess.run(["/usr/bin/time", "-v"] + cmd, capture_output=True, text=True)
    if p.returncode != 0:
        sys.exit("failed: %s\n%s" % (" ".join(cmd[:3]), p.stderr[-2000:]))
    def num(label):
        m = re.search(re.escape(label) + r":\s*([\d.:]+)", p.stderr)
        return m.group(1) if m else "0"
    wall = num("Elapsed (wall clock) time (h:mm:ss or m:ss)").split(":")
    secs = sum(float(x) * 60 ** i for i, x in enumerate(reversed(wall)))
    cpu = float(num("User time (seconds)")) + float(num("System time (seconds)"))
    return {"wall_s": round(secs, 2), "cpu_s": round(cpu, 2), "peak_rss_mb": round(int(num("Maximum resident set size (kbytes)")) / 1024)}


def ffmpeg_cmd(photos, font, audio, per, out):
    n = int(per * FPS)
    args, chains = ["ffmpeg", "-v", "error", "-y"], []
    for i, p in enumerate(photos):
        args += ["-i", p]
        txt = CAPTIONS[i % len(CAPTIONS)].replace("'", "")
        chains.append(
            "[%d:v]scale=%d:%d:force_original_aspect_ratio=increase,crop=%d:%d,"
            "zoompan=z='1+%g*on/%d':d=%d:s=%dx%d:fps=%d:x='iw/2-(iw/zoom/2)':y='ih/2-(ih/zoom/2)',"
            "drawtext=fontfile=%s:text='%s':fontsize=64:fontcolor=white:x=64:y=1300:alpha='min(1,t/0.3)',"
            "setsar=1[v%d]" % (i, W, H, W, H, KB, n, n, W, H, FPS, font, txt, i))
    graph = ";".join(chains) + ";" + "".join("[v%d]" % i for i in range(len(photos))) + "concat=n=%d:v=1:a=0[v]" % len(photos)
    args += ["-i", audio, "-filter_complex", graph, "-map", "[v]", "-map", "%d:a" % len(photos),
             "-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p",
             "-c:a", "aac", "-b:a", "192k", "-shortest", "-t", str(per * len(photos)), out]
    return args


def spec(photos, font, audio, per):
    assets, layers = {"sound": audio}, []
    for i, p in enumerate(photos):
        assets["p%d" % i] = p
        t0 = i * per
        layers.append({"type": "image", "asset": "p%d" % i, "fit": "cover", "size": [W, H],
                       "start": t0, "in_point": t0, "out_point": t0 + per,
                       "transform": {"scale": {"keys": [{"t": 0, "v": [1, 1]}, {"t": per, "v": [1 + KB, 1 + KB]}]}}})
        layers.append({"type": "text", "runs": [{"text": CAPTIONS[i % len(CAPTIONS)]}], "font": {"family": "Bench"},
                       "size": {"px": 64}, "fill": {"solid": [1, 1, 1, 1]},
                       "start": t0, "in_point": t0, "out_point": t0 + per,
                       "opacity": {"keys": [{"t": 0, "v": 0}, {"t": 0.3, "v": 1}]},
                       "transform": {"anchor": [0, 0], "position": [64, 1300]}})
    return {"schema_version": "0.1", "canvas": {"w": W, "h": H, "fps": FPS, "background": [0, 0, 0, 1]},
            "assets": assets, "fonts": [{"family": "Bench", "files": [font]}],
            "audio": [{"id": "mix", "clips": [{"asset": "sound", "start": 0}]}],
            "root": {"duration": per * len(photos), "layers": layers},
            "output": {"video": {"encoder": "ffmpeg", "quality": 18, "params": {"preset": "medium"}},
                       "audio": {"encoder": "ffmpeg-aac", "bitrate": 192000, "channels": 2, "sample_rate": 48000}}}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("photos"); ap.add_argument("font"); ap.add_argument("audio")
    ap.add_argument("--reelforge", default="target/release/reelforge")
    ap.add_argument("--seconds-per-photo", type=float, default=5.0)
    a = ap.parse_args()
    photos = sorted(glob.glob(os.path.join(a.photos, "*.jpg")) + glob.glob(os.path.join(a.photos, "*.png")))[:6]
    if len(photos) < 6:
        sys.exit("need 6 photos in %s" % a.photos)
    photos = [os.path.abspath(p) for p in photos]
    font, audio = os.path.abspath(a.font), os.path.abspath(a.audio)
    os.makedirs("bench-out", exist_ok=True)
    sp = os.path.abspath("bench-out/spec.json")
    json.dump(spec(photos, font, audio, a.seconds_per_photo), open(sp, "w"), indent=1)
    # OpenH264 has no constant-quality mode: the same reel at a fixed 8 Mb/s
    s2 = spec(photos, font, audio, a.seconds_per_photo)
    s2["output"]["video"] = {"encoder": "openh264", "bitrate": 8000000}
    sp2 = os.path.abspath("bench-out/spec-openh264.json")
    json.dump(s2, open(sp2, "w"), indent=1)
    runs = [
        ("ffmpeg (zoompan + drawtext + libx264 medium crf18)", ffmpeg_cmd(photos, font, audio, a.seconds_per_photo, "bench-out/ffmpeg.mp4")),
        ("reelforge (x264 medium crf18 through the ffmpeg pipe)", [a.reelforge, "render", sp, "-o", "bench-out/reelforge-x264.mp4"]),
        ("reelforge (built-in OpenH264 video, 8 Mb/s)", [a.reelforge, "render", sp2, "-o", "bench-out/reelforge-openh264.mp4"]),
    ]
    results = []
    for name, cmd in runs:
        r = timed(cmd)
        r["run"] = name
        results.append(r)
        print("%-58s wall %6.1f s  cpu %6.1f s  peak RSS %5d MB" % (name, r["wall_s"], r["cpu_s"], r["peak_rss_mb"]))
    json.dump(results, open("bench-out/results.json", "w"), indent=1)


if __name__ == "__main__":
    main()
