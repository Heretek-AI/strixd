//! Secret redaction primitives (S-11, issue #37).
//!
//! Adapted core subset of Hal0's `redaction.py` (Hal0ai/hal0@next/2.0,
//! `src/hal0/redaction.py:49-200,307-402,884-975,1506-1572` and
//! `src/hal0/api/_redact.py`) — the core patterns plus their semantics,
//! NOT the full 1,594-line Hal0 module (no literal harvest, no
//! swallowed-secret machinery, no audit-argument masking; S-12 shares
//! the helpers exported here). Packed `;`/`,` tails fail closed as
//! in Hal0 (#2529 core): a separator ends a value only where another
//! secret head starts after it. Hand-rolled scanning: the workspace
//! has no `regex` dependency and gains none for this.
//!
//! Two complementary strategies, mirroring Hal0:
//!
//! - Key-NAME redaction ([`redact_config`] / [`redact_value`]): walk a
//!   `serde_json::Value` tree; a value under a sensitive key NAME is
//!   replaced by the projection `{"value": MASK, "set": <bool>}` where
//!   `set` is true iff the real value was present (non-`null`,
//!   non-empty-string), so a caller can render "configured" without
//!   seeing the secret. The whole subtree under a sensitive key is
//!   replaced (Hal0 does not recurse into it). Carve-out: a
//!   token-count key (`max_tokens`, `prompt_tokens`, …) holding a
//!   NUMBER (or `null`) passes untouched; the same name holding a
//!   string/list/object is still redacted (`api_tokens` can hold a
//!   list of credentials). Deviation from Hal0, for idempotency: a
//!   value that is already exactly the projection shape is left
//!   as-is, so `redact(redact(x)) == redact(x)` also for the
//!   previously-empty-string case (Hal0 flips `set:false` to
//!   `set:true` on a second pass there).
//! - Text scanning ([`redact_log_line`], [`redact_text_tree`]): for
//!   free text (engine stdout in `Slot` logs, error strings) match on
//!   the SHAPE of the secret and destroy only the secret body,
//!   preserving the recognizable prefix (`Bearer …`, `NAME=`,
//!   `scheme://user:…@host`) so an operator still sees a secret WAS
//!   present. [`redact_text_tree`] applies the same scan to every
//!   string VALUE in a tree (keys untouched), catching a secret
//!   hiding under an innocent key name.
//!
//! Boundary (deliberate): redaction targets logs, echoes, and
//! diagnostics — TEXT WE GENERATE. Inference pass-through bodies and
//! streams (success AND upstream-error bodies forwarded verbatim by
//! the gateway proxy) are NOT redacted: byte fidelity of the
//! client-requested response is a feature. Only synthesized error
//! MESSAGES built from upstream/backend text are scanned.
//!
//! [`redact_log_line`] complexity: one left-to-right scan. Name and
//! flag rules are attempted ONLY at the start of a `[A-Za-z0-9_-]`
//! run (`-` is a run character, never a boundary — Hal0 #2501), so a
//! run is judged once, not once per hyphen segment. Keyword and
//! known-prefix checks at other positions are constant-size
//! first-byte/keyword compares; JWT segment scans are capped at
//! 1024 chars per segment. Work is therefore approximately linear
//! in line length with a bounded constant per position and no
//! backtracking; lines are processed whole regardless of length.
//!
//! Hal0 fixture note: the upstream shape corpus
//! (`tests/fixtures/redaction_shapes.json` in Hal0) could not be read
//! in this environment (blocked by a local secret-scan hook), so the
//! cases in `tests/fixtures/redaction_shapes.json` here are authored
//! from the Hal0 source patterns quoted above — an adapted subset,
//! with each Hal0 pattern family represented — not copied verbatim.

use serde_json::{Value, json};

/// Plain sentinel replacing every masked secret body. Exposed so
/// callers can grep logs / fixtures for the exact token. (Hal0 `MASK`.)
pub const MASK: &str = "***REDACTED***";

/// Longest env-style name judged with token-count parts removed;
/// longer names are judged whole (Hal0 `_NAME_JUDGED_WHOLE_MAX`).
const NAME_JUDGED_WHOLE_MAX: usize = 128;

/// Substrings (on the lowercased, `-`→`_` normalized name) that mark
/// a secret word. Port of Hal0 `_SECRET_WORD` core plus the `salt`
/// and `key`-word forms from `SENSITIVE_KEY_RE`.
const SECRET_WORDS: &[&str] = &[
    "secret",
    "token",
    "password",
    "pass",
    "api_key",
    "apikey",
    "access_key",
    "accesskey",
    "private_key",
    "privatekey",
    "encryption_key",
    "encryptionkey",
    "salt",
];

fn lower_name(key: &str) -> String {
    key.replace('-', "_").to_ascii_lowercase()
}

/// True if `key` (the NAME, not the value) matches Hal0's
/// `SENSITIVE_KEY_RE` core: case-insensitive, anywhere in the name —
/// `SECRET|TOKEN|PASSWORD|PASS|API[_-]?KEY|ACCESS[_-]?KEY|PRIVATE[_-]?KEY|ENCRYPTION[_-]?KEY|SALT|_KEY$|^KEY$`.
/// Conservative over-redaction is intentional (`TOKEN` matches
/// `TOKENIZER_ID` too — the text scanner, not this check, applies
/// the benign-name carve-outs). One documented extension: a trailing
/// `-key` also counts (Hal0 anchors `_KEY$` only; `-` is normalized
/// to `_` by [`lower_name`] before the suffix test, so
/// `x-api-key`-style names ending in `key` are caught the same way).
#[must_use]
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = lower_name(key);
    SECRET_WORDS.iter().any(|word| lower.contains(word))
        || lower == "key"
        || lower.ends_with("_key")
}

