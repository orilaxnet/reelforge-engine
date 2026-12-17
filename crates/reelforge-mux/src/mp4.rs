//! ISO BMFF (MP4/MOV) writer.
//!
//! Samples stream into a sibling temporary file in arrival order; `finish` lays the
//! final file out once all sample tables are known: `ftyp`, then `moov` and `mdat`
//! (faststart) or `mdat` and `moov`. The rewrite also interleaves the tracks in
//! chunks of at most [`CHUNK_SECONDS`], whatever order packets arrived in, so a
//! driver may write all video and then all audio. Cost: one sequential copy of the
//! media data, and disk space for two copies until `finish` returns.

use crate::{Chapter, MuxOptions, TrackInfo};
use reelforge_encode::{Codec, CodecConfig, Packet};
use reelforge_spec::{ColorTags, Container, Error, Matrix, Primaries, Range, Rational, Result, Transfer};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Longest run of one track's samples stored contiguously in `mdat`.
pub const CHUNK_SECONDS: f64 = 0.5;
/// Largest chunk in bytes, whatever its duration.
const CHUNK_BYTES: u64 = 4 << 20;
/// Movie (`mvhd`/`tkhd`/`elst`) time scale.
const MOVIE_TIMESCALE: u32 = 1000;

#[derive(Clone, Copy, Debug)]
struct Sample {
    /// Offset in the temporary file.
    off: u64,
    size: u32,
    pts: i64,
    dts: i64,
    key: bool,
    /// The packet's own duration; used only for the last sample of a track.
    dur: u32,
}

pub(crate) struct Mp4Writer {
    path: PathBuf,
    tmp_path: PathBuf,
    tmp: Option<BufWriter<File>>,
    tmp_len: u64,
    container: Container,
    opts: MuxOptions,
    tracks: Vec<Vec<Sample>>,
}

