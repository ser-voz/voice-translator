use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::FromSample;

use crate::config::log;

#[derive(Clone)]
pub struct Rec {
    pub buf: Arc<Mutex<Vec<f32>>>,
    pub on: Arc<AtomicBool>,
    pub sr: u32,
    pub ok: bool,
}

impl Rec {
    pub fn new() -> Self {
        Self {
            buf: Arc::new(Mutex::new(Vec::new())),
            on: Arc::new(AtomicBool::new(false)),
            sr: 16000,
            ok: false,
        }
    }
}

pub fn open_mic(device_name: &Option<String>, rec: &mut Rec) -> Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = match device_name {
        Some(name) if !name.trim().is_empty() => {
            let needle = name.to_lowercase();
            host.input_devices()?
                .find(|d| d.name().map(|n| n.to_lowercase().contains(&needle)).unwrap_or(false))
                .ok_or_else(|| anyhow!("микрофон «{name}» не найден"))?
        }
        _ => host.default_input_device().ok_or_else(|| anyhow!("микрофон не найден"))?,
    };
    let supported = device.default_input_config()?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    rec.sr = config.sample_rate.0;

    let stream = match format {
        cpal::SampleFormat::F32 => build_stream::<f32>(&device, &config, rec),
        cpal::SampleFormat::I16 => build_stream::<i16>(&device, &config, rec),
        cpal::SampleFormat::U16 => build_stream::<u16>(&device, &config, rec),
        cpal::SampleFormat::I32 => build_stream::<i32>(&device, &config, rec),
        other => bail!("неподдерживаемый формат микрофона: {other:?}"),
    }?;
    stream.play()?;
    rec.ok = true;
    Ok(stream)
}

pub fn input_device_names() -> Vec<String> {
    cpal::default_host()
        .input_devices()
        .map(|ds| ds.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

fn build_stream<T>(device: &cpal::Device, config: &cpal::StreamConfig, rec: &Rec) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let buf = rec.buf.clone();
    let on = rec.on.clone();
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            if !on.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(mut b) = buf.lock() {
                for frame in data.chunks(channels) {
                    let sum: f32 = frame.iter().map(|&s| f32::from_sample_(s)).sum();
                    b.push(sum / frame.len() as f32);
                }
            }
        },
        |e| log(&format!("audio: {e}")),
        None,
    )?;
    Ok(stream)
}

/// Моно f32 -> WAV 16 бит. Если частота кратна 16 кГц — уменьшаем до 16 кГц (меньше трафика).
pub fn wav_bytes(samples: &[f32], sr: u32) -> Result<Vec<u8>> {
    let (data, rate): (Vec<f32>, u32) = if sr > 16000 && sr % 16000 == 0 {
        let k = (sr / 16000) as usize;
        (samples.chunks(k).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect(), 16000)
    } else {
        (samples.to_vec(), sr)
    };
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cur = std::io::Cursor::new(Vec::new());
    {
        let mut w = hound::WavWriter::new(&mut cur, spec)?;
        for s in data {
            w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)?;
        }
        w.finalize()?;
    }
    Ok(cur.into_inner())
}