/// Count words that qualify a following `tokens` segment as a count
/// (Hal0 `_TOKENS_COUNT_WORD`, strong qualifiers).
const COUNT_WORDS: &[&str] = &[
    "max",
    "min",
    "num",
    "n",
    "total",
    "prompt",
    "completion",
    "context",
    "ctx",
    "input",
    "output",
    "text",
    "image",
    "audio",
    "video",
    "budget",
    "requested",
    "expected",
    "generated",
    "reasoning",
    "remaining",
    "floor",
    "prediction",
    "predicted",
];

/// Weaker count words (Hal0 `_TOKENS_WEAK_COUNT_WORD`): qualify only
/// at the name start (or right after a count word in Hal0; this core
/// subset checks only the name-start position, so `x_cached_tokens`
/// stays secret — the conservative direction).
const WEAK_COUNT_WORDS: &[&str] = &[
    "new",
    "cache",
    "cached",
    "tool_call",
    "tool_response",
    "tool",
    "used",
    "extra",
    "draft",
    "content",
    "thinking",
    "generation",
];

/// Rate units for `tokens_per_<unit>` (Hal0 `_TOKENS_RATE_UNIT`).
const RATE_UNITS: &[&str] = &[
    "s",
    "sec",
    "second",
    "ms",
    "min",
    "minute",
    "hour",
    "request",
    "req",
    "iteration",
    "iter",
    "step",
    "1k",
    "k",
];

/// Whole-name suffixes (`tokens_in`, …) for a bare leading `tokens`
/// segment (Hal0 `_TOKENS_WHOLE_NAME_SUFFIX`).
const WHOLE_NAME_SUFFIXES: &[&str] = &[
    "in",
    "out",
    "completed",
    "predicted",
    "evaluated",
    "cached",
    "used",
];

/// True if `key` is sensitive only for the plural word `tokens`
/// (Hal0 `is_token_count_key`): removing every `tokens` occurrence
/// leaves a rest that is NOT a sensitive key. `max_tokens` is;
/// `HF_TOKEN`, `api_token` and `max_tokens_secret` are not. The name
/// alone does not make a value safe — pair with [`is_token_count`].
#[must_use]
pub fn is_token_count_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    // Documented extension of Hal0's carve-out: the singular
    // `token_count` / `tokencount` name (a count in every text-side
    // Hal0 rule) is also a count key. Numeric values only — see
    // [`is_token_count`].
    let squashed: String = lower
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-')
        .collect();
    if squashed == "tokencount" {
        return true;
    }
    if !lower.contains("tokens") {
        return false;
    }
    let rest = lower.replace("tokens", "");
    !is_sensitive_key(&rest)
}

/// True for a token-count setting: a token-count key holding a
/// number or `null` (Hal0 `is_token_count` #3805). A string, list or
/// object under the same name is still redacted.
#[must_use]
pub fn is_token_count(key: &str, value: &Value) -> bool {
    matches!(value, Value::Null | Value::Number(_)) && is_token_count_key(key)
}

/// The Hal0 `redact_value` projection for one sensitive value:
/// `{"value": MASK, "set": <bool>}`, `set` true iff the real value
/// is non-`null` and not the empty string (0 and `false` count as
/// set, matching Hal0).
fn sensitive_projection(value: &Value) -> Value {
    let is_set =
        !matches!(value, Value::Null) && !(matches!(value, Value::String(text) if text.is_empty()));
    json!({ "value": MASK, "set": is_set })
}

/// True if `value` is already exactly a sensitive projection
/// (`{"value": MASK, "set": <bool>}`, no other keys) — the check
/// that makes [`redact_config`] idempotent on re-runs.
fn is_projection(value: &Value) -> bool {
    let Value::Object(map) = value else {
        return false;
    };
    map.len() == 2
        && map.get("value") == Some(&Value::String(MASK.to_string()))
        && matches!(map.get("set"), Some(Value::Bool(_)))
}

/// Recursively scrub sensitive-keyed values in place (Hal0
/// `redact_config`): for each object entry whose key
/// [`is_sensitive_key`] and which is not a [`is_token_count`], the
/// value is replaced by the [`sensitive_projection`] (whole subtree,
/// no recursion into it). Non-sensitive containers are walked;
/// scalars pass through. Idempotent (see module docs).
pub fn redact_config(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                if is_sensitive_key(key) && !is_token_count(key, entry) {
                    if !is_projection(entry) {
                        *entry = sensitive_projection(entry);
                    }
                } else {
                    redact_config(entry);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_config(item);
            }
        }
        _ => {}
    }
}

/// Recursive, consuming twin of [`redact_config`]: returns a new
/// tree with sensitive-keyed values projected. (Deviation from
/// Hal0 naming: Hal0's `redact_value` is the single-value projection;
/// here that projection is internal and `redact_value` is the
/// recursive form, per the S-11 spec wording.)
#[must_use]
pub fn redact_value(value: Value) -> Value {
    let mut value = value;
    redact_config(&mut value);
    value
}

/// Apply [`redact_log_line`] to every string VALUE in the tree
/// (keys, types and shape untouched — Hal0 `redact_text_tree`).
/// Catches a secret hiding under an innocent key name, e.g.
/// `{"last_error": "dial failed: HF_TOKEN=x"}`. Idempotent whenever
/// [`redact_log_line`] is.
pub fn redact_text_tree(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact_log_line(text),
        Value::Object(map) => {
            for entry in map.values_mut() {
                redact_text_tree(entry);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_text_tree(item);
            }
        }
        _ => {}
    }
}