impl Mp4Writer {
    pub(crate) fn create(path: &Path, container: Container, tracks: usize, opts: MuxOptions) -> Result<Self> {
        if tracks == 0 {
            return Err(Error::Mux("a file needs at least one track".into()));
        }
        if opts.chapters.len() > 255 {
            return Err(Error::Mux(format!("{} chapters; MP4 chapter lists hold at most 255", opts.chapters.len())));
        }
        let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".rfmux-tmp");
        let tmp_path = path.with_file_name(name);
        let file = File::create(&tmp_path).map_err(|e| Error::io(&tmp_path, e))?;
        Ok(Mp4Writer {
            path: path.to_path_buf(),
            tmp_path,
            tmp: Some(BufWriter::with_capacity(1 << 20, file)),
            tmp_len: 0,
            container,
            opts,
            tracks: vec![Vec::new(); tracks],
        })
    }

    pub(crate) fn write(&mut self, track: usize, p: &Packet) -> Result<()> {
        let n = self.tracks.len();
        let samples = self.tracks.get_mut(track).ok_or_else(|| Error::Mux(format!("track {track} of {n}")))?;
        if let Some(last) = samples.last()
            && p.dts <= last.dts
        {
            return Err(Error::Mux(format!("track {track}: dts {} after {} (decode order must increase)", p.dts, last.dts)));
        }
        let size = u32::try_from(p.data.len()).map_err(|_| Error::Mux(format!("track {track}: packet over 4 GiB")))?;
        let tmp = self.tmp.as_mut().ok_or_else(|| Error::Internal("mp4 writer used after finish".into()))?;
        tmp.write_all(&p.data).map_err(|e| Error::io(&self.tmp_path, e))?;
        samples.push(Sample { off: self.tmp_len, size, pts: p.pts, dts: p.dts, key: p.key, dur: p.duration });
        self.tmp_len += size as u64;
        Ok(())
    }

    pub(crate) fn finish(mut self, infos: &[TrackInfo]) -> Result<()> {
        if infos.len() != self.tracks.len() {
            return Err(Error::Mux(format!("finish got {} track infos for {} tracks", infos.len(), self.tracks.len())));
        }
        let tmp = self.tmp.take().ok_or_else(|| Error::Internal("mp4 writer finished twice".into()))?;
        let file = tmp.into_inner().map_err(|e| Error::io(&self.tmp_path, e.into_error()))?;
        drop(file);

        let mut tracks = Vec::with_capacity(infos.len());
        for (i, (info, samples)) in infos.iter().zip(&self.tracks).enumerate() {
            tracks.push(Track::new(i, info, samples)?);
        }
        let chunks = plan_chunks(&tracks);
        let payload: u64 = self.tmp_len;
        let large_mdat = payload + 8 > u32::MAX as u64;
        let mdat_header = if large_mdat { 16 } else { 8 };
        let ftyp = ftyp(self.container, &tracks);

        // Chunk offsets relative to the start of the mdat payload.
        let mut rel = Vec::with_capacity(chunks.len());
        let mut at = 0u64;
        for c in &chunks {
            rel.push(at);
            at += c.bytes;
        }
        // stco/co64 is chosen from the worst case, so the moov size is independent of
        // the offsets and the layout can be computed in one pass.
        let wide = ftyp.len() as u64 + payload + mdat_header + (64 << 20) > u32::MAX as u64;
        let moov_len = moov(&tracks, &chunks, &rel, 0, wide, &self.opts)?.len() as u64;
        let base = if self.opts.faststart { ftyp.len() as u64 + moov_len + mdat_header } else { ftyp.len() as u64 + mdat_header };
        let moov_box = moov(&tracks, &chunks, &rel, base, wide, &self.opts)?;
        if moov_box.len() as u64 != moov_len {
            return Err(Error::Internal("moov size changed with offsets".into()));
        }

        let out = File::create(&self.path).map_err(|e| Error::io(&self.path, e))?;
        let mut out = BufWriter::with_capacity(1 << 20, out);
        let mut src = File::open(&self.tmp_path).map_err(|e| Error::io(&self.tmp_path, e))?;
        let io = |e| Error::io(&self.path, e);
        out.write_all(&ftyp).map_err(io)?;
        if self.opts.faststart {
            out.write_all(&moov_box).map_err(io)?;
        }
        if large_mdat {
            out.write_all(&1u32.to_be_bytes()).map_err(io)?;
            out.write_all(b"mdat").map_err(io)?;
            out.write_all(&(payload + 16).to_be_bytes()).map_err(io)?;
        } else {
            out.write_all(&((payload + 8) as u32).to_be_bytes()).map_err(io)?;
            out.write_all(b"mdat").map_err(io)?;
        }
        for c in &chunks {
            // Copy the chunk's samples, coalescing runs that are contiguous in the
            // temporary file (the common case: a track arrived in long runs).
            let s = &self.tracks[c.track][c.first..c.first + c.count];
            let mut i = 0;
            while i < s.len() {
                let start = s[i].off;
                let mut end = start + s[i].size as u64;
                i += 1;
                while i < s.len() && s[i].off == end {
                    end += s[i].size as u64;
                    i += 1;
                }
                src.seek(SeekFrom::Start(start)).map_err(|e| Error::io(&self.tmp_path, e))?;
                let n = std::io::copy(&mut (&mut src).take(end - start), &mut out).map_err(io)?;
                if n != end - start {
                    return Err(Error::Mux("temporary sample file is short".into()));
                }
            }
        }
        if !self.opts.faststart {
            out.write_all(&moov_box).map_err(io)?;
        }
        out.flush().map_err(io)?;
        Ok(())
    }
}

impl Drop for Mp4Writer {
    fn drop(&mut self) {
        self.tmp = None;
        let _ = std::fs::remove_file(&self.tmp_path);
    }
}

// ---------------------------------------------------------------- tracks

struct Track<'a> {
    id: u32,
    info: &'a TrackInfo,
    samples: &'a [Sample],
    timescale: u32,
    /// Media ticks per packet time unit.
    mult: u64,
    /// Sample durations in media ticks.
    durs: Vec<u32>,
    /// Composition offsets (pts - dts) in media ticks.
    ctts: Vec<i64>,
    media_dur: u64,
    edits: Vec<Edit>,
}

#[derive(Clone, Copy)]
struct Edit {
    /// Movie time scale.
    dur: u64,
    /// Media ticks; -1 for an empty edit.
    media_time: i64,
}

