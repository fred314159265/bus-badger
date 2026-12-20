//! Pure-Rust cross-platform `nusb 0.2` USB transport & state machine for
//! Cypress FX2LP / sigrok `fx2lafw` logic analyzers.
//!
//! Generic over [`Fx2Transport`] so firmware upload, version verification,
//! acquisition start, pipelined Bulk IN streaming, software triggering, live
//! viewport publishing, cooperative cancellation, and error recovery are
//! exhaustively unit-testable against a behavioral FX2LP simulator without
//! physical hardware connected.

use crate::fx2lafw::profiles::{lookup_profile, resolve_firmware_path, Fx2LafwProfile};
use crate::fx2lafw::protocol::{
    parse_intel_hex, Fx2CapturePlan, Fx2SampleUnpacker, Fx2SoftTrigger, CMD_FIRMWARE_UPLOAD,
    CMD_GET_FW_VERSION, CMD_GET_REVID_VERSION, CMD_START, FX2_CPUCS_ADDR, FX2_EP_BULK_IN,
    FX2_RAM_CHUNK_MAX, FX2_USB_INTERFACE, MIN_FW_MAJOR, MIN_FW_MINOR,
};
use async_trait::async_trait;
use bus_badger_core::CaptureStore;
use bus_badger_driver_api::{
    CaptureProgress, CaptureProgressCallback, DeviceInfo, DriverError, Result,
};
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Recipient};
use nusb::{Endpoint, Interface, Speed};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const REENUM_TIMEOUT: Duration = Duration::from_secs(4);
const REENUM_POLL_INTERVAL: Duration = Duration::from_millis(120);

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

async fn claim_nusb_fx2(
    usb_dev: &nusb::DeviceInfo,
    profile: &'static Fx2LafwProfile,
) -> Result<NusbFx2Transport> {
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
    Ok(NusbFx2Transport { interface, ep_in })
}

async fn find_fx2_usb_device(
    device_id: &str,
    fallback_vid_pid: Option<(u16, u16)>,
) -> Result<Option<(nusb::DeviceInfo, &'static Fx2LafwProfile, String)>> {
    let iter = nusb::list_devices()
        .await
        .map_err(|e| DriverError::Hardware(format!("USB device enumeration failed: {e}")))?;

    let mut fallback_match: Option<(nusb::DeviceInfo, &'static Fx2LafwProfile, String)> = None;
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
            return Ok(Some((dev, profile, id)));
        }
        if let Some((orig_vid, orig_pid)) = fallback_vid_pid {
            let same_vid_pid = dev.vendor_id() == orig_vid && dev.product_id() == orig_pid;
            let sigrok_reenum = dev.vendor_id() == 0x1D50
                && (dev.product_id() == 0x608C || dev.product_id() == 0x608D);
            if same_vid_pid || sigrok_reenum {
                fallback_match = Some((dev, profile, id));
            }
        }
    }
    Ok(fallback_match)
}

