use bytes::{BufMut, Bytes, BytesMut};
use opus::{Application, Channels, Encoder};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::broadcast;

const HBA1_MAGIC: &[u8; 4] = b"HBA1";
const HBA1_HEADER_LEN: usize = 16;
const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u8 = 2;

const FRAME_SAMPLES_PER_CH: usize = 960;
const PCM_SAMPLES: usize = FRAME_SAMPLES_PER_CH * (CHANNELS as usize);
const PCM_BYTES: usize = PCM_SAMPLES * 2;
const SINK_NAME: &str = "vanta_sink";

pub(crate) fn ensure_virtual_audio_sink() {
    let _ = Command::new("pulseaudio")
        .args(["--start", "--exit-idle-time=-1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let already = Command::new("pactl")
        .args(["list", "short", "sinks"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .is_some_and(|out| String::from_utf8_lossy(&out.stdout).contains(SINK_NAME));

    if !already {
        let _ = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                "sink_name=vanta_sink",
                "sink_properties=device.description=Vanta",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = Command::new("pactl")
        .args(["set-default-sink", SINK_NAME])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub(crate) fn capture_audio_blocking(tx: broadcast::Sender<Bytes>, stop: &AtomicBool) {
    ensure_virtual_audio_sink();
    let Ok(mut encoder) = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio) else {
        return;
    };
    let _ = encoder.set_bitrate(opus::Bitrate::Bits(96_000));

    let Ok(mut child) = Command::new("parecord")
        .args([
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=20",
            "--device=vanta_sink.monitor",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };

    let started = Instant::now();
    let mut raw = vec![0u8; PCM_BYTES];
    let mut pcm = vec![0i16; PCM_SAMPLES];
    let mut opus_out = vec![0u8; 4_000];
    let mut silent_streak: u32 = 0;

    while !stop.load(Ordering::Acquire) {
        if stdout.read_exact(&mut raw).is_err() {
            break;
        }
        let mut energy: i64 = 0;
        let (chunks, _) = raw.as_chunks::<2>();
        for (dst, chunk) in pcm.iter_mut().zip(chunks) {
            let s = i16::from_le_bytes(*chunk);
            *dst = s;
            energy += i64::from(s).abs();
        }

        if energy == 0 {
            silent_streak = silent_streak.saturating_add(1);
            if silent_streak > 5 {
                continue;
            }
        } else {
            silent_streak = 0;
        }

        if let Ok(len) = encoder.encode(&pcm, &mut opus_out)
            && len > 0
        {
            let ts_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            let _ = tx.send(pack_hba1_frame(&opus_out[..len], ts_ms));
        }
    }

    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn pack_hba1_frame(opus_payload: &[u8], timestamp_ms: u32) -> Bytes {
    let mut buf = BytesMut::with_capacity(HBA1_HEADER_LEN + opus_payload.len());
    buf.put_slice(HBA1_MAGIC);
    buf.put_u32_le(SAMPLE_RATE);
    buf.put_u8(CHANNELS);
    buf.put_slice(&[0u8; 3]);
    buf.put_u32_le(timestamp_ms);
    buf.put_slice(opus_payload);
    buf.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_hba1_opus_header_and_payload_cleanly() {
        let payload = [0xAA, 0xBB, 0xCC, 0xDD];
        let frame = pack_hba1_frame(&payload, 12_345);
        assert_eq!(&frame[0..4], b"HBA1");
        assert_eq!(u32::from_le_bytes(frame[4..8].try_into().unwrap()), 48_000);
        assert_eq!(frame[8], 2);
        assert_eq!(
            u32::from_le_bytes(frame[12..16].try_into().unwrap()),
            12_345
        );
        assert_eq!(&frame[16..], &payload);
    }

    #[test]
    fn opus_encoder_encodes_20ms_stereo_sine_wave() {
        let mut enc = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio).unwrap();
        let mut pcm = vec![0i16; PCM_SAMPLES];
        for (i, sample) in pcm.iter_mut().enumerate() {
            *sample = ((i as f32 * 0.05).sin() * 12_000.0) as i16;
        }
        let mut out = vec![0u8; 4_000];
        let len = enc.encode(&pcm, &mut out).unwrap();
        assert!(len > 0 && len < 4_000);
        let packed = pack_hba1_frame(&out[..len], 20);
        assert_eq!(packed.len(), HBA1_HEADER_LEN + len);
    }
}