impl<'a> Track<'a> {
    fn new(i: usize, info: &'a TrackInfo, samples: &'a [Sample]) -> Result<Self> {
        if samples.is_empty() {
            return Err(Error::Mux(format!("track {i} has no samples")));
        }
        let (timescale, mult) = match info {
            TrackInfo::Video { fps, width, height, config, .. } => {
                if !is_video(config.codec) {
                    return Err(Error::Mux(format!("track {i}: {:?} in a video track", config.codec)));
                }
                if *width == 0 || *height == 0 || *width > 0xFFFF || *height > 0xFFFF {
                    return Err(Error::Mux(format!("track {i}: size {width}x{height}")));
                }
                video_timescale(*fps)
            }
            TrackInfo::Audio { sample_rate, channels, config } => {
                if is_video(config.codec) {
                    return Err(Error::Mux(format!("track {i}: {:?} in an audio track", config.codec)));
                }
                if *sample_rate == 0 || *channels == 0 {
                    return Err(Error::Mux(format!("track {i}: {sample_rate} Hz, {channels} channels")));
                }
                (*sample_rate, 1)
            }
        };
        check_config(i, info)?;
        let ticks = |v: i64| -> Result<i64> {
            v.checked_mul(mult as i64).ok_or_else(|| Error::Mux(format!("track {i}: timestamp overflow")))
        };
        let mut durs = Vec::with_capacity(samples.len());
        let mut ctts = Vec::with_capacity(samples.len());
        for (k, s) in samples.iter().enumerate() {
            let d = match samples.get(k + 1) {
                Some(n) => ticks(n.dts - s.dts)?,
                None => ticks(s.dur as i64)?,
            };
            let d = u32::try_from(d).map_err(|_| Error::Mux(format!("track {i}: sample {k} lasts {d} ticks")))?;
            durs.push(d);
            ctts.push(ticks(s.pts - s.dts)?);
        }
        let media_dur: u64 = durs.iter().map(|&d| d as u64).sum();
        // Presentation: pts 0 is the start of the movie. Samples before it (encoder
        // priming, pre-roll) are skipped by the edit list; a track starting later is
        // delayed by an empty edit.
        let dts0 = samples[0].dts;
        let min_pts = samples.iter().map(|s| s.pts).min().unwrap_or(0);
        let end_pts = samples.iter().zip(&durs).map(|(s, &d)| s.pts * mult as i64 + d as i64).max().unwrap_or(0);
        let start = min_pts.max(0);
        let to_movie = |ticks: i64| (ticks.max(0) as u128 * MOVIE_TIMESCALE as u128 / timescale as u128) as u64;
        let mut edits = Vec::new();
        if min_pts > 0 {
            edits.push(Edit { dur: to_movie(ticks(min_pts)?), media_time: -1 });
        }
        let shown = end_pts - ticks(start)?;
        if shown <= 0 {
            return Err(Error::Mux(format!("track {i}: nothing to present at pts >= 0")));
        }
        edits.push(Edit { dur: to_movie(shown), media_time: ticks(start - dts0)? });
        Ok(Track { id: i as u32 + 1, info, samples, timescale, mult, durs, ctts, media_dur, edits })
    }

    fn movie_dur(&self) -> u64 {
        self.edits.iter().map(|e| e.dur).sum()
    }

    fn dts_seconds(&self, k: usize) -> f64 {
        (self.samples[k].dts - self.samples[0].dts) as f64 * self.mult as f64 / self.timescale as f64
    }
}

fn is_video(c: Codec) -> bool {
    matches!(c, Codec::H264 | Codec::Av1 | Codec::Hevc | Codec::Vp9)
}

/// `(timescale, ticks per frame)`: `fps.num * m` with `m` the smallest power of two
/// giving a time scale of at least 10000 (30 fps -> 15360, like ffmpeg).
pub(crate) fn video_timescale(fps: Rational) -> (u32, u64) {
    let mut m = 1u64;
    while (fps.num as u64) * m < 10_000 && (fps.num as u64) * m * 2 <= u32::MAX as u64 {
        m *= 2;
    }
    ((fps.num as u64 * m) as u32, fps.den as u64 * m)
}

