pub mod demo;
pub mod dslogic;
pub mod fx2lafw;
pub mod udev;
pub(crate) mod usb_common;

use bus_badger_driver_api::DriverRegistry;

/// Build a `DriverRegistry` populated with all built-in Bus Badger drivers.
pub fn default_registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry.register(demo::DemoDriver);
    registry.register(dslogic::DsLogicDriver);
    registry.register(fx2lafw::Fx2LafwDriver);
    registry
}
