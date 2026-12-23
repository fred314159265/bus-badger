use async_trait::async_trait;
use bus_badger_core::{CaptureStore, TriggerSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("driver '{0}' not found")]
    DriverNotFound(String),

    #[error("device '{0}' not found")]
    DeviceNotFound(String),

    #[error("invalid capture configuration: {0}")]
    InvalidConfig(String),

    #[error("hardware I/O error: {0}")]
    Hardware(String),

    #[error("firmware '{filename}' required for {model}: {hint}")]
    FirmwareRequired {
        driver_id: String,
        model: String,
        filename: String,
        hint: String,
    },

    #[error("core error: {0}")]
    Core(#[from] bus_badger_core::CoreError),
}

pub type Result<T> = std::result::Result<T, DriverError>;

/// Stable machine-readable codes stored in `CaptureStore::stop_reason()`.
///
/// A capture that returns `Ok(store)` with `stop_reason() == None` ran to completion.
/// Any other value means the returned samples are a *partial* capture; the code says why
/// it ended. Codes are additive: consumers must treat an unknown code as "ended early
/// for a reason this build does not know about" rather than as an error.
pub mod stop_reason {
    /// The temporary disk spool reached its byte cap.
    pub const DISK_LIMIT: &str = "disk_limit";
    /// The host RAM guard stopped the capture.
    pub const MEMORY_LIMIT: &str = "memory_limit";
    /// The user (or a client cancellation request) stopped the capture.
    pub const USER_STOPPED: &str = "user_stopped";
    /// A continuous capture reached the device's own sample-counter limit.
    pub const HARDWARE_LIMIT: &str = "hardware_limit";
    /// A USB transfer failed after samples had already been received.
    pub const USB_ERROR: &str = "usb_error";
    /// The device stopped sending data after samples had already been received.
    pub const USB_TIMEOUT: &str = "usb_timeout";
    /// The device reported that its stream FIFO overflowed (host could not keep up).
    pub const STREAM_OVERFLOW: &str = "stream_overflow";
    /// The device was unplugged after samples had already been received.
    pub const DEVICE_DISCONNECTED: &str = "device_disconnected";

    /// `true` when `code` means the capture was cut short by a transport or device fault
    /// (as opposed to a limit or a deliberate stop), so the data before the stop is valid
    /// but the requested sample count was not reached.
    pub fn is_fault(code: &str) -> bool {
        matches!(
            code,
            USB_ERROR | USB_TIMEOUT | STREAM_OVERFLOW | DEVICE_DISCONNECTED
        )
    }

