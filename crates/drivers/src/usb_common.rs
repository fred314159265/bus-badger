//! Cross-platform `nusb` helpers shared by USB logic analyzer drivers.

use bus_badger_driver_api::{AccessStatus, CaptureConfig, DriverError};
use nusb::{Device, Error, ErrorKind, Interface};
use std::future::Future;
use std::time::Duration;
use tracing::debug;

/// How long a capture waits for its trigger unless the option `trigger_timeout_ms` says
/// otherwise.
pub(crate) const DEFAULT_TRIGGER_TIMEOUT_MS: u64 = 30_000;

/// The driver option `trigger_timeout_ms`: a non-negative JSON integer. Any other JSON type
/// (including a string) counts as not set.
pub(crate) fn trigger_timeout_option(config: &CaptureConfig) -> u64 {
    config
        .options
        .get("trigger_timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_TRIGGER_TIMEOUT_MS)
}

/// The wait that `trigger_timeout_ms` stands for: `0` is no limit (`None`, wait until the
/// capture is cancelled), anything else at least one second.
pub(crate) fn trigger_wait_limit(trigger_timeout_ms: u64) -> Option<Duration> {
    (trigger_timeout_ms != 0).then(|| Duration::from_millis(trigger_timeout_ms.max(1_000)))
}

/// macOS `kIOReturnExclusiveAccess`: another client holds the device open exclusively.
/// IOKit reports it for a device-level open, which `nusb` surfaces as `ErrorKind::Other`.
const MACOS_EXCLUSIVE_ACCESS: u32 = 0xE000_02C5;
/// Windows `ERROR_ACCESS_DENIED`: `CreateFile` on a WinUSB device another process has open.
const WINDOWS_ACCESS_DENIED: u32 = 5;
/// Linux `EBUSY`.
const LINUX_EBUSY: u32 = 16;

/// The device a USB access message is about.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UsbTarget<'a> {
    /// Human-readable product name, e.g. `"DSLogic U2Basic"`.
    pub label: &'a str,
    pub vid: u16,
    pub pid: u16,
}

/// Classify a `nusb` open/claim failure from its structured kind and raw OS error code.
///
/// `os` is `std::env::consts::OS`; it is a parameter so every platform's mapping is
/// unit-tested on any host.
pub(crate) fn classify_usb_error(kind: ErrorKind, os_error: Option<u32>, os: &str) -> AccessStatus {
    match kind {
        ErrorKind::PermissionDenied => AccessStatus::PermissionDenied,
        ErrorKind::Busy => AccessStatus::Busy,
        // `nusb` returns Unsupported from the WinUSB backend when the device is bound to
        // anything other than WinUSB (libusbK, libusb-win32, a vendor driver).
        ErrorKind::Unsupported if os == "windows" => AccessStatus::WrongOsDriver,
        ErrorKind::Other => match (os, os_error) {
            ("macos", Some(MACOS_EXCLUSIVE_ACCESS)) => AccessStatus::Busy,
            ("windows", Some(WINDOWS_ACCESS_DENIED)) => AccessStatus::Busy,
            ("linux", Some(LINUX_EBUSY)) => AccessStatus::Busy,
            _ => AccessStatus::Other,
        },
        _ => AccessStatus::Other,
    }
}

/// Classify the Windows driver service bound to a device (`nusb::DeviceInfo::driver()`).
/// Returns `None` when the binding is usable (WinUSB, or `usbccgp` for composite parents).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn classify_windows_driver(driver: Option<&str>) -> Option<String> {
    match driver {
        Some(name)
            if name.eq_ignore_ascii_case("winusb") || name.eq_ignore_ascii_case("usbccgp") =>
        {
            None
        }
        Some(name) => Some(format!("Windows has the '{name}' driver bound to it instead of WinUSB")),
        None => Some("Windows has no driver bound to it".to_string()),
    }
}

/// Exact commands that install the Bus Badger udev rules on Linux.
pub(crate) const LINUX_UDEV_INSTALL_COMMAND: &str = "bus-badger-cli doctor --print-udev-rules | sudo tee /etc/udev/rules.d/60-bus-badger.rules >/dev/null && sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=usb";

