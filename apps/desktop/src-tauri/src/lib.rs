mod capture;
mod capture_files;
mod decode;
mod diagnostics;
mod firmware;
mod log;
mod mcp_bridge;
mod quit;
mod recovery;
mod recovery_commands;
mod state;
mod telemetry;
mod user_files;
mod waveform;
#[cfg(test)]
mod tests;

use crate::log::{append_desktop_log, default_desktop_log_path};
use crate::mcp_bridge::run_mcp_activity_tailer;
use crate::quit::{ask_before_quit, QuitGuard};
use crate::state::DesktopState;
use bus_badger_core::{default_crashes_dir, mark_crash_report_telemetry_sent};
use std::time::Duration;
use tauri::{Emitter, Manager};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    bus_badger_core::diagnostics::install_panic_hook(
        "bus-badger-desktop",
        env!("CARGO_PKG_VERSION"),
        default_desktop_log_path(),
    );
    append_desktop_log("INFO", "backend:startup", "Bus Badger Desktop started");
    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.menu(quit::build_app_menu).on_menu_event(|app, event| {
        if event.id().as_ref() == quit::QUIT_MENU_ID && !ask_before_quit(app) {
            app.exit(0);
        }
    });
    builder
        .plugin(tauri_plugin_dialog::init())
        .manage(DesktopState::new())
        .manage(QuitGuard::default())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if ask_before_quit(window.app_handle()) {
                    api.prevent_close();
                }
            }
        })
        .setup(|app| {
            {
                let state = app.state::<DesktopState>();
                if state.telemetry.is_effectively_enabled() {
                    if let Some(crashes_dir) = default_crashes_dir() {
                        let telemetry = state.telemetry.clone();
                        tauri::async_runtime::spawn(async move {
                            let reports =
                                bus_badger_core::diagnostics::list_pending_crash_reports(
                                    &crashes_dir,
                                );
                            for report in reports
                                .into_iter()
                                .filter(|report| report.kind == "panic")
                            {
                                if telemetry.upload_crash_report(&report) {
                                    let _ = mark_crash_report_telemetry_sent(
                                        &crashes_dir,
                                        &report.id,
                                    );
                                }
                            }
                        });
                    }
                }
            }
            if let Some(log_path) = bus_badger_mcp::activity::default_activity_log_path() {
                let initial_offset = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(run_mcp_activity_tailer(
                    log_path,
                    initial_offset,
                    Duration::from_millis(300),
                    move |ev| {
                        let _ = handle.emit("mcp-activity", ev);
                    },
                ));
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            capture::list_devices,
            decode::list_native_decoders,
            capture::get_host_memory_info,
            capture::run_capture,
            capture::stop_capture,
            quit::set_unsaved_work,
            quit::acknowledge_quit_request,
            quit::confirm_quit,
            capture::close_session,
            capture_files::load_sr_file,
            capture_files::load_sr_bytes,
            capture_files::rename_channel,
            capture_files::save_sr_file,
            recovery_commands::back_up_capture,
            recovery_commands::delete_capture_backup,
            recovery_commands::list_recoverable_captures,
            recovery_commands::restore_capture,
            recovery_commands::discard_recoverable_capture,
            capture_files::export_capture_file,
            waveform::query_waveform_bins,
            waveform::query_waveform_bins_batch,
            waveform::query_edges,
            waveform::find_nearest_edge,
            waveform::inspect_pulse_at,
            waveform::query_channel_activity,
            waveform::find_glitches,
            waveform::channel_stats,
            decode::run_native_decoder,
            decode::inspect_can_frame,
            decode::inspect_uart_frame,
            decode::inspect_clock_frame,
            decode::cancel_decode,
            decode::run_script_decoder,
            user_files::pick_open_path,
            user_files::pick_save_path,
            user_files::read_text_file,
            user_files::write_text_file,
            user_files::write_binary_file,
            user_files::watch_js_file,
            user_files::unwatch_js_file,
            mcp_bridge::get_recent_mcp_activity,
            mcp_bridge::get_mcp_allow_live_capture,
            mcp_bridge::set_mcp_allow_live_capture,
            mcp_bridge::record_test_mcp_activity,
            log::log_frontend_event,
            log::get_desktop_log_path,
            firmware::get_fx2_firmware_status,
            firmware::install_fx2_firmware,
            firmware::import_fx2_firmware_file,
            diagnostics::get_telemetry_status,
            diagnostics::set_telemetry_decision,
            diagnostics::preview_telemetry_sample,
            diagnostics::list_pending_crash_reports,
            diagnostics::dismiss_crash_report,
            diagnostics::report_frontend_crash,
            diagnostics::send_crash_report_telemetry,
            diagnostics::get_sanitized_doctor_summary,
            diagnostics::export_diagnostics_bundle,
            diagnostics::open_github_issue_url,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Bus Badger desktop application");
}