// ── Text scanning ────────────────────────────────────────────────────

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_hspace(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

/// Skip spaces/tabs (never a line break: a quoted/header value never
/// starts on the next line).
fn skip_hspace(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && is_hspace(bytes[pos]) {
        pos += 1;
    }
    pos
}

fn ci_at(bytes: &[u8], pos: usize, word: &[u8]) -> bool {
    bytes.len() >= pos + word.len() && bytes[pos..pos + word.len()].eq_ignore_ascii_case(word)
}

/// End of a bare secret value at `start`: one of three value classes
/// mirroring Hal0's core classes. `TokenClass` (Bearer) holds no
/// `;`/`,` separator; `BareValue` stops at whitespace and the
/// separators `;,` plus the quote/brace characters a JSON-ish dump
/// uses (`" ' & }`). Always `>= start`; the caller masks only a
/// non-empty run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueClass {
    Bare,
    BearerToken,
}

fn bare_value_end(bytes: &[u8], start: usize, class: ValueClass) -> usize {
    let mut pos = start;
    while pos < bytes.len() {
        let byte = bytes[pos];
        match class {
            ValueClass::BearerToken => {
                let keep = byte.is_ascii_alphanumeric()
                    || matches!(byte, b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=');
                if !keep {
                    break;
                }
                pos += 1;
            }
            ValueClass::Bare => {
                if matches!(byte, b';' | b',') {
                    // Packed-secret rule (Hal0 #2529, fail closed): the
                    // separator ends the value ONLY where another
                    // secret head starts right after it (that secret is
                    // then masked by its own rule, keeping its name).
                    // Otherwise separator + tail stay IN the value and
                    // are masked with it — never left visible.
                    if starts_secret_head(bytes, pos + 1) {
                        break;
                    }
                    pos += 1;
                    continue;
                }
                if byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b'&' | b'}') {
                    break;
                }
                pos += 1;
            }
        }
    }
    pos
}

/// Shallow packed-secret head check at `pos` (after a `;`/`,`
/// separator): skip opening quotes/brackets, then `Bearer …`,
/// `Authorization:` with a colon nearby, a secret `--flag`, a long
/// `client_id=`, or a secret-named `NAME[=: ]` with a value present.
/// Deliberately shallow — it never scans a value, so
/// [`bare_value_end`] cannot recurse through it.
fn starts_secret_head(bytes: &[u8], pos: usize) -> bool {
    let mut start = pos;
    while matches!(
        bytes.get(start),
        Some(b'"' | b'\'' | b'(' | b'[' | b'{' | b'<')
    ) {
        start += 1;
    }
    if ci_at(bytes, start, b"bearer") {
        let after = start + b"bearer".len();
        if after < bytes.len() && is_hspace(bytes[after]) {
            let value_start = skip_hspace(bytes, after);
            return matches!(bytes.get(value_start), Some(byte)
                if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=' | b'\\' | b'*'));
        }
        return false;
    }
    if ci_at(bytes, start, b"authorization") {
        let mut cursor = start + b"authorization".len();
        if let Some((content_start, _, _)) = quote_opener(bytes, cursor) {
            cursor = content_start;
        }
        cursor = skip_hspace(bytes, cursor);
        return bytes.get(cursor) == Some(&b':');
    }
    if ci_at(bytes, start, b"client_id") && bytes.get(start + 9) == Some(&b'=') {
        // Already-masked value (idempotency): `*` is not a token
        // char, so the length gate below cannot re-recognize pass-1
        // output — treat a leading MASK as a secret head too (same
        // special-case as the Bearer branch above).
        let value_start = start + 10;
        if bytes.len() >= value_start + MASK.len()
            && &bytes[value_start..value_start + MASK.len()] == MASK.as_bytes()
        {
            return true;
        }
        let mut end = value_start;
        while end < bytes.len()
            && end < value_start + 16
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
        {
            end += 1;
        }
        if end >= value_start + 16 {
            return true;
        }
    }
    if bytes.get(start) == Some(&b'-') && bytes.get(start + 1) == Some(&b'-') {
        let mut end = start + 2;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
            end += 1;
        }
        let name: Vec<u8> = bytes[start + 2..end]
            .iter()
            .map(u8::to_ascii_lowercase)
            .collect();
        let named = FLAG_WORDS
            .iter()
            .any(|word| name.windows(word.len()).any(|window| window == *word));
        if named {
            return match bytes.get(end) {
                Some(b'=') => end + 1 < bytes.len(),
                Some(byte) if is_hspace(*byte) => {
                    let value_start = skip_hspace(bytes, end);
                    value_start < bytes.len()
                }
                _ => false,
            };
        }
        return false;
    }
    // Secret-named NAME[=:] with a value present.
    if !matches!(bytes.get(start), Some(byte) if is_name_byte(*byte)) {
        return false;
    }
    let mut end = start;
    while end < bytes.len() && is_name_byte(bytes[end]) {
        end += 1;
    }
    let Ok(name) = std::str::from_utf8(&bytes[start..end]) else {
        return false;
    };
    if !is_secret_name(name) {
        return false;
    }
    let mut cursor = end;
    // Name may be quote-wrapped, plain or backslash-escaped
    // (`\"HF_TOKEN\": …`, Hal0 `_NAME_SEP_RE`).
    if let Some((content_start, _, _)) = quote_opener(bytes, cursor) {
        cursor = content_start;
    }
    cursor = skip_hspace(bytes, cursor);
    if !matches!(bytes.get(cursor), Some(b'=' | b':')) {
        return false;
    }
    cursor += 1;
    cursor = skip_hspace(bytes, cursor);
    matches!(bytes.get(cursor), Some(byte)
        if !byte.is_ascii_whitespace() && !matches!(byte, b',' | b'}'))
}

