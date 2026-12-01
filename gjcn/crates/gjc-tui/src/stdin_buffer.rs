//! 표준 입력 버퍼(원본 `packages/tui/src/stdin-buffer.ts`): 조각난 입력을 완전한 이스케이프 시퀀스·붙여넣기로 나눈다.
//!
//! 원본은 EventEmitter와 `setTimeout`을 쓰지만 여기서는 시간을 호출자가 넘기는 상태기계다.
//! `process`/`advance_to`가 낸 이벤트를 `Vec`으로 돌려주고, `next_deadline`으로 다음 타이머 시각(ms)을 알려 준다.
//! JS 문자열의 홀로 선 대리 문자(UTF-16 반쪽)는 Rust `str`에 없으므로 대리 문자 보류 경로는 옮기지 않았다
//! (바이트 입력의 UTF-8 조각은 `Utf8Decoder`가 같은 효과로 이어 붙인다).

const ESC: char = '\x1b';
const BRACKETED_PASTE_START: &str = "\x1b[200~";
const BRACKETED_PASTE_END: &str = "\x1b[201~";
const SGR_QUARANTINE_MAX_BYTES: usize = 256;
const SGR_QUARANTINE_TIMEOUT_MS: u64 = 100;
const PROBE_FRAGMENT_HOLD_MAX_MS: u64 = 500;
const PROBE_FRAGMENT_MAX_BYTES: usize = 256;
const PROBE_ESCAPE_HOLD_MAX_MS: u64 = 150;
const PROBE_REPLY_WINDOW_MS: u64 = 2500;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StdinEvent {
    Data(String),
    Paste(String),
}

