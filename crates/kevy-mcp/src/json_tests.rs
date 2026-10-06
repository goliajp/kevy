//! Tests for the JSON parser and serializer.
use super::*;

#[test]
fn roundtrip_nested_document() {
    let v = obj(vec![
        ("name", s("kevy")),
        ("n", Value::Int(-42)),
        ("pi", Value::Float(3.25)),
        ("ok", Value::Bool(true)),
        ("gone", Value::Null),
        ("items", Value::Array(vec![s("a"), Value::Int(1), Value::Object(Vec::new())])),
    ]);
    let text = v.serialize();
    assert_eq!(parse(&text).unwrap(), v);
}

#[test]
fn escapes_roundtrip() {
    let v = s("quote\" back\\ nl\n tab\t ctrl\u{01} 中文");
    let text = v.serialize();
    assert!(text.contains("\\\""));
    assert!(text.contains("\\u0001"));
    assert_eq!(parse(&text).unwrap(), v);
}

#[test]
fn unicode_escapes_parse() {
    assert_eq!(parse(r#""A""#).unwrap(), s("A"));
    // Surrogate pair → 😀 (U+1F600).
    assert_eq!(parse(r#""😀""#).unwrap(), s("😀"));
    assert!(parse(r#""\uDE00""#).is_err()); // lone low surrogate
    assert!(parse(r#""\uD83Dx""#).is_err()); // unpaired high surrogate
}

#[test]
fn numbers_parse() {
    assert_eq!(parse("0").unwrap(), Value::Int(0));
    assert_eq!(parse("-7").unwrap(), Value::Int(-7));
    assert_eq!(parse("1.5").unwrap(), Value::Float(1.5));
    assert_eq!(parse("2e3").unwrap(), Value::Float(2000.0));
    // Integral beyond i64 falls back to f64.
    assert!(matches!(parse("99999999999999999999").unwrap(), Value::Float(_)));
}

#[test]
fn malformed_documents_rejected() {
    for bad in [
        "",
        "{",
        "[1,",
        r#"{"a" 1}"#,
        r#""unterminated"#,
        "tru",
        "1 2",
        "\"raw\u{01}\"",
        r#"{"a":1,}"#,
    ] {
        assert!(parse(bad).is_err(), "should reject: {bad:?}");
    }
}

#[test]
fn object_get_and_accessors() {
    let v = parse(r#"{"a":"x","b":[1,2]}"#).unwrap();
    assert_eq!(v.get("a").and_then(Value::as_str), Some("x"));
    assert_eq!(v.get("b").and_then(Value::as_array).map(<[Value]>::len), Some(2));
    assert!(v.get("missing").is_none());
}

#[test]
fn deep_nesting_and_infinite_numbers_are_refused() {
    assert!(parse(&"[".repeat(1_000_000)).is_err());
    assert!(parse(&format!("{}{}", "[".repeat(128), "]".repeat(128))).is_ok());
    assert!(parse(r#"{"a":"#.repeat(200).as_str()).is_err());
    assert!(parse("1e999").is_err());
    assert!(parse(&"9".repeat(400)).is_err());
    assert_eq!(parse("1e308").unwrap(), Value::Float(1e308));
}