/// Quoted-value opener at `start`: a run of backslashes followed by
/// `"` or `'` (Hal0 `_OPENER_RE` `#2616` — text escaped to sit inside
/// a string). Returns `(content_start, quote, backslash_count)`.
fn quote_opener(bytes: &[u8], start: usize) -> Option<(usize, u8, usize)> {
    let mut pos = start;
    while bytes.get(pos) == Some(&b'\\') {
        pos += 1;
    }
    match bytes.get(pos) {
        Some(&quote @ (b'"' | b'\'')) => Some((pos + 1, quote, pos - start)),
        _ => None,
    }
}

/// Content span of a quoted value opening at `start` (see
/// [`quote_opener`]): `(content_start, content_end)`, closing at a
/// quote preceded by exactly the opener's backslash count (Hal0
/// `#2605/#2616`) or at end of line, whichever comes first. The
/// opener (backslashes + quote) and closing delimiter are preserved
/// by the caller; only the content span is masked.
fn quoted_content_span(bytes: &[u8], start: usize) -> (usize, usize) {
    let Some((content_start, quote, backslashes)) = quote_opener(bytes, start) else {
        return (start, start);
    };
    let mut pos = content_start;
    while pos < bytes.len() {
        if bytes[pos] == b'\n' {
            break;
        }
        if bytes[pos] == quote {
            let mut preceding = 0;
            let mut cursor = pos;
            while cursor > content_start && bytes[cursor - 1] == b'\\' {
                preceding += 1;
                cursor -= 1;
            }
            if preceding == backslashes {
                // Content ends before the closing delimiter's
                // backslashes, which are preserved verbatim.
                return (content_start, pos - preceding);
            }
        }
        pos += 1;
    }
    (content_start, pos.min(bytes.len()))
}

/// The secret span starting at or after `value_start`, or `None` if
/// there is no non-empty value there. A leading quote masks the
/// quoted content (see [`quoted_content_span`]); otherwise the bare
/// run of `class`.
fn value_span(bytes: &[u8], value_start: usize, class: ValueClass) -> Option<(usize, usize)> {
    bytes.get(value_start)?;
    if quote_opener(bytes, value_start).is_some() {
        let (content_start, content_end) = quoted_content_span(bytes, value_start);
        return (content_end > content_start).then_some((content_start, content_end));
    }
    let end = bare_value_end(bytes, value_start, class);
    (end > value_start).then_some((value_start, end))
}

/// HTTP auth schemes kept (as the recognizable prefix) when an
/// `Authorization` value is masked (Hal0 `_AUTH_SCHEMES`).
const AUTH_SCHEMES: &[&[u8]] = &[
    b"basic",
    b"bearer",
    b"token",
    b"apikey",
    b"api-key",
    b"key",
    b"bot",
    b"ssws",
    b"negotiate",
    b"digest",
    b"ntlm",
    b"oauth",
    b"hawk",
    b"dpop",
    b"aws4-hmac-sha256",
];

/// `Authorization: <scheme> <value>` / `Authorization: <raw>=8+>`.
/// Deviation (documented core subset): a raw (scheme-less) value
/// masks only its first whitespace-delimited token, where Hal0
/// masks to the end of the header value.
fn authorization_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let word = b"authorization";
    let mut pos = start + word.len();
    // Optional quote (plain or backslash-escaped, Hal0 `_AQ`), spaces,
    // colon, spaces, optional quote.
    if let Some((content_start, _, _)) = quote_opener(bytes, pos) {
        pos = content_start;
    }
    pos = skip_hspace(bytes, pos);
    if bytes.get(pos) != Some(&b':') {
        return None;
    }
    pos += 1;
    pos = skip_hspace(bytes, pos);
    if let Some((content_start, _, _)) = quote_opener(bytes, pos) {
        pos = content_start;
        pos = skip_hspace(bytes, pos);
    }
    // Known scheme?
    let scheme_end = {
        let mut end = pos;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
            end += 1;
        }
        end
    };
    let scheme = &bytes[pos..scheme_end];
    let known_scheme = AUTH_SCHEMES
        .iter()
        .any(|candidate| scheme.eq_ignore_ascii_case(candidate));
    if known_scheme && scheme_end < bytes.len() && is_hspace(bytes[scheme_end]) {
        let value_start = skip_hspace(bytes, scheme_end);
        return value_span(bytes, value_start, ValueClass::Bare);
    }
    // Raw credential: first bare token of 8+ chars.
    let end = bare_value_end(bytes, pos, ValueClass::Bare);
    (end >= pos + 8).then_some((pos, end))
}

/// Bare `Bearer <token>` (the `Authorization: Bearer …` head is
/// handled by [`authorization_span`] first).
fn bearer_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let after = start + b"bearer".len();
    if after >= bytes.len() || !is_hspace(bytes[after]) {
        return None;
    }
    let value_start = skip_hspace(bytes, after);
    value_span(bytes, value_start, ValueClass::BearerToken)
}

/// Long `client_id=<16+>` (Hal0: length-gated so short non-secret
/// labels like `anonymous` are not masked).
fn client_id_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let after = start + b"client_id".len();
    if bytes.get(after) != Some(&b'=') {
        return None;
    }
    let value_start = after + 1;
    let mut end = value_start;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
    {
        end += 1;
    }
    (end >= value_start + 16).then_some((value_start, end))
}

