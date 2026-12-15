//! A clip that is decoded as it plays, instead of all at once before.
//!
//! A [`Clip`](crate::clip::Clip) is the whole file as PCM. That is right for a
//! sound effect, and wrong for a fourteen-minute music track: 44.1 kHz stereo
//! f32 is about 21 MB a minute, so that one track is 300 MB, and a crossfade
//! holds two. A streamed clip keeps about a second and a half of PCM instead,
//! in a ring a decoder thread keeps topped up from the file while the voice
//! reads from the other end.
//!
//! This module is the ring and the agreement between its two ends. The
//! decoder that fills it is in `decode` (it needs the codecs); the voice that
//! empties it is in `voice`. Like [`StreamRing`](crate::stream::StreamRing)
//! it is a fixed slice of atomics with two cursors: the audio callback never
//! waits on the decoder, never allocates, and never frees the ring.
//!
//! ## Seeking
//!
//! Only the decoder can move within the file, and only the voice knows where
//! it wants to be. The voice asks by bumping a generation number packed with
//! the frame it wants; the decoder seeks, then marks where in the ring that
//! generation's samples begin. Until the voice sees its own generation marked
//! it plays nothing and holds its place, so a seek never plays a stale
//! fragment of where it used to be. Starting a voice is a seek to its first
//! frame, so a sound resumed at 3:20 starts there without first decoding
//! from 0:00.
//!
//! ## Looping
//!
//! The decoder runs on past the end into the next pass while the loop is on,
//! so the wrap is as seamless as a decoded clip's: the ring simply carries
//! frame 0 after the last frame. The voice knows the length of a pass and
//! counts its position within it, so its idea of where the loop point is
//! matches a decoded clip's frame for frame.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

/// Interleaved samples a stream's ring holds. A power of two; at 48 kHz
/// stereo it is 1.4 s, which the decoder refills hundreds of times faster
/// than it drains.
pub const STREAM_RING_SAMPLES: usize = 1 << 17;

/// Frames the voice waits for before it starts (or resumes after a seek):
/// 43 ms at 48 kHz. Starting on the first few frames would leave the voice at
/// the mercy of the decoder's next wake-up; this much covers it.
pub const STREAM_PRIME_FRAMES: usize = 2048;

/// How many bits of the packed seek request carry the frame; the rest carry
/// the generation. 2^48 frames is about 186 years at 48 kHz.
const FRAME_BITS: u32 = 48;
const FRAME_MASK: u64 = (1 << FRAME_BITS) - 1;

/// The ring a decoder thread fills and a voice drains, plus the few numbers
/// the two ends tell each other. Shared by `Arc`; see the module docs.
pub struct ClipStream {
    buf: Box<[AtomicU32]>,
    mask: usize,
    /// Interleaved samples written / read so far. Wrapping counters.
    write: AtomicUsize,
    read: AtomicUsize,
    pub sample_rate: u32,
    /// 1 or 2: the decoder keeps a multichannel file's front pair, as a
    /// decoded clip does.
    pub channels: u16,
    /// Frames in one pass through the file, or 0 until the decoder knows.
    pass_frames: AtomicU64,
    /// Voice to decoder: `generation << 48 | frame`, the place it wants to be.
    seek: AtomicU64,
    /// Decoder to voice: which generation the samples from `gen_start` on
    /// belong to, and the frame they start at. `u32::MAX` = none yet.
    data_gen: AtomicU32,
    gen_start: AtomicUsize,
    gen_frame: AtomicU64,
    /// Voice to decoder: run on into the next pass at the end.
    looping: AtomicBool,
    /// Decoder to voice: the last sample of the file is in the ring and the
    /// loop is off, so nothing more is coming until a seek.
    ended: AtomicBool,
    /// Decoder to voice: the file could not be read. The voice ends.
    failed: AtomicBool,
    /// Voice to decoder: the voice is gone, so stop.
    closed: AtomicBool,
    /// Times the voice wanted a frame that had not been decoded yet.
    starved: AtomicU64,
    /// The most samples ever waiting in the ring at once.
    high_water: AtomicUsize,
}

impl ClipStream {
    /// A ring for a file of this rate and channel count, wanting to start at
    /// `start_frame`. `frames` is the length of one pass when the file's
    /// header says; the decoder fills it in otherwise.
    pub fn new(sample_rate: u32, channels: u16, frames: Option<u64>, start_frame: u64, looping: bool) -> Arc<Self> {
        Self::with_capacity(STREAM_RING_SAMPLES, sample_rate, channels, frames, start_frame, looping)
    }

