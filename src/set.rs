//! Planning a set: a chain of transitions from a first track, no track twice,
//! as long as asked for.
//!
//! The set keeps the first track's tempo, as many DJs do, so every track in
//! it is ranked by its stretch from that tempo, not from the one before:
//! otherwise a run of 155s scores as perfect while each is played 3% fast. Greedy picking takes the best next step and can walk into a
//! corner where every way on is poor, so a beam of the best partial sets is
//! carried forward, each grown by its best few next steps, and the set with
//! the best average transition wins.

use std::collections::HashSet;
use crate::library::Track;
use crate::transitions::{self, fold, same_recording, same_song, Transition};
use std::borrow::Borrow;

#[derive(Debug, Clone)]
pub struct Options {
    /// Seconds of music the set should reach.
    pub seconds: f64,
    /// Largest tempo change from the set's tempo, as a fraction.
    pub max_stretch: f64,
    /// Partial sets carried forward.
    pub beam: usize,
    /// Next steps tried from each.
    pub branch: usize,
    /// Least set seconds a track plays, from its transition in to the start
    /// of its transition out: without it a track can come in and go out
    /// again a phrase later, barely heard.
    pub min_play: f64,
    /// How much each library track sounds like what the set should, 0..1,
    /// from `text::scores`: tracks under `LIKE_FLOOR` are left out, and the
    /// rest count towards a transition's score.
    pub like: Option<Vec<f64>>,
    /// A transition scoring under this is not taken, however good the rest
    /// of the set: the plan maximises the average, which one bad transition
    /// can hide in.
    pub min_transition: f64,
    /// Tracks the plan may not use, by their place in the library: what a
    /// set already holds before the part being planned again.
    pub avoid: Vec<usize>,
    /// How alike two tracks' sounds usually are, measured already: the
    /// library's when it is a part of one measured once, as a night planned
    /// in stretches is. `None` measures it over `library`, which is most of
    /// a short plan's time.
    pub sound: Option<transitions::SoundScale>,
    /// The tempo the plan plays at, every track stretched to it: that of the
    /// run it carries on, when it is one stretch of a longer one, which is
    /// rendered at its first track's tempo. `None` plays at the first
    /// track's own.
    pub tempo: Option<f64>,
    /// Where the sounds of the pairs weighed are kept for the next plan:
    /// see `transitions::PairCache`.
    pub pairs: Option<std::sync::Arc<transitions::PairCache>>,
}



/// The default `min_transition`: with sound scored against each track's
/// closest matches, a sound that is merely typical of them scores under 0.5,
/// and a floor there stopped half the sets tried after a few tracks.
pub const MIN_TRANSITION: f64 = 0.35;

/// Rank under which a track is too far from the set's description to play.
const LIKE_FLOOR: f64 = 0.6;
/// How much sounding like the description counts, against a transition's
/// own score, which is 0..1.
const LIKE_WEIGHT: f64 = 0.3;

