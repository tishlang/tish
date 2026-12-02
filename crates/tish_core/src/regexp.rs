//! ECMAScript `RegExp` for every Tish backend (VM, interpreter, native output) — #795.
//!
//! Matching uses [`regress`], an engine that implements ECMAScript regexp *syntax and semantics*
//! (ASCII `\d`/`\w`/`\b`, `.` excluding all four line terminators, named groups, lookbehind,
//! back-references, `\cX`, `\0`, `[^]`, identity escapes, the `u`/`v` flags). The previous engine,
//! `fancy-regex`, speaks a Rust dialect, so ECMAScript patterns silently meant something else.
//!
//! The algorithms of the spec that sit *on top of* the engine — RegExpBuiltinExec (`lastIndex`,
//! `g`, `y`), GetSubstitution (`$$ $& $\` $' $n $nn $<name>`), and the @@match / @@matchAll /
//! @@replace / @@search / @@split loops (with AdvanceStringIndex for empty matches) — live here
//! once, so the runtime (VM + native) and the interpreter cannot drift apart again. Callers only
//! convert [`RegExpMatch`] into their own `Value` type.
//!
//! **Indices.** Tish strings index by Unicode code point (`"é".length === 1`), so every index this
//! module exposes — `lastIndex`, `index`, split positions — is a code-point index. The engine works
//! in UTF-8 byte offsets; [`CharIndex`] converts in O(1) (char → byte) / O(log n) (byte → char).

use crate::compat::Arc;
use core::fmt;

/// JavaScript RegExp flags (`dgimsuvy`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegExpFlags {
    pub has_indices: bool,
    pub global: bool,
    pub ignore_case: bool,
    pub multiline: bool,
    pub dot_all: bool,
    pub unicode: bool,
    pub unicode_sets: bool,
    pub sticky: bool,
}

impl RegExpFlags {
    /// Parse a flags string. Unknown or repeated flags, and `u` together with `v`, are a
    /// `SyntaxError` in JavaScript; the message matches V8's wording.
    pub fn from_string(flags: &str) -> Result<Self, String> {
        let mut r = Self::default();
        for c in flags.chars() {
            let slot = match c {
                'd' => &mut r.has_indices,
                'g' => &mut r.global,
                'i' => &mut r.ignore_case,
                'm' => &mut r.multiline,
                's' => &mut r.dot_all,
                'u' => &mut r.unicode,
                'v' => &mut r.unicode_sets,
                'y' => &mut r.sticky,
                _ => return Err(format!("Invalid flags supplied to RegExp constructor '{}'", flags)),
            };
            if *slot {
                return Err(format!("Invalid flags supplied to RegExp constructor '{}'", flags));
            }
            *slot = true;
        }
        if r.unicode && r.unicode_sets {
            return Err(format!("Invalid flags supplied to RegExp constructor '{}'", flags));
        }
        Ok(r)
    }
}

/// Canonical flag order, as `RegExp.prototype.flags` returns it: `dgimsuvy`.
impl fmt::Display for RegExpFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (on, c) in [
            (self.has_indices, "d"),
            (self.global, "g"),
            (self.ignore_case, "i"),
            (self.multiline, "m"),
            (self.dot_all, "s"),
            (self.unicode, "u"),
            (self.unicode_sets, "v"),
            (self.sticky, "y"),
        ] {
            if on {
                f.write_str(c)?;
            }
        }
        Ok(())
    }
}

/// A compiled Tish `RegExp` object: its source, flags, engine program and mutable `lastIndex`.
#[derive(Debug, Clone)]
pub struct TishRegExp {
    pub source: String,
    pub flags: RegExpFlags,
    pub regex: Arc<regress::Regex>,
    /// Code-point index where the next `g`/`y` exec starts (`RegExp.prototype.lastIndex`).
    pub last_index: usize,
}

/// One successful match. Positions are code-point indices into the subject string.
#[derive(Debug, Clone, PartialEq)]
pub struct RegExpMatch {
    /// Code-point index of the match start (`match.index`).
    pub index: usize,
    /// Code-point index just past the match.
    pub end: usize,
    /// `captures[0]` is the whole match; `captures[n]` is group `n` (`None` = did not participate).
    pub captures: Vec<Option<String>>,
    /// Named groups in pattern order (`match.groups`); empty when the pattern has none.
    pub named: Vec<(String, Option<String>)>,
    /// UTF-8 byte range of the whole match, for slicing the subject.
    pub byte_range: core::ops::Range<usize>,
}

