//! 채팅 창에서 온, 이미지가 아닌 파일을 세션이 읽을 수 있는 곳에 저장한다.
//!
//! 세션에는 파일 내용을 넣지 않는다. 저장한 경로를 글 끝에 적어 넣으면 모델이 필요할 때 도구로 읽는다. 원본 텔레그램 데몬이 하는 방식이고
//! 모델에게 보이는 문구도 같다(원본 `sdk/bus/telegram-daemon.ts:9034-9052`): `[user attached a file, saved to <경로> (<형식>)]`.
//!
//! - 저장 위치는 사용자만 볼 수 있는 폴더(0700)다: `$XDG_STATE_HOME/gjc-bridge/<전송 계층>/files`, 없으면 `~/.local/state/…`.
//! - 파일 이름은 추측할 수 없는 16진수 16자 + `-` + 다듬은 원래 이름이다. 이미 있는 파일은 덮어쓰지 않고(새로 만들기만 한다) 0600으로 만든다.
//!
//! # 원본과 다른 점
//!
//! - 원본은 임시 폴더(`os.tmpdir()/gjc-telegram-*`)에 두고 정상 종료할 때만 지운다(비정상 종료하면 남는다). 여기서는 홈 아래 한곳에 두고,
//!   [`KEEP`]보다 오래된 파일을 시작할 때와 저장할 때마다 지운다.
//! - 원본은 파일 이름에서 영문·숫자·`_`·`.`·`-`만 남긴다(한글 이름은 `_`가 된다). 여기서는 글자와 숫자면 어느 나라 글자든 남긴다.
//! - 원본의 세션별 한도(20개, 50 MiB)는 두지 않는다. 이 add-on은 허용한 사용자 한 명의 글만 받고, 오래된 파일은 지운다.

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 저장한 파일을 두는 기간.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// 다듬은 파일 이름의 글자 수 한도. 한글 이름도 파일 이름 길이 한도(255바이트)를 넘지 않는다.
const NAME_CHARS: usize = 64;

/// 받은 파일을 두는 폴더.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

/// 이 add-on이 상태를 두는 폴더(`$XDG_STATE_HOME/gjc-bridge/<origin>`, 기본 `~/.local/state/…`). 홈 폴더를 알 수 없으면 `None`.
pub fn state_dir(origin: &str) -> Option<PathBuf> {
    let state = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(state) => PathBuf::from(state),
        None => PathBuf::from(std::env::var_os("HOME").filter(|v| !v.is_empty())?).join(".local").join("state"),
    };
    Some(state.join("gjc-bridge").join(origin))
}

/// 받은 파일을 둘 폴더의 경로. 홈 폴더를 알 수 없으면 `None`.
pub fn default_dir(origin: &str) -> Option<PathBuf> {
    state_dir(origin).map(|dir| dir.join("files"))
}

/// 파일 이름을 경로에 써도 되게 다듬는다(원본 `sdk/bus/telegram-daemon.ts:9036-9041`과 같은 차례).
/// 글자·숫자·`_`·`.`·`-`가 아닌 것의 이어짐은 `_` 하나로, 점 둘 이상의 이어짐(위 폴더를 뜻하는 `..`)도 `_`로 바꾼다.
/// 길면 뒤쪽(확장자 쪽)을 남기고, 맨 앞의 `.`·`-`는 `_`로 바꾼다. 남는 것이 없으면 `file`.
pub fn safe_name(name: &str) -> String {
    let mut mapped = String::new();
    let mut gap = false;
    for c in name.trim().chars() {
        if c.is_alphanumeric() || matches!(c, '_' | '.' | '-') {
            mapped.push(c);
            gap = false;
        } else if !gap {
            mapped.push('_');
            gap = true;
        }
    }
    let mut out = String::new();
    let mut dots = 0usize;
    for c in mapped.chars().chain(std::iter::once('\0')) {
        if c == '.' {
            dots += 1;
            continue;
        }
        match dots {
            0 => {}
            1 => out.push('.'),
            _ => out.push('_'),
        }
        dots = 0;
        if c != '\0' {
            out.push(c);
        }
    }
    let count = out.chars().count();
    let tail: String = out.chars().skip(count.saturating_sub(NAME_CHARS)).collect();
    let rest = tail.trim_start_matches(['.', '-']);
    match (tail.is_empty(), rest.len() == tail.len()) {
        (true, _) => "file".to_string(),
        (false, true) => tail,
        (false, false) => format!("_{rest}"),
    }
}

