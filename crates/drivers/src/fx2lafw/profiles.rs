//! Hardware capability profiles and firmware discovery for Cypress FX2LP / sigrok `fx2lafw`
//! logic analyzers.
//!
//! Covers the widely available 8-channel 24 MHz FX2LP analyzers (Saleae Logic 8ch,
//! generic CY7C68013A clones, USBee AX/SX, sigrok `fx2lafw`) as well as 16-channel
//! wide-bus FX2LP boards (12 MHz x 16ch / 24 MHz x 8ch).

use bus_badger_driver_api::{
    CaptureMode, ChannelModePreset, DeviceCapabilities, TriggerCapabilities,
};
use std::path::PathBuf;

/// USB VID/PID and capability profile for an `fx2lafw`-compatible logic analyzer.
#[derive(Debug, Clone, Copy)]
pub struct Fx2LafwProfile {
    pub vid: u16,
    pub pid: u16,
    pub vendor: &'static str,
    pub model: &'static str,
    pub max_channels: usize,
    /// Standard sigrok `fx2lafw` Intel HEX firmware image name for this VID/PID.
    pub firmware_filename: &'static str,
    /// If true, this VID/PID typically enumerates with unprogrammed FX2LP RAM
    /// and expects an `fx2lafw` Intel HEX firmware upload before sampling.
    pub expects_firmware_upload: bool,
}

/// Supported 8-channel sample rates in Hz (exact divisors of 48 MHz or 30 MHz IFCLK
/// fitting within the 6-state FX2LP GPIF delay limit `0..=1535`).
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
        firmware_filename: "fx2lafw-saleae-logic.fw",
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x1D50,
        pid: 0x608C,
        vendor: "sigrok",
        model: "fx2lafw 8ch",
        max_channels: 8,
        firmware_filename: "fx2lafw-sigrok-fx2-8ch.fw",
        expects_firmware_upload: false,
    },
    Fx2LafwProfile {
        vid: 0x1D50,
        pid: 0x608D,
        vendor: "sigrok",
        model: "fx2lafw 16ch",
        max_channels: 16,
        firmware_filename: "fx2lafw-sigrok-fx2-16ch.fw",
        expects_firmware_upload: false,
    },
    Fx2LafwProfile {
        vid: 0x08A9,
        pid: 0x0014,
        vendor: "CWAV",
        model: "USBee AX (fx2lafw)",
        max_channels: 8,
        firmware_filename: "fx2lafw-cwav-usbeeax.fw",
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x08A9,
        pid: 0x0009,
        vendor: "CWAV",
        model: "USBee SX (fx2lafw)",
        max_channels: 8,
        firmware_filename: "fx2lafw-cwav-usbeesx.fw",
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x08A9,
        pid: 0x0015,
        vendor: "CWAV",
        model: "USBee DX (fx2lafw)",
        max_channels: 16,
        firmware_filename: "fx2lafw-cwav-usbeedx.fw",
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x0925,
        pid: 0x3882,
        vendor: "Saleae / Generic FX2LP",
        model: "Logic 16ch (fx2lafw)",
        max_channels: 16,
        firmware_filename: "fx2lafw-sigrok-fx2-16ch.fw",
        expects_firmware_upload: true,
    },
    Fx2LafwProfile {
        vid: 0x04B4,
        pid: 0x8613,
        vendor: "Cypress",
        model: "FX2LP CY7C68013A (fx2lafw)",
        max_channels: 16,
        firmware_filename: "fx2lafw-cypress-fx2.fw",
        expects_firmware_upload: true,
    },
];

pub fn lookup_profile(vid: u16, pid: u16) -> Option<&'static Fx2LafwProfile> {
    FX2LAFW_PROFILES
        .iter()
        .find(|p| p.vid == vid && p.pid == pid)
}

/// Platform-standard per-user directory where Bus Badger caches downloaded or imported
/// `fx2lafw-*.fw` firmware images.
pub fn default_user_firmware_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .map(|dir| PathBuf::from(dir).join("bus-badger").join("firmware"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("bus-badger")
                .join("firmware")
        })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .map(|dir| dir.join("bus-badger").join("firmware"))
    }
}

/// Resolve an `fx2lafw-*.fw` firmware file across environment overrides,
/// Bus Badger's per-user cache, workspace directories, and standard sigrok/PulseView paths.
pub fn resolve_firmware_path(filename: &str) -> Option<PathBuf> {
    // 1. Direct file or directory override via BUS_BADGER_FX2LAFW_FIRMWARE.
    if let Ok(env_path) = std::env::var("BUS_BADGER_FX2LAFW_FIRMWARE") {
        let p = PathBuf::from(&env_path);
        if p.is_file() {
            return Some(p);
        }
        let in_dir = p.join(filename);
        if in_dir.is_file() {
            return Some(in_dir);
        }
    }

    // 2. Shared BUS_BADGER_FIRMWARE_DIR.
    if let Ok(dir) = std::env::var("BUS_BADGER_FIRMWARE_DIR") {
        for candidate in [
            PathBuf::from(&dir).join(filename),
            PathBuf::from(&dir).join("fx2lafw").join(filename),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 3. Per-user Bus Badger firmware cache, local workspace, and standard sigrok/PulseView paths.
    let mut dirs = Vec::new();
    if let Some(user_dir) = default_user_firmware_dir() {
        dirs.push(user_dir);
    }
    dirs.push(PathBuf::from("firmware/fx2lafw"));
    dirs.push(PathBuf::from("crates/drivers/firmware/fx2lafw"));

    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(&local).join("sigrok-firmware"));
        }
        dirs.push(PathBuf::from(
            r"C:\Program Files\sigrok\PulseView\share\sigrok-firmware",
        ));
        dirs.push(PathBuf::from(
            r"C:\Program Files\sigrok\sigrok-cli\share\sigrok-firmware",
        ));
        dirs.push(PathBuf::from(
            r"C:\Program Files (x86)\sigrok\PulseView\share\sigrok-firmware",
        ));
        dirs.push(PathBuf::from(
            r"C:\Program Files (x86)\sigrok\sigrok-cli\share\sigrok-firmware",
        ));
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let h = PathBuf::from(home);
            dirs.push(h.join(".local/share/bus-badger/firmware"));
            dirs.push(h.join(".local/share/sigrok-firmware"));
            #[cfg(target_os = "macos")]
            {
                dirs.push(
                    h.join("Applications/PulseView.app/Contents/Resources/share/sigrok-firmware"),
                );
                dirs.push(h.join("Applications/PulseView.app/Contents/share/sigrok-firmware"));
            }
        }
        dirs.push(PathBuf::from("/usr/share/sigrok-firmware"));
        dirs.push(PathBuf::from("/usr/local/share/sigrok-firmware"));
        dirs.push(PathBuf::from("/opt/homebrew/share/sigrok-firmware"));
        #[cfg(target_os = "macos")]
        {
            dirs.push(PathBuf::from(
                "/Applications/PulseView.app/Contents/Resources/share/sigrok-firmware",
            ));
            dirs.push(PathBuf::from(
                "/Applications/PulseView.app/Contents/share/sigrok-firmware",
            ));
        }
    }

    for dir in dirs {
        let candidate = dir.join(filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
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
            supports_continuous: true,
            max_samples: None,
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
                supports_continuous: true,
                max_samples: None,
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
                max_stages: 16,
                supports_pre_trigger_ratio: true,
                // The FX2 has no trigger logic; `Fx2SoftTrigger` evaluates stages on the host.
                software_triggers: true,
            },
        }
    }
}
