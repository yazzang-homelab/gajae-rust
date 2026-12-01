//! 에이전트 디렉터리·세션 디렉터리·프로젝트 `.gjc` 경로 해석 (계약 §1).
//!
//! 원본 `packages/utils/src/dirs.ts`의 `DirResolver`를 옮긴 것이다.
//!
//! 미구현: 프로젝트 `.env` 스냅샷으로 신뢰할 수 없는 환경변수를 걸러내는 `trustedValue` 규칙,
//! `getpwuid` 기반 계정 홈 폴백(`HOME`이 쓸 수 없으면 오류), Windows 경로, `setAgentDir()`의
//! 환경변수 export(자식 프로세스 상속은 호출자가 직접 한다), 네이티브
//! `canonicalExistingDirectoryIdentity`의 세부 규칙(이 구현은 `fs::canonicalize`를 쓴다).

use serde_json::json;
use std::path::{Path, PathBuf};

/// 설정 디렉터리 기본 이름.
pub const CONFIG_DIR_NAME: &str = ".gjc";
/// XDG 리다이렉트 하위 디렉터리 이름(`$XDG_DATA_HOME/gjc`).
pub const APP_NAME: &str = "gjc";
/// 관리형 세션 스코프 디렉터리의 바인딩 파일 이름.
pub const MANAGED_SCOPE_BINDING_FILE: &str = ".gjc-managed-session-scope.v2.json";

/// 해석이 끝난 디렉터리 모음. 생성 후 불변.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    home: PathBuf,
    config_dir_name: String,
    config_root: PathBuf,
    agent_dir: PathBuf,
    /// `agent.db`·`sessions/`·`blobs/`가 놓이는 data 카테고리 베이스.
    data_dir: PathBuf,
    logs_dir: PathBuf,
}

fn usable_home(p: &Path) -> bool {
    // 절대 경로이고 파일시스템 루트가 아니어야 한다.
    p.is_absolute() && p.parent().is_some()
}

fn sanitize_config_dir_name(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.split(['/', '\\']).any(|seg| seg == "..") {
        return None;
    }
    Some(trimmed.to_string())
}

fn lexical_absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

impl Paths {
    /// 프로세스 환경변수로 해석한다.
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// 임의의 환경 조회 함수로 해석한다(테스트·임베딩용).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let home = get("HOME")
            .map(PathBuf::from)
            .filter(|p| usable_home(p))
            .ok_or_else(|| "Unable to determine a trustworthy account home directory".to_string())?;
        let config_dir_name = sanitize_config_dir_name(get("GJC_CONFIG_DIR").as_deref())
            .or_else(|| sanitize_config_dir_name(get("PI_CONFIG_DIR").as_deref()))
            .unwrap_or_else(|| CONFIG_DIR_NAME.to_string());
        let config_root = home.join(&config_dir_name);
        let default_agent = config_root.join("agent");
        let agent_override = get("GJC_CODING_AGENT_DIR")
            .filter(|v| !v.is_empty())
            .or_else(|| get("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()));
        let agent_dir = match agent_override {
            Some(v) => lexical_absolute(Path::new(&v)),
            None => default_agent.clone(),
        };
        // 에이전트 디렉터리가 기본 프로필과 같을 때만 XDG를 따른다.
        let is_default = agent_dir == default_agent;
        let mut data_dir = agent_dir.clone();
        if cfg!(unix) && is_default
            && let Some(xdg) = get("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
                let joined = Path::new(&xdg).join(APP_NAME);
                if joined.exists() {
                    data_dir = joined;
                }
            }
        // 원본 `getEffectiveLogsDir`(`dirs.ts:722`): `GJC_LOG_DIR`가 있으면 그것, 없으면 `resolveCanonicalLogsDir`
        // (`canonical-log-dir.ts:45`) — 기본 프로필이고 `$XDG_STATE_HOME/gjc`가 있으면 그 아래, 아니면 설정 뿌리 아래.
        let logs_dir = match get("GJC_LOG_DIR").map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => {
                let xdg_root = get("XDG_STATE_HOME")
                    .map(|v| v.trim().to_string())
                    .filter(|v| cfg!(unix) && is_default && !v.is_empty())
                    .map(|v| Path::new(&v).join(APP_NAME))
                    .filter(|root| root.exists());
                xdg_root.unwrap_or_else(|| config_root.clone()).join("logs")
            }
        };
        Ok(Self { home, config_dir_name, config_root, agent_dir, data_dir, logs_dir })
    }