/// The one action that resolves `status` for `target` on operating system `os`.
pub(crate) fn access_fix(status: AccessStatus, target: UsbTarget<'_>, os: &str) -> String {
    let (vid, pid) = (target.vid, target.pid);
    match status {
        AccessStatus::Ok => String::new(),
        AccessStatus::PermissionDenied => match os {
            "linux" => format!(
                "Install the udev rules, then unplug and replug the analyzer: `{LINUX_UDEV_INSTALL_COMMAND}`"
            ),
            "windows" => format!(
                "Run Bus Badger as a user allowed to open USB device {vid:04X}:{pid:04X}, or rebind WinUSB to it with Zadig (https://zadig.akeo.ie)."
            ),
            _ => format!(
                "Run Bus Badger as a user allowed to open USB device {vid:04X}:{pid:04X}."
            ),
        },
        AccessStatus::Busy => "Close the other program that has the analyzer open (DSView, PulseView, sigrok-cli, another Bus Badger window or MCP server), then retry; unplug and replug it if nothing else is running.".to_string(),
        AccessStatus::WrongOsDriver => format!(
            "Bind WinUSB to it with Zadig (https://zadig.akeo.ie): Options > List All Devices, select the device with USB ID {vid:04X} {pid:04X}, choose WinUSB, click Replace Driver."
        ),
        AccessStatus::FirmwareMissing => "Install the firmware this analyzer needs (`bus-badger-cli firmware install`).".to_string(),
        AccessStatus::Other => "Unplug and replug the analyzer on a different USB port or cable; if it still fails, attach the output of `bus-badger-cli doctor --bundle doctor.zip` to a bug report.".to_string(),
    }
}

/// One sentence saying what went wrong, without the fix.
pub(crate) fn access_message(
    status: AccessStatus,
    target: UsbTarget<'_>,
    stage: &str,
    cause: &dyn std::fmt::Display,
) -> String {
    let (label, vid, pid) = (target.label, target.vid, target.pid);
    let what = match status {
        AccessStatus::PermissionDenied => "this user is not allowed to access the USB device",
        AccessStatus::Busy => "it is in use by another program or driver",
        AccessStatus::WrongOsDriver => "the wrong OS driver is bound to it",
        AccessStatus::FirmwareMissing => "its firmware is not available",
        AccessStatus::Ok | AccessStatus::Other => "the USB device could not be accessed",
    };
    format!("Cannot {stage} {label} ({vid:04X}:{pid:04X}): {what} ({cause}).")
}

/// Build the classified [`DriverError::DeviceAccess`] for a failed `nusb` open or claim.
pub(crate) fn usb_access_error(target: UsbTarget<'_>, stage: &str, err: &Error) -> DriverError {
    let os = std::env::consts::OS;
    let status = classify_usb_error(err.kind(), err.os_error(), os);
    DriverError::DeviceAccess {
        status,
        message: access_message(status, target, stage, err),
        fix: access_fix(status, target, os),
    }
}

/// On Windows, report a device that is bound to something other than WinUSB before even
/// trying to open it (the open would fail with a less specific error). Always `None` on
/// other operating systems, where no driver binding is needed.
pub(crate) fn os_driver_problem(
    usb_dev: &nusb::DeviceInfo,
    target: UsbTarget<'_>,
) -> Option<ProbeFailure> {
    #[cfg(target_os = "windows")]
    {
        let problem = classify_windows_driver(usb_dev.driver())?;
        let status = AccessStatus::WrongOsDriver;
        Some((
            status,
            access_message(status, target, "open", &problem),
            access_fix(status, target, "windows"),
        ))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (usb_dev, target);
        None
    }
}

/// Outcome of [`probe_usb_access`]: `Ok(())` or the classified failure with its message and fix.
pub(crate) type ProbeFailure = (AccessStatus, String, String);

/// Non-destructive access probe: open the device, claim `interface_number`, release both.
///
/// Sends no vendor requests, uploads nothing and starts nothing. Like a real open, it may
/// issue a standard `SET_CONFIGURATION` when the OS left the device unconfigured (macOS).
pub(crate) async fn probe_usb_access(
    usb_dev: &nusb::DeviceInfo,
    interface_number: u8,
    target: UsbTarget<'_>,
) -> Result<(), ProbeFailure> {
    let os = std::env::consts::OS;
    if let Some(failure) = os_driver_problem(usb_dev, target) {
        return Err(failure);
    }
    let failure = |stage: &str, err: &Error| {
        let status = classify_usb_error(err.kind(), err.os_error(), os);
        (
            status,
            access_message(status, target, stage, err),
            access_fix(status, target, os),
        )
    };
    let device = usb_dev.open().await.map_err(|e| failure("open", &e))?;
    let interface = claim_usb_interface(&device, interface_number)
        .await
        .map_err(|e| failure("claim", &e))?;
    drop(interface);
    drop(device);
    Ok(())
}

