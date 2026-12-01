//! JS 값 표기. 체크섬은 `JSON.stringify`한 바이트의 sha256이므로 키 순서·숫자 서식이 JS와 같아야 한다.

use serde_json::Value;

/// 최단 왕복 십진 자릿수와 10진 지수. Rust의 `{:e}`는 정확히 중간인 동률에서 올림을 고르지만 ECMAScript는 짝수 쪽을 고른다
/// (`Number::toString`, 예: 1794375766196.53125는 `…5312`). 동률이면 짝수 자리를 쓴다.
fn shortest_digits(n: f64) -> (String, i32) {
    let sci = format!("{n:e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let e: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len();
    let last_odd = digits.as_bytes().last().is_some_and(|b| (b - b'0') % 2 == 1);
    if k < 2 || !last_odd {
        return (digits, e);
    }
    // 정확한 값을 k+6자리로 찍어 `<앞 k자리>5000…`이면 두 후보의 한가운데다.
    let exact = format!("{:.*e}", k + 5, n);
    let exact_digits: String = exact.split('e').next().unwrap_or("").chars().filter(|c| *c != '.').collect();
    if exact_digits.len() == k + 6 && exact_digits.as_bytes()[k] == b'5' && exact_digits[k + 1..].bytes().all(|b| b == b'0') {
        let lower = &exact_digits[..k];
        let candidate = format!("{}.{}e{}", &lower[..1], &lower[1..], e);
        if candidate.parse::<f64>().is_ok_and(|v| v == n) && lower.parse::<u128>().is_ok_and(|l| digits.parse::<u128>().is_ok_and(|d| d == l + 1)) {
            return (lower.to_string(), e);
        }
    }
    (digits, e)
}

/// JS `String(number)`.
pub fn js_number(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    if !n.is_finite() {
        return if n.is_nan() { "NaN".into() } else if n > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let sign = if n < 0.0 { "-" } else { "" };
    let (digits, e) = shortest_digits(n.abs());
    let k = digits.len() as i32;
    let body = if (0..21).contains(&e) {
        if k <= e + 1 { format!("{digits}{}", "0".repeat((e + 1 - k) as usize)) } else { format!("{}.{}", &digits[..(e + 1) as usize], &digits[(e + 1) as usize..]) }
    } else if (-6..0).contains(&e) {
        format!("0.{}{digits}", "0".repeat((-e - 1) as usize))
    } else {
        let sign_e = if e < 0 { "-" } else { "+" };
        if k == 1 { format!("{digits}e{sign_e}{}", e.abs()) } else { format!("{}.{}e{sign_e}{}", &digits[..1], &digits[1..], e.abs()) }
    };
    format!("{sign}{body}")
}

/// 2^53 이하의 정수는 그대로 쓰고, 그 밖의 정수는 JS number(f64)로 읽은 값처럼 쓴다.
fn number_text(n: &serde_json::Number) -> String {
    const SAFE: u64 = 9_007_199_254_740_992;
    if let Some(i) = n.as_i64()
        && i.unsigned_abs() <= SAFE
    {
        return i.to_string();
    }
    if let Some(u) = n.as_u64()
        && u <= SAFE
    {
        return u.to_string();
    }
    js_number(n.as_f64().unwrap_or(0.0))
}

/// JS `JSON.stringify(value, null, indent)`(`indent`가 `None`이면 한 줄).
pub fn js_json(value: &Value, indent: Option<usize>) -> String {
    fn newline(indent: Option<usize>, depth: usize, out: &mut String) {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * depth));
        }
    }
    fn go(v: &Value, indent: Option<usize>, depth: usize, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&number_text(n)),
            Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_default()),
            Value::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(indent, depth + 1, out);
                    go(item, indent, depth + 1, out);
                }
                newline(indent, depth, out);
                out.push(']');
            }
            Value::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (k, item)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(indent, depth + 1, out);
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push(':');
                    if indent.is_some() {
                        out.push(' ');
                    }
                    go(item, indent, depth + 1, out);
                }
                newline(indent, depth, out);
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    go(value, indent, 0, &mut out);
    out
}

/// JS `encodeURIComponent`: 영숫자와 `-_.!~*'()`만 그대로 두고 나머지는 UTF-8 바이트를 `%XX`(대문자)로 쓴다.
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    #[allow(clippy::excessive_precision)]
    fn js_number_formats() {
        assert_eq!(js_number(0.0), "0");
        assert_eq!(js_number(-0.0), "0");
        assert_eq!(js_number(1.0), "1");
        assert_eq!(js_number(1795149336910.0), "1795149336910");
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1.5e-7), "1.5e-7");
        assert_eq!(js_number(0.000001), "0.000001");
        assert_eq!(js_number(123456789012345680000.0), "123456789012345680000");
        assert_eq!(js_number(-12.5), "-12.5");
        // 정확히 …53125인 동률은 짝수 쪽(원본 JS 출력과 같다).
        assert_eq!(js_number(1794375766196.53125), "1794375766196.5312");
        assert_eq!(js_number(0.1), "0.1");
        assert_eq!(js_number(5e-324), "5e-324");
    }

    #[test]
    fn json_keeps_key_order_and_number_form() {
        let v: Value = serde_json::from_str(r#"{"b":1.0,"a":2.50,"c":[1e3,"x\n"],"d":null,"e":12345678901234567890}"#).unwrap();
        assert_eq!(js_json(&v, None), r#"{"b":1,"a":2.5,"c":[1000,"x\n"],"d":null,"e":12345678901234567000}"#);
        assert_eq!(js_json(&json!({"k": {}, "l": []}), None), r#"{"k":{},"l":[]}"#);
        assert_eq!(js_json(&json!({"a": [1]}), Some(2)), "{\n  \"a\": [\n    1\n  ]\n}");
    }
}
