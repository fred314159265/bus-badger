//! Pure-Rust cross-platform USB transport & FPGA state machine for DSLogic devices.
//!
//! Uses `nusb 0.2` (native WinUSB on Windows, IOKit on macOS, usbfs on Linux) with zero
//! `libusb` C library or DLL dependencies. The protocol state machine is generic over
//! [`DslTransport`] so the entire initialization, FPGA configuration, PGL12 security
//! handshake, arming, streaming, overflow, and abort logic is unit-testable against a
//! behavioral hardware simulator without physical hardware attached.

use crate::dslogic::profiles::{load_bitstream, lookup_profile, DsLogicProfile, DS_VENDOR_ID};
use crate::usb_common::{
    access_fix, claim_usb_interface, probe_usb_access, trigger_wait_limit, usb_access_error,
    UsbTarget, DEFAULT_TRIGGER_TIMEOUT_MS,
};
use crate::dslogic::protocol::{
    encode_ctl_rd_pre, encode_ctl_wr, CrossDataStreamDecoder, DsLogicCapturePlan, DslSetting,
    TriggerPosHeader, BM_FORCE_RDY, BM_FPGA_DONE, BM_FPGA_INIT_B, BM_GPIF_DONE, BM_LED_GREEN,
    BM_LED_RED, BM_NONE, BM_SECU_PASS, BM_SECU_READY, BM_SYS_CLR, BM_SYS_OVERFLOW, BM_WR_INTRDY,
    BM_WR_PROG_B, BM_WR_WORDWIDE, CMD_CTL_RD, CMD_CTL_RD_PRE, CMD_CTL_WR, CTR0_ADDR,
    DSL_CTL_BULK_WR, DSL_CTL_HW_STATUS, DSL_CTL_I2C_REG, DSL_CTL_I2C_STATUS, DSL_CTL_INTRDY,
    DSL_CTL_LED, DSL_CTL_NVM, DSL_CTL_PROG_B, DSL_CTL_START, DSL_CTL_STOP, DSL_CTL_WORDWIDE,
    DSL_HDL_VERSION, DSL_SETTING_WORD_LEN, EP_BULK_IN, EP_BULK_OUT, HDL_VERSION_ADDR,
    HEADER_SIZE_USB2, HW_STATUS_ADDR, SECU_CHECK, SECU_EEP_ADDR, SECU_START, SECU_STEPS,
    SECU_TRY_CNT, SEC_CTRL_ADDR, SEC_DATA_ADDR, TRIG_EN_BIT, USB_INTERFACE, VTH_ADDR,
};
use async_trait::async_trait;
use bus_badger_core::{
    CaptureCompactor, CaptureMemoryGuard, CaptureStorageStats, CaptureStore, ChannelInfo,
    CompactorConfig, CoreError, BITPLANE_CHUNK_WORDS,
};
use bus_badger_driver_api::{
    stop_reason, AccessStatus, CaptureProgress, CaptureProgressCallback, DeviceDiagnostic,
    DeviceInfo, DriverError, Result,
};
use nusb::transfer::{
    Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError,
};
use nusb::{Endpoint, Interface, Speed};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const BULK_OUT_TIMEOUT: Duration = Duration::from_secs(5);
const FPGA_POLL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_FPGA_POLLS: usize = 1500;
const BITSTREAM_CHUNK_SIZE: usize = 64 * 1024;

/// Format a stable `DeviceInfo::id` string for a discovered DSLogic USB device.
pub fn format_device_id(vid: u16, pid: u16, bus_id: &str, address: u8) -> String {
    format!("dslogic:{vid:04x}:{pid:04x}:{bus_id}-addr{address}")
}

fn usb_target(profile: &DsLogicProfile) -> UsbTarget<'_> {
    UsbTarget {
        label: profile.model,
        vid: profile.vid,
        pid: profile.pid,
    }
}

/// Fix text for a DSLogic FPGA bitstream that cannot be loaded on this host.
pub(crate) fn bitstream_fix(filename: &str) -> String {
    format!(
        "Put `{filename}` in `$BUS_BADGER_FIRMWARE_DIR` or `./firmware/dslogic/`, or install an official Bus Badger build (those bundle the DSLogic bitstreams)."
    )
}

/// Non-destructively check whether the scanned DSLogic `device` could be opened right now:
/// open + claim interface + release, then confirm its FPGA bitstream is available on this
/// host. No vendor requests are sent and no bitstream is uploaded.
pub async fn probe_dslogic_access(device: &DeviceInfo) -> DeviceDiagnostic {
    let listed = match nusb::list_devices().await {
        Ok(iter) => iter,
        Err(e) => {
            return DeviceDiagnostic::failed(
                device,
                AccessStatus::Other,
                format!("USB device enumeration failed: {e}"),
                access_fix(
                    AccessStatus::Other,
                    UsbTarget {
                        label: &device.model,
                        vid: DS_VENDOR_ID,
                        pid: 0,
                    },
                    std::env::consts::OS,
                ),
            )
        }
    };
    let found = listed.into_iter().find_map(|dev| {
        let profile = lookup_profile(dev.vendor_id(), dev.product_id())?;
        let id = format_device_id(
            dev.vendor_id(),
            dev.product_id(),
            dev.bus_id(),
            dev.device_address(),
        );
        (id == device.id).then_some((dev, profile))
    });
    let Some((usb_dev, profile)) = found else {
        return DeviceDiagnostic::failed(
            device,
            AccessStatus::Other,
            "the device disappeared between the scan and the access check",
            "Replug the analyzer and run doctor again.",
        );
    };
    if let Err((status, message, fix)) =
        probe_usb_access(&usb_dev, USB_INTERFACE, usb_target(profile)).await
    {
        return DeviceDiagnostic::failed(device, status, message, fix);
    }
    if let Err(e) = load_bitstream(profile.fpga_bitstream) {
        return DeviceDiagnostic::failed(
            device,
            AccessStatus::FirmwareMissing,
            format!(
                "the device opened, but its FPGA bitstream `{}` is not available: {e}",
                profile.fpga_bitstream
            ),
            bitstream_fix(profile.fpga_bitstream),
        );
    }
    DeviceDiagnostic::ok(
        device,
        format!(
            "opened and claimed USB interface {USB_INTERFACE}; FPGA bitstream `{}` is available",
            profile.fpga_bitstream
        ),
    )
}

