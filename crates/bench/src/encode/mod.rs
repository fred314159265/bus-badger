//! Protocol traffic with known contents: each encoder writes the signal to a [`Timeline`] and
//! returns what a correct decoder must report.
//!
//! The encoders are written from the protocol specifications and share no code with
//! `bus-badger-decoders`; `tests/encoders_vs_real_captures.rs` compares their output with
//! recordings of real devices.

pub mod can;
pub mod i2c;
pub mod i2s;
pub mod onewire;
pub mod spi;
pub mod swd;
pub mod uart;

use crate::signal::Timeline;
use bus_badger_core::FrameSeverity;
use serde::Serialize;
use serde_json::Value;

/// One frame the decoder must report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Expected {
    pub frame_type: &'static str,
    /// When it starts, in cycles from the start of the timeline.
    pub start: f64,
    pub severity: FrameSeverity,
    /// Fields that must have these values. Others are not checked.
    pub fields: Vec<(&'static str, Value)>,
}

impl Expected {
    pub fn new(frame_type: &'static str, start: f64) -> Self {
        Self { frame_type, start, severity: FrameSeverity::Normal, fields: Vec::new() }
    }

    pub fn severity(mut self, severity: FrameSeverity) -> Self {
        self.severity = severity;
        self
    }

    pub fn field(mut self, name: &'static str, value: impl Into<Value>) -> Self {
        self.fields.push((name, value.into()));
        self
    }
}

/// Encoded traffic of one decoder test.
#[derive(Debug, Clone)]
pub struct Traffic {
    pub timeline: Timeline,
    pub expected: Vec<Expected>,
    /// Duration of the shortest thing that must be resolved (usually half a clock period or
    /// one bit), in cycles.
    pub shortest: f64,
    /// How far (in cycles) a frame may start from where the encoder says it does. The exact
    /// start is a matter of definition; one bit is always enough.
    pub start_slack: f64,
}
