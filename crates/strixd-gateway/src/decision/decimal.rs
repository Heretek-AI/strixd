//! Exact decimal arithmetic and semantic JSON value equality for the
//! bounded `strixd.decision.v1` response-schema validator.

use std::cmp::Ordering;

use serde_json::{Map, Value};

/// Exact base-10 decimal representation of a JSON number, normalized
/// (`digits` has no leading/trailing zeros; value = sign * digits *
/// 10^exp10). Used for semantic equality, exact bounds, and decimal-aware
/// `multipleOf` checks without precision loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Decimal {
    negative: bool,
    digits: String,
    exp10: i64,
}

impl Decimal {
    fn zero() -> Self {
        Self {
            negative: false,
            digits: "0".to_string(),
            exp10: 0,
        }
    }

    fn from_number(number: &serde_json::Number) -> Option<Self> {
        Self::parse(&number.to_string())
    }

    pub(super) fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Number(number) => Self::from_number(number),
            _ => None,
        }
    }

    pub(super) fn from_count(count: usize) -> Self {
        Self::parse(&count.to_string()).unwrap_or_else(Self::zero)
    }

    fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        let mut text = raw;
        let mut negative = false;
        if let Some(rest) = text.strip_prefix('-') {
            negative = true;
            text = rest;
        } else if let Some(rest) = text.strip_prefix('+') {
            text = rest;
        }
        let (mantissa, exponent) = match text.find(['e', 'E']) {
            Some(index) => {
                let exponent: i64 = text[index + 1..].parse().ok()?;
                (&text[..index], exponent)
            }
            None => (text, 0),
        };
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((int_part, frac_part)) => (int_part, frac_part),
            None => (mantissa, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        if !int_part.bytes().all(|byte| byte.is_ascii_digit())
            || !frac_part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let mut digits = String::with_capacity(int_part.len() + frac_part.len());
        digits.push_str(int_part);
        digits.push_str(frac_part);
        let frac_len = i64::try_from(frac_part.len()).ok()?;
        let mut exp10 = exponent.checked_sub(frac_len)?;
        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            return Some(Self::zero());
        }
        let mut digits = trimmed.to_string();
        let trailing_zeros = digits
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'0')
            .count();
        if trailing_zeros > 0 {
            digits.truncate(digits.len() - trailing_zeros);
            exp10 = exp10.checked_add(i64::try_from(trailing_zeros).ok()?)?;
        }
        Some(Self {
            negative,
            digits,
            exp10,
        })
    }

    fn is_zero(&self) -> bool {
        self.digits == "0"
    }

    fn magnitude_cmp(&self, other: &Self) -> Ordering {
        let self_position = i64::try_from(self.digits.len())
            .unwrap_or(i64::MAX)
            .saturating_add(self.exp10);
        let other_position = i64::try_from(other.digits.len())
            .unwrap_or(i64::MAX)
            .saturating_add(other.exp10);
        match self_position.cmp(&other_position) {
            Ordering::Equal => {
                let max_len = self.digits.len().max(other.digits.len());
                let left = self.digits.as_bytes();
                let right = other.digits.as_bytes();
                for index in 0..max_len {
                    let left_digit = left.get(index).copied().unwrap_or(b'0');
                    let right_digit = right.get(index).copied().unwrap_or(b'0');
                    match left_digit.cmp(&right_digit) {
                        Ordering::Equal => {}
                        ordering => return ordering,
                    }
                }
                Ordering::Equal
            }
            ordering => ordering,
        }
    }

    pub(super) fn cmp_decimal(&self, other: &Self) -> Ordering {
        if self.is_zero() && other.is_zero() {
            return Ordering::Equal;
        }
        match (self.negative, other.negative) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => self.magnitude_cmp(other),
            (true, true) => other.magnitude_cmp(self),
        }
    }

    fn equals(&self, other: &Self) -> bool {
        self.cmp_decimal(other) == Ordering::Equal
    }

    pub(super) fn is_integer(&self) -> bool {
        self.is_zero() || self.exp10 >= 0
    }

    pub(super) fn is_multiple_of(&self, step: &Self) -> bool {
        if step.is_zero() || step.negative {
            return false;
        }
        if self.is_zero() {
            return true;
        }
        let Some(shift) = self.exp10.checked_sub(step.exp10) else {
            return false;
        };
        if shift >= 0 {
            let Ok(divisor) = step.digits.parse::<u128>() else {
                return false;
            };
            if divisor == 0 {
                return false;
            }
            let Ok(shift) = usize::try_from(shift) else {
                return false;
            };
            if shift > 100_000 {
                return false;
            }
            let mut remainder = 0_u128;
            for byte in self.digits.bytes() {
                remainder = (remainder * 10 + u128::from(byte.saturating_sub(b'0'))) % divisor;
            }
            for _ in 0..shift {
                remainder = (remainder * 10) % divisor;
            }
            remainder == 0
        } else {
            let Some(zeros) = shift
                .checked_neg()
                .and_then(|value| usize::try_from(value).ok())
            else {
                return false;
            };
            let Some(denominator_len) = step.digits.len().checked_add(zeros) else {
                return false;
            };
            if denominator_len > self.digits.len() {
                return false;
            }
            let mut denominator = step.digits.clone();
            denominator.extend(std::iter::repeat_n('0', zeros));
            let (Ok(numerator), Ok(denominator)) =
                (self.digits.parse::<u128>(), denominator.parse::<u128>())
            else {
                return false;
            };
            denominator != 0 && numerator % denominator == 0
        }
    }
}

pub(super) fn decimal_bound(schema: &Map<String, Value>, key: &str) -> Option<Decimal> {
    schema.get(key).and_then(Decimal::from_value)
}

pub(super) fn json_values_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            match (Decimal::from_number(left), Decimal::from_number(right)) {
                (Some(left), Some(right)) => left.equals(&right),
                _ => left == right,
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| json_values_equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|other| json_values_equal(value, other))
                })
        }
        _ => left == right,
    }
}

fn canonical_number(number: &serde_json::Number) -> String {
    match Decimal::from_number(number) {
        Some(decimal) => format!(
            "{}{}e{}",
            if decimal.negative { "-" } else { "" },
            decimal.digits,
            decimal.exp10
        ),
        None => format!("raw:{number}"),
    }
}

fn push_canonical_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("n;"),
        Value::Bool(true) => out.push_str("b1;"),
        Value::Bool(false) => out.push_str("b0;"),
        Value::Number(number) => {
            out.push('d');
            out.push_str(&canonical_number(number));
            out.push(';');
        }
        Value::String(text) => {
            out.push('s');
            out.push_str(&text.len().to_string());
            out.push(':');
            out.push_str(text);
            out.push(';');
        }
        Value::Array(items) => {
            out.push('a');
            out.push_str(&items.len().to_string());
            out.push(':');
            for item in items {
                push_canonical_value(item, out);
            }
            out.push(';');
        }
        Value::Object(map) => {
            out.push('o');
            out.push_str(&map.len().to_string());
            out.push(':');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                out.push('k');
                out.push_str(&key.len().to_string());
                out.push(':');
                out.push_str(key);
                out.push(';');
                if let Some(value) = map.get(key) {
                    push_canonical_value(value, out);
                }
            }
            out.push(';');
        }
    }
}

pub(super) fn canonical_value_key(value: &Value) -> String {
    let mut out = String::new();
    push_canonical_value(value, &mut out);
    out
}
