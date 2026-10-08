//! Edge cases answered by PostgreSQL 18.6 (`postgres:18.6`), and for the
//! MySQL aliases by MySQL 9.7 (`mysql:9`), one query each; the expected
//! value is what that server printed.

use crate::{Scalar, ScalarError, binop, cmp_op, eval, parse_interval, parse_timestamp};

fn t(s: &str) -> Scalar {
    Scalar::Text(s.to_string())
}

fn txt(v: Result<Scalar, ScalarError>) -> String {
    match v.unwrap() {
        Scalar::Text(s) => s,
        other => panic!("expected text, got {other:?}"),
    }
}

#[test]
fn an_empty_match_keeps_the_character_it_stands_before() {
    for (text, pat, flags, want) in [
        ("abc", "x*", "g", "-a-b-c-"),
        ("abc", "x*", "", "-abc"),
        ("abc", "b*", "g", "-a--c-"),
        ("abc", "", "g", "-a-b-c-"),
        ("aXXb", "X*", "g", "-a--b-"),
        ("", "x*", "g", "-"),
    ] {
        let got = txt(eval("regexp_replace", &[t(text), t(pat), t("-"), t(flags)]));
        assert_eq!(got, want, "regexp_replace('{text}', '{pat}', '-', '{flags}')");
    }
}