impl Default for Options {
    fn default() -> Self {
        Self {
            seconds: 30.0 * 60.0,
            max_stretch: 0.06,
            beam: 8,
            branch: 6,
            min_play: 90.0,
            like: None,
            min_transition: MIN_TRANSITION,
            avoid: Vec::new(),
            sound: None,
            tempo: None,
            pairs: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    /// Indices into the library, in playing order.
    pub tracks: Vec<usize>,
    /// `transitions[k]` takes `tracks[k]` into `tracks[k + 1]`; its `to` is
    /// an index into the library.
    pub transitions: Vec<Transition>,
    /// Set seconds up to the last transition.
    pub seconds: f64,
    pub score: f64,
}

impl Plan {
    pub fn mean_score(&self) -> f64 {
        self.score / self.transitions.len().max(1) as f64
    }
}

/// The best set from `library[first]` that reaches `options.seconds`, or the
/// longest one there is if the library runs out first.
pub fn plan<T: Borrow<Track> + Sync>(library: &[T], first: usize, options: &Options) -> Option<Plan> {
    let master = options.tempo.filter(|bpm| bpm.is_finite() && *bpm > 0.0).or_else(|| library[first].borrow().bpm())?;
    let ranking = transitions::Options {
        max_stretch: options.max_stretch,
        tempo: Some(master),
        sound: options.sound.unwrap_or_else(|| transitions::SoundScale::of(library)),
        pairs: options.pairs.clone(),
    };

    let mut beam = vec![Plan {
        tracks: vec![first],
        transitions: Vec::new(),
        seconds: 0.0,
        score: 0.0,
    }];
    let mut finished: Vec<Plan> = Vec::new();
    while !beam.is_empty() {
        let mut grown = Vec::new();
        for plan in &beam {
            let steps = grow(library, plan, options, &ranking, master, &[], None);
            if steps.is_empty() {
                finished.push(plan.clone());
            }
            for next in steps {
                if next.seconds >= options.seconds {
                    finished.push(next);
                } else {
                    grown.push(next);
                }
            }
        }
        grown.sort_by(|a, b| b.mean_score().total_cmp(&a.mean_score()));
        grown.truncate(options.beam);
        beam = grown;
    }

    // Long enough first, then the best transitions.
    let long_enough = finished.iter().any(|p| p.seconds >= options.seconds);
    finished
        .into_iter()
        .filter(|p| !long_enough || p.seconds >= options.seconds)
        .max_by(|a, b| {
            if long_enough {
                a.mean_score().total_cmp(&b.mean_score())
            } else {
                a.seconds.total_cmp(&b.seconds)
            }
        })
}

/// `plan` grown by each of its best few next steps: tracks not already in it
/// or in `options.avoid` or `also_avoid`, nor another edit of one of those,
/// played long enough before leaving and moved to well enough.
fn grow<T: Borrow<Track> + Sync>(
    library: &[T],
    plan: &Plan,
    options: &Options,
    ranking: &transitions::Options,
    master: f64,
    also_avoid: &[usize],
    only: Option<&HashSet<usize>>,
) -> Vec<Plan> {
    let rate = |track: &Track| track.bpm().map_or(1.0, |bpm| fold(bpm / master));
    let last = *plan.tracks.last().expect("a plan has a first track");
    let playing = library[last].borrow();
    // Where the playing track came in, in its own seconds.
    let entered = plan.transitions.last().map_or(0.0, |t| playing.segments[t.into].start);
    let liked = |i: usize| options.like.as_ref().map_or(1.0, |like| like[i]);
    let long_enough = |step: &Transition| (playing.segments[step.out].start - entered) * rate(playing) >= plays_for(playing, rate(playing), options);
    let good = |step: &Transition| step.score >= options.min_transition;
    let steps = transitions::from_allowed_kept(playing, library, ranking, |i, next| {
        // Nor another edit of a song already in it.
        let played = plan.tracks.iter().chain(&options.avoid).chain(also_avoid).any(|&p| p == i || same_recording(library[p].borrow(), next) || same_song(library[p].borrow(), next));
        only.is_none_or(|only| only.contains(&i)) && !played && steady(next) && liked(i) >= LIKE_FLOOR
    }, |step| long_enough(step) && good(step), options.branch);
    steps
        .into_iter()
        .map(|step| {
            let leaves = playing.segments[step.out].start;
            let mut next = plan.clone();
            next.seconds += (leaves - entered) * rate(playing);
            next.score += step.score + options.like.as_ref().map_or(0.0, |_| LIKE_WEIGHT * liked(step.to));
            next.tracks.push(step.to);
            next.transitions.push(step);
            next
        })
        .collect()
}

/// A set from `library[first]` that arrives at `library[last]` through
/// `between` tracks, every transition at `first`'s tempo, or none if no way
/// reaches `last` within the stretch allowed. The beam grows `between` steps,
/// and only sets whose last middle track has a way into `last` are kept, the
/// best average transition winning. `last` is a given, so it need not be
/// steady nor liked, but no middle track is it or another edit of it.
pub fn bridge<T: Borrow<Track> + Sync>(library: &[T], first: usize, last: usize, between: usize, options: &Options) -> Option<Plan> {
    if first == last {
        return None;
    }
    let master = options.tempo.filter(|bpm| bpm.is_finite() && *bpm > 0.0).or_else(|| library[first].borrow().bpm())?;
    let ranking = transitions::Options {
        max_stretch: options.max_stretch,
        tempo: Some(master),
        sound: options.sound.unwrap_or_else(|| transitions::SoundScale::of(library)),
        pairs: options.pairs.clone(),
    };
    let closer = library[last].borrow();
    // The tracks that mix into `last` at all: the run's last middle track is
    // one of them. Looked for first, so a run into a track nothing mixes
    // into is given up at once, and the beam's last step keeps to them
    // rather than growing blind and finding at the end that none arrive.
    let arrive = |i: usize| {
        i != first
            && i != last
            && steady(library[i].borrow())
            && transitions::pairs(library[i].borrow(), closer, last, &ranking, None).iter().any(|step| step.score >= options.min_transition)
    };
    let into_last: HashSet<usize> = if between == 0 {
        HashSet::new()
    } else {
        let found: HashSet<usize> = (0..library.len()).filter(|&i| arrive(i)).collect();
        if found.is_empty() {
            return None;
        }
        found
    };
    let mut beam = vec![Plan {
        tracks: vec![first],
        transitions: Vec::new(),
        seconds: 0.0,
        score: 0.0,
    }];
    for step in 0..between {
        let only = (step + 1 == between).then_some(&into_last);
        let mut grown: Vec<Plan> = beam.iter().flat_map(|plan| grow(library, plan, options, &ranking, master, &[last], only)).collect();
        grown.sort_by(|a, b| b.mean_score().total_cmp(&a.mean_score()));
        grown.truncate(options.beam);
        beam = grown;
    }

    beam.into_iter()
        .filter_map(|mut plan| {
            let playing = library[*plan.tracks.last().expect("a plan has a first track")].borrow();
            let entered = plan.transitions.last().map_or(0.0, |t| playing.segments[t.into].start);
            let rate = playing.bpm().map_or(1.0, |bpm| fold(bpm / master));
            let step = transitions::pairs(playing, closer, last, &ranking, None)
                .into_iter()
                .find(|step| (playing.segments[step.out].start - entered) * rate >= plays_for(playing, rate, options) && step.score >= options.min_transition)?;
            plan.seconds += (playing.segments[step.out].start - entered) * rate;
            plan.score += step.score;
            plan.tracks.push(last);
            plan.transitions.push(step);
            Some(plan)
        })
        .max_by(|a, b| a.mean_score().total_cmp(&b.mean_score()))
}

/// The share of itself a track too short for `min_play` plays before it
/// leaves: two thirds, so a short one is still heard for most of it.
const SHORT_PLAYS: f64 = 2.0 / 3.0;

/// The set seconds `track`, playing at `rate`, plays before mixing out:
/// `options.min_play`, or two thirds of it for a track shorter than that,
/// which would otherwise never leave and end the set on itself.
fn plays_for(track: &Track, rate: f64, options: &Options) -> f64 {
    options.min_play.min(track.analysis.seconds * rate * SHORT_PLAYS)
}

/// Whether a track keeps one tempo, so a set can play it at one rate and
/// stay on the beat. One that drifts, a live drummer, a rubato, drifts off
/// the beat of whatever it is mixed with: a set leaves it out, as it already
/// would not start on one.
pub fn steady(track: &Track) -> bool {
    track.analysis.grid.as_ref().is_some_and(|g| g.steady)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transitions::tests::track;

    #[test]
    fn a_set_leaves_out_a_track_whose_tempo_drifts() {
        let phrases = [0, 1, 2, 3, 4, 5, 6, 7];
        let mut drifting = track("Artist - Song [101]", &phrases, false);
        drifting.analysis.grid.as_mut().unwrap().steady = false;
        let library = vec![track("Artist - Outro", &phrases, false), drifting, track("Artist - Closer", &phrases, false)];
        let plan = plan(&library, 0, &Options { seconds: 6.0 * 60.0 * 60.0, min_play: 10.0, ..Default::default() }).expect("a set");
        assert_eq!(plan.tracks, vec![0, 2], "the steady ones, and not the one that drifts");
    }

    #[test]
    fn a_set_never_plays_two_edits_of_one_song() {
        // Named as local files are, by their file; all of them mix with all.
        // The test tracks all sound alike, so only their lengths, which
        // their names set, keep them from passing for copies of one
        // recording: these are each 3s or more from the rest.
        let phrases = [0, 1, 2, 3, 4, 5, 6, 7];
        let library = vec![
            track("Artist - Outro", &phrases, false),
            track("Artist - Song [101]", &phrases, false),
            track("Artist - Song (Radio Edit) [102]", &phrases, false),
            track("Artist - Closer", &phrases, false),
        ];
        let plan = plan(&library, 0, &Options { seconds: 6.0 * 60.0 * 60.0, min_play: 10.0, ..Default::default() }).expect("a set");
        assert!(plan.tracks.len() >= 3, "the set still runs through what it can: {:?}", plan.tracks);
        assert!(!(plan.tracks.contains(&1) && plan.tracks.contains(&2)), "the song twice: {:?}", plan.tracks);
    }

    fn small() -> Options {
        Options { min_play: 10.0, ..Default::default() }
    }

    /// Distinct names (their lengths set a track's tail), all mixing with all.
    fn crowd() -> Vec<Track> {
        let phrases = [0, 1, 2, 3, 4, 5, 6, 7];
        ["Artist - Outro", "Artist - Alpha [101]", "Artist - Bravo!! [102]", "Artist - Charlie [103]", "Artist - Delta [104]", "Artist - Closer"]
            .iter()
            .map(|name| track(name, &phrases, false))
            .collect()
    }

    #[test]
    fn a_scale_given_plans_as_the_one_measured() {
        // A night planned in stretches measures the library's scale once and
        // hands it to each; the plan is the same as with it measured here.
        let library = crowd();
        let measured = transitions::SoundScale::of(&library);
        let long = Options { seconds: 20.0 * 60.0, ..small() };
        let given = Options { sound: Some(measured), ..long.clone() };
        let (a, b) = (plan(&library, 0, &long).expect("a set"), plan(&library, 0, &given).expect("a set"));
        assert_eq!(a.tracks, b.tracks);
        let (a, b) = (bridge(&library, 0, 5, 2, &small()).expect("a bridge"), bridge(&library, 0, 5, 2, &Options { sound: Some(measured), ..small() }).expect("a bridge"));
        assert_eq!(a.tracks, b.tracks);
    }

    /// A bridge carrying on a run plays at the run's tempo: a closer within
    /// reach of its first track but not of the run is not reached.
    #[test]
    fn a_bridge_plays_at_the_tempo_given() {
        let mut library = crowd();
        let at = |track: &mut Track, bpm: f64| track.analysis.grid.as_mut().expect("a grid").bpm = bpm;
        for track in &mut library {
            at(track, 120.0);
        }
        at(&mut library[5], 127.0);
        assert!(bridge(&library, 0, 5, 2, &small()).is_some(), "5.8% off its first track: reached");
        assert!(bridge(&library, 0, 5, 2, &Options { tempo: Some(115.0), ..small() }).is_none(), "10.4% off the run: not");
        let plan = plan(&library, 0, &Options { tempo: Some(115.0), ..small() }).expect("a set");
        assert!(!plan.tracks.contains(&5));
    }

    /// Plans with their pairs' sounds kept are the plans without, and the
    /// next plan over the same tracks finds them kept.
    #[test]
    fn a_plan_with_its_pairs_kept_is_the_same_plan() {
        let library = crowd();
        let long = Options { seconds: 20.0 * 60.0, ..small() };
        let pairs = std::sync::Arc::new(transitions::PairCache::new(1000));
        let kept = Options { pairs: Some(pairs.clone()), ..long.clone() };
        let (a, b) = (plan(&library, 0, &long).expect("a set"), plan(&library, 0, &kept).expect("a set"));
        assert_eq!(a.tracks, b.tracks);
        assert_eq!(a.score, b.score);
        let held = pairs.len();
        assert!(held > 0);
        assert_eq!(plan(&library, 0, &kept).expect("a set").tracks, a.tracks);
        assert_eq!(pairs.len(), held, "nothing worked out again");
        assert_eq!(bridge(&library, 0, 5, 2, &small()).map(|p| p.tracks), bridge(&library, 0, 5, 2, &Options { pairs: Some(pairs.clone()), ..small() }).map(|p| p.tracks));
        // Past what it may hold, it starts again rather than growing.
        let small_cache = std::sync::Arc::new(transitions::PairCache::new(40));
        plan(&library, 0, &Options { pairs: Some(small_cache.clone()), ..long }).expect("a set");
        assert!(small_cache.len() < 40 + 64, "at most one pair's sounds past it: {}", small_cache.len());
    }

    #[test]
    fn a_bridge_starts_and_ends_where_asked() {
        let library = crowd();
        let plan = bridge(&library, 0, 5, 2, &small()).expect("a bridge");
        assert_eq!(plan.tracks.first(), Some(&0));
        assert_eq!(plan.tracks.last(), Some(&5));
        assert_eq!(plan.tracks.len(), 4);
        assert_eq!(plan.transitions.len(), 3);
        assert_eq!(plan.transitions.last().map(|t| t.to), Some(5));
    }

    #[test]
    fn a_bridge_never_repeats_or_uses_avoided() {
        let library = crowd();
        let options = Options { avoid: vec![1], ..small() };
        let plan = bridge(&library, 0, 5, 2, &options).expect("a bridge");
        let mut seen = plan.tracks.clone();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), plan.tracks.len(), "a track twice: {:?}", plan.tracks);
        assert!(!plan.tracks.contains(&1), "an avoided track: {:?}", plan.tracks);
        assert!(plan.tracks[1..plan.tracks.len() - 1].iter().all(|&i| i != 0 && i != 5));
    }

