//! Clip decoding via symphonia: wav / ogg-vorbis / mp3 / flac → f32 PCM.
//!
//! Two ways to get there, from the same packet loop so they cannot disagree
//! on a single sample:
//! - [`load_clip`] decodes the whole file once, on the control side, into a
//!   [`Clip`] the audio thread only ever reads.
//! - [`open_stream`] decodes a long file a piece at a time as it plays, on a
//!   thread of its own, into a [`ClipStream`] ring. [`load`] decides between
//!   the two by length ([`STREAM_ABOVE_SECS`]) unless told which.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
#[cfg(not(target_arch = "wasm32"))]
use symphonia::core::formats::{SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
#[cfg(not(target_arch = "wasm32"))]
use symphonia::core::units::Timestamp;

use crate::clip::Clip;
use crate::clip_stream::ClipStream;

/// Clips longer than this many seconds stream ([`LoadMode::Auto`]). A
/// minute of 48 kHz stereo is 23 MB decoded; sound effects and short loops
/// are far below it and stay decoded whole, where playing one twenty times
/// at once costs nothing more. Music is above it.
pub const STREAM_ABOVE_SECS: f64 = 60.0;

/// How [`load`] should hold a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadMode {
    /// Stream it if it is longer than [`STREAM_ABOVE_SECS`] and its length
    /// is known from its header; decode it whole otherwise.
    #[default]
    Auto,
    /// Always decode the whole file.
    Full,
    /// Always stream (where streaming is possible: see [`load`]).
    Stream,
}

/// What a streamed clip is, read from its header: enough to start a voice
/// on it with [`open_stream`] without touching the samples.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub path: PathBuf,
    pub sample_rate: u32,
    /// 1 or 2.
    pub channels: u16,
    /// Frames in the file, when its header says.
    pub frames: Option<u64>,
}

impl StreamInfo {
    pub fn duration_secs(&self) -> Option<f64> {
        self.frames.filter(|_| self.sample_rate > 0).map(|f| f as f64 / self.sample_rate as f64)
    }
}

/// A clip, decoded or ready to stream.
#[derive(Debug, Clone)]
pub enum Loaded {
    Clip(Clip),
    Stream(StreamInfo),
}

/// An open file: its demuxer, its decoder, and where in it the next decoded
/// frame is.
struct Decoding {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    sample_rate: u32,
    channels: u16,
    frames: Option<u64>,
    /// The track's timestamps per frame: `numer / denom * rate`. 1 for every
    /// audio format this engine opens, kept honest for any that is not.
    ts_per_frame: f64,
    /// Interleaved samples of the last packet, multichannel cut to a pair.
    pcm: Vec<f32>,
    scratch: Vec<f32>,
}

