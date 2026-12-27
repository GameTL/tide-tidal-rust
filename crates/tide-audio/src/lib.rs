//! Symphonia decoder feeding a cpal (CoreAudio) output stream.
//!
//! The decoder thread keeps ~1.5 s of interleaved stereo samples buffered at the
//! device rate. Track boundaries are marked by sample index so that the output
//! callback switches "current track" exactly when the first sample of the next
//! track is played, which is what makes gapless transitions sample-accurate.
//! With crossfade on, the decoder holds back the last seconds of a track and
//! blends them with the opening of the next before they enter the queue.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;
use thiserror::Error;

use rt_lock::RtMutex;

pub mod eq;
#[cfg(test)]
mod hardware_tests;
mod physical;
mod rt_lock;
mod upsample;
pub use eq::{Band, BandKind, EqChain, EqProfile};
use upsample::Upsampler;

/// Open cache file while DASH segments are still being appended.
/// Reports `is_seekable() == false` and `byte_len() == None` so Symphonia's ISO-MP4
/// demuxer streams incrementally across appended `moof`+`mdat` fragments without
/// requiring a fixed end-of-file length up front (`IsoMp4Reader::try_new` returns
/// `SeekErrorKind::Unseekable` when `is_seekable() && byte_len().is_none()`).
struct GrowingFile {
    file: tide_vault::Reader,
}

impl Read for GrowingFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Seek for GrowingFile {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "growing cache file is stream-only",
        ))
    }
}

impl MediaSource for GrowingFile {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// A finished cache file, decrypted as it is read.
struct WholeFile {
    file: tide_vault::Reader,
}

impl Read for WholeFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Seek for WholeFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

impl MediaSource for WholeFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.file.byte_len()
    }
}

#[derive(Error, Debug)]
pub enum AudioError {
    #[error("Device error: {0}")]
    Device(String),
    #[error("Stream error: {0}")]
    Stream(String),
    #[error("Decoder error: {0}")]
    Decoder(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("No tracks found in media file")]
    NoTrack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Stopped,
    Playing,
    Paused,
}

#[derive(Debug, Clone)]
pub struct TrackQueueItem {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub file_path: PathBuf,
    pub duration: Duration,
    /// TIDAL's loudness measurements, when known.
    pub loudness: Option<Loudness>,
}

/// Loudness every track is brought to when normalisation is on (TIDAL's own level).
pub const TARGET_LUFS: f32 = -14.0;
/// TIDAL's ReplayGain values are relative to −18 LUFS (ReplayGain 2.0): a
/// typical loud master at −8 LUFS comes with about −10 dB.
const REFERENCE_LUFS: f32 = -18.0;

/// A track's ReplayGain (dB) and peak amplitude (1.0 = full scale), and its album's.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Loudness {
    pub track_gain_db: f32,
    pub track_peak: f32,
    pub album_gain_db: f32,
    pub album_peak: f32,
}

impl Loudness {
    /// Gain and peak of the album, or of the track (also when the album's are unknown).
    fn pick(&self, album: bool) -> (f32, f32) {
        if album && self.album_peak > 0.0 {
            (self.album_gain_db, self.album_peak)
        } else {
            (self.track_gain_db, self.track_peak)
        }
    }

    /// Integrated loudness in LUFS.
    pub fn lufs(&self, album: bool) -> f32 {
        REFERENCE_LUFS - self.pick(album).0
    }

    /// Gain in dB that brings it to [`TARGET_LUFS`], held down where the peak would clip.
    pub fn gain_db(&self, album: bool) -> f32 {
        let (gain, peak) = self.pick(album);
        let headroom = if peak > 0.0 {
            -20.0 * peak.log10()
        } else {
            f32::INFINITY
        };
        (gain + TARGET_LUFS - REFERENCE_LUFS).min(headroom)
    }
}

/// Volume normalisation: off, or following each track's or each album's loudness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Normalization {
    Off = 0,
    Track = 1,
    Album = 2,
}

impl Normalization {
    fn from_u32(n: u32) -> Self {
        match n {
            1 => Self::Track,
            2 => Self::Album,
            _ => Self::Off,
        }
    }

    /// Linear gain for a track with these measurements (1.0 when off or unknown).
    fn gain(self, loudness: Option<Loudness>) -> f32 {
        match (self, loudness) {
            (Self::Off, _) | (_, None) => 1.0,
            (mode, Some(l)) => 10f32.powf(l.gain_db(mode == Self::Album) / 20.0),
        }
    }
}

/// Blend `incoming` into `out`, which holds the outgoing track's last
/// seconds (interleaved stereo): an equal-power fade, so the level holds
/// steady through the middle. Missing incoming samples count as silence.
fn crossfade(out: &mut [f32], incoming: &[f32]) {
    let frames = out.len() / 2;
    for (f, pair) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let t = (f as f32 + 0.5) / frames as f32 * std::f32::consts::FRAC_PI_2;
        let (fade_out, fade_in) = (t.cos(), t.sin());
        for (c, sample) in pair.iter_mut().enumerate() {
            let next = incoming.get(f * 2 + c).copied().unwrap_or(0.0);
            *sample = *sample * fade_out + next * fade_in;
        }
    }
}

/// Source format of the track that is currently audible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FormatInfo {
    pub bits_per_sample: u32,
    pub sample_rate: u32,
    /// Average bitrate of the source file in kbps, measured from its size on
    /// disk and the track duration. 0 while unknown (file still downloading).
    pub bitrate_kbps: u32,
}

impl FormatInfo {
    /// The compressed bitrate never decides whether to switch the DAC.
    pub fn same_pcm(self, other: Self) -> bool {
        self.sample_rate == other.sample_rate && self.bits_per_sample == other.bits_per_sample
    }
}

/// How the output device is connected, which decides whether TIDE may
/// re-clock it to the track's sample rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    BuiltIn,
    Usb,
    Bluetooth,
    Hdmi,
    /// AirPlay and other network outputs.
    Network,
    /// Other wired connections (Thunderbolt, FireWire, PCI, S/PDIF, line).
    Wired,
    /// Aggregate or virtual devices (loopback drivers, multi-output).
    Virtual,
    Unknown,
}

impl OutputKind {
    /// Wireless and virtual outputs run at a rate of their own choosing;
    /// re-clocking them is pointless (the link re-encodes the audio) and can
    /// drop the connection.
    pub fn allows_rate_matching(self) -> bool {
        !matches!(
            self,
            OutputKind::Bluetooth | OutputKind::Network | OutputKind::Virtual
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            OutputKind::BuiltIn => "Built-in",
            OutputKind::Usb => "USB",
            OutputKind::Bluetooth => "Bluetooth",
            OutputKind::Hdmi => "HDMI / DisplayPort",
            OutputKind::Network => "AirPlay / network",
            OutputKind::Wired => "Wired",
            OutputKind::Virtual => "Virtual device",
            OutputKind::Unknown => "Output",
        }
    }
}

/// The device audio is being sent to right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    pub id: String,
    pub name: String,
    pub kind: OutputKind,
    /// Rate the device is running at.
    pub sample_rate: u32,
    /// Standard rates the device can be switched to.
    pub supported_rates: Vec<u32>,
    /// Bits per sample the device takes (its physical format). 0 when unknown.
    pub bit_depth: u32,
    /// Depths the device offers at this rate, ascending.
    pub supported_depths: Vec<u32>,
}

impl OutputInfo {
    /// Silence to play at a new format before the music, for a DAC that
    /// reports it before its clock has locked.
    fn settle_ms(&self) -> u64 {
        // Measured on a MacBook Pro's speakers: CoreAudio spends ~285 ms
        // re-clocking, and then the clock is true to within 15 µs from the
        // first cycle on. A few blocks confirm it. Others (the headphone
        // jack included) are unmeasured and keep the longer wait.
        if self.id.ends_with("BuiltInSpeakerDevice") {
            30
        } else {
            100
        }
    }
}

impl Default for OutputInfo {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "System Default".into(),
            kind: OutputKind::Unknown,
            sample_rate: 48_000,
            supported_rates: Vec::new(),
            bit_depth: 0,
            supported_depths: Vec::new(),
        }
    }
}

const STANDARD_RATES: [u32; 8] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];

/// Largest integer downsample we handle with the HCF (box-average) path.
/// 384 kHz → 48 kHz and 352.8 kHz → 44.1 kHz are both ÷8.
const MAX_HCF_DECIM: usize = 8;

const NONE: u64 = u64::MAX;

/// Highest common factor. Reduces a resampling ratio `from:to` to lowest terms.
fn hcf(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Integer downsample factor `M` when `from/to` reduces to `M:1` via HCF.
/// `Some(2)` for 88.2→44.1 and 96→48; `None` for cross-family rates like 96→44.1.
fn downsample_factor(from: u32, to: u32) -> Option<u32> {
    if from <= to || to == 0 {
        return None;
    }
    let g = hcf(from, to);
    let upsample = to / g;
    let downsample = from / g;
    (upsample == 1 && downsample > 1 && downsample as usize <= MAX_HCF_DECIM).then_some(downsample)
}

/// Rate the device should run at for `source`. Native if the device has it;
/// otherwise the highest supported integer-divisor (HCF) rate, so 96 kHz plays
/// at 48 kHz rather than being interpolated down to 44.1 kHz.
fn pick_output_rate(source: u32, supported: &[u32], current: u32) -> u32 {
    if supported.contains(&source) {
        return source;
    }
    supported
        .iter()
        .copied()
        .filter(|&rate| downsample_factor(source, rate).is_some())
        .max()
        .unwrap_or(current)
}

fn push_box_average(frames: &[[f32; 2]], out: &mut Vec<f32>) {
    let n = frames.len() as f32;
    let mut l = 0.0;
    let mut r = 0.0;
    for frame in frames {
        l += frame[0];
        r += frame[1];
    }
    out.push(l / n);
    out.push(r / n);
}

/// Samples (not frames) kept decoded ahead of the output callback.
const BUFFER_AHEAD_SECS: f32 = 1.5;

/// Body of the first child box `kind` inside an ISO-BMFF container body.
fn mp4_child<'a>(mut data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    while data.len() >= 8 {
        let size = u32::from_be_bytes(data[0..4].try_into().ok()?) as usize;
        if size < 8 || size > data.len() {
            return None;
        }
        if &data[4..8] == kind {
            return Some(&data[8..size]);
        }
        data = &data[size..];
    }
    None
}

/// `baseMediaDecodeTime` of the first `moof` in a fragmented MP4, in track
/// timescale units. A playable `.tmp` built from a mid-track DASH block starts
/// there, while Symphonia numbers its packets from 0 regardless.
fn first_fragment_decode_time(path: &Path) -> Option<u64> {
    let mut file = tide_vault::Reader::open(path).ok()?;
    let mut pos = 0u64;
    for _ in 0..64 {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr).ok()?;
        let mut size = u64::from(u32::from_be_bytes(hdr[0..4].try_into().ok()?));
        let mut header = 8u64;
        if size == 1 {
            let mut large = [0u8; 8];
            file.read_exact(&mut large).ok()?;
            size = u64::from_be_bytes(large);
            header = 16;
        }
        if size < header {
            return None;
        }
        match &hdr[4..8] {
            b"moof" => {
                let len = usize::try_from(size - header)
                    .ok()
                    .filter(|&n| n <= 1 << 20)?;
                let mut body = vec![0u8; len];
                file.read_exact(&mut body).ok()?;
                let traf = mp4_child(&body, b"traf")?;
                let tfdt = mp4_child(traf, b"tfdt")?;
                return match tfdt.first()? {
                    1 => Some(u64::from_be_bytes(tfdt.get(4..12)?.try_into().ok()?)),
                    _ => Some(u64::from(u32::from_be_bytes(
                        tfdt.get(4..8)?.try_into().ok()?,
                    ))),
                };
            }
            // Media before any fragment: not a fragmented file.
            b"mdat" => return None,
            _ => pos = pos.checked_add(size)?,
        }
    }
    None
}

/// Identity of the file behind `path`, to notice a `.tmp` replaced by rename.
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

struct AudioSource {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u32,
    bits_per_sample: u32,
    item: TrackQueueItem,
    sample_buf: Option<SampleBuffer<f32>>,
    // Linear resampler state (used when the ratio is not an integer HCF downsample).
    resample_pos: f64,
    last_frame: [f32; 2],
    /// Leftover source frames for integer HCF downsample across packets.
    hold: [[f32; 2]; MAX_HCF_DECIM],
    hold_len: u8,
    /// Interpolator for an integer upsample (44.1→88.2, 48→192, …).
    upsampler: Option<Upsampler>,
    /// Cache file still growing while segments download in the background.
    growing: bool,
    eof_wait: Option<Instant>,
    /// Track position (source frames from the start of the song) of the next
    /// decoded frame — used to resume after reopening a finalized cache file.
    frames_decoded: u64,
    /// Track time at which this file's first packet sits (non-zero for a
    /// `.tmp` built from a mid-track DASH block).
    offset: Duration,
    /// The last read hit the end of a growing file; the decoder thread should
    /// wait without holding the source lock.
    starved: bool,
    /// File the reader has open, and a replacement already tried at the same path.
    identity: Option<(u64, u64)>,
    tried_identity: Option<(u64, u64)>,
    /// Decoded end of the track held back from the queue, to crossfade into the next.
    tail: VecDeque<f32>,
    /// Finished samples (a crossfade, a held-back ending) still to go into the queue.
    ready: VecDeque<f32>,
    /// The decoder reached the end of the file.
    ended: bool,
}

