//! Pure-Rust cross-platform `nusb 0.2` USB transport & state machine for
//! Cypress FX2LP / sigrok `fx2lafw` logic analyzers.
//!
//! Generic over [`Fx2Transport`] so firmware upload, version verification,
//! acquisition start, pipelined Bulk IN streaming, and error recovery are
//! exhaustively unit-testable against a behavioral FX2LP simulator without
//! physical hardware connected.

use crate::fx2lafw::profiles::{lookup_profile, Fx2LafwProfile};
use crate::fx2lafw::protocol::{
    parse_intel_hex, Fx2CapturePlan, Fx2SampleUnpacker, CMD_FIRMWARE_UPLOAD, CMD_GET_FW_VERSION,
    CMD_GET_REVID_VERSION, CMD_START, FX2_CPUCS_ADDR, FX2_EP_BULK_IN, FX2_RAM_CHUNK_MAX,
    FX2_USB_INTERFACE, MIN_FW_MAJOR, MIN_FW_MINOR,
};
use async_trait::async_trait;
use bus_badger_core::CaptureStore;
use bus_badger_driver_api::{DeviceInfo, DriverError, Result};
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Recipient};
use nusb::{Endpoint, Interface};
use std::path::Path;
use std::time::Duration;
use tracing::{debug, info};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);

/// Format a stable `DeviceInfo::id` string for a discovered `fx2lafw` USB device.
pub fn format_device_id(vid: u16, pid: u16, bus_id: &str, address: u8) -> String {
    format!("fx2lafw:{vid:04x}:{pid:04x}:{bus_id}-addr{address}")
}

/// Platform-specific guidance when opening an FX2LP USB device fails.
pub fn format_usb_open_hint(vid: u16, pid: u16, err: &dyn std::fmt::Display) -> String {
    #[cfg(target_os = "windows")]
    {
        format!(
            "failed to open FX2LAFW device (VID:PID {vid:04X}:{pid:04X}): {err}. \
             On Windows, `nusb` requires WinUSB bound to this USB device. \
             Use Zadig (https://zadig.akeo.ie) to bind WinUSB to VID {vid:04X} / PID {pid:04X}."
        )
    }
    #[cfg(target_os = "linux")]
    {
        format!(
            "failed to open FX2LAFW device (VID:PID {vid:04X}:{pid:04X}): {err}. \
             On Linux, add a udev rule: SUBSYSTEM==\"usb\", ATTR{{idVendor}}==\"{vid:04x}\", ATTR{{idProduct}}==\"{pid:04x}\", MODE=\"0666\"."
        )
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        format!("failed to open FX2LAFW device (VID:PID {vid:04X}:{pid:04X}): {err}")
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
    Error(String),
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
pub struct NusbFx2Transport {
    interface: Interface,
    ep_in: Endpoint<Bulk, In>,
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
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "FX2 control IN 0x{request:02X} (val=0x{value:04X}) failed: {e}"
                ))
            })
    }

    fn submit_bulk_in(&mut self, len: usize) {
        let mut buf = self.ep_in.allocate(len);
        buf.set_requested_len(len);
        self.ep_in.submit(buf);
    }

    fn pending_bulk_in(&self) -> usize {
        self.ep_in.pending()
    }

    async fn next_bulk_in(&mut self, timeout: Duration) -> Fx2BulkEvent {
        match tokio::time::timeout(timeout, self.ep_in.next_complete()).await {
            Ok(completion) => match completion.into_result() {
                Ok(buf) => Fx2BulkEvent::Data(buf.into_vec()),
                Err(e) => Fx2BulkEvent::Error(e.to_string()),
            },
            Err(_) => Fx2BulkEvent::Timeout,
        }
    }

    fn cancel_all_bulk_in(&mut self) {
        self.ep_in.cancel_all();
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
}

/// Concrete production USB handle backed by `nusb`.
pub type Fx2UsbHandle = Fx2Controller<NusbFx2Transport>;

