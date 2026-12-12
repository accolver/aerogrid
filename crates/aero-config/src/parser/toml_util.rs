//! Pure TOML AST span/table helpers, line-offset index, Levenshtein suggestions, and $O(N \log N)$
//! deduplicating diagnostic sink.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use toml_edit::{Item, Value};

use crate::schema::{ConfigDiagnostic, DiagnosticSeverity, SourceSpan, TargetProfile};

/// Precomputed line-start byte offsets for O(log N) byte-offset -> 1-based Unicode `(line, column)`.
#[derive(Debug, Clone)]
pub(super) struct LineIndex<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0usize];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source,
            line_starts,
        }
    }

    pub(super) fn span_for_offset(&self, offset: usize) -> SourceSpan {
        let clamped = offset.min(self.source.len());
        let line_idx = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts.get(line_idx).copied().unwrap_or(0);
        let safe_end = floor_char_boundary(self.source, clamped).max(line_start);
        let column = self.source[line_start..safe_end].chars().count() + 1;
        SourceSpan {
            line: line_idx + 1,
            column,
        }
    }

    pub(super) fn span_for_range(&self, range: Option<Range<usize>>) -> Option<SourceSpan> {
        range.map(|r| self.span_for_offset(r.start))
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DiagDedupKey {
    is_warning: bool,
    backtrace: String,
    span: Option<(usize, usize)>,
    profile: Option<TargetProfile>,
    message: String,
    prevent_reload: bool,
}

impl DiagDedupKey {
    fn from_diag(d: &ConfigDiagnostic) -> Self {
        Self {
            is_warning: d.severity == DiagnosticSeverity::Warning,
            backtrace: d.backtrace.clone(),
            span: d.span.map(|s| (s.line, s.column)),
            profile: d.profile,
            message: d.message.clone(),
            prevent_reload: d.prevent_reload,
        }
    }
}

/// Accumulates non-fail-fast errors and warnings with $O(N \log N)$ deduplication across profiles.
#[derive(Debug, Default)]
pub(super) struct DiagnosticSink {
    pub(super) errors: Vec<ConfigDiagnostic>,
    pub(super) warnings: Vec<ConfigDiagnostic>,
    seen: BTreeSet<DiagDedupKey>,
}

impl DiagnosticSink {
    pub(super) fn error(
        &mut self,
        backtrace: impl Into<String>,
        span: Option<SourceSpan>,
        profile: Option<TargetProfile>,
        message: impl Into<String>,
    ) {
        self.push_diag(ConfigDiagnostic {
            severity: DiagnosticSeverity::Error,
            backtrace: backtrace.into(),
            span,
            profile,
            message: message.into(),
            prevent_reload: false,
        });
    }

    pub(super) fn fatal_error(
        &mut self,
        backtrace: impl Into<String>,
        span: Option<SourceSpan>,
        message: impl Into<String>,
    ) {
        self.push_diag(ConfigDiagnostic {
            severity: DiagnosticSeverity::Error,
            backtrace: backtrace.into(),
            span,
            profile: None,
            message: message.into(),
            prevent_reload: true,
        });
    }

    pub(super) fn warn(
        &mut self,
        backtrace: impl Into<String>,
        span: Option<SourceSpan>,
        profile: Option<TargetProfile>,
        message: impl Into<String>,
    ) {
        self.push_diag(ConfigDiagnostic {
            severity: DiagnosticSeverity::Warning,
            backtrace: backtrace.into(),
            span,
            profile,
            message: message.into(),
            prevent_reload: false,
        });
    }

    fn push_diag(&mut self, diag: ConfigDiagnostic) {
        let key = DiagDedupKey::from_diag(&diag);
        if self.seen.insert(key) {
            match diag.severity {
                DiagnosticSeverity::Error => self.errors.push(diag),
                DiagnosticSeverity::Warning => self.warnings.push(diag),
            }
        }
    }

    pub(super) fn append_all(&mut self, other: Self) {
        for err in other.errors {
            self.push_diag(err);
        }
        for warn in other.warnings {
            self.push_diag(warn);
        }
    }

    /// Collapses diagnostics occurring identically across all 5 target profiles into a single
    /// profile-agnostic (`profile: None`) diagnostic in $O(N \log N)$ time.
    pub(super) fn collapse_universal_profile_diagnostics(&mut self) {
        collapse_vec(&mut self.errors);
        collapse_vec(&mut self.warnings);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ProfileAgnosticKey {
    backtrace: String,
    span: Option<(usize, usize)>,
    message: String,
    prevent_reload: bool,
}

impl ProfileAgnosticKey {
    fn from_diag(d: &ConfigDiagnostic) -> Self {
        Self {
            backtrace: d.backtrace.clone(),
            span: d.span.map(|s| (s.line, s.column)),
            message: d.message.clone(),
            prevent_reload: d.prevent_reload,
        }
    }
}

fn collapse_vec(diags: &mut Vec<ConfigDiagnostic>) {
    let mut profile_sets: BTreeMap<ProfileAgnosticKey, BTreeSet<TargetProfile>> = BTreeMap::new();
    for diag in diags.iter() {
        if let Some(p) = diag.profile {
            profile_sets
                .entry(ProfileAgnosticKey::from_diag(diag))
                .or_default()
                .insert(p);
        }
    }

    let mut out: Vec<ConfigDiagnostic> = Vec::with_capacity(diags.len());
    let mut emitted: BTreeSet<DiagDedupKey> = BTreeSet::new();
    for diag in diags.drain(..) {
        let mut final_diag = diag;
        if final_diag.profile.is_some() {
            let group_key = ProfileAgnosticKey::from_diag(&final_diag);
            if profile_sets
                .get(&group_key)
                .is_some_and(|set| set.len() == TargetProfile::ALL.len())
            {
                final_diag.profile = None;
            }
        }
        if emitted.insert(DiagDedupKey::from_diag(&final_diag)) {
            out.push(final_diag);
        }
    }
    *diags = out;
}

/// Uniform read-only handle over a TOML standard table or inline table.
#[derive(Clone, Copy)]
pub(super) enum TomlTableRef<'a> {
    Table(&'a toml_edit::Table),
    Inline(&'a toml_edit::InlineTable),
}

impl<'a> TomlTableRef<'a> {
    pub(super) fn is_empty(self) -> bool {
        match self {
            Self::Table(t) => t.is_empty(),
            Self::Inline(t) => t.is_empty(),
        }
    }

    pub(super) fn span(self) -> Option<Range<usize>> {
        match self {
            Self::Table(t) => t.span(),
            Self::Inline(t) => t.span(),
        }
    }

    pub(super) fn entries(self) -> Vec<(&'a str, Option<Range<usize>>, TomlNode<'a>)> {
        match self {
            Self::Table(t) => t
                .iter()
                .map(|(k, item)| {
                    let key_span = t.key(k).and_then(toml_edit::Key::span);
                    (k, key_span, TomlNode::Item(item))
                })
                .collect(),
            Self::Inline(t) => t
                .iter()
                .map(|(k, val)| {
                    let key_span = t.key(k).and_then(toml_edit::Key::span);
                    (k, key_span, TomlNode::Value(val))
                })
                .collect(),
        }
    }

    pub(super) fn get(self, key: &str) -> Option<(Option<Range<usize>>, TomlNode<'a>)> {
        match self {
            Self::Table(t) => {
                let (k, item) = t.get_key_value(key)?;
                Some((k.span(), TomlNode::Item(item)))
            }
            Self::Inline(t) => {
                let (k, val) = t.get_key_value(key)?;
                Some((k.span(), TomlNode::Item(val)))
            }
        }
    }
}

/// Uniform read-only handle over any TOML AST node (preserving source byte spans).
#[derive(Clone, Copy)]
pub(super) enum TomlNode<'a> {
    Item(&'a Item),
    Value(&'a Value),
    Table(&'a toml_edit::Table),
}

impl<'a> TomlNode<'a> {
    pub(super) fn span(self) -> Option<Range<usize>> {
        match self {
            Self::Item(i) => i.span(),
            Self::Value(v) => v.span(),
            Self::Table(t) => t.span(),
        }
    }

    pub(super) fn toml_type(self) -> &'static str {
        match self {
            Self::Table(_) => "table",
            Self::Item(item) => match item {
                Item::None => "none",
                Item::Value(v) => value_type_name(v),
                Item::Table(_) => "table",
                Item::ArrayOfTables(_) => "array",
            },
            Self::Value(v) => value_type_name(v),
        }
    }

    pub(super) fn as_table(self) -> Option<TomlTableRef<'a>> {
        match self {
            Self::Table(t) | Self::Item(Item::Table(t)) => Some(TomlTableRef::Table(t)),
            Self::Item(Item::Value(Value::InlineTable(t))) | Self::Value(Value::InlineTable(t)) => {
                Some(TomlTableRef::Inline(t))
            }
            _ => None,
        }
    }

    pub(super) fn as_array(self) -> Option<Vec<TomlNode<'a>>> {
        match self {
            Self::Item(Item::ArrayOfTables(aot)) => Some(aot.iter().map(TomlNode::Table).collect()),
            Self::Item(Item::Value(Value::Array(arr))) | Self::Value(Value::Array(arr)) => {
                Some(arr.iter().map(TomlNode::Value).collect())
            }
            _ => None,
        }
    }

    pub(super) fn as_str(self) -> Option<&'a str> {
        match self {
            Self::Item(Item::Value(Value::String(s))) | Self::Value(Value::String(s)) => {
                Some(s.value().as_str())
            }
            _ => None,
        }
    }

    pub(super) fn as_i64(self) -> Option<i64> {
        match self {
            Self::Item(Item::Value(Value::Integer(i))) | Self::Value(Value::Integer(i)) => {
                Some(*i.value())
            }
            _ => None,
        }
    }

    pub(super) fn as_bool(self) -> Option<bool> {
        match self {
            Self::Item(Item::Value(Value::Boolean(b))) | Self::Value(Value::Boolean(b)) => {
                Some(*b.value())
            }
            _ => None,
        }
    }
}

const fn value_type_name(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "string",
        Value::Integer(_) => "integer",
        Value::Float(_) => "float",
        Value::Boolean(_) => "bool",
        Value::Datetime(_) => "datetime",
        Value::Array(_) => "array",
        Value::InlineTable(_) => "table",
    }
}

/// Joins a TOML config backtrace path (`a.b`).
pub(super) fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

/// Formats an index segment onto a TOML config backtrace path (`a[0]`).
pub(super) fn join_index(prefix: &str, idx: usize) -> String {
    format!("{prefix}[{idx}]")
}

/// Formats an upstream-style expected-vs-actual type error message.
pub(super) fn expected_type_msg(expected: &str, actual: &str) -> String {
    format!("Expected type is '{expected}'. But actual type is '{actual}'")
}

/// Computes Levenshtein edit distance between two pre-sliced char sequences.
fn levenshtein_chars(a_chars: &[char], b_chars: &[char]) -> usize {
    if a_chars.is_empty() {
        return b_chars.len();
    }
    if b_chars.is_empty() {
        return a_chars.len();
    }
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

/// Returns the closest known key within Levenshtein distance `<= 2`, with O(1) length-bound guards.
pub(super) fn suggest_key<'a>(unknown: &str, valid_keys: &[&'a str]) -> Option<&'a str> {
    let max_cand_bytes = valid_keys.iter().map(|k| k.len()).max().unwrap_or(0);
    // Every ASCII valid key char is 1 byte; > max_cand_bytes + 8 bytes can never be within 2 edits.
    if unknown.len() > max_cand_bytes.saturating_add(8) {
        return None;
    }
    let unknown_chars: Vec<char> = unknown.chars().collect();
    let mut best: Option<(&'a str, usize)> = None;
    for &candidate in valid_keys {
        let cand_chars: Vec<char> = candidate.chars().collect();
        if unknown_chars.len().abs_diff(cand_chars.len()) > 2 {
            continue;
        }
        let dist = levenshtein_chars(&unknown_chars, &cand_chars);
        if dist <= 2 && best.is_none_or(|(_, best_d)| dist < best_d) {
            best = Some((candidate, dist));
        }
    }
    best.map(|(k, _)| k)
}

/// Formats an unknown-key error message with an optional Levenshtein `<= 2` suggestion.
pub(super) fn unknown_key_msg(key: &str, is_root: bool, valid_keys: &[&str]) -> String {
    let base = if is_root {
        "Unknown top-level key"
    } else {
        "Unknown key"
    };
    if let Some(suggestion) = suggest_key(key, valid_keys) {
        format!("{base}. Did you mean '{suggestion}'?")
    } else {
        base.to_owned()
    }
}