impl Fx2UsbHandle {
    /// Locate and open an `fx2lafw` USB device by its `DeviceInfo::id`.
    ///
    /// If the FX2LP board is freshly cold-booted (no `fx2lafw` firmware in RAM yet),
    /// automatically locates the matching `fx2lafw-*.fw` Intel HEX image, uploads it via
    /// Cypress `0xA0` control transfers, waits for USB re-enumeration, and verifies `>= 0.2`.
    pub async fn open(device_id: &str) -> Result<(Self, DeviceInfo)> {
        let Some((usb_dev, mut profile, mut id)) = find_fx2_usb_device(device_id, None).await?
        else {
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

        let mut serial = usb_dev.serial_number().map(ToOwned::to_owned);
        let transport = claim_nusb_fx2(&usb_dev, profile).await?;
        let mut controller = Self::new(profile, transport);

        // If `CMD_GET_FW_VERSION` fails, the FX2LP RAM is unprogrammed (cold boot).
        if let Err(err) = controller.verify_firmware().await {
            if let Some(fw_path) = resolve_firmware_path(profile.firmware_filename) {
                info!(
                    path = %fw_path.display(),
                    model = profile.model,
                    "FX2LP device has no active fx2lafw firmware; uploading Intel HEX image"
                );
                let orig_vid_pid = (profile.vid, profile.pid);
                controller.upload_intel_hex_file(&fw_path).await?;
                // Cold-boot FX2LP firmware disconnects and re-enumerates on USB after CPUCS=0.
                // Drop the stale handle and poll until the re-enumerated device responds.
                drop(controller);

                let deadline = Instant::now() + REENUM_TIMEOUT;
                tokio::time::sleep(Duration::from_millis(350)).await;
                let mut reconnected: Option<Self> = None;
                let mut last_err = String::from("device did not re-enumerate after firmware upload");

                while Instant::now() < deadline {
                    if let Ok(Some((dev2, prof2, id2))) =
                        find_fx2_usb_device(device_id, Some(orig_vid_pid)).await
                    {
                        match claim_nusb_fx2(&dev2, prof2).await {
                            Ok(t2) => {
                                let mut c2 = Self::new(prof2, t2);
                                match c2.verify_firmware().await {
                                    Ok(_) => {
                                        profile = prof2;
                                        id = id2;
                                        serial = dev2.serial_number().map(ToOwned::to_owned);
                                        reconnected = Some(c2);
                                        break;
                                    }
                                    Err(e) => last_err = e.to_string(),
                                }
                            }
                            Err(e) => last_err = e.to_string(),
                        }
                    }
                    tokio::time::sleep(REENUM_POLL_INTERVAL).await;
                }

                controller = reconnected.ok_or_else(|| {
                    DriverError::Hardware(format!(
                        "uploaded {} to FX2LP, but re-enumeration verification failed: {last_err}",
                        fw_path.display()
                    ))
                })?;
            } else {
                return Err(DriverError::Hardware(format!(
                    "{err}. This FX2LP board needs `{}` uploaded into RAM. \
                     Install sigrok/PulseView, place `{}` in `firmware/fx2lafw/`, \
                     or set `BUS_BADGER_FX2LAFW_FIRMWARE`.",
                    profile.firmware_filename, profile.firmware_filename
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
        let is_cancelled = || {
            cancel
                .as_ref()
                .map(|c| c.load(Ordering::Relaxed))
                .unwrap_or(false)
        };
        let emit_progress = |phase: &str, samples_captured: u64, target_samples: u64| {
            if let Some(cb) = &on_progress {
                let pct = (samples_captured.min(target_samples) * 100)
                    .checked_div(target_samples)
                    .map(|v| v.min(100) as u8)
                    .unwrap_or(0);
                cb(CaptureProgress {
                    phase: phase.to_string(),
                    sample_rate: plan.sample_rate,
                    samples_captured,
                    target_samples,
                    percent: pct,
                });
            }
        };

        emit_progress("arming", 0, plan.sample_count);

        if self.fw_version.is_none() {
            self.verify_firmware().await?;
        }

        let mut fresh_store =
            CaptureStore::with_default_channels(plan.sample_rate, plan.num_channels)?;
        fresh_store.reserve_samples(plan.sample_count.min(250_000_000));

        let shared_store = if let Some(shared) = live_store {
            if let Ok(mut guard) = shared.write() {
                *guard = fresh_store;
            }
            shared
        } else {
            Arc::new(RwLock::new(fresh_store))
        };

        let mut unpacker =
            Fx2SampleUnpacker::new(plan.num_channels, plan.wide_16ch, plan.sample_count);
        let mut soft_trigger = plan
            .trigger
            .as_ref()
            .map(|spec| Fx2SoftTrigger::new(spec, plan.wide_16ch, plan.sample_count));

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
        let total_bytes = plan.total_bytes_needed();
        let initial_urbs = if soft_trigger.is_some() {
            plan.queue_depth
        } else {
            plan.queue_depth
                .min(total_bytes.div_ceil(plan.transfer_size).max(1))
        };
        for _ in 0..initial_urbs {
            self.transport.submit_bulk_in(plan.transfer_size);
        }

        let initial_phase = if soft_trigger.as_ref().is_some_and(|t| !t.is_triggered()) {
            "waiting_trigger"
        } else {
            "streaming"
        };
        emit_progress(initial_phase, 0, plan.sample_count);

        let data_timeout = Duration::from_millis(plan.timeout_ms.max(200));
        let trigger_timeout = Duration::from_millis(plan.trigger_timeout_ms.max(1_000));
        let start_instant = Instant::now();
        let mut idle_start = Instant::now();
        let mut last_emit = Instant::now();
        let mut stopped_early = false;

        while !unpacker.is_complete() {
            if is_cancelled() {
                stopped_early = true;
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
                    self.finish_and_drain(plan).await;
                    let ingested = unpacker.samples_ingested();
                    if ingested > 0 {
                        return Err(DriverError::Hardware(format!(
                            "FX2LAFW Bulk IN timed out after {ingested}/{} samples (possible USB/FX2 FIFO overrun; lower sample rate if persistent)",
                            plan.sample_count
                        )));
                    }
                    return Err(DriverError::Hardware(format!(
                        "FX2LAFW Bulk IN timed out after 0/{} samples",
                        plan.sample_count
                    )));
                }
                Fx2BulkEvent::Error(e) => {
                    self.finish_and_drain(plan).await;
                    return Err(DriverError::Hardware(format!(
                        "FX2LAFW Bulk IN USB error after {}/{} samples: {e}",
                        unpacker.samples_ingested(),
                        plan.sample_count
                    )));
                }
            };

            let push_res = {
                let mut guard = shared_store.write().map_err(|_| {
                    DriverError::Hardware("live capture store lock poisoned".into())
                })?;
                if let Some(ref mut trig) = soft_trigger {
                    trig.process_bytes(&buf, &mut unpacker, &mut guard)?;
                } else {
                    unpacker.push_bytes(&buf, &mut guard)?;
                }
                Ok::<u64, DriverError>(guard.sample_count())
            };
            let samples_now = match push_res {
                Ok(n) => n,
                Err(e) => {
                    self.finish_and_drain(plan).await;
                    return Err(e);
                }
            };

            let waiting_trig = soft_trigger.as_ref().is_some_and(|t| !t.is_triggered());
            if waiting_trig && start_instant.elapsed() >= trigger_timeout {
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
                    plan.sample_count,
                );
                last_emit = Instant::now();
            }

            // Re-queue Bulk IN URBs to keep the ring saturated until complete.
            if !unpacker.is_complete() {
                if waiting_trig {
                    while self.transport.pending_bulk_in() < plan.queue_depth {
                        self.transport.submit_bulk_in(plan.transfer_size);
                    }
                } else {
                    let remain_samples = plan
                        .sample_count
                        .saturating_sub(unpacker.samples_ingested());
                    let remain_bytes =
                        (remain_samples as usize).saturating_mul(plan.bytes_per_sample());
                    let in_flight_bytes =
                        self.transport.pending_bulk_in().saturating_mul(plan.transfer_size);
                    if remain_bytes > in_flight_bytes {
                        self.transport.submit_bulk_in(plan.transfer_size);
                    }
                }
            }
        }

        // Cancel and drain all pending Bulk IN URBs so the next capture starts cleanly.
        self.finish_and_drain(plan).await;

        let mut final_store = {
            let mut guard = shared_store
                .write()
                .map_err(|_| DriverError::Hardware("live capture store lock poisoned".into()))?;
            unpacker.finish(&mut guard)?;
            let empty = CaptureStore::with_default_channels(plan.sample_rate, 1)?;
            std::mem::replace(&mut *guard, empty)
        };

        if stopped_early && final_store.sample_count() == 0 {
            return Err(DriverError::Hardware("Capture cancelled by user".into()));
        }

        emit_progress("finalizing", final_store.sample_count(), plan.sample_count);
        final_store.build_pyramids();
        Ok(final_store)
    }

    async fn finish_and_drain(&mut self, plan: &Fx2CapturePlan) {
        self.transport.cancel_all_bulk_in();
        while self.transport.pending_bulk_in() > 0 {
            match self.transport.next_bulk_in(Duration::from_millis(250)).await {
                Fx2BulkEvent::Timeout => break,
                Fx2BulkEvent::Data(_) | Fx2BulkEvent::Error(_) => {}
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
