use anyhow::{anyhow, bail, Context, Result};
use bus_badger_core::format_sr_samplerate;
use bus_badger_driver_api::{CaptureConfig, CaptureMode};
use bus_badger_mcp::{run_stdio_server, SessionEngine};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "bus-badger-cli",
    version,
    about = "Bus Badger headless logic analyzer CLI and MCP server"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Stream,
    Buffer,
}

#[derive(Subcommand)]
enum FirmwareAction {
    /// Show FX2LAFW firmware cache location and installed firmware files
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Download and install official sigrok-firmware-fx2lafw (GPL-2.0-or-later, SHA-256 verified)
    Install {
        /// Override destination directory (defaults to Bus Badger's per-user firmware cache)
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Import a local .fw, .ihx, .hex, or .tar.gz firmware file into Bus Badger's cache
    Import {
        /// Path to local firmware file or archive
        file: PathBuf,

        /// Optional target filename inside the cache (for single .fw/.ihx files)
        #[arg(long)]
        name: Option<String>,

        /// Override destination directory (defaults to Bus Badger's per-user firmware cache)
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// List registered hardware drivers and currently connected devices
    Devices {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Acquire digital samples from a logic analyzer
    Capture {
        /// Device ID or driver shorthand (e.g. `demo`, `dslogic`)
        #[arg(short, long, default_value = "demo")]
        device: String,

        /// Sample rate in Hz
        #[arg(short, long, default_value_t = 1_000_000)]
        rate: u64,

        /// Number of samples to acquire (ignored when `--continuous` is set)
        #[arg(short = 'n', long, default_value_t = 200_000)]
        samples: u64,

        /// Stream continuously until Ctrl+C or host memory limit is reached
        #[arg(long)]
        continuous: bool,

        /// Maximum host RAM (in MiB) allowed for streaming captures
        #[arg(long = "max-memory-mb")]
        max_memory_mb: Option<u64>,

        /// Allow spilling oldest compressed chunks to a temporary disk spool (auto-enabled with `--continuous`)
        #[arg(long)]
        spool: bool,

        /// Maximum temporary disk spool size in MiB (implies `--spool`)
        #[arg(long = "max-disk-mb")]
        max_disk_mb: Option<u64>,

        /// Acquisition mode (stream or buffer)
        #[arg(long, value_enum, default_value_t = ModeArg::Stream)]
        mode: ModeArg,

        /// Logic threshold voltage in volts (hardware with adjustable VTH, e.g. DSLogic)
        #[arg(long)]
        vth: Option<f32>,

        /// Comma-separated 0-based channel indices to enable (e.g. `--channels 0,1,2,3`)
        #[arg(long, value_delimiter = ',')]
        channels: Vec<usize>,

        /// Enable hardware RLE compression (Buffer Mode on DSLogic)
        #[arg(long)]
        rle: bool,

        /// Hardware trigger stage in `ch=cond,...` format (repeatable for multi-stage; cond: 0, 1, r, f, c)
        #[arg(long = "trigger")]
        triggers: Vec<String>,

        /// Pre-trigger buffer ratio in 0.0..=0.9 (default: 0.1)
        #[arg(long = "pre-trigger", default_value_t = 0.1)]
        pre_trigger: f32,

        /// Driver option in `key=value` format (repeatable, e.g. `--option scenario=mixed`)
        #[arg(long = "option")]
        options: Vec<String>,

        /// Output file path (format inferred from extension unless `--format` is passed)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output format override (`sr`, `vcd`, `csv`)
        #[arg(long)]
        format: Option<String>,

        /// Output summary as JSON
        #[arg(long)]
        json: bool,
    },

    /// Inspect metadata and per-channel signal statistics of a .sr capture file
    Info {
        /// Path to sigrok .sr file
        file: PathBuf,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Inspect raw logic edges on a channel in a .sr capture file
    Edges {
        /// Path to sigrok .sr file
        file: PathBuf,

        /// Channel index (0-based)
        #[arg(short, long)]
        channel: usize,

        /// Start sample index
        #[arg(long, default_value_t = 0)]
        start: u64,

        /// End sample index (exclusive)
        #[arg(long)]
        end: Option<u64>,

        /// Maximum number of edges to print
        #[arg(short, long, default_value_t = 100)]
        limit: usize,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// List built-in Tier-1 Rust protocol decoders
    Decoders {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Decode protocol traffic using a Tier-1 Rust decoder or Tier-2 JavaScript decoder/HLA
    Decode {
        /// Path to sigrok .sr file
        file: PathBuf,

        /// Native Tier-1 Rust decoder ID (e.g. `uart`, `spi`, `i2c`)
        #[arg(short, long, conflicts_with = "script")]
        decoder: Option<String>,

        /// Path to a Tier-2 JavaScript decoder or High-Level Analyzer (.js)
        #[arg(long, conflicts_with = "decoder")]
        script: Option<PathBuf>,

        /// Channel mapping `name=index` (repeatable, e.g. `--channel rx=0`)
        #[arg(short = 'c', long = "channel")]
        channels: Vec<String>,

        /// Decoder option `key=value` (repeatable, e.g. `--option baud=115200`)
        #[arg(long = "option")]
        options: Vec<String>,

        /// Upstream decoder ID when running a stacked JS High-Level Analyzer (overrides script meta)
        #[arg(long)]
        stack: Option<String>,

        /// Channel mapping `name=index` for the upstream stacked decoder
        #[arg(long = "input-channel")]
        input_channels: Vec<String>,

        /// Option `key=value` for the upstream stacked decoder
        #[arg(long = "input-option")]
        input_options: Vec<String>,

        /// Filter output frames to a specific frame_type
        #[arg(long)]
        frame_type: Option<String>,

        /// Maximum number of frames to output
        #[arg(short, long, default_value_t = 200)]
        limit: usize,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Detect single-sample spikes, narrow pulses, or anomalous runt pulses in a .sr capture file
    Glitches {
        /// Path to sigrok .sr file
        file: PathBuf,

        /// Comma-separated 0-based channel indices to scan (defaults to all channels)
        #[arg(short = 'c', long = "channels", value_delimiter = ',')]
        channels: Vec<usize>,

        /// Detection rule (`runt`, `single`, `max-ns`, `max-samples`)
        #[arg(long, default_value = "runt")]
        mode: String,

        /// Relative runt threshold ratio (for `--mode runt`, default: 0.25)
        #[arg(long, default_value_t = 0.25)]
        ratio: f64,

        /// Maximum pulse width in nanoseconds (for `--mode max-ns`, default: 1000)
        #[arg(long = "max-ns", default_value_t = 1_000.0)]
        max_ns: f64,

        /// Maximum pulse width in samples (for `--mode max-samples`, default: 1)
        #[arg(long = "max-samples", default_value_t = 1)]
        max_samples: u64,

        /// Maximum number of glitches to report
        #[arg(short, long, default_value_t = 200)]
        limit: usize,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Manage on-demand FX2LP / fx2lafw RAM firmware cache
    Firmware {
        #[command(subcommand)]
        action: FirmwareAction,
    },

    /// Diagnose hardware driver readiness, bundled FPGA bitstreams, and USB permissions
    Doctor {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Write a shareable diagnostic bundle ZIP to PATH
        #[arg(long, value_name = "PATH")]
        bundle: Option<PathBuf>,

        /// Include a .sr capture in the diagnostic bundle (requires `--bundle`, max 25 MiB)
        #[arg(long, value_name = "SR_PATH")]
        include_capture: Option<PathBuf>,

        /// Print the Linux udev rules for every supported analyzer and exit
        /// (install as /etc/udev/rules.d/60-bus-badger.rules)
        #[arg(long, conflicts_with_all = ["json", "bundle", "include_capture"])]
        print_udev_rules: bool,
    },

    /// Run the headless MCP JSON-RPC 2.0 server over stdio
    Mcp,
}

#[tokio::main]
async fn main() -> Result<()> {
    bus_badger_core::diagnostics::install_panic_hook(
        "bus-badger-cli",
        env!("CARGO_PKG_VERSION"),
        None,
    );
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();
    let mut engine = SessionEngine::with_defaults();

    match cli.command {
        Commands::Devices { json } => {
            let drivers = engine.list_drivers();
            let devices = engine.scan_devices().await;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "drivers": drivers,
                        "devices": devices
                    }))?
                );
            } else {
                println!("Registered Drivers:");
                for d in &drivers {
                    println!("  - {:<10} {} — {}", d.id, d.name, d.description);
                }
                println!("\nDetected Devices:");
                if devices.is_empty() {
                    println!("  (none)");
                } else {
                    for dev in &devices {
                        println!(
                            "  - {:<16} {} {} ({} ch)",
                            dev.id, dev.vendor, dev.model, dev.capabilities.max_channels
                        );
                    }
                }
            }
        }

        Commands::Capture {
            device,
            rate,
            samples,
            continuous,
            max_memory_mb,
            spool,
            max_disk_mb,
            mode,
            vth,
            channels,
            rle,
            triggers,
            pre_trigger,
            options,
            output,
            format,
            json,
        } => {
            let trigger = parse_cli_triggers(&triggers, pre_trigger)?;
            let capture_mode = match mode {
                ModeArg::Stream => CaptureMode::Stream,
                ModeArg::Buffer => CaptureMode::Buffer,
            };
            let allow_disk_spool =
                capture_mode == CaptureMode::Stream && (spool || continuous || max_disk_mb.is_some());
            let cfg = CaptureConfig {
                sample_rate: rate,
                sample_count: samples,
                mode: capture_mode,
                continuous,
                memory_limit_bytes: max_memory_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
                compress_stream: true,
                allow_disk_spool,
                disk_spool_limit_bytes: max_disk_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
                enabled_channels: channels,
                voltage_threshold: vth,
                rle_compression: rle,
                trigger,
                options: parse_kv_options(&options)?,
            };

            let summary = if continuous {
                let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let cancel_flag = std::sync::Arc::clone(&cancel);
                tokio::spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        eprintln!("\nStopping continuous stream...");
                        cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                });
                eprintln!("Streaming continuously — press Ctrl+C to stop and save...");
                engine.capture_cancellable(&device, &cfg, cancel).await?
            } else {
                engine.capture(&device, &cfg).await?
            };

            if let Some(ref out_path) = output {
                let fmt = format.unwrap_or_else(|| {
                    out_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("sr")
                        .to_string()
                });
                engine.save_active(out_path, &fmt)?;
            }

            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                print_capture_summary(&summary);
                if let Some(out_path) = output {
                    println!("\nSaved capture to {}", out_path.display());
                }
            }
        }

        Commands::Info { file, json } => {
            let summary = engine.load_sr_file(&file)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("File: {}", file.display());
                print_capture_summary(&summary);
            }
        }