impl RegExpMatch {
    /// The matched text (`match[0]`).
    pub fn matched(&self) -> &str {
        self.captures[0].as_deref().unwrap_or("")
    }
    /// Whether the pattern declares any named group (`match.groups` is an object, not null).
    pub fn has_named_groups(&self) -> bool {
        !self.named.is_empty()
    }
}

/// Code-point ⇄ UTF-8 byte index conversion for one subject string. ASCII subjects (the common
/// case) convert by identity; others precompute the byte offset of every code point once, so the
/// match loops below stay linear instead of re-counting characters per match.
pub struct CharIndex<'s> {
    s: &'s str,
    /// `offsets[i]` = byte offset of code point `i`; `offsets[len]` = `s.len()`. `None` for ASCII.
    offsets: Option<Vec<usize>>,
}

impl<'s> CharIndex<'s> {
    pub fn new(s: &'s str) -> Self {
        let offsets = if s.is_ascii() {
            None
        } else {
            let mut v: Vec<usize> = s.char_indices().map(|(b, _)| b).collect();
            v.push(s.len());
            Some(v)
        };
        Self { s, offsets }
    }
    /// Number of code points.
    pub fn len(&self) -> usize {
        match &self.offsets {
            None => self.s.len(),
            Some(v) => v.len() - 1,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.s.is_empty()
    }
    /// Byte offset of code point `i` (clamped to the end of the string).
    pub fn byte(&self, i: usize) -> usize {
        match &self.offsets {
            None => i.min(self.s.len()),
            Some(v) => v[i.min(v.len() - 1)],
        }
    }
    /// Code-point index of byte offset `b` (which must be a char boundary).
    pub fn char(&self, b: usize) -> usize {
        match &self.offsets {
            None => b,
            Some(v) => match v.binary_search(&b) {
                Ok(i) => i,
                Err(i) => i,
            },
        }
    }
    /// Substring by code-point range.
    pub fn slice(&self, from: usize, to: usize) -> &'s str {
        &self.s[self.byte(from)..self.byte(to.max(from))]
    }
}

impl TishRegExp {
    /// `new RegExp(pattern, flags)`. `Err` is the message of the `SyntaxError` to throw.
    pub fn new(pattern: &str, flags_str: &str) -> Result<Self, String> {
        let flags = RegExpFlags::from_string(flags_str)?;
        let engine_flags = regress::Flags {
            icase: flags.ignore_case,
            multiline: flags.multiline,
            dot_all: flags.dot_all,
            unicode: flags.unicode,
            unicode_sets: flags.unicode_sets,
            ..Default::default()
        };
        let regex = regress::Regex::with_flags(pattern, engine_flags).map_err(|e| {
            format!("Invalid regular expression: /{}/{}: {}", pattern, flags_str, e)
        })?;
        Ok(Self {
            source: pattern.to_string(),
            flags,
            regex: Arc::new(regex),
            last_index: 0,
        })
    }

    pub fn flags_string(&self) -> String {
        self.flags.to_string()
    }

