//! Pure-Rust cross-platform `nusb 0.2` USB transport & state machine for
//! Cypress FX2LP / sigrok `fx2lafw` logic analyzers.
//!
//! Generic over [`Fx2Transport`] so firmware upload, version verification,
//! acquisition start, pipelined Bulk IN streaming, software triggering, live
//! viewport publishing, cooperative cancellation, and error recovery are
//! exhaustively unit-testable against a behavioral FX2LP simulator without
//! physical hardware connected.

use crate::fx2lafw::profiles::{
    default_user_firmware_dir, lookup_profile, resolve_firmware_path, Fx2LafwProfile,
};
use crate::usb_common::{
    access_fix, claim_usb_interface, os_driver_problem, trigger_wait_limit, usb_access_error,
    UsbTarget,
};
use crate::fx2lafw::protocol::{
    parse_firmware_image, parse_intel_hex, Fx2CapturePlan, Fx2SampleUnpacker, Fx2SoftTrigger,
    HexSegment, CMD_FIRMWARE_UPLOAD, CMD_GET_FW_VERSION, CMD_GET_REVID_VERSION, CMD_START,
    FX2_CPUCS_ADDR, FX2_EP_BULK_IN, FX2_MAX_INTERNAL_RAM, FX2_RAM_CHUNK_MAX, FX2_USB_INTERFACE,
    MIN_FW_MAJOR, MIN_FW_MINOR,
};
use async_trait::async_trait;
use bus_badger_core::{
    CaptureCompactor, CaptureMemoryGuard, CaptureStorageStats, CaptureStore, CompactorConfig,
    CoreError, BITPLANE_CHUNK_WORDS,
};
use bus_badger_driver_api::{
    stop_reason, AccessStatus, CaptureProgress, CaptureProgressCallback, DeviceDiagnostic,
    DeviceInfo, DriverError, Result,
};
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Recipient, TransferError};
use nusb::{Endpoint, Interface, Speed};
use std::future::Future;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
/// Short timeout for `CMD_GET_FW_VERSION` / `CMD_GET_REVID_VERSION` probes so
/// cold-booted FX2LP boards (blank RAM) trigger firmware upload promptly instead
/// of waiting 3 seconds for a control timeout.
const FW_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const REENUM_TIMEOUT: Duration = Duration::from_secs(4);
const REENUM_POLL_INTERVAL: Duration = Duration::from_millis(120);

/// Format a stable `DeviceInfo::id` string for a discovered `fx2lafw` USB device.
pub fn format_device_id(vid: u16, pid: u16, bus_id: &str, address: u8) -> String {
    format!("fx2lafw:{vid:04x}:{pid:04x}:{bus_id}-addr{address}")
}

fn usb_target(profile: &Fx2LafwProfile) -> UsbTarget<'_> {
    UsbTarget {
        label: profile.model,
        vid: profile.vid,
        pid: profile.pid,
    }
}

/// Where a device sits on the USB tree. Unlike its address, this survives the
/// disconnect/reconnect an FX2 performs when new firmware starts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct UsbLocation {
    pub bus_id: String,
    /// Hub port numbers from the root hub down to the device; empty if the OS backend
    /// does not report it.
    pub port_chain: Vec<u8>,
}

/// Identity of the device whose re-enumeration is being awaited.
#[derive(Debug, Clone)]
pub(crate) struct ReenumOrigin {
    pub device_id: String,
    pub vid: u16,
    pub pid: u16,
    pub location: UsbLocation,
}

/// A currently attached, supported FX2 device considered as the re-enumerated origin.
#[derive(Debug, Clone)]
pub(crate) struct ReenumCandidate {
    pub id: String,
    pub vid: u16,
    pub pid: u16,
    pub location: UsbLocation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReenumPick {
    /// Index into the candidate list of the device that is the origin, re-enumerated.
    Found(usize),
    /// The origin has not reappeared yet.
    NotYet,
    /// Several attached analyzers could be the origin and nothing tells them apart.
    Ambiguous(usize),
}

/// Decide which attached device (if any) is `origin` after it re-enumerated.
///
/// The USB port path identifies the physical socket, so when it is known only a device on
/// the same bus and port chain is accepted: a second analyzer with the same VID/PID on
/// another port can never be picked up by mistake. Without a port path the choice falls
/// back to VID/PID, and is refused as ambiguous when more than one device qualifies.
pub(crate) fn pick_reenumerated(
    origin: &ReenumOrigin,
    candidates: &[ReenumCandidate],
) -> ReenumPick {
    if !origin.location.port_chain.is_empty() {
        return candidates
            .iter()
            .position(|c| c.location == origin.location)
            .map_or(ReenumPick::NotYet, ReenumPick::Found);
    }

    let plausible: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            let same_vid_pid = c.vid == origin.vid && c.pid == origin.pid;
            // Firmware built with the sigrok ids re-enumerates as 1D50:608C / 1D50:608D.
            let sigrok_reenum = c.vid == 0x1D50 && (c.pid == 0x608C || c.pid == 0x608D);
            c.id == origin.device_id || same_vid_pid || sigrok_reenum
        })
        .map(|(i, _)| i)
        .collect();
    match plausible.as_slice() {
        [] => ReenumPick::NotYet,
        [only] => ReenumPick::Found(*only),
        many => ReenumPick::Ambiguous(many.len()),
    }
}

fn location_of(dev: &nusb::DeviceInfo) -> UsbLocation {
    UsbLocation {
        bus_id: dev.bus_id().to_string(),
        port_chain: dev.port_chain().to_vec(),
    }
}

/// What a `CMD_GET_FW_VERSION` probe found.
#[derive(Debug)]
pub(crate) enum FwProbeError {
    /// The device answered, with a version older than the minimum this driver supports.
    Incompatible { major: u8, minor: u8 },
    /// The request itself failed (typically: no `fx2lafw` firmware is running yet).
    Transport(DriverError),
}

impl From<FwProbeError> for DriverError {
    fn from(err: FwProbeError) -> Self {
        match err {
            FwProbeError::Incompatible { major, minor } => DriverError::Hardware(format!(
                "incompatible fx2lafw firmware version {major}.{minor} (minimum required is {MIN_FW_MAJOR}.{MIN_FW_MINOR})"
            )),
            FwProbeError::Transport(e) => e,
        }
    }
}

