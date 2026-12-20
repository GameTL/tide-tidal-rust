//! Checks on the real default output. They play quiet tones and re-clock the
//! device, so they only run when asked for, one at a time:
//!
//! `cargo test --release -p tide-audio hardware -- --ignored --nocapture --test-threads=1`

use super::*;

/// Every block the output callback produced: when, at what rate, and the left
/// channel's samples.
#[derive(Default)]
pub(crate) struct Trace {
    on: bool,
    blocks: Vec<Block>,
    samples: Vec<f32>,
}

#[derive(Clone, Copy)]
struct Block {
    at_us: u64,
    rate: u32,
    start: usize,
    frames: usize,
}

impl Trace {
    pub(crate) fn record(&mut self, rate: u32, channels: usize, data: &[f32]) {
        let frames = data.len() / channels;
        // Never grow on the audio thread: that would cause the dropouts looked for.
        if !self.on
            || self.blocks.len() == self.blocks.capacity()
            || self.samples.len() + frames > self.samples.capacity()
        {
            return;
        }
        self.blocks.push(Block {
            at_us: since_start_us(),
            rate,
            start: self.samples.len(),
            frames,
        });
        self.samples
            .extend(data.chunks_exact(channels).map(|frame| frame[0]));
    }
}

/// Amplitude of the test tones (−40 dBFS).
const LEVEL: f32 = 0.01;

struct Rig {
    player: Arc<AudioPlayer>,
    /// (time, live rate, live depth) each time CoreAudio's answer changed.
    formats: Arc<Mutex<Vec<(u64, u32, u32)>>>,
    stop: Arc<AtomicBool>,
}

impl Rig {
    fn new() -> Self {
        since_start_us();
        let player = Arc::new(AudioPlayer::new().unwrap());
        let formats = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, done) = (Arc::clone(&formats), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut last = None;
            while !done.load(Ordering::Relaxed) {
                let live = physical::current();
                if live != last
                    && let Some((rate, bits)) = live
                {
                    seen.lock().unwrap().push((since_start_us(), rate, bits));
                }
                last = live;
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        println!("output: {:?}", player.output_info());
        Self {
            player,
            formats,
            stop,
        }
    }

    /// Forget what was recorded so far and record from here.
    fn record(&self) -> u64 {
        let fresh = Trace {
            on: true,
            blocks: Vec::with_capacity(20_000),
            samples: Vec::with_capacity(96_000 * 30),
        };
        let old = std::mem::replace(&mut *self.player.shared.trace.lock().unwrap(), fresh);
        drop(old);
        since_start_us()
    }

    fn take(&self) -> Trace {
        std::mem::take(&mut *self.player.shared.trace.lock().unwrap())
    }

    fn live_at(&self, at_us: u64) -> Option<(u32, u32)> {
        let formats = self.formats.lock().unwrap();
        let i = formats.partition_point(|(t, ..)| *t <= at_us);
        formats[..i].last().map(|&(_, rate, bits)| (rate, bits))
    }

    fn changes_since(&self, from_us: u64) -> usize {
        let formats = self.formats.lock().unwrap();
        formats.iter().filter(|(t, ..)| *t > from_us).count()
    }

    /// No sound before the device had its silence at the new format.
    fn assert_settled(&self, trace: &Trace, sound: Block) {
        let opened = self
            .player
            .shared
            .glitches
            .opened_us
            .load(Ordering::Relaxed);
        let silent: usize = trace
            .blocks
            .iter()
            .filter(|b| b.at_us >= opened && b.at_us < sound.at_us)
            .map(|b| b.frames)
            .sum();
        let needed = sound.rate as usize * self.player.output_info().settle_ms() as usize / 1000;
        if opened > trace.blocks[0].at_us {
            assert!(silent >= needed, "{silent} silent frames, {needed} needed");
        }
        assert_eq!(self.live_at(sound.at_us).unwrap().0, sound.rate);
        assert_eq!(
            self.changes_since(sound.at_us),
            0,
            "the device changed under the music"
        );
    }

    fn glitches(&self) -> (u64, u64, u64) {
        let g = &self.player.shared.glitches;
        (
            g.overloads_playing.load(Ordering::Relaxed),
            g.overloads_silent.load(Ordering::Relaxed),
            g.dry.load(Ordering::Relaxed),
        )
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.player.pause();
        self.player.release_output();
    }
}

impl Trace {
    /// First audible sample at or after `from_us`: its block and its index.
    fn first_sound(&self, from_us: u64) -> Option<(Block, usize)> {
        self.blocks
            .iter()
            .filter(|b| b.at_us >= from_us)
            .find_map(|b| {
                self.samples[b.start..b.start + b.frames]
                    .iter()
                    .position(|s| *s != 0.0)
                    .map(|i| (*b, b.start + i))
            })
    }

