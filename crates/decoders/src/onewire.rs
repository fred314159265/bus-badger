use crate::clocked::{issue, trace_options, TraceBudget};
use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, EdgeCursor, FrameSeverity};
use serde_json::json;

pub struct OneWireDecoder;

fn rom_command_name(cmd: u8) -> Option<&'static str> {
    match cmd {
        0xF0 => Some("SEARCH ROM"),
        0x0F => Some("READ ROM (legacy)"),
        0x33 => Some("READ ROM"),
        0x55 => Some("MATCH ROM"),
        0xA5 => Some("RESUME"),
        0xCC => Some("SKIP ROM"),
        0xEC => Some("ALARM SEARCH"),
        0x3C => Some("OVERDRIVE SKIP ROM"),
        0x69 => Some("OVERDRIVE MATCH ROM"),
        _ => None,
    }
}

/// 1-Wire timing model (Maxim/Analog Devices AN126 / AN937 and the DS18B20 / DS2431 data
/// sheets), per bus speed.
///
/// A time slot starts on a falling edge. The master decides the bit value by sampling the bus
/// a fixed time after that edge: within 15 us at standard speed (tLOW1 <= 15 us for a
/// write-1 / read slot, tRDV = 15 us for the slave's answer) and within 2 us in overdrive.
/// A slave that answers 0 only has to hold the bus low until that sample point, and real
/// devices release it shortly after (a DS18B20 holds for roughly 26-30 us), so the level at
/// the sample point is the only thing that distinguishes a slave's 0 from a 1.
struct TimingThresholds {
    reset_min_us: f64,
    presence_wait_max_us: f64,
    presence_min_us: f64,
    presence_max_us: f64,
    /// Offset of the master sample point from the falling edge that starts the slot.
    sample_point_us: f64,
    /// Minimum time-slot length (tSLOT min). Edges inside a slot belong to that slot.
    slot_min_us: f64,
    bit_min_us: f64,
}

impl TimingThresholds {
    fn for_speed(overdrive: bool) -> Self {
        if overdrive {
            Self {
                reset_min_us: 40.0,
                presence_wait_max_us: 6.0,
                presence_min_us: 4.0,
                presence_max_us: 40.0,
                sample_point_us: 2.0,
                slot_min_us: 6.0,
                bit_min_us: 0.25,
            }
        } else {
            Self {
                reset_min_us: 300.0,
                presence_wait_max_us: 60.0,
                presence_min_us: 30.0,
                presence_max_us: 300.0,
                sample_point_us: 15.0,
                slot_min_us: 60.0,
                bit_min_us: 0.5,
            }
        }
    }
}

impl ProtocolDecoder for OneWireDecoder {
    fn frame_types(&self) -> &'static [&'static str] {
        &[
            "reset",
            "rom_command",
            "data",
            "incomplete_byte",
            "unknown_option",
        ]
    }

    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "onewire".into(),
            name: "1-Wire (Dallas/Maxim)".into(),
            description: "1-Wire single-wire serial bus decoder supporting Standard & Overdrive speeds, Reset/Presence detection, and ROM commands".into(),
            tier: "rust".into(),
            channels: vec![ChannelDecl {
                id: "owr".into(),
                name: "1-Wire DQ".into(),
                required: true,
                description: "Open-drain 1-Wire data line (idle high)".into(),
            }],
            options: trace_options(vec![OptionDecl {
                id: "speed".into(),
                name: "Bus Speed".into(),
                description: "Auto follows overdrive commands. Standard fixes the speed. Overdrive starts fast until a standard reset.".into(),
                default: json!("auto"),
                choices: vec![json!("standard"), json!("overdrive"), json!("auto")],
            }]),
        }
    }

    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        stream::collect(self, capture, request)
    }

    fn decode_stream(
        &self,
        capture: &CaptureStore,
        request: &DecodeRequest,
        sink: &mut dyn FrameSink,
        control: DecodeControl<'_>,
    ) -> Result<DecodeSummary> {
        let mut cfg = OneWireConfig::parse(capture, request)?;
        let mut trace = TraceBudget::new(request)?;
        stream::run(
            &self.meta(),
            capture,
            request,
            sink,
            control,
            |start, end, out| {
                let mut pulses = LowPulses::new(capture, cfg.ch, start, end)?;
                let result = stream_onewire(capture, &mut cfg, &mut trace, &mut pulses, out);
                out.note_edge_buffer(pulses.cursor.peak_buffered_edges());
                result
            },
        )
    }
}

