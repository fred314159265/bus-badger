use bus_badger_core::DecodedFrame;
use serde_json::Value;
use std::fmt::Write;

pub fn baud_description(baud: &Value, fit: Option<&Value>, ambiguous: Option<&Value>) -> String {
    let mut text = format!("    {baud} baud");
    if let Some(score) = fit.and_then(Value::as_f64) {
        write!(text, " (auto, {:.0}% fit", 100. * score).unwrap();
        if ambiguous.and_then(Value::as_bool) == Some(true) {
            text.push_str(", ambiguous rate — verify manually");
        }
        text.push(')');
    }
    text
}

/// The frame label already carries direction in duplex mode.
pub fn describe(frame: &DecodedFrame) -> String {
    let fields = &frame.fields;
    let mut text = String::new();
    if let Some(baud) = fields.get("baud") {
        text = baud_description(
            baud,
            fields.get("baud_confidence"),
            fields.get("baud_ambiguous"),
        );
        for (key, label, unit) in [
            ("measured_baud", "measured", " baud"),
            ("baud_error_pct", "error", "%"),
            ("drift_samples", "drift", " samples"),
            ("jitter_samples", "peak jitter", " samples"),
            ("gap_samples", "gap", " samples"),
            ("turnaround_samples", "turnaround", " samples"),
            ("rejected_starts", "rejected starts", ""),
            ("narrow_pulses", "narrow pulses", ""),
            ("missing", "missing", ""),
            ("duration_bits", "duration", " bits"),
        ] {
            if let Some(v) = fields.get(key) {
                if let Some(value) = v.as_str() {
                    write!(text, "  {label} {value}{unit}").unwrap();
                } else {
                    write!(text, "  {label} {v}{unit}").unwrap();
                }
            }
        }
        text.push('\n');
    }
    if let Some(bits) = fields.get("uart_trace").and_then(|t| t["bits"].as_array()) {
        for bit in bits {
            let name = bit["name"].as_str().unwrap_or("?");
            write!(text, "    {name:<7} {} @ {}", bit["value"], bit["sample"]).unwrap();
            if let Some(issue) = bit["issue"].as_str() {
                write!(text, "  {issue} (expected {})", bit["expected"]).unwrap();
            }
            text.push('\n');
        }
    }
    text
}

pub fn omitted_hint(frames: &[DecodedFrame]) -> Option<String> {
    let frame = frames
        .iter()
        .find(|f| f.fields.get("uart_trace_omitted").and_then(Value::as_bool) == Some(true))?;
    let baud = frame.fields.get("baud")?.as_u64()?;
    Some(format!(
        "UART bit detail limited to 512 frames. Retry with --start-sample {} --end-sample {} --option auto_baud=false --option baud={baud}",
        frame.start_sample, frame.end_sample
    ))
}
