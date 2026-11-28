// Voice recording (Windows port of VoiceCapture/VoiceAudioPreparation):
// shared-mode WASAPI capture of the selected microphone, linear resampling to
// 16 kHz mono, and a standard 44-byte-header WAV for the transcription APIs.
// The capture thread stops through an AtomicBool shared with the controller;
// level/elapsed updates ride two shared atomics (f32 bits + start instant).
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use wasapi::{initialize_mta, get_default_device, Device, DeviceCollection, DeviceState, Direction, SampleType, WaveFormat};

pub const TARGET_RATE: usize = 16000;

#[derive(Clone, Default)]
pub struct CaptureHandle {
    pub stop: Arc<AtomicBool>,
    pub level_bits: Arc<AtomicU32>,
    pub elapsed_ms: Arc<AtomicU64>,
}

impl CaptureHandle {
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level_bits.load(Ordering::Relaxed))
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.elapsed_ms.load(Ordering::Relaxed) as f64 / 1000.0
    }
}

pub fn microphones() -> Vec<(String, String)> {
    let Ok(collection) = DeviceCollection::new(&Direction::Capture) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for device in &collection {
        let Ok(device) = device else { continue };
        if device.get_state().map(|state| state == DeviceState::Active).unwrap_or(false) {
            if let (Ok(id), Ok(name)) = (device.get_id(), device.get_friendlyname()) {
                devices.push((id, name));
            }
        }
    }
    devices
}

fn select_device(uid: &str) -> Result<Device, String> {
    if uid.is_empty() {
        return get_default_device(&Direction::Capture).map_err(|error| format!("未找到可用的录音设备：{error}"));
    }
    let collection = DeviceCollection::new(&Direction::Capture).map_err(|error| format!("录音设备枚举失败：{error}"))?;
    for item in &collection {
        let Ok(item) = item else { continue };
        if item.get_id().map(|found| found == uid).unwrap_or(false) {
            return Ok(item);
        }
    }
    Err("所选麦克风未连接，请重新选择。".into())
}

/// Runs the capture loop on the caller's thread until `stop` flips; returns
/// the recorded samples as 16 kHz mono f32. The device buffer is polled
/// continuously like the typing-sounds capture.
pub fn record(handle: CaptureHandle, uid: &str, log: &Arc<crate::worker::WorkerLog>) -> Result<Vec<f32>, String> {
    if initialize_mta().is_err() {
        return Err("录音组件初始化失败，请重启应用后重试。".into());
    }
    let device = select_device(uid)?;
    let client = device.get_iaudioclient().map_err(|error| format!("录音设备不可用：{error}"))?;
    let mix = client.get_mixformat().map_err(|error| format!("录音格式不可用：{error}"))?;
    let source_rate = mix.get_samplespersec() as usize;
    let channels = mix.get_nchannels().max(1) as usize;
    let format = WaveFormat::new(32, 32, &SampleType::Float, source_rate, channels, None);
    let blockalign = format.get_blockalign() as usize;
    let (_, min_period) = client.get_periods().map_err(|error| format!("录音格式不可用：{error}"))?;
    let mut client = client;
    client
        .initialize_client(&format, min_period, &Direction::Capture, &wasapi::ShareMode::Shared, false)
        .map_err(|error| format!("录音会话启动失败：{error}"))?;
    let _event = client.set_get_eventhandle().map_err(|error| format!("录音会话启动失败：{error}"))?;
    let capture: wasapi::AudioCaptureClient = client.get_audiocaptureclient().map_err(|error| format!("录音会话启动失败：{error}"))?;
    client.start_stream().map_err(|error| format!("录音会话启动失败：{error}"))?;
    log.append(format!("[voice] capture started rate={source_rate} channels={channels}\n").as_bytes());

    let mut queue: VecDeque<u8> = VecDeque::with_capacity(8 * blockalign * 4096);
    let mut resampled: Vec<f32> = Vec::with_capacity(16000 * 64);
    let mut carry: Vec<f32> = Vec::new();
    let mut phase = 0.0f64;
    let started = std::time::Instant::now();
    let mut result: Result<(), String> = Ok(());
    loop {
        if handle.stop.load(Ordering::Relaxed) {
            break;
        }
        if let Err(error) = capture.read_from_device_to_deque(&mut queue) {
            log.append(format!("[voice] capture read failed: {error}\n").as_bytes());
            result = Err("录音设备读取失败，录音已停止。".into());
            break;
        }
        let frames = queue.len() / blockalign;
        if frames > 0 {
            let mut samples: Vec<f32> = Vec::with_capacity(frames * channels);
            for _ in 0..frames {
                let mut frame = Vec::with_capacity(channels);
                for _ in 0..channels {
                    let mut bytes = [0u8; 4];
                    for byte in &mut bytes {
                        *byte = queue.pop_front().unwrap_or(0);
                    }
                    frame.push(f32::from_le_bytes(bytes));
                }
                // Mix down to mono with the first channel dominating silence.
                let mono = frame.iter().sum::<f32>() / frame.len() as f32;
                samples.push(mono.clamp(-1.0, 1.0));
            }
            let peak = samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            handle.level_bits.store(peak.to_bits(), Ordering::Relaxed);
            handle.elapsed_ms.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            resample_linear(&samples, source_rate, TARGET_RATE, &mut phase, &mut resampled);
        } else {
            std::thread::sleep(Duration::from_millis(8));
        }
        if started.elapsed() > Duration::from_secs(15 * 60) {
            result = Err("录音超过 15 分钟，已停止。".into());
            break;
        }
    }
    let _ = client.stop_stream();
    result?;
    // Keep the resampler's partial frame for continuity.
    if !carry.is_empty() {
        resampled.extend(carry.drain(..));
    }
    Ok(resampled)
}

/// Linear-interpolation resample with a fractional phase carried across calls.
fn resample_linear(samples: &[f32], from: usize, to: usize, phase: &mut f64, output: &mut Vec<f32>) {
    if from == to {
        output.extend_from_slice(samples);
        return;
    }
    let ratio = from as f64 / to as f64;
    let mut position = *phase;
    while position < samples.len() as f64 {
        let index = position.floor() as usize;
        let fraction = position - index as f64;
        let current = samples[index];
        let next = samples.get(index + 1).copied().unwrap_or(current);
        output.push(current + (next - current) * fraction as f32);
        position += ratio;
    }
    *phase = position - samples.len() as f64;
}

/// 16-bit PCM WAV container (44-byte canonical header).
pub fn wav_bytes(samples: &[f32]) -> Vec<u8> {
    let pcm: Vec<u8> = samples
        .iter()
        .flat_map(|value| {
            let clamped = value.clamp(-1.0, 1.0);
            ((clamped * 32767.0) as i16).to_le_bytes()
        })
        .collect();
    let data_len = pcm.len() as u32;
    let mut wav = Vec::with_capacity(pcm.len() + 44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&(TARGET_RATE as u32).to_le_bytes());
    wav.extend_from_slice(&(TARGET_RATE as u32 * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm);
    wav
}