impl Fx2UsbHandle {
    /// Locate and open an `fx2lafw` USB device by its `DeviceInfo::id`.
    pub async fn open(device_id: &str) -> Result<(Self, DeviceInfo)> {
        let iter = nusb::list_devices()
            .await
            .map_err(|e| DriverError::Hardware(format!("USB device enumeration failed: {e}")))?;

        let mut matched: Option<(nusb::DeviceInfo, &'static Fx2LafwProfile, String)> = None;
        for dev in iter {
            let Some(profile) = lookup_profile(dev.vendor_id(), dev.product_id()) else {
                continue;
            };
            let id = format_device_id(
                dev.vendor_id(),
                dev.product_id(),
                dev.bus_id(),
                dev.device_address(),
            );
            if id == device_id || device_id == "fx2lafw" {
                matched = Some((dev, profile, id));
                break;
            }
        }

        let (usb_dev, profile, id) =
            matched.ok_or_else(|| DriverError::DeviceNotFound(device_id.to_string()))?;

        let serial = usb_dev.serial_number().map(ToOwned::to_owned);
        let device = usb_dev
            .open()
            .await
            .map_err(|e| DriverError::Hardware(format_usb_open_hint(profile.vid, profile.pid, &e)))?;
        let interface = device
            .claim_interface(FX2_USB_INTERFACE)
            .await
            .map_err(|e| DriverError::Hardware(format_usb_open_hint(profile.vid, profile.pid, &e)))?;
        let ep_in = interface
            .endpoint::<Bulk, In>(FX2_EP_BULK_IN)
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "failed to open FX2 Bulk IN endpoint 0x{FX2_EP_BULK_IN:02X}: {e}"
                ))
            })?;

        let mut controller = Self::new(profile, NusbFx2Transport { interface, ep_in });

        // Attempt optional auto-upload from BUS_BADGER_FX2LAFW_FIRMWARE if firmware isn't active.
        if let Err(err) = controller.verify_firmware().await {
            if let Ok(fw_path) = std::env::var("BUS_BADGER_FX2LAFW_FIRMWARE") {
                info!(
                    path = %fw_path,
                    "FX2LP device has no active fx2lafw firmware; uploading Intel HEX image"
                );
                controller.upload_intel_hex_file(&fw_path).await?;
                controller.verify_firmware().await?;
            } else {
                return Err(DriverError::Hardware(format!(
                    "{err}. If this FX2LP board has unprogrammed RAM, set BUS_BADGER_FX2LAFW_FIRMWARE \
                     to a sigrok `fx2lafw-*.fw` Intel HEX image or pass `options.firmware_path`."
                )));
            }
        }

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
}

