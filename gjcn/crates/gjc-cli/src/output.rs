//! stdout 소유자. 소비자가 파이프를 닫아(`EPIPE`) 도 종료 코드를 오염시키지 않도록
//! 첫 `BrokenPipe` 이후의 쓰기는 조용히 버린다. (계약 §4.2 "stdout 쓰기 특성")

use std::io::{self, BufWriter, Write};

pub struct Out {
    inner: BufWriter<io::Stdout>,
    closed: bool,
}

impl Out {
    pub fn stdout() -> Self {
        Self { inner: BufWriter::with_capacity(64 * 1024, io::stdout()), closed: false }
    }
    pub fn write(&mut self, s: &str) {
        if !self.closed && self.inner.write_all(s.as_bytes()).is_err() {
            self.closed = true;
        }
    }
    /// 한 줄을 쓰고 바로 내보낸다(스트리밍 소비자용).
    pub fn line(&mut self, s: &str) {
        self.write(s);
        self.write("\n");
        self.flush();
    }
    pub fn flush(&mut self) {
        if !self.closed && self.inner.flush().is_err() {
            self.closed = true;
        }
    }
}
