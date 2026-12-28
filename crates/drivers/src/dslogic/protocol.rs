//! Clean-room DSL v2 wire protocol implementation for DreamSourceLab DSLogic devices.
//!
//! Covers control command framing, 372-byte `DSL_setting` arm packets, 16-stage hardware
//! trigger encoding (including half/quarter-rate lane replication), 512-byte `ds_trigger_pos`
//! header parsing, and zero-transpose `LA_CROSS_DATA` planar ingest into `CaptureStore`.

use crate::dslogic::profiles::{DsLogicChannelMode, DsLogicProfile};
use crate::usb_common::trigger_timeout_option;
use bus_badger_core::{CaptureStore, ChannelInfo, TriggerCondition, TriggerSpec};
use bus_badger_driver_api::{CaptureConfig, CaptureMode, DriverError, Result};

// ── USB Endpoints & Interfaces ────────────────────────────────────────────────
pub const USB_INTERFACE: u8 = 0;
pub const EP_BULK_OUT: u8 = 0x02;
pub const EP_BULK_IN: u8 = 0x86;

// ── Vendor Control Requests (`bmRequestType = Vendor | Device`) ───────────────
pub const CMD_CTL_WR: u8 = 0xB0;
pub const CMD_CTL_RD_PRE: u8 = 0xB1;
pub const CMD_CTL_RD: u8 = 0xB2;

// ── `ctl_header.dest` Command Destinations ────────────────────────────────────
pub const DSL_CTL_FW_VERSION: u8 = 0;
pub const DSL_CTL_REVID_VERSION: u8 = 1;
pub const DSL_CTL_HW_STATUS: u8 = 2;
pub const DSL_CTL_PROG_B: u8 = 3;
pub const DSL_CTL_SYS: u8 = 4;
pub const DSL_CTL_LED: u8 = 5;
pub const DSL_CTL_INTRDY: u8 = 6;
pub const DSL_CTL_WORDWIDE: u8 = 7;
pub const DSL_CTL_START: u8 = 8;
pub const DSL_CTL_STOP: u8 = 9;
pub const DSL_CTL_BULK_WR: u8 = 10;
pub const DSL_CTL_REG: u8 = 11;
pub const DSL_CTL_NVM: u8 = 12;
pub const DSL_CTL_I2C_DSO: u8 = 13;
pub const DSL_CTL_I2C_REG: u8 = 14;
pub const DSL_CTL_I2C_STATUS: u8 = 15;

// ── `DSL_CTL_HW_STATUS` Bit Flags ─────────────────────────────────────────────
pub const BM_GPIF_DONE: u8 = 1 << 7;
pub const BM_FPGA_DONE: u8 = 1 << 6;
pub const BM_FPGA_INIT_B: u8 = 1 << 5;
pub const BM_SYS_OVERFLOW: u8 = 1 << 4;
pub const BM_SYS_CLR: u8 = 1 << 3;
pub const BM_SYS_EN: u8 = 1 << 2;
pub const BM_LED_RED: u8 = 1 << 1;
pub const BM_LED_GREEN: u8 = 1 << 0;

// ── Write-Only GPIF/FPGA Control Bits ─────────────────────────────────────────
pub const BM_WR_PROG_B: u8 = 1 << 2;
pub const BM_WR_INTRDY: u8 = 1 << 7;
pub const BM_WR_WORDWIDE: u8 = 1 << 0;

// ── FPGA I2C Register Addresses (`DSL_CTL_I2C_REG` / `DSL_CTL_I2C_STATUS`) ───
pub const HDL_VERSION_ADDR: u8 = 0x04;
pub const HW_STATUS_ADDR: u8 = 0x05;
pub const CTR0_ADDR: u8 = 0x70;
pub const CTR1_ADDR: u8 = 0x71;
pub const SEC_CTRL_ADDR: u8 = 0x73;
pub const SEC_DATA_ADDR: u8 = 0x75;
pub const VTH_ADDR: u8 = 0x78;

/// Expected FPGA HDL protocol version reported at `HDL_VERSION_ADDR`.
pub const DSL_HDL_VERSION: u8 = 0x0E;

// ── `CTR0_ADDR` Control Bits ──────────────────────────────────────────────────
pub const BM_NONE: u8 = 0;
pub const BM_FORCE_RDY: u8 = 1 << 1;
pub const BM_FORCE_STOP: u8 = 1 << 2;

// ── PGL12 EEPROM Security Handshake Constants ─────────────────────────────────
pub const BM_SECU_READY: u8 = 1 << 3;
pub const BM_SECU_PASS: u8 = 1 << 4;
pub const SECU_STEPS: usize = 8;
pub const SECU_START: u16 = 0x0513;
pub const SECU_CHECK: u16 = 0x0219;
pub const SECU_EEP_ADDR: u16 = 0x3C00;
pub const SECU_TRY_CNT: usize = 8;

