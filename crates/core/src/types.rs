use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Metadata for a single digital capture channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelInfo {
    pub index: usize,
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

fn default_enabled() -> bool {
    true
}

impl ChannelInfo {
    pub fn new(index: usize, name: impl Into<String>) -> Self {
        Self {
            index,
            name: name.into(),
            enabled: true,
            color: None,
        }
    }
}

/// A digital logic level transition on a single channel.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Edge {
    /// 0-based sample index where the new level first appears.
    pub sample: u64,
    /// New logic level after the edge (`0` or `1`).
    pub level: u8,
}

/// Per-channel statistical summary for quick inspection and LLM analysis.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChannelStats {
    pub channel: usize,
    pub name: String,
    pub sample_count: u64,
    pub initial_level: u8,
    pub final_level: u8,
    pub edge_count: u64,
    pub rising_edges: u64,
    pub falling_edges: u64,
    pub high_samples: u64,
    pub duty_cycle: f64,
    pub min_pulse_samples: Option<u64>,
    pub max_pulse_samples: Option<u64>,
    pub min_pulse_us: Option<f64>,
    pub max_pulse_us: Option<f64>,
    pub estimated_freq_hz: Option<f64>,
}

/// Edge or level condition for a trigger stage.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TriggerCondition {
    Low,
    High,
    Rising,
    Falling,
    EitherEdge,
}

/// Single-stage trigger specification (extensible to multi-stage DSLogic hardware triggers).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TriggerStage {
    /// Map of channel index -> condition required in this stage.
    pub conditions: BTreeMap<usize, TriggerCondition>,
    /// Minimum repeat count before advancing stage (default 1).
    #[serde(default = "default_repeat")]
    pub repeat_count: u32,
}

fn default_repeat() -> u32 {
    1
}

/// Full capture trigger specification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TriggerSpec {
    pub stages: Vec<TriggerStage>,
    /// Pre-trigger buffer ratio in `[0.0, 1.0]` (e.g. `0.1` keeps 10% before trigger).
    #[serde(default = "default_pre_trigger")]
    pub pre_trigger_ratio: f32,
}

fn default_pre_trigger() -> f32 {
    0.1
}

/// Severity tag for decoded frames (used by UI coloring and anomaly queries).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrameSeverity {
    #[default]
    Normal,
    Info,
    Warning,
    Error,
}

/// Saleae FrameV2-inspired structured protocol annotation emitted by both
/// Tier-1 native Rust decoders and Tier-2 hot-reload JS decoders / HLAs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecodedFrame {
    pub start_sample: u64,
    pub end_sample: u64,
    pub frame_type: String,
    pub label: String,
    #[serde(default)]
    pub fields: BTreeMap<String, Value>,
    #[serde(default)]
    pub row: u8,
    #[serde(default)]
    pub severity: FrameSeverity,
}

impl DecodedFrame {
    pub fn new(
        start_sample: u64,
        end_sample: u64,
        frame_type: impl Into<String>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            start_sample,
            end_sample,
            frame_type: frame_type.into(),
            label: label.into(),
            fields: BTreeMap::new(),
            row: 0,
            severity: FrameSeverity::Normal,
        }
    }

    pub fn with_field(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    pub fn with_row(mut self, row: u8) -> Self {
        self.row = row;
        self
    }

    pub fn with_severity(mut self, severity: FrameSeverity) -> Self {
        self.severity = severity;
        self
    }
}

/// Detection rule for finding narrow/anomalous pulses across channels.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum GlitchMode {
    /// Any pulse strictly <= `max_samples` wide.
    MaxWidthSamples { max_samples: u64 },
    /// Single-sample spikes (`width == 1`).
    SingleSample,
    /// Runt pulses narrower than `ratio * median_pulse_width` on that channel
    /// (prevents false-flagging fast clocks like 25 MHz SPI_CLK).
    RuntRatio { ratio: f64 },
}

/// A detected glitch or anomalous narrow pulse on a digital channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GlitchPulse {
    pub channel: usize,
    pub channel_name: String,
    pub start_sample: u64,
    pub end_sample: u64,
    pub width_samples: u64,
    pub width_us: f64,
    /// Logic level during the glitch pulse (`1` = high spike, `0` = low dropout).
    pub level: u8,
}

/// Result of [`crate::CaptureStore::scan_glitches_in_range`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GlitchScan {
    /// Sorted by start sample.
    pub glitches: Vec<GlitchPulse>,
    /// Whether any channel has more glitches than were returned.
    pub truncated: bool,
    /// One entry per scanned channel, in channel order, including channels without glitches.
    pub channels: Vec<GlitchChannelCount>,
}

/// How many glitches one channel has, and how many of them a [`GlitchScan`] returned.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GlitchChannelCount {
    pub channel: usize,
    pub channel_name: String,
    pub found: u64,
    pub returned: usize,
    /// Counting stopped early: the channel has more than `found` glitches.
    pub found_is_lower_bound: bool,
}

impl GlitchChannelCount {
    pub fn is_truncated(&self) -> bool {
        self.found_is_lower_bound || self.found > self.returned as u64
    }
}

/// Measurement of the contiguous logic pulse (HIGH or LOW) containing a queried sample.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PulseMeasurement {
    pub channel: usize,
    pub channel_name: String,
    /// Logic level during the pulse (`0` = LOW, `1` = HIGH).
    pub level: u8,
    /// Sample index where this pulse starts (`0` if unbounded on the left).
    pub start_sample: u64,
    /// Sample index where this pulse ends (`sample_count` if unbounded on the right).
    pub end_sample: u64,
    /// `true` iff both start and end are bounded by real signal transitions.
    pub bounded: bool,
    pub width_samples: u64,
    pub width_us: f64,
    /// Full cycle period to the adjacent same-polarity edge, if available.
    pub period_us: Option<f64>,
    /// Instantaneous frequency `1 / period`, if available.
    pub freq_hz: Option<f64>,
    /// Percentage of the full cycle spent in this pulse, if available.
    pub duty_percent: Option<f64>,
}

/// Visible and nearest off-screen edge positions for a single channel relative to a viewport.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelActivityBounds {
    pub channel: usize,
    /// Earliest edge inside `[start_sample, end_sample)`.
    pub first_visible_edge: Option<u64>,
    /// Latest edge inside `[start_sample, end_sample)`.
    pub last_visible_edge: Option<u64>,
    /// Nearest edge strictly before `start_sample`.
    pub prev_offscreen_edge: Option<u64>,
    /// Nearest edge at or after `end_sample`.
    pub next_offscreen_edge: Option<u64>,
}


