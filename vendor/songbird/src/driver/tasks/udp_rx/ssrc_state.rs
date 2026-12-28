use super::*;
use crate::{
    driver::{
        tasks::error::{Error, Result},
        Channels,
        DecodeConfig,
        DecodeMode,
    },
    events::context_data::{RtpData, VoiceData},
};
use discortp::{rtp::RtpExtensionPacket, Packet, PacketSize};
use opus2::{Decoder as OpusDecoder, ErrorCode};
use tracing::error;

#[derive(Debug)]
pub struct SsrcState {
    playout_buffer: PlayoutBuffer,
    crypto_mode: CryptoMode,
    decoder: OpusDecoder,
    decode_size: PacketDecodeSize,
    pub(crate) prune_time: Instant,
    pub(crate) disconnected: bool,
    channels: Channels,
}

impl SsrcState {
    pub fn new(pkt: &RtpPacket<'_>, crypto_mode: CryptoMode, config: &Config) -> Self {
        let playout_capacity = config.playout_buffer_length.get() + config.playout_spike_length;
        let (sample_rate, channels) = match config.decode_mode {
            DecodeMode::Decode(config) => (config.sample_rate, config.channels),
            DecodeMode::Decrypt | DecodeMode::Pass => Default::default(),
        };

        Self {
            playout_buffer: PlayoutBuffer::new(usize::from(playout_capacity), pkt.get_sequence().0),
            crypto_mode,
            decoder: OpusDecoder::new(sample_rate.into(), channels.into())
                .expect("Failed to create new Opus decoder for source."),
            decode_size: PacketDecodeSize::TwentyMillis,
            prune_time: Instant::now() + config.decode_state_timeout.into(),
            disconnected: false,
            channels,
        }
    }

    pub fn reconfigure_decoder(&mut self, config: DecodeConfig) {
        self.decoder = OpusDecoder::new(config.sample_rate.into(), config.channels.into())
            .expect("Failed to create new Opus decoder for source.");

        self.channels = config.channels;
    }

    pub fn store_packet(&mut self, packet: StoredPacket, config: &Config) {
        self.playout_buffer.store_packet(packet, config);
    }

    pub fn refresh_timer(&mut self, state_timeout: Duration) {
        if !self.disconnected {
            self.prune_time = Instant::now() + state_timeout;
        }
    }

    pub fn get_voice_tick(&mut self, config: &Config) -> Result<Option<VoiceData>> {
        // Acquire a packet from the playout buffer:
        // Update nexts, lasts...
        // different cases: null packet who we want to decode as a miss, and packet who we must ignore temporarily.
        let m_pkt = self.playout_buffer.fetch_packet(config);
        let pkt = match m_pkt {
            PacketLookup::Packet(StoredPacket { packet, decrypted }) => Some((packet, decrypted)),
            PacketLookup::MissedPacket => None,
            PacketLookup::Filling => return Ok(None),
        };

        let mut out = VoiceData {
            packet: None,
            decoded_voice: None,
        };

        let should_decode = config.decode_mode.should_decode();
        if let Some((packet, decrypted)) = pkt {
            let rtp = RtpPacket::new(&packet).unwrap();
            let extensions = rtp.get_extension() != 0;

            let payload = rtp.payload();
            let (payload_offset, payload_end_pad) = if decrypted {
                (self.crypto_mode.payload_prefix_len(), self.crypto_mode.payload_suffix_len())
            } else {
                (0, 0)
            };
            let end = payload.len().checked_sub(payload_end_pad).ok_or(Error::IllegalVoicePacket)?;
            let body = payload.get(payload_offset..end).ok_or(Error::IllegalVoicePacket)?;

            // Losses are handled by the below `else` branch, one per tick. Upstream also compared this
            // packet with the next number of the playout buffer, which already counts it: the result
            // was 0, and 65535 for the last number before the wrap. Decoding that many missed packets
            // at once held the async runtime for 5 to 10 seconds.

            // TODO: maybe hand over audio and extension indices alongside packet?
            let (audio, _packet_size) = self.scan_and_decode(
                body,
                extensions,
                should_decode && decrypted,
            )?;

            let rtp_data = RtpData {
                packet,
                payload_offset,
                payload_end_pad,
            };

            out.packet = Some(rtp_data);
            out.decoded_voice = audio;
        } else if should_decode {
            let mut audio = vec![0; self.decode_size.len()];
            let dest_samples = (&mut audio[..])
                .try_into()
                .expect("Decode logic will cap decode buffer size at i32::MAX.");
            let len = self.decoder.decode(&[], dest_samples, false)?;
            audio.truncate(2 * len);

            out.decoded_voice = Some(audio);
        }

        Ok(Some(out))
    }

