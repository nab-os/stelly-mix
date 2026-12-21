//! Where to go next: from a phrase late in the playing track into a phrase
//! early in another, scored on what a DJ weighs.
//!
//! - **Sound**: CLAP cosine between the two phrases, so a transition joins
//!   passages that sound alike rather than tracks that do on average. Within
//!   a genre every pair is 0.93–0.96, so a best pair is scored against what
//!   a good match is in this library, `SoundScale`: each track's closest few
//!   others, two deviations above their mean scoring 1. Not every pair: in a
//!   library of many genres most pairs are far apart, and against them every
//!   passable match would look excellent and the key would choose instead.
//!   Measured once over the library, not over whichever candidates a step
//!   allows, so the same pair scores the same in every step of a set.
//! - **Tempo**: how far the incoming track must be sped up or slowed down,
//!   octaves folded away; past `max_stretch` it is not a candidate at all.
//! - **Key**: steps on the Camelot wheel between the two tracks.
//! - **Energy**: loudness of the incoming phrase against the outgoing one.
//! - **Drops**: where they fall against the mix, for tracks whose drops are
//!   known. The transition runs over one phrase of the outgoing track, the
//!   incoming bass held back until the swap in the middle. The incoming
//!   track's drop landing from the swap to just after the mix is the move
//!   a DJ makes, mixing in over its build; a drop of either inside the rest
//!   is lost, the incoming one under its held-back bass, the outgoing one
//!   faded out from under itself.
//!
//! The weights are a first guess, to be tuned by ear.

use crate::library::Track;
use crate::segments::Segment;
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;

const SOUND: f64 = 0.55;
const TEMPO: f64 = 0.15;
const KEY: f64 = 0.2;
const ENERGY: f64 = 0.1;
/// Below this a key estimate is a guess, and scores as neither good nor bad.
const KEY_STRENGTH: f64 = 0.5;
/// An eight-bar phrase's own key counts from here: over a library, phrases
/// this sure agree with their track's key twice as often as they differ,
/// and the rest are as much a parallel major or minor mistaken as a real
/// change. So it is half the key score, never all of it.
const PHRASE_KEY_STRENGTH: f64 = 0.75;
/// A loudness step this large in either direction scores nothing, LU.
const ENERGY_RANGE: f64 = 6.0;
/// Two people singing at once, over the phrase the mix happens on. The ear
/// follows a voice and cannot follow two, so this is weighed heavily: at
/// its worst it costs more than a whole key step.
const CLASH: f64 = 0.25;
/// A voice on one side of a mix is how a great many of them are made, so
/// mixing away from a singer mid-phrase is worth only a little against it.
const INTERRUPTS: f64 = 0.08;
/// The incoming track dropping as the mix hands over to it.
const DROP_LANDS: f64 = 0.1;
/// A drop lost inside the mix: more than a key step, less than two voices.
const DROP_CUT: f64 = 0.15;
/// How far under a library's usual best pairs a pair's sound may be before
/// it is no mix at all, in spreads of `SoundScale`. Tempo, key and energy
/// alone score well over a third, which carried a film score into metal in
/// three steps. Over a real library the best pairs fall in two: alike, 0.9
/// and over, and unrelated, 0.7 and under, a tenth of them; anywhere from
/// two spreads to six under the mean parts the two the same, so four.
const SOUND_FLOOR_SPREADS: f64 = 4.0;

#[derive(Debug, Clone)]
pub struct Options {
    /// Largest tempo change allowed, as a fraction: 0.06 is ±6%.
    pub max_stretch: f64,
    /// The tempo the incoming track will play at, when it is not the playing
    /// track's own: a set held at one tempo. Stretch is measured from it.
    pub tempo: Option<f64>,
    /// What a best pair's sound is scored against; `SoundScale::of` the
    /// library, ideally.
    pub sound: SoundScale,
    /// Where the sounds of the pairs of tracks weighed are kept, from one
    /// plan to the next; none works each out every time.
    pub pairs: Option<std::sync::Arc<PairCache>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_stretch: 0.06,
            tempo: None,
            sound: SoundScale::default(),
            pairs: None,
        }
    }
}

/// How many shards a `PairCache` splits its pairs among, so the threads
/// weighing a library at once seldom wait on each other.
const PAIR_SHARDS: usize = 64;

/// The sound of every pair of phrases two tracks would be mixed through —
/// out of one's second half, into the other's first — kept for the next
/// plan that weighs the same two: the costly part of weighing a pair, and
/// the same whatever the tempo or the scale it is scored at. A night is
/// planned in many stretches over mostly the same tracks, and planned again
/// over many of them.
///
/// Tracks are told apart by where they are, so a cache is for one library's
/// tracks, which stay put while it is in use: a new library wants a new one.
/// Past `most` sounds held, a few each pair, it starts again empty.
pub struct PairCache {
    shards: Vec<std::sync::Mutex<PairShard>>,
    held: std::sync::atomic::AtomicUsize,
    most: usize,
}

/// Each pair's sounds by where its two tracks are: see `PairCache`.
type PairShard = std::collections::HashMap<(usize, usize), std::sync::Arc<[f32]>>;

impl std::fmt::Debug for PairCache {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "PairCache({} pairs)", self.held.load(std::sync::atomic::Ordering::Relaxed))
    }
}

impl PairCache {
    pub fn new(most: usize) -> Self {
        Self {
            shards: (0..PAIR_SHARDS).map(|_| Default::default()).collect(),
            held: Default::default(),
            most,
        }
    }

