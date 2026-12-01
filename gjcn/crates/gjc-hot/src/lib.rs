//! 바이트 스캔 핫패스. 기본은 순수 Rust(memchr) 구현이다.
//! `zig` 기능을 켜면 같은 계약의 Zig 구현(zig/hot.zig)을 쓴다. 실측(appclone/bench/zig-vs-rust.txt)에서
//! 두 구현의 차이는 ±15% 안팎(find만 1.7배)이고 헤드리스 경로의 병목이 아니어서 기본값에서 뺐다.

#[cfg(feature = "zig")]
pub mod zig {
    //! Zig 구현의 안전한 래퍼. `unsafe`는 이 모듈에만 둔다.

    unsafe extern "C" {
        fn gjc_hot_count_newlines(ptr: *const u8, len: usize) -> usize;
        fn gjc_hot_newline_offsets(ptr: *const u8, len: usize, start: usize, out: *mut usize, cap: usize, next_out: *mut usize) -> usize;
        fn gjc_hot_sse_event_end(ptr: *const u8, len: usize, body_end_out: *mut usize) -> usize;
        fn gjc_hot_find(hay: *const u8, hay_len: usize, nee: *const u8, nee_len: usize) -> usize;
        fn gjc_hot_utf8_floor(ptr: *const u8, len: usize, max: usize) -> usize;
    }

    /// `\n` 개수.
    pub fn count_newlines(buf: &[u8]) -> usize {
        // SAFETY: 유효한 슬라이스의 포인터와 길이를 넘기고 Zig 쪽은 그 범위만 읽는다.
        unsafe { gjc_hot_count_newlines(buf.as_ptr(), buf.len()) }
    }

    /// 모든 `\n` 오프셋.
    pub fn newline_offsets(buf: &[u8]) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        let mut start = 0usize;
        let mut chunk = [0usize; 1024];
        while start < buf.len() {
            let mut next = start;
            // SAFETY: chunk는 1024칸의 쓰기 가능한 버퍼이고 cap으로 그 길이를 넘긴다.
            let n = unsafe { gjc_hot_newline_offsets(buf.as_ptr(), buf.len(), start, chunk.as_mut_ptr(), chunk.len(), &mut next) };
            out.extend_from_slice(&chunk[..n]);
            if next <= start {
                break;
            }
            start = next;
        }
        out
    }

    /// SSE 이벤트 경계. `Some((본문 길이, 소비 길이))`.
    pub fn sse_event_end(buf: &[u8]) -> Option<(usize, usize)> {
        let mut body_end = 0usize;
        // SAFETY: 슬라이스 범위만 읽고 body_end에 한 번 쓴다.
        let end = unsafe { gjc_hot_sse_event_end(buf.as_ptr(), buf.len(), &mut body_end) };
        (end != usize::MAX).then_some((body_end, end))
    }

    /// 부분 문자열 첫 위치.
    pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        // SAFETY: 두 슬라이스 모두 유효 범위만 읽는다.
        let pos = unsafe { gjc_hot_find(hay.as_ptr(), hay.len(), needle.as_ptr(), needle.len()) };
        (pos != usize::MAX).then_some(pos)
    }

    /// `max` 바이트 이하의 UTF-8 경계.
    pub fn utf8_floor(s: &str, max: usize) -> usize {
        // SAFETY: 슬라이스 범위만 읽는다.
        unsafe { gjc_hot_utf8_floor(s.as_ptr(), s.len(), max) }
    }
}

#[cfg(feature = "zig")]
pub use zig::{count_newlines, find, newline_offsets, sse_event_end, utf8_floor};
#[cfg(not(feature = "zig"))]
pub use reference::{count_newlines, find, newline_offsets, sse_event_end, utf8_floor};

