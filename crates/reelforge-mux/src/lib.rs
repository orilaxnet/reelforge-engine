//! Muxers. v0.1: MP4 and MOV (ISO BMFF) with H.264/AV1/HEVC/VP9 video and AAC/Opus
//! audio, faststart, edit lists, chapters and metadata. Later: Matroska/WebM.
//!
//! - [`Muxer`]: packets in, a file out. Bytes depend only on the packets and options
//!   (no wall-clock times, no tool strings).
//! - [`write_segments`]: concatenate independently encoded segments of one stream
//!   without re-encoding (segment-parallel output).
//! - [`adts`]: AAC passthrough from an ADTS stream (what `ffmpeg -c:a aac -f adts`
//!   writes), so an externally encoded AAC track muxes as packets.
//! - [`annexb`]: H.264 Annex B to `avcC` + length-prefixed packets.
//! - [`remux_with_audio`]: the ffmpeg route for video files a backend muxed itself.
//!
//! Contract: INTERFACES.md.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod adts;
pub use reelforge_encode::annexb;
mod mp4;

use reelforge_encode::{CodecConfig, EncodedStream, Packet, Segment};
use reelforge_spec::{ColorTags, Container, Error, Rational, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

pub use mp4::CHUNK_SECONDS;

/// Describes one track at `finish`.
#[derive(Clone, Debug)]
pub enum TrackInfo {
    /// A video track; packet times are in frames (units of 1/fps).
    Video {
        /// Codec and its configuration record.
        config: CodecConfig,
        /// Coded width in pixels.
        width: u32,
        /// Coded height in pixels.
        height: u32,
        /// Frame rate; also the packets' time base.
        fps: Rational,
        /// Signalled in a `colr` (nclx) box.
        color: ColorTags,
    },
    /// An audio track; packet times are in samples (units of 1/sample_rate).
    Audio {
        /// Codec and its configuration record.
        config: CodecConfig,
        /// Samples per second; also the packets' time base.
        sample_rate: u32,
        /// Channel count.
        channels: u16,
    },
}

/// A chapter mark: written as a Nero `chpl` list, which ffmpeg/ffprobe and most
/// players read. At most 255 chapters; titles are cut to 255 bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    /// Start, seconds from the start of the movie.
    pub start: f64,
    /// Title (UTF-8).
    pub title: String,
}

/// File-level options.
#[derive(Clone, Debug, Default)]
pub struct MuxOptions {
    /// Move the index before the media data (MP4/MOV), via a rewrite at `finish`.
    pub faststart: bool,
    /// Key -> value, written as iTunes-style tags. Well-known keys (`title`, `artist`,
    /// `album`, `comment`, `date`, `genre`, `composer`, `encoder`, `description`,
    /// `copyright`) use their standard atoms; any other key is a freeform
    /// (`----`, `com.apple.iTunes`) tag under its own name.
    pub metadata: BTreeMap<String, String>,
    /// Chapter marks, ascending.
    pub chapters: Vec<Chapter>,
}

/// Writes packets to a container. Memory is the sample tables only; media data
/// streams to a temporary file next to the output and is laid out at `finish`
/// (tracks are interleaved in [`CHUNK_SECONDS`] chunks, whatever the arrival order).
/// Output bytes depend only on the packets and options (no wall-clock times).
///
/// Time model: pts 0 is the start of the movie. Samples presented before 0 (encoder
/// priming) are hidden by the edit list; a track whose first pts is later is
/// delayed by an empty edit.
pub struct Muxer {
    inner: mp4::Mp4Writer,
}

impl Muxer {
    /// `tracks` is the number of tracks; their `TrackInfo` (which needs the encoder's
    /// config, known only after the first packet) is given at `finish`.
    pub fn create(path: &Path, container: Container, tracks: usize, opts: MuxOptions) -> Result<Muxer> {
        match container {
            Container::Mp4 | Container::Mov => Ok(Muxer { inner: mp4::Mp4Writer::create(path, container, tracks, opts)? }),
            other => Err(Error::Unsupported(format!("container {other:?} in the built-in muxer"))),
        }
    }
    /// Packets of one track arrive in decode order (strictly increasing dts); tracks
    /// may interleave freely.
    pub fn write(&mut self, track: usize, packet: &Packet) -> Result<()> {
        self.inner.write(track, packet)
    }
    /// Write the file. On error the output may be incomplete; the temporary file is
    /// removed either way.
    pub fn finish(self, tracks: &[TrackInfo]) -> Result<()> {
        self.inner.finish(tracks)
    }
}

