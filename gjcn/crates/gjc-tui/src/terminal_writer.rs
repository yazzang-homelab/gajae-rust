//! 터미널 출력 펌프(원본 `packages/natives/src/tty_writer.rs`, `terminal-writer.ts`).
//!
//! PTY에 직접 `write(2)`하면 느린 터미널이 호출 스레드를 통째로 막는다. 쓰기는 전용 OS 스레드로 옮기고,
//! 호출 쪽은 대기열에 넣기만 한다(막지 않음). 순서는 FIFO. 쓰기 오류(죽은 PTY)는 `dead`로 표시하고
//! 대기 중인 출력을 버린다. 한 번에 쓰는 크기는 16KiB로 제한해 터미널이 조금씩 비우게 한다.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_TTY_WRITE_CHUNK_BYTES: usize = 16 * 1024;

/// Re-assert UTF-8 console code pages before rendering a frame on Windows (`#7760`).
/// A no-op on Unix, where terminals operate directly on UTF-8 PTY byte streams.
#[inline]
pub fn restore_console_code_pages_for_render() {}

struct Inner {
    back: Mutex<Vec<u8>>,
    pending: AtomicUsize,
    cv: Condvar,
    stop: AtomicBool,
    dead: AtomicBool,
}

fn lock(m: &Mutex<Vec<u8>>) -> MutexGuard<'_, Vec<u8>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `write` 클로저로 `buf`를 청크 단위로 끝까지 쓴다. 끊김(EINTR)은 다시 시도한다.
fn write_all_with(
    mut write: impl FnMut(&[u8]) -> std::io::Result<usize>,
    buf: &[u8],
    mut on_progress: impl FnMut(usize),
) -> std::io::Result<()> {
    let mut off = 0usize;
    while off < buf.len() {
        let end = (off + MAX_TTY_WRITE_CHUNK_BYTES).min(buf.len());
        match write(&buf[off..end]) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                off += n;
                on_progress(n);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_all(fd: i32, buf: &[u8], on_progress: impl FnMut(usize)) -> std::io::Result<()> {
    write_all_with(
        |chunk| {
            // SAFETY: `chunk`는 유효한 슬라이스이고 `fd`는 쓰기 스레드가 소유한 열린 기술자다.
            let rc = unsafe { libc::write(fd, chunk.as_ptr().cast(), chunk.len()) };
            if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(rc as usize) }
        },
        buf,
        on_progress,
    )
}

fn pump_loop(fd: i32, inner: &Inner) {
    let mut front: Vec<u8> = Vec::new();
    loop {
        {
            let mut back = lock(&inner.back);
            while back.is_empty() {
                if inner.stop.load(Ordering::Acquire) {
                    return;
                }
                back = inner.cv.wait(back).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::swap(&mut *back, &mut front);
        }
        if inner.dead.load(Ordering::Acquire) {
            inner.pending.fetch_sub(front.len(), Ordering::AcqRel);
        } else {
            let mut written = 0usize;
            let result = write_all(fd, &front, |n| {
                written += n;
                inner.pending.fetch_sub(n, Ordering::AcqRel);
            });
            if result.is_err() {
                inner.dead.store(true, Ordering::Release);
                let mut back = lock(&inner.back);
                let dropped = back.len() + (front.len() - written);
                back.clear();
                inner.pending.fetch_sub(dropped, Ordering::AcqRel);
            }
        }
        front.clear();
        inner.cv.notify_all();
    }
}

/// 한 터미널 기술자 전용 쓰기 스레드.
pub struct TtyWriter {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
    fd: i32,
}

impl TtyWriter {
    /// `fd`(보통 1)를 `dup`해 펌프 스레드를 시작한다.
    pub fn new(fd: i32) -> std::io::Result<Self> {
        // SAFETY: 호출자가 준 기술자에 대한 dup; 음수 결과는 아래서 처리한다.
        let owned = unsafe { libc::dup(fd) };
        if owned < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let inner = Arc::new(Inner {
            back: Mutex::new(Vec::new()),
            pending: AtomicUsize::new(0),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            dead: AtomicBool::new(false),
        });
        let t_inner = Arc::clone(&inner);
        let thread = std::thread::Builder::new()
            .name("tty-writer".into())
            .spawn(move || pump_loop(owned, &t_inner))?;
        Ok(Self { inner, thread: Some(thread), fd: owned })
    }

    /// 출력을 대기열에 넣는다(막지 않음). 반환값은 지금 대기 중인 총 바이트 수.
    pub fn write(&self, data: &str) -> usize {
        if self.inner.dead.load(Ordering::Acquire) || data.is_empty() {
            return self.pending();
        }
        {
            let mut back = lock(&self.inner.back);
            back.extend_from_slice(data.as_bytes());
            // 잠금을 쥔 채로 계상한다. 풀고 나면 펌프가 먼저 빼서 카운터가 언더플로할 수 있다.
            self.inner.pending.fetch_add(data.len(), Ordering::AcqRel);
        }
        self.inner.cv.notify_one();
        self.pending()
    }

    /// 받았지만 아직 터미널에 쓰지 못한 바이트 수.
    pub fn pending(&self) -> usize {
        self.inner.pending.load(Ordering::Acquire)
    }

    /// 쓰기 실패(죽은 PTY)가 일어났는가. 대기열은 이미 버려졌다.
    pub fn dead(&self) -> bool {
        self.inner.dead.load(Ordering::Acquire)
    }

    /// 대기열이 빌 때까지(또는 죽거나 시간이 다 될 때까지) 호출 스레드를 막는다. 종료 경로 전용.
    pub fn flush_sync(&self, timeout_ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut back = lock(&self.inner.back);
        while self.inner.pending.load(Ordering::Acquire) > 0 && !self.inner.dead.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            back = self.inner.cv.wait_timeout(back, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(back);
        self.inner.pending.load(Ordering::Acquire) == 0
    }

    /// 제한 시간 안에 비우고 스레드를 멈춰 join한다. 막힌 `write(2)`에 걸려 비우지 못하면
    /// 스레드를 분리하고 dup한 기술자를 새도록 둔다(막힌 쓰기 밑에서 닫으면 fd 재사용과 경합).
    pub fn stop(&mut self, flush_timeout_ms: u64) {
        let Some(thread) = self.thread.take() else { return };
        let drained = self.flush_sync(flush_timeout_ms);
        self.inner.stop.store(true, Ordering::Release);
        self.inner.cv.notify_all();
        if !drained && !self.inner.dead.load(Ordering::Acquire) {
            return;
        }
        let _ = thread.join();
        // SAFETY: 생성자에서 dup한 기술자이고 펌프 스레드가 끝났으므로 다른 곳에서 참조하지 않는다.
        unsafe { libc::close(self.fd) };
        self.fd = -1;
    }
}

impl Drop for TtyWriter {
    fn drop(&mut self) {
        self.stop(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipe_pair() -> (i32, i32) {
        let mut fds = [0i32; 2];
        // SAFETY: fds는 길이 2의 유효한 배열이다.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    fn read_all(fd: i32, want: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while out.len() < want {
            // SAFETY: buf는 유효한 가변 슬라이스다.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            assert!(n > 0);
            out.extend_from_slice(&buf[..n as usize]);
        }
        out
    }

    #[test]
    fn 순서대로_쓰고_비운다() {
        let (r, w) = pipe_pair();
        let mut writer = TtyWriter::new(w).unwrap();
        writer.write("가나다");
        writer.write("abc\x1b[0m");
        assert!(writer.flush_sync(2000));
        assert_eq!(writer.pending(), 0);
        let want = "가나다abc\x1b[0m".len();
        assert_eq!(read_all(r, want), "가나다abc\x1b[0m".as_bytes());
        writer.stop(250);
        // SAFETY: 시험이 만든 기술자다.
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }

    #[test]
    fn 죽은_기술자는_dead를_세우고_대기열을_버린다() {
        let (r, w) = pipe_pair();
        let writer = TtyWriter::new(w).unwrap();
        // SAFETY: 시험이 만든 기술자다. 읽는 쪽을 닫아 쓰기를 EPIPE로 만든다(SIGPIPE 무시).
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            libc::close(r);
        }
        writer.write("x");
        assert!(writer.flush_sync(2000) || writer.dead());
        assert!(writer.dead());
        writer.write("버려짐");
        assert_eq!(writer.pending(), 0);
        // SAFETY: 시험이 만든 기술자다.
        unsafe { libc::close(w) };
    }

    #[test]
    fn 큰_출력은_16키비바이트_조각으로_나뉜다() {
        let mut sizes = Vec::new();
        let buf = vec![b'a'; 40_000];
        write_all_with(
            |c| {
                sizes.push(c.len());
                Ok(c.len())
            },
            &buf,
            |_| {},
        )
        .unwrap();
        assert_eq!(sizes, vec![16384, 16384, 7232]);
    }
}
