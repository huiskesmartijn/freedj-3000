//! The X-PAD kit: kick, snare, clap and hi-hat, as mono buffers at the
//! device rate that the real-time engine plays back (and re-pitches) by
//! index.
//!
//! The sounds are one-shots bundled with the app (`assets/xpad/*.wav`):
//! RMX-1000-style hits, each trimmed to its sound and kept as recorded
//! (mono, 16-bit, 44.1 kHz).  At start-up they are resampled to the device
//! rate, so they play at their own pitch whatever the interface runs at,
//! and raised together so the loudest peaks at [`PEAK`] (their balance as
//! recorded).  They carry no tempo: a hit is one sound, and the tempo only
//! decides when hits land (rolls, HIT QUANTIZE).
//!
//! If a bundled file can't be read, that pad falls back to a synthesised
//! sound (oscillators, filtered noise and envelopes, below).

use std::f64::consts::TAU;

/// Pad order everywhere in GROOVE.
pub const NAMES: [&str; 4] = ["KICK", "SNARE", "CLAP", "HI-HAT"];

/// The bundled one-shots, in [`NAMES`] order.
const SAMPLES: [&[u8]; 4] = [
    include_bytes!("../../assets/xpad/kick.wav"),
    include_bytes!("../../assets/xpad/snare.wav"),
    include_bytes!("../../assets/xpad/clap.wav"),
    include_bytes!("../../assets/xpad/hihat.wav"),
];

/// The loudest pad's peak after the kit is raised.
const PEAK: f32 = 0.82;

/// A 16-bit PCM WAV's samples (channels averaged) and its rate.  Enough
/// for the bundled files; anything else is an error.
fn read_wav(b: &[u8]) -> Option<(Vec<f32>, u32)> {
    if b.get(0..4)? != b"RIFF" || b.get(8..12)? != b"WAVE" { return None; }
    let u16_at = |o: usize| -> Option<u16> { Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?)) };
    let u32_at = |o: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) };
    let (mut o, mut fmt) = (12usize, None);
    while o + 8 <= b.len() {
        let (id, len) = (b.get(o..o + 4)?, u32_at(o + 4)? as usize);
        let body = o + 8;
        if id == b"fmt " {
            fmt = Some((u16_at(body)?, u16_at(body + 2)? as usize, u32_at(body + 4)?, u16_at(body + 14)?));
        } else if id == b"data" {
            let (tag, ch, sr, bits) = fmt?;
            if tag != 1 || bits != 16 || ch == 0 { return None; }
            let data = b.get(body..(body + len).min(b.len()))?;
            let frames = data.len() / (2 * ch);
            let s = |i: usize| i16::from_le_bytes([data[2 * i], data[2 * i + 1]]) as f32 / 32768.0;
            let mono = (0..frames).map(|f| (0..ch).map(|c| s(f * ch + c)).sum::<f32>() / ch as f32).collect();
            return Some((mono, sr));
        }
        o = body + len + (len & 1);
    }
    None
}

/// A bundled sound at `sr`, as recorded (gain comes later).
fn sampled(bytes: &[u8], sr: u32) -> Option<Vec<f32>> {
    let (mono, src) = read_wav(bytes)?;
    if mono.is_empty() { return None; }
    let mut v = crate::audio::resample_interleaved(&mono, 1, src, sr).ok()?;
    // Fade the last 2 ms so a sound never ends on a step.
    let n = v.len();
    let tail = ((sr as f64 * 0.002) as usize).min(n);
    for i in 0..tail { v[n - 1 - i] *= i as f32 / tail as f32; }
    Some(v)
}

/// A tiny deterministic noise source (xorshift32): the same kit every launch.
struct Noise(u32);

impl Noise {
    fn next(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (x as f64 / u32::MAX as f64) * 2.0 - 1.0
    }
}