/// Write independently encoded segments of one stream to `track`, in order, and
/// return the stream's codec configuration. Checks that every segment has packets,
/// starts with a keyframe and carries the same configuration as the first
/// (otherwise the concatenation would not decode); decode order is checked by the
/// muxer.
pub fn write_segments<'a>(mux: &mut Muxer, track: usize, segments: impl IntoIterator<Item = &'a Segment>) -> Result<CodecConfig> {
    let mut config: Option<CodecConfig> = None;
    for seg in segments {
        let c = segment_config(seg)?;
        check_segment(config.as_ref(), c, seg)?;
        for p in &seg.packets {
            mux.write(track, p)?;
        }
        config.get_or_insert_with(|| c.clone());
    }
    config.ok_or_else(|| Error::Mux("no segments".into()))
}

/// The configuration of a segment encoded to packets.
pub fn segment_config(seg: &Segment) -> Result<&CodecConfig> {
    match &seg.stream {
        EncodedStream::Packets(c) => Ok(c),
        other => Err(Error::Mux(format!("segment {:?}: {other:?} cannot be concatenated", seg.frames))),
    }
}

/// The per-segment checks of [`write_segments`], for drivers that write segments
/// one at a time as they finish.
pub fn check_segment(previous: Option<&CodecConfig>, config: &CodecConfig, seg: &Segment) -> Result<()> {
    let first = seg.packets.first().ok_or_else(|| Error::Mux(format!("segment {:?} has no packets", seg.frames)))?;
    if !first.key {
        return Err(Error::Mux(format!("segment {:?} does not start with a keyframe", seg.frames)));
    }
    if let Some(p) = previous
        && p != config
    {
        return Err(Error::Mux(format!("segment {:?}: codec configuration differs from the first segment's", seg.frames)));
    }
    Ok(())
}

/// Copy `video` (a self-muxed file) and add an audio track: the ffmpeg route
/// (`ffmpeg -i video -i audio -c:v copy -c:a aac`), for backends that write their
/// own container. Audio already in AAC (`.aac`, `.m4a`) is copied, anything else is
/// encoded with ffmpeg's native AAC encoder (never fdk-aac). The audio is cut to
/// the video's length. Needs `ffmpeg` on `PATH` (or `$REELFORGE_FFMPEG`); it runs
/// as a separate process and is never linked. Output is bit-exact for equal inputs.
pub fn remux_with_audio(video: &Path, audio: &Path, out: &Path) -> Result<()> {
    remux_with_audio_opts(video, audio, out, None)
}

/// [`remux_with_audio`] with an AAC bitrate (bits per second) for encoded audio.
pub fn remux_with_audio_opts(video: &Path, audio: &Path, out: &Path, bitrate: Option<u32>) -> Result<()> {
    for p in [video, audio] {
        if !p.is_file() {
            return Err(Error::io(p, std::io::Error::new(std::io::ErrorKind::NotFound, "no such file")));
        }
    }
    let ext = audio.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let copy_audio = matches!(ext.as_deref(), Some("aac" | "m4a"));
    // Cut the audio input at the video's duration rather than with `-shortest`: ffmpeg
    // 4.2's `-shortest` ends the file when the video's last packet is muxed and drops
    // the audio still queued behind it (65 ms on a 36 s reel, 38 ms on a 2 s clip).
    let cut = mp4_duration(video)?;
    let mut cmd = Command::new(ffmpeg_path());
    cmd.args(["-nostdin", "-v", "error", "-y", "-i"]).arg(video);
    cmd.arg("-t").arg(format!("{cut:.6}"));
    // hound writes mono float WAVs with the speaker mask FL ("1 channels (FL)"), which
    // ffmpeg 4.2's AAC encoder rejects; label one- and two-channel WAVs explicitly.
    if ext.as_deref() == Some("wav") {
        match wav_channels(audio) {
            Some(1) => cmd.args(["-channel_layout", "mono"]),
            Some(2) => cmd.args(["-channel_layout", "stereo"]),
            _ => &mut cmd,
        };
    }
    cmd.arg("-i").arg(audio);
    cmd.args(["-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy", "-map_metadata", "0"]);
    if copy_audio {
        cmd.args(["-c:a", "copy"]);
    } else {
        cmd.args(["-c:a", "aac"]);
        if let Some(b) = bitrate {
            cmd.arg("-b:a").arg(b.to_string());
        }
    }
    cmd.args(["-fflags", "+bitexact", "-flags:v", "+bitexact", "-flags:a", "+bitexact", "-movflags", "+faststart"]).arg(out);
    let o = cmd.output().map_err(|e| Error::Mux(format!("cannot run ffmpeg ({}): {e}", ffmpeg_path())))?;
    if !o.status.success() {
        return Err(Error::Mux(format!("ffmpeg remux failed ({}): {}", o.status, String::from_utf8_lossy(&o.stderr).trim())));
    }
    Ok(())
}

