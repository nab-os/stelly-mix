//! Transitions rendered to a file, to judge by ear what the scores claim: one
//! between two tracks, or a whole set of them.
//!
//! The set runs at one tempo, the first track's. Every track is resampled
//! onto it, which is what keeps the beats together, then with keylock its
//! pitch is put back where it was by Signalsmith Stretch; without, it moves
//! as on a turntable, at most a semitone at ±6%. An incoming phrase starts
//! on the outgoing one's first beat, and the transition runs over it.
//!
//! The transition is a bass swap, as a DJ does it on a mixer's EQ: the two
//! tracks' mids and highs cross over the phrase, equal-power, while the
//! incoming bass is held back until the downbeat in the middle, where the
//! basses trade places. Two kicks and two basslines never play over each
//! other. Or, with `bass_swap` off, a plain equal-power crossfade. A
//! transition can name its own blend, a bass swap, a crossfade or a cut at the
//! downbeat in the middle, whatever `bass_swap` says.
//!
//! Every track is brought to the quietest one's loudness, and the whole
//! render sits 3 dB under that, so a transition, where two play, has room; a
//! limiter catches what peaks remain.
//!
//! Each track is decoded once and mixed in as it comes, at a gain to a common
//! reference, and the whole is brought to the target at the end: the same
//! sum, with one track held at a time.

use crate::decode::Stereo;
use crate::library::Track;
use crate::transitions::{fold, Blend, Transition};
use anyhow::{ensure, Context, Result};
use std::f64::consts::{FRAC_PI_2, PI, SQRT_2};
use std::io::Write;
use std::path::Path;
use stelly_audio::decode::resample;

/// Where the bass is split from the rest.
const CROSSOVER_HZ: f64 = 150.0;
/// How long the basses take to trade places: short enough to land on the
/// beat, long enough not to click.
const SWAP_SECONDS: f64 = 0.03;
/// How long a cut takes to hand over, ending on the swap: a hard cut with its
/// edges rounded, so that it does not click.
const CUT_SECONDS: f64 = 0.010;
/// How far under the quietest track the render is set. Masters peak at full
/// scale, and two of them beat-matched, at the middle of an equal-power
/// blend, reach 1.4: 3 dB is room enough that the limiter only touches the
/// odd peak, rather than pulling every kick of the transition down and
/// leaving it 2 LU under the tracks either side.
const HEADROOM_DB: f64 = 3.0;
/// Peak level the limiter holds the render to: -1 dBFS.
const CEILING: f32 = 0.891;
const LOOKAHEAD: f64 = 0.005;
const RELEASE: f64 = 0.1;
/// What a track that cannot be measured at all, near silence, is taken to
/// be, LUFS: a master's usual level, so it is not boosted.
const UNMEASURED_LUFS: f64 = -9.0;
/// The largest resampling ratio's terms: with no more phases than this, the
/// resampler reads its taps from a table rather than computing each one.
const MAX_PHASES: u64 = 4096;

#[derive(Debug, Clone)]
pub struct Settings {
    pub keylock: bool,
    pub bass_swap: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            keylock: true,
            bass_swap: true,
        }
    }
}

/// Where things happen in a render, seconds into it.
#[derive(Debug, Clone)]
pub struct Cue {
    /// When each track starts to be heard.
    pub enters: f64,
    /// The transition out of it, and where its bass hands over, but for the
    /// last. A cut's transition is the few milliseconds it takes, and it has
    /// no bass swap.
    pub transition: Option<(f64, f64)>,
    pub swap: Option<f64>,
}

pub struct Rendered {
    pub audio: Stereo,
    pub cues: Vec<Cue>,
}

/// One transition, with `lead` seconds either side.
pub fn render(
    playing: &Track,
    a: Stereo,
    next: &Track,
    b: Stereo,
    transition: &Transition,
    lead: f64,
    settings: &Settings,
) -> Result<Rendered> {
    let out = &playing.segments[transition.out];
    let into = &next.segments[transition.into];
    // The incoming track runs `ratio` slower here, so its lead after the
    // transition is `lead / ratio` of its own seconds.
    let last_end = into.end + lead / transition.ratio;
    let mut audio = [Some(a), Some(b)];
    render_chain(
        &[playing, next],
        std::slice::from_ref(transition),
        (out.start - lead).max(0.0),
        last_end,
        settings,
        |i| audio[i].take().context("a track is loaded once"),
    )
}