fn check_config(i: usize, info: &TrackInfo) -> Result<()> {
    let c = match info {
        TrackInfo::Video { config, .. } | TrackInfo::Audio { config, .. } => config,
    };
    let bad = |m: &str| Err(Error::Mux(format!("track {i}: {:?} config: {m}", c.codec)));
    match c.codec {
        Codec::H264 => {
            if c.extradata.len() < 7 || c.extradata[0] != 1 {
                return bad("not an avcC record");
            }
            if c.extradata[4] & 3 != 3 {
                return bad("NAL length size must be 4 bytes");
            }
        }
        Codec::Av1 if c.extradata.len() < 4 || c.extradata[0] != 0x81 => return bad("not an av1C record"),
        Codec::Aac if c.extradata.len() < 2 => return bad("AudioSpecificConfig too short"),
        Codec::Hevc | Codec::Vp9 | Codec::Opus if c.extradata.is_empty() => return bad("empty"),
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------- interleaving

struct Chunk {
    track: usize,
    first: usize,
    count: usize,
    bytes: u64,
    start: f64,
}

/// Cut each track into chunks of at most `CHUNK_SECONDS`/`CHUNK_BYTES`, then order
/// all chunks by start time (ties: track order). Deterministic.
fn plan_chunks(tracks: &[Track]) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    for (t, tr) in tracks.iter().enumerate() {
        let mut k = 0;
        while k < tr.samples.len() {
            let start = tr.dts_seconds(k);
            let mut c = Chunk { track: t, first: k, count: 0, bytes: 0, start };
            while k < tr.samples.len()
                && (c.count == 0 || (tr.dts_seconds(k) - start < CHUNK_SECONDS && c.bytes + tr.samples[k].size as u64 <= CHUNK_BYTES))
            {
                c.bytes += tr.samples[k].size as u64;
                c.count += 1;
                k += 1;
            }
            chunks.push(c);
        }
    }
    chunks.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.track.cmp(&b.track)));
    chunks
}

// ---------------------------------------------------------------- boxes

fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + body.len());
    v.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
    v.extend_from_slice(typ);
    v.extend_from_slice(body);
    v
}

fn full(typ: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + body.len());
    v.push(version);
    v.extend_from_slice(&flags.to_be_bytes()[1..]);
    v.extend_from_slice(body);
    bx(typ, &v)
}

