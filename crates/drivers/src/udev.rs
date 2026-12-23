//! Linux udev rules for every USB analyzer the built-in drivers can open.
//!
//! The rules are generated from the drivers' own VID/PID tables (via
//! [`LogicDriver::usb_ids`](bus_badger_driver_api::LogicDriver::usb_ids)), so a newly
//! supported device cannot be forgotten. `packaging/linux/60-bus-badger.rules` is the
//! checked-in copy of [`udev_rules`]; a test fails if the two drift apart.

use crate::default_registry;
use bus_badger_driver_api::UsbId;

/// File name the rules must be installed under. The `60-` prefix orders them before
/// systemd's `73-seat-late.rules`, which is what turns the `uaccess` tag into an ACL.
pub const UDEV_RULES_FILENAME: &str = "60-bus-badger.rules";

/// Directory the rules are installed into on a typical Linux system.
pub const UDEV_RULES_DIR: &str = "/etc/udev/rules.d";

/// Shell command that installs the rules and applies them to already-attached devices.
pub fn udev_install_command() -> &'static str {
    crate::usb_common::LINUX_UDEV_INSTALL_COMMAND
}

/// USB ids of every analyzer the built-in drivers support, sorted by vendor/product.
pub fn supported_usb_ids() -> Vec<UsbId> {
    default_registry().usb_ids()
}

/// Render udev rules granting the logged-in user access to `ids`.
pub fn render_udev_rules(ids: &[UsbId]) -> String {
    let mut out = String::new();
    out.push_str("# Bus Badger - USB access for supported logic analyzers.\n");
    out.push_str("#\n");
    out.push_str("# GENERATED FILE: produced by `bus-badger-cli doctor --print-udev-rules` from the\n");
    out.push_str("# drivers' VID/PID tables. Do not edit by hand; regenerate it instead.\n");
    out.push_str("#\n");
    out.push_str("# Install:\n");
    out.push_str(&format!("#   {}\n", udev_install_command()));
    out.push_str("# then unplug and replug the analyzer.\n");
    out.push_str("#\n");
    out.push_str("# TAG+=\"uaccess\" grants access to the user logged in at the local seat (via\n");
    out.push_str("# systemd-logind) instead of making the device world-writable. It must be applied\n");
    out.push_str("# before 73-seat-late.rules, so keep the 60- file name prefix. On a system without\n");
    out.push_str("# logind, or for SSH/headless use, add GROUP=\"plugdev\", MODE=\"0660\" to each rule\n");
    out.push_str("# in a local override file instead.\n");
    out.push('\n');
    for id in ids {
        out.push_str(&format!("# {}\n", id.label));
        out.push_str(&format!(
            "SUBSYSTEM==\"usb\", ATTR{{idVendor}}==\"{:04x}\", ATTR{{idProduct}}==\"{:04x}\", TAG+=\"uaccess\"\n",
            id.vid, id.pid
        ));
    }
    out
}

/// The udev rules for every supported analyzer (the content of
/// `packaging/linux/60-bus-badger.rules`).
pub fn udev_rules() -> String {
    render_udev_rules(&supported_usb_ids())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dslogic::profiles::DSLOGIC_PROFILES;
    use crate::fx2lafw::profiles::FX2LAFW_PROFILES;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn packaged_rules_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/linux")
            .join(UDEV_RULES_FILENAME)
    }

    /// Parse `(vid, pid)` out of every rule line, independently of the generator.
    fn ids_in_rules(text: &str) -> BTreeSet<(u16, u16)> {
        let attr = |line: &str, key: &str| -> Option<u16> {
            let start = line.find(key)? + key.len();
            let rest = &line[start..];
            let rest = rest.strip_prefix("==\"")?;
            u16::from_str_radix(&rest[..rest.find('"')?], 16).ok()
        };
        text.lines()
            .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
            .map(|l| {
                (
                    attr(l, "ATTR{idVendor}").unwrap_or_else(|| panic!("no idVendor in: {l}")),
                    attr(l, "ATTR{idProduct}").unwrap_or_else(|| panic!("no idProduct in: {l}")),
                )
            })
            .collect()
    }

    #[test]
    fn packaged_udev_rules_match_the_driver_vid_pid_tables() {
        let path = packaged_rules_path();
        // `packaging/.gitattributes` pins the file to LF; normalising here as well keeps the
        // comparison about content even in a checkout that converted line endings anyway.
        let packaged = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
            .replace("\r\n", "\n");

        // 1. Byte-for-byte equal to what the CLI prints.
        assert_eq!(
            packaged,
            udev_rules(),
            "{} is out of date; regenerate it with \
             `cargo run -p bus-badger-cli -- doctor --print-udev-rules > packaging/linux/{UDEV_RULES_FILENAME}`",
            path.display()
        );

        // 2. Independently of the generator: exactly the ids in the two profile tables.
        let expected: BTreeSet<(u16, u16)> = DSLOGIC_PROFILES
            .iter()
            .map(|p| (p.vid, p.pid))
            .chain(FX2LAFW_PROFILES.iter().map(|p| (p.vid, p.pid)))
            .collect();
        assert!(!expected.is_empty());
        assert_eq!(ids_in_rules(&packaged), expected);
    }

    #[test]
    fn rules_use_uaccess_and_never_world_writable_modes() {
        let rules = udev_rules();
        let rule_lines: Vec<&str> = rules
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .collect();
        assert_eq!(
            rule_lines.len(),
            DSLOGIC_PROFILES.len() + FX2LAFW_PROFILES.len(),
            "one rule per supported VID/PID"
        );
        for line in rule_lines {
            assert!(line.starts_with("SUBSYSTEM==\"usb\", ATTR{idVendor}==\""), "{line}");
            assert!(line.ends_with("TAG+=\"uaccess\""), "{line}");
            assert!(!line.contains("MODE"), "{line}");
        }
        assert!(!rules.contains("0666"));
        // udev matches hex ids in lower case.
        assert!(rules.contains("ATTR{idVendor}==\"2a0e\", ATTR{idProduct}==\"0029\""));
        assert!(rules.contains("ATTR{idVendor}==\"1d50\", ATTR{idProduct}==\"608c\""));
        assert!(udev_install_command().contains(&format!("{UDEV_RULES_DIR}/{UDEV_RULES_FILENAME}")));
    }

    #[test]
    fn a_new_profile_changes_the_generated_rules() {
        let mut ids = supported_usb_ids();
        let before = render_udev_rules(&ids);
        ids.push(UsbId {
            vid: 0xABCD,
            pid: 0x1234,
            label: "Hypothetical analyzer".into(),
        });
        let after = render_udev_rules(&ids);
        assert_ne!(before, after);
        assert!(after.contains("ATTR{idVendor}==\"abcd\", ATTR{idProduct}==\"1234\""));
    }
}
