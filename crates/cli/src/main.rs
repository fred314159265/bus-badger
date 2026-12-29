use anyhow::{anyhow, bail, Context, Result};
use bus_badger_core::format_sr_samplerate;
use bus_badger_driver_api::{CaptureConfig, CaptureMode};
use bus_badger_decoders::DecodeProgress;
use bus_badger_mcp::{
    normalize_export_format, run_stdio_server, DecodeQuery, DecodeRunControl, SessionEngine,
    SessionError,
};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod can_trace;
mod uart_trace;
mod clock_trace;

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

/// When `decode` reports its progress on stderr.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ProgressArg {
    /// When stderr is a terminal and the decode has been running for over a second
    Auto,
    /// From the start; one line per update when stderr is not a terminal
    Always,
    Never,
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

        /// Comma-separated 0-based channel indices to enable (e.g. `--channels 0,1,2,3`; default: as many as the device can record at this rate)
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

        /// How long to wait for the trigger before giving up, e.g. `30s`, `2m`, `1500ms`
        /// (a bare number is seconds; minimum 1s, default 30s). `0` waits until the trigger
        /// fires or you press Ctrl+C. Sets the driver option `trigger_timeout_ms`.
        #[arg(long = "trigger-timeout", value_name = "DURATION")]
        trigger_timeout: Option<String>,

        /// Driver option in `key=value` format (repeatable, e.g. `--option scenario=mixed`)
        #[arg(long = "option")]
        options: Vec<String>,

        /// Output file path (format inferred from extension unless `--format` is passed)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output format override (`sr`, `vcd`, `csv`)
        #[arg(long)]
        format: Option<String>,

        /// Replace the output file if it already exists
        #[arg(long)]
        force: bool,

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

        /// Decoder option `key=value` (repeatable, e.g. `--option baud=115200`). The
        /// `decoders` command lists every decoder's options. For CAN, `detail=fields` adds
        /// each frame's fields, errors and CRC pair, and `detail=bits` also the wire bits.
        /// UART accepts `auto_baud=true`, optional -c tx=1, and `detail=bits` for sampling
        /// positions and timing estimates. Bit positions are absolute sample indices.
        /// SPI and I2C accept detail=bits and optional min_setup_ns, min_hold_ns,
        /// min_low_ns, max_low_ns and min_high_ns. For I2C, transactions=true groups
        /// repeated STARTs. Use pec=true only for SMBus traffic carrying a PEC byte.
        /// Set trace_start_sample=N to move the 512-word detail window.
        #[arg(long = "option")]
        options: Vec<String>,

        /// Decode from this sample on. For CAN, start at least seven bit times before the
        /// frame, so that the decoder sees the idle bus first
        #[arg(long, value_name = "SAMPLE")]
        start_sample: Option<u64>,

        /// Stop decoding at this sample (exclusive)
        #[arg(long, value_name = "SAMPLE")]
        end_sample: Option<u64>,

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

        /// Stop the decoder after this many frames (counted before `--frame-type` and
        /// `--limit` apply). The output then covers only the start of the capture, and says so
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_frames: Option<u64>,

        /// Report decode progress on stderr
        #[arg(long, value_enum, default_value_t = ProgressArg::Auto)]
        progress: ProgressArg,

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

        /// Detection rule: `runt` (`runt-ratio`), `single` (`single-sample`), `max-ns`
        /// (`max-width-ns`) or `max-samples` (`max-width-samples`); `_` works in place of `-`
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

    /// Convert a .sr capture file to VCD or CSV (or re-save it as .sr)
    Convert {
        /// Path to the sigrok .sr file to read
        input: PathBuf,

        /// Output file path (format inferred from extension unless `--format` is passed)
        output: PathBuf,

        /// Output format override (`vcd`, `csv`, `sr`)
        #[arg(long)]
        format: Option<String>,

        /// Replace the output file if it already exists
        #[arg(long)]
        force: bool,

        /// Output a machine-readable JSON summary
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

impl Commands {
    /// Whether this invocation asked for machine-readable output, in which case a failure
    /// is reported as a JSON document too.
    fn wants_json(&self) -> bool {
        match self {
            Commands::Devices { json }
            | Commands::Capture { json, .. }
            | Commands::Info { json, .. }
            | Commands::Edges { json, .. }
            | Commands::Decoders { json }
            | Commands::Decode { json, .. }
            | Commands::Glitches { json, .. }
            | Commands::Convert { json, .. }
            | Commands::Doctor { json, .. } => *json,
            Commands::Firmware { action } => match action {
                FirmwareAction::Status { json }
                | FirmwareAction::Install { json, .. }
                | FirmwareAction::Import { json, .. } => *json,
            },
            Commands::Mcp => false,
        }
    }
}

/// The JSON document printed on stdout when a `--json` invocation fails, so that stdout is
/// valid JSON whether the command succeeded or not. `causes` lists the error chain,
/// outermost first; `message` is the same chain joined with `: `.
fn json_error(kind: &str, causes: Vec<String>) -> Value {
    serde_json::json!({
        "ok": false,
        "error": {
            "kind": kind,
            "message": causes.join(": "),
            "causes": causes,
        }
    })
}

fn print_json_error(kind: &str, causes: Vec<String>) {
    let doc = json_error(kind, causes);
    println!(
        "{}",
        serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
    );
}

/// Exit status of a command stopped with Ctrl+C (128 + SIGINT, as shells report it).
const EXIT_INTERRUPTED: u8 = 130;

/// The error of a command that was stopped with Ctrl+C after it printed what it had and a
/// note on stderr. `main` prints nothing more for it (in particular no second JSON
/// document) and exits with [`EXIT_INTERRUPTED`].
#[derive(Debug)]
struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

/// Ctrl+C handling for a long-running command that can stop cleanly.
///
/// The first Ctrl+C sets the cancel flag: the command finishes what it is doing, prints
/// what it has and exits with [`EXIT_INTERRUPTED`]. A second one ends the process at once,
/// for work that does not look at the flag (a script decoder, loading a huge file), unless
/// the result is already being printed.
struct InterruptWatch {
    cancel: Arc<AtomicBool>,
    printing: Arc<AtomicBool>,
}

impl InterruptWatch {
    async fn install(json: bool) -> Self {
        Self::install_with_notice(json, "Interrupted: stopping").await
    }

    /// `notice` is what the first Ctrl+C says is happening.
    async fn install_with_notice(json: bool, notice: &'static str) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let printing = Arc::new(AtomicBool::new(false));
        let mut first = Box::pin(tokio::signal::ctrl_c());
        // Poll once now: that installs the handler before any slow work starts, rather
        // than whenever the task below first gets to run.
        let already = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(first.as_mut(), cx).is_ready())
        })
        .await;
        let (cancel_flag, printing_flag) = (Arc::clone(&cancel), Arc::clone(&printing));
        tokio::spawn(async move {
            if !already && first.await.is_err() {
                return;
            }
            cancel_flag.store(true, Ordering::SeqCst);
            eprintln!("\n{notice} (press Ctrl+C again to quit at once)...");
            if tokio::signal::ctrl_c().await.is_ok() && !printing_flag.load(Ordering::SeqCst) {
                if json {
                    print_json_error(
                        "interrupted",
                        vec!["interrupted before any result was available".to_string()],
                    );
                }
                std::process::exit(i32::from(EXIT_INTERRUPTED));
            }
        });
        Self { cancel, printing }
    }

    fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    fn requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// The result is about to be printed: from here on Ctrl+C no longer cuts the output
    /// off (which would leave half a JSON document on stdout).
    fn output_starts(&self) {
        self.printing.store(true, Ordering::SeqCst);
    }
}