impl AudioSource {
    fn open(item: TrackQueueItem) -> Result<Self, AudioError> {
        let growing = item.file_path.extension().and_then(|s| s.to_str()) == Some("tmp");
        let file = tide_vault::Reader::open(&item.file_path)?;
        let identity = file_identity(&item.file_path);
        let mss = if growing {
            MediaSourceStream::new(Box::new(GrowingFile { file }), Default::default())
        } else {
            MediaSourceStream::new(Box::new(WholeFile { file }), Default::default())
        };
        let probed = symphonia::default::get_probe()
            .format(
                &Hint::new(),
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .map_err(|e| AudioError::Decoder(e.to_string()))?;

        let reader = probed.format;
        let track = reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
            .ok_or(AudioError::NoTrack)?;

        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|e| AudioError::Decoder(e.to_string()))?;

        // A guessed rate could wrongly qualify a partial file for gapless playback.
        let sample_rate = track
            .codec_params
            .sample_rate
            .or(decoder.codec_params().sample_rate)
            .filter(|&rate| rate > 0)
            .ok_or_else(|| AudioError::Decoder("Missing sample rate".into()))?;
        let bits_per_sample = track
            .codec_params
            .bits_per_sample
            .or(decoder.codec_params().bits_per_sample)
            .unwrap_or(0);
        if track.codec_params.codec == symphonia::core::codecs::CODEC_TYPE_FLAC
            && bits_per_sample == 0
        {
            return Err(AudioError::Decoder("Missing FLAC bit depth".into()));
        }
        let offset = first_fragment_decode_time(&item.file_path)
            .filter(|&ticks| ticks > 0)
            .map(|ticks| match track.codec_params.time_base {
                Some(tb) if tb.denom > 0 => {
                    Duration::from_secs_f64(ticks as f64 * tb.numer as f64 / tb.denom as f64)
                }
                _ => Duration::from_secs_f64(ticks as f64 / sample_rate.max(1) as f64),
            })
            .unwrap_or(Duration::ZERO);

        Ok(Self {
            track_id: track.id,
            sample_rate,
            bits_per_sample,
            reader,
            decoder,
            item,
            sample_buf: None,
            resample_pos: 0.0,
            last_frame: [0.0; 2],
            hold: [[0.0; 2]; MAX_HCF_DECIM],
            hold_len: 0,
            upsampler: None,
            growing,
            eof_wait: None,
            frames_decoded: (offset.as_secs_f64() * sample_rate.max(1) as f64).round() as u64,
            offset,
            starved: false,
            identity,
            tried_identity: None,
            tail: VecDeque::new(),
            ready: VecDeque::new(),
            ended: false,
        })
    }

    /// Track position of the next decoded frame.
    fn position(&self) -> Duration {
        Duration::from_secs_f64(self.frames_decoded as f64 / self.sample_rate.max(1) as f64)
    }

    /// The `.tmp` was rebuilt (renamed over) for a seek elsewhere, so the file
    /// this reader holds will not grow any more. Follow the new file when it
    /// still contains the current position.
    fn try_follow_replaced(&mut self) -> Result<bool, AudioError> {
        let current = file_identity(&self.item.file_path);
        if current.is_none() || current == self.identity || current == self.tried_identity {
            return Ok(false);
        }
        self.tried_identity = current;
        let pos = self.position();
        let Ok(mut fresh) = Self::open(self.item.clone()) else {
            return Ok(false);
        };
        if fresh.seek_within(pos).is_err() {
            return Ok(false);
        }
        // Same audio, another file: the interpolator carries on mid-stream.
        fresh.upsampler = self.upsampler.take();
        tracing::info!(?pos, title = %fresh.item.title, "Followed rebuilt progressive head");
        *self = fresh;
        Ok(true)
    }

    fn format(&self) -> FormatInfo {
        FormatInfo {
            bits_per_sample: self.bits_per_sample,
            sample_rate: self.sample_rate,
            bitrate_kbps: 0,
        }
    }

    /// Progressive head hit EOF after the `.tmp` was renamed to `.audio`. Reopen the
    /// finished file and seek to where we left off so the track does not end early.
    fn try_reopen_finalized(&mut self) -> Result<bool, AudioError> {
        let complete = self.item.file_path.with_extension("audio");
        if !complete.exists() {
            return Ok(false);
        }
        let pos = self.position();
        let mut item = self.item.clone();
        item.file_path = complete;
        let decoded = self.frames_decoded;
        let mut fresh = Self::open(item)?;
        if pos > Duration::from_millis(20) {
            fresh.seek_within(pos)?;
        }
        fresh.frames_decoded = decoded;
        // Same audio, another file: the interpolator carries on mid-stream.
        fresh.upsampler = self.upsampler.take();
        tracing::info!(?pos, title = %fresh.item.title, "Reopened finalized audio after progressive head");
        *self = fresh;
        Ok(true)
    }

    /// The progressive head is exhausted and the finished file gave nothing
    /// past this position: the track is over. Returns `read_stereo`'s "more".
    fn end_after_failed_reopen(&mut self, error: &AudioError) -> bool {
        let position = self.position();
        let duration = self.item.duration;
        self.growing = false;
        self.starved = false;
        self.eof_wait = None;
        if position + Duration::from_secs(2) >= duration {
            // Seeking the finished file to its very end reports end of stream.
            tracing::debug!(?position, ?duration, "Finished file ends here: {error}");
        } else {
            tracing::warn!(
                title = %self.item.title,
                ?position,
                ?duration,
                "Track cut short: could not continue in the finished file: {error}"
            );
        }
        false
    }

    /// Decode one packet into interleaved stereo at `out_rate`. Returns false at end of stream.
    fn read_stereo(&mut self, out_rate: u32, out: &mut Vec<f32>) -> Result<bool, AudioError> {
        let more = self.read_packet(out_rate, out)?;
        if !more && let Some(upsampler) = self.upsampler.as_mut() {
            // The last frames of the track are still inside the filter.
            upsampler.flush(out);
        }
        Ok(more)
    }

    fn read_packet(&mut self, out_rate: u32, out: &mut Vec<f32>) -> Result<bool, AudioError> {
        const GROWING_EOF_GRACE: Duration = Duration::from_secs(120);
        let packet = loop {
            match self.reader.next_packet() {
                Ok(packet) => {
                    self.eof_wait = None;
                    self.starved = false;
                    break packet;
                }
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    if !self.growing {
                        return Ok(false);
                    }
                    match self.try_reopen_finalized() {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => return Ok(self.end_after_failed_reopen(&e)),
                    }
                    if self.try_follow_replaced()? {
                        continue;
                    }
                    let start = *self.eof_wait.get_or_insert_with(Instant::now);
                    if start.elapsed() > GROWING_EOF_GRACE {
                        self.eof_wait = None;
                        self.growing = false;
                        self.starved = false;
                        return Ok(false);
                    }
                    // Let the caller wait for more bytes without holding any lock.
                    self.starved = true;
                    return Ok(true);
                }
                Err(SymphoniaError::ResetRequired) => {
                    if self.growing {
                        match self.try_reopen_finalized() {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(e) => return Ok(self.end_after_failed_reopen(&e)),
                        }
                    }
                    return Ok(false);
                }
                Err(e) => return Err(AudioError::Decoder(e.to_string())),
            }
        };
        if packet.track_id() != self.track_id {
            return Ok(true);
        }
        let decoded = match self.decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => return Ok(true),
            // A packet cut short: skip it, the reader reports the real end next.
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                tracing::debug!(position = ?self.position(), "Skipped a truncated packet");
                return Ok(true);
            }
            Err(e) => return Err(AudioError::Decoder(e.to_string())),
        };

        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        let needed = decoded.capacity() as u64;
        if self
            .sample_buf
            .as_ref()
            .is_none_or(|b| (b.capacity() as u64) < needed * channels as u64)
        {
            self.sample_buf = Some(SampleBuffer::new(needed, spec));
        }
        let buf = self
            .sample_buf
            .as_mut()
            .expect("sample buffer allocated above");
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();
        let frame = |i: usize| -> [f32; 2] {
            let base = i * channels;
            if channels == 1 {
                [samples[base]; 2]
            } else {
                [samples[base], samples[base + 1]]
            }
        };
        let frames = samples.len() / channels;

        if self.sample_rate == out_rate {
            out.reserve(frames * 2);
            for i in 0..frames {
                out.extend_from_slice(&frame(i));
            }
        } else if let Some(factor) = upsample::factor(self.sample_rate, out_rate) {
            // Integer upsample (44.1→88.2, 48→192, …): windowed-sinc interpolation
            // that keeps every original sample.
            let upsampler = match &mut self.upsampler {
                Some(upsampler) if upsampler.factor() == factor => upsampler,
                slot => slot.insert(Upsampler::new(factor)),
            };
            out.reserve(frames * 2 * factor as usize);
            for i in 0..frames {
                upsampler.push(frame(i), out);
            }
        } else if let Some(factor) = downsample_factor(self.sample_rate, out_rate) {
            // Integer HCF downsample (88.2→44.1, 96→48, 192→48, …): box-average
            // each group of M source frames. Cheap anti-alias vs drop-every-Mth.
            // ponytail: box average, not a half-band FIR. Upgrade if we grow a
            // real resampler for cross-family rates (96→44.1) as well.
            let m = factor as usize;
            let mut i = 0;
            if self.hold_len > 0 {
                while i < frames && (self.hold_len as usize) < m {
                    self.hold[self.hold_len as usize] = frame(i);
                    self.hold_len += 1;
                    i += 1;
                }
                if self.hold_len as usize == m {
                    push_box_average(&self.hold[..m], out);
                    self.hold_len = 0;
                }
            }
            let inv = 1.0 / factor as f32;
            while i + m <= frames {
                let mut l = 0.0;
                let mut r = 0.0;
                for k in 0..m {
                    let f = frame(i + k);
                    l += f[0];
                    r += f[1];
                }
                out.push(l * inv);
                out.push(r * inv);
                i += m;
            }
            while i < frames {
                self.hold[self.hold_len as usize] = frame(i);
                self.hold_len += 1;
                i += 1;
            }
        } else {
            // `resample_pos` is the read position in source frames relative to this
            // packet's first frame; -1 refers to the last frame of the previous packet.
            let step = self.sample_rate as f64 / out_rate as f64;
            let mut pos = self.resample_pos;
            while pos < frames as f64 - 1.0 {
                let idx = pos.floor();
                let frac = (pos - idx) as f32;
                let a = if idx < 0.0 {
                    self.last_frame
                } else {
                    frame(idx as usize)
                };
                let b = frame((idx + 1.0) as usize);
                out.push(a[0] + (b[0] - a[0]) * frac);
                out.push(a[1] + (b[1] - a[1]) * frac);
                pos += step;
            }
            self.resample_pos = pos - frames as f64;
            if frames > 0 {
                self.last_frame = frame(frames - 1);
            }
        }
        self.frames_decoded = self.frames_decoded.saturating_add(frames as u64);
        Ok(true)
    }

    fn seek(&mut self, to: Duration) -> Result<(), AudioError> {
        self.tail.clear();
        self.ready.clear();
        self.ended = false;
        if self.growing {
            let complete = self.item.file_path.with_extension("audio");
            let reopen_path = if complete.exists() {
                complete
            } else {
                self.item.file_path.clone()
            };
            let mut item = self.item.clone();
            item.file_path = reopen_path;
            let mut fresh = Self::open(item)?;
            fresh.seek_within(to)?;
            *self = fresh;
            return Ok(());
        }
        self.seek_within(to)
    }

    /// Seek this open file to track time `to`, which must not lie before the
    /// file's first fragment.
    fn seek_within(&mut self, to: Duration) -> Result<(), AudioError> {
        let Some(relative) = to.checked_sub(self.offset) else {
            return Err(AudioError::Decoder(format!(
                "{to:?} is before this file's start at {:?}",
                self.offset
            )));
        };
        self.reader
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::from(relative.as_secs_f64()),
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| AudioError::Decoder(e.to_string()))?;
        self.decoder.reset();
        self.resample_pos = 0.0;
        self.last_frame = [0.0; 2];
        self.hold = [[0.0; 2]; MAX_HCF_DECIM];
        self.hold_len = 0;
        if let Some(upsampler) = self.upsampler.as_mut() {
            upsampler.reset();
        }
        self.frames_decoded = (to.as_secs_f64() * self.sample_rate.max(1) as f64).round() as u64;
        self.eof_wait = None;
        self.starved = false;
        Ok(())
    }
}

/// Average bitrate of a fully downloaded track: file size over duration.
/// A `.tmp` file still growing is measured once its finished `.audio` sibling exists.
fn average_bitrate_kbps(item: &TrackQueueItem) -> Option<u32> {
    let secs = item.duration.as_secs_f64();
    if secs < 1.0 {
        return None;
    }
    let path = if item.file_path.extension().and_then(|s| s.to_str()) == Some("tmp") {
        item.file_path.with_extension("audio")
    } else {
        item.file_path.clone()
    };
    let bytes = std::fs::metadata(path).ok()?.len();
    Some((bytes as f64 * 8.0 / secs / 1000.0).round() as u32)
}

struct Playing {
    item: TrackQueueItem,
    format: FormatInfo,
}

/// Everything guarded by the sample-queue lock, so the output callback and the
/// control methods always see a consistent picture.
struct Buffer {
    samples: VecDeque<f32>,
    /// Running count of samples pushed / consumed since the last reset.
    pushed: u64,
    consumed: u64,
    /// Sample index at which `upcoming` becomes the audible track.
    switch_at: u64,
    /// Sample index after which nothing more will be played.
    end_at: u64,
    current: Option<Playing>,
    upcoming: Option<Playing>,
}

struct Shared {
    buffer: RtMutex<Buffer>,
    source: Mutex<Option<AudioSource>>,
    queue: Mutex<VecDeque<TrackQueueItem>>,
    playing: AtomicBool,
    finished: AtomicBool,
    volume: AtomicU32,
    /// Device frames of the current track played so far (including the seek offset).
    frames_played: AtomicU64,
    /// Bumped every time the audible track changes on its own (gapless hand-over).
    serial: AtomicU64,
    device_rate: AtomicU32,
    /// Frames of silence the device took since its format last changed.
    silent_frames: AtomicU32,
    /// The device was seen running at its current format for long enough.
    /// Nothing is audible on a new stream or format before that.
    settled: AtomicBool,
    /// Keeps the output silent while it is re-clocked in the middle of a
    /// track, without `playing` (what the listener asked for) changing.
    holding: AtomicBool,
    /// Switch the device to each track's native rate when the output allows it.
    rate_matching: AtomicBool,
    /// Put the device back at the rate it had before TIDE changed it, on pause and quit.
    restore_sample_rate: AtomicBool,
    /// Upsampling target as a multiple of the family's base rate (44.1 or
    /// 48 kHz): 2, 4 or 8, and 0 for off.
    upsample: AtomicU32,
    /// Least bit depth to run the device at: 0 for each track's own. More
    /// than the device has gets its deepest.
    depth: AtomicU32,
    output: Mutex<OutputInfo>,
    /// (device id, rate, bit depth) the output had before TIDE first touched
    /// it, so it can be handed back the way it was found.
    original: Mutex<Option<(String, u32, u32)>>,
    /// The device has been handed back (paused / quitting) and must be
    /// re-clocked before playback continues.
    released: AtomicBool,
    /// Equalisers the output callback runs, in order. The callback picks up a
    /// change when `eq_version` moves.
    eq: Mutex<Vec<EqProfile>>,
    eq_version: AtomicU64,
    /// [`Normalization`] as a number.
    normalize: AtomicU32,
    /// Seconds each track blends into the next; 0 for off (plain gapless).
    crossfade_secs: AtomicU32,
    glitches: Glitches,
    /// What the output callback really handed to CoreAudio.
    #[cfg(test)]
    trace: Mutex<hardware_tests::Trace>,
}