/// URL userinfo: `scheme://user:password@host` masks only the
/// password; a colon-less userinfo of 16+ chars is masked whole
/// (Hal0's two `_URL_SCHEME` rules).
fn url_userinfo_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if !bytes[start].is_ascii_alphabetic() {
        return None;
    }
    let mut pos = start + 1;
    while pos < bytes.len()
        && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'+' | b'.' | b'-'))
    {
        pos += 1;
    }
    if bytes.len() < pos + 3 || &bytes[pos..pos + 3] != b"://" {
        return None;
    }
    let authority_start = pos + 3;
    let mut end = authority_start;
    while end < bytes.len()
        && !matches!(bytes[end], b'/' | b'?' | b'#' | b'@')
        && !bytes[end].is_ascii_whitespace()
    {
        end += 1;
    }
    if bytes.get(end) != Some(&b'@') {
        return None;
    }
    let userinfo = &bytes[authority_start..end];
    if let Some(colon) = userinfo.iter().position(|&byte| byte == b':') {
        let password_start = authority_start + colon + 1;
        return (end > password_start).then_some((password_start, end));
    }
    (userinfo.len() >= 16).then_some((authority_start, end))
}

/// Secret words a `--flag` name must contain (Hal0 `_FLAG_PREFIX`).
const FLAG_WORDS: &[&[u8]] = &[
    b"secret",
    b"token",
    b"password",
    b"pass",
    b"api-key",
    b"apikey",
    b"private-key",
];

/// `--token=value` / `--api-key value` flags (Hal0 `_FLAG_PREFIX` core
/// word list). What precedes the flag in its run is kept (the caller
/// copies verbatim up to the returned span).
fn flag_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if bytes.get(start + 1) != Some(&b'-') {
        return None;
    }
    let mut pos = start + 2;
    let name_start = pos;
    while pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'-') {
        pos += 1;
    }
    if pos == name_start {
        return None;
    }
    let name = &bytes[name_start..pos];
    let lower: Vec<u8> = name.iter().map(u8::to_ascii_lowercase).collect();
    if !FLAG_WORDS
        .iter()
        .any(|word| lower.windows(word.len()).any(|window| window == *word))
    {
        return None;
    }
    let value_start = match bytes.get(pos) {
        Some(b'=') => pos + 1,
        Some(byte) if is_hspace(*byte) => skip_hspace(bytes, pos),
        _ => return None,
    };
    value_span(bytes, value_start, ValueClass::Bare)
}

/// Well-known token prefixes (Hal0 `_TOKEN_PREFIX` + AWS): the whole
/// token including its prefix is masked once the body reaches the
/// gated length (20 chars; 16 for `AKIA`) — Hal0 masks whole, we do
/// the same (deviation from a keep-4-chars sketch: the source wins).
/// Case-sensitive, as in Hal0.
fn known_token_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    const PREFIXES: &[&[u8]] = &[
        b"hf_",
        b"sk-",
        b"ghp_",
        b"gho_",
        b"ghu_",
        b"ghs_",
        b"ghr_",
        b"github_pat_",
        b"xoxb-",
        b"xoxa-",
        b"xoxp-",
        b"xoxr-",
        b"xoxs-",
        b"hal0ak_",
    ];
    // Cheap first-byte gate: this rule is tried at every position
    // (glued prefixes mask from the prefix start, Hal0 #2403), so
    // non-candidate bytes must exit immediately.
    if !matches!(bytes[start], b'h' | b's' | b'g' | b'x' | b'A') {
        return None;
    }
    let body_run = |from: usize, pred: &dyn Fn(u8) -> bool| {
        let mut end = from;
        while end < bytes.len() && pred(bytes[end]) {
            end += 1;
        }
        end
    };
    for prefix in PREFIXES {
        if bytes.len() >= start + prefix.len() && &bytes[start..start + prefix.len()] == *prefix {
            let end = body_run(start + prefix.len(), &|byte| {
                byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
            });
            if end >= start + prefix.len() + 20 {
                return Some((start, end));
            }
            return None;
        }
    }
    if bytes.len() >= start + 4 && &bytes[start..start + 4] == b"AKIA" {
        let end = body_run(start + 4, &|byte| {
            byte.is_ascii_digit() || byte.is_ascii_uppercase()
        });
        if end >= start + 4 + 16 {
            return Some((start, end));
        }
    }
    None
}

/// JWT shape: `eyJ<10+>.<10+>.<10+>` (Hal0 shape rule). Segments are
/// scan-capped at 1024 chars (deviation): a glued `eyJ` inside a huge
/// token run must not rescan the run from every candidate start.
/// Real JWT segments are far below the cap.
fn jwt_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if start + 3 > bytes.len() || &bytes[start..start + 3] != b"eyJ" {
        return None;
    }
    let segment = |from: usize| {
        let mut end = from;
        while end < bytes.len()
            && end < from + 1024
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
        {
            end += 1;
        }
        end
    };
    let seg1_end = segment(start);
    if seg1_end < start + 13 || bytes.get(seg1_end) != Some(&b'.') {
        return None;
    }
    let seg2_end = segment(seg1_end + 1);
    if seg2_end < seg1_end + 1 + 10 || bytes.get(seg2_end) != Some(&b'.') {
        return None;
    }
    let seg3_end = segment(seg2_end + 1);
    (seg3_end >= seg2_end + 1 + 10).then_some((start, seg3_end))
}

/// True if a `NAME` run (as written in text) names a secret value
/// rather than a token count, a tokenizer, or where a secret lives
/// (Hal0 `_is_secret_name` core). `-` counts as `_`.
fn is_secret_name(name: &str) -> bool {
    let normalized = name
        .trim_start_matches('-')
        .replace('-', "_")
        .to_ascii_lowercase();
    if ["_env", "_file", "_path", "_dir"]
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
    {
        return false;
    }
    let judged = if normalized.len() <= NAME_JUDGED_WHOLE_MAX {
        strip_benign_name_parts(&normalized)
    } else {
        normalized.clone()
    };
    SECRET_WORDS.iter().any(|word| judged.contains(word))
        || judged == "key"
        || judged.ends_with("_key")
}