    /// Jumps between neighbouring samples steeper than a tone of `hz` can be,
    /// as (index, size relative to the tone's level).
    fn jumps(&self, hz: f32) -> Vec<(usize, f32)> {
        let mut found = Vec::new();
        for b in &self.blocks {
            let steepest = std::f32::consts::TAU * hz / b.rate as f32 * LEVEL;
            for i in b.start.max(1)..b.start + b.frames {
                let step = (self.samples[i] - self.samples[i - 1]).abs();
                if step > steepest * 1.5 + 1e-4 {
                    found.push((i, step / LEVEL));
                }
            }
        }
        found
    }

    /// Longest time between two callbacks, as a multiple of a block's length.
    fn worst_gap(&self, from_us: u64) -> f32 {
        self.blocks
            .windows(2)
            .filter(|w| w[0].at_us >= from_us && w[0].rate == w[1].rate)
            .map(|w| (w[1].at_us - w[0].at_us) as f32 * w[0].rate as f32 / 1e6 / w[0].frames as f32)
            .fold(0.0, f32::max)
    }
}

/// A stereo tone from `from` to `from + secs`, so that two files cut from one
/// tone must join without a step.
fn tone(name: &str, rate: u32, bits: u16, hz: f32, from: f64, secs: f64) -> TrackQueueItem {
    let path = std::env::temp_dir().join(format!("tide_hw_{name}_{rate}_{bits}.wav"));
    let bytes_per = u32::from(bits / 8);
    let frames = (f64::from(rate) * secs) as u32;
    let size = frames * bytes_per * 2;
    let mut out = Vec::with_capacity(44 + size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + size).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * bytes_per * 2).to_le_bytes());
    out.extend_from_slice(&(bits / 8 * 2).to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&size.to_le_bytes());
    let first = (f64::from(rate) * from).round();
    for i in 0..frames {
        // Half a sample in: the very first one is already not zero.
        let t = (first + f64::from(i) + 0.5) / f64::from(rate);
        let s = (t * f64::from(hz) * std::f64::consts::TAU).sin() * f64::from(LEVEL);
        let n = (s * f64::from((1i32 << (bits - 1)) - 1)).round() as i32;
        for _ in 0..2 {
            out.extend_from_slice(&n.to_le_bytes()[..bytes_per as usize]);
        }
    }
    std::fs::write(&path, out).unwrap();
    TrackQueueItem {
        id: name.into(),
        title: name.into(),
        artist: "test".into(),
        file_path: path,
        duration: Duration::from_secs_f64(secs),
        loudness: None,
    }
}