/// Decode progress on stderr: a line rewritten in place on a terminal, plain lines
/// otherwise.
struct ProgressLine {
    mode: ProgressArg,
    terminal: bool,
    started: Instant,
    last: Option<Instant>,
    /// Whether anything was written (so the terminal line needs clearing at the end).
    shown: Arc<AtomicBool>,
}

impl ProgressLine {
    /// `auto` waits this long before showing anything: short decodes stay quiet.
    const AUTO_DELAY: Duration = Duration::from_secs(1);

    fn new(mode: ProgressArg) -> Self {
        Self {
            mode,
            terminal: std::io::stderr().is_terminal(),
            started: Instant::now(),
            last: None,
            shown: Arc::new(AtomicBool::new(false)),
        }
    }

    fn update(&mut self, progress: DecodeProgress) {
        let now = Instant::now();
        let wanted = match self.mode {
            ProgressArg::Never => false,
            ProgressArg::Always => true,
            ProgressArg::Auto => {
                self.terminal && now.duration_since(self.started) >= Self::AUTO_DELAY
            }
        };
        let interval = Duration::from_millis(if self.terminal { 100 } else { 1000 });
        if !wanted || self.last.is_some_and(|last| now.duration_since(last) < interval) {
            return;
        }
        self.last = Some(now);
        self.shown.store(true, Ordering::SeqCst);
        let text = format!(
            "Decoding: {:.0}% (sample {} of {}, {} frames)",
            progress.fraction() * 100.0,
            progress.position,
            progress.end_sample,
            progress.frames_emitted
        );
        let mut stderr = std::io::stderr().lock();
        // Progress is a courtesy: a closed stderr must not fail the decode.
        let _ = if self.terminal {
            write!(stderr, "\r{text}\x1b[K")
        } else {
            writeln!(stderr, "{text}")
        };
        let _ = stderr.flush();
    }

