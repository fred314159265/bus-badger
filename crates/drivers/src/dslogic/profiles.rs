use crate::dslogic::protocol::MAX_DSLOGIC_STREAM_SAMPLES;
use bus_badger_driver_api::{
    CaptureMode, ChannelModePreset, DeviceCapabilities, DriverError, Result, TriggerCapabilities,
    VoltageThresholdSpec,
};
use std::path::PathBuf;

/// DreamSourceLab USB Vendor ID.
pub const DS_VENDOR_ID: u16 = 0x2A0E;

/// Supported DSLogic sample rates up to 100 MHz (U2Basic family).
pub const SAMPLERATES_100M: &[u64] = &[
    10,
    20,
    50,
    100,
    200,
    500,
    1_000,
    2_000,
    5_000,
    10_000,
    20_000,
    40_000,
    50_000,
    100_000,
    200_000,
    400_000,
    500_000,
    1_000_000,
    2_000_000,
    4_000_000,
    5_000_000,
    10_000_000,
    20_000_000,
    25_000_000,
    50_000_000,
    100_000_000,
];

/// Supported DSLogic sample rates up to 400 MHz (Plus family).
pub const SAMPLERATES_400M: &[u64] = &[
    10,
    20,
    50,
    100,
    200,
    500,
    1_000,
    2_000,
    5_000,
    10_000,
    20_000,
    40_000,
    50_000,
    100_000,
    200_000,
    400_000,
    500_000,
    1_000_000,
    2_000_000,
    4_000_000,
    5_000_000,
    10_000_000,
    20_000_000,
    25_000_000,
    50_000_000,
    100_000_000,
    200_000_000,
    400_000_000,
];

/// Hardware channel-mode preset matching DSLogic FPGA modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DsLogicChannelMode {
    pub id: &'static str,
    pub label: &'static str,
    pub stream: bool,
    /// Total probe count available in this mode (e.g., 16, 8, 4).
    pub total_channels: usize,
    /// Maximum number of simultaneously enabled channels in this mode.
    pub max_enabled_channels: usize,
    pub min_samplerate: u64,
    pub max_samplerate: u64,
    pub hw_min_samplerate: u64,
    pub hw_max_samplerate: u64,
    pub pre_div: u32,
}

pub const MODE_STREAM_20X16: DsLogicChannelMode = DsLogicChannelMode {
    id: "stream_20m_16ch",
    label: "Stream 16ch (Max 20 MHz)",
    stream: true,
    total_channels: 16,
    max_enabled_channels: 16,
    min_samplerate: 50_000,
    max_samplerate: 20_000_000,
    hw_min_samplerate: 10_000,
    hw_max_samplerate: 100_000_000,
    pre_div: 1,
};

pub const MODE_STREAM_25X12: DsLogicChannelMode = DsLogicChannelMode {
    id: "stream_25m_12ch",
    label: "Stream 12ch (Max 25 MHz)",
    stream: true,
    total_channels: 16,
    max_enabled_channels: 12,
    min_samplerate: 50_000,
    max_samplerate: 25_000_000,
    hw_min_samplerate: 10_000,
    hw_max_samplerate: 100_000_000,
    pre_div: 1,
};

pub const MODE_STREAM_50X6: DsLogicChannelMode = DsLogicChannelMode {
    id: "stream_50m_6ch",
    label: "Stream 6ch (Max 50 MHz)",
    stream: true,
    total_channels: 16,
    max_enabled_channels: 6,
    min_samplerate: 50_000,
    max_samplerate: 50_000_000,
    hw_min_samplerate: 10_000,
    hw_max_samplerate: 100_000_000,
    pre_div: 1,
};

pub const MODE_STREAM_100X3: DsLogicChannelMode = DsLogicChannelMode {
    id: "stream_100m_3ch",
    label: "Stream 3ch (Max 100 MHz)",
    stream: true,
    total_channels: 16,
    max_enabled_channels: 3,
    min_samplerate: 50_000,
    max_samplerate: 100_000_000,
    hw_min_samplerate: 10_000,
    hw_max_samplerate: 100_000_000,
    pre_div: 1,
};