    /// How many sounds it holds, over all its pairs.
    pub fn len(&self) -> usize {
        self.held.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The sounds of `playing`'s exits against `next`'s entries, exit by
    /// exit: see `Phrases`.
    fn sounds(&self, playing: &Track, next: &Track) -> std::sync::Arc<[f32]> {
        let key = (playing as *const Track as usize, next as *const Track as usize);
        // Mixed from the addresses' higher bits, the lowest being the same
        // for every track, and the shard taken from the top of the mix.
        let mixed = ((key.0 as u64 >> 4) ^ (key.1 as u64 >> 4).rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let shard = &self.shards[(mixed >> 58) as usize % PAIR_SHARDS];
        if let Some(found) = shard.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return found.clone();
        }
        let (outs, ins) = (&playing.phrases().exits, &next.phrases().entries);
        let sounds: std::sync::Arc<[f32]> = outs.iter().flat_map(|&out| ins.iter().map(move |&into| phrase_cosine(playing, out, next, into) as f32)).collect();
        if self.held.fetch_add(sounds.len(), std::sync::atomic::Ordering::Relaxed) >= self.most {
            for shard in &self.shards {
                shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
            self.held.store(sounds.len(), std::sync::atomic::Ordering::Relaxed);
        }
        shard.lock().unwrap_or_else(|e| e.into_inner()).insert(key, sounds.clone());
        sounds
    }
}

/// Where best pairs' sounds sit across a library: their mean and spread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoundScale {
    pub mean: f64,
    pub spread: f64,
}

/// Tracks whose closest matches set a library's scale, at most: enough for
/// a steady mean, few enough to take well under a second.
const SCALE_TRACKS: usize = 60;
/// How many of each one's closest matches in the library count: the
/// candidates a good next track is chosen among.
const SCALE_CLOSEST: usize = 10;
/// Tracks each is compared with, at most: past this a fixed spread of the
/// library stands for it, and its closest few for the library's closest ten.
const SCALE_SAMPLE: usize = 3000;

impl Default for SoundScale {
    /// Within a genre every pair is 0.93–0.96: what is used without a
    /// library to measure.
    fn default() -> Self {
        Self {
            mean: 0.945,
            spread: 0.0075,
        }
    }
}

impl SoundScale {
    /// Measured over `tracks`: for up to `SCALE_TRACKS` of them, spread
    /// through the library, the `SCALE_CLOSEST` best pairs with any other
    /// track, copies of the same recording left out. The same tracks every
    /// time for the same library.
    pub fn of<T: Borrow<Track>>(tracks: &[T]) -> Self {
        let usable: Vec<&Track> = tracks.iter().map(Borrow::borrow).filter(|t: &&Track| !t.segments.is_empty()).collect();
        let n = usable.len();
        if n < 3 {
            return Self::default();
        }
        let sample: Vec<&Track> = if n <= SCALE_SAMPLE {
            usable.clone()
        } else {
            (0..SCALE_SAMPLE).map(|i| usable[i * n / SCALE_SAMPLE]).collect()
        };
        // The library's closest ten are, in a sample of it, its closest few.
        let closest = ((SCALE_CLOSEST * sample.len()) as f64 / n as f64).round().max(1.0) as usize;
        let closest = closest.min(sample.len().saturating_sub(1)).max(1);
        let measured = SCALE_TRACKS.min(n);
        let nearest = |i: usize| -> Vec<f64> {
            let a = usable[i * n / measured];
            let mut near: Vec<f64> = sample
                .iter()
                .filter(|b| b.path != a.path && !same_recording(a, b))
                .filter_map(|b| best_sound(a, b))
                .collect();
            near.sort_by(|x, y| y.total_cmp(x));
            near.truncate(closest);
            near
        };
        // Each track against the whole library: spread over the cores.
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(measured);
        let sounds: Vec<f64> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..threads)
                .map(|t| scope.spawn(move || (t..measured).step_by(threads).flat_map(nearest).collect::<Vec<f64>>()))
                .collect();
            handles.into_iter().flat_map(|h| h.join().expect("a scale thread panicked")).collect()
        });
        if sounds.len() < 3 {
            return Self::default();
        }
        let count = sounds.len() as f64;
        let mean = sounds.iter().sum::<f64>() / count;
        let spread = (sounds.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / count).sqrt();
        Self {
            mean,
            // A library of near-copies would make every difference a chasm.
            spread: spread.max(0.002),
        }
    }

    /// 0..1: two spreads under the mean is a 0, two over a 1.
    pub fn score(&self, sound: f64) -> f64 {
        (((sound - self.mean) / self.spread + 2.0) / 4.0).clamp(0.0, 1.0)
    }

    /// The least sound a pair may have and still be a mix; see
    /// `SOUND_FLOOR_SPREADS`.
    pub fn floor(&self) -> f64 {
        self.mean - SOUND_FLOOR_SPREADS * self.spread
    }
}

/// Whether two library entries are the same recording: a FLAC and an MP3 of
/// it, a copy in a playlist folder, a rip of the video. Their lengths agree
/// to a couple of seconds, and either their names do once track numbers and
/// punctuation are set aside, or their audio does, phrase for phrase.
pub fn same_recording(a: &Track, b: &Track) -> bool {
    if (a.analysis.seconds - b.analysis.seconds).abs() > SAME_LENGTH {
        return false;
    }
    let (a, b) = (a.fingerprint(), b.fingerprint());
    (!a.name.is_empty() && a.name == b.name) || dot(&a.sound, &b.sound) > 0.98
}

/// Whether two entries are one song, whatever the edit: an album version and
/// its radio edit, a remaster, a live take, a remix. Two of them in one set
/// is the same song twice, which `same_recording`, held to one length,
/// lets through. The artist and title as the source gave them, else the file
/// name; either way with whatever is in brackets set aside, where catalogues
/// put the edit, the version and their own ids.
pub fn same_song(a: &Track, b: &Track) -> bool {
    let (a, b) = (&a.fingerprint().song, &b.fingerprint().song);
    !a.is_empty() && a == b
}

