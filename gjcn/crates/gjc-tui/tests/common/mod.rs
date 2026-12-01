//! 원본(bun)이 만든 기대값 JSON 읽기. 픽스처는 `parity/tui/gen_fixtures.ts`가 만든다.
#![allow(dead_code)]

use serde_json::Value;

pub fn fixture(name: &str) -> Value {
    let path = format!("{}/../../../parity/tui/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{path}: {e}"))
}

pub fn s(v: &Value) -> &str {
    v.as_str().expect("문자열")
}

pub fn n(v: &Value) -> usize {
    v.as_u64().expect("정수") as usize
}

pub fn b(v: &Value) -> bool {
    v.as_bool().expect("불리언")
}

/// 일치 수를 세면서 불일치 첫 몇 건을 보고한다.
#[derive(Default)]
pub struct Tally {
    pub total: usize,
    pub bad: Vec<String>,
}

impl Tally {
    pub fn check<T: PartialEq + std::fmt::Debug>(&mut self, ctx: impl FnOnce() -> String, want: T, got: T) {
        self.total += 1;
        if want != got {
            self.bad.push(format!("{} 기대 {:?} 실제 {:?}", ctx(), want, got));
        }
    }

    pub fn finish(self, label: &str) {
        eprintln!("{label}: {}/{} 일치", self.total - self.bad.len(), self.total);
        assert!(self.bad.is_empty(), "{label} 불일치 {}건, 처음 8건:\n{}", self.bad.len(), self.bad.iter().take(8).cloned().collect::<Vec<_>>().join("\n"));
    }
}