impl Decoding {
    fn open(source: Box<dyn MediaSource>, path: &Path) -> Result<Self, String> {
        let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| format!("unrecognized audio format {}: {e}", path.display()))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| format!("{}: no audio track", path.display()))?;
        let track_id = track.id;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| format!("{}: no audio codec parameters", path.display()))?
            .clone();
        let frames = track.num_frames;
        let sample_rate = params.sample_rate.unwrap_or(0);
        let channels = params.channels.as_ref().map_or(0, |c| c.count()).min(2) as u16;
        let ts_per_frame = match (track.time_base, sample_rate) {
            (Some(tb), sr) if sr > 0 => tb.denom.get() as f64 / (tb.numer.get() as f64 * sr as f64),
            _ => 1.0,
        };
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| format!("{}: unsupported codec: {e}", path.display()))?;
        Ok(Self {
            format,
            decoder,
            track_id,
            sample_rate,
            channels,
            frames,
            ts_per_frame,
            pcm: Vec::new(),
            scratch: Vec::new(),
        })
    }

    /// Decode the next packet into `self.pcm`. `Ok(None)` at the end of the
    /// file; otherwise the frame the packet starts at, when known.
    fn next_packet(&mut self, path: &Path) -> Result<Option<Option<u64>>, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(None),
                Err(e) => return Err(format!("{}: read error: {e}", path.display())),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let start_ts = packet.pts.get().saturating_add(packet.trim_start.get() as i64);
            let buf = match self.decoder.decode(&packet) {
                Ok(b) => b,
                // A corrupt packet shouldn't kill the whole clip.
                Err(SymError::DecodeError(_)) => continue,
                Err(e) => return Err(format!("{}: decode error: {e}", path.display())),
            };
            if buf.is_empty() {
                continue;
            }
            let spec = buf.spec();
            self.sample_rate = spec.rate();
            let src_channels = spec.channels().count();
            self.channels = src_channels.min(2) as u16;
            self.pcm.clear();
            if src_channels <= 2 {
                buf.copy_to_vec_interleaved(&mut self.pcm);
            } else {
                // Multichannel: keep the front pair.
                buf.copy_to_vec_interleaved(&mut self.scratch);
                self.pcm.extend(self.scratch.chunks_exact(src_channels).flat_map(|frame| [frame[0], frame[1]]));
            }
            let start = (start_ts >= 0).then(|| (start_ts as f64 / self.ts_per_frame).round() as u64);
            return Ok(Some(start));
        }
    }

    /// Move so the next packet holds `frame` (or starts just before it).
    #[cfg(not(target_arch = "wasm32"))]
    fn seek(&mut self, frame: u64) -> Result<(), String> {
        let ts = Timestamp::new((frame as f64 * self.ts_per_frame).round() as i64);
        self.format
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts, track_id: self.track_id })
            .map_err(|e| e.to_string())?;
        self.decoder.reset();
        Ok(())
    }
}

/// Open `path` for decoding through the engine's filesystem: the file on the
/// desktop, the bundle in a browser.
fn open_file(path: &Path) -> Result<Decoding, String> {
    let file = floptle_vfs::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    Decoding::open(Box::new(file), path)
}

/// Decode the rest of an open file into a clip.
fn decode_rest(mut d: Decoding, path: &Path) -> Result<Clip, String> {
    let mut samples: Vec<f32> = Vec::new();
    if let Some(f) = d.frames {
        samples.reserve(f as usize * d.channels.max(1) as usize);
    }
    while d.next_packet(path)?.is_some() {
        samples.extend_from_slice(&d.pcm);
    }
    if samples.is_empty() || d.sample_rate == 0 {
        return Err(format!("{}: decoded no audio", path.display()));
    }
    Ok(Clip { sample_rate: d.sample_rate, channels: d.channels.max(1), samples })
}