impl<T: Fx2Transport> Fx2Controller<T> {
    pub fn new(profile: &'static Fx2LafwProfile, transport: T) -> Self {
        Self {
            profile,
            transport,
            fw_version: None,
            revid_version: None,
        }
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
        let ver = self
            .transport
            .control_in(CMD_GET_FW_VERSION, 0, 0, 2)
            .await?;
        if ver.len() < 2 {
            return Err(DriverError::Hardware(format!(
                "short CMD_GET_FW_VERSION response ({} bytes)",
                ver.len()
            )));
        }
        let major = ver[0];
        let minor = ver[1];
        if (major, minor) < (MIN_FW_MAJOR, MIN_FW_MINOR) {
            return Err(DriverError::Hardware(format!(
                "incompatible fx2lafw firmware version {major}.{minor} (minimum required is {MIN_FW_MAJOR}.{MIN_FW_MINOR})"
            )));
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

    /// Upload an Intel HEX firmware file into FX2LP internal RAM via Cypress `0xA0` control transfers.
    pub async fn upload_intel_hex_file(&mut self, path: impl AsRef<Path>) -> Result<usize> {
        let text = std::fs::read_to_string(path.as_ref()).map_err(|e| {
            DriverError::Hardware(format!(
                "failed to read fx2lafw firmware '{}': {e}",
                path.as_ref().display()
            ))
        })?;
        self.upload_intel_hex_str(&text).await
    }

    /// Upload an Intel HEX firmware string into FX2LP internal RAM:
    /// 1. Write `0x01` to `CPUCS` (`0xE600`) to hold the 8051 core in reset.
    /// 2. Stream all parsed segments via `CMD_FIRMWARE_UPLOAD` (`0xA0`) in <= 4 KiB chunks.
    /// 3. Write `0x00` to `CPUCS` (`0xE600`) to release reset and boot the uploaded firmware.
    pub async fn upload_intel_hex_str(&mut self, hex_text: &str) -> Result<usize> {
        let segments = parse_intel_hex(hex_text)?;

        // Hold 8051 CPU in reset
        self.transport
            .control_out(CMD_FIRMWARE_UPLOAD, FX2_CPUCS_ADDR, 0, &[0x01])
            .await?;

        let mut total_bytes = 0usize;
        for seg in &segments {
            let mut offset = 0usize;
            while offset < seg.data.len() {
                let take = (seg.data.len() - offset).min(FX2_RAM_CHUNK_MAX);
                let addr = seg.address.wrapping_add(offset as u16);
                self.transport
                    .control_out(
                        CMD_FIRMWARE_UPLOAD,
                        addr,
                        0,
                        &seg.data[offset..offset + take],
                    )
                    .await?;
                offset += take;
                total_bytes += take;
            }
        }

        // Release 8051 CPU from reset
        self.transport
            .control_out(CMD_FIRMWARE_UPLOAD, FX2_CPUCS_ADDR, 0, &[0x00])
            .await?;

        // Give firmware a brief moment to initialize endpoints
        self.transport.sleep(Duration::from_millis(25)).await;
        Ok(total_bytes)
    }

    /// Execute a full streaming acquisition according to `plan` and return a populated `CaptureStore`.
    pub async fn run_capture(&mut self, plan: &Fx2CapturePlan) -> Result<CaptureStore> {
        if self.fw_version.is_none() {
            self.verify_firmware().await?;
        }

        let mut store = CaptureStore::with_default_channels(plan.sample_rate, plan.num_channels)?;
        let mut unpacker =
            Fx2SampleUnpacker::new(plan.num_channels, plan.wide_16ch, plan.sample_count);

        // Pre-submit pipelined Bulk IN URBs BEFORE issuing CMD_START to avoid FIFO overrun.
        let total_bytes = plan.total_bytes_needed();
        let initial_urbs = plan
            .queue_depth
            .min(total_bytes.div_ceil(plan.transfer_size).max(1));
        for _ in 0..initial_urbs {
            self.transport.submit_bulk_in(plan.transfer_size);
        }

        // Arm acquisition with 3-byte CMD_START payload.
        let payload = plan.start_cmd.to_bytes();
        self.transport
            .control_out(CMD_START, 0, 0, &payload)
            .await?;

        let timeout = Duration::from_millis(plan.timeout_ms.max(200));
        let mut bytes_received = 0usize;

        while !unpacker.is_complete() {
            match self.transport.next_bulk_in(timeout).await {
                Fx2BulkEvent::Data(buf) => {
                    bytes_received += buf.len();
                    unpacker.push_bytes(&buf, &mut store)?;
                    if !unpacker.is_complete() {
                        let remaining_bytes = total_bytes.saturating_sub(bytes_received);
                        let in_flight_bytes =
                            self.transport.pending_bulk_in() * plan.transfer_size;
                        if remaining_bytes > in_flight_bytes {
                            self.transport.submit_bulk_in(plan.transfer_size);
                        }
                    }
                }
                Fx2BulkEvent::Timeout => {
                    self.transport.cancel_all_bulk_in();
                    return Err(DriverError::Hardware(format!(
                        "FX2LAFW Bulk IN timed out after {}/{} samples",
                        unpacker.samples_ingested(),
                        plan.sample_count
                    )));
                }
                Fx2BulkEvent::Error(e) => {
                    self.transport.cancel_all_bulk_in();
                    return Err(DriverError::Hardware(format!(
                        "FX2LAFW Bulk IN USB error after {}/{} samples: {e}",
                        unpacker.samples_ingested(),
                        plan.sample_count
                    )));
                }
            }
        }

        // Cancel any trailing speculative Bulk IN URBs.
        self.transport.cancel_all_bulk_in();
        unpacker.finish(&mut store)?;
        store.build_pyramids();
        Ok(store)
    }
}
