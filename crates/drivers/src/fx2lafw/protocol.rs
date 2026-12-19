//! Wire protocol, Intel HEX firmware parser, sample-rate divider math, and
//! high-speed planar unpacker for Cypress FX2LP / sigrok `fx2lafw` devices.

use crate::fx2lafw::profiles::{Fx2LafwProfile, FX2_16CH_RATES, FX2_8CH_RATES};
use bus_badger_core::CaptureStore;
use bus_badger_driver_api::{CaptureConfig, CaptureMode, DriverError, Result};

/// Cypress EZ-USB FX2LP vendor control request for internal RAM load.
pub const CMD_FIRMWARE_UPLOAD: u8 = 0xA0;
/// Cypress FX2LP CPUCS register address (`0x01` = hold 8051 in reset, `0x00` = run).
pub const FX2_CPUCS_ADDR: u16 = 0xE600;
/// Maximum payload bytes per Cypress `0xA0` control transfer.
pub const FX2_RAM_CHUNK_MAX: usize = 4096;

/// `fx2lafw` vendor control requests (match `libsigrok/src/hardware/fx2lafw/protocol.h`).
pub const CMD_GET_FW_VERSION: u8 = 0xB0;
pub const CMD_START: u8 = 0xB1;
pub const CMD_GET_REVID_VERSION: u8 = 0xB2;

/// Minimum required `fx2lafw` firmware version (`0.2`).
pub const MIN_FW_MAJOR: u8 = 0;
pub const MIN_FW_MINOR: u8 = 2;

/// `CMD_START` flag bit positions.
/// Bit 5: 16-bit wide sampling mode (Port B + Port D).
pub const CMD_START_FLAGS_WIDE_POS: u8 = 5;
/// Bit 6: IFCLK source (`0` = 30 MHz, `1` = 48 MHz).
pub const CMD_START_FLAGS_CLK_SRC_POS: u8 = 6;

/// Default USB interface and Bulk IN endpoint for `fx2lafw`.
pub const FX2_USB_INTERFACE: u8 = 0;
pub const FX2_EP_BULK_IN: u8 = 0x82;

/// 3-byte `CMD_START` control payload sent to `fx2lafw` firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmdStartAcquisition {
    pub flags: u8,
    pub sample_delay_h: u8,
    pub sample_delay_l: u8,
}

impl CmdStartAcquisition {
    pub fn to_bytes(self) -> [u8; 3] {
        [self.flags, self.sample_delay_h, self.sample_delay_l]
    }

    pub fn is_wide_16ch(self) -> bool {
        (self.flags & (1 << CMD_START_FLAGS_WIDE_POS)) != 0
    }

    pub fn uses_48mhz_clock(self) -> bool {
        (self.flags & (1 << CMD_START_FLAGS_CLK_SRC_POS)) != 0
    }

    /// Reconstruct the effective sample rate in Hz encoded by this command.
    pub fn decoded_sample_rate_hz(self) -> u64 {
        let base_clock = if self.uses_48mhz_clock() {
            48_000_000u64
        } else {
            30_000_000u64
        };
        let delay = ((self.sample_delay_h as u64) << 8) | (self.sample_delay_l as u64);
        base_clock / (delay + 1)
    }
}

