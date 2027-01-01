//! Real-time pure-Rust audio front-end DSP pipeline (`src_rate` -> 16 kHz mono Int16 PCM).
//!
//! Why this exists:
//! Windows microphones typically capture at 48 kHz or 44.1 kHz. Naive point/linear decimation
//! folds high-frequency sibilants (`s`, `ş`, `ç`, `z`, `f`, `t`) from 8–24 kHz back into the
//! speech band as metallic aliasing noise, degrading streaming ASR accuracy (especially on
//! Turkic/Azerbaijani and multilingual code-switched speech).
//!
//! Pipeline stages:
//! 1. **DC-Blocking High-Pass Filter (~75 Hz, 1-pole IIR):** strips microphone DC bias, 50/60 Hz
//!    mains hum, and desk/fan rumble so both ASR and VAD only see clean voice energy.
//! 2. **Bandlimited Hann-Windowed Sinc Resampler (`fc = 7,200 Hz` < 8 kHz Nyquist):** maintains
//!    continuous cross-callback history (zero 100 Hz buffer boundary clicks) and suppresses
//!    stopband aliasing above 8 kHz by >40 dB while keeping voice formants and sibilants crisp.
//! 3. **Soft-Knee Peak Limiter (`|x| > 0.88`):** prevents plosive hard-clipping without adding
//!    distortion to normal conversational speech.

use std::f64::consts::PI;

pub const TARGET_SAMPLE_RATE: f64 = 16_000.0;
const HIGHPASS_CUTOFF_HZ: f64 = 75.0;
const ANTIALIAS_CUTOFF_HZ: f64 = 7_200.0;

/// Stateful, real-time speech front-end converting arbitrary-rate mono `f32` audio into
/// bandlimited, DC-free 16 kHz 16-bit little-endian PCM frames.
pub struct VoiceFrontEnd {
    src_rate: f64,
    step: f64,
    bypass_resample: bool,
    // Stage 1: 1-pole DC blocker state
    hp_r: f64,
    hp_prev_x: f64,
    hp_prev_y: f64,
    // Stage 2: Windowed-sinc resampler state
    fc_norm: f64,
    half_taps: usize,
    history: Vec<f32>,
    read_pos: f64,
}

impl VoiceFrontEnd {
    pub fn new(src_rate: u32) -> Self {
        let rate = (src_rate.max(8_000)) as f64;
        let step = rate / TARGET_SAMPLE_RATE;
        let bypass_resample = (rate - TARGET_SAMPLE_RATE).abs() <= 160.0;
        let hp_r = (-2.0 * PI * HIGHPASS_CUTOFF_HZ / rate).exp();

        // Low-pass cutoff strictly below target Nyquist (8 kHz) and source Nyquist (0.45 * rate).
        let fc_norm = (ANTIALIAS_CUTOFF_HZ / rate).min(0.45);
        // 4 zero-crossings per side scaled by decimation ratio keeps stopband clean and CPU tiny.
        let half_taps = if bypass_resample {
            0
        } else {
            (4.0 * step.max(1.0)).ceil().clamp(4.0, 24.0) as usize
        };

        // Pre-seed leading zeros equal to `half_taps` so the very first sample starts centered
        // at index `half_taps` without edge distortion.
        let history = vec![0.0f32; half_taps];
        let read_pos = half_taps as f64;

        Self {
            src_rate: rate,
            step,
            bypass_resample,
            hp_r,
            hp_prev_x: 0.0,
            hp_prev_y: 0.0,
            fc_norm,
            half_taps,
            history,
            read_pos,
        }
    }

    pub fn source_rate(&self) -> f64 {
        self.src_rate
    }