    /// [`Self::new`] with a ring of at least `capacity` samples (a power of
    /// two, and a whole number of frames).
    pub fn with_capacity(
        capacity: usize,
        sample_rate: u32,
        channels: u16,
        frames: Option<u64>,
        start_frame: u64,
        looping: bool,
    ) -> Arc<Self> {
        let cap = capacity.next_power_of_two().max(8);
        Arc::new(Self {
            buf: (0..cap).map(|_| AtomicU32::new(0)).collect::<Vec<_>>().into_boxed_slice(),
            mask: cap - 1,
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            sample_rate,
            channels: channels.clamp(1, 2),
            pass_frames: AtomicU64::new(frames.unwrap_or(0)),
            seek: AtomicU64::new(start_frame & FRAME_MASK),
            data_gen: AtomicU32::new(u32::MAX),
            gen_start: AtomicUsize::new(0),
            gen_frame: AtomicU64::new(0),
            looping: AtomicBool::new(looping),
            ended: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            starved: AtomicU64::new(0),
            high_water: AtomicUsize::new(0),
        })
    }

    /// Bytes of PCM the ring holds when full: what a streamed clip costs in
    /// memory beyond its decoder.
    pub fn ring_bytes(&self) -> usize {
        self.buf.len() * std::mem::size_of::<u32>()
    }

    /// The most PCM, in bytes, that has ever been waiting in the ring.
    pub fn high_water_bytes(&self) -> usize {
        self.high_water.load(Ordering::Relaxed) * std::mem::size_of::<f32>()
    }

    /// Times the voice reached for a frame the decoder had not produced. A
    /// healthy stream reads 0.
    pub fn starved(&self) -> u64 {
        self.starved.load(Ordering::Relaxed)
    }

    /// Frames in one pass, once known.
    pub fn pass_frames(&self) -> Option<u64> {
        match self.pass_frames.load(Ordering::Acquire) {
            0 => None,
            n => Some(n),
        }
    }

    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// The decoder has put the file's last sample in and the loop is off.
    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Frames decoded and waiting to be played.
    pub fn buffered_frames(&self) -> usize {
        self.len() / self.channels as usize
    }

    fn len(&self) -> usize {
        self.write.load(Ordering::Acquire).wrapping_sub(self.read.load(Ordering::Acquire))
    }

    // ---- the decoder's end ---------------------------------------------------

    /// The place the voice wants to be, as `(generation, frame)`.
    pub fn wanted(&self) -> (u32, u64) {
        let s = self.seek.load(Ordering::Acquire);
        ((s >> FRAME_BITS) as u32, s & FRAME_MASK)
    }

    pub fn looping(&self) -> bool {
        self.looping.load(Ordering::Relaxed)
    }

    /// Room for this many more samples.
    pub fn free(&self) -> usize {
        self.buf.len() - self.len()
    }

    /// Everything written from here on is `generation`'s, starting at `frame`.
    /// Called after seeking and before writing the first of its samples.
    pub fn begin(&self, generation: u32, frame: u64) {
        self.ended.store(false, Ordering::Relaxed);
        self.gen_start.store(self.write.load(Ordering::Relaxed), Ordering::Relaxed);
        self.gen_frame.store(frame, Ordering::Relaxed);
        self.data_gen.store(generation, Ordering::Release);
    }

    /// Append interleaved samples. Takes as many as fit, a whole number of
    /// frames, and returns how many.
    pub fn push(&self, samples: &[f32]) -> usize {
        let ch = self.channels as usize;
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let held = w.wrapping_sub(r);
        let free = self.buf.len() - held;
        let take = samples.len().min(free) / ch * ch;
        for (i, s) in samples[..take].iter().enumerate() {
            self.buf[w.wrapping_add(i) & self.mask].store(s.to_bits(), Ordering::Relaxed);
        }
        self.write.store(w.wrapping_add(take), Ordering::Release);
        self.high_water.fetch_max(held + take, Ordering::Relaxed);
        take
    }

    /// The pass is this many frames long: learned at the end of the first.
    pub fn set_pass_frames(&self, frames: u64) {
        if frames > 0 {
            self.pass_frames.store(frames, Ordering::Release);
        }
    }