/// Encode a requested sample rate into `fx2lafw` `CMD_START` flags & 11-bit delay.
///
/// Mirrors `libsigrok`'s `fx2lafw` clock selection:
/// - Prefers 48 MHz IFCLK if `48_000_000 % rate == 0`, else tries 30 MHz IFCLK.
/// - `delay = (ifclk / rate) - 1`, which must fit in 11 bits (`0..=2047`).
pub fn encode_sample_rate(sample_rate_hz: u64, wide_16ch: bool) -> Result<CmdStartAcquisition> {
    if sample_rate_hz == 0 {
        return Err(DriverError::InvalidConfig(
            "sample_rate must be greater than 0 Hz".into(),
        ));
    }

    let (use_48mhz, delay) = if 48_000_000 % sample_rate_hz == 0 {
        let d = (48_000_000 / sample_rate_hz).saturating_sub(1);
        if d <= 0x07FF {
            (true, d)
        } else if 30_000_000 % sample_rate_hz == 0 {
            let d30 = (30_000_000 / sample_rate_hz).saturating_sub(1);
            if d30 <= 0x07FF {
                (false, d30)
            } else {
                return Err(DriverError::InvalidConfig(format!(
                    "sample rate {sample_rate_hz} Hz exceeds fx2lafw 11-bit divider range"
                )));
            }
        } else {
            return Err(DriverError::InvalidConfig(format!(
                "sample rate {sample_rate_hz} Hz exceeds fx2lafw 11-bit divider range"
            )));
        }
    } else if 30_000_000 % sample_rate_hz == 0 {
        let d30 = (30_000_000 / sample_rate_hz).saturating_sub(1);
        if d30 <= 0x07FF {
            (false, d30)
        } else {
            return Err(DriverError::InvalidConfig(format!(
                "sample rate {sample_rate_hz} Hz exceeds fx2lafw 11-bit divider range"
            )));
        }
    } else {
        return Err(DriverError::InvalidConfig(format!(
            "sample rate {sample_rate_hz} Hz is not an integer divisor of 48 MHz or 30 MHz IFCLK"
        )));
    };

    let mut flags = 0u8;
    if use_48mhz {
        flags |= 1 << CMD_START_FLAGS_CLK_SRC_POS;
    }
    if wide_16ch {
        flags |= 1 << CMD_START_FLAGS_WIDE_POS;
    }

    Ok(CmdStartAcquisition {
        flags,
        sample_delay_h: ((delay >> 8) & 0xFF) as u8,
        sample_delay_l: (delay & 0xFF) as u8,
    })
}

/// Validated acquisition plan for an `fx2lafw` capture.
#[derive(Debug, Clone)]
pub struct Fx2CapturePlan {
    pub sample_rate: u64,
    pub sample_count: u64,
    pub num_channels: usize,
    pub wide_16ch: bool,
    pub start_cmd: CmdStartAcquisition,
    pub transfer_size: usize,
    pub queue_depth: usize,
    pub timeout_ms: u64,
}

impl Fx2CapturePlan {
    pub fn build(profile: &Fx2LafwProfile, config: &CaptureConfig) -> Result<Self> {
        if config.mode == CaptureMode::Buffer {
            return Err(DriverError::InvalidConfig(
                "fx2lafw devices have no onboard SDRAM; use Stream mode".into(),
            ));
        }
        if config.rle_compression {
            return Err(DriverError::InvalidConfig(
                "fx2lafw devices do not support hardware RLE compression".into(),
            ));
        }
        if config.sample_count == 0 {
            return Err(DriverError::InvalidConfig(
                "sample_count must be greater than 0".into(),
            ));
        }

        // Determine whether 16-channel wide mode is needed.
        let requested_max_ch = if config.enabled_channels.is_empty() {
            if profile.max_channels >= 16 && config.sample_rate <= 12_000_000 {
                16
            } else {
                8
            }
        } else {
            let max_idx = *config.enabled_channels.iter().max().unwrap_or(&0);
            if max_idx >= profile.max_channels {
                return Err(DriverError::InvalidConfig(format!(
                    "channel D{max_idx} exceeds {} max channel count ({})",
                    profile.model, profile.max_channels
                )));
            }
            if max_idx >= 8 {
                16
            } else {
                8
            }
        };

        let wide_16ch = requested_max_ch > 8;
        let allowed_rates = if wide_16ch {
            FX2_16CH_RATES
        } else {
            FX2_8CH_RATES
        };

        if !allowed_rates.contains(&config.sample_rate) {
            return Err(DriverError::InvalidConfig(format!(
                "sample rate {} Hz is unsupported for {} ({}ch mode); max is {} Hz",
                config.sample_rate,
                profile.model,
                requested_max_ch,
                allowed_rates.last().copied().unwrap_or(0)
            )));
        }

        let start_cmd = encode_sample_rate(config.sample_rate, wide_16ch)?;

        // Choose transfer chunk size aligned to 512-byte USB 2.0 HS packets (~20 ms per URB).
        let bytes_per_sample = if wide_16ch { 2usize } else { 1usize };
        let bytes_per_sec = config.sample_rate as usize * bytes_per_sample;
        let target_chunk = (bytes_per_sec / 50).clamp(4096, 65_536);
        let transfer_size = target_chunk.div_ceil(512) * 512;

        let timeout_ms = config
            .options
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(5_000);

        Ok(Self {
            sample_rate: config.sample_rate,
            sample_count: config.sample_count,
            num_channels: requested_max_ch,
            wide_16ch,
            start_cmd,
            transfer_size,
            queue_depth: 8,
            timeout_ms,
        })
    }