/// Enumerate all connected DSLogic U2Basic / Plus devices via `nusb`.
pub async fn scan_dslogic_devices() -> Result<Vec<DeviceInfo>> {
    let iter = nusb::list_devices()
        .await
        .map_err(|e| DriverError::Hardware(format!("USB device enumeration failed: {e}")))?;

    let mut found = Vec::new();
    for dev in iter {
        if dev.vendor_id() != DS_VENDOR_ID {
            continue;
        }
        let Some(profile) = lookup_profile(dev.vendor_id(), dev.product_id()) else {
            debug!(
                vid = format_args!("{:04X}", dev.vendor_id()),
                pid = format_args!("{:04X}", dev.product_id()),
                "Skipping unsupported DreamSourceLab USB PID"
            );
            continue;
        };

        if let Some(speed) = dev.speed() {
            if !matches!(speed, Speed::High | Speed::Super | Speed::SuperPlus) {
                warn!(
                    model = profile.model,
                    ?speed,
                    "DSLogic device connected at sub-High-Speed USB; connect directly to a USB 2.0/3.0 port"
                );
            }
        }

        let bus_id = dev.bus_id().to_string();
        let addr = dev.device_address();
        let id = format_device_id(dev.vendor_id(), dev.product_id(), &bus_id, addr);
        let serial = dev.serial_number().map(ToOwned::to_owned);

        found.push(DeviceInfo {
            id,
            driver_id: "dslogic".into(),
            vendor: profile.vendor.into(),
            model: format!("{} ({})", profile.model, profile.revision),
            serial,
            usb_vid_pid: Some(format!("{:04x}:{:04x}", profile.vid, profile.pid)),
            capabilities: profile.capabilities(),
        });
    }

    Ok(found)
}

/// Outcome of awaiting the next Bulk IN completion on EP `0x86`.
#[derive(Debug, Clone)]
pub enum BulkInEvent {
    Data(Vec<u8>),
    Timeout,
    /// The transfer failed for a reason other than the device going away.
    Error(String),
    /// The device was unplugged (or reset off the bus) while the transfer was pending.
    Disconnected(String),
}

/// Low-level USB transport abstraction implemented by [`NusbTransport`] (production)
/// and behavioral hardware simulators (unit tests).
#[async_trait]
pub trait DslTransport: Send {
    async fn control_out(&self, request: u8, data: &[u8]) -> Result<()>;
    async fn control_in(&self, request: u8, length: u16) -> Result<Vec<u8>>;
    async fn bulk_out(&mut self, data: &[u8]) -> Result<()>;
    fn submit_bulk_in(&mut self, len: usize);
    fn pending_bulk_in(&self) -> usize;
    async fn next_bulk_in(&mut self, timeout: Duration) -> BulkInEvent;
    fn cancel_all_bulk_in(&mut self);
    async fn sleep(&self, dur: Duration);
}

/// Production `nusb 0.2` USB transport bound to a claimed DSLogic interface.
pub struct NusbTransport {
    interface: Interface,
    ep_out: Endpoint<Bulk, Out>,
    ep_in: Endpoint<Bulk, In>,
}

#[async_trait]
impl DslTransport for NusbTransport {
    async fn control_out(&self, request: u8, data: &[u8]) -> Result<()> {
        self.interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value: 0,
                    index: 0,
                    data,
                },
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|e| DriverError::Hardware(format!("USB control OUT 0x{request:02X} failed: {e}")))
    }

    async fn control_in(&self, request: u8, length: u16) -> Result<Vec<u8>> {
        self.interface
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value: 0,
                    index: 0,
                    length,
                },
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|e| DriverError::Hardware(format!("USB control IN 0x{request:02X} failed: {e}")))
    }

    async fn bulk_out(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(BITSTREAM_CHUNK_SIZE) {
            let mut buf = self.ep_out.allocate(chunk.len());
            buf.extend_from_slice(chunk);
            self.ep_out.submit(buf);
            let completion = tokio::time::timeout(BULK_OUT_TIMEOUT, self.ep_out.next_complete())
                .await
                .map_err(|_| {
                    self.ep_out.cancel_all();
                    DriverError::Hardware("DSLogic Bulk OUT transfer timed out".into())
                })?;
            completion.into_result().map_err(|e| {
                DriverError::Hardware(format!("DSLogic Bulk OUT transfer failed: {e}"))
            })?;
        }
        Ok(())
    }

    fn submit_bulk_in(&mut self, len: usize) {
        let mut buf = self.ep_in.allocate(len);
        buf.set_requested_len(len);
        self.ep_in.submit(buf);
    }

    fn pending_bulk_in(&self) -> usize {
        self.ep_in.pending()
    }

    async fn next_bulk_in(&mut self, timeout: Duration) -> BulkInEvent {
        match tokio::time::timeout(timeout, self.ep_in.next_complete()).await {
            Ok(completion) => match completion.into_result() {
                Ok(buf) => BulkInEvent::Data(buf.into_vec()),
                Err(TransferError::Disconnected) => {
                    BulkInEvent::Disconnected(TransferError::Disconnected.to_string())
                }
                Err(e) => BulkInEvent::Error(e.to_string()),
            },
            Err(_) => BulkInEvent::Timeout,
        }
    }

    fn cancel_all_bulk_in(&mut self) {
        self.ep_in.cancel_all();
    }

    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

