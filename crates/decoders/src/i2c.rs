use crate::registry::{ChannelDecl, DecodeRequest, DecoderMeta, ProtocolDecoder, Result};
use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use serde_json::json;

pub struct I2cDecoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusEventKind {
    SclRise,
    SdaFall,
    SdaRise,
}

#[derive(Debug, Clone, Copy)]
struct BusEvent {
    sample: u64,
    kind: BusEventKind,
}

impl ProtocolDecoder for I2cDecoder {
    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "i2c".into(),
            name: "I2C".into(),
            description: "Inter-Integrated Circuit decoder detecting START, REPEATED START, 7-bit address + R/W, data bytes, ACK/NACK, and STOP".into(),
            tier: "rust".into(),
            channels: vec![
                ChannelDecl {
                    id: "scl".into(),
                    name: "SCL".into(),
                    required: true,
                    description: "I2C Serial Clock".into(),
                },
                ChannelDecl {
                    id: "sda".into(),
                    name: "SDA".into(),
                    required: true,
                    description: "I2C Serial Data".into(),
                },
            ],
            options: vec![],
        }
    }

    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        let scl_ch = request.required_channel("scl")?;
        let sda_ch = request.required_channel("sda")?;

        let start = request.start_sample.unwrap_or(0);
        let end = request
            .end_sample
            .unwrap_or(capture.sample_count())
            .min(capture.sample_count());
        if start >= end {
            return Ok(Vec::new());
        }

        // Gather relevant edges on SCL and SDA via fast word-level scanning, then merge-sort.
        let scl_edges = capture.edges_in_range(scl_ch, start, end, None)?;
        let sda_edges = capture.edges_in_range(sda_ch, start, end, None)?;

        let mut events = Vec::with_capacity(scl_edges.len() + sda_edges.len());
        for e in scl_edges {
            if e.level == 1 {
                events.push(BusEvent {
                    sample: e.sample,
                    kind: BusEventKind::SclRise,
                });
            }
        }
        for e in sda_edges {
            events.push(BusEvent {
                sample: e.sample,
                kind: if e.level == 0 {
                    BusEventKind::SdaFall
                } else {
                    BusEventKind::SdaRise
                },
            });
        }
        events.sort_by_key(|ev| ev.sample);

        let mut frames = Vec::new();
        let mut in_transfer = false;
        let mut expect_address = false;
        let mut bit_count = 0u8;
        let mut byte_val = 0u8;
        let mut byte_start = 0u64;

        for ev in events {
            match ev.kind {
                BusEventKind::SdaFall => {
                    // START / REPEATED START: SDA falls while SCL is HIGH.
                    if capture.sample_at(scl_ch, ev.sample)? == 1 {
                        let (ftype, label) = if in_transfer {
                            ("repeated_start", "Sr")
                        } else {
                            ("start", "S")
                        };
                        frames.push(DecodedFrame::new(
                            ev.sample,
                            (ev.sample + 1).min(end),
                            ftype,
                            label,
                        ));
                        in_transfer = true;
                        expect_address = true;
                        bit_count = 0;
                        byte_val = 0;
                    }
                }
                BusEventKind::SdaRise => {
                    // STOP: SDA rises while SCL is HIGH.
                    if capture.sample_at(scl_ch, ev.sample)? == 1 && in_transfer {
                        frames.push(DecodedFrame::new(
                            ev.sample,
                            (ev.sample + 1).min(end),
                            "stop",
                            "P",
                        ));
                        in_transfer = false;
                        expect_address = false;
                        bit_count = 0;
                    }
                }
                BusEventKind::SclRise => {
                    if !in_transfer {
                        continue;
                    }
                    let sda = capture.sample_at(sda_ch, ev.sample)?;
                    if bit_count < 8 {
                        if bit_count == 0 {
                            byte_start = ev.sample;
                            byte_val = 0;
                        }
                        byte_val = (byte_val << 1) | (sda & 1);
                        bit_count += 1;
                    } else {
                        // 9th clock: ACK (SDA=0) / NACK (SDA=1)
                        let ack = sda == 0;
                        let frame_end = (ev.sample + 1).min(end);
                        let ack_str = if ack { "ACK" } else { "NACK" };

                        if expect_address {
                            let addr = byte_val >> 1;
                            let is_read = (byte_val & 1) != 0;
                            let rw = if is_read { "read" } else { "write" };
                            let rw_short = if is_read { "R" } else { "W" };
                            let label = format!("0x{addr:02X} {rw_short} {ack_str}");
                            let severity = if ack {
                                FrameSeverity::Normal
                            } else {
                                FrameSeverity::Warning
                            };
                            frames.push(
                                DecodedFrame::new(byte_start, frame_end, "address", label)
                                    .with_severity(severity)
                                    .with_field("address", json!(addr))
                                    .with_field("hex", json!(format!("0x{addr:02X}")))
                                    .with_field("rw", json!(rw))
                                    .with_field("ack", json!(ack)),
                            );
                            expect_address = false;
                        } else {
                            let label = format!("0x{byte_val:02X} {ack_str}");
                            frames.push(
                                DecodedFrame::new(byte_start, frame_end, "data", label)
                                    .with_field("value", json!(byte_val))
                                    .with_field("hex", json!(format!("0x{byte_val:02X}")))
                                    .with_field("ack", json!(ack)),
                            );
                        }
                        bit_count = 0;
                        byte_val = 0;
                    }
                }
            }
        }

        Ok(frames)
    }
}