    pub fn bytes_per_sample(&self) -> usize {
        if self.wide_16ch {
            2
        } else {
            1
        }
    }

    pub fn total_bytes_needed(&self) -> usize {
        (self.sample_count as usize).saturating_mul(self.bytes_per_sample())
    }
}

/// Contiguous RAM segment parsed from an Intel HEX (`.ihx` / `.fw`) firmware image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexSegment {
    pub address: u16,
    pub data: Vec<u8>,
}

/// Parse an Intel HEX firmware file into merged contiguous RAM upload segments.
///
/// Validates record framing, hex decoding, and per-record 8-bit two's-complement checksums.
pub fn parse_intel_hex(text: &str) -> Result<Vec<HexSegment>> {
    let mut segments: Vec<HexSegment> = Vec::new();
    let mut saw_eof = false;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = line_idx + 1;
        let Some(hex_body) = line.strip_prefix(':') else {
            return Err(DriverError::InvalidConfig(format!(
                "Intel HEX line {line_no}: missing leading ':'"
            )));
        };
        if hex_body.len() < 10 || hex_body.len() % 2 != 0 {
            return Err(DriverError::InvalidConfig(format!(
                "Intel HEX line {line_no}: malformed record length"
            )));
        }

        let mut bytes = Vec::with_capacity(hex_body.len() / 2);
        for pair in hex_body.as_bytes().chunks_exact(2) {
            let s = std::str::from_utf8(pair).map_err(|_| {
                DriverError::InvalidConfig(format!("Intel HEX line {line_no}: non-UTF8 hex byte"))
            })?;
            let b = u8::from_str_radix(s, 16).map_err(|_| {
                DriverError::InvalidConfig(format!(
                    "Intel HEX line {line_no}: invalid hex byte '{s}'"
                ))
            })?;
            bytes.push(b);
        }

        let byte_count = bytes[0] as usize;
        if bytes.len() != byte_count + 5 {
            return Err(DriverError::InvalidConfig(format!(
                "Intel HEX line {line_no}: declared {byte_count} data bytes, found {}",
                bytes.len().saturating_sub(5)
            )));
        }

        let checksum: u8 = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        if checksum != 0 {
            return Err(DriverError::InvalidConfig(format!(
                "Intel HEX line {line_no}: checksum mismatch (sum=0x{checksum:02X})"
            )));
        }

        let address = u16::from_be_bytes([bytes[1], bytes[2]]);
        let record_type = bytes[3];
        let payload = &bytes[4..4 + byte_count];

        match record_type {
            0x00 => {
                // Data record — merge with previous segment if contiguous and within chunk cap.
                if let Some(last) = segments.last_mut() {
                    let next_addr = last.address as usize + last.data.len();
                    if next_addr == address as usize
                        && last.data.len() + payload.len() <= FX2_RAM_CHUNK_MAX
                    {
                        last.data.extend_from_slice(payload);
                        continue;
                    }
                }
                segments.push(HexSegment {
                    address,
                    data: payload.to_vec(),
                });
            }
            0x01 => {
                saw_eof = true;
                break;
            }
            other => {
                return Err(DriverError::InvalidConfig(format!(
                    "Intel HEX line {line_no}: unsupported record type 0x{other:02X}"
                )));
            }
        }
    }

    if !saw_eof {
        return Err(DriverError::InvalidConfig(
            "Intel HEX image missing EOF (:00000001FF) record".into(),
        ));
    }

    Ok(segments)
}