/// Active DSLogic controller generic over [`DslTransport`].
pub struct DsLogicController<T: DslTransport> {
    profile: &'static DsLogicProfile,
    transport: T,
    /// Non-fatal notes about the most recent capture (see `take_capture_warnings`).
    capture_warnings: Vec<String>,
}

/// Concrete production USB handle backed by `nusb`.
pub type DsLogicUsbHandle = DsLogicController<NusbTransport>;

impl DsLogicUsbHandle {
    /// Locate, open, initialize FPGA bitstream + security handshake + default VTH for `device_id`.
    pub async fn open(device_id: &str) -> Result<(Self, DeviceInfo)> {
        let iter = nusb::list_devices()
            .await
            .map_err(|e| DriverError::Hardware(format!("USB device enumeration failed: {e}")))?;

        let mut matched: Option<(nusb::DeviceInfo, &'static DsLogicProfile, String)> = None;
        for dev in iter {
            if dev.vendor_id() != DS_VENDOR_ID {
                continue;
            }
            let Some(profile) = lookup_profile(dev.vendor_id(), dev.product_id()) else {
                continue;
            };
            let id = format_device_id(
                dev.vendor_id(),
                dev.product_id(),
                dev.bus_id(),
                dev.device_address(),
            );
            if id == device_id || device_id == "dslogic" {
                matched = Some((dev, profile, id));
                break;
            }
        }

        let Some((usb_info, profile, resolved_id)) = matched else {
            return Err(DriverError::DeviceNotFound(device_id.to_string()));
        };

        if let Some(speed) = usb_info.speed() {
            if !matches!(speed, Speed::High | Speed::Super | Speed::SuperPlus) {
                return Err(DriverError::Hardware(format!(
                    "{} is connected at {speed:?}, which is too slow; High-Speed USB 2.0 (480 Mbps) or faster is required",
                    profile.model
                )));
            }
        }

        let serial = usb_info.serial_number().map(ToOwned::to_owned);
        let device = usb_info
            .open()
            .await
            .map_err(|e| usb_access_error(usb_target(profile), "open", &e))?;

        let interface = claim_usb_interface(&device, USB_INTERFACE)
            .await
            .map_err(|e| usb_access_error(usb_target(profile), "claim", &e))?;

        let ep_out = interface.endpoint::<Bulk, Out>(EP_BULK_OUT).map_err(|e| {
            DriverError::Hardware(format!(
                "failed to open DSLogic Bulk OUT endpoint 0x{EP_BULK_OUT:02X}: {e}"
            ))
        })?;
        let ep_in = interface.endpoint::<Bulk, In>(EP_BULK_IN).map_err(|e| {
            DriverError::Hardware(format!(
                "failed to open DSLogic Bulk IN endpoint 0x{EP_BULK_IN:02X}: {e}"
            ))
        })?;

        let mut handle = Self::new(
            profile,
            NusbTransport {
                interface,
                ep_out,
                ep_in,
            },
        );
        handle.initialize_hardware().await?;

        let info = DeviceInfo {
            id: resolved_id,
            driver_id: "dslogic".into(),
            vendor: profile.vendor.into(),
            model: format!("{} ({})", profile.model, profile.revision),
            serial,
            usb_vid_pid: Some(format!("{:04x}:{:04x}", profile.vid, profile.pid)),
            capabilities: profile.capabilities(),
        };

        Ok((handle, info))
    }
}

impl<T: DslTransport> DsLogicController<T> {
    pub fn new(profile: &'static DsLogicProfile, transport: T) -> Self {
        Self {
            profile,
            transport,
            capture_warnings: Vec::new(),
        }
    }

