//! `application/vnd.amazon.eventstream` 해석기. 원본 `packages/ai/src/providers/aws-eventstream.ts`를 옮긴 것이다.
//!
//! 프레임: 전체 길이(u32) · 헤더 길이(u32) · 프렐류드 CRC(u32) · 헤더 · 페이로드 · 메시지 CRC(u32). 모두 빅엔디언, CRC32(IEEE).

const PRELUDE_LEN: usize = 8;
const MESSAGE_CRC_LEN: usize = 4;
const HEADER_BLOCK_OFFSET: usize = PRELUDE_LEN + 4;
const MIN_MESSAGE_LEN: usize = HEADER_BLOCK_OFFSET + MESSAGE_CRC_LEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStreamMessage {
    /// 이름은 대소문자를 바꾸지 않는다(`:event-type` 그대로). 값은 원본처럼 문자열로 본다.
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
}

impl EventStreamMessage {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

pub fn crc32(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// 완전히 모인 프레임 하나를 푼다. 길이나 CRC가 틀리면 오류.
pub fn decode_message(frame: &[u8]) -> Result<EventStreamMessage, String> {
    if frame.len() < MIN_MESSAGE_LEN {
        return Err("eventstream: frame too short".into());
    }
    let total = be_u32(&frame[0..4]) as usize;
    if total != frame.len() {
        return Err(format!("eventstream: framed length {total} != buffer {}", frame.len()));
    }
    let headers_len = be_u32(&frame[4..8]) as usize;
    let prelude_crc = be_u32(&frame[8..12]);
    if crc32(&frame[..PRELUDE_LEN]) != prelude_crc {
        return Err("eventstream: prelude CRC mismatch".into());
    }
    let msg_crc = be_u32(&frame[total - MESSAGE_CRC_LEN..total]);
    if crc32(&frame[..total - MESSAGE_CRC_LEN]) != msg_crc {
        return Err("eventstream: message CRC mismatch".into());
    }
    let headers_end = HEADER_BLOCK_OFFSET.checked_add(headers_len).filter(|e| *e <= total - MESSAGE_CRC_LEN);
    let Some(headers_end) = headers_end else {
        return Err("The offset is outside the bounds of the DataView".into());
    };
    let headers = parse_headers(&frame[HEADER_BLOCK_OFFSET..headers_end])?;
    Ok(EventStreamMessage { headers, payload: frame[headers_end..total - MESSAGE_CRC_LEN].to_vec() })
}

fn out_of_bounds() -> String {
    "Offset is outside the bounds of the DataView".to_string()
}

fn parse_headers(buf: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut p = 0usize;
    let take = |p: &mut usize, n: usize| -> Result<&[u8], String> {
        let s = buf.get(*p..*p + n).ok_or_else(out_of_bounds)?;
        *p += n;
        Ok(s)
    };
    while p < buf.len() {
        let name_len = usize::from(take(&mut p, 1)?[0]);
        let name = String::from_utf8_lossy(take(&mut p, name_len)?).into_owned();
        let ty = take(&mut p, 1)?[0];
        let value = match ty {
            0 => "true".to_string(),
            1 => "false".to_string(),
            2 => i8::from_be_bytes([take(&mut p, 1)?[0]]).to_string(),
            3 => {
                let b = take(&mut p, 2)?;
                i16::from_be_bytes([b[0], b[1]]).to_string()
            }
            4 => {
                let b = take(&mut p, 4)?;
                i32::from_be_bytes([b[0], b[1], b[2], b[3]]).to_string()
            }
            5 => {
                let b = take(&mut p, 8)?;
                i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]).to_string()
            }
            6 | 7 => {
                let l = take(&mut p, 2)?;
                let len = usize::from(u16::from_be_bytes([l[0], l[1]]));
                let bytes = take(&mut p, len)?;
                if ty == 6 { base64_encode(bytes) } else { String::from_utf8_lossy(bytes).into_owned() }
            }
            8 => {
                let b = take(&mut p, 8)?;
                let ms = i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                iso_timestamp(ms)
            }
            9 => {
                let u = take(&mut p, 16)?;
                let hex = crate::aws_sigv4::to_hex(u);
                format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
            }
            other => return Err(format!("eventstream: unknown header value type {other}")),
        };
        // JS 객체의 대입처럼 같은 이름은 뒤의 값이 이긴다.
        if let Some(slot) = out.iter_mut().find(|(k, _)| *k == name) {
            slot.1 = value;
        } else {
            out.push((name, value));
        }
    }
    Ok(out)
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(char::from(T[(n >> 18) as usize & 63]));
        out.push(char::from(T[(n >> 12) as usize & 63]));
        out.push(if chunk.len() > 1 { char::from(T[(n >> 6) as usize & 63]) } else { '=' });
        out.push(if chunk.len() > 2 { char::from(T[n as usize & 63]) } else { '=' });
    }
    out
}

