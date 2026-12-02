//! Console styling for values (Node/Bun-style colors).
//!
//! Use for REPL, console.log, and any terminal output so numbers, strings,
//! booleans, null, and object structure are easier to scan.
//!
//! `console.log` prints string arguments without surrounding quotes (like Node); nested
//! strings inside arrays/objects stay quoted. The REPL still quotes string results for clarity.

#[cfg(not(feature = "portable"))]
use std::io::IsTerminal;
#[cfg(not(feature = "portable"))]
use std::sync::OnceLock;

use crate::Value;
#[cfg(feature = "portable")]
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

#[cfg(not(feature = "portable"))]
static CONSOLE_USES_COLORS: OnceLock<bool> = OnceLock::new();

/// Console levels, lowest first: `console.debug` = 0, `info` = 1, `log` = 2, `warn` = 3, `error` = 4.
pub const CONSOLE_DEBUG: u8 = 0;
pub const CONSOLE_INFO: u8 = 1;
pub const CONSOLE_LOG: u8 = 2;
pub const CONSOLE_WARN: u8 = 3;
pub const CONSOLE_ERROR: u8 = 4;

/// Parse a `TISH_LOG_LEVEL` value: `debug` | `info` | `log` | `warn` | `error` (any case), or the
/// numeric aliases `0`–`4`. Anything else (or unset) is `log`.
pub fn parse_console_level(s: Option<&str>) -> u8 {
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("debug") | Some("0") => CONSOLE_DEBUG,
        Some("info") | Some("1") => CONSOLE_INFO,
        Some("warn") | Some("3") => CONSOLE_WARN,
        Some("error") | Some("4") => CONSOLE_ERROR,
        _ => CONSOLE_LOG,
    }
}

#[cfg(not(feature = "portable"))]
static CONSOLE_MIN_LEVEL: OnceLock<u8> = OnceLock::new();

/// Whether a console call at `level` prints under `TISH_LOG_LEVEL` (read once per process). Every
/// backend uses this, so the same variable filters the same calls everywhere (#792). `error` always
/// prints.
#[cfg(not(feature = "portable"))]
pub fn console_level_enabled(level: u8) -> bool {
    level >= CONSOLE_ERROR
        || level
            >= *CONSOLE_MIN_LEVEL
                .get_or_init(|| parse_console_level(std::env::var("TISH_LOG_LEVEL").ok().as_deref()))
}

/// No environment under `portable`: everything from `log` up prints.
#[cfg(feature = "portable")]
pub fn console_level_enabled(level: u8) -> bool {
    level >= CONSOLE_LOG
}

/// ANSI escape codes (standard 4-bit + bright black for dim).
const RESET: &str = "\x1b[0m";
/// Number: yellow (Node-style)
const NUMBER: &str = "\x1b[33m";
/// String: green
const STRING: &str = "\x1b[32m";
/// Boolean: blue
const BOOLEAN: &str = "\x1b[34m";
/// Null: dim grey
const NULL: &str = "\x1b[90m";
/// Object keys: cyan
const KEY: &str = "\x1b[36m";
/// Punctuation (brackets, commas): dim
const PUNCT: &str = "\x1b[90m";
/// Function / special (e.g. [Function]): dim
const SPECIAL: &str = "\x1b[90m";

/// Returns whether console output should use colors (stdout is a TTY).
///
/// Cached for the process lifetime. `is_terminal()` is a syscall; benchmarks and
/// scripts with many `console.log` calls must not pay it on every line.
#[cfg(not(feature = "portable"))]
pub fn use_console_colors() -> bool {
    *CONSOLE_USES_COLORS.get_or_init(|| std::io::stdout().is_terminal())
}

/// No ANSI colors under `portable`: `console.log` goes to the mGBA debug log
/// (`agb::println!`), which is plain text.
#[cfg(feature = "portable")]
pub fn use_console_colors() -> bool {
    false
}

/// Format a single value for console with optional ANSI colors (Node/Bun-style).
pub fn format_value_styled(value: &Value, colors: bool) -> String {
    if !colors {
        return value.to_display_string();
    }
    format_value_styled_inner(value, colors, true)
}

