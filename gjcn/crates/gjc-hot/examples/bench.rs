//! Zig 구현과 순수 Rust(memchr) 기준 구현의 처리량 비교. `cargo run --release -p gjc-hot --example bench`
use std::{hint::black_box, time::Instant};

fn time<T>(reps: usize, mut f: impl FnMut() -> T) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for _ in 0..reps {
            black_box(f());
        }
        best = best.min(t.elapsed().as_secs_f64() / reps as f64);
    }
    best
}

fn main() {
    // 소스 코드와 비슷한 줄 길이 분포의 64 MiB 텍스트.
    let mut text = Vec::with_capacity(64 << 20);
    let mut x = 0x2545F4914F6CDD1Du64;
    while text.len() < 64 << 20 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let len = 10 + (x % 90) as usize;
        text.extend(std::iter::repeat_n(b'a' + (x % 26) as u8, len));
        text.push(b'\n');
    }
    let mib = text.len() as f64 / (1 << 20) as f64;
    // SSE: 평균 150바이트 이벤트가 이어진 4 MiB 버퍼를 끝까지 분해.
    let mut sse = Vec::new();
    while sse.len() < 4 << 20 {
        sse.extend_from_slice(b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello world lorem ipsum\"}}\n\n");
    }
    let sse_mib = sse.len() as f64 / (1 << 20) as f64;
    let needle = b"zzzz-not-present-needle";
    let split = |f: fn(&[u8]) -> Option<(usize, usize)>, buf: &[u8]| {
        let (mut i, mut n) = (0, 0usize);
        while let Some((_, end)) = f(&buf[i..]) {
            i += end;
            n += 1;
        }
        n
    };
    let rows: [(&str, f64, f64, f64); 4] = [
        ("count_newlines", mib, time(5, || gjc_hot::zig::count_newlines(&text)), time(5, || gjc_hot::reference::count_newlines(&text))),
        ("newline_offsets", mib, time(3, || gjc_hot::zig::newline_offsets(&text).len()), time(3, || gjc_hot::reference::newline_offsets(&text).len())),
        ("find(miss)", mib, time(5, || gjc_hot::zig::find(&text, needle)), time(5, || gjc_hot::reference::find(&text, needle))),
        ("sse_event_end", sse_mib, time(20, || split(gjc_hot::zig::sse_event_end, &sse)), time(20, || split(gjc_hot::reference::sse_event_end, &sse))),
    ];
    println!("{:<18}{:>12}{:>12}{:>10}", "함수", "Zig MiB/s", "Rust MiB/s", "Zig/Rust");
    for (name, size, zig, rust) in rows {
        println!("{:<18}{:>12.0}{:>12.0}{:>10.2}", name, size / zig, size / rust, rust / zig);
    }
}
