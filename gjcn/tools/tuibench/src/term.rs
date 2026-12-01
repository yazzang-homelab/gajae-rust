//! PTY + VT 에뮬레이터. 읽기 스레드가 바이트마다 도착 시각을 찍고, 주 스레드가 화면 격자에 반영한다.
//! 대상이 보내는 터미널 질의(장치 속성, 커서 위치, 색상, 모드, 창 크기)에는 실제 터미널처럼 답한다.

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

const FRAME_END: &[u8] = b"\x1b[?2026l";

pub struct Term {
    parser: vt100::Parser,
    writer: Box<dyn Write + Send>,
    rx: Receiver<(Instant, Vec<u8>)>,
    child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
    pid: u32,
    rows: u16,
    cols: u16,
    carry: Vec<u8>,
    queries: BTreeSet<&'static str>,
    stamp: Instant,
    text: String,
    text_dirty: bool,
    ticks_per_s: f64,
    pub bytes: u64,
    pub frames: u64,
    pub first_byte: Option<Instant>,
    pub first_frame: Option<Instant>,
    pub last_output: Option<Instant>,
    pub rss_peak_mb: f64,
    /// `reset_gap` 뒤로 연속한 두 출력 묶음 사이의 가장 긴 공백. 작업 중에는 스피너가 계속 그려지므로 긴 공백은 이벤트 루프가 멈췄다는 신호다.
    pub max_gap: Duration,
    gap_from: Option<Instant>,
    gap_origin: Instant,
    /// `reset_gap` 뒤로 200 ms를 넘긴 공백들: (공백이 시작된 시점의 경과 ms, 길이 ms).
    pub long_gaps: Vec<(f64, f64)>,
}

fn count(hay: &[u8], needle: &[u8]) -> u64 {
    hay.windows(needle.len()).filter(|w| *w == needle).count() as u64
}

