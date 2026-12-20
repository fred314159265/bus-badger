//! Cross-platform `nusb` helpers shared by USB logic analyzer drivers.

use nusb::{Device, Error, ErrorKind, Interface};
use std::future::Future;
use std::time::Duration;
use tracing::debug;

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