/// A chain of tracks, each mixed into the next by its transition. The first
/// is heard from `first_from` of its own seconds, the last up to `last_to`.
/// `load` decodes track `i` of the chain; it is called once a track, in order,
/// and only one is held at a time.
pub fn render_chain(
    tracks: &[&Track],
    transitions: &[Transition],
    first_from: f64,
    last_to: f64,
    settings: &Settings,
    mut load: impl FnMut(usize) -> Result<Stereo>,
) -> Result<Rendered> {
    ensure!(!tracks.is_empty() && transitions.len() + 1 == tracks.len(), "a chain wants one transition fewer than tracks");
    let master = tracks[0].bpm().context("the first track has no tempo")?;
    // One second of track k lasts `rates[k]` seconds in the set.
    let rates: Vec<f64> = tracks.iter().map(|t| t.bpm().map_or(1.0, |bpm| fold(bpm / master))).collect();

    // Track k's second `x` is the set's second `offsets[k] + x * rates[k]`.
    let mut offsets = vec![-first_from * rates[0]];
    let mut windows = Vec::new();
    for (k, transition) in transitions.iter().enumerate() {
        let out = &tracks[k].segments[transition.out];
        let into = &tracks[k + 1].segments[transition.into];
        let at = |x: f64| offsets[k] + x * rates[k];
        let middle = (out.start + out.end) / 2.0;
        let swap = tracks[k]
            .analysis
            .downbeats
            .iter()
            .copied()
            .filter(|d| *d > out.start && *d < out.end)
            .min_by(|x, y| (x - middle).abs().total_cmp(&(y - middle).abs()))
            .unwrap_or(middle);
        let kind = transition.blend.unwrap_or(if settings.bass_swap { Blend::BassSwap } else { Blend::Crossfade });
        let window = (at(out.start), at(out.end), at(swap), kind);
        offsets.push(window.0 - into.start * rates[k + 1]);
        windows.push(window);
    }
    let n = tracks.len();
    let enters: Vec<f64> = (0..n).map(|k| if k == 0 { 0.0 } else { windows[k - 1].0 }).collect();
    let leaves: Vec<f64> = (0..n)
        .map(|k| if k + 1 < n { windows[k].1 } else { offsets[k] + last_to * rates[k] })
        .collect();

    // Levels: every track to the quietest one's body loudness, less headroom.
    // Each goes in at 0 dB against its own level, and the target is applied
    // once all are in and the quietest is known.
    let mut quietest = f64::INFINITY;
    let (mut left, mut right, mut rate, mut total) = (Vec::new(), Vec::new(), 0u32, 0usize);
    for k in 0..n {
        let audio = load(k)?;
        if k == 0 {
            // The first track's rate is the render's.
            rate = audio.rate;
            total = (leaves[n - 1] * rate as f64).round().max(0.0) as usize;
            (left, right) = (vec![0f32; total], vec![0f32; total]);
        }
        let sample = |seconds: f64| (seconds * rate as f64).round().max(0.0) as usize;
        let measured = body_loudness(&audio, tracks[k]).or_else(|| loudness(&audio, 0, audio.len()));
        if let Some(level) = measured {
            quietest = quietest.min(level);
        }
        let gain = db(-measured.unwrap_or(UNMEASURED_LUFS));
        let (from, to) = (sample(enters[k]), sample(leaves[k]).min(total));
        if to <= from {
            continue;
        }
        let local_from = (enters[k] - offsets[k]) / rates[k];
        let (l, r) = stretch(&audio, rate, rates[k], settings.keylock, local_from, to - from);
        drop(audio);

        let incoming = k.checked_sub(1).map(|j| windows[j]);
        let outgoing = (k + 1 < n).then(|| windows[k]);
        let gains = |i: usize| -> (f64, f64) {
            let t = (from + i) as isize;
            let s = |x: f64| (x * rate as f64).round() as isize;
            let mut g = (1.0, 1.0);
            if let Some((start, end, swap, kind)) = incoming {
                let (_, b) = blend(t, s(start), s(end), s(swap), rate, kind);
                g = (g.0 * b.0, g.1 * b.1);
            }
            if let Some((start, end, swap, kind)) = outgoing {
                let (a, _) = blend(t, s(start), s(end), s(swap), rate, kind);
                g = (g.0 * a.0, g.1 * a.1);
            }
            g
        };
        // Only a bass swap tells the bass from the rest.
        let split = incoming.is_some_and(|w| w.3 == Blend::BassSwap) || outgoing.is_some_and(|w| w.3 == Blend::BassSwap);
        for (channel, out) in [(l, &mut left), (r, &mut right)] {
            let low = if split { lowpass(&channel, rate) } else { vec![0.0; channel.len()] };
            for (i, (&x, &lo)) in channel.iter().zip(&low).enumerate() {
                let (bass, rest) = gains(i);
                out[from + i] += gain * (lo as f64 * bass + (x - lo) as f64 * rest) as f32;
            }
        }
    }
    let target = if quietest.is_finite() { quietest } else { UNMEASURED_LUFS } - HEADROOM_DB;
    let to_target = db(target);
    for v in left.iter_mut().chain(right.iter_mut()) {
        *v *= to_target;
    }
    limit(&mut left, &mut right, rate);

    let cues = (0..n)
        .map(|k| Cue {
            enters: enters[k],
            transition: windows.get(k).map(|w| match w.3 {
                Blend::Cut => (w.2 - CUT_SECONDS, w.2),
                _ => (w.0, w.1),
            }),
            swap: windows.get(k).filter(|w| w.3 == Blend::BassSwap).map(|w| w.2),
        })
        .collect();
    Ok(Rendered {
        audio: Stereo { left, right, rate },
        cues,
    })
}

