//! Hardware capability profiles for Cypress FX2LP / sigrok `fx2lafw` logic analyzers.
//!
//! Covers the widely available 8-channel 24 MHz FX2LP analyzers (Saleae Logic 8ch,
//! generic CY7C68013A clones, USBee AX/SX, sigrok `fx2lafw`) as well as 16-channel
//! wide-bus FX2LP boards (12 MHz x 16ch / 24 MHz x 8ch).

use bus_badger_driver_api::{
    CaptureMode, ChannelModePreset, DeviceCapabilities, TriggerCapabilities,
};

/// USB VID/PID and capability profile for an `fx2lafw`-compatible logic analyzer.
#[derive(Debug, Clone, Copy)]
pub struct Fx2LafwProfile {
    pub vid: u16,
    pub pid: u16,
    pub vendor: &'static str,
    pub model: &'static str,
    pub max_channels: usize,
    /// If true, this VID/PID typically enumerates with unprogrammed FX2LP RAM
    /// and expects an `fx2lafw` Intel HEX firmware upload before sampling.
    pub expects_firmware_upload: bool,
}

/// Supported 8-channel sample rates in Hz (exact divisors of 48 MHz or 30 MHz IFCLK).
pub const FX2_8CH_RATES: &[u64] = &[
    20_000,
    25_000,
    50_000,
    100_000,
    200_000,
    250_000,
    500_000,
    1_000_000,
    2_000_000,
    3_000_000,
    4_000_000,
    6_000_000,
    8_000_000,
    12_000_000,
    16_000_000,
    24_000_000,
];

/// Supported 16-channel wide-mode sample rates in Hz (USB 2.0 HS bandwidth ceiling ~24 MB/s).
pub const FX2_16CH_RATES: &[u64] = &[
    20_000,
    25_000,
    50_000,
    100_000,
    200_000,
    250_000,
    500_000,
    1_000_000,
    2_000_000,
    3_000_000,
    4_000_000,
    6_000_000,
    8_000_000,
    12_000_000,
];

/// Known FX2LP / `fx2lafw` logic analyzer USB VID/PID table.
pub const FX2LAFW_PROFILES: &[Fx2LafwProfile] = &[
    Fx2LafwProfile {
        vid: 0x0925,
        pid: 0x3881,
        vendor: "Saleae / Generic FX2LP",
        model: "Logic 8ch (fx2lafw)",
        max_channels: 8,
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x1D50,
        pid: 0x608C,
        vendor: "sigrok",
        model: "fx2lafw 8ch",
        max_channels: 8,
        expects_firmware_upload: false,
    },
    Fx2LafwProfile {
        vid: 0x08A9,
        pid: 0x0014,
        vendor: "CWAV",
        model: "USBee AX (fx2lafw)",
        max_channels: 8,
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x08A9,
        pid: 0x0009,
        vendor: "CWAV",
        model: "USBee SX (fx2lafw)",
        max_channels: 8,
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x0925,
        pid: 0x3882,
        vendor: "Saleae / Generic FX2LP",
        model: "Logic 16ch (fx2lafw)",
        max_channels: 16,
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x04B4,
        pid: 0x8613,
        vendor: "Cypress",
        model: "FX2LP CY7C68013A (fx2lafw)",
        max_channels: 16,
        expects_firmware_upload: true,
    },
];

pub fn lookup_profile(vid: u16, pid: u16) -> Option<&'static Fx2LafwProfile> {
    FX2LAFW_PROFILES
        .iter()
        .find(|p| p.vid == vid && p.pid == pid)
}

impl Fx2LafwProfile {
    /// Build a self-describing `DeviceCapabilities` sheet for GUI/CLI/MCP.
    pub fn capabilities(&self) -> DeviceCapabilities {
        let mut presets = vec![ChannelModePreset {
            id: "stream_24m_8ch".into(),
            label: "Stream 24 MHz × 8 ch".into(),
            mode: CaptureMode::Stream,
            max_channels: 8,
            max_sample_rate: 24_000_000,
            supported_rates: FX2_8CH_RATES.to_vec(),
            hardware_memory_bits: None,
        }];

        if self.max_channels >= 16 {
            presets.push(ChannelModePreset {
                id: "stream_12m_16ch".into(),
                label: "Stream 12 MHz × 16 ch (Wide)".into(),
                mode: CaptureMode::Stream,
                max_channels: 16,
                max_sample_rate: 12_000_000,
                supported_rates: FX2_16CH_RATES.to_vec(),
                hardware_memory_bits: None,
            });
        }

        DeviceCapabilities {
            max_channels: self.max_channels,
            presets,
            voltage_threshold: None,
            supports_rle: false,
            supports_external_clock: false,
            supports_glitch_filter: false,
            triggers: TriggerCapabilities {
                hardware_triggers: false,
                max_stages: 0,
                supports_pre_trigger_ratio: false,
            },
        }
    }
}
