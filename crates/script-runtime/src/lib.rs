use boa_engine::object::builtins::JsArray;
use boa_engine::object::{FunctionObjectBuilder, IntegrityLevel, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyDescriptor, PropertyKey};
use boa_engine::{
    js_string, Context, JsArgs, JsNativeError, JsObject, JsValue, NativeFunction, Script, Source,
};
use bus_badger_core::{CaptureStore, DecodedFrame, Edge, FrameSeverity};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::ptr::NonNull;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};
use thiserror::Error;

const MAX_JSON_DEPTH: usize = 16;
const MAX_JSON_ARRAY_LEN: usize = 4_096;
const MAX_JSON_KEYS: usize = 4_096;
/// Total JSON values one `ctx.emit()` may produce. Depth and width limits alone do not bound a
/// shared (DAG) object graph, which expands exponentially when it is copied out as a tree.
const MAX_JSON_NODES: usize = 65_536;
/// Total string bytes (keys + values) one `ctx.emit()` may copy into `fields`.
const MAX_JSON_STRING_BYTES: usize = 1024 * 1024;
/// Frames kept per run. A typical two-field frame costs about 0.5 KiB of host memory, so
/// this is roughly 125 MB, and it covers a quarter of a million decoded UART bytes.
const MAX_EMITTED_FRAMES: usize = 250_000;
/// Approximate host memory all emitted frames of one run may use (guards against few huge frames).
const MAX_EMITTED_BYTES: usize = 256 * 1024 * 1024;
/// Edges one `ctx.edges()` call may return (each becomes a JS object; a full array peaks
/// at roughly 400 MB).
const MAX_EDGES_PER_CALL: usize = 1_000_000;
const MAX_LABEL_CHARS: usize = 1_024;
const MAX_FRAME_TYPE_CHARS: usize = 256;
const MAX_LOG_ENTRIES: usize = 500;
const MAX_LOG_LINE_CHARS: usize = 2_048;
/// Limits for one evaluation of untrusted script code.
///
/// Three independent mechanisms are needed because Boa has no single one that covers everything:
///
/// - `wall_clock` is checked between bytecode slices of the outermost VM loop and in every host
///   callback. It does not see code running inside a built-in (`forEach`, `sort`, getters,
///   `eval`, generators), because Boa runs those callbacks in a nested VM loop.
/// - `instructions` is one counter for the whole `Context`, nested loops included, so it bounds
///   exactly the code `wall_clock` cannot interrupt.
/// - `loop_iterations` is counted per call frame by Boa. It is no real bound, but it reports an
///   accidental `while (true) {}` well before the wall-clock deadline.
///
/// None of them can interrupt a single long-running built-in call or cap the JS heap.
///
/// `max_frames` and `max_edges` live here too so tests can reach them without a slow script.
#[derive(Debug, Clone, Copy)]
struct ExecutionLimits {
    wall_clock: Duration,
    instructions: usize,
    loop_iterations: u64,
    max_frames: usize,
    max_edges: usize,
}

const COMPILE_LIMITS: ExecutionLimits = ExecutionLimits {
    wall_clock: Duration::from_millis(2_000),
    instructions: 50_000_000,
    loop_iterations: 5_000_000,
    max_frames: 0,
    max_edges: 0,
};
/// `instructions` allows walking roughly ten million edges. Release builds execute it in about
/// 1.5 s (tight loop) to 30 s (allocating on every step), which is therefore the worst case for a
/// script that hides from the wall clock inside a built-in's callback.
const RUN_LIMITS: ExecutionLimits = ExecutionLimits {
    wall_clock: Duration::from_millis(5_000),
    instructions: 500_000_000,
    loop_iterations: 50_000_000,
    max_frames: MAX_EMITTED_FRAMES,
    max_edges: MAX_EDGES_PER_CALL,
};
/// Boa "clock cycles" executed between two wall-clock checks (well under a millisecond).
const DEADLINE_CHECK_BUDGET: u32 = 50_000;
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