    /// Remove the in-place line once decoding is over.
    fn clear(terminal: bool, shown: &AtomicBool) {
        if terminal && shown.load(Ordering::SeqCst) {
            eprint!("\r\x1b[K");
        }
    }
}

/// Whether `--json` was passed, judged from the raw arguments (used only when argument
/// parsing itself failed, so there is no parsed command to ask).
fn raw_args_want_json(args: &[std::ffi::OsString]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| a.as_os_str() != "--")
        .any(|a| a.as_os_str() == "--json")
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&raw_args) {
        Ok(cli) => cli,
        Err(err) => {
            use clap::error::ErrorKind;
            let informational = matches!(
                err.kind(),
                ErrorKind::DisplayHelp
                    | ErrorKind::DisplayVersion
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            );
            if !informational && raw_args_want_json(&raw_args) {
                let rendered = err.render().to_string();
                print_json_error("usage", vec![rendered.trim().to_string()]);
                return ExitCode::from(2);
            }
            // Prints help/version to stdout (exit 0) or the usage error to stderr (exit 2).
            err.exit();
        }
    };

    let json_errors = cli.command.wants_json();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        // The command has already printed its (partial) result and said why it stopped.
        Err(err) if err.is::<Interrupted>() => ExitCode::from(EXIT_INTERRUPTED),
        Err(err) => {
            if json_errors {
                print_json_error("error", err.chain().map(ToString::to_string).collect());
            } else {
                eprintln!("Error: {err:?}");
            }
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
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
            trigger_timeout,
            options,
            output,
            format,
            force,
            json,
        } => {
            let trigger = parse_cli_triggers(&triggers, pre_trigger)?;
            let mut options = parse_kv_options(&options)?;
            apply_trigger_timeout(&mut options, trigger_timeout.as_deref())?;
            // Find out that the result cannot be saved before the device is touched, not
            // after a capture that may be impossible to repeat.
            let output = output
                .map(|path| CaptureOutput::check(path, format.as_deref(), force))
                .transpose()?;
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
                options,
            };

            // Ctrl+C is the normal way to end a continuous stream or a wait for the trigger
            // without a time limit, so stop the device cleanly instead of letting the signal
            // kill the process.
            let waits_forever = cfg.trigger.is_some()
                && cfg.options.get("trigger_timeout_ms").and_then(Value::as_u64) == Some(0);

            let mut summary = if continuous || waits_forever {
                let notice = if continuous {
                    "Stopping continuous stream"
                } else {
                    "Interrupted: stopping"
                };
                let interrupt = InterruptWatch::install_with_notice(json, notice).await;
                if waits_forever {
                    eprintln!("Waiting for the trigger without a time limit — press Ctrl+C to give up...");
                }
                if continuous {
                    eprintln!("Streaming continuously — press Ctrl+C to stop and save...");
                }
                let result = engine
                    .capture_cancellable(&device, &cfg, interrupt.cancel_flag())
                    .await;
                interrupt.output_starts();
                match result {
                    // Stopped before there was anything to keep.
                    Err(err) if interrupt.requested() => {
                        if json {
                            print_json_error("interrupted", vec![err.to_string()]);
                        } else {
                            eprintln!("Interrupted: {err}");
                        }
                        return Err(Interrupted.into());
                    }
                    other => other?,
                }
            } else {
                engine.capture(&device, &cfg).await?
            };

            let saved_to = match &output {
                Some(output) => {
                    let saved_to = output.save(&engine)?;
                    if saved_to != output.path {
                        summary.warnings.push(format!(
                            "'{}' was created by something else during the capture and was left alone; the capture was saved to '{}' instead.",
                            output.path.display(),
                            saved_to.display()
                        ));
                    }
                    Some(saved_to)
                }
                None => None,
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                print_capture_summary(&summary);
                if let Some(out_path) = saved_to {
                    println!("\nSaved capture to {}", out_path.display());
                }
                // In JSON mode the warnings are part of the summary (`warnings`). In text
                // mode they go to stderr so they are seen without polluting piped stdout.
                for warning in &summary.warnings {
                    eprintln!("warning: {warning}");
                }
            }
        }

        Commands::Info { file, json } => {
            // `info --json` prints the summary, which already carries `warnings`.
            let summary = load_capture_file(&mut engine, &file, json)?;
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
            let summary = load_capture_file(&mut engine, &file, false)?;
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
                    for o in &d.options {
                        let choices: Vec<String> = o.choices.iter().map(option_value_text).collect();
                        println!(
                            "      --option {}={}  {}{}",
                            o.id,
                            option_value_text(&o.default),
                            o.description,
                            if choices.is_empty() {
                                String::new()
                            } else {
                                format!(" [{}]", choices.join(", "))
                            }
                        );
                    }
                }
            }
        }

        Commands::Decode {
            file,
            decoder,
            script,
            channels,
            options,
            start_sample,
            end_sample,
            stack,
            input_channels,
            input_options,
            frame_type,
            limit,
            max_frames,
            progress,
            json,
        } => {
            if let (Some(start), Some(end)) = (start_sample, end_sample) {
                if start > end {
                    bail!("invalid sample window: --start-sample {start} is after --end-sample {end}");
                }
            }
            let interrupt = InterruptWatch::install(json).await;
            let summary = load_capture_file(&mut engine, &file, false)?;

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

            // The options a CAN decoder in this run gets: its own, or the upstream ones.
            let can_options = in_opt_map.clone().unwrap_or_else(|| opt_map.clone());
            let job = engine.prepare_decode(&DecodeQuery {
                decoder_id,
                channels: ch_map,
                options: opt_map,
                input_decoder: stack,
                input_channels: in_ch_map,
                input_options: in_opt_map,
                start_sample,
                end_sample,
                frame_type,
                limit,
                ..DecodeQuery::default()
            })?;

            // Decode on a blocking thread, so that Ctrl+C is seen while it runs.
            let mut line = ProgressLine::new(progress);
            let (terminal, shown) = (line.terminal, Arc::clone(&line.shown));
            let control = DecodeRunControl {
                cancel: Some(interrupt.cancel_flag()),
                max_frames: max_frames.map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
                progress: Some(Box::new(move |p| line.update(p))),
            };
            let outcome = tokio::task::spawn_blocking(move || job.run(control)).await;
            ProgressLine::clear(terminal, &shown);
            let res = outcome.context("the decode stopped unexpectedly")??;
            interrupt.output_starts();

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
                if let Some(estimate) = &res.uart_auto_baud {
                    if !res.frames.iter().any(|f| f.fields.contains_key("baud_confidence")) {
                        println!("{}", uart_trace::baud_description(
                            &estimate["baud"], estimate.get("baud_confidence"), estimate.get("baud_ambiguous"),
                        ));
                    }
                }
                if let Some(bus) = &res.bus_summary {
                    if let Some(issues) = bus["issues"].as_object() {
                        for (code, count) in issues {
                            if code == "single_sample_clock" {
                                let pulses = &bus["single_sample_clock_pulses"];
                                let pulse = if pulses == 1 { "pulse" } else { "pulses" };
                                let word = if count == 1 { "word" } else { "words" };
                                println!("  {code}  {pulses} {pulse} across {count} {word} in decode window");
                                if can_options.get("detail").and_then(Value::as_str) != Some("bits") {
                                    println!("    First pulse per word shown. Use --option detail=bits for all pulse locations.");
                                }
                            } else {
                                println!("  {code}  {count} in decode window");
                            }
                        }
                    }
                    if let Some(count) = bus["narrow_clock_phases"].as_u64() {
                        println!("  One-sample clock pulses in {count} SWD phases. Use --option detail=bits for positions.");
                    }
                    if let Some(acks) = bus["acks"].as_object() {
                        for (ack, count) in acks { println!("  ACK {ack}  {count} in decode window"); }
                    }
                    if let Some(checks) = bus["rom_crc_checks"].as_u64() {
                        println!("  {checks} ROM CRC checks in decode window");
                    }
                    if let Some(addresses) = bus["addresses"].as_object() {
                        for (addr, stats) in addresses {
                            println!("  {addr}  reads {}  writes {}  address NACKs {}  write NACKs {}",
                                stats["read"], stats["write"], stats["nack"], stats["write_nack"]);
                        }
                    }
                }
                if res.frames.iter().any(can_trace::has_bits) {
                    println!("{}", can_trace::WIRE_LEGEND);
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
                    if res.decoder_id == "uart" {
                        print!("{}", uart_trace::describe(f));
                    } else if matches!(res.decoder_id.as_str(), "i2c" | "spi" | "onewire" | "swd") {
                        print!("{}", clock_trace::describe(f));
                    } else {
                        print!("{}", can_trace::describe(f));
                    }
                }
                if res.decoder_id == "uart" {
                    if let Some(hint) = uart_trace::omitted_hint(&res.frames) {
                        println!("{hint}");
                    }
                }
                if matches!(res.decoder_id.as_str(), "i2c" | "spi" | "onewire" | "swd") {
                    let from = can_options.get("trace_start_sample").and_then(Value::as_u64).unwrap_or(0);
                    if let Some(f) = res.frames.iter().find(|f| f.start_sample >= from && f.fields.contains_key("clock_trace_omitted")) {
                        println!("Bit detail omitted. Use --option trace_start_sample={} to trace from this word.", f.start_sample);
                    }
                }
                if let Some(hint) =
                    can_trace::omitted_hint(&res.frames, summary.sample_rate, &can_options)
                {
                    println!("{hint}");
                }
            }

            // A decode that stopped early has printed what it got; say on stderr that it
            // is not everything (stdout stays exactly one result, valid JSON with --json).
            if let Some(truncation) = &res.truncation {
                let reached = format!(
                    "sample {} of {} ({} frame(s) decoded)",
                    truncation.decoded_until_sample,
                    truncation.range_end_sample,
                    truncation.decoded_frames
                );
                if truncation.is_cancelled() {
                    eprintln!("Interrupted: decoding stopped at {reached}. The output is incomplete.");
                    return Err(Interrupted.into());
                }
                eprintln!(
                    "Note: decoding stopped at --max-frames {}, at {reached}. The output is incomplete.",
                    truncation.max_frames.unwrap_or(truncation.decoded_frames)
                );
            } else if interrupt.requested() {
                // Ctrl+C came too late to stop anything (or during a script decoder,
                // which runs to its end).
                eprintln!("Note: the decode finished despite the interrupt. The output is complete.");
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
            let summary = load_capture_file(&mut engine, &file, false)?;
            let glitch_mode =
                parse_glitch_mode(&mode, ratio, max_ns, max_samples, summary.sample_rate)?;

            let scan = engine.scan_glitches(&channels, glitch_mode, limit)?;
            let glitches = &scan.glitches;
            let truncated_channels: Vec<_> =
                scan.channels.iter().filter(|c| c.is_truncated()).collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "file": file,
                        "sample_rate": summary.sample_rate,
                        "count": glitches.len(),
                        "truncated": scan.truncated,
                        "truncated_channels":
                            truncated_channels.iter().map(|c| c.channel).collect::<Vec<_>>(),
                        "channels": scan.channels,
                        "glitches": glitches
                    }))?
                );
            } else {
                if scan.truncated {
                    let found: u64 = scan.channels.iter().map(|c| c.found).sum();
                    let at_least = if scan.channels.iter().any(|c| c.found_is_lower_bound) {
                        "at least "
                    } else {
                        ""
                    };
                    println!(
                        "Glitches found: {at_least}{found} ({} shown, limited by --limit {limit})",
                        glitches.len()
                    );
                    println!("Not all glitches are shown for:");
                    for c in &truncated_channels {
                        println!(
                            "  D{:<2} ({:<10}) first {} of {}{}",
                            c.channel,
                            c.channel_name,
                            c.returned,
                            if c.found_is_lower_bound { "at least " } else { "" },
                            c.found
                        );
                    }
                } else {
                    println!("Glitches found: {}", glitches.len());
                }
                for g in glitches {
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

        Commands::Convert {
            input,
            output,
            format,
            force,
            json,
        } => {
            let fmt = match format {
                Some(f) => f,
                None => output
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .ok_or_else(|| {
                        anyhow!(
                            "cannot infer the output format: '{}' has no extension (use .vcd, .csv or .sr, or pass --format)",
                            output.display()
                        )
                    })?,
            };
            let summary = load_capture_file(&mut engine, &input, false)
                .with_context(|| format!("failed to read '{}'", input.display()))?;
            match engine.save_active_guarded(&output, &fmt, force) {
                Ok(()) => {}
                Err(err @ SessionError::FileExists(_)) => {
                    bail!("{err} (pass --force to replace it)")
                }
                Err(err) => return Err(err.into()),
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "input": input,
                        "output": output,
                        "format": fmt.to_ascii_lowercase(),
                        "sample_rate": summary.sample_rate,
                        "sample_count": summary.sample_count,
                        "num_channels": summary.num_channels,
                    }))?
                );
            } else {
                println!(
                    "Converted {} ({} samples, {} channels @ {}) to {} ({})",
                    input.display(),
                    summary.sample_count,
                    summary.num_channels,
                    format_sr_samplerate(summary.sample_rate),
                    output.display(),
                    fmt.to_ascii_lowercase()
                );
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

/// Load a capture file and report non-fatal load problems (assumed sample rate, skipped analog
/// channels, ...) on stderr, unless `warnings_in_output` says the caller prints them itself.
fn load_capture_file(
    engine: &mut SessionEngine,
    file: &std::path::Path,
    warnings_in_output: bool,
) -> std::result::Result<bus_badger_mcp::CaptureSummary, SessionError> {
    let summary = engine.load_sr_file(file)?;
    if !warnings_in_output {
        for warning in &summary.warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(summary)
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

/// Parse `glitches --mode`. Every rule has a short and a long name, and `-` and `_` are
/// interchangeable, so the CLI spelling (`single-sample`), the MCP spelling
/// (`single_sample`) and the short forms all work.
fn parse_glitch_mode(
    mode: &str,
    ratio: f64,
    max_ns: f64,
    max_samples: u64,
    sample_rate: u64,
) -> Result<bus_badger_core::GlitchMode> {
    use bus_badger_core::GlitchMode;
    let normalized = mode.trim().to_ascii_lowercase().replace('_', "-");
    Ok(match normalized.as_str() {
        "single" | "single-sample" => GlitchMode::SingleSample,
        "max-samples" | "max-width-samples" => GlitchMode::MaxWidthSamples {
            max_samples: max_samples.max(1),
        },
        "max-ns" | "max-width-ns" => {
            let samples = ((max_ns.max(1.0) / 1e9) * sample_rate as f64)
                .floor()
                .max(1.0) as u64;
            GlitchMode::MaxWidthSamples {
                max_samples: samples,
            }
        }
        "runt" | "runt-ratio" => GlitchMode::RuntRatio { ratio },
        _ => bail!(
            "unsupported glitch mode '{mode}' (expected runt / runt-ratio, single / single-sample, max-ns / max-width-ns, or max-samples / max-width-samples)"
        ),
    })
}

/// Where `capture -o` saves to, checked before the capture starts.
struct CaptureOutput {
    path: PathBuf,
    format: String,
    force: bool,
}

impl CaptureOutput {
    /// The format comes from `format`, else the file extension, else it is `sr`.
    fn check(path: PathBuf, format: Option<&str>, force: bool) -> Result<Self> {
        let format = format
            .or_else(|| path.extension().and_then(|e| e.to_str()))
            .unwrap_or("sr");
        let format = normalize_export_format(format)?;

        // `Path` ignores a trailing `/` or `/.`, but creating the file would fail on it.
        let text = path.to_string_lossy();
        let stem = text.strip_suffix('.').unwrap_or(&text);
        if path.file_name().is_none()
            || text.ends_with(std::path::is_separator)
            || stem.ends_with(std::path::is_separator)
        {
            bail!("cannot write '{}': it names a folder, not a file", path.display());
        }

        let folder = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        match std::fs::metadata(folder) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => bail!(
                "cannot write '{}': '{}' is not a folder",
                path.display(),
                folder.display()
            ),
            Err(err) => bail!(
                "cannot write '{}': cannot access the folder '{}' ({err})",
                path.display(),
                folder.display()
            ),
        }
        if path.is_dir() {
            bail!("cannot write '{}': it is a folder", path.display());
        }
        // Like the final save, count a dangling symlink as an existing file.
        if !force && path.symlink_metadata().is_ok() {
            bail!(
                "{} (pass --force to replace it)",
                SessionError::FileExists(path)
            );
        }
        Ok(Self { path, format, force })
    }

    /// Save the active capture and return where it went. If a file has appeared at the path
    /// since [`CaptureOutput::check`], neither it nor the capture is sacrificed: the capture
    /// goes to a free name next to it.
    fn save(&self, engine: &SessionEngine) -> Result<PathBuf> {
        const MAX_ALTERNATIVES: u32 = 1_000;
        let mut path = self.path.clone();
        let mut attempt = 0;
        loop {
            match engine.save_active_guarded(&path, &self.format, self.force) {
                Ok(()) => return Ok(path),
                Err(SessionError::FileExists(_)) if attempt < MAX_ALTERNATIVES => {
                    attempt += 1;
                    let mut name = self.path.file_stem().unwrap_or_default().to_os_string();
                    name.push(format!("-{attempt}"));
                    if let Some(ext) = self.path.extension() {
                        name.push(".");
                        name.push(ext);
                    }
                    path = self.path.with_file_name(name);
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
}

/// Parse `--trigger-timeout` into milliseconds: `1500ms`, `30s`, `2m`, or a bare number of
/// seconds (fractions allowed). `0` means no limit. The drivers never time out sooner than
/// one second, so shorter values are rejected instead of being silently rounded up.
fn parse_trigger_timeout_ms(spec: &str) -> Result<u64> {
    let text = spec.trim().to_ascii_lowercase();
    let (number, unit_ms) = if let Some(n) = text.strip_suffix("ms") {
        (n, 1.0)
    } else if let Some(n) = text.strip_suffix('s') {
        (n, 1_000.0)
    } else if let Some(n) = text.strip_suffix('m') {
        (n, 60_000.0)
    } else {
        (text.as_str(), 1_000.0)
    };
    let value: f64 = number.trim().parse().map_err(|_| {
        anyhow!("invalid --trigger-timeout '{spec}' (expected e.g. 30s, 2m, 1500ms, or a number of seconds)")
    })?;
    let ms = value * unit_ms;
    if ms == 0.0 {
        return Ok(0);
    }
    if !ms.is_finite() || ms < 1_000.0 {
        bail!("invalid --trigger-timeout '{spec}': the minimum is 1s (or 0 to wait until Ctrl+C)");
    }
    if ms > u64::MAX as f64 {
        bail!("invalid --trigger-timeout '{spec}': too large");
    }
    Ok(ms.round() as u64)
}

/// Fold `--trigger-timeout` into the driver options as `trigger_timeout_ms`.
fn apply_trigger_timeout(
    options: &mut BTreeMap<String, Value>,
    trigger_timeout: Option<&str>,
) -> Result<()> {
    let Some(spec) = trigger_timeout else {
        return Ok(());
    };
    if options.contains_key("trigger_timeout_ms") {
        bail!("--trigger-timeout and --option trigger_timeout_ms=... set the same thing; pass only one");
    }
    let timeout_ms = parse_trigger_timeout_ms(spec)?;
    options.insert("trigger_timeout_ms".into(), Value::from(timeout_ms));
    Ok(())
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

/// A decoder option's value as `--option key=value` takes it: strings without quotes.
fn option_value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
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

    #[test]
    fn glitch_modes_accept_short_long_hyphen_and_underscore_spellings() {
        use bus_badger_core::GlitchMode;
        let parse = |mode: &str| parse_glitch_mode(mode, 0.5, 2_000.0, 7, 1_000_000).unwrap();

        // `glitches capture.sr --mode single-sample` is what the README documents.
        for mode in ["single", "single-sample", "single_sample", "SINGLE-SAMPLE", " single "] {
            assert!(matches!(parse(mode), GlitchMode::SingleSample), "{mode}");
        }
        for mode in ["runt", "runt-ratio", "runt_ratio"] {
            assert!(
                matches!(parse(mode), GlitchMode::RuntRatio { ratio } if ratio == 0.5),
                "{mode}"
            );
        }
        for mode in ["max-samples", "max_samples", "max-width-samples", "max_width_samples"] {
            assert!(
                matches!(parse(mode), GlitchMode::MaxWidthSamples { max_samples: 7 }),
                "{mode}"
            );
        }
        // 2000 ns at 1 MHz is 2 samples.
        for mode in ["max-ns", "max_ns", "max-width-ns", "max_width_ns"] {
            assert!(
                matches!(parse(mode), GlitchMode::MaxWidthSamples { max_samples: 2 }),
                "{mode}"
            );
        }

        let err = parse_glitch_mode("singlesample", 0.5, 1.0, 1, 1).unwrap_err();
        assert!(err.to_string().contains("unsupported glitch mode 'singlesample'"));
        assert!(err.to_string().contains("single-sample"));
    }

    #[test]
    fn trigger_timeout_parses_durations_and_maps_to_the_driver_option() {
        assert_eq!(parse_trigger_timeout_ms("30s").unwrap(), 30_000);
        assert_eq!(parse_trigger_timeout_ms("30").unwrap(), 30_000);
        assert_eq!(parse_trigger_timeout_ms("1.5").unwrap(), 1_500);
        assert_eq!(parse_trigger_timeout_ms("1500ms").unwrap(), 1_500);
        assert_eq!(parse_trigger_timeout_ms(" 2M ").unwrap(), 120_000);
        // 0 is "no limit", in any unit.
        for zero in ["0", "0s", "0ms", "0.0"] {
            assert_eq!(parse_trigger_timeout_ms(zero).unwrap(), 0, "{zero:?}");
        }
        for bad in ["", "soon", "0.5s", "999ms", "-3s", "nan", "inf", "1h"] {
            assert!(parse_trigger_timeout_ms(bad).is_err(), "{bad:?}");
        }

        let mut options = parse_kv_options(&["filter=1t".to_string()]).unwrap();
        apply_trigger_timeout(&mut options, None).unwrap();
        assert!(!options.contains_key("trigger_timeout_ms"));
        apply_trigger_timeout(&mut options, Some("45s")).unwrap();
        assert_eq!(options["trigger_timeout_ms"], Value::from(45_000u64));
        assert_eq!(options["filter"], Value::from("1t"));

        // Saying it twice is ambiguous, so it is an error rather than a silent winner.
        let mut options = parse_kv_options(&["trigger_timeout_ms=5000".to_string()]).unwrap();
        let err = apply_trigger_timeout(&mut options, Some("45s")).unwrap_err();
        assert!(err.to_string().contains("pass only one"));
        assert_eq!(options["trigger_timeout_ms"], Value::from(5_000u64));
    }

    #[tokio::test]
    async fn a_file_that_appears_during_the_capture_is_kept_and_so_is_the_capture() {
        let dir = std::env::temp_dir().join(format!("bus_badger_cli_race_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.sr");
        let output = CaptureOutput::check(path.clone(), None, false).unwrap();

        let mut engine = SessionEngine::with_defaults();
        let cfg = CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 1_000,
            ..CaptureConfig::default()
        };
        engine.capture("demo", &cfg).await.unwrap();
        std::fs::write(&path, "someone else's").unwrap();
        std::fs::write(dir.join("run-1.sr"), "also taken").unwrap();

        let saved_to = output.save(&engine).unwrap();
        assert_eq!(saved_to, dir.join("run-2.sr"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "someone else's");
        assert_eq!(engine.load_sr_file(&saved_to).unwrap().sample_count, 1_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_errors_carry_the_whole_error_chain() {
        let err = anyhow!("disk is full").context("failed to save capture");
        let doc = json_error("error", err.chain().map(ToString::to_string).collect());
        assert_eq!(doc["ok"], Value::Bool(false));
        assert_eq!(doc["error"]["kind"], "error");
        assert_eq!(doc["error"]["message"], "failed to save capture: disk is full");
        assert_eq!(
            doc["error"]["causes"],
            serde_json::json!(["failed to save capture", "disk is full"])
        );

        let args = |list: &[&str]| -> Vec<std::ffi::OsString> {
            list.iter().map(std::ffi::OsString::from).collect()
        };
        assert!(raw_args_want_json(&args(&["cli", "info", "x.sr", "--json"])));
        assert!(!raw_args_want_json(&args(&["cli", "info", "x.sr"])));
        // Anything after `--` is a positional value, not a flag.
        assert!(!raw_args_want_json(&args(&["cli", "info", "--", "--json"])));
        // The program name itself never counts.
        assert!(!raw_args_want_json(&args(&["--json"])));
    }
}
