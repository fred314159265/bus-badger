//! Pure-Rust driver for Cypress FX2LP / sigrok `fx2lafw` logic analyzers
//! (Saleae Logic 8ch/16ch, 24 MHz 8ch FX2LP clones, USBee AX/SX, sigrok `fx2lafw`).
//!
//! Uses `nusb 0.2` (native WinUSB / IOKit / usbfs) with zero `libusb` C dependencies,
//! automatic Intel HEX firmware discovery + upload + USB re-enumeration, real-time
//! software triggering with pre-trigger ring buffer, cooperative cancellation, and
//! SWAR-accelerated 64-sample planar block ingest directly into `CaptureStore`.

pub mod firmware;
pub mod profiles;
pub mod protocol;
pub mod usb;
#[cfg(test)]
mod sim_tests;

use async_trait::async_trait;
use bus_badger_core::CaptureStore;
use bus_badger_driver_api::{
    CaptureConfig, CaptureProgressCallback, DeviceDiagnostic, DeviceInfo, LogicDevice,
    LogicDriver, Result, UsbId,
};
use protocol::Fx2CapturePlan;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;
use std::path::Path;
use usb::{probe_fx2lafw_access, scan_fx2lafw_devices, Fx2UsbHandle};

/// Hardware driver factory for Cypress FX2LP / sigrok `fx2lafw` logic analyzers.
pub struct Fx2LafwDriver;

#[async_trait]
impl LogicDriver for Fx2LafwDriver {
    fn id(&self) -> &'static str {
        "fx2lafw"
    }

    fn name(&self) -> &'static str {
        "Cypress FX2LP / fx2lafw"
    }

    fn description(&self) -> &'static str {
        "Pure-Rust nusb driver for 8ch 24 MHz & 16ch 12 MHz FX2LP / Saleae Logic / USBee / sigrok fx2lafw analyzers"
    }

    async fn scan(&self) -> Result<Vec<DeviceInfo>> {
        scan_fx2lafw_devices().await
    }

    async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>> {
        let (handle, info) = Fx2UsbHandle::open(device_id).await?;
        Ok(Box::new(Fx2LafwDevice {
            info,
            handle: Mutex::new(handle),
        }))
    }

    async fn probe_access(&self, device: &DeviceInfo) -> DeviceDiagnostic {
        probe_fx2lafw_access(device).await
    }

    fn usb_ids(&self) -> Vec<UsbId> {
        profiles::FX2LAFW_PROFILES
            .iter()
            .map(|p| UsbId {
                vid: p.vid,
                pid: p.pid,
                label: format!("{} {}", p.vendor, p.model),
            })
            .collect()
    }
}

/// Active handle to an opened `fx2lafw` analyzer.
pub struct Fx2LafwDevice {
    info: DeviceInfo,
    handle: Mutex<Fx2UsbHandle>,
}

impl Fx2LafwDevice {
    /// Honour `options.firmware_path`: upload that image, then swap in a handle to the
    /// re-enumerated device (the handle that performed the upload is stale afterwards).
    async fn apply_firmware_option(&mut self, config: &CaptureConfig) -> Result<()> {
        let Some(fw_path) = config.options.get("firmware_path").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        let handle = self.handle.get_mut();
        let origin = handle.reenum_origin();
        let mut reconnected_info: Option<DeviceInfo> = None;
        {
            let info_slot = &mut reconnected_info;
            let origin = &origin;
            usb::reload_firmware(handle, Path::new(fw_path), move || async move {
                let (fresh, info) = Fx2UsbHandle::reconnect_after_upload(origin, fw_path).await?;
                *info_slot = Some(info);
                Ok(fresh)
            })
            .await?;
        }
        if let Some(info) = reconnected_info {
            // The USB address (and so the device id) changes across re-enumeration.
            self.info = info;
        }
        Ok(())
    }
}

#[async_trait]
impl LogicDevice for Fx2LafwDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    async fn capture(&mut self, config: &CaptureConfig) -> Result<CaptureStore> {
        self.apply_firmware_option(config).await?;
        let mut handle = self.handle.lock().await;
        let plan = Fx2CapturePlan::build(handle.profile(), config)?;
        handle.run_capture(&plan).await
    }

    async fn capture_streaming(
        &mut self,
        config: &CaptureConfig,
        live_store: Option<Arc<RwLock<CaptureStore>>>,
        cancel: Arc<AtomicBool>,
        on_progress: Option<CaptureProgressCallback>,
    ) -> Result<CaptureStore> {
        self.apply_firmware_option(config).await?;
        let mut handle = self.handle.lock().await;
        let plan = Fx2CapturePlan::build(handle.profile(), config)?;
        handle
            .run_capture_with_control(&plan, live_store, Some(cancel), on_progress)
            .await
    }

    fn take_capture_warnings(&mut self) -> Vec<String> {
        self.handle.get_mut().take_capture_warnings()
    }
}