const CLAIM_RETRY_ATTEMPTS: usize = 10;
const CLAIM_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Pick the USB configuration value that advertises `interface_number`,
/// falling back to the first advertised configuration or `1`.
fn preferred_configuration_value(device: &Device, interface_number: u8) -> u8 {
    device
        .configurations()
        .find(|cfg| {
            cfg.interfaces()
                .any(|iface| iface.interface_number() == interface_number)
        })
        .or_else(|| device.configurations().next())
        .map(|cfg| cfg.configuration_value())
        .unwrap_or(1)
}

/// Generic configuration + interface claim state machine so the macOS IOKit
/// unconfigured-device fallback and retry behavior is directly unit-testable.
#[allow(clippy::too_many_arguments)]
async fn claim_interface_with_config_fallback<
    T,
    E,
    FHasCfg,
    FSetCfg,
    FutSet,
    FClaim,
    FutClaim,
    FIsNotFound,
    FIsUnsupported,
    FSleep,
    FutSleep,
>(
    config_value: u8,
    retry_attempts: usize,
    has_active_config: FHasCfg,
    mut set_configuration: FSetCfg,
    mut claim_interface: FClaim,
    is_not_found: FIsNotFound,
    is_unsupported: FIsUnsupported,
    mut sleep_between_retries: FSleep,
) -> Result<T, E>
where
    FHasCfg: FnOnce() -> bool,
    FSetCfg: FnMut(u8) -> FutSet,
    FutSet: Future<Output = Result<(), E>>,
    FClaim: FnMut() -> FutClaim,
    FutClaim: Future<Output = Result<T, E>>,
    FIsNotFound: Fn(&E) -> bool,
    FIsUnsupported: Fn(&E) -> bool,
    FSleep: FnMut() -> FutSleep,
    FutSleep: Future<Output = ()>,
{
    let attempts = retry_attempts.max(1);

    if !has_active_config() {
        match set_configuration(config_value).await {
            Ok(()) => {
                for attempt in 0..attempts {
                    match claim_interface().await {
                        Ok(iface) => return Ok(iface),
                        Err(err) if is_not_found(&err) && attempt + 1 < attempts => {
                            sleep_between_retries().await;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(err) if is_unsupported(&err) => {}
            Err(err) => return Err(err),
        }
    }

    match claim_interface().await {
        Ok(iface) => Ok(iface),
        Err(err) if is_not_found(&err) => match set_configuration(config_value).await {
            Ok(()) => {
                for attempt in 0..attempts {
                    match claim_interface().await {
                        Ok(iface) => return Ok(iface),
                        Err(retry_err) if is_not_found(&retry_err) && attempt + 1 < attempts => {
                            sleep_between_retries().await;
                        }
                        Err(retry_err) => return Err(retry_err),
                    }
                }
                claim_interface().await
            }
            Err(set_err) if is_unsupported(&set_err) => Err(err),
            Err(set_err) => Err(set_err),
        },
        Err(err) => Err(err),
    }
}

/// Ensure the device has an active USB configuration and claim `interface_number`.
///
/// On macOS, IOKit does not automatically send `SET_CONFIGURATION` for vendor-class
/// (`bDeviceClass = 0xFF`) devices without a matching kernel driver, leaving the
/// device unconfigured (`bConfigurationValue = 0`) with no `IOUSBInterface` nubs in
/// the IORegistry — which causes `claim_interface(0)` to fail with `NotFound`
/// (`"interface not found"`).
///
/// Even if a device's firmware reports `bConfigurationValue != 0` to `GET_CONFIGURATION`
/// without IOKit having instantiated its interface nubs, falling back to
/// `set_configuration` on `ErrorKind::NotFound` ensures IOKit creates the interfaces.
///
/// On Windows, WinUSB manages device configuration and returns `ErrorKind::Unsupported`
/// from `set_configuration`, so Windows calls `claim_interface` directly.
pub async fn claim_usb_interface(
    device: &Device,
    interface_number: u8,
) -> Result<Interface, Error> {
    if cfg!(target_os = "windows") {
        return device.claim_interface(interface_number).await;
    }

    let config_value = preferred_configuration_value(device, interface_number);
    claim_interface_with_config_fallback(
        config_value,
        CLAIM_RETRY_ATTEMPTS,
        || device.active_configuration().is_ok(),
        |cfg| async move {
            debug!(
                config_value = cfg,
                interface_number,
                "Setting USB configuration before claiming interface"
            );
            device.set_configuration(cfg).await
        },
        || async move { device.claim_interface(interface_number).await },
        |err| err.kind() == ErrorKind::NotFound,
        |err| err.kind() == ErrorKind::Unsupported,
        || tokio::time::sleep(CLAIM_RETRY_DELAY),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    const DSL: UsbTarget<'static> = UsbTarget {
        label: "DSLogic U2Basic",
        vid: 0x2A0E,
        pid: 0x0029,
    };

    #[test]
    fn usb_errors_are_classified_from_structured_kind_and_os_code_per_platform() {
        use AccessStatus::*;
        for os in ["linux", "macos", "windows"] {
            assert_eq!(classify_usb_error(ErrorKind::PermissionDenied, Some(13), os), PermissionDenied);
            assert_eq!(classify_usb_error(ErrorKind::Busy, None, os), Busy);
            assert_eq!(classify_usb_error(ErrorKind::NotFound, None, os), Other);
            assert_eq!(classify_usb_error(ErrorKind::Disconnected, None, os), Other);
            assert_eq!(classify_usb_error(ErrorKind::Other, None, os), Other);
        }
        // A non-WinUSB binding is only meaningful on Windows.
        assert_eq!(classify_usb_error(ErrorKind::Unsupported, None, "windows"), WrongOsDriver);
        assert_eq!(classify_usb_error(ErrorKind::Unsupported, None, "linux"), Other);
        assert_eq!(classify_usb_error(ErrorKind::Unsupported, None, "macos"), Other);
        // Uncategorised errors are refined by the raw OS code of *that* platform only.
        assert_eq!(classify_usb_error(ErrorKind::Other, Some(0xE000_02C5), "macos"), Busy);
        assert_eq!(classify_usb_error(ErrorKind::Other, Some(0xE000_02C5), "linux"), Other);
        assert_eq!(classify_usb_error(ErrorKind::Other, Some(5), "windows"), Busy);
        assert_eq!(classify_usb_error(ErrorKind::Other, Some(5), "macos"), Other);
        assert_eq!(classify_usb_error(ErrorKind::Other, Some(16), "linux"), Busy);
        assert_eq!(classify_usb_error(ErrorKind::Other, Some(16), "windows"), Other);
    }

    #[test]
    fn windows_driver_binding_is_classified_from_the_service_name() {
        assert_eq!(classify_windows_driver(Some("WinUSB")), None);
        assert_eq!(classify_windows_driver(Some("WINUSB")), None);
        assert_eq!(classify_windows_driver(Some("usbccgp")), None);
        assert!(classify_windows_driver(Some("libusbK")).unwrap().contains("'libusbK'"));
        assert!(classify_windows_driver(Some("libusb0")).unwrap().contains("instead of WinUSB"));
        assert!(classify_windows_driver(None).unwrap().contains("no driver"));
    }

    #[test]
    fn every_failure_class_gets_its_own_specific_fix() {
        use AccessStatus::*;
        // Linux permission denied: the exact install commands, with uaccess-era paths.
        let fix = access_fix(PermissionDenied, DSL, "linux");
        assert!(fix.contains("bus-badger-cli doctor --print-udev-rules"), "{fix}");
        assert!(fix.contains("sudo tee /etc/udev/rules.d/60-bus-badger.rules"), "{fix}");
        assert!(fix.contains("udevadm control --reload-rules"), "{fix}");
        assert!(fix.contains("udevadm trigger"), "{fix}");
        assert!(!fix.contains("0666"), "{fix}");

        // The fix follows the class, not the OS: a busy device on Windows is not told to
        // run Zadig, and a wrong driver is not told to close another program.
        for os in ["linux", "macos", "windows"] {
            let busy = access_fix(Busy, DSL, os);
            assert!(busy.contains("Close the other program"), "{busy}");
            assert!(!busy.contains("Zadig") && !busy.contains("udev"), "{busy}");
        }
        let wrong = access_fix(WrongOsDriver, DSL, "windows");
        assert!(wrong.contains("Zadig") && wrong.contains("2A0E 0029"), "{wrong}");
        assert!(!wrong.contains("Close the other program"), "{wrong}");

        // All five failing classes produce distinct, non-empty text on every OS.
        for os in ["linux", "macos", "windows"] {
            let fixes: Vec<String> = [PermissionDenied, Busy, WrongOsDriver, FirmwareMissing, Other]
                .into_iter()
                .map(|st| access_fix(st, DSL, os))
                .collect();
            for (i, a) in fixes.iter().enumerate() {
                assert!(!a.is_empty());
                for b in &fixes[i + 1..] {
                    assert_ne!(a, b, "two classes share a fix on {os}");
                }
            }
        }

        let msg = access_message(Busy, DSL, "claim", &"interface is busy");
        assert_eq!(
            msg,
            "Cannot claim DSLogic U2Basic (2A0E:0029): it is in use by another program or driver (interface is busy)."
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FakeErr {
        NotFound,
        Unsupported,
        Busy,
    }

    #[tokio::test]
    async fn already_configured_claims_directly_without_set_configuration() {
        let set_calls = RefCell::new(Vec::new());
        let claim_calls = RefCell::new(0usize);

        let res = claim_interface_with_config_fallback(
            1,
            5,
            || true,
            |cfg| {
                set_calls.borrow_mut().push(cfg);
                async { Ok(()) }
            },
            || {
                *claim_calls.borrow_mut() += 1;
                async { Ok::<_, FakeErr>("iface0") }
            },
            |e| *e == FakeErr::NotFound,
            |e| *e == FakeErr::Unsupported,
            || async {},
        )
        .await;

        assert_eq!(res, Ok("iface0"));
        assert!(set_calls.borrow().is_empty());
        assert_eq!(*claim_calls.borrow(), 1);
    }

    #[tokio::test]
    async fn unconfigured_macos_device_sets_configuration_and_retries_until_interface_ready() {
        let set_calls = RefCell::new(Vec::new());
        let sleeps = RefCell::new(0usize);
        let claim_results = RefCell::new(VecDeque::from([
            Err(FakeErr::NotFound),
            Err(FakeErr::NotFound),
            Ok("iface0"),
        ]));

        let res = claim_interface_with_config_fallback(
            1,
            5,
            || false,
            |cfg| {
                set_calls.borrow_mut().push(cfg);
                async { Ok(()) }
            },
            || {
                let next = claim_results.borrow_mut().pop_front().unwrap();
                async move { next }
            },
            |e| *e == FakeErr::NotFound,
            |e| *e == FakeErr::Unsupported,
            || {
                *sleeps.borrow_mut() += 1;
                async {}
            },
        )
        .await;

        assert_eq!(res, Ok("iface0"));
        assert_eq!(*set_calls.borrow(), vec![1]);
        assert_eq!(*sleeps.borrow(), 2);
    }

    #[tokio::test]
    async fn active_config_reported_but_interface_missing_triggers_set_configuration_fallback() {
        let set_calls = RefCell::new(Vec::new());
        let claim_results = RefCell::new(VecDeque::from([
            Err(FakeErr::NotFound),
            Err(FakeErr::NotFound),
            Ok("iface0"),
        ]));

        let res = claim_interface_with_config_fallback(
            2,
            4,
            || true,
            |cfg| {
                set_calls.borrow_mut().push(cfg);
                async { Ok(()) }
            },
            || {
                let next = claim_results.borrow_mut().pop_front().unwrap();
                async move { next }
            },
            |e| *e == FakeErr::NotFound,
            |e| *e == FakeErr::Unsupported,
            || async {},
        )
        .await;

        assert_eq!(res, Ok("iface0"));
        assert_eq!(*set_calls.borrow(), vec![2]);
    }

    #[tokio::test]
    async fn exclusive_access_error_from_set_configuration_is_surfaced() {
        let res = claim_interface_with_config_fallback::<&str, _, _, _, _, _, _, _, _, _, _>(
            1,
            3,
            || false,
            |_| async { Err(FakeErr::Busy) },
            || async { Ok("iface0") },
            |e| *e == FakeErr::NotFound,
            |e| *e == FakeErr::Unsupported,
            || async {},
        )
        .await;

        assert_eq!(res, Err(FakeErr::Busy));
    }

    #[tokio::test]
    async fn unsupported_set_configuration_falls_back_to_original_not_found() {
        let res = claim_interface_with_config_fallback::<&str, _, _, _, _, _, _, _, _, _, _>(
            1,
            3,
            || true,
            |_| async { Err(FakeErr::Unsupported) },
            || async { Err(FakeErr::NotFound) },
            |e| *e == FakeErr::NotFound,
            |e| *e == FakeErr::Unsupported,
            || async {},
        )
        .await;

        assert_eq!(res, Err(FakeErr::NotFound));
    }
}
