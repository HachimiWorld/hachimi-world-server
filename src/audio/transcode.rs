//! Makes other encodings of an audio file.

use anyhow::{anyhow, bail, ensure, Context};
use bytes::Bytes;
use mp3lame_encoder::{Bitrate, Builder, Encoder, FlushGap, InterleavedPcm, MonoPcm, Quality};
use std::io::Cursor;
use std::num::NonZeroU32;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::TrackType;
use symphonia::core::io::MediaSourceStream;

/// The default track of an audio file as an MP3 with a constant bitrate of 320 kbit/s, without pictures
/// and tags. Takes a second or two per song, so call it on a blocking thread. Decodes and encodes
/// piece by piece: the samples of a whole song would take hundreds of megabytes.
pub fn to_mp3_320(input: Bytes) -> anyhow::Result<Bytes> {
    let media = MediaSourceStream::new(Box::new(Cursor::new(input)), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(&Hint::new(), media, Default::default(), Default::default())
        .context("Not an audio file")?;
    let track = format.default_track(TrackType::Audio).context("No audio track")?;
    let track_id = track.id;
    let codec = track.codec_params.as_ref().and_then(|x| x.audio()).context("Unknown codec")?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(codec, &AudioDecoderOptions::default())
        .context("Unsupported codec")?;

    let mut encoder: Option<Mp3> = None;
    let mut samples: Vec<f32> = Vec::new();
    while let Some(packet) = format.next_packet().context("Failed to read the file")? {
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(x) => x,
            // Players skip a broken packet, too
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(e) => return Err(e).context("Failed to decode the file"),
        };
        let (rate, channels) = (decoded.spec().rate(), decoded.spec().channels().count());
        samples.resize(decoded.samples_interleaved(), 0.0);
        decoded.copy_to_slice_interleaved(&mut samples);
        let encoder = match &mut encoder {
            Some(x) => {
                ensure!((x.rate, x.channels) == (rate, channels), "The format changes within the file");
                x
            }
            None => encoder.insert(Mp3::new(rate, channels)?),
        };
        encoder.push(&samples)?;
    }
    encoder.context("No audio in the file")?.finish()
}

struct Mp3 {
    encoder: Encoder,
    rate: u32,
    channels: usize,
    output: Vec<u8>,
}

impl Mp3 {
    fn new(rate: u32, channels: usize) -> anyhow::Result<Self> {
        ensure!(matches!(channels, 1 | 2), "{channels} channels are not supported");
        // MP3 reaches 320 kbit/s only at these rates. LAME resamples if necessary
        let output_rate = [44_100, 48_000, 32_000].into_iter()
            .find(|x| *x == rate)
            .unwrap_or(if rate % 11_025 == 0 { 44_100 } else { 48_000 });
        let build = || Builder::new()?
            .with_num_channels(channels as u8).ok()?
            .with_sample_rate(rate).ok()?
            .with_output_sample_rate(NonZeroU32::new(output_rate)).ok()?
            .with_brate(Bitrate::Kbps320).ok()?
            .with_quality(Quality::NearBest).ok()?
            .with_to_write_vbr_tag(true).ok()?
            .build().ok();
        let encoder = build().with_context(|| format!("LAME doesn't accept {rate} Hz with {channels} channels"))?;
        Ok(Mp3 { encoder, rate, channels, output: Vec::new() })
    }

    fn push(&mut self, samples: &[f32]) -> anyhow::Result<()> {
        // At most 5 bytes per sample, for 8 kHz, and what LAME has held back
        self.output.reserve(samples.len() * 5 + 16 * 1024);
        let result = match self.channels {
            1 => self.encoder.encode_to_vec(MonoPcm(samples), &mut self.output),
            _ => self.encoder.encode_to_vec(InterleavedPcm(samples), &mut self.output),
        };
        result.map(|_| ()).map_err(|e| anyhow!("Failed to encode: {e:?}"))
    }