// ── Capture & Framing Constants ───────────────────────────────────────────────
pub const NUM_TRIGGER_STAGES: usize = 16;
pub const TRIGGER_PROBES: usize = 16;
pub const DS_MAX_TRIG_PERCENT: u64 = 90;
/// Pre-trigger limit in Stream Mode, where the on-board memory also buffers the USB transfer.
pub const DS_MAX_STREAM_TRIG_PERCENT: u64 = 10;
pub const DSLOGIC_ATOMIC_BITS: u32 = 6;
pub const DSLOGIC_ATOMIC_SAMPLES: u64 = 1 << DSLOGIC_ATOMIC_BITS; // 64
pub const DSLOGIC_ATOMIC_SIZE: u64 = 1 << (DSLOGIC_ATOMIC_BITS - 3); // 8 bytes
pub const DSLOGIC_ATOMIC_MASK: u16 = 0xFFFF << DSLOGIC_ATOMIC_BITS; // 0xFFC0
pub const SAMPLES_ALIGN: u64 = 1023;
/// Maximum sample count representable in DSLogic's 32-bit `cnt_l`/`cnt_h` (`actual_samples >> 4`)
/// without wrapping modulo `2^36`.
pub const MAX_DSLOGIC_STREAM_SAMPLES: u64 = ((u32::MAX as u64) << 4) & !SAMPLES_ALIGN;
pub const HEADER_SIZE_USB2: usize = 512;
pub const TRIG_CHECKID: u32 = 0x5555_5555;
pub const NUM_SIMUL_TRANSFERS: usize = 64;

/// Exact byte length of `struct DSL_setting` on the wire (186 x `u16` words).
pub const DSL_SETTING_BYTE_LEN: usize = 372;
pub const DSL_SETTING_WORD_LEN: u32 = (DSL_SETTING_BYTE_LEN / 2) as u32;

// ── `DSL_setting.mode` Bit Positions ──────────────────────────────────────────
pub const TRIG_EN_BIT: u16 = 0;
pub const CLK_TYPE_BIT: u16 = 1;
pub const CLK_EDGE_BIT: u16 = 2;
pub const RLE_MODE_BIT: u16 = 3;
pub const DSO_MODE_BIT: u16 = 4;
pub const HALF_MODE_BIT: u16 = 5;
pub const QUAR_MODE_BIT: u16 = 6;
pub const ANALOG_MODE_BIT: u16 = 7;
pub const FILTER_BIT: u16 = 8;
pub const INSTANT_BIT: u16 = 9;
pub const SLOW_ACQ_BIT: u16 = 10;
pub const STRIG_MODE_BIT: u16 = 11;
pub const STREAM_MODE_BIT: u16 = 12;
pub const LPB_TEST_BIT: u16 = 13;
pub const EXT_TEST_BIT: u16 = 14;
pub const INT_TEST_BIT: u16 = 15;

// ── `DSL_setting` TLV Framing Constants ───────────────────────────────────────
const SYNC_START: u32 = 0xF5A5_F5A5;
const SYNC_END: u32 = 0xFA5A_FA5A;
const MODE_HEADER: u16 = 0x0001;
const DIVIDER_HEADER: u16 = 0x0102;
const COUNT_HEADER: u16 = 0x0302;
const TRIG_POS_HEADER: u16 = 0x0502;
const TRIG_GLB_HEADER: u16 = 0x0701;
const DSO_COUNT_HEADER: u16 = 0x0802;
const CH_EN_HEADER: u16 = 0x0A02;
const FGAIN_HEADER: u16 = 0x0C01;
const TRIG_HEADER: u16 = 0x40A0;

/// Encode a `CMD_CTL_WR` payload: 4-byte packed `ctl_header` + data bytes.
pub fn encode_ctl_wr(dest: u8, offset: u16, data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > 60 {
        return Err(DriverError::InvalidConfig(format!(
            "DSL control write payload {} bytes exceeds 60-byte limit",
            data.len()
        )));
    }
    let mut buf = Vec::with_capacity(4 + data.len());
    buf.push(dest);
    buf.extend_from_slice(&offset.to_le_bytes());
    buf.push(data.len() as u8);
    buf.extend_from_slice(data);
    Ok(buf)
}

/// Encode the 4-byte `CMD_CTL_RD_PRE` header preceding a `CMD_CTL_RD` IN transfer.
pub fn encode_ctl_rd_pre(dest: u8, offset: u16, size: u8) -> [u8; 4] {
    let off = offset.to_le_bytes();
    [dest, off[0], off[1], size]
}

/// An on/off driver option, or `None` when it is not set. Clients send these as a bool, a
/// number or text (the CLI turns `key=1` into a number), so all three are understood; a value
/// that is none of them is an error rather than a silent "off".
fn switch_option(config: &CaptureConfig, key: &str) -> Result<Option<bool>> {
    let Some(value) = config.options.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let text = match value.as_f64() {
        Some(1.0) => "1".to_string(),
        Some(0.0) => "0".to_string(),
        _ => value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_ascii_lowercase),
    };
    match text.as_str() {
        "true" | "1" => Ok(Some(true)),
        "false" | "0" => Ok(Some(false)),
        // The glitch filter is documented by the shortest pulse it removes.
        "1t" if key == "filter" => Ok(Some(true)),
        "none" if key == "filter" => Ok(Some(false)),
        _ => Err(DriverError::InvalidConfig(format!(
            "DSLogic option `{key}` cannot be {value}: use {}",
            if key == "filter" { "\"none\" or \"1t\"" } else { "true or false" }
        ))),
    }
}