impl Term {
    pub fn spawn(binary: &str, args: &[String], env: &[(&str, String)], cwd: &Path, rows: u16, cols: u16) -> Result<Term, String> {
        let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: cols * 10, pixel_height: rows * 20 }).map_err(|e| e.to_string())?;
        let mut cmd = CommandBuilder::new(binary);
        cmd.args(args);
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.cwd(cwd);
        let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        drop(pair.slave);
        let pid = child.process_id().ok_or("자식 pid를 얻지 못했습니다")?;
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send((Instant::now(), buf.get(..n).unwrap_or_default().to_vec())).is_err() {
                    break;
                }
            }
        });
        let ticks_per_s = std::process::Command::new("getconf").arg("CLK_TCK").output().ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok()).unwrap_or(100.0);
        Ok(Term {
            parser: vt100::Parser::new(rows, cols, 0),
            writer,
            rx,
            child,
            _master: pair.master,
            pid,
            rows,
            cols,
            carry: Vec::new(),
            queries: BTreeSet::new(),
            stamp: Instant::now(),
            text: String::new(),
            text_dirty: true,
            ticks_per_s,
            bytes: 0,
            frames: 0,
            first_byte: None,
            first_frame: None,
            last_output: None,
            rss_peak_mb: 0.0,
            max_gap: Duration::ZERO,
            gap_from: None,
            gap_origin: Instant::now(),
            long_gaps: Vec::new(),
        })
    }

    /// 터미널 크기를 바꾼다(대상에는 SIGWINCH가 간다). 화면 격자도 같은 크기로 맞춘다.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), String> {
        self._master.resize(PtySize { rows, cols, pixel_width: cols * 10, pixel_height: rows * 20 }).map_err(|e| e.to_string())?;
        self.parser.screen_mut().set_size(rows, cols);
        self.rows = rows;
        self.cols = cols;
        self.text_dirty = true;
        Ok(())
    }

    /// 공백 측정을 지금부터 다시 시작한다.
    pub fn reset_gap(&mut self) {
        self.max_gap = Duration::ZERO;
        self.gap_from = Some(Instant::now());
        self.gap_origin = Instant::now();
        self.long_gaps.clear();
    }

    pub fn send(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes).and_then(|()| self.writer.flush());
    }

    /// 방금 반영한 출력 묶음의 도착 시각.
    pub fn stamp(&self) -> Instant {
        self.stamp
    }

    pub fn screen_text(&mut self) -> String {
        self.refresh_text();
        self.text.clone()
    }

    fn refresh_text(&mut self) {
        if self.text_dirty {
            self.text = self.parser.screen().contents();
            self.text_dirty = false;
        }
    }

    pub fn screen_contains(&mut self, needle: &str) -> bool {
        self.refresh_text();
        self.text.contains(needle)
    }

    pub fn queries_seen(&self) -> Vec<&'static str> {
        self.queries.iter().copied().collect()
    }

    fn reply(&mut self, name: &'static str, bytes: &[u8]) {
        self.queries.insert(name);
        self.send(bytes);
    }

    /// 새로 도착한 구간에서 끝나는 질의에만 답한다(묶음 경계에 걸친 것은 앞 묶음 꼬리와 이어 붙여 찾는다).
    fn answer_queries(&mut self, chunk: &[u8]) {
        let mut all = std::mem::take(&mut self.carry);
        let old = all.len();
        all.extend_from_slice(chunk);
        let mut i = 0;
        while let Some(pos) = all.get(i..).and_then(|rest| rest.iter().position(|b| *b == 0x1b)).map(|p| p + i) {
            i = pos + 1;
            let rest = all.get(pos..).unwrap_or_default();
            let ends_in_new = |len: usize| pos + len > old;
            let (r, c) = self.parser.screen().cursor_position();
            if rest.starts_with(b"\x1b[6n") && ends_in_new(4) {
                self.reply("커서 위치(DSR 6)", format!("\x1b[{};{}R", r + 1, c + 1).as_bytes());
            } else if (rest.starts_with(b"\x1b[c") && ends_in_new(3)) || (rest.starts_with(b"\x1b[0c") && ends_in_new(4)) {
                self.reply("장치 속성(DA1)", b"\x1b[?62;22c");
            } else if (rest.starts_with(b"\x1b[>c") && ends_in_new(4)) || (rest.starts_with(b"\x1b[>0c") && ends_in_new(5)) {
                self.reply("장치 속성(DA2)", b"\x1b[>1;10;0c");
            } else if (rest.starts_with(b"\x1b[>q") && ends_in_new(4)) || (rest.starts_with(b"\x1b[>0q") && ends_in_new(5)) {
                self.reply("터미널 버전(XTVERSION)", b"\x1bP>|tuibench 0.1\x1b\\");
            } else if rest.starts_with(b"\x1b[?u") && ends_in_new(4) {
                self.queries.insert("kitty 키보드(답하지 않음)");
            } else if rest.starts_with(b"\x1b]10;?") && ends_in_new(6) {
                self.reply("전경색(OSC 10)", b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\");
            } else if rest.starts_with(b"\x1b]11;?") && ends_in_new(6) {
                self.reply("배경색(OSC 11)", b"\x1b]11;rgb:0000/0000/0000\x1b\\");
            } else if rest.starts_with(b"\x1b[18t") && ends_in_new(5) {
                self.reply("창 크기(글자)", format!("\x1b[8;{};{}t", self.rows, self.cols).as_bytes());
            } else if rest.starts_with(b"\x1b[14t") && ends_in_new(5) {
                self.reply("창 크기(픽셀)", format!("\x1b[4;{};{}t", u32::from(self.rows) * 20, u32::from(self.cols) * 10).as_bytes());
            } else if rest.starts_with(b"\x1b[16t") && ends_in_new(5) {
                self.reply("칸 크기(픽셀)", b"\x1b[6;20;10t");
            } else if rest.starts_with(b"\x1b[?") {
                // DECRQM: ESC [ ? <숫자> $ p
                let digits: Vec<u8> = rest.iter().skip(3).take_while(|b| b.is_ascii_digit()).copied().collect();
                let after = rest.get(3 + digits.len()..).unwrap_or_default();
                if !digits.is_empty() && after.starts_with(b"$p") && ends_in_new(5 + digits.len()) {
                    let mode = String::from_utf8_lossy(&digits).into_owned();
                    // 2026(동기화 출력)만 지원(2=reset 상태)으로 답하고 나머지는 모름(0).
                    let state = if mode == "2026" { 2 } else { 0 };
                    self.reply("모드 질의(DECRQM)", format!("\x1b[?{mode};{state}$y").as_bytes());
                }
            }
        }
        let keep = all.len().min(16);
        self.carry = all.get(all.len() - keep..).unwrap_or_default().to_vec();
    }

    fn absorb(&mut self, at: Instant, chunk: &[u8]) {
        self.bytes += chunk.len() as u64;
        if let Some(prev) = self.gap_from {
            let gap = at.saturating_duration_since(prev);
            self.max_gap = self.max_gap.max(gap);
            if gap >= Duration::from_millis(200) && self.long_gaps.len() < 200 {
                self.long_gaps.push((prev.saturating_duration_since(self.gap_origin).as_secs_f64() * 1000.0, gap.as_secs_f64() * 1000.0));
            }
        }
        self.gap_from = Some(at);
        self.first_byte.get_or_insert(at);
        self.last_output = Some(at);
        self.stamp = at;
        // 프레임 끝 표식이 묶음 경계에 걸칠 수 있으므로 앞 꼬리와 이어 센다.
        let mut joined = self.carry.clone();
        let skip = joined.len().saturating_sub(FRAME_END.len() - 1);
        joined.drain(..skip);
        joined.extend_from_slice(chunk);
        let frames = count(&joined, FRAME_END);
        if frames > 0 {
            self.frames += frames;
            self.first_frame.get_or_insert(at);
        }
        self.parser.process(chunk);
        self.text_dirty = true;
        self.answer_queries(chunk);
    }

    /// `max` 안에서 `done`이 참이 될 때까지 출력을 반영한다. 참이 된 출력 묶음의 도착 시각을 돌려준다.
    pub fn wait_for(&mut self, max: Duration, mut done: impl FnMut(&mut Term) -> bool) -> Option<Instant> {
        let deadline = Instant::now() + max;
        if done(self) {
            return Some(self.stamp);
        }
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match self.rx.recv_timeout(left) {
                Ok((at, chunk)) => {
                    self.absorb(at, &chunk);
                    if done(self) {
                        return Some(at);
                    }
                }
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    pub fn pump_for(&mut self, span: Duration) {
        self.wait_for(span, |_| false);
    }

    /// 출력이 `quiet` 동안 없을 때까지(최대 `max`) 반영한다. 프레임을 쓰는 대상이면 첫 프레임 뒤부터 조용함을 잰다.
    pub fn pump_until_quiet(&mut self, quiet: Duration, max: Duration) {
        let deadline = Instant::now() + max;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            match self.rx.recv_timeout(quiet.min(deadline - now)) {
                Ok((at, chunk)) => self.absorb(at, &chunk),
                Err(RecvTimeoutError::Timeout) => {
                    if self.last_output.is_some_and(|l| l.elapsed() >= quiet) && (self.frames > 0 || self.first_byte.is_some_and(|f| f.elapsed() > Duration::from_secs(8))) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn descendants(&self) -> Vec<u32> {
        let mut parent_of: Vec<(u32, u32)> = Vec::new();
        if let Ok(dir) = std::fs::read_dir("/proc") {
            for e in dir.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
                let ppid = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)).and_then(|s| s.parse().ok());
                if let Some(pp) = ppid {
                    parent_of.push((pid, pp));
                }
            }
        }
        let mut all = vec![self.pid];
        let mut i = 0;
        while let Some(p) = all.get(i).copied() {
            all.extend(parent_of.iter().filter(|(_, pp)| *pp == p).map(|(c, _)| *c));
            i += 1;
        }
        all
    }

    /// 대상과 그 자손의 누적 CPU 시간(user+sys, 초). 이미 끝나 수거된 자손의 시간은 부모의 cutime에 들어 있어 빠진다.
    pub fn cpu_seconds(&self) -> f64 {
        let mut ticks = 0u64;
        for pid in self.descendants() {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
            let Some((_, rest)) = stat.rsplit_once(')') else { continue };
            let f: Vec<&str> = rest.split_whitespace().collect();
            ticks += f.get(11).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0) + f.get(12).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        }
        (ticks as f64 / self.ticks_per_s * 100.0).round() / 100.0
    }

    /// 대상 프로세스(자손 제외)의 최대 RSS(MiB).
    pub fn rss_mb(&mut self) -> f64 {
        let kb = std::fs::read_to_string(format!("/proc/{}/status", self.pid))
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok())));
        if let Some(kb) = kb {
            self.rss_peak_mb = self.rss_peak_mb.max((kb / 1024.0).round());
        }
        self.rss_peak_mb
    }

    fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Ctrl+C 두 번, 이어서 Ctrl+D로 끝낸다. `max` 안에 끝나지 않으면 죽이고 false.
    pub fn quit(&mut self, max: Duration) -> bool {
        let deadline = Instant::now() + max;
        self.rss_mb();
        for key in [&b"\x03"[..], b"\x03", b"\x04"] {
            self.send(key);
            let until = (Instant::now() + Duration::from_millis(400)).min(deadline);
            while Instant::now() < until {
                self.pump_for(Duration::from_millis(20));
                if self.exited() {
                    return true;
                }
            }
        }
        while Instant::now() < deadline {
            self.pump_for(Duration::from_millis(20));
            if self.exited() {
                return true;
            }
        }
        let _ = self.child.kill();
        false
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        if !self.exited() {
            let _ = self.child.kill();
        }
    }
}