/// The song a track is, as `same_song` compares it: worked out once a track,
/// kept in its fingerprint, as it is asked of every pair a plan weighs.
pub(crate) fn song(track: &Track) -> String {
    let name = match &track.origin {
        Some(origin) => format!("{} {}", origin.item.artist, origin.item.title),
        None => track.name(),
    };
    let mut depth = 0usize;
    let bare: String = name
        .chars()
        .filter(|c| match c {
            '(' | '[' => {
                depth += 1;
                false
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        })
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect();
    // A leading track number is the file's, not the song's.
    bare.trim_start_matches(|c: char| c.is_ascii_digit()).to_string()
}

/// How far apart two copies of a recording's lengths can be, seconds.
const SAME_LENGTH: f64 = 2.0;

fn dot(a: &[f32], b: &[f32]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>() as f64
}

/// `transitions` with one per recording, best first kept: copies are looked
/// for only among what is about as long, so a long list costs no more than
/// its length.
///
/// Of those, only the first `limit` that `keep` takes: the copies are still
/// told apart among all of the list above them, so they are the same ones.
fn one_per_recording<T: Borrow<Track>>(transitions: Vec<Transition>, others: &[T], keep: impl Fn(&Transition) -> bool, limit: usize) -> Vec<Transition> {
    let mut out: Vec<Transition> = Vec::new();
    // Every recording met so far, kept or not, by its length.
    let mut by_length: std::collections::HashMap<i64, Vec<usize>> = std::collections::HashMap::new();
    for transition in transitions {
        if out.len() >= limit {
            break;
        }
        let track = others[transition.to].borrow();
        let second = track.analysis.seconds.round() as i64;
        let reach = SAME_LENGTH.ceil() as i64 + 1;
        let copy = (second - reach..=second + reach)
            .filter_map(|s| by_length.get(&s))
            .flatten()
            .any(|&k| same_recording(others[k].borrow(), track));
        if !copy {
            by_length.entry(second).or_default().push(transition.to);
            if keep(&transition) {
                out.push(transition);
            }
        }
    }
    out
}

/// The closest any phrase late in `playing` comes to one early in `next`,
/// if `next` has a phrase to come in on.
fn best_sound(playing: &Track, next: &Track) -> Option<f64> {
    let (outs, ins) = (playing.phrases(), next.phrases());
    outs.exits.iter().flat_map(|&out| ins.entries.iter().map(move |&into| phrase_cosine(playing, out, next, into))).max_by(f64::total_cmp)
}

/// How a transition hands over, when it is not left to the render's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Blend {
    /// The mids and highs cross over the phrase, the basses trade at the
    /// downbeat in the middle.
    BassSwap,
    /// Everything crosses over the phrase, equal-power.
    Crossfade,
    /// One track gives way to the other in a few milliseconds, at the
    /// downbeat in the middle.
    Cut,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transition {
    /// Index of the incoming track in the list it was chosen from.
    pub to: usize,
    /// Segment of the playing track to mix out of.
    pub out: usize,
    /// Segment of the incoming track to mix into.
    pub into: usize,
    pub score: f64,
    pub sound: f64,
    /// Incoming tempo over the one it will play at, the outgoing track's or
    /// the set's, octaves folded: 1.02 is 2% faster.
    pub ratio: f64,
    pub key_steps: Option<u32>,
    /// Incoming loudness minus outgoing, LU.
    pub energy: Option<f64>,
    /// Seconds of the incoming track's own after the mix starts where its
    /// drop lands, when it lands as the mix hands over to it.
    pub drop_lands: Option<f64>,
    /// Whether a drop of either track falls inside the mix and is lost.
    pub cuts_drop: bool,
    /// How it is blended; none leaves it to the render's `bass_swap`.
    pub blend: Option<Blend>,
}

impl Transition {
    /// What the drops add to a transition's score, or take from it.
    fn drop_score(&self) -> f64 {
        DROP_LANDS * self.drop_lands.map_or(0.0, |_| 1.0) - DROP_CUT * if self.cuts_drop { 1.0 } else { 0.0 }
    }
}

/// What a transition does with the drops, in a few words, if anything:
/// for a line that lists it.
pub fn drops_note(drop_lands: Option<f64>, cuts_drop: bool) -> Option<String> {
    match (drop_lands, cuts_drop) {
        (_, true) => Some("mixes over a drop".into()),
        (Some(at), false) => Some(format!("drops {at:.0}s in")),
        (None, false) => None,
    }
}

/// A track's drops, if they are known and were found the way this build
/// finds them; none otherwise, which is nothing known, not no drops.
fn drops(track: &Track) -> &[f64] {
    track.analysis.drops.as_ref().filter(|d| d.current()).map_or(&[], |d| &d.at)
}

/// How a mix out of `out` in `playing` into `into` in `next`, `ratio` the
/// incoming tempo over the one it plays at, sits with their drops: where the
/// incoming one lands, in its own seconds from the mix's start, when it
/// lands from the swap to a bar after the mix; and whether a drop of either
/// falls in the rest of it. A beat's grace either side: a drop is placed by
/// the audio, and can sit a little before the bar line it belongs to.
fn drop_fit(playing: &Track, out: &Segment, next: &Track, into: &Segment, ratio: f64) -> (Option<f64>, bool) {
    let length = out.end - out.start;
    let beat = |track: &Track| track.bpm().map_or(0.5, |bpm| 60.0 / bpm);
    let outgoing_cut = drops(playing).iter().any(|&d| (out.start - beat(playing)..out.end - beat(playing)).contains(&d));

    // The incoming track's own seconds run at the tempo it plays at over its own.
    let (length_in, beat_in) = (length / ratio, beat(next));
    let swap = length_in / 2.0 - beat_in;
    let mut lands = None;
    let mut incoming_cut = false;
    for &d in drops(next) {
        let from_start = d - into.start;
        if (-beat_in..swap).contains(&from_start) {
            incoming_cut = true;
        } else if (swap..=length_in + 4.0 * beat_in).contains(&from_start) {
            lands = lands.or(Some(from_start));
        }
    }
    (lands, outgoing_cut || incoming_cut)
}

/// The best transition into each of `others`, best first. The playing track
/// is mixed out of from its second half, the next one mixed into in its first.
/// `others` are tracks, or shared handles on them: a server's library holds
/// the latter, so a few tracks can be added without copying the rest.
pub fn from<T: Borrow<Track> + Sync>(playing: &Track, others: &[T], options: &Options) -> Vec<Transition> {
    from_allowed(playing, others, options, |_, _| true)
}

/// As `from`, over only the `others` that `allowed` lets through: a set's
/// planner leaves out what it has played and what is too far from its tempo.
pub fn from_allowed<T: Borrow<Track> + Sync>(
    playing: &Track,
    others: &[T],
    options: &Options,
    allowed: impl Fn(usize, &Track) -> bool + Sync,
) -> Vec<Transition> {
    from_allowed_kept(playing, others, options, allowed, |_| true, usize::MAX)
}

/// `from_allowed`, of which only the first `limit` that `keep` takes are
/// wanted, in order: the copies of a recording are told apart only as far
/// down the list as that, the same ones `from_allowed` would keep, rather
/// than all the way, which compares each with every track as long.
pub fn from_allowed_kept<T: Borrow<Track> + Sync>(
    playing: &Track,
    others: &[T],
    options: &Options,
    allowed: impl Fn(usize, &Track) -> bool + Sync,
    keep: impl Fn(&Transition) -> bool,
    limit: usize,
) -> Vec<Transition> {
    let Some(bpm) = options.tempo.or(playing.bpm()).filter(|b| b.is_finite() && *b > 0.0) else {
        return Vec::new();
    };
    let outs = &playing.phrases().exits;
    let floor = options.sound.floor();

    // Each track's best pair of phrases first, by how alike they sound and
    // how evenly the energy carries over.
    let candidate = |(to, next): (usize, &Track)| -> Option<Transition> {
        if next.path == playing.path {
            return None;
        }
        {
            // The tempo and key first: cheap, and most of a library fails
            // them, before what is allowed, which compares names.
            let fit = Fit::of(playing, next, bpm, options)?;
            if !allowed(to, next) || same_recording(playing, next) {
                return None;
            }

            // Every pair of phrases scored whole, and the best kept: a pair
            // that sounds a touch less alike but keeps two voices apart,
            // whose phrases share a key, or that lands a drop, is the better
            // mix.
            let ins = &next.phrases().entries;
            let kept = options.pairs.as_ref().map(|pairs| pairs.sounds(playing, next));
            let sound_of = |o: usize, i: usize| match &kept {
                Some(kept) => kept[o * ins.len() + i] as f64,
                None => phrase_cosine(playing, outs[o], next, ins[i]),
            };
            (0..outs.len())
                .flat_map(|o| (0..ins.len()).map(move |i| (o, i)))
                .map(|(o, i)| score_pair(playing, next, to, outs[o], ins[i], sound_of(o, i), &fit, options))
                // A pair that sounds nothing alike is no mix, however well
                // its tempo and key would carry it.
                .filter(|t| t.sound >= floor)
                .max_by(|a, b| a.score.total_cmp(&b.score))
        }
    };
    // Over every core for a large library, in order either way.
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut best: Vec<Transition> = if others.len() < 2000 || threads < 2 {
        others.iter().enumerate().filter_map(|(i, t)| candidate((i, t.borrow()))).collect()
    } else {
        let chunk = others.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let handles: Vec<_> = others
                .chunks(chunk)
                .enumerate()
                .map(|(c, part)| {
                    let candidate = &candidate;
                    scope.spawn(move || part.iter().enumerate().filter_map(|(i, t)| candidate((c * chunk + i, t.borrow()))).collect::<Vec<_>>())
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().expect("a scoring thread panicked")).collect()
        })
    };

    best.sort_by(|a, b| b.score.total_cmp(&a.score));
    // One way into each recording: the best of its copies.
    one_per_recording(best, others, keep, limit)
}