    /// `RegExp.prototype.source` escaped the way `toString` / the `source` getter show it: `/`
    /// and line terminators escaped, `(?:)` for the empty pattern.
    pub fn display_source(&self) -> String {
        if self.source.is_empty() {
            return "(?:)".to_string();
        }
        let mut out = String::with_capacity(self.source.len());
        let mut in_class = false;
        let mut chars = self.source.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    out.push('\\');
                    if let Some(n) = chars.next() {
                        out.push(n);
                    }
                }
                '[' => {
                    in_class = true;
                    out.push(c);
                }
                ']' => {
                    in_class = false;
                    out.push(c);
                }
                '/' if !in_class => out.push_str("\\/"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\u{2028}' => out.push_str("\\u2028"),
                '\u{2029}' => out.push_str("\\u2029"),
                _ => out.push(c),
            }
        }
        out
    }

    /// `RegExp.prototype.toString()`: `/source/flags`.
    pub fn to_js_string(&self) -> String {
        format!("/{}/{}", self.display_source(), self.flags_string())
    }

    /// Match starting the search at code point `from` (sticky: the match must START there).
    /// Does not read or write `lastIndex`.
    pub fn match_at(&self, input: &str, idx: &CharIndex<'_>, from: usize, sticky: bool) -> Option<RegExpMatch> {
        if from > idx.len() {
            return None;
        }
        let b = idx.byte(from);
        let m = self.regex.find_from(input, b).next()?;
        if sticky && m.start() != b {
            return None;
        }
        Some(self.to_match(input, idx, &m))
    }

    fn to_match(&self, input: &str, idx: &CharIndex<'_>, m: &regress::Match) -> RegExpMatch {
        let captures = core::iter::once(Some(m.range()))
            .chain(m.captures.iter().cloned())
            .map(|r| r.map(|r| input[r].to_string()))
            .collect();
        let named = m
            .named_groups()
            .map(|(name, r)| (name.to_string(), r.map(|r| input[r].to_string())))
            .collect();
        RegExpMatch {
            index: idx.char(m.start()),
            end: idx.char(m.end()),
            captures,
            named,
            byte_range: m.range(),
        }
    }

    /// RegExpBuiltinExec (ECMA-262 22.2.7.2): honors and updates `lastIndex` for `g`/`y`; a
    /// non-global, non-sticky regexp always searches from 0 and leaves `lastIndex` alone.
    pub fn exec_with(&mut self, input: &str, idx: &CharIndex<'_>) -> Option<RegExpMatch> {
        let stateful = self.flags.global || self.flags.sticky;
        let from = if stateful { self.last_index } else { 0 };
        if from > idx.len() {
            if stateful {
                self.last_index = 0;
            }
            return None;
        }
        match self.match_at(input, idx, from, self.flags.sticky) {
            Some(m) => {
                if stateful {
                    self.last_index = m.end;
                }
                Some(m)
            }
            None => {
                if stateful {
                    self.last_index = 0;
                }
                None
            }
        }
    }

    /// [`Self::exec_with`] for a one-off call.
    pub fn exec(&mut self, input: &str) -> Option<RegExpMatch> {
        let idx = CharIndex::new(input);
        self.exec_with(input, &idx)
    }

    /// `RegExp.prototype.test`.
    pub fn test(&mut self, input: &str) -> bool {
        self.exec(input).is_some()
    }

    /// Every match a global `@@match` / `@@matchAll` / `@@replace` loop visits: resets
    /// `lastIndex` to 0, execs until failure, and advances past empty matches
    /// (AdvanceStringIndex) so the loop always terminates. Leaves `lastIndex` at 0.
    pub fn all_matches(&mut self, input: &str, idx: &CharIndex<'_>) -> Vec<RegExpMatch> {
        self.last_index = 0;
        self.matches_from_last_index(input, idx)
    }

    /// `@@matchAll`'s iterator (ECMA-262 22.2.6.9): execs from the current `lastIndex` (the
    /// spec's species clone copies it) until failure, advancing past empty matches.
    pub fn matches_from_last_index(&mut self, input: &str, idx: &CharIndex<'_>) -> Vec<RegExpMatch> {
        let mut out = Vec::new();
        while let Some(m) = self.exec_with(input, idx) {
            if m.index == m.end {
                self.last_index = m.end + 1;
            }
            out.push(m);
        }
        self.last_index = 0;
        out
    }

    /// `String.prototype.match(re)`: `Ok(None)` = null; for a global regexp, every `match[0]`.
    /// Non-global returns the single exec match (the caller builds the match object).
    pub fn string_match(&mut self, input: &str) -> StringMatch {
        let idx = CharIndex::new(input);
        if self.flags.global {
            let all = self.all_matches(input, &idx);
            if all.is_empty() {
                StringMatch::None
            } else {
                StringMatch::All(all.into_iter().map(|m| m.matched().to_string()).collect())
            }
        } else {
            match self.exec_with(input, &idx) {
                Some(m) => StringMatch::One(m),
                None => StringMatch::None,
            }
        }
    }

    /// `String.prototype.search(re)`: code-point index of the first match or `-1`. Per spec
    /// `lastIndex` is saved, set to 0 for the search, and restored.
    pub fn search(&mut self, input: &str) -> i64 {
        let saved = self.last_index;
        self.last_index = 0;
        let idx = CharIndex::new(input);
        let r = match self.match_at(input, &idx, 0, self.flags.sticky) {
            Some(m) => m.index as i64,
            None => -1,
        };
        self.last_index = saved;
        r
    }

    /// `@@replace` (ECMA-262 22.2.6.11) with a replacer callback: `global` replaces every match
    /// (from `lastIndex = 0`), otherwise one exec honoring `lastIndex` for sticky. `replacer`
    /// returns the replacement text for each match.
    pub fn replace_with<F>(&mut self, input: &str, mut replacer: F) -> String
    where
        F: FnMut(&RegExpMatch, &str) -> String,
    {
        let idx = CharIndex::new(input);
        let matches = if self.flags.global {
            self.all_matches(input, &idx)
        } else {
            self.exec_with(input, &idx).into_iter().collect()
        };
        let mut out = String::with_capacity(input.len());
        let mut next = 0usize; // byte position
        for m in &matches {
            let rep = replacer(m, input);
            if m.byte_range.start >= next {
                out.push_str(&input[next..m.byte_range.start]);
                out.push_str(&rep);
                next = m.byte_range.end;
            }
        }
        out.push_str(&input[next.min(input.len())..]);
        out
    }

    /// `@@replace` with a replacement *string*, expanding `$` patterns via [`get_substitution`].
    pub fn replace_pattern(&mut self, input: &str, replacement: &str) -> String {
        self.replace_with(input, |m, s| get_substitution(m, s, replacement))
    }

    /// `@@split` (ECMA-262 22.2.6.14): separators are matched at each position in turn; capture
    /// groups are spliced into the result (`None` for a group that did not participate); an empty
    /// match never splits at the position where the previous piece started. `limit` caps the
    /// result length. `lastIndex` is not used or changed.
    pub fn split(&self, input: &str, limit: Option<usize>) -> Vec<Option<String>> {
        let lim = limit.unwrap_or(u32::MAX as usize);
        let mut out: Vec<Option<String>> = Vec::new();
        if lim == 0 {
            return out;
        }
        let idx = CharIndex::new(input);
        let size = idx.len();
        if size == 0 {
            if self.match_at(input, &idx, 0, true).is_none() {
                out.push(Some(input.to_string()));
            }
            return out;
        }
        let mut p = 0usize;
        let mut q = 0usize;
        while q < size {
            // The engine finds the leftmost match starting at or after q, which is exactly the
            // first position the spec's sticky probe would succeed at — so jump straight there.
            let Some(m) = self.match_at(input, &idx, q, false) else {
                break;
            };
            if m.index >= size {
                break;
            }
            q = m.index;
            let e = m.end.min(size);
            if e == p {
                q += 1;
                continue;
            }
            out.push(Some(idx.slice(p, q).to_string()));
            if out.len() == lim {
                return out;
            }
            p = e;
            for cap in m.captures.iter().skip(1) {
                out.push(cap.clone());
                if out.len() == lim {
                    return out;
                }
            }
            q = p;
        }
        out.push(Some(idx.slice(p, size).to_string()));
        out
    }
}

