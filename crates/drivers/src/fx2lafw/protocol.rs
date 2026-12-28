//! Wire protocol, Intel HEX firmware parser, sample-rate divider math,
//! real-time software trigger engine, and SWAR-accelerated planar unpacker
//! for Cypress FX2LP / sigrok `fx2lafw` devices.

use crate::fx2lafw::profiles::{Fx2LafwProfile, FX2_16CH_RATES, FX2_8CH_RATES};
use crate::usb_common::trigger_timeout_option;
use bus_badger_core::{CaptureStore, TriggerCondition, TriggerSpec};
use bus_badger_driver_api::{CaptureConfig, CaptureMode, DriverError, Result};

/// Cypress EZ-USB FX2LP vendor control request for internal RAM load.
pub const CMD_FIRMWARE_UPLOAD: u8 = 0xA0;
/// Cypress FX2LP CPUCS register address (`0x01` = hold 8051 in reset, `0x00` = run).
pub const FX2_CPUCS_ADDR: u16 = 0xE600;
/// Maximum payload bytes per Cypress `0xA0` control transfer.
pub const FX2_RAM_CHUNK_MAX: usize = 4096;
/// Maximum internal 8051 RAM size on Cypress EZ-USB FX2LP (`CY7C68013A`, `0x0000..=0x3FFF`).
pub const FX2_MAX_INTERNAL_RAM: usize = 16 * 1024;

/// `fx2lafw` vendor control requests (match `libsigrok/src/hardware/fx2lafw/protocol.h`).
pub const CMD_GET_FW_VERSION: u8 = 0xB0;
pub const CMD_START: u8 = 0xB1;
pub const CMD_GET_REVID_VERSION: u8 = 0xB2;

/// Minimum required `fx2lafw` firmware version (`0.2`).
pub const MIN_FW_MAJOR: u8 = 0;
pub const MIN_FW_MINOR: u8 = 2;

/// Maximum GPIF waveform delay count supported by `fx2lafw` firmware (6 delay states × 256 - 1).
///
/// Matches `libsigrok/src/hardware/fx2lafw/protocol.c`: `sample_delay_h` must be in `0..=5`
/// (`delay <= 1535`). Rates whose 48 MHz divider exceeds 1535 (e.g., 25 kHz -> 1919, 20 kHz -> 2399)
/// must use the 30 MHz IFCLK (25 kHz -> 1199, 20 kHz -> 1499).
pub const FX2_MAX_SAMPLE_DELAY: u64 = 6 * 256 - 1; // 1535 (0x05FF)

/// `CMD_START` flag bit positions.
/// Bit 5: 16-bit wide sampling mode (Port B + Port D).
pub const CMD_START_FLAGS_WIDE_POS: u8 = 5;
/// Bit 6: IFCLK source (`0` = 30 MHz, `1` = 48 MHz).
pub const CMD_START_FLAGS_CLK_SRC_POS: u8 = 6;

/// Default USB interface and Bulk IN endpoint for `fx2lafw`.
pub const FX2_USB_INTERFACE: u8 = 0;
pub const FX2_EP_BULK_IN: u8 = 0x82;

/// Number of simultaneous Bulk IN URBs queued on EP `0x82` (matches `libsigrok`'s 32-URB ring).
pub const FX2_NUM_SIMUL_TRANSFERS: usize = 32;

/// Maximum pre-trigger software ring buffer size in samples (8M samples = 8-16 MB RAM).
pub const MAX_SOFT_PRE_TRIGGER_SAMPLES: usize = 8_000_000;

/// Largest `pre_trigger_ratio` the software trigger honours (it needs post-trigger room).
const MAX_SOFT_PRE_TRIGGER_RATIO: f64 = 0.9;

/// Pre-trigger depth the software trigger will keep for `spec`, as
/// `(requested_samples, actual_samples)`. `actual < requested` means the request was
/// capped at [`MAX_SOFT_PRE_TRIGGER_SAMPLES`].
pub fn soft_pre_trigger_samples(
    spec: &TriggerSpec,
    target_samples: Option<u64>,
    sample_rate: u64,
) -> (u64, usize) {
    let ratio = (spec.pre_trigger_ratio as f64).clamp(0.0, MAX_SOFT_PRE_TRIGGER_RATIO);
    match target_samples {
        Some(t) => {
            // The triggering sample itself must fit too; rounding fills a tiny capture.
            let requested = ((t as f64 * ratio).round() as u64).min(t.saturating_sub(1));
            (
                requested,
                requested.min(MAX_SOFT_PRE_TRIGGER_SAMPLES as u64) as usize,
            )
        }
        None => {
            if ratio <= 0.0 {
                (0, 0)
            } else {
                let requested = ((sample_rate as f64 * ratio).round() as u64).max(1024);
                (
                    requested,
                    requested.min(MAX_SOFT_PRE_TRIGGER_SAMPLES as u64) as usize,
                )
            }
        }
    }
}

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