/// What two tracks share whatever phrases are mixed: the tempo ratio, the key
/// distance, and the tempo's part of the score.
struct Fit {
    ratio: f64,
    key_steps: Option<u32>,
    track_key: f64,
    tempo: f64,
}

impl Fit {
    /// None when the stretch to `bpm` is more than `options` allows, or `next`
    /// has no tempo.
    fn of(playing: &Track, next: &Track, bpm: f64, options: &Options) -> Option<Fit> {
        let ratio = fold(next.bpm()? / bpm);
        let stretch = (ratio - 1.0).abs();
        if stretch > options.max_stretch {
            return None;
        }
        let key_steps = match (&playing.analysis.key, &next.analysis.key) {
            (Some(a), Some(b)) if a.strength >= KEY_STRENGTH && b.strength >= KEY_STRENGTH => a.distance(b),
            _ => None,
        };
        Some(Fit {
            ratio,
            key_steps,
            track_key: key_score(key_steps),
            // No stretch allowed: only an exact tempo got here, which fits
            // fully, rather than 0/0.
            tempo: if options.max_stretch > 0.0 { TEMPO * (1.0 - stretch / options.max_stretch) } else { TEMPO },
        })
    }
}

/// One phrase pair scored whole. `from_allowed` and `pairs` both score
/// through this, so a pair never scores differently in the two.
#[allow(clippy::too_many_arguments)]
fn score_pair(playing: &Track, next: &Track, to: usize, out: usize, into: usize, sound: f64, fit: &Fit, options: &Options) -> Transition {
    let (a, b) = (&playing.segments[out], &next.segments[into]);
    let energy = a.loudness.zip(b.loudness).map(|(a, b)| b - a);
    let energy_score = energy.map_or(0.5, |e| 1.0 - (e.abs() / ENERGY_RANGE).min(1.0));
    let phrase_key = match (&a.key, &b.key) {
        (Some(x), Some(y)) if x.strength >= PHRASE_KEY_STRENGTH && y.strength >= PHRASE_KEY_STRENGTH => Some(key_score(x.distance(y))),
        _ => None,
    };
    let key = phrase_key.map_or(fit.track_key, |p| (fit.track_key + p) / 2.0);
    // Voices: a track nobody has listened to scores as it always did, so the
    // ranking only changes where something is known.
    let out_voice = playing.vocals.as_ref().map_or(0.0, |heard| heard.how_much(out));
    let into_voice = next.vocals.as_ref().map_or(0.0, |heard| heard.how_much(into));
    let (drop_lands, cuts_drop) = drop_fit(playing, a, next, b, fit.ratio);
    let mut transition = Transition {
        to,
        out,
        into,
        score: 0.0,
        sound,
        ratio: fit.ratio,
        key_steps: fit.key_steps,
        energy,
        drop_lands,
        cuts_drop,
        blend: None,
    };
    transition.score = SOUND * options.sound.score(sound) + fit.tempo + KEY * key + ENERGY * energy_score
        - CLASH * out_voice * into_voice
        - INTERRUPTS * out_voice.max(into_voice)
        + transition.drop_score();
    transition
}