/// (bass, rest) gains of the outgoing and incoming tracks at sample `t` of a
/// transition from `from` to `to`, a bass swap or a crossfade over it, or a
/// cut at `swap`.
fn blend(t: isize, from: isize, to: isize, swap: isize, rate: u32, kind: Blend) -> ((f64, f64), (f64, f64)) {
    // Before the transition and after it nothing moves: no trigonometry for
    // the minutes either side of it.
    let ramp = match kind {
        Blend::BassSwap => (SWAP_SECONDS * rate as f64) as isize,
        Blend::Cut => ((CUT_SECONDS * rate as f64) as isize).max(1),
        Blend::Crossfade => 0,
    };
    let (first, last) = match kind {
        Blend::BassSwap => (from.min(swap - ramp), to.max(swap)),
        Blend::Cut => (swap - ramp, swap),
        Blend::Crossfade => (from, to),
    };
    if t <= first {
        return ((1.0, 1.0), (0.0, 0.0));
    }
    if t >= last {
        return ((0.0, 0.0), (1.0, 1.0));
    }
    match kind {
        Blend::BassSwap => swap_gains(t, from, to, swap, rate),
        Blend::Crossfade | Blend::Cut => {
            let (start, end) = if kind == Blend::Cut { (first, last) } else { (from, to) };
            let fade = progress(t, start, end) * FRAC_PI_2;
            ((fade.cos(), fade.cos()), (fade.sin(), fade.sin()))
        }
    }
}

/// (bass, rest) gains of the outgoing and incoming tracks at sample `t`.
fn swap_gains(t: isize, from: isize, to: isize, swap: isize, rate: u32) -> ((f64, f64), (f64, f64)) {
    let ramp = (SWAP_SECONDS * rate as f64) as isize;
    // The basses trade over `ramp` samples ending on the beat.
    let bass_in = progress(t, swap - ramp, swap);
    let (bass_in, bass_out) = ((bass_in * FRAC_PI_2).sin(), (bass_in * FRAC_PI_2).cos());
    // The rest equal-power over the whole phrase: two tracks' mids and highs
    // add as power, so the level holds through it; crossed linearly, it dips
    // 2 LU in the middle.
    let rest = progress(t, from, to) * FRAC_PI_2;
    ((bass_out, rest.cos()), (bass_in, rest.sin()))
}