pub const MODE_BUFFER_100X16: DsLogicChannelMode = DsLogicChannelMode {
    id: "buffer_100m_16ch",
    label: "Buffer 16ch (Max 100 MHz)",
    stream: false,
    total_channels: 16,
    max_enabled_channels: 16,
    min_samplerate: 50_000,
    max_samplerate: 100_000_000,
    hw_min_samplerate: 10_000,
    hw_max_samplerate: 100_000_000,
    pre_div: 1,
};

pub const MODE_BUFFER_200X8: DsLogicChannelMode = DsLogicChannelMode {
    id: "buffer_200m_8ch",
    label: "Buffer 8ch (Max 200 MHz)",
    stream: false,
    total_channels: 8,
    max_enabled_channels: 8,
    min_samplerate: 50_000,
    max_samplerate: 200_000_000,
    hw_min_samplerate: 10_000,
    hw_max_samplerate: 100_000_000,
    pre_div: 1,
};

pub const MODE_BUFFER_400X4: DsLogicChannelMode = DsLogicChannelMode {
    id: "buffer_400m_4ch",
    label: "Buffer 4ch (Max 400 MHz)",
    stream: false,
    total_channels: 4,
    max_enabled_channels: 4,
    min_samplerate: 50_000,
    max_samplerate: 400_000_000,
    hw_min_samplerate: 10_000,
    hw_max_samplerate: 100_000_000,
    pre_div: 1,
};

const MODES_U2BASIC: &[DsLogicChannelMode] = &[
    MODE_STREAM_20X16,
    MODE_STREAM_25X12,
    MODE_STREAM_50X6,
    MODE_STREAM_100X3,
    MODE_BUFFER_100X16,
];

const MODES_PLUS: &[DsLogicChannelMode] = &[
    MODE_STREAM_20X16,
    MODE_STREAM_25X12,
    MODE_STREAM_50X6,
    MODE_STREAM_100X3,
    MODE_BUFFER_100X16,
    MODE_BUFFER_200X8,
    MODE_BUFFER_400X4,
];

/// Hardware profile for a supported USB 2.0 DSLogic logic analyzer revision.
#[derive(Debug, Clone, Copy)]
pub struct DsLogicProfile {
    pub vid: u16,
    pub pid: u16,
    pub vendor: &'static str,
    pub model: &'static str,
    pub revision: &'static str,
    pub fpga_bitstream: &'static str,
    pub total_channels: usize,
    /// On-board SDRAM capacity in bits (64 Mbit for U2Basic, 256 Mbit for Plus).
    pub hw_depth_bits: u64,
    pub samplerates: &'static [u64],
    pub modes: &'static [DsLogicChannelMode],
    pub half_samplerate: u64,
    pub quarter_samplerate: u64,
    /// Pango PGL12 revisions cap VTH at 2.5 V and use `1.0/2.0` divider scaling.
    pub max25_vth: bool,
    /// Pango PGL12 revisions require the post-FPGA-load EEPROM security handshake.
    pub security_check: bool,
}

