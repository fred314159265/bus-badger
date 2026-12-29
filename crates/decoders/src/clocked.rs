//! Measurements shared by the synchronous serial decoders. Sample positions are
//! observed edges. Never interpolate missing edges or "repair" the payload.
use crate::{DecodeRequest, DecoderError, OptionDecl, Result};
use bus_badger_core::{DecodedFrame, FrameSeverity};
use serde_json::{json, Value};

pub(super) fn trace_options(mut options: Vec<OptionDecl>) -> Vec<OptionDecl> {
    options.push(OptionDecl {
        id: "detail".into(),
        name: "Detail".into(),
        description:
            "Add clock_trace with wire bits and sample positions for up to 512 words or phases."
                .into(),
        default: json!("summary"),
        choices: vec![json!("summary"), json!("bits")],
    });
    options.push(OptionDecl {
        id: "trace_start_sample".into(),
        name: "Trace from sample".into(),
        description: "Start the 512-word bit budget here without losing earlier bus context."
            .into(),
        default: json!(0),
        choices: vec![],
    });
    options
}

pub(super) fn options(options: Vec<OptionDecl>) -> Vec<OptionDecl> {
    let mut options = trace_options(options);
    for (id, name, description) in [
        (
            "min_setup_ns",
            "Minimum setup (ns)",
            "Data stable before sampling edge",
        ),
        (
            "min_hold_ns",
            "Minimum hold (ns)",
            "Data stable after SPI sampling edge or after SCL falls for I2C",
        ),
        (
            "min_high_ns",
            "Minimum clock high (ns)",
            "Shortest permitted high pulse",
        ),
        (
            "min_low_ns",
            "Minimum clock low (ns)",
            "Shortest permitted low pulse",
        ),
        (
            "max_low_ns",
            "Maximum clock low (ns)",
            "Report extended clock lows, e.g. possible I2C clock stretching",
        ),
    ] {
        options.push(OptionDecl {
            id: id.into(),
            name: name.into(),
            description: format!(
                "{description}. 0 disables the check. Allows one sample of uncertainty."
            ),
            default: json!(0),
            choices: vec![],
        });
    }
    options
}

pub(super) struct Inspection {
    rate: u64,
    limits: [u64; 5],
    trace: TraceBudget,
}

pub(super) struct TraceBudget {
    bits: bool,
    remaining: usize,
    from: u64,
}

impl TraceBudget {
    pub fn new(req: &DecodeRequest) -> Result<Self> {
        let bits = match req.option_str("detail", "summary")? {
            "summary" => false,
            "bits" => true,
            _ => {
                return Err(DecoderError::InvalidOption(
                    "detail".into(),
                    "expected summary or bits".into(),
                ))
            }
        };
        Ok(Self {
            bits,
            remaining: 512,
            from: req.option_u64("trace_start_sample", 0)?,
        })
    }

    pub fn tracing(&self, sample: u64) -> bool {
        self.bits && self.remaining > 0 && sample >= self.from
    }

    fn attach(&mut self, frame: &mut DecodedFrame, bits: Vec<Value>, narrow: &[ClockPulse]) {
        if self.bits {
            if self.tracing(frame.start_sample) && !bits.is_empty() {
                let mut trace = json!({"bits":bits});
                if !narrow.is_empty() {
                    trace["pulses"] = json!(narrow);
                }
                frame.fields.insert("clock_trace".into(), trace);
                self.remaining -= 1;
            } else {
                frame
                    .fields
                    .insert("clock_trace_omitted".into(), json!(true));
            }
        }
    }

    pub fn attach_bits(&mut self, frame: &mut DecodedFrame, bits: Vec<Value>) {
        self.attach(frame, bits, &[]);
    }
}