/// Peaks brought down to `CEILING` and nothing else touched: the tracks are
/// mastered loud, and turning the whole render down to fit the odd peak where
/// two of them meet would leave it quieter than either. Stereo-linked, so the
/// image does not lean. The gain is the lowest needed over the next
/// `LOOKAHEAD`, averaged over the last `LOOKAHEAD`: that reaches the needed
/// gain by the time the peak does without stepping, then recovers over
/// `RELEASE`.
fn limit(left: &mut [f32], right: &mut [f32], rate: u32) {
    let ahead = ((LOOKAHEAD * rate as f64) as usize).max(1);
    let recover = 1.0 - (-1.0 / (RELEASE * rate as f64)).exp() as f32;
    let needed: Vec<f32> = left
        .iter()
        .zip(right.iter())
        .map(|(l, r)| (CEILING / l.abs().max(r.abs()).max(1e-9)).min(1.0))
        .collect();
    let n = needed.len();

    // Lowest over [i, i + ahead), by a monotonic queue.
    let mut held = vec![1f32; n];
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for i in (0..n).rev() {
        while queue.back().is_some_and(|&j| needed[j] >= needed[i]) {
            queue.pop_back();
        }
        queue.push_back(i);
        while queue.front().is_some_and(|&j| j >= i + ahead) {
            queue.pop_front();
        }
        held[i] = needed[*queue.front().expect("just pushed")];
    }

    let (mut sum, mut gain) = (0f64, 1f32);
    for i in 0..n {
        sum += held[i] as f64;
        if i >= ahead {
            sum -= held[i - ahead] as f64;
        }
        let smoothed = (sum / (i + 1).min(ahead) as f64) as f32;
        gain = smoothed.min(gain + (1.0 - gain) * recover);
        left[i] *= gain;
        right[i] *= gain;
    }
}

/// How loud a track's main sections are, in stereo: the 80th percentile of
/// its phrases' loudness. Not the whole track's, which its intro and its
/// breakdowns pull down by however long they last; and not the analysis's
/// mono figure, which reads a wide master 3–4 dB low, by how wide it is.
fn body_loudness(audio: &Stereo, track: &Track) -> Option<f64> {
    let rate = audio.rate as f64;
    let mut phrases: Vec<f64> = track
        .segments
        .iter()
        .filter_map(|segment| {
            let from = ((segment.start * rate) as usize).min(audio.len());
            let to = ((segment.end * rate) as usize).min(audio.len());
            loudness(audio, from, to)
        })
        .collect();
    phrases.sort_by(f64::total_cmp);
    phrases.get((phrases.len() * 4 / 5).min(phrases.len().saturating_sub(1))).copied()
}

/// Integrated stereo loudness of `audio[from..to]`, LUFS; none for silence.
fn loudness(audio: &Stereo, from: usize, to: usize) -> Option<f64> {
    let mut meter = ebur128::EbuR128::new(2, audio.rate, ebur128::Mode::I).ok()?;
    meter.add_frames_planar_f32(&[&audio.left[from..to], &audio.right[from..to]]).ok()?;
    meter.loudness_global().ok().filter(|l| l.is_finite())
}

/// A level change in dB as a gain.
fn db(change: f64) -> f32 {
    10f64.powf(change / 20.0) as f32
}

/// How far `t` is from `from` to `to`, 0..1.
fn progress(t: isize, from: isize, to: isize) -> f64 {
    ((t - from) as f64 / (to - from).max(1) as f64).clamp(0.0, 1.0)
}

/// `len` samples of each channel of `b` from `from` seconds into it, at
/// `rate`, slowed or sped so one second lasts `ratio`, and with `keylock` at
/// its own pitch. Only what is needed is resampled.
fn stretch(b: &Stereo, rate: u32, ratio: f64, keylock: bool, from: f64, len: usize) -> (Vec<f32>, Vec<f32>) {
    // Samples out per sample in, as a fraction with few enough phases for the
    // resampler's table: an arbitrary rate like 44100 x 1.0225 would share no
    // short period with the source's, and every tap be computed afresh. Off by
    // well under a millisecond over a whole track.
    let (up, down) = fraction(rate as f64 * ratio / b.rate as f64, MAX_PHASES);
    // Half a second either side, for the resampler's and the pitch shifter's
    // edges to settle, cut off after.
    let margin = (b.rate / 2) as usize;
    let at = (from * b.rate as f64).round() as usize;
    let lo = at.saturating_sub(margin);
    let hi = (at + (len as f64 / ratio * b.rate as f64 / rate as f64) as usize + margin).min(b.len());
    // Where `from` lands once resampled.
    let lead = ((at - lo) as f64 * up as f64 / down as f64).round() as usize;
    // The resampler goes by the two rates' ratio alone, so the fraction's
    // terms stand in for them.
    let source = |channel: &[f32]| resample(channel.get(lo..hi.max(lo)).unwrap_or_default(), down as u32, up as u32);
    let (left, right) = (source(&b.left), source(&b.right));
    let (left, right) = if keylock && (ratio - 1.0).abs() > 1e-4 {
        transpose(&left, &right, rate, ratio)
    } else {
        (left, right)
    };
    let cut = |channel: Vec<f32>| channel.into_iter().skip(lead).take(len).collect();
    (cut(left), cut(right))
}