/// Largest share of the per-channel on-board memory that can hold pre-trigger samples.
fn max_trigger_percent(stream: bool) -> u64 {
    if stream {
        DS_MAX_STREAM_TRIG_PERCENT
    } else {
        DS_MAX_TRIG_PERCENT
    }
}

/// `spec`'s pre-trigger ratio, limited to `max_ratio`, applied to `span` samples.
fn pre_trigger_samples(spec: &TriggerSpec, span: u64, max_ratio: f32) -> u64 {
    let percent = (spec.pre_trigger_ratio.clamp(0.0, max_ratio) * 100.0) as f64;
    ((percent / 100.0) * (span as f64)) as u64
}

/// The trigger position to program: the requested share of `span` samples within what the
/// hardware can do, in whole 64-sample units (at least one).
fn pre_trigger_position(
    trigger: Option<&TriggerSpec>,
    span: u64,
    hw_channel_depth: u64,
    stream: bool,
) -> u64 {
    let max_ratio = DS_MAX_TRIG_PERCENT as f32 / 100.0;
    let mut tpos = trigger
        .map_or(0, |t| pre_trigger_samples(t, span, max_ratio))
        .max(DSLOGIC_ATOMIC_SAMPLES);
    let max_tpos = hw_channel_depth * max_trigger_percent(stream) / 100;
    if max_tpos >= DSLOGIC_ATOMIC_SAMPLES {
        tpos = tpos.min(max_tpos);
    }
    tpos.min(u32::MAX as u64) & !(DSLOGIC_ATOMIC_SAMPLES - 1)
}

/// Fully validated hardware capture plan derived from a `DsLogicProfile` + `CaptureConfig`.
#[derive(Debug, Clone)]
pub struct DsLogicCapturePlan {
    pub channel_mode: DsLogicChannelMode,
    pub stream: bool,
    pub continuous: bool,
    pub memory_limit_bytes: Option<u64>,
    pub compress_stream: bool,
    pub allow_disk_spool: bool,
    pub disk_spool_limit_bytes: Option<u64>,
    pub sample_rate: u64,
    pub enabled_channels: Vec<usize>,
    pub channel_mask: u16,
    pub limit_samples: u64,
    pub actual_samples: u64,
    pub actual_bytes: u64,
    pub hw_channel_depth: u64,
    pub half_mode: bool,
    pub quar_mode: bool,
    pub rle_mode: bool,
    pub filter_1t: bool,
    pub external_clock: bool,
    pub clock_falling_edge: bool,
    pub internal_test: bool,
    pub vth_volts: f32,
    pub vth_dac: u8,
    /// How long to wait for the trigger; `0` waits until the capture is cancelled.
    pub trigger_timeout_ms: u64,
    pub transfer_size: usize,
    pub num_transfers: usize,
    pub setting: DslSetting,
    /// Non-fatal notes about how the request was adjusted (e.g. a capped pre-trigger
    /// window); surfaced through `LogicDevice::take_capture_warnings`.
    pub warnings: Vec<String>,
}