        Commands::Edges {
            file,
            channel,
            start,
            end,
            limit,
            json,
        } => {
            let summary = engine.load_sr_file(&file)?;
            let edges = engine.inspect_edges(channel, start, end, limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&edges)?);
            } else {
                let sample_us = 1_000_000.0 / summary.sample_rate as f64;
                println!("Channel {channel} edges ({} shown):", edges.len());
                println!("{:<12} {:<14} LEVEL", "SAMPLE", "TIME (us)");
                for e in &edges {
                    println!(
                        "{:<12} {:<14.3} {}",
                        e.sample,
                        e.sample as f64 * sample_us,
                        if e.level == 1 { "RISING (1)" } else { "FALLING (0)" }
                    );
                }
            }
        }

        Commands::Decoders { json } => {
            let all = engine.list_decoders();
            if json {
                println!("{}", serde_json::to_string_pretty(&all)?);
            } else {
                println!("Tier-1 Native Rust Decoders:");
                for d in &all.native_rust {
                    let chs: Vec<String> = d
                        .channels
                        .iter()
                        .map(|c| {
                            if c.required {
                                c.id.clone()
                            } else {
                                format!("[{}]", c.id)
                            }
                        })
                        .collect();
                    println!(
                        "  - {:<10} {} ({}) — {}",
                        d.id,
                        d.name,
                        chs.join(", "),
                        d.description
                    );
                }
            }
        }

        Commands::Decode {
            file,
            decoder,
            script,
            channels,
            options,
            stack,
            input_channels,
            input_options,
            frame_type,
            limit,
            json,
        } => {
            let summary = engine.load_sr_file(&file)?;

            let decoder_id = if let Some(script_path) = script {
                let src = std::fs::read_to_string(&script_path)
                    .with_context(|| format!("failed to read script {}", script_path.display()))?;
                let meta = engine.load_script_decoder(src)?;
                meta.id
            } else if let Some(id) = decoder {
                id
            } else {
                bail!("must specify either `--decoder <id>` or `--script <path.js>`");
            };

            let ch_map = parse_kv_channels(&channels)?;
            let opt_map = parse_kv_options(&options)?;
            let in_ch_map = if input_channels.is_empty() {
                None
            } else {
                Some(parse_kv_channels(&input_channels)?)
            };
            let in_opt_map = if input_options.is_empty() {
                None
            } else {
                Some(parse_kv_options(&input_options)?)
            };

            let res = engine.run_decoder(
                &decoder_id,
                ch_map,
                opt_map,
                stack.as_deref(),
                in_ch_map,
                in_opt_map,
                frame_type.as_deref(),
                0,
                limit,
            )?;

            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                let sample_us = 1_000_000.0 / summary.sample_rate as f64;
                println!(
                    "Decoder `{}`: {} frame(s) ({} shown)",
                    res.decoder_id, res.total_frames, res.returned_frames
                );
                if !res.logs.is_empty() {
                    println!("Logs:");
                    for l in &res.logs {
                        println!("  [log] {l}");
                    }
                }
                println!(
                    "{:<12} {:<12} {:<14} {:<15} LABEL",
                    "START", "END", "TIME (us)", "TYPE"
                );
                for f in &res.frames {
                    println!(
                        "{:<12} {:<12} {:<14.2} {:<15} {}",
                        f.start_sample,
                        f.end_sample,
                        f.start_sample as f64 * sample_us,
                        f.frame_type,
                        f.label
                    );
                }
            }
        }

        Commands::Glitches {
            file,
            channels,
            mode,
            ratio,
            max_ns,
            max_samples,
            limit,
            json,
        } => {
            let summary = engine.load_sr_file(&file)?;
            let glitch_mode = match mode.to_ascii_lowercase().as_str() {
                "single" | "single_sample" => bus_badger_core::GlitchMode::SingleSample,
                "max-samples" | "max_samples" => bus_badger_core::GlitchMode::MaxWidthSamples {
                    max_samples: max_samples.max(1),
                },
                "max-ns" | "max_ns" => {
                    let samples = ((max_ns.max(1.0) / 1e9) * summary.sample_rate as f64)
                        .floor()
                        .max(1.0) as u64;
                    bus_badger_core::GlitchMode::MaxWidthSamples {
                        max_samples: samples,
                    }
                }
                "runt" | "runt_ratio" => bus_badger_core::GlitchMode::RuntRatio { ratio },
                other => {
                    bail!(
                        "unsupported glitch mode '{other}' (expected runt, single, max-ns, or max-samples)"
                    )
                }
            };

            let glitches = engine.find_glitches(&channels, glitch_mode, limit)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "file": file,
                        "sample_rate": summary.sample_rate,
                        "count": glitches.len(),
                        "glitches": glitches
                    }))?
                );
            } else {
                println!("Glitches found: {}", glitches.len());
                for g in &glitches {
                    println!(
                        "  D{:<2} ({:<10}) @{}..{} width={} samples ({:.3} us) level={}",
                        g.channel,
                        g.channel_name,
                        g.start_sample,
                        g.end_sample,
                        g.width_samples,
                        g.width_us,
                        g.level
                    );
                }
            }
        }

        Commands::Doctor {
            json,
            bundle,
            include_capture,
            print_udev_rules,
        } => {
            if print_udev_rules {
                // Exactly the bytes of packaging/linux/60-bus-badger.rules, so the output
                // can be piped straight into /etc/udev/rules.d/.
                print!("{}", bus_badger_drivers::udev::udev_rules());
                return Ok(());
            }
            if bundle.is_none() && include_capture.is_some() {
                bail!("--include-capture requires --bundle <PATH>");
            }
            let drivers = engine.list_drivers();
            let devices = engine.scan_devices().await;
            let decoders = engine.list_decoders();
            // Each driver's own verdict: host prerequisites plus a non-destructive
            // open + claim of every detected device.
            let diagnosis = engine.diagnose().await;

            let dslogic_bitstreams: Vec<Value> = bus_badger_drivers::dslogic::profiles::DSLOGIC_PROFILES
                .iter()
                .map(|p| {
                    let loaded = bus_badger_drivers::dslogic::profiles::load_bitstream(p.fpga_bitstream);
                    serde_json::json!({
                        "vid_pid": format!("{:04x}:{:04x}", p.vid, p.pid),
                        "model": format!("{} ({})", p.model, p.revision),
                        "bitstream": p.fpga_bitstream,
                        "available": loaded.is_ok(),
                        "size_bytes": loaded.as_ref().map(|b| b.len()).unwrap_or(0)
                    })
                })
                .collect();

            let fx2_fw_status = bus_badger_drivers::fx2lafw::firmware::fx2lafw_firmware_status();
            let fx2_profiles: Vec<Value> = fx2_fw_status
                .profiles
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "vid_pid": p.vid_pid,
                        "model": p.model,
                        "firmware": p.filename,
                        "expects_firmware_upload": p.expects_firmware_upload,
                        "installed": p.installed,
                        "resolved_path": p.resolved_path
                    })
                })
                .collect();

            let usb_hint = bus_badger_mcp::session::usb_setup_note();

            let mut doctor_json = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "drivers": serde_json::to_value(&drivers)?,
                "native_decoders": decoders.native_rust.iter().map(|d| &d.id).collect::<Vec<_>>(),
                "dslogic_bitstreams": dslogic_bitstreams.clone(),
                "fx2lafw_profiles": fx2_profiles.clone(),
                "detected_devices": serde_json::to_value(&devices)?,
                "usb_hint": usb_hint
            });
            // Sets `ok` from the real result and adds `driver_diagnostics`, `scan_errors`,
            // `device_checks` and `issues`.
            diagnosis.merge_into(&mut doctor_json);

            if let Some(dest_path) = bundle {
                use std::io::Read as _;
                const MAX_REPRODUCER_BYTES: u64 = 25 * 1024 * 1024;
                let reproducer_sr_bytes = match &include_capture {
                    Some(capture_path) => {
                        let file = std::fs::File::open(capture_path).with_context(|| {
                            format!(
                                "failed to open --include-capture {}",
                                capture_path.display()
                            )
                        })?;
                        let metadata_len = file
                            .metadata()
                            .with_context(|| {
                                format!(
                                    "failed to stat --include-capture {}",
                                    capture_path.display()
                                )
                            })?
                            .len();
                        if metadata_len > MAX_REPRODUCER_BYTES {
                            bail!(
                                "--include-capture {} exceeds maximum size of {} bytes",
                                capture_path.display(),
                                MAX_REPRODUCER_BYTES
                            );
                        }
                        let mut bytes = Vec::new();
                        file.take(MAX_REPRODUCER_BYTES + 1)
                            .read_to_end(&mut bytes)
                            .with_context(|| {
                                format!(
                                    "failed to read --include-capture {}",
                                    capture_path.display()
                                )
                            })?;
                        if bytes.len() as u64 > MAX_REPRODUCER_BYTES {
                            bail!(
                                "--include-capture {} exceeds maximum size of {} bytes",
                                capture_path.display(),
                                MAX_REPRODUCER_BYTES
                            );
                        }
                        Some(bytes)
                    }
                    None => None,
                };
                let reproducer_note = include_capture
                    .as_ref()
                    .map(|p| format!("included capture: {}", p.display()));
                let result = bus_badger_core::diagnostics::write_diagnostic_bundle_zip(
                    &dest_path,
                    &bus_badger_core::diagnostics::DiagnosticBundleInput {
                        app: "bus-badger-cli".into(),
                        version: env!("CARGO_PKG_VERSION").into(),
                        doctor_json,
                        desktop_log_path:
                            bus_badger_core::diagnostics::default_desktop_log_path(),
                        crashes_dir: bus_badger_core::diagnostics::default_crashes_dir(),
                        reproducer_sr_bytes,
                        reproducer_note,
                    },
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!(
                        "Diagnostic bundle written to {} ({} bytes)",
                        result.path, result.size_bytes
                    );
                    println!("Included files:");
                    for entry in &result.entries {
                        println!("  - {entry}");
                    }
                }
            } else if json {
                println!("{}", serde_json::to_string_pretty(&doctor_json)?);
            } else {
                println!(
                    "Bus Badger Hardware Doctor ({}/{})",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                );
                println!("  Drivers ({}):", drivers.len());
                for d in &drivers {
                    println!("    [OK] {:<10} {}", d.id, d.name);
                }
                println!("  DSLogic FPGA Bitstreams ({}):", dslogic_bitstreams.len());
                for b in &dslogic_bitstreams {
                    let ok = b["available"].as_bool().unwrap_or(false);
                    println!(
                        "    [{}] {}  {} ({} bytes)",
                        if ok { "OK" } else { "MISSING" },
                        b["vid_pid"].as_str().unwrap_or(""),
                        b["bitstream"].as_str().unwrap_or(""),
                        b["size_bytes"].as_u64().unwrap_or(0)
                    );
                }
                println!("  FX2LAFW Firmware ({}):", fx2_fw_status.profiles.len());
                for p in &fx2_fw_status.profiles {
                    println!(
                        "    [{}] {}  {} ({})",
                        if p.installed { "OK" } else { "MISSING" },
                        p.vid_pid,
                        p.filename,
                        p.model
                    );
                }
                if !fx2_fw_status.all_installed {
                    println!("    Tip: run `bus-badger-cli firmware install` to download & cache sigrok fx2lafw firmware.");
                }
                for failure in &diagnosis.scan_errors {
                    println!(
                        "  [FAIL] {} could not scan for devices: {}",
                        failure.driver_id, failure.error
                    );
                }
                println!("  Connected Devices: {}", diagnosis.device_checks.len());
                for check in &diagnosis.device_checks {
                    let ok = check.status == bus_badger_driver_api::AccessStatus::Ok;
                    println!(
                        "    [{}] {} ({}): {}",
                        if ok { "OK" } else { "FAIL" },
                        check.device_id,
                        check.model,
                        if ok {
                            check.detail.as_str()
                        } else {
                            check.status.label()
                        }
                    );
                }
                if diagnosis.issues.is_empty() {
                    println!("  Result: OK - no problems found.");
                } else {
                    println!("  Result: {} problem(s) found:", diagnosis.issues.len());
                    for (i, issue) in diagnosis.issues.iter().enumerate() {
                        let subject = issue.device_id.as_deref().unwrap_or(&issue.driver_id);
                        println!("    {}. [{}] {}: {}", i + 1, issue.kind, subject, issue.summary);
                        if let Some(fix) = &issue.fix {
                            println!("       Fix: {fix}");
                        }
                    }
                }
                println!("  USB Setup Note: {usb_hint}");
            }
        }

        Commands::Firmware { action } => match action {
            FirmwareAction::Status { json } => {
                let status = bus_badger_drivers::fx2lafw::firmware::fx2lafw_firmware_status();
                if json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    println!(
                        "FX2LAFW Firmware Cache: {}",
                        status.install_dir.as_deref().unwrap_or("(unavailable)")
                    );
                    println!(
                        "Upstream Release: v{} ({})",
                        status.release_version, status.license
                    );
                    for p in &status.profiles {
                        println!(
                            "  [{}] {}  {:<28} {}",
                            if p.installed { "OK" } else { "MISSING" },
                            p.vid_pid,
                            p.filename,
                            p.resolved_path.as_deref().unwrap_or("-")
                        );
                    }
                    if !status.all_installed {
                        println!(
                            "\nRun `bus-badger-cli firmware install` to download and cache all fx2lafw firmware files."
                        );
                    }
                }
            }
            FirmwareAction::Install { dir, json } => {
                let res = bus_badger_drivers::fx2lafw::firmware::download_and_install_fx2lafw_firmware(dir)
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!(
                        "Installed {} fx2lafw firmware file(s) (v{}, SHA-256 verified) into {}",
                        res.installed_files.len(),
                        res.version,
                        res.install_dir
                    );
                    for f in &res.installed_files {
                        println!("  - {f}");
                    }
                }
            }
            FirmwareAction::Import {
                file,
                name,
                dir,
                json,
            } => {
                let res = bus_badger_drivers::fx2lafw::firmware::import_local_fx2lafw_firmware(
                    &file,
                    name.as_deref(),
                    dir,
                )
                .map_err(|e| anyhow!("{e}"))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!(
                        "Imported {} firmware file(s) into {}",
                        res.installed_files.len(),
                        res.install_dir
                    );
                    for f in &res.installed_files {
                        println!("  - {f}");
                    }
                }
            }
        },

        Commands::Mcp => {
            run_stdio_server(engine).await?;
        }
    }

    Ok(())
}

