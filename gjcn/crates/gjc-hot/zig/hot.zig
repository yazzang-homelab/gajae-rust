//! gjc-hot: 바이트 스캔 핫패스. C ABI만 내보내고 할당·입출력을 하지 않는다.
//! 모든 함수는 (ptr, len) 범위 밖을 읽지 않으며 ReleaseSafe로 빌드해 경계 검사를 유지한다.
const std = @import("std");

/// 경계 검사·오버플로 실패 시 스택 추적 기계장치를 끌어오지 않고 즉시 abort한다.
/// (Rust 쪽에서 되감기를 시도하지 않도록 프로세스를 끝낸다.)
pub const panic = std.debug.FullPanic(hotPanic);
fn hotPanic(msg: []const u8, first_trace_addr: ?usize) noreturn {
    _ = first_trace_addr;
    const prefix = "gjc-hot(zig) panic: ";
    _ = std.c.write(2, prefix.ptr, prefix.len);
    _ = std.c.write(2, msg.ptr, msg.len);
    _ = std.c.write(2, "\n", 1);
    std.c.abort();
}

const VLEN = 32;
const Vec = @Vector(VLEN, u8);
const NOT_FOUND = std.math.maxInt(usize);

inline fn maskEq(chunk: Vec, byte: u8) u32 {
    const m: @Vector(VLEN, bool) = chunk == @as(Vec, @splat(byte));
    return @bitCast(m);
}

/// buf[0..len]에서 '\n' 개수를 센다.
export fn gjc_hot_count_newlines(ptr: [*]const u8, len: usize) usize {
    const buf = ptr[0..len];
    var count: usize = 0;
    var i: usize = 0;
    while (i + VLEN <= len) : (i += VLEN) {
        const chunk: Vec = buf[i..][0..VLEN].*;
        count += @popCount(maskEq(chunk, '\n'));
    }
    while (i < len) : (i += 1) {
        if (buf[i] == '\n') count += 1;
    }
    return count;
}

/// '\n' 위치(오프셋)를 out[0..cap]에 채운다. start부터 스캔하고, 채운 개수를 돌려준다.
/// next_out에는 스캔을 멈춘 위치(다음 호출의 start)를 쓴다.
export fn gjc_hot_newline_offsets(
    ptr: [*]const u8,
    len: usize,
    start: usize,
    out: [*]usize,
    cap: usize,
    next_out: *usize,
) usize {
    const buf = ptr[0..len];
    const dst = out[0..cap];
    var n: usize = 0;
    var i: usize = @min(start, len);
    while (i + VLEN <= len and n + VLEN <= cap) : (i += VLEN) {
        const chunk: Vec = buf[i..][0..VLEN].*;
        var m = maskEq(chunk, '\n');
        while (m != 0) {
            const bit: usize = @ctz(m);
            dst[n] = i + bit;
            n += 1;
            m &= m - 1;
        }
    }
    while (i < len and n < cap) : (i += 1) {
        if (buf[i] == '\n') {
            dst[n] = i;
            n += 1;
        }
    }
    next_out.* = i;
    return n;
}

/// SSE 이벤트 경계를 찾는다. 빈 줄("\n\n", "\r\n\r\n", "\r\r", 혼합 포함)로 끝나는
/// 첫 이벤트의 "끝 바로 다음" 오프셋을 돌려준다. 없으면 maxInt(usize).
/// body_end_out에는 종결 빈 줄을 뺀 이벤트 본문 길이를 쓴다.
export fn gjc_hot_sse_event_end(ptr: [*]const u8, len: usize, body_end_out: *usize) usize {
    const buf = ptr[0..len];
    var i: usize = 0;
    while (i < len) {
        // 다음 줄바꿈 문자(\n 또는 \r)까지 건너뛴다.
        while (i + VLEN <= len) {
            const chunk: Vec = buf[i..][0..VLEN].*;
            const m = maskEq(chunk, '\n') | maskEq(chunk, '\r');
            if (m != 0) {
                i += @ctz(m);
                break;
            }
            i += VLEN;
        } else {
            while (i < len and buf[i] != '\n' and buf[i] != '\r') : (i += 1) {}
        }
        if (i >= len) break;
        // buf[i]는 줄 종결자의 시작. 첫 줄 종결자를 소비한다.
        const line_end = i;
        var j = i;
        if (buf[j] == '\r') {
            j += 1;
            if (j >= len) return NOT_FOUND; // "\r" 뒤에 "\n"이 올 수 있어 더 읽어야 한다.
            if (buf[j] == '\n') j += 1;
        } else {
            j += 1;
        }
        if (j >= len) return NOT_FOUND;
        // 바로 이어 두 번째 줄 종결자가 오면 빈 줄 = 이벤트 끝.
        if (buf[j] == '\n') {
            body_end_out.* = line_end;
            return j + 1;
        }
        if (buf[j] == '\r') {
            if (j + 1 >= len) return NOT_FOUND; // "\r\n"인지 "\r"인지 아직 모른다.
            body_end_out.* = line_end;
            return if (buf[j + 1] == '\n') j + 2 else j + 1;
        }
        i = j;
    }
    return NOT_FOUND;
}

/// needle 첫 출현 위치. 없으면 maxInt(usize). 첫 바이트 SIMD 후보 + 검증.
export fn gjc_hot_find(hay_ptr: [*]const u8, hay_len: usize, nee_ptr: [*]const u8, nee_len: usize) usize {
    if (nee_len == 0) return 0;
    if (nee_len > hay_len) return NOT_FOUND;
    const hay = hay_ptr[0..hay_len];
    const nee = nee_ptr[0..nee_len];
    const first = nee[0];
    const last = nee[nee_len - 1];
    const limit = hay_len - nee_len; // 마지막 시작 가능 위치
    var i: usize = 0;
    while (i + VLEN <= limit + 1) {
        const a: Vec = hay[i..][0..VLEN].*;
        const b: Vec = hay[i + nee_len - 1 ..][0..VLEN].*;
        var m = maskEq(a, first) & maskEq(b, last);
        while (m != 0) {
            const pos = i + @ctz(m);
            if (std.mem.eql(u8, hay[pos..][0..nee_len], nee)) return pos;
            m &= m - 1;
        }
        i += VLEN;
    }
    while (i <= limit) : (i += 1) {
        if (hay[i] == first and std.mem.eql(u8, hay[i..][0..nee_len], nee)) return i;
    }
    return NOT_FOUND;
}

/// max 바이트 이하에서 UTF-8 문자 경계에 맞춘 절단 길이.
export fn gjc_hot_utf8_floor(ptr: [*]const u8, len: usize, max: usize) usize {
    if (max >= len) return len;
    const buf = ptr[0..len];
    var i = max;
    while (i > 0 and (buf[i] & 0xC0) == 0x80) : (i -= 1) {}
    return i;
}