impl Shared {
    /// Rate to run the device at for this source: the upsampling target when
    /// the listener set one, else native, else the highest integer HCF
    /// downsample the device supports, else whatever it is at now.
    fn preferred_output_rate(&self, source: u32) -> u32 {
        let output = self.output.lock().unwrap();
        if !self.rate_matching.load(Ordering::Relaxed) || !output.kind.allows_rate_matching() {
            return output.sample_rate;
        }
        let rate = pick_output_rate(source, &output.supported_rates, output.sample_rate);
        if rate != source {
            // The device cannot even run at the track's rate: nothing to raise.
            return rate;
        }
        let tier = self.upsample.load(Ordering::Relaxed);
        upsample::target_rate(source, tier, &output.supported_rates).unwrap_or(rate)
    }

    /// Depth the device would be switched to for a track of `source_bits`.
    fn preferred_depth(&self, source_bits: u32) -> u32 {
        let want = source_bits.max(self.depth.load(Ordering::Relaxed));
        let output = self.output.lock().unwrap();
        if want == 0
            || !self.rate_matching.load(Ordering::Relaxed)
            || !output.kind.allows_rate_matching()
        {
            return output.bit_depth;
        }
        physical::pick(want, &output.supported_depths).unwrap_or(output.bit_depth)
    }

    fn matches_output(&self, source: FormatInfo) -> bool {
        let rate = self.preferred_output_rate(source.sample_rate);
        let depth = self.preferred_depth(source.bits_per_sample);
        let output = self.output.lock().unwrap();
        rate == output.sample_rate && depth == output.bit_depth
    }

    fn output_ready(&self, output: &OutputInfo, live: Option<(u32, u32)>) -> bool {
        if live != Some((output.sample_rate, output.bit_depth)) {
            self.silent_frames.store(0, Ordering::Relaxed);
            return false;
        }
        let needed = u64::from(output.sample_rate) * output.settle_ms() / 1000;
        u64::from(self.silent_frames.load(Ordering::Relaxed)) >= needed
    }

    /// The device is about to run differently: wait for it again.
    fn unsettle(&self) {
        self.settled.store(false, Ordering::Relaxed);
        self.silent_frames.store(0, Ordering::Relaxed);
    }

    /// Whether the output callback may take samples from the queue.
    fn audible(&self) -> bool {
        self.playing.load(Ordering::Acquire) && !self.holding.load(Ordering::Acquire)
    }

    // Both gapless and crossfade must recheck the file and current DSP
    // settings at handover, even if the prefetch was compatible.
    fn open_next(&self) -> Option<AudioSource> {
        let item = self.queue.lock().unwrap().pop_front()?;
        let opened = AudioSource::open(item)
            .inspect_err(|e| tracing::warn!("Could not open queued audio: {e}"))
            .ok()?;
        self.matches_output(opened.format()).then_some(opened)
    }

    fn new() -> Self {
        Shared {
            buffer: RtMutex::new(Buffer {
                samples: VecDeque::with_capacity(48_000 * 4),
                pushed: 0,
                consumed: 0,
                switch_at: NONE,
                end_at: NONE,
                current: None,
                upcoming: None,
            }),
            source: Mutex::new(None),
            queue: Mutex::new(VecDeque::new()),
            playing: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            volume: AtomicU32::new(1000),
            frames_played: AtomicU64::new(0),
            serial: AtomicU64::new(0),
            device_rate: AtomicU32::new(48_000),
            silent_frames: AtomicU32::new(0),
            settled: AtomicBool::new(false),
            holding: AtomicBool::new(false),
            rate_matching: AtomicBool::new(true),
            restore_sample_rate: AtomicBool::new(true),
            upsample: AtomicU32::new(0),
            depth: AtomicU32::new(0),
            output: Mutex::new(OutputInfo::default()),
            original: Mutex::new(None),
            released: AtomicBool::new(false),
            eq: Mutex::new(Vec::new()),
            eq_version: AtomicU64::new(0),
            normalize: AtomicU32::new(0),
            crossfade_secs: AtomicU32::new(0),
            glitches: Glitches::default(),
            #[cfg(test)]
            trace: Mutex::default(),
        }
    }
}

/// What the output callback saw go wrong. Written from the real-time thread
/// (atomics only); the decoder thread turns it into log lines.
#[derive(Default)]
struct Glitches {
    /// CoreAudio overloads reported while audio was playing / while silent.
    overloads_playing: AtomicU64,
    overloads_silent: AtomicU64,
    /// Callbacks that ran out of decoded samples mid-track.
    dry: AtomicU64,
    /// Worst case since the decoder thread last cleared them.
    lock_wait_max_us: AtomicU32,
    callback_max_us: AtomicU32,
    /// Frames the device asked for in the last callback.
    callback_frames: AtomicU32,
    /// When the stream was opened, in `since_start_us` time.
    opened_us: AtomicU64,
}

/// Microseconds since the first call. Safe on the audio thread.
fn since_start_us() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// Turns [`Glitches`] into log lines, at most one every [`Self::EVERY`].
struct GlitchReporter {
    overloads_playing: u64,
    overloads_silent: u64,
    dry: u64,
    last_report: Option<Instant>,
    window_start: Instant,
}

impl GlitchReporter {
    const EVERY: Duration = Duration::from_secs(2);
    /// The worst-case timings cover at most this long before a glitch.
    const WINDOW: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self {
            overloads_playing: 0,
            overloads_silent: 0,
            dry: 0,
            last_report: None,
            window_start: Instant::now(),
        }
    }

    fn poll(&mut self, shared: &Shared) {
        let g = &shared.glitches;
        let playing = g.overloads_playing.load(Ordering::Relaxed);
        let silent = g.overloads_silent.load(Ordering::Relaxed);
        let dry = g.dry.load(Ordering::Relaxed);
        if (playing, silent, dry) == (self.overloads_playing, self.overloads_silent, self.dry) {
            if self.window_start.elapsed() > Self::WINDOW {
                g.lock_wait_max_us.store(0, Ordering::Relaxed);
                g.callback_max_us.store(0, Ordering::Relaxed);
                self.window_start = Instant::now();
            }
            return;
        }
        if self
            .last_report
            .is_some_and(|at| at.elapsed() < Self::EVERY)
        {
            return;
        }
        let new_playing = playing - self.overloads_playing;
        let new_silent = silent - self.overloads_silent;
        let new_dry = dry - self.dry;
        (self.overloads_playing, self.overloads_silent, self.dry) = (playing, silent, dry);
        self.last_report = Some(Instant::now());
        self.window_start = Instant::now();

        let rate = shared.device_rate.load(Ordering::Relaxed).max(1);
        let buffered_ms = shared.buffer.lock().samples.len() as u64 * 500 / u64::from(rate);
        let lock_wait_max_us = g.lock_wait_max_us.swap(0, Ordering::Relaxed);
        let callback_max_us = g.callback_max_us.swap(0, Ordering::Relaxed);
        let callback_frames = g.callback_frames.load(Ordering::Relaxed);
        // One callback must finish within the time its frames take to play.
        let deadline_us = u64::from(callback_frames) * 1_000_000 / u64::from(rate);
        let stream_age_ms =
            since_start_us().saturating_sub(g.opened_us.load(Ordering::Relaxed)) / 1000;
        let waiting_on_download = shared
            .source
            .try_lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.starved));
        let device = shared.output.lock().unwrap().name.clone();
        if new_playing == 0 && new_dry == 0 {
            // Nothing was audible: typically the first cycles of a just-opened stream.
            tracing::debug!(
                overloads = new_silent,
                stream_age_ms,
                %device,
                rate,
                "Output overload while silent"
            );
            return;
        }
        tracing::warn!(
            overloads = new_playing,
            overloads_silent = new_silent,
            dry_callbacks = new_dry,
            lock_wait_max_us,
            callback_max_us,
            deadline_us,
            callback_frames,
            buffered_ms,
            stream_age_ms,
            ?waiting_on_download,
            %device,
            rate,
            "Audio glitch: {}",
            if new_dry > 0 {
                "the output ran out of decoded audio"
            } else if u64::from(callback_max_us) > deadline_us / 2 {
                "TIDE's audio callback was slow"
            } else {
                "CoreAudio missed a deadline although TIDE's callback was fast (system load or device)"
            }
        );
    }
}

pub struct AudioPlayer {
    /// Serialize device changes with committing a new source. Never acquired by CPAL.
    transition: Mutex<()>,
    stream: Mutex<Option<Stream>>,
    shared: Arc<Shared>,
}

/// How the system's default output device is connected, straight from
/// CoreAudio (cpal does not report the transport type on macOS).
#[cfg(target_os = "macos")]
fn default_output_transport() -> Option<OutputKind> {
    use std::ffi::c_void;

    #[repr(C)]
    struct PropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }
    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }
    const fn fourcc(code: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*code)
    }
    const SYSTEM_OBJECT: u32 = 1;
    const SCOPE_GLOBAL: u32 = fourcc(b"glob");

    let read_u32 = |object: u32, selector: u32| -> Option<u32> {
        let address = PropertyAddress {
            selector,
            scope: SCOPE_GLOBAL,
            element: 0,
        };
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: both properties are documented to yield a single 32-bit value,
        // and `size` tells CoreAudio how much room `value` has.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &address,
                0,
                std::ptr::null(),
                &mut size,
                (&mut value as *mut u32).cast(),
            )
        };
        (status == 0).then_some(value)
    };
    let device = read_u32(SYSTEM_OBJECT, fourcc(b"dOut"))?;
    let transport = read_u32(device, fourcc(b"tran"))?;
    Some(kind_from_transport(&transport.to_be_bytes()))
}

/// Map a CoreAudio transport type (a four-character code) to an [`OutputKind`].
fn kind_from_transport(code: &[u8; 4]) -> OutputKind {
    match code {
        b"bltn" => OutputKind::BuiltIn,
        b"usb " => OutputKind::Usb,
        b"blue" | b"blea" => OutputKind::Bluetooth,
        b"hdmi" | b"dprt" => OutputKind::Hdmi,
        b"airp" | b"eavb" => OutputKind::Network,
        b"thun" | b"1394" | b"pci " => OutputKind::Wired,
        b"virt" | b"grup" => OutputKind::Virtual,
        _ => OutputKind::Unknown,
    }
}

fn describe_output(device: &cpal::Device, sample_rate: u32, channels: u16) -> OutputInfo {
    use cpal::InterfaceType as I;
    let description = device.description().ok();
    let kind = match description.as_ref().map(|d| d.interface_type()) {
        Some(I::BuiltIn) => OutputKind::BuiltIn,
        Some(I::Usb) => OutputKind::Usb,
        Some(I::Bluetooth) => OutputKind::Bluetooth,
        Some(I::Hdmi | I::DisplayPort) => OutputKind::Hdmi,
        Some(I::Network) => OutputKind::Network,
        Some(I::Thunderbolt | I::FireWire | I::Pci | I::Spdif | I::Line) => OutputKind::Wired,
        Some(I::Virtual | I::Aggregate) => OutputKind::Virtual,
        _ => OutputKind::Unknown,
    };
    #[cfg(target_os = "macos")]
    let kind = default_output_transport().unwrap_or(kind);
    let ranges: Vec<_> = device
        .supported_output_configs()
        .map(|configs| {
            configs
                .filter(|r| r.sample_format() == SampleFormat::F32 && r.channels() == channels)
                .map(|r| (r.min_sample_rate(), r.max_sample_rate()))
                .collect()
        })
        .unwrap_or_default();
    OutputInfo {
        id: device.id().map(|id| id.to_string()).unwrap_or_default(),
        name: description.map_or_else(|| "System Default".to_string(), |d| d.name().to_string()),
        kind,
        sample_rate,
        supported_rates: STANDARD_RATES
            .iter()
            .copied()
            .filter(|rate| ranges.iter().any(|(min, max)| (*min..=*max).contains(rate)))
            .collect(),
        // Filled in by `settle_depth` once the stream is open.
        bit_depth: 0,
        supported_depths: Vec::new(),
    }
}

fn default_output_id() -> Option<String> {
    cpal::default_host()
        .default_output_device()?
        .id()
        .ok()
        .map(|id| id.to_string())
}

/// CoreAudio reports a new rate ~200 ms before it has finished changing it:
/// meanwhile it pauses and resumes every app's audio. A stream started in
/// that window waits for the rest of it anyway, so this costs no time. Starting
/// there once hung the audio server for 13 s, and over 480 changes it stalled
/// for a second more often (11 of 240, against 4 of 240 when started after it).
#[cfg(target_os = "macos")]
const RECONFIGURE: Duration = Duration::from_millis(200);
#[cfg(not(target_os = "macos"))]
const RECONFIGURE: Duration = Duration::ZERO;

/// Softens the edges where sound stops or starts in the middle of a wave,
/// which would be heard as a click. A track's own first sample is never touched.
struct Edges {
    /// Last frame sent out, to fall to silence from.
    last: [f32; 2],
    /// The last thing sent out was silence.
    silent: bool,
    /// Frames left of the rise after a pause, and a ramp's full length (5 ms).
    rising: u32,
    ramp: u32,
}

impl Edges {
    fn new(rate: u32) -> Self {
        Self {
            last: [0.0; 2],
            silent: true,
            rising: 0,
            ramp: (rate / 200).max(1),
        }
    }

    /// Fill `silence` with a short fall from the last frame played.
    fn fall(&mut self, silence: &mut [f32], channels: usize) {
        self.silent = true;
        self.rising = 0;
        let last = std::mem::take(&mut self.last);
        if last == [0.0; 2] {
            return;
        }
        for (i, out) in silence
            .chunks_mut(channels)
            .take(self.ramp as usize)
            .enumerate()
        {
            let gain = 1.0 - (i + 1) as f32 / self.ramp as f32;
            for (out, last) in out.iter_mut().zip(last) {
                *out = last * gain;
            }
        }
    }

    /// Sound follows: rise to it if it was silent and the track is under way.
    fn begin(&mut self, mid_track: bool) {
        if std::mem::take(&mut self.silent) && mid_track {
            self.rising = self.ramp;
        }
    }

    fn rise(&mut self) -> f32 {
        if self.rising == 0 {
            return 1.0;
        }
        self.rising -= 1;
        1.0 - self.rising as f32 / self.ramp as f32
    }
}