impl DsLogicCapturePlan {
    pub fn build(profile: &DsLogicProfile, config: &CaptureConfig) -> Result<Self> {
        if !config.continuous && config.sample_count == 0 {
            return Err(DriverError::InvalidConfig(
                "sample_count must be greater than 0".into(),
            ));
        }

        let internal_test = switch_option(config, "internal_test")?.unwrap_or(false);
        let older_name = switch_option(config, "filter_1t")?;
        let filter_1t = switch_option(config, "filter")?.or(older_name).unwrap_or(false);
        let external_clock = switch_option(config, "external_clock")?.unwrap_or(false);
        let clock_falling_edge = match config.options.get("clock_edge") {
            None | Some(serde_json::Value::Null) => false,
            Some(v) => match v.as_str().map(str::to_ascii_lowercase).as_deref() {
                Some("rising") => false,
                Some("falling") => true,
                _ => {
                    return Err(DriverError::InvalidConfig(format!(
                        "DSLogic option `clock_edge` cannot be {v}: use \"rising\" or \"falling\""
                    )))
                }
            },
        };
        let trigger_timeout_ms = trigger_timeout_option(config);

        let effective_mode = if internal_test {
            CaptureMode::Buffer
        } else {
            config.mode
        };

        if config.continuous && effective_mode != CaptureMode::Stream {
            return Err(DriverError::InvalidConfig(
                "continuous streaming is only supported in Stream mode (Buffer mode uses finite onboard SDRAM)".into(),
            ));
        }

        let (channel_mode, enabled_channels) =
            profile.select_mode(effective_mode, config.sample_rate, &config.enabled_channels)?;
        let ch_num = enabled_channels.len() as u64;
        if ch_num == 0 {
            return Err(DriverError::InvalidConfig(
                "at least one channel must be enabled".into(),
            ));
        }

        let mut channel_mask = 0u16;
        for &ch in &enabled_channels {
            channel_mask |= 1u16 << ch;
        }

        // Hardware SDRAM depth per enabled channel (aligned down to 1024-sample boundary).
        let hw_channel_depth = (profile.hw_depth_bits / ch_num) & !SAMPLES_ALIGN;

        // Validate sample count against SDRAM depth in Buffer Mode (unless RLE is enabled).
        let rle_mode = config.rle_compression && !channel_mode.stream;
        let limit_samples = if config.continuous {
            MAX_DSLOGIC_STREAM_SAMPLES
        } else {
            config.sample_count
        };
        if !channel_mode.stream && !rle_mode && limit_samples > hw_channel_depth {
            return Err(DriverError::InvalidConfig(format!(
                "requested {} samples exceeds {} Buffer Mode SDRAM capacity of {} samples with {} enabled channel(s) (enable --rle or use --mode stream)",
                limit_samples, profile.model, hw_channel_depth, ch_num
            )));
        }

        let actual_samples = if config.continuous {
            MAX_DSLOGIC_STREAM_SAMPLES
        } else {
            let aligned = limit_samples.saturating_add(SAMPLES_ALIGN) & !SAMPLES_ALIGN;
            if aligned > MAX_DSLOGIC_STREAM_SAMPLES {
                return Err(DriverError::InvalidConfig(format!(
                    "requested {} samples exceeds DSLogic hardware sample counter limit ({MAX_DSLOGIC_STREAM_SAMPLES})",
                    limit_samples
                )));
            }
            aligned
        };
        let actual_bytes =
            (actual_samples / DSLOGIC_ATOMIC_SAMPLES) * ch_num * DSLOGIC_ATOMIC_SIZE;

        let half_mode = config.sample_rate == profile.half_samplerate;
        let quar_mode = config.sample_rate == profile.quarter_samplerate;

        let default_vth = 1.0_f32;
        let requested_vth = config.voltage_threshold.unwrap_or(default_vth);
        if !requested_vth.is_finite() {
            return Err(DriverError::InvalidConfig(format!(
                "voltage threshold must be a number of volts, not {requested_vth}"
            )));
        }
        let (vth_volts, vth_dac) = profile.vth_to_dac(requested_vth);

        // Compute USB 2.0 transfer sizing matching `dsl.c:2083-2148`.
        let bytes_per_ms =
            ((config.sample_rate as f64 / 1000.0) * (ch_num as f64) / 8.0).ceil() as u64;
        let bytes_per_ms_nonzero = bytes_per_ms.max(1);
        let raw_buf_size = if channel_mode.stream {
            (20 * bytes_per_ms_nonzero).max(512) as usize
        } else {
            1024 * 1024
        };
        let transfer_size = ((raw_buf_size + 511) & !511).min(1024 * 1024);
        let num_transfers = if channel_mode.stream {
            // Pre-queue ~250 ms of USB Bulk IN transfers (up to 64) so host OS scheduling hiccups
            // never starve the DSLogic hardware FIFO at 35-40 MB/s sustained streaming.
            let total_bytes = 250.0 * (bytes_per_ms_nonzero as f64);
            let n = (total_bytes / (transfer_size as f64)).ceil() as usize;
            n.clamp(6, NUM_SIMUL_TRANSFERS)
        } else {
            4
        };

        // An open-ended capture has no length to take the pre-trigger ratio of; like the
        // fx2lafw driver, read the ratio as a share of one second.
        let pre_trigger_span = if config.continuous {
            config.sample_rate
        } else {
            limit_samples
        };
        let setting = DslSetting::from_plan_fields(
            &channel_mode,
            config.sample_rate,
            pre_trigger_span,
            actual_samples,
            hw_channel_depth,
            ch_num as usize,
            channel_mask,
            half_mode,
            quar_mode,
            rle_mode,
            filter_1t,
            external_clock,
            clock_falling_edge,
            internal_test,
            bytes_per_ms,
            config.trigger.as_ref(),
        )?;

        let mut warnings = Vec::new();
        let total_channels = profile.total_channels;
        if config.enabled_channels.is_empty() && enabled_channels.len() < total_channels {
            let mode = if channel_mode.stream { "stream" } else { "buffer" };
            let full_mode = profile
                .modes
                .iter()
                .filter(|m| {
                    m.stream == channel_mode.stream && m.max_enabled_channels >= total_channels
                })
                .max_by_key(|m| m.max_samplerate);
            let advice = full_mode.map_or(String::new(), |m| {
                format!(
                    " All {total_channels} channels need a sample rate from {} to {} Hz.",
                    m.min_samplerate, m.max_samplerate
                )
            });
            warnings.push(format!(
                "Only channels 0 to {} of {total_channels} were captured: no channels were chosen, \
                 and the {} records at most {ch_num} at {} Hz in {mode} mode.{advice}",
                ch_num - 1,
                profile.model,
                config.sample_rate
            ));
        }
        if vth_volts != requested_vth {
            warnings.push(format!(
                "Voltage threshold was set to {vth_volts} V ({requested_vth} V was requested): the \
                 {} accepts 0 to {} V.",
                profile.model,
                if profile.max25_vth { 2.5 } else { 5.0 }
            ));
        }
        if let Some(spec) = config.trigger.as_ref().filter(|t| !t.stages.is_empty()) {
            let requested = pre_trigger_samples(spec, pre_trigger_span, 1.0);
            let actual = pre_trigger_position(
                Some(spec),
                pre_trigger_span,
                hw_channel_depth,
                channel_mode.stream,
            );
            // Rounding down to the 64-sample unit of the trigger position is not a reduction.
            if actual.saturating_add(DSLOGIC_ATOMIC_SAMPLES) <= requested {
                let max_percent = max_trigger_percent(channel_mode.stream);
                let max_samples = hw_channel_depth * max_percent / 100;
                let reason = if requested > max_samples {
                    format!(
                        "in {} mode the {} keeps at most {max_percent}% of its on-board memory per \
                         channel ({max_samples} samples here) as pre-trigger. Lower \
                         pre_trigger_ratio or the sample {}, or enable fewer channels, to get \
                         the full pre-trigger window.",
                        if channel_mode.stream { "stream" } else { "buffer" },
                        profile.model,
                        if config.continuous { "rate" } else { "count" }
                    )
                } else {
                    format!(
                        "the {} places the trigger at most {DS_MAX_TRIG_PERCENT}% into a capture. \
                         Lower pre_trigger_ratio to 0.9 or less.",
                        profile.model
                    )
                };
                warnings.push(format!(
                    "Pre-trigger was capped at {actual} samples ({requested} were requested): {reason}"
                ));
            }
        }

        Ok(Self {
            channel_mode,
            stream: channel_mode.stream,
            continuous: config.continuous,
            memory_limit_bytes: config.memory_limit_bytes,
            compress_stream: config.compress_stream,
            allow_disk_spool: config.allow_disk_spool,
            disk_spool_limit_bytes: config.disk_spool_limit_bytes,
            sample_rate: config.sample_rate,
            enabled_channels,
            channel_mask,
            limit_samples,
            actual_samples,
            actual_bytes,
            hw_channel_depth,
            half_mode,
            quar_mode,
            rle_mode,
            filter_1t,
            external_clock,
            clock_falling_edge,
            internal_test,
            vth_volts,
            vth_dac,
            trigger_timeout_ms,
            transfer_size,
            num_transfers,
            setting,
            warnings,
        })
    }
}