/// How to get the firmware image `profile` needs onto this host.
fn firmware_install_hint(profile: &Fx2LafwProfile) -> String {
    let target_dir = default_user_firmware_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "firmware/fx2lafw/".to_string());
    format!(
        "Run `bus-badger-cli firmware install`, place `{}` in `{}`, \
         or set `BUS_BADGER_FIRMWARE_DIR`.",
        profile.firmware_filename, target_dir
    )
}

/// What the firmware probe of an opened device found, for [`classify_fx2_firmware`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FwProbeOutcome {
    Running { major: u8, minor: u8 },
    Incompatible { major: u8, minor: u8 },
    NoAnswer,
}

/// Turn a firmware probe into a doctor verdict: `(status, detail)`.
pub(crate) fn classify_fx2_firmware(
    profile: &Fx2LafwProfile,
    image_installed: bool,
    probe: FwProbeOutcome,
) -> (AccessStatus, String) {
    let file = profile.firmware_filename;
    match probe {
        FwProbeOutcome::Running { major, minor } => (
            AccessStatus::Ok,
            if image_installed {
                format!("opened and claimed; fx2lafw firmware {major}.{minor} is running")
            } else {
                format!(
                    "opened and claimed; fx2lafw firmware {major}.{minor} is running (note: `{file}` is not installed on this host, so Bus Badger cannot reload it after the analyzer is power-cycled)"
                )
            },
        ),
        FwProbeOutcome::Incompatible { major, minor } => (
            AccessStatus::Other,
            format!(
                "the device opened, but it is running fx2lafw firmware {major}.{minor}, older than the required {MIN_FW_MAJOR}.{MIN_FW_MINOR}"
            ),
        ),
        FwProbeOutcome::NoAnswer if image_installed => (
            AccessStatus::Ok,
            format!(
                "opened and claimed; no fx2lafw firmware is running yet and `{file}` is installed, so it will be uploaded when the device is opened for capture"
            ),
        ),
        FwProbeOutcome::NoAnswer => (
            AccessStatus::FirmwareMissing,
            format!(
                "the device opened, but no fx2lafw firmware is running on it and `{file}` is not installed on this host"
            ),
        ),
    }
}

/// Non-destructively check whether the scanned `fx2lafw` `device` could be used right now:
/// open + claim interface + one read-only firmware-version query + release. Nothing is
/// uploaded and no acquisition is started.
pub async fn probe_fx2lafw_access(device: &DeviceInfo) -> DeviceDiagnostic {
    let os = std::env::consts::OS;
    let listed = match list_fx2_usb_devices().await {
        Ok(v) => v,
        Err(e) => {
            return DeviceDiagnostic::failed(
                device,
                AccessStatus::Other,
                e.to_string(),
                access_fix(
                    AccessStatus::Other,
                    UsbTarget {
                        label: &device.model,
                        vid: 0,
                        pid: 0,
                    },
                    os,
                ),
            )
        }
    };
    let Some((usb_dev, profile, id)) = listed.into_iter().find(|(_, _, id)| *id == device.id)
    else {
        return DeviceDiagnostic::failed(
            device,
            AccessStatus::Other,
            "the device disappeared between the scan and the access check",
            "Replug the analyzer and run doctor again.",
        );
    };
    let target = usb_target(profile);
    if let Some((status, message, fix)) = os_driver_problem(&usb_dev, target) {
        return DeviceDiagnostic::failed(device, status, message, fix);
    }
    let origin = ReenumOrigin {
        device_id: id,
        vid: profile.vid,
        pid: profile.pid,
        location: location_of(&usb_dev),
    };
    let transport = match claim_nusb_fx2(&usb_dev, profile, origin).await {
        Ok(t) => t,
        Err(DriverError::DeviceAccess {
            status,
            message,
            fix,
        }) => return DeviceDiagnostic::failed(device, status, message, fix),
        Err(other) => {
            return DeviceDiagnostic::failed(
                device,
                AccessStatus::Other,
                other.to_string(),
                access_fix(AccessStatus::Other, target, os),
            )
        }
    };
    let mut controller = Fx2UsbHandle::new(profile, transport);
    let probe = match controller.probe_firmware().await {
        Ok((major, minor)) => FwProbeOutcome::Running { major, minor },
        Err(FwProbeError::Incompatible { major, minor }) => {
            FwProbeOutcome::Incompatible { major, minor }
        }
        Err(FwProbeError::Transport(_)) => FwProbeOutcome::NoAnswer,
    };
    drop(controller);
    let image_installed = resolve_firmware_path(profile.firmware_filename).is_some();
    let (status, detail) = classify_fx2_firmware(profile, image_installed, probe);
    match status {
        AccessStatus::Ok => DeviceDiagnostic::ok(device, detail),
        AccessStatus::FirmwareMissing => {
            DeviceDiagnostic::failed(device, status, detail, firmware_install_hint(profile))
        }
        _ => DeviceDiagnostic::failed(
            device,
            status,
            detail,
            format!(
                "Unplug and replug the analyzer so current fx2lafw firmware can be loaded. {}",
                firmware_install_hint(profile)
            ),
        ),
    }
}

/// Enumerate all connected `fx2lafw`-compatible USB devices via `nusb`.
pub async fn scan_fx2lafw_devices() -> Result<Vec<DeviceInfo>> {
    let iter = nusb::list_devices()
        .await
        .map_err(|e| DriverError::Hardware(format!("USB device enumeration failed: {e}")))?;

    let mut found = Vec::new();
    for dev in iter {
        let Some(profile) = lookup_profile(dev.vendor_id(), dev.product_id()) else {
            continue;
        };
        if let Some(speed) = dev.speed() {
            if !matches!(speed, Speed::High | Speed::Super | Speed::SuperPlus) {
                warn!(
                    model = profile.model,
                    ?speed,
                    "FX2LP device connected at sub-High-Speed USB; connect directly to a USB 2.0/3.0 port"
                );
            }
        }
        let bus_id = dev.bus_id().to_string();
        let addr = dev.device_address();
        let id = format_device_id(dev.vendor_id(), dev.product_id(), &bus_id, addr);
        let serial = dev.serial_number().map(ToOwned::to_owned);

        found.push(DeviceInfo {
            id,
            driver_id: "fx2lafw".into(),
            vendor: profile.vendor.into(),
            model: profile.model.into(),
            serial,
            usb_vid_pid: Some(format!("{:04x}:{:04x}", profile.vid, profile.pid)),
            capabilities: profile.capabilities(),
        });
    }
    Ok(found)
}