/// `process`에 넘기는 입력: 이미 디코드된 문자열 또는 원시 바이트.
#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    Str(&'a str),
    Bytes(&'a [u8]),
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// 터미널 탐침 응답으로만 끝날 수 있는 미완 시퀀스(종결자 없는 OSC, 마지막 바이트 없는 비공개 CSI)인가.
fn is_incomplete_probe_reply_prefix(buffer: &str) -> bool {
    if utf16_len(buffer) > PROBE_FRAGMENT_MAX_BYTES {
        return false;
    }
    if let Some(rest) = buffer.strip_prefix("\x1b]") {
        return !rest.contains(['\x07', '\x1b']);
    }
    if let Some(rest) = buffer.strip_prefix("\x1b[") {
        let rest = rest.strip_prefix('?').unwrap_or(rest);
        return rest.chars().all(|c| c.is_ascii_digit() || c == ';');
    }
    false
}

/// 완결된 SGR 마우스 보고(`\x1b[<숫자;숫자;숫자[Mm]`)인가.
pub fn is_sgr_mouse_sequence(seq: &str) -> bool {
    let Some(rest) = seq.strip_prefix("\x1b[<") else { return false };
    let Some(body) = rest.strip_suffix(['M', 'm']) else { return false };
    let parts: Vec<&str> = body.split(';').collect();
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn is_sgr_mouse_prefix(seq: &str) -> bool {
    seq.starts_with("\x1b[<")
}

fn single_code_point(seq: &str) -> Option<u32> {
    let mut it = seq.chars();
    let c = it.next()?;
    it.next().is_none().then_some(c as u32)
}

fn is_utf8_lead_byte(b: u8) -> bool {
    (0xc2..=0xf4).contains(&b)
}

fn ends_with_incomplete_utf8_sequence(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let mut index = data.len() as isize - 1;
    let mut continuation = 0usize;
    while index >= 0 {
        let b = data[index as usize];
        if !(0x80..=0xbf).contains(&b) {
            break;
        }
        continuation += 1;
        index -= 1;
    }
    if index < 0 {
        return continuation > 0;
    }
    let lead = data[index as usize];
    let expected = match lead {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    };
    expected > 0 && continuation + 1 < expected
}

fn legacy_meta_sequence(byte: u8) -> String {
    format!("\x1b{}", (byte - 128) as char)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Completeness {
    Complete,
    Incomplete,
    NotEscape,
}

fn is_complete_sequence(data: &str) -> Completeness {
    use Completeness::*;
    let Some(after) = data.strip_prefix(ESC) else { return NotEscape };
    if after.is_empty() {
        return Incomplete;
    }
    // macOS Terminal.app의 Option-as-Meta는 ESC를 한 번 더 붙인다: 안쪽 시퀀스에 판단을 맡긴다.
    if after.starts_with(ESC) {
        return is_complete_sequence(after);
    }
    if after.starts_with('[') {
        if after.starts_with("[M") {
            return if utf16_len(data) >= 6 { Complete } else { Incomplete };
        }
        return is_complete_csi(data);
    }
    if after.starts_with(']') {
        return if data.ends_with("\x1b\\") || data.ends_with('\x07') { Complete } else { Incomplete };
    }
    if after.starts_with('P') || after.starts_with('_') {
        return if data.ends_with("\x1b\\") { Complete } else { Incomplete };
    }
    if after.starts_with('O') {
        return if after.chars().count() >= 2 { Complete } else { Incomplete };
    }
    Complete
}

fn is_complete_csi(data: &str) -> Completeness {
    use Completeness::*;
    if utf16_len(data) < 3 {
        return Incomplete;
    }
    let payload = &data[2..];
    let last = payload.chars().last().expect("비어 있지 않음");
    if (0x40..=0x7e).contains(&(last as u32)) {
        if payload.starts_with('<') {
            return if last == 'M' || last == 'm' { Complete } else { Incomplete };
        }
        return Complete;
    }
    Incomplete
}

/// `\x1b[숫자(:숫자*)?(:숫자+)?u` 꼴의 수식어 없는 kitty 출력 글자 코드포인트.
fn parse_unmodified_kitty_printable_codepoint(seq: &str) -> Option<u32> {
    let rest = seq.strip_prefix("\x1b[")?.strip_suffix('u')?;
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let cp_text = &rest[..i];
    // (?::\d*)?(?::\d+)?
    if i < b.len() && b[i] == b':' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && b[i] == b':' {
        let s = i + 1;
        let mut e = s;
        while e < b.len() && b[e].is_ascii_digit() {
            e += 1;
        }
        if e > s {
            i = e;
        }
    }
    if i != b.len() {
        return None;
    }
    let cp = cp_text.bytes().fold(0u64, |a, d| a.saturating_mul(10).saturating_add((d - b'0') as u64));
    (cp >= 32).then_some(cp.min(u32::MAX as u64) as u32)
}

/// ESC가 `remaining` 맨 앞에서 시작한 시퀀스를 이어 갈 수 있는가(OSC/DCS/APC 문자열의 ST 종결자일 때만).
fn continues_as_string_terminator(remaining: &[char], index: usize) -> bool {
    let introducer = remaining.get(1).copied();
    if !matches!(introducer, Some(']' | 'P' | '_')) {
        return false;
    }
    match remaining.get(index + 1) {
        None => true,
        Some(&c) => c == '\\',
    }
}

fn split_resolved_escape_run(buffer: &str) -> Vec<String> {
    if buffer.chars().count() >= 2 && buffer.chars().all(|c| c == ESC) {
        buffer.chars().map(String::from).collect()
    } else {
        vec![buffer.to_string()]
    }
}

struct Extracted {
    sequences: Vec<String>,
    remainder: String,
    escape_run_remainder: usize,
}

fn extract_complete_sequences(buffer: &str, known_escape_run_length: usize) -> Extracted {
    let chars: Vec<char> = buffer.chars().collect();
    let mut sequences: Vec<String> = Vec::new();
    let mut pos = 0usize;
    let collect = |c: &[char]| c.iter().collect::<String>();
    while pos < chars.len() {
        let remaining = &chars[pos..];
        if remaining[0] == ESC {
            let mut run_length = if pos == 0 { known_escape_run_length.max(1) } else { 1 };
            while run_length < remaining.len() && remaining[run_length] == ESC {
                run_length += 1;
            }
            if run_length == remaining.len() {
                let settled = run_length as isize - 2;
                if settled > 0 {
                    for _ in 0..settled {
                        sequences.push(ESC.to_string());
                    }
                    return Extracted { sequences, remainder: collect(&remaining[settled as usize..]), escape_run_remainder: 2 };
                }
                return Extracted { sequences, remainder: collect(remaining), escape_run_remainder: run_length };
            }
            if run_length > 2 {
                for _ in 0..run_length - 2 {
                    sequences.push(ESC.to_string());
                }
                pos += run_length - 2;
                continue;
            }
            let mut seq_end = 1usize;
            let mut done = false;
            while seq_end <= remaining.len() {
                let candidate = collect(&remaining[..seq_end]);
                match is_complete_sequence(&candidate) {
                    Completeness::Complete => {
                        sequences.push(candidate);
                        pos += seq_end;
                        done = true;
                        break;
                    }
                    Completeness::Incomplete => {
                        if remaining.get(seq_end) == Some(&ESC)
                            && seq_end >= 2
                            && !continues_as_string_terminator(remaining, seq_end)
                        {
                            let trailing = &remaining[seq_end..];
                            let all_esc = candidate.chars().all(|c| c == ESC);
                            if all_esc && trailing.len() >= 2 && trailing[0] == ESC && trailing[1] != ESC {
                                // 맨 마지막 ESC만 Meta 접두어로 남기고 나머지는 단독 Escape.
                                for _ in 0..seq_end - 1 {
                                    sequences.push(ESC.to_string());
                                }
                                pos += seq_end - 1;
                                done = true;
                                break;
                            }
                            if all_esc {
                                for _ in 0..seq_end {
                                    sequences.push(ESC.to_string());
                                }
                            } else {
                                sequences.push(candidate);
                            }
                            pos += seq_end;
                            done = true;
                            break;
                        }
                        seq_end += 1;
                    }
                    Completeness::NotEscape => {
                        sequences.push(candidate);
                        pos += seq_end;
                        done = true;
                        break;
                    }
                }
            }
            if !done {
                return Extracted { sequences, remainder: collect(remaining), escape_run_remainder: 0 };
            }
        } else {
            sequences.push(remaining[0].to_string());
            pos += 1;
        }
    }
    Extracted { sequences, remainder: String::new(), escape_run_remainder: 0 }
}

/// node `StringDecoder("utf8")`처럼 조각난 UTF-8을 이어 붙이는 디코더.
#[derive(Default)]
pub struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    pub fn write(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut start = 0usize;
        loop {
            match std::str::from_utf8(&self.pending[start..]) {
                Ok(s) => {
                    out.push_str(s);
                    start = self.pending.len();
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    out.push_str(std::str::from_utf8(&self.pending[start..start + valid]).expect("유효 구간"));
                    start += valid;
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            start += n;
                        }
                        None => break, // 끝의 미완 시퀀스는 다음 쓰기까지 보류
                    }
                }
            }
        }
        self.pending.drain(..start);
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TimerKind {
    Flush,
    SgrEnd,
    LeadMeta,
}

struct Timer {
    id: u64,
    deadline: u64,
    kind: TimerKind,
}

/// 조각난 터미널 입력을 완전한 시퀀스로 나눠 내보낸다. 시각은 호출자가 ms 단위로 넘긴다.
pub struct StdinBuffer {
    buffer: String,
    buffered_escape_run_length: usize,
    timeout: Option<u64>,
    timeout_ms: u64,
    paste_mode: bool,
    paste_buffer: String,
    pending_kitty_printable_codepoint: Option<u32>,
    decoder: Utf8Decoder,
    decoder_has_pending_utf8: bool,
    pending_single_utf8_lead_byte: Option<u8>,
    sgr_quarantine: bool,
    sgr_quarantine_bytes: usize,
    sgr_quarantine_semicolons: u32,
    sgr_quarantine_has_digit: bool,
    probe_hold_started_at: Option<u64>,
    probe_hold_buffer: String,
    probe_reply_window_until: u64,
    now: u64,
    timers: Vec<Timer>,
    next_timer_id: u64,
    out: Vec<StdinEvent>,
}

impl StdinBuffer {
    /// `timeout_ms`: 시퀀스 완성을 기다리는 최대 시간(원본 기본 10ms).
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            buffer: String::new(),
            buffered_escape_run_length: 0,
            timeout: None,
            timeout_ms,
            paste_mode: false,
            paste_buffer: String::new(),
            pending_kitty_printable_codepoint: None,
            decoder: Utf8Decoder::default(),
            decoder_has_pending_utf8: false,
            pending_single_utf8_lead_byte: None,
            sgr_quarantine: false,
            sgr_quarantine_bytes: 0,
            sgr_quarantine_semicolons: 0,
            sgr_quarantine_has_digit: false,
            probe_hold_started_at: None,
            probe_hold_buffer: String::new(),
            probe_reply_window_until: 0,
            now: 0,
            timers: Vec::new(),
            next_timer_id: 1,
            out: Vec::new(),
        }
    }

    fn set_timer(&mut self, ms: u64, kind: TimerKind) -> u64 {
        let id = self.next_timer_id;
        self.next_timer_id += 1;
        self.timers.push(Timer { id, deadline: self.now + ms, kind });
        id
    }

    fn clear_timeout(&mut self) {
        if let Some(id) = self.timeout.take() {
            self.timers.retain(|t| t.id != id);
        }
    }

    fn take_out(&mut self) -> Vec<StdinEvent> {
        std::mem::take(&mut self.out)
    }

    /// 다음 타이머가 울릴 시각(ms). 없으면 `None`.
    pub fn next_deadline(&self) -> Option<u64> {
        self.timers.iter().map(|t| t.deadline).min()
    }

    /// 시각을 `now`까지 흘려 보내며 울린 타이머를 처리한다.
    pub fn advance_to(&mut self, now: u64) -> Vec<StdinEvent> {
        loop {
            let next = self.timers.iter().enumerate().min_by_key(|(_, t)| (t.deadline, t.id)).map(|(i, t)| (i, t.deadline));
            let Some((i, deadline)) = next else { break };
            if deadline > now {
                break;
            }
            let timer = self.timers.remove(i);
            self.now = self.now.max(timer.deadline);
            match timer.kind {
                TimerKind::Flush => self.on_flush_timeout(),
                TimerKind::SgrEnd => self.end_sgr_quarantine(),
                TimerKind::LeadMeta => {
                    if let Some(seq) = self.consume_pending_single_utf8_lead_as_meta() {
                        self.emit_data_sequence(seq);
                    }
                }
            }
        }
        self.now = self.now.max(now);
        self.take_out()
    }

    fn emit_data_sequence(&mut self, sequence: String) {
        let raw = single_code_point(&sequence);
        if raw.is_some() && raw == self.pending_kitty_printable_codepoint {
            self.pending_kitty_printable_codepoint = None;
            return;
        }
        self.pending_kitty_printable_codepoint = parse_unmodified_kitty_printable_codepoint(&sequence);
        self.out.push(StdinEvent::Data(sequence));
    }

    fn consume_pending_single_utf8_lead_as_meta(&mut self) -> Option<String> {
        let byte = self.pending_single_utf8_lead_byte.take()?;
        self.decoder_has_pending_utf8 = false;
        Some(legacy_meta_sequence(byte))
    }

    /// 터미널 탐침을 쓴 직후 부른다: 응답 창 안의 단독 ESC는 키 입력이 아니라 응답 조각일 수 있다.
    pub fn note_probe_issued(&mut self, window_ms: Option<u64>, now: u64) {
        self.now = self.now.max(now);
        self.probe_reply_window_until = self.now + window_ms.unwrap_or(PROBE_REPLY_WINDOW_MS);
    }

    pub fn get_buffer(&self) -> &str {
        &self.buffer
    }

    /// 입력을 먹이고 완성된 이벤트를 돌려준다.
    pub fn process(&mut self, data: Input<'_>, now: u64) -> Vec<StdinEvent> {
        self.now = self.now.max(now);
        self.process_inner(data);
        self.take_out()
    }

    fn process_inner(&mut self, data: Input<'_>) {
        if self.timeout.is_some() && !self.sgr_quarantine {
            self.clear_timeout();
        }
        let mut decoded_from_buffer = false;
        let mut s: String;
        match data {
            Input::Bytes(data) => {
                let mut bytes: Vec<u8> = data.to_vec();
                let had_pending_utf8 = self.decoder_has_pending_utf8 || self.pending_single_utf8_lead_byte.is_some();
                if let Some(lead) = self.pending_single_utf8_lead_byte {
                    let next = data.first().copied();
                    if next.is_some_and(|b| (0x80..=0xbf).contains(&b)) {
                        let mut joined = vec![lead];
                        joined.extend_from_slice(data);
                        bytes = joined;
                        self.pending_single_utf8_lead_byte = None;
                    } else if let Some(meta) = self.consume_pending_single_utf8_lead_as_meta() {
                        self.emit_data_sequence(meta);
                    }
                }
                if bytes.len() == 1 && bytes[0] > 127 && !self.decoder_has_pending_utf8 {
                    let byte = bytes[0];
                    if is_utf8_lead_byte(byte) {
                        self.pending_single_utf8_lead_byte = Some(byte);
                        self.decoder_has_pending_utf8 = true;
                        let id = self.set_timer(self.timeout_ms, TimerKind::LeadMeta);
                        self.timeout = Some(id);
                        return;
                    }
                    s = legacy_meta_sequence(byte);
                } else {
                    s = self.decoder.write(&bytes);
                    decoded_from_buffer = true;
                    let all_cont = bytes.iter().all(|b| (0x80..=0xbf).contains(b));
                    self.decoder_has_pending_utf8 = ends_with_incomplete_utf8_sequence(&bytes)
                        && !(had_pending_utf8 && !s.is_empty() && all_cont);
                }
            }
            Input::Str(text) => {
                if let Some(meta) = self.consume_pending_single_utf8_lead_as_meta() {
                    self.emit_data_sequence(meta);
                }
                s = text.to_string();
            }
        }

        if s.is_empty() && self.buffer.is_empty() {
            if !decoded_from_buffer {
                self.emit_data_sequence(String::new());
            }
            return;
        }

        if self.sgr_quarantine {
            s = self.consume_sgr_quarantine(&s);
            if s.is_empty() {
                return;
            }
        }

        self.buffer.push_str(&s);

        if self.paste_mode {
            let moved = std::mem::take(&mut self.buffer);
            self.paste_buffer.push_str(&moved);
            self.buffered_escape_run_length = 0;
            self.finish_paste_if_ended();
            return;
        }

        let paste_scan_from = self.buffered_escape_run_length.saturating_sub(BRACKETED_PASTE_START.len());
        let found = if paste_scan_from <= self.buffer.len() {
            self.buffer[paste_scan_from..].find(BRACKETED_PASTE_START).map(|i| i + paste_scan_from)
        } else {
            None
        };
        if let Some(start) = found {
            if start > 0 {
                let before = self.buffer[..start].to_string();
                let result = extract_complete_sequences(&before, 0);
                for seq in result.sequences {
                    self.emit_data_sequence(seq);
                }
                if !result.remainder.is_empty() {
                    for seq in split_resolved_escape_run(&result.remainder) {
                        self.emit_data_sequence(seq);
                    }
                }
            }
            self.pending_kitty_printable_codepoint = None;
            let after = self.buffer[start + BRACKETED_PASTE_START.len()..].to_string();
            self.paste_mode = true;
            self.paste_buffer = after;
            self.buffer.clear();
            self.buffered_escape_run_length = 0;
            self.finish_paste_if_ended();
            return;
        }

        let result = extract_complete_sequences(&self.buffer, self.buffered_escape_run_length);
        self.buffer = result.remainder;
        self.buffered_escape_run_length = result.escape_run_remainder;
        for seq in result.sequences {
            if is_sgr_mouse_prefix(&seq) && !is_sgr_mouse_sequence(&seq) {
                continue;
            }
            self.emit_data_sequence(seq);
        }
        if self.buffer.is_empty() {
            self.probe_hold_started_at = None;
        } else {
            let id = self.set_timer(self.timeout_ms, TimerKind::Flush);
            self.timeout = Some(id);
        }
    }

    fn finish_paste_if_ended(&mut self) {
        let Some(end) = self.paste_buffer.find(BRACKETED_PASTE_END) else { return };
        let pasted = self.paste_buffer[..end].to_string();
        let remaining = self.paste_buffer[end + BRACKETED_PASTE_END.len()..].to_string();
        self.paste_mode = false;
        self.paste_buffer.clear();
        self.pending_kitty_printable_codepoint = None;
        self.out.push(StdinEvent::Paste(pasted));
        if !remaining.is_empty() {
            self.process_inner(Input::Str(&remaining));
        }
    }

    fn begin_sgr_quarantine(&mut self) {
        let suffix: String = self.buffer.chars().skip(3).collect();
        let mut semicolons = 0u32;
        let mut has_digit = false;
        for (index, ch) in suffix.char_indices() {
            if ch.is_ascii_digit() {
                has_digit = true;
                continue;
            }
            if ch == ';' && has_digit && semicolons < 2 {
                semicolons += 1;
                has_digit = false;
                continue;
            }
            let remainder = suffix[index..].to_string();
            self.buffer.clear();
            self.buffered_escape_run_length = 0;
            self.pending_kitty_printable_codepoint = None;
            if !remainder.is_empty() {
                self.process_inner(Input::Str(&remainder));
            }
            return;
        }
        self.buffer.clear();
        self.buffered_escape_run_length = 0;
        self.pending_kitty_printable_codepoint = None;
        self.sgr_quarantine = true;
        self.sgr_quarantine_bytes = utf16_len(&suffix);
        self.sgr_quarantine_semicolons = semicolons;
        self.sgr_quarantine_has_digit = has_digit;
        let id = self.set_timer(SGR_QUARANTINE_TIMEOUT_MS, TimerKind::SgrEnd);
        self.timeout = Some(id);
    }

    fn end_sgr_quarantine(&mut self) {
        self.clear_timeout();
        self.sgr_quarantine = false;
        self.sgr_quarantine_bytes = 0;
        self.sgr_quarantine_semicolons = 0;
        self.sgr_quarantine_has_digit = false;
    }

    fn consume_sgr_quarantine(&mut self, data: &str) -> String {
        for (index, ch) in data.char_indices() {
            if self.sgr_quarantine_bytes >= SGR_QUARANTINE_MAX_BYTES {
                let rest = &data[index..];
                let mut resume = index;
                let mut it = rest.char_indices().peekable();
                while let Some(&(i, c)) = it.peek() {
                    if c.is_ascii_digit() || c == ';' {
                        resume = index + i + c.len_utf8();
                        it.next();
                    } else {
                        break;
                    }
                }
                if let Some(&(i, c)) = it.peek()
                    && (c == 'M' || c == 'm')
                {
                    resume = index + i + 1;
                }
                self.end_sgr_quarantine();
                return data[resume..].to_string();
            }
            if ch.is_ascii_digit() {
                self.sgr_quarantine_has_digit = true;
                self.sgr_quarantine_bytes += 1;
                continue;
            }
            if ch == ';' && self.sgr_quarantine_has_digit && self.sgr_quarantine_semicolons < 2 {
                self.sgr_quarantine_semicolons += 1;
                self.sgr_quarantine_has_digit = false;
                self.sgr_quarantine_bytes += 1;
                continue;
            }
            if (ch == 'M' || ch == 'm') && self.sgr_quarantine_semicolons == 2 && self.sgr_quarantine_has_digit {
                self.end_sgr_quarantine();
                return data[index + 1..].to_string();
            }
            self.end_sgr_quarantine();
            return data[index..].to_string();
        }
        String::new()
    }

    fn on_flush_timeout(&mut self) {
        if is_sgr_mouse_prefix(&self.buffer) {
            self.begin_sgr_quarantine();
            return;
        }
        if self.should_hold_probe_fragment() {
            let id = self.set_timer(self.timeout_ms, TimerKind::Flush);
            self.timeout = Some(id);
            return;
        }
        self.probe_hold_started_at = None;
        for seq in self.flush_inner() {
            self.emit_data_sequence(seq);
        }
    }

    fn should_hold_probe_fragment(&mut self) -> bool {
        if self.buffer.is_empty() {
            return false;
        }
        let now = self.now;
        let bare_escape = self.buffer == "\x1b";
        if bare_escape {
            if now >= self.probe_reply_window_until {
                return false;
            }
        } else if !is_incomplete_probe_reply_prefix(&self.buffer) {
            return false;
        }
        if self.probe_hold_started_at.is_none() || self.probe_hold_buffer != self.buffer {
            self.probe_hold_started_at = Some(now);
            self.probe_hold_buffer = self.buffer.clone();
        }
        let limit = if bare_escape { PROBE_ESCAPE_HOLD_MAX_MS } else { PROBE_FRAGMENT_HOLD_MAX_MS };
        now - self.probe_hold_started_at.expect("설정됨") < limit
    }

    /// 남은 버퍼를 강제로 내보낸다(타임아웃 시 호출됨).
    pub fn flush(&mut self) -> Vec<String> {
        self.flush_inner()
    }

    fn flush_inner(&mut self) -> Vec<String> {
        self.clear_timeout();
        if self.sgr_quarantine {
            self.end_sgr_quarantine();
        }
        self.probe_hold_started_at = None;
        let pending_meta = self.consume_pending_single_utf8_lead_as_meta();
        if self.buffer.is_empty() {
            return pending_meta.into_iter().collect();
        }
        if is_sgr_mouse_prefix(&self.buffer) {
            self.buffer.clear();
            self.buffered_escape_run_length = 0;
            self.pending_kitty_printable_codepoint = None;
            return pending_meta.into_iter().collect();
        }
        let flushed = split_resolved_escape_run(&self.buffer);
        let mut sequences: Vec<String> = pending_meta.into_iter().collect();
        sequences.extend(flushed);
        self.buffer.clear();
        self.buffered_escape_run_length = 0;
        self.pending_kitty_printable_codepoint = None;
        sequences
    }

    pub fn clear(&mut self) {
        self.clear_timeout();
        self.buffer.clear();
        self.buffered_escape_run_length = 0;
        self.paste_mode = false;
        self.paste_buffer.clear();
        self.pending_kitty_printable_codepoint = None;
        self.sgr_quarantine = false;
        self.sgr_quarantine_bytes = 0;
        self.sgr_quarantine_semicolons = 0;
        self.sgr_quarantine_has_digit = false;
        self.probe_hold_started_at = None;
        self.decoder = Utf8Decoder::default();
        self.decoder_has_pending_utf8 = false;
        self.pending_single_utf8_lead_byte = None;
    }

    pub fn destroy(&mut self) {
        self.clear();
    }
}