fn create_sandboxed_context(limits: ExecutionLimits) -> boa_engine::JsResult<Context> {
    let mut ctx = Context::builder()
        .instructions_remaining(limits.instructions)
        .build()?;
    let runtime = ctx.runtime_limits_mut();
    runtime.set_loop_iteration_limit(limits.loop_iterations);
    runtime.set_recursion_limit(RECURSION_LIMIT);
    runtime.set_stack_size_limit(STACK_SIZE_LIMIT);
    Ok(ctx)
}

/// Wall-clock budget shared by the VM driver and every host callback of one evaluation.
#[derive(Debug, Clone, Copy)]
struct Deadline {
    started: Instant,
    limit: Duration,
}

impl Deadline {
    fn start(limit: Duration) -> Self {
        Self {
            started: Instant::now(),
            limit,
        }
    }

    /// The error is a Boa runtime-limit error, which script `try/catch` cannot swallow.
    fn check(&self) -> boa_engine::JsResult<()> {
        if self.started.elapsed() > self.limit {
            return Err(JsNativeError::runtime_limit()
                .with_message(format!(
                    "script execution exceeded wall-clock timeout ({} ms)",
                    self.limit.as_millis()
                ))
                .into());
        }
        Ok(())
    }
}

/// Evaluate `source`, checking `deadline` between bytecode slices.
///
/// On timeout the evaluation is abandoned half-way, so `ctx` must not be used again after an error.
fn eval_with_deadline(
    ctx: &mut Context,
    source: &[u8],
    deadline: Deadline,
) -> boa_engine::JsResult<JsValue> {
    // Boa 0.20 panics when a runtime-limit error crosses a Promise or async callback. Letting that
    // unwind further would take down the CLI or MCP server.
    std::panic::catch_unwind(AssertUnwindSafe(|| {
        let script = Script::parse(Source::from_bytes(source), None, ctx)?;
        let mut evaluation = pin!(script.evaluate_async_with_budget(ctx, DEADLINE_CHECK_BUDGET));
        let mut task = std::task::Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(result) = evaluation.as_mut().poll(&mut task) {
                return result;
            }
            deadline.check()?;
        }
    }))
    .unwrap_or_else(|panic| {
        let detail = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown panic");
        let message = if detail.contains("RuntimeLimit") || detail.contains("NoInstructionsRemain")
        {
            "script exceeded an execution limit inside a Promise or async callback".to_string()
        } else {
            format!("internal JavaScript engine error: {detail}")
        };
        Err(JsNativeError::runtime_limit().with_message(message).into())
    })
}

/// Turn a Boa error into the message shown to the script author.
fn describe_js_error(err: &boa_engine::JsError) -> String {
    if err
        .as_native()
        .is_some_and(JsNativeError::is_no_instructions_remain)
    {
        return "RuntimeLimit: script exceeded its instruction budget".into();
    }
    err.to_string()
}

/// Pointer to the capture being decoded, shared with `'static` host callbacks.
///
/// Only a live [`CaptureLoan`] keeps it set, so callbacks can read the caller's capture without
/// `run` copying it (a capture can be gigabytes).
#[derive(Default)]
struct CaptureHandle(Cell<Option<NonNull<CaptureStore>>>);

impl CaptureHandle {
    fn with<R>(
        &self,
        read: impl FnOnce(&CaptureStore) -> boa_engine::JsResult<R>,
    ) -> boa_engine::JsResult<R> {
        let Some(ptr) = self.0.get() else {
            return Err(JsNativeError::error()
                .with_message("capture is no longer available")
                .into());
        };
        // SAFETY: the pointer is only set while a `CaptureLoan` is alive. The loan borrows the
        // capture shared for its whole lifetime and lives in a stack frame below this call, and
        // the handle is `!Send`, so the reference cannot outlive or race the borrow.
        read(unsafe { ptr.as_ref() })
    }
}