/// Decode an entire audio file into a clip. Sources with more than two
/// channels keep their front left/right pair.
pub fn load_clip(path: &Path) -> Result<Clip, String> {
    // The whole file, then decode from memory: a clip is read once and kept,
    // and the bytes are what a browser build can hand over.
    let bytes = floptle_vfs::read(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    decode_rest(Decoding::open(Box::new(Cursor::new(bytes)), path)?, path)
}

/// Whether this build can stream. A browser page has no threads to decode
/// on, so there every clip is decoded whole, as it always was.
pub const CAN_STREAM: bool = cfg!(not(target_arch = "wasm32"));

/// Read a clip for playing, whole or as a stream as `mode` asks. Deciding
/// [`LoadMode::Auto`] reads only the header; a clip it keeps whole is then
/// decoded from the same open file. Where [`CAN_STREAM`] is false every
/// mode decodes whole.
pub fn load(path: &Path, mode: LoadMode) -> Result<Loaded, String> {
    if !CAN_STREAM || mode == LoadMode::Full {
        return load_clip(path).map(Loaded::Clip);
    }
    let d = open_file(path)?;
    let long = match (d.frames, d.sample_rate) {
        (Some(f), sr) if sr > 0 => f as f64 / sr as f64 > STREAM_ABOVE_SECS,
        _ => false,
    };
    if mode == LoadMode::Stream || long {
        if d.sample_rate == 0 || d.channels == 0 {
            return Err(format!("{}: its header does not say its rate and channels, so it cannot stream", path.display()));
        }
        return Ok(Loaded::Stream(StreamInfo {
            path: path.to_path_buf(),
            sample_rate: d.sample_rate,
            channels: d.channels,
            frames: d.frames,
        }));
    }
    // Decoding the rest from the file reads it a piece at a time, where
    // `load_clip` reads it whole first; the samples are the same.
    decode_rest(d, path).map(Loaded::Clip)
}

/// How long the decoder sleeps when the ring is full or it is waiting: far
/// below the second and a half the ring holds.
#[cfg(not(target_arch = "wasm32"))]
const IDLE: std::time::Duration = std::time::Duration::from_millis(10);

/// Start streaming a clip: a ring for it, and a thread decoding into it
/// from `start_secs`. Hand the ring to
/// [`AudioEngine::play_streamed`](crate::engine::AudioEngine::play_streamed).
/// The thread ends on its own once the voice is gone.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_stream(info: &StreamInfo, start_secs: f32, looping: bool) -> Result<Arc<ClipStream>, String> {
    let mut start = (start_secs.max(0.0) as f64 * info.sample_rate as f64) as u64;
    if let Some(f) = info.frames {
        start = start.min(f);
    }
    let stream = ClipStream::new(info.sample_rate, info.channels, info.frames, start, looping);
    let feed = Arc::clone(&stream);
    let path = info.path.clone();
    std::thread::Builder::new()
        .name("floptle-audio-stream".into())
        .spawn(move || {
            let mut opener = |p: &Path| open_file(p);
            run_stream(&feed, &path, &mut opener);
        })
        .map_err(|e| format!("could not start a stream for {}: {e}", info.path.display()))?;
    Ok(stream)
}

/// A browser page has no thread to stream on; [`load`] never asks for one
/// there.
#[cfg(target_arch = "wasm32")]
pub fn open_stream(info: &StreamInfo, _start_secs: f32, _looping: bool) -> Result<Arc<ClipStream>, String> {
    Err(format!("{}: streaming needs a thread, and a browser page has none", info.path.display()))
}

/// The decoder thread's loop: follow the voice's seeks, keep the ring full,
/// run on into the next pass while the loop is on. Returns once it holds
/// the last reference to the ring, so the ring is freed here and never on
/// the audio thread.
#[cfg(not(target_arch = "wasm32"))]
fn run_stream(s: &Arc<ClipStream>, path: &Path, open: &mut dyn FnMut(&Path) -> Result<Decoding, String>) {
    let mut feeder = Feeder { d: None, generation: None, frame: 0, pending: Vec::new(), at: 0, pass_done: false };
    loop {
        if Arc::strong_count(s) == 1 {
            return;
        }
        if s.is_closed() || s.is_failed() {
            std::thread::sleep(IDLE);
            continue;
        }
        match feeder.step(s, path, open) {
            Ok(true) => {}
            Ok(false) => std::thread::sleep(IDLE),
            Err(e) => {
                log::warn!("audio: {e}");
                s.fail();
            }
        }
    }
}

