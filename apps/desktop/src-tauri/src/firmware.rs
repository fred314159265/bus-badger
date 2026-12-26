//! Installing the firmware FX2-based analyzers need.

use crate::log::{append_desktop_log, log_err};
use std::path::Path;

#[tauri::command]
pub(crate) fn get_fx2_firmware_status() -> bus_badger_drivers::fx2lafw::firmware::Fx2FirmwareStatus {
    bus_badger_drivers::fx2lafw::firmware::fx2lafw_firmware_status()
}

#[tauri::command]
pub(crate) async fn install_fx2_firmware(
) -> Result<bus_badger_drivers::fx2lafw::firmware::Fx2FirmwareInstallResult, String> {
    append_desktop_log(
        "INFO",
        "backend:install_fx2_firmware",
        "Downloading and verifying official sigrok-firmware-fx2lafw package",
    );
    let res = bus_badger_drivers::fx2lafw::firmware::download_and_install_fx2lafw_firmware(None)
        .await
        .map_err(|e| e.to_string());
    if let Ok(ref ok) = res {
        append_desktop_log(
            "INFO",
            "backend:install_fx2_firmware",
            &format!(
                "Installed {} fx2lafw files into {}",
                ok.installed_files.len(),
                ok.install_dir
            ),
        );
    }
    log_err("backend:install_fx2_firmware", res)
}

#[tauri::command]
pub(crate) async fn import_fx2_firmware_file(
    path: String,
    target_filename: Option<String>,
) -> Result<bus_badger_drivers::fx2lafw::firmware::Fx2FirmwareInstallResult, String> {
    let path_for_log = path.clone();
    let res = tokio::task::spawn_blocking(move || {
        bus_badger_drivers::fx2lafw::firmware::import_local_fx2lafw_firmware(
            Path::new(&path),
            target_filename.as_deref(),
            None,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("firmware import task panicked: {e}"))?;
    if let Ok(ref ok) = res {
        append_desktop_log(
            "INFO",
            "backend:import_fx2_firmware_file",
            &format!(
                "Imported {} fx2lafw file(s) from '{}' into {}",
                ok.installed_files.len(),
                path_for_log,
                ok.install_dir
            ),
        );
    }
    log_err("backend:import_fx2_firmware_file", res)
}
