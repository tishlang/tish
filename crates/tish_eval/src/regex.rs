//! JavaScript-compatible regular expressions for the interpreter.
//!
//! All matching semantics (exec / lastIndex, @@match, @@replace with `$` substitutions, @@split
//! with captures, @@search) live once in `tishlang_core::regexp`; this module only converts the
//! results into interpreter `Value`s, so interp, VM and the native backends agree.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

pub use tishlang_core::{RegExpFlags, TishRegExp};
use tishlang_core::regexp::{RegExpMatch, StringMatch};

use crate::value::PropMap;
use crate::value::Value;

fn opt_str(v: &Option<String>) -> Value {
    match v {
        Some(s) => Value::String(s.as_str().into()),
        None => Value::Null,
    }
}

/// The exec result object: keys "0".."n", `index`, `input`, `groups` (object or null), `length`.
pub fn match_value(m: &RegExpMatch, input: &str) -> Value {
    let mut obj: PropMap = PropMap::default();
    for (i, cap) in m.captures.iter().enumerate() {
        obj.insert(Arc::from(i.to_string().as_str()), opt_str(cap));
    }
    obj.insert(Arc::from("index"), Value::Number(m.index as f64));
    obj.insert(Arc::from("input"), Value::String(input.into()));
    obj.insert(Arc::from("groups"), groups_value(m));
    obj.insert(Arc::from("length"), Value::Number(m.captures.len() as f64));
    Value::object(obj)
}

fn groups_value(m: &RegExpMatch) -> Value {
    if !m.has_named_groups() {
        return Value::Null;
    }
    let mut g: PropMap = PropMap::default();
    for (name, v) in &m.named {
        g.insert(Arc::from(name.as_str()), opt_str(v));
    }
    Value::object(g)
}

/// `RegExp.prototype.exec(string)`: a match object or null; advances `lastIndex` for g/y.
pub fn regexp_exec(re: &mut TishRegExp, input: &str) -> Value {
    match re.exec(input) {
        Some(m) => match_value(&m, input),
        None => Value::Null,
    }
}

/// Create a RegExp Value from pattern and flags (Err is the SyntaxError message).
pub fn create_regexp(pattern: &str, flags: &str) -> Result<Value, String> {
    let re = TishRegExp::new(pattern, flags)?;
    Ok(Value::RegExp(Rc::new(RefCell::new(re))))
}

/// `new RegExp(pattern, flags)` / `RegExp(pattern, flags)`. A RegExp pattern copies its source
/// (and its flags when `flags` is omitted).
pub fn regexp_constructor(args: &[Value]) -> Result<Value, String> {
    let (pattern, inherited_flags) = match args.first() {
        Some(Value::RegExp(re)) => {
            let re = re.borrow();
            (re.source.clone(), Some(re.flags_string()))
        }
        Some(Value::Null) | None => (String::new(), None),
        Some(Value::String(s)) => (s.to_string(), None),
        Some(v) => (v.to_string(), None),
    };
    let flags = match args.get(1) {
        Some(Value::String(s)) => s.to_string(),
        Some(Value::Null) | None => inherited_flags.unwrap_or_default(),
        Some(v) => v.to_string(),
    };
    create_regexp(&pattern, &flags)
}

/// A RegExp from a `match`/`search`/`matchAll` argument (`new RegExp(String(arg), flags)`).
fn regexp_from_arg(arg: &Value, flags: &str) -> Result<Rc<RefCell<TishRegExp>>, String> {
    match arg {
        Value::RegExp(re) => Ok(re.clone()),
        Value::Null => Ok(Rc::new(RefCell::new(TishRegExp::new("", flags)?))),
        other => Ok(Rc::new(RefCell::new(TishRegExp::new(&other.to_string(), flags)?))),
    }
}

// ============== String methods with regex support ==============

/// `String.prototype.match(regexp)`: exec result for non-global; array of matched strings (or
/// null) for global.
pub fn string_match(input: &str, regexp: &Value) -> Result<Value, String> {
    let re = regexp_from_arg(regexp, "")?;
    let r = re.borrow_mut().string_match(input);
    Ok(match r {
        StringMatch::None => Value::Null,
        StringMatch::One(m) => match_value(&m, input),
        StringMatch::All(v) => Value::Array(Rc::new(RefCell::new(
            v.into_iter().map(|s| Value::String(s.into())).collect(),
        ))),
    })
}