/// Outcome of awaiting the next Bulk IN completion on EP `0x82`.
#[derive(Debug, Clone)]
pub enum Fx2BulkEvent {
    Data(Vec<u8>),
    Timeout,
    /// The transfer failed for a reason other than the device going away.
    Error(String),
    /// The device was unplugged (or reset off the bus) while the transfer was pending.
    Disconnected(String),
}

/// Low-level USB transport abstraction implemented by [`NusbFx2Transport`] (production)
/// and behavioral hardware simulators (unit tests).
#[async_trait]
pub trait Fx2Transport: Send {
    async fn control_out(&self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<()>;
    async fn control_in(&self, request: u8, value: u16, index: u16, length: u16)
        -> Result<Vec<u8>>;
    fn submit_bulk_in(&mut self, len: usize);
    fn pending_bulk_in(&self) -> usize;
    async fn next_bulk_in(&mut self, timeout: Duration) -> Fx2BulkEvent;
    fn cancel_all_bulk_in(&mut self);
    async fn sleep(&self, dur: Duration);
}

/// Production `nusb 0.2` USB transport bound to a claimed FX2LP interface.
///
/// The Bulk IN endpoint (`0x82`) is opened after `verify_firmware()` succeeds because
/// freshly cold-booted FX2LP boards (unprogrammed RAM) only expose EP0 control transfers
/// on interface 0 alt setting 0 until `fx2lafw` firmware is uploaded and re-enumerated.
pub struct NusbFx2Transport {
    interface: Interface,
    ep_in: Option<Endpoint<Bulk, In>>,
    /// Identity and bus position of the device this handle was opened on.
    origin: ReenumOrigin,
}

impl NusbFx2Transport {
    fn open_bulk_in(&mut self) -> Result<()> {
        if self.ep_in.is_none() {
            let ep = self
                .interface
                .endpoint::<Bulk, In>(FX2_EP_BULK_IN)
                .map_err(|e| {
                    DriverError::Hardware(format!(
                        "failed to open FX2 Bulk IN endpoint 0x{FX2_EP_BULK_IN:02X}: {e}"
                    ))
                })?;
            self.ep_in = Some(ep);
        }
        Ok(())
    }
}

#[async_trait]
impl Fx2Transport for NusbFx2Transport {
    async fn control_out(&self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<()> {
        self.interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index,
                    data,
                },
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "FX2 control OUT 0x{request:02X} (val=0x{value:04X}) failed: {e}"
                ))
            })
    }

    async fn control_in(
        &self,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
    ) -> Result<Vec<u8>> {
        let timeout = if request == CMD_GET_FW_VERSION || request == CMD_GET_REVID_VERSION {
            FW_PROBE_TIMEOUT
        } else {
            CONTROL_TIMEOUT
        };
        self.interface
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index,
                    length,
                },
                timeout,
            )
            .await
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "FX2 control IN 0x{request:02X} (val=0x{value:04X}) failed: {e}"
                ))
            })
    }

    fn submit_bulk_in(&mut self, len: usize) {
        if let Some(ep_in) = self.ep_in.as_mut() {
            let mut buf = ep_in.allocate(len);
            buf.set_requested_len(len);
            ep_in.submit(buf);
        }
    }

    fn pending_bulk_in(&self) -> usize {
        self.ep_in.as_ref().map_or(0, Endpoint::pending)
    }

    async fn next_bulk_in(&mut self, timeout: Duration) -> Fx2BulkEvent {
        let Some(ep_in) = self.ep_in.as_mut() else {
            return Fx2BulkEvent::Error("FX2 Bulk IN endpoint is not open".into());
        };
        match tokio::time::timeout(timeout, ep_in.next_complete()).await {
            Ok(completion) => match completion.into_result() {
                Ok(buf) => Fx2BulkEvent::Data(buf.into_vec()),
                Err(TransferError::Disconnected) => {
                    Fx2BulkEvent::Disconnected(TransferError::Disconnected.to_string())
                }
                Err(e) => Fx2BulkEvent::Error(e.to_string()),
            },
            Err(_) => Fx2BulkEvent::Timeout,
        }
    }

    fn cancel_all_bulk_in(&mut self) {
        if let Some(ep_in) = self.ep_in.as_mut() {
            ep_in.cancel_all();
        }
    }

    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

/// Active `fx2lafw` controller generic over [`Fx2Transport`].
pub struct Fx2Controller<T: Fx2Transport> {
    profile: &'static Fx2LafwProfile,
    transport: T,
    fw_version: Option<(u8, u8)>,
    revid_version: Option<u8>,
    /// Non-fatal notes about the most recent capture (see `take_capture_warnings`).
    capture_warnings: Vec<String>,
}

/// Concrete production USB handle backed by `nusb`.
pub type Fx2UsbHandle = Fx2Controller<NusbFx2Transport>;

async fn claim_nusb_fx2(
    usb_dev: &nusb::DeviceInfo,
    profile: &'static Fx2LafwProfile,
    origin: ReenumOrigin,
) -> Result<NusbFx2Transport> {
    let device = usb_dev
        .open()
        .await
        .map_err(|e| usb_access_error(usb_target(profile), "open", &e))?;
    let interface = claim_usb_interface(&device, FX2_USB_INTERFACE)
        .await
        .map_err(|e| usb_access_error(usb_target(profile), "claim", &e))?;
    Ok(NusbFx2Transport {
        interface,
        ep_in: None,
        origin,
    })
}