/// JS `new Date(ms).toISOString()`.
pub(crate) fn iso_timestamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (long, _) = crate::aws_sigv4::format_amz_date(u64::try_from(secs).unwrap_or(0));
    // `YYYYMMDDTHHMMSSZ` → `YYYY-MM-DDTHH:MM:SS.mmmZ`
    format!("{}-{}-{}T{}:{}:{}.{millis:03}Z", &long[0..4], &long[4..6], &long[6..8], &long[9..11], &long[11..13], &long[13..15])
}

/// 청크 경계와 무관하게 프레임을 모아 푸는 해석기. 한 청크에 여러 메시지가 있어도, 한 메시지가 여러 청크에 걸려도 된다.
#[derive(Debug, Default)]
pub struct EventStreamDecoder {
    buf: Vec<u8>,
}

impl EventStreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// 청크를 먹이고, 완성된 메시지들을 차례로 돌려준다. 오류가 나면 그 앞까지의 메시지와 오류를 함께 돌려준다
    /// (원본은 제너레이터라 앞선 메시지는 이미 소비됐다).
    pub fn push(&mut self, chunk: &[u8]) -> (Vec<EventStreamMessage>, Option<String>) {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut offset = 0usize;
        let mut error = None;
        while self.buf.len() - offset >= 4 {
            let total = be_u32(&self.buf[offset..offset + 4]) as usize;
            if total < MIN_MESSAGE_LEN {
                error = Some(format!("eventstream: total length {total} below minimum"));
                break;
            }
            if self.buf.len() - offset < total {
                break;
            }
            match decode_message(&self.buf[offset..offset + total]) {
                Ok(m) => out.push(m),
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
            offset += total;
        }
        self.buf.drain(..offset);
        (out, error)
    }

    /// 스트림이 끝났을 때. 남은 바이트가 있으면 잘린 메시지다.
    pub fn finish(&self) -> Result<(), String> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(format!("eventstream: truncated message at end of stream ({} trailing bytes)", self.buf.len()))
        }
    }
}

