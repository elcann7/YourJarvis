use crate::dsp::VoiceFrontEnd;
use anyhow::{Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

pub struct MicChunk {
    pub pcm16_le: Vec<u8>,
    pub rms: f32,
}

/// `Send`-safe guard keeping the OS microphone capture thread alive until dropped.
pub struct MicGuard {
    active: Arc<AtomicBool>,
}

impl Drop for MicGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::SeqCst);
    }
}

/// Captures default Windows input audio on a dedicated OS thread and linearly resamples to 16 kHz mono Int16 PCM.
pub fn start_mic_16k() -> Result<(MicGuard, mpsc::UnboundedReceiver<MicChunk>)> {
    let (tx, rx) = mpsc::unbounded_channel::<MicChunk>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
    let active = Arc::new(AtomicBool::new(true));
    let active_bg = Arc::clone(&active);

    std::thread::Builder::new()
        .name("jarvis-mic-capture".into())
        .spawn(move || {
            let setup = || -> Result<cpal::Stream> {
                let host = cpal::default_host();
                let device = host
                    .default_input_device()
                    .ok_or_else(|| anyhow!("No default microphone detected"))?;
                let cfg = device.default_input_config()?;
                let src_rate = cfg.sample_rate().0;
                let channels = cfg.channels() as usize;
                let sample_format = cfg.sample_format();
                let stream_cfg: cpal::StreamConfig = cfg.into();
                let err_fn = |err| tracing::warn!("Microphone stream error: {err}");

                let stream = match sample_format {
                    cpal::SampleFormat::F32 => {
                        let mut fe = VoiceFrontEnd::new(src_rate);
                        let tx_c = tx.clone();
                        device.build_input_stream(
                            &stream_cfg,
                            move |data: &[f32], _| {
                                let mono = downmix_f32(data, channels);
                                let (pcm16_le, rms) = fe.process_mono(&mono);
                                if !pcm16_le.is_empty() {
                                    let _ = tx_c.send(MicChunk { pcm16_le, rms });
                                }
                            },
                            err_fn,
                            None,
                        )?
                    }
                    cpal::SampleFormat::I16 => {
                        let mut fe = VoiceFrontEnd::new(src_rate);
                        let tx_c = tx.clone();
                        device.build_input_stream(
                            &stream_cfg,
                            move |data: &[i16], _| {
                                let f32s: Vec<f32> =
                                    data.iter().map(|&s| s as f32 / 32768.0).collect();
                                let mono = downmix_f32(&f32s, channels);
                                let (pcm16_le, rms) = fe.process_mono(&mono);
                                if !pcm16_le.is_empty() {
                                    let _ = tx_c.send(MicChunk { pcm16_le, rms });
                                }
                            },
                            err_fn,
                            None,
                        )?
                    }
                    cpal::SampleFormat::U16 => {
                        let mut fe = VoiceFrontEnd::new(src_rate);
                        let tx_c = tx.clone();
                        device.build_input_stream(
                            &stream_cfg,
                            move |data: &[u16], _| {
                                let f32s: Vec<f32> = data
                                    .iter()
                                    .map(|&s| (s as f32 - 32768.0) / 32768.0)
                                    .collect();
                                let mono = downmix_f32(&f32s, channels);
                                let (pcm16_le, rms) = fe.process_mono(&mono);
                                if !pcm16_le.is_empty() {
                                    let _ = tx_c.send(MicChunk { pcm16_le, rms });
                                }
                            },
                            err_fn,
                            None,
                        )?
                    }
                    other => return Err(anyhow!("Unsupported sample format: {other:?}")),
                };
                stream.play()?;
                Ok(stream)
            };

            match setup() {
                Ok(_stream) => {
                    let _ = ready_tx.send(Ok(()));
                    while active_bg.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })?;

    ready_rx
        .recv()
        .map_err(|_| anyhow!("Mic capture thread terminated early"))??;

    Ok((MicGuard { active }, rx))
}

fn downmix_f32(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return interleaved.to_vec();
    }
    let frames = interleaved.len() / channels;
    let mut out = Vec::with_capacity(frames);
    let inv = 1.0 / channels as f32;
    for f in 0..frames {
        let mut sum = 0.0f32;
        for c in 0..channels {
            sum += interleaved[f * channels + c];
        }
        out.push(sum * inv);
    }
    out
}