/// `force` re-clocks regardless of the rate-matching rules; it is used to put
/// a device back to the rate it had before TIDE changed it.
fn build_stream(
    shared: &Arc<Shared>,
    want_rate: Option<u32>,
    force: bool,
) -> Result<(Stream, OutputInfo), AudioError> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| AudioError::Device("No output device available".to_string()))?;
    let default_config = device
        .default_output_config()
        .map_err(|e| AudioError::Device(e.to_string()))?;
    let previous_rate = default_config.sample_rate();
    let described = describe_output(
        &device,
        default_config.sample_rate(),
        default_config.channels(),
    );
    let may_match = force
        || (shared.rate_matching.load(Ordering::Relaxed) && described.kind.allows_rate_matching());
    {
        // First contact with this device: whatever it runs at now is "original".
        let mut original = shared.original.lock().unwrap();
        if original.as_ref().is_none_or(|(id, ..)| *id != described.id) {
            let rate = default_config.sample_rate();
            let bits = physical::read(rate).map_or(0, |p| p.bits);
            *original = Some((described.id.clone(), rate, bits));
        }
    }

    // Prefer running the device at the track's native rate (bit-perfect, no resampling).
    let config = want_rate
        .filter(|r| may_match && *r != default_config.sample_rate())
        .and_then(|rate| {
            device.supported_output_configs().ok()?.find_map(|range| {
                (range.sample_format() == SampleFormat::F32
                    && range.channels() == default_config.channels())
                .then(|| range.try_with_sample_rate(rate))
                .flatten()
            })
        })
        .unwrap_or(default_config);

    if config.sample_format() != SampleFormat::F32 {
        return Err(AudioError::Device("Unsupported sample format".to_string()));
    }
    let rate = config.sample_rate();
    let channels = config.channels() as usize;
    let cb_shared = Arc::clone(shared);
    let err_shared = Arc::clone(shared);
    let mut edges = Edges::new(rate);
    let mut eq_seen = shared.eq_version.load(Ordering::Relaxed);
    let mut eq = EqChain::default();
    eq.configure(&shared.eq.lock().unwrap(), rate);

    #[cfg(test)]
    let trace_shared = Arc::clone(shared);
    let mut render = move |data: &mut [f32]| {
        data.fill(0.0);
        let eq_version = cb_shared.eq_version.load(Ordering::Relaxed);
        if eq_version != eq_seen {
            // Never wait in the audio callback: a busy lock is retried next time.
            if let Ok(profiles) = cb_shared.eq.try_lock() {
                eq.configure(&profiles, rate);
                eq_seen = eq_version;
            }
        }
        if !cb_shared.audible() {
            edges.fall(data, channels);
            cb_shared
                .silent_frames
                .fetch_add((data.len() / channels) as u32, Ordering::Relaxed);
            return;
        }
        let equalise = eq.is_active();
        let vol = cb_shared.volume.load(Ordering::Relaxed) as f32 / 1000.0;
        let gain = vol * vol;
        let started = Instant::now();
        let mut buf = cb_shared.buffer.lock();
        if !cb_shared.audible() {
            edges.fall(data, channels);
            return;
        }
        let lock_wait_us = started.elapsed().as_micros() as u32;
        let wanted = (data.len() / channels) as u64;
        let mut frames = 0u64;
        if buf.samples.len() >= 2 {
            edges.begin(cb_shared.frames_played.load(Ordering::Relaxed) > 0);
        }
        for out in data.chunks_mut(channels) {
            if buf.samples.len() < 2 {
                break;
            }
            let mut frame = [
                buf.samples.pop_front().unwrap_or(0.0),
                buf.samples.pop_front().unwrap_or(0.0),
            ];
            if equalise {
                frame = eq.process(frame);
            }
            let gain = gain * edges.rise();
            let [l, r] = [frame[0] * gain, frame[1] * gain];
            if channels == 1 {
                out[0] = (l + r) * 0.5;
                edges.last = [out[0]; 2];
            } else {
                out[0] = l;
                out[1] = r;
                edges.last = [l, r];
            }
            frames += 1;
        }
        buf.consumed += frames * 2;
        if buf.consumed >= buf.switch_at {
            // The next track's first sample has just been played.
            let into_next = (buf.consumed - buf.switch_at) / 2;
            buf.switch_at = NONE;
            if let Some(next) = buf.upcoming.take() {
                buf.current = Some(next);
                cb_shared.frames_played.store(into_next, Ordering::Relaxed);
                cb_shared.serial.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            cb_shared.frames_played.fetch_add(frames, Ordering::Relaxed);
        }
        let ended = buf.consumed >= buf.end_at;
        if frames < wanted {
            // Ran dry, or a seek emptied the queue.
            edges.fall(&mut data[frames as usize * channels..], channels);
        }
        // Before the first sample after a start or seek, an empty queue is expected.
        let dry = frames < wanted && !ended && buf.consumed > 0;
        if ended {
            buf.end_at = NONE;
            cb_shared.finished.store(true, Ordering::Relaxed);
            cb_shared.playing.store(false, Ordering::Relaxed);
        }
        drop(buf);
        let glitches = &cb_shared.glitches;
        if dry {
            glitches.dry.fetch_add(1, Ordering::Relaxed);
        }
        glitches
            .lock_wait_max_us
            .fetch_max(lock_wait_us, Ordering::Relaxed);
        glitches
            .callback_max_us
            .fetch_max(started.elapsed().as_micros() as u32, Ordering::Relaxed);
        glitches
            .callback_frames
            .store(wanted as u32, Ordering::Relaxed);
    };

    let stream = device
        .build_output_stream(
            config.into(),
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                render(data);
                #[cfg(test)]
                trace_shared
                    .trace
                    .lock()
                    .unwrap()
                    .record(rate, channels, data);
            },
            move |err| {
                if err.kind() == cpal::ErrorKind::Xrun {
                    // Delivered on the real-time thread: count it here, and let
                    // the decoder thread log it with the timings around it.
                    let glitches = &err_shared.glitches;
                    if err_shared.playing.load(Ordering::Relaxed) {
                        glitches.overloads_playing.fetch_add(1, Ordering::Relaxed);
                    } else {
                        glitches.overloads_silent.fetch_add(1, Ordering::Relaxed);
                        err_shared.silent_frames.store(0, Ordering::Relaxed);
                    }
                } else if err.kind() == cpal::ErrorKind::DeviceChanged {
                    // Not a failure: the stream already plays on the new
                    // default device, and `sync_output` follows it.
                    tracing::info!("Audio stream moved: {err}");
                } else {
                    tracing::error!("An error occurred on audio stream: {}", err);
                }
            },
            None,
        )
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    if rate != previous_rate {
        std::thread::sleep(RECONFIGURE);
    }
    stream
        .play()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    shared
        .glitches
        .opened_us
        .store(since_start_us(), Ordering::Relaxed);
    {
        // Room for everything the decoder keeps ahead, so it never has to grow
        // the queue (allocate and copy) while the callback waits for the lock.
        let ahead = (rate as f32 * 2.0 * BUFFER_AHEAD_SECS) as usize + 65_536;
        let mut buf = shared.buffer.lock();
        let len = buf.samples.len();
        buf.samples.reserve(ahead.saturating_sub(len));
    }
    Ok((
        stream,
        OutputInfo {
            sample_rate: rate,
            ..described
        },
    ))
}

/// Run the output at `want` bits, or the nearest depth it has (0: leave it as
/// it is), and note the depth it ends up at. `force` sets it regardless of
/// the rate-matching rules, to put a device back the way it was found.
fn settle_depth(shared: &Shared, want: u32, force: bool) {
    let (rate, may_match) = {
        let output = shared.output.lock().unwrap();
        (
            output.sample_rate,
            force
                || (shared.rate_matching.load(Ordering::Relaxed)
                    && output.kind.allows_rate_matching()),
        )
    };
    let Some(mut now) = physical::read(rate) else {
        return;
    };
    let target = physical::pick(want, &now.depths)
        .filter(|bits| want != 0 && may_match && *bits != now.bits);
    if let Some(bits) = target {
        shared.unsettle();
        if physical::set(rate, bits) {
            tracing::info!(from = now.bits, to = bits, rate, "Output bit depth changed");
            now.bits = bits;
        } else {
            tracing::warn!(bits, rate, "Could not change the output bit depth");
            now.bits = physical::read(rate).map_or(now.bits, |p| p.bits);
        }
    }
    let mut output = shared.output.lock().unwrap();
    output.bit_depth = now.bits;
    output.supported_depths = now.depths;
}

/// Most samples moved from a source's finished audio into the queue at once.
const READY_CHUNK: usize = 16_384;

fn scale(samples: &mut [f32], gain: f32) {
    if gain != 1.0 {
        samples.iter_mut().for_each(|s| *s *= gain);
    }
}

/// `src` has ended with its last seconds held back: open the next queued
/// track and fade one into the other. Returns the next track, its opening
/// (blend included) waiting in `ready`. With no next track, the held ending
/// plays out as it is.
fn blend_into_next(
    shared: &Shared,
    src: &mut AudioSource,
    device_rate: u32,
    normalize: Normalization,
) -> Option<AudioSource> {
    let Some(mut next) = shared.open_next() else {
        src.ready.extend(src.tail.drain(..));
        return None;
    };
    let mut tail: Vec<f32> = src.tail.drain(..).collect();
    let mut incoming = Vec::with_capacity(tail.len() + 16_384);
    while incoming.len() < tail.len() && !next.ended && !next.starved {
        next.ended = !next
            .read_stereo(device_rate, &mut incoming)
            .unwrap_or(false);
    }
    scale(&mut incoming, normalize.gain(next.item.loudness));
    crossfade(&mut tail, &incoming);
    let blended = tail.len().min(incoming.len());
    tracing::info!(
        title = %next.item.title,
        secs = tail.len() as f32 / 2.0 / device_rate.max(1) as f32,
        "Crossfading into the next track"
    );
    next.ready.extend(tail);
    next.ready.extend(&incoming[blended..]);
    Some(next)
}