fn put32(v: &mut Vec<u8>, xs: &[u32]) {
    for x in xs {
        v.extend_from_slice(&x.to_be_bytes());
    }
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn ftyp(container: Container, tracks: &[Track]) -> Vec<u8> {
    let mut v = Vec::new();
    if container == Container::Mov {
        v.extend_from_slice(b"qt  ");
        put32(&mut v, &[0x2005_0300]);
        v.extend_from_slice(b"qt  ");
        return bx(b"ftyp", &v);
    }
    v.extend_from_slice(b"isom");
    put32(&mut v, &[0x200]);
    let mut brands: Vec<&[u8; 4]> = vec![b"isom", b"iso2", b"mp41"];
    let has = |c: Codec| tracks.iter().any(|t| config(t.info).codec == c);
    if has(Codec::H264) {
        brands.push(b"avc1");
    }
    if has(Codec::Av1) {
        brands.push(b"av01");
    }
    for b in brands {
        v.extend_from_slice(b);
    }
    bx(b"ftyp", &v)
}

fn config(info: &TrackInfo) -> &CodecConfig {
    match info {
        TrackInfo::Video { config, .. } | TrackInfo::Audio { config, .. } => config,
    }
}

fn moov(tracks: &[Track], chunks: &[Chunk], rel: &[u64], base: u64, wide: bool, opts: &MuxOptions) -> Result<Vec<u8>> {
    let movie_dur = tracks.iter().map(Track::movie_dur).max().unwrap_or(0);
    let v1 = movie_dur > u32::MAX as u64;
    let mut mvhd = Vec::new();
    if v1 {
        mvhd.extend_from_slice(&[0; 16]);
        put32(&mut mvhd, &[MOVIE_TIMESCALE]);
        mvhd.extend_from_slice(&movie_dur.to_be_bytes());
    } else {
        put32(&mut mvhd, &[0, 0, MOVIE_TIMESCALE, movie_dur as u32]);
    }
    put32(&mut mvhd, &[0x0001_0000]); // rate
    mvhd.extend_from_slice(&[0x01, 0x00]); // volume
    mvhd.extend_from_slice(&[0; 10]);
    put32(&mut mvhd, &MATRIX);
    mvhd.extend_from_slice(&[0; 24]);
    put32(&mut mvhd, &[tracks.len() as u32 + 1]);

    let mut body = full(b"mvhd", v1 as u8, 0, &mvhd);
    for (t, tr) in tracks.iter().enumerate() {
        let mine: Vec<(usize, &Chunk)> = chunks.iter().enumerate().filter(|(_, c)| c.track == t).collect();
        body.extend_from_slice(&trak(tr, &mine, rel, base, wide)?);
    }
    let udta = udta(opts);
    if !udta.is_empty() {
        body.extend_from_slice(&bx(b"udta", &udta));
    }
    Ok(bx(b"moov", &body))
}

fn trak(tr: &Track, chunks: &[(usize, &Chunk)], rel: &[u64], base: u64, wide: bool) -> Result<Vec<u8>> {
    let video = matches!(tr.info, TrackInfo::Video { .. });
    let movie_dur = tr.movie_dur();
    let v1 = movie_dur > u32::MAX as u64 || tr.media_dur > u32::MAX as u64;

    let mut tkhd = Vec::new();
    if v1 {
        tkhd.extend_from_slice(&[0; 16]);
        put32(&mut tkhd, &[tr.id, 0]);
        tkhd.extend_from_slice(&movie_dur.to_be_bytes());
    } else {
        put32(&mut tkhd, &[0, 0, tr.id, 0, movie_dur as u32]);
    }
    tkhd.extend_from_slice(&[0; 8]); // reserved
    tkhd.extend_from_slice(&[0, 0, 0, 0]); // layer, alternate group
    tkhd.extend_from_slice(if video { &[0, 0] } else { &[1, 0] }); // volume
    tkhd.extend_from_slice(&[0, 0]);
    put32(&mut tkhd, &MATRIX);
    match tr.info {
        TrackInfo::Video { width, height, .. } => put32(&mut tkhd, &[width << 16, height << 16]),
        TrackInfo::Audio { .. } => put32(&mut tkhd, &[0, 0]),
    }

    let elst_v1 = tr.edits.iter().any(|e| e.dur > u32::MAX as u64 || e.media_time > i32::MAX as i64);
    let mut elst = Vec::new();
    put32(&mut elst, &[tr.edits.len() as u32]);
    for e in &tr.edits {
        if elst_v1 {
            elst.extend_from_slice(&e.dur.to_be_bytes());
            elst.extend_from_slice(&e.media_time.to_be_bytes());
        } else {
            put32(&mut elst, &[e.dur as u32, e.media_time as i32 as u32]);
        }
        put32(&mut elst, &[0x0001_0000]);
    }
    let edts = bx(b"edts", &full(b"elst", elst_v1 as u8, 0, &elst));

    let mut mdhd = Vec::new();
    if v1 {
        mdhd.extend_from_slice(&[0; 16]);
        put32(&mut mdhd, &[tr.timescale]);
        mdhd.extend_from_slice(&tr.media_dur.to_be_bytes());
    } else {
        put32(&mut mdhd, &[0, 0, tr.timescale, tr.media_dur as u32]);
    }
    mdhd.extend_from_slice(&[0x55, 0xC4, 0, 0]); // 'und'

    let mut hdlr = Vec::new();
    put32(&mut hdlr, &[0]);
    hdlr.extend_from_slice(if video { b"vide" } else { b"soun" });
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.extend_from_slice(if video { b"VideoHandler\0" } else { b"SoundHandler\0" });

    let dref = full(b"dref", 0, 0, &[&1u32.to_be_bytes()[..], &full(b"url ", 0, 1, &[])].concat());
    let xmhd = if video { full(b"vmhd", 0, 1, &[0; 8]) } else { full(b"smhd", 0, 0, &[0; 4]) };
    let stbl = bx(b"stbl", &stbl(tr, chunks, rel, base, wide)?);
    let minf = bx(b"minf", &[xmhd, bx(b"dinf", &dref), stbl].concat());
    let mdia = bx(b"mdia", &[full(b"mdhd", v1 as u8, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), minf].concat());
    Ok(bx(b"trak", &[full(b"tkhd", v1 as u8, 3, &tkhd), edts, mdia].concat()))
}

fn stbl(tr: &Track, chunks: &[(usize, &Chunk)], rel: &[u64], base: u64, wide: bool) -> Result<Vec<u8>> {
    let n = tr.samples.len() as u32;
    let mut out = Vec::new();

    let mut stsd = Vec::new();
    put32(&mut stsd, &[1]);
    stsd.extend_from_slice(&sample_entry(tr)?);
    out.extend_from_slice(&full(b"stsd", 0, 0, &stsd));

    let runs = run_lengths(tr.durs.iter().copied());
    let mut stts = Vec::new();
    put32(&mut stts, &[runs.len() as u32]);
    for (count, d) in runs {
        put32(&mut stts, &[count, d]);
    }
    out.extend_from_slice(&full(b"stts", 0, 0, &stts));

    if tr.ctts.iter().any(|&c| c != 0) {
        let neg = tr.ctts.iter().any(|&c| c < 0);
        let runs = run_lengths(tr.ctts.iter().copied());
        let mut ctts = Vec::new();
        put32(&mut ctts, &[runs.len() as u32]);
        for (count, c) in runs {
            let c = i32::try_from(c).map_err(|_| Error::Mux(format!("track {}: composition offset {c}", tr.id - 1)))?;
            put32(&mut ctts, &[count, c as u32]);
        }
        out.extend_from_slice(&full(b"ctts", neg as u8, 0, &ctts));
    }

    if tr.samples.iter().any(|s| !s.key) {
        let keys: Vec<u32> = tr.samples.iter().enumerate().filter(|(_, s)| s.key).map(|(k, _)| k as u32 + 1).collect();
        let mut stss = Vec::new();
        put32(&mut stss, &[keys.len() as u32]);
        put32(&mut stss, &keys);
        out.extend_from_slice(&full(b"stss", 0, 0, &stss));
    }

    let mut stsc_entries: Vec<[u32; 3]> = Vec::new();
    for (k, (_, c)) in chunks.iter().enumerate() {
        if stsc_entries.last().is_none_or(|e| e[1] != c.count as u32) {
            stsc_entries.push([k as u32 + 1, c.count as u32, 1]);
        }
    }
    let mut stsc = Vec::new();
    put32(&mut stsc, &[stsc_entries.len() as u32]);
    for e in &stsc_entries {
        put32(&mut stsc, e);
    }
    out.extend_from_slice(&full(b"stsc", 0, 0, &stsc));

    let mut stsz = Vec::new();
    let first = tr.samples[0].size;
    if tr.samples.iter().all(|s| s.size == first) {
        put32(&mut stsz, &[first, n]);
    } else {
        put32(&mut stsz, &[0, n]);
        for s in tr.samples {
            put32(&mut stsz, &[s.size]);
        }
    }
    out.extend_from_slice(&full(b"stsz", 0, 0, &stsz));

    let mut co = Vec::new();
    put32(&mut co, &[chunks.len() as u32]);
    for (global, _) in chunks {
        let off = base + rel[*global];
        if wide {
            co.extend_from_slice(&off.to_be_bytes());
        } else {
            put32(&mut co, &[off as u32]);
        }
    }
    out.extend_from_slice(&full(if wide { b"co64" } else { b"stco" }, 0, 0, &co));
    Ok(out)
}

fn run_lengths<T: PartialEq + Copy>(xs: impl Iterator<Item = T>) -> Vec<(u32, T)> {
    let mut runs: Vec<(u32, T)> = Vec::new();
    for x in xs {
        match runs.last_mut() {
            Some((n, v)) if *v == x => *n += 1,
            _ => runs.push((1, x)),
        }
    }
    runs
}

fn sample_entry(tr: &Track) -> Result<Vec<u8>> {
    match tr.info {
        TrackInfo::Video { config, width, height, color, .. } => {
            let mut v = vec![0u8; 6];
            v.extend_from_slice(&1u16.to_be_bytes()); // data reference index
            v.extend_from_slice(&[0; 16]);
            v.extend_from_slice(&(*width as u16).to_be_bytes());
            v.extend_from_slice(&(*height as u16).to_be_bytes());
            put32(&mut v, &[0x0048_0000, 0x0048_0000, 0]);
            v.extend_from_slice(&1u16.to_be_bytes()); // frame count
            v.extend_from_slice(&[0; 32]); // compressor name
            v.extend_from_slice(&0x0018u16.to_be_bytes());
            v.extend_from_slice(&0xFFFFu16.to_be_bytes());
            let (entry, cfg): (&[u8; 4], Vec<u8>) = match config.codec {
                Codec::H264 => (b"avc1", bx(b"avcC", &config.extradata)),
                Codec::Av1 => (b"av01", bx(b"av1C", &config.extradata)),
                Codec::Hevc => (b"hvc1", bx(b"hvcC", &config.extradata)),
                Codec::Vp9 => (b"vp09", bx(b"vpcC", &config.extradata)),
                c => return Err(Error::Mux(format!("{c:?} is not a video codec"))),
            };
            v.extend_from_slice(&cfg);
            v.extend_from_slice(&colr(color));
            let mut pasp = Vec::new();
            put32(&mut pasp, &[1, 1]);
            v.extend_from_slice(&bx(b"pasp", &pasp));
            Ok(bx(entry, &v))
        }
        TrackInfo::Audio { config, sample_rate, channels } => {
            let mut v = vec![0u8; 6];
            v.extend_from_slice(&1u16.to_be_bytes());
            v.extend_from_slice(&[0; 8]);
            v.extend_from_slice(&channels.to_be_bytes());
            v.extend_from_slice(&16u16.to_be_bytes()); // sample size
            v.extend_from_slice(&[0; 4]);
            // 16.16 fixed point; rates above 65535 Hz are signalled in the codec config.
            put32(&mut v, &[(*sample_rate).min(0xFFFF) << 16]);
            match config.codec {
                Codec::Aac => {
                    v.extend_from_slice(&esds(tr, &config.extradata));
                    Ok(bx(b"mp4a", &v))
                }
                Codec::Opus => {
                    v.extend_from_slice(&bx(b"dOps", &config.extradata));
                    Ok(bx(b"Opus", &v))
                }
                c => Err(Error::Mux(format!("{c:?} is not an audio codec"))),
            }
        }
    }
}

/// `colr` (nclx): ISO/IEC 23091-2 code points.
fn colr(c: &ColorTags) -> Vec<u8> {
    let primaries: u16 = match c.primaries {
        Primaries::Bt709 => 1,
        Primaries::Bt601 => 6,
        Primaries::Bt2020 => 9,
    };
    let transfer: u16 = match c.transfer {
        Transfer::Bt709 => 1,
        Transfer::Srgb => 13,
        Transfer::Pq => 16,
        Transfer::Hlg => 18,
    };
    let matrix: u16 = match c.matrix {
        Matrix::Bt709 => 1,
        Matrix::Bt601 => 6,
        Matrix::Bt2020nc => 9,
    };
    let mut v = b"nclx".to_vec();
    for x in [primaries, transfer, matrix] {
        v.extend_from_slice(&x.to_be_bytes());
    }
    v.push(if c.range == Range::Full { 0x80 } else { 0 });
    bx(b"colr", &v)
}

/// `esds` for AAC: ES_Descriptor > DecoderConfigDescriptor > DecoderSpecificInfo
/// (the AudioSpecificConfig), plus SLConfigDescriptor.
fn esds(tr: &Track, asc: &[u8]) -> Vec<u8> {
    let total: u64 = tr.samples.iter().map(|s| s.size as u64).sum();
    let secs = tr.media_dur as f64 / tr.timescale as f64;
    let avg = if secs > 0.0 { (total as f64 * 8.0 / secs) as u32 } else { 0 };
    // Peak over any one-second window of samples.
    let mut max = 0u64;
    let (mut lo, mut bytes, mut t_lo) = (0usize, 0u64, 0u64);
    let mut t = 0u64;
    for (k, s) in tr.samples.iter().enumerate() {
        bytes += s.size as u64;
        t += tr.durs[k] as u64;
        while t - t_lo > tr.timescale as u64 && lo < k {
            bytes -= tr.samples[lo].size as u64;
            t_lo += tr.durs[lo] as u64;
            lo += 1;
        }
        max = max.max(bytes * 8);
    }
    let buffer = tr.samples.iter().map(|s| s.size).max().unwrap_or(0);

    let desc = |tag: u8, body: &[u8]| {
        let mut v = vec![tag];
        let n = body.len() as u32;
        // Four-byte length form, as most muxers write it.
        v.extend_from_slice(&[0x80 | (n >> 21) as u8 & 0x7F, 0x80 | (n >> 14) as u8 & 0x7F, 0x80 | (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]);
        v.extend_from_slice(body);
        v
    };
    let mut dcd = vec![0x40, 0x15]; // MPEG-4 audio; audio stream
    dcd.extend_from_slice(&buffer.to_be_bytes()[1..]);
    put32(&mut dcd, &[max.min(u32::MAX as u64) as u32, avg]);
    dcd.extend_from_slice(&desc(0x05, asc));
    let mut es = vec![0, 0, 0]; // ES_ID 0, flags 0
    es.extend_from_slice(&desc(0x04, &dcd));
    es.extend_from_slice(&desc(0x06, &[0x02]));
    full(b"esds", 0, 0, &desc(0x03, &es))
}

/// `udta`: iTunes-style metadata (`meta`/`ilst`) and Nero chapters (`chpl`).
fn udta(opts: &MuxOptions) -> Vec<u8> {
    let mut out = Vec::new();
    if !opts.metadata.is_empty() {
        let mut ilst = Vec::new();
        for (k, v) in &opts.metadata {
            let mut data = Vec::new();
            put32(&mut data, &[1, 0]); // UTF-8, default locale
            data.extend_from_slice(v.as_bytes());
            let data = bx(b"data", &data);
            match ilst_key(k) {
                Some(code) => ilst.extend_from_slice(&bx(&code, &data)),
                None => {
                    let mean = full(b"mean", 0, 0, b"com.apple.iTunes");
                    let name = full(b"name", 0, 0, k.as_bytes());
                    ilst.extend_from_slice(&bx(b"----", &[mean, name, data].concat()));
                }
            }
        }
        let mut hdlr = Vec::new();
        put32(&mut hdlr, &[0]);
        hdlr.extend_from_slice(b"mdirappl");
        hdlr.extend_from_slice(&[0; 9]);
        out.extend_from_slice(&full(b"meta", 0, 0, &[full(b"hdlr", 0, 0, &hdlr), bx(b"ilst", &ilst)].concat()));
    }
    if !opts.chapters.is_empty() {
        out.extend_from_slice(&chpl(&opts.chapters));
    }
    out
}

fn ilst_key(k: &str) -> Option<[u8; 4]> {
    let c = |s: &[u8; 3]| Some([0xA9, s[0], s[1], s[2]]);
    match k {
        "title" => c(b"nam"),
        "artist" => c(b"ART"),
        "album" => c(b"alb"),
        "comment" => c(b"cmt"),
        "date" | "year" => c(b"day"),
        "genre" => c(b"gen"),
        "composer" => c(b"wrt"),
        "encoder" => c(b"too"),
        "description" => Some(*b"desc"),
        "copyright" => Some(*b"cprt"),
        _ => None,
    }
}

fn chpl(chapters: &[Chapter]) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 0]; // reserved (version 1)
    v.push(chapters.len() as u8);
    for c in chapters {
        let start = (c.start.max(0.0) * 10_000_000.0).round() as u64; // 100 ns units
        v.extend_from_slice(&start.to_be_bytes());
        let title = truncate_utf8(&c.title, 255);
        v.push(title.len() as u8);
        v.extend_from_slice(title.as_bytes());
    }
    full(b"chpl", 1, 0, &v)
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_timescales() {
        assert_eq!(video_timescale(Rational { num: 30, den: 1 }), (15360, 512));
        assert_eq!(video_timescale(Rational { num: 30000, den: 1001 }), (30000, 1001));
        assert_eq!(video_timescale(Rational { num: 24, den: 1 }), (12288, 512));
        assert_eq!(video_timescale(Rational { num: 60, den: 1 }), (15360, 256));
    }

    #[test]
    fn run_length_groups_equal_neighbours() {
        assert_eq!(run_lengths([5, 5, 6, 5].into_iter()), vec![(2, 5), (1, 6), (1, 5)]);
    }

    #[test]
    fn utf8_truncation_keeps_whole_chars() {
        assert_eq!(truncate_utf8("ابج", 3), "ا");
    }
}