    /// 테스트용: 에이전트 디렉터리를 직접 지정한다. XDG는 적용하지 않는다.
    pub fn with_agent_dir(agent_dir: impl Into<PathBuf>) -> Self {
        let agent_dir: PathBuf = agent_dir.into();
        let config_root = agent_dir.parent().map(Path::to_path_buf).unwrap_or_else(|| agent_dir.clone());
        let home = config_root.parent().map(Path::to_path_buf).unwrap_or_else(|| config_root.clone());
        let config_dir_name = config_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| CONFIG_DIR_NAME.to_string());
        let logs_dir = config_root.join("logs");
        Self { home, config_dir_name, config_root, data_dir: agent_dir.clone(), agent_dir, logs_dir }
    }

    /// 로그 폴더(기본 `~/.gjc/logs`).
    pub fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    /// HTTP 400으로 실패한 요청을 적어 두는 폴더(원본 `httpRequestDumpDir`).
    pub fn http_400_dump_dir(&self) -> PathBuf {
        self.logs_dir.join("http-400-requests")
    }

    pub fn home(&self) -> &Path {
        &self.home
    }
    pub fn config_dir_name(&self) -> &str {
        &self.config_dir_name
    }
    /// `<home>/<configDirName>` (기본 `~/.gjc`).
    pub fn config_root(&self) -> &Path {
        &self.config_root
    }
    /// 에이전트 디렉터리 (기본 `~/.gjc/agent`).
    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }
    /// data 카테고리 베이스(XDG 리다이렉트 반영).
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 전역 설정 `config.yml`.
    pub fn config_yml(&self) -> PathBuf {
        self.agent_dir.join("config.yml")
    }
    /// 모델 설정 `models.yml`.
    pub fn models_yml(&self) -> PathBuf {
        self.agent_dir.join("models.yml")
    }
    /// 인증 저장소 SQLite.
    pub fn agent_db(&self) -> PathBuf {
        self.data_dir.join("agent.db")
    }
    pub fn models_db(&self) -> PathBuf {
        self.data_dir.join("models.db")
    }
    pub fn history_db(&self) -> PathBuf {
        self.data_dir.join("history.db")
    }
    /// 세션 JSONL 루트.
    pub fn sessions_root(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }
    pub fn blobs_dir(&self) -> PathBuf {
        self.data_dir.join("blobs")
    }
    /// 사용자 전역 컨텍스트 파일.
    pub fn user_agents_md(&self) -> PathBuf {
        self.agent_dir.join("AGENTS.md")
    }
    /// 사용자 시스템 프롬프트 커스터마이즈.
    pub fn user_system_md(&self) -> PathBuf {
        self.agent_dir.join("SYSTEM.md")
    }
    /// 사용자 append 프롬프트.
    pub fn user_append_system_md(&self) -> PathBuf {
        self.agent_dir.join("APPEND_SYSTEM.md")
    }
    /// 에이전트 `.env`.
    pub fn agent_env_file(&self) -> PathBuf {
        self.agent_dir.join(".env")
    }
    pub fn config_root_env_file(&self) -> PathBuf {
        self.config_root.join(".env")
    }
    pub fn home_env_file(&self) -> PathBuf {
        self.home.join(".env")
    }

    /// `<cwd>/.gjc`. 설정 디렉터리 이름 재정의는 프로젝트 경로에 영향을 주지 않는다.
    pub fn project_agent_dir(cwd: &Path) -> PathBuf {
        cwd.join(CONFIG_DIR_NAME)
    }
    pub fn project_settings_json(cwd: &Path) -> PathBuf {
        Self::project_agent_dir(cwd).join("settings.json")
    }
    pub fn project_config_yml(cwd: &Path) -> PathBuf {
        Self::project_agent_dir(cwd).join("config.yml")
    }

    /// 관리형 세션 디렉터리 `<sessionsRoot>/v2-<digest>`.
    pub fn session_dir(&self, cwd: &Path) -> PathBuf {
        let canonical = canonical_cwd(cwd);
        self.sessions_root().join(format!("v2-{}", session_scope_digest(&canonical)))
    }

    /// 레거시 인코딩 세션 디렉터리 후보(정규 경로, 어휘 경로 순, 중복 제거).
    pub fn legacy_session_dirs(&self, cwd: &Path) -> Vec<PathBuf> {
        let canonical = canonical_cwd(cwd);
        let lexical = lexical_absolute(cwd).to_string_lossy().into_owned();
        let mut out = vec![self.sessions_root().join(legacy_session_dir_name(&canonical))];
        let second = self.sessions_root().join(legacy_session_dir_name(&lexical));
        if !out.contains(&second) {
            out.push(second);
        }
        out
    }
}

/// 정규화한 cwd 문자열. 존재하면 `canonicalize`, 아니면 어휘적 절대 경로.
pub fn canonical_cwd(cwd: &Path) -> String {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| lexical_absolute(cwd)).to_string_lossy().into_owned()
}

