//! Optional wire observations. The parser supplies field boundaries as it reads the
//! capture, so changes in timing, stuffing and partial frames need no second decoder.
use bus_badger_core::DecodedFrame;
use serde_json::json;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Detail {
    Summary,
    Fields,
    Bits,
    Omitted,
}

// The number of bits and fields per frame is itself bounded by the CAN FD layout.
// Also bound the number of detailed frames retained by collecting sinks and IPC.
pub(super) const TRACE_LIMIT: usize = 512;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Field {
    Named(&'static str),
    Data(usize),
}

struct Bit {
    start: u64,
    sample: u64,
    level: u8,
    kind: char,
    phase: char,
    field: Field,
    issue: Option<&'static str>,
}

pub(super) struct Trace {
    detail: Detail,
    field: Field,
    bits: Vec<Bit>,
    pub fast: bool,
}

impl Trace {
    pub fn new(detail: Detail) -> Self {
        Self {
            detail,
            field: Field::Named("SOF"),
            bits: Vec::new(),
            fast: false,
        }
    }

    pub fn name(&mut self, name: &'static str) {
        self.field = Field::Named(name);
    }

    pub fn byte(&mut self, index: usize) {
        self.field = Field::Data(index);
    }

    pub fn rename(&mut self, from: &'static str, to: &'static str) {
        for bit in &mut self.bits {
            if bit.field == Field::Named(from) {
                bit.field = Field::Named(to);
            }
        }
    }

    pub fn delay_ack(&mut self) {
        self.rename("ACK", "CRC delimiter");
        self.rename("ACK delimiter", "ACK");
    }

    pub fn push(&mut self, start: u64, sample: u64, level: u8) {
        if matches!(self.detail, Detail::Fields | Detail::Bits) {
            self.bits.push(Bit {
                start,
                sample,
                level,
                kind: '.',
                phase: if self.fast { 'D' } else { 'N' },
                field: self.field,
                issue: None,
            });
        }
    }

    pub fn kind(&mut self, kind: char) {
        if let Some(bit) = self.bits.last_mut() {
            bit.kind = kind;
        }
    }

    pub fn recovered_stuff(&mut self, next: u64) {
        if let Some(mut data) = self.bits.pop() {
            self.push(data.start.min(next - 1), next - 1, data.level ^ 1);
            self.kind('r');
            data.start = next;
            data.kind = '.';
            self.bits.push(data);
        }
    }

    pub fn fault(&mut self, reason: &'static str) {
        if let Some(bit) = self.bits.last_mut() {
            bit.issue = Some(reason);
        }
    }

    pub fn attach(self, frame: DecodedFrame) -> DecodedFrame {
        let end = frame.end_sample;
        self.finish(frame, end, &[])
    }

    /// A parse can abort before a flag, or run into a following frame due to
    /// a corrupt DLC. Never present speculative bits as part of a valid field.
    pub fn finish(mut self, mut frame: DecodedFrame, stop: u64, tail: &[(&str, u64)]) -> DecodedFrame {
        match self.detail {
            Detail::Summary => return frame,
            Detail::Omitted => return frame.with_field("can_trace_omitted", json!(true)),
            _ => {}
        }
        self.bits.retain(|b| b.sample < stop);
        let mut fields = Vec::new();
        let mut rest = self.bits.as_slice();
        while let Some(first) = rest.first() {
            let count = rest.iter().take_while(|b| b.field == first.field).count();
            let group = &rest[..count];
            rest = &rest[count..];
            let name = match first.field {
                Field::Named(s) => s.to_string(),
                Field::Data(i) => format!("D{i}"),
            };
            let end = rest.first().map_or(stop, |b| b.start);
            let mut span = json!({"name":name,"start_sample":first.start,"end_sample":end});
            let value = group
                .iter()
                .filter(|b| b.kind == '.')
                .fold(0u32, |v, b| (v << 1) | u32::from(b.level));
            span["value"] = json!(value);
            if name == "SBC" {
                if let Some(v) = frame.fields.get("stuff_count") {
                    span["value"] = v.clone();
                }
            }
            let interrupted = rest.is_empty()
                && (!tail.is_empty()
                    || matches!(frame.frame_type.as_str(), "stuff_error" | "truncated_frame"));
            if interrupted {
                span.as_object_mut().unwrap().remove("value");
            }
            if let Some(b) = group.iter().find(|b| b.issue.is_some()) {
                span["issue"] = json!(b.issue);
                span["error_sample"] = json!(b.sample);
            } else if rest.is_empty() && frame.frame_type == "truncated_frame" {
                span["issue"] = json!("Incomplete at end of decode range");
            } else if interrupted {
                span["issue"] = json!("Field interrupted");
            } else {
                let reason = match name.as_str() {
                    "CRC" if frame.fields.get("crc_ok") == Some(&json!(false)) => Some("CRC mismatch"),
                    "SBC" if frame.fields.get("stuff_count_ok") == Some(&json!(false)) => {
                        Some("Stuff count mismatch")
                    }
                    "Parity" if frame.fields.get("stuff_count_parity_ok") == Some(&json!(false)) => {
                        Some("Incorrect stuff count parity")
                    }
                    "ACK" if frame.fields.get("ack") == Some(&json!(false)) => Some("No acknowledgement"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    span["issue"] = json!(reason);
                }
            }
            fields.push(span);
        }
        let mut start = stop;
        for &(name, end) in tail {
            if end > start {
                fields.push(json!({"name":name,"start_sample":start,"end_sample":end}));
                start = end;
            }
        }
        let mut trace = json!({"fields":fields});
        if self.detail == Detail::Bits {
            trace["bits"] = json!({
                "samples":self.bits.iter().map(|b|b.sample).collect::<Vec<_>>(),
                "values":self.bits.iter().map(|b|char::from(b'0'+b.level)).collect::<String>(),
                "kinds":self.bits.iter().map(|b|b.kind).collect::<String>(),
                "phases":self.bits.iter().map(|b|b.phase).collect::<String>()
            });
        }
        frame.fields.insert("can_trace".into(), trace);
        frame
    }
}
