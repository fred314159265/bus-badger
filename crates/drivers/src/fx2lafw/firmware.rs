//! On-demand downloader, verifier, and local importer for `sigrok-firmware-fx2lafw`.
//!
//! Because `sigrok-firmware-fx2lafw` is licensed under GPL-2.0-or-later while Bus Badger
//! is MIT/Apache-2.0, Bus Badger does not bundle the firmware binaries. Instead, users can
//! install the official upstream release directly into Bus Badger's per-user firmware cache
//! (verified against a pinned SHA-256 checksum) or import a local `.fw` / `.tar.gz` file
//! for offline benches.

use crate::fx2lafw::profiles::{
    default_user_firmware_dir, resolve_firmware_path, FX2LAFW_PROFILES,
};
use crate::fx2lafw::protocol::parse_firmware_image;
use bus_badger_driver_api::{DriverError, Result};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tar::Archive;

/// Official upstream `sigrok-firmware-fx2lafw` binary release version.
pub const FX2LAFW_RELEASE_VERSION: &str = "0.1.7";

/// Official upstream download URL for the pre-compiled `sigrok-firmware-fx2lafw` tarball.
pub const FX2LAFW_RELEASE_URL: &str =
    "https://sigrok.org/download/binary/sigrok-firmware-fx2lafw/sigrok-firmware-fx2lafw-bin-0.1.7.tar.gz";

/// Pinned SHA-256 checksum (lowercase hex) of `sigrok-firmware-fx2lafw-bin-0.1.7.tar.gz`.
pub const FX2LAFW_RELEASE_SHA256: &str =
    "c876fd075549e7783a6d5bfc8d99a695cfc583ddbcea0217d8e3f9351d1723af";

/// Upstream license identifier displayed to users before download.
pub const FX2LAFW_LICENSE: &str = "GPL-2.0-or-later";

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_ARCHIVE_COMPRESSED_BYTES: u64 = 1024 * 1024; // 1 MiB (actual tarball is ~54 KiB)
const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB guard against gzip bombs
const MAX_SINGLE_FW_BYTES: usize = 64 * 1024; // 64 KiB cap (raw FX2 <= 16 KiB, Intel HEX <= ~48 KiB)

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Summary returned after installing or importing `fx2lafw` firmware files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fx2FirmwareInstallResult {
    pub install_dir: String,
    pub installed_files: Vec<String>,
    pub source: String,
    pub version: String,
    pub sha256: String,
}

/// Per-profile firmware availability entry for diagnostics and UI status checks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fx2FirmwareProfileStatus {
    pub vid_pid: String,
    pub model: String,
    pub filename: String,
    pub expects_firmware_upload: bool,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
}

/// Aggregate FX2LAFW firmware availability across all supported profiles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fx2FirmwareStatus {
    pub install_dir: Option<String>,
    pub release_version: String,
    pub release_url: String,
    pub release_sha256: String,
    pub license: String,
    pub all_installed: bool,
    pub profiles: Vec<Fx2FirmwareProfileStatus>,
}

