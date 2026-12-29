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
    for (key, name) in [
        ("reset_us", "reset µs"),
        ("presence_wait_us", "presence delay µs"),
        ("presence_us", "presence µs"),
        ("turnaround_cycles", "turnaround clocks"),
        ("parity_sample", "parity @"),
        ("crc_ok", "ROM CRC valid"),
        ("family_hint", "family"),
        ("rom_role", "ROM operation"),
    ] {
        if let Some(value) = fields.get(key).filter(|v| !v.is_null()) {
            metrics.push(format!("{name} {value}"));
        }
    }
    if let Some(register) = fields.get("result_register").and_then(Value::as_str) {
        metrics.push(format!("result {register}"));
    }
    if let Some(values) = fields.get("register_fields").and_then(Value::as_object) {
        for (name, value) in values {
            metrics.push(format!("{name}={value}"));
        }
    }
    if let Some(src) = fields.get("read_source") {
        if let Some(sample) = src.get("sample") {
            metrics.push(format!("posted read from @{sample}"));
        } else {
            metrics.push("posted read source unknown".into());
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
            if let Some(value) = bit.get("value") {
                let line = if bit.get("fall").is_some() {
                    "DQ"
                } else {
                    "SWDIO"
                };
                let _ = write!(text, " {line}={value}");
                if let Some(low) = bit.get("low_samples") {
                    let _ = write!(text, " low {low} samples");
                }
            }
            text.push('\n');
        }
    }
    text
}
