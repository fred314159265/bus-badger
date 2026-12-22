use boa_engine::object::builtins::JsArray;
use boa_engine::object::{FunctionObjectBuilder, IntegrityLevel, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{js_string, Context, JsArgs, JsNativeError, JsValue, NativeFunction, Source};
use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};
use thiserror::Error;

const MAX_JSON_DEPTH: usize = 16;
const MAX_JSON_ARRAY_LEN: usize = 4_096;
const MAX_JSON_KEYS: usize = 4_096;
const MAX_EMITTED_FRAMES: usize = 25_000;
const MAX_LABEL_CHARS: usize = 1_024;
const MAX_FRAME_TYPE_CHARS: usize = 256;
const MAX_LOG_ENTRIES: usize = 500;
const MAX_LOG_LINE_CHARS: usize = 2_048;
const MAX_EXECUTION_MS: u64 = 5_000;
const COMPILE_LOOP_ITERATION_LIMIT: u64 = 250_000;
const RUN_LOOP_ITERATION_LIMIT: u64 = 1_000_000;
const RECURSION_LIMIT: usize = 128;
const STACK_SIZE_LIMIT: usize = 8 * 1024;
const JS_SAFE_MASK_53: u64 = (1u64 << 53) - 1;

#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("JavaScript execution error: {0}")]
    Js(String),

    #[error("JavaScript runtime error: {message}")]
    Runtime { message: String, logs: Vec<String> },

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
    pub fn logs(&self) -> &[String] {
        match self {
            ScriptError::Runtime { logs, .. } => logs,
            _ => &[],
        }
    }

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
            ScriptError::Runtime { message, .. } => {
                let (line, column) = parse_js_line_col(message);
                ScriptDiagnostic {
                    kind: "runtime".into(),
                    message: message.clone(),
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

fn create_sandboxed_context(loop_iteration_limit: u64) -> Context {
    let mut ctx = Context::default();
    let limits = ctx.runtime_limits_mut();
    limits.set_loop_iteration_limit(loop_iteration_limit);
    limits.set_recursion_limit(RECURSION_LIMIT);
    limits.set_stack_size_limit(STACK_SIZE_LIMIT);
    ctx
}

fn check_execution_deadline(started: Instant) -> boa_engine::JsResult<()> {
    if started.elapsed() > Duration::from_millis(MAX_EXECUTION_MS) {
        return Err(JsNativeError::error()
            .with_message(format!(
                "script execution exceeded wall-clock timeout ({MAX_EXECUTION_MS} ms)"
            ))
            .into());
    }
    Ok(())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

fn parse_non_neg_u64(val: &JsValue, err_msg: &str) -> boa_engine::JsResult<u64> {
    match val {
        JsValue::Integer(i) if *i >= 0 => Ok(*i as u64),
        JsValue::Rational(f) if f.is_finite() && *f >= 0.0 => Ok(f.trunc() as u64),
        _ => Err(JsNativeError::range()
            .with_message(err_msg.to_string())
            .into()),
    }
}

fn parse_row_u8(val: &JsValue) -> boa_engine::JsResult<u8> {
    let err = || {
        JsNativeError::range()
            .with_message("ctx.emit() row must be between 0 and 255")
            .into()
    };
    match val {
        JsValue::Integer(i) if (0..=255).contains(i) => Ok(*i as u8),
        JsValue::Rational(f)
            if f.is_finite() && (0.0..=255.0).contains(f) && f.fract() == 0.0 =>
        {
            Ok(*f as u8)
        }
        _ => Err(err()),
    }
}

/// Safe, bounded, cycle-detecting conversion from a Boa `JsValue` to `serde_json::Value`.
///
/// Unlike Boa 0.20's `JsValue::to_json`, this never panics on `undefined`, never stack-overflows
/// on circular or deeply nested objects, omits `undefined`/function/symbol properties like
/// `JSON.stringify`, turns non-finite numbers into `Value::Null`, and rejects `BigInt` cleanly.
fn js_value_to_json(
    val: &JsValue,
    ctx: &mut Context,
    depth: usize,
    seen: &mut HashSet<usize>,
) -> boa_engine::JsResult<Option<Value>> {
    match val {
        JsValue::Null => Ok(Some(Value::Null)),
        JsValue::Undefined | JsValue::Symbol(_) => Ok(None),
        JsValue::Boolean(b) => Ok(Some(Value::Bool(*b))),
        JsValue::Integer(i) => Ok(Some(Value::from(*i))),
        JsValue::Rational(f) => {
            if f.is_finite() {
                Ok(Some(
                    serde_json::Number::from_f64(*f)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                ))
            } else {
                Ok(Some(Value::Null))
            }
        }
        JsValue::String(s) => Ok(Some(Value::String(s.to_std_string_escaped()))),
        JsValue::BigInt(_) => Err(JsNativeError::typ()
            .with_message("cannot serialize BigInt in ctx.emit()")
            .into()),
        JsValue::Object(obj) => {
            if obj.is_callable() {
                return Ok(None);
            }
            if depth > MAX_JSON_DEPTH {
                return Err(JsNativeError::range()
                    .with_message(format!(
                        "ctx.emit() object exceeds maximum nesting depth ({MAX_JSON_DEPTH})"
                    ))
                    .into());
            }

            let ptr = obj.as_ref() as *const _ as *const () as usize;
            if !seen.insert(ptr) {
                return Err(JsNativeError::typ()
                    .with_message("circular reference in ctx.emit()")
                    .into());
            }

            let result = if obj.is_array() {
                let len = match JsArray::from_object(obj.clone()).and_then(|a| a.length(ctx)) {
                    Ok(l) => l,
                    Err(e) => {
                        seen.remove(&ptr);
                        return Err(e);
                    }
                };
                if len > MAX_JSON_ARRAY_LEN as u64 {
                    Err(JsNativeError::range()
                        .with_message(format!(
                            "ctx.emit() array exceeds maximum length ({MAX_JSON_ARRAY_LEN})"
                        ))
                        .into())
                } else {
                    let mut arr = Vec::with_capacity(len as usize);
                    let mut err = None;
                    for i in 0..len {
                        match obj.get(i, ctx) {
                            Ok(elem) => match js_value_to_json(&elem, ctx, depth + 1, seen) {
                                Ok(Some(v)) => arr.push(v),
                                Ok(None) => arr.push(Value::Null),
                                Err(e) => {
                                    err = Some(e);
                                    break;
                                }
                            },
                            Err(e) => {
                                err = Some(e);
                                break;
                            }
                        }
                    }
                    match err {
                        Some(e) => Err(e),
                        None => Ok(Some(Value::Array(arr))),
                    }
                }
            } else {
                match obj.own_property_keys(ctx) {
                    Ok(keys) if keys.len() > MAX_JSON_KEYS => Err(JsNativeError::range()
                        .with_message(format!(
                            "ctx.emit() object exceeds maximum property count ({MAX_JSON_KEYS})"
                        ))
                        .into()),
                    Ok(keys) => {
                        let mut map = serde_json::Map::new();
                        let mut err = None;
                        for key in keys {
                            let key_str = match &key {
                                PropertyKey::String(s) => s.to_std_string_escaped(),
                                PropertyKey::Index(idx) => idx.get().to_string(),
                                PropertyKey::Symbol(_) => continue,
                            };
                            let is_enumerable = obj
                                .try_borrow()
                                .ok()
                                .and_then(|b| {
                                    b.properties()
                                        .get(&key)
                                        .map(|d| d.enumerable().unwrap_or(true))
                                })
                                .unwrap_or(true);
                            if !is_enumerable {
                                continue;
                            }
                            match obj.get(key, ctx) {
                                Ok(prop_val) => {
                                    match js_value_to_json(&prop_val, ctx, depth + 1, seen) {
                                        Ok(Some(v)) => {
                                            map.insert(key_str, v);
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
                                            err = Some(e);
                                            break;
                                        }
                                    }
                                }
                                Err(e) => {
                                    err = Some(e);
                                    break;
                                }
                            }
                        }
                        match err {
                            Some(e) => Err(e),
                            None => Ok(Some(Value::Object(map))),
                        }
                    }
                    Err(e) => Err(e),
                }
            };

            seen.remove(&ptr);
            result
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct ScriptDecoderMeta {
    pub id: String,
    #[serde(default)]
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
        let mut ctx = create_sandboxed_context(COMPILE_LOOP_ITERATION_LIMIT);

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

        let started = Instant::now();
        let mut js = create_sandboxed_context(RUN_LOOP_ITERATION_LIMIT);
        let normalized = normalize_script_source(&self.source);

        // Evaluate user decoder script
        js.eval(Source::from_bytes(normalized.as_bytes()))
            .map_err(|e| ScriptError::Runtime {
                message: e.to_string(),
                logs: Vec::new(),
            })?;

        // Shared Rust state accessed by JS host callbacks (only live during this `run` call).
        let capture_rc = Rc::new(capture.clone());
        let channel_map_rc = Rc::new(channels.clone());
        let emitted: Rc<RefCell<Vec<DecodedFrame>>> = Rc::new(RefCell::new(Vec::new()));
        let logs: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        // Helper: resolve channel name or numeric index inside JS callbacks
        let resolve_ch = |arg: &JsValue,
                          ch_map: &BTreeMap<String, usize>|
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
            match arg {
                JsValue::Integer(i) if *i >= 0 => Ok(*i as usize),
                JsValue::Rational(f) if f.is_finite() && *f >= 0.0 && f.fract() == 0.0 => {
                    Ok(*f as usize)
                }
                _ => Err(JsNativeError::typ()
                    .with_message("channel must be a mapped channel name or non-negative index")
                    .into()),
            }
        };

        // `ctx.edges(channel, start?, end?, maxEdges?) -> [{ sample, level }, ...]`
        let cap_edges = Rc::clone(&capture_rc);
        let ch_edges = Rc::clone(&channel_map_rc);
        let edges_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                check_execution_deadline(started)?;
                let ch_arg = args.get_or_undefined(0);
                let ch_idx = resolve_ch(ch_arg, &ch_edges)?;

                let start = match args.get(1) {
                    Some(v) if !v.is_undefined() && !v.is_null() => parse_non_neg_u64(
                        v,
                        "ctx.edges() start must be a non-negative finite number",
                    )?,
                    _ => 0,
                };
                let end = match args.get(2) {
                    Some(v) if !v.is_undefined() && !v.is_null() => parse_non_neg_u64(
                        v,
                        "ctx.edges() end must be a non-negative finite number",
                    )?,
                    _ => cap_edges.sample_count(),
                };
                let max_edges = match args.get(3) {
                    Some(v) if !v.is_undefined() && !v.is_null() => Some(parse_non_neg_u64(
                        v,
                        "ctx.edges() maxEdges must be a non-negative finite number",
                    )? as usize),
                    _ => None,
                };

                if max_edges == Some(0) {
                    return Ok(JsArray::new(js_ctx).into());
                }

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
            NativeFunction::from_closure(move |_this, args, _js_ctx| {
                check_execution_deadline(started)?;
                let ch_idx = resolve_ch(args.get_or_undefined(0), &ch_sample)?;
                let sample = parse_non_neg_u64(
                    args.get_or_undefined(1),
                    "ctx.sampleAt() sampleIndex must be a non-negative finite number",
                )?;
                let count = cap_sample.sample_count();
                if (count > 0 && sample >= count) || (count == 0 && sample > 0) {
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "ctx.sampleAt() sampleIndex {sample} out of bounds (sampleCount={count})"
                        ))
                        .into());
                }
                let level = cap_sample
                    .sample_at(ch_idx, sample)
                    .map_err(|e| JsNativeError::error().with_message(e.to_string()))?;
                Ok(JsValue::from(level))
            })
        };

        // `ctx.sampleMaskAt(sampleIndex) -> bitmask (up to 53 bits)`
        let cap_mask = Rc::clone(&capture_rc);
        let sample_mask_at_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, _js_ctx| {
                check_execution_deadline(started)?;
                let sample = parse_non_neg_u64(
                    args.get_or_undefined(0),
                    "ctx.sampleMaskAt() sampleIndex must be a non-negative finite number",
                )?;
                let count = cap_mask.sample_count();
                if (count > 0 && sample >= count) || (count == 0 && sample > 0) {
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "ctx.sampleMaskAt() sampleIndex {sample} out of bounds (sampleCount={count})"
                        ))
                        .into());
                }
                let masked = cap_mask.sample_mask_at(sample) & JS_SAFE_MASK_53;
                let val = i32::try_from(masked)
                    .map(JsValue::from)
                    .unwrap_or_else(|_| JsValue::from(masked as f64));
                Ok(val)
            })
        };

        // `ctx.emit({ start, end, type?, frame_type?, label, fields?, row?, severity? })`
        let emitted_ref = Rc::clone(&emitted);
        let emit_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                check_execution_deadline(started)?;
                if emitted_ref.borrow().len() >= MAX_EMITTED_FRAMES {
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "exceeded maximum emitted frames ({MAX_EMITTED_FRAMES})"
                        ))
                        .into());
                }

                let val = args.get_or_undefined(0);
                let Some(js_obj) = val.as_object() else {
                    return Err(JsNativeError::typ()
                        .with_message("ctx.emit() expects a plain object")
                        .into());
                };
                if js_obj.is_array() || js_obj.is_callable() {
                    return Err(JsNativeError::typ()
                        .with_message("ctx.emit() expects a plain object")
                        .into());
                }

                let start_raw = {
                    let s = js_obj.get(js_string!("start_sample"), js_ctx)?;
                    if !s.is_undefined() && !s.is_null() {
                        s
                    } else {
                        js_obj.get(js_string!("start"), js_ctx)?
                    }
                };
                let start_sample = parse_non_neg_u64(
                    &start_raw,
                    "ctx.emit() requires non-negative numeric 'start_sample' (or 'start')",
                )?;

                let end_raw = {
                    let e = js_obj.get(js_string!("end_sample"), js_ctx)?;
                    if !e.is_undefined() && !e.is_null() {
                        e
                    } else {
                        js_obj.get(js_string!("end"), js_ctx)?
                    }
                };
                let end_sample = if end_raw.is_undefined() || end_raw.is_null() {
                    start_sample.saturating_add(1)
                } else {
                    parse_non_neg_u64(
                        &end_raw,
                        "ctx.emit() requires non-negative numeric 'end_sample' (or 'end')",
                    )?
                };
                if end_sample < start_sample {
                    return Err(JsNativeError::range()
                        .with_message("ctx.emit() end_sample must be >= start_sample")
                        .into());
                }

                let type_raw = {
                    let t = js_obj.get(js_string!("type"), js_ctx)?;
                    if !t.is_undefined() && !t.is_null() {
                        t
                    } else {
                        js_obj.get(js_string!("frame_type"), js_ctx)?
                    }
                };
                let frame_type = if let Some(s) = type_raw.as_string() {
                    truncate_chars(&s.to_std_string_escaped(), MAX_FRAME_TYPE_CHARS)
                } else {
                    "frame".to_string()
                };

                let label_raw = js_obj.get(js_string!("label"), js_ctx)?;
                let label = if let Some(s) = label_raw.as_string() {
                    truncate_chars(&s.to_std_string_escaped(), MAX_LABEL_CHARS)
                } else if label_raw.is_number() || label_raw.is_boolean() {
                    truncate_chars(
                        &label_raw.to_string(js_ctx)?.to_std_string_escaped(),
                        MAX_LABEL_CHARS,
                    )
                } else {
                    String::new()
                };

                let row_raw = js_obj.get(js_string!("row"), js_ctx)?;
                let row = if row_raw.is_undefined() || row_raw.is_null() {
                    0
                } else {
                    parse_row_u8(&row_raw)?
                };

                let sev_raw = js_obj.get(js_string!("severity"), js_ctx)?;
                let severity = match sev_raw
                    .as_string()
                    .map(|s| s.to_std_string_escaped())
                    .as_deref()
                    .unwrap_or("normal")
                {
                    "info" => FrameSeverity::Info,
                    "warning" | "warn" => FrameSeverity::Warning,
                    "error" => FrameSeverity::Error,
                    _ => FrameSeverity::Normal,
                };

                let fields_raw = js_obj.get(js_string!("fields"), js_ctx)?;
                let mut fields = BTreeMap::new();
                if !fields_raw.is_undefined() && !fields_raw.is_null() {
                    let mut seen = HashSet::new();
                    let top_ptr = js_obj.as_ref() as *const _ as *const () as usize;
                    seen.insert(top_ptr);
                    match js_value_to_json(&fields_raw, js_ctx, 0, &mut seen)? {
                        Some(Value::Object(map)) => {
                            for (k, v) in map {
                                fields.insert(k, v);
                            }
                        }
                        Some(_) | None => {
                            return Err(JsNativeError::typ()
                                .with_message("ctx.emit() fields must be a plain object")
                                .into());
                        }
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

        // `ctx.log(msg, ...)`
        let logs_ref = Rc::clone(&logs);
        let log_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                check_execution_deadline(started)?;
                let mut log_vec = logs_ref.borrow_mut();
                if log_vec.len() < MAX_LOG_ENTRIES {
                    let msg = if args.is_empty() {
                        String::new()
                    } else if args.len() == 1 {
                        args.get_or_undefined(0)
                            .to_string(js_ctx)?
                            .to_std_string_escaped()
                    } else {
                        let mut parts = Vec::with_capacity(args.len());
                        for arg in args {
                            parts.push(arg.to_string(js_ctx)?.to_std_string_escaped());
                        }
                        parts.join(" ")
                    };
                    log_vec.push(truncate_chars(&msg, MAX_LOG_LINE_CHARS));
                }
                Ok(JsValue::undefined())
            })
        };

        let options_val = JsValue::from_json(&Value::Object(resolved_options), &mut js)
            .map_err(|e| ScriptError::Js(e.to_string()))?;
        let frames_json = serde_json::to_value(upstream_frames)
            .map_err(|e| ScriptError::Js(e.to_string()))?;
        let frames_val = JsValue::from_json(&frames_json, &mut js)
            .map_err(|e| ScriptError::Js(e.to_string()))?;

        let prop_attr = Attribute::READONLY | Attribute::ENUMERABLE;

        let channels_obj = {
            let mut init = ObjectInitializer::new(&mut js);
            for (name, &idx) in channels {
                let idx_val = i32::try_from(idx)
                    .map(JsValue::from)
                    .unwrap_or_else(|_| JsValue::from(idx as f64));
                init.property(js_string!(name.as_str()), idx_val, prop_attr);
            }
            init.build()
        };
        let _ = channels_obj.set_integrity_level(IntegrityLevel::Frozen, &mut js);

        let edges_obj = FunctionObjectBuilder::new(js.realm(), edges_fn)
            .name(js_string!("edges"))
            .length(1)
            .constructor(false)
            .build();
        let sample_at_obj = FunctionObjectBuilder::new(js.realm(), sample_at_fn)
            .name(js_string!("sampleAt"))
            .length(2)
            .constructor(false)
            .build();
        let sample_mask_at_obj = FunctionObjectBuilder::new(js.realm(), sample_mask_at_fn)
            .name(js_string!("sampleMaskAt"))
            .length(1)
            .constructor(false)
            .build();
        let emit_obj = FunctionObjectBuilder::new(js.realm(), emit_fn)
            .name(js_string!("emit"))
            .length(1)
            .constructor(false)
            .build();
        let log_obj = FunctionObjectBuilder::new(js.realm(), log_fn)
            .name(js_string!("log"))
            .length(1)
            .constructor(false)
            .build();

        let ctx_obj = ObjectInitializer::new(&mut js)
            .property(
                js_string!("sampleRate"),
                JsValue::from(capture.sample_rate() as f64),
                prop_attr,
            )
            .property(
                js_string!("sampleCount"),
                JsValue::from(capture.sample_count() as f64),
                prop_attr,
            )
            .property(js_string!("options"), options_val, prop_attr)
            .property(js_string!("frames"), frames_val, prop_attr)
            .property(js_string!("channels"), channels_obj, prop_attr)
            .property(js_string!("edges"), edges_obj, prop_attr)
            .property(js_string!("sampleAt"), sample_at_obj, prop_attr)
            .property(js_string!("sampleMaskAt"), sample_mask_at_obj, prop_attr)
            .property(js_string!("emit"), emit_obj, prop_attr)
            .property(js_string!("log"), log_obj, prop_attr)
            .build();

        js.register_global_property(js_string!("__bb_ctx"), ctx_obj, Attribute::all())
            .map_err(|e| ScriptError::Js(e.to_string()))?;

        let ret = js
            .eval(Source::from_bytes(b"decode(__bb_ctx)"))
            .map_err(|e| ScriptError::Runtime {
                message: e.to_string(),
                logs: logs.borrow().clone(),
            })?;

        if ret.is_promise() {
            return Err(ScriptError::Runtime {
                message:
                    "async decode(ctx) is not supported; define a synchronous function decode(ctx)"
                        .into(),
                logs: logs.borrow().clone(),
            });
        }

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

        // Runtime exception inside decode() returns ScriptError::Runtime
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
        assert!(matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("kaboom")));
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

    #[test]
    fn emit_handles_undefined_functions_nonfinite_and_invalid_top_level_without_panic() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();

        // ctx.emit() with no args
        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "emit-empty" };
            function decode(ctx) { ctx.emit(); }
            "#,
        )
        .unwrap();
        let err = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("plain object")),
            "unexpected error: {err:?}"
        );

        // ctx.emit(undefined)
        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "emit-undef" };
            function decode(ctx) { ctx.emit(undefined); }
            "#,
        )
        .unwrap();
        let err = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("plain object")),
            "unexpected error: {err:?}"
        );

        // fields with undefined, function, symbol, NaN, Infinity, array containing undefined, and shared DAG object
        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "emit-fields" };
            function decode(ctx) {
                const shared = { x: 42 };
                ctx.emit({
                    start_sample: 10,
                    end_sample: 20,
                    row: 1.0,
                    label: "ok",
                    fields: {
                        a: undefined,
                        b: 1,
                        fn: () => 123,
                        sym: Symbol("s"),
                        nan: NaN,
                        inf: Infinity,
                        arr: [1, undefined, () => {}, NaN],
                        d1: shared,
                        d2: shared
                    }
                });
            }
            "#,
        )
        .unwrap();
        let out = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap();
        assert_eq!(out.frames.len(), 1);
        let f = &out.frames[0];
        assert_eq!(f.start_sample, 10);
        assert_eq!(f.end_sample, 20);
        assert_eq!(f.row, 1);
        assert!(!f.fields.contains_key("a"));
        assert!(!f.fields.contains_key("fn"));
        assert!(!f.fields.contains_key("sym"));
        assert_eq!(f.fields["b"], json!(1));
        assert_eq!(f.fields["nan"], Value::Null);
        assert_eq!(f.fields["inf"], Value::Null);
        assert_eq!(f.fields["arr"], json!([1, null, null, null]));
        assert_eq!(f.fields["d1"], json!({"x": 42}));
        assert_eq!(f.fields["d2"], json!({"x": 42}));

        // BigInt in fields -> clean TypeError, no panic
        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "emit-bigint" };
            function decode(ctx) {
                ctx.emit({ start: 0, end: 1, fields: { big: 123n } });
            }
            "#,
        )
        .unwrap();
        let err = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("BigInt")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn emit_rejects_circular_and_deeply_nested_fields() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();

        // Circular fields
        let circular = ScriptDecoder::compile(
            r#"
            const meta = { id: "circular" };
            function decode(ctx) {
                const obj = { ok: true };
                obj.self = obj;
                ctx.emit({ start: 0, end: 1, fields: obj });
            }
            "#,
        )
        .unwrap();
        let err = circular
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("circular reference")),
            "unexpected error: {err:?}"
        );

        // Deeply nested fields (> 16)
        let deep = ScriptDecoder::compile(
            r#"
            const meta = { id: "deep" };
            function decode(ctx) {
                let root = {};
                let cur = root;
                for (let i = 0; i < 20; i++) {
                    cur.next = {};
                    cur = cur.next;
                }
                ctx.emit({ start: 0, end: 1, fields: root });
            }
            "#,
        )
        .unwrap();
        let err = deep
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("maximum nesting depth")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn infinite_loops_halt_quickly_in_compile_and_run() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();

        let t0 = Instant::now();
        let compile_err = ScriptDecoder::compile(
            r#"
            const meta = { id: "hang-compile" };
            while (true) {}
            function decode(ctx) {}
            "#,
        )
        .unwrap_err();
        let compile_elapsed = t0.elapsed();
        assert!(
            matches!(compile_err, ScriptError::Js(_)),
            "expected ScriptError::Js, got {compile_err:?}"
        );
        assert!(
            compile_elapsed < Duration::from_secs(10),
            "compile infinite loop took {:?}",
            compile_elapsed
        );

        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "hang-run" };
            function decode(ctx) {
                ctx.log("about to loop");
                while (true) {}
            }
            "#,
        )
        .unwrap();
        let t1 = Instant::now();
        let run_err = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        let run_elapsed = t1.elapsed();
        assert!(
            matches!(run_err, ScriptError::Runtime { ref logs, .. } if logs == &vec!["about to loop".to_string()]),
            "expected ScriptError::Runtime with preserved logs, got {run_err:?}"
        );
        assert!(
            run_elapsed < Duration::from_secs(10),
            "run infinite loop took {:?}",
            run_elapsed
        );
    }

    #[test]
    fn emit_caps_frames_and_label_length() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();

        // Exceeding MAX_EMITTED_FRAMES (25,000)
        let spam = ScriptDecoder::compile(
            r#"
            const meta = { id: "frame-spam" };
            function decode(ctx) {
                for (let i = 0; i < 25005; i++) {
                    ctx.emit({ start: i, end: i + 1, label: "x" });
                }
            }
            "#,
        )
        .unwrap();
        let err = spam
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("exceeded maximum emitted frames (25000)")),
            "unexpected error: {err:?}"
        );

        // Label length truncation at 1024 chars
        let long_label = ScriptDecoder::compile(
            r#"
            const meta = { id: "long-label" };
            function decode(ctx) {
                ctx.emit({ start: 0, end: 1, label: "a".repeat(2000) });
            }
            "#,
        )
        .unwrap();
        let out = long_label
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap();
        assert_eq!(out.frames[0].label.chars().count(), MAX_LABEL_CHARS);
    }

    #[test]
    fn logs_preserved_on_runtime_error_and_capped() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();

        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "log-then-crash" };
            function decode(ctx) {
                ctx.log("step 1");
                ctx.log("step 2");
                throw new Error("boom after logs");
            }
            "#,
        )
        .unwrap();
        let err = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert_eq!(err.logs(), &["step 1", "step 2"]);
        let diag = err.diagnostic();
        assert_eq!(diag.kind, "runtime");
        assert!(diag.message.contains("boom after logs"));

        // Log entry count and line length caps
        let noisy = ScriptDecoder::compile(
            r#"
            const meta = { id: "noisy-logs" };
            function decode(ctx) {
                for (let i = 0; i < 600; i++) {
                    ctx.log("z".repeat(3000));
                }
            }
            "#,
        )
        .unwrap();
        let out = noisy
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap();
        assert_eq!(out.logs.len(), MAX_LOG_ENTRIES);
        assert_eq!(out.logs[0].chars().count(), MAX_LOG_LINE_CHARS);
    }

    #[test]
    fn async_decode_returns_clear_runtime_error() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "async-dec" };
            async function decode(ctx) {
                ctx.log("started async");
                return 42;
            }
            "#,
        )
        .unwrap();
        let err = dec
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, ref logs }
                if message.contains("async decode(ctx) is not supported") && logs == &vec!["started async".to_string()]),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn ctx_properties_and_methods_are_enumerable_and_channels_and_mask_work() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 4).unwrap();
        store.fill_range(0, 0, 100, false).unwrap();
        store.fill_range(1, 0, 100, false).unwrap();
        store.fill_range(2, 0, 100, false).unwrap();
        store.fill_range(3, 0, 100, false).unwrap();
        // At sample 50: ch0=1, ch2=1 => mask = 0b0101 = 5
        store.fill_range(0, 40, 60, true).unwrap();
        store.fill_range(2, 40, 60, true).unwrap();

        let dec = ScriptDecoder::compile(
            r#"
            const meta = {
                id: "ctx-introspect",
                channels: [{ id: "a", required: true }, { id: "b", required: true }]
            };
            function decode(ctx) {
                const keys = Object.keys(ctx);
                ctx.emit({
                    start: 0,
                    end: 1,
                    fields: {
                        keys,
                        ch_a: ctx.channels.a,
                        ch_b: ctx.channels.b,
                        mask50: ctx.sampleMaskAt(50),
                        mask10: ctx.sampleMaskAt(10)
                    }
                });
            }
            "#,
        )
        .unwrap();
        let mut ch = BTreeMap::new();
        ch.insert("a".into(), 0);
        ch.insert("b".into(), 2);
        let out = dec.run(&store, &ch, &BTreeMap::new(), &[]).unwrap();
        let f = &out.frames[0];
        let keys: Vec<String> = serde_json::from_value(f.fields["keys"].clone()).unwrap();
        for expected in [
            "sampleRate",
            "sampleCount",
            "options",
            "frames",
            "channels",
            "edges",
            "sampleAt",
            "sampleMaskAt",
            "emit",
            "log",
        ] {
            assert!(
                keys.iter().any(|k| k == expected),
                "missing '{expected}' in Object.keys(ctx) = {keys:?}"
            );
        }
        assert_eq!(f.fields["ch_a"], json!(0));
        assert_eq!(f.fields["ch_b"], json!(2));
        assert_eq!(f.fields["mask50"], json!(5));
        assert_eq!(f.fields["mask10"], json!(0));
    }

    #[test]
    fn meta_defaults_name_to_id_and_rejects_unknown_fields() {
        // Omitting meta.name defaults to meta.id
        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "minimal-id" };
            function decode(ctx) {}
            "#,
        )
        .unwrap();
        assert_eq!(dec.meta.name, "minimal-id");

        // Unknown field on meta (e.g. typo `inputs: ["spi"]`) -> InvalidMeta
        let err = ScriptDecoder::compile(
            r#"
            const meta = { id: "bad-meta", inputs: ["spi"] };
            function decode(ctx) {}
            "#,
        )
        .unwrap_err();
        assert!(
            matches!(err, ScriptError::InvalidMeta(ref msg) if msg.contains("unknown field")),
            "unexpected error: {err:?}"
        );

        // Example script compiles cleanly under strict meta validation
        let example_src = include_str!("../../../examples/decoders/tmp102_hla.js");
        let example = ScriptDecoder::compile(example_src).unwrap();
        assert_eq!(example.meta.id, "tmp102-hla");
    }

    #[test]
    fn strict_argument_validation_on_edges_sample_at_and_emit() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        store.fill_range(0, 0, 100, false).unwrap();
        store.fill_range(0, 20, 40, true).unwrap();
        store.fill_range(0, 60, 80, true).unwrap();

        let ch: BTreeMap<String, usize> = [("sig".into(), 0)].into_iter().collect();

        // ctx.edges("sig", 0, 100, 0) returns [] (NOT 1 edge!)
        let dec = ScriptDecoder::compile(
            r#"
            const meta = { id: "edges-zero" };
            function decode(ctx) {
                const e = ctx.edges("sig", 0, 100, 0);
                ctx.emit({ start: 0, end: 1, fields: { count: e.length } });
            }
            "#,
        )
        .unwrap();
        let out = dec.run(&store, &ch, &BTreeMap::new(), &[]).unwrap();
        assert_eq!(out.frames[0].fields["count"], json!(0));

        // Negative / NaN sampleAt -> error
        for bad_expr in [
            r#"ctx.sampleAt("sig", -1)"#,
            r#"ctx.sampleAt("sig", NaN)"#,
            r#"ctx.sampleAt("sig", Infinity)"#,
            r#"ctx.sampleAt("sig", 100)"#,
            r#"ctx.sampleMaskAt(-1)"#,
            r#"ctx.sampleMaskAt(NaN)"#,
            r#"ctx.edges("sig", -5, 100)"#,
            r#"ctx.edges("sig", 0, NaN)"#,
            r#"ctx.edges("sig", 0, 100, -1)"#,
        ] {
            let src = format!(
                "const meta = {{ id: 'arg-check' }}; function decode(ctx) {{ {bad_expr}; }}"
            );
            let dec = ScriptDecoder::compile(src).unwrap();
            let res = dec.run(&store, &ch, &BTreeMap::new(), &[]);
            assert!(
                matches!(res, Err(ScriptError::Runtime { .. })),
                "expected Runtime error for `{bad_expr}`, got {res:?}"
            );
        }

        // ctx.emit with end < start -> RangeError
        let bad_range = ScriptDecoder::compile(
            r#"
            const meta = { id: "bad-range" };
            function decode(ctx) {
                ctx.emit({ start: 50, end: 10, label: "backwards" });
            }
            "#,
        )
        .unwrap();
        let err = bad_range.run(&store, &ch, &BTreeMap::new(), &[]).unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("end_sample must be >= start_sample")),
            "unexpected error: {err:?}"
        );

        // ctx.emit with row: 99999 -> RangeError
        let bad_row = ScriptDecoder::compile(
            r#"
            const meta = { id: "bad-row" };
            function decode(ctx) {
                ctx.emit({ start: 10, end: 20, row: 99999 });
            }
            "#,
        )
        .unwrap();
        let err = bad_row.run(&store, &ch, &BTreeMap::new(), &[]).unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("row must be between 0 and 255")),
            "unexpected error: {err:?}"
        );

        // ctx.emit missing start -> clear error mentioning start_sample / start
        let missing_start = ScriptDecoder::compile(
            r#"
            const meta = { id: "no-start" };
            function decode(ctx) {
                ctx.emit({ label: "no start" });
            }
            "#,
        )
        .unwrap();
        let err = missing_start
            .run(&store, &ch, &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("non-negative numeric 'start_sample' (or 'start')")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn recursion_limit_self_referential_emit_and_legitimate_200k_loop() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();

        // Infinite recursion hits recursion limit cleanly
        let recurse = ScriptDecoder::compile(
            r#"
            const meta = { id: "recurse" };
            function boom() { return boom(); }
            function decode(ctx) { boom(); }
            "#,
        )
        .unwrap();
        let err = recurse
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(matches!(err, ScriptError::Runtime { .. }), "got {err:?}");

        // Self-referential emit object (obj.fields = obj) caught as circular reference
        let self_emit = ScriptDecoder::compile(
            r#"
            const meta = { id: "self-emit" };
            function decode(ctx) {
                const frame = { start: 0, end: 1 };
                frame.fields = frame;
                ctx.emit(frame);
            }
            "#,
        )
        .unwrap();
        let err = self_emit
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::Runtime { ref message, .. } if message.contains("circular reference")),
            "unexpected error: {err:?}"
        );

        // Unknown field inside channel/option decl rejected
        assert!(matches!(
            ScriptDecoder::compile(
                r#"const meta = { id: "x", channels: [{ id: "c", bogus: 1 }] }; function decode(ctx) {}"#
            ),
            Err(ScriptError::InvalidMeta(_))
        ));
        assert!(matches!(
            ScriptDecoder::compile(
                r#"const meta = { id: "x", options: [{ id: "o", bogus: 1 }] }; function decode(ctx) {}"#
            ),
            Err(ScriptError::InvalidMeta(_))
        ));

        // Legitimate 200k-iteration decoder loop completes cleanly
        let big_loop = ScriptDecoder::compile(
            r#"
            const meta = { id: "big-loop" };
            function decode(ctx) {
                let sum = 0;
                for (let i = 0; i < 200000; i++) {
                    sum += 1;
                }
                ctx.emit({ start: 0, end: 1, fields: { sum } });
            }
            "#,
        )
        .unwrap();
        let out = big_loop
            .run(&store, &BTreeMap::new(), &BTreeMap::new(), &[])
            .unwrap();
        assert_eq!(out.frames[0].fields["sum"], json!(200000));
    }
}