/// The fraction nearest `x` with neither term over `max`: the continued
/// fraction's convergents, then the best semiconvergent past the last.
fn fraction(x: f64, max: u64) -> (u64, u64) {
    let (mut p0, mut q0, mut p1, mut q1) = (0u64, 1u64, 1u64, 0u64);
    let mut rest = x;
    loop {
        let whole = rest.floor();
        let a = whole as u64;
        let (p2, q2) = (a * p1 + p0, a * q1 + q0);
        if p2 > max || q2 > max {
            // The largest step towards the next convergent that fits, if it
            // comes nearer than the last convergent did.
            if p1 > 0 && q1 > 0 {
                let k = ((max - p0) / p1).min((max - q0) / q1).min(a);
                let (ps, qs) = (k * p1 + p0, k * q1 + q0);
                if k > 0 && (ps as f64 / qs as f64 - x).abs() < (p1 as f64 / q1 as f64 - x).abs() {
                    return (ps, qs);
                }
            }
            break;
        }
        (p0, q0, p1, q1) = (p1, q1, p2, q2);
        let frac = rest - whole;
        if frac < 1e-12 {
            break;
        }
        rest = 1.0 / frac;
    }
    (p1.max(1), q1.max(1))
}

/// Pitch times `factor`, length unchanged.
fn transpose(left: &[f32], right: &[f32], rate: u32, factor: f64) -> (Vec<f32>, Vec<f32>) {
    let mut stretcher = signalsmith_stretch::Stretch::preset_default(2, rate);
    stretcher.set_transpose_factor(factor as f32, None);
    let input: Vec<f32> = left.iter().zip(right).flat_map(|(l, r)| [*l, *r]).collect();
    let mut output = vec![0f32; input.len()];
    stretcher.exact(&input, &mut output);
    output.chunks_exact(2).map(|lr| (lr[0], lr[1])).unzip()
}

/// Low-pass at `CROSSOVER_HZ` with a Linkwitz-Riley's slope and no phase
/// shift: one Butterworth section run forward, then back over the result.
/// The rest is the signal minus this, so the two bands add back up to exactly
/// the signal, and with no phase shift the rest really is without the bass.
///
/// Two sections both run forward, a Linkwitz-Riley proper, shift the bass by
/// half a turn around the crossover: the signal minus that keeps most of it,
/// 75 Hz louder than it came in, and the bass held back still came in.
fn lowpass(input: &[f32], rate: u32) -> Vec<f32> {
    let w = 2.0 * PI * CROSSOVER_HZ / rate as f64;
    let alpha = w.sin() / (2.0 * (1.0 / SQRT_2));
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = ((1.0 - w.cos()) / 2.0 / a0, (1.0 - w.cos()) / a0, (1.0 - w.cos()) / 2.0 / a0);
    let (a1, a2) = (-2.0 * w.cos() / a0, (1.0 - alpha) / a0);
    let section = |x: &[f64]| -> Vec<f64> {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        x.iter()
            .map(|&x0| {
                let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
                (x2, x1, y2, y1) = (x1, x0, y1, y0);
                y0
            })
            .collect()
    };
    let mut once = section(&input.iter().map(|&v| v as f64).collect::<Vec<_>>());
    once.reverse();
    let mut back = section(&once);
    back.reverse();
    back.into_iter().map(|v| v as f32).collect()
}