    fn finish(mut self) -> anyhow::Result<Bytes> {
        self.output.reserve(16 * 1024);
        self.encoder.flush_to_vec::<FlushGap>(&mut self.output).map_err(|e| anyhow!("Failed to encode the end: {e:?}"))?;
        // LAME begins with an empty frame for the exact length, which is only known now
        let mut info = Vec::with_capacity(self.encoder.lame_tag_size());
        self.encoder.lame_tag_encode_to_vec(&mut info).context("LAME gave no info frame")?;
        let Some(place) = self.output.get_mut(..info.len()) else { bail!("The result is too short") };
        place.copy_from_slice(&info);
        Ok(self.output.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::read_interleaved_samples;

    /// `secs` of a 440 Hz tone as a WAV file.
    fn tone(rate: u32, channels: u16, secs: u32) -> Bytes {
        let frames = rate * secs;
        let size = frames * channels as u32 * 2;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + size).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(channels.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * channels as u32 * 2).to_le_bytes());
        wav.extend((channels * 2).to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(size.to_le_bytes());
        for i in 0..frames {
            let x = (i as f32 / rate as f32 * 440.0 * std::f32::consts::TAU).sin() * 0.5;
            for _ in 0..channels {
                wav.extend(((x * i16::MAX as f32) as i16).to_le_bytes());
            }
        }
        wav.into()
    }

    /// Sample rate, seconds and peak of an MP3.
    fn measure(mp3: &Bytes) -> (u32, f32, f32) {
        let media = MediaSourceStream::new(Box::new(Cursor::new(mp3.clone())), Default::default());
        let mut format = symphonia::default::get_probe()
            .probe(Hint::new().with_extension("mp3"), media, Default::default(), Default::default()).unwrap();
        let (spec, samples) = read_interleaved_samples(&mut format).unwrap();
        let secs = samples.len() as f32 / spec.channels().count() as f32 / spec.rate() as f32;
        (spec.rate(), secs, samples.iter().fold(0.0, |a, x| a.max(x.abs())))
    }

    #[test]
    fn test_flac() {
        let flac = std::fs::read("tests/fixtures/test-flac.flac").unwrap();
        let mp3 = to_mp3_320(flac.into()).unwrap();
        // The info frame is where players look for the length
        assert_eq!(&mp3[..2], &[0xff, 0xfb]);
        assert!(mp3[..200].windows(4).any(|x| x == b"Info"));
        let (rate, secs, peak) = measure(&mp3);
        assert!(rate == 44_100 && (secs - 10.0).abs() < 0.1 && peak > 0.01, "{rate} Hz, {secs} s, peak {peak}");
        // 320 kbit/s are 40 kB each second
        assert!((398_000..406_000).contains(&mp3.len()), "{} bytes", mp3.len());
    }

    #[test]
    fn test_every_sample_rate_reaches_the_bitrate_and_keeps_length_and_loudness() {
        for (rate, expected_rate) in [
            (8_000, 48_000), (22_050, 44_100), (32_000, 32_000), (44_100, 44_100),
            (48_000, 48_000), (88_200, 44_100), (96_000, 48_000), (192_000, 48_000),
        ] {
            for channels in [1, 2] {
                let mp3 = to_mp3_320(tone(rate, channels, 5)).unwrap();
                assert!((198_000..206_000).contains(&mp3.len()), "{} bytes from {rate} Hz", mp3.len());
                let (actual_rate, secs, peak) = measure(&mp3);
                let context = format!("{actual_rate} Hz, {secs} s, peak {peak} from {rate} Hz, {channels} channels");
                assert_eq!(actual_rate, expected_rate, "{context}");
                assert!((secs - 5.0).abs() < 0.1 && (peak - 0.5).abs() < 0.05, "{context}");
            }
        }
    }

    /// Writes `$TRANSCODE_FILE` as an MP3 next to it, to listen to and to compare.
    #[test]
    #[ignore = "needs a file"]
    fn transcode_file() {
        let path = std::env::var("TRANSCODE_FILE").unwrap();
        let start = std::time::Instant::now();
        let mp3 = to_mp3_320(std::fs::read(&path).unwrap().into()).unwrap();
        println!("{:?} {:?}", start.elapsed(), measure(&mp3));
        std::fs::write(format!("{path}.mp3"), mp3).unwrap();
    }

    #[test]
    fn test_no_audio() {
        assert!(to_mp3_320(Bytes::from_static(b"not audio")).is_err());
        assert!(to_mp3_320(Bytes::new()).is_err());
    }
}
