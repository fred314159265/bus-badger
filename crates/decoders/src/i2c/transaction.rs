//! One-byte lookahead for SMBus packet error checking. Only the optional
//! transaction row buffers more, and only one bounded part at a time.
use crate::clocked::issue;
use crate::stream::{Emitter, Flow};
use bus_badger_core::{DecodedFrame, FrameSeverity};
use serde_json::json;
use std::fmt::Write;

pub(super) struct Transactions {
    id: u64,
    summaries: bool,
    pec: bool,
    crc: Option<u8>,
    payload: usize,
    pending: Option<DecodedFrame>,
    batch: Vec<DecodedFrame>,
    continuation: bool,
}

impl Transactions {
    pub fn new(summaries: bool, pec: bool) -> Self {
        Self {
            id: 0,
            summaries,
            pec,
            crc: None,
            payload: 0,
            pending: None,
            batch: Vec::new(),
            continuation: false,
        }
    }

    pub fn push(&mut self, mut f: DecodedFrame, out: &mut Emitter<'_, '_>) -> Flow {
        let stop = f.frame_type == "stop";
        if let Some(mut prev) = self.pending.take() {
            if (stop || f.frame_type == "repeated_start")
                && prev.fields["rw"] == "read"
                && prev.fields["ack"] == true
            {
                let sample = prev.end_sample - 1;
                issue(
                    &mut prev,
                    "bus",
                    "read_end_ack",
                    sample,
                    "Controller ACKed the final read byte before STOP or repeated START",
                );
            }
            if let Some(crc) = self.crc {
                let byte = prev.fields["value"].as_u64().unwrap() as u8;
                // A standalone Send/Receive Byte has no separate checksum.
                // A NACK before the final byte also invalidates PEC coverage.
                if (stop && self.payload == 0) || (!stop && prev.fields["ack"] == false) {
                    self.crc = None;
                } else if stop {
                    prev.fields.insert("pec_expected".into(), json!(crc));
                    prev.fields.insert("pec_ok".into(), json!(byte == crc));
                    prev.label = format!(
                        "PEC {} {}",
                        prev.label,
                        if byte == crc { "OK" } else { "FAIL" }
                    );
                    if byte != crc {
                        let sample = prev.start_sample;
                        issue(
                            &mut prev,
                            "integrity",
                            "pec_mismatch",
                            sample,
                            format!("Received PEC 0x{byte:02X}, expected 0x{crc:02X}"),
                        );
                    }
                } else {
                    self.payload += 1;
                    self.crc = Some(update_crc(crc, byte));
                }
            }
            self.emit(prev, out)?;
        }
        f.fields.insert("transaction".into(), json!(self.id));
        match f.frame_type.as_str() {
            "start" => {
                self.payload = 0;
                self.crc = self.pec.then_some(0);
            }
            "address" => {
                if f.fields.contains_key("ten_bit")
                    || f.fields["ack"] == false
                    || f.fields["address"].as_u64().unwrap() >= 0x78
                {
                    self.crc = None;
                } else if let Some(crc) = self.crc {
                    let raw = (f.fields["address"].as_u64().unwrap() as u8) << 1
                        | u8::from(f.fields["rw"] == "read");
                    self.crc = Some(update_crc(crc, raw));
                }
            }
            "data" if self.crc.is_some() || f.fields["rw"] == "read" => {
                self.pending = Some(f);
                return Ok(());
            }
            "incomplete_byte" => self.crc = None,
            _ => {}
        }
        let end = f.end_sample;
        self.emit(f, out)?;
        if stop {
            self.flush(end, true, out)?;
            self.id += 1;
            self.continuation = false;
        }
        Ok(())
    }

    fn emit(&mut self, f: DecodedFrame, out: &mut Emitter<'_, '_>) -> Flow {
        if !self.summaries {
            return out.emit(f);
        }
        if self.batch.len() == 256 && f.frame_type != "stop" {
            self.flush(f.start_sample, false, out)?;
            self.continuation = true;
        }
        self.batch.push(f);
        Ok(())
    }

    pub fn finish(&mut self, end: u64, out: &mut Emitter<'_, '_>) -> Flow {
        if let Some(f) = self.pending.take() {
            self.emit(f, out)?;
        }
        self.flush(end, false, out)
    }

    fn flush(&mut self, end: u64, complete: bool, out: &mut Emitter<'_, '_>) -> Flow {
        use FrameSeverity::*;
        let Some(first) = self.batch.first() else {
            return Ok(());
        };
        let mut label = String::new();
        if self.continuation {
            label.push('…');
        }
        let mut severity = Normal;
        let mut bytes = 0;
        for f in &self.batch {
            severity = crate::clocked::strongest(severity, f.severity);
            match f.frame_type.as_str() {
                "address" => {
                    if label == "…" {
                        label.push(' ');
                    } else if !label.is_empty() {
                        label.push_str(" → ");
                    }
                    label.push_str(f.label.trim_end_matches(" ACK"));
                }
                "data" => {
                    if bytes < 16 {
                        let _ = write!(label, " {:02X}", f.fields["value"].as_u64().unwrap());
                        if f.fields["ack"] == false && f.fields["rw"] == "write" {
                            label.push_str(" NACK");
                        }
                    } else if bytes == 16 {
                        label.push_str(" …");
                    }
                    bytes += 1;
                }
                "incomplete_byte" => label.push_str(" partial"),
                _ => {}
            }
        }
        if label.is_empty() {
            label.push_str("No address");
        }
        if !complete && !label.ends_with('…') {
            label.push_str(" …");
        }
        let summary = DecodedFrame::new(first.start_sample, end, "transaction", label)
            .with_row(1)
            .with_field("transaction", self.id)
            .with_field("data_bytes", bytes)
            .with_field("complete", complete && !self.continuation)
            .with_field("continuation", self.continuation)
            .with_field("stop_seen", complete)
            .with_severity(severity);
        // Row zero wins ties at the start of the transfer.
        let mut frames = self.batch.drain(..);
        out.emit(frames.next().unwrap())?;
        out.emit(summary)?;
        for frame in frames {
            out.emit(frame)?;
        }
        Ok(())
    }
}

// SMBus PEC, polynomial x^8 + x^2 + x + 1, MSB first.
fn update_crc(mut crc: u8, byte: u8) -> u8 {
    crc ^= byte;
    for _ in 0..8 {
        crc = if crc & 0x80 != 0 {
            (crc << 1) ^ 7
        } else {
            crc << 1
        };
    }
    crc
}