fn decoder_loop(shared: Arc<Shared>) {
    let mut chunk = Vec::with_capacity(16_384);
    let mut glitches = GlitchReporter::new();
    loop {
        glitches.poll(&shared);
        let device_rate = shared.device_rate.load(Ordering::Relaxed);
        let buffered = shared.buffer.lock().samples.len();
        if buffered as f32 > device_rate as f32 * 2.0 * BUFFER_AHEAD_SECS {
            std::thread::sleep(Duration::from_millis(15));
            continue;
        }

        let mut source = shared.source.lock().unwrap();
        if source.is_none() {
            if shared.queue.lock().unwrap().is_empty() {
                drop(source);
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            if let Some(opened) = shared.open_next() {
                tracing::info!(title = %opened.item.title, "Gapless transition queued");
                let mut buf = shared.buffer.lock();
                buf.switch_at = buf.pushed;
                buf.end_at = NONE;
                buf.upcoming = Some(Playing {
                    item: opened.item.clone(),
                    format: opened.format(),
                });
                *source = Some(opened);
            } else {
                // A failed recheck must still let the controller advance.
                let mut buf = shared.buffer.lock();
                buf.end_at = buf.pushed;
            }
            continue;
        }

        // The clock may have changed while we waited for the source lock.
        let device_rate = shared.device_rate.load(Ordering::Relaxed);
        chunk.clear();
        let normalize = Normalization::from_u32(shared.normalize.load(Ordering::Relaxed));
        let fade_secs = shared.crossfade_secs.load(Ordering::Relaxed);
        let src = source.as_mut().expect("checked above");
        let mut next = None;
        if !src.ready.is_empty() {
            // Finished audio goes into the queue at the usual pace: growing
            // it by seconds at once would reallocate while the output waits.
            let n = src.ready.len().min(READY_CHUNK);
            chunk.extend(src.ready.drain(..n));
        } else if !src.ended {
            src.ended = match src.read_stereo(device_rate, &mut chunk) {
                Ok(more) => !more,
                Err(e) => {
                    tracing::error!(
                        title = %src.item.title,
                        position = ?src.position(),
                        duration = ?src.item.duration,
                        growing = src.growing,
                        "Decode error: {e}"
                    );
                    true
                }
            };
            scale(&mut chunk, normalize.gain(src.item.loudness));
            // Crossfade: the last seconds of the track wait outside the queue
            // until the next track's opening can be blended into them.
            let fade = fade_secs as usize * device_rate as usize * 2;
            let near_end = !src.item.duration.is_zero()
                && src.position() + Duration::from_secs(u64::from(fade_secs) + 3)
                    >= src.item.duration;
            if fade > 0 && !src.growing && (near_end || !src.tail.is_empty()) {
                src.tail.extend(chunk.drain(..));
                if !src.ended {
                    let excess = src.tail.len().saturating_sub(fade);
                    chunk.extend(src.tail.drain(..excess));
                }
            } else if !src.tail.is_empty() {
                // Crossfade was turned off meanwhile: what was held plays out as it is.
                src.ready.extend(src.tail.drain(..));
                src.ready.extend(chunk.drain(..));
            }
            if src.ended && !src.tail.is_empty() {
                next = blend_into_next(&shared, src, device_rate, normalize);
            }
        }
        let starved = !src.ended && chunk.is_empty() && src.starved;
        let finished = next.is_none() && src.ended && src.ready.is_empty();
        let mut buf = shared.buffer.lock();
        buf.pushed += chunk.len() as u64;
        buf.samples.extend(chunk.drain(..));
        if let Some(next) = &next {
            // The blend, in `next.ready`, is the next track's first audible sound.
            buf.switch_at = buf.pushed;
            buf.end_at = NONE;
            buf.upcoming = Some(Playing {
                item: next.item.clone(),
                format: next.format(),
            });
        }
        if finished && shared.queue.lock().unwrap().is_empty() {
            buf.end_at = buf.pushed;
        }
        drop(buf);
        // Closing the file is not for the sample-queue lock.
        if next.is_some() {
            *source = next;
        } else if finished {
            *source = None;
        }
        drop(source);
        if starved {
            // Waiting on a download: seeks and track changes must not block on us.
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl AudioPlayer {
    pub fn new() -> Result<Self, AudioError> {
        let shared = Arc::new(Shared::new());

        // No output device (a headless box, a VM, sound not set up yet) is not
        // fatal: TIDE starts silent and opens one when a track plays.
        let stream = match build_stream(&shared, None, false) {
            Ok((stream, output)) => {
                shared
                    .device_rate
                    .store(output.sample_rate, Ordering::Relaxed);
                *shared.output.lock().unwrap() = output;
                settle_depth(&shared, 0, false);
                Some(stream)
            }
            Err(e) => {
                tracing::warn!("No audio output yet ({e}); trying again when a track plays");
                None
            }
        };

        let decoder_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("tide-decoder".into())
            .spawn(move || decoder_loop(decoder_shared))
            .map_err(AudioError::Io)?;

        Ok(Self {
            transition: Mutex::new(()),
            stream: Mutex::new(stream),
            shared,
        })
    }

    /// Open the current default output again, at `want_rate` and `want_bits`
    /// (0: the depth it has) when the device allows it. Returns true if the
    /// device rate changed.
    fn rebuild_stream(&self, want_rate: Option<u32>, want_bits: u32, force: bool) -> bool {
        let started = Instant::now();
        let before = self.shared.device_rate.load(Ordering::Relaxed);
        let mut stream = self.stream.lock().unwrap();
        if stream.is_some() {
            // Let the block that falls to silence go out, or the cut clicks.
            let silent = || self.shared.silent_frames.load(Ordering::Relaxed);
            let before = silent();
            while silent() == before && started.elapsed() < Duration::from_millis(30) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // The old stream must be gone before CoreAudio lets us reconfigure the device.
        *stream = None;
        self.shared.unsettle();
        let rebuilt = build_stream(&self.shared, want_rate, force).or_else(|e| {
            tracing::warn!(
                "Could not open the output at {want_rate:?} Hz ({e}); using its default rate"
            );
            build_stream(&self.shared, None, false)
        });
        match rebuilt {
            Ok((new_stream, output)) => {
                tracing::info!(device = %output.name, kind = ?output.kind, requested = ?want_rate, actual = output.sample_rate, ms = started.elapsed().as_millis(), "Output stream opened");
                self.shared
                    .device_rate
                    .store(output.sample_rate, Ordering::Relaxed);
                let changed = output.sample_rate != before;
                *self.shared.output.lock().unwrap() = output;
                *stream = Some(new_stream);
                settle_depth(&self.shared, want_bits, force);
                changed
            }
            Err(e) => {
                tracing::error!("Failed to rebuild output stream: {e}");
                false
            }
        }
    }

    /// True when the output can and may be switched to `rate`.
    fn can_match(&self, rate: u32) -> bool {
        let output = self.shared.output.lock().unwrap();
        self.shared.rate_matching.load(Ordering::Relaxed)
            && output.kind.allows_rate_matching()
            && output.supported_rates.contains(&rate)
    }

    /// Upsample every track towards `tier` × its family's base rate (44.1 or
    /// 48 kHz): 2, 4 or 8, and 0 for off. Tracks already at or above that
    /// rate are left alone. Needs sample-rate matching and an output that can
    /// be re-clocked. Takes effect for the current track straight away.
    pub fn set_upsample(&self, tier: u32) {
        let _transition = self.transition.lock().unwrap();
        let tier = if upsample::FACTORS.contains(&tier) {
            tier
        } else {
            0
        };
        if self.shared.upsample.swap(tier, Ordering::Relaxed) == tier || self.is_released() {
            // Released: the device is re-clocked on resume anyway.
            return;
        }
        let Some(source) = self.current_rate() else {
            return;
        };
        if self.shared.preferred_output_rate(source)
            != self.shared.device_rate.load(Ordering::Relaxed)
        {
            self.rematch_current();
        }
    }

    pub fn upsample(&self) -> u32 {
        self.shared.upsample.load(Ordering::Relaxed)
    }

    /// Multiple the current track is being upsampled by because the listener
    /// asked for it, as opposed to a conversion the device forces.
    pub fn upsampling(&self) -> Option<u32> {
        let source = self.current_rate()?;
        let tier = self.upsample();
        let output = self.shared.output.lock().unwrap();
        let wanted = self.shared.rate_matching.load(Ordering::Relaxed)
            && output.kind.allows_rate_matching()
            && output.supported_rates.contains(&source)
            && upsample::target_rate(source, tier, &output.supported_rates)
                == Some(output.sample_rate);
        wanted
            .then(|| upsample::factor(source, output.sample_rate))
            .flatten()
    }

    /// Run the device at `tier` bits or more: 0 for each track's own depth,
    /// and more than the device has for its deepest. The extra bits are zeros,
    /// so the samples stay as they are. Needs sample-rate matching and an
    /// output that can be re-clocked. Takes effect straight away.
    pub fn set_depth(&self, tier: u32) {
        let _transition = self.transition.lock().unwrap();
        if self.shared.depth.swap(tier, Ordering::Relaxed) == tier || self.is_released() {
            // Released: the device is set up again on resume anyway.
            return;
        }
        if let Some(format) = self.format_info()
            && self.shared.preferred_depth(format.bits_per_sample) != self.output_info().bit_depth
        {
            self.shared.holding.store(true, Ordering::Release);
            settle_depth(
                &self.shared,
                self.wanted_depth(format.bits_per_sample),
                false,
            );
            self.end_hold();
        }
    }

    pub fn depth(&self) -> u32 {
        self.shared.depth.load(Ordering::Relaxed)
    }

    /// Least depth to ask the device for, for a track of `source_bits`
    /// (0 for a lossy one, which has no depth of its own).
    fn wanted_depth(&self, source_bits: u32) -> u32 {
        source_bits.max(self.depth())
    }

    /// Sample rate of the track that is audible.
    fn current_rate(&self) -> Option<u32> {
        let buf = self.shared.buffer.lock();
        buf.current.as_ref().map(|c| c.format.sample_rate)
    }

    /// Called with playback stopped. History can avoid re-enumerating formats,
    /// but never overrides a new header, a changed device or the DSP settings.
    fn match_device(
        &self,
        source: FormatInfo,
        history: Option<FormatInfo>,
        is_current: &dyn Fn() -> bool,
    ) -> Result<(), AudioError> {
        self.shared.released.store(false, Ordering::Relaxed);
        let before = self.output_info();
        let reopened = self.stream.lock().unwrap().is_none()
            || default_output_id().is_some_and(|id| id != before.id);
        if reopened {
            self.rebuild_stream(None, 0, false);
        }
        let output = self.output_info();
        let live = physical::current()
            .filter(|_| self.rate_matching() && output.kind.allows_rate_matching());
        let drifted = self.rate_matching()
            && output.kind.allows_rate_matching()
            && (live.is_some_and(|pair| pair != (output.sample_rate, output.bit_depth))
                || (output.bit_depth != 0 && live.is_none()));
        let rate = self.shared.preferred_output_rate(source.sample_rate);
        let bits = self.wanted_depth(source.bits_per_sample);
        if (output.sample_rate != rate || live.is_some_and(|(hz, _)| hz != rate))
            && self.can_match(rate)
        {
            self.rebuild_stream(Some(rate), bits, false);
        } else if reopened
            || drifted
            || !history.is_some_and(|old| old.same_pcm(source))
            || !self.shared.matches_output(source)
        {
            settle_depth(&self.shared, bits, false);
        }
        if self.stream.lock().unwrap().is_none() {
            return Err(AudioError::Device("No audio output available".into()));
        }
        if drifted {
            self.shared.unsettle();
        }
        self.wait_for_output(is_current)
    }

    /// A nominal rate notification can precede the DAC locking on to the
    /// new clock. Require a stretch of silent callbacks at the settled format.
    /// An underrun or inconsistent physical readback starts the count over.
    /// Returns at once when the output has been running at this format. A
    /// request that is no longer current stops waiting; the next one carries on.
    fn wait_for_output(&self, is_current: &dyn Fn() -> bool) -> Result<(), AudioError> {
        if self.shared.settled.load(Ordering::Relaxed) {
            return Ok(());
        }
        if self.stream.lock().unwrap().is_none() {
            return Err(AudioError::Device("No audio output available".into()));
        }
        let output = self.output_info();
        let started = Instant::now();
        while is_current() {
            let live = if output.bit_depth != 0
                && self.rate_matching()
                && output.kind.allows_rate_matching()
            {
                physical::current()
            } else {
                Some((output.sample_rate, output.bit_depth))
            };
            if self.shared.output_ready(&output, live) {
                self.shared.settled.store(true, Ordering::Relaxed);
                tracing::info!(
                    rate = output.sample_rate,
                    bits = output.bit_depth,
                    ms = started.elapsed().as_millis(),
                    "Output settled"
                );
                return Ok(());
            }
            if started.elapsed() >= Duration::from_millis(1500) {
                // A retry must establish a working stream before it can use history.
                *self.stream.lock().unwrap() = None;
                return Err(AudioError::Device("Audio output did not settle".into()));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Let a held output be heard again once it has settled. If it never
    /// does, playback pauses, and playing again opens the output afresh.
    fn end_hold(&self) {
        if let Err(error) = self.wait_for_output(&|| true) {
            tracing::error!("Paused: {error}");
            self.pause();
            self.shared.released.store(true, Ordering::Relaxed);
        }
        self.shared.holding.store(false, Ordering::Release);
    }

    /// The device audio is going to, and the rate it runs at.
    pub fn output_info(&self) -> OutputInfo {
        self.shared.output.lock().unwrap().clone()
    }

    /// Enable or disable switching the device to each track's sample rate.
    /// Takes effect for the current track straight away.
    pub fn set_rate_matching(&self, enabled: bool) {
        let _transition = self.transition.lock().unwrap();
        if self.shared.rate_matching.swap(enabled, Ordering::Relaxed) != enabled && enabled {
            self.rematch_current();
        }
    }

    pub fn rate_matching(&self) -> bool {
        self.shared.rate_matching.load(Ordering::Relaxed)
    }

    /// When off, pause and quit leave the device at the track's sample rate.
    /// While paused, turning it on hands the device back, and turning it off
    /// takes the track's rate again.
    pub fn set_restore_sample_rate(&self, enabled: bool) {
        self.shared
            .restore_sample_rate
            .store(enabled, Ordering::Relaxed);
        if self.is_playing() {
            return;
        }
        if enabled {
            let _ = self.release_output();
        } else {
            let _transition = self.transition.lock().unwrap();
            if self.is_released() {
                self.rematch_current();
            }
        }
    }

    pub fn restore_sample_rate(&self) -> bool {
        self.shared.restore_sample_rate.load(Ordering::Relaxed)
    }

    /// Re-open the output for the current track's rate and resume at the same
    /// position, silent until the output has settled.
    fn rematch_current(&self) {
        self.shared.holding.store(true, Ordering::Release);
        let position = self.elapsed();
        let format = self.format_info();
        let want = format.map(|f| self.shared.preferred_output_rate(f.sample_rate));
        let bits = format.map_or(0, |f| self.wanted_depth(f.bits_per_sample));
        self.shared.released.store(false, Ordering::Relaxed);
        if self.rebuild_stream(want, bits, false) {
            // Buffered samples were produced for the old rate.
            self.seek(position);
        }
        self.end_hold();
    }

    /// Rate and bit depth the current device had before TIDE changed them,
    /// if either differs from now.
    fn format_to_restore(&self) -> Option<(u32, u32)> {
        let output = self.shared.output.lock().unwrap();
        let original = self.shared.original.lock().unwrap();
        original
            .as_ref()
            .filter(|(id, rate, bits)| {
                *id == output.id
                    && (*rate != output.sample_rate || (*bits != 0 && *bits != output.bit_depth))
            })
            .map(|(_, rate, bits)| (*rate, *bits))
    }

    /// Hand the device back at the sample rate and bit depth it had before
    /// TIDE changed them,
    /// so other apps are not left with a re-clocked output. Called when
    /// playback has been paused for a moment and when quitting. The position
    /// is kept; [`resume`](Self::resume) re-clocks the device again.
    /// Returns true if the device was restored.
    pub fn release_output(&self) -> bool {
        let _transition = self.transition.lock().unwrap();
        if self.is_playing() || !self.restore_sample_rate() {
            return false;
        }
        let Some((rate, bits)) = self.format_to_restore() else {
            return false;
        };
        if rate == self.shared.device_rate.load(Ordering::Relaxed) {
            // Only the depth moved: the stream stays as it is.
            settle_depth(&self.shared, bits, true);
        } else {
            let position = self.elapsed();
            if !self.rebuild_stream(Some(rate), bits, true) {
                return false;
            }
            self.seek(position);
        }
        self.shared.released.store(true, Ordering::Relaxed);
        true
    }

    /// True while the device is running at its original rate because playback is paused.
    pub fn is_released(&self) -> bool {
        self.shared.released.load(Ordering::Relaxed)
    }

    /// Follow the system's default output (headphones plugged in, Bluetooth
    /// connected, ...). Returns true when playback moved to another device.
    pub fn sync_output(&self) -> bool {
        // Asked for from the UI thread, again and again: never wait for a
        // switch already under way.
        let Ok(_transition) = self.transition.try_lock() else {
            return false;
        };
        let Some(default_id) = default_output_id() else {
            return false;
        };
        if default_id == self.shared.output.lock().unwrap().id {
            return false;
        }
        self.rematch_current();
        true
    }

    fn reset_buffer(&self, buf: &mut Buffer, start_frames: u64) {
        buf.samples.clear();
        buf.pushed = 0;
        buf.consumed = 0;
        buf.switch_at = NONE;
        buf.end_at = NONE;
        buf.upcoming = None;
        self.shared
            .frames_played
            .store(start_frames, Ordering::Relaxed);
        self.shared.finished.store(false, Ordering::Relaxed);
    }

    /// Stop whatever is playing and start `item` from the beginning.
    pub fn play_track(&self, item: TrackQueueItem) -> Result<(), AudioError> {
        self.play_track_at(item, Duration::ZERO)
    }

    /// Stop whatever is playing and start `item` at `start_at`.
    pub fn play_track_at(
        &self,
        item: TrackQueueItem,
        start_at: Duration,
    ) -> Result<(), AudioError> {
        self.play_track_at_if(item, start_at, None, || true, |_| {})
    }

    /// Report the probed format before switching. Recheck the request after
    /// potentially slow device work so rapidly skipped songs never start.
    pub fn play_track_at_if(
        &self,
        item: TrackQueueItem,
        start_at: Duration,
        history: Option<FormatInfo>,
        is_current: impl Fn() -> bool,
        preparing: impl FnOnce(FormatInfo),
    ) -> Result<(), AudioError> {
        let mut opened = AudioSource::open(item)?;
        let actual_start = if start_at <= opened.offset {
            opened.position()
        } else {
            match opened.seek(start_at) {
                Ok(()) => start_at,
                Err(e) => {
                    // The bytes at `start_at` are not on disk yet: play from the
                    // head of this file (its first fragment's track time) and let
                    // the caller retry the seek once they arrive.
                    tracing::info!(
                        ?start_at,
                        head = ?opened.offset,
                        "Initial seek missed; playing this file from its head: {e}"
                    );
                    opened.position()
                }
            }
        };
        let _transition = self.transition.lock().unwrap();
        if !is_current() {
            return Ok(());
        }
        self.shared.playing.store(false, Ordering::Release);
        let mut format = opened.format();
        format.bitrate_kbps = average_bitrate_kbps(&opened.item).unwrap_or(0);
        preparing(format);
        if let Err(error) = self.match_device(format, history, &is_current) {
            // A retry should load the selected track, never resume the old one.
            self.stop();
            return Err(error);
        }
        let rate = self.shared.device_rate.load(Ordering::Relaxed) as f64;
        let frames_played = (actual_start.as_secs_f64() * rate) as u64;

        let mut source = self.shared.source.lock().unwrap();
        let mut buf = self.shared.buffer.lock();
        if !is_current() {
            return Ok(());
        }
        self.shared.queue.lock().unwrap().clear();
        self.reset_buffer(&mut buf, frames_played);
        buf.current = Some(Playing {
            item: opened.item.clone(),
            format,
        });
        self.shared.playing.store(true, Ordering::Release);
        drop(buf);
        *source = Some(opened);
        Ok(())
    }

    /// Queue a track to start seamlessly when the current one ends.
    ///
    /// Unknown or incompatible formats must go through the normal start
    /// path once the current track ends, with the device silent.
    pub fn enqueue_next(&self, item: TrackQueueItem) -> bool {
        let Ok(probe) = AudioSource::open(item.clone()) else {
            return false;
        };
        if !self.shared.matches_output(probe.format()) {
            tracing::info!(title = %item.title, "Next track needs a different output format");
            return false;
        }
        // Use the decoder's source → queue → buffer lock order.
        let _source = self.shared.source.lock().unwrap();
        let mut queue = self.shared.queue.lock().unwrap();
        queue.clear();
        queue.push_back(item);
        // If the decoder already hit the end of the current track, cancel the pending stop.
        let mut buf = self.shared.buffer.lock();
        if buf.end_at != NONE && buf.consumed < buf.end_at {
            buf.end_at = NONE;
        }
        true
    }

    pub fn clear_queue(&self) {
        self.shared.queue.lock().unwrap().clear();
    }

    /// Discard an upcoming track without dropping any remaining samples of
    /// the current track. The decoder holds the source lock while staging audio.
    pub fn cancel_upcoming(&self) {
        let mut source = self.shared.source.lock().unwrap();
        self.clear_queue();
        let mut dropped = None;
        let mut buf = self.shared.buffer.lock();
        if buf.upcoming.take().is_some() {
            let boundary = buf.switch_at;
            let remaining = boundary.saturating_sub(buf.consumed) as usize;
            buf.samples.truncate(remaining);
            buf.pushed = boundary;
            buf.switch_at = NONE;
            dropped = source.take();
        }
        if source.is_none() && buf.current.is_some() {
            buf.end_at = buf.pushed;
        }
        drop(buf);
        // Closed only after the sample-queue lock is released.
        drop(dropped);
    }

    /// Jump within the current track. Returns false if nothing is loaded.
    pub fn seek(&self, to: Duration) -> bool {
        // The source lock keeps the decoder out for the whole seek. The
        // sample-queue lock is only taken around the file work, never across
        // it: the output callback waits on that one.
        let mut source = self.shared.source.lock().unwrap();
        let Some(current_item) = self.current_item() else {
            return false;
        };

        // The decoder may already be past this track (finished or decoding the next one):
        // reopen the current file and put the pre-loaded track back in the queue.
        if source.as_ref().is_none_or(|s| s.item.id != current_item.id) {
            if let Some(ahead) = source.take() {
                self.shared.queue.lock().unwrap().push_front(ahead.item);
            }
            match AudioSource::open(current_item) {
                Ok(reopened) => *source = Some(reopened),
                Err(e) => {
                    tracing::error!("Seek failed to reopen track: {e}");
                    return false;
                }
            }
        }
        let src = source.as_mut().expect("source ensured above");
        if let Err(e) = src.seek(to) {
            tracing::warn!("Seek failed: {e}");
            return false;
        }
        let sought = Playing {
            item: src.item.clone(),
            format: src.format(),
        };
        let rate = self.shared.device_rate.load(Ordering::Relaxed) as f64;
        let mut buf = self.shared.buffer.lock();
        self.reset_buffer(&mut buf, (to.as_secs_f64() * rate) as u64);
        // Playback crossed into the next track while the file work ran: the
        // seek was asked of this one, and its samples are what follows.
        let replaced = match buf.current.as_ref() {
            Some(current) if current.item.id == sought.item.id => None,
            _ => buf.current.replace(sought),
        };
        drop(buf);
        drop(replaced);
        true
    }

    fn current_item(&self) -> Option<TrackQueueItem> {
        let buf = self.shared.buffer.lock();
        buf.current.as_ref().map(|c| c.item.clone())
    }

    pub fn pause(&self) {
        // Order a skip's pause with the final generation check and start.
        let _buf = self.shared.buffer.lock();
        self.shared.playing.store(false, Ordering::Release);
    }

    pub fn resume(&self) {
        let _transition = self.transition.lock().unwrap();
        if self.shared.buffer.lock().current.is_some()
            && !self.shared.finished.load(Ordering::Relaxed)
        {
            if self.shared.released.load(Ordering::Relaxed) {
                // The device was handed back while paused: take it again at the
                // track's rate. Playing from here on, so a pause meanwhile holds.
                self.shared.holding.store(true, Ordering::Release);
                self.shared.playing.store(true, Ordering::Release);
                self.rematch_current();
            } else {
                self.shared.playing.store(true, Ordering::Release);
            }
        }
    }

    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Relaxed)
    }

    /// True once the last queued sample has been played.
    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Relaxed)
    }

    pub fn state(&self) -> PlaybackState {
        if self.is_playing() {
            PlaybackState::Playing
        } else if self.is_finished() || self.shared.buffer.lock().current.is_none() {
            PlaybackState::Stopped
        } else {
            PlaybackState::Paused
        }
    }

    /// Id of the track that is audible right now.
    pub fn current_id(&self) -> Option<String> {
        self.shared
            .buffer
            .lock()
            .current
            .as_ref()
            .map(|c| c.item.id.clone())
    }

    /// Changes whenever playback moved on to the next queued track by itself.
    pub fn track_serial(&self) -> u64 {
        self.shared.serial.load(Ordering::Relaxed)
    }

    pub fn format_info(&self) -> Option<FormatInfo> {
        let (mut format, item) = {
            let buf = self.shared.buffer.lock();
            let current = buf.current.as_ref()?;
            (current.format, current.item.clone())
        };
        if format.bitrate_kbps == 0 {
            format.bitrate_kbps = average_bitrate_kbps(&item).unwrap_or(0);
        }
        Some(format)
    }

    /// Bitrate to report for the current source when its file cannot tell
    /// (a stream being written as it plays).
    pub fn set_source_bitrate(&self, kbps: u32) {
        if let Some(current) = self.shared.buffer.lock().current.as_mut() {
            current.format.bitrate_kbps = kbps;
        }
    }

    /// Stop and forget whatever is loaded: nothing is current afterwards.
    pub fn stop(&self) {
        self.shared.playing.store(false, Ordering::Relaxed);
        let mut source = self.shared.source.lock().unwrap();
        self.shared.queue.lock().unwrap().clear();
        let mut buf = self.shared.buffer.lock();
        self.reset_buffer(&mut buf, 0);
        buf.current = None;
        drop(buf);
        *source = None;
    }

    /// Move what is heard by `frames` device frames without a seek, to keep
    /// in step with a picture: positive skips ahead (drops buffered audio),
    /// negative holds back (plays silence first). Never crosses into the next
    /// track. Returns how many frames it actually moved.
    pub fn nudge(&self, frames: i64) -> i64 {
        let mut buf = self.shared.buffer.lock();
        if frames >= 0 {
            let boundary = [buf.switch_at, buf.end_at]
                .into_iter()
                .filter(|&at| at != NONE)
                .map(|at| at.saturating_sub(buf.consumed) / 2)
                .min()
                .unwrap_or(u64::MAX);
            let n = (frames as u64)
                .min(buf.samples.len() as u64 / 2)
                .min(boundary);
            buf.samples.drain(..(n * 2) as usize);
            buf.consumed += n * 2;
            self.shared.frames_played.fetch_add(n, Ordering::Relaxed);
            n as i64
        } else {
            let n = frames.unsigned_abs();
            for _ in 0..n * 2 {
                buf.samples.push_front(0.0);
            }
            let buf = &mut *buf;
            buf.pushed += n * 2;
            for at in [&mut buf.switch_at, &mut buf.end_at] {
                if *at != NONE {
                    *at += n * 2;
                }
            }
            // The silence is counted as it plays: the position stands still.
            let _ = self.shared.frames_played.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |played| Some(played.saturating_sub(n)),
            );
            -(n as i64)
        }
    }

    /// Replace the equalisers the output runs. Heard within one audio buffer.
    pub fn set_eq(&self, profiles: Vec<EqProfile>) {
        *self.shared.eq.lock().unwrap() = profiles;
        self.shared.eq_version.fetch_add(1, Ordering::Relaxed);
    }

    /// True when an equaliser is changing the samples on their way out.
    pub fn eq_active(&self) -> bool {
        self.shared
            .eq
            .lock()
            .unwrap()
            .iter()
            .any(EqProfile::alters_audio)
    }

    /// Level tracks by their loudness from here on (heard within the ~1.5 s already decoded).
    pub fn set_normalization(&self, mode: Normalization) {
        self.shared.normalize.store(mode as u32, Ordering::Relaxed);
    }

    pub fn normalization(&self) -> Normalization {
        Normalization::from_u32(self.shared.normalize.load(Ordering::Relaxed))
    }

    /// Blend each track's last `secs` seconds into the next one's opening; 0 for gapless.
    pub fn set_crossfade(&self, secs: u32) {
        self.shared
            .crossfade_secs
            .store(secs.min(12), Ordering::Relaxed);
    }

    pub fn crossfade(&self) -> u32 {
        self.shared.crossfade_secs.load(Ordering::Relaxed)
    }

    /// Loudness measurements of the track that is audible right now.
    pub fn loudness(&self) -> Option<Loudness> {
        self.shared.buffer.lock().current.as_ref()?.item.loudness
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared
            .volume
            .store((volume.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
    }

    pub fn get_volume(&self) -> f32 {
        self.shared.volume.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn elapsed(&self) -> Duration {
        let rate = self.shared.device_rate.load(Ordering::Relaxed).max(1) as f64;
        Duration::from_secs_f64(self.shared.frames_played.load(Ordering::Relaxed) as f64 / rate)
    }

    /// Current output device sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.shared.device_rate.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a mono 16-bit PCM WAV containing a sine wave.
    fn write_wav(path: &std::path::Path, rate: u32, secs: f32) {
        let n = (rate as f32 * secs) as u32;
        let mut bytes = Vec::with_capacity(44 + n as usize * 2);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + n * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(n * 2).to_le_bytes());
        for i in 0..n {
            let s = (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin();
            bytes.extend_from_slice(&((s * 8000.0) as i16).to_le_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn item(path: &std::path::Path, secs: f32) -> TrackQueueItem {
        TrackQueueItem {
            id: path.file_name().unwrap().to_string_lossy().into_owned(),
            title: "sine".into(),
            artist: "test".into(),
            file_path: path.to_path_buf(),
            duration: Duration::from_secs_f32(secs),
            loudness: None,
        }
    }

    #[test]
    fn loudness_comes_from_replay_gain_and_never_clips() {
        // A loud master: −8 LUFS, peaking just under full scale.
        let loud = Loudness {
            track_gain_db: -10.0,
            track_peak: 0.99,
            album_gain_db: -9.0,
            album_peak: 0.99,
        };
        assert_eq!(loud.lufs(false), -8.0);
        assert_eq!(loud.lufs(true), -9.0);
        assert_eq!(loud.gain_db(false), -6.0);
        assert_eq!(loud.gain_db(true), -5.0);
        let linear = Normalization::Track.gain(Some(loud));
        assert!((linear - 0.501).abs() < 0.001, "{linear}");
        // A quiet one would want +6 dB, but its peak leaves room for only ~+3.5 dB.
        let quiet = Loudness {
            track_gain_db: 2.0,
            track_peak: 0.67,
            ..Default::default()
        };
        assert!((quiet.gain_db(false) - 3.48).abs() < 0.01);
        assert!((Normalization::Track.gain(Some(quiet)) * 0.67 - 1.0).abs() < 0.001);
        // Unknown album values fall back to the track's; off or unmeasured leaves it alone.
        assert_eq!(quiet.gain_db(true), quiet.gain_db(false));
        assert_eq!(Normalization::Off.gain(Some(loud)), 1.0);
        assert_eq!(Normalization::Album.gain(None), 1.0);
    }

    #[test]
    fn crossfade_hands_the_level_from_one_track_to_the_other() {
        let frames = 1000;
        let mut out = vec![1.0f32; frames * 2];
        let incoming = vec![0.5f32; frames * 2];
        crossfade(&mut out, &incoming);
        // Starts as the outgoing track, ends as the incoming one.
        assert!((out[0] - 1.0).abs() < 0.01 && (out[1] - 1.0).abs() < 0.01);
        assert!((out[frames * 2 - 1] - 0.5).abs() < 0.01);
        // Equal power: the gains' squares add up to one all the way through.
        let mid = frames; // frame frames/2, left channel
        let t = (frames as f32 / 2.0 + 0.5) / frames as f32 * std::f32::consts::FRAC_PI_2;
        assert!((out[mid] - (t.cos() + 0.5 * t.sin())).abs() < 1e-5);
        // A next track shorter than the fade: the rest fades out over silence.
        let mut out = vec![1.0f32; 8];
        crossfade(&mut out, &[1.0, 1.0]);
        assert!(out[6] < 0.25 && out[7] < 0.25);
    }

    /// Run the decoder thread over `items`, consuming as fast as it queues.
    /// Returns every queued sample and where each track became audible.
    fn decode_all(shared: Arc<Shared>, items: Vec<TrackQueueItem>) -> (Vec<f32>, Vec<u64>) {
        shared.device_rate.store(44_100, Ordering::Relaxed);
        shared.queue.lock().unwrap().extend(items);
        let decoder = Arc::clone(&shared);
        std::thread::spawn(move || decoder_loop(decoder));
        let (mut all, mut switches) = (Vec::new(), Vec::new());
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut buf = shared.buffer.lock();
            let n = buf.samples.len();
            all.extend(buf.samples.drain(..));
            buf.consumed += n as u64;
            if buf.consumed >= buf.switch_at {
                switches.push(buf.switch_at);
                buf.switch_at = NONE;
            }
            if buf.consumed >= buf.end_at {
                return (all, switches);
            }
            drop(buf);
            assert!(Instant::now() < deadline, "the decoder never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn crossfade_overlaps_the_tracks_and_switches_where_the_blend_starts() {
        let a = std::env::temp_dir().join("tidal_audio_xfade_a.wav");
        let b = std::env::temp_dir().join("tidal_audio_xfade_b.wav");
        write_wav(&a, 44_100, 6.0);
        write_wav(&b, 44_100, 5.0);
        // Exactly half as loud: the applied gain is the ReplayGain plus 4 dB (−18 to −14 LUFS).
        let half = Loudness {
            track_gain_db: 20.0 * 0.5f32.log10() - 4.0,
            track_peak: 0.25,
            ..Default::default()
        };
        let shared = Arc::new(Shared::new());
        shared.crossfade_secs.store(2, Ordering::Relaxed);
        shared
            .normalize
            .store(Normalization::Track as u32, Ordering::Relaxed);
        let (out, switches) = decode_all(
            shared,
            vec![
                item(&a, 6.0),
                TrackQueueItem {
                    loudness: Some(half),
                    ..item(&b, 5.0)
                },
            ],
        );
        let frames = out.len() as i64 / 2;
        // 6 s + 5 s with 2 s of them overlapping.
        assert!((frames - 9 * 44_100).abs() <= 4, "{frames} frames");
        assert_eq!(switches.len(), 2);
        assert_eq!(switches[0], 0);
        assert!(
            (switches[1] as i64 / 2 - 4 * 44_100).abs() <= 4,
            "{switches:?}"
        );
        // The first track at full level, the second at half (normalised), the blend in between.
        let peak = |from: f32, to: f32| {
            out[(from * 88_200.0) as usize..(to * 88_200.0) as usize]
                .iter()
                .fold(0f32, |m, s| m.max(s.abs()))
        };
        let full = 8000.0 / 32768.0;
        assert!((peak(1.0, 3.0) - full).abs() < 0.01);
        assert!((peak(7.0, 9.0) - full / 2.0).abs() < 0.01);
        assert!(peak(4.9, 5.1) > full / 2.0);
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    #[test]
    fn without_crossfade_tracks_follow_back_to_back() {
        let a = std::env::temp_dir().join("tidal_audio_gapless_a.wav");
        write_wav(&a, 44_100, 2.0);
        let (out, switches) =
            decode_all(Arc::new(Shared::new()), vec![item(&a, 2.0), item(&a, 2.0)]);
        assert!((out.len() as i64 / 2 - 4 * 44_100).abs() <= 4);
        assert!(
            (switches[1] as i64 / 2 - 2 * 44_100).abs() <= 4,
            "{switches:?}"
        );
        let _ = std::fs::remove_file(&a);
    }

    #[test]
    fn decodes_mono_to_stereo_and_resamples_to_expected_length() {
        let path = std::env::temp_dir().join("tidal_audio_resample.wav");
        write_wav(&path, 44_100, 1.0);

        for (out_rate, expected_frames) in [
            (44_100u32, 44_100f64),
            (48_000, 48_000.0),
            (22_050, 22_050.0),
            (88_200, 88_200.0),
            (176_400, 176_400.0),
        ] {
            let mut src = AudioSource::open(item(&path, 1.0)).unwrap();
            assert_eq!(
                src.format(),
                FormatInfo {
                    bits_per_sample: 16,
                    sample_rate: 44_100,
                    bitrate_kbps: 0
                }
            );
            let mut out = Vec::new();
            while src.read_stereo(out_rate, &mut out).unwrap() {}
            let frames = (out.len() / 2) as f64;
            assert!(
                (frames - expected_frames).abs() <= 2.0,
                "{out_rate} Hz gave {frames} frames"
            );
            // Mono source: both channels identical, and the signal is not silent.
            assert!(out.chunks(2).all(|f| f[0] == f[1]));
            assert!(out.iter().any(|s| s.abs() > 0.1));
        }
        let _ = std::fs::remove_file(&path);
    }

    fn test_player() -> AudioPlayer {
        let shared = Arc::new(Shared::new());
        *shared.output.lock().unwrap() = OutputInfo {
            kind: OutputKind::Usb,
            sample_rate: 48_000,
            bit_depth: 16,
            supported_rates: vec![44_100, 48_000, 96_000],
            supported_depths: vec![16, 24],
            ..Default::default()
        };
        AudioPlayer {
            shared,
            stream: Mutex::new(None),
            transition: Mutex::new(()),
        }
    }

    #[test]
    fn bitrate_only_changes_keep_the_fast_path_but_a_new_clock_or_depth_does_not() {
        let player = test_player();
        let format = FormatInfo {
            sample_rate: 48_000,
            bits_per_sample: 16,
            bitrate_kbps: 800,
        };
        let other_size = FormatInfo {
            bitrate_kbps: 930,
            ..format
        };
        assert!(format.same_pcm(other_size));
        assert!(player.shared.matches_output(other_size));
        for next in [
            FormatInfo {
                sample_rate: 96_000,
                ..format
            },
            FormatInfo {
                bits_per_sample: 24,
                ..format
            },
        ] {
            assert!(!format.same_pcm(next));
            assert!(!player.shared.matches_output(next));
            player.set_rate_matching(false);
            assert!(player.shared.matches_output(next));
            player.shared.rate_matching.store(true, Ordering::Relaxed);
        }
        player.shared.depth.store(24, Ordering::Relaxed);
        assert!(!player.shared.matches_output(format));
    }

    #[test]
    fn sound_falls_and_rises_without_a_step_but_a_track_start_is_untouched() {
        let mut edges = Edges::new(48_000);
        // From the top of the track: exactly as decoded.
        edges.begin(false);
        assert_eq!(edges.rise(), 1.0);
        // Paused at a peak: falls evenly, then stays silent.
        edges.last = [0.8, -0.8];
        let mut block = [0.0f32; 1024];
        edges.fall(&mut block, 2);
        let left: Vec<f32> = block.chunks(2).map(|f| f[0]).collect();
        assert!((0.8 - left[0]).abs() < 0.004);
        assert!(left.windows(2).all(|w| (w[0] - w[1]).abs() < 0.004));
        assert!(block[480..].iter().all(|s| *s == 0.0));
        assert_eq!(block[1], -block[0]);
        // Silence that goes on is plain silence.
        let mut block = [0.0f32; 64];
        edges.fall(&mut block, 2);
        assert_eq!(block, [0.0; 64]);
        // Resumed: rises to full level and stays there.
        edges.begin(true);
        let gains: Vec<f32> = (0..300).map(|_| edges.rise()).collect();
        assert!(gains[0] < 0.005 && gains.is_sorted());
        assert!(gains[239..].iter().all(|g| *g == 1.0));
    }

    #[test]
    fn a_track_cannot_be_heard_while_the_output_is_held() {
        let shared = Shared::new();
        shared.playing.store(true, Ordering::Relaxed);
        assert!(shared.audible());
        shared.holding.store(true, Ordering::Relaxed);
        assert!(!shared.audible());
        // A new format needs its silence again, however long the last one ran.
        shared.settled.store(true, Ordering::Relaxed);
        shared.silent_frames.store(96_000, Ordering::Relaxed);
        shared.unsettle();
        assert!(!shared.settled.load(Ordering::Relaxed));
        assert_eq!(shared.silent_frames.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_transient_rate_or_depth_match_cannot_release_audio() {
        let player = test_player();
        let shared = &player.shared;
        let output = player.output_info();
        for stale in [Some((44_100, 16)), Some((48_000, 24)), None] {
            shared.silent_frames.store(4800, Ordering::Relaxed);
            assert!(!shared.output_ready(&output, stale));
            assert!(!shared.output_ready(&output, Some((48_000, 16))));
        }
        shared.silent_frames.store(4799, Ordering::Relaxed);
        assert!(!shared.output_ready(&output, Some((48_000, 16))));
        shared.silent_frames.fetch_add(1, Ordering::Relaxed);
        assert!(shared.output_ready(&output, Some((48_000, 16))));
        assert_eq!(player.elapsed(), Duration::ZERO);
    }

    #[test]
    fn gapless_rejects_failed_probes_and_rechecks_the_file_at_handover() {
        let player = test_player();
        let path = std::env::temp_dir().join("tide_gapless_format_probe.wav");
        std::fs::write(&path, b"not yet playable").unwrap();
        assert!(!player.enqueue_next(item(&path, 1.0)));
        write_wav(&path, 44_100, 1.0);
        assert!(!player.enqueue_next(item(&path, 1.0)));
        write_wav(&path, 48_000, 1.0);
        assert!(player.enqueue_next(item(&path, 1.0)));
        write_wav(&path, 96_000, 1.0);
        assert!(player.shared.open_next().is_none());
        player
            .play_track_at_if(
                item(&path, 1.0),
                Duration::ZERO,
                None,
                || false,
                |_| panic!("superseded start reached output preparation"),
            )
            .unwrap();
        assert!(!player.is_playing());
        assert_eq!(player.current_id(), None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn hcf_reduces_same_family_rates_to_integer_downsample() {
        assert_eq!(hcf(96_000, 48_000), 48_000);
        assert_eq!(hcf(88_200, 44_100), 44_100);
        assert_eq!(hcf(192_000, 48_000), 48_000);
        assert_eq!(hcf(176_400, 44_100), 44_100);
        assert_eq!(hcf(96_000, 44_100), 300);
        assert_eq!(downsample_factor(96_000, 48_000), Some(2));
        assert_eq!(downsample_factor(88_200, 44_100), Some(2));
        assert_eq!(downsample_factor(192_000, 48_000), Some(4));
        assert_eq!(downsample_factor(176_400, 44_100), Some(4));
        assert_eq!(downsample_factor(96_000, 44_100), None);
        assert_eq!(downsample_factor(88_200, 48_000), None);
        assert_eq!(downsample_factor(44_100, 44_100), None);
    }

    #[test]
    fn pick_output_rate_prefers_native_then_hcf_family() {
        let dac = [44_100, 48_000];
        assert_eq!(pick_output_rate(96_000, &dac, 44_100), 48_000);
        assert_eq!(pick_output_rate(88_200, &dac, 48_000), 44_100);
        assert_eq!(pick_output_rate(48_000, &dac, 44_100), 48_000);
        assert_eq!(pick_output_rate(96_000, &[44_100], 44_100), 44_100);
        let hi = [44_100, 48_000, 88_200, 96_000];
        assert_eq!(pick_output_rate(96_000, &hi, 44_100), 96_000);
        assert_eq!(pick_output_rate(192_000, &hi, 44_100), 96_000);
        assert_eq!(pick_output_rate(176_400, &hi, 48_000), 88_200);
    }

    fn write_alternating_wav(path: &std::path::Path, rate: u32, frames: u32) {
        let mut bytes = Vec::with_capacity(44 + frames as usize * 2);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + frames * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(frames * 2).to_le_bytes());
        for i in 0..frames {
            let s: i16 = if i.is_multiple_of(2) { 8000 } else { -8000 };
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn hcf_downsample_96k_and_88k2_averages_pairs() {
        for (src_rate, out_rate, name) in [
            (96_000, 48_000, "tidal_audio_hcf_96"),
            (88_200, 44_100, "tidal_audio_hcf_882"),
        ] {
            let path = std::env::temp_dir().join(format!("{name}.wav"));
            write_wav(&path, src_rate, 0.25);
            let mut src = AudioSource::open(item(&path, 0.25)).unwrap();
            let mut out = Vec::new();
            while src.read_stereo(out_rate, &mut out).unwrap() {}
            let expected = src_rate as f64 / (src_rate / out_rate) as f64 * 0.25;
            let frames = (out.len() / 2) as f64;
            assert!(
                (frames - expected).abs() <= 2.0,
                "{src_rate}→{out_rate} gave {frames} frames, expected {expected}"
            );
            assert!(out.iter().any(|s| s.abs() > 0.1));
            let _ = std::fs::remove_file(&path);
        }

        // Alternating +/− at 96 kHz is Nyquist. Averaging pairs → silence;
        // drop-every-other (linear step=2) would keep a full-scale tone.
        let path = std::env::temp_dir().join("tidal_audio_hcf_nyquist.wav");
        write_alternating_wav(&path, 96_000, 96_000);
        let mut src = AudioSource::open(item(&path, 1.0)).unwrap();
        let mut out = Vec::new();
        while src.read_stereo(48_000, &mut out).unwrap() {}
        let peak = out.iter().fold(0.0f32, |a, s| a.max(s.abs()));
        assert!(
            peak < 0.02,
            "96→48 HCF downsample should cancel Nyquist, peak={peak}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn seek_lands_near_requested_position() {
        let path = std::env::temp_dir().join("tidal_audio_seek.wav");
        write_wav(&path, 44_100, 2.0);
        let mut src = AudioSource::open(item(&path, 2.0)).unwrap();
        src.seek(Duration::from_millis(1500)).unwrap();
        let mut out = Vec::new();
        while src.read_stereo(44_100, &mut out).unwrap() {}
        let remaining = out.len() as f64 / 2.0 / 44_100.0;
        assert!(
            (remaining - 0.5).abs() < 0.05,
            "expected ~0.5s after seek, got {remaining}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Hi-Res streams arrive as DASH: an init segment plus fragmented-MP4 FLAC
    /// segments, concatenated on disk. Point TIDE_DASH_SAMPLE at such a file.
    #[test]
    fn decodes_fragmented_mp4_flac_when_sample_provided() {
        let Some(path) = std::env::var_os("TIDE_DASH_SAMPLE").map(PathBuf::from) else {
            return;
        };
        let mut src = AudioSource::open(item(&path, 12.0)).unwrap();
        let format = src.format();
        let mut out = Vec::new();
        while src.read_stereo(format.sample_rate, &mut out).unwrap() {}
        let secs = out.len() as f64 / 2.0 / format.sample_rate as f64;
        println!("fmp4: {format:?}, decoded {secs:.2}s");
        assert!(format.sample_rate >= 44_100 && secs > 1.0);
        assert!(out.iter().any(|s| s.abs() > 0.01));

        src.seek(Duration::from_secs(6)).unwrap();
        let mut rest = Vec::new();
        while src.read_stereo(format.sample_rate, &mut rest).unwrap() {}
        let remaining = rest.len() as f64 / 2.0 / format.sample_rate as f64;
        println!("fmp4: {remaining:.2}s left after seeking to 6s");
        assert!((remaining - (secs - 6.0)).abs() < 0.5);
    }

    #[test]
    fn tmp_extension_marks_source_as_growing() {
        let path = std::env::temp_dir().join("tidal_audio_growing.tmp");
        write_wav(&path, 44_100, 0.25);
        let src = AudioSource::open(item(&path, 0.25)).unwrap();
        assert!(src.growing);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn growing_file_is_stream_only_and_audio_source_seeks_by_reopening() {
        let path = std::env::temp_dir().join("tidal_audio_grow_src.tmp");
        write_wav(&path, 44_100, 1.0);
        let mut src = GrowingFile {
            file: tide_vault::Reader::open(&path).unwrap(),
        };
        assert!(!MediaSource::is_seekable(&src));
        assert!(MediaSource::byte_len(&src).is_none());
        assert!(src.seek(SeekFrom::Start(0)).is_err());

        // AudioSource opened on .tmp can seek forward and backward within written bytes by reopening.
        let mut audio = AudioSource::open(item(&path, 1.0)).unwrap();
        audio.seek(Duration::from_millis(500)).unwrap();
        let mut out = Vec::new();
        for _ in 0..4 {
            assert!(audio.read_stereo(44_100, &mut out).unwrap());
        }
        assert!(!out.is_empty());
        audio.seek(Duration::from_millis(100)).unwrap();
        out.clear();
        for _ in 0..4 {
            assert!(audio.read_stereo(44_100, &mut out).unwrap());
        }
        assert!(!out.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn seek_on_tmp_upgrades_to_finalized_audio() {
        let dir = std::env::temp_dir().join(format!("tide_seek_upgrade_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join("track.tmp");
        write_wav(&tmp, 44_100, 2.0);
        let mut src = AudioSource::open(item(&tmp, 2.0)).unwrap();
        assert!(src.growing);

        let finalized = tmp.with_extension("audio");
        std::fs::rename(&tmp, &finalized).unwrap();
        src.seek(Duration::from_millis(1500)).unwrap();
        assert!(!src.growing);
        let mut out = Vec::new();
        while src.read_stereo(44_100, &mut out).unwrap() {}
        let remaining = out.len() as f64 / 2.0 / 44_100.0;
        assert!(
            (remaining - 0.5).abs() < 0.05,
            "expected ~0.5s after seek, got {remaining}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reopen_finalized_resumes_without_doubling_length() {
        let dir = std::env::temp_dir().join(format!("tide_grow_eof_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join("track.tmp");
        write_wav(&tmp, 44_100, 1.0);
        std::fs::copy(&tmp, tmp.with_extension("audio")).unwrap();

        let mut src = AudioSource::open(item(&tmp, 1.0)).unwrap();
        assert!(src.growing);
        let mut out = Vec::new();
        for _ in 0..8 {
            assert!(src.read_stereo(44_100, &mut out).unwrap());
        }
        let mid = out.len();
        assert!(mid > 0);
        assert!(src.try_reopen_finalized().unwrap());
        assert!(!src.growing);
        while src.read_stereo(44_100, &mut out).unwrap() {}
        let frames = out.len() / 2;
        assert!(
            (frames as i32 - 44_100).abs() <= 800,
            "expected ~1s after reopen-at-position, got {frames} frames (mid samples {mid})"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn progressive_fmp4_tmp_opens_streams_appended_fragments_and_seeks() {
        let dir = std::env::temp_dir().join(format!("tide_mp4_tmp_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join("track.tmp");
        let (head, tail_frag) = minimal_fmp4_head_and_tail();
        std::fs::write(&tmp, &head).unwrap();

        // 1. Opening progressive ISO-MP4 .tmp must succeed (not fail with SeekErrorKind::Unseekable).
        let mut src = AudioSource::open(item(&tmp, 0.3)).expect("progressive fMP4 .tmp must open");
        assert!(src.growing);

        // 2. Decode first 8 frames (two 4-sample fragments initially on disk).
        let mut out = Vec::new();
        for _ in 0..8 {
            assert!(src.read_stereo(48_000, &mut out).unwrap());
        }
        assert_eq!(out.len() / 2, 8);

        // 3. Append a 3rd fragment while open -> reader continues seamlessly past initial file length.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(&tail_frag).unwrap();
        }
        for _ in 0..4 {
            assert!(src.read_stereo(48_000, &mut out).unwrap());
        }
        assert_eq!(out.len() / 2, 12);

        // 4. Seeking backward within already-written bytes on active .tmp must succeed.
        src.seek(Duration::ZERO)
            .expect("seek backward within downloaded bytes");
        let mut after_seek = Vec::new();
        for _ in 0..12 {
            assert!(src.read_stereo(48_000, &mut after_seek).unwrap());
        }
        assert_eq!(after_seek, out);

        // 5. Seeking past downloaded bytes fails cleanly without corrupting current playback.
        assert!(src.seek(Duration::from_secs(10)).is_err());
        let mut after_failed_seek = Vec::new();
        src.seek(Duration::ZERO).unwrap();
        for _ in 0..4 {
            assert!(src.read_stereo(48_000, &mut after_failed_seek).unwrap());
        }
        assert_eq!(after_failed_seek.len() / 2, 4);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// Minimal valid fragmented ISO-MP4 (`ftyp` + `moov`/`mvex` + `moof`/`mdat` fragments)
    /// carrying 16-bit mono 48 kHz PCM (`sowt`) so Symphonia's `IsoMp4Reader` runs its exact
    /// `try_new`, `next_packet`, and `seek` code paths in deterministic unit tests.
    fn minimal_fmp4_head_and_tail() -> (Vec<u8>, Vec<u8>) {
        let (init, frags) = fmp4_init_and_fragments(4, 3);
        let head = [init, frags[0].clone(), frags[1].clone()].concat();
        (head, frags[2].clone())
    }

    /// `ftyp`+`moov` init plus `count` fragments of `samples` 48 kHz mono PCM
    /// frames each, numbered from the start of the track (like DASH segments).
    fn fmp4_init_and_fragments(samples: usize, count: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
        fn atom(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let len = (8 + payload.len()) as u32;
            let mut v = Vec::with_capacity(len as usize);
            v.extend_from_slice(&len.to_be_bytes());
            v.extend_from_slice(fourcc);
            v.extend_from_slice(payload);
            v
        }
        fn full_atom(fourcc: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
            let mut p = Vec::with_capacity(4 + body.len());
            p.push(version);
            p.extend_from_slice(&flags.to_be_bytes()[1..4]);
            p.extend_from_slice(body);
            atom(fourcc, &p)
        }

        let ftyp = atom(b"ftyp", b"isom\x00\x00\x02\x00isomiso6mp41");

        let mut mvhd_b = vec![0u8; 96];
        mvhd_b[8..12].copy_from_slice(&48_000u32.to_be_bytes());
        mvhd_b[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd_b[20..22].copy_from_slice(&0x0100u16.to_be_bytes());
        mvhd_b[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd_b[48..52].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd_b[64..68].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        mvhd_b[92..96].copy_from_slice(&2u32.to_be_bytes());
        let mvhd = full_atom(b"mvhd", 0, 0, &mvhd_b);

        let mut tkhd_b = vec![0u8; 80];
        tkhd_b[8..12].copy_from_slice(&1u32.to_be_bytes());
        tkhd_b[28..30].copy_from_slice(&0x0100u16.to_be_bytes());
        tkhd_b[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd_b[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd_b[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        let tkhd = full_atom(b"tkhd", 0, 3, &tkhd_b);

        let mut mdhd_b = vec![0u8; 20];
        mdhd_b[8..12].copy_from_slice(&48_000u32.to_be_bytes());
        let mdhd = full_atom(b"mdhd", 0, 0, &mdhd_b);

        let mut hdlr_b = vec![0u8; 21];
        hdlr_b[4..8].copy_from_slice(b"soun");
        let hdlr = full_atom(b"hdlr", 0, 0, &hdlr_b);
        let smhd = full_atom(b"smhd", 0, 0, &[0u8; 4]);

        let url = full_atom(b"url ", 0, 1, &[]);
        let mut dref_b = Vec::new();
        dref_b.extend_from_slice(&1u32.to_be_bytes());
        dref_b.extend_from_slice(&url);
        let dref = full_atom(b"dref", 0, 0, &dref_b);
        let dinf = atom(b"dinf", &dref);

        let mut sowt_b = vec![0u8; 28];
        sowt_b[6..8].copy_from_slice(&1u16.to_be_bytes());
        sowt_b[16..18].copy_from_slice(&1u16.to_be_bytes());
        sowt_b[18..20].copy_from_slice(&16u16.to_be_bytes());
        sowt_b[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
        let sowt = atom(b"sowt", &sowt_b);
        let mut stsd_b = Vec::new();
        stsd_b.extend_from_slice(&1u32.to_be_bytes());
        stsd_b.extend_from_slice(&sowt);
        let stsd = full_atom(b"stsd", 0, 0, &stsd_b);

        let stts = full_atom(b"stts", 0, 0, &0u32.to_be_bytes());
        let stsc = full_atom(b"stsc", 0, 0, &0u32.to_be_bytes());
        let stsz = full_atom(b"stsz", 0, 0, &[0u8; 8]);
        let stco = full_atom(b"stco", 0, 0, &0u32.to_be_bytes());
        let stbl = atom(b"stbl", &[stsd, stts, stsc, stsz, stco].concat());
        let minf = atom(b"minf", &[smhd, dinf, stbl].concat());
        let mdia = atom(b"mdia", &[mdhd, hdlr, minf].concat());
        let trak = atom(b"trak", &[tkhd, mdia].concat());

        // mvex -> trex: each PCM sample is 1 frame (duration = 1, size = 2 bytes)
        let mut trex_b = Vec::with_capacity(20);
        trex_b.extend_from_slice(&1u32.to_be_bytes());
        trex_b.extend_from_slice(&1u32.to_be_bytes());
        trex_b.extend_from_slice(&1u32.to_be_bytes());
        trex_b.extend_from_slice(&2u32.to_be_bytes());
        trex_b.extend_from_slice(&0u32.to_be_bytes());
        let trex = full_atom(b"trex", 0, 0, &trex_b);
        let mvex = atom(b"mvex", &trex);
        let moov = atom(b"moov", &[mvhd, trak, mvex].concat());

        let make_fragment = |seq: u32, decode_time: u64| -> Vec<u8> {
            let mut pcm = Vec::with_capacity(samples * 2);
            for i in 0..samples {
                let s = ((i % 8) as i16 + 1) * 4000;
                pcm.extend_from_slice(&s.to_le_bytes());
            }
            let mfhd = full_atom(b"mfhd", 0, 0, &seq.to_be_bytes());
            let tfhd = full_atom(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
            let tfdt = full_atom(b"tfdt", 1, 0, &decode_time.to_be_bytes());
            let mut trun_b = Vec::with_capacity(8);
            trun_b.extend_from_slice(&(samples as u32).to_be_bytes());
            trun_b.extend_from_slice(&96i32.to_be_bytes());
            let trun = full_atom(b"trun", 0, 0x000001, &trun_b);
            let traf = atom(b"traf", &[tfhd, tfdt, trun].concat());
            let moof = atom(b"moof", &[mfhd, traf].concat());
            assert_eq!(moof.len(), 88);
            let mdat = atom(b"mdat", &pcm);
            [moof, mdat].concat()
        };

        let init = [ftyp, moov].concat();
        let frags = (0..count)
            .map(|k| make_fragment(k as u32 + 1, (k * samples) as u64))
            .collect();
        (init, frags)
    }

    /// A `.tmp` rebuilt from a mid-track DASH block keeps track time: its
    /// head sits at the first fragment's `tfdt`, seeks are absolute, and a
    /// seek before the head is refused instead of landing somewhere else.
    #[test]
    fn mid_track_head_keeps_track_time() {
        let dir = std::env::temp_dir().join(format!("tide_midhead_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join("track.tmp");
        // 10 fragments of 0.1 s; the playable head holds 0.6 s .. 0.8 s.
        let (init, frags) = fmp4_init_and_fragments(4_800, 10);
        std::fs::write(
            &tmp,
            [init.clone(), frags[6].clone(), frags[7].clone()].concat(),
        )
        .unwrap();

        let mut src = AudioSource::open(item(&tmp, 1.0)).unwrap();
        assert_eq!(src.offset, Duration::from_millis(600));
        assert_eq!(src.position(), Duration::from_millis(600));

        // Before the head: refused (Symphonia alone would land at 0.6 s + 0.3 s).
        assert!(src.seek(Duration::from_millis(300)).is_err());
        assert_eq!(src.position(), Duration::from_millis(600));
        // Inside the head: absolute track time.
        src.seek(Duration::from_millis(650)).unwrap();
        assert_eq!(src.position(), Duration::from_millis(650));

        // Drain to the end of the downloaded bytes: the reader reports starvation
        // instead of sleeping (the decoder thread waits with no lock held).
        let mut out = Vec::new();
        let t = Instant::now();
        while !src.starved {
            assert!(src.read_stereo(48_000, &mut out).unwrap());
        }
        assert!(t.elapsed() < Duration::from_secs(1));
        assert_eq!(src.position(), Duration::from_millis(800));

        // The cache rebuilds the head (rename over the `.tmp`) for another seek;
        // the reader follows it because it still contains the current position.
        let staged = dir.join("track.tmp.new");
        let rebuilt = [
            init,
            frags[5].clone(),
            frags[6].clone(),
            frags[7].clone(),
            frags[8].clone(),
        ];
        std::fs::write(&staged, rebuilt.concat()).unwrap();
        std::fs::rename(&staged, &tmp).unwrap();
        out.clear();
        assert!(src.read_stereo(48_000, &mut out).unwrap());
        assert!(
            !out.is_empty(),
            "reader should continue in the rebuilt head"
        );
        assert!(src.position() > Duration::from_millis(800));
        assert_eq!(src.offset, Duration::from_millis(500));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opens_real_progressive_dash_tmp() {
        let real = PathBuf::from(std::env::var("HOME").unwrap())
            .join("Library/Caches/tidal-rust/audio/180829094_MAX.tmp");
        if !real.exists() {
            return;
        }
        let mut src =
            AudioSource::open(item(&real, 12.0)).expect("real progressive DASH .tmp must open");
        assert!(src.growing);
        let mut out = Vec::new();
        assert!(src.read_stereo(src.format().sample_rate, &mut out).unwrap());
        assert!(src.read_stereo(src.format().sample_rate, &mut out).unwrap());
        assert!(!out.is_empty());
        // Seek backward to 0s within downloaded bytes of the real FLAC-in-fMP4 .tmp!
        src.seek(Duration::ZERO)
            .expect("seeking within downloaded bytes of real DASH .tmp must succeed");
        out.clear();
        assert!(src.read_stereo(src.format().sample_rate, &mut out).unwrap());
        assert!(!out.is_empty());
    }

    #[test]
    fn coreaudio_transport_codes_map_to_output_kinds() {
        assert_eq!(kind_from_transport(b"blue"), OutputKind::Bluetooth);
        assert_eq!(kind_from_transport(b"blea"), OutputKind::Bluetooth);
        assert_eq!(kind_from_transport(b"airp"), OutputKind::Network);
        assert_eq!(kind_from_transport(b"bltn"), OutputKind::BuiltIn);
        assert_eq!(kind_from_transport(b"usb "), OutputKind::Usb);
        assert_eq!(kind_from_transport(b"virt"), OutputKind::Virtual);
        assert_eq!(kind_from_transport(b"????"), OutputKind::Unknown);
    }

    #[test]
    fn wireless_and_virtual_outputs_are_never_reclocked() {
        for kind in [
            OutputKind::Bluetooth,
            OutputKind::Network,
            OutputKind::Virtual,
        ] {
            assert!(!kind.allows_rate_matching(), "{kind:?}");
        }
        for kind in [
            OutputKind::BuiltIn,
            OutputKind::Usb,
            OutputKind::Hdmi,
            OutputKind::Wired,
            OutputKind::Unknown,
        ] {
            assert!(kind.allows_rate_matching(), "{kind:?}");
        }
    }
}
