//! Emacs식 kill/yank 링(원본 `packages/tui/src/kill-ring.ts`).
//! 연속 kill은 한 항목으로 합칠 수 있고, yank는 최신 항목, yank-pop은 오래된 항목을 돌려 가며 꺼낸다.

#[derive(Default)]
pub struct KillRing {
    ring: Vec<String>,
}

impl KillRing {
    pub fn new() -> Self {
        Self::default()
    }

    /// 죽인 글을 넣는다. `accumulate`이면 직전 항목에 합친다(`prepend`: 앞쪽 삭제는 앞에, 뒤쪽 삭제는 뒤에 붙인다).
    pub fn push(&mut self, text: &str, prepend: bool, accumulate: bool) {
        if text.is_empty() {
            return;
        }
        if accumulate && !self.ring.is_empty() {
            let last = self.ring.pop().expect("비어 있지 않음");
            self.ring.push(if prepend { format!("{text}{last}") } else { format!("{last}{text}") });
        } else {
            self.ring.push(text.to_string());
        }
    }

    /// 링을 바꾸지 않고 최신 항목을 본다.
    pub fn peek(&self) -> Option<&str> {
        self.ring.last().map(String::as_str)
    }

    /// 마지막 항목을 맨 앞으로 보낸다(yank-pop 순환).
    pub fn rotate(&mut self) {
        if self.ring.len() > 1 {
            let last = self.ring.pop().expect("둘 이상");
            self.ring.insert(0, last);
        }
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    pub fn clear(&mut self) {
        self.ring.clear();
    }
}