/// Result of `String.prototype.match`.
#[derive(Debug, Clone, PartialEq)]
pub enum StringMatch {
    None,
    /// Non-global: the single match (caller builds `{0, 1.., index, input, groups, length}`).
    One(RegExpMatch),
    /// Global: every whole-match string.
    All(Vec<String>),
}

/// GetSubstitution (ECMA-262 22.1.3.19.1) for a regexp match: expands `$$`, `$&`, `` $` ``,
/// `$'`, `$n` / `$nn` (two digits when that group exists, else one digit, else literal) and
/// `$<name>` (only when the pattern has named groups; a missing group expands to "").
pub fn get_substitution(m: &RegExpMatch, input: &str, replacement: &str) -> String {
    let group_count = m.captures.len() - 1;
    let bytes = replacement.as_bytes();
    let mut out = String::with_capacity(replacement.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' || i + 1 >= bytes.len() {
            // copy one UTF-8 char
            let ch = replacement[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let n = bytes[i + 1];
        match n {
            b'$' => {
                out.push('$');
                i += 2;
            }
            b'&' => {
                out.push_str(m.matched());
                i += 2;
            }
            b'`' => {
                out.push_str(&input[..m.byte_range.start]);
                i += 2;
            }
            b'\'' => {
                out.push_str(&input[m.byte_range.end.min(input.len())..]);
                i += 2;
            }
            b'0'..=b'9' => {
                let d1 = (n - b'0') as usize;
                let two = bytes
                    .get(i + 2)
                    .filter(|c| c.is_ascii_digit())
                    .map(|c| d1 * 10 + (c - b'0') as usize);
                if let Some(nn) = two.filter(|&nn| nn >= 1 && nn <= group_count) {
                    out.push_str(m.captures[nn].as_deref().unwrap_or(""));
                    i += 3;
                } else if d1 >= 1 && d1 <= group_count {
                    out.push_str(m.captures[d1].as_deref().unwrap_or(""));
                    i += 2;
                } else {
                    out.push('$');
                    i += 1;
                }
            }
            b'<' if m.has_named_groups() => match replacement[i + 2..].find('>') {
                Some(close) => {
                    let name = &replacement[i + 2..i + 2 + close];
                    if let Some((_, v)) = m.named.iter().find(|(n, _)| n == name) {
                        out.push_str(v.as_deref().unwrap_or(""));
                    }
                    i += 2 + close + 1;
                }
                None => {
                    out.push('$');
                    i += 1;
                }
            },
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn re(p: &str, f: &str) -> TishRegExp {
        TishRegExp::new(p, f).unwrap()
    }

    #[test]
    fn ecmascript_character_classes_are_ascii() {
        assert!(!re(r"\d", "").test("٣"));
        assert!(!re(r"^\w+$", "").test("é"));
        assert!(re(r"\s", "").test("\u{a0}"));
        assert!(!re("a.b", "").test("a\rb"));
        assert!(re("a.b", "s").test("a\nb"));
    }

    #[test]
    fn ecmascript_only_syntax_compiles() {
        for (p, s) in [(r"\cJ", "\n"), (r"\0", "\0"), ("[^]", "\n"), (r"a{", "a{"), (r"[\b]", "\u{8}")] {
            assert!(re(p, "").test(s), "{p}");
        }
        assert!(TishRegExp::new("(", "").is_err());
        assert!(TishRegExp::new("a", "gg").is_err());
    }

    #[test]
    fn named_groups_and_substitution() {
        let mut r = re(r"(?<y>\d+)-(?<m>\d+)", "");
        let m = r.exec("2024-05").unwrap();
        assert_eq!(m.named[0], ("y".to_string(), Some("2024".to_string())));
        assert_eq!(r.replace_pattern("2024-05", "$<m>/$<y> [$&] $$ $1$2"), "05/2024 [2024-05] $ 202405");
        assert_eq!(re("b", "").replace_pattern("abc", "[$`|$']"), "a[a|c]c");
        assert_eq!(re("(a)", "").replace_pattern("a", "$10"), "a0", "$10 with one group is $1 then 0");
        assert_eq!(re("b", "").replace_pattern("abc", "$<x>"), "a$<x>c", "no named groups: literal");
    }

    #[test]
    fn global_replace_and_empty_matches_terminate() {
        assert_eq!(re("-", "g").replace_pattern("a-b-c", "+"), "a+b+c");
        assert_eq!(re("x*", "g").replace_pattern("abc", "-"), "-a-b-c-");
        assert_eq!(re("", "g").replace_pattern("é😀", "|"), "|é|😀|");
    }

    #[test]
    fn split_follows_the_spec() {
        let s = |p: &str, input: &str, lim: Option<usize>| -> Vec<Option<String>> { re(p, "").split(input, lim) };
        let v = |xs: &[&str]| xs.iter().map(|x| Some(x.to_string())).collect::<Vec<_>>();
        assert_eq!(s(r"(\d)", "a1b2c", None), v(&["a", "1", "b", "2", "c"]));
        assert_eq!(s("", "abc", None), v(&["a", "b", "c"]));
        assert_eq!(s(",", "a,b,c", Some(2)), v(&["a", "b"]));
        assert_eq!(s("x*", "axbc", None), v(&["a", "b", "c"]));
        assert_eq!(s(",", "", None), v(&[""]));
        assert_eq!(s("", "", None), Vec::<Option<String>>::new());
        assert_eq!(s("(x)|(y)", "1x2", None), vec![Some("1".into()), Some("x".into()), None, Some("2".into())]);
    }

    #[test]
    fn last_index_global_and_sticky() {
        let mut g = re("o", "g");
        assert!(g.test("foo"));
        assert_eq!(g.last_index, 2);
        assert!(g.test("foo"));
        assert!(!g.test("foo"));
        assert_eq!(g.last_index, 0);
        let mut y = re("a", "y");
        y.last_index = 1;
        assert!(y.test("ba"));
        assert!(!y.test("ba"));
        let mut y2 = re("a", "y");
        assert!(!y2.test("ba"), "sticky must not search ahead");
    }

    #[test]
    fn code_point_indices() {
        let mut r = re("b", "g");
        let m = r.exec("é😀b").unwrap();
        assert_eq!((m.index, m.end, r.last_index), (2, 3, 3));
        assert_eq!(re("b", "").search("é😀b"), 2);
    }

    #[test]
    fn source_and_flags_display() {
        assert_eq!(re("a/b", "gi").to_js_string(), r"/a\/b/gi");
        assert_eq!(re("", "").to_js_string(), "/(?:)/");
        assert_eq!(re("[/]", "").display_source(), "[/]");
        assert_eq!(re("x", "yigsmd").flags_string(), "dgimsy");
    }
}