/// 16-bit stereo WAV, written as it goes rather than built in memory first.
pub fn write_wav(path: &Path, audio: &Stereo) -> Result<()> {
    // A WAV's sizes are 32-bit: past that it cannot say how long it is.
    let data = u32::try_from(audio.len() as u64 * 4)
        .ok()
        .filter(|d| *d <= u32::MAX - 36)
        .with_context(|| {
            let hours = (u32::MAX - 36) as f64 / 4.0 / audio.rate as f64 / 3600.0;
            format!("{} would be over a WAV's 4 GiB; at {} Hz it holds {hours:.1} hours", path.display(), audio.rate)
        })?;
    let write = || -> std::io::Result<()> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
        out.write_all(b"RIFF")?;
        out.write_all(&(36 + data).to_le_bytes())?;
        out.write_all(b"WAVEfmt ")?;
        out.write_all(&16u32.to_le_bytes())?;
        out.write_all(&1u16.to_le_bytes())?; // PCM
        out.write_all(&2u16.to_le_bytes())?; // stereo
        out.write_all(&audio.rate.to_le_bytes())?;
        out.write_all(&(audio.rate * 4).to_le_bytes())?;
        out.write_all(&4u16.to_le_bytes())?;
        out.write_all(&16u16.to_le_bytes())?;
        out.write_all(b"data")?;
        out.write_all(&data.to_le_bytes())?;
        for (l, r) in audio.left.iter().zip(&audio.right) {
            for v in [l, r] {
                out.write_all(&((v.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())?;
            }
        }
        out.flush()
    };
    write().with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44_100;

    fn sine(hz: f64, seconds: f64) -> Vec<f32> {
        (0..(seconds * RATE as f64) as usize)
            .map(|i| (0.5 * (2.0 * PI * hz * i as f64 / RATE as f64).sin()) as f32)
            .collect()
    }

    /// Frequency from upward zero crossings over the middle of a signal.
    fn frequency(signal: &[f32]) -> f64 {
        let middle = &signal[signal.len() / 4..3 * signal.len() / 4];
        let crossings = middle.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        crossings as f64 / (middle.len() as f64 / RATE as f64)
    }

    #[test]
    fn keylock_keeps_the_pitch_and_the_turntable_does_not() {
        let tone = sine(440.0, 4.0);
        let b = Stereo {
            left: tone.clone(),
            right: tone,
            rate: RATE,
        };
        // Sped up by 5%: one second of it lasts 0.95 here.
        let len = (3.0 * 0.95 * RATE as f64) as usize;
        let (locked, _) = stretch(&b, RATE, 0.95, true, 0.0, len);
        let (turntable, _) = stretch(&b, RATE, 0.95, false, 0.0, len);
        assert_eq!(locked.len(), len);
        assert!((frequency(&locked) - 440.0).abs() < 3.0, "keylock: {} Hz", frequency(&locked));
        assert!((frequency(&turntable) - 440.0 / 0.95).abs() < 3.0, "turntable: {} Hz", frequency(&turntable));
    }

    #[test]
    fn the_low_band_holds_the_bass_and_not_the_rest() {
        // RMS of (low band, the rest) over the tone's, away from the ends,
        // where a filter run both ways settles.
        let bands = |hz: f64| {
            let tone = sine(hz, 1.0);
            let low = lowpass(&tone, RATE);
            let rest: Vec<f32> = tone.iter().zip(&low).map(|(x, l)| x - l).collect();
            let rms = |v: &[f32]| (v[RATE as usize / 4..3 * RATE as usize / 4].iter().map(|x| x * x).sum::<f32>()).sqrt();
            (rms(&low) / rms(&tone), rms(&rest) / rms(&tone))
        };
        assert!(bands(50.0).0 > 0.95, "50Hz in the low band: {:?}", bands(50.0));
        assert!(bands(1000.0).0 < 0.01, "1kHz in the low band: {:?}", bands(1000.0));
        assert!(bands(1000.0).1 > 0.99, "1kHz in the rest: {:?}", bands(1000.0));
        // The rest is what the incoming track plays while its bass is held
        // back: a kick's or a bassline's fundamental must not be in it.
        assert!(bands(50.0).1 < 0.05, "50Hz in the rest: {:?}", bands(50.0));
        assert!(bands(75.0).1 < 0.1, "75Hz in the rest: {:?}", bands(75.0));
    }

    #[test]
    fn the_basses_trade_on_the_beat_and_the_level_holds() {
        let (from, to, swap) = (0, 8 * RATE as isize, 4 * RATE as isize);
        let ((a_bass, _), (b_bass, _)) = swap_gains(swap - RATE as isize, from, to, swap, RATE);
        assert_eq!((a_bass, b_bass), (1.0, 0.0));
        let ((a_bass, _), (b_bass, _)) = swap_gains(swap, from, to, swap, RATE);
        assert!(a_bass.abs() < 1e-9 && (b_bass - 1.0).abs() < 1e-9);
        for t in (from..=to).step_by(RATE as usize / 4) {
            let ((_, a_rest), (_, b_rest)) = swap_gains(t, from, to, swap, RATE);
            assert!((a_rest * a_rest + b_rest * b_rest - 1.0).abs() < 1e-9, "power at {t}");
        }
    }

    #[test]
    fn tempo_ratios_become_short_fractions_close_to_them() {
        for x in [1.0, 0.95, 1.0225, 160.0 / 155.0, 48_000.0 * 0.97 / 44_100.0, 44_100.0 * 1.06 / 48_000.0] {
            let (up, down) = fraction(x, MAX_PHASES);
            assert!(up <= MAX_PHASES && down <= MAX_PHASES, "{x}: {up}/{down}");
            let error = (up as f64 / down as f64 - x).abs() / x;
            // A millisecond over ten minutes is 1.7e-6.
            assert!(error < 1e-6, "{x}: {up}/{down} is {error:e} off");
        }
        assert_eq!(fraction(1.0, MAX_PHASES), (1, 1));
        assert_eq!(fraction(0.5, MAX_PHASES), (1, 2));
    }

    #[test]
    fn nothing_moves_outside_a_transition() {
        for kind in [Blend::BassSwap, Blend::Crossfade, Blend::Cut] {
            let (from, to, swap) = (RATE as isize, 9 * RATE as isize, 5 * RATE as isize);
            assert_eq!(blend(0, from, to, swap, RATE, kind), ((1.0, 1.0), (0.0, 0.0)));
            assert_eq!(blend(20 * RATE as isize, from, to, swap, RATE, kind), ((0.0, 0.0), (1.0, 1.0)));
            // And the shortcut meets the curve where it ends.
            let ((a_bass, a_rest), (b_bass, b_rest)) = blend(to - 1, from, to, swap, RATE, kind);
            assert!(a_rest < 1e-3 && b_rest > 0.999 && a_bass < 1e-3 && b_bass > 0.999);
        }
    }

    #[test]
    fn a_wav_is_its_header_and_its_samples() {
        let path = std::env::temp_dir().join(format!("stelly-mix-wav-{}.wav", std::process::id()));
        let audio = Stereo {
            left: vec![0.5; 100],
            right: vec![-0.5; 100],
            rate: RATE,
        };
        write_wav(&path, &audio).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(bytes.len(), 44 + 400);
        assert_eq!(&bytes[40..44], &400u32.to_le_bytes());
        assert_eq!(i16::from_le_bytes([bytes[44], bytes[45]]), 16383);
        assert_eq!(i16::from_le_bytes([bytes[46], bytes[47]]), -16383);
    }

    #[test]
    fn the_limiter_holds_the_ceiling_and_leaves_the_rest() {
        let mut left: Vec<f32> = sine(100.0, 2.0).iter().map(|v| v * 1.2).collect();
        // A quiet second after a loud one.
        for v in &mut left[RATE as usize..] {
            *v *= 0.25;
        }
        let mut right = left.clone();
        let quiet = left[RATE as usize * 3 / 2];
        limit(&mut left, &mut right, RATE);
        let peak = left.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak <= CEILING + 1e-6, "peak {peak}");
        assert!((left[RATE as usize * 3 / 2] - quiet).abs() < 1e-3, "the quiet part was touched");
    }

    /// A track of `hz`'s tone, `seconds` long.
    fn tone(hz: f64, seconds: f64) -> Stereo {
        let signal = sine(hz, seconds);
        Stereo { left: signal.clone(), right: signal, rate: RATE }
    }

    /// How much of `hz` there is in the 20 ms of `signal` around `at`
    /// seconds: a whole number of cycles of the tones used, so the other
    /// tone adds nothing.
    fn level(signal: &[f32], hz: f64, at: f64) -> f64 {
        let (from, len) = (((at - 0.010) * RATE as f64) as usize, (0.020 * RATE as f64) as usize);
        let (mut re, mut im) = (0.0, 0.0);
        for (i, v) in signal[from..from + len].iter().enumerate() {
            let phase = 2.0 * PI * hz * (from + i) as f64 / RATE as f64;
            re += *v as f64 * phase.cos();
            im += *v as f64 * phase.sin();
        }
        2.0 * re.hypot(im) / len as f64
    }

    /// Two tracks, a 1 kHz tone into a 3 kHz one over the first phrase of
    /// each, 8 to 24 seconds in, the swap at 16, as a chain.
    fn chain(downbeats: bool, blend: Option<Blend>, bass_swap: bool) -> Rendered {
        use crate::transitions::tests::track;
        let mut a = track("a", &[0, 1], false);
        let b = track("b", &[2, 3], false);
        if !downbeats {
            a.analysis.downbeats.clear();
        }
        let transition = Transition { to: 1, out: 0, into: 0, score: 0.5, sound: 0.9, ratio: 1.0, key_steps: None, energy: None, drop_lands: None, cuts_drop: false, blend };
        let settings = Settings { keylock: false, bass_swap };
        let audio = [tone(1000.0, 40.0), tone(3000.0, 40.0)];
        render_chain(&[&a, &b], &[transition], 0.0, 30.0, &settings, |i| Ok(Stereo { left: audio[i].left.clone(), right: audio[i].right.clone(), rate: RATE })).unwrap()
    }

    #[test]
    fn a_crossfade_blend_overrides_bass_swap_settings() {
        let rendered = chain(true, Some(Blend::Crossfade), true);
        assert_eq!(rendered.cues[0].swap, None);
        assert_eq!(rendered.cues[0].transition, Some((8.0, 24.0)));
        let left = &rendered.audio.left;
        // Each tone's level where it plays alone is what it is worth whole.
        let (whole_out, whole_in) = (level(left, 1000.0, 4.0), level(left, 3000.0, 28.0));
        let (out, into) = (level(left, 1000.0, 16.0) / whole_out, level(left, 3000.0, 16.0) / whole_in);
        assert!((out * out + into * into - 1.0).abs() < 1e-3, "{out} {into}");
        assert!((out - (FRAC_PI_2 / 2.0).cos()).abs() < 1e-2, "{out}");
    }

    #[test]
    fn a_cut_blend_hands_over_at_the_swap_within_10ms() {
        let rendered = chain(true, Some(Blend::Cut), true);
        let swap = 16.0;
        assert_eq!(rendered.cues[0].swap, None);
        let (start, end) = rendered.cues[0].transition.unwrap();
        assert!((start - (swap - 0.010)).abs() < 1e-9 && end == swap, "{start} {end}");
        let left = &rendered.audio.left;
        let (whole_out, whole_in) = (level(left, 1000.0, 4.0), level(left, 3000.0, 28.0));
        // The 20 ms windows sit clear of the 10 ms ramp.
        assert!((level(left, 1000.0, swap - 0.030) / whole_out - 1.0).abs() < 1e-2);
        assert!(level(left, 3000.0, swap - 0.030) / whole_in < 1e-2);
        assert!(level(left, 1000.0, swap + 0.030) / whole_out < 1e-2);
        assert!((level(left, 3000.0, swap + 0.030) / whole_in - 1.0).abs() < 1e-2);
    }

    #[test]
    fn a_track_without_downbeats_cuts_at_the_phrase_middle() {
        for blend in [Blend::Cut, Blend::Crossfade] {
            let rendered = chain(false, Some(blend), true);
            assert!(rendered.audio.left.iter().chain(&rendered.audio.right).all(|v| v.is_finite()), "{blend:?}");
            let left = &rendered.audio.left;
            let (whole_out, whole_in) = (level(left, 1000.0, 4.0), level(left, 3000.0, 28.0));
            if blend == Blend::Cut {
                // The middle of the phrase from 8 to 24.
                let (start, end) = rendered.cues[0].transition.unwrap();
                assert!((start - 15.990).abs() < 1e-9 && end == 16.0, "{start} {end}");
                assert!(level(left, 1000.0, 15.97) / whole_out > 0.99);
                assert!(level(left, 1000.0, 16.03) / whole_out < 1e-2);
                assert!(level(left, 3000.0, 16.03) / whole_in > 0.99);
            }
        }
    }

    #[test]
    fn no_blend_renders_as_before() {
        // With no blend the settings decide: a bass swap, or a crossfade.
        for (bass_swap, blend) in [(true, Blend::BassSwap), (false, Blend::Crossfade)] {
            let (none, named) = (chain(true, None, bass_swap), chain(true, Some(blend), bass_swap));
            assert_eq!(none.audio.left, named.audio.left);
            assert_eq!(none.audio.right, named.audio.right);
            assert_eq!(format!("{:?}", none.cues), format!("{:?}", named.cues));
            assert_eq!(none.cues[0].swap.is_some(), bass_swap);
        }
    }
}
