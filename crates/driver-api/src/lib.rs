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

    /// The device was found but could not be opened or claimed, with the cause already
    /// classified. `message` says what failed; `fix` is the one action that resolves it.
    #[error("{message} {fix}")]
    DeviceAccess {
        status: AccessStatus,
        message: String,
        fix: String,
    },

    #[error("core error: {0}")]
    Core(#[from] bus_badger_core::CoreError),
}

/// Why a detected device can or cannot be used, as classified by a driver's
/// [`LogicDriver::probe_access`] hook or carried by [`DriverError::DeviceAccess`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccessStatus {
    /// The device opened and its interface was claimed.
    Ok,
    /// The OS refused access for this user (e.g. missing udev rule on Linux).
    PermissionDenied,
    /// Another process, handle or kernel driver has the device or its interface claimed.
    Busy,
    /// The OS has a driver bound that this backend cannot talk through
    /// (Windows: anything other than WinUSB).
    WrongOsDriver,
    /// The firmware or FPGA bitstream this device needs is not available on this host.
    FirmwareMissing,
    /// Anything else; `detail` carries the underlying error.
    Other,
}

impl AccessStatus {
    /// The serialized snake_case name (`"permission_denied"`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::PermissionDenied => "permission_denied",
            Self::Busy => "busy",
            Self::WrongOsDriver => "wrong_os_driver",
            Self::FirmwareMissing => "firmware_missing",
            Self::Other => "other",
        }
    }

    /// Short human-readable label for text output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::PermissionDenied => "permission denied",
            Self::Busy => "busy (in use by another program)",
            Self::WrongOsDriver => "wrong OS driver bound",
            Self::FirmwareMissing => "firmware/bitstream missing",
            Self::Other => "error",
        }
    }
}

/// Result of a non-destructive access probe of one detected device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceDiagnostic {
    pub device_id: String,
    pub driver_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_vid_pid: Option<String>,
    pub status: AccessStatus,
    /// What was observed (for `Ok`, what was checked).
    pub detail: String,
    /// The single specific action that resolves a non-`Ok` status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl DeviceDiagnostic {
    /// A passing diagnostic for `device`.
    pub fn ok(device: &DeviceInfo, detail: impl Into<String>) -> Self {
        Self {
            device_id: device.id.clone(),
            driver_id: device.driver_id.clone(),
            model: device.model.clone(),
            usb_vid_pid: device.usb_vid_pid.clone(),
            status: AccessStatus::Ok,
            detail: detail.into(),
            fix: None,
        }
    }

    /// A failing diagnostic for `device`.
    pub fn failed(
        device: &DeviceInfo,
        status: AccessStatus,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            device_id: device.id.clone(),
            driver_id: device.driver_id.clone(),
            model: device.model.clone(),
            usb_vid_pid: device.usb_vid_pid.clone(),
            status,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
}

/// A host-side prerequisite a driver needs regardless of which devices are attached
/// (for example a bundled FPGA bitstream being present).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiagnosticCheck {
    /// Stable identifier, unique within the driver (e.g. `"bitstream:DSLogicPlus.bin"`).
    pub id: String,
    pub ok: bool,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// One USB vendor/product pair a driver claims (used to generate OS access rules).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct UsbId {
    pub vid: u16,
    pub pid: u16,
    pub label: String,
}

/// Everything one driver could find out about its own health.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DriverDiagnostics {
    pub driver_id: String,
    pub driver_name: String,
    /// Set when the driver could not enumerate devices at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_error: Option<String>,
    pub checks: Vec<DiagnosticCheck>,
    pub devices: Vec<DeviceDiagnostic>,
}

impl DriverDiagnostics {
    /// `true` when the scan worked, every host-side check passed and every detected
    /// device is accessible.
    pub fn is_ok(&self) -> bool {
        self.scan_error.is_none()
            && self.checks.iter().all(|c| c.ok)
            && self.devices.iter().all(|d| d.status == AccessStatus::Ok)
    }
}

/// A driver whose device enumeration failed during [`DriverRegistry::scan_all_detailed`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanFailure {
    pub driver_id: String,
    pub error: String,
}