/// Every way from `playing` into `next` (track `to`): each phrase pair
/// `from_allowed` would consider, scored as it scores them, above the sound
/// floor and within the stretch allowed from `options.tempo` (or the playing
/// track's), best first. With `out_after`, only out phrases starting at or
/// after that second of `playing`, and then from anywhere in it rather than
/// only its second half: a mix now leaves from the soonest way out.
pub fn pairs(playing: &Track, next: &Track, to: usize, options: &Options, out_after: Option<f64>) -> Vec<Transition> {
    let Some(bpm) = options.tempo.or(playing.bpm()).filter(|b| b.is_finite() && *b > 0.0) else {
        return Vec::new();
    };
    if next.path == playing.path || same_recording(playing, next) {
        return Vec::new();
    }
    let Some(fit) = Fit::of(playing, next, bpm, options) else {
        return Vec::new();
    };
    let outs: Vec<usize> = match out_after {
        Some(after) => (0..playing.segments.len()).filter(|&i| playing.segments[i].start >= after).collect(),
        None => playing.phrases().exits.clone(),
    };
    let floor = options.sound.floor();
    let ins = &next.phrases().entries;
    let mut ways: Vec<Transition> = outs
        .iter()
        .flat_map(|&out| ins.iter().map(move |&into| (out, into)))
        .map(|(out, into)| score_pair(playing, next, to, out, into, phrase_cosine(playing, out, next, into), &fit, options))
        .filter(|t| t.sound >= floor)
        .collect();
    // Of equal scores the later pair first, as `max_by` picks in `from_allowed`.
    ways.reverse();
    ways.sort_by(|a, b| b.score.total_cmp(&a.score));
    ways
}

/// Steps round the Camelot wheel as a score: the same key or a neighbour is
/// a safe mix, two steps an audible one, further a clash. Unknown is neither.
fn key_score(steps: Option<u32>) -> f64 {
    match steps {
        Some(0) => 1.0,
        Some(1) => 0.8,
        Some(2) => 0.4,
        Some(_) => 0.0,
        None => 0.5,
    }
}

/// The segments a track can be mixed into: those in its first half that
/// start on a downbeat, so the bars of the two tracks line up. A lead-in
/// from the first beat that is not a bar's first is left out.
pub(crate) fn entries(track: &Track) -> Vec<usize> {
    let downbeats = &track.analysis.downbeats;
    let on_bar = |i: &usize| {
        let start = track.segments[*i].start;
        downbeats.iter().any(|d| (d - start).abs() < 1e-3)
    };
    let first = half(track, true);
    let aligned: Vec<usize> = first.iter().copied().filter(on_bar).collect();
    // A track without downbeats to go by still gets its first half.
    if aligned.is_empty() && downbeats.is_empty() {
        first
    } else {
        aligned
    }
}

/// Segment indices in a track's first half, or its second. A track too short
/// to have both gets all of them.
pub(crate) fn half(track: &Track, first: bool) -> Vec<usize> {
    let middle = track.analysis.seconds / 2.0;
    let picked: Vec<usize> = track
        .segments
        .iter()
        .enumerate()
        .filter(|(_, s)| if first { s.end <= middle + 1e-6 } else { s.start >= middle - 1e-6 })
        .map(|(i, _)| i)
        .collect();
    if picked.is_empty() {
        (0..track.segments.len()).collect()
    } else {
        picked
    }
}

/// A tempo ratio moved by octaves to within a tritone of 1: a 174 track
/// after an 87 one is a 1.0, not a 2.0. A ratio that is no tempo, of or to
/// zero, is infinitely far: no octave brings it near.
pub fn fold(mut ratio: f64) -> f64 {
    if !ratio.is_finite() || ratio <= 0.0 {
        return f64::INFINITY;
    }
    while ratio > std::f64::consts::SQRT_2 {
        ratio /= 2.0;
    }
    while ratio < std::f64::consts::FRAC_1_SQRT_2 {
        ratio *= 2.0;
    }
    ratio
}

/// The cosine of phrase `out` of `playing` and `into` of `next`, their
/// lengths kept with the tracks: only the dot product is worked out here.
fn phrase_cosine(playing: &Track, out: usize, next: &Track, into: usize) -> f64 {
    let (na, nb) = (playing.phrases().norms[out], next.phrases().norms[into]);
    (dot_lanes(&playing.segments[out].embedding, &next.segments[into].embedding) / (na * nb).max(1e-9)) as f64
}

/// The dot product in `LANES` lanes: the innermost loop of planning a set,
/// run for every pair of phrases weighed.
fn dot_lanes(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0f32; LANES];
    let (a_chunks, b_chunks) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    let (a_rest, b_rest) = (a_chunks.remainder(), b_chunks.remainder());
    for (x, y) in a_chunks.zip(b_chunks) {
        for lane in 0..LANES {
            lanes[lane] += x[lane] * y[lane];
        }
    }
    lanes.iter().sum::<f32>() + a_rest.iter().zip(b_rest).map(|(x, y)| x * y).sum::<f32>()
}

/// Lanes summed side by side: a float sum in one chain can't be reordered,
/// so the compiler can't spread it over vector registers; eight chains can.
const LANES: usize = 8;