/// 레거시 세션 디렉터리 이름: `--<선행 슬래시 제거, [/\\:]를 "-"로 치환>--`.
pub fn legacy_session_dir_name(path: &str) -> String {
    let stripped = path.strip_prefix(['/', '\\']).unwrap_or(path);
    let encoded: String = stripped.chars().map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c }).collect();
    format!("--{encoded}--")
}

const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// `base32(sha256("gjc-managed-session-scope\0identity-v1\0posix\0" + canonicalCwd))`.
pub fn session_scope_digest(canonical_cwd: &str) -> String {
    let mut input = Vec::with_capacity(canonical_cwd.len() + 48);
    input.extend_from_slice(b"gjc-managed-session-scope\0identity-v1\0posix\0");
    input.extend_from_slice(canonical_cwd.as_bytes());
    base32_lower(&sha256(&input))
}

fn base32_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 8 / 5 + 1);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in bytes {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            let idx = ((acc >> (bits - 5)) & 31) as usize;
            out.push(char::from(BASE32.get(idx).copied().unwrap_or(b'a')));
            bits -= 5;
        }
        // 상위 비트는 더 쓰지 않으므로 누산기를 잘라 오버플로를 막는다.
        acc &= (1u32 << bits) - 1;
    }
    if bits > 0 {
        let idx = ((acc << (5 - bits)) & 31) as usize;
        out.push(char::from(BASE32.get(idx).copied().unwrap_or(b'a')));
    }
    out
}