fn print_capture_summary(summary: &bus_badger_mcp::CaptureSummary) {
    let trig_str = summary
        .trigger_sample
        .map(|s| format!(" | Trigger: sample {s}"))
        .unwrap_or_default();
    let stop_str = summary
        .stop_reason
        .as_deref()
        .map(|r| format!(" | Stop reason: {r}"))
        .unwrap_or_default();
    println!(
        "Rate: {} | Samples: {} | Duration: {:.3} ms | Channels: {}{}{}",
        format_sr_samplerate(summary.sample_rate),
        summary.sample_count,
        summary.duration_seconds * 1_000.0,
        summary.num_channels,
        trig_str,
        stop_str
    );
    println!(
        "\n{:<4} {:<14} {:<8} {:<10} {:<14} EST FREQ(Hz)",
        "CH", "NAME", "EDGES", "DUTY %", "MIN PULSE(us)"
    );
    for ch in &summary.channels {
        let min_p = ch
            .min_pulse_us
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "-".into());
        let freq = ch
            .estimated_freq_hz
            .map(|v| format!("{v:.1}"))
            .unwrap_or_else(|| "-".into());
        println!(
            "{:<4} {:<14} {:<8} {:<10.1} {:<14} {}",
            ch.channel,
            ch.name,
            ch.edge_count,
            ch.duty_cycle * 100.0,
            min_p,
            freq
        );
    }
}