    fn scan_and_decode(
        &mut self,
        data: &[u8],
        extension: bool,
        decode: bool,
    ) -> Result<(Option<Vec<i16>>, usize)> {
        let start = if extension {
            RtpExtensionPacket::new(data)
                .map(|pkt| pkt.packet_size())
                .ok_or_else(|| {
                    error!("Extension packet indicated, but insufficient space.");
                    Error::IllegalVoicePacket
                })
        } else {
            Ok(0)
        }?;

        let pkt = if decode {
            let mut out = vec![0; self.decode_size.len()];

            // In general, we should expect 20 ms frames.
            // However, Discord occasionally like to surprise us with something bigger.
            // This is *sender-dependent behaviour*.
            //
            // This should scan up to find the "correct" size that a source is using,
            // and then remember that.
            loop {
                let tried_audio_len = self.decoder.decode(&data[start..], &mut out, false);
                match tried_audio_len {
                    Ok(audio_len) => {
                        // Decoding to stereo: audio_len refers to sample count irrespective of channel count.
                        // => multiply by number of channels.
                        out.truncate(self.channels.channels() * audio_len);

                        break;
                    },
                    Err(e) if e.code() == ErrorCode::BufferTooSmall => {
                        if self.decode_size.can_bump_up() {
                            self.decode_size = self.decode_size.bump_up();
                            out = vec![0; self.decode_size.len()];
                        } else {
                            error!("Received packet larger than Opus standard maximum,");
                            return Err(Error::IllegalVoicePacket);
                        }
                    },
                    Err(e) => {
                        error!("Failed to decode received packet: {:?}.", e);
                        return Err(e.into());
                    },
                }
            }

            Some(out)
        } else {
            None
        };

        Ok((pkt, data.len() - start))
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use bytes::Bytes;
    use std::num::NonZeroU8;

    #[test]
    fn malformed_decrypted_ranges_are_rejected_and_raw_pass_mode_is_preserved() {
        for mode in [CryptoMode::Aes256Gcm, CryptoMode::XChaCha20Poly1305] {
            for size in 0..mode.payload_suffix_len() {
                for decrypted in [false, true] {
                    let mut data = vec![0; 12 + size];
                    data[0] = 0x80; data[1] = 120;
                    let mut config = Config::default();
                    config.playout_buffer_length = NonZeroU8::new(1).unwrap();
                    config.decode_mode = if decrypted { DecodeMode::Decrypt } else { DecodeMode::Pass };
                    let mut state = SsrcState::new(&RtpPacket::new(&data).unwrap(), mode, &config);
                    state.store_packet(StoredPacket { packet: Bytes::from(data), decrypted }, &config);
                    let result = state.get_voice_tick(&config);
                    if decrypted {
                        assert!(result.is_err());
                    } else {
                        let tick = result.unwrap().unwrap();
                        assert!(tick.decoded_voice.is_none());
                        let packet = tick.packet.unwrap();
                        assert_eq!((packet.payload_offset, packet.payload_end_pad), (0, 0));
                    }
                }
            }
        }
    }

    /// The same speech has to sound the same whatever number its packets start at.
    #[test]
    fn the_sequence_wrap_is_not_a_loss() {
        let mode = CryptoMode::Aes256Gcm;
        let mut config = Config::default();
        config.playout_buffer_length = NonZeroU8::new(1).unwrap();
        config.decode_mode = DecodeMode::Decode(DecodeConfig::default());
        let mut encoder =
            opus2::Encoder::new(48_000, opus2::Channels::Stereo, opus2::Application::Audio).unwrap();
        let frames: Vec<Vec<u8>> = (0..6)
            .map(|frame| {
                let tone: Vec<f32> = (0..960)
                    .flat_map(|sample| [((frame * 960 + sample) as f32 * 0.0576).sin() * 0.5; 2])
                    .collect();
                encoder.encode_vec_float(&tone, 1_000).unwrap()
            })
            .collect();
        let heard = |first: u16| {
            let mut speaker: Option<SsrcState> = None;
            let mut sound = Vec::new();
            for (number, frame) in frames.iter().enumerate() {
                let mut data = vec![0; 12 + mode.payload_prefix_len()];
                data[0] = 0x80; data[1] = 120;
                data[2..4].copy_from_slice(&first.wrapping_add(number as u16).to_be_bytes());
                data[4..8].copy_from_slice(&(number as u32 * 960).to_be_bytes());
                data.extend_from_slice(frame);
                data.resize(data.len() + mode.payload_suffix_len(), 0);
                let state = speaker.get_or_insert_with(|| {
                    SsrcState::new(&RtpPacket::new(&data).unwrap(), mode, &config)
                });
                state.store_packet(StoredPacket { packet: Bytes::from(data), decrypted: true }, &config);
                sound.push(state.get_voice_tick(&config).unwrap().unwrap().decoded_voice.unwrap());
            }
            sound
        };
        let plain = heard(100);
        assert!(plain.iter().flatten().any(|sample| *sample != 0));
        assert!(heard(65_533) == plain);
    }
}