/// All supported DSLogic U2Basic & DSLogic Plus USB 2.0 hardware revisions.
pub const DSLOGIC_PROFILES: &[DsLogicProfile] = &[
    // DSLogic U2Basic — Rev 1 (Xilinx Spartan-6 XC6SLX9, 64 Mbit SDRAM)
    DsLogicProfile {
        vid: DS_VENDOR_ID,
        pid: 0x0029,
        vendor: "DreamSourceLab",
        model: "DSLogic U2Basic",
        revision: "Rev 1 (Spartan-6)",
        fpga_bitstream: "DSLogicU2Basic.bin",
        total_channels: 16,
        hw_depth_bits: 64 * 1024 * 1024,
        samplerates: SAMPLERATES_100M,
        modes: MODES_U2BASIC,
        half_samplerate: 200_000_000,
        quarter_samplerate: 400_000_000,
        max25_vth: false,
        security_check: false,
    },
    // DSLogic U2Basic — Rev 2 (Pango PGL12G, 64 Mbit SDRAM)
    DsLogicProfile {
        vid: DS_VENDOR_ID,
        pid: 0x0031,
        vendor: "DreamSourceLab",
        model: "DSLogic U2Basic",
        revision: "Rev 2 (PGL12)",
        fpga_bitstream: "DSLogicU2Basic-pgl12.bin",
        total_channels: 16,
        hw_depth_bits: 64 * 1024 * 1024,
        samplerates: SAMPLERATES_100M,
        modes: MODES_U2BASIC,
        half_samplerate: 200_000_000,
        quarter_samplerate: 400_000_000,
        max25_vth: true,
        security_check: true,
    },
    // DSLogic U2Basic — Rev 3 (Pango PGL12G-2, 64 Mbit SDRAM)
    DsLogicProfile {
        vid: DS_VENDOR_ID,
        pid: 0x0035,
        vendor: "DreamSourceLab",
        model: "DSLogic U2Basic",
        revision: "Rev 3 (PGL12-2)",
        fpga_bitstream: "DSLogicU2Basic-pgl12-2.bin",
        total_channels: 16,
        hw_depth_bits: 64 * 1024 * 1024,
        samplerates: SAMPLERATES_100M,
        modes: MODES_U2BASIC,
        half_samplerate: 200_000_000,
        quarter_samplerate: 400_000_000,
        max25_vth: true,
        security_check: true,
    },
    // DSLogic Plus — Rev 1 (Xilinx Spartan-6, 256 Mbit SDRAM)
    DsLogicProfile {
        vid: DS_VENDOR_ID,
        pid: 0x0020,
        vendor: "DreamSourceLab",
        model: "DSLogic Plus",
        revision: "Rev 1 (Spartan-6)",
        fpga_bitstream: "DSLogicPlus.bin",
        total_channels: 16,
        hw_depth_bits: 256 * 1024 * 1024,
        samplerates: SAMPLERATES_400M,
        modes: MODES_PLUS,
        half_samplerate: 200_000_000,
        quarter_samplerate: 400_000_000,
        max25_vth: false,
        security_check: false,
    },
    // DSLogic Plus — Rev 2 (Pango PGL12G, 256 Mbit SDRAM)
    DsLogicProfile {
        vid: DS_VENDOR_ID,
        pid: 0x0030,
        vendor: "DreamSourceLab",
        model: "DSLogic Plus",
        revision: "Rev 2 (PGL12)",
        fpga_bitstream: "DSLogicPlus-pgl12.bin",
        total_channels: 16,
        hw_depth_bits: 256 * 1024 * 1024,
        samplerates: SAMPLERATES_400M,
        modes: MODES_PLUS,
        half_samplerate: 200_000_000,
        quarter_samplerate: 400_000_000,
        max25_vth: true,
        security_check: true,
    },
    // DSLogic Plus — Rev 3 (Pango PGL12G-2, 256 Mbit SDRAM)
    DsLogicProfile {
        vid: DS_VENDOR_ID,
        pid: 0x0034,
        vendor: "DreamSourceLab",
        model: "DSLogic Plus",
        revision: "Rev 3 (PGL12-2)",
        fpga_bitstream: "DSLogicPlus-pgl12-2.bin",
        total_channels: 16,
        hw_depth_bits: 256 * 1024 * 1024,
        samplerates: SAMPLERATES_400M,
        modes: MODES_PLUS,
        half_samplerate: 200_000_000,
        quarter_samplerate: 400_000_000,
        max25_vth: true,
        security_check: true,
    },
];

pub fn lookup_profile(vid: u16, pid: u16) -> Option<&'static DsLogicProfile> {
    DSLOGIC_PROFILES
        .iter()
        .find(|p| p.vid == vid && p.pid == pid)
}

impl DsLogicProfile {
    /// Convert a threshold voltage (volts) into the 8-bit `VTH_ADDR` DAC code.
    ///
    /// Matches DSView `dslogic.c`:
    /// - Standard (Spartan-6): `(v / 3.3) * (1.5 / 2.5) * 255.0` (0.0–5.0 V)
    /// - PGL12 (`max25_vth`): `(v / 3.3) * (1.0 / 2.0) * 255.0` (0.0–2.5 V)
    pub fn vth_to_dac(&self, volts: f32) -> (f32, u8) {
        let max_v = if self.max25_vth { 2.5 } else { 5.0 };
        let clamped = volts.clamp(0.0, max_v);
        let scale = if self.max25_vth {
            1.0_f64 / 2.0_f64
        } else {
            1.5_f64 / 2.5_f64
        };
        let raw = (clamped as f64 / 3.3_f64) * scale * 255.0_f64;
        let code = raw.clamp(0.0, 255.0) as u8;
        (clamped, code)
    }