/// Remove the benign name parts Hal0 removes before judging a name:
/// `tokenizer`, `token_count`/`tokencount`, count-qualified plural
/// `tokens`, and non-credential `pass…` (e.g. `passed`). Repeated to
/// a fixed point, bounded by the segment count.
fn strip_benign_name_parts(name: &str) -> String {
    let mut current = name.to_string();
    for _ in 0..8 {
        let next = strip_benign_pass(&strip_benign_tokens_words(
            &current
                .replace("tokenizer", "")
                .replace("token_count", "")
                .replace("tokencount", ""),
        ));
        if next == current {
            break;
        }
        current = next;
    }
    current
}

fn strip_benign_pass(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut pos = 0;
    while pos < bytes.len() {
        if name[pos..].starts_with("pass") {
            let rest = &name[pos + 4..];
            let benign = rest.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && !rest.starts_with("word")
                && !rest.starts_with("wd")
                && !rest.starts_with("phrase");
            if benign {
                pos += 4;
                continue;
            }
        }
        out.push(bytes[pos]);
        pos += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Remove count-qualified `tokens` segment parts (see
/// [`COUNT_WORDS`] / [`WEAK_COUNT_WORDS`]).
fn strip_benign_tokens_words(name: &str) -> String {
    let segments: Vec<&str> = name.split('_').collect();
    let mut kept: Vec<String> = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if *segment == "tokens" {
            let prev = index.checked_sub(1).map(|prev| segments[prev]);
            let qualified = prev.is_some_and(|word| COUNT_WORDS.contains(&word))
                || (index == 1 && prev.is_some_and(|word| WEAK_COUNT_WORDS.contains(&word)))
                || segments.get(index + 1).is_some_and(|next| *next == "count")
                || (segments.get(index + 1).is_some_and(|next| *next == "per")
                    && segments
                        .get(index + 2)
                        .is_some_and(|unit| RATE_UNITS.contains(unit)))
                || (index == 0
                    && segments.len() == 2
                    && segments
                        .get(1)
                        .is_some_and(|next| WHOLE_NAME_SUFFIXES.contains(next)));
            if qualified {
                continue;
            }
        } else if let Some(prefix) = segment.strip_suffix("tokens") {
            let qualified_by_count = !prefix.is_empty()
                && (COUNT_WORDS
                    .iter()
                    .any(|word| *segment == format!("{word}tokens"))
                    || (index == 0 && WEAK_COUNT_WORDS.contains(&prefix)));
            if qualified_by_count {
                kept.push(prefix.to_string());
                continue;
            }
        }
        kept.push((*segment).to_string());
    }
    kept.join("_")
}

/// `NAME[=:]value` and `NAME=` for secret-named names (Hal0
/// `_NAME_SEP_RE` core + the `*_KEY=` head). The name is the whole
/// `[A-Za-z0-9_-]` run; a benign name (token count) yields no span
/// and the scan simply moves on, so a packed secret after its value
/// is still found.
fn name_value_span(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut pos = start;
    while pos < bytes.len() && is_name_byte(bytes[pos]) {
        pos += 1;
    }
    let name = std::str::from_utf8(&bytes[start..pos]).ok()?;
    if !is_secret_name(name) {
        return None;
    }
    let mut cursor = pos;
    // Name may be quote-wrapped, plain or backslash-escaped
    // (`\"HF_TOKEN\": …`, Hal0 `_NAME_SEP_RE`).
    if let Some((content_start, _, _)) = quote_opener(bytes, cursor) {
        cursor = content_start;
    }
    cursor = skip_hspace(bytes, cursor);
    if !matches!(bytes.get(cursor), Some(b'=' | b':')) {
        return None;
    }
    cursor += 1;
    cursor = skip_hspace(bytes, cursor);
    // JSON-ish dump: `"name": "value"` — opening quote is the value's.
    value_span(bytes, cursor, ValueClass::Bare)
        .filter(|(span_start, _)| *span_start == cursor || quote_opener(bytes, cursor).is_some())
}

/// The secret span to mask when a rule matches AT `start`, trying
/// the Hal0 rule order: `Authorization` head, `Bearer`, long
/// `client_id=`, URL userinfo, `--flag`, secret `NAME[=:]value`,
/// well-known token prefixes / JWT.
fn secret_span_at(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let prev = start.checked_sub(1).map(|index| bytes[index]);
    // Run-start boundary for name/flag rules: ANY preceding name byte
    // blocks (including `-` — it is a run character, Hal0 #2501).
    // Trying interior starts rescans the run from every hyphen
    // segment (quadratic on `--token-x-` repeats).
    let run_start = !prev.is_some_and(is_name_byte);
    // Loose boundary for keyword heads: a preceding `-` still allows
    // them (`-Authorization: …`, `-client_id=…`).
    let loose_boundary = !prev.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if loose_boundary
        && ci_at(bytes, start, b"authorization")
        && let Some(span) = authorization_span(bytes, start)
    {
        return Some(span);
    }
    if loose_boundary
        && ci_at(bytes, start, b"bearer")
        && let Some(span) = bearer_span(bytes, start)
    {
        return Some(span);
    }
    if loose_boundary
        && ci_at(bytes, start, b"client_id")
        && let Some(span) = client_id_span(bytes, start)
    {
        return Some(span);
    }
    let scheme_boundary = !prev
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'));
    if scheme_boundary && let Some(span) = url_userinfo_span(bytes, start) {
        return Some(span);
    }
    if run_start
        && bytes[start] == b'-'
        && let Some(span) = flag_span(bytes, start)
    {
        return Some(span);
    }
    if run_start
        && is_name_byte(bytes[start])
        && let Some(span) = name_value_span(bytes, start)
    {
        return Some(span);
    }
    // Glued known prefixes / JWTs mask from the prefix start wherever
    // it occurs in a token (Hal0 #2403); preceding chars are kept.
    if let Some(span) = known_token_span(bytes, start) {
        return Some(span);
    }
    if let Some(span) = jwt_span(bytes, start) {
        return Some(span);
    }
    None
}

/// Replace secret-shaped tokens in a free-text line with [`MASK`],
/// preserving the recognizable prefix (`Authorization: Bearer …`,
/// `HF_TOKEN=…`, `postgres://user:…@host`, `--api-key …`).
///
/// Rules (Hal0 `redact_log_line` core subset; see module docs for
/// deviations): `Authorization` values (known scheme kept, raw
/// 8+-char values masked), bare `Bearer` tokens, long `client_id=`,
/// URL userinfo passwords (and 16+-char colon-less userinfo),
/// secret `--flags`, secret-named `NAME[=:]value` (including
/// `*_KEY=` / `KEY=` and quoted JSON-ish values), well-known token
/// prefixes (`hf_`, `sk-`, `gh*_`, `github_pat_`, `xox*-`, `AKIA…`)
/// and JWT shapes.
///
/// Idempotent: [`MASK`] contains no character any token class
/// accepts as a value start, and where a value run does accept `*`
/// (`NAME=…`, URL passwords, `--flag …`) re-masking replaces
/// [`MASK`] with itself. Empty values never match.
#[must_use]
pub fn redact_log_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut copied = 0usize;
    let mut pos = 0usize;
    while pos < bytes.len() {
        if let Some((mask_from, mask_to)) = secret_span_at(bytes, pos) {
            debug_assert!(mask_from >= copied && mask_to > mask_from);
            out.push_str(&line[copied..mask_from]);
            out.push_str(MASK);
            copied = mask_to;
            pos = mask_to;
            continue;
        }
        let char_len = line[pos..].chars().next().map_or(1, char::len_utf8);
        pos += char_len;
    }
    out.push_str(&line[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FIXTURE: &str = include_str!("../tests/fixtures/redaction_shapes.json");

    #[derive(serde::Deserialize)]
    struct Fixture {
        log_lines: Vec<Case>,
        configs: Vec<ValueCase>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        input: String,
        expected: String,
    }

    #[derive(serde::Deserialize)]
    struct ValueCase {
        input: Value,
        expected: Value,
    }

    #[test]
    fn fixture_log_lines_mask_prefix_preserved() {
        let fixture: Fixture = serde_json::from_str(FIXTURE).expect("fixture parses");
        assert!(!fixture.log_lines.is_empty());
        for case in &fixture.log_lines {
            assert_eq!(
                redact_log_line(&case.input),
                case.expected,
                "input: {:?}",
                case.input
            );
        }
    }

    #[test]
    fn fixture_configs_project_sensitive_keys() {
        let fixture: Fixture = serde_json::from_str(FIXTURE).expect("fixture parses");
        assert!(!fixture.configs.is_empty());
        for case in &fixture.configs {
            assert_eq!(
                redact_value(case.input.clone()),
                case.expected,
                "input: {}",
                case.input
            );
        }
    }

    #[test]
    fn both_fns_are_idempotent_on_fixture_inputs_and_outputs() {
        let fixture: Fixture = serde_json::from_str(FIXTURE).expect("fixture parses");
        for case in &fixture.log_lines {
            for text in [&case.input, &case.expected] {
                assert_eq!(
                    redact_log_line(&redact_log_line(text)),
                    redact_log_line(text)
                );
            }
        }
        for case in &fixture.configs {
            for value in [&case.input, &case.expected] {
                assert_eq!(
                    redact_value(redact_value(value.clone())),
                    redact_value(value.clone())
                );
            }
        }
    }

    #[test]
    fn sensitive_key_table() {
        for key in [
            "HF_TOKEN",
            "api_key",
            "apikey",
            "apiKey",
            "x-api-key",
            "access_key",
            "PRIVATE_KEY",
            "encryption-key",
            "db_password",
            "passwd",
            "passphrase",
            "client_secret",
            "salt",
            "HAL0_ADMIN_KEY",
            "key",
            "my_api_key_v2",
        ] {
            assert!(is_sensitive_key(key), "{key} must be sensitive");
        }
        for key in [
            "monkey",
            "keyboard_layout",
            "key_rotation_days",
            "model",
            "alias",
        ] {
            assert!(!is_sensitive_key(key), "{key} must not be sensitive");
        }
    }

    #[test]
    fn token_count_carve_out_requires_number() {
        for key in [
            "max_tokens",
            "max_request_tokens",
            "prompt_tokens",
            "extraction_max_tokens",
        ] {
            assert!(is_token_count_key(key), "{key}");
            assert!(is_token_count(key, &json!(4096)), "{key} numeric");
            assert!(is_token_count(key, &Value::Null), "{key} null");
            assert!(
                !is_token_count(key, &json!("4096")),
                "{key} string redacted"
            );
            assert!(!is_token_count(key, &json!([1, 2])), "{key} list redacted");
        }
        for key in ["HF_TOKEN", "api_token", "max_tokens_secret"] {
            assert!(!is_token_count_key(key), "{key} is not a count key");
        }
        // Hal0 name rule: `api_tokens` IS a count key by name (removing
        // `tokens` leaves a non-sensitive rest); the value gate is what
        // protects a credential list stored under it.
        assert!(is_token_count_key("api_tokens"));
        assert!(!is_token_count("api_tokens", &json!(["cred-one"])));
        // Acceptance: max_tokens:4096 numeric passes config redaction.
        let mut value = json!({ "max_tokens": 4096 });
        redact_config(&mut value);
        assert_eq!(value, json!({ "max_tokens": 4096 }));
    }

    #[test]
    fn projection_set_flag_semantics() {
        let mut value = json!({
            "api_key": "sekrit",
            "db_password": "",
            "client_secret": null,
            "retry_count_token": 0,
            "nested": { "access_token": { "deep": true } },
            "model": "muse",
        });
        redact_config(&mut value);
        assert_eq!(value["api_key"], json!({ "value": MASK, "set": true }));
        assert_eq!(value["db_password"], json!({ "value": MASK, "set": false }));
        assert_eq!(
            value["client_secret"],
            json!({ "value": MASK, "set": false })
        );
        assert_eq!(
            value["retry_count_token"],
            json!({ "value": MASK, "set": true })
        );
        assert_eq!(
            value["nested"]["access_token"],
            json!({ "value": MASK, "set": true })
        );
        assert_eq!(value["model"], "muse");
    }

    #[test]
    fn text_tree_scans_values_not_keys() {
        let mut value = json!({
            "last_error": "dial failed: HF_TOKEN=txtsecretvalue",
            "count": 3,
            "nested": ["Bearer abcdefghij"],
        });
        redact_text_tree(&mut value);
        assert_eq!(value["last_error"], "dial failed: HF_TOKEN=***REDACTED***");
        assert_eq!(value["count"], 3);
        assert_eq!(value["nested"][0], "Bearer ***REDACTED***");
    }

    #[test]
    fn log_line_edge_cases() {
        // Empty / no-secret / unicode passthrough.
        assert_eq!(redact_log_line(""), "");
        assert_eq!(redact_log_line("plain boot line ✓"), "plain boot line ✓");
        // Benign count assignments stay visible; packed secret after
        // the separator is still caught.
        assert_eq!(redact_log_line("max_tokens=4096"), "max_tokens=4096");
        assert_eq!(
            redact_log_line("max_tokens=4096;HF_TOKEN=packedsecret"),
            "max_tokens=4096;HF_TOKEN=***REDACTED***"
        );
        // Secret-ref names (where a secret lives) are left alone.
        assert_eq!(
            redact_log_line("HF_TOKEN_FILE=/run/secrets/hf"),
            "HF_TOKEN_FILE=/run/secrets/hf"
        );
        // Empty values never match (and never loop).
        assert_eq!(redact_log_line("HF_TOKEN="), "HF_TOKEN=");
        assert_eq!(redact_log_line("Bearer "), "Bearer ");
        // Long line: linear scan, secret at the end still masked.
        let long = format!("{} HF_TOKEN=tailsecretvalue", "x".repeat(200_000));
        let redacted = redact_log_line(&long);
        assert!(redacted.ends_with("HF_TOKEN=***REDACTED***"));
        assert!(!redacted.contains("tailsecretvalue"));
    }

    #[test]
    fn hyphen_runs_are_judged_once_not_per_segment() {
        // Regression (MAJOR, review round): `-` was treated as a name
        // boundary, so name_value_span rescanned the run from every
        // hyphen segment — `--token-x-`x20000 took 16.5s in release.
        // Run-start-only attempts make both probes effectively
        // instant (the suite timeout is the guard).
        let probe = "--token-x-".repeat(20_000);
        assert_eq!(redact_log_line(&probe), probe);
        let probe = "-aaaaaaaaaa".repeat(20_000);
        assert_eq!(redact_log_line(&probe), probe);
        // A secret planted after a long hyphen run in the SAME run
        // (one name run judged at its start) is still masked.
        let planted = format!("{}HF_TOKEN=plantedsecret99", "--token-x-".repeat(1_000));
        let redacted = redact_log_line(&planted);
        assert!(
            !redacted.contains("plantedsecret99"),
            "planted secret masked: tail {:?}",
            &redacted[redacted.len().saturating_sub(40)..]
        );
        assert!(redacted.ends_with("=***REDACTED***"));
        // Hyphen-led / hyphenated secret names still mask (run start
        // includes the dashes; judging trims them).
        assert_eq!(
            redact_log_line("-HF_TOKEN=xsecretvalue1"),
            "-HF_TOKEN=***REDACTED***"
        );
        assert_eq!(
            redact_log_line("--HF_TOKEN=xsecretvalue1"),
            "--HF_TOKEN=***REDACTED***"
        );
        assert_eq!(
            redact_log_line("my-secret-field=xsecretvalue1"),
            "my-secret-field=***REDACTED***"
        );
    }

    #[test]
    fn escaped_quotes_and_packed_tails_fail_closed() {
        // LOW 1: `\*+"` is a quote opener (Hal0 #2605/#2616).
        assert_eq!(
            redact_log_line("Authorization: Bearer \\\"escsecret99\\\""),
            "Authorization: Bearer \\\"***REDACTED***\\\""
        );
        // LOW 2: separator + non-secret tail stays in the value and
        // is masked with it (Hal0 #2529 fail-closed), while a packed
        // secret head after the separator keeps its name.
        assert_eq!(
            redact_log_line("HF_TOKEN=abcpart1;defsecretpart"),
            "HF_TOKEN=***REDACTED***"
        );
        assert_eq!(
            redact_log_line("HF_TOKEN=firstsecret1;Bearer secondtokenvalue"),
            "HF_TOKEN=***REDACTED***;Bearer ***REDACTED***"
        );
        // LOW 3: glued JWT / known-prefix mask from the prefix start.
        assert_eq!(
            redact_log_line("prefixhf_0123456789abcdefghij0123456789 end"),
            "prefix***REDACTED*** end"
        );
    }
}