/// High-speed streaming unpacker converting interleaved 8-bit or 16-bit LE FX2LP
/// bulk IN packets directly into planar 64-sample blocks in a [`CaptureStore`].
pub struct Fx2SampleUnpacker {
    num_channels: usize,
    wide_16ch: bool,
    target_samples: u64,
    emitted_samples: u64,
    /// Pending single byte if a 16-bit sample was split across USB packet boundaries.
    odd_byte: Option<u8>,
    /// Accumulator for up to 64 samples across all channels.
    block_words: Vec<u64>,
    block_fill: usize,
}

impl Fx2SampleUnpacker {
    pub fn new(num_channels: usize, wide_16ch: bool, target_samples: u64) -> Self {
        Self {
            num_channels,
            wide_16ch,
            target_samples,
            emitted_samples: 0,
            odd_byte: None,
            block_words: vec![0u64; num_channels],
            block_fill: 0,
        }
    }

    pub fn samples_ingested(&self) -> u64 {
        self.emitted_samples + self.block_fill as u64
    }

    pub fn is_complete(&self) -> bool {
        self.samples_ingested() >= self.target_samples
    }

    /// Push raw bytes from a Bulk IN transfer into `store`.
    pub fn push_bytes(&mut self, bytes: &[u8], store: &mut CaptureStore) -> Result<()> {
        if self.is_complete() || bytes.is_empty() {
            return Ok(());
        }

        if !self.wide_16ch {
            for &sample_byte in bytes {
                if self.is_complete() {
                    break;
                }
                self.push_sample_mask(sample_byte as u16, store)?;
            }
        } else {
            let mut slice = bytes;
            if let Some(lo) = self.odd_byte.take() {
                let sample = u16::from_le_bytes([lo, slice[0]]);
                self.push_sample_mask(sample, store)?;
                slice = &slice[1..];
            }
            let mut chunks = slice.chunks_exact(2);
            for pair in &mut chunks {
                if self.is_complete() {
                    return Ok(());
                }
                let sample = u16::from_le_bytes([pair[0], pair[1]]);
                self.push_sample_mask(sample, store)?;
            }
            if !self.is_complete() {
                if let Some(&rem) = chunks.remainder().first() {
                    self.odd_byte = Some(rem);
                }
            }
        }

        Ok(())
    }

    #[inline]
    fn push_sample_mask(&mut self, mask: u16, store: &mut CaptureStore) -> Result<()> {
        let bit = 1u64 << (self.block_fill as u32);
        let mut m = mask;
        while m != 0 {
            let ch = m.trailing_zeros() as usize;
            if ch < self.num_channels {
                self.block_words[ch] |= bit;
            }
            m &= m - 1;
        }
        self.block_fill += 1;

        if self.block_fill == 64 {
            store.push_planar_block(&self.block_words, 64)?;
            self.block_words.fill(0);
            self.block_fill = 0;
            self.emitted_samples += 64;
        }
        Ok(())
    }

    /// Flush any remaining partial (< 64 samples) block into `store`.
    pub fn finish(&mut self, store: &mut CaptureStore) -> Result<()> {
        if self.block_fill > 0 {
            store.push_planar_block(&self.block_words, self.block_fill as u64)?;
            self.emitted_samples += self.block_fill as u64;
            self.block_words.fill(0);
            self.block_fill = 0;
        }
        Ok(())
    }
}
