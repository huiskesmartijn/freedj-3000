//! KEY-LOCK warping, off the audio thread.
//!
//! A DAW warps a clip in real time; here a clip's region is time-stretched
//! once to the current tempo (and transposed) on a worker thread, and the
//! engine plays the result as an ordinary synced clip.  Its read position is
//! still tied to the clock, so while the tempo drifts a little from the one
//! it was rendered for it plays a hair fast or slow (a fraction of a
//! semitone); when the tempo settles somewhere new the UI asks for a fresh
//! render and swaps it in without a gap (`Cmd::Swap`).
//!
//! A loop is rendered from the middle pass of three back-to-back passes, so
//! the stretcher is in its steady state at both ends and the result wraps
//! round without a seam.  A one-shot is rendered once with silence after it
//! to flush the stretcher.

use opendeck_timestretch::{Engine, Stretcher};
use opendeck_types::PipelineStage;
use std::sync::{mpsc, Arc};

/// What to render.
pub struct Job {
    pub track:     usize,
    pub scene:     usize,
    /// The slot's settings generation; a result for an older one is dropped.
    pub key:       u64,
    pub audio:     Arc<Vec<f32>>,
    pub offset:    usize,
    pub frames:    usize,
    pub looped:    bool,
    /// Output speed over the source's (target tempo / source tempo).
    pub speed:     f64,
    pub semitones: f32,
    pub sr:        u32,
    /// The tempo this render is for (reported back).
    pub bpm:       f64,
}

pub struct Done {
    pub track: usize,
    pub scene: usize,
    pub key:   u64,
    pub bpm:   f64,
    pub audio: Vec<f32>,
}

/// One worker thread; jobs for a slot that has a newer job waiting are
/// skipped.
pub struct Warper {
    tx:     mpsc::Sender<Job>,
    pub rx: mpsc::Receiver<Done>,
}

impl Warper {
    pub fn new() -> Self {
        let (tx, job_rx) = mpsc::channel::<Job>();
        let (done_tx, rx) = mpsc::channel::<Done>();
        let _ = std::thread::Builder::new().name("groove-warp".into()).spawn(move || {
            while let Ok(first) = job_rx.recv() {
                // Take everything queued; keep only the newest job per slot.
                let mut jobs = vec![first];
                jobs.extend(job_rx.try_iter());
                let mut latest: Vec<Job> = Vec::new();
                for j in jobs {
                    if let Some(k) = latest.iter().position(|l| l.track == j.track && l.scene == j.scene) { latest[k] = j; }
                    else { latest.push(j); }
                }
                for j in latest {
                    let t0 = std::time::Instant::now();
                    let audio = render(&j);
                    log::debug!("groove: warped {}·{} to {:.2} BPM ({} frames) in {:.0} ms",
                                j.track + 1, j.scene + 1, j.bpm, audio.len() / 2, t0.elapsed().as_secs_f64() * 1000.0);
                    if done_tx.send(Done { track: j.track, scene: j.scene, key: j.key, bpm: j.bpm, audio }).is_err() { return; }
                }
            }
        });
        Warper { tx, rx }
    }

    pub fn submit(&self, j: Job) { let _ = self.tx.send(j); }
}

/// The stretcher for renders: Bungee (about a sixth of Rubber Band R3's
/// cost, so a tempo change re-locks the grid in a fraction of the time);
/// `OPENDECK_WARP=rubberband` (or `wsola`) picks another.
fn engine() -> Engine {
    match std::env::var("OPENDECK_WARP").ok().as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("rubberband" | "rb" | "r3") => Engine::RubberBand,
        Some("wsola") => Engine::Wsola,
        _ => Engine::Bungee,
    }
}