/// The cosine of two embeddings, the dot product and both lengths in one
/// pass over them, eight lanes at a time: what `phrase_cosine` works out
/// with the lengths kept, checked against it.
#[cfg(test)]
fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let (mut dot, mut aa, mut bb) = ([0f32; LANES], [0f32; LANES], [0f32; LANES]);
    let (a_chunks, b_chunks) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    let (a_rest, b_rest) = (a_chunks.remainder(), b_chunks.remainder());
    for (x, y) in a_chunks.zip(b_chunks) {
        for lane in 0..LANES {
            dot[lane] += x[lane] * y[lane];
            aa[lane] += x[lane] * x[lane];
            bb[lane] += y[lane] * y[lane];
        }
    }
    let (mut dot, mut aa, mut bb) = (dot.iter().sum::<f32>(), aa.iter().sum::<f32>(), bb.iter().sum::<f32>());
    for (x, y) in a_rest.iter().zip(b_rest) {
        dot += x * y;
        aa += x * x;
        bb += y * y;
    }
    (dot / (aa.sqrt() * bb.sqrt()).max(1e-9)) as f64
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A copy of a track, changed, weighs its phrases as it now is, not
    /// as the track it was copied from was worked out.
    #[test]
    fn a_copy_forgets_its_phrases() {
        let one = track("Artist - One", &[0, 1, 2, 3, 4, 5, 6, 7], false);
        let exits = one.phrases().exits.clone();
        let mut longer = one.clone();
        longer.analysis.seconds *= 1.5;
        assert_ne!(longer.phrases().exits, exits);
    }

    /// The pairs spread over every shard, not a few: tracks sit at
    /// addresses alike in their lowest bits.
    #[test]
    fn pairs_spread_over_the_shards() {
        let library: Vec<Track> = (0..40).map(|i| track(&format!("Artist - {i}"), &[0, 1, 2, 3], false)).collect();
        let cache = PairCache::new(usize::MAX);
        for a in &library {
            for b in &library {
                cache.sounds(a, b);
            }
        }
        let used = cache.shards.iter().filter(|shard| !shard.lock().unwrap().is_empty()).count();
        assert!(used > PAIR_SHARDS * 3 / 4, "{used} of {PAIR_SHARDS} shards");
    }

    #[test]
    fn the_cosine_is_the_same_in_eight_lanes() {
        let a: Vec<f32> = (0..515).map(|i| ((i * 37 % 101) as f32 - 50.0) / 50.0).collect();
        let b: Vec<f32> = (0..515).map(|i| ((i * 53 % 89) as f32 - 44.0) / 44.0).collect();
        let dot: f64 = a.iter().zip(&b).map(|(x, y)| (*x as f64) * (*y as f64)).sum();
        let norm = |v: &[f32]| v.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>().sqrt();
        assert!((cosine(&a, &b) - dot / (norm(&a) * norm(&b))).abs() < 1e-5);
        assert_eq!(cosine(&[0.0; 9], &[1.0; 9]), 0.0);
        let lanes = dot_lanes(&a, &b) as f64 / (norm(&a) * norm(&b));
        assert!((lanes - dot / (norm(&a) * norm(&b))).abs() < 1e-5);
    }

    use crate::segments::Segment;
    use crate::{Analysis, Grid};

    /// A 120 BPM track of 8-bar phrases (16s each), whose phrase `i` sounds
    /// like direction `sounds[i]` plus a little of a shared one.
    pub(crate) fn track(name: &str, sounds: &[usize], lead_in_off_bar: bool) -> Track {
        let phrase = 16.0;
        let embedding = |d: usize| {
            let mut v = vec![0.2f32; 512];
            v[d] = 1.0;
            v
        };
        let mut segments: Vec<Segment> = sounds
            .iter()
            .enumerate()
            .map(|(i, &d)| Segment {
                start: 8.0 + i as f64 * phrase,
                end: 8.0 + (i + 1) as f64 * phrase,
                loudness: Some(-8.0),
                brightness: None,
                onset_rate: None,
                key: None,
                embedding: embedding(d),
            })
            .collect();
        // A tail of its own length after the phrases, so that no two test
        // tracks pass for copies of one recording.
        let tail = name.bytes().map(f64::from).sum::<f64>() % 10.0 * 3.0;
        let seconds = 8.0 + sounds.len() as f64 * phrase + tail;
        let downbeats: Vec<f64> = (0..).map(|b| 8.0 + b as f64 * 2.0).take_while(|&d| d < seconds).collect();
        if lead_in_off_bar {
            // A lead-in from a beat that is not a bar's first, sounding like
            // anything at all.
            segments.insert(0, Segment { start: 1.5, end: 8.0, embedding: embedding(0), ..segments[0].clone() });
        }
        Track {
            path: name.into(),
            size: 0,
            modified: 0,
            version: crate::library::VERSION,
            bpm_range: crate::tempo::DJ_BPM,
            origin: None,
            vocals: None,
            fingerprint: Default::default(),
            phrases: Default::default(),
            analysis: Analysis {
                seconds,
                grid: Some(Grid { bpm: 120.0, first_beat: 0.0, rms_ms: 0.0, on_grid: 1.0, steady: true }),
                key: None,
                loudness: Some(-8.0),
                beats: (0..).map(|b| b as f64 * 0.5).take_while(|&t| t < seconds).collect(),
                downbeats,
                downbeat_confidence: 1.0,
                phrases: Vec::new(),
                sections: Vec::new(),
                drops: None,
            },
            segments,
        }
    }

    /// A track with a voice in every phrase, for weighing clashes.
    fn singing(mut track: Track) -> Track {
        let phrases = vec![crate::vocals::SPEAKS + 0.3; track.segments.len()];
        track.vocals = Some(crate::vocals::Heard { version: crate::vocals::VERSION, track: phrases[0], phrases });
        track
    }

    /// A voice in the given phrases only.
    fn singing_in(mut track: Track, phrases: &[usize]) -> Track {
        let scores: Vec<f64> = (0..track.segments.len())
            .map(|i| if phrases.contains(&i) { crate::vocals::SPEAKS + 0.3 } else { crate::vocals::SPEAKS - 0.3 })
            .collect();
        track.vocals = Some(crate::vocals::Heard { version: crate::vocals::VERSION, track: 0.0, phrases: scores });
        track
    }

    #[test]
    fn a_pair_that_keeps_two_voices_apart_beats_a_closer_sounding_clash() {
        let options = Options { sound: SoundScale { mean: 0.99, spread: 0.01 }, ..Default::default() };
        // Mixed out of in its second half, phrases 4 and 5 here. Out of 4
        // into 0 sounds the same but both sing there; out of 5 into 1 sounds
        // a hair less alike, and nobody does.
        let playing = singing_in(track("a", &[0, 1, 2, 3, 7, 8], false), &[4]);
        let mut next = singing_in(track("b", &[7, 8, 9, 4, 5, 6], false), &[0]);
        next.segments[1].embedding[8] = 0.9;
        let best = from(&playing, std::slice::from_ref(&next), &options);
        let chosen = best.first().expect("a way across");
        assert_eq!((chosen.out, chosen.into), (5, 1), "{chosen:?}");
    }

    #[test]
    fn phrases_in_one_key_beat_a_pair_that_only_sounds_as_alike() {
        let key = |tonic: &str, scale: &str| crate::key::Key::new(tonic, scale, 0.9);
        let mut playing = track("a", &[0, 1, 2, 3, 7, 7], false);
        let mut next = track("b", &[7, 4, 5, 6, 8, 9], false);
        // Out of 4 and out of 5 sound the same into 0; only 4 shares its key.
        playing.segments[4].key = key("A", "minor");
        playing.segments[5].key = key("D#", "major");
        next.segments[0].key = key("A", "minor");
        let best = from(&playing, std::slice::from_ref(&next), &Options::default());
        let chosen = best.first().expect("a way across");
        assert_eq!((chosen.out, chosen.into), (4, 0), "{chosen:?}");
    }

    #[test]
    fn one_song_is_one_song_whatever_the_edit() {
        let named = |name: &str| track(name, &[0, 1], false);
        let album = named("Jamiroquai - Rock Dust Light Star [2629679]");
        assert!(same_song(&album, &named("Jamiroquai - Rock Dust Light Star (Radio Edit) [2629664]")));
        assert!(same_song(&album, &named("07 Jamiroquai - Rock Dust Light Star")));
        assert!(same_song(&album, &named("jamiroquai - rock dust, light star (2010 Remaster)")));
        assert!(!same_song(&album, &named("Jamiroquai - Blue Skies [2629680]")));
        assert!(!same_song(&named("[1]"), &named("(2)")), "nothing left of a name is no song");
    }

    #[test]
    fn a_track_that_sounds_nothing_alike_is_no_mix() {
        let options = Options { sound: SoundScale { mean: 0.9, spread: 0.05 }, ..Default::default() };
        let playing = track("a", &[0, 1, 2, 3, 4, 5], false);
        let alike = track("b", &[0, 1, 2, 3, 4, 5], false);
        // Same tempo, same everything, but nothing in common to hear.
        let mut unrelated = track("c", &[0, 1, 2, 3, 4, 5], false);
        for segment in &mut unrelated.segments {
            segment.embedding = vec![0.0; 512];
            segment.embedding[500] = 1.0;
        }
        let offered: Vec<usize> = from(&playing, &[alike, unrelated], &options).iter().map(|t| t.to).collect();
        assert_eq!(offered, vec![0], "only the one that sounds alike");
    }

    #[test]
    fn two_voices_at_once_score_below_one_or_none() {
        let options = Options { sound: SoundScale { mean: 0.9, spread: 0.05 }, ..Default::default() };
        let best = |a: Track, b: Track| from(&a, std::slice::from_ref(&b), &options).first().map(|t| t.score);

        let quiet = track("a", &[0, 1, 2, 3, 4, 5], false);
        let other = track("b", &[0, 1, 2, 3, 4, 5], false);
        let neither = best(quiet.clone(), other.clone()).expect("a way across");
        let one = best(singing(quiet.clone()), other.clone()).expect("a way across");
        let both = best(singing(quiet), singing(other)).expect("a way across");

        assert!(one < neither, "mixing away from a singer costs a little: {one} vs {neither}");
        assert!(both < one, "two of them at once costs much more: {both} vs {one}");
        assert!(
            (neither - both) > (neither - one) * 2.0,
            "the clash is the heavy part, not the interruption"
        );
    }

    fn dropping_at(mut track: Track, at: &[f64]) -> Track {
        track.analysis.drops = Some(crate::drops::Drops::new(at.to_vec()));
        track
    }

    #[test]
    fn the_incoming_drop_lands_as_the_mix_hands_over() {
        let options = Options { sound: SoundScale { mean: 0.9, spread: 0.05 }, ..Default::default() };
        let playing = track("a", &[1, 1, 7, 7, 7, 7], false);
        let plain = track("b", &[7, 7, 7, 7, 7, 7], false);
        // Phrases 16s from 8s: a drop at 40s ends phrase 1 and starts phrase 2.
        let dropping = dropping_at(plain.clone(), &[40.0]);
        let without = &from(&playing, std::slice::from_ref(&plain), &options)[0];
        let with = &from(&playing, std::slice::from_ref(&dropping), &options)[0];
        assert_eq!(with.into, 1, "in over the build, the drop at the hand-over");
        assert_eq!(with.drop_lands, Some(16.0));
        assert!(!with.cuts_drop);
        assert!(with.score > without.score, "{} vs {}", with.score, without.score);
    }

    #[test]
    fn a_drop_inside_the_mix_is_not_mixed_over() {
        let options = Options { sound: SoundScale { mean: 0.9, spread: 0.05 }, ..Default::default() };
        let next = track("b", &[7, 7, 7, 7, 7, 7], false);
        // The playing track's last phrases sound the same; its last one
        // drops halfway through.
        let playing = track("a", &[1, 1, 1, 7, 7, 7], false);
        let plain = &from(&playing, std::slice::from_ref(&next), &options)[0];
        assert_eq!(plain.out, 5, "alike, the last of equals");
        let dropping = dropping_at(playing.clone(), &[96.0]);
        let best = &from(&dropping, std::slice::from_ref(&next), &options)[0];
        assert_ne!(best.out, 5, "not out of the phrase the drop is in");
        assert!(!best.cuts_drop);

        // An incoming drop in the mix's first half, under its held-back bass,
        // is lost too: from every way in it costs.
        let early: Vec<f64> = next.segments.iter().map(|s| s.start + 4.0).collect();
        let swallowed = from(&playing, &[dropping_at(next.clone(), &early)], &options);
        assert!(swallowed[0].cuts_drop && swallowed[0].score < plain.score - 0.1);
    }

    #[test]
    fn a_track_nobody_listened_to_scores_as_it_always_did() {
        let options = Options { sound: SoundScale { mean: 0.9, spread: 0.05 }, ..Default::default() };
        let (a, b) = (track("a", &[0, 1, 2, 3], false), track("b", &[0, 1, 2, 3], false));
        assert!(a.vocals.is_none() && b.vocals.is_none());
        let scored = from(&a, std::slice::from_ref(&b), &options);
        assert!(!scored.is_empty(), "no voices known is not a reason to refuse a mix");
    }

    #[test]
    fn a_pair_scores_the_same_whatever_else_is_allowed() {
        let playing = track("a", &[1, 1, 2, 2], false);
        let library: Vec<Track> = (0..6).map(|i| track(&format!("t{i}"), &[2 + i % 3, 3, 4, 5], false)).collect();
        let options = Options {
            sound: SoundScale::of(&library),
            ..Default::default()
        };
        let alone = from_allowed(&playing, &library, &options, |i, _| i == 0);
        let among = from_allowed(&playing, &library, &options, |_, _| true);
        let score = |ts: &[Transition]| ts.iter().find(|t| t.to == 0).unwrap().score;
        assert_eq!(score(&alone), score(&among));
        // And alone it is not a middling 0.5 by default: it sounds like the
        // playing track's end, more than most pairs do.
        assert!(score(&alone) > 0.8, "{}", score(&alone));
    }

    #[test]
    fn pairs_best_is_from_allowed_choice() {
        let playing = track("a", &[1, 1, 2, 2], false);
        let next = track("b", &[2, 3, 4, 5], false);
        let options = Options::default();
        let chosen = &from(&playing, std::slice::from_ref(&next), &options)[0];
        let ways = pairs(&playing, &next, 0, &options, None);
        assert_eq!((ways[0].out, ways[0].into, ways[0].score), (chosen.out, chosen.into, chosen.score));
        assert!(ways[0].blend.is_none());
    }

    #[test]
    fn pairs_are_sorted_and_distinct() {
        let playing = track("a", &[1, 1, 2, 2], false);
        let next = track("b", &[2, 3, 4, 5], false);
        let ways = pairs(&playing, &next, 0, &Options::default(), None);
        assert!(ways.len() > 1);
        assert!(ways.windows(2).all(|w| w[0].score >= w[1].score));
        let mut seen = std::collections::HashSet::new();
        assert!(ways.iter().all(|t| seen.insert((t.out, t.into))));
    }

    #[test]
    fn pairs_out_after_skips_earlier_phrases() {
        let playing = track("a", &[1, 1, 2, 2], false);
        let next = track("b", &[2, 3, 4, 5], false);
        let after = playing.segments[1].start;
        let ways = pairs(&playing, &next, 0, &Options::default(), Some(after));
        assert!(!ways.is_empty());
        assert!(ways.iter().all(|t| playing.segments[t.out].start >= after));
        assert!(ways.iter().any(|t| playing.segments[t.out].start < playing.analysis.seconds / 2.0), "first-half phrases are offered after it");
        let all = pairs(&playing, &next, 0, &Options::default(), None);
        assert!(all.iter().all(|t| playing.segments[t.out].start >= playing.analysis.seconds / 2.0 - 1e-6));
    }

    #[test]
    fn pairs_out_of_tempo_is_empty() {
        let playing = track("a", &[1, 1, 2, 2], false);
        let next = track("b", &[2, 3, 4, 5], false);
        let options = Options { tempo: Some(160.0), ..Default::default() };
        assert!(pairs(&playing, &next, 0, &options, None).is_empty());
    }

    #[test]
    fn nothing_is_mixed_into_a_lead_in_that_starts_off_the_bar() {
        let playing = track("a", &[1, 1, 7, 7], false);
        // The off-bar lead-in sounds just like the playing track's end; the
        // phrases do not.
        let next = track("b", &[3, 4, 5, 6], true);
        let mut lead = next.clone();
        lead.segments[0].embedding = playing.segments[3].embedding.clone();
        let best = &from(&playing, std::slice::from_ref(&lead), &Options::default())[0];
        assert!(lead.analysis.downbeats.contains(&lead.segments[best.into].start), "into {}", best.into);
        assert_ne!(best.into, 0);
    }

    #[test]
    fn copies_of_a_recording_are_one_recording() {
        let a = track("03 - HANK J", &[1, 2, 3], false);
        let mut renamed = a.clone();
        renamed.path = "01 - Hank J..flac".into();
        assert!(same_recording(&a, &renamed), "by name, numbers and dots aside");
        let mut ripped = a.clone();
        ripped.path = "hank j official video [x8Fz]".into();
        assert!(same_recording(&a, &ripped), "by sound, under another name");
        ripped.analysis.seconds += 10.0;
        assert!(!same_recording(&a, &ripped), "an extended mix is another recording");
        // Nothing is mixed into a copy of what is playing.
        assert!(from(&a, std::slice::from_ref(&renamed), &Options::default()).is_empty());
        // And of two copies to go into, the next list holds one.
        let playing = track("c", &[1, 2, 3], false);
        assert_eq!(from(&playing, &[a.clone(), renamed.clone()], &Options::default()).len(), 1);
        let other = track("b", &[4, 5, 6], false);
        assert!(!same_recording(&a, &other));
    }

    #[test]
    fn a_tempo_of_zero_finds_nothing_rather_than_hanging() {
        let playing = track("a", &[1, 2], false);
        let others = vec![track("b", &[1, 2], false)];
        let options = Options { tempo: Some(0.0), ..Default::default() };
        assert!(from(&playing, &others, &options).is_empty());
    }

    #[test]
    fn octaves_fold_away() {
        assert!((fold(174.0 / 87.0) - 1.0).abs() < 1e-9);
        assert!((fold(160.0 / 155.0) - 160.0 / 155.0).abs() < 1e-9);
        assert!((fold(80.0 / 155.0) - 160.0 / 155.0).abs() < 1e-9);
        // No tempo is no answer, and no hang.
        for nonsense in [0.0, -1.0, f64::INFINITY, f64::NAN, 120.0 / 0.0] {
            assert_eq!(fold(nonsense), f64::INFINITY, "{nonsense}");
        }
    }
}