    /// One-sentence human-readable description of a stop code, or `None` for an unknown code.
    pub fn describe(code: &str) -> Option<&'static str> {
        Some(match code {
            DISK_LIMIT => "the disk spool limit was reached",
            MEMORY_LIMIT => "the host memory limit was reached",
            USER_STOPPED => "the capture was stopped on request",
            HARDWARE_LIMIT => "the device reached its maximum sample count",
            USB_ERROR => "a USB transfer failed part-way through the capture",
            USB_TIMEOUT => "the device stopped sending data part-way through the capture",
            STREAM_OVERFLOW => {
                "the device stream buffer overflowed because the host could not keep up"
            }
            DEVICE_DISCONNECTED => "the device was disconnected part-way through the capture",
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    /// Host-RAM-bounded continuous USB streaming.
    Stream,
    /// On-device SDRAM/BRAM high-speed burst capture.
    Buffer,
}

/// Self-describing mode preset (e.g., DSLogic `Buffer 100M x 16ch`, `Stream 20M x 16ch`, `Stream 100M x 3ch`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelModePreset {
    pub id: String,
    pub label: String,
    pub mode: CaptureMode,
    pub max_channels: usize,
    pub max_sample_rate: u64,
    pub supported_rates: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_memory_bits: Option<u64>,
    #[serde(default)]
    pub supports_continuous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_samples: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoltageThresholdSpec {
    pub min_volts: f32,
    pub max_volts: f32,
    pub step_volts: f32,
    pub default_volts: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TriggerCapabilities {
    /// The device evaluates the trigger itself (e.g. DSLogic FPGA trigger stages).
    pub hardware_triggers: bool,
    pub max_stages: usize,
    pub supports_pre_trigger_ratio: bool,
    /// The driver evaluates the trigger on the host while streaming (e.g. `fx2lafw`).
    /// A `CaptureConfig::trigger` is honoured when either this or `hardware_triggers` is set.
    #[serde(default)]
    pub software_triggers: bool,
}

impl TriggerCapabilities {
    /// `true` when a `CaptureConfig::trigger` will be applied (in hardware or in software)
    /// rather than ignored.
    pub fn supports_triggers(&self) -> bool {
        self.hardware_triggers || self.software_triggers
    }
}

/// Full self-describing capability sheet advertised by every hardware driver.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceCapabilities {
    pub max_channels: usize,
    pub presets: Vec<ChannelModePreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_threshold: Option<VoltageThresholdSpec>,
    pub supports_rle: bool,
    pub supports_external_clock: bool,
    pub supports_glitch_filter: bool,
    pub triggers: TriggerCapabilities,
}

/// Discovered device descriptor returned by `LogicDriver::scan()`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceInfo {
    /// Unique identifier for opening (e.g., `"demo:default"` or `"dslogic:2a0e:0029:bus1-addr4"`).
    pub id: String,
    /// Driver ID (e.g., `"demo"`, `"dslogic"`, `"fx2lafw"`).
    pub driver_id: String,
    pub vendor: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_vid_pid: Option<String>,
    pub capabilities: DeviceCapabilities,
}

/// Capture configuration passed to `LogicDevice::capture()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureConfig {
    pub sample_rate: u64,
    pub sample_count: u64,
    #[serde(default = "default_capture_mode")]
    pub mode: CaptureMode,
    /// Acquire continuously until cancelled or the host memory guard stops the capture.
    #[serde(default)]
    pub continuous: bool,
    /// Optional explicit byte cap for host-RAM-backed streaming captures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_bytes: Option<u64>,
    /// Compress sealed 1 MiB bitplane chunks in the background during streaming (LZ4 + constant collapse).
    #[serde(default = "default_true")]
    pub compress_stream: bool,
    /// Allow offloading oldest sealed chunks to a temporary disk spool when live RAM exceeds the trigger watermark.
    #[serde(default)]
    pub allow_disk_spool: bool,
    /// Optional explicit byte cap for temporary disk spooling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_spool_limit_bytes: Option<u64>,
    /// Optional explicit channel list (defaults to all available channels for the preset).
    ///
    /// # Channel-index semantics
    ///
    /// Entries are **device channel numbers** (the 0-based `D<n>` probe labels), never
    /// positions in the returned store.
    ///
    /// How the returned `CaptureStore` is laid out is driver-specific, and every store
    /// channel is named after the device channel it holds:
    /// - `dslogic` captures only the enabled set and compacts it: store channel `i` holds
    ///   the `i`-th entry of the sorted enabled set, so with `enabled_channels = [0, 3]`
    ///   device channel 3 is store channel 1 (named `"D3"`).
    /// - `fx2lafw` always samples a whole 8- or 16-bit port, so store channel `n` is device
    ///   channel `n`; the list only selects between the 8- and 16-channel modes.
    ///
    /// `TriggerSpec` stage `channel` keys are likewise **device channel numbers**, and must
    /// name a channel that is being captured. Drivers reject a trigger on a channel outside
    /// the captured set with [`DriverError::InvalidConfig`] instead of silently arming a
    /// trigger on a signal that will not appear in the capture.
    #[serde(default)]
    pub enabled_channels: Vec<usize>,
    /// Optional logic threshold voltage in volts (for hardware with adjustable VTH like DSLogic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_threshold: Option<f32>,
    /// Optional hardware RLE compression toggle.
    #[serde(default)]
    pub rle_compression: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<TriggerSpec>,
    /// Driver-specific parameters (e.g. `scenario: "mixed"` for `demo`).
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
}

fn default_capture_mode() -> CaptureMode {
    CaptureMode::Stream
}

fn default_true() -> bool {
    true
}

fn default_compression_ratio() -> f32 {
    1.0
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            sample_rate: 1_000_000,
            sample_count: 200_000,
            mode: CaptureMode::Stream,
            continuous: false,
            memory_limit_bytes: None,
            compress_stream: true,
            allow_disk_spool: false,
            disk_spool_limit_bytes: None,
            enabled_channels: Vec::new(),
            voltage_threshold: None,
            rle_compression: false,
            trigger: None,
            options: BTreeMap::new(),
        }
    }
}

