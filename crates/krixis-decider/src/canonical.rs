// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Canonical JSON, after the JSON Canonicalization Scheme of [RFC 8785].
//!
//! The canonical form has no whitespace, sorts the properties of every object by the UTF-16 code
//! units of their names, and escapes strings as RFC 8785, section 3.2.2.2, says.
//!
//! Numbers follow RFC 8785, section 3.2.2.3: the shortest decimal form that reads back as the same
//! IEEE 754 double, written as ECMAScript's `Number.prototype.toString` writes it. An integer, as
//! JSON holds it, must be one that an I-JSON receiver reads exactly, from -(2^53)+1 to (2^53)-1
//! ([RFC 7493], section 2.2); any other integer is an error. A float is any finite double: the
//! decision gates record scores and confidences as floats, and the audit trail hashes their
//! records (issue #17). JSON has no NaN and no infinity, so `serde_json` never holds one.
//!
//! The order of `serde_json`'s map is not used: it sorts by UTF-8 bytes, or keeps the insertion
//! order when the `preserve_order` feature is on, and both differ from RFC 8785.
//!
//! [RFC 8785]: https://www.rfc-editor.org/rfc/rfc8785
//! [RFC 7493]: https://www.rfc-editor.org/rfc/rfc7493

use alloc::borrow::ToOwned as _;
use alloc::format;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;

use serde::Serialize;
use serde_json::{Number, Value};

/// The largest integer that an I-JSON receiver reads exactly: (2^53)-1.
const MAX_EXACT_INTEGER: u64 = (1 << 53) - 1;

/// A value that has no canonical JSON form.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CanonicalJsonError {
    /// The value does not serialize to JSON, for example a map whose keys are not strings.
    #[error("the value does not serialize to JSON")]
    Serialize(#[from] serde_json::Error),
    /// An integer outside -(2^53)+1 to (2^53)-1, or a float that is not finite.
    #[error("number {0} has no canonical form: an integer beyond 2^53, or not finite")]
    UnsupportedNumber(String),
}

/// Returns the canonical JSON of `value`, after RFC 8785.
///
/// # Errors
///
/// Returns a [`CanonicalJsonError`] when `value` does not serialize to JSON, or holds a number
/// with no canonical form.
pub fn to_canonical_json<T: Serialize + ?Sized>(value: &T) -> Result<String, CanonicalJsonError> {
    let value = serde_json::to_value(value)?;
    let mut canonical = String::new();
    write_value(&value, &mut canonical)?;
    Ok(canonical)
}