fn random_hex() -> Result<String, String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| format!("난수를 얻지 못했습니다: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

impl Store {
    /// 폴더를 준비한다(없으면 사용자만 볼 수 있게 만든다). 오래된 파일을 지운다.
    pub fn open(dir: &Path) -> Result<Store, String> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        // 이미 있던 폴더여도 남이 볼 수 없게 한다.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", dir.display()))?;
        let store = Store { dir: dir.to_path_buf() };
        store.sweep(SystemTime::now());
        Ok(store)
    }

    /// [`KEEP`]보다 오래된 파일을 지운다. 지우지 못한 것은 다음에 다시 한다.
    fn sweep(&self, now: SystemTime) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        for entry in entries.flatten() {
            let old = entry.metadata().ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()).and_then(|at| now.duration_since(at).ok()).is_some_and(|age| age > KEEP);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// 파일을 저장하고 그 경로를 돌려준다.
    pub fn save(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        self.sweep(SystemTime::now());
        let path = self.dir.join(format!("{}-{}", random_hex()?, safe_name(name)));
        let written = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).and_then(|mut file| file.write_all(bytes));
        match written {
            Ok(()) => Ok(path),
            Err(e) => {
                // 쓰다 만 파일을 남기지 않는다.
                let _ = std::fs::remove_file(&path);
                Err(format!("저장하지 못함 ({})", e.kind()))
            }
        }
    }
}

/// 저장한 파일을 모델에게 알리는 글. 원본과 같은 문구다.
pub fn note(path: &Path, mime: Option<&str>) -> String {
    match mime {
        Some(mime) => format!("[user attached a file, saved to {} ({mime})]", path.display()),
        None => format!("[user attached a file, saved to {}]", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gjc-bridge-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn 파일_이름을_다듬는다() {
        assert_eq!(safe_name("메모.txt"), "메모.txt");
        assert_eq!(safe_name("my report (final).pdf"), "my_report_final_.pdf");
        assert_eq!(safe_name("../../etc/passwd"), "____etc_passwd");
        assert_eq!(safe_name("a/../b"), "a___b");
        assert_eq!(safe_name("..."), "_");
        assert_eq!(safe_name("a.b..c...d"), "a.b_c_d");
        assert_eq!(safe_name("   "), "file");
        assert_eq!(safe_name(".bashrc"), "_bashrc");
        assert_eq!(safe_name("-rf"), "_rf");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("a\nb\0c"), "a_b_c");
        let long = format!("{}.tar.gz", "가".repeat(200));
        let safe = safe_name(&long);
        assert_eq!(safe.chars().count(), NAME_CHARS);
        assert!(safe.ends_with(".tar.gz") && safe.len() <= 255 - 17, "확장자 쪽을 남기고 파일 이름 길이 한도 안이다: {}", safe.len());
        for bad in ["../x", "a/b", "..", "x/../../y", "\\..\\x"] {
            let safe = safe_name(bad);
            assert!(!safe.contains('/') && !safe.contains("..") && !safe.contains('\\'), "{bad:?} → {safe:?}");
        }
    }

    #[test]
    fn 사용자만_볼_수_있게_저장한다() {
        let dir = temp("save");
        let store = Store::open(&dir.join("깊은").join("곳")).unwrap();
        let path = store.save("../메모.txt", b"hello").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert_eq!(path.parent(), Some(dir.join("깊은").join("곳").as_path()), "폴더 밖으로 나가지 않는다");
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.len() == 16 + 1 + "__메모.txt".len() && name.ends_with("-__메모.txt") && name[..16].chars().all(|c| c.is_ascii_hexdigit()), "{name}");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        let again = store.save("../메모.txt", b"hello").unwrap();
        assert_ne!(again, path, "같은 이름이어도 다른 파일");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 이미_있던_폴더도_남이_못_보게_한다() {
        let dir = temp("perm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        Store::open(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 오래된_파일만_지운다() {
        let dir = temp("sweep");
        let store = Store::open(&dir).unwrap();
        let old = store.save("old.txt", b"1").unwrap();
        let later = SystemTime::now() + KEEP + Duration::from_secs(60);
        store.sweep(SystemTime::now() + KEEP - Duration::from_secs(60));
        assert!(old.exists(), "기간 안의 파일은 둔다");
        store.sweep(later);
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 모델에게_알리는_글은_원본과_같다() {
        assert_eq!(note(Path::new("/x/ab-메모.txt"), Some("text/plain")), "[user attached a file, saved to /x/ab-메모.txt (text/plain)]");
        assert_eq!(note(Path::new("/x/ab-file"), None), "[user attached a file, saved to /x/ab-file]");
    }
}
