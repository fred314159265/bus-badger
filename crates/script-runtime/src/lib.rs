use boa_engine::object::ObjectInitializer;
use boa_engine::{js_string, Context, JsArgs, JsNativeError, JsValue, NativeFunction, Source};
use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("JavaScript execution error: {0}")]
    Js(String),

    #[error("invalid decoder metadata: {0}")]
    InvalidMeta(String),

    #[error("missing required channel '{0}'")]
    MissingChannel(String),

    #[error("core error: {0}")]
    Core(#[from] bus_badger_core::CoreError),
}

/// Structured error payload for JS Studio inline editor diagnostics & LLM error prompts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScriptDiagnostic {
    pub kind: String,
    pub message: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

impl ScriptError {
    pub fn diagnostic(&self) -> ScriptDiagnostic {
        match self {
            ScriptError::Js(msg) => {
                let (line, column) = parse_js_line_col(msg);
                let kind = if msg.contains("SyntaxError") {
                    "syntax"
                } else {
                    "runtime"
                };
                ScriptDiagnostic {
                    kind: kind.into(),
                    message: msg.clone(),
                    line,
                    column,
                }
            }
            ScriptError::InvalidMeta(msg) => ScriptDiagnostic {
                kind: "invalid_meta".into(),
                message: msg.clone(),
                line: None,
                column: None,
            },
            ScriptError::MissingChannel(ch) => ScriptDiagnostic {
                kind: "missing_channel".into(),
                message: format!("Missing required channel '{ch}'"),
                line: None,
                column: None,
            },
            ScriptError::Core(err) => ScriptDiagnostic {
                kind: "core".into(),
                message: err.to_string(),
                line: None,
                column: None,
            },
        }
    }
}

/// Strip top-level ESM `export ` keywords line-by-line (preserving exact 1-based line numbers)
/// so both classic scripts (`const meta = ...; function decode(ctx) {}`) and ESM scripts
/// (`export const meta = ...; export function decode(ctx) {}`) execute seamlessly in Boa.
pub fn normalize_script_source(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for (idx, line) in source.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        let indent_len = line.len() - trimmed.len();
        let normalized = if let Some(rest) = trimmed.strip_prefix("export default ") {
            rest
        } else if let Some(rest) = trimmed.strip_prefix("export ") {
            if rest.starts_with("const ")
                || rest.starts_with("let ")
                || rest.starts_with("var ")
                || rest.starts_with("function ")
                || rest.starts_with("async function ")
                || rest.starts_with("class ")
            {
                rest
            } else {
                trimmed
            }
        } else {
            trimmed
        };
        out.push_str(&line[..indent_len]);
        out.push_str(normalized);
    }
    out
}

fn parse_js_line_col(msg: &str) -> (Option<u32>, Option<u32>) {
    // 1. Formats: `line 4, col 12`, `line: 4, col: 12`, `line 4:12`
    if let Some(pos) = msg.find("line") {
        let rest = msg[pos + 4..].trim_start_matches([':', ' ']);
        let line_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(line) = line_digits.parse::<u32>() {
            let after_line = &rest[line_digits.len()..];
            let col = if let Some(col_pos) = after_line.find("col") {
                let c_rest = after_line[col_pos + 3..].trim_start_matches(['u', 'm', 'n', ':', ' ']);
                let c_digits: String = c_rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                c_digits.parse::<u32>().ok()
            } else if let Some(c_rest) = after_line.strip_prefix(':') {
                let c_digits: String = c_rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                c_digits.parse::<u32>().ok()
            } else {
                None
            };
            return (Some(line), col);
        }
    }
    // 2. Boa 0.20 format: `SyntaxError: ... at 4:18` or `... (4:18)`
    let bytes = msg.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b':'
            && i > 0
            && i + 1 < bytes.len()
            && bytes[i - 1].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
        {
            let mut start = i;
            while start > 0 && bytes[start - 1].is_ascii_digit() {
                start -= 1;
            }
            let mut end = i + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if let (Ok(line), Ok(col)) = (
                msg[start..i].parse::<u32>(),
                msg[i + 1..end].parse::<u32>(),
            ) {
                if line > 0 {
                    return (Some(line), Some(col));
                }
            }
        }
    }
    (None, None)
}

