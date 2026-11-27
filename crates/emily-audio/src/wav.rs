//! WAV reading and writing.

use std::path::Path;

use hound::{SampleFormat, WavReader, WavSpec, WavWriter};

use crate::STT_SAMPLE_RATE;
use crate::error::AudioError;
use crate::resample::resample_mono;

/// Read a WAV file (integer or float, any rate, any channel count) into mono `f32` at 16 kHz.
pub fn read_wav_16k_mono(path: &Path) -> Result<Vec<f32>, AudioError> {
    let mut reader = WavReader::open(path)?;
    let spec = reader.spec();
    let channels = usize::from(spec.channels.max(1));

    let interleaved: Vec<f32> = match spec.sample_format {
        SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
        SampleFormat::Int => {
            let scale = 1.0 / (2f64.powi(i32::from(spec.bits_per_sample) - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<Result<_, _>>()?
        }
    };

    let mono: Vec<f32> = if channels == 1 {
        interleaved
    } else {
        interleaved
            .chunks_exact(channels)
            .map(|f| f.iter().sum::<f32>() / channels as f32)
            .collect()
    };
    resample_mono(&mono, spec.sample_rate, STT_SAMPLE_RATE)
}

/// Write mono `f32` samples (clamped to [-1, 1]) as a 16-bit PCM WAV file.
pub fn write_wav(path: &Path, samples: &[f32], sample_rate: u32) -> Result<(), AudioError> {
    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::create(path, spec)?;
    for &s in samples {
        writer.write_sample((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)?;
    }
    writer.finalize()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("emily-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn ramp(n: usize) -> Vec<f32> {
        (0..n).map(|i| ((i as f32 / 50.0).sin()) * 0.6).collect()
    }

    #[test]
    fn roundtrip_16k() {
        let path = tmp("roundtrip.wav");
        let data = ramp(1600);
        write_wav(&path, &data, 16_000).unwrap();
        let back = read_wav_16k_mono(&path).unwrap();
        assert_eq!(back.len(), data.len());
        for (a, b) in data.iter().zip(&back) {
            assert!((a - b).abs() < 1e-3);
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn resamples_and_downmixes_stereo_float() {
        let path = tmp("stereo_f32.wav");
        let spec = WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        };
        let mut w = WavWriter::create(&path, spec).unwrap();
        for i in 0..48_000 {
            let v = (i as f32 / 40.0).sin() * 0.5;
            w.write_sample(v).unwrap();
            w.write_sample(v).unwrap();
        }
        w.finalize().unwrap();
        let out = read_wav_16k_mono(&path).unwrap();
        assert!((out.len() as i64 - 16_000).abs() <= 8);
        assert!(out.iter().all(|s| s.abs() <= 0.6));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn reads_24_bit_int() {
        let path = tmp("int24.wav");
        let spec = WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 24,
            sample_format: SampleFormat::Int,
        };
        let mut w = WavWriter::create(&path, spec).unwrap();
        w.write_sample(4_194_304i32).unwrap(); // 0.5 of full scale
        w.finalize().unwrap();
        let out = read_wav_16k_mono(&path).unwrap();
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.5).abs() < 1e-4);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_file_is_error() {
        assert!(read_wav_16k_mono(Path::new("/nonexistent/x.wav")).is_err());
    }
}