/// `String.prototype.matchAll(regexp)`: every match as an exec-style object. `Err(None)` is the
/// non-global TypeError; `Err(Some(msg))` an invalid pattern. Iterates a clone, so the argument's
/// `lastIndex` is untouched (spec: matchAll species-constructs a copy).
pub fn string_match_all(input: &str, regexp: &Value) -> Result<Vec<Value>, Option<String>> {
    let re_cell = regexp_from_arg(regexp, "g").map_err(Some)?;
    let mut re = re_cell.borrow().clone();
    if !re.flags.global {
        return Err(None);
    }
    let idx = tishlang_core::regexp::CharIndex::new(input);
    Ok(re
        .matches_from_last_index(input, &idx)
        .iter()
        .map(|m| match_value(m, input))
        .collect())
}

/// `String.prototype.replace(searchValue, replaceValue)` with a string replacement.
pub fn string_replace(input: &str, search: &Value, replace: &Value) -> Value {
    let replacement = match replace {
        Value::String(s) => s.to_string(),
        v => v.to_string(),
    };

    match search {
        Value::RegExp(re) => {
            Value::String(re.borrow_mut().replace_pattern(input, &replacement).into())
        }
        Value::String(pattern) => {
            let p = pattern.as_ref();
            if replacement.contains('$') {
                if let Some(m) = input.find(p) {
                    let mut out = String::with_capacity(input.len());
                    out.push_str(&input[..m]);
                    out.push_str(&tishlang_builtins::string::expand_replacement(
                        &replacement,
                        p,
                        &input[..m],
                        &input[m + p.len()..],
                    ));
                    out.push_str(&input[m + p.len()..]);
                    Value::String(out.into())
                } else {
                    Value::String(input.into())
                }
            } else {
                Value::String(input.replacen(p, &replacement, 1).into())
            }
        }
        _ => Value::String(input.into()),
    }
}

/// Replace regex matches using a callback. The callback receives
/// `(match, p1, …, pn, index, input[, groups])` — `groups` only when the pattern has named groups.
pub fn string_replace_regex_with_fn<F>(
    input: &str,
    re: &mut TishRegExp,
    invoke: &mut F,
) -> Result<Value, String>
where
    F: FnMut(&[Value]) -> Result<String, String>,
{
    let mut err: Option<String> = None;
    let out = re.replace_with(input, |m, s| {
        if err.is_some() {
            return String::new();
        }
        let mut args: Vec<Value> = m.captures.iter().map(opt_str).collect();
        args.push(Value::Number(m.index as f64));
        args.push(Value::String(s.into()));
        if m.has_named_groups() {
            args.push(groups_value(m));
        }
        match invoke(&args) {
            Ok(r) => r,
            Err(e) => {
                err = Some(e);
                String::new()
            }
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(Value::String(out.into())),
    }
}

/// `String.prototype.search(regexp)`: code-point index of the first match or -1.
pub fn string_search(input: &str, regexp: &Value) -> Result<Value, String> {
    let re = regexp_from_arg(regexp, "")?;
    let i = re.borrow_mut().search(input);
    Ok(Value::Number(i as f64))
}

/// `String.prototype.split(separator, limit)`.
pub fn string_split(input: &str, separator: &Value, limit: Option<usize>) -> Value {
    let max = limit.unwrap_or(usize::MAX);

    if max == 0 {
        return Value::Array(Rc::new(RefCell::new(Vec::new())));
    }

    // JS semantics in every branch: split the string fully, then truncate the result to `limit`
    // (Rust's `splitn` keeps the unsplit remainder in the last slot — Python-style maxsplit).
    let mut result: Vec<Value> = match separator {
        // @@split: captures are spliced into the result; see `TishRegExp::split`.
        Value::RegExp(re) => re.borrow().split(input, limit).iter().map(opt_str).collect(),
        // JS `split("")` → the string's chars with no surrounding empties (`"".split("")` → `[]`). #247
        Value::String(sep) if sep.is_empty() => input
            .chars()
            .map(|c| Value::String(c.to_string().into()))
            .collect(),
        Value::String(sep) => input
            .split(sep.as_ref())
            .map(|s| Value::String(s.into()))
            .collect(),
        Value::Null => vec![Value::String(input.into())],
        _ => {
            let sep_str = separator.to_string();
            if sep_str.is_empty() {
                input
                    .chars()
                    .map(|c| Value::String(c.to_string().into()))
                    .collect()
            } else {
                input
                    .split(&sep_str)
                    .map(|s| Value::String(s.into()))
                    .collect()
            }
        }
    };
    result.truncate(max);
    Value::Array(Rc::new(RefCell::new(result)))
}