    /// Processes a contiguous block of mono `f32` samples in `[-1.0, 1.0]` and returns
    /// `(pcm16_le_bytes, rms)` at 16 kHz.
    pub fn process_mono(&mut self, mono: &[f32]) -> (Vec<u8>, f32) {
        if mono.is_empty() {
            return (Vec::new(), 0.0);
        }

        if self.bypass_resample {
            let mut pcm16 = Vec::with_capacity(mono.len() * 2);
            let mut energy = 0.0f64;
            for &x in mono {
                let hp = self.dc_block(x);
                let lim = soft_limit(hp);
                energy += (lim as f64) * (lim as f64);
                let s16 = (lim * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                pcm16.extend_from_slice(&s16.to_le_bytes());
            }
            let rms = (energy / mono.len() as f64).sqrt() as f32;
            return (pcm16, rms);
        }

        self.history.reserve(mono.len());
        for &x in mono {
            let hp = self.dc_block(x);
            self.history.push(hp);
        }

        let est_out = ((mono.len() as f64) / self.step).ceil() as usize + 4;
        let mut pcm16 = Vec::with_capacity(est_out * 2);
        let mut energy = 0.0f64;
        let mut count = 0usize;

        let half = self.half_taps as isize;
        let half_f = self.half_taps as f64;
        let two_fc = 2.0 * self.fc_norm;
        let limit_pos = (self.history.len() as f64) - half_f - 1.0;

        while self.read_pos <= limit_pos {
            let center = self.read_pos.floor() as isize;
            let mut acc = 0.0f64;
            let mut wsum = 0.0f64;

            for k in (center - half)..=(center + half) {
                if k < 0 || (k as usize) >= self.history.len() {
                    continue;
                }
                let d = (k as f64) - self.read_pos;
                if d.abs() >= half_f {
                    continue;
                }
                // Hann-windowed sinc anti-aliasing kernel.
                let window = 0.5 * (1.0 + (PI * d / half_f).cos());
                let arg = two_fc * d;
                let sinc = if arg.abs() < 1e-9 {
                    1.0
                } else {
                    let pix = PI * arg;
                    pix.sin() / pix
                };
                let w = two_fc * sinc * window;
                acc += (self.history[k as usize] as f64) * w;
                wsum += w;
            }

            let sample = if wsum.abs() > 1e-9 {
                (acc / wsum) as f32
            } else {
                0.0
            };
            let lim = soft_limit(sample);
            energy += (lim as f64) * (lim as f64);
            count += 1;
            let s16 = (lim * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            pcm16.extend_from_slice(&s16.to_le_bytes());
            self.read_pos += self.step;
        }

        // Discard fully consumed source samples while retaining `half_taps` of history.
        let keep_from = (self.read_pos.floor() as usize).saturating_sub(self.half_taps);
        if keep_from > 0 {
            self.history.drain(..keep_from);
            self.read_pos -= keep_from as f64;
        }

        let rms = if count > 0 {
            (energy / count as f64).sqrt() as f32
        } else {
            0.0
        };
        (pcm16, rms)
    }

    #[inline]
    fn dc_block(&mut self, x: f32) -> f32 {
        let xf = x as f64;
        let y = xf - self.hp_prev_x + self.hp_r * self.hp_prev_y;
        self.hp_prev_x = xf;
        self.hp_prev_y = y;
        y as f32
    }
}

/// Transparent soft-knee peak limiter: linear for `|x| <= 0.88`, smooth `tanh` roll-off above.
#[inline]
pub fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.88;
    const HEADROOM: f32 = 1.0 - KNEE;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let excess = (ax - KNEE) / HEADROOM;
        let shaped = KNEE + HEADROOM * excess.tanh();
        shaped.copysign(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_pcm16_rms(bytes: &[u8]) -> f64 {
        if bytes.len() < 2 {
            return 0.0;
        }
        let n = bytes.len() / 2;
        let mut sum = 0.0f64;
        for chunk in bytes.chunks_exact(2) {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
            sum += s * s;
        }
        (sum / n as f64).sqrt()
    }

    #[test]
    fn dc_blocker_eliminates_constant_offset() {
        let mut fe = VoiceFrontEnd::new(48_000);
        // Feed 0.3s of constant +0.4 DC offset; steady-state tail must be near zero.
        let dc = vec![0.4f32; 14_400];
        let (pcm, _) = fe.process_mono(&dc);
        let tail = &pcm[pcm.len() / 2..];
        let tail_rms = decode_pcm16_rms(tail);
        assert!(
            tail_rms < 0.01,
            "DC offset should settle below 0.01 RMS, got {tail_rms:.4}"
        );
    }

    #[test]
    fn anti_aliasing_passes_1khz_voice_and_suppresses_18khz_alias() {
        let rate = 48_000usize;
        let len = rate / 2; // 0.5 seconds

        // 1 kHz voice band tone -> should pass near unity amplitude.
        let voice_1k: Vec<f32> = (0..len)
            .map(|i| 0.5 * (2.0 * PI * 1_000.0 * (i as f64) / (rate as f64)).sin() as f32)
            .collect();
        let mut fe_voice = VoiceFrontEnd::new(rate as u32);
        let (pcm_voice, _) = fe_voice.process_mono(&voice_1k);
        let voice_rms = decode_pcm16_rms(&pcm_voice[pcm_voice.len() / 4..]);

        // 18 kHz out-of-band tone (would alias to 2 kHz under naive 3x decimation!) -> must be crushed.
        let alias_18k: Vec<f32> = (0..len)
            .map(|i| 0.5 * (2.0 * PI * 18_000.0 * (i as f64) / (rate as f64)).sin() as f32)
            .collect();
        let mut fe_alias = VoiceFrontEnd::new(rate as u32);
        let (pcm_alias, _) = fe_alias.process_mono(&alias_18k);
        let alias_rms = decode_pcm16_rms(&pcm_alias[pcm_alias.len() / 4..]);

        // Expected 1kHz RMS is ~0.5 / sqrt(2) ~= 0.353
        assert!(
            voice_rms > 0.30 && voice_rms < 0.40,
            "1 kHz voice passband should stay near 0.353 RMS, got {voice_rms:.4}"
        );
        let attenuation_db = 20.0 * (alias_rms.max(1e-9) / voice_rms).log10();
        assert!(
            attenuation_db < -35.0,
            "18 kHz stopband should attenuate by >35 dB, got {attenuation_db:.1} dB"
        );
    }

    #[test]
    fn chunked_streaming_matches_single_shot_with_zero_boundary_clicks() {
        let rate = 48_000usize;
        let signal: Vec<f32> = (0..9_600)
            .map(|i| 0.4 * (2.0 * PI * 850.0 * (i as f64) / (rate as f64)).sin() as f32)
            .collect();

        let mut single = VoiceFrontEnd::new(rate as u32);
        let (pcm_single, _) = single.process_mono(&signal);

        let mut streamed = VoiceFrontEnd::new(rate as u32);
        let mut pcm_streamed = Vec::new();
        for chunk in signal.chunks(480) {
            let (b, _) = streamed.process_mono(chunk);
            pcm_streamed.extend_from_slice(&b);
        }

        assert_eq!(pcm_single, pcm_streamed);
    }
}