/// Channel count from a RIFF/WAVE `fmt ` chunk, `None` if the header is not readable.
fn wav_channels(path: &Path) -> Option<u16> {
    use std::io::Read;
    let mut head = [0u8; 12];
    let mut f = std::fs::File::open(path).ok()?;
    f.read_exact(&mut head).ok()?;
    if &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    // Chunks are word-aligned; `fmt ` normally comes first, but skip others to be safe.
    for _ in 0..16 {
        let mut ch = [0u8; 8];
        f.read_exact(&mut ch).ok()?;
        let size = u32::from_le_bytes(ch[4..8].try_into().ok()?) as u64;
        if &ch[0..4] == b"fmt " {
            let mut fmt = [0u8; 4];
            f.read_exact(&mut fmt).ok()?;
            return Some(u16::from_le_bytes([fmt[2], fmt[3]]));
        }
        std::io::copy(&mut f.by_ref().take(size + (size & 1)), &mut std::io::sink()).ok()?;
    }
    None
}

/// Movie duration in seconds from an MP4/MOV file's `moov/mvhd` (edit lists included).
fn mp4_duration(path: &Path) -> Result<f64> {
    use std::io::{Read, Seek, SeekFrom};
    let bad = |msg: &str| Error::Mux(format!("{}: {msg}", path.display()));
    let mut f = std::fs::File::open(path).map_err(|e| Error::io(path, e))?;
    let len = f.metadata().map_err(|e| Error::io(path, e))?.len();
    // (start, end) of the box list being scanned: the file, then the `moov` payload.
    let (mut pos, mut end) = (0u64, len);
    let mut in_moov = false;
    while pos + 8 <= end {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(pos)).and_then(|_| f.read_exact(&mut h[..8])).map_err(|e| Error::io(path, e))?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        let mut head = 8;
        if size == 1 {
            f.read_exact(&mut h[8..16]).map_err(|e| Error::io(path, e))?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            head = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size < head || pos + size > end {
            return Err(bad("truncated box"));
        }
        pos += match (&h[4..8], in_moov) {
            (b"moov", false) => {
                (in_moov, end) = (true, pos + size);
                head
            }
            (b"mvhd", true) => {
                let mut b = [0u8; 32];
                let n = (size - head).min(32) as usize;
                f.read_exact(&mut b[..n]).map_err(|e| Error::io(path, e))?;
                let (scale, dur) = match b[0] {
                    0 if n >= 20 => (u32::from_be_bytes(b[12..16].try_into().unwrap()), u32::from_be_bytes(b[16..20].try_into().unwrap()) as u64),
                    1 if n >= 32 => (u32::from_be_bytes(b[20..24].try_into().unwrap()), u64::from_be_bytes(b[24..32].try_into().unwrap())),
                    _ => return Err(bad("bad mvhd")),
                };
                if scale == 0 {
                    return Err(bad("mvhd time scale 0"));
                }
                return Ok(dur as f64 / scale as f64);
            }
            _ => size,
        };
    }
    Err(bad("no moov/mvhd box"))
}

/// The ffmpeg executable: `$REELFORGE_FFMPEG`, else `ffmpeg`.
pub fn ffmpeg_path() -> String {
    std::env::var("REELFORGE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into())
}