/// Validated 1-Wire options and the timing derived from them.
struct OneWireConfig {
    ch: usize,
    auto: bool,
    speed: &'static str,
    thresholds: TimingThresholds,
    /// Sample rate in Hz.
    sr: f64,
    /// Master sample point, in samples after the falling edge of a slot.
    sample_offset: u64,
    /// Minimum slot length in samples.
    slot_samples: u64,
}

impl OneWireConfig {
    fn parse(capture: &CaptureStore, request: &DecodeRequest) -> Result<Self> {
        let ch = request.required_channel("owr")?;
        let option = request.option_str("speed", "auto")?;
        let (speed, overdrive) = match option {
            "standard" | "auto" => ("standard", false),
            "overdrive" => ("overdrive", true),
            other => {
                return Err(DecoderError::InvalidOption(
                    "speed".into(),
                    format!(
                        "unsupported speed '{other}' (expected 'standard', 'overdrive' or 'auto')"
                    ),
                ))
            }
        };

        if capture
            .load_warnings()
            .iter()
            .any(|w| matches!(w, bus_badger_core::SrLoadWarning::AssumedSampleRate { .. }))
        {
            return Err(DecoderError::InvalidOption(
                "speed".into(),
                "1-Wire needs a known capture sample rate. The archive rate is missing or invalid"
                    .into(),
            ));
        }
        let sr = capture.sample_rate() as f64;
        let thresholds = TimingThresholds::for_speed(overdrive);
        let sample_offset = (thresholds.sample_point_us * 1e-6 * sr).round() as u64;
        let slot_samples = (thresholds.slot_min_us * 1e-6 * sr).round() as u64;
        if sample_offset < 2 {
            let min_rate = (2.0 / (thresholds.sample_point_us * 1e-6)).ceil() as u64;
            return Err(DecoderError::InvalidOption(
                "speed".into(),
                format!(
                    "sample rate {} Hz is too low for {speed}-speed 1-Wire (need >= {min_rate} Hz to resolve the {} us bit sample point)",
                    capture.sample_rate(),
                    thresholds.sample_point_us
                ),
            ));
        }
        Ok(Self {
            ch,
            auto: option == "auto",
            speed,
            thresholds,
            sr,
            sample_offset,
            slot_samples,
        })
    }
}

/// The low pulses `(fall_sample, rise_sample)` of a line, one at a time, with one pulse of
/// look-ahead. A low level that has not ended by the end of the range is not a pulse.
struct LowPulses<'a> {
    cursor: EdgeCursor<'a>,
    low_start: Option<u64>,
    peeked: Option<(u64, u64)>,
}

impl<'a> LowPulses<'a> {
    fn new(
        capture: &'a CaptureStore,
        ch: usize,
        start: u64,
        end: u64,
    ) -> bus_badger_core::Result<Self> {
        let low_start = if capture.sample_at(ch, start)? == 0 {
            Some(start)
        } else {
            None
        };
        Ok(Self {
            cursor: EdgeCursor::new(capture, ch, start, end)?,
            low_start,
            peeked: None,
        })
    }

    fn scan(&mut self) -> bus_badger_core::Result<Option<(u64, u64)>> {
        while let Some(e) = self.cursor.next_edge()? {
            if e.level == 0 {
                if self.low_start.is_none() {
                    self.low_start = Some(e.sample);
                }
            } else if let Some(ls) = self.low_start.take() {
                if e.sample > ls {
                    return Ok(Some((ls, e.sample)));
                }
            }
        }
        Ok(None)
    }