/// Wire representation of DSLogic's 372-byte `struct DSL_setting` FPGA arm packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DslSetting {
    pub mode: u16,
    pub div_l: u16,
    pub div_h: u16,
    pub cnt_l: u16,
    pub cnt_h: u16,
    pub tpos_l: u16,
    pub tpos_h: u16,
    pub trig_glb: u16,
    pub dso_cnt_l: u16,
    pub dso_cnt_h: u16,
    pub ch_en_l: u16,
    pub ch_en_h: u16,
    pub fgain: u16,
    pub trig_mask0: [u16; NUM_TRIGGER_STAGES],
    pub trig_mask1: [u16; NUM_TRIGGER_STAGES],
    pub trig_value0: [u16; NUM_TRIGGER_STAGES],
    pub trig_value1: [u16; NUM_TRIGGER_STAGES],
    pub trig_edge0: [u16; NUM_TRIGGER_STAGES],
    pub trig_edge1: [u16; NUM_TRIGGER_STAGES],
    pub trig_logic0: [u16; NUM_TRIGGER_STAGES],
    pub trig_logic1: [u16; NUM_TRIGGER_STAGES],
    pub trig_count: [u32; NUM_TRIGGER_STAGES],
}

impl DslSetting {
    #[allow(clippy::too_many_arguments)]
    pub fn from_plan_fields(
        channel_mode: &DsLogicChannelMode,
        sample_rate: u64,
        pre_trigger_span: u64,
        actual_samples: u64,
        hw_channel_depth: u64,
        enabled_channel_count: usize,
        channel_mask: u16,
        half_mode: bool,
        quar_mode: bool,
        rle_mode: bool,
        filter_1t: bool,
        external_clock: bool,
        clock_falling_edge: bool,
        internal_test: bool,
        bytes_per_ms: u64,
        trigger: Option<&TriggerSpec>,
    ) -> Result<Self> {
        let trigger_active = trigger.map(|t| !t.stages.is_empty()).unwrap_or(false);
        if let Some(t) = trigger {
            if t.stages.len() > NUM_TRIGGER_STAGES {
                return Err(DriverError::InvalidConfig(format!(
                    "DSLogic supports at most {} trigger stages (got {})",
                    NUM_TRIGGER_STAGES,
                    t.stages.len()
                )));
            }
            for (stage_idx, stage) in t.stages.iter().enumerate() {
                for &ch in stage.conditions.keys() {
                    if ch >= channel_mode.total_channels {
                        return Err(DriverError::InvalidConfig(format!(
                            "trigger stage {} references channel {} out of range (0..{})",
                            stage_idx, ch, channel_mode.total_channels
                        )));
                    }
                    // Trigger channels are device channel numbers. The FPGA would happily
                    // trigger on a disabled channel, but that signal is absent from the
                    // (compacted) capture, so the user could never see what fired.
                    if (channel_mask >> ch) & 1 == 0 {
                        return Err(DriverError::InvalidConfig(format!(
                            "trigger stage {stage_idx} references channel D{ch}, which is not in the enabled \
                             channel set; enable D{ch} for this capture or remove it from the trigger"
                        )));
                    }
                }
            }
        }

        let slow_acq = bytes_per_ms < 1024;
        let mode: u16 = ((trigger_active as u16) << TRIG_EN_BIT)
            | ((external_clock as u16) << CLK_TYPE_BIT)
            | ((clock_falling_edge as u16) << CLK_EDGE_BIT)
            | ((rle_mode as u16) << RLE_MODE_BIT)
            | ((half_mode as u16) << HALF_MODE_BIT)
            | ((quar_mode as u16) << QUAR_MODE_BIT)
            | ((filter_1t as u16) << FILTER_BIT)
            | ((slow_acq as u16) << SLOW_ACQ_BIT)
            | ((channel_mode.stream as u16) << STREAM_MODE_BIT)
            | ((internal_test as u16) << INT_TEST_BIT);

        // Sample rate divider (`dsl.c:1080-1087`)
        let raw_div =
            ((channel_mode.hw_max_samplerate as f64) / (sample_rate as f64)).ceil() as u32;
        let pre_div = channel_mode.pre_div.max(1);
        let pre_div_bits = if raw_div >= pre_div {
            pre_div - 1
        } else {
            raw_div.saturating_sub(1)
        };
        let post_div = ((raw_div as f64) / (pre_div as f64)).ceil() as u32;
        let div_l = (post_div & 0xFFFF) as u16;
        let div_h = ((pre_div_bits << 8) as u16).wrapping_add((post_div >> 16) as u16);

        // Capture counter (`dsl.c:1090-1098`)
        let cnt_units = actual_samples >> 4;
        let cnt_l = (cnt_units & 0xFFFF) as u16;
        let cnt_h = ((cnt_units >> 16) & 0xFFFF) as u16;
        let dso_cnt_l = (actual_samples & 0xFFFF) as u16;
        let dso_cnt_h = ((actual_samples >> 16) & 0xFFFF) as u16;

        // Pre-trigger position (`dsl.c:1100-1108`)
        let tpos_u32 =
            pre_trigger_position(trigger, pre_trigger_span, hw_channel_depth, channel_mode.stream)
                as u32;
        let tpos_l = tpos_u32 as u16;
        let tpos_h = (tpos_u32 >> 16) as u16;

        // Trigger global register: upper byte = enabled channel count, lower byte = 0-based stage count.
        let stage_reg = if trigger_active {
            let n = trigger.unwrap().stages.len();
            (n.saturating_sub(1) & 0xFF) as u16
        } else {
            0
        };
        let trig_glb = (((enabled_channel_count as u16) & 0x1F) << 8) | stage_reg;

        // Default all 16 stages to "don't care" (`mask = 0xFFFF`, `value = 0`, `edge = 0`, `logic = 2`).
        let mut trig_mask0 = [0xFFFFu16; NUM_TRIGGER_STAGES];
        let trig_mask1 = [0xFFFFu16; NUM_TRIGGER_STAGES];
        let mut trig_value0 = [0u16; NUM_TRIGGER_STAGES];
        let trig_value1 = [0u16; NUM_TRIGGER_STAGES];
        let mut trig_edge0 = [0u16; NUM_TRIGGER_STAGES];
        let trig_edge1 = [0u16; NUM_TRIGGER_STAGES];
        let trig_logic0 = [2u16; NUM_TRIGGER_STAGES];
        let trig_logic1 = [2u16; NUM_TRIGGER_STAGES];
        let mut trig_count = [0u32; NUM_TRIGGER_STAGES];

        if let Some(spec) = trigger {
            let multi_stage =
                spec.stages.len() > 1 || spec.stages.first().is_some_and(|s| s.repeat_count > 1);
            for (i, stage) in spec.stages.iter().enumerate() {
                let (mask, value, edge) =
                    encode_trigger_stage(&stage.conditions, quar_mode, half_mode);
                trig_mask0[i] = mask;
                trig_value0[i] = value;
                trig_edge0[i] = edge;
                trig_count[i] = if multi_stage {
                    stage.repeat_count.max(1)
                } else {
                    0
                };
            }
        }

        Ok(Self {
            mode,
            div_l,
            div_h,
            cnt_l,
            cnt_h,
            tpos_l,
            tpos_h,
            trig_glb,
            dso_cnt_l,
            dso_cnt_h,
            ch_en_l: channel_mask,
            ch_en_h: 0,
            fgain: 0,
            trig_mask0,
            trig_mask1,
            trig_value0,
            trig_value1,
            trig_edge0,
            trig_edge1,
            trig_logic0,
            trig_logic1,
            trig_count,
        })
    }

