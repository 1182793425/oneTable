//! Low-latency HD Voice codec: 24 kHz IMA ADPCM (4 bits/sample = 96 kbps, 4:1 compression).
//!
//! Each 20ms voice frame (480 samples @ 24 kHz) encodes into just 252 bytes (`OTVO` wire packet),
//! fitting effortlessly inside a single `OTK1` Realtime UDP datagram with < 0.05ms CPU cost.

pub const VOICE_MAGIC: &[u8; 4] = b"OTVO";
pub const VOICE_SAMPLE_RATE: usize = 24_000;
pub const VOICE_FRAME_SAMPLES: usize = 480; // 20ms @ 24 kHz
pub const VOICE_HEADER_LEN: usize = 12; // 4B magic + 4B seq + 2B predictor + 1B step_idx + 1B flags

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

const INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// Stateful IMA ADPCM encoder (each packet carries its starting predictor/index so lost UDP
/// packets NEVER corrupt subsequent frames!).
pub struct ImaAdpcmEncoder {
    predictor: i32,
    index: i32,
}

impl Default for ImaAdpcmEncoder {
    fn default() -> Self {
        Self {
            predictor: 0,
            index: 0,
        }
    }
}

impl ImaAdpcmEncoder {
    /// Encodes `samples` (f32 in -1.0..1.0) into a self-contained `OTVO` UDP packet.
    pub fn encode_packet(&mut self, seq: u32, samples: &[f32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(VOICE_HEADER_LEN + samples.len().div_ceil(2));
        out.extend_from_slice(VOICE_MAGIC);
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&(self.predictor as i16).to_be_bytes());
        out.push(self.index as u8);
        out.push(0u8); // flags reserved

        let mut byte = 0u8;
        let mut high = false;
        for &s in samples {
            let pcm = (s.clamp(-1.0, 1.0) * 32767.0) as i32;
            let nibble = self.encode_sample(pcm);
            if !high {
                byte = nibble & 0x0f;
                high = true;
            } else {
                byte |= (nibble & 0x0f) << 4;
                out.push(byte);
                high = false;
            }
        }
        if high {
            out.push(byte);
        }
        out
    }

    #[inline]
    fn encode_sample(&mut self, sample: i32) -> u8 {
        let step = STEP_TABLE[self.index as usize];
        let mut diff = sample - self.predictor;
        let mut nibble = 0u8;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= (step >> 1) {
            nibble |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= (step >> 2) {
            nibble |= 1;
            delta += step >> 2;
        }
        if (nibble & 8) != 0 {
            self.predictor = (self.predictor - delta).clamp(-32768, 32767);
        } else {
            self.predictor = (self.predictor + delta).clamp(-32768, 32767);
        }
        self.index = (self.index + INDEX_TABLE[nibble as usize]).clamp(0, 88);
        nibble
    }
}

/// Decodes a self-contained `OTVO` packet into `(seq, 24kHz mono f32 PCM)`.
pub fn decode_voice_packet(pkt: &[u8]) -> Option<(u32, Vec<f32>)> {
    if pkt.len() < VOICE_HEADER_LEN + 1 || &pkt[0..4] != VOICE_MAGIC {
        return None;
    }
    let seq = u32::from_be_bytes(pkt[4..8].try_into().ok()?);
    let mut predictor = i16::from_be_bytes([pkt[8], pkt[9]]) as i32;
    let mut index = (pkt[10] as i32).clamp(0, 88);
    let data = &pkt[VOICE_HEADER_LEN..];

    let mut out = Vec::with_capacity(data.len() * 2);
    for &b in data {
        for nibble in [b & 0x0f, (b >> 4) & 0x0f] {
            let step = STEP_TABLE[index as usize];
            let mut delta = step >> 3;
            if (nibble & 4) != 0 {
                delta += step;
            }
            if (nibble & 2) != 0 {
                delta += step >> 1;
            }
            if (nibble & 1) != 0 {
                delta += step >> 2;
            }
            if (nibble & 8) != 0 {
                predictor = (predictor - delta).clamp(-32768, 32767);
            } else {
                predictor = (predictor + delta).clamp(-32768, 32767);
            }
            index = (index + INDEX_TABLE[nibble as usize]).clamp(0, 88);
            out.push(predictor as f32 / 32768.0);
        }
    }
    Some((seq, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ima_adpcm_roundtrip_preserves_waveform() {
        let mut enc = ImaAdpcmEncoder::default();
        let src: Vec<f32> = (0..VOICE_FRAME_SAMPLES)
            .map(|i| (i as f32 * 0.12).sin() * 0.5)
            .collect();
        let pkt = enc.encode_packet(42, &src);
        assert_eq!(pkt.len(), VOICE_HEADER_LEN + VOICE_FRAME_SAMPLES / 2);
        let (seq, dec) = decode_voice_packet(&pkt).unwrap();
        assert_eq!(seq, 42);
        assert_eq!(dec.len(), VOICE_FRAME_SAMPLES);
        let mse: f32 = src
            .iter()
            .zip(dec.iter())
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f32>()
            / VOICE_FRAME_SAMPLES as f32;
        assert!(mse < 0.002, "MSE too high: {mse}");
    }
}