/// `quote_strings`: when true (REPL / inspect), strings render as quoted literals. When false
/// (top-level `console.log` arguments), strings render raw like Node.
#[allow(clippy::only_used_in_recursion)] // `colors` is always true here; threaded for recursive symmetry
fn format_value_styled_inner(value: &Value, colors: bool, quote_strings: bool) -> String {
    match value {
        Value::Number(n) => {
            let s = if n.is_nan() {
                "NaN".to_string()
            } else if *n == f64::INFINITY {
                "Infinity".to_string()
            } else if *n == f64::NEG_INFINITY {
                "-Infinity".to_string()
            } else {
                n.to_string()
            };
            format!("{NUMBER}{s}{RESET}")
        }
        Value::String(s) => {
            if quote_strings {
                let escaped = escape_string_for_display(s);
                format!("{STRING}\"{escaped}\"{RESET}")
            } else {
                format!("{STRING}{}{RESET}", s.as_str())
            }
        }
        Value::Bool(b) => format!("{BOOLEAN}{b}{RESET}"),
        Value::Null => format!("{NULL}null{RESET}"),
        #[cfg(feature = "portable")]
        Value::Struct(s) => {
            format_value_styled_inner(&s.borrow().tish_to_object(), colors, quote_strings)
        }
        Value::Array(arr) => {
            let inner: Vec<String> = arr
                .borrow()
                .iter()
                .map(|v| format_value_styled_inner(v, colors, true))
                .collect();
            let sep = format!("{PUNCT}, {RESET}");
            format!("{PUNCT}[{RESET}{}{PUNCT}]{RESET}", inner.join(&sep))
        }
        Value::NumberArray(arr) => {
            let sep = format!("{PUNCT}, {RESET}");
            let inner: Vec<String> = arr
                .borrow()
                .to_values()
                .iter()
                .map(|v| format_value_styled_inner(v, colors, true))
                .collect();
            format!("{PUNCT}[{RESET}{}{PUNCT}]{RESET}", inner.join(&sep))
        }
        Value::Object(obj) => {
            let inner: Vec<String> = obj
                .borrow()
                .strings
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{KEY}{}{RESET}{PUNCT}: {RESET}{}",
                        k.as_ref(),
                        format_value_styled_inner(v, colors, true)
                    )
                })
                .collect();
            let sep = format!("{PUNCT}, {RESET}");
            format!("{PUNCT}{{{RESET} {} {PUNCT}}}{RESET}", inner.join(&sep))
        }
        Value::Symbol(s) => {
            let body = s
                .description
                .as_ref()
                .map(|d| d.as_ref())
                .unwrap_or("");
            format!("{SPECIAL}Symbol({body}){RESET}")
        }
        Value::Function(_) => format!("{SPECIAL}[Function]{RESET}"),
        Value::Promise(_) => format!("{SPECIAL}[object Promise]{RESET}"),
        Value::Opaque(o) => format!("{SPECIAL}[object {}]{RESET}", o.type_name()),
        #[cfg(feature = "regex")]
        Value::RegExp(re) => {
            let re = re.borrow();
            format!(
                "{PUNCT}/{KEY}{}{RESET}{PUNCT}/{}{RESET}",
                re.source,
                re.flags_string()
            )
        }
    }
}

fn escape_string_for_display(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out
}

/// Format multiple values for console (e.g. console.log(a, b, c)) with optional colors.
pub fn format_values_for_console(values: &[Value], colors: bool) -> String {
    let mut iter = values.iter();
    match iter.next() {
        None => String::new(),
        Some(first) => {
            let mut result = if colors {
                format_value_styled_inner(first, colors, false)
            } else {
                first.to_display_string()
            };
            for v in iter {
                result.push(' ');
                if colors {
                    result.push_str(&format_value_styled_inner(v, colors, false));
                } else {
                    result.push_str(&v.to_display_string());
                }
            }
            result
        }
    }
}