    /// Serialize into the exact 372-byte little-endian buffer expected by EP `0x02`.
    pub fn to_bytes(&self) -> [u8; DSL_SETTING_BYTE_LEN] {
        let mut out = Vec::with_capacity(DSL_SETTING_BYTE_LEN);
        let push_u16 = |buf: &mut Vec<u8>, v: u16| buf.extend_from_slice(&v.to_le_bytes());
        let push_u32 = |buf: &mut Vec<u8>, v: u32| buf.extend_from_slice(&v.to_le_bytes());

        push_u32(&mut out, SYNC_START);

        push_u16(&mut out, MODE_HEADER);
        push_u16(&mut out, self.mode);

        push_u16(&mut out, DIVIDER_HEADER);
        push_u16(&mut out, self.div_l);
        push_u16(&mut out, self.div_h);

        push_u16(&mut out, COUNT_HEADER);
        push_u16(&mut out, self.cnt_l);
        push_u16(&mut out, self.cnt_h);

        push_u16(&mut out, TRIG_POS_HEADER);
        push_u16(&mut out, self.tpos_l);
        push_u16(&mut out, self.tpos_h);

        push_u16(&mut out, TRIG_GLB_HEADER);
        push_u16(&mut out, self.trig_glb);

        push_u16(&mut out, DSO_COUNT_HEADER);
        push_u16(&mut out, self.dso_cnt_l);
        push_u16(&mut out, self.dso_cnt_h);

        push_u16(&mut out, CH_EN_HEADER);
        push_u16(&mut out, self.ch_en_l);
        push_u16(&mut out, self.ch_en_h);

        push_u16(&mut out, FGAIN_HEADER);
        push_u16(&mut out, self.fgain);

        push_u16(&mut out, TRIG_HEADER);
        for &v in &self.trig_mask0 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_mask1 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_value0 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_value1 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_edge0 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_edge1 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_logic0 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_logic1 {
            push_u16(&mut out, v);
        }
        for &v in &self.trig_count {
            push_u32(&mut out, v);
        }

        push_u32(&mut out, SYNC_END);

        debug_assert_eq!(out.len(), DSL_SETTING_BYTE_LEN);
        out.try_into()
            .expect("DSL_setting serialized length must equal 372 bytes")
    }
}

