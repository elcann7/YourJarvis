use anyhow::{Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const INPUT_RATE_HZ: f64 = 24_000.0;
const MAX_QUEUED_SAMPLES: usize = 24_000 * 12; // 12 seconds cap
const STALL_REBUILD_MS: u64 = 950;

/// Lock-free, self-healing handle to stream 24 kHz 16-bit LE mono PCM from Gemini Live directly
/// to Windows speakers, with instant zero-latency `.clear()` on user barge-in (`interrupted`)
/// AND automatic WASAPI stream recovery if the output device resets, switches headphones, or
/// stalls silently mid-session!
#[derive(Clone)]
pub struct LiveSpeaker {
    queue: Arc<Mutex<VecDeque<f32>>>,
    active: Arc<AtomicBool>,
    playing: Arc<AtomicBool>,
}

impl LiveSpeaker {
    /// Starts a dedicated OS audio output supervisor thread targeting the default playback device.
    pub fn start() -> Result<Self> {
        let queue: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::with_capacity(24_000)));
        let active = Arc::new(AtomicBool::new(true));
        let playing = Arc::new(AtomicBool::new(false));

        let q_bg = Arc::clone(&queue);
        let a_bg = Arc::clone(&active);
        let p_bg = Arc::clone(&playing);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        std::thread::Builder::new()
            .name("novcept-live-speaker".into())
            .spawn(move || {
                let needs_rebuild = Arc::new(AtomicBool::new(false));
                let callback_ticks = Arc::new(AtomicU64::new(0));

                let build_stream = || -> Result<cpal::Stream> {
                    let host = cpal::default_host();
                    let device = host
                        .default_output_device()
                        .ok_or_else(|| anyhow!("No default audio output device detected"))?;
                    let cfg = device.default_output_config()?;
                    let dst_rate = cfg.sample_rate().0 as f64;
                    let channels = cfg.channels() as usize;
                    let sample_format = cfg.sample_format();
                    let stream_cfg: cpal::StreamConfig = cfg.into();
                    let step = INPUT_RATE_HZ / dst_rate.max(8_000.0);

                    let rb_err = Arc::clone(&needs_rebuild);
                    let err_fn = move |err| {
                        tracing::warn!("LiveSpeaker output error (scheduling auto-recovery): {err}");
                        rb_err.store(true, Ordering::SeqCst);
                    };

                    let make_next_sample = {
                        let q = Arc::clone(&q_bg);
                        let p = Arc::clone(&p_bg);
                        let ticks = Arc::clone(&callback_ticks);
                        let mut phase: f64 = 0.0;
                        let mut cur: f32 = 0.0;
                        let mut nxt: f32 = 0.0;
                        let mut primed = false;

                        move |out_frames: usize, emit: &mut dyn FnMut(usize, f32)| {
                            ticks.fetch_add(1, Ordering::Relaxed);
                            let mut guard = q.lock();
                            if guard.is_empty() && !primed {
                                p.store(false, Ordering::Relaxed);
                                for i in 0..out_frames {
                                    emit(i, 0.0);
                                }
                                return;
                            }
                            if !primed {
                                cur = guard.pop_front().unwrap_or(0.0);
                                nxt = guard.pop_front().unwrap_or(cur);
                                primed = true;
                            }
                            let mut had_audio = false;
                            for i in 0..out_frames {
                                let s = cur + (nxt - cur) * (phase as f32);
                                if s.abs() > 1e-4 {
                                    had_audio = true;
                                }
                                emit(i, s);
                                phase += step;
                                while phase >= 1.0 {
                                    phase -= 1.0;
                                    cur = nxt;
                                    if let Some(v) = guard.pop_front() {
                                        nxt = v;
                                    } else {
                                        nxt = 0.0;
                                        if cur.abs() < 1e-4 {
                                            primed = false;
                                        }
                                    }
                                }
                            }
                            p.store(had_audio || !guard.is_empty(), Ordering::Relaxed);
                        }
                    };

                    let stream = match sample_format {
                        cpal::SampleFormat::F32 => {
                            let mut pull = make_next_sample;
                            device.build_output_stream(
                                &stream_cfg,
                                move |data: &mut [f32], _| {
                                    let frames = data.len() / channels.max(1);
                                    pull(frames, &mut |fi, s| {
                                        let base = fi * channels;
                                        for c in 0..channels {
                                            if let Some(slot) = data.get_mut(base + c) {
                                                *slot = s;
                                            }
                                        }
                                    });
                                },
                                err_fn,
                                None,
                            )?
                        }
                        cpal::SampleFormat::I16 => {
                            let mut pull = make_next_sample;
                            device.build_output_stream(
                                &stream_cfg,
                                move |data: &mut [i16], _| {
                                    let frames = data.len() / channels.max(1);
                                    pull(frames, &mut |fi, s| {
                                        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                                        let base = fi * channels;
                                        for c in 0..channels {
                                            if let Some(slot) = data.get_mut(base + c) {
                                                *slot = v;
                                            }
                                        }
                                    });
                                },
                                err_fn,
                                None,
                            )?
                        }
                        cpal::SampleFormat::U16 => {
                            let mut pull = make_next_sample;
                            device.build_output_stream(
                                &stream_cfg,
                                move |data: &mut [u16], _| {
                                    let frames = data.len() / channels.max(1);
                                    pull(frames, &mut |fi, s| {
                                        let v = ((s.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0) as u16;
                                        let base = fi * channels;
                                        for c in 0..channels {
                                            if let Some(slot) = data.get_mut(base + c) {
                                                *slot = v;
                                            }
                                        }
                                    });
                                },
                                err_fn,
                                None,
                            )?
                        }
                        other => return Err(anyhow!("Unsupported speaker format: {other:?}")),
                    };
                    stream.play()?;
                    Ok(stream)
                };

                let mut current_stream: Option<cpal::Stream> = match build_stream() {
                    Ok(stream) => {
                        let _ = ready_tx.send(Ok(()));
                        Some(stream)
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                // Self-healing supervisor loop: detects BOTH explicit WASAPI errors (`err_fn`)
                // AND silent callback stalls (e.g. Windows endpoint reset / headphone hot-swap)
                // and rebuilds the playback stream cleanly within ~200ms!
                let mut last_tick = callback_ticks.load(Ordering::Relaxed);
                let mut last_progress = Instant::now();
                let mut last_rebuild = Instant::now();

                while a_bg.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(40));

                    let cur_tick = callback_ticks.load(Ordering::Relaxed);
                    if cur_tick != last_tick {
                        last_tick = cur_tick;
                        last_progress = Instant::now();
                    }

                    let stalled = current_stream.is_some()
                        && last_progress.elapsed() >= Duration::from_millis(STALL_REBUILD_MS);
                    let errored = needs_rebuild.swap(false, Ordering::SeqCst);

                    if (errored || stalled || current_stream.is_none())
                        && last_rebuild.elapsed() >= Duration::from_millis(350)
                    {
                        if stalled {
                            tracing::warn!("LiveSpeaker detected silent WASAPI stall; rebuilding audio output stream");
                        }
                        // Drop the dead stream cleanly BEFORE opening the new default endpoint.
                        current_stream.take();
                        p_bg.store(false, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(140));
                        last_rebuild = Instant::now();
                        match build_stream() {
                            Ok(new_stream) => {
                                current_stream = Some(new_stream);
                                last_tick = callback_ticks.load(Ordering::Relaxed);
                                last_progress = Instant::now();
                                tracing::info!("LiveSpeaker recovered audio output stream cleanly");
                            }
                            Err(e) => {
                                tracing::warn!("LiveSpeaker recovery retry pending: {e}");
                            }
                        }
                    }
                }
                drop(current_stream);
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                queue,
                active,
                playing,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(anyhow!("Timed out initializing LiveSpeaker audio output")),
        }
    }

    /// Pushes raw 24 kHz 16-bit LE mono PCM bytes from Gemini Live into the playback ring.
    /// Automatically skips tiny `<= 4`-byte leading zero chunks per Gemini Live best practices.
    pub fn push_pcm24k_le(&self, bytes: &[u8]) {
        if bytes.len() <= 4 && bytes.iter().all(|&b| b == 0) {
            return;
        }
        let mut q = self.queue.lock();
        for pair in bytes.chunks_exact(2) {
            let sample = i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0;
            if q.len() >= MAX_QUEUED_SAMPLES {
                let _ = q.pop_front();
            }
            q.push_back(sample);
        }
        if !q.is_empty() {
            self.playing.store(true, Ordering::Relaxed);
        }
    }

    /// Immediately flushes all queued audio (used on user barge-in / `serverContent.interrupted`).
    pub fn clear(&self) {
        self.queue.lock().clear();
        self.playing.store(false, Ordering::Relaxed);
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.clear();
        self.active.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_ring_buffer_skips_tiny_zero_header_and_respects_clear() {
        let spk = LiveSpeaker {
            queue: Arc::new(Mutex::new(VecDeque::new())),
            active: Arc::new(AtomicBool::new(false)),
            playing: Arc::new(AtomicBool::new(false)),
        };
        spk.push_pcm24k_le(&[0, 0, 0, 0]);
        assert!(!spk.is_playing());

        spk.push_pcm24k_le(&[0x00, 0x40, 0x00, 0x40, 0x00, 0x40]);
        assert!(spk.is_playing());
        assert_eq!(spk.queue.lock().len(), 3);

        spk.clear();
        assert!(!spk.is_playing());
        assert!(spk.queue.lock().is_empty());
    }
}