/// Scope guard that lends a capture to host callbacks and revokes it on drop (also on unwind).
struct CaptureLoan<'a> {
    handle: Rc<CaptureHandle>,
    _capture: PhantomData<&'a CaptureStore>,
}

impl<'a> CaptureLoan<'a> {
    fn new(capture: &'a CaptureStore) -> Self {
        let handle = Rc::new(CaptureHandle::default());
        handle.0.set(Some(NonNull::from(capture)));
        Self {
            handle,
            _capture: PhantomData,
        }
    }
}

impl Drop for CaptureLoan<'_> {
    fn drop(&mut self) {
        self.handle.0.set(None);
    }
}

/// Frames emitted so far, their approximate memory use, and why collection stopped (if it did).
#[derive(Default)]
struct EmittedFrames {
    frames: Vec<DecodedFrame>,
    approx_bytes: usize,
    truncation: Option<String>,
}

/// Build the `[{ sample, level }, ...]` array returned by `ctx.edges()`.
fn edges_to_js(edges: &[Edge], ctx: &mut Context) -> JsValue {
    let (sample_key, level_key) = (js_string!("sample"), js_string!("level"));
    let data = |value: JsValue| {
        PropertyDescriptor::builder()
            .value(value)
            .writable(true)
            .enumerable(true)
            .configurable(true)
            .build()
    };
    let objects: Vec<JsValue> = edges
        .iter()
        .map(|edge| {
            let obj = JsObject::with_object_proto(ctx.intrinsics());
            let sample = i32::try_from(edge.sample)
                .map(JsValue::from)
                .unwrap_or_else(|_| JsValue::from(edge.sample as f64));
            obj.insert_property(sample_key.clone(), data(sample));
            obj.insert_property(level_key.clone(), data(JsValue::from(edge.level)));
            obj.into()
        })
        .collect();
    JsArray::from_iter(objects, ctx).into()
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

/// Remaining output allowance and approximate host memory used by one `ctx.emit()` conversion.
struct JsonBudget {
    nodes: usize,
    string_bytes: usize,
    approx_bytes: usize,
}

impl JsonBudget {
    fn new() -> Self {
        Self {
            nodes: MAX_JSON_NODES,
            string_bytes: MAX_JSON_STRING_BYTES,
            approx_bytes: 0,
        }
    }

    fn take_node(&mut self) -> boa_engine::JsResult<()> {
        self.nodes = self.nodes.checked_sub(1).ok_or_else(|| {
            JsNativeError::range().with_message(format!(
                "ctx.emit() fields exceed maximum total value count ({MAX_JSON_NODES})"
            ))
        })?;
        self.approx_bytes += std::mem::size_of::<Value>();
        Ok(())
    }

    fn take_string(&mut self, s: &boa_engine::JsString) -> boa_engine::JsResult<String> {
        // `len()` counts UTF-16 units, so check it before copying and the UTF-8 size after.
        let too_long = || {
            JsNativeError::range().with_message(format!(
                "ctx.emit() fields exceed maximum total string size ({MAX_JSON_STRING_BYTES} bytes)"
            ))
        };
        if s.len() > self.string_bytes {
            return Err(too_long().into());
        }
        let out = s.to_std_string_escaped();
        self.string_bytes = self
            .string_bytes
            .checked_sub(out.len())
            .ok_or_else(too_long)?;
        self.approx_bytes += out.len();
        Ok(out)
    }

    /// `BTreeMap` allocates whole nodes of 11 entries, so even a one-field object costs one.
    fn add_map(&mut self, entries: usize) {
        let node = 11 * (std::mem::size_of::<String>() + std::mem::size_of::<Value>());
        self.approx_bytes += entries.div_ceil(11) * node;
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
    budget: &mut JsonBudget,
) -> boa_engine::JsResult<Option<Value>> {
    budget.take_node()?;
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
        JsValue::String(s) => Ok(Some(Value::String(budget.take_string(s)?))),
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
                            Ok(elem) => match js_value_to_json(&elem, ctx, depth + 1, seen, budget) {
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
                                PropertyKey::String(s) => match budget.take_string(s) {
                                    Ok(s) => s,
                                    Err(e) => {
                                        err = Some(e);
                                        break;
                                    }
                                },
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
                                    match js_value_to_json(&prop_val, ctx, depth + 1, seen, budget) {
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
                            None => {
                                budget.add_map(map.len());
                                Ok(Some(Value::Object(map)))
                            }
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
    /// Allowed values offered to the user; empty means free-form (same as native decoders).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Value>,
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
    /// Set when the run stopped early at an output limit. `frames` then holds everything emitted
    /// before the limit; the same message is also appended to `logs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<ScriptDiagnostic>,
}

impl ScriptDecoder {
    /// Validate a JavaScript decoder source string, extract `meta`, and confirm `decode` is callable.
    pub fn compile(source: impl Into<String>) -> Result<Self> {
        Self::compile_with_limits(source.into(), COMPILE_LIMITS)
    }

    fn compile_with_limits(source: String, limits: ExecutionLimits) -> Result<Self> {
        let normalized = normalize_script_source(&source);
        let to_js_error = |e: boa_engine::JsError| ScriptError::Js(describe_js_error(&e));
        let mut ctx = create_sandboxed_context(limits).map_err(to_js_error)?;
        let deadline = Deadline::start(limits.wall_clock);

        eval_with_deadline(&mut ctx, normalized.as_bytes(), deadline).map_err(to_js_error)?;

        // Check `typeof decode === "function"`
        let decode_fn = eval_with_deadline(&mut ctx, b"typeof decode === 'function'", deadline)
            .map_err(to_js_error)?;
        if !decode_fn.to_boolean() {
            return Err(ScriptError::InvalidMeta(
                "script must define a top-level `function decode(ctx)`".into(),
            ));
        }

        // Extract `meta` as JSON
        let meta_json_val = eval_with_deadline(
            &mut ctx,
            b"(typeof meta !== 'undefined' ? JSON.stringify(meta) : null)",
            deadline,
        )
        .map_err(to_js_error)?;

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
    ///
    /// A script that reaches an output limit still returns `Ok` with the frames it produced; check
    /// [`ScriptRunOutput::truncation`].
    pub fn run(
        &self,
        capture: &CaptureStore,
        channels: &BTreeMap<String, usize>,
        options: &BTreeMap<String, Value>,
        upstream_frames: &[DecodedFrame],
    ) -> Result<ScriptRunOutput> {
        self.run_with_limits(capture, channels, options, upstream_frames, RUN_LIMITS)
    }

    fn run_with_limits(
        &self,
        capture: &CaptureStore,
        channels: &BTreeMap<String, usize>,
        options: &BTreeMap<String, Value>,
        upstream_frames: &[DecodedFrame],
        limits: ExecutionLimits,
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

        let mut js = create_sandboxed_context(limits)
            .map_err(|e| ScriptError::Js(describe_js_error(&e)))?;
        let deadline = Deadline::start(limits.wall_clock);
        let normalized = normalize_script_source(&self.source);

        // Evaluate user decoder script
        eval_with_deadline(&mut js, normalized.as_bytes(), deadline).map_err(|e| {
            ScriptError::Runtime {
                message: describe_js_error(&e),
                logs: Vec::new(),
            }
        })?;

        // Shared Rust state accessed by JS host callbacks (only live during this `run` call).
        let loan = CaptureLoan::new(capture);
        let channel_map_rc = Rc::new(channels.clone());
        let emitted: Rc<RefCell<EmittedFrames>> = Rc::default();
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
        let cap_edges = Rc::clone(&loan.handle);
        let ch_edges = Rc::clone(&channel_map_rc);
        let max_edges_per_call = limits.max_edges;
        let edges_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                deadline.check()?;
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
                    _ => u64::MAX, // clamped to the capture length by `edges_in_range`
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

                // Ask for one edge beyond the cap to tell "exactly at the cap" from "too many".
                let limit = max_edges.unwrap_or(usize::MAX).min(max_edges_per_call + 1);
                let edges = cap_edges.with(|cap| {
                    cap.edges_in_range(ch_idx, start, end, Some(limit))
                        .map_err(|e| JsNativeError::error().with_message(e.to_string()).into())
                })?;
                if edges.len() > max_edges_per_call {
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "ctx.edges() matched more than {max_edges_per_call} edges; read the \
                             capture in windows with ctx.edges(ch, start, end), or pass a \
                             maxEdges of at most {max_edges_per_call}"
                        ))
                        .into());
                }
                Ok(edges_to_js(&edges, js_ctx))
            })
        };

        // `ctx.sampleAt(channel, sampleIndex) -> 0 | 1`
        let cap_sample = Rc::clone(&loan.handle);
        let ch_sample = Rc::clone(&channel_map_rc);
        let sample_at_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, _js_ctx| {
                deadline.check()?;
                let ch_idx = resolve_ch(args.get_or_undefined(0), &ch_sample)?;
                let sample = parse_non_neg_u64(
                    args.get_or_undefined(1),
                    "ctx.sampleAt() sampleIndex must be a non-negative finite number",
                )?;
                let count = cap_sample.with(|cap| Ok(cap.sample_count()))?;
                if (count > 0 && sample >= count) || (count == 0 && sample > 0) {
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "ctx.sampleAt() sampleIndex {sample} out of bounds (sampleCount={count})"
                        ))
                        .into());
                }
                let level = cap_sample.with(|cap| {
                    cap.sample_at(ch_idx, sample)
                        .map_err(|e| JsNativeError::error().with_message(e.to_string()).into())
                })?;
                Ok(JsValue::from(level))
            })
        };

        // `ctx.sampleMaskAt(sampleIndex) -> bitmask (up to 53 bits)`
        let cap_mask = Rc::clone(&loan.handle);
        let sample_mask_at_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, _js_ctx| {
                deadline.check()?;
                let sample = parse_non_neg_u64(
                    args.get_or_undefined(0),
                    "ctx.sampleMaskAt() sampleIndex must be a non-negative finite number",
                )?;
                let count = cap_mask.with(|cap| Ok(cap.sample_count()))?;
                if (count > 0 && sample >= count) || (count == 0 && sample > 0) {
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "ctx.sampleMaskAt() sampleIndex {sample} out of bounds (sampleCount={count})"
                        ))
                        .into());
                }
                let masked = cap_mask.with(|cap| {
                    cap.try_sample_mask_at(sample)
                        .map_err(|e| JsNativeError::error().with_message(e.to_string()).into())
                })? & JS_SAFE_MASK_53;
                let val = i32::try_from(masked)
                    .map(JsValue::from)
                    .unwrap_or_else(|_| JsValue::from(masked as f64));
                Ok(val)
            })
        };

        // `ctx.emit({ start, end, type?, frame_type?, label, fields?, row?, severity? })`
        let emitted_ref = Rc::clone(&emitted);
        let max_frames = limits.max_frames;
        let emit_fn = unsafe {
            NativeFunction::from_closure(move |_this, args, js_ctx| {
                deadline.check()?;
                {
                    let mut out = emitted_ref.borrow_mut();
                    let limit = if out.frames.len() >= max_frames {
                        Some(format!("{max_frames} frames"))
                    } else if out.approx_bytes >= MAX_EMITTED_BYTES {
                        Some(format!("{} MiB of frame data", MAX_EMITTED_BYTES >> 20))
                    } else {
                        None
                    };
                    if let Some(limit) = limit {
                        let message = format!(
                            "output truncated: decoder reached the limit of {limit}; \
                             kept the first {} frames",
                            out.frames.len()
                        );
                        out.truncation = Some(message.clone());
                        // Not catchable by the script, so decoding stops here.
                        return Err(JsNativeError::runtime_limit().with_message(message).into());
                    }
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
                let mut budget = JsonBudget::new();
                if !fields_raw.is_undefined() && !fields_raw.is_null() {
                    let mut seen = HashSet::new();
                    let top_ptr = js_obj.as_ref() as *const _ as *const () as usize;
                    seen.insert(top_ptr);
                    match js_value_to_json(&fields_raw, js_ctx, 0, &mut seen, &mut budget)? {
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

                let mut out = emitted_ref.borrow_mut();
                out.approx_bytes += std::mem::size_of::<DecodedFrame>()
                    + frame_type.len()
                    + label.len()
                    + budget.approx_bytes;
                out.frames.push(DecodedFrame {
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
                deadline.check()?;
                if logs_ref.borrow().len() < MAX_LOG_ENTRIES {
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
                    // Borrow only now: `to_string` above may run script code that logs again.
                    logs_ref
                        .borrow_mut()
                        .push(truncate_chars(&msg, MAX_LOG_LINE_CHARS));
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

        let result = eval_with_deadline(&mut js, b"decode(__bb_ctx)", deadline);

        let mut logs = std::mem::take(&mut *logs.borrow_mut());
        let emitted = std::mem::take(&mut *emitted.borrow_mut());
        match result {
            Ok(ret) if ret.is_promise() => {
                return Err(ScriptError::Runtime {
                    message:
                        "async decode(ctx) is not supported; define a synchronous function decode(ctx)"
                            .into(),
                    logs,
                })
            }
            // Reaching an output limit stops the script but keeps what it produced.
            Err(e) if emitted.truncation.is_none() => {
                return Err(ScriptError::Runtime {
                    message: describe_js_error(&e),
                    logs,
                })
            }
            _ => {}
        }

        let truncation = emitted.truncation.map(|message| {
            logs.push(message.clone());
            ScriptDiagnostic {
                kind: "truncated".into(),
                message,
                line: None,
                column: None,
            }
        });
        Ok(ScriptRunOutput {
            frames: emitted.frames,
            logs,
            truncation,
        })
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

    /// The real limits with time to spare, for tests whose script does real work. Unoptimised builds
    /// on a busy CI machine can need more than the real 5 s for it.
    const UNHURRIED_RUN_LIMITS: ExecutionLimits = ExecutionLimits {
        wall_clock: Duration::from_secs(60),
        ..RUN_LIMITS
    };

    #[test]
    fn emit_caps_frames_and_label_length() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();

        // More frames than the old 25,000 cap are all kept.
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
        let out = spam
            .run_with_limits(
                &store,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
                UNHURRIED_RUN_LIMITS,
            )
            .unwrap();
        assert_eq!(out.frames.len(), 25_005);
        assert!(out.truncation.is_none());

        // Reaching the cap stops the script but keeps what it emitted, and says so.
        let limits = ExecutionLimits {
            max_frames: 100,
            ..UNHURRIED_RUN_LIMITS
        };
        let out = spam
            .run_with_limits(&store, &BTreeMap::new(), &BTreeMap::new(), &[], limits)
            .unwrap();
        assert_eq!(out.frames.len(), 100);
        assert_eq!(out.frames[99].start_sample, 99);
        let truncation = out.truncation.expect("truncation must be reported");
        assert_eq!(truncation.kind, "truncated");
        assert!(truncation.message.contains("100 frames"), "{truncation:?}");
        assert_eq!(out.logs, vec![truncation.message]);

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
            .run_with_limits(
                &store,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
                UNHURRIED_RUN_LIMITS,
            )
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
            .run_with_limits(
                &store,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
                UNHURRIED_RUN_LIMITS,
            )
            .unwrap();
        assert_eq!(out.frames[0].fields["sum"], json!(200000));
    }

    /// Limits small enough for unoptimised test builds.
    const TEST_LIMITS: ExecutionLimits = ExecutionLimits {
        wall_clock: Duration::from_secs(30),
        instructions: 2_000_000,
        loop_iterations: u64::MAX,
        max_frames: 1_000,
        max_edges: 100,
    };

    fn run_body(body: &str, limits: ExecutionLimits) -> Result<ScriptRunOutput> {
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        store.fill_range(0, 0, 1_000, false).unwrap();
        for s in (0..1_000).step_by(2) {
            store.set_sample(0, s, true).unwrap();
        }
        let src = format!("const meta = {{ id: 't' }};\nfunction decode(ctx) {{\n{body}\n}}");
        let ch = [("sig".to_string(), 0usize)].into_iter().collect();
        ScriptDecoder::compile(src)
            .unwrap()
            .run_with_limits(&store, &ch, &BTreeMap::new(), &[], limits)
    }

    const FIB: &str = "function f(n) { return n < 2 ? n : f(n - 1) + f(n - 2); }";

    fn assert_stopped(name: &str, result: Result<ScriptRunOutput>, started: Instant, why: &str) {
        let err = result.expect_err(name).to_string();
        assert!(err.contains(why), "{name}: expected '{why}', got '{err}'");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{name} took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pure_js_without_host_calls_hits_the_wall_clock_deadline() {
        let limits = ExecutionLimits {
            wall_clock: Duration::from_millis(300),
            instructions: usize::MAX,
            ..TEST_LIMITS
        };
        for (name, body) in [
            ("nested loops", "for (;;) for (let j = 0; j < 1000; j++) {}".to_string()),
            (
                "loops split over calls",
                "function g() { for (let j = 0; j < 1e5; j++) {} } for (;;) g();".to_string(),
            ),
            ("exponential recursion", format!("{FIB} f(60);")),
            (
                "try/catch around host calls",
                "for (;;) { try { for (;;) ctx.sampleAt('sig', 0); } catch (e) {} }".to_string(),
            ),
        ] {
            let t = Instant::now();
            assert_stopped(name, run_body(&body, limits), t, "wall-clock timeout");
        }
    }

    #[test]
    fn code_inside_builtin_callbacks_hits_the_instruction_budget() {
        for (name, body) in [
            ("forEach", format!("{FIB} [1].forEach(() => f(60));")),
            ("sort", format!("{FIB} [2, 1].sort(() => f(60));")),
            ("getter", format!("{FIB} const o = {{ get x() {{ return f(60); }} }}; o.x;")),
            ("eval", format!("eval('{FIB} f(60)')")),
            (
                "generator",
                format!("{FIB} function* g() {{ yield f(60); }} for (const x of g()) {{}}"),
            ),
        ] {
            // The deadline alone never fires here, so leave only the instruction budget.
            let limits = ExecutionLimits {
                wall_clock: Duration::from_secs(3_600),
                ..TEST_LIMITS
            };
            let t = Instant::now();
            assert_stopped(name, run_body(&body, limits), t, "instruction budget");
        }
    }

    #[test]
    fn expensive_top_level_code_is_bounded_during_compile() {
        for (body, limits, why) in [
            (
                format!("{FIB} f(60);"),
                ExecutionLimits {
                    wall_clock: Duration::from_millis(300),
                    instructions: usize::MAX,
                    ..TEST_LIMITS
                },
                "wall-clock timeout",
            ),
            (format!("{FIB} [1].forEach(() => f(60));"), TEST_LIMITS, "instruction budget"),
        ] {
            let src = format!("const meta = {{ id: 't' }}; {body} function decode(ctx) {{}}");
            let err = ScriptDecoder::compile_with_limits(src, limits).unwrap_err();
            assert!(err.to_string().contains(why), "expected '{why}', got '{err}'");
        }
    }

    #[test]
    fn limit_reached_inside_promise_is_an_error_not_a_panic() {
        let limits = ExecutionLimits { loop_iterations: 1_000, ..TEST_LIMITS };
        let err = run_body("new Promise(() => { while (true) {} });", limits).unwrap_err();
        assert!(err.to_string().contains("Promise or async callback"), "{err}");

        // Frames emitted before the cap survive even when it is reached inside a Promise.
        let limits = ExecutionLimits { max_frames: 3, ..TEST_LIMITS };
        let out = run_body(
            "new Promise(() => { for (let i = 0; ; i++) ctx.emit({ start: i }); });",
            limits,
        )
        .unwrap();
        assert_eq!(out.frames.len(), 3);
        assert!(out.truncation.is_some());
    }

    #[test]
    fn edges_beyond_the_cap_ask_for_a_range_and_smaller_queries_still_work() {
        // The test signal has 999 edges; TEST_LIMITS allows 100 per call.
        for call in ["ctx.edges('sig')", "ctx.edges('sig', 0, 1000, 500)"] {
            let err = run_body(&format!("{call};"), TEST_LIMITS).unwrap_err().to_string();
            assert!(err.contains("more than 100 edges"), "{call}: {err}");
            assert!(err.contains("ctx.edges(ch, start, end)"), "{call}: {err}");
        }
        let out = run_body(
            "ctx.log(ctx.edges('sig', 0, 1000, 100).length, ctx.edges('sig', 0, 51).length);
             ctx.log(JSON.stringify(ctx.edges('sig', 0, 3)));",
            TEST_LIMITS,
        )
        .unwrap();
        assert_eq!(
            out.logs,
            vec!["100 50", r#"[{"sample":1,"level":0},{"sample":2,"level":1}]"#]
        );
    }

    #[test]
    fn emit_bounds_shared_object_graphs_and_string_volume() {
        // 8 levels of 64 references to one array expand to 64^8 values when copied as a tree.
        let err = run_body(
            "let a = [1];
             for (let i = 0; i < 8; i++) a = new Array(64).fill(a);
             ctx.emit({ start: 0, end: 1, fields: { a } });",
            TEST_LIMITS,
        )
        .unwrap_err();
        assert!(err.to_string().contains("total value count"), "{err}");

        let err = run_body(
            "ctx.emit({ start: 0, end: 1, fields: { s: 'x'.repeat(2 * 1024 * 1024) } });",
            TEST_LIMITS,
        )
        .unwrap_err();
        assert!(err.to_string().contains("total string size"), "{err}");
    }

    #[test]
    fn log_argument_that_logs_while_being_stringified_does_not_panic() {
        let out = run_body(
            "ctx.log({ toString() { ctx.log('inner'); return 'outer'; } });",
            TEST_LIMITS,
        )
        .unwrap();
        assert_eq!(out.logs, vec!["inner", "outer"]);
    }

    #[test]
    fn host_callbacks_read_the_callers_capture_and_lose_access_when_the_loan_ends() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        let loan = CaptureLoan::new(&store);
        let handle = Rc::clone(&loan.handle);
        assert!(handle.with(|cap| Ok(std::ptr::eq(cap, &store))).unwrap());
        drop(loan);
        assert!(handle.with(|_| Ok(())).is_err());
    }

    #[test]
    fn option_choices_are_accepted_and_omitted_when_empty() {
        let dec = ScriptDecoder::compile(
            r#"
            const meta = {
                id: "choices",
                options: [
                    { id: "parity", default: "none", choices: ["none", "even", "odd"] },
                    { id: "baud", default: 9600 }
                ]
            };
            function decode(ctx) {}
            "#,
        )
        .unwrap();
        assert_eq!(
            dec.meta.options[0].choices,
            vec![json!("none"), json!("even"), json!("odd")]
        );
        assert!(dec.meta.options[1].choices.is_empty());
        let meta = serde_json::to_value(&dec.meta).unwrap();
        assert!(meta["options"][1].get("choices").is_none());
    }
}