/// Encode one trigger stage into `(mask, value, edge)` matching `libsigrok4DSL/trigger.c`.
///
/// Per channel bit `i`:
/// - Unspecified (`'X'`): `mask = 1, value = 0, edge = 0`
/// - `Low` (`'0'`): `mask = 0, value = 0, edge = 0`
/// - `High` (`'1'`): `mask = 0, value = 1, edge = 0`
/// - `Rising` (`'R'`): `mask = 0, value = 1, edge = 1`
/// - `Falling` (`'F'`): `mask = 0, value = 0, edge = 1`
/// - `EitherEdge` (`'C'`): `mask = 1, value = 0, edge = 1`
///
/// In `half_mode` (8ch / 200 MHz), bits `0..8` are duplicated into `8..16`.
/// In `quar_mode` (4ch / 400 MHz), bits `0..4` are replicated 4x across all 16 bits.
pub fn encode_trigger_stage(
    conditions: &std::collections::BTreeMap<usize, TriggerCondition>,
    quar_mode: bool,
    half_mode: bool,
) -> (u16, u16, u16) {
    let mut mask = 0u16;
    let mut value = 0u16;
    let mut edge = 0u16;

    for ch in 0..TRIGGER_PROBES {
        let bit = 1u16 << ch;
        match conditions.get(&ch) {
            None => {
                mask |= bit;
            }
            Some(TriggerCondition::Low) => {}
            Some(TriggerCondition::High) => {
                value |= bit;
            }
            Some(TriggerCondition::Rising) => {
                value |= bit;
                edge |= bit;
            }
            Some(TriggerCondition::Falling) => {
                edge |= bit;
            }
            Some(TriggerCondition::EitherEdge) => {
                mask |= bit;
                edge |= bit;
            }
        }
    }

    let replicate = |word: u16| -> u16 {
        if quar_mode {
            let q = word & 0x000F;
            (q << 12) | (q << 8) | (q << 4) | q
        } else if half_mode {
            let h = word & 0x00FF;
            (h << 8) | h
        } else {
            word
        }
    };

    (replicate(mask), replicate(value), replicate(edge))
}

/// Parsed 512-byte `struct ds_trigger_pos` header packet sent first on EP `0x86`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerPosHeader {
    pub check_id: u32,
    pub real_pos: u32,
    pub ram_saddr: u32,
    pub remain_cnt_l: u32,
    pub remain_cnt_h: u32,
    pub status: u32,
}

impl TriggerPosHeader {
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < 24 {
            return Err(DriverError::Hardware(format!(
                "DSLogic trigger header too short: {} bytes (expected {})",
                buf.len(),
                HEADER_SIZE_USB2
            )));
        }
        let u32_at = |off: usize| -> u32 {
            u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
        };
        let hdr = Self {
            check_id: u32_at(0),
            real_pos: u32_at(4),
            ram_saddr: u32_at(8),
            remain_cnt_l: u32_at(12),
            remain_cnt_h: u32_at(16),
            status: u32_at(20),
        };
        if hdr.check_id != TRIG_CHECKID {
            return Err(DriverError::Hardware(format!(
                "DSLogic trigger header invalid check_id: 0x{:08X} (expected 0x{:08X})",
                hdr.check_id, TRIG_CHECKID
            )));
        }
        Ok(hdr)
    }

    pub fn remain_cnt(&self) -> u64 {
        ((self.remain_cnt_h as u64) << 32) | (self.remain_cnt_l as u64)
    }

    pub fn trigger_hit(&self) -> bool {
        (self.status & 0x01) != 0
    }

    /// Compute adjusted `(actual_samples, actual_bytes)` for Buffer Mode captures,
    /// matching `dsl.c:2473-2477` using the FPGA's programmed `actual_samples` (aligned to 1024).
    pub fn adjusted_buffer_counts(
        &self,
        programmed_samples: u64,
        enabled_channels: usize,
    ) -> Result<(u64, u64)> {
        let remain = self.remain_cnt();
        if remain >= programmed_samples {
            return Err(DriverError::Hardware(format!(
                "DSLogic reported remain_cnt ({remain}) >= programmed_samples ({programmed_samples}); no valid samples captured"
            )));
        }
        let aligned_samples = (programmed_samples - remain) & !SAMPLES_ALIGN;
        if aligned_samples == 0 {
            return Err(DriverError::Hardware(
                "DSLogic Buffer Mode captured fewer than 1024 aligned samples".into(),
            ));
        }
        let bytes = (aligned_samples / DSLOGIC_ATOMIC_SAMPLES)
            * (enabled_channels as u64)
            * DSLOGIC_ATOMIC_SIZE;
        let samples = (bytes / (enabled_channels as u64)) * 8;
        Ok((samples, bytes))
    }
}