#[cfg(test)]
pub(crate) fn encode_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut hb = Vec::new();
    for (k, v) in headers {
        hb.push(k.len() as u8);
        hb.extend_from_slice(k.as_bytes());
        hb.push(7);
        hb.extend_from_slice(&(v.len() as u16).to_be_bytes());
        hb.extend_from_slice(v.as_bytes());
    }
    let total = (HEADER_BLOCK_OFFSET + hb.len() + payload.len() + MESSAGE_CRC_LEN) as u32;
    let mut f = Vec::new();
    f.extend_from_slice(&total.to_be_bytes());
    f.extend_from_slice(&(hb.len() as u32).to_be_bytes());
    let pc = crc32(&f);
    f.extend_from_slice(&pc.to_be_bytes());
    f.extend_from_slice(&hb);
    f.extend_from_slice(payload);
    let mc = crc32(&f);
    f.extend_from_slice(&mc.to_be_bytes());
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32는_표준_시험값과_같다() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn 프레임_하나를_푼다() {
        let f = encode_frame(&[(":message-type", "event"), (":event-type", "contentBlockDelta")], br#"{"a":1}"#);
        let m = decode_message(&f).unwrap();
        assert_eq!(m.header(":event-type"), Some("contentBlockDelta"));
        assert_eq!(m.header(":message-type"), Some("event"));
        assert_eq!(m.payload, br#"{"a":1}"#);
    }

    #[test]
    fn crc가_틀리면_거절한다() {
        let mut f = encode_frame(&[(":event-type", "x")], b"{}");
        let last = f.len() - 1;
        f[last] ^= 1;
        assert_eq!(decode_message(&f).unwrap_err(), "eventstream: message CRC mismatch");
        let mut g = encode_frame(&[(":event-type", "x")], b"{}");
        g[9] ^= 1;
        assert_eq!(decode_message(&g).unwrap_err(), "eventstream: prelude CRC mismatch");
        let g2 = encode_frame(&[(":event-type", "x")], b"{}");
        assert_eq!(decode_message(&g2[..g2.len() - 1]).unwrap_err(), format!("eventstream: framed length {} != buffer {}", g2.len(), g2.len() - 1));
    }

    #[test]
    fn 청크_경계와_무관하게_모은다() {
        let a = encode_frame(&[(":event-type", "a")], b"{}");
        let b = encode_frame(&[(":event-type", "b")], b"{\"x\":2}");
        let all: Vec<u8> = a.iter().chain(b.iter()).copied().collect();
        let mut d = EventStreamDecoder::new();
        let mut got = Vec::new();
        for byte in &all {
            let (m, e) = d.push(std::slice::from_ref(byte));
            assert!(e.is_none());
            got.extend(m);
        }
        assert_eq!(got.iter().map(|m| m.header(":event-type").unwrap_or("")).collect::<Vec<_>>(), ["a", "b"]);
        assert!(d.finish().is_ok());
        let mut d2 = EventStreamDecoder::new();
        let (m, e) = d2.push(&all);
        assert_eq!((m.len(), e), (2, None));
        let mut d3 = EventStreamDecoder::new();
        d3.push(&a[..5]);
        assert_eq!(d3.finish().unwrap_err(), "eventstream: truncated message at end of stream (5 trailing bytes)");
    }

    #[test]
    fn 앞선_메시지는_오류_앞에서_돌려준다() {
        let a = encode_frame(&[(":event-type", "a")], b"{}");
        let mut bad = encode_frame(&[(":event-type", "b")], b"{}");
        let l = bad.len() - 1;
        bad[l] ^= 0xff;
        let all: Vec<u8> = a.iter().chain(bad.iter()).copied().collect();
        let (m, e) = EventStreamDecoder::new().push(&all);
        assert_eq!(m.len(), 1);
        assert_eq!(e.as_deref(), Some("eventstream: message CRC mismatch"));
        let (m, e) = EventStreamDecoder::new().push(&[0, 0, 0, 5]);
        assert!(m.is_empty());
        assert_eq!(e.as_deref(), Some("eventstream: total length 5 below minimum"));
    }

    #[test]
    fn 헤더_값_형식() {
        let mut hb = Vec::new();
        let mut put = |name: &str, ty: u8, v: &[u8]| {
            hb.push(name.len() as u8);
            hb.extend_from_slice(name.as_bytes());
            hb.push(ty);
            hb.extend_from_slice(v);
        };
        put("t", 0, &[]);
        put("f", 1, &[]);
        put("b", 2, &[0xff]);
        put("s", 3, &[0xff, 0xfe]);
        put("i", 4, &[0, 0, 1, 0]);
        put("l", 5, &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        put("ba", 6, &[0, 3, 1, 2, 3]);
        put("ts", 8, &1_440_938_160_123i64.to_be_bytes());
        put("u", 9, &[0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let h = parse_headers(&hb).unwrap();
        let get = |n: &str| h.iter().find(|(k, _)| k == n).unwrap().1.clone();
        assert_eq!(get("t"), "true");
        assert_eq!(get("f"), "false");
        assert_eq!(get("b"), "-1");
        assert_eq!(get("s"), "-2");
        assert_eq!(get("i"), "256");
        assert_eq!(get("l"), "-1");
        assert_eq!(get("ba"), "AQID");
        assert_eq!(get("ts"), "2015-08-30T12:36:00.123Z");
        assert_eq!(get("u"), "12345678-9abc-def0-1122-334455667788");
        assert_eq!(parse_headers(&[1, b'x', 99]).unwrap_err(), "eventstream: unknown header value type 99");
    }
}