/// Real-time acquisition progress reported by streaming-capable hardware drivers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureProgress {
    pub phase: String,
    pub sample_rate: u64,
    pub samples_captured: u64,
    pub target_samples: u64,
    pub percent: u8,
    #[serde(default)]
    pub continuous: bool,
    #[serde(default)]
    pub memory_bytes: u64,
    #[serde(default)]
    pub memory_limit_bytes: u64,
    #[serde(default)]
    pub disk_bytes: u64,
    #[serde(default = "default_compression_ratio")]
    pub compression_ratio: f32,
}

/// Callback invoked periodically while a capture is in flight.
pub type CaptureProgressCallback = Arc<dyn Fn(CaptureProgress) + Send + Sync>;

/// Open logic analyzer device handle.
#[async_trait]
pub trait LogicDevice: Send + Sync {
    fn info(&self) -> &DeviceInfo;

    /// Perform a finite capture according to `config` and return a populated `CaptureStore`.
    async fn capture(&mut self, config: &CaptureConfig) -> Result<CaptureStore>;

    /// Perform a capture with optional live shared `CaptureStore` streaming, cooperative
    /// cancellation (`cancel`), and progress callbacks. Drivers that do not implement live
    /// streaming inherit this default fallback to `capture(config)`.
    async fn capture_streaming(
        &mut self,
        config: &CaptureConfig,
        _live_store: Option<Arc<RwLock<CaptureStore>>>,
        _cancel: Arc<AtomicBool>,
        _on_progress: Option<CaptureProgressCallback>,
    ) -> Result<CaptureStore> {
        self.capture(config).await
    }

    /// Drain human-readable, non-fatal notes about the most recent `capture` /
    /// `capture_streaming` call on this handle (for example "pre-trigger was capped" or
    /// the detailed USB error behind a [`stop_reason`] fault code). Returns an empty list
    /// when there is nothing to report; the default implementation never reports anything.
    fn take_capture_warnings(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// Pluggable hardware driver factory (one per device family: `demo`, `dslogic`, `fx2lafw`, etc.).
#[async_trait]
pub trait LogicDriver: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;

    /// Enumerate currently connected/available devices managed by this driver.
    async fn scan(&self) -> Result<Vec<DeviceInfo>>;

    /// Open a specific device by its `DeviceInfo::id`.
    async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>>;
}

/// Metadata summary for a registered driver.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverSummary {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// Central registry holding all compiled/loaded hardware drivers.
#[derive(Default)]
pub struct DriverRegistry {
    drivers: Vec<Arc<dyn LogicDriver>>,
}

impl DriverRegistry {
    pub fn new() -> Self {
        Self {
            drivers: Vec::new(),
        }
    }

    pub fn register<D: LogicDriver + 'static>(&mut self, driver: D) {
        self.drivers.push(Arc::new(driver));
    }

    pub fn list_drivers(&self) -> Vec<DriverSummary> {
        self.drivers
            .iter()
            .map(|d| DriverSummary {
                id: d.id().to_string(),
                name: d.name().to_string(),
                description: d.description().to_string(),
            })
            .collect()
    }

    pub fn get_driver(&self, id: &str) -> Option<Arc<dyn LogicDriver>> {
        self.drivers.iter().find(|d| d.id() == id).cloned()
    }

    /// Scan all registered drivers and aggregate every discovered device.
    pub async fn scan_all(&self) -> Vec<DeviceInfo> {
        let mut all = Vec::new();
        for driver in &self.drivers {
            if let Ok(mut found) = driver.scan().await {
                all.append(&mut found);
            }
        }
        all
    }