/// Stateful zero-transpose framing decoder for DSLogic `LA_CROSS_DATA` bulk IN payloads
/// that feeds unpacked 64-sample planar blocks into any target `&mut CaptureStore`.
pub struct CrossDataStreamDecoder {
    enabled_channels: usize,
    target_bytes: u64,
    received_bytes: u64,
    group_bytes: usize,
    pending: Vec<u8>,
    scratch_words: Vec<u64>,
}

impl CrossDataStreamDecoder {
    pub fn new(enabled_channels: usize, target_bytes: u64) -> Self {
        let group_bytes = enabled_channels * 8;
        Self {
            enabled_channels,
            target_bytes,
            received_bytes: 0,
            group_bytes,
            pending: Vec::with_capacity(group_bytes),
            scratch_words: vec![0u64; enabled_channels],
        }
    }

    pub fn received_bytes(&self) -> u64 {
        self.received_bytes
    }

    pub fn is_complete(&self) -> bool {
        self.received_bytes >= self.target_bytes
    }

    pub fn push_bytes_into(&mut self, store: &mut CaptureStore, data: &[u8]) -> Result<()> {
        if self.received_bytes >= self.target_bytes || data.is_empty() || self.group_bytes == 0 {
            return Ok(());
        }
        let remain = (self.target_bytes - self.received_bytes).min(data.len() as u64) as usize;
        let slice = &data[..remain];
        self.received_bytes += slice.len() as u64;

        let mut offset = 0;

        // Finish any partially accumulated channel group from the previous transfer.
        if !self.pending.is_empty() {
            let need = self.group_bytes - self.pending.len();
            let take = need.min(slice.len());
            self.pending.extend_from_slice(&slice[..take]);
            offset += take;
            if self.pending.len() == self.group_bytes {
                for (ch, slot) in self
                    .scratch_words
                    .iter_mut()
                    .enumerate()
                    .take(self.enabled_channels)
                {
                    let b = &self.pending[ch * 8..(ch + 1) * 8];
                    *slot = u64::from_le_bytes(b.try_into().unwrap());
                }
                store.push_planar_block(&self.scratch_words, 64)?;
                self.pending.clear();
            }
        }

        // Fast path: process full aligned groups directly from `slice`.
        while offset + self.group_bytes <= slice.len() {
            for (ch, slot) in self
                .scratch_words
                .iter_mut()
                .enumerate()
                .take(self.enabled_channels)
            {
                let start = offset + ch * 8;
                let b = &slice[start..start + 8];
                *slot = u64::from_le_bytes(b.try_into().unwrap());
            }
            store.push_planar_block(&self.scratch_words, 64)?;
            offset += self.group_bytes;
        }

        // Stash trailing partial group bytes for the next transfer.
        if offset < slice.len() {
            self.pending.extend_from_slice(&slice[offset..]);
        }

        Ok(())
    }
}

/// Zero-transpose streaming unpacker owning its `CaptureStore` (convenience wrapper over
/// [`CrossDataStreamDecoder`]).
pub struct CrossDataUnpacker {
    store: CaptureStore,
    decoder: CrossDataStreamDecoder,
}

impl CrossDataUnpacker {
    pub fn new(
        sample_rate: u64,
        enabled_channels: &[usize],
        target_bytes: u64,
    ) -> Result<Self> {
        let channels: Vec<ChannelInfo> = enabled_channels
            .iter()
            .enumerate()
            .map(|(logical_idx, &hw_ch)| ChannelInfo::new(logical_idx, format!("D{hw_ch}")))
            .collect();
        let store = CaptureStore::new(sample_rate, channels)?;
        let decoder = CrossDataStreamDecoder::new(enabled_channels.len(), target_bytes);
        Ok(Self { store, decoder })
    }

    pub fn received_bytes(&self) -> u64 {
        self.decoder.received_bytes()
    }

    pub fn is_complete(&self) -> bool {
        self.decoder.is_complete()
    }

    pub fn set_trigger_sample(&mut self, sample: Option<u64>) {
        self.store.set_trigger_sample(sample);
    }

    /// Feed the next raw Bulk IN payload slice. Excess bytes past `target_bytes` are ignored.
    pub fn push_bytes(&mut self, data: &[u8]) -> Result<()> {
        self.decoder.push_bytes_into(&mut self.store, data)
    }

    /// Finalize the capture, build summary pyramids, and return the populated `CaptureStore`.
    pub fn finish(mut self) -> CaptureStore {
        self.store.build_pyramids();
        self.store
    }
}