impl Inspection {
    pub fn new(req: &DecodeRequest, rate: u64) -> Result<Self> {
        let mut limits = [0; 5];
        for (limit, id) in limits.iter_mut().zip([
            "min_setup_ns",
            "min_hold_ns",
            "min_high_ns",
            "min_low_ns",
            "max_low_ns",
        ]) {
            *limit = req.option_u64(id, 0)?;
            if *limit > 0 && rate == 0 {
                return Err(DecoderError::InvalidOption(
                    id.into(),
                    "requires a known sample rate".into(),
                ));
            }
        }
        if limits[4] != 0 && limits[4] < limits[3] {
            return Err(DecoderError::InvalidOption(
                "max_low_ns".into(),
                "must be at least min_low_ns".into(),
            ));
        }
        Ok(Self {
            rate,
            limits,
            trace: TraceBudget::new(req)?,
        })
    }

    pub fn low_exceeded(&self, samples: u64) -> bool {
        self.limits[4] != 0
            && samples.saturating_sub(1) as u128 * 1_000_000_000
                > self.limits[4] as u128 * self.rate as u128
    }

    pub fn tracing(&self, sample: u64) -> bool {
        self.trace.tracing(sample)
    }

    pub fn attach(&mut self, frame: &mut DecodedFrame, timing: Timing) {
        self.trace.attach(frame, timing.bits, &timing.narrow);
        if timing.cycles > 0 {
            let total = timing.high + timing.low;
            if self.rate > 0 {
                let hz =
                    (self.rate as u128 * timing.cycles as u128 + total as u128 / 2) / total as u128;
                frame.fields.insert("clock_hz".into(), json!(hz as u64));
            }
            frame.fields.insert(
                "duty_pct".into(),
                json!(((100u128 * timing.high as u128 + total as u128 / 2) / total as u128) as u64),
            );
        }
        for (i, (name, code)) in [
            ("min_setup_samples", "setup_short"),
            ("min_hold_samples", "hold_short"),
            ("min_high_samples", "high_short"),
            ("min_low_samples", "low_short"),
            ("max_low_samples", "long_low"),
        ]
        .into_iter()
        .enumerate()
        {
            let Some((duration, sample, line)) = timing.extrema[i] else {
                continue;
            };
            frame.fields.insert(name.into(), json!(duration));
            let limit = self.limits[i];
            if limit == 0 {
                continue;
            }
            let threshold = limit as u128 * self.rate as u128;
            let exceeded = if i == 4 {
                duration.saturating_sub(1) as u128 * 1_000_000_000 > threshold
            } else {
                (duration as u128 + 1) * 1_000_000_000 < threshold
            };
            if exceeded {
                let what = name.trim_end_matches("_samples").replace('_', " ");
                issue(
                    frame,
                    "timing",
                    code,
                    sample,
                    format!("{line} {what}: {duration} samples, limit {limit} ns"),
                );
            }
        }
        if let Some((max, start, "SCL")) = timing.extrema[4] {
            frame.fields.insert("max_low_start".into(), json!(start));
            // A pause can originate at either end of the bus. Use only
            // within-byte evidence, and never infer which device held SCL.
            if timing.low_count >= 4
                && max >= 4
                && (max as u128) * (timing.low_count - 1) as u128
                    > 3 * (timing.low_sum - max) as u128
                && !self.low_exceeded(max)
            {
                issue(
                    frame,
                    "observation",
                    "extended_low",
                    start,
                    format!("SCL low for {max} samples. Possible stretch or controller pause"),
                );
            }
        }
        if let Some((sample, line)) = timing.coincident {
            issue(frame,"capture","coincident_data",sample,format!("{line} changes in the sampling interval. Edge order unresolved, using the new level"));
        }
        if let Some(first) = timing.narrow.first() {
            let count = timing.narrow.len();
            let description = if count == 1 {
                "One-sample clock pulse".to_owned()
            } else {
                format!("{count} one-sample clock pulses")
            };
            let report = issue(
                frame,
                "capture",
                "single_sample_clock",
                first.sample,
                format!("{description}. Verify with a higher sample rate"),
            );
            report["count"] = json!(count);
            report["level"] = json!(first.level);
        }
    }
}