#[test]
fn a_split_ignores_empty_matches_at_the_ends_and_after_a_split() {
    for (text, pat, want) in [
        ("abc", "x*", "{a,b,c}"),
        ("abc", "b*", "{a,c}"),
        ("abc", "", "{a,b,c}"),
        ("", "x*", r#"{""}"#),
        ("abc", "a", r#"{"",bc}"#),
        ("abc", "c", r#"{ab,""}"#),
        ("a,,b", ",", r#"{a,"",b}"#),
        ("aXbX", "X*", r#"{a,b,""}"#),
    ] {
        let got = txt(eval("regexp_split_to_array", &[t(text), t(pat)]));
        assert_eq!(got, want, "regexp_split_to_array('{text}', '{pat}')");
    }
}

fn out_of_range(v: Result<Scalar, ScalarError>) -> &'static str {
    match v {
        Err(ScalarError::Domain { what, .. }) => what,
        other => panic!("expected a domain error, got {other:?}"),
    }
}

#[test]
fn integer_division_that_overflows_is_an_error() {
    // select (-9223372036854775808)::bigint / (-1)::bigint
    let got = binop('/', &Scalar::Int(i64::MIN), &Scalar::Int(-1));
    assert_eq!(out_of_range(got), "bigint out of range");
}

#[test]
fn nan_equals_only_nan_and_sorts_after_every_number() {
    // select 'NaN'::float8 = 1.0, 'NaN' = 'NaN', 'NaN' > 1e308, '-Infinity' < 'NaN'
    let (nan, f) = (Scalar::Float(f64::NAN), Scalar::Float);
    let cmp = |op, a: &Scalar, b: &Scalar| cmp_op(op, a, b).unwrap();
    assert_eq!(cmp("=", &nan, &f(1.0)), Scalar::Bool(false));
    assert_eq!(cmp("=", &nan, &nan), Scalar::Bool(true));
    assert_eq!(cmp(">", &nan, &f(1e308)), Scalar::Bool(true));
    assert_eq!(cmp("<", &f(f64::NEG_INFINITY), &nan), Scalar::Bool(true));
    assert_eq!(cmp(">", &nan, &Scalar::Int(i64::MAX)), Scalar::Bool(true));
    assert_eq!(cmp("=", &f(-0.0), &f(0.0)), Scalar::Bool(true));
}

#[test]
fn calendar_arithmetic_past_the_range_is_an_error() {
    // PG: date out of range / timestamp out of range; kevy's range ends
    // where a timestamp's microseconds leave an i64
    let last_day = i64::MAX / 86_400_000_000;
    assert_eq!(
        out_of_range(binop('+', &Scalar::Date(last_day), &Scalar::Int(1))),
        "date out of range"
    );
    assert_eq!(
        out_of_range(binop('-', &Scalar::Date(-last_day), &Scalar::Int(1))),
        "date out of range"
    );
    let day = Scalar::Interval { months: 0, days: 1, micros: 0 };
    let late = Scalar::Timestamp(i64::MAX - 1);
    assert_eq!(out_of_range(binop('+', &late, &day)), "timestamp out of range");
    let far = Scalar::Interval { months: i64::MAX, days: 0, micros: 0 };
    assert_eq!(out_of_range(binop('+', &Scalar::Timestamp(0), &far)), "timestamp out of range");
    let neg = Scalar::Interval { months: i64::MIN, days: 0, micros: 0 };
    assert_eq!(out_of_range(binop('-', &Scalar::Timestamp(0), &neg)), "timestamp out of range");
    let early = Scalar::Timestamp(i64::MIN);
    assert_eq!(out_of_range(binop('-', &late, &early)), "interval out of range");
    let huge = Scalar::Interval { months: 0, days: i64::MAX, micros: 0 };
    assert_eq!(out_of_range(binop('+', &huge, &day)), "interval out of range");
    // in range still answers
    assert_eq!(binop('+', &Scalar::Date(0), &Scalar::Int(1)).unwrap(), Scalar::Date(1));
}

#[test]
fn an_interval_field_too_large_is_refused() {
    // select interval '9223372036854775807 years' — interval field value out of range
    assert_eq!(parse_interval("9223372036854775807 years"), None);
    assert_eq!(parse_interval("9223372036854775807 hours"), None);
    assert_eq!(parse_interval("1 day 9223372036854775807 days"), None);
    assert_eq!(parse_interval("2 hours"), Some((0, 0, 7_200_000_000)));
}

#[test]
fn a_signed_time_of_day_is_not_read_as_a_negative_hour() {
    // PG reads `-5:00:00` after a date as a zone offset (and gives
    // 2024-01-01 00:00:00); this parser takes no zones, so it refuses
    // rather than answer 2023-12-31 19:00:00
    assert_eq!(parse_timestamp("2024-01-01 -5:00:00"), None);
    assert_eq!(parse_timestamp("2024-01-01 +5:00:00"), None);
    assert_eq!(parse_timestamp("2024-01-01 05:-1:00"), None);
    assert!(parse_timestamp("2024-01-01 5:00:00").is_some());
}

#[test]
fn unix_time_outside_mysqls_range() {
    // from_unixtime(-1) and from_unixtime(32536771200) are NULL;
    // unix_timestamp of a time before 1970 or after 3001-01-18 23:59:59 is 0
    let last = 32_536_771_199;
    assert_eq!(eval("from_unixtime", &[Scalar::Int(-1)]).unwrap(), Scalar::Null);
    assert_eq!(eval("from_unixtime", &[Scalar::Int(last + 1)]).unwrap(), Scalar::Null);
    assert_eq!(eval("from_unixtime", &[Scalar::Int(i64::MAX)]).unwrap(), Scalar::Null);
    assert_eq!(eval("from_unixtime", &[Scalar::Int(-1), t("%Y")]).unwrap(), Scalar::Null);
    assert_eq!(
        eval("from_unixtime", &[Scalar::Int(last)]).unwrap(),
        Scalar::Timestamp(last * 1_000_000)
    );
    let unix = |v| eval("unix_timestamp", &[v]).unwrap();
    assert_eq!(unix(Scalar::Timestamp(-1_000_000)), Scalar::Int(0));
    assert_eq!(unix(Scalar::Timestamp((last + 1) * 1_000_000)), Scalar::Int(0));
    assert_eq!(unix(Scalar::Timestamp(last * 1_000_000)), Scalar::Int(last));
    assert_eq!(unix(Scalar::Date(-3653)), Scalar::Int(0));
    assert_eq!(unix(Scalar::Date(i64::MAX)), Scalar::Int(0));
}

#[test]
fn a_result_past_pgs_allocation_limit_is_refused() {
    // repeat('ab', 536870910) and lpad('a', 268435455): requested length too large
    let too_large = |v| out_of_range(v) == "requested length too large";
    assert!(too_large(eval("repeat", &[t("ab"), Scalar::Int(536_870_910)])));
    assert!(too_large(eval("repeat", &[t("ab"), Scalar::Int(i64::MAX)])));
    assert!(too_large(eval("lpad", &[t("a"), Scalar::Int(268_435_455)])));
    assert!(too_large(eval("rpad", &[t("a"), Scalar::Int(i64::MAX), t("x")])));
    // select length(lpad('a', 268435455, '')) = 1: nothing to pad with
    assert_eq!(txt(eval("lpad", &[t("a"), Scalar::Int(268_435_455), t("")])), "a");
    assert_eq!(txt(eval("repeat", &[t("ab"), Scalar::Int(-3)])), "");
    assert_eq!(txt(eval("lpad", &[t("abc"), Scalar::Int(2)])), "ab");
}