/// 바인딩 파일 내용(한 줄 JSON + 개행).
pub fn managed_scope_binding_line(canonical_cwd: &str) -> String {
    let digest = session_scope_digest(canonical_cwd);
    let v = json!({
        "schemaVersion": 1,
        "layoutVersion": 2,
        "identityVersion": 1,
        "platform": "posix",
        "canonicalPath": canonical_cwd,
        "identityDigest": digest,
    });
    format!("{v}\n")
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
    0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
    0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

/// 외부 의존성 없이 쓰는 SHA-256.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut w = [0u32; 64];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            let mut b = [0u8; 4];
            b.copy_from_slice(word);
            w[i] = u32::from_be_bytes(b);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn sha256은_표준_벡터와_같다() {
        let hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex(sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        // 패딩이 두 블록에 걸치는 길이(56바이트).
        assert_eq!(
            hex(sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn base32_다이제스트는_52자이고_소문자_알파벳이다() {
        let d = session_scope_digest("/work/proj");
        assert_eq!(d.len(), 52, "256비트는 5비트 52개로 나뉜다");
        assert!(d.chars().all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c)));
        assert_ne!(d, session_scope_digest("/work/other"));
        assert_eq!(d, session_scope_digest("/work/proj"));
    }

    #[test]
    fn base32_알려진_값() {
        // RFC 4648 "foobar" -> MZXW6YTBOI (대문자 알파벳). 여기서는 소문자로 비교한다.
        assert_eq!(base32_lower(b"foobar"), "mzxw6ytboi");
        assert_eq!(base32_lower(b"f"), "my");
    }

    #[test]
    fn 레거시_cwd_인코딩() {
        assert_eq!(legacy_session_dir_name("/work/proj"), "--work-proj--");
        assert_eq!(legacy_session_dir_name("/a/b:c\\d"), "--a-b-c-d--");
    }

    #[test]
    fn 기본_프로필은_홈의_gjc_agent이다() {
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u")])).unwrap();
        assert_eq!(p.config_root(), Path::new("/home/u/.gjc"));
        assert_eq!(p.agent_dir(), Path::new("/home/u/.gjc/agent"));
        assert_eq!(p.sessions_root(), PathBuf::from("/home/u/.gjc/agent/sessions"));
        assert_eq!(p.agent_db(), PathBuf::from("/home/u/.gjc/agent/agent.db"));
    }

    #[test]
    fn 설정_디렉터리_이름_재정의와_dotdot_거부() {
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("GJC_CONFIG_DIR", ".mine")])).unwrap();
        assert_eq!(p.agent_dir(), Path::new("/home/u/.mine/agent"));
        // GJC_가 ..이면 무시하고 PI_ 레거시를 본다.
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("GJC_CONFIG_DIR", "../x"), ("PI_CONFIG_DIR", ".pi")]))
            .unwrap();
        assert_eq!(p.config_root(), Path::new("/home/u/.pi"));
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("PI_CONFIG_DIR", "a/../b")])).unwrap();
        assert_eq!(p.config_root(), Path::new("/home/u/.gjc"));
        // 프로젝트 경로는 설정 디렉터리 이름 재정의와 무관하다.
        assert_eq!(Paths::project_agent_dir(Path::new("/w")), PathBuf::from("/w/.gjc"));
    }

    #[test]
    fn 에이전트_디렉터리_환경변수는_gjc가_pi보다_우선이고_xdg를_끈다() {
        let xdg = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(xdg.path().join("gjc")).unwrap();
        let x = xdg.path().to_string_lossy().into_owned();
        let p = Paths::from_lookup(lookup(&[
            ("HOME", "/home/u"),
            ("GJC_CODING_AGENT_DIR", "/custom/agent"),
            ("PI_CODING_AGENT_DIR", "/legacy"),
            ("XDG_DATA_HOME", x.as_str()),
        ]))
        .unwrap();
        assert_eq!(p.agent_dir(), Path::new("/custom/agent"));
        assert_eq!(p.sessions_root(), PathBuf::from("/custom/agent/sessions"));
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("PI_CODING_AGENT_DIR", "/legacy")])).unwrap();
        assert_eq!(p.agent_dir(), Path::new("/legacy"));
    }

    #[test]
    fn xdg_data는_기본_프로필이고_gjc_디렉터리가_있을_때만_적용된다() {
        let xdg = tempfile::tempdir().unwrap();
        let x = xdg.path().to_string_lossy().into_owned();
        let none = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", x.as_str())])).unwrap();
        assert_eq!(none.sessions_root(), PathBuf::from("/home/u/.gjc/agent/sessions"), "gjc 디렉터리가 없으면 무시");
        std::fs::create_dir_all(xdg.path().join("gjc")).unwrap();
        let some = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", x.as_str())])).unwrap();
        assert_eq!(some.sessions_root(), xdg.path().join("gjc").join("sessions"));
        assert_eq!(some.agent_dir(), Path::new("/home/u/.gjc/agent"), "설정 파일 위치는 그대로");
        assert_eq!(some.config_yml(), PathBuf::from("/home/u/.gjc/agent/config.yml"));
    }

    #[test]
    fn 로그_폴더는_재정의와_xdg_state와_설정_뿌리_순이다() {
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u")])).unwrap();
        assert_eq!(p.logs_dir(), Path::new("/home/u/.gjc/logs"));
        assert_eq!(p.http_400_dump_dir(), Path::new("/home/u/.gjc/logs/http-400-requests"));
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("GJC_CONFIG_DIR", ".alt")])).unwrap();
        assert_eq!(p.logs_dir(), Path::new("/home/u/.alt/logs"));
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("GJC_LOG_DIR", " /var/log/gjc ")])).unwrap();
        assert_eq!(p.logs_dir(), Path::new("/var/log/gjc"));

        let state = tempfile::tempdir().unwrap();
        let state_home = state.path().to_string_lossy().into_owned();
        // `$XDG_STATE_HOME/gjc`가 없으면 따르지 않는다.
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("XDG_STATE_HOME", &state_home)])).unwrap();
        assert_eq!(p.logs_dir(), Path::new("/home/u/.gjc/logs"));
        std::fs::create_dir(state.path().join("gjc")).unwrap();
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("XDG_STATE_HOME", &state_home)])).unwrap();
        assert_eq!(p.logs_dir(), state.path().join("gjc/logs"));
        // 에이전트 폴더를 따로 정한 프로필은 XDG를 따르지 않는다.
        let p = Paths::from_lookup(lookup(&[("HOME", "/home/u"), ("XDG_STATE_HOME", &state_home), ("GJC_CODING_AGENT_DIR", "/elsewhere/agent")])).unwrap();
        assert_eq!(p.logs_dir(), Path::new("/home/u/.gjc/logs"));
    }

    #[test]
    fn 쓸_수_없는_홈은_오류() {
        for home in [None, Some("relative/home"), Some("/")] {
            let pairs: Vec<(&str, &str)> = home.map(|h| ("HOME", h)).into_iter().collect();
            let err = Paths::from_lookup(lookup(&pairs)).unwrap_err();
            assert_eq!(err, "Unable to determine a trustworthy account home directory");
        }
    }

    #[test]
    fn 세션_디렉터리는_v2_다이제스트이고_레거시_후보를_낸다() {
        let tmp = tempfile::tempdir().unwrap();
        let p = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let cwd = tmp.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let dir = p.session_dir(&cwd);
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("v2-") && name.len() == 3 + 52);
        assert_eq!(dir.parent().unwrap(), p.sessions_root());
        let legacy = p.legacy_session_dirs(&cwd);
        assert!(legacy.iter().all(|d| d.file_name().unwrap().to_string_lossy().starts_with("--")));
        let line = managed_scope_binding_line(&canonical_cwd(&cwd));
        assert!(line.starts_with(r#"{"schemaVersion":1,"layoutVersion":2,"identityVersion":1,"platform":"posix","canonicalPath":"#));
        assert!(line.ends_with("\n"));
    }
}