fn parse_cli_triggers(
    stage_specs: &[String],
    pre_trigger: f32,
) -> Result<Option<bus_badger_core::TriggerSpec>> {
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};
    if stage_specs.is_empty() {
        return Ok(None);
    }
    let mut stages = Vec::with_capacity(stage_specs.len());
    for spec in stage_specs {
        let mut conditions = BTreeMap::new();
        for item in spec.split(',').filter(|s| !s.trim().is_empty()) {
            let (ch_str, cond_str) = item.split_once('=').ok_or_else(|| {
                anyhow!("invalid trigger condition '{item}' (expected ch=cond, e.g. 0=r)")
            })?;
            let ch: usize = ch_str
                .trim()
                .parse()
                .with_context(|| format!("invalid trigger channel '{ch_str}'"))?;
            let cond = match cond_str.trim().to_ascii_lowercase().as_str() {
                "0" | "l" | "low" => TriggerCondition::Low,
                "1" | "h" | "high" => TriggerCondition::High,
                "r" | "rising" => TriggerCondition::Rising,
                "f" | "falling" => TriggerCondition::Falling,
                "c" | "e" | "either" | "change" => TriggerCondition::EitherEdge,
                other => {
                    bail!(
                        "invalid trigger condition '{other}' on channel {ch} (expected 0/low, 1/high, r/rising, f/falling, or c/either)"
                    )
                }
            };
            conditions.insert(ch, cond);
        }
        stages.push(TriggerStage {
            conditions,
            repeat_count: 1,
        });
    }
    Ok(Some(TriggerSpec {
        stages,
        pre_trigger_ratio: pre_trigger.clamp(0.0, 0.9),
    }))
}