/// The decoder's side of one stream.
#[cfg(not(target_arch = "wasm32"))]
struct Feeder {
    d: Option<Decoding>,
    /// The generation it is decoding for.
    generation: Option<u32>,
    /// The frame (within the pass) of the next sample to come out of
    /// `pending[at..]`'s end — i.e. of the next packet's first frame.
    frame: u64,
    /// Decoded samples not yet in the ring, from `at`.
    pending: Vec<f32>,
    at: usize,
    /// Reached the end of the file and the loop was off.
    pass_done: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Feeder {
    /// Do one piece of work. `Ok(false)` when there was nothing to do (the
    /// ring is full, or the file is done), so the caller can sleep.
    fn step(&mut self, s: &ClipStream, path: &Path, open: &mut dyn FnMut(&Path) -> Result<Decoding, String>) -> Result<bool, String> {
        let (want, frame) = s.wanted();
        if self.generation != Some(want) {
            // Marked first: the end of the file may be what `goto` finds,
            // and that has to be said about this generation, not the last.
            s.begin(want, frame);
            self.generation = Some(want);
            self.goto(s, path, frame, open)?;
        }
        // What is decoded and waiting goes in first.
        if self.at < self.pending.len() {
            let n = s.push(&self.pending[self.at..]);
            self.at += n;
            return Ok(n > 0);
        }
        if self.pass_done {
            if !s.looping() {
                return Ok(false);
            }
            // The loop was turned on after the end: carry on into a pass.
            self.restart(path, open)?;
        }
        let d = self.d.as_mut().ok_or("no decoder")?;
        match d.next_packet(path)? {
            Some(_) => {
                self.pending.clear();
                self.pending.extend_from_slice(&d.pcm);
                self.at = 0;
                self.frame += (self.pending.len() / s.channels.max(1) as usize) as u64;
                Ok(true)
            }
            None => {
                // One whole pass is now known to be this long, whatever the
                // header said, when the decoding started at the top.
                if s.pass_frames().is_none() {
                    s.set_pass_frames(self.frame);
                }
                if s.looping() {
                    self.restart(path, open)?;
                    Ok(true)
                } else {
                    self.pass_done = true;
                    s.end();
                    Ok(false)
                }
            }
        }
    }

    /// Start the file over for the next pass. Opened afresh rather than
    /// sought to 0, so every pass decodes exactly as the first did: a codec
    /// that primes itself from the packets before (Vorbis, MP3) would give a
    /// slightly different first packet after a seek.
    fn restart(&mut self, path: &Path, open: &mut dyn FnMut(&Path) -> Result<Decoding, String>) -> Result<(), String> {
        self.d = Some(open(path)?);
        self.frame = 0;
        self.pass_done = false;
        Ok(())
    }

    /// Put the decoder at `frame`, with what comes before it in its first
    /// packet trimmed off, so the next sample out is exactly that frame.
    fn goto(&mut self, s: &ClipStream, path: &Path, frame: u64, open: &mut dyn FnMut(&Path) -> Result<Decoding, String>) -> Result<(), String> {
        self.pending.clear();
        self.at = 0;
        self.restart(path, open)?;
        if frame == 0 {
            return Ok(());
        }
        let d = self.d.as_mut().ok_or("no decoder")?;
        // An accurate seek lands on a packet at or before the frame. A format
        // that cannot seek is read from the top instead: slower, the same
        // samples.
        let sought = d.seek(frame).is_ok();
        if !sought {
            self.restart(path, open)?;
        }
        let ch = s.channels.max(1) as usize;
        let d = self.d.as_mut().ok_or("no decoder")?;
        let mut at = 0u64;
        let mut first = true;
        loop {
            let Some(start) = d.next_packet(path)? else {
                // Past the end: nothing to play from here.
                self.frame = at;
                self.pass_done = !s.looping();
                if self.pass_done {
                    s.end();
                }
                return Ok(());
            };
            if first && sought {
                at = start.unwrap_or(0);
            }
            first = false;
            let n = (d.pcm.len() / ch) as u64;
            if at + n > frame {
                let skip = frame.saturating_sub(at) as usize * ch;
                self.pending.clear();
                self.pending.extend_from_slice(&d.pcm[skip.min(d.pcm.len())..]);
                self.frame = at + n;
                return Ok(());
            }
            at += n;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    /// Minimal 16-bit PCM WAV writer for the test fixture.
    fn write_wav(path: &Path, sample_rate: u32, samples: &[i16]) {
        write_wav_ch(path, sample_rate, 1, samples);
    }

    /// The same, with `channels` interleaved.
    pub(crate) fn write_wav_ch(path: &Path, sample_rate: u32, channels: u16, samples: &[i16]) {
        let mut bytes = Vec::with_capacity(44 + samples.len() * 2);
        let data_len = (samples.len() * 2) as u32;
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2 * channels as u32).to_le_bytes());
        bytes.extend_from_slice(&(2 * channels).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        File::create(path).unwrap().write_all(&bytes).unwrap();
    }

    /// A temp file for one test, in a folder of this process's own.
    pub(crate) fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("floptle-audio-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    /// `secs` of a stereo signal that never repeats a frame: a slow sweep on
    /// the left, a different one on the right, so a frame out of place, a
    /// dropped frame or a doubled one shows as a mismatch.
    pub(crate) fn long_wav(name: &str, sample_rate: u32, secs: f32) -> std::path::PathBuf {
        let n = (sample_rate as f32 * secs) as usize;
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f32 / sample_rate as f32;
            v.push(((std::f32::consts::TAU * (200.0 + 3.0 * t) * t).sin() * 12_000.0) as i16);
            v.push(((i * 7919 % 65_521) as i32 - 32_760) as i16 / 3);
        }
        let path = temp(name);
        write_wav_ch(&path, sample_rate, 2, &v);
        path
    }

    pub(crate) fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
    }

    /// Read a stream the way a voice does, one frame per step at its own
    /// rate, until it ends or `frames` have been read; waiting (never
    /// skipping) when the decoder is behind.
    pub(crate) fn drain(stream: &Arc<ClipStream>, frames: usize, seek_at: Option<(usize, u64)>) -> Vec<f32> {
        use crate::clip_stream::{Read, StreamReader};
        let mut r = StreamReader::new(Arc::clone(stream));
        let mut pos = r.origin() as f64;
        let mut out = Vec::new();
        let t = std::time::Instant::now();
        while out.len() / 2 < frames {
            if let Some((at, to)) = seek_at
                && out.len() / 2 == at
                && pos as u64 != to
            {
                r.seek(to);
                pos = to as f64;
            }
            match r.frame_at(pos) {
                Read::Frame(l, rr) => {
                    out.push(l);
                    out.push(rr);
                    pos += 1.0;
                }
                Read::End => break,
                Read::Starved => {
                    assert!(t.elapsed() < std::time::Duration::from_secs(20), "the decoder stalled");
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            }
        }
        out
    }

    /// The whole clip, as stereo frames, the way `sample_at` reads it.
    fn stereo(c: &Clip) -> Vec<f32> {
        (0..c.frames()).flat_map(|i| { let (l, r) = c.sample_at(i as f64); [l, r] }).collect()
    }

    fn info(path: &Path) -> StreamInfo {
        match load(path, LoadMode::Stream).unwrap() {
            Loaded::Stream(i) => i,
            Loaded::Clip(_) => panic!("asked to stream, got a clip"),
        }
    }

    fn first_mismatch(a: &[f32], b: &[f32]) -> Option<usize> {
        a.iter().zip(b).position(|(x, y)| x != y).or((a.len() != b.len()).then_some(a.len().min(b.len())))
    }

    /// **A long clip streams by itself, in bounded memory, and plays the
    /// same samples the whole decode holds.** Ninety seconds of 48 kHz
    /// stereo is past the threshold, so `load` hands back a stream, not a
    /// clip. Read through, the stream is the decoded clip sample for sample,
    /// and the ring never held more than its fixed size: about a twentieth
    /// of the clip.
    #[test]
    fn a_long_clip_streams_in_bounded_memory_and_matches_the_whole_decode() {
        let path = long_wav("ninety.wav", 48_000, 90.0);
        let whole = load_clip(&path).unwrap();
        let Loaded::Stream(info) = load(&path, LoadMode::Auto).unwrap() else {
            panic!("a 90 s clip was decoded whole");
        };
        assert_eq!(info.frames, Some(whole.frames() as u64));
        let short = long_wav("short.wav", 48_000, 2.0);
        assert!(matches!(load(&short, LoadMode::Auto).unwrap(), Loaded::Clip(_)), "a short clip streamed");
        assert!(matches!(load(&path, LoadMode::Full).unwrap(), Loaded::Clip(_)), "Full streamed");

        let s = open_stream(&info, 0.0, false).unwrap();
        let got = drain(&s, usize::MAX, None);
        let want = stereo(&whole);
        assert_eq!(first_mismatch(&got, &want), None, "the stream differs from the whole decode");
        let clip_bytes = whole.samples.len() * 4;
        floptle_say::say!(
            "90 s stereo 48 kHz: whole decode {:.1} MB, stream ring {:.2} MB (held at most {:.2} MB)",
            clip_bytes as f64 / 1e6,
            s.ring_bytes() as f64 / 1e6,
            s.high_water_bytes() as f64 / 1e6
        );
        assert!(s.high_water_bytes() <= s.ring_bytes());
        assert!(s.ring_bytes() * 20 < clip_bytes, "the ring is not small next to the clip");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&short);
    }

    /// **An Ogg Vorbis file streams to the same samples as its whole
    /// decode**, start to end, and from a seek in the middle.
    #[test]
    fn an_ogg_streams_to_the_same_samples_as_its_whole_decode() {
        let path = fixture("two_tones.ogg");
        let whole = load_clip(&path).unwrap();
        let want = stereo(&whole);
        let s = open_stream(&info(&path), 0.0, false).unwrap();
        let got = drain(&s, usize::MAX, None);
        assert_eq!(first_mismatch(&got, &want), None, "ogg stream vs whole decode");

        // Resumed at 1.5 s, as a game does when the player comes back.
        let at = (1.5 * whole.sample_rate as f64) as usize;
        let s = open_stream(&info(&path), 1.5, false).unwrap();
        let got = drain(&s, usize::MAX, None);
        assert_eq!(first_mismatch(&got, &want[at * 2..]), None, "ogg resumed at 1.5 s");
    }

    /// **A stream starts where it is asked to and seeks while playing**:
    /// opened at 40 s it reads exactly the clip from 40 s on; seeked back to
    /// 3 s partway through, it reads exactly the clip from 3 s.
    #[test]
    fn a_stream_resumes_and_seeks_to_the_exact_frame() {
        let path = long_wav("seek.wav", 44_100, 70.0);
        let whole = stereo(&load_clip(&path).unwrap());
        let s = open_stream(&info(&path), 40.0, false).unwrap();
        let got = drain(&s, 44_100, None);
        let at = 40 * 44_100;
        assert_eq!(first_mismatch(&got, &whole[at * 2..at * 2 + got.len()]), None, "resumed at 40 s");

        let s = open_stream(&info(&path), 0.0, false).unwrap();
        let to = 3 * 44_100 + 17;
        let got = drain(&s, 30_000, Some((10_000, to as u64)));
        assert_eq!(first_mismatch(&got[..20_000], &whole[..20_000]), None, "before the seek");
        assert_eq!(first_mismatch(&got[20_000..], &whole[to * 2..to * 2 + got.len() - 20_000]), None, "after the seek");
        let _ = std::fs::remove_file(&path);
    }

    /// **A looping stream wraps at the same frame as the decoded clip**,
    /// with nothing dropped or added at the seam, pass after pass.
    #[test]
    fn a_looping_stream_wraps_exactly_where_the_clip_does() {
        for path in [fixture("two_tones.ogg"), long_wav("loop.wav", 22_050, 3.0)] {
            let whole = stereo(&load_clip(&path).unwrap());
            let s = open_stream(&info(&path), 0.0, true).unwrap();
            let frames = whole.len() / 2;
            let got = drain(&s, frames * 2 + frames / 2, None);
            for pass in 0..2 {
                let a = pass * frames * 2;
                assert_eq!(first_mismatch(&got[a..a + frames * 2], &whole), None, "{} pass {pass}", path.display());
            }
            assert_eq!(first_mismatch(&got[frames * 4..], &whole[..got.len() - frames * 4]), None, "third pass");
        }
    }

    /// **A stream reads from a game's packed bundle**, the way a browser
    /// build's filesystem holds every file: the bytes come out of the pack,
    /// not off a disk, and play the same samples.
    #[test]
    fn a_stream_reads_from_a_packed_bundle() {
        let ogg = std::fs::read(fixture("two_tones.ogg")).unwrap();
        let bundle = Arc::new(floptle_vfs::Bundle::parse(floptle_vfs::pack([("audio/music.ogg", ogg.as_slice())])).unwrap());
        let key = Path::new("audio/music.ogg");
        let open_packed = {
            let bundle = Arc::clone(&bundle);
            move |p: &Path| {
                let bytes = bundle.get(&p.to_string_lossy()).ok_or("not in the pack")?.into_owned();
                Decoding::open(Box::new(Cursor::new(bytes)), p)
            }
        };
        let d = open_packed(key).unwrap();
        let s = ClipStream::new(d.sample_rate, d.channels, d.frames, 0, false);
        let feed = Arc::clone(&s);
        let t = std::thread::spawn(move || {
            let mut open = open_packed;
            run_stream(&feed, Path::new("audio/music.ogg"), &mut open);
        });
        let got = drain(&s, usize::MAX, None);
        let whole = stereo(&load_clip(&fixture("two_tones.ogg")).unwrap());
        assert_eq!(first_mismatch(&got, &whole), None, "packed stream vs whole decode");
        drop(s);
        t.join().unwrap();
    }

    /// **The decoder thread lets go once the voice does**, so a stream never
    /// outlives its sound, and the last reference to the ring is the
    /// thread's: it is freed there, not on the audio thread.
    #[test]
    fn the_decoder_ends_when_its_voice_is_gone() {
        let path = fixture("two_tones.ogg");
        let s = open_stream(&info(&path), 0.0, true).unwrap();
        let weak = Arc::downgrade(&s);
        let _ = drain(&s, 1000, None);
        drop(s);
        let t = std::time::Instant::now();
        while weak.strong_count() > 0 {
            assert!(t.elapsed() < std::time::Duration::from_secs(2), "the decoder thread never let go");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// **A stream is ready in a few milliseconds**: from the call to the
    /// voice having its first block of samples. Printed for the record; the
    /// bound is loose so a loaded machine does not fail it.
    #[test]
    fn a_stream_starts_quickly() {
        let path = long_wav("start.wav", 48_000, 61.0);
        let info = info(&path);
        let t = std::time::Instant::now();
        let s = open_stream(&info, 30.0, false).unwrap();
        let _ = drain(&s, 1, None);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        floptle_say::say!("stream start to first frame: {ms:.2} ms");
        assert!(ms < 500.0, "{ms} ms to start a stream");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn decodes_wav() {
        let dir = std::env::temp_dir().join("floptle-audio-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tone.wav");
        let sr = 22_050u32;
        let src: Vec<i16> = (0..sr / 10)
            .map(|i| ((std::f32::consts::TAU * 440.0 * i as f32 / sr as f32).sin() * 12_000.0) as i16)
            .collect();
        write_wav(&path, sr, &src);

        let clip = load_clip(&path).expect("wav should decode");
        assert_eq!(clip.sample_rate, sr);
        assert_eq!(clip.channels, 1);
        assert_eq!(clip.frames(), src.len());
        assert!(clip.samples.iter().any(|s| s.abs() > 0.3), "signal lost in decode");
    }
}