    /// The last sample is in and nothing more is coming until a seek.
    pub fn end(&self) {
        self.ended.store(true, Ordering::Release);
    }

    pub fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    // ---- the voice's end -----------------------------------------------------

    fn request(&self, generation: u32, frame: u64) {
        self.seek.store((generation as u64) << FRAME_BITS | (frame & FRAME_MASK), Ordering::Release);
    }

    fn set_looping(&self, on: bool) {
        self.looping.store(on, Ordering::Relaxed);
    }

    /// Where `generation`'s samples begin, once the decoder has marked them:
    /// `(ring position, first frame)`.
    fn marked(&self, generation: u32) -> Option<(usize, u64)> {
        if self.data_gen.load(Ordering::Acquire) != generation {
            return None;
        }
        Some((self.gen_start.load(Ordering::Relaxed), self.gen_frame.load(Ordering::Relaxed)))
    }

    fn pop_frame(&self) -> Option<[f32; 2]> {
        let ch = self.channels as usize;
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        if w.wrapping_sub(r) < ch {
            return None;
        }
        let l = f32::from_bits(self.buf[r & self.mask].load(Ordering::Relaxed));
        let rr = if ch > 1 { f32::from_bits(self.buf[r.wrapping_add(1) & self.mask].load(Ordering::Relaxed)) } else { l };
        self.read.store(r.wrapping_add(ch), Ordering::Release);
        Some([l, rr])
    }
}

/// What reading a frame from a stream came to.
pub(crate) enum Read {
    Frame(f32, f32),
    /// Past the last frame with the loop off: the voice is done.
    End,
    /// The decoder has not produced it yet. Hold the place and play nothing.
    Starved,
}

/// The voice's side of a [`ClipStream`]: its read position, the two frames
/// bracketing it, and the seek it is waiting on. Dropping it tells the
/// decoder to stop. The decoder holds the other reference to the ring until
/// it has seen that, so the ring is never freed on the audio thread.
pub struct StreamReader {
    stream: Arc<ClipStream>,
    /// The generation this voice wants; data from any other is skipped.
    generation: u32,
    /// Seen its generation marked and waited out the prime.
    ready: bool,
    /// The frame at `win`, and the one after it if it has been read.
    w0: [f32; 2],
    w1: Option<[f32; 2]>,
    /// Frame index (counted from the start of the stream's current
    /// generation's first pass, wrapping passes included) of `w0`.
    win: u64,
    /// The frame `win` starts from after the mark.
    origin: u64,
}

impl StreamReader {
    /// The voice's end of `stream`, starting where the stream was made to.
    pub fn new(stream: Arc<ClipStream>) -> Self {
        let (generation, origin) = stream.wanted();
        Self { stream, generation, ready: false, w0: [0.0; 2], w1: None, win: origin, origin }
    }

    pub fn stream(&self) -> &Arc<ClipStream> {
        &self.stream
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.stream.sample_rate
    }

    pub(crate) fn pass_frames(&self) -> Option<u64> {
        self.stream.pass_frames()
    }

    pub(crate) fn failed(&self) -> bool {
        self.stream.is_failed()
    }

    /// The first frame the voice reads from now: where it started, or its
    /// last seek. Its playhead starts here.
    pub(crate) fn origin(&self) -> u64 {
        self.origin
    }

    pub(crate) fn set_looping(&self, on: bool) {
        self.stream.set_looping(on);
    }

    /// Ask the decoder for `frame`, and wait for it.
    pub(crate) fn seek(&mut self, frame: u64) {
        self.generation = self.generation.wrapping_add(1) & 0xFFFF;
        self.stream.request(self.generation, frame);
        self.ready = false;
        self.w1 = None;
        self.win = frame;
        self.origin = frame;
    }

    /// Waiting for the decoder: its generation marked and primed. Skips the
    /// ring forward to where the generation starts, which discards whatever
    /// was decoded for an older place.
    fn prime(&mut self) -> bool {
        if self.ready {
            return true;
        }
        let Some((start, frame)) = self.stream.marked(self.generation) else { return false };
        let s = &self.stream;
        // Only the voice moves `read`, and the mark was the write position
        // when the decoder made it, so this only ever goes forward.
        if s.read.load(Ordering::Relaxed) != start {
            s.read.store(start, Ordering::Release);
        }
        let ch = s.channels as usize;
        let have = s.write.load(Ordering::Acquire).wrapping_sub(start) / ch;
        let enough = have >= STREAM_PRIME_FRAMES.min(s.buf.len() / ch / 2) || s.ended.load(Ordering::Acquire);
        if !enough {
            return false;
        }
        let Some(f) = s.pop_frame() else {
            // Ended with nothing in it: a seek past the end.
            self.ready = true;
            self.w0 = [0.0; 2];
            self.win = frame;
            self.w1 = None;
            return true;
        };
        self.w0 = f;
        self.w1 = None;
        self.win = frame;
        self.origin = frame;
        self.ready = true;
        true
    }