    #[test]
    fn a_bridge_to_an_unreachable_tempo_is_none() {
        let mut library = crowd();
        library[5].analysis.grid.as_mut().unwrap().bpm = 144.0;
        assert!(bridge(&library, 0, 5, 2, &small()).is_none());
        assert!(bridge(&library, 0, 5, 0, &small()).is_none());
    }

    #[test]
    fn a_bridge_of_none_between_is_the_direct_way() {
        let library = crowd();
        let plan = bridge(&library, 0, 5, 0, &small()).expect("the direct way");
        assert_eq!(plan.tracks, vec![0, 5]);
        let ranking = transitions::Options { tempo: Some(120.0), sound: transitions::SoundScale::of(&library), ..Default::default() };
        let best = transitions::pairs(&library[0], &library[5], 5, &ranking, None).into_iter().next().unwrap();
        assert_eq!((plan.transitions[0].out, plan.transitions[0].into), (best.out, best.into));
    }

    #[test]
    fn a_bridge_leaves_a_track_no_sooner_than_it_must_play() {
        let library = crowd();
        let plan = bridge(&library, 0, 5, 1, &Options { min_play: 60.0, ..small() }).expect("a bridge");
        assert!(plan.seconds >= 60.0, "{}", plan.seconds);
        // Longer than any track: whatever bridge there is leaves each track
        // after two thirds of it.
        if let Some(plan) = bridge(&library, 0, 5, 1, &Options { min_play: 1.0e6, ..small() }) {
            leaves_after_two_thirds(&library, &plan);
        }
    }

    /// Every track of `plan` but the last played two thirds of itself
    /// before mixing out, the test tracks all being at the set's tempo.
    fn leaves_after_two_thirds(library: &[Track], plan: &Plan) {
        for (k, step) in plan.transitions.iter().enumerate() {
            let playing = &library[plan.tracks[k]];
            let entered = k.checked_sub(1).map_or(0.0, |j| playing.segments[plan.transitions[j].into].start);
            let played = playing.segments[step.out].start - entered;
            assert!(played >= playing.analysis.seconds * 2.0 / 3.0 - 1e-9, "track {k} played {played}s of {}s", playing.analysis.seconds);
        }
    }

    #[test]
    fn a_track_too_short_for_min_play_leaves_after_two_thirds_of_it() {
        let library = crowd();
        let plan = plan(&library, 0, &Options { seconds: 6.0 * 60.0 * 60.0, min_play: 1.0e6, ..Default::default() }).expect("a set");
        assert!(plan.tracks.len() >= 2, "it still mixes out: {:?}", plan.tracks);
        leaves_after_two_thirds(&library, &plan);
    }
}