type ListedFx2Device = (nusb::DeviceInfo, &'static Fx2LafwProfile, String);

/// Every attached USB device that matches an `fx2lafw` profile, with its `DeviceInfo::id`.
async fn list_fx2_usb_devices() -> Result<Vec<ListedFx2Device>> {
    let iter = nusb::list_devices()
        .await
        .map_err(|e| DriverError::Hardware(format!("USB device enumeration failed: {e}")))?;
    Ok(iter
        .filter_map(|dev| {
            let profile = lookup_profile(dev.vendor_id(), dev.product_id())?;
            let id = format_device_id(
                dev.vendor_id(),
                dev.product_id(),
                dev.bus_id(),
                dev.device_address(),
            );
            Some((dev, profile, id))
        })
        .collect())
}

/// Find a device by its exact `DeviceInfo::id`, or the first one for the `"fx2lafw"` shorthand.
async fn find_fx2_usb_device(device_id: &str) -> Result<Option<ListedFx2Device>> {
    Ok(list_fx2_usb_devices()
        .await?
        .into_iter()
        .find(|(_, _, id)| id == device_id || device_id == "fx2lafw"))
}

/// Find `origin` again after it re-enumerated. `Err` carries the reason a present device
/// could not be chosen (ambiguity); `Ok(None)` means it has not reappeared yet.
async fn find_reenumerated(
    origin: &ReenumOrigin,
) -> std::result::Result<Option<ListedFx2Device>, String> {
    let mut listed = list_fx2_usb_devices().await.map_err(|e| e.to_string())?;
    let candidates: Vec<ReenumCandidate> = listed
        .iter()
        .map(|(dev, _, id)| ReenumCandidate {
            id: id.clone(),
            vid: dev.vendor_id(),
            pid: dev.product_id(),
            location: location_of(dev),
        })
        .collect();
    match pick_reenumerated(origin, &candidates) {
        ReenumPick::Found(idx) => Ok(Some(listed.swap_remove(idx))),
        ReenumPick::NotYet => Ok(None),
        ReenumPick::Ambiguous(n) => Err(format!(
            "{n} matching analyzers are attached and this platform does not report USB port paths, so the re-enumerated device cannot be told apart; unplug the others and retry"
        )),
    }
}

impl Fx2UsbHandle {
    /// Locate and open an `fx2lafw` USB device by its `DeviceInfo::id`.
    ///
    /// If the FX2LP board is freshly cold-booted (no `fx2lafw` firmware in RAM yet),
    /// automatically locates the matching `fx2lafw-*.fw` Intel HEX image, uploads it via
    /// Cypress `0xA0` control transfers, waits for USB re-enumeration, and verifies `>= 0.2`.
    pub async fn open(device_id: &str) -> Result<(Self, DeviceInfo)> {
        let Some((usb_dev, profile, id)) = find_fx2_usb_device(device_id).await? else {
            return Err(DriverError::DeviceNotFound(device_id.to_string()));
        };

        if let Some(speed) = usb_dev.speed() {
            if !matches!(speed, Speed::High | Speed::Super | Speed::SuperPlus) {
                return Err(DriverError::Hardware(format!(
                    "{} is connected at {speed:?}; High-Speed USB 2.0 (480 Mbps) or faster is required",
                    profile.model
                )));
            }
        }

        let serial = usb_dev.serial_number().map(ToOwned::to_owned);
        let origin = ReenumOrigin {
            device_id: id.clone(),
            vid: profile.vid,
            pid: profile.pid,
            location: location_of(&usb_dev),
        };
        let transport = claim_nusb_fx2(&usb_dev, profile, origin.clone()).await?;
        let mut controller = Self::new(profile, transport);

        // If `CMD_GET_FW_VERSION` fails, distinguish a genuine incompatible firmware
        // (device already responded with version < 0.2) from an unprogrammed cold boot.
        let mut probe_res = controller.probe_firmware().await;
        if let Err(FwProbeError::Transport(_)) = probe_res {
            // Devices that only enumerate after fx2lafw is already loaded (e.g. 1D50:608C/608D)
            // shouldn't be mistaken for cold-boot on a single transient USB hub latency spike.
            if !profile.expects_firmware_upload {
                tokio::time::sleep(Duration::from_millis(50)).await;
                probe_res = controller.probe_firmware().await;
            }
        }

        match probe_res {
            Ok(_) => {}
            Err(incompatible @ FwProbeError::Incompatible { .. }) => {
                return Err(incompatible.into());
            }
            Err(FwProbeError::Transport(err)) => {
                debug!(
                    model = profile.model,
                    probe_err = %err,
                    "FX2LP firmware version probe failed; checking for local fx2lafw image to upload"
                );
                let Some(fw_path) = resolve_firmware_path(profile.firmware_filename) else {
                    return Err(DriverError::FirmwareRequired {
                        driver_id: "fx2lafw".into(),
                        model: profile.model.into(),
                        filename: profile.firmware_filename.into(),
                        hint: firmware_install_hint(profile),
                    });
                };
                info!(
                    path = %fw_path.display(),
                    model = profile.model,
                    "FX2LP device has no active fx2lafw firmware; uploading firmware image"
                );
                controller.upload_firmware_file(&fw_path).await?;
                // Cold-boot FX2LP firmware disconnects and re-enumerates on USB after CPUCS=0.
                // Drop the stale handle and poll until the re-enumerated device responds.
                drop(controller);
                return Self::reconnect_after_upload(&origin, &fw_path.display().to_string()).await;
            }
        }

        controller.transport.open_bulk_in()?;

        let info = DeviceInfo {
            id,
            driver_id: "fx2lafw".into(),
            vendor: profile.vendor.into(),
            model: profile.model.into(),
            serial,
            usb_vid_pid: Some(format!("{:04x}:{:04x}", profile.vid, profile.pid)),
            capabilities: profile.capabilities(),
        };

        Ok((controller, info))
    }

    /// Identity and bus position of the device this handle is bound to.
    pub(crate) fn reenum_origin(&self) -> ReenumOrigin {
        self.transport.origin.clone()
    }

    /// After a firmware upload made `origin` drop off the bus, wait for it to come back
    /// (same USB port; see [`pick_reenumerated`]), then open, verify and return a fresh
    /// handle. `image` names the uploaded firmware for the error message.
    pub(crate) async fn reconnect_after_upload(
        origin: &ReenumOrigin,
        image: &str,
    ) -> Result<(Self, DeviceInfo)> {
        let deadline = Instant::now() + REENUM_TIMEOUT;
        tokio::time::sleep(Duration::from_millis(350)).await;
        let mut last_err = String::from("device did not re-enumerate after firmware upload");

        while Instant::now() < deadline {
            match find_reenumerated(origin).await {
                Ok(Some((dev2, prof2, id2))) => {
                    let origin2 = ReenumOrigin {
                        device_id: id2.clone(),
                        vid: prof2.vid,
                        pid: prof2.pid,
                        location: location_of(&dev2),
                    };
                    match claim_nusb_fx2(&dev2, prof2, origin2).await {
                        Ok(t2) => {
                            let mut c2 = Self::new(prof2, t2);
                            match c2.verify_firmware().await {
                                Ok(_) => match c2.transport.open_bulk_in() {
                                    Ok(()) => {
                                        let info = DeviceInfo {
                                            id: id2,
                                            driver_id: "fx2lafw".into(),
                                            vendor: prof2.vendor.into(),
                                            model: prof2.model.into(),
                                            serial: dev2.serial_number().map(ToOwned::to_owned),
                                            usb_vid_pid: Some(format!(
                                                "{:04x}:{:04x}",
                                                prof2.vid, prof2.pid
                                            )),
                                            capabilities: prof2.capabilities(),
                                        };
                                        return Ok((c2, info));
                                    }
                                    Err(e) => last_err = e.to_string(),
                                },
                                Err(e) => last_err = e.to_string(),
                            }
                        }
                        Err(e) => last_err = e.to_string(),
                    }
                }
                Ok(None) => {}
                Err(reason) => last_err = reason,
            }
            tokio::time::sleep(REENUM_POLL_INTERVAL).await;
        }

        Err(DriverError::Hardware(format!(
            "uploaded {image} to FX2LP, but re-enumeration verification failed: {last_err}"
        )))
    }
}

/// Upload the firmware image at `path` and replace `controller` with a handle to the
/// re-enumerated device.
///
/// Releasing the 8051 from reset starts the new firmware, which disconnects from the bus
/// and re-enumerates: every transfer on the handle that did the upload fails from then on.
/// The old handle therefore must not be reused; `reconnect` supplies a fresh one, which is
/// verified before it replaces the stale controller.
pub(crate) async fn reload_firmware<T, F, Fut>(
    controller: &mut Fx2Controller<T>,
    path: &Path,
    reconnect: F,
) -> Result<()>
where
    T: Fx2Transport,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Fx2Controller<T>>>,
{
    controller.upload_firmware_file(path).await?;
    let mut fresh = reconnect().await?;
    fresh.verify_firmware().await?;
    *controller = fresh;
    Ok(())
}

impl<T: Fx2Transport> Fx2Controller<T> {
    pub fn new(profile: &'static Fx2LafwProfile, transport: T) -> Self {
        Self {
            profile,
            transport,
            fw_version: None,
            revid_version: None,
            capture_warnings: Vec::new(),
        }
    }

    /// Drain the non-fatal notes recorded by the most recent capture on this handle.
    pub fn take_capture_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.capture_warnings)
    }

    pub fn profile(&self) -> &'static Fx2LafwProfile {
        self.profile
    }

    pub fn firmware_version(&self) -> Option<(u8, u8)> {
        self.fw_version
    }

    pub fn revid_version(&self) -> Option<u8> {
        self.revid_version
    }

    #[cfg(test)]
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Query `CMD_GET_FW_VERSION` (and optional `CMD_GET_REVID_VERSION`) and ensure >= `0.2`.
    pub async fn verify_firmware(&mut self) -> Result<(u8, u8)> {
        self.probe_firmware().await.map_err(DriverError::from)
    }

    /// [`verify_firmware`](Self::verify_firmware) with a structured error, so callers can
    /// tell "answered with an old version" from "did not answer" without parsing messages.
    pub(crate) async fn probe_firmware(&mut self) -> std::result::Result<(u8, u8), FwProbeError> {
        let ver = self
            .transport
            .control_in(CMD_GET_FW_VERSION, 0, 0, 2)
            .await
            .map_err(FwProbeError::Transport)?;
        if ver.len() < 2 {
            return Err(FwProbeError::Transport(DriverError::Hardware(format!(
                "short CMD_GET_FW_VERSION response ({} bytes)",
                ver.len()
            ))));
        }
        let major = ver[0];
        let minor = ver[1];
        if (major, minor) < (MIN_FW_MAJOR, MIN_FW_MINOR) {
            return Err(FwProbeError::Incompatible { major, minor });
        }
        self.fw_version = Some((major, minor));

        if let Ok(rev) = self
            .transport
            .control_in(CMD_GET_REVID_VERSION, 0, 0, 1)
            .await
        {
            if let Some(&r) = rev.first() {
                self.revid_version = Some(r);
            }
        }

        debug!(
            major,
            minor,
            revid = ?self.revid_version,
            "Verified fx2lafw firmware"
        );
        Ok((major, minor))
    }

    /// Upload a raw binary `.fw` or Intel HEX firmware file into FX2LP internal RAM
    /// via Cypress `0xA0` control transfers (reads capped at 64 KiB).
    pub async fn upload_firmware_file(&mut self, path: impl AsRef<Path>) -> Result<usize> {
        const MAX_FW_FILE_BYTES: u64 = 64 * 1024;
        let path = path.as_ref();
        let file = std::fs::File::open(path).map_err(|e| {
            DriverError::Hardware(format!(
                "failed to read fx2lafw firmware '{}': {e}",
                path.display()
            ))
        })?;
        let mut bytes = Vec::new();
        file.take(MAX_FW_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "failed to read fx2lafw firmware '{}': {e}",
                    path.display()
                ))
            })?;
        if bytes.len() as u64 > MAX_FW_FILE_BYTES {
            return Err(DriverError::InvalidConfig(format!(
                "fx2lafw firmware file '{}' exceeds maximum size ({MAX_FW_FILE_BYTES} bytes)",
                path.display()
            )));
        }
        self.upload_firmware_bytes(&bytes).await
    }

    /// Upload raw binary `.fw` or Intel HEX firmware bytes into FX2LP internal RAM.
    pub async fn upload_firmware_bytes(&mut self, bytes: &[u8]) -> Result<usize> {
        let segments = parse_firmware_image(bytes)?;
        self.upload_segments(&segments).await
    }

    /// Upload an Intel HEX firmware file into FX2LP internal RAM via Cypress `0xA0` control transfers.
    pub async fn upload_intel_hex_file(&mut self, path: impl AsRef<Path>) -> Result<usize> {
        self.upload_firmware_file(path).await
    }

    /// Upload an Intel HEX firmware string into FX2LP internal RAM.
    pub async fn upload_intel_hex_str(&mut self, hex_text: &str) -> Result<usize> {
        let segments = parse_intel_hex(hex_text)?;
        self.upload_segments(&segments).await
    }

    /// Stream parsed firmware segments into FX2LP internal RAM:
    /// 1. Validate every segment fits inside FX2LP 16 KiB internal RAM (`0x0000..0x4000`).
    /// 2. Write `0x01` to `CPUCS` (`0xE600`) to hold the 8051 core in reset.
    /// 3. Stream all segments via `CMD_FIRMWARE_UPLOAD` (`0xA0`) in <= 4 KiB chunks.
    /// 4. Write `0x00` to `CPUCS` (`0xE600`) to release reset (also best-effort on failure
    ///    so the board is never left wedged in reset).
    async fn upload_segments(&mut self, segments: &[HexSegment]) -> Result<usize> {
        if segments.is_empty() || segments.iter().all(|s| s.data.is_empty()) {
            return Err(DriverError::InvalidConfig(
                "fx2lafw firmware image contains no data segments".into(),
            ));
        }
        for seg in segments {
            let end = (seg.address as usize)
                .checked_add(seg.data.len())
                .ok_or_else(|| {
                    DriverError::InvalidConfig(format!(
                        "fx2lafw segment address overflow at 0x{:04X}",
                        seg.address
                    ))
                })?;
            if end > FX2_MAX_INTERNAL_RAM {
                return Err(DriverError::InvalidConfig(format!(
                    "fx2lafw segment 0x{:04X}..0x{end:04X} exceeds FX2LP 16 KiB internal RAM",
                    seg.address
                )));
            }
        }

        // Hold 8051 CPU in reset
        self.transport
            .control_out(CMD_FIRMWARE_UPLOAD, FX2_CPUCS_ADDR, 0, &[0x01])
            .await?;

        let mut total_bytes = 0usize;
        let mut upload_err: Option<DriverError> = None;

        'outer: for seg in segments {
            let mut offset = 0usize;
            while offset < seg.data.len() {
                let take = (seg.data.len() - offset).min(FX2_RAM_CHUNK_MAX);
                let addr = seg.address + offset as u16;
                if let Err(err) = self
                    .transport
                    .control_out(
                        CMD_FIRMWARE_UPLOAD,
                        addr,
                        0,
                        &seg.data[offset..offset + take],
                    )
                    .await
                {
                    upload_err = Some(err);
                    break 'outer;
                }
                offset += take;
                total_bytes += take;
            }
        }

        // Release 8051 CPU from reset (best-effort if an earlier write failed).
        let release_res = self
            .transport
            .control_out(CMD_FIRMWARE_UPLOAD, FX2_CPUCS_ADDR, 0, &[0x00])
            .await;

        if let Some(err) = upload_err {
            return Err(err);
        }
        release_res?;

        // Give firmware a brief moment to initialize endpoints
        self.transport.sleep(Duration::from_millis(25)).await;
        Ok(total_bytes)
    }

    /// Execute a full streaming acquisition according to `plan` and return a populated `CaptureStore`.
    pub async fn run_capture(&mut self, plan: &Fx2CapturePlan) -> Result<CaptureStore> {
        self.run_capture_with_control(plan, None, None, None).await
    }

    /// Execute a streaming acquisition with optional real-time `live_store` viewport publishing,
    /// software triggering, cooperative cancellation, and periodic progress callbacks.
    pub async fn run_capture_with_control(
        &mut self,
        plan: &Fx2CapturePlan,
        live_store: Option<Arc<RwLock<CaptureStore>>>,
        cancel: Option<Arc<AtomicBool>>,
        on_progress: Option<CaptureProgressCallback>,
    ) -> Result<CaptureStore> {
        self.capture_warnings.clear();
        self.capture_warnings.extend(plan.warnings.iter().cloned());
        let is_cancelled = || {
            cancel
                .as_ref()
                .map(|c| c.load(Ordering::Relaxed))
                .unwrap_or(false)
        };
        let mut mem_guard = CaptureMemoryGuard::from_system(plan.memory_limit_bytes);
        let mem_limit_bytes = mem_guard.max_store_bytes();
        let target_samples = plan.sample_count.unwrap_or(0);
        let emit_progress = |phase: &str,
                             samples_captured: u64,
                             target: u64,
                             stats: CaptureStorageStats| {
            if let Some(cb) = &on_progress {
                let pct = if plan.continuous {
                    0
                } else {
                    (samples_captured.min(target) * 100)
                        .checked_div(target)
                        .map(|v| v.min(100) as u8)
                        .unwrap_or(0)
                };
                cb(CaptureProgress {
                    phase: phase.to_string(),
                    sample_rate: plan.sample_rate,
                    samples_captured,
                    target_samples: if plan.continuous { 0 } else { target },
                    percent: pct,
                    continuous: plan.continuous,
                    memory_bytes: stats.ram_bytes,
                    memory_limit_bytes: mem_limit_bytes,
                    disk_bytes: stats.disk_bytes,
                    compression_ratio: stats.compression_ratio,
                });
            }
        };

        emit_progress("arming", 0, target_samples, CaptureStorageStats::default());

        if self.fw_version.is_none() {
            self.verify_firmware().await?;
        }

        let mut fresh_store =
            CaptureStore::with_default_channels(plan.sample_rate, plan.num_channels)?;
        let chunk_samples = (BITPLANE_CHUNK_WORDS as u64) * 64;
        fresh_store.try_reserve_samples(plan.sample_count.unwrap_or(chunk_samples).min(chunk_samples))?;

        let shared_store = if let Some(shared) = live_store {
            if let Ok(mut guard) = shared.write() {
                *guard = fresh_store;
            }
            shared
        } else {
            Arc::new(RwLock::new(fresh_store))
        };

        let mut compactor = if plan.compress_stream || plan.allow_disk_spool {
            let cfg = CompactorConfig::for_budget(
                mem_limit_bytes,
                plan.compress_stream,
                plan.allow_disk_spool,
                plan.disk_spool_limit_bytes,
            );
            Some(CaptureCompactor::spawn(Arc::clone(&shared_store), cfg))
        } else {
            None
        };

        let mut unpacker =
            Fx2SampleUnpacker::new(plan.num_channels, plan.wide_16ch, plan.sample_count);
        let mut soft_trigger = plan.trigger.as_ref().map(|spec| {
            Fx2SoftTrigger::new(spec, plan.wide_16ch, plan.sample_count, plan.sample_rate)
        });

        // 1. Arm acquisition FIRST with 3-byte CMD_START payload.
        //    In `sigrok-firmware-fx2lafw`, CMD_START prepares the new IFCLK/sample_delay
        //    and sets `PREPARED` waiting for the host's first Bulk IN token (`bmEP2IBN`).
        //    Give the 8051 main loop 2 ms to finish `gpif_acquisition_prepare()` before
        //    queuing Bulk IN URBs so the very first IN token triggers the new rate cleanly.
        let payload = plan.start_cmd.to_bytes();
        self.transport
            .control_out(CMD_START, 0, 0, &payload)
            .await?;
        self.transport.sleep(Duration::from_millis(2)).await;

        // 2. Now submit the pipelined Bulk IN URB ring on EP 0x82; the first IN token
        //    fires `bmEP2IBN` in firmware and begins sampling at the newly armed rate.
        let initial_urbs = if plan.continuous || soft_trigger.is_some() {
            plan.queue_depth
        } else {
            let total_bytes = plan.total_bytes_needed().unwrap_or(0);
            plan.queue_depth
                .min(total_bytes.div_ceil(plan.transfer_size as u64).max(1) as usize)
        };
        for _ in 0..initial_urbs {
            self.transport.submit_bulk_in(plan.transfer_size);
        }

        let initial_phase = if soft_trigger.as_ref().is_some_and(|t| !t.is_triggered()) {
            "waiting_trigger"
        } else {
            "streaming"
        };
        emit_progress(initial_phase, 0, target_samples, CaptureStorageStats::default());

        let data_timeout = Duration::from_millis(plan.timeout_ms.max(200));
        // `None` waits until the capture is cancelled or the transport fails or stalls.
        let trigger_timeout = trigger_wait_limit(plan.trigger_timeout_ms);
        let start_instant = Instant::now();
        let mut idle_start = Instant::now();
        let mut last_emit = Instant::now();
        let mut last_sealed_chunks = 0usize;
        let mut stopped_early = false;
        let mut stopped_by_memory_limit = false;
        let mut stopped_by_disk_limit = false;
        // Set when the transport fails after samples have already been stored: the partial
        // capture is returned with this stop code instead of being thrown away.
        let mut fault: Option<(&'static str, String)> = None;
        let samples_stored =
            |store: &Arc<RwLock<CaptureStore>>| store.read().map(|g| g.sample_count()).unwrap_or(0);

        let target_label = || {
            plan.sample_count
                .map_or_else(|| "continuous".to_string(), |n| n.to_string())
        };

        while !unpacker.is_complete() {
            if is_cancelled() {
                stopped_early = true;
                break;
            }
            if plan.disk_spool_limit_bytes.is_some()
                && compactor
                    .as_ref()
                    .is_some_and(CaptureCompactor::disk_limit_reached)
            {
                stopped_by_disk_limit = true;
                break;
            }

            if self.transport.pending_bulk_in() == 0 {
                self.transport.submit_bulk_in(plan.transfer_size);
            }

            let slice_timeout = if cancel.is_some() {
                Duration::from_millis(100)
            } else {
                data_timeout
            };

            let buf = match self.transport.next_bulk_in(slice_timeout).await {
                Fx2BulkEvent::Data(b) => {
                    idle_start = Instant::now();
                    b
                }
                Fx2BulkEvent::Timeout => {
                    if is_cancelled() {
                        stopped_early = true;
                        break;
                    }
                    if cancel.is_some() && idle_start.elapsed() < data_timeout {
                        continue;
                    }
                    let stored = samples_stored(&shared_store);
                    if stored == 0 {
                        self.finish_and_drain(plan).await;
                        return Err(DriverError::Hardware(format!(
                            "FX2LAFW Bulk IN timed out after 0/{} samples",
                            target_label()
                        )));
                    }
                    // `fx2lafw` has no overflow status to read back: when its EP2 FIFO
                    // overruns the firmware just stops, which the host sees as this stall.
                    fault = Some((
                        stop_reason::USB_TIMEOUT,
                        format!(
                            "FX2LAFW Bulk IN timed out after {stored}/{} samples (possible USB/FX2 FIFO overrun; lower sample rate if persistent)",
                            target_label()
                        ),
                    ));
                    break;
                }
                Fx2BulkEvent::Error(e) => {
                    let stored = samples_stored(&shared_store);
                    let detail = format!(
                        "FX2LAFW Bulk IN USB error after {stored}/{} samples: {e}",
                        target_label()
                    );
                    if stored == 0 {
                        self.finish_and_drain(plan).await;
                        return Err(DriverError::Hardware(detail));
                    }
                    fault = Some((stop_reason::USB_ERROR, detail));
                    break;
                }
                Fx2BulkEvent::Disconnected(e) => {
                    let stored = samples_stored(&shared_store);
                    let detail = format!(
                        "FX2LAFW device was disconnected after {stored}/{} samples: {e}",
                        target_label()
                    );
                    if stored == 0 {
                        self.finish_and_drain(plan).await;
                        return Err(DriverError::Hardware(detail));
                    }
                    fault = Some((stop_reason::DEVICE_DISCONNECTED, detail));
                    break;
                }
            };

            let waiting_before = soft_trigger.as_ref().is_some_and(|t| !t.is_triggered());
            if !waiting_before {
                let current_ram_bytes = shared_store.read().map(|g| g.ram_bytes()).unwrap_or(0);
                if current_ram_bytes > 0
                    && !mem_guard.can_accept(current_ram_bytes, buf.len() as u64)
                {
                    if compactor
                        .as_ref()
                        .is_some_and(CaptureCompactor::disk_limit_reached)
                    {
                        stopped_by_disk_limit = true;
                    } else {
                        stopped_by_memory_limit = true;
                    }
                    break;
                }
            }

            let push_res = {
                let mut guard = shared_store.write().map_err(|_| {
                    DriverError::Hardware("live capture store lock poisoned".into())
                })?;
                let res = if let Some(ref mut trig) = soft_trigger {
                    trig.process_bytes(&buf, &mut unpacker, &mut guard)
                } else {
                    unpacker.push_bytes(&buf, &mut guard)
                };
                match res {
                    Ok(()) => Ok((
                        guard.sample_count(),
                        guard.sealed_full_chunks(),
                        guard.storage_stats(),
                    )),
                    Err(DriverError::Core(CoreError::OutOfMemory(_)))
                        if guard.sample_count() > 0 =>
                    {
                        stopped_by_memory_limit = true;
                        Ok((
                            guard.sample_count(),
                            guard.sealed_full_chunks(),
                            guard.storage_stats(),
                        ))
                    }
                    Err(e) => Err(e),
                }
            };
            let (samples_now, sealed_now, stats_now) = match push_res {
                Ok(triple) => triple,
                Err(e) => {
                    self.finish_and_drain(plan).await;
                    return Err(e);
                }
            };

            if sealed_now > last_sealed_chunks {
                last_sealed_chunks = sealed_now;
                if let Some(ref c) = compactor {
                    c.notify();
                }
            }

            if stopped_by_memory_limit || stopped_by_disk_limit {
                break;
            }

            let waiting_trig = soft_trigger.as_ref().is_some_and(|t| !t.is_triggered());
            if waiting_trig && trigger_timeout.is_some_and(|t| start_instant.elapsed() >= t) {
                self.finish_and_drain(plan).await;
                return Err(DriverError::Hardware(format!(
                    "FX2LAFW software trigger timed out after {} ms",
                    plan.trigger_timeout_ms
                )));
            }

            if last_emit.elapsed() >= Duration::from_millis(75) {
                emit_progress(
                    if waiting_trig {
                        "waiting_trigger"
                    } else {
                        "streaming"
                    },
                    samples_now,
                    target_samples,
                    stats_now,
                );
                last_emit = Instant::now();
            }

            // Re-queue Bulk IN URBs to keep the ring saturated until complete.
            if !unpacker.is_complete() {
                if waiting_trig || plan.continuous {
                    while self.transport.pending_bulk_in() < plan.queue_depth {
                        self.transport.submit_bulk_in(plan.transfer_size);
                    }
                } else if let Some(total) = plan.sample_count {
                    let remain_samples = total.saturating_sub(unpacker.samples_ingested());
                    let remain_bytes = remain_samples.saturating_mul(plan.bytes_per_sample() as u64);
                    let in_flight_bytes =
                        (self.transport.pending_bulk_in() as u64).saturating_mul(plan.transfer_size as u64);
                    if remain_bytes > in_flight_bytes {
                        self.transport.submit_bulk_in(plan.transfer_size);
                    }
                }
            }
        }

        // Cancel and drain all pending Bulk IN URBs so the next capture starts cleanly.
        self.finish_and_drain(plan).await;

        {
            let mut guard = shared_store
                .write()
                .map_err(|_| DriverError::Hardware("live capture store lock poisoned".into()))?;
            unpacker.finish(&mut guard)?;
        }

        if let Some(c) = compactor.take() {
            c.finish();
        }

        let mut final_store = {
            let mut guard = shared_store
                .write()
                .map_err(|_| DriverError::Hardware("live capture store lock poisoned".into()))?;
            let empty = CaptureStore::with_default_channels(plan.sample_rate, 1)?;
            std::mem::replace(&mut *guard, empty)
        };

        if stopped_early
            && !stopped_by_memory_limit
            && !stopped_by_disk_limit
            && final_store.sample_count() == 0
        {
            return Err(DriverError::Hardware("Capture cancelled by user".into()));
        }

        let stop_code = if let Some((code, detail)) = fault {
            warn!(
                stop_reason = code,
                samples = final_store.sample_count(),
                "{detail}; returning the partial capture"
            );
            self.capture_warnings
                .push(format!("Capture ended early: {detail}."));
            Some(code)
        } else if stopped_by_disk_limit {
            Some(stop_reason::DISK_LIMIT)
        } else if stopped_by_memory_limit {
            Some(stop_reason::MEMORY_LIMIT)
        } else if stopped_early {
            Some(stop_reason::USER_STOPPED)
        } else {
            None
        };
        final_store.set_stop_reason(stop_code);

        emit_progress(
            "finalizing",
            final_store.sample_count(),
            target_samples,
            final_store.storage_stats(),
        );
        final_store.build_pyramids();
        Ok(final_store)
    }

    async fn finish_and_drain(&mut self, plan: &Fx2CapturePlan) {
        self.transport.cancel_all_bulk_in();
        while self.transport.pending_bulk_in() > 0 {
            match self.transport.next_bulk_in(Duration::from_millis(250)).await {
                Fx2BulkEvent::Timeout => break,
                Fx2BulkEvent::Data(_) | Fx2BulkEvent::Error(_) | Fx2BulkEvent::Disconnected(_) => {}
            }
        }
        // `fx2lafw` has no CMD_STOP command: GPIF halts automatically once the 2 KiB EP2
        // quad-buffer FIFO fills while the host is no longer reading. At low sample rates
        // (e.g. 20-100 kHz), waiting `~2.5 KiB / bytes_per_sec` (capped at 140 ms) guarantees
        // GPIF reaches STOPPED before the next capture sends CMD_START.
        let bytes_per_sec = plan.sample_rate.saturating_mul(plan.bytes_per_sample() as u64);
        if let Some(raw_ms) = 2_560_000u64.checked_div(bytes_per_sec) {
            let halt_ms = raw_ms.clamp(2, 140);
            self.transport.sleep(Duration::from_millis(halt_ms)).await;
        }
    }
}