fn parse_kv_channels(items: &[String]) -> Result<BTreeMap<String, usize>> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, v) = item
            .split_once('=')
            .ok_or_else(|| anyhow!("invalid channel mapping '{item}' (expected name=index)"))?;
        let idx: usize = v
            .parse()
            .with_context(|| format!("invalid channel index '{v}' for '{k}'"))?;
        map.insert(k.to_string(), idx);
    }
    Ok(map)
}

fn parse_kv_options(items: &[String]) -> Result<BTreeMap<String, Value>> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, v) = item
            .split_once('=')
            .ok_or_else(|| anyhow!("invalid option '{item}' (expected key=value)"))?;
        let val = if let Ok(n) = v.parse::<u64>() {
            Value::from(n)
        } else if let Ok(f) = v.parse::<f64>() {
            Value::from(f)
        } else if v.eq_ignore_ascii_case("true") {
            Value::from(true)
        } else if v.eq_ignore_ascii_case("false") {
            Value::from(false)
        } else {
            Value::from(v.to_string())
        };
        map.insert(k.to_string(), val);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus_badger_core::TriggerCondition;

    #[test]
    fn parse_cli_triggers_handles_multistage_aliases_and_clamping() {
        assert!(parse_cli_triggers(&[], 0.1).unwrap().is_none());

        let spec = parse_cli_triggers(
            &[
                "0=r,1=low,2=HIGH".to_string(),
                "3=falling,4=c,5=either".to_string(),
            ],
            1.5, // should clamp to 0.9
        )
        .unwrap()
        .unwrap();

        assert_eq!(spec.stages.len(), 2);
        assert!((spec.pre_trigger_ratio - 0.9).abs() < 1e-6);
        assert_eq!(spec.stages[0].conditions[&0], TriggerCondition::Rising);
        assert_eq!(spec.stages[0].conditions[&1], TriggerCondition::Low);
        assert_eq!(spec.stages[0].conditions[&2], TriggerCondition::High);
        assert_eq!(spec.stages[1].conditions[&3], TriggerCondition::Falling);
        assert_eq!(spec.stages[1].conditions[&4], TriggerCondition::EitherEdge);
        assert_eq!(spec.stages[1].conditions[&5], TriggerCondition::EitherEdge);

        // Negative pre-trigger ratio clamps to 0.0
        let spec_neg = parse_cli_triggers(&["0=1".to_string()], -0.5)
            .unwrap()
            .unwrap();
        assert_eq!(spec_neg.pre_trigger_ratio, 0.0);

        // Invalid syntax / unknown condition / non-numeric channel fail cleanly
        assert!(parse_cli_triggers(&["0:r".to_string()], 0.1).is_err());
        assert!(parse_cli_triggers(&["abc=r".to_string()], 0.1).is_err());
        assert!(parse_cli_triggers(&["0=bogus".to_string()], 0.1).is_err());
    }

    #[test]
    fn parse_kv_channels_and_options_handle_types_and_errors() {
        let chs = parse_kv_channels(&["rx=0".into(), "clk=7".into()]).unwrap();
        assert_eq!(chs["rx"], 0);
        assert_eq!(chs["clk"], 7);
        assert!(parse_kv_channels(&["rx".into()]).is_err());
        assert!(parse_kv_channels(&["rx=notanumber".into()]).is_err());

        let opts = parse_kv_options(&[
            "baud=115200".into(),
            "gain=1.5".into(),
            "invert=true".into(),
            "cs_active_low=FALSE".into(),
            "parity=even".into(),
        ])
        .unwrap();
        assert_eq!(opts["baud"], Value::from(115_200u64));
        assert_eq!(opts["gain"], Value::from(1.5f64));
        assert_eq!(opts["invert"], Value::from(true));
        assert_eq!(opts["cs_active_low"], Value::from(false));
        assert_eq!(opts["parity"], Value::from("even"));
        assert!(parse_kv_options(&["missing_equals".into()]).is_err());
    }

    #[test]
    fn clap_parses_dslogic_capture_flags() {
        let cli = Cli::try_parse_from([
            "bus-badger-cli",
            "capture",
            "--device",
            "dslogic",
            "--rate",
            "50000000",
            "--samples",
            "100000",
            "--mode",
            "buffer",
            "--vth",
            "1.65",
            "--channels",
            "0,1,2,3",
            "--rle",
            "--trigger",
            "0=r,1=0",
            "--trigger",
            "2=f",
            "--pre-trigger",
            "0.2",
        ])
        .unwrap();

        match cli.command {
            Commands::Capture {
                device,
                rate,
                samples,
                mode,
                vth,
                channels,
                rle,
                triggers,
                pre_trigger,
                ..
            } => {
                assert_eq!(device, "dslogic");
                assert_eq!(rate, 50_000_000);
                assert_eq!(samples, 100_000);
                assert!(matches!(mode, ModeArg::Buffer));
                assert_eq!(vth, Some(1.65));
                assert_eq!(channels, vec![0, 1, 2, 3]);
                assert!(rle);
                assert_eq!(triggers, vec!["0=r,1=0", "2=f"]);
                assert!((pre_trigger - 0.2).abs() < 1e-6);
            }
            _ => panic!("expected Capture subcommand"),
        }
    }

    #[test]
    fn clap_parses_continuous_and_max_memory_flags() {
        let cli = Cli::try_parse_from([
            "bus-badger-cli",
            "capture",
            "--device",
            "fx2lafw",
            "--rate",
            "1000000",
            "--continuous",
            "--max-memory-mb",
            "2048",
        ])
        .unwrap();

        match cli.command {
            Commands::Capture {
                device,
                rate,
                continuous,
                max_memory_mb,
                ..
            } => {
                assert_eq!(device, "fx2lafw");
                assert_eq!(rate, 1_000_000);
                assert!(continuous);
                assert_eq!(max_memory_mb, Some(2048));
            }
            _ => panic!("expected Capture subcommand"),
        }
    }

    #[test]
    fn clap_parses_firmware_subcommands() {
        let cli_status =
            Cli::try_parse_from(["bus-badger-cli", "firmware", "status", "--json"]).unwrap();
        assert!(matches!(
            cli_status.command,
            Commands::Firmware {
                action: FirmwareAction::Status { json: true }
            }
        ));

        let cli_install = Cli::try_parse_from([
            "bus-badger-cli",
            "firmware",
            "install",
            "--dir",
            "/tmp/fw",
        ])
        .unwrap();
        assert!(matches!(
            cli_install.command,
            Commands::Firmware {
                action: FirmwareAction::Install { dir: Some(_), json: false }
            }
        ));

        let cli_import = Cli::try_parse_from([
            "bus-badger-cli",
            "firmware",
            "import",
            "fx2lafw-saleae-logic.fw",
            "--name",
            "fx2lafw-saleae-logic.fw",
        ])
        .unwrap();
        assert!(matches!(
            cli_import.command,
            Commands::Firmware {
                action: FirmwareAction::Import { .. }
            }
        ));
    }
}

