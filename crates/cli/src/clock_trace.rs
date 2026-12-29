use bus_badger_core::DecodedFrame;
use serde_json::Value;
use std::fmt::Write;

pub fn describe(frame: &DecodedFrame) -> String {
    let mut text = String::new();
    let fields = &frame.fields;
    for issue in fields
        .get("issues")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let _ = writeln!(
            text,
            "    [{}] {} @{}  {}",
            issue["kind"].as_str().unwrap_or(""),
            issue["code"].as_str().unwrap_or(""),
            issue["sample"],
            issue["message"].as_str().unwrap_or("")
        );
    }
    if let Some(pulses) = fields
        .get("clock_trace")
        .and_then(|t| t["pulses"].as_array())
    {
        let positions = pulses
            .iter()
            .map(|p| {
                let level = if p["level"] == 1 { "high" } else { "low" };
                format!("{level} @{}", p["sample"])
            })
            .collect::<Vec<_>>();
        let _ = writeln!(text, "      {}", positions.join(", "));
    }
    let mut metrics = Vec::new();
    if let Some(rate) = fields.get("clock_hz") {
        metrics.push(format!("{rate} Hz"));
    }
    if let Some(duty) = fields.get("duty_pct") {
        metrics.push(format!("{duty}% high"));
    }
    for (key, name) in [
        ("min_setup_samples", "min setup"),
        ("min_hold_samples", "min hold"),
        ("min_high_samples", "min high"),
        ("min_low_samples", "min low"),
        ("max_low_samples", "max low"),
        ("cs_setup_samples", "CS setup"),
        ("cs_hold_samples", "CS hold"),
    ] {
        if let Some(n) = fields.get(key) {
            metrics.push(format!("{name} {n} samples"));
        }
    }
    if !metrics.is_empty() {
        let _ = writeln!(text, "    {}", metrics.join("  "));
    }
    if let Some(bits) = fields.get("clock_trace").and_then(|t| t["bits"].as_array()) {
        for bit in bits {
            let _ = write!(
                text,
                "    @{} {}",
                bit["sample"],
                bit["name"].as_str().unwrap_or("")
            );
            for (key, name) in [("sda", "SDA"), ("mosi", "MOSI"), ("miso", "MISO")] {
                if let Some(level) = bit.get(key) {
                    let _ = write!(text, " {name}={level}");
                }
            }
            text.push('\n');
        }
    }
    text
}
