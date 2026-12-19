use bus_badger_core::{
    export_csv, export_vcd, load_sr, save_sr, CaptureStore, ChannelStats, DecodedFrame, Edge,
    GlitchMode, GlitchPulse, SummaryBin,
};
use bus_badger_decoders::{DecodeRequest, DecoderMeta, DecoderRegistry};
use bus_badger_driver_api::{CaptureConfig, DeviceInfo, DriverRegistry, DriverSummary};
use bus_badger_script_runtime::{ScriptDecoder, ScriptDecoderKind, ScriptDecoderMeta};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("no active capture loaded; run `capture` or `load_capture` first")]
    NoActiveCapture,

    #[error("decoder '{0}' not found in native Rust or loaded script decoders")]
    DecoderNotFound(String),

    #[error("core error: {0}")]
    Core(#[from] bus_badger_core::CoreError),

    #[error("driver error: {0}")]
    Driver(#[from] bus_badger_driver_api::DriverError),

    #[error("decoder error: {0}")]
    Decoder(#[from] bus_badger_decoders::DecoderError),

    #[error("script error: {0}")]
    Script(#[from] bus_badger_script_runtime::ScriptError),

    #[error("invalid request: {0}")]
    InvalidRequest(String),
}

pub type Result<T> = std::result::Result<T, SessionError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureSummary {
    pub sample_rate: u64,
    pub sample_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_sample: Option<u64>,
    pub duration_seconds: f64,
    pub num_channels: usize,
    pub channels: Vec<ChannelStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodeRunResult {
    pub decoder_id: String,
    pub total_frames: usize,
    pub returned_frames: usize,
    pub frames: Vec<DecodedFrame>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllDecodersInfo {
    pub native_rust: Vec<DecoderMeta>,
    pub script_js: Vec<ScriptDecoderMeta>,
}

/// Shared stateful engine backing the headless MCP server, CLI pipelines,
/// and (in Phase 3) the live Tauri desktop UI.
pub struct SessionEngine {
    drivers: DriverRegistry,
    decoders: DecoderRegistry,
    script_decoders: BTreeMap<String, ScriptDecoder>,
    active_capture: Option<CaptureStore>,
}

impl SessionEngine {
    pub fn new(drivers: DriverRegistry, decoders: DecoderRegistry) -> Self {
        Self {
            drivers,
            decoders,
            script_decoders: BTreeMap::new(),
            active_capture: None,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(
            bus_badger_drivers::default_registry(),
            bus_badger_decoders::default_registry(),
        )
    }

    pub fn list_drivers(&self) -> Vec<DriverSummary> {
        self.drivers.list_drivers()
    }

    pub async fn scan_devices(&self) -> Vec<DeviceInfo> {
        self.drivers.scan_all().await
    }

    pub async fn capture(
        &mut self,
        device_selector: &str,
        config: &CaptureConfig,
    ) -> Result<CaptureSummary> {
        let mut dev = self.drivers.open_device(device_selector).await?;
        let store = dev.capture(config).await?;
        self.active_capture = Some(store);
        self.capture_summary()
    }

    pub fn load_sr_file(&mut self, path: impl AsRef<Path>) -> Result<CaptureSummary> {
        let mut store = load_sr(path)?;
        store.build_pyramids();
        self.active_capture = Some(store);
        self.capture_summary()
    }

    pub fn save_active(&self, path: impl AsRef<Path>, format: &str) -> Result<()> {
        let store = self
            .active_capture
            .as_ref()
            .ok_or(SessionError::NoActiveCapture)?;
        match format.to_ascii_lowercase().as_str() {
            "sr" | "sigrok" => save_sr(store, path)?,
            "vcd" => export_vcd(store, path)?,
            "csv" => export_csv(store, path)?,
            other => {
                return Err(SessionError::InvalidRequest(format!(
                    "unsupported export format '{other}' (expected sr, vcd, or csv)"
                )))
            }
        }
        Ok(())
    }

    pub fn capture_summary(&self) -> Result<CaptureSummary> {
        let store = self
            .active_capture
            .as_ref()
            .ok_or(SessionError::NoActiveCapture)?;
        let mut stats = Vec::with_capacity(store.num_channels());
        for ch in 0..store.num_channels() {
            stats.push(store.channel_stats(ch)?);
        }
        Ok(CaptureSummary {
            sample_rate: store.sample_rate(),
            sample_count: store.sample_count(),
            trigger_sample: store.trigger_sample(),
            duration_seconds: store.duration_seconds(),
            num_channels: store.num_channels(),
            channels: stats,
        })
    }

    pub fn inspect_edges(
        &self,
        channel: usize,
        start_sample: u64,
        end_sample: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Edge>> {
        let store = self
            .active_capture
            .as_ref()
            .ok_or(SessionError::NoActiveCapture)?;
        let end = end_sample.unwrap_or_else(|| store.sample_count());
        Ok(store.edges_in_range(channel, start_sample, end, Some(limit))?)
    }

    pub fn query_bins(
        &mut self,
        channel: usize,
        start_sample: u64,
        end_sample: Option<u64>,
        num_bins: usize,
    ) -> Result<Vec<SummaryBin>> {
        let store = self
            .active_capture
            .as_mut()
            .ok_or(SessionError::NoActiveCapture)?;
        let end = end_sample.unwrap_or_else(|| store.sample_count());
        Ok(store.query_bins(channel, start_sample, end, num_bins)?)
    }

    pub fn active_sample_rate(&self) -> Result<u64> {
        let store = self
            .active_capture
            .as_ref()
            .ok_or(SessionError::NoActiveCapture)?;
        Ok(store.sample_rate())
    }

    pub fn find_glitches(
        &self,
        channels: &[usize],
        mode: GlitchMode,
        max_results: usize,
    ) -> Result<Vec<GlitchPulse>> {
        let store = self
            .active_capture
            .as_ref()
            .ok_or(SessionError::NoActiveCapture)?;
        Ok(store.find_glitches(channels, mode, max_results)?)
    }

    pub fn list_decoders(&self) -> AllDecodersInfo {
        AllDecodersInfo {
            native_rust: self.decoders.list(),
            script_js: self
                .script_decoders
                .values()
                .map(|s| s.meta.clone())
                .collect(),
        }
    }

    pub fn load_script_decoder(&mut self, source: String) -> Result<ScriptDecoderMeta> {
        let compiled = ScriptDecoder::compile(source)?;
        let meta = compiled.meta.clone();
        self.script_decoders.insert(meta.id.clone(), compiled);
        Ok(meta)
    }

    pub fn delete_script_decoder(&mut self, id: &str) -> bool {
        self.script_decoders.remove(id).is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_decoder(
        &self,
        decoder_id: &str,
        channels: BTreeMap<String, usize>,
        options: BTreeMap<String, Value>,
        input_decoder: Option<&str>,
        input_channels: Option<BTreeMap<String, usize>>,
        input_options: Option<BTreeMap<String, Value>>,
        frame_type_filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<DecodeRunResult> {
        let store = self
            .active_capture
            .as_ref()
            .ok_or(SessionError::NoActiveCapture)?;

        let (all_frames, logs) = if let Some(native) = self.decoders.get(decoder_id) {
            let req = DecodeRequest {
                channels,
                options,
                start_sample: None,
                end_sample: None,
            };
            (native.decode(store, &req)?, Vec::new())
        } else if let Some(script) = self.script_decoders.get(decoder_id) {
            let upstream = if script.meta.kind == ScriptDecoderKind::Hla || input_decoder.is_some()
            {
                let base_id = input_decoder
                    .or(script.meta.input_decoder.as_deref())
                    .ok_or_else(|| {
                        SessionError::InvalidRequest(
                            "HLA decoder requires `input_decoder` (either in script `meta` or call args)".into(),
                        )
                    })?;
                let base_channels = input_channels.unwrap_or_else(|| channels.clone());
                let base_options = input_options.unwrap_or_default();
                let req = DecodeRequest {
                    channels: base_channels,
                    options: base_options,
                    start_sample: None,
                    end_sample: None,
                };
                if let Some(native_base) = self.decoders.get(base_id) {
                    native_base.decode(store, &req)?
                } else if let Some(script_base) = self.script_decoders.get(base_id) {
                    script_base
                        .run(store, &req.channels, &req.options, &[])?
                        .frames
                } else {
                    return Err(SessionError::DecoderNotFound(base_id.to_string()));
                }
            } else {
                Vec::new()
            };

            let out = script.run(store, &channels, &options, &upstream)?;
            (out.frames, out.logs)
        } else {
            return Err(SessionError::DecoderNotFound(decoder_id.to_string()));
        };

        let filtered: Vec<DecodedFrame> = match frame_type_filter {
            Some(ft) => all_frames
                .into_iter()
                .filter(|f| f.frame_type == ft)
                .collect(),
            None => all_frames,
        };

        let total_frames = filtered.len();
        let page: Vec<DecodedFrame> = filtered.into_iter().skip(offset).take(limit).collect();
        let returned_frames = page.len();

        Ok(DecodeRunResult {
            decoder_id: decoder_id.to_string(),
            total_frames,
            returned_frames,
            frames: page,
            logs,
        })
    }
}