    /// Build the self-describing `DeviceCapabilities` sheet advertised to CLI, MCP, and UI.
    pub fn capabilities(&self) -> DeviceCapabilities {
        let presets = self
            .modes
            .iter()
            .map(|m| {
                let supported_rates: Vec<u64> = self
                    .samplerates
                    .iter()
                    .copied()
                    .filter(|&r| r >= m.min_samplerate && r <= m.max_samplerate)
                    .collect();
                ChannelModePreset {
                    id: m.id.to_string(),
                    label: m.label.to_string(),
                    mode: if m.stream {
                        CaptureMode::Stream
                    } else {
                        CaptureMode::Buffer
                    },
                    max_channels: m.max_enabled_channels,
                    max_sample_rate: m.max_samplerate,
                    supported_rates,
                    hardware_memory_bits: if m.stream {
                        None
                    } else {
                        Some(self.hw_depth_bits)
                    },
                    supports_continuous: m.stream,
                    max_samples: if m.stream {
                        Some(MAX_DSLOGIC_STREAM_SAMPLES)
                    } else {
                        None
                    },
                }
            })
            .collect();

        DeviceCapabilities {
            max_channels: self.total_channels,
            presets,
            voltage_threshold: Some(VoltageThresholdSpec {
                min_volts: 0.0,
                max_volts: if self.max25_vth { 2.5 } else { 5.0 },
                step_volts: 0.1,
                default_volts: 1.0,
            }),
            supports_rle: true,
            supports_external_clock: true,
            supports_glitch_filter: true,
            triggers: TriggerCapabilities {
                hardware_triggers: true,
                max_stages: 16,
                supports_pre_trigger_ratio: true,
                software_triggers: false,
            },
        }
    }

    /// Resolve the best matching `DsLogicChannelMode` for a capture request.
    pub fn select_mode(
        &self,
        capture_mode: CaptureMode,
        sample_rate: u64,
        requested_channels: &[usize],
    ) -> Result<(DsLogicChannelMode, Vec<usize>)> {
        let want_stream = matches!(capture_mode, CaptureMode::Stream);

        // Validate sample rate is in device's discrete clock table.
        if !self.samplerates.contains(&sample_rate) {
            return Err(DriverError::InvalidConfig(format!(
                "sample rate {} Hz is not supported by {}; supported rates: {:?}",
                sample_rate, self.model, self.samplerates
            )));
        }

        // Candidate modes matching stream/buffer and sample_rate bounds.
        let matching_modes: Vec<DsLogicChannelMode> = self
            .modes
            .iter()
            .copied()
            .filter(|m| {
                m.stream == want_stream
                    && sample_rate >= m.min_samplerate
                    && sample_rate <= m.max_samplerate
            })
            .collect();

        if matching_modes.is_empty() {
            let mode_name = if want_stream { "stream" } else { "buffer" };
            let max_rate = self
                .modes
                .iter()
                .filter(|m| m.stream == want_stream)
                .map(|m| m.max_samplerate)
                .max()
                .unwrap_or(0);
            let min_rate = self
                .modes
                .iter()
                .filter(|m| m.stream == want_stream)
                .map(|m| m.min_samplerate)
                .min()
                .unwrap_or(0);
            return Err(DriverError::InvalidConfig(format!(
                "{} does not support {} Hz in {} mode (valid range: {}..={} Hz)",
                self.model, sample_rate, mode_name, min_rate, max_rate
            )));
        }

        if requested_channels.is_empty() {
            // Pick the widest channel mode that supports the requested sample rate.
            let best = matching_modes
                .into_iter()
                .max_by_key(|m| m.max_enabled_channels)
                .unwrap();
            let channels: Vec<usize> = (0..best.max_enabled_channels).collect();
            return Ok((best, channels));
        }

        // Deduplicate & sort requested channels while checking bounds.
        let mut channels = requested_channels.to_vec();
        channels.sort_unstable();
        channels.dedup();

        // Pick a mode whose `total_channels` covers the highest requested channel index
        // AND whose `max_enabled_channels` >= channels.len().
        let max_ch_idx = *channels.last().unwrap();
        let chosen = matching_modes
            .iter()
            .copied()
            .filter(|m| max_ch_idx < m.total_channels && channels.len() <= m.max_enabled_channels)
            .min_by_key(|m| m.max_enabled_channels);

        match chosen {
            Some(mode) => Ok((mode, channels)),
            None => {
                let best = matching_modes
                    .iter()
                    .max_by_key(|m| m.max_enabled_channels)
                    .unwrap();
                Err(DriverError::InvalidConfig(format!(
                    "requested {} channel(s) {:?} at {} Hz exceeds {} limits (mode '{}' allows up to {} channels in 0..{})",
                    channels.len(),
                    channels,
                    sample_rate,
                    self.model,
                    best.label,
                    best.max_enabled_channels,
                    best.total_channels
                )))
            }
        }
    }
}