    fn next_pulse(&mut self) -> bus_badger_core::Result<Option<(u64, u64)>> {
        match self.peeked.take() {
            Some(pulse) => Ok(Some(pulse)),
            None => self.scan(),
        }
    }

    fn peek(&mut self) -> bus_badger_core::Result<Option<(u64, u64)>> {
        if self.peeked.is_none() {
            self.peeked = self.scan()?;
        }
        Ok(self.peeked)
    }
}

impl OneWireConfig {
    fn switch(&mut self, od: bool) {
        self.speed = if od { "overdrive" } else { "standard" };
        self.thresholds = TimingThresholds::for_speed(od);
        self.sample_offset = (self.thresholds.sample_point_us * self.sr / 1e6).round() as u64;
        self.slot_samples = (self.thresholds.slot_min_us * self.sr / 1e6).round() as u64;
    }
    fn us(&self, n: u64) -> f64 {
        n as f64 * 1e6 / self.sr
    }
    fn outside(&self, n: u64, min: f64, max: f64) -> bool {
        self.us(n + 1) < min || self.us(n.saturating_sub(1)) > max
    }
}

fn reset(
    cfg: &OneWireConfig,
    fall: u64,
    rise: u64,
    pulses: &mut LowPulses<'_>,
) -> bus_badger_core::Result<DecodedFrame> {
    let t = &cfg.thresholds;
    let od = cfg.speed == "overdrive";
    let mut frame = DecodedFrame::new(fall, rise, "reset", "RESET")
        .with_severity(FrameSeverity::Info)
        .with_field("speed", json!(cfg.speed))
        .with_field("reset_us", json!(cfg.us(rise - fall)))
        .with_field("presence_us", json!(null));
    if cfg.outside(
        rise - fall,
        if od { 48. } else { 480. },
        if od { 80. } else { 960. },
    ) {
        issue(
            &mut frame,
            if !od && cfg.us(rise - fall) > 960. {
                "observation"
            } else {
                "timing"
            },
            "reset_width",
            fall,
            "Reset low outside the usual range for this speed",
        );
    }
    // A very short bounce before the earliest possible response is
    // not a presence pulse. Keep its position for inspection.
    let mut chatter = None;
    while let Some((s, e)) = pulses.peek()? {
        if cfg.us(s - rise) > t.presence_wait_max_us {
            break;
        }
        let early = cfg.us(e - rise) < if od { 2. } else { 15. };
        if !(early && cfg.us(e - s) <= 2. || cfg.us(e - s) < t.bit_min_us) {
            break;
        }
        pulses.next_pulse()?;
        chatter.get_or_insert(s);
    }
    if let Some(s) = chatter {
        issue(
            &mut frame,
            "filter",
            "reset_chatter",
            s,
            "Short low before presence excluded from slot count",
        );
    }
    if let Some((start, end)) = pulses.peek()? {
        let width = cfg.us(end - start);
        if cfg.us((start - rise).saturating_sub(1)) <= t.presence_wait_max_us
            && width >= t.presence_min_us
            && width <= t.presence_max_us
            && width < t.reset_min_us
        {
            pulses.next_pulse()?;
            frame.end_sample = end;
            frame.label = "RESET + PRESENCE".into();
            let marginal = if od {
                cfg.outside(start - rise, 2., 6.) || cfg.outside(end - start, 8., 24.)
            } else {
                cfg.outside(start - rise, 15., 60.) || cfg.outside(end - start, 60., 240.)
            };
            if marginal {
                issue(
                    &mut frame,
                    "timing",
                    "presence_timing",
                    start,
                    "Presence delay or low width outside the usual range. Check device timing",
                );
            }
            return Ok(frame
                .with_field("presence", json!(true))
                .with_field("presence_sample", json!(start))
                .with_field("presence_wait_us", json!(cfg.us(start - rise)))
                .with_field("presence_us", json!(width)));
        }
    }
    let end = pulses.cursor.end();
    let open = pulses
        .low_start
        .filter(|s| cfg.us(*s - rise) <= t.presence_wait_max_us);
    if let Some(s) = open {
        pulses.low_start = None;
        frame.end_sample = end;
        frame
            .fields
            .insert("observed_low_samples".into(), json!(end - s));
        if cfg.us(end - s) > t.presence_max_us {
            frame.label = "RESET (BUS HELD LOW)".into();
            issue(
                &mut frame,
                "bus",
                "presence_held_low",
                s,
                "Bus remains low beyond the presence window",
            );
            return Ok(frame.with_field("presence", json!(null)));
        }
    }
    if open.is_some() || cfg.us(end - rise) <= t.presence_wait_max_us {
        frame.label = "RESET (PRESENCE UNKNOWN)".into();
        issue(
            &mut frame,
            "capture",
            "presence_clipped",
            rise,
            "Range ends before presence can be determined",
        );
        return Ok(frame.with_field("presence", json!(null)));
    }
    frame.label = "RESET (NO PRESENCE)".into();
    issue(
        &mut frame,
        "bus",
        "no_presence",
        rise,
        "No qualifying presence pulse after reset",
    );
    Ok(frame.with_field("presence", json!(false)))
}

fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for byte in bytes {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x8c
            } else {
                crc >> 1
            };
        }
    }
    crc
}

#[derive(Default)]
struct Rom {
    command: Option<u8>,
    bytes: [u8; 8],
    index: usize,
    triplet: u8,
    branches: u8,
}

impl Rom {
    // SEARCH returns pairs (bit, complement) followed by the host's choice.
    // Keep the raw eight-slot frames even though triplets cross byte boundaries.
    fn consume(&mut self, word: &Word, frame: &mut DecodedFrame) {
        let search = matches!(self.command, Some(0xf0 | 0xec));
        if !search && !matches!(self.command, Some(0x0f | 0x33 | 0x55 | 0x69)) {
            return;
        }
        for (i, slot) in word.slots[..word.count].iter().enumerate() {
            let bit = word.value >> i & 1;
            if search {
                match self.index % 3 {
                    0 => self.triplet = bit,
                    1 => {
                        self.triplet |= bit << 1;
                        if self.triplet == 3 {
                            issue(
                                frame,
                                "observation",
                                "search_empty",
                                slot.sample,
                                "No device answered this search pair",
                            );
                            self.command = None;
                            return;
                        }
                        if self.triplet == 0 {
                            self.branches += 1;
                        }
                    }
                    _ => {
                        if self.triplet != 0 && self.triplet & 1 != bit {
                            issue(
                                frame,
                                "bus",
                                "search_branch",
                                slot.sample,
                                "Search chose a branch with no responding device",
                            );
                            self.command = None;
                            return;
                        }
                        let n = self.index / 3;
                        self.bytes[n / 8] |= bit << (n % 8);
                    }
                }
            } else {
                self.bytes[self.index / 8] |= bit << (self.index % 8);
            }
            self.index += 1;
        }
        if self.index != if search { 192 } else { 64 } {
            return;
        }
        let expected = crc8(&self.bytes[..7]);
        let actual = self.bytes[7];
        let family = self.bytes[0];
        let rom = self
            .bytes
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join("-");
        let role = match self.command {
            Some(0x0f | 0x33) => "read",
            Some(0x55 | 0x69) => "match",
            _ => "search",
        };
        let serial = self.bytes[1..7]
            .iter()
            .rev()
            .map(|b| format!("{b:02X}"))
            .collect::<String>();
        frame.fields.insert("serial_number".into(), json!(serial));
        frame.fields.insert("rom".into(), json!(rom));
        frame.fields.insert("rom_role".into(), json!(role));
        frame.fields.insert("family_code".into(), json!(family));
        frame.fields.insert("crc_expected".into(), json!(expected));
        frame.fields.insert("crc_received".into(), json!(actual));
        frame
            .fields
            .insert("crc_ok".into(), json!(actual == expected));
        if search {
            frame
                .fields
                .insert("search_branches".into(), json!(self.branches));
        }
        if actual != expected {
            issue(
                frame,
                "integrity",
                "rom_crc",
                word.slots[7].sample,
                format!("ROM CRC mismatch: received {actual:02X}, expected {expected:02X}"),
            );
            frame.label.push_str(" CRC ERR");
        } else if matches!(family, 0 | 255) {
            issue(
                frame,
                "bus",
                "rom_family",
                word.start(),
                "Reserved ROM family. Check for an undriven or stuck bus",
            );
        } else {
            let name = match family {
                0x28 => "DS18B20",
                0x42 => "DS28EA00",
                0x10 => "DS18S20 / DS1820",
                0x22 => "DS1822",
                0x2d => "DS2431",
                _ => "",
            };
            if !name.is_empty() {
                frame.fields.insert("family_hint".into(), json!(name));
            }
            frame.label.push_str(&format!(" ROM {rom}"));
        }
        self.command = None;
    }
}