    fn next(&mut self) -> Option<[f32; 2]> {
        if self.w1.is_none() {
            self.w1 = self.stream.pop_frame();
        }
        self.w1
    }

    fn ended(&self) -> bool {
        self.stream.ended.load(Ordering::Acquire) && self.stream.len() == 0
    }

    /// The stereo frame at playhead `pos` (frames since the start of the
    /// stream, passes included), linearly interpolated exactly as
    /// [`Clip::sample_at`](crate::clip::Clip::sample_at) does for the same
    /// place in a decoded clip — including taking the last frame of a pass
    /// alone rather than leaning toward the first.
    pub(crate) fn frame_at(&mut self, pos: f64) -> Read {
        // Waiting for a start or a seek is not a shortfall: it is not counted.
        if !self.prime() {
            return Read::Starved;
        }
        let i0 = pos as u64;
        while self.win < i0 {
            match self.next() {
                Some(f) => {
                    self.w0 = f;
                    self.w1 = None;
                    self.win += 1;
                }
                None if self.ended() => return Read::End,
                None => {
                    self.stream.starved.fetch_add(1, Ordering::Relaxed);
                    return Read::Starved;
                }
            }
        }
        let [l0, r0] = self.w0;
        let last = match self.pass_frames() {
            Some(pass) => i0 % pass + 1 >= pass,
            None => false,
        };
        if last {
            return Read::Frame(l0, r0);
        }
        let Some([l1, r1]) = self.next() else {
            if self.ended() {
                return Read::Frame(l0, r0);
            }
            self.stream.starved.fetch_add(1, Ordering::Relaxed);
            return Read::Starved;
        };
        let frac = (pos - i0 as f64) as f32;
        Read::Frame(l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        self.stream.closed.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decoder stand-in: marks the generation the reader wants and writes
    /// frames counting up from its frame, `n` of them.
    fn feed(s: &ClipStream, n: usize) {
        let (g, frame) = s.wanted();
        s.begin(g, frame);
        let v: Vec<f32> = (0..n as u64).map(|i| (frame + i) as f32).collect();
        assert_eq!(s.push(&v), n);
    }

    #[test]
    fn a_reader_waits_for_its_prime_then_reads_in_order() {
        let s = ClipStream::with_capacity(8192, 48_000, 1, None, 0, false);
        let mut r = StreamReader::new(Arc::clone(&s));
        assert!(matches!(r.frame_at(0.0), Read::Starved), "nothing decoded yet");
        feed(&s, 100);
        assert!(matches!(r.frame_at(0.0), Read::Starved), "less than the prime is not a start");
        s.end();
        for i in 0..99 {
            match r.frame_at(i as f64 + 0.5) {
                Read::Frame(l, _) => assert_eq!(l, i as f32 + 0.5),
                _ => panic!("frame {i}"),
            }
        }
        assert!(matches!(r.frame_at(100.0), Read::End));
    }

    #[test]
    fn a_seek_skips_what_was_decoded_for_the_old_place() {
        let s = ClipStream::with_capacity(8192, 48_000, 1, None, 0, false);
        let mut r = StreamReader::new(Arc::clone(&s));
        feed(&s, 4000);
        assert!(matches!(r.frame_at(10.0), Read::Frame(l, _) if l == 10.0));
        r.seek(5000);
        assert!(matches!(r.frame_at(5000.0), Read::Starved), "the old place's samples are not played");
        feed(&s, 2048);
        assert!(matches!(r.frame_at(5000.0), Read::Frame(l, _) if l == 5000.0));
        assert!(matches!(r.frame_at(5001.0), Read::Frame(l, _) if l == 5001.0));
    }

    #[test]
    fn dropping_the_reader_tells_the_decoder() {
        let s = ClipStream::with_capacity(64, 48_000, 2, None, 0, false);
        drop(StreamReader::new(Arc::clone(&s)));
        assert!(s.is_closed());
    }
}