/// RBJ cookbook biquad, transposed direct form II.  Offline only.
#[derive(Clone, Copy)]
struct Biquad { b0: f64, b1: f64, b2: f64, a1: f64, a2: f64, z1: f64, z2: f64 }

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Biquad { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0, z1: 0.0, z2: 0.0 }
    }
    fn highpass(sr: f64, f: f64, q: f64) -> Self {
        let w = TAU * f / sr;
        let (c, a) = (w.cos(), w.sin() / (2.0 * q));
        Self::new((1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0, 1.0 + a, -2.0 * c, 1.0 - a)
    }
    fn bandpass(sr: f64, f: f64, q: f64) -> Self {
        let w = TAU * f / sr;
        let (c, a) = (w.cos(), w.sin() / (2.0 * q));
        Self::new(a, 0.0, -a, 1.0 + a, -2.0 * c, 1.0 - a)
    }
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Seconds → samples at `sr`.
fn len(sr: f64, secs: f64) -> usize { (sr * secs).ceil() as usize }

/// Scale to a peak of `peak` and fade the last 2 ms so a sound never ends on a step.
fn finish(mut v: Vec<f64>, sr: f64, peak: f64) -> Vec<f32> {
    let m = v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    if m > 0.0 { for x in &mut v { *x *= peak / m; } }
    let tail = len(sr, 0.002).min(v.len());
    let n = v.len();
    for i in 0..tail { v[n - 1 - i] *= i as f64 / tail as f64; }
    v.into_iter().map(|x| x as f32).collect()
}

/// A punchy electronic kick: a sine swept down from ~170 Hz to ~48 Hz with a
/// short click on top, gently saturated.
pub fn kick(sr: f64) -> Vec<f32> {
    let n = len(sr, 0.50);
    let mut noise = Noise(0x1234_5678);
    let mut click_hp = Biquad::highpass(sr, 2500.0, 0.7);
    let mut phase = 0.0;
    let v = (0..n).map(|i| {
        let t = i as f64 / sr;
        let f = 48.0 + 125.0 * (-t / 0.032).exp();
        phase += TAU * f / sr;
        let attack = (t / 0.0008).min(1.0);
        let body = phase.sin() * (-t / 0.30).exp() * attack;
        let click = click_hp.run(noise.next()) * (-t / 0.0025).exp() * 0.35;
        ((body + click) * 1.6).tanh()
    }).collect();
    finish(v, sr, 0.85)
}

/// A snare: two detuned shell tones under band-limited noise.
pub fn snare(sr: f64) -> Vec<f32> {
    let n = len(sr, 0.32);
    let mut noise = Noise(0x9e37_79b9);
    let mut hp = Biquad::highpass(sr, 1800.0, 0.6);
    let mut bp = Biquad::bandpass(sr, 4200.0, 0.8);
    let v = (0..n).map(|i| {
        let t = i as f64 / sr;
        let f1 = 180.0 + 40.0 * (-t / 0.02).exp();
        let tone = ((TAU * f1 * t).sin() * 0.6 + (TAU * 330.0 * t).sin() * 0.35) * (-t / 0.055).exp();
        let w = noise.next();
        let rattle = (hp.run(w) * 0.7 + bp.run(w) * 0.5) * (-t / 0.11).exp();
        let attack = (t / 0.0005).min(1.0);
        ((tone * 0.55 + rattle) * attack * 1.3).tanh()
    }).collect();
    finish(v, sr, 0.8)
}

/// A hand clap: four quick noise bursts (the "flam" of several hands) and a
/// short room tail, through a mid band-pass.
pub fn clap(sr: f64) -> Vec<f32> {
    let n = len(sr, 0.38);
    let mut noise = Noise(0x0bad_cafe);
    let mut bp = Biquad::bandpass(sr, 1250.0, 1.1);
    let mut hp = Biquad::highpass(sr, 600.0, 0.7);
    let bursts = [0.0, 0.009, 0.019, 0.031];
    let v = (0..n).map(|i| {
        let t = i as f64 / sr;
        let mut env: f64 = 0.0;
        for (k, b) in bursts.iter().enumerate() {
            if t >= *b {
                let a = if k == bursts.len() - 1 { 1.0 } else { 0.75 };
                env = env.max(a * (-(t - b) / 0.0055).exp());
            }
        }
        let last = bursts[bursts.len() - 1];
        if t >= last { env = env.max(0.55 * (-(t - last) / 0.09).exp()); }
        let x = hp.run(bp.run(noise.next())) * env;
        (x * 2.2).tanh()
    }).collect();
    finish(v, sr, 0.8)
}

/// A closed hi-hat: six square waves at inharmonic ratios (the classic
/// analogue-machine recipe) plus noise, high-passed hard, short decay.
pub fn hihat(sr: f64) -> Vec<f32> {
    let n = len(sr, 0.16);
    let mut noise = Noise(0x5eed_f00d);
    let freqs = [205.3, 304.4, 369.6, 522.7, 540.0, 800.0];
    let mut hp1 = Biquad::highpass(sr, 7000.0, 0.7);
    let mut hp2 = Biquad::highpass(sr, 7000.0, 0.7);
    let mut bp = Biquad::bandpass(sr, 10_000.0, 0.9);
    let v = (0..n).map(|i| {
        let t = i as f64 / sr;
        let metal: f64 = freqs.iter().map(|f| if (t * f * 1.7).fract() < 0.5 { 1.0 } else { -1.0 }).sum::<f64>() / 6.0;
        let x = metal * 0.7 + noise.next() * 0.45;
        let y = bp.run(hp2.run(hp1.run(x)));
        let env = (-t / 0.032).exp() * (t / 0.0004).min(1.0);
        y * env
    }).collect();
    finish(v, sr, 0.7)
}

/// The four synthesised sounds at `sr`, in [`NAMES`] order.
pub fn synth_kit(sr: u32) -> [Vec<f32>; 4] {
    let sr = sr as f64;
    [kick(sr), snare(sr), clap(sr), hihat(sr)]
}

/// The four pad sounds at `sr`, in [`NAMES`] order: the bundled samples,
/// raised together so the loudest peaks at [`PEAK`].
pub fn kit(sr: u32) -> [Vec<f32>; 4] {
    let mut kit: [Option<Vec<f32>>; 4] = std::array::from_fn(|k| sampled(SAMPLES[k], sr));
    let peak = kit.iter().flatten().flat_map(|v| v.iter()).fold(0f32, |m, x| m.max(x.abs()));
    if peak > 0.0 {
        for v in kit.iter_mut().flatten() { for x in v.iter_mut() { *x *= PEAK / peak; } }
    }
    let synth = || synth_kit(sr);
    let mut fallback: Option<[Vec<f32>; 4]> = None;
    std::array::from_fn(|k| kit[k].take().unwrap_or_else(|| {
        log::warn!("X-PAD: the bundled {} didn't load; synthesised instead", NAMES[k]);
        std::mem::take(&mut fallback.get_or_insert_with(synth)[k])
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pad_sound_is_audible_finite_and_in_range() {
        for kit in [kit(48_000), synth_kit(48_000)] {
            for (name, s) in NAMES.iter().zip(kit) {
                assert!(s.len() > 4_000, "{name} too short");
                let peak = s.iter().fold(0f32, |m, x| m.max(x.abs()));
                assert!(peak > 0.5 && peak <= 0.86, "{name} peak {peak}");
                assert!(s.iter().all(|x| x.is_finite()), "{name} has NaN/inf");
                assert!(s.last().unwrap().abs() < 1e-3, "{name} ends on a step");
            }
        }
    }

    /// The bundled hits load, start at once (a pad is tight to the beat),
    /// and keep their length at any device rate: resampled, so they play at
    /// their own pitch.
    #[test]
    fn the_bundled_hits_load_at_their_own_pitch() {
        let (a, b) = (kit(44_100), kit(48_000));
        for k in 0..4 {
            let (mono, src) = read_wav(SAMPLES[k]).expect("bundled WAV reads");
            assert_eq!(src, 44_100);
            assert_eq!(a[k].len(), mono.len(), "{}: unchanged at its own rate", NAMES[k]);
            let secs = |v: &Vec<f32>, sr: f64| v.len() as f64 / sr;
            assert!((secs(&a[k], 44_100.0) - secs(&b[k], 48_000.0)).abs() < 0.001, "{}: same length in seconds", NAMES[k]);
            let onset = b[k].iter().position(|x| x.abs() > 0.05).unwrap();
            assert!(onset < 48 * 3, "{}: starts within 3 ms, at {onset}", NAMES[k]);
        }
        // Raised together: the loudest at PEAK.
        let top = b.iter().flat_map(|v| v.iter()).fold(0f32, |m, x| m.max(x.abs()));
        assert!((top - PEAK).abs() < 1e-3, "{top}");
    }
}