    /// Open a device by full `device_id` (e.g. `"demo:default"`) OR shorthand driver id (e.g. `"demo"`).
    pub async fn open_device(&self, selector: &str) -> Result<Box<dyn LogicDevice>> {
        // Exact match against scanned devices first.
        for driver in &self.drivers {
            if let Ok(devices) = driver.scan().await {
                if let Some(dev) = devices
                    .iter()
                    .find(|d| d.id == selector || d.driver_id == selector)
                {
                    return driver.open(&dev.id).await;
                }
            }
        }
        Err(DriverError::DeviceNotFound(selector.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubDevice {
        info: DeviceInfo,
    }

    #[async_trait]
    impl LogicDevice for StubDevice {
        fn info(&self) -> &DeviceInfo {
            &self.info
        }

        async fn capture(&mut self, config: &CaptureConfig) -> Result<CaptureStore> {
            let mut store = CaptureStore::with_default_channels(config.sample_rate, 2)?;
            store.fill_range(0, 0, config.sample_count, true)?;
            Ok(store)
        }
    }

    struct StubDriver {
        id: &'static str,
        devices: Vec<DeviceInfo>,
        fail_scan: bool,
    }

    #[async_trait]
    impl LogicDriver for StubDriver {
        fn id(&self) -> &'static str {
            self.id
        }
        fn name(&self) -> &'static str {
            self.id
        }
        fn description(&self) -> &'static str {
            "stub driver"
        }

        async fn scan(&self) -> Result<Vec<DeviceInfo>> {
            if self.fail_scan {
                return Err(DriverError::Hardware("USB bus error".into()));
            }
            Ok(self.devices.clone())
        }

        async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>> {
            let info = self
                .devices
                .iter()
                .find(|d| d.id == device_id)
                .cloned()
                .ok_or_else(|| DriverError::DeviceNotFound(device_id.to_string()))?;
            Ok(Box::new(StubDevice { info }))
        }
    }

    fn stub_info(driver_id: &str, id: &str) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            driver_id: driver_id.into(),
            vendor: "TestVendor".into(),
            model: "TestModel".into(),
            serial: None,
            usb_vid_pid: None,
            capabilities: DeviceCapabilities {
                max_channels: 8,
                presets: vec![],
                voltage_threshold: None,
                supports_rle: false,
                supports_external_clock: false,
                supports_glitch_filter: false,
                triggers: TriggerCapabilities {
                    hardware_triggers: false,
                    max_stages: 0,
                    supports_pre_trigger_ratio: false,
                    software_triggers: false,
                },
            },
        }
    }

    #[tokio::test]
    async fn registry_scans_opens_by_exact_or_shorthand_and_isolates_failing_driver() {
        let mut reg = DriverRegistry::new();
        reg.register(StubDriver {
            id: "broken",
            devices: vec![],
            fail_scan: true,
        });
        reg.register(StubDriver {
            id: "alpha",
            devices: vec![stub_info("alpha", "alpha:unit1"), stub_info("alpha", "alpha:unit2")],
            fail_scan: false,
        });

        assert_eq!(reg.list_drivers().len(), 2);
        assert!(reg.get_driver("alpha").is_some());
        assert!(reg.get_driver("missing").is_none());

        // Broken driver's scan failure must not prevent healthy drivers from enumerating
        let found = reg.scan_all().await;
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, "alpha:unit1");

        // Exact device ID match
        let mut dev2 = reg.open_device("alpha:unit2").await.unwrap();
        assert_eq!(dev2.info().id, "alpha:unit2");
        let cap = dev2
            .capture(&CaptureConfig {
                sample_rate: 1_000_000,
                sample_count: 16,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cap.sample_count(), 16);

        // Shorthand driver ID match opens first device from that driver
        let dev1 = reg.open_device("alpha").await.unwrap();
        assert_eq!(dev1.info().id, "alpha:unit1");

        // Unknown selector returns DeviceNotFound
        assert!(matches!(
            reg.open_device("nope").await,
            Err(DriverError::DeviceNotFound(_))
        ));
    }

    #[test]
    fn capture_config_json_deserializes_with_sensible_defaults() {
        let cfg: CaptureConfig =
            serde_json::from_str(r#"{"sample_rate": 25000000, "sample_count": 1000}"#).unwrap();
        assert_eq!(cfg.sample_rate, 25_000_000);
        assert_eq!(cfg.sample_count, 1_000);
        assert_eq!(cfg.mode, CaptureMode::Stream);
        assert!(cfg.enabled_channels.is_empty());
        assert_eq!(cfg.voltage_threshold, None);
        assert!(!cfg.rle_compression);
        assert!(cfg.trigger.is_none());
    }
}