fn wait(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[test]
#[ignore = "plays on the real output device"]
fn hardware_format_changes() {
    let rig = Rig::new();
    let sequence = [
        (44_100, 16),
        (44_100, 16),
        (48_000, 24),
        (96_000, 24),
        (96_000, 24),
        (44_100, 16),
        (96_000, 24),
        (88_200, 24),
        (192_000, 24),
        (48_000, 24),
        (48_000, 16),
        (176_400, 24),
        (44_100, 16),
        (48_000, 24),
        (44_100, 16),
    ];
    println!(
        "format         setup_ms sound_ms  stream  live@sound     changes open→sound_ms gap jumps overloads(play,silent,dry)"
    );
    let mut history = None;
    for (rate, bits) in sequence {
        let item = tone("change", rate, bits, 440.0, 0.0, 3.0);
        let before = rig.glitches();
        let t0 = rig.record();
        rig.player
            .play_track_at_if(item, Duration::ZERO, history, || true, |_| {})
            .unwrap();
        let setup = since_start_us() - t0;
        wait(600);
        rig.player.pause();
        wait(60);
        history = rig.player.format_info();
        let trace = rig.take();
        let (block, at) = trace.first_sound(t0).expect("the tone is heard");
        let live = rig.live_at(block.at_us).unwrap();
        let opened = rig.player.shared.glitches.opened_us.load(Ordering::Relaxed);
        let after = rig.glitches();
        println!(
            "{rate:>6}/{bits}  {:>9.1} {:>8.1}  {:>6}  {live:?} {:>6} {:>10.1} {:>9.2} {:?} {:?}",
            setup as f32 / 1e3,
            (block.at_us - t0) as f32 / 1e3,
            block.rate,
            rig.changes_since(t0),
            block.at_us.saturating_sub(opened) as f32 / 1e3,
            trace.worst_gap(block.at_us),
            trace
                .jumps(440.0)
                .iter()
                .map(|(i, size)| (*i as i64 - at as i64, *size))
                .collect::<Vec<_>>(),
            (after.0 - before.0, after.1 - before.1, after.2 - before.2),
        );
        rig.assert_settled(&trace, block);
        assert!(trace.jumps(440.0).is_empty(), "click");
        assert_eq!(after, before, "dropout");
    }
}

#[test]
#[ignore = "plays on the real output device"]
fn hardware_gapless_then_format_change() {
    let rig = Rig::new();
    for (rate, bits) in [(44_100, 16), (48_000, 24), (96_000, 24)] {
        let a = tone("gapless-a", rate, bits, 441.0, 0.0, 1.5);
        let b = tone("gapless-b", rate, bits, 441.0, 1.5, 1.5);
        let t0 = rig.record();
        rig.player.play_track(a).unwrap();
        assert!(rig.player.enqueue_next(b));
        let serial = rig.player.track_serial();
        while !rig.player.is_finished() {
            wait(5);
            assert!(since_start_us() - t0 < 10_000_000);
        }
        let trace = rig.take();
        let (block, first) = trace.first_sound(t0).unwrap();
        let heard = &trace.samples[first..];
        let sounding = heard.iter().rposition(|s| *s != 0.0).unwrap() + 1;
        println!(
            "{rate}/{bits}: {sounding} frames heard of {}, jumps {:?}, changes {}, {:?}",
            rate * 3 / (rate / block.rate).max(1),
            trace.jumps(441.0),
            rig.changes_since(block.at_us),
            rig.glitches()
        );
        assert_eq!(rig.player.track_serial(), serial + 1);
        // A tone crosses zero, but never stays there.
        assert!(!heard[..sounding].windows(3).any(|w| w == [0.0; 3]));
        // Another format is refused, so the controller starts it the silent way.
        let other = if rate == 48_000 { 44_100 } else { 48_000 };
        assert!(
            !rig.player
                .enqueue_next(tone("other", other, 24, 440.0, 0.0, 1.0))
        );
    }
}

#[test]
#[ignore = "plays on the real output device"]
fn hardware_pause_release_resume() {
    let rig = Rig::new();
    for (rate, after_ms) in [(96_000, 0u64), (48_000, 0)] {
        rig.player
            .play_track(tone("pause", rate, 24, 440.0, 0.0, 20.0))
            .unwrap();
        wait(700);
        // Plain pause and resume: nothing re-clocks.
        let t0 = rig.record();
        wait(100);
        rig.player.pause();
        wait(200);
        let resumed = since_start_us();
        rig.player.resume();
        wait(200);
        let trace = rig.take();
        let (block, _) = trace.first_sound(resumed).unwrap();
        println!(
            "{rate}: resume after {:.1} ms, changes {}, jumps {:?}",
            (block.at_us - resumed) as f32 / 1e3,
            rig.changes_since(t0),
            trace.jumps(440.0)
        );
        assert!(trace.jumps(440.0).is_empty(), "click");
        // Handed back while paused, then taken again.
        rig.player.pause();
        let position = rig.player.elapsed();
        let released = rig.player.release_output();
        wait(500 + after_ms);
        println!("  released {released}, live {:?}", physical::current());
        let t0 = rig.record();
        rig.player.resume();
        let call = since_start_us() - t0;
        wait(600);
        let trace = rig.take();
        let (block, _) = trace.first_sound(t0).unwrap();
        let live = rig.live_at(block.at_us).unwrap();
        let opened = rig.player.shared.glitches.opened_us.load(Ordering::Relaxed);
        println!(
            "  taken again: call {:.1} ms, sound {:.1} ms, open→sound {:.1} ms, stream {} live {live:?}, changes {} (after sound {}), jumps {:?}, {:?}",
            call as f32 / 1e3,
            (block.at_us - t0) as f32 / 1e3,
            block.at_us.saturating_sub(opened) as f32 / 1e3,
            block.rate,
            rig.changes_since(t0),
            rig.changes_since(block.at_us),
            trace.jumps(440.0),
            rig.glitches()
        );
        println!(
            "  position {position:?} → {:?}",
            rig.player.elapsed().saturating_sub(position)
        );
        rig.assert_settled(&trace, block);
        assert!(trace.jumps(440.0).is_empty(), "click");
    }
}

#[test]
#[ignore = "plays on the real output device"]
fn hardware_upsampling_changes_mid_track() {
    let rig = Rig::new();
    rig.player
        .play_track(tone("dsp", 48_000, 24, 440.0, 0.0, 20.0))
        .unwrap();
    wait(700);
    for tier in [2, 0, 2, 0] {
        let t0 = rig.record();
        let position = rig.player.elapsed();
        rig.player.set_upsample(tier);
        let call = since_start_us() - t0;
        wait(600);
        let trace = rig.take();
        let new_rate = rig.player.sample_rate();
        let first_new = trace
            .blocks
            .iter()
            .find(|b| b.rate == new_rate)
            .unwrap()
            .at_us;
        let (block, at) = trace.first_sound(first_new).unwrap();
        // The tone's pitch right after the switch, from its zero crossings.
        let heard = &trace.samples[at..(at + new_rate as usize / 20).min(trace.samples.len())];
        let crossings = heard
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        let opened = rig.player.shared.glitches.opened_us.load(Ordering::Relaxed);
        println!(
            "upsample {tier}: rate {new_rate}, call {:.1} ms, open→sound {:.1} ms, pitch of the first 50 ms ≈ {} Hz, jumps {:?}, moved {:?}, {:?}",
            call as f32 / 1e3,
            block.at_us.saturating_sub(opened) as f32 / 1e3,
            crossings * 20,
            trace.jumps(440.0),
            rig.player.elapsed().saturating_sub(position),
            rig.glitches(),
        );
        rig.assert_settled(&trace, block);
        assert!(trace.jumps(440.0).is_empty(), "click");
    }
}

#[test]
#[ignore = "plays on the real output device"]
fn hardware_rapid_skips() {
    let rig = Rig::new();
    // As the controller does it: pause at once, then start on another thread
    // unless a newer skip came in.
    let newest = Arc::new(AtomicU64::new(0));
    for gap_ms in [15u64, 60, 130, 250] {
        let items: Vec<_> = (0..10)
            .map(|i| {
                let (rate, bits) = [(44_100, 16), (48_000, 24), (96_000, 24)][i % 3];
                tone(&format!("skip{i}"), rate, bits, 440.0, 0.0, 5.0)
            })
            .collect();
        let t0 = rig.record();
        let mut threads = Vec::new();
        let mut last = 0;
        for item in items {
            let generation = newest.fetch_add(1, Ordering::SeqCst) + 1;
            rig.player.pause();
            last = since_start_us();
            let (player, newest) = (Arc::clone(&rig.player), Arc::clone(&newest));
            threads.push(std::thread::spawn(move || {
                player.play_track_at_if(
                    item,
                    Duration::ZERO,
                    None,
                    || newest.load(Ordering::SeqCst) == generation,
                    |_| {},
                )
            }));
            wait(gap_ms);
        }
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        wait(500);
        let trace = rig.take();
        let (block, _) = trace.first_sound(last).unwrap();
        println!(
            "every {gap_ms} ms: last skip heard after {:.1} ms, device changes {}, playing {:?}, jumps {}, {:?}",
            (block.at_us - last) as f32 / 1e3,
            rig.changes_since(t0),
            rig.player.current_id(),
            trace.jumps(440.0).len(),
            rig.glitches()
        );
        assert_eq!(rig.player.current_id().as_deref(), Some("skip9"));
        assert!(rig.player.is_playing());
        rig.assert_settled(&trace, block);
        rig.player.pause();
        wait(100);
    }
}

/// The very first play, on a stream opened a moment ago.
#[test]
#[ignore = "plays on the real output device"]
fn hardware_cold_starts() {
    for _ in 0..12 {
        let rig = Rig::new();
        let rate = rig.player.sample_rate();
        let item = tone("cold", rate, 16, 440.0, 0.0, 2.0);
        let t0 = rig.record();
        rig.player.play_track(item).unwrap();
        wait(250);
        let trace = rig.take();
        let (block, _) = trace.first_sound(t0).unwrap();
        println!(
            "{rate}: sound after {:.1} ms, {:?}",
            (block.at_us - t0) as f32 / 1e3,
            rig.glitches()
        );
        let (playing, _, dry) = rig.glitches();
        assert_eq!((playing, dry), (0, 0));
    }
}