pub(super) fn strongest(a: FrameSeverity, b: FrameSeverity) -> FrameSeverity {
    use FrameSeverity::*;
    match (a, b) {
        (Error, _) | (_, Error) => Error,
        (Warning, _) | (_, Warning) => Warning,
        (Info, _) | (_, Info) => Info,
        _ => Normal,
    }
}

pub(super) fn issue<'a>(
    frame: &'a mut DecodedFrame,
    kind: &str,
    code: &str,
    sample: u64,
    message: impl Into<String>,
) -> &'a mut Value {
    use FrameSeverity::*;
    frame.severity = strongest(
        frame.severity,
        match kind {
            "integrity" => Error,
            "capture" | "filter" | "observation" => Info,
            _ => Warning,
        },
    );
    let issues = frame
        .fields
        .entry("issues".into())
        .or_insert_with(|| json!([]));
    let issues = issues.as_array_mut().unwrap();
    issues.push(json!({"code":code,"kind":kind,"sample":sample,"message":message.into()}));
    issues.last_mut().unwrap()
}

#[derive(serde::Serialize)]
struct ClockPulse {
    sample: u64,
    level: u8,
}

#[derive(Default)]
pub(super) struct Timing {
    pub bits: Vec<Value>,
    extrema: [Option<(u64, u64, &'static str)>; 5],
    high: u64,
    low: u64,
    cycles: u64,
    // SCL can rise at the end of the capture with no following fall.
    // Its low interval is known even though the period is incomplete.
    low_sum: u64,
    low_count: u64,
    coincident: Option<(u64, &'static str)>,
    narrow: Vec<ClockPulse>,
}

impl Timing {
    pub fn append(&mut self, other: Self) {
        self.bits.extend(other.bits);
        for (i, item) in other.extrema.into_iter().enumerate() {
            if let Some((n, s, line)) = item {
                self.record(i, n, s, line);
            }
        }
        self.high += other.high;
        self.low += other.low;
        self.cycles += other.cycles;
        self.low_sum += other.low_sum;
        self.low_count += other.low_count;
        self.narrow.extend(other.narrow);
        self.coincident = self.coincident.or(other.coincident);
    }
    fn record(&mut self, i: usize, n: u64, sample: u64, line: &'static str) {
        if self.extrema[i].is_none_or(|(prev, _, _)| if i == 4 { n > prev } else { n < prev }) {
            self.extrema[i] = Some((n, sample, line));
        }
    }
    pub fn data(&mut self, line: &'static str, sample: u64, setup: Option<u64>, hold: Option<u64>) {
        if let Some(n) = setup {
            if n == 0 {
                self.coincident.get_or_insert((sample, line));
            }
            self.record(0, n, sample, line);
        }
        if let Some(n) = hold {
            self.record(1, n, sample, line);
        }
    }
    pub fn i2c_pulse(&mut self, sample: u64, high: Option<u64>, low: Option<u64>) {
        self.pulse("SCL", sample, 1, low, high);
    }

    pub fn pulse(
        &mut self,
        line: &'static str,
        sample: u64,
        level: u8,
        before: Option<u64>,
        after: Option<u64>,
    ) {
        // Each sampling edge owns the two adjacent half-cycles. Both may be
        // one sample wide. Record the actual pulse starts in wire order.
        if before == Some(1) {
            self.narrow.push(ClockPulse {
                sample: sample - 1,
                level: 1 - level,
            });
        }
        if after == Some(1) {
            self.narrow.push(ClockPulse { sample, level });
        }
        let (high, low) = if level == 1 {
            (after, before)
        } else {
            (before, after)
        };
        if let Some(n) = high {
            self.record(2, n, sample, line);
        }
        if let Some(n) = low {
            self.low_count += 1;
            self.low_sum += n;
            self.record(3, n, sample, line);
            let low_start = if level == 1 { sample - n } else { sample };
            self.record(4, n, low_start, line);
        }
        if let (Some(h), Some(l)) = (high, low) {
            self.cycles += 1;
            self.high += h;
            self.low += l;
        }
    }
}