/// Encode a requested sample rate into `fx2lafw` `CMD_START` flags & 6-state GPIF delay.
///
/// Mirrors `libsigrok`'s `fx2lafw` clock selection:
/// - Prefers 48 MHz IFCLK if `48_000_000 % rate == 0` AND `delay <= 1535` (`delay_h <= 5`),
///   else tries 30 MHz IFCLK with `delay <= 1535`.
pub fn encode_sample_rate(sample_rate_hz: u64, wide_16ch: bool) -> Result<CmdStartAcquisition> {
    if sample_rate_hz == 0 {
        return Err(DriverError::InvalidConfig(
            "sample_rate must be greater than 0 Hz".into(),
        ));
    }

    let (use_48mhz, delay) = if 48_000_000u64.is_multiple_of(sample_rate_hz)
        && (48_000_000 / sample_rate_hz).saturating_sub(1) <= FX2_MAX_SAMPLE_DELAY
    {
        (true, (48_000_000 / sample_rate_hz).saturating_sub(1))
    } else if 30_000_000u64.is_multiple_of(sample_rate_hz)
        && (30_000_000 / sample_rate_hz).saturating_sub(1) <= FX2_MAX_SAMPLE_DELAY
    {
        (false, (30_000_000 / sample_rate_hz).saturating_sub(1))
    } else if 48_000_000u64.is_multiple_of(sample_rate_hz)
        || 30_000_000u64.is_multiple_of(sample_rate_hz)
    {
        return Err(DriverError::InvalidConfig(format!(
            "sample rate {sample_rate_hz} Hz exceeds fx2lafw GPIF 6-state delay range (max {FX2_MAX_SAMPLE_DELAY})"
        )));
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
    pub sample_count: Option<u64>,
    pub continuous: bool,
    pub memory_limit_bytes: Option<u64>,
    pub compress_stream: bool,
    pub allow_disk_spool: bool,
    pub disk_spool_limit_bytes: Option<u64>,
    pub num_channels: usize,
    pub wide_16ch: bool,
    pub start_cmd: CmdStartAcquisition,
    pub transfer_size: usize,
    pub queue_depth: usize,
    pub timeout_ms: u64,
    pub trigger: Option<TriggerSpec>,
    /// How long to wait for the trigger; `0` waits until the capture is cancelled.
    pub trigger_timeout_ms: u64,
    /// Non-fatal notes about how the request was adjusted (e.g. a capped pre-trigger
    /// window); surfaced through `LogicDevice::take_capture_warnings`.
    pub warnings: Vec<String>,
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
        if !config.continuous && config.sample_count == 0 {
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

        if let Some(ref trig) = config.trigger {
            for (stage_idx, stage) in trig.stages.iter().enumerate() {
                for &ch in stage.conditions.keys() {
                    if ch >= requested_max_ch {
                        return Err(DriverError::InvalidConfig(format!(
                            "trigger stage {stage_idx} references channel D{ch} out of range (0..{requested_max_ch})"
                        )));
                    }
                }
            }
        }

        let start_cmd = encode_sample_rate(config.sample_rate, wide_16ch)?;

        // Choose transfer chunk size aligned to 512-byte USB 2.0 HS packets:
        // ~20 ms per URB at high rates (up to 256 KiB -> 32 * 256 KiB = 8 MiB / ~350 ms ring
        // buffer at 24 MHz), and smaller packets for short/slow captures so they finish promptly.
        let bytes_per_sample = if wide_16ch { 2usize } else { 1usize };
        let bytes_per_sec = (config.sample_rate as usize).saturating_mul(bytes_per_sample);
        let total_bytes_u64 = config.sample_count.saturating_mul(bytes_per_sample as u64);
        let has_trigger = config
            .trigger
            .as_ref()
            .is_some_and(|t| !t.stages.is_empty());

        let target_chunk = (bytes_per_sec / 50).clamp(512, 262_144);
        let capped_chunk = if !config.continuous && !has_trigger && total_bytes_u64 < target_chunk as u64 {
            (total_bytes_u64 as usize).max(512)
        } else {
            target_chunk
        };
        let transfer_size = capped_chunk.div_ceil(512) * 512;

        // Ensure per-URB timeout always comfortably exceeds the time to fill one URB at slow rates.
        let expected_urb_ms = if bytes_per_sec > 0 {
            ((transfer_size as u64) * 1_000) / (bytes_per_sec as u64)
        } else {
            1_000
        };
        let default_timeout_ms = (expected_urb_ms * 4).max(5_000);
        let timeout_ms = config
            .options
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(default_timeout_ms);

        let trigger_timeout_ms = trigger_timeout_option(config);

        let trigger = config
            .trigger
            .clone()
            .filter(|t| !t.stages.is_empty() && t.stages.iter().any(|s| !s.conditions.is_empty()));

        let mut warnings = Vec::new();
        if config.enabled_channels.is_empty() && requested_max_ch < profile.max_channels {
            warnings.push(format!(
                "Only channels 0 to {} of {} were captured: no channels were chosen, and the {} \
                 records at most {requested_max_ch} at {} Hz. All channels need a sample rate of \
                 12000000 Hz or less.",
                requested_max_ch - 1,
                profile.max_channels,
                profile.model,
                config.sample_rate
            ));
        }
        if let Some(ref spec) = trigger {
            let target = (!config.continuous).then_some(config.sample_count);
            let (requested, actual) = soft_pre_trigger_samples(spec, target, config.sample_rate);
            if (actual as u64) < requested {
                warnings.push(format!(
                    "Pre-trigger was capped at {actual} samples ({requested} were requested): \
                     the fx2lafw software trigger keeps at most {MAX_SOFT_PRE_TRIGGER_SAMPLES} \
                     pre-trigger samples in host memory. Lower pre_trigger_ratio or the sample \
                     count to get the full pre-trigger window."
                ));
            }
        }

        Ok(Self {
            sample_rate: config.sample_rate,
            sample_count: if config.continuous {
                None
            } else {
                Some(config.sample_count)
            },
            continuous: config.continuous,
            memory_limit_bytes: config.memory_limit_bytes,
            compress_stream: config.compress_stream,
            allow_disk_spool: config.allow_disk_spool,
            disk_spool_limit_bytes: config.disk_spool_limit_bytes,
            num_channels: requested_max_ch,
            wide_16ch,
            start_cmd,
            transfer_size,
            queue_depth: FX2_NUM_SIMUL_TRANSFERS,
            timeout_ms,
            trigger,
            trigger_timeout_ms,
            warnings,
        })
    }

    pub fn is_continuous(&self) -> bool {
        self.continuous
    }

    pub fn bytes_per_sample(&self) -> usize {
        if self.wide_16ch {
            2
        } else {
            1
        }
    }

    pub fn total_bytes_needed(&self) -> Option<u64> {
        self.sample_count
            .map(|n| n.saturating_mul(self.bytes_per_sample() as u64))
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
        if hex_body.len() < 10 || !hex_body.len().is_multiple_of(2) {
            return Err(DriverError::InvalidConfig(format!(
                "Intel HEX line {line_no}: malformed record length"
            )));
        }

        let mut bytes = Vec::with_capacity(hex_body.len() / 2);
        for pair in hex_body.as_bytes().as_chunks::<2>().0 {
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
                if payload.is_empty() {
                    continue;
                }
                let end_addr = (address as usize).checked_add(payload.len()).ok_or_else(|| {
                    DriverError::InvalidConfig(format!(
                        "Intel HEX line {line_no}: address overflow at 0x{address:04X}"
                    ))
                })?;
                if end_addr > FX2_MAX_INTERNAL_RAM {
                    return Err(DriverError::InvalidConfig(format!(
                        "Intel HEX line {line_no}: range 0x{address:04X}..0x{end_addr:04X} exceeds FX2LP 16 KiB internal RAM (0x0000..0x{FX2_MAX_INTERNAL_RAM:04X})"
                    )));
                }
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

    if segments.is_empty() || segments.iter().all(|s| s.data.is_empty()) {
        return Err(DriverError::InvalidConfig(
            "Intel HEX image contains no data records".into(),
        ));
    }

    Ok(segments)
}

/// Parse an FX2LP firmware image in **either** format:
/// - **Raw 8051 binary** (the official `sigrok-firmware-fx2lafw` `.fw` format, loaded at `0x0000`)
/// - **Intel HEX** (`.ihx` / `.hex`, ASCII records starting with `':'`)
///
/// Validates non-empty size, internal FX2LP RAM bounds (`<= 16 KiB`),
/// and Intel HEX checksums/EOF framing when text records are provided.
pub fn parse_firmware_image(bytes: &[u8]) -> Result<Vec<HexSegment>> {
    if bytes.is_empty() {
        return Err(DriverError::InvalidConfig(
            "fx2lafw firmware image is empty".into(),
        ));
    }

    // Detect Intel HEX cleanly: UTF-8 text (with optional BOM) whose first non-whitespace byte is ':'.
    let bom_stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let first_non_ws = bom_stripped.iter().copied().find(|b| !b.is_ascii_whitespace());
    if first_non_ws == Some(b':') {
        if let Ok(text) = std::str::from_utf8(bom_stripped) {
            return parse_intel_hex(text);
        }
    }

    if bytes.len() > FX2_MAX_INTERNAL_RAM {
        return Err(DriverError::InvalidConfig(format!(
            "raw fx2lafw binary image is {} bytes, exceeding FX2LP 16 KiB internal RAM ({} bytes)",
            bytes.len(),
            FX2_MAX_INTERNAL_RAM
        )));
    }

    // Split raw binary into `FX2_RAM_CHUNK_MAX`-byte segments starting at 0x0000.
    let mut segments = Vec::with_capacity(bytes.len().div_ceil(FX2_RAM_CHUNK_MAX));
    for (idx, chunk) in bytes.chunks(FX2_RAM_CHUNK_MAX).enumerate() {
        segments.push(HexSegment {
            address: (idx * FX2_RAM_CHUNK_MAX) as u16,
            data: chunk.to_vec(),
        });
    }
    Ok(segments)
}

/// High-speed streaming unpacker converting interleaved 8-bit or 16-bit LE FX2LP
/// Bulk IN packets directly into planar 64-sample blocks in a [`CaptureStore`] using
/// the core crate's constant-run + SWAR 8×8 bit-matrix transpose fast path.
pub struct Fx2SampleUnpacker {
    unit_bytes: usize,
    target_samples: Option<u64>,
    emitted_samples: u64,
    /// Pending single byte if a 16-bit sample was split across USB packet boundaries.
    odd_byte: Option<u8>,
}

impl Fx2SampleUnpacker {
    pub fn new(_num_channels: usize, wide_16ch: bool, target_samples: Option<u64>) -> Self {
        Self {
            unit_bytes: if wide_16ch { 2 } else { 1 },
            target_samples,
            emitted_samples: 0,
            odd_byte: None,
        }
    }

    pub fn samples_ingested(&self) -> u64 {
        self.emitted_samples
    }

    pub fn is_complete(&self) -> bool {
        self.target_samples
            .is_some_and(|t| self.emitted_samples >= t)
    }

    /// Push raw bytes from a Bulk IN transfer into `store`.
    pub fn push_bytes(&mut self, bytes: &[u8], store: &mut CaptureStore) -> Result<()> {
        if self.is_complete() || bytes.is_empty() {
            return Ok(());
        }
        let remain_samples = match self.target_samples {
            Some(t) => t.saturating_sub(self.emitted_samples).min(usize::MAX as u64) as usize,
            None => usize::MAX,
        };

        if self.unit_bytes == 1 {
            let take = bytes.len().min(remain_samples);
            store.try_push_interleaved_bytes(&bytes[..take], 1)?;
            self.emitted_samples += take as u64;
            return Ok(());
        }

        // 16-bit wide mode (`unit_bytes == 2`): stitch odd trailing byte across USB transfers.
        let mut slice = bytes;
        let mut rem = remain_samples;
        if let Some(lo) = self.odd_byte.take() {
            let pair = [lo, slice[0]];
            store.try_push_interleaved_bytes(&pair, 2)?;
            self.emitted_samples += 1;
            rem = rem.saturating_sub(1);
            slice = &slice[1..];
            if rem == 0 || slice.is_empty() {
                return Ok(());
            }
        }

        let complete_samples = (slice.len() / 2).min(rem);
        if complete_samples > 0 {
            store.try_push_interleaved_bytes(&slice[..complete_samples * 2], 2)?;
            self.emitted_samples += complete_samples as u64;
            rem = rem.saturating_sub(complete_samples);
        }
        if rem > 0 && slice.len() % 2 == 1 {
            self.odd_byte = Some(slice[slice.len() - 1]);
        }

        Ok(())
    }

    /// Flush any remaining state (no-op with direct `push_interleaved_bytes` ingest).
    pub fn finish(&mut self, _store: &mut CaptureStore) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct CompiledTriggerStage {
    level_mask: u16,
    level_val: u16,
    rise_mask: u16,
    fall_mask: u16,
    either_mask: u16,
    needs_edge: bool,
    repeat_count: u32,
}

/// Real-time software trigger engine with circular pre-trigger buffer for FX2LP devices
/// (which lack on-chip FPGA hardware triggers).
pub struct Fx2SoftTrigger {
    stages: Vec<CompiledTriggerStage>,
    current_stage: usize,
    stage_hits: u32,
    unit_bytes: usize,
    prev_sample: Option<u16>,
    odd_byte: Option<u8>,
    pre_cap_bytes: usize,
    ring: Vec<u8>,
    ring_pos: usize,
    ring_filled: usize,
    triggered: bool,
    trigger_sample_index: Option<u64>,
}

impl Fx2SoftTrigger {
    pub fn new(
        spec: &TriggerSpec,
        wide_16ch: bool,
        target_samples: Option<u64>,
        sample_rate: u64,
    ) -> Self {
        let unit_bytes = if wide_16ch { 2 } else { 1 };
        let stages: Vec<CompiledTriggerStage> = spec
            .stages
            .iter()
            .filter(|st| !st.conditions.is_empty())
            .map(|st| {
                let mut level_mask = 0u16;
                let mut level_val = 0u16;
                let mut rise_mask = 0u16;
                let mut fall_mask = 0u16;
                let mut either_mask = 0u16;
                for (&ch, &cond) in &st.conditions {
                    if ch >= 16 {
                        continue;
                    }
                    let bit = 1u16 << ch;
                    match cond {
                        TriggerCondition::Low => {
                            level_mask |= bit;
                        }
                        TriggerCondition::High => {
                            level_mask |= bit;
                            level_val |= bit;
                        }
                        TriggerCondition::Rising => {
                            rise_mask |= bit;
                        }
                        TriggerCondition::Falling => {
                            fall_mask |= bit;
                        }
                        TriggerCondition::EitherEdge => {
                            either_mask |= bit;
                        }
                    }
                }
                CompiledTriggerStage {
                    level_mask,
                    level_val,
                    rise_mask,
                    fall_mask,
                    either_mask,
                    needs_edge: (rise_mask | fall_mask | either_mask) != 0,
                    repeat_count: st.repeat_count.max(1),
                }
            })
            .collect();

        let (_, pre_samples) = soft_pre_trigger_samples(spec, target_samples, sample_rate);
        let pre_cap_bytes = pre_samples * unit_bytes;
        let triggered = stages.is_empty();

        Self {
            stages,
            current_stage: 0,
            stage_hits: 0,
            unit_bytes,
            prev_sample: None,
            odd_byte: None,
            pre_cap_bytes,
            ring: if pre_cap_bytes > 0 && !triggered {
                vec![0u8; pre_cap_bytes]
            } else {
                Vec::new()
            },
            ring_pos: 0,
            ring_filled: 0,
            triggered,
            trigger_sample_index: None,
        }
    }

    pub fn is_triggered(&self) -> bool {
        self.triggered
    }

    pub fn trigger_sample_index(&self) -> Option<u64> {
        self.trigger_sample_index
    }

    #[inline]
    fn matches_stage(stage: &CompiledTriggerStage, prev: Option<u16>, cur: u16) -> bool {
        if (cur & stage.level_mask) != stage.level_val {
            return false;
        }
        if !stage.needs_edge {
            return true;
        }
        let Some(p) = prev else {
            return false;
        };
        let diff = p ^ cur;
        (cur & diff & stage.rise_mask) == stage.rise_mask
            && (!cur & diff & stage.fall_mask) == stage.fall_mask
            && (diff & stage.either_mask) == stage.either_mask
    }

    fn push_ring_slice(&mut self, bytes: &[u8]) {
        if self.pre_cap_bytes == 0 || bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.pre_cap_bytes {
            let tail = &bytes[bytes.len() - self.pre_cap_bytes..];
            self.ring.copy_from_slice(tail);
            self.ring_pos = 0;
            self.ring_filled = self.pre_cap_bytes;
            return;
        }
        let first = bytes.len().min(self.pre_cap_bytes - self.ring_pos);
        self.ring[self.ring_pos..self.ring_pos + first].copy_from_slice(&bytes[..first]);
        let rem = bytes.len() - first;
        if rem > 0 {
            self.ring[..rem].copy_from_slice(&bytes[first..]);
        }
        self.ring_pos = (self.ring_pos + bytes.len()) % self.pre_cap_bytes;
        self.ring_filled = (self.ring_filled + bytes.len()).min(self.pre_cap_bytes);
    }

    fn flush_ring_into(
        &mut self,
        unpacker: &mut Fx2SampleUnpacker,
        store: &mut CaptureStore,
    ) -> Result<u64> {
        let pre_samples = (self.ring_filled / self.unit_bytes) as u64;
        if self.ring_filled == 0 {
            return Ok(0);
        }
        if self.ring_filled < self.pre_cap_bytes {
            unpacker.push_bytes(&self.ring[..self.ring_filled], store)?;
        } else {
            unpacker.push_bytes(&self.ring[self.ring_pos..], store)?;
            if self.ring_pos > 0 {
                unpacker.push_bytes(&self.ring[..self.ring_pos], store)?;
            }
        }
        self.ring.clear();
        self.ring.shrink_to_fit();
        self.ring_filled = 0;
        self.ring_pos = 0;
        Ok(pre_samples)
    }

    /// Process an incoming USB Bulk IN byte buffer.
    ///
    /// - Before trigger fires: scans for multi-stage trigger match while maintaining the
    ///   pre-trigger circular buffer.
    /// - On trigger fire: flushes pre-trigger samples + post-trigger remainder into `store`
    ///   and records `store.set_trigger_sample(Some(pre_samples))`.
    /// - After trigger has fired: forwards directly to `unpacker.push_bytes`.
    pub fn process_bytes(
        &mut self,
        bytes: &[u8],
        unpacker: &mut Fx2SampleUnpacker,
        store: &mut CaptureStore,
    ) -> Result<()> {
        if self.triggered {
            return unpacker.push_bytes(bytes, store);
        }
        if bytes.is_empty() {
            return Ok(());
        }

        // Handle odd-byte stitching in 16-bit wide mode.
        let owned_buf;
        let data: &[u8] = if self.unit_bytes == 2 {
            if let Some(lo) = self.odd_byte.take() {
                let mut v = Vec::with_capacity(bytes.len() + 1);
                v.push(lo);
                v.extend_from_slice(bytes);
                if v.len() % 2 == 1 {
                    self.odd_byte = v.pop();
                }
                owned_buf = v;
                &owned_buf
            } else if bytes.len() % 2 == 1 {
                self.odd_byte = Some(bytes[bytes.len() - 1]);
                &bytes[..bytes.len() - 1]
            } else {
                bytes
            }
        } else {
            bytes
        };

        let n_samples = data.len() / self.unit_bytes;
        let mut match_idx: Option<usize> = None;

        for i in 0..n_samples {
            let cur = if self.unit_bytes == 1 {
                data[i] as u16
            } else {
                u16::from_le_bytes([data[i * 2], data[i * 2 + 1]])
            };
            let stage = &self.stages[self.current_stage];
            if Self::matches_stage(stage, self.prev_sample, cur) {
                self.stage_hits += 1;
                if self.stage_hits >= stage.repeat_count {
                    self.current_stage += 1;
                    self.stage_hits = 0;
                    if self.current_stage >= self.stages.len() {
                        match_idx = Some(i);
                        self.prev_sample = Some(cur);
                        break;
                    }
                }
            }
            self.prev_sample = Some(cur);
        }

        if let Some(idx) = match_idx {
            let byte_off = idx * self.unit_bytes;
            self.push_ring_slice(&data[..byte_off]);
            let pre_samples = self.flush_ring_into(unpacker, store)?;
            self.triggered = true;
            self.trigger_sample_index = Some(pre_samples);
            store.set_trigger_sample(Some(pre_samples));
            unpacker.push_bytes(&data[byte_off..], store)?;
            // From here on bytes go straight to the unpacker, so it must also get the first
            // half of a sample that this buffer ended in the middle of.
            if let Some(lo) = self.odd_byte.take() {
                unpacker.push_bytes(&[lo], store)?;
            }
        } else {
            self.push_ring_slice(data);
        }

        Ok(())
    }
}