pub type Result<T> = std::result::Result<T, ScriptError>;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScriptDecoderKind {
    #[default]
    Protocol,
    Hla,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptChannelDecl {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub required: bool,
    #[serde(default)]
    pub description: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptOptionDecl {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptDecoderMeta {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub kind: ScriptDecoderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_decoder: Option<String>,
    #[serde(default)]
    pub channels: Vec<ScriptChannelDecl>,
    #[serde(default)]
    pub options: Vec<ScriptOptionDecl>,
}

/// A validated hot-reloadable Tier-2 JavaScript decoder or High-Level Analyzer (HLA).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptDecoder {
    pub meta: ScriptDecoderMeta,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptRunOutput {
    pub frames: Vec<DecodedFrame>,
    pub logs: Vec<String>,
}

impl ScriptDecoder {
    /// Validate a JavaScript decoder source string, extract `meta`, and confirm `decode` is callable.
    pub fn compile(source: impl Into<String>) -> Result<Self> {
        let source = source.into();
        let normalized = normalize_script_source(&source);
        let mut ctx = Context::default();

        ctx.eval(Source::from_bytes(normalized.as_bytes()))
            .map_err(|e| ScriptError::Js(e.to_string()))?;

        // Check `typeof decode === "function"`
        let decode_fn = ctx
            .eval(Source::from_bytes(b"typeof decode === 'function'"))
            .map_err(|e| ScriptError::Js(e.to_string()))?;
        if !decode_fn.to_boolean() {
            return Err(ScriptError::InvalidMeta(
                "script must define a top-level `function decode(ctx)`".into(),
            ));
        }

        // Extract `meta` as JSON
        let meta_json_val = ctx
            .eval(Source::from_bytes(
                b"(typeof meta !== 'undefined' ? JSON.stringify(meta) : null)",
            ))
            .map_err(|e| ScriptError::Js(e.to_string()))?;

        let meta_str = meta_json_val
            .as_string()
            .ok_or_else(|| {
                ScriptError::InvalidMeta("script must define a top-level `meta` object".into())
            })?
            .to_std_string_escaped();

        let mut meta: ScriptDecoderMeta = serde_json::from_str(&meta_str)
            .map_err(|e| ScriptError::InvalidMeta(format!("failed to parse `meta`: {e}")))?;

        if meta.id.trim().is_empty() {
            return Err(ScriptError::InvalidMeta("`meta.id` cannot be empty".into()));
        }
        if meta.name.trim().is_empty() {
            meta.name = meta.id.clone();
        }
        for ch in &mut meta.channels {
            if ch.name.is_empty() {
                ch.name = ch.id.clone();
            }
        }
        for opt in &mut meta.options {
            if opt.name.is_empty() {
                opt.name = opt.id.clone();
            }
        }

        Ok(Self { meta, source })
    }

    /// Execute the JS decoder or HLA against `capture` (and optional `upstream_frames` for HLAs).
    pub fn run(
        &self,
        capture: &CaptureStore,
        channels: &BTreeMap<String, usize>,
        options: &BTreeMap<String, Value>,
        upstream_frames: &[DecodedFrame],
    ) -> Result<ScriptRunOutput> {
        // Validate required channels for raw protocol decoders
        for ch_decl in &self.meta.channels {
            if ch_decl.required && !channels.contains_key(&ch_decl.id) {
                return Err(ScriptError::MissingChannel(ch_decl.id.clone()));
            }
        }

        // Merge declared defaults with caller option overrides
        let mut resolved_options = serde_json::Map::new();
        for opt in &self.meta.options {
            if !opt.default.is_null() {
                resolved_options.insert(opt.id.clone(), opt.default.clone());
            }
        }
        for (k, v) in options {
            resolved_options.insert(k.clone(), v.clone());
        }

        let mut js = Context::default();
        let normalized = normalize_script_source(&self.source);

        // Evaluate user decoder script
        js.eval(Source::from_bytes(normalized.as_bytes()))
            .map_err(|e| ScriptError::Js(e.to_string()))?;

        // Shared Rust state accessed by JS host callbacks (only live during this `run` call).
        let capture_rc = Rc::new(capture.clone());
        let channel_map_rc = Rc::new(channels.clone());
        let emitted: Rc<RefCell<Vec<DecodedFrame>>> = Rc::new(RefCell::new(Vec::new()));
        let logs: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        // Helper: resolve channel name or numeric index inside JS callbacks
        let resolve_ch = |arg: &JsValue,
                          ch_map: &BTreeMap<String, usize>,
                          js_ctx: &mut Context|
         -> boa_engine::JsResult<usize> {
            if let Some(s) = arg.as_string() {
                let key = s.to_std_string_escaped();
                if let Some(&idx) = ch_map.get(&key) {
                    return Ok(idx);
                }
                if let Ok(parsed) = key.parse::<usize>() {
                    return Ok(parsed);
                }
                return Err(JsNativeError::range()
                    .with_message(format!("unknown channel '{key}'"))
                    .into());
            }
            let num = arg.to_number(js_ctx)?;
            if num.is_finite() && num >= 0.0 {
                Ok(num as usize)
            } else {
                Err(JsNativeError::typ()
                    .with_message("channel must be a mapped channel name or non-negative index")
                    .into())
            }
        };

        // `ctx.edges(channel, start?, end?, maxEdges?) -> [{ sample, level }, ...]`
        let cap_edges = Rc::clone(&capture_rc);
        let ch_edges = Rc::clone(&channel_map_rc);
        let edges_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                let ch_arg = args.get_or_undefined(0);
                let ch_idx = resolve_ch(ch_arg, &ch_edges, js_ctx)?;

                let start = match args.get(1) {
                    Some(v) if !v.is_undefined() && !v.is_null() => v.to_number(js_ctx)? as u64,
                    _ => 0,
                };
                let end = match args.get(2) {
                    Some(v) if !v.is_undefined() && !v.is_null() => v.to_number(js_ctx)? as u64,
                    _ => cap_edges.sample_count(),
                };
                let max_edges = match args.get(3) {
                    Some(v) if !v.is_undefined() && !v.is_null() => {
                        Some(v.to_number(js_ctx)? as usize)
                    }
                    _ => None,
                };

                let edges = cap_edges
                    .edges_in_range(ch_idx, start, end, max_edges)
                    .map_err(|e| JsNativeError::error().with_message(e.to_string()))?;

                let json = serde_json::to_value(&edges)
                    .map_err(|e| JsNativeError::error().with_message(e.to_string()))?;
                JsValue::from_json(&json, js_ctx)
            })
        };

        // `ctx.sampleAt(channel, sampleIndex) -> 0 | 1`
        let cap_sample = Rc::clone(&capture_rc);
        let ch_sample = Rc::clone(&channel_map_rc);
        let sample_at_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                let ch_idx = resolve_ch(args.get_or_undefined(0), &ch_sample, js_ctx)?;
                let sample = args.get_or_undefined(1).to_number(js_ctx)? as u64;
                let level = cap_sample
                    .sample_at(ch_idx, sample)
                    .map_err(|e| JsNativeError::error().with_message(e.to_string()))?;
                Ok(JsValue::from(level))
            })
        };

        // `ctx.emit({ start, end, type?, frame_type?, label, fields?, row?, severity? })`
        let emitted_ref = Rc::clone(&emitted);
        let emit_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                let val = args.get_or_undefined(0);
                let json = val.to_json(js_ctx)?;

                let obj = json.as_object().ok_or_else(|| {
                    JsNativeError::typ().with_message("ctx.emit() expects an object")
                })?;

                let start_sample = obj
                    .get("start")
                    .or_else(|| obj.get("start_sample"))
                    .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
                    .ok_or_else(|| {
                        JsNativeError::typ().with_message("ctx.emit() requires numeric `start`")
                    })?;

                let end_sample = obj
                    .get("end")
                    .or_else(|| obj.get("end_sample"))
                    .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
                    .unwrap_or(start_sample.saturating_add(1));

                let frame_type = obj
                    .get("type")
                    .or_else(|| obj.get("frame_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("frame")
                    .to_string();

                let label = obj
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                let row = obj.get("row").and_then(Value::as_u64).unwrap_or(0) as u8;

                let severity = match obj
                    .get("severity")
                    .and_then(Value::as_str)
                    .unwrap_or("normal")
                {
                    "info" => FrameSeverity::Info,
                    "warning" | "warn" => FrameSeverity::Warning,
                    "error" => FrameSeverity::Error,
                    _ => FrameSeverity::Normal,
                };

                let mut fields = BTreeMap::new();
                if let Some(fobj) = obj.get("fields").and_then(Value::as_object) {
                    for (k, v) in fobj {
                        fields.insert(k.clone(), v.clone());
                    }
                }

                emitted_ref.borrow_mut().push(DecodedFrame {
                    start_sample,
                    end_sample,
                    frame_type,
                    label,
                    fields,
                    row,
                    severity,
                });

                Ok(JsValue::undefined())
            })
        };

        // `ctx.log(msg)`
        let logs_ref = Rc::clone(&logs);
        let log_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                let msg = args
                    .get_or_undefined(0)
                    .to_string(js_ctx)?
                    .to_std_string_escaped();
                logs_ref.borrow_mut().push(msg);
                Ok(JsValue::undefined())
            })
        };

        let options_val = JsValue::from_json(&Value::Object(resolved_options), &mut js)
            .map_err(|e| ScriptError::Js(e.to_string()))?;
        let frames_json = serde_json::to_value(upstream_frames)
            .map_err(|e| ScriptError::Js(e.to_string()))?;
        let frames_val = JsValue::from_json(&frames_json, &mut js)
            .map_err(|e| ScriptError::Js(e.to_string()))?;

        let ctx_obj = ObjectInitializer::new(&mut js)
            .property(
                js_string!("sampleRate"),
                JsValue::from(capture.sample_rate() as f64),
                boa_engine::property::Attribute::READONLY,
            )
            .property(
                js_string!("sampleCount"),
                JsValue::from(capture.sample_count() as f64),
                boa_engine::property::Attribute::READONLY,
            )
            .property(
                js_string!("options"),
                options_val,
                boa_engine::property::Attribute::READONLY,
            )
            .property(
                js_string!("frames"),
                frames_val,
                boa_engine::property::Attribute::READONLY,
            )
            .function(edges_fn, js_string!("edges"), 1)
            .function(sample_at_fn, js_string!("sampleAt"), 2)
            .function(emit_fn, js_string!("emit"), 1)
            .function(log_fn, js_string!("log"), 1)
            .build();

        js.register_global_property(
            js_string!("__bb_ctx"),
            ctx_obj,
            boa_engine::property::Attribute::all(),
        )
        .map_err(|e| ScriptError::Js(e.to_string()))?;

        js.eval(Source::from_bytes(b"decode(__bb_ctx)"))
            .map_err(|e| ScriptError::Js(e.to_string()))?;

        let frames = emitted.borrow().clone();
        let logs = logs.borrow().clone();
        Ok(ScriptRunOutput { frames, logs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus_badger_core::CaptureStore;
    use serde_json::json;

    #[test]
    fn raw_js_glitch_detector_decoder_works() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        store.fill_range(0, 0, 1000, false).unwrap();
        // 1 normal pulse (100 us) + 1 narrow glitch (2 us)
        store.fill_range(0, 100, 200, true).unwrap();
        store.fill_range(0, 500, 502, true).unwrap();

        let src = r#"
            const meta = {
                id: "glitch-finder",
                name: "Glitch Finder",
                kind: "protocol",
                channels: [{ id: "sig", required: true }],
                options: [{ id: "max_glitch_us", default: 5 }]
            };
            function decode(ctx) {
                const edges = ctx.edges("sig");
                for (let i = 0; i + 1 < edges.length; i++) {
                    if (edges[i].level === 1 && edges[i + 1].level === 0) {
                        const us = ((edges[i + 1].sample - edges[i].sample) / ctx.sampleRate) * 1e6;
                        if (us <= ctx.options.max_glitch_us) {
                            ctx.emit({
                                start: edges[i].sample,
                                end: edges[i + 1].sample,
                                type: "glitch",
                                label: `GLITCH ${us.toFixed(1)}us`,
                                severity: "warning",
                                fields: { width_us: us }
                            });
                        }
                    }
                }
            }
        "#;

        let decoder = ScriptDecoder::compile(src).unwrap();
        let mut ch = BTreeMap::new();
        ch.insert("sig".into(), 0);
        let out = decoder.run(&store, &ch, &BTreeMap::new(), &[]).unwrap();

        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0].start_sample, 500);
        assert_eq!(out.frames[0].end_sample, 502);
        assert_eq!(out.frames[0].severity, FrameSeverity::Warning);
        assert_eq!(out.frames[0].fields["width_us"], json!(2.0));
    }

    #[test]
    fn stacked_js_hla_decodes_tmp102_temperature_from_i2c_frames() {
        let store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        let upstream = vec![
            DecodedFrame::new(10, 50, "address", "0x48 R ACK")
                .with_field("address", json!(0x48))
                .with_field("rw", json!("read")),
            DecodedFrame::new(60, 100, "data", "0x19 ACK").with_field("value", json!(0x19)),
            DecodedFrame::new(110, 150, "data", "0x80 NACK").with_field("value", json!(0x80)),
        ];

        let hla_src = r#"
            const meta = {
                id: "tmp102-hla",
                name: "TMP102 Temp HLA",
                kind: "hla",
                input_decoder: "i2c"
            };
            function decode(ctx) {
                const bytes = ctx.frames.filter(f => f.frame_type === "data");
                if (bytes.length >= 2) {
                    const raw = ((bytes[0].fields.value << 8) | bytes[1].fields.value) >> 4;
                    const tempC = raw * 0.0625;
                    ctx.emit({
                        start: bytes[0].start_sample,
                        end: bytes[1].end_sample,
                        type: "temperature",
                        label: `${tempC.toFixed(2)} C`,
                        fields: { celsius: tempC }
                    });
                }
            }
        "#;

        let hla = ScriptDecoder::compile(hla_src).unwrap();
        let out = hla
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &upstream)
            .unwrap();

        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0].label, "25.50 C");
        assert_eq!(out.frames[0].fields["celsius"], json!(25.5));
    }

    #[test]
    fn script_compile_and_run_report_clear_errors_and_capture_logs() {
        // Syntax error
        assert!(matches!(
            ScriptDecoder::compile("function decode( { broken"),
            Err(ScriptError::Js(_))
        ));

        // Missing decode function
        assert!(matches!(
            ScriptDecoder::compile("const meta = { id: 'x', name: 'X' };"),
            Err(ScriptError::InvalidMeta(_))
        ));

        // Missing meta object
        assert!(matches!(
            ScriptDecoder::compile("function decode(ctx) {}"),
            Err(ScriptError::InvalidMeta(_))
        ));

        // Missing required channel at run time
        let dec = ScriptDecoder::compile(
            r#"
            const meta = {
                id: "needs-ch",
                name: "Needs Channel",
                channels: [{ id: "sig", name: "Signal", required: true }]
            };
            function decode(ctx) {
                ctx.log("rate=" + ctx.sampleRate + " level=" + ctx.sampleAt("sig", 0));
            }
            "#,
        )
        .unwrap();
        let store = CaptureStore::with_default_channels(2_000_000, 1).unwrap();
        assert!(matches!(
            dec.run(&store, &BTreeMap::new(), &BTreeMap::new(), &[]),
            Err(ScriptError::MissingChannel(_))
        ));

        // Valid run captures ctx.log output
        let chs = [("sig".to_string(), 0usize)].into_iter().collect();
        let out = dec.run(&store, &chs, &BTreeMap::new(), &[]).unwrap();
        assert_eq!(out.logs, vec!["rate=2000000 level=0"]);

        // Runtime exception inside decode() returns ScriptError::Js
        let throwing = ScriptDecoder::compile(
            r#"
            const meta = { id: "boom", name: "Boom" };
            function decode(ctx) { throw new Error("kaboom"); }
            "#,
        )
        .unwrap();
        let err = throwing
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(matches!(err, ScriptError::Js(msg) if msg.contains("kaboom")));
    }

    #[test]
    fn esm_export_syntax_and_structured_diagnostics_work() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        let esm = r#"
export const meta = {
    id: "esm-demo",
    name: "ESM Demo HLA",
    kind: "hla",
    input_decoder: "i2c"
};
export function decode(ctx) {
    ctx.log("esm ok");
    ctx.emit({ start: 10, end: 20, type: "note", label: "ESM!" });
}
"#;
        let dec = ScriptDecoder::compile(esm).unwrap();
        let out = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap();
        assert_eq!(out.logs, vec!["esm ok"]);
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0].label, "ESM!");

        let bad = ScriptDecoder::compile("const meta = {\n  id: 'x'\n};\nfunction decode(ctx) {\n  const x = @;\n}").unwrap_err();
        let diag = bad.diagnostic();
        assert_eq!(diag.kind, "syntax");
        assert_eq!(diag.line, Some(5), "expected line 5 in {:?}", diag);
    }
}