/// Inspect current `fx2lafw` firmware availability across all supported profiles.
pub fn fx2lafw_firmware_status() -> Fx2FirmwareStatus {
    let profiles: Vec<Fx2FirmwareProfileStatus> = FX2LAFW_PROFILES
        .iter()
        .map(|p| {
            let resolved = resolve_firmware_path(p.firmware_filename);
            Fx2FirmwareProfileStatus {
                vid_pid: format!("{:04x}:{:04x}", p.vid, p.pid),
                model: p.model.to_string(),
                filename: p.firmware_filename.to_string(),
                expects_firmware_upload: p.expects_firmware_upload,
                installed: resolved.is_some(),
                resolved_path: resolved.map(|path| path.to_string_lossy().into_owned()),
            }
        })
        .collect();

    let all_installed = profiles.iter().all(|p| p.installed);

    Fx2FirmwareStatus {
        install_dir: default_user_firmware_dir().map(|p| p.to_string_lossy().into_owned()),
        release_version: FX2LAFW_RELEASE_VERSION.to_string(),
        release_url: FX2LAFW_RELEASE_URL.to_string(),
        release_sha256: FX2LAFW_RELEASE_SHA256.to_string(),
        license: FX2LAFW_LICENSE.to_string(),
        all_installed,
        profiles,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn is_windows_reserved_stem(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Validate a single-component firmware filename (no directory separators, no `..`,
/// no leading/trailing dots, no Windows reserved device names).
fn sanitize_fw_filename(raw: &str) -> Result<String> {
    if raw.contains(['/', '\\', '\0']) {
        return Err(DriverError::InvalidConfig(format!(
            "firmware filename must not contain path separators: '{raw}'"
        )));
    }
    let path = Path::new(raw);
    let mut comps = path.components();
    let Some(Component::Normal(name)) = comps.next() else {
        return Err(DriverError::InvalidConfig(format!(
            "invalid firmware filename '{raw}'"
        )));
    };
    if comps.next().is_some() {
        return Err(DriverError::InvalidConfig(format!(
            "firmware filename must not contain directory separators: '{raw}'"
        )));
    }
    let name = name.to_string_lossy().into_owned();
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || is_windows_reserved_stem(&name)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(DriverError::InvalidConfig(format!(
            "unsupported or unsafe firmware filename '{raw}'"
        )));
    }
    Ok(name)
}

/// Read a file with a strict upper bound to prevent OOM on accidentally selected large files.
fn read_file_capped(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|e| {
        DriverError::Hardware(format!("failed to open {label} '{}': {e}", path.display()))
    })?;
    if let Ok(meta) = file.metadata() {
        if meta.is_file() && meta.len() > max_bytes {
            return Err(DriverError::InvalidConfig(format!(
                "{label} '{}' is too large ({} bytes, max {max_bytes})",
                path.display(),
                meta.len()
            )));
        }
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            DriverError::Hardware(format!("failed to read {label} '{}': {e}", path.display()))
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(DriverError::InvalidConfig(format!(
            "{label} '{}' exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Write `bytes` atomically into `dest_dir / filename` using a collision-free temporary file.
fn write_file_atomic(dest_dir: &Path, filename: &str, bytes: &[u8]) -> Result<()> {
    std::fs::create_dir_all(dest_dir).map_err(|e| {
        DriverError::Hardware(format!(
            "failed to create firmware directory '{}': {e}",
            dest_dir.display()
        ))
    })?;

    let target = dest_dir.join(filename);
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dest_dir.join(format!(".{filename}.{}.{seq}.tmp", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| {
            DriverError::Hardware(format!(
                "failed to create temporary firmware file '{}': {e}",
                tmp.display()
            ))
        })?;

    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(DriverError::Hardware(format!(
            "failed to write temporary firmware file '{}': {e}",
            tmp.display()
        )));
    }
    drop(file);

    if let Err(rename_err) = std::fs::rename(&tmp, &target) {
        // On Windows, `std::fs::rename` fails when the target already exists.
        // Move the existing file aside to a backup first so we can restore it on error.
        if target.exists() {
            let backup = dest_dir.join(format!(".{filename}.{}.{seq}.bak", std::process::id()));
            if std::fs::rename(&target, &backup).is_ok() {
                match std::fs::rename(&tmp, &target) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&backup);
                        return Ok(());
                    }
                    Err(e) => {
                        let _ = std::fs::rename(&backup, &target);
                        let _ = std::fs::remove_file(&tmp);
                        return Err(DriverError::Hardware(format!(
                            "failed to replace firmware file '{}': {e}",
                            target.display()
                        )));
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(DriverError::Hardware(format!(
            "failed to move firmware file into place '{}': {rename_err}",
            target.display()
        )));
    }
    Ok(())
}

/// Build the configured `ureq::Agent` with the `ring` Rustls crypto provider.
fn build_download_agent() -> ureq::Agent {
    // Use `ring` rather than `aws-lc-rs` so cross-compilation (e.g. macOS x86_64 on arm64)
    // requires no CMake/NASM build toolchain; the downloaded tarball is verified against a
    // pinned SHA-256 checksum regardless.
    #[allow(deprecated)]
    let crypto_provider = rustls::crypto::ring::default_provider();
    let tls_config = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(crypto_provider))
        .build();
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .tls_config(tls_config)
        .build();
    config.into()
}

/// Verify (optional) SHA-256 checksum and atomically extract all validated `fx2lafw-*.fw`
/// files from a `.tar.gz` archive into `dest_dir`.
///
/// Validation is strictly two-phase: every entry in the archive is checked for path safety,
/// duplicate names, size bounds, and valid firmware format *before* any file is written to
/// `dest_dir`, preventing partial installs on malformed archives.
pub fn extract_and_install_fx2lafw_tar_gz(
    tar_gz_bytes: &[u8],
    expected_sha256: Option<&str>,
    dest_dir: &Path,
    source_label: &str,
    version_label: &str,
) -> Result<Fx2FirmwareInstallResult> {
    let actual_sha256 = sha256_hex(tar_gz_bytes);
    if let Some(expected) = expected_sha256 {
        if !actual_sha256.eq_ignore_ascii_case(expected) {
            return Err(DriverError::Hardware(format!(
                "fx2lafw archive SHA-256 mismatch: expected {expected}, got {actual_sha256}"
            )));
        }
    }

    let gz = GzDecoder::new(Cursor::new(tar_gz_bytes));
    let mut decompressed = Vec::new();
    gz.take(MAX_DECOMPRESSED_ARCHIVE_BYTES + 1)
        .read_to_end(&mut decompressed)
        .map_err(|e| {
            DriverError::Hardware(format!("failed to decompress fx2lafw .tar.gz archive: {e}"))
        })?;
    if decompressed.len() as u64 > MAX_DECOMPRESSED_ARCHIVE_BYTES {
        return Err(DriverError::Hardware(format!(
            "fx2lafw archive exceeds maximum allowed decompressed size ({MAX_DECOMPRESSED_ARCHIVE_BYTES} bytes)"
        )));
    }

    // Pass 1: validate every entry and stage valid firmware payloads in memory.
    let mut archive = Archive::new(Cursor::new(decompressed));
    let mut staged: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();

    for entry_res in archive
        .entries()
        .map_err(|e| DriverError::Hardware(format!("invalid tar archive: {e}")))?
    {
        let entry =
            entry_res.map_err(|e| DriverError::Hardware(format!("invalid tar entry: {e}")))?;

        let entry_path = entry
            .path()
            .map_err(|e| DriverError::Hardware(format!("invalid tar entry path: {e}")))?;

        // Fail closed on any path traversal or rooted path anywhere in the archive.
        if entry_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(DriverError::Hardware(format!(
                "refusing unsafe path '{}' inside firmware archive",
                entry_path.display()
            )));
        }

        if !entry.header().entry_type().is_file() {
            continue;
        }

        let Some(base_os) = entry_path.file_name() else {
            continue;
        };
        let base = base_os.to_string_lossy();
        let base_lower = base.to_ascii_lowercase();
        if !(base_lower.starts_with("fx2lafw-") && base_lower.ends_with(".fw")) {
            continue;
        }

        let safe_name = sanitize_fw_filename(&base_lower)?;
        if !seen_names.insert(safe_name.clone()) {
            return Err(DriverError::Hardware(format!(
                "firmware archive contains duplicate entry '{safe_name}'"
            )));
        }

        if entry.size() as usize > MAX_SINGLE_FW_BYTES {
            return Err(DriverError::Hardware(format!(
                "firmware file '{safe_name}' is too large ({} bytes, max {MAX_SINGLE_FW_BYTES})",
                entry.size()
            )));
        }

        let mut fw_bytes = Vec::with_capacity(entry.size() as usize);
        entry
            .take((MAX_SINGLE_FW_BYTES + 1) as u64)
            .read_to_end(&mut fw_bytes)
            .map_err(|e| {
                DriverError::Hardware(format!("failed reading '{safe_name}' from archive: {e}"))
            })?;
        if fw_bytes.len() > MAX_SINGLE_FW_BYTES {
            return Err(DriverError::Hardware(format!(
                "firmware file '{safe_name}' exceeds maximum size ({MAX_SINGLE_FW_BYTES} bytes)"
            )));
        }

        // Validate that the payload is a valid raw FX2LP binary or Intel HEX image.
        parse_firmware_image(&fw_bytes).map_err(|e| {
            DriverError::Hardware(format!("extracted '{safe_name}' failed validation: {e}"))
        })?;

        staged.push((safe_name, fw_bytes));
    }

    if staged.is_empty() {
        return Err(DriverError::Hardware(
            "archive contained no valid fx2lafw-*.fw firmware files".into(),
        ));
    }

    staged.sort_by(|a, b| a.0.cmp(&b.0));

    // Pass 2: write all validated firmware files atomically into `dest_dir`.
    let mut installed_files = Vec::with_capacity(staged.len());
    for (safe_name, fw_bytes) in staged {
        write_file_atomic(dest_dir, &safe_name, &fw_bytes)?;
        installed_files.push(safe_name);
    }

    Ok(Fx2FirmwareInstallResult {
        install_dir: dest_dir.to_string_lossy().into_owned(),
        installed_files,
        source: source_label.to_string(),
        version: version_label.to_string(),
        sha256: actual_sha256,
    })
}

/// Download the official `sigrok-firmware-fx2lafw` release from sigrok.org, verify its
/// pinned SHA-256 checksum, and install all `fx2lafw-*.fw` images into Bus Badger's
/// per-user firmware cache (or `dest_dir` if specified).
pub async fn download_and_install_fx2lafw_firmware(
    dest_dir: Option<PathBuf>,
) -> Result<Fx2FirmwareInstallResult> {
    let target_dir = dest_dir
        .or_else(default_user_firmware_dir)
        .ok_or_else(|| {
            DriverError::Hardware(
                "unable to determine user firmware directory (HOME / LOCALAPPDATA not set)".into(),
            )
        })?;

    tokio::task::spawn_blocking(move || {
        let agent = build_download_agent();

        let response = agent
            .get(FX2LAFW_RELEASE_URL)
            .header(
                "User-Agent",
                concat!("bus-badger/", env!("CARGO_PKG_VERSION")),
            )
            .call()
            .map_err(|e| {
                DriverError::Hardware(format!(
                    "failed to download fx2lafw firmware from {FX2LAFW_RELEASE_URL}: {e}"
                ))
            })?;

        let mut bytes = Vec::new();
        response
            .into_body()
            .into_reader()
            .take(MAX_ARCHIVE_COMPRESSED_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                DriverError::Hardware(format!("failed reading fx2lafw download stream: {e}"))
            })?;

        if bytes.len() as u64 > MAX_ARCHIVE_COMPRESSED_BYTES {
            return Err(DriverError::Hardware(format!(
                "downloaded fx2lafw archive exceeds maximum expected size ({MAX_ARCHIVE_COMPRESSED_BYTES} bytes)"
            )));
        }

        extract_and_install_fx2lafw_tar_gz(
            &bytes,
            Some(FX2LAFW_RELEASE_SHA256),
            &target_dir,
            FX2LAFW_RELEASE_URL,
            FX2LAFW_RELEASE_VERSION,
        )
    })
    .await
    .map_err(|e| DriverError::Hardware(format!("firmware installer task panicked: {e}")))?
}

/// Import a user-selected local firmware file (`.fw`, `.ihx`, `.hex`) or `.tar.gz`/`.tgz`
/// archive into Bus Badger's per-user firmware cache (for offline / air-gapped machines).
pub fn import_local_fx2lafw_firmware(
    src_path: &Path,
    target_filename: Option<&str>,
    dest_dir: Option<PathBuf>,
) -> Result<Fx2FirmwareInstallResult> {
    let target_dir = dest_dir
        .or_else(default_user_firmware_dir)
        .ok_or_else(|| {
            DriverError::Hardware(
                "unable to determine user firmware directory (HOME / LOCALAPPDATA not set)".into(),
            )
        })?;

    let name_lower = src_path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    // Extension-first routing with strict capped reads so a misselected multi-GB file
    // cannot exhaust host RAM before validation.
    if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tgz") {
        let bytes = read_file_capped(src_path, MAX_ARCHIVE_COMPRESSED_BYTES, "firmware archive")?;
        return extract_and_install_fx2lafw_tar_gz(
            &bytes,
            None,
            &target_dir,
            &src_path.to_string_lossy(),
            "local",
        );
    }

    let bytes = read_file_capped(src_path, MAX_SINGLE_FW_BYTES as u64, "firmware file")?;
    parse_firmware_image(&bytes)?;

    let desired_name = match target_filename {
        Some(t) if !t.trim().is_empty() => sanitize_fw_filename(t.trim())?,
        _ => {
            let base = src_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| {
                    DriverError::InvalidConfig(format!(
                        "unable to determine filename from '{}'",
                        src_path.display()
                    ))
                })?;
            sanitize_fw_filename(base)?
        }
    };

    write_file_atomic(&target_dir, &desired_name, &bytes)?;

    Ok(Fx2FirmwareInstallResult {
        install_dir: target_dir.to_string_lossy().into_owned(),
        installed_files: vec![desired_name],
        source: src_path.to_string_lossy().into_owned(),
        version: "local".to_string(),
        sha256: sha256_hex(&bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use tar::Builder;

    fn make_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut tar = Builder::new(&mut gz);
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, *path, *data).unwrap();
            }
            tar.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    fn make_tar_gz_raw_path(raw_path: &str, data: &[u8]) -> Vec<u8> {
        // Construct a tar archive whose header contains a raw unsafe path like `../evil.fw`
        // (tar::Builder::append_data rejects `..`, so we build the 512-byte header directly).
        let mut tar_bytes = Vec::new();
        let mut hdr = [0u8; 512];
        let p = raw_path.as_bytes();
        hdr[..p.len()].copy_from_slice(p);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", data.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = b'0'; // regular file
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let cksum_oct = format!("{cksum:06o}\0 ");
        hdr[148..156].copy_from_slice(cksum_oct.as_bytes());
        tar_bytes.extend_from_slice(&hdr);
        tar_bytes.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        tar_bytes.extend(std::iter::repeat_n(0u8, pad));
        tar_bytes.extend(std::iter::repeat_n(0u8, 1024)); // EOF blocks

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bus_badger_fx2_fw_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn download_agent_builds_cleanly_with_ring_provider() {
        // Smoke-test TLS agent construction in CI without hitting the network.
        let _agent = build_download_agent();
    }

    #[test]
    fn extract_tar_gz_verifies_sha256_and_installs_only_valid_fx2lafw_files() {
        let fake_fw = vec![0x02u8, 0x01, 0xB9, 0x32, 0x00, 0x00, 0x00, 0x00];
        let tar_gz = make_tar_gz(&[
            ("sigrok-firmware-fx2lafw-bin-0.1.7/README", b"readme text"),
            (
                "sigrok-firmware-fx2lafw-bin-0.1.7/fx2lafw-saleae-logic.fw",
                &fake_fw,
            ),
            (
                "sigrok-firmware-fx2lafw-bin-0.1.7/FX2LAFW-CYPRESS-FX2.FW",
                &fake_fw,
            ),
            ("sigrok-firmware-fx2lafw-bin-0.1.7/unrelated.bin", b"ignore"),
        ]);
        let expected = sha256_hex(&tar_gz);
        let dir = temp_test_dir("extract_ok");

        let res = extract_and_install_fx2lafw_tar_gz(
            &tar_gz,
            Some(&expected),
            &dir,
            "test-archive",
            FX2LAFW_RELEASE_VERSION,
        )
        .unwrap();

        assert_eq!(
            res.installed_files,
            vec![
                "fx2lafw-cypress-fx2.fw".to_string(),
                "fx2lafw-saleae-logic.fw".to_string()
            ]
        );
        assert_eq!(res.sha256, expected);
        assert_eq!(res.version, FX2LAFW_RELEASE_VERSION);
        assert_eq!(
            std::fs::read(dir.join("fx2lafw-saleae-logic.fw")).unwrap(),
            fake_fw
        );
        assert!(!dir.join("README").exists());
        assert!(!dir.join("unrelated.bin").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_tar_gz_is_atomic_and_rejects_duplicates_and_bad_entries() {
        let valid_fw = vec![0x02u8, 0x01, 0xB9, 0x32];
        let oversized_fw = vec![0xAAu8; 20 * 1024]; // > 16 KiB raw FX2LP RAM -> invalid

        // 1. Valid entry followed by invalid entry must leave dest_dir completely untouched!
        let bad_second = make_tar_gz(&[
            ("dir/fx2lafw-saleae-logic.fw", &valid_fw),
            ("dir/fx2lafw-cypress-fx2.fw", &oversized_fw),
        ]);
        let dir = temp_test_dir("atomic_fail");
        assert!(
            extract_and_install_fx2lafw_tar_gz(&bad_second, None, &dir, "bad", "local").is_err()
        );
        assert!(
            !dir.join("fx2lafw-saleae-logic.fw").exists(),
            "first valid entry must not be written when a later entry fails validation"
        );

        // 2. Duplicate basenames rejected cleanly with no files written.
        let dup = make_tar_gz(&[
            ("a/fx2lafw-saleae-logic.fw", &valid_fw),
            ("b/fx2lafw-saleae-logic.fw", &valid_fw),
        ]);
        let err =
            extract_and_install_fx2lafw_tar_gz(&dup, None, &dir, "dup", "local").unwrap_err();
        assert!(err.to_string().contains("duplicate entry"));
        assert!(!dir.join("fx2lafw-saleae-logic.fw").exists());

        // 3. Path traversal entry rejected.
        let trav = make_tar_gz_raw_path("../fx2lafw-saleae-logic.fw", &valid_fw);
        let err =
            extract_and_install_fx2lafw_tar_gz(&trav, None, &dir, "trav", "local").unwrap_err();
        assert!(err.to_string().contains("unsafe path"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_tar_gz_rejects_sha256_mismatch() {
        let tar_gz = make_tar_gz(&[("fx2lafw-saleae-logic.fw", &[0x02, 0x00, 0x00])]);
        let dir = temp_test_dir("sha_mismatch");

        let err = extract_and_install_fx2lafw_tar_gz(
            &tar_gz,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            &dir,
            "test-archive",
            FX2LAFW_RELEASE_VERSION,
        )
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"));
        assert!(!dir.join("fx2lafw-saleae-logic.fw").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_fw_filename_blocks_traversal_reserved_names_and_trailing_dots() {
        assert_eq!(
            sanitize_fw_filename("fx2lafw-saleae-logic.fw").unwrap(),
            "fx2lafw-saleae-logic.fw"
        );
        for bad in [
            "",
            ".hidden.fw",
            "../evil.fw",
            "..\\evil.fw",
            "dir/file.fw",
            "CON",
            "con.fw",
            "NUL.fw",
            "COM1.fw",
            "fx2lafw.fw.",
        ] {
            assert!(
                sanitize_fw_filename(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn write_file_atomic_overwrites_existing_cleanly() {
        let dir = temp_test_dir("atomic_overwrite");
        write_file_atomic(&dir, "fx2lafw-test.fw", &[1, 2, 3]).unwrap();
        assert_eq!(
            std::fs::read(dir.join("fx2lafw-test.fw")).unwrap(),
            vec![1, 2, 3]
        );
        write_file_atomic(&dir, "fx2lafw-test.fw", &[4, 5, 6, 7]).unwrap();
        assert_eq!(
            std::fs::read(dir.join("fx2lafw-test.fw")).unwrap(),
            vec![4, 5, 6, 7]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_local_supports_raw_binary_intel_hex_and_tar_gz() {
        let dir = temp_test_dir("import_local");
        let src_dir = temp_test_dir("import_src");

        // 1. Raw binary .fw file imported under an explicit target filename
        let raw_src = src_dir.join("custom.fw");
        let raw_bytes = vec![0x02u8, 0x01, 0xB9, 0x32];
        std::fs::write(&raw_src, &raw_bytes).unwrap();
        let res1 = import_local_fx2lafw_firmware(
            &raw_src,
            Some("fx2lafw-saleae-logic.fw"),
            Some(dir.clone()),
        )
        .unwrap();
        assert_eq!(res1.installed_files, vec!["fx2lafw-saleae-logic.fw"]);
        assert_eq!(res1.version, "local");
        assert_eq!(
            std::fs::read(dir.join("fx2lafw-saleae-logic.fw")).unwrap(),
            raw_bytes
        );

        // 2. Intel HEX .ihx file
        let ihx_src = src_dir.join("fx2lafw-cypress-fx2.fw");
        let ihx_text = ":040000000201B9320E\n:00000001FF\n";
        std::fs::write(&ihx_src, ihx_text).unwrap();
        let res2 = import_local_fx2lafw_firmware(&ihx_src, None, Some(dir.clone())).unwrap();
        assert_eq!(res2.installed_files, vec!["fx2lafw-cypress-fx2.fw"]);

        // 3. Local .tar.gz archive (reports version "local")
        let tgz_src = src_dir.join("fx2lafw.tar.gz");
        let tar_gz = make_tar_gz(&[("fx2lafw-sigrok-fx2-8ch.fw", &raw_bytes)]);
        std::fs::write(&tgz_src, &tar_gz).unwrap();
        let res3 = import_local_fx2lafw_firmware(&tgz_src, None, Some(dir.clone())).unwrap();
        assert_eq!(res3.installed_files, vec!["fx2lafw-sigrok-fx2-8ch.fw"]);
        assert_eq!(res3.version, "local");

        // 4. Rejects path traversal in target_filename
        let bad = import_local_fx2lafw_firmware(&raw_src, Some("../evil.fw"), Some(dir.clone()));
        assert!(bad.is_err());

        // 5. Rejects oversized single file via capped read before parsing
        let huge_src = src_dir.join("huge.fw");
        std::fs::write(&huge_src, vec![0x00u8; MAX_SINGLE_FW_BYTES + 128]).unwrap();
        assert!(import_local_fx2lafw_firmware(&huge_src, None, Some(dir.clone())).is_err());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn parse_firmware_image_handles_raw_binary_and_intel_hex_and_enforces_ram_limit() {
        // Raw 8120-byte binary splits into 2 x 4096-byte (max) chunks at 0x0000 and 0x1000
        let raw = vec![0xAAu8; 8120];
        let segs = parse_firmware_image(&raw).unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].address, 0x0000);
        assert_eq!(segs[0].data.len(), 4096);
        assert_eq!(segs[1].address, 0x1000);
        assert_eq!(segs[1].data.len(), 4024);

        // Intel HEX with leading whitespace
        let ihx = b"  \n:040000000201B9320E\n:00000001FF\n";
        let hex_segs = parse_firmware_image(ihx).unwrap();
        assert_eq!(hex_segs.len(), 1);
        assert_eq!(hex_segs[0].data, vec![0x02, 0x01, 0xB9, 0x32]);

        // EOF-only Intel HEX rejected (no data records)
        assert!(parse_firmware_image(b":00000001FF\n").is_err());

        // Intel HEX targeting out-of-RAM address (0x8000 / 0xE600) rejected
        // :01 8000 00 42 -> sum = 0x01 + 0x80 + 0x00 + 0x00 + 0x42 = 0xC3 -> cksum = 0x3D
        assert!(parse_firmware_image(b":01800000423D\n:00000001FF\n").is_err());

        // Empty or >16 KiB raw binary rejected
        assert!(parse_firmware_image(&[]).is_err());
        assert!(parse_firmware_image(&vec![0x00; 16 * 1024 + 1]).is_err());
    }
}