    /// Drain the non-fatal notes recorded by the most recent capture on this handle.
    pub fn take_capture_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.capture_warnings)
    }

    pub fn profile(&self) -> &'static DsLogicProfile {
        self.profile
    }

    #[cfg(test)]
    pub fn transport(&self) -> &T {
        &self.transport
    }

    #[cfg(test)]
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Ensure the FPGA bitstream is loaded, verify `HDL_VERSION == 0x0E`, run PGL12 security
    /// handshake if required by the profile, and set initial default VTH (1.0 V).
    pub async fn initialize_hardware(&mut self) -> Result<()> {
        let hw_status = self.read_hw_status().await?;
        let fpga_done = (hw_status & BM_FPGA_DONE) != 0;
        info!(
            model = self.profile.model,
            hw_status = format_args!("0x{hw_status:02X}"),
            fpga_done,
            "Opened DSLogic USB interface"
        );

        if !fpga_done {
            let bitstream = load_bitstream(self.profile.fpga_bitstream)?;
            self.upload_fpga_bitstream(&bitstream).await?;
        } else {
            self.wr_reg(CTR0_ADDR, BM_NONE).await?;
            let hdl_ver = self.read_hdl_version().await?;
            if hdl_ver != DSL_HDL_VERSION {
                warn!(
                    found = format_args!("0x{hdl_ver:02X}"),
                    expected = format_args!("0x{DSL_HDL_VERSION:02X}"),
                    "Existing FPGA HDL version mismatch; reloading bitstream"
                );
                let bitstream = load_bitstream(self.profile.fpga_bitstream)?;
                self.upload_fpga_bitstream(&bitstream).await?;
            }
        }

        // Deassert CTR0 clear and verify HDL version.
        self.wr_reg(CTR0_ADDR, BM_NONE).await?;
        let hdl_ver = self.read_hdl_version().await?;
        if hdl_ver != DSL_HDL_VERSION {
            return Err(DriverError::Hardware(format!(
                "incompatible DSLogic FPGA HDL version: got 0x{hdl_ver:02X}, expected 0x{DSL_HDL_VERSION:02X}"
            )));
        }

        // Read security EEPROM keys & execute handshake on Pango PGL12 revisions.
        let nvm_bytes = self
            .rd_nvm(SECU_EEP_ADDR, (SECU_STEPS * 2) as u8)
            .await?;
        if self.profile.security_check {
            let mut keys = [0u16; SECU_STEPS];
            for i in 0..SECU_STEPS {
                keys[i] = u16::from_le_bytes([nvm_bytes[i * 2], nvm_bytes[i * 2 + 1]]);
            }
            self.run_secu_check(&keys).await?;
        }

        // Set default 1.0 V threshold.
        let (_, default_dac) = self.profile.vth_to_dac(1.0);
        self.wr_reg(VTH_ADDR, default_dac).await?;

        Ok(())
    }

    // ── Low-Level DSL Control & Register Helpers ──────────────────────────────

    async fn ctl_wr(&self, dest: u8, offset: u16, data: &[u8]) -> Result<()> {
        let payload = encode_ctl_wr(dest, offset, data)?;
        self.transport
            .control_out(CMD_CTL_WR, &payload)
            .await
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "CMD_CTL_WR failed (dest={dest}, offset=0x{offset:04X}, len={}): {e}",
                    data.len()
                ))
            })
    }

    async fn ctl_rd(&self, dest: u8, offset: u16, size: u8) -> Result<Vec<u8>> {
        let pre = encode_ctl_rd_pre(dest, offset, size);
        self.transport
            .control_out(CMD_CTL_RD_PRE, &pre)
            .await
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "CMD_CTL_RD_PRE failed (dest={dest}, offset=0x{offset:04X}, size={size}): {e}"
                ))
            })?;

        // FX2 firmware requires a brief settle delay between RD_PRE and RD (`command.c:68`).
        self.transport.sleep(Duration::from_millis(10)).await;

        let data = self
            .transport
            .control_in(CMD_CTL_RD, size as u16)
            .await
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "CMD_CTL_RD failed (dest={dest}, offset=0x{offset:04X}, size={size}): {e}"
                ))
            })?;

        if data.len() < size as usize {
            return Err(DriverError::Hardware(format!(
                "CMD_CTL_RD short read (dest={dest}): got {} bytes, expected {size}",
                data.len()
            )));
        }
        Ok(data)
    }

    async fn read_hw_status(&self) -> Result<u8> {
        let buf = self.ctl_rd(DSL_CTL_HW_STATUS, 0, 1).await?;
        Ok(buf[0])
    }

    async fn poll_hw_status_bit(&self, bit: u8, label: &str) -> Result<u8> {
        let start = Instant::now();
        let mut polls = 0usize;
        loop {
            let status = self.read_hw_status().await?;
            if (status & bit) != 0 {
                return Ok(status);
            }
            polls += 1;
            if start.elapsed() > FPGA_POLL_TIMEOUT || polls >= MAX_FPGA_POLLS {
                return Err(DriverError::Hardware(format!(
                    "timed out waiting for DSLogic HW_STATUS bit '{label}' (last status=0x{status:02X})"
                )));
            }
            self.transport.sleep(Duration::from_millis(2)).await;
        }
    }

    async fn wr_reg(&self, addr: u8, value: u8) -> Result<()> {
        self.ctl_wr(DSL_CTL_I2C_REG, addr as u16, &[value]).await
    }

    async fn rd_reg(&self, addr: u8) -> Result<u8> {
        let buf = self.ctl_rd(DSL_CTL_I2C_STATUS, addr as u16, 1).await?;
        Ok(buf[0])
    }

    async fn read_hdl_version(&self) -> Result<u8> {
        let buf = self
            .ctl_rd(DSL_CTL_I2C_STATUS, 0, HDL_VERSION_ADDR + 1)
            .await?;
        Ok(buf[HDL_VERSION_ADDR as usize])
    }

    async fn rd_nvm(&self, addr: u16, len: u8) -> Result<Vec<u8>> {
        self.ctl_rd(DSL_CTL_NVM, addr, len).await
    }

    // ── FPGA Configuration Sequence (`dsl.c:1300-1492`) ───────────────────────

    async fn upload_fpga_bitstream(&mut self, bitstream: &[u8]) -> Result<()> {
        info!(
            file = self.profile.fpga_bitstream,
            bytes = bitstream.len(),
            "Uploading DSLogic FPGA bitstream"
        );

        // 1. Deassert PROG_B & turn off LEDs, then reassert PROG_B.
        self.ctl_wr(DSL_CTL_PROG_B, 0, &[!BM_WR_PROG_B]).await?;
        self.ctl_wr(DSL_CTL_LED, 0, &[!(BM_LED_GREEN | BM_LED_RED)])
            .await?;
        self.ctl_wr(DSL_CTL_PROG_B, 0, &[BM_WR_PROG_B]).await?;

        // 2. Wait for FPGA INIT_B ready.
        self.poll_hw_status_bit(BM_FPGA_INIT_B, "bmFPGA_INIT_B")
            .await?;

        // 3. Prepare GPIF for bulk bitstream upload.
        self.ctl_wr(DSL_CTL_INTRDY, 0, &[!BM_WR_INTRDY]).await?;
        let len = bitstream.len() as u32;
        self.ctl_wr(
            DSL_CTL_BULK_WR,
            0,
            &[
                (len & 0xFF) as u8,
                ((len >> 8) & 0xFF) as u8,
                ((len >> 16) & 0xFF) as u8,
            ],
        )
        .await?;

        // 4. Stream `.bin` payload over Bulk OUT EP 0x02.
        self.transport.bulk_out(bitstream).await?;

        // 5. Signal end-of-data via INTRDY and wait for GPIF_DONE.
        self.ctl_wr(DSL_CTL_INTRDY, 0, &[BM_WR_INTRDY]).await?;
        self.poll_hw_status_bit(BM_GPIF_DONE, "bmGPIF_DONE").await?;

        // 6. Deassert INTRDY and wait for FPGA_DONE.
        self.ctl_wr(DSL_CTL_INTRDY, 0, &[!BM_WR_INTRDY]).await?;
        self.poll_hw_status_bit(BM_FPGA_DONE, "bmFPGA_DONE").await?;

        // 7. Turn on green status LED and enable 16-bit wordwide GPIF mode.
        self.ctl_wr(DSL_CTL_LED, 0, &[BM_LED_GREEN]).await?;
        self.ctl_wr(DSL_CTL_WORDWIDE, 0, &[BM_WR_WORDWIDE]).await?;

        info!(
            model = self.profile.model,
            "DSLogic FPGA configuration complete"
        );
        Ok(())
    }

    // ── Pango PGL12 Security Handshake (`dsl.c:2623-2718`) ────────────────────

    async fn run_secu_check(&self, encryption: &[u16; SECU_STEPS]) -> Result<()> {
        // Reset security engine
        self.wr_reg(SEC_CTRL_ADDR, 0).await?;
        self.wr_reg(SEC_CTRL_ADDR + 1, 0).await?;
        self.transport.sleep(Duration::from_millis(10)).await;
        self.wr_reg(SEC_CTRL_ADDR, 1).await?;
        self.wr_reg(SEC_CTRL_ADDR + 1, 0).await?;

        if (self.rd_reg(SEC_CTRL_ADDR).await? & BM_SECU_PASS) != 0 {
            return Err(DriverError::Hardware(
                "DSLogic PGL12 security engine unexpectedly reported PASS before handshake".into(),
            ));
        }

        self.secu_write(SECU_START, 0).await?;

        let mut try_cnt = SECU_TRY_CNT;
        for step in (0..SECU_STEPS).rev() {
            if (self.rd_reg(SEC_CTRL_ADDR).await? & BM_SECU_PASS) != 0 {
                return Err(DriverError::Hardware(
                    "DSLogic PGL12 security check aborted early".into(),
                ));
            }
            while (self.rd_reg(SEC_CTRL_ADDR).await? & BM_SECU_READY) == 0 {
                if try_cnt == 0 {
                    return Err(DriverError::Hardware(
                        "DSLogic PGL12 security engine timed out waiting for READY".into(),
                    ));
                }
                try_cnt -= 1;
            }
            let hi = self.rd_reg(SEC_DATA_ADDR + 1).await? as u16;
            let lo = self.rd_reg(SEC_DATA_ADDR).await? as u16;
            if ((hi << 8) | lo) != 0 {
                return Err(DriverError::Hardware(
                    "DSLogic PGL12 security check readback was non-zero".into(),
                ));
            }
            self.secu_write(SECU_CHECK, encryption[step]).await?;
        }

        debug!("DSLogic PGL12 security handshake succeeded");
        Ok(())
    }

    async fn secu_write(&self, cmd: u16, din: u16) -> Result<()> {
        self.wr_reg(SEC_DATA_ADDR, (din & 0xFF) as u8).await?;
        self.wr_reg(SEC_DATA_ADDR + 1, (din >> 8) as u8).await?;
        self.wr_reg(SEC_CTRL_ADDR, (cmd & 0xFF) as u8).await?;
        self.wr_reg(SEC_CTRL_ADDR + 1, (cmd >> 8) as u8).await?;
        Ok(())
    }

    // ── FPGA Arm & Acquisition Execution ──────────────────────────────────────

    async fn arm_fpga(&mut self, setting: &DslSetting) -> Result<()> {
        // Set GPIF wordwide (16-bit).
        self.ctl_wr(DSL_CTL_WORDWIDE, 0, &[BM_WR_WORDWIDE]).await?;

        // Announce arm packet length in 16-bit words (186 words = 372 bytes).
        let words = DSL_SETTING_WORD_LEN;
        self.ctl_wr(
            DSL_CTL_BULK_WR,
            0,
            &[
                (words & 0xFF) as u8,
                ((words >> 8) & 0xFF) as u8,
                ((words >> 16) & 0xFF) as u8,
            ],
        )
        .await?;

        // Wait for FPGA `bmSYS_CLR`.
        self.poll_hw_status_bit(BM_SYS_CLR, "bmSYS_CLR").await?;

        // Send 372-byte `DSL_setting` over Bulk OUT EP 0x02.
        let bytes = setting.to_bytes();
        self.transport.bulk_out(&bytes).await?;

        // Assert INTRDY high and confirm GPIF_DONE.
        self.ctl_wr(DSL_CTL_INTRDY, 0, &[BM_WR_INTRDY]).await?;
        let status = self.read_hw_status().await?;
        if (status & BM_GPIF_DONE) == 0 {
            return Err(DriverError::Hardware(format!(
                "DSLogic arm FPGA failed: bmGPIF_DONE not set (status=0x{status:02X})"
            )));
        }

        debug!("DSLogic FPGA armed successfully");
        Ok(())
    }

    /// Execute a complete capture according to `plan`, returning a finalized `CaptureStore`.
    pub async fn run_capture(&mut self, plan: &DsLogicCapturePlan) -> Result<CaptureStore> {
        self.run_capture_with_control(plan, None, None, None).await
    }

    /// Execute a capture with optional real-time `live_store` streaming, cooperative cancellation,
    /// and periodic progress callbacks.
    pub async fn run_capture_with_control(
        &mut self,
        plan: &DsLogicCapturePlan,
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
        let emit_progress = |phase: &str,
                             samples_captured: u64,
                             target_samples: u64,
                             stats: CaptureStorageStats| {
            if let Some(cb) = &on_progress {
                let pct = if plan.continuous {
                    0
                } else {
                    (samples_captured.min(target_samples) * 100)
                        .checked_div(target_samples)
                        .map(|v| v.min(100) as u8)
                        .unwrap_or(0)
                };
                cb(CaptureProgress {
                    phase: phase.to_string(),
                    sample_rate: plan.sample_rate,
                    samples_captured,
                    target_samples: if plan.continuous { 0 } else { target_samples },
                    percent: pct,
                    continuous: plan.continuous,
                    memory_bytes: stats.ram_bytes,
                    memory_limit_bytes: mem_limit_bytes,
                    disk_bytes: stats.disk_bytes,
                    compression_ratio: stats.compression_ratio,
                });
            }
        };

        emit_progress("arming", 0, plan.actual_samples, CaptureStorageStats::default());

        // 1. Apply logic threshold voltage DAC code.
        self.wr_reg(VTH_ADDR, plan.vth_dac).await?;

        // 2. Stop any prior GPIF acquisition cleanly.
        self.ctl_wr(DSL_CTL_STOP, 0, &[]).await?;

        // 3. Arm FPGA with capture settings and triggers.
        self.arm_fpga(&plan.setting).await?;

        // 4. Pre-submit Bulk IN transfer ring on EP 0x86 BEFORE `DSL_CTL_START`:
        //    Transfer #0 is the 512-byte `ds_trigger_pos` header;
        //    Transfers #1..=N are `LA_CROSS_DATA` sample buffers.
        self.transport.submit_bulk_in(HEADER_SIZE_USB2);
        for _ in 0..plan.num_transfers {
            self.transport.submit_bulk_in(plan.transfer_size);
        }

        // 5. Start hardware acquisition!
        if let Err(e) = self.ctl_wr(DSL_CTL_START, 0, &[]).await {
            self.abort_and_drain().await;
            return Err(e);
        }

        let has_trigger = (plan.setting.mode & (1 << TRIG_EN_BIT)) != 0;
        // In Buffer Mode, the FPGA fills SDRAM for the entire capture duration before sending
        // the 512-byte `ds_trigger_pos` header, so header timeout must include expected fill time.
        let expected_fill_ms = if plan.stream {
            0
        } else {
            ((plan.actual_samples as u128 * 1_000) / (plan.sample_rate.max(1) as u128)) as u64
        };
        let initial_phase = if has_trigger {
            "waiting_trigger"
        } else if !plan.stream {
            "acquiring"
        } else {
            "waiting_trigger"
        };
        emit_progress(initial_phase, 0, plan.actual_samples, CaptureStorageStats::default());

        // 6. Wait for the 512-byte `ds_trigger_pos` header (poll in 100ms slices when cancellable
        //    or when emitting acquiring progress for multi-second Buffer captures).
        //    `None` waits until the capture is cancelled or the transport fails. Without a
        //    trigger there is nothing to wait for, so a silent device still times out then.
        let header_timeout = match trigger_wait_limit(plan.trigger_timeout_ms) {
            None if has_trigger => None,
            limit => Some(
                limit
                    .unwrap_or(Duration::from_millis(DEFAULT_TRIGGER_TIMEOUT_MS))
                    .saturating_add(Duration::from_millis(expected_fill_ms)),
            ),
        };
        let hdr_start = Instant::now();
        let mut last_wait_emit = Instant::now();
        let poll_slices = cancel.is_some()
            || header_timeout.is_none()
            || (!plan.stream && expected_fill_ms >= 250 && on_progress.is_some());
        let hdr_bytes = loop {
            if is_cancelled() {
                self.abort_and_drain().await;
                return Err(DriverError::Hardware("Capture cancelled by user".into()));
            }
            let remaining_wait =
                header_timeout.map_or(Duration::MAX, |t| t.saturating_sub(hdr_start.elapsed()));
            let slice_timeout = if poll_slices {
                Duration::from_millis(100).min(remaining_wait)
            } else {
                remaining_wait
            };
            match self
                .transport
                .next_bulk_in(slice_timeout.max(Duration::from_millis(1)))
                .await
            {
                BulkInEvent::Data(buf) => break buf,
                BulkInEvent::Timeout => {
                    if let Some(limit) =
                        header_timeout.filter(|t| !poll_slices || hdr_start.elapsed() >= *t)
                    {
                        self.abort_and_drain().await;
                        return Err(DriverError::Hardware(format!(
                            "DSLogic timed out after {} ms waiting for trigger/capture header",
                            limit.as_millis()
                        )));
                    }
                    if !plan.stream
                        && !has_trigger
                        && expected_fill_ms > 0
                        && last_wait_emit.elapsed() >= Duration::from_millis(100)
                    {
                        let elapsed_ms = hdr_start.elapsed().as_millis() as u64;
                        let est_samples = ((elapsed_ms.min(expected_fill_ms) as u128
                            * plan.actual_samples as u128)
                            / expected_fill_ms as u128) as u64;
                        emit_progress(
                            "acquiring",
                            est_samples.min(plan.actual_samples),
                            plan.actual_samples,
                            CaptureStorageStats::default(),
                        );
                        last_wait_emit = Instant::now();
                    }
                }
                BulkInEvent::Error(e) | BulkInEvent::Disconnected(e) => {
                    self.abort_and_drain().await;
                    return Err(DriverError::Hardware(format!(
                        "DSLogic Bulk IN header transfer failed: {e}"
                    )));
                }
            }
        };

        let header = match TriggerPosHeader::parse(&hdr_bytes) {
            Ok(h) => h,
            Err(e) => {
                self.abort_and_drain().await;
                return Err(e);
            }
        };

        let (target_samples, target_bytes) = if plan.stream {
            (plan.actual_samples, plan.actual_bytes)
        } else {
            match header.adjusted_buffer_counts(plan.actual_samples, plan.enabled_channels.len()) {
                Ok((samples, bytes)) => (samples, bytes),
                Err(e) => {
                    self.abort_and_drain().await;
                    return Err(e);
                }
            }
        };

        let channels: Vec<ChannelInfo> = plan
            .enabled_channels
            .iter()
            .enumerate()
            .map(|(logical_idx, &hw_ch)| ChannelInfo::new(logical_idx, format!("D{hw_ch}")))
            .collect();
        let mut fresh_store = CaptureStore::new(plan.sample_rate, channels)?;
        // Pre-allocate at most one 1 MiB chunk per channel so long-duration/continuous streams
        // never reserve multi-gigabyte heaps upfront.
        fresh_store.try_reserve_samples(target_samples.min((BITPLANE_CHUNK_WORDS as u64) * 64))?;
        if header.trigger_hit() {
            // `real_pos` comes straight off the wire; never publish a trigger marker that
            // points outside the capture it belongs to.
            let real_pos = header.real_pos as u64;
            if real_pos < target_samples {
                fresh_store.set_trigger_sample(Some(real_pos));
            } else {
                warn!(
                    real_pos,
                    target_samples,
                    "DSLogic trigger header reported a trigger position outside the capture; ignoring it"
                );
                self.capture_warnings.push(format!(
                    "The device reported a trigger position ({real_pos}) outside the \
                     {target_samples}-sample capture, so no trigger marker was recorded."
                ));
            }
        }

        // If a shared live_store was provided, publish the freshly initialized store into it
        // so the desktop viewport can query live incoming waveforms during USB streaming.
        let shared_store = if let Some(shared) = live_store {
            if let Ok(mut guard) = shared.write() {
                *guard = fresh_store;
            }
            shared
        } else {
            Arc::new(RwLock::new(fresh_store))
        };

        let mut compactor = if plan.stream && (plan.compress_stream || plan.allow_disk_spool) {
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

        let mut decoder = CrossDataStreamDecoder::new(plan.enabled_channels.len(), target_bytes);
        let phase_name = if plan.stream { "streaming" } else { "downloading" };
        let mut last_emit = Instant::now();
        let mut last_sealed_chunks = 0usize;
        emit_progress(phase_name, 0, target_samples, CaptureStorageStats::default());

        // 7. Stream `LA_CROSS_DATA` bulk IN payloads directly into planar `CaptureStore`.
        let data_timeout = Duration::from_secs(5);
        let mut idle_start = Instant::now();
        let mut stopped_early = false;
        let mut stopped_by_memory_limit = false;
        let mut stopped_by_disk_limit = false;
        // Set when the transport fails after samples have already been stored: the partial
        // capture is returned with this stop code instead of being thrown away.
        let mut fault: Option<(&'static str, String)> = None;
        let samples_stored =
            |store: &Arc<RwLock<CaptureStore>>| store.read().map(|g| g.sample_count()).unwrap_or(0);

        while !decoder.is_complete() {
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
                BulkInEvent::Data(b) => {
                    idle_start = Instant::now();
                    b
                }
                BulkInEvent::Timeout => {
                    if is_cancelled() {
                        stopped_early = true;
                        break;
                    }
                    if cancel.is_some() && idle_start.elapsed() < data_timeout {
                        continue;
                    }
                    let overflow = if plan.stream {
                        self.read_hw_status()
                            .await
                            .map(|s| (s & BM_SYS_OVERFLOW) != 0)
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    let (code, detail) = if overflow {
                        (
                            stop_reason::STREAM_OVERFLOW,
                            "DSLogic USB stream overflow (host could not keep up; lower sample rate, reduce enabled channels, or use --mode buffer)".to_string(),
                        )
                    } else {
                        (
                            stop_reason::USB_TIMEOUT,
                            format!(
                                "DSLogic data transfer timed out after receiving {}/{} bytes",
                                decoder.received_bytes(),
                                target_bytes
                            ),
                        )
                    };
                    if samples_stored(&shared_store) == 0 {
                        self.abort_and_drain().await;
                        return Err(DriverError::Hardware(detail));
                    }
                    fault = Some((code, detail));
                    break;
                }
                BulkInEvent::Error(e) => {
                    let detail = format!("DSLogic Bulk IN data transfer failed: {e}");
                    if samples_stored(&shared_store) == 0 {
                        self.abort_and_drain().await;
                        return Err(DriverError::Hardware(detail));
                    }
                    fault = Some((stop_reason::USB_ERROR, detail));
                    break;
                }
                BulkInEvent::Disconnected(e) => {
                    let detail = format!("DSLogic was disconnected during the capture: {e}");
                    if samples_stored(&shared_store) == 0 {
                        self.abort_and_drain().await;
                        return Err(DriverError::Hardware(detail));
                    }
                    fault = Some((stop_reason::DEVICE_DISCONNECTED, detail));
                    break;
                }
            };

            if plan.stream {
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
                match decoder.push_bytes_into(&mut guard, &buf) {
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
                    self.abort_and_drain().await;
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

            if last_emit.elapsed() >= Duration::from_millis(75) {
                emit_progress(phase_name, samples_now, target_samples, stats_now);
                last_emit = Instant::now();
            }

            // Re-queue buffer to keep ring saturated in continuous mode or until target_bytes is covered.
            if plan.continuous {
                while self.transport.pending_bulk_in() < plan.num_transfers {
                    self.transport.submit_bulk_in(plan.transfer_size);
                }
            } else {
                let in_flight_capacity =
                    (self.transport.pending_bulk_in() as u64) * (plan.transfer_size as u64);
                let remaining = target_bytes.saturating_sub(decoder.received_bytes());
                if remaining > in_flight_capacity {
                    self.transport.submit_bulk_in(plan.transfer_size);
                }
            }
        }

        // 8. Clean shutdown: abort or finish GPIF, drain compactor, build pyramids, return CaptureStore.
        if stopped_early || stopped_by_memory_limit || stopped_by_disk_limit || fault.is_some() {
            self.abort_and_drain().await;
        } else {
            self.finish_and_drain().await;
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
                target_samples,
                "{detail}; returning the partial capture"
            );
            self.capture_warnings.push(format!(
                "Capture ended early with {} of {} samples: {detail}.",
                final_store.sample_count(),
                if plan.continuous {
                    "an open-ended number of".to_string()
                } else {
                    target_samples.to_string()
                }
            ));
            Some(code)
        } else if stopped_by_disk_limit {
            Some(stop_reason::DISK_LIMIT)
        } else if stopped_by_memory_limit {
            Some(stop_reason::MEMORY_LIMIT)
        } else if stopped_early {
            Some(stop_reason::USER_STOPPED)
        } else if plan.continuous {
            Some(stop_reason::HARDWARE_LIMIT)
        } else if target_samples < plan.limit_samples {
            let reason = if plan.rle_mode {
                "its on-board memory filled up, because RLE could not compress these signals \
                 enough. Capture fewer samples, enable fewer channels, or use stream mode"
            } else {
                "it stopped early"
            };
            self.capture_warnings.push(format!(
                "The device stored only {target_samples} of the {} requested samples: {reason}.",
                plan.limit_samples
            ));
            Some(stop_reason::SHORT_CAPTURE)
        } else {
            None
        };
        final_store.set_stop_reason(stop_code);
        // A capture that stopped before reaching the trigger position must not keep a
        // trigger marker beyond its last sample.
        if final_store
            .trigger_sample()
            .is_some_and(|t| t >= final_store.sample_count())
        {
            final_store.set_trigger_sample(None);
            self.capture_warnings.push(
                "The capture stopped before the trigger position, so no trigger marker was recorded."
                    .to_string(),
            );
        }
        emit_progress(
            "finalizing",
            final_store.sample_count(),
            target_samples,
            final_store.storage_stats(),
        );
        final_store.build_pyramids();
        Ok(final_store)
    }

    async fn finish_and_drain(&mut self) {
        self.transport.cancel_all_bulk_in();
        while self.transport.pending_bulk_in() > 0 {
            match self.transport.next_bulk_in(Duration::from_millis(500)).await {
                BulkInEvent::Timeout => break,
                BulkInEvent::Data(_) | BulkInEvent::Error(_) | BulkInEvent::Disconnected(_) => {}
            }
        }
        let _ = self.ctl_wr(DSL_CTL_STOP, 0, &[]).await;
        let _ = self.rd_reg(HW_STATUS_ADDR).await;
    }

    async fn abort_and_drain(&mut self) {
        let _ = self.wr_reg(CTR0_ADDR, BM_FORCE_RDY).await;
        self.finish_and_drain().await;
    }
}