/// Time-stretch `j`'s region by `j.speed` (and transpose it), interleaved
/// stereo out, exactly `round(frames / speed)` frames long.
pub fn render(j: &Job) -> Vec<f32> {
    let speed = j.speed.clamp(0.25, 4.0);
    let start = (j.offset * 2).min(j.audio.len());
    let end = ((j.offset + j.frames) * 2).min(j.audio.len());
    let region = &j.audio[start..end];
    let n = region.len() / 2;
    let out_frames = (n as f64 / speed).round() as usize;
    if n < 64 || out_frames == 0 { return vec![0.0; out_frames * 2]; }
    let mut st = Stretcher::new(engine(), j.sr, 2);
    st.set_speed(speed as f32);
    st.set_pitch_semitones(j.semitones);
    // After a reset the first output frame is the first input frame (the
    // stage pads and trims its own start-up).
    st.reset();
    let latency = st.latency_frames();
    let mut out: Vec<f32> = Vec::with_capacity((out_frames * 3 + latency) * 2);
    let chunk = 1024 * 2;
    if j.looped {
        // Output frame k is input frame k·speed: the second pass starts at
        // n / speed, and is complete once the stretcher has been fed its
        // latency (and a block) past the end of it.
        let need = 2 * n + latency + 2048;
        let mut fed = 0;
        while fed < need {
            for c in region.chunks(chunk) {
                st.process(c, &mut out);
                fed += c.len() / 2;
                if fed >= need { break; }
            }
        }
        let skip = (n as f64 / speed).round() as usize;
        let mut v: Vec<f32> = out.get(skip * 2..).unwrap_or(&[]).iter().take(out_frames * 2).copied().collect();
        v.resize(out_frames * 2, 0.0);
        v
    } else {
        for c in region.chunks(chunk) { st.process(c, &mut out); }
        let silence = vec![0.0f32; chunk];
        let mut fed = 0;
        while out.len() < out_frames * 2 && fed < latency + 8 * 1024 {
            st.process(&silence, &mut out);
            fed += 1024;
        }
        out.truncate(out_frames * 2);
        out.resize(out_frames * 2, 0.0);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 220 Hz tone, stretched to 1.2× speed: the right length, and the
    /// pitch kept (zero crossings per second unchanged).
    #[test]
    fn a_loop_keeps_its_pitch_at_another_tempo() {
        let sr = 48_000;
        let frames = sr as usize * 2;
        let tone: Vec<f32> = (0..frames).flat_map(|i| {
            let v = (i as f32 / sr as f32 * 220.0 * std::f32::consts::TAU).sin() * 0.5;
            [v, v]
        }).collect();
        let job = Job { track: 0, scene: 0, key: 1, audio: Arc::new(tone), offset: 0, frames, looped: true,
                        speed: 1.2, semitones: 0.0, sr, bpm: 144.0 };
        for e in ["bungee", "rubberband"] {
            std::env::set_var("OPENDECK_WARP", e);
            let t0 = std::time::Instant::now();
            let out = render(&job);
            eprintln!("{e}: {:.0} ms for {:.1} s", t0.elapsed().as_secs_f64() * 1000.0, frames as f64 / sr as f64);
            let want = (frames as f64 / 1.2).round() as usize;
            assert_eq!(out.len(), want * 2);
            let left: Vec<f32> = out.iter().step_by(2).copied().collect();
            let mid = &left[left.len() / 4..left.len() * 3 / 4];
            let crossings = mid.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f64;
            let hz = crossings / (mid.len() as f64 / sr as f64);
            assert!((hz - 220.0).abs() < 4.0, "{e}: pitch {hz:.1} Hz");
            let rms = (mid.iter().map(|x| x * x).sum::<f32>() / mid.len() as f32).sqrt();
            assert!(rms > 0.2, "{e}: rms {rms}");
        }
        std::env::remove_var("OPENDECK_WARP");
    }

    #[test]
    fn a_one_shot_is_rendered_whole() {
        let sr = 48_000;
        let frames = 24_000;
        let audio: Vec<f32> = (0..frames).flat_map(|i| { let v = ((i / 50) % 2) as f32 * 0.4 - 0.2; [v, v] }).collect();
        let job = Job { track: 0, scene: 0, key: 1, audio: Arc::new(audio), offset: 0, frames, looped: false,
                        speed: 0.8, semitones: 3.0, sr, bpm: 100.0 };
        let out = render(&job);
        assert_eq!(out.len(), (frames as f64 / 0.8).round() as usize * 2);
        assert!(out.iter().any(|x| x.abs() > 0.05));
    }
}