#[derive(Default, Clone, Copy)]
struct Slot {
    fall: u64,
    rise: u64,
    sample: u64,
    marginal: bool,
}

#[derive(Default)]
struct Word {
    slots: [Slot; 8],
    count: usize,
    value: u8,
    extra: Option<u64>,
    chatter: Option<u64>,
    unaligned: bool,
    glitch: Option<u64>,
}

impl Word {
    fn start(&self) -> u64 {
        self.slots[0].fall
    }
    fn frame(
        &self,
        cfg: &OneWireConfig,
        trace: &mut TraceBudget,
        interrupted: bool,
    ) -> DecodedFrame {
        let slots = &self.slots[..self.count];
        let last = slots.last().unwrap();
        let hex = format!("0x{:02X}", self.value);
        let mut frame =
            DecodedFrame::new(self.start(), last.rise.max(last.sample + 1), "data", &hex)
                .with_field("bits", json!(self.count))
                .with_field("speed", json!(cfg.speed));
        if self.count == 8 {
            frame = frame
                .with_field("value", json!(self.value))
                .with_field("hex", json!(hex));
        } else {
            frame.frame_type = "incomplete_byte".into();
            frame.label = format!("{} bits · {hex}", self.count);
            frame
                .fields
                .insert("partial_value".into(), json!(self.value));
            if interrupted {
                issue(
                    &mut frame,
                    "observation",
                    "partial_slots",
                    last.sample,
                    "Reset after fewer than eight slots. These may be polling bits",
                );
            } else {
                issue(
                    &mut frame,
                    "capture",
                    "range_end",
                    last.sample,
                    "Range ends with fewer than eight slots",
                );
            }
        }
        if self.unaligned {
            issue(
                &mut frame,
                "capture",
                "alignment_unknown",
                self.start(),
                "No preceding reset in range. Byte alignment is tentative",
            );
        }
        if let Some(s) = self.chatter {
            issue(
                &mut frame,
                "observation",
                "slot_transition",
                s,
                "Additional low inside a slot. Possible device handoff or chatter",
            );
        }
        if let Some(slot) = slots.iter().find(|slot| slot.rise - slot.fall == 1) {
            issue(
                &mut frame,
                "capture",
                "single_sample_low",
                slot.fall,
                "One-sample low retained. Pulse width is poorly resolved",
            );
        }
        let mut bits = Vec::new();
        let tracing = trace.tracing(self.start());
        for (i, slot) in slots.iter().enumerate() {
            if tracing {
                bits.push(json!({"name":format!("D{i}"),"value":self.value>>i&1,"sample":slot.sample,"fall":slot.fall,"low_samples":slot.rise-slot.fall}));
            }
            if slot.marginal {
                issue(
                    &mut frame,
                    "capture",
                    "sample_margin",
                    slot.sample,
                    "DQ transitions within one sample of the decision point",
                );
            }
            if cfg.outside(
                slot.rise - slot.fall,
                0.,
                if cfg.speed == "standard" { 120. } else { 16. },
            ) {
                issue(
                    &mut frame,
                    "timing",
                    "long_slot_low",
                    slot.fall,
                    "Low pulse longer than a typical data slot",
                );
            }
        }
        if let Some(s) = self.extra {
            issue(&mut frame,"timing","early_slot",s,"Another falling edge after the decision point but before the minimum slot duration. Check alignment");
        }
        if let Some(s) = self.glitch {
            issue(
                &mut frame,
                "filter",
                "short_pulse",
                s,
                "Pulse shorter than the recognition threshold excluded from slot count",
            );
        }
        trace.attach_bits(&mut frame, bits);
        frame
    }
}

