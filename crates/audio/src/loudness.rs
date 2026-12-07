//! Pure-Rust streaming EBU R128 loudness + true-peak analyzer.
//!
//! Replaces ffmpeg's two-pass `loudnorm` filter (~138 MiB RAM, ~8.5 s CPU)
//! with a single streaming pass through Symphonia + libebur128 port (~5-10 MiB,
//! <1 s), yielding a single `volume=<gain>dB` value.

use ebur128::{EbuR128, Mode};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tracing::debug;

/// Compute the gain (in dB) needed to bring `path` to `target_lufs` while
/// clamping true peaks at `max_true_peak_dbtp`. Returns `None` if the container
/// or codec cannot be decoded in Rust (e.g. Opus), so the caller can fall back
/// to ffmpeg's `loudnorm`.
pub async fn compute_normalization_gain_db(
    path: PathBuf,
    target_lufs: f64,
    max_true_peak_dbtp: f64,
) -> Option<f64> {
    tokio::task::spawn_blocking(move || compute_gain_sync(&path, target_lufs, max_true_peak_dbtp))
        .await
        .ok()
        .flatten()
}

fn compute_gain_sync(path: &Path, target_lufs: f64, max_true_peak_dbtp: f64) -> Option<f64> {
    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let mut format = probed.format;

    let mut selected = None;
    if let Some(track) = format.default_track()
        && let Ok(decoder) =
            symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())
    {
        selected = Some((track.id, decoder));
    } else {
        for track in format.tracks() {
            if let Ok(decoder) = symphonia::default::get_codecs()
                .make(&track.codec_params, &DecoderOptions::default())
            {
                selected = Some((track.id, decoder));
                break;
            }
        }
    }
    let (track_id, mut decoder) = selected?;

    let mut meter: Option<EbuR128> = None;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut channels = 0_u32;
    let mut sample_rate = 0_u32;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(ref err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(Error::ResetRequired) => return None,
            Err(_) => return None,
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(Error::DecodeError(_)) => continue,
            Err(Error::IoError(ref err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(_) => return None,
        };

        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }

        let spec = *decoded.spec();
        let ch_count = spec.channels.count();
        if ch_count == 0 {
            continue;
        }

        let pkt_channels = u32::try_from(ch_count).ok()?;
        if meter.is_none() {
            channels = pkt_channels;
            sample_rate = spec.rate;
            meter = EbuR128::new(channels, sample_rate, Mode::I | Mode::TRUE_PEAK).ok();
            meter.as_ref()?;
        } else if pkt_channels != channels || spec.rate != sample_rate {
            return None;
        }

        let needed_samples = frames * ch_count;
        if sample_buf
            .as_ref()
            .is_none_or(|buf| buf.capacity() < needed_samples)
        {
            sample_buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        }

        let buf = sample_buf.as_mut().expect("initialized above");
        buf.copy_interleaved_ref(decoded);
        if let Some(m) = meter.as_mut() {
            m.add_frames_f32(buf.samples()).ok()?;
        }
    }

    let meter = meter?;
    let integrated = meter.loudness_global().ok()?;
    if !integrated.is_finite() || integrated <= -70.0 {
        return None;
    }

    let peak_lin = (0..channels)
        .filter_map(|ch| meter.true_peak(ch).ok())
        .fold(0.0_f64, f64::max);

    let raw_gain = target_lufs - integrated;
    let gain = if peak_lin > 0.0 && peak_lin.is_finite() {
        let peak_dbtp = 20.0 * peak_lin.log10();
        raw_gain.min(max_true_peak_dbtp - peak_dbtp)
    } else {
        raw_gain
    };

    let clamped = gain.clamp(-24.0, 24.0);
    debug!(
        integrated_lufs = integrated,
        peak_lin,
        gain_db = clamped,
        "computed EBU R128 normalization gain"
    );
    Some(clamped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;
    use std::io::Write;

    fn write_sine_wav(path: &Path, amplitude: f64, duration_secs: f64) {
        let sample_rate = 44_100_u32;
        let frames = (f64::from(sample_rate) * duration_secs) as u32;
        let data_bytes = frames * 2 * 2;
        let mut file = File::create(path).expect("create wav");
        file.write_all(b"RIFF").expect("riff");
        file.write_all(&(36 + data_bytes).to_le_bytes())
            .expect("size");
        file.write_all(b"WAVEfmt ").expect("fmt");
        file.write_all(&16_u32.to_le_bytes()).expect("fmt len");
        file.write_all(&1_u16.to_le_bytes()).expect("pcm");
        file.write_all(&2_u16.to_le_bytes()).expect("stereo");
        file.write_all(&sample_rate.to_le_bytes()).expect("rate");
        file.write_all(&(sample_rate * 4).to_le_bytes())
            .expect("byte rate");
        file.write_all(&4_u16.to_le_bytes()).expect("block align");
        file.write_all(&16_u16.to_le_bytes()).expect("bits");
        file.write_all(b"data").expect("data");
        file.write_all(&data_bytes.to_le_bytes()).expect("data len");

        for i in 0..frames {
            let sample = (amplitude
                * ((TAU * 1000.0 * f64::from(i)) / f64::from(sample_rate)).sin())
            .clamp(-1.0, 1.0);
            let pcm = (sample * f64::from(i16::MAX)) as i16;
            let bytes = pcm.to_le_bytes();
            file.write_all(&bytes).expect("L");
            file.write_all(&bytes).expect("R");
        }
    }

    #[tokio::test]
    async fn computes_positive_gain_for_quiet_signal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wav = dir.path().join("quiet.wav");
        write_sine_wav(&wav, 0.05, 1.5);

        let gain = compute_normalization_gain_db(wav, -16.0, -1.5)
            .await
            .expect("gain");
        assert!(gain > 8.0 && gain < 16.0, "unexpected gain: {gain}");
    }

    #[tokio::test]
    async fn clamps_gain_by_true_peak_ceiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wav = dir.path().join("loud.wav");
        write_sine_wav(&wav, 0.99, 1.5);

        let gain = compute_normalization_gain_db(wav, -16.0, -1.5)
            .await
            .expect("gain");
        assert!(gain < -1.0, "expected negative gain, got {gain}");
    }
}
