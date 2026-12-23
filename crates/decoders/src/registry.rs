use crate::stream::{self, DecodeControl, DecodeSummary, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DecoderError {
    #[error("decoder '{0}' not found")]
    NotFound(String),

    #[error("missing required channel '{0}'")]
    MissingChannel(String),

    #[error("invalid option '{0}': {1}")]
    InvalidOption(String, String),

    #[error("core error: {0}")]
    Core(#[from] bus_badger_core::CoreError),
}

pub type Result<T> = std::result::Result<T, DecoderError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelDecl {
    pub id: String,
    pub name: String,
    pub required: bool,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptionDecl {
    pub id: String,
    pub name: String,
    pub description: String,
    pub default: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecoderMeta {
    pub id: String,
    pub name: String,
    pub description: String,
    pub tier: String,
    pub channels: Vec<ChannelDecl>,
    pub options: Vec<OptionDecl>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DecodeRequest {
    /// Mapping from decoder channel id (e.g. `"rx"`, `"scl"`) to capture channel index.
    pub channels: BTreeMap<String, usize>,
    /// Option overrides (e.g. `{"baud": 115200}`).
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    /// Optional sample window `[start_sample, end_sample)` for windowed decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_sample: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_sample: Option<u64>,
}

impl DecodeRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_channel(mut self, id: impl Into<String>, channel: usize) -> Self {
        self.channels.insert(id.into(), channel);
        self
    }

    pub fn with_option(mut self, id: impl Into<String>, value: Value) -> Self {
        self.options.insert(id.into(), value);
        self
    }

    /// Decode only `[start, end)` (`None` = from the first / to the last sample).
    pub fn with_range(mut self, start: Option<u64>, end: Option<u64>) -> Self {
        self.start_sample = start;
        self.end_sample = end;
        self
    }

    /// The sample range `[start, end)` this request covers on `capture`, clamped to the
    /// capture length; `None` when it is empty.
    pub fn sample_range(&self, capture: &CaptureStore) -> Option<(u64, u64)> {
        let start = self.start_sample.unwrap_or(0);
        let end = self
            .end_sample
            .unwrap_or(capture.sample_count())
            .min(capture.sample_count());
        (start < end).then_some((start, end))
    }

    pub fn required_channel(&self, id: &str) -> Result<usize> {
        self.channels
            .get(id)
            .copied()
            .ok_or_else(|| DecoderError::MissingChannel(id.to_string()))
    }

    pub fn optional_channel(&self, id: &str) -> Option<usize> {
        self.channels.get(id).copied()
    }

    pub fn option_u64(&self, id: &str, default: u64) -> Result<u64> {
        match self.options.get(id) {
            None => Ok(default),
            Some(Value::Number(n)) => n
                .as_u64()
                .ok_or_else(|| DecoderError::InvalidOption(id.into(), "expected unsigned integer".into())),
            Some(Value::String(s)) => s
                .parse::<u64>()
                .map_err(|_| DecoderError::InvalidOption(id.into(), format!("invalid integer '{s}'"))),
            Some(_) => Err(DecoderError::InvalidOption(
                id.into(),
                "expected unsigned integer".into(),
            )),
        }
    }

    pub fn option_f64(&self, id: &str, default: f64) -> Result<f64> {
        match self.options.get(id) {
            None => Ok(default),
            Some(Value::Number(n)) => n
                .as_f64()
                .ok_or_else(|| DecoderError::InvalidOption(id.into(), "expected number".into())),
            Some(Value::String(s)) => s
                .parse::<f64>()
                .map_err(|_| DecoderError::InvalidOption(id.into(), format!("invalid number '{s}'"))),
            Some(_) => Err(DecoderError::InvalidOption(
                id.into(),
                "expected number".into(),
            )),
        }
    }

    pub fn option_bool(&self, id: &str, default: bool) -> Result<bool> {
        match self.options.get(id) {
            None => Ok(default),
            Some(Value::Bool(b)) => Ok(*b),
            Some(Value::String(s)) => match s.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" => Ok(false),
                _ => Err(DecoderError::InvalidOption(
                    id.into(),
                    format!("invalid boolean '{s}'"),
                )),
            },
            Some(Value::Number(n)) => Ok(n.as_u64().unwrap_or(0) != 0),
            Some(_) => Err(DecoderError::InvalidOption(
                id.into(),
                "expected boolean".into(),
            )),
        }
    }

    /// Option keys in this request that the decoder does not declare, in sorted order.
    ///
    /// Decoders only look up the options they know, so such a key (a typo like `baudrate`,
    /// or an option of another decoder) has no effect at all.
    pub fn unknown_option_keys(&self, meta: &DecoderMeta) -> Vec<String> {
        self.options
            .keys()
            .filter(|key| !meta.options.iter().any(|decl| &decl.id == *key))
            .cloned()
            .collect()
    }

    /// Strict check: an error naming the valid keys if the request carries an option the
    /// decoder does not declare.
    ///
    /// `decode` itself does not fail on unknown options, because existing callers (saved
    /// desktop sessions with legacy keys) rely on that; it reports them as warning frames
    /// instead (see `unknown_option_frames`). Callers that want a hard failure call this
    /// first.
    pub fn reject_unknown_options(&self, meta: &DecoderMeta) -> Result<()> {
        match self.unknown_option_keys(meta).into_iter().next() {
            None => Ok(()),
            Some(key) => Err(DecoderError::InvalidOption(
                key,
                format!(
                    "unknown option for decoder '{}' ({})",
                    meta.id,
                    valid_options_text(meta)
                ),
            )),
        }
    }

    /// One warning frame per unknown option key, placed on the first sample of the decoded
    /// range. Empty when every option is known, or when the range is empty.
    pub fn unknown_option_frames(&self, meta: &DecoderMeta, capture: &CaptureStore) -> Vec<DecodedFrame> {
        let Some((start, _)) = self.sample_range(capture) else {
            return Vec::new();
        };
        let valid: Vec<&str> = meta.options.iter().map(|decl| decl.id.as_str()).collect();
        self.unknown_option_keys(meta)
            .into_iter()
            .map(|key| {
                DecodedFrame::new(
                    start,
                    start + 1,
                    "unknown_option",
                    format!("Unknown option '{key}' ignored ({})", valid_options_text(meta)),
                )
                .with_severity(FrameSeverity::Warning)
                .with_field("option", Value::from(key))
                .with_field("valid_options", Value::from(valid.clone()))
            })
            .collect()
    }

    pub fn option_str<'a>(&'a self, id: &str, default: &'a str) -> Result<&'a str> {
        match self.options.get(id) {
            None => Ok(default),
            Some(Value::String(s)) => Ok(s.as_str()),
            Some(_) => Err(DecoderError::InvalidOption(
                id.into(),
                "expected string".into(),
            )),
        }
    }
}

fn valid_options_text(meta: &DecoderMeta) -> String {
    if meta.options.is_empty() {
        "this decoder has no options".to_string()
    } else {
        let ids: Vec<&str> = meta.options.iter().map(|decl| decl.id.as_str()).collect();
        format!("valid options: {}", ids.join(", "))
    }
}

/// Tier-1 compiled native Rust protocol decoder trait.
pub trait ProtocolDecoder: Send + Sync {
    fn meta(&self) -> DecoderMeta;

    /// Decode the requested range and return every frame.
    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>>;

    /// Decode the requested range, handing each frame to `sink` as soon as it is known, in
    /// the order `decode` returns them. `control` adds cancellation, progress reporting and
    /// a frame cap; the returned summary says how many frames were delivered and whether
    /// the decode ran to the end of the range.
    ///
    /// The built-in decoders stream: they hold neither the frames nor the signal edges of
    /// the whole capture. The default implementation is for decoders that only implement
    /// `decode`: it decodes everything first and then feeds the sink.
    fn decode_stream(
        &self,
        capture: &CaptureStore,
        request: &DecodeRequest,
        sink: &mut dyn FrameSink,
        control: DecodeControl<'_>,
    ) -> Result<DecodeSummary> {
        let frames = self.decode(capture, request)?;
        stream::replay(frames, capture, request, sink, control)
    }

    /// Every `frame_type` this decoder can put on a frame, the warnings shared by all
    /// built-in decoders (`unknown_option`) included. Clients use it to offer frame-type
    /// filters; `tests/frame_types.rs` fails when a built-in decoder emits a type it does
    /// not list here. The default, for decoders that do not declare their types, is empty.
    fn frame_types(&self) -> &'static [&'static str] {
        &[]
    }
}

#[derive(Default)]
pub struct DecoderRegistry {
    decoders: Vec<Arc<dyn ProtocolDecoder>>,
}

impl DecoderRegistry {
    pub fn new() -> Self {
        Self {
            decoders: Vec::new(),
        }
    }

    pub fn register<D: ProtocolDecoder + 'static>(&mut self, decoder: D) {
        self.decoders.push(Arc::new(decoder));
    }

    pub fn list(&self) -> Vec<DecoderMeta> {
        self.decoders.iter().map(|d| d.meta()).collect()
    }

    /// The frame types decoder `id` declares (see [`ProtocolDecoder::frame_types`]), or
    /// `None` when no such decoder is registered.
    pub fn frame_types(&self, id: &str) -> Option<&'static [&'static str]> {
        self.decoders
            .iter()
            .find(|d| d.meta().id == id)
            .map(|d| d.frame_types())
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn ProtocolDecoder>> {
        self.decoders.iter().find(|d| d.meta().id == id).cloned()
    }

    pub fn decode(
        &self,
        decoder_id: &str,
        capture: &CaptureStore,
        request: &DecodeRequest,
    ) -> Result<Vec<DecodedFrame>> {
        let dec = self
            .get(decoder_id)
            .ok_or_else(|| DecoderError::NotFound(decoder_id.to_string()))?;
        dec.decode(capture, request)
    }

    /// Streaming decode by decoder id; see [`ProtocolDecoder::decode_stream`].
    pub fn decode_stream(
        &self,
        decoder_id: &str,
        capture: &CaptureStore,
        request: &DecodeRequest,
        sink: &mut dyn FrameSink,
        control: DecodeControl<'_>,
    ) -> Result<DecodeSummary> {
        let dec = self
            .get(decoder_id)
            .ok_or_else(|| DecoderError::NotFound(decoder_id.to_string()))?;
        dec.decode_stream(capture, request, sink, control)
    }

    /// Strict validation of a request's option keys against the decoder's declared options
    /// (see `DecodeRequest::reject_unknown_options`). Does not decode anything.
    pub fn check_options(&self, decoder_id: &str, request: &DecodeRequest) -> Result<()> {
        let dec = self
            .get(decoder_id)
            .ok_or_else(|| DecoderError::NotFound(decoder_id.to_string()))?;
        request.reject_unknown_options(&dec.meta())
    }
}