/// 순수 Rust 구현(기본).
pub mod reference {
    pub fn count_newlines(buf: &[u8]) -> usize {
        memchr::memchr_iter(b'\n', buf).count()
    }
    pub fn newline_offsets(buf: &[u8]) -> Vec<usize> {
        memchr::memchr_iter(b'\n', buf).collect()
    }
    pub fn sse_event_end(buf: &[u8]) -> Option<(usize, usize)> {
        let mut i = 0;
        while let Some(off) = memchr::memchr2(b'\n', b'\r', &buf[i..]) {
            let line_end = i + off;
            let mut j = line_end;
            if buf[j] == b'\r' {
                j += 1;
                if j >= buf.len() {
                    return None;
                }
                if buf[j] == b'\n' {
                    j += 1;
                }
            } else {
                j += 1;
            }
            if j >= buf.len() {
                return None;
            }
            match buf[j] {
                b'\n' => return Some((line_end, j + 1)),
                b'\r' => {
                    if j + 1 >= buf.len() {
                        return None;
                    }
                    return Some((line_end, if buf[j + 1] == b'\n' { j + 2 } else { j + 1 }));
                }
                _ => i = j,
            }
        }
        None
    }
    pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        memchr::memmem::find(hay, needle)
    }
    pub fn utf8_floor(s: &str, max: usize) -> usize {
        if max >= s.len() {
            return s.len();
        }
        let mut i = max;
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 외부 의존 없는 결정적 난수(xorshift).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn bytes(&mut self, len: usize, alphabet: &[u8]) -> Vec<u8> {
            (0..len).map(|_| alphabet[(self.next() % alphabet.len() as u64) as usize]).collect()
        }
    }

    #[test]
    fn sse_boundaries() {
        assert_eq!(sse_event_end(b"data: a\n\nrest"), Some((7, 9)));
        assert_eq!(sse_event_end(b"data: a\r\n\r\nrest"), Some((7, 11)));
        assert_eq!(sse_event_end(b"data: a\r\rrest"), Some((7, 9)));
        assert_eq!(sse_event_end(b"a\nb\n\n"), Some((3, 5)));
        assert_eq!(sse_event_end(b"data: a\n"), None);
        assert_eq!(sse_event_end(b"data: a\r\n\r"), None, "\\r 뒤 \\n 여부를 알 수 없으면 더 기다린다");
        assert_eq!(sse_event_end(b""), None);
        assert_eq!(sse_event_end(b"\n\n"), Some((0, 2)));
    }

    #[test]
    #[cfg(feature = "zig")]
    fn differential_against_reference() {
        use zig::{count_newlines, find, newline_offsets, sse_event_end};
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for round in 0..20_000 {
            let len = (rng.next() % 200) as usize;
            let buf = rng.bytes(len, b"ab\n\r: ");
            assert_eq!(count_newlines(&buf), reference::count_newlines(&buf), "round {round}");
            assert_eq!(newline_offsets(&buf), reference::newline_offsets(&buf), "round {round}");
            assert_eq!(sse_event_end(&buf), reference::sse_event_end(&buf), "round {round} {buf:?}");
            let nlen = (rng.next() % 5) as usize;
            let needle = rng.bytes(nlen, b"ab\n");
            assert_eq!(find(&buf, &needle), reference::find(&buf, &needle), "round {round} {buf:?} {needle:?}");
        }
    }

    #[test]
    fn large_inputs() {
        let mut rng = Rng(42);
        let buf = rng.bytes(1 << 20, b"abcdefgh\n");
        assert_eq!(newline_offsets(&buf), reference::newline_offsets(&buf));
        let mut hay = vec![b'x'; 100_000];
        hay.extend_from_slice(b"needle");
        assert_eq!(find(&hay, b"needle"), Some(100_000));
        assert_eq!(find(&hay, b"needlf"), None);
        assert_eq!(find(b"abc", b""), Some(0));
        assert_eq!(find(b"ab", b"abc"), None);
    }

    #[test]
    fn utf8_floor_boundaries() {
        let s = "가나다abc";
        for max in 0..=s.len() + 2 {
            let got = utf8_floor(s, max);
            assert_eq!(got, reference::utf8_floor(s, max));
            assert!(s.is_char_boundary(got));
        }
    }
}
