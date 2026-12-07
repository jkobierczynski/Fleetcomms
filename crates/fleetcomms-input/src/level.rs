//! Microphone level for voice activation: a meter that reports the input
//! level in dBFS, and a gate that turns levels into talk / stop.
//!
//! The meter opens the default microphone in shared mode next to the voice
//! engine's own capture. Only the level (one number per audio buffer) leaves
//! the audio thread; the sound itself is never kept.

use anyhow::Result;
use std::time::{Duration, Instant};

/// Quietest level reported, in dBFS (silence).
pub const FLOOR_DB: f32 = -96.0;

/// The level of a buffer of samples in -1.0..1.0, in dBFS.
pub fn level_db(samples: impl IntoIterator<Item = f32>) -> f32 {
    let (mut sum, mut n) = (0.0f64, 0usize);
    for s in samples {
        sum += (s as f64) * (s as f64);
        n += 1;
    }
    if n == 0 || sum == 0.0 {
        return FLOOR_DB;
    }
    let rms = (sum / n as f64).sqrt();
    ((20.0 * rms.log10()) as f32).max(FLOOR_DB)
}

/// Opens when the level stays above the threshold for a moment, and closes
/// a little after it drops, so words are not cut.
#[derive(Debug, Clone)]
pub struct VoiceGate {
    pub threshold_db: f32,
    /// How long the level must stay above the threshold to open.
    pub attack: Duration,
    /// How long it stays open after the level drops.
    pub hold: Duration,
    open: bool,
    above_since: Option<Instant>,
    last_above: Option<Instant>,
}

impl VoiceGate {
    pub fn new(threshold_db: f32) -> Self {
        Self {
            threshold_db,
            attack: Duration::from_millis(30),
            hold: Duration::from_millis(500),
            open: false,
            above_since: None,
            last_above: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Feed one level; returns the new state when it changes.
    pub fn feed(&mut self, level_db: f32, now: Instant) -> Option<bool> {
        let above = level_db >= self.threshold_db;
        if above {
            self.last_above = Some(now);
            let since = *self.above_since.get_or_insert(now);
            if !self.open && now.duration_since(since) >= self.attack {
                self.open = true;
                return Some(true);
            }
        } else {
            self.above_since = None;
            if self.open
                && self
                    .last_above
                    .is_none_or(|t| now.duration_since(t) >= self.hold)
            {
                self.open = false;
                return Some(false);
            }
        }
        None
    }
}

/// A running microphone meter. Dropping it closes the microphone.
pub struct MicMeter {
    #[cfg(windows)]
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MicMeter {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

/// Report a microphone's level (dBFS) for every audio buffer, about every
/// 10 ms, on the audio thread. `device` is the microphone's name as Windows
/// shows it; `None`, or a name that is not plugged in, uses the default one.
pub fn mic_levels(
    device: Option<&str>,
    on_level: impl FnMut(f32) + Send + 'static,
) -> Result<MicMeter> {
    #[cfg(windows)]
    {
        windows_meter::start(device.map(str::to_string), Box::new(on_level))
    }
    #[cfg(not(windows))]
    {
        let _ = (device, on_level);
        anyhow::bail!("voice activation needs Windows")
    }
}

#[cfg(windows)]
mod windows_meter {
    use super::{MicMeter, level_db};
    use anyhow::{Context, Result, bail};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    pub fn start(device: Option<String>, on_level: Box<dyn FnMut(f32) + Send>) -> Result<MicMeter> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let flag = stop.clone();
        // cpal streams must stay on the thread that made them.
        let thread = std::thread::Builder::new()
            .name("fleetcomms-mic-level".into())
            .spawn(move || {
                let stream = match open(device.as_deref(), on_level) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                drop(stream);
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(MicMeter {
                stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                bail!("{e}")
            }
            Err(_) => bail!("the microphone meter stopped during setup"),
        }
    }

    fn open(name: Option<&str>, mut on_level: Box<dyn FnMut(f32) + Send>) -> Result<cpal::Stream> {
        let host = cpal::default_host();
        let chosen = name.and_then(|want| {
            host.input_devices()
                .ok()?
                .find(|d| d.name().is_ok_and(|n| n == want))
        });
        let device = match chosen {
            Some(d) => d,
            None => host.default_input_device().context("no microphone found")?,
        };
        let supported = device
            .default_input_config()
            .context("reading the microphone's format")?;
        let config: cpal::StreamConfig = supported.config();
        let err = |e| tracing_free_log(&format!("microphone: {e}"));
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => device.build_input_stream(
                &config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    on_level(level_db(data.iter().copied()))
                },
                err,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_input_stream(
                &config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    on_level(level_db(data.iter().map(|s| *s as f32 / 32768.0)))
                },
                err,
                None,
            ),
            cpal::SampleFormat::U16 => device.build_input_stream(
                &config,
                move |data: &[u16], _: &cpal::InputCallbackInfo| {
                    on_level(level_db(
                        data.iter().map(|s| (*s as f32 - 32768.0) / 32768.0),
                    ))
                },
                err,
                None,
            ),
            other => bail!("unsupported microphone sample format {other:?}"),
        }
        .context("opening the microphone")?;
        stream.play().context("starting the microphone")?;
        Ok(stream)
    }

    /// The input crate has no logger; errors go to stderr.
    fn tracing_free_log(msg: &str) {
        eprintln!("{msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels() {
        assert_eq!(level_db([]), FLOOR_DB);
        assert_eq!(level_db([0.0, 0.0]), FLOOR_DB);
        assert!((level_db([1.0, -1.0]) - 0.0).abs() < 0.01);
        assert!((level_db([0.1, -0.1]) + 20.0).abs() < 0.01);
    }

    #[test]
    fn gate_opens_after_attack_and_holds() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut g = VoiceGate::new(-40.0);
        assert_eq!(g.feed(-30.0, ms(0)), None, "a click is not speech");
        assert_eq!(g.feed(-60.0, ms(10)), None);
        assert_eq!(g.feed(-30.0, ms(20)), None);
        assert_eq!(g.feed(-30.0, ms(50)), Some(true));
        assert!(g.is_open());
        assert_eq!(g.feed(-60.0, ms(300)), None, "held between words");
        assert_eq!(g.feed(-35.0, ms(400)), None);
        assert_eq!(g.feed(-60.0, ms(800)), None);
        assert_eq!(g.feed(-60.0, ms(900)), Some(false));
        assert_eq!(g.feed(-60.0, ms(1000)), None);
    }
}