/// Load the FPGA `.bin` bitstream for a DSLogic profile.
///
/// Resolution order:
/// 1. `$BUS_BADGER_FIRMWARE_DIR/<filename>` (if set)
/// 2. `./firmware/dslogic/<filename>` or `./crates/drivers/firmware/dslogic/<filename>`
/// 3. Built-in MIT-licensed bitstreams embedded via the `bundled-dslogic-bitstreams` Cargo feature.
pub fn load_bitstream(filename: &str) -> Result<Vec<u8>> {
    // 1. Explicit environment override
    if let Ok(dir) = std::env::var("BUS_BADGER_FIRMWARE_DIR") {
        let candidate = PathBuf::from(&dir).join(filename);
        if candidate.is_file() {
            return std::fs::read(&candidate).map_err(|e| {
                DriverError::Hardware(format!(
                    "failed to read DSLogic bitstream '{}': {e}",
                    candidate.display()
                ))
            });
        }
    }

    // 2. Local working directory fallback paths
    for rel in [
        PathBuf::from("firmware/dslogic").join(filename),
        PathBuf::from("crates/drivers/firmware/dslogic").join(filename),
    ] {
        if rel.is_file() {
            return std::fs::read(&rel).map_err(|e| {
                DriverError::Hardware(format!(
                    "failed to read DSLogic bitstream '{}': {e}",
                    rel.display()
                ))
            });
        }
    }

    // 3. Embedded MIT-licensed bitstreams (DreamSourceLab/DSView res/license.txt)
    #[cfg(feature = "bundled-dslogic-bitstreams")]
    {
        let embedded: Option<&'static [u8]> = match filename {
            "DSLogicU2Basic.bin" => {
                Some(include_bytes!("../../firmware/dslogic/DSLogicU2Basic.bin"))
            }
            "DSLogicU2Basic-pgl12.bin" => Some(include_bytes!(
                "../../firmware/dslogic/DSLogicU2Basic-pgl12.bin"
            )),
            "DSLogicU2Basic-pgl12-2.bin" => Some(include_bytes!(
                "../../firmware/dslogic/DSLogicU2Basic-pgl12-2.bin"
            )),
            "DSLogicPlus.bin" => Some(include_bytes!("../../firmware/dslogic/DSLogicPlus.bin")),
            "DSLogicPlus-pgl12.bin" => {
                Some(include_bytes!("../../firmware/dslogic/DSLogicPlus-pgl12.bin"))
            }
            "DSLogicPlus-pgl12-2.bin" => Some(include_bytes!(
                "../../firmware/dslogic/DSLogicPlus-pgl12-2.bin"
            )),
            _ => None,
        };
        if let Some(bytes) = embedded {
            return Ok(bytes.to_vec());
        }
    }

    Err(DriverError::Hardware(format!(
        "DSLogic FPGA bitstream '{filename}' not found; set BUS_BADGER_FIRMWARE_DIR or enable the `bundled-dslogic-bitstreams` feature"
    )))
}