/// Devices found by a registry-wide scan together with the scans that failed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ScanReport {
    pub devices: Vec<DeviceInfo>,
    pub errors: Vec<ScanFailure>,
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
    /// The device itself stored fewer samples than requested, e.g. its on-board memory
    /// filled up because the signals did not compress enough.
    pub const SHORT_CAPTURE: &str = "short_capture";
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
            SHORT_CAPTURE => "the device stored fewer samples than requested",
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

    /// Check, without disturbing the device, whether `device` (as returned by `scan`)
    /// could be opened right now, and classify the failure if not.
    ///
    /// Implementations must not upload firmware, start a capture, or leave the device
    /// open: open, claim the interface, release. The default reports `Ok` for drivers
    /// that have nothing to check (synthetic devices).
    async fn probe_access(&self, device: &DeviceInfo) -> DeviceDiagnostic {
        DeviceDiagnostic::ok(device, "no hardware access needed")
    }

    /// Host-side prerequisites that must hold whether or not a device is attached.
    fn host_checks(&self) -> Vec<DiagnosticCheck> {
        Vec::new()
    }

    /// Every USB vendor/product pair this driver can open. Empty for non-USB drivers.
    fn usb_ids(&self) -> Vec<UsbId> {
        Vec::new()
    }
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
    ///
    /// A driver whose scan fails contributes no devices and its error is dropped; use
    /// [`scan_all_detailed`](Self::scan_all_detailed) when the caller can report it.
    pub async fn scan_all(&self) -> Vec<DeviceInfo> {
        self.scan_all_detailed().await.devices
    }

    /// Scan all registered drivers, returning the devices found *and* the error from
    /// every driver whose enumeration failed (a failing driver never hides the others).
    pub async fn scan_all_detailed(&self) -> ScanReport {
        let mut report = ScanReport::default();
        for driver in &self.drivers {
            match driver.scan().await {
                Ok(mut found) => report.devices.append(&mut found),
                Err(err) => report.errors.push(ScanFailure {
                    driver_id: driver.id().to_string(),
                    error: err.to_string(),
                }),
            }
        }
        report
    }

    /// Ask every registered driver to check its host prerequisites and probe each device
    /// it detects (see [`LogicDriver::probe_access`]). Never opens a capture.
    pub async fn diagnose_all(&self) -> Vec<DriverDiagnostics> {
        let mut out = Vec::with_capacity(self.drivers.len());
        for driver in &self.drivers {
            let mut diag = DriverDiagnostics {
                driver_id: driver.id().to_string(),
                driver_name: driver.name().to_string(),
                scan_error: None,
                checks: driver.host_checks(),
                devices: Vec::new(),
            };
            match driver.scan().await {
                Ok(found) => {
                    for device in &found {
                        diag.devices.push(driver.probe_access(device).await);
                    }
                }
                Err(err) => diag.scan_error = Some(err.to_string()),
            }
            out.push(diag);
        }
        out
    }

    /// Every USB id claimed by any registered driver, sorted and de-duplicated by
    /// vendor/product (the first driver's label wins).
    pub fn usb_ids(&self) -> Vec<UsbId> {
        let mut ids: Vec<UsbId> = Vec::new();
        for driver in &self.drivers {
            for id in driver.usb_ids() {
                if !ids.iter().any(|e| e.vid == id.vid && e.pid == id.pid) {
                    ids.push(id);
                }
            }
        }
        ids.sort_by_key(|id| (id.vid, id.pid));
        ids
    }

    /// Open a device by full `device_id` (e.g. `"demo:default"`) OR shorthand driver id (e.g. `"demo"`).
    ///
    /// If no device matches and the driver the selector names could not enumerate at all,
    /// that scan error is returned instead of a misleading `DeviceNotFound`.
    pub async fn open_device(&self, selector: &str) -> Result<Box<dyn LogicDevice>> {
        let selector_driver = selector.split(':').next().unwrap_or(selector);
        let mut scan_failure: Option<DriverError> = None;
        // Exact match against scanned devices first.
        for driver in &self.drivers {
            match driver.scan().await {
                Ok(devices) => {
                    if let Some(dev) = devices
                        .iter()
                        .find(|d| d.id == selector || d.driver_id == selector)
                    {
                        return driver.open(&dev.id).await;
                    }
                }
                Err(err) => {
                    if driver.id() == selector_driver && scan_failure.is_none() {
                        scan_failure = Some(err);
                    }
                }
            }
        }
        Err(scan_failure.unwrap_or_else(|| DriverError::DeviceNotFound(selector.to_string())))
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

    #[tokio::test]
    async fn scan_errors_are_reported_instead_of_swallowed() {
        let mut reg = DriverRegistry::new();
        reg.register(StubDriver {
            id: "broken",
            devices: vec![],
            fail_scan: true,
        });
        reg.register(StubDriver {
            id: "alpha",
            devices: vec![stub_info("alpha", "alpha:unit1")],
            fail_scan: false,
        });

        // The detailed scan keeps the healthy driver's devices and names the failing one.
        let report = reg.scan_all_detailed().await;
        assert_eq!(report.devices.len(), 1);
        assert_eq!(
            report.errors,
            vec![ScanFailure {
                driver_id: "broken".into(),
                error: "hardware I/O error: USB bus error".into(),
            }]
        );
        // `scan_all` keeps its lenient contract.
        assert_eq!(reg.scan_all().await.len(), 1);

        // Asking for a device of the driver that could not scan reports *why*, not
        // "device not found".
        for selector in ["broken", "broken:unit9"] {
            match reg.open_device(selector).await {
                Err(DriverError::Hardware(msg)) => assert_eq!(msg, "USB bus error"),
                Err(other) => panic!("expected the scan error for {selector}, got {other}"),
                Ok(_) => panic!("{selector} must not open"),
            }
        }
        // A different driver's scan failure does not mask a plain miss.
        assert!(matches!(
            reg.open_device("alpha:missing").await,
            Err(DriverError::DeviceNotFound(_))
        ));
    }

    struct ProbingDriver;

    #[async_trait]
    impl LogicDriver for ProbingDriver {
        fn id(&self) -> &'static str {
            "probe"
        }
        fn name(&self) -> &'static str {
            "Probing"
        }
        fn description(&self) -> &'static str {
            "stub driver with diagnostics"
        }
        async fn scan(&self) -> Result<Vec<DeviceInfo>> {
            Ok(vec![stub_info("probe", "probe:a"), stub_info("probe", "probe:b")])
        }
        async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>> {
            Err(DriverError::DeviceNotFound(device_id.to_string()))
        }
        async fn probe_access(&self, device: &DeviceInfo) -> DeviceDiagnostic {
            if device.id == "probe:b" {
                DeviceDiagnostic::failed(device, AccessStatus::Busy, "claimed elsewhere", "close it")
            } else {
                DeviceDiagnostic::ok(device, "claimed")
            }
        }
        fn host_checks(&self) -> Vec<DiagnosticCheck> {
            vec![DiagnosticCheck {
                id: "blob".into(),
                ok: true,
                detail: "present".into(),
                fix: None,
            }]
        }
        fn usb_ids(&self) -> Vec<UsbId> {
            vec![
                UsbId { vid: 0x2222, pid: 0x0002, label: "B".into() },
                UsbId { vid: 0x1111, pid: 0x0001, label: "A".into() },
            ]
        }
    }

    #[tokio::test]
    async fn diagnose_all_runs_each_drivers_own_hooks() {
        let mut reg = DriverRegistry::new();
        reg.register(ProbingDriver);
        reg.register(StubDriver {
            id: "broken",
            devices: vec![],
            fail_scan: true,
        });
        reg.register(StubDriver {
            id: "plain",
            devices: vec![stub_info("plain", "plain:x")],
            fail_scan: false,
        });

        let diags = reg.diagnose_all().await;
        assert_eq!(diags.len(), 3);

        // Driver with its own probe: per-device classification, and not ok overall.
        assert_eq!(diags[0].driver_id, "probe");
        assert_eq!(diags[0].devices[0].status, AccessStatus::Ok);
        assert_eq!(diags[0].devices[1].status, AccessStatus::Busy);
        assert_eq!(diags[0].devices[1].fix.as_deref(), Some("close it"));
        assert_eq!(diags[0].checks.len(), 1);
        assert!(!diags[0].is_ok());

        // Driver that cannot scan: the error is carried, not dropped.
        assert_eq!(
            diags[1].scan_error.as_deref(),
            Some("hardware I/O error: USB bus error")
        );
        assert!(!diags[1].is_ok());

        // Driver without hooks: default probe passes.
        assert_eq!(diags[2].devices.len(), 1);
        assert_eq!(diags[2].devices[0].status, AccessStatus::Ok);
        assert!(diags[2].is_ok());

        // Registry-wide USB id table is sorted by vendor/product.
        let ids = reg.usb_ids();
        assert_eq!(
            ids.iter().map(|i| (i.vid, i.pid)).collect::<Vec<_>>(),
            vec![(0x1111, 0x0001), (0x2222, 0x0002)]
        );

        // Status names are the stable JSON spelling.
        assert_eq!(
            serde_json::to_value(AccessStatus::WrongOsDriver).unwrap(),
            serde_json::json!("wrong_os_driver")
        );
        for st in [
            AccessStatus::Ok,
            AccessStatus::PermissionDenied,
            AccessStatus::Busy,
            AccessStatus::WrongOsDriver,
            AccessStatus::FirmwareMissing,
            AccessStatus::Other,
        ] {
            assert_eq!(serde_json::to_value(st).unwrap(), serde_json::json!(st.as_str()));
        }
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