fn stream_onewire(
    capture: &CaptureStore,
    cfg: &mut OneWireConfig,
    trace: &mut TraceBudget,
    pulses: &mut LowPulses<'_>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let start = pulses.cursor.scan_position();
    let end = pulses.cursor.end();
    let mut word = Word::default();
    let mut rom = Rom::default();
    let clipped = capture.sample_at(cfg.ch, start)? == 0
        && (start == 0 || capture.sample_at(cfg.ch, start - 1)? == 0);
    let mut anchored = false;
    let mut unresolved_overdrive = false;
    let mut expect_command = false;
    while let Some((fall, rise)) = pulses.next_pulse()? {
        out.checkpoint(fall)?;
        let width = cfg.us(rise - fall);
        if unresolved_overdrive {
            if cfg.us(rise - fall + 1) < 480. {
                continue;
            }
            unresolved_overdrive = false;
        }
        if fall == start && clipped && width < cfg.thresholds.reset_min_us {
            let mut frame =
                DecodedFrame::new(start, rise, "incomplete_byte", "Initial low · clipped")
                    .with_field("bits", json!(0));
            issue(
                &mut frame,
                "capture",
                "range_start",
                start,
                "No falling edge in range. Initial low excluded from slot count",
            );
            // A possible presence after a clipped reset is ambiguous. Do
            // not use it as an anchor or assert a device was detected.
            if let Some((s, e)) = pulses.peek()? {
                if cfg.us(s - rise) <= cfg.thresholds.presence_wait_max_us
                    && cfg.us(e - s) >= cfg.thresholds.presence_min_us
                    && cfg.us(e - s) < cfg.thresholds.reset_min_us
                {
                    frame
                        .fields
                        .insert("possible_presence_sample".into(), json!(s));
                    frame.end_sample = e;
                    pulses.next_pulse()?;
                }
            }
            out.emit(frame)?;
            continue;
        }
        if width >= cfg.thresholds.reset_min_us {
            if word.count > 0 {
                let mut partial = word.frame(cfg, trace, true);
                rom.consume(&word, &mut partial);
                out.emit(partial)?;
            }
            if cfg.us(rise - fall + 1) >= 480. && cfg.speed == "overdrive" {
                cfg.switch(false);
                cfg.auto = true;
            }
            let mut frame = reset(cfg, fall, rise, pulses)?;
            let required = if cfg.speed == "standard" { 480. } else { 48. };
            let mut filtered = None;
            while let Some((next, end)) = pulses.peek()? {
                if cfg.us(next - rise + 1) >= required {
                    break;
                }
                if cfg.us(end - next) >= cfg.thresholds.bit_min_us {
                    issue(
                        &mut frame,
                        "timing",
                        "reset_recovery",
                        next,
                        "Next low starts before the reset recovery interval ends",
                    );
                    break;
                }
                out.checkpoint(next)?;
                pulses.next_pulse()?;
                filtered.get_or_insert(next);
            }
            if let Some(sample) = filtered {
                issue(
                    &mut frame,
                    "filter",
                    "short_pulse",
                    sample,
                    "Short pulse during reset recovery excluded from slot count",
                );
            }
            if cfg.sample_offset < 6 {
                issue(
                    &mut frame,
                    "capture",
                    "coarse_sampling",
                    fall,
                    "Few samples to the slot decision point. Verify timing at a higher sample rate",
                );
            }
            anchored = true;
            if fall == start && clipped {
                issue(
                    &mut frame,
                    "capture",
                    "range_start",
                    fall,
                    "Initial low may have begun before the range",
                );
            }
            if let Some(s) = word.glitch.filter(|_| word.count == 0) {
                issue(
                    &mut frame,
                    "filter",
                    "short_pulse",
                    s,
                    "Short pulse before reset excluded from slot count",
                );
            }
            expect_command = frame.fields["presence"] == true;
            word = Word::default();
            rom = Rom::default();
            out.emit(frame)?;
            continue;
        }
        if width < cfg.thresholds.bit_min_us {
            word.glitch.get_or_insert(fall);
            continue;
        }
        let sample = fall + cfg.sample_offset;
        if sample >= end {
            pulses.low_start = Some(fall);
            break;
        }
        let bit = capture.sample_at(cfg.ch, sample)?;
        let marginal = capture.sample_at(cfg.ch, sample - 1)? != bit
            || (sample + 1 < end && capture.sample_at(cfg.ch, sample + 1)? != bit);
        word.unaligned = !anchored;
        word.slots[word.count] = Slot {
            fall,
            rise,
            sample,
            marginal,
        };
        word.value |= bit << word.count;
        word.count += 1;
        // The device may take over from the host inside a read slot.
        while let Some((next, finish)) = pulses.peek()? {
            if next >= fall + cfg.slot_samples
                || cfg.us(finish - next) >= cfg.thresholds.reset_min_us
            {
                break;
            }
            out.checkpoint(next)?;
            // After a sustained high, preserve a distinct early slot
            // instead of losing it and shifting every subsequent byte.
            if next > sample + 1 && next - rise >= cfg.sample_offset {
                if next + 1 < fall + cfg.slot_samples {
                    word.extra.get_or_insert(next);
                }
                break;
            }
            word.chatter.get_or_insert(next);
            pulses.next_pulse()?;
        }
        if word.count == 8 {
            let mut frame = word.frame(cfg, trace, false);
            if expect_command {
                expect_command = false;
                if let Some(name) = rom_command_name(word.value) {
                    frame.frame_type = "rom_command".into();
                    frame.label = format!("{name} ({})", frame.label);
                    frame.severity = crate::clocked::strongest(frame.severity, FrameSeverity::Info);
                    frame.fields.insert("command".into(), json!(name));
                    rom.command = Some(word.value);
                    if cfg.auto && matches!(word.value, 0x3c | 0x69) {
                        if cfg.sr < 1_000_000. {
                            issue(&mut frame,"capture","overdrive_unresolved",word.start(),"Insufficient samples for overdrive. Resuming at the next standard reset");
                            unresolved_overdrive = true;
                        } else {
                            cfg.switch(true);
                        }
                    }
                } else {
                    issue(
                        &mut frame,
                        "observation",
                        "unknown_rom_command",
                        word.start(),
                        "Unrecognised first byte after presence. Check device command set",
                    );
                }
            } else {
                rom.consume(&word, &mut frame);
            }
            out.emit(frame)?;
            word = Word::default();
        }
    }
    if word.count > 0 {
        let mut partial = word.frame(cfg, trace, false);
        rom.consume(&word, &mut partial);
        out.emit(partial)?;
    }
    if let Some(fall) = pulses.low_start {
        let mut frame = DecodedFrame::new(fall, end, "incomplete_byte", "Incomplete low pulse")
            .with_field("bits", json!(0));
        frame
            .fields
            .insert("observed_samples".into(), json!(end - fall));
        issue(
            &mut frame,
            "capture",
            "range_end",
            fall,
            "Low pulse or decision point cut off by the range",
        );
        out.emit(frame)?;
    }
    Ok(())
}