fn write_value(value: &Value, out: &mut String) -> Result<(), CanonicalJsonError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => write_number(number, out)?,
        Value::String(string) => write_string(string, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(item, out)?;
            }
            out.push(']');
        }
        Value::Object(object) => {
            let mut properties: Vec<(&String, &Value)> = object.iter().collect();
            properties
                .sort_by(|(left, _), (right, _)| left.encode_utf16().cmp(right.encode_utf16()));
            out.push('{');
            for (index, (name, property)) in properties.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(name, out);
                out.push(':');
                write_value(property, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_number(number: &Number, out: &mut String) -> Result<(), CanonicalJsonError> {
    if number.is_f64() {
        return match number.as_f64().filter(|float| float.is_finite()) {
            Some(float) => {
                write_float(float, out);
                Ok(())
            }
            None => Err(CanonicalJsonError::UnsupportedNumber(number.to_string())),
        };
    }
    let exact = number
        .as_i64()
        .filter(|integer| integer.unsigned_abs() <= MAX_EXACT_INTEGER)
        .map(|integer| integer.to_string());
    match exact {
        Some(digits) => {
            out.push_str(&digits);
            Ok(())
        }
        None => Err(CanonicalJsonError::UnsupportedNumber(number.to_string())),
    }
}

/// Writes a finite double as ECMAScript's `Number::toString` does, with the "Note 2" rule that
/// RFC 8785 asks for (ECMA-262, section 6.1.6.1.20, which RFC 8785 cites as section 7.1.12.1 of an
/// older edition).
///
/// The value is `s` times 10 to the power `n - k`, where `s` is the shortest string of `k` digits
/// that reads back as the same double, and `n - 1` the exponent of its scientific form. The rules
/// of ECMAScript then place the decimal point.
fn write_float(float: f64, out: &mut String) {
    if float == 0.0 {
        // Both zeros, as ECMAScript writes -0.
        out.push('0');
        return;
    }
    if float < 0.0 {
        out.push('-');
    }
    let (digits, exponent) = shortest_digits(float.abs());
    let length = i64::try_from(digits.len()).unwrap_or(i64::MAX);
    let point = exponent.saturating_add(1);
    if length <= point && point <= 21 {
        out.push_str(&digits);
        for _ in length..point {
            out.push('0');
        }
    } else if 0 < point && point <= 21 {
        let (whole, fraction) = digits.split_at(usize::try_from(point).unwrap_or(0));
        out.push_str(whole);
        out.push('.');
        out.push_str(fraction);
    } else if -6 < point && point <= 0 {
        out.push_str("0.");
        for _ in point..0 {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        out.push_str(&exponent.unsigned_abs().to_string());
    }
}

/// The digits of the shortest decimal form of a positive finite double, and the exponent of its
/// first digit.
///
/// Rust's `{:e}` gives the shortest digits that read back as the same double, the closest to it.
/// When two strings of that length are equally close, ECMAScript's "Note 2" takes the even one,
/// and Rust the upper one: the exact expansion of the double tells a tie, and the even string
/// replaces Rust's when it reads back as the same double too.
fn shortest_digits(float: f64) -> (String, i64) {
    let (digits, exponent) = scientific_digits(&format!("{float:e}"));
    // 800 digits after the point hold the exact value of any double: the longest, 2^-1074, has
    // 751 significant digits.
    let (exact, exact_exponent) = scientific_digits(&format!("{float:.800e}"));
    if exact_exponent != exponent || exact.len() <= digits.len() {
        return (digits, exponent);
    }
    let (lower, rest) = exact.split_at(digits.len());
    let mut rest = rest.chars();
    let tie = rest.next() == Some('5') && rest.all(|digit| digit == '0');
    if !tie {
        return (digits, exponent);
    }
    let even = |candidate: &str| {
        candidate
            .bytes()
            .last()
            .is_some_and(|digit| (digit - b'0').is_multiple_of(2))
    };
    let reads_back = |candidate: &str| {
        format!(
            "{candidate}e{}",
            exponent - i64::try_from(candidate.len()).unwrap_or(0) + 1
        )
        .parse::<f64>()
        .is_ok_and(|parsed| parsed.to_bits() == float.to_bits())
    };
    let upper = increment(lower);
    let chosen = if even(lower) && reads_back(lower) {
        lower.to_owned()
    } else if upper.len() == lower.len() && even(&upper) && reads_back(&upper) {
        upper
    } else {
        digits
    };
    (chosen.trim_end_matches('0').to_owned(), exponent)
}

/// The decimal digits of a number in Rust's scientific form, such as `1.25e-7`, and its exponent.
fn scientific_digits(scientific: &str) -> (String, i64) {
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((scientific, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = match digits.trim_end_matches('0') {
        "" => String::from("0"),
        trimmed => trimmed.to_owned(),
    };
    (digits, exponent.parse().unwrap_or(0))
}

/// `digits` plus one in its last place. A carry past the first digit makes it one digit longer.
fn increment(digits: &str) -> String {
    let mut bytes = digits.as_bytes().to_vec();
    for byte in bytes.iter_mut().rev() {
        if *byte == b'9' {
            *byte = b'0';
        } else {
            *byte += 1;
            return String::from_utf8(bytes).unwrap_or_default();
        }
    }
    let mut longer = String::from("1");
    longer.push_str(&String::from_utf8(bytes).unwrap_or_default());
    longer
}

fn write_string(string: &str, out: &mut String) {
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

    out.push('"');
    for character in string.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\u{0}'..='\u{1f}' => {
                let code = u32::from(character);
                out.push_str("\\u00");
                out.push(char::from(HEX_DIGITS[(code >> 4) as usize]));
                out.push(char::from(HEX_DIGITS[(code & 0xf) as usize]));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;

    use proptest::prelude::{Just, Strategy, any, prop_oneof, proptest};
    use serde_json::{Map, Value, json};
    use similar_asserts::assert_eq;

    use super::{CanonicalJsonError, MAX_EXACT_INTEGER, to_canonical_json};

    fn canonical(value: &Value) -> String {
        to_canonical_json(value).expect("value should have a canonical form")
    }

    #[test]
    fn has_no_whitespace_and_sorts_properties_recursively() {
        let value = json!({"b": [ {"z": 1, "a": null} ], "a": {"d": true, "c": false}});

        assert_eq!(
            canonical(&value),
            r#"{"a":{"c":false,"d":true},"b":[{"a":null,"z":1}]}"#
        );
    }

    // RFC 8785, section 3.2.3: the sorting test data, where UTF-16 order differs from UTF-8 order.
    #[test]
    fn sorts_properties_by_utf16_code_units() {
        let value: Value = serde_json::from_str(
            r#"{
                "\u20ac": "Euro Sign",
                "\r": "Carriage Return",
                "\ufb33": "Hebrew Letter Dalet With Dagesh",
                "1": "One",
                "\ud83d\ude00": "Emoji: Grinning Face",
                "\u0080": "Control",
                "\u00f6": "Latin Small Letter O With Diaeresis"
            }"#,
        )
        .expect("RFC 8785 test data should parse");

        let canonical = canonical(&value);
        let sorted: Vec<&str> = canonical.split('"').skip(3).step_by(4).collect();

        assert_eq!(
            sorted,
            [
                "Carriage Return",
                "One",
                "Control",
                "Latin Small Letter O With Diaeresis",
                "Euro Sign",
                "Emoji: Grinning Face",
                "Hebrew Letter Dalet With Dagesh",
            ]
        );
    }

    // RFC 8785, section 3.2.2: the string and literals of the sample, without its floats.
    #[test]
    fn serializes_strings_and_literals_as_rfc_8785() {
        let value: Value = serde_json::from_str(concat!(
            r#"{"string": "\u20ac$\u000F\u000aA'\u0042\u0022\u005c\\\"\/", "#,
            r#""literals": [null, true, false]}"#
        ))
        .expect("RFC 8785 sample should parse");

        assert_eq!(
            canonical(&value),
            r#"{"literals":[null,true,false],"string":"€$\u000f\nA'B\"\\\\\"/"}"#
        );
    }

    #[test]
    fn escapes_every_control_character() {
        let value = json!("\u{0}\u{8}\u{9}\u{a}\u{b}\u{c}\u{d}\u{1f}\u{7f}");

        assert_eq!(
            canonical(&value),
            "\"\\u0000\\b\\t\\n\\u000b\\f\\r\\u001f\u{7f}\"",
            "U+007F is outside the control range of RFC 8785 and stays as is"
        );
    }

    #[test]
    fn accepts_integers_that_i_json_reads_exactly() {
        let largest = i64::try_from(MAX_EXACT_INTEGER).expect("2^53 - 1 should fit in i64");

        assert_eq!(
            canonical(&json!([0, -7, largest, -largest])),
            format!("[0,-7,{largest},-{largest}]")
        );
    }

    #[test]
    fn rejects_integers_beyond_2_to_the_53() {
        for value in [
            json!(MAX_EXACT_INTEGER + 1),
            json!(-(1_i64 << 53)),
            json!(u64::MAX),
        ] {
            assert!(
                matches!(
                    to_canonical_json(&value),
                    Err(CanonicalJsonError::UnsupportedNumber(_))
                ),
                "{value} should be rejected"
            );
        }
    }

    // RFC 8785, appendix B: the number serialization samples, by their IEEE 754 bits. NaN and
    // infinity have no JSON form: serde_json holds neither.
    #[test]
    fn serializes_floats_as_the_samples_of_rfc_8785() {
        let samples: [(u64, &str); 24] = [
            (0x0000_0000_0000_0000, "0"),
            (0x8000_0000_0000_0000, "0"),
            (0x0000_0000_0000_0001, "5e-324"),
            (0x8000_0000_0000_0001, "-5e-324"),
            (0x7fef_ffff_ffff_ffff, "1.7976931348623157e+308"),
            (0xffef_ffff_ffff_ffff, "-1.7976931348623157e+308"),
            (0x4340_0000_0000_0000, "9007199254740992"),
            (0xc340_0000_0000_0000, "-9007199254740992"),
            (0x4430_0000_0000_0000, "295147905179352830000"),
            (0x44b5_2d02_c7e1_4af5, "9.999999999999997e+22"),
            (0x44b5_2d02_c7e1_4af6, "1e+23"),
            (0x44b5_2d02_c7e1_4af7, "1.0000000000000001e+23"),
            (0x444b_1ae4_d6e2_ef4e, "999999999999999700000"),
            (0x444b_1ae4_d6e2_ef4f, "999999999999999900000"),
            (0x444b_1ae4_d6e2_ef50, "1e+21"),
            (0x3eb0_c6f7_a0b5_ed8c, "9.999999999999997e-7"),
            (0x3eb0_c6f7_a0b5_ed8d, "0.000001"),
            (0x41b3_de43_5555_5553, "333333333.3333332"),
            (0x41b3_de43_5555_5554, "333333333.33333325"),
            (0x41b3_de43_5555_5555, "333333333.3333333"),
            (0x41b3_de43_5555_5556, "333333333.3333334"),
            (0x41b3_de43_5555_5557, "333333333.33333343"),
            (0xbecb_f647_612f_3696, "-0.0000033333333333333333"),
            (0x4314_3ff3_c1cb_0959, "1424953923781206.2"),
        ];

        for (bits, expected) in samples {
            let float = f64::from_bits(bits);

            assert_eq!(
                canonical(&json!(float)),
                expected,
                "the double {bits:#018x}"
            );
        }
    }

    // RFC 8785, section 3.2.2: the numbers of the sample.
    #[test]
    fn serializes_the_numbers_of_the_rfc_8785_sample() {
        // Read with the exact parser of Rust: serde_json's own reads 333333333.33333329 one unit
        // in the last place off, without its `float_roundtrip` feature.
        let value: Vec<f64> = [
            "333333333.33333329",
            "1E30",
            "4.50",
            "2e-3",
            "0.000000000000000000000000001",
        ]
        .into_iter()
        .map(|number| number.parse().expect("RFC 8785 sample should parse"))
        .collect();
        let value = json!(value);

        assert_eq!(
            canonical(&value),
            "[333333333.3333333,1e+30,4.5,0.002,1e-27]"
        );
    }

    #[test]
    fn writes_a_whole_float_without_a_fraction() {
        assert_eq!(
            canonical(&json!([3.0, 0.5, -2.25, 1e-7])),
            "[3,0.5,-2.25,1e-7]"
        );
    }

    #[test]
    fn rejects_maps_whose_keys_are_not_strings() {
        let map = BTreeMap::from([((1, 2), "pair")]);

        assert!(
            matches!(
                to_canonical_json(&map),
                Err(CanonicalJsonError::Serialize(_))
            ),
            "a map keyed by tuples should be rejected"
        );
    }

    fn json_values() -> impl Strategy<Value = Value> {
        let exact = i64::try_from(MAX_EXACT_INTEGER).expect("2^53 - 1 should fit in i64");
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-exact..=exact).prop_map(Value::from),
            any::<String>().prop_map(Value::String),
        ];
        leaf.prop_recursive(4, 64, 8, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..8).prop_map(Value::Array),
                proptest::collection::btree_map(any::<String>(), inner, 0..8)
                    .prop_map(|map| Value::Object(map.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn parses_back_to_the_same_value(value in json_values()) {
            let text = canonical(&value);

            let parsed: Value = serde_json::from_str(&text).expect("canonical JSON should parse");

            assert_eq!(parsed, value);
        }

        #[test]
        fn is_a_fixed_point(value in json_values()) {
            let text = canonical(&value);

            let parsed: Value = serde_json::from_str(&text).expect("canonical JSON should parse");

            assert_eq!(canonical(&parsed), text);
        }

        // The canonical text of a float reads back, with the exact parser of Rust, as the same
        // double: no digit is lost. serde_json's own parser is not used here: without its
        // `float_roundtrip` feature it may miss by one unit in the last place.
        #[test]
        fn writes_a_float_that_reads_back_as_the_same_double(
            float in any::<f64>().prop_filter("JSON holds finite numbers only", |float| float.is_finite())
        ) {
            let text = canonical(&json!(float));

            let parsed: f64 = text.parse().expect("canonical JSON of a float should parse");

            assert_eq!(parsed.to_bits(), if float == 0.0 { 0 } else { float.to_bits() }, "{text}");
        }

        #[test]
        fn does_not_depend_on_the_insertion_order_of_properties(
            properties in proptest::collection::btree_map(any::<String>(), any::<i32>(), 0..16)
        ) {
            let property = |(name, value): (&String, &i32)| (name.clone(), Value::from(*value));
            let forward: Map<String, Value> = properties.iter().map(property).collect();
            let backward: Map<String, Value> = properties.iter().rev().map(property).collect();

            assert_eq!(canonical(&Value::Object(forward)), canonical(&Value::Object(backward)));
        }
    }
}
