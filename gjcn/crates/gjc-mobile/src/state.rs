//! `GJCM_HOME` 상태 디렉터리. 원본 `bridge/src/state.ts`와 파일 형식이 바이트 단위로 호환된다.
//!
//! - `host.json`: `{v:1, hostId, publicKey, privateKey}`. 호스트 id는 랜덤 12바이트 base64url, 키는 X25519 raw 32바이트 base64url.
//! - `devices.json`: `[{deviceKey, name, pairedAt, lastSeenAt?}]`. 시각은 ISO 8601 문자열(`...T..:..:...mmmZ`)이다.
//! - `pairings.json`: `[{id, secret, expiresAt, reusable?}]`. 시각은 ISO 8601 문자열이다.
//! - 모든 파일은 `JSON.stringify(값, null, 2) + "\n"` 형식이고, `<파일>.<pid>.tmp`에 0600으로 쓴 뒤 rename한다(`state.ts:142-146`).
//! - 디렉터리는 0700이다. 이미 있어도 열 때마다 chmod한다(`state.ts:39-40`).
//!
//! 알 수 없는 필드는 읽을 때 버리지 않고(`extra`) 다시 쓸 때 알려진 필드 뒤에 붙여 보존한다. 단 재페어링(`upsert_device`)은 원본처럼
//! 행을 통째로 새로 만들므로 옛 행의 알 수 없는 필드도 사라진다(`state.ts:83-86`).
//!
//! 파일이 없으면 빈 목록이다(`state.ts:137-139`). 파일이 깨졌으면 원본은 `JSON.parse`가 던진 예외가 그대로 올라간다(`state.ts:139`).
//! 여기서는 같은 자리에서 [`StateError`]를 돌려주고 기본값으로 바꾸지 않는다.
//!
//! 미구현: 없음. 업로드 디렉터리는 경로만 준다([`Home::uploads_dir`], 만들고 쓰는 것은 `uploads.rs`). 데모 오퍼 갱신(`offer.ts:76-79`)은
//! `offer.rs`의 `demo_offer_url`에 있다. 파일 잠금은 원본에도 없다.
//!
//! 원본과 일부러 다른 점:
//! - 배열이 아니거나 행에 필수 문자열 필드(`deviceKey`·`name`·`pairedAt`, `id`·`secret`)가 없으면 [`StateError::Format`]이다
//!   (원본은 나중에 `TypeError`로 터지거나 조용히 지나간다). `expiresAt`이 문자열이 아니면 원본의 `Date.parse` → `NaN`처럼 만료로 본다.
//! - `host.json`의 `publicKey`가 `privateKey`에서 계산한 값과 다르면 오류다(원본은 파일의 값을 그대로 쓴다).
//! - base64url은 엄격하게 푼다(`crypto::b64url_decode`).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::crypto::{KeyPair, b64url_encode, b64url_fixed, random};

/// 페어링 코드의 기본 유효 시간(10분). `state.ts:103`의 `ttlMs` 기본값.
pub const DEFAULT_PAIRING_TTL_MS: u64 = 10 * 60_000;

/// 기기 이름 기본값. `server.ts:189`.
pub const DEFAULT_DEVICE_NAME: &str = "iPhone";

/// 기기 이름 최대 길이(UTF-16 코드 단위). `server.ts:189`의 `slice(0, 64)`.
pub const MAX_DEVICE_NAME_UNITS: usize = 64;

/// 상태 파일을 다루다 생긴 오류.
#[derive(Debug)]
pub enum StateError {
    /// 파일 시스템 오류.
    Io { path: PathBuf, source: std::io::Error },
    /// JSON이 깨졌다(원본의 `JSON.parse` 예외에 해당).
    Json { path: PathBuf, source: serde_json::Error },
    /// JSON은 맞지만 기대한 모양이 아니다.
    Format { path: PathBuf, detail: String },
    /// 난수를 얻지 못했다.
    Random(String),
    /// `GJCM_HOME`도 `HOME`도 없어 기본 디렉터리를 정할 수 없다.
    NoHome,
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StateError::Io { path, source } => write!(f, "{}: 파일 시스템 오류: {source}", path.display()),
            StateError::Json { path, source } => write!(f, "{}: JSON이 깨졌습니다: {source}", path.display()),
            StateError::Format { path, detail } => write!(f, "{}: 형식이 맞지 않습니다: {detail}", path.display()),
            StateError::Random(detail) => write!(f, "난수를 얻지 못했습니다: {detail}"),
            StateError::NoHome => f.write_str("GJCM_HOME도 HOME도 없어 상태 디렉터리를 정할 수 없습니다"),
        }
    }
}

impl std::error::Error for StateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StateError::Io { source, .. } => Some(source),
            StateError::Json { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_err(path: &Path, source: std::io::Error) -> StateError {
    StateError::Io { path: path.to_path_buf(), source }
}

fn format_err(path: &Path, detail: impl Into<String>) -> StateError {
    StateError::Format { path: path.to_path_buf(), detail: detail.into() }
}

/// 호스트 신원. 원본 `HostIdentity`(`state.ts:29-32`).
pub struct HostIdentity {
    /// 안정된 호스트 id(랜덤 12바이트의 base64url, 16글자).
    pub host_id: String,
    /// 호스트 고정 X25519 키 쌍.
    pub key_pair: KeyPair,
}

/// 페어링된 기기 한 행. 원본 `DeviceRecord`(`state.ts:14-19`).
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// 기기 공개키(base64url, 패딩 없음).
    pub device_key: String,
    /// 표시 이름.
    pub name: String,
    /// 페어링한 시각(ISO 8601 문자열).
    pub paired_at: String,
    /// 마지막으로 열린 시각(ISO 8601 문자열). 한 번도 안 열렸으면 `None`.
    pub last_seen_at: Option<String>,
    /// 알 수 없는 필드(다시 쓸 때 알려진 필드 뒤에 그대로 붙는다).
    pub extra: Map<String, Value>,
}

impl Device {
    /// 새 기기 행. `lastSeenAt`은 없다(`server.ts:187-191`).
    pub fn new(device_key: impl Into<String>, name: impl Into<String>, paired_at: impl Into<String>) -> Device {
        Device { device_key: device_key.into(), name: name.into(), paired_at: paired_at.into(), last_seen_at: None, extra: Map::new() }
    }

    fn from_value(value: &Value, file: &Path) -> Result<Device, StateError> {
        let obj = value.as_object().ok_or_else(|| format_err(file, "기기 행이 객체가 아닙니다"))?;
        let last_seen_at = match obj.get("lastSeenAt") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(format_err(file, "`lastSeenAt`이 문자열이 아닙니다")),
        };
        Ok(Device {
            device_key: req_str(obj, "deviceKey", file)?,
            name: req_str(obj, "name", file)?,
            paired_at: req_str(obj, "pairedAt", file)?,
            last_seen_at,
            extra: split_extra(obj, &["deviceKey", "name", "pairedAt", "lastSeenAt"]),
        })
    }

    /// 키 순서는 원본이 쓰는 순서(`deviceKey`, `name`, `pairedAt`, `lastSeenAt`)다.
    fn to_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("deviceKey".into(), Value::String(self.device_key.clone()));
        obj.insert("name".into(), Value::String(self.name.clone()));
        obj.insert("pairedAt".into(), Value::String(self.paired_at.clone()));
        if let Some(seen) = &self.last_seen_at {
            obj.insert("lastSeenAt".into(), Value::String(seen.clone()));
        }
        for (key, value) in &self.extra {
            obj.insert(key.clone(), value.clone());
        }
        Value::Object(obj)
    }
}

/// 아직 쓰이지 않은 페어링 코드 한 행. 원본 `PendingPairing`(`state.ts:21-27`).
#[derive(Debug, Clone, PartialEq)]
pub struct Pairing {
    /// 코드 id(랜덤 6바이트 base64url, 8글자).
    pub id: String,
    /// 비밀(랜덤 32바이트 base64url, 43글자).
    pub secret: String,
    /// 만료 시각(ISO 8601 문자열).
    pub expires_at: String,
    /// 데모 호스트용. 소비해도 만료 때까지 남는다.
    pub reusable: bool,
    /// 알 수 없는 필드.
    pub extra: Map<String, Value>,
}

impl Pairing {
    fn from_value(value: &Value, file: &Path) -> Result<Pairing, StateError> {
        let obj = value.as_object().ok_or_else(|| format_err(file, "페어링 행이 객체가 아닙니다"))?;
        // `expiresAt`이 문자열이 아니면 원본은 `Date.parse`가 NaN이라 만료로 보고 지운다(`state.ts:119`). 빈 문자열도 파싱에 실패해 같다.
        let expires_at = match obj.get("expiresAt") {
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        };
        Ok(Pairing {
            id: req_str(obj, "id", file)?,
            secret: req_str(obj, "secret", file)?,
            expires_at,
            reusable: obj.get("reusable").is_some_and(js_truthy),
            extra: split_extra(obj, &["id", "secret", "expiresAt", "reusable"]),
        })
    }

    /// 키 순서는 `id`, `secret`, `expiresAt`, `reusable`(true일 때만). `state.ts:106-111`.
    fn to_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".into(), Value::String(self.id.clone()));
        obj.insert("secret".into(), Value::String(self.secret.clone()));
        obj.insert("expiresAt".into(), Value::String(self.expires_at.clone()));
        if self.reusable {
            obj.insert("reusable".into(), Value::Bool(true));
        }
        for (key, value) in &self.extra {
            obj.insert(key.clone(), value.clone());
        }
        Value::Object(obj)
    }

    /// 만료 시각이 `now_ms`보다 뒤인가. 파싱할 수 없으면 만료다(`Date.parse(...) > now`가 NaN에서 거짓). `state.ts:119`.
    fn is_live(&self, now_ms: u64) -> bool {
        let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
        ms_from_iso(&self.expires_at).is_some_and(|expires| expires > now)
    }
}

fn req_str(obj: &Map<String, Value>, key: &str, file: &Path) -> Result<String, StateError> {
    match obj.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(format_err(file, format!("`{key}` 문자열 필드가 없습니다"))),
    }
}

fn split_extra(obj: &Map<String, Value>, known: &[&str]) -> Map<String, Value> {
    obj.iter().filter(|(key, _)| !known.contains(&key.as_str())).map(|(key, value)| (key.clone(), value.clone())).collect()
}

/// 상태 디렉터리 핸들. 원본 `BridgeState`(`state.ts:36-135`).
#[derive(Debug, Clone)]
pub struct Home {
    dir: PathBuf,
}

/// `GJCM_HOME`(비어 있지 않으면) 또는 `<홈>/.gjc-mobile`. 원본 `defaultHome`(`state.ts:34-36`)의 순수 부분이다.
///
/// 둘 다 없으면 `None`. JS의 `||`처럼 빈 문자열은 없는 것으로 본다.
pub fn default_dir(gjcm_home: Option<&OsStr>, user_home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = gjcm_home.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    user_home.filter(|dir| !dir.is_empty()).map(|dir| Path::new(dir).join(".gjc-mobile"))
}

impl Home {
    /// 디렉터리를 연다. 없으면 0700으로 만들고(상위 포함), 있어도 0700으로 chmod한다. `state.ts:39-40`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Home, StateError> {
        let dir = dir.into();
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| io_err(&dir, e))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| io_err(&dir, e))?;
        Ok(Home { dir })
    }

    /// 환경 변수 `GJCM_HOME`, 없으면 `$HOME/.gjc-mobile`에서 연다. `state.ts:34-36`.
    pub fn from_env() -> Result<Home, StateError> {
        let gjcm_home: Option<OsString> = std::env::var_os("GJCM_HOME");
        let user_home: Option<OsString> = std::env::var_os("HOME");
        let dir = default_dir(gjcm_home.as_deref(), user_home.as_deref()).ok_or(StateError::NoHome)?;
        Home::open(dir)
    }

    /// 상태 디렉터리 경로.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 업로드 디렉터리 경로(만들지는 않는다). `state.ts:47-49`.
    pub fn uploads_dir(&self) -> PathBuf {
        self.dir.join("uploads")
    }

    /// 호스트 신원을 읽고, 없으면 새로 만들어 쓴다. `state.ts:51-69`.
    pub fn host(&self) -> Result<HostIdentity, StateError> {
        let file = self.dir.join("host.json");
        if let Some(raw) = read_json(&file)? {
            let obj = raw.as_object().ok_or_else(|| format_err(&file, "host.json이 객체가 아닙니다"))?;
            let host_id = req_str(obj, "hostId", &file)?;
            let private: [u8; 32] = b64url_fixed(&req_str(obj, "privateKey", &file)?).ok_or_else(|| format_err(&file, "`privateKey`가 32바이트 base64url이 아닙니다"))?;
            let public: [u8; 32] = b64url_fixed(&req_str(obj, "publicKey", &file)?).ok_or_else(|| format_err(&file, "`publicKey`가 32바이트 base64url이 아닙니다"))?;
            let key_pair = KeyPair::from_secret(private);
            if key_pair.public != public {
                return Err(format_err(&file, "`publicKey`가 `privateKey`에서 계산한 값과 다릅니다"));
            }
            return Ok(HostIdentity { host_id, key_pair });
        }
        let key_pair = KeyPair::generate().map_err(|e| StateError::Random(e.to_string()))?;
        let host_id = b64url_encode(&random::<12>().map_err(|e| StateError::Random(e.to_string()))?);
        let mut obj = Map::new();
        obj.insert("v".into(), Value::from(1));
        obj.insert("hostId".into(), Value::String(host_id.clone()));
        obj.insert("publicKey".into(), Value::String(b64url_encode(&key_pair.public)));
        obj.insert("privateKey".into(), Value::String(b64url_encode(&key_pair.secret_bytes())));
        write_private(&file, &Value::Object(obj))?;
        Ok(HostIdentity { host_id, key_pair })
    }

    fn read_rows(&self, name: &str) -> Result<Vec<Value>, StateError> {
        let file = self.dir.join(name);
        match read_json(&file)? {
            None => Ok(Vec::new()),
            Some(Value::Array(rows)) => Ok(rows),
            Some(_) => Err(format_err(&file, "최상위 값이 배열이 아닙니다")),
        }
    }

    /// 페어링된 기기 목록. 파일이 없으면 빈 목록. `state.ts:71-73`.
    pub fn devices(&self) -> Result<Vec<Device>, StateError> {
        let file = self.dir.join("devices.json");
        self.read_rows("devices.json")?.iter().map(|row| Device::from_value(row, &file)).collect()
    }

    /// 기기 목록을 통째로 쓴다. `state.ts:75-77`.
    pub fn save_devices(&self, devices: &[Device]) -> Result<(), StateError> {
        let rows = devices.iter().map(Device::to_value).collect();
        write_private(&self.dir.join("devices.json"), &Value::Array(rows))
    }

    /// `deviceKey`로 기기를 찾는다. 프레임마다 파일을 다시 읽는다. `state.ts:79-81`.
    pub fn find_device(&self, device_key: &str) -> Result<Option<Device>, StateError> {
        Ok(self.devices()?.into_iter().find(|d| d.device_key == device_key))
    }

    /// 같은 `deviceKey` 행을 모두 지우고 새 행을 맨 뒤에 붙인다. 그래서 재페어링하면 `pairedAt`이 갱신되고 `lastSeenAt`과
    /// 알 수 없는 필드는 사라진다. `state.ts:83-86`.
    pub fn upsert_device(&self, record: Device) -> Result<(), StateError> {
        let mut devices: Vec<Device> = self.devices()?.into_iter().filter(|d| d.device_key != record.device_key).collect();
        devices.push(record);
        self.save_devices(&devices)
    }

    /// 첫 번째로 맞는 기기의 `lastSeenAt`을 `now_ms`로 바꾼다. 없으면 아무것도 쓰지 않고 `false`. `state.ts:88-94`.
    pub fn touch_device(&self, device_key: &str, now_ms: u64) -> Result<bool, StateError> {
        let mut devices = self.devices()?;
        let Some(found) = devices.iter_mut().find(|d| d.device_key == device_key) else { return Ok(false) };
        found.last_seen_at = Some(iso_from_ms(now_ms));
        self.save_devices(&devices)?;
        Ok(true)
    }

    /// `deviceKey`가 `prefix`로 **시작하거나** 이름이 `prefix`와 **정확히 같은** 기기를 모두 지우고 지운 행을 돌려준다.
    /// 빈 `prefix`는 모든 기기와 맞는다(`"".startsWith`). 지운 게 없어도 파일을 다시 쓴다. `state.ts:96-101`.
    pub fn revoke_device(&self, prefix: &str) -> Result<Vec<Device>, StateError> {
        let (removed, kept): (Vec<Device>, Vec<Device>) = self.devices()?.into_iter().partition(|d| d.device_key.starts_with(prefix) || d.name == prefix);
        self.save_devices(&kept)?;
        Ok(removed)
    }

    /// 새 페어링 코드를 만들어 `pairings.json`에 덧붙인다. 만료된 행은 이때도 정리된다. `state.ts:103-113`.
    ///
    /// `ttl_ms`의 기본값은 [`DEFAULT_PAIRING_TTL_MS`]. `reusable`이면 `reusable:true`가 붙는다.
    pub fn create_pairing(&self, ttl_ms: u64, reusable: bool, now_ms: u64) -> Result<Pairing, StateError> {
        let mut pending = self.pending_pairings(now_ms)?;
        let id = b64url_encode(&random::<6>().map_err(|e| StateError::Random(e.to_string()))?);
        let secret = b64url_encode(&random::<32>().map_err(|e| StateError::Random(e.to_string()))?);
        let pairing = Pairing { id, secret, expires_at: iso_from_ms(now_ms.saturating_add(ttl_ms)), reusable, extra: Map::new() };
        pending.push(pairing.clone());
        self.save_pairings(&pending)?;
        Ok(pairing)
    }

    fn save_pairings(&self, pairings: &[Pairing]) -> Result<(), StateError> {
        let rows = pairings.iter().map(Pairing::to_value).collect();
        write_private(&self.dir.join("pairings.json"), &Value::Array(rows))
    }

    /// 만료되지 않은 페어링 코드. 만료된 행이 있으면 읽을 때마다 파일에서 지운다. `state.ts:115-122`.
    pub fn pending_pairings(&self, now_ms: u64) -> Result<Vec<Pairing>, StateError> {
        let file = self.dir.join("pairings.json");
        let all: Vec<Pairing> = self.read_rows("pairings.json")?.iter().map(|row| Pairing::from_value(row, &file)).collect::<Result<_, _>>()?;
        let total = all.len();
        let live: Vec<Pairing> = all.into_iter().filter(|p| p.is_live(now_ms)).collect();
        if live.len() != total {
            self.save_pairings(&live)?;
        }
        Ok(live)
    }

    /// 코드 `id`를 `proven`이 받아들일 때만 소비한다. 틀린 증명으로는 일회용 코드를 태울 수 없다. `reusable`은 소비하지 않는다.
    /// 조회부터 제거까지 한 번에 하므로 같은 코드로 온 두 요청 중 하나만 이긴다(프로세스 안에서). `state.ts:124-134`.
    pub fn consume_pairing<F: FnOnce(&Pairing) -> bool>(&self, id: &str, now_ms: u64, proven: F) -> Result<Option<Pairing>, StateError> {
        let pending = self.pending_pairings(now_ms)?;
        let Some(index) = pending.iter().position(|p| p.id == id) else { return Ok(None) };
        let found = match pending.get(index) {
            Some(p) if proven(p) => p.clone(),
            _ => return Ok(None),
        };
        if !found.reusable {
            let mut position = 0;
            let rest: Vec<Pairing> = pending
                .into_iter()
                .filter(|_| {
                    let keep = position != index;
                    position += 1;
                    keep
                })
                .collect();
            self.save_pairings(&rest)?;
        }
        Ok(Some(found))
    }
}

/// `hello.name`에서 기기 이름을 만든다: `String(hello.name ?? "iPhone").slice(0, 64)`. `server.ts:189`.
///
/// 길이는 UTF-16 코드 단위 64까지다. 서로게이트 쌍이 경계에 걸리면 JS는 외톨이 서로게이트를 남기지만 Rust 문자열은
/// 그것을 담을 수 없어 그 글자를 통째로 뺀다.
pub fn normalize_device_name(raw: Option<&Value>) -> String {
    let text = match raw {
        None | Some(Value::Null) => DEFAULT_DEVICE_NAME.to_string(),
        Some(value) => js_string(value),
    };
    let mut units = 0;
    let mut out = String::new();
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > MAX_DEVICE_NAME_UNITS {
            break;
        }
        out.push(ch);
    }
    out
}

/// JS의 `String(value)`에 가까운 변환. 실수는 소수부가 없으면 정수로, 아니면 Rust의 최단 표기로 쓴다(지수 표기는 JS와 다를 수 있다).
pub(crate) fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                match n.as_f64() {
                    Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
                    Some(f) => f.to_string(),
                    None => n.to_string(),
                }
            }
        }
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { js_string(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JS의 참/거짓 판정(`if (value)`).
pub(crate) fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_none_or(|f| f != 0.0 && !f.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// 파일이 없으면 `None`, 있는데 깨졌으면 오류. 원본 `readJson`(`state.ts:137-140`)은 없을 때 기본값을 주고 깨지면 던진다.
fn read_json(file: &Path) -> Result<Option<Value>, StateError> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(file, e)),
    };
    serde_json::from_str(&text).map(Some).map_err(|source| StateError::Json { path: file.to_path_buf(), source })
}

/// `<파일>.<pid>.tmp`에 0600으로 쓰고 rename한다. 내용은 2칸 들여쓰기 JSON과 줄바꿈 하나. `state.ts:142-146`.
fn write_private(file: &Path, value: &Value) -> Result<(), StateError> {
    let mut tmp_name = file.as_os_str().to_owned();
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    let mut text = serde_json::to_string_pretty(value).map_err(|source| StateError::Json { path: file.to_path_buf(), source })?;
    text.push('\n');
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&tmp, file));
    if let Err(e) = written {
        // 임시 파일이 남지 않게 치운다. 이미 원래 오류를 돌려주므로 치우기 실패는 더 알릴 것이 없다.
        let _ = fs::remove_file(&tmp);
        return Err(io_err(file, e));
    }
    Ok(())
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(year) => 29,
        _ => 28,
    }
}

/// 1970-01-01부터 센 날수 → (년, 월, 일). 그레고리력(Hinnant).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// (년, 월, 일) → 1970-01-01부터 센 날수.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 에포크 밀리초 → `new Date(ms).toISOString()`과 같은 문자열(`YYYY-MM-DDTHH:MM:SS.mmmZ`). 9999년을 넘으면 JS처럼 `+YYYYYY`.
/// 원본이 시각을 쓰는 모든 곳(`state.ts:92`, `state.ts:108`, `server.ts:190`)의 표현이다.
pub fn iso_from_ms(ms: u64) -> String {
    let days = i64::try_from(ms / 86_400_000).unwrap_or(i64::MAX / 2);
    let rem = ms % 86_400_000;
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second, milli) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000);
    if year > 9999 {
        format!("+{year:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
    }
}

/// ISO 8601 문자열 → 에포크 밀리초. `Date.parse`의 부분집합이다: `YYYY-MM-DD`(UTC), 또는 `YYYY-MM-DDTHH:MM[:SS[.fff…]]`에
/// `Z` 또는 `±HH:MM`이 붙은 것. 시간대 없는 날짜-시각(JS는 지역 시각으로 읽는다)과 확장 연도(`+YYYYYY`)는 `None`이다.
/// 소수부는 앞 세 자리만 쓴다(JS와 같다). `state.ts:119`의 `Date.parse(p.expiresAt)`.
pub fn ms_from_iso(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let digits = b.get(from..from + len)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(digits.iter().fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0')))
    };
    let year = num(0, 4)?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let (month, day) = (num(5, 2)?, num(8, 2)?);
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let date_ms = days_from_civil(year, month, day) * 86_400_000;
    if b.len() == 10 {
        return Some(date_ms);
    }
    if b.get(10) != Some(&b'T') || b.get(13) != Some(&b':') {
        return None;
    }
    let (hour, minute) = (num(11, 2)?, num(14, 2)?);
    let (mut second, mut milli, mut pos) = (0, 0, 16);
    if b.get(16) == Some(&b':') {
        second = num(17, 2)?;
        pos = 19;
        if b.get(19) == Some(&b'.') {
            let frac = b.get(20..)?;
            let len = frac.iter().take_while(|c| c.is_ascii_digit()).count();
            if len == 0 {
                return None;
            }
            for i in 0..3 {
                milli = milli * 10 + frac.get(i).filter(|_| i < len).map_or(0, |d| i64::from(d - b'0'));
            }
            pos = 20 + len;
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let offset_ms = match b.get(pos..)? {
        [b'Z'] => 0,
        [sign @ (b'+' | b'-'), ..] if b.len() == pos + 6 && b.get(pos + 3) == Some(&b':') => {
            let (oh, om) = (num(pos + 1, 2)?, num(pos + 4, 2)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let magnitude = (oh * 60 + om) * 60_000;
            if *sign == b'-' { -magnitude } else { magnitude }
        }
        _ => return None,
    };
    Some(date_ms + hour * 3_600_000 + minute * 60_000 + second * 1000 + milli - offset_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_700_000_000_000; // 2023-11-14T22:13:20.000Z

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let dir = std::env::temp_dir().join(format!("gjc-mobile-state-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Tmp(dir)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn open(tag: &str) -> (Tmp, Home) {
        let tmp = Tmp::new(tag);
        let home = Home::open(tmp.0.join("home")).unwrap();
        (tmp, home)
    }

    #[test]
    fn 새_디렉터리에서_host_json이_원본_형식으로_만들어지고_다시_열면_같은_키가_나온다() {
        let (_tmp, home) = open("host");
        let first = home.host().unwrap();
        let file = home.dir().join("host.json");
        assert_eq!(first.host_id.len(), 16, "12바이트 base64url");
        let text = fs::read_to_string(&file).unwrap();
        let obj: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(obj.as_object().unwrap().keys().collect::<Vec<_>>(), ["v", "hostId", "publicKey", "privateKey"]);
        assert!(text.starts_with("{\n  \"v\": 1,\n  \"hostId\": \""), "2칸 들여쓰기: {text}");
        assert!(text.ends_with("\"\n}\n"), "끝에 줄바꿈 하나: {text:?}");
        assert_eq!(obj["publicKey"], b64url_encode(&first.key_pair.public));
        assert_eq!(obj["privateKey"], b64url_encode(&first.key_pair.secret_bytes()));

        let again = Home::open(home.dir()).unwrap().host().unwrap();
        assert_eq!(again.host_id, first.host_id);
        assert_eq!(again.key_pair.public, first.key_pair.public);
        assert_eq!(again.key_pair.secret_bytes(), first.key_pair.secret_bytes());
        assert_eq!(fs::read_to_string(&file).unwrap(), text, "읽기만 하면 파일이 바뀌지 않는다");
    }

    #[test]
    fn 디렉터리는_0700이고_파일은_0600이며_이미_있는_넓은_권한도_좁힌다() {
        let tmp = Tmp::new("perm");
        let dir = tmp.0.join("a/b/home");
        let home = Home::open(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&tmp.0.join("a")), 0o700, "상위 디렉터리도 0700으로 만든다");
        home.host().unwrap();
        home.create_pairing(DEFAULT_PAIRING_TTL_MS, false, NOW).unwrap();
        home.upsert_device(Device::new("k", "n", "t")).unwrap();
        for name in ["host.json", "pairings.json", "devices.json"] {
            assert_eq!(mode(&dir.join(name)), 0o600, "{name}");
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        Home::open(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.ends_with(".tmp")).collect();
        assert!(leftovers.is_empty(), "임시 파일이 남았다: {leftovers:?}");
    }

    #[test]
    fn 깨진_host_json과_어긋난_공개키는_오류이고_파일을_덮어쓰지_않는다() {
        let (_tmp, home) = open("badhost");
        let file = home.dir().join("host.json");
        fs::write(&file, "{\"v\":1,").unwrap();
        assert!(matches!(home.host(), Err(StateError::Json { .. })));
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"v\":1,", "깨진 파일을 새 키로 덮어쓰지 않는다");

        let key = KeyPair::from_secret([5; 32]);
        let other = KeyPair::from_secret([6; 32]);
        let body = json!({"v": 1, "hostId": "AAAAAAAAAAAAAAAA", "publicKey": b64url_encode(&other.public), "privateKey": b64url_encode(&key.secret_bytes())});
        fs::write(&file, body.to_string()).unwrap();
        assert!(matches!(home.host(), Err(StateError::Format { .. })));
        let body = json!({"v": 1, "hostId": "AAAAAAAAAAAAAAAA", "publicKey": b64url_encode(&key.public), "privateKey": "AAAA"});
        fs::write(&file, body.to_string()).unwrap();
        assert!(matches!(home.host(), Err(StateError::Format { .. })), "짧은 비밀키");
        let body = json!({"v": 1, "hostId": "AAAAAAAAAAAAAAAA", "publicKey": b64url_encode(&key.public), "privateKey": b64url_encode(&key.secret_bytes())});
        fs::write(&file, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        let host = home.host().unwrap();
        assert_eq!((host.host_id.as_str(), host.key_pair.public), ("AAAAAAAAAAAAAAAA", key.public), "원본이 쓴 모양을 읽는다");
    }

    #[test]
    fn 원본_형식으로_손으로_쓴_devices_json을_읽고_모르는_필드를_보존해_다시_쓴다() {
        let (_tmp, home) = open("devread");
        let raw = "[\n  {\n    \"deviceKey\": \"AAAA\",\n    \"name\": \"내 폰 🙂\",\n    \"pairedAt\": \"2026-01-02T03:04:05.678Z\",\n    \"lastSeenAt\": \"2026-02-03T04:05:06.789Z\",\n    \"os\": \"ios\"\n  },\n  {\n    \"deviceKey\": \"BBBB\",\n    \"name\": \"x\",\n    \"pairedAt\": \"2026-01-01T00:00:00.000Z\"\n  }\n]\n";
        fs::write(home.dir().join("devices.json"), raw).unwrap();
        let devices = home.devices().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "내 폰 🙂");
        assert_eq!(devices[0].last_seen_at.as_deref(), Some("2026-02-03T04:05:06.789Z"));
        assert_eq!(devices[0].extra.get("os"), Some(&json!("ios")));
        assert_eq!(devices[1].last_seen_at, None);
        assert_eq!(home.find_device("BBBB").unwrap().unwrap().name, "x");
        assert!(home.find_device("CCCC").unwrap().is_none());

        home.save_devices(&devices).unwrap();
        assert_eq!(fs::read_to_string(home.dir().join("devices.json")).unwrap(), raw, "읽고 쓰면 바이트가 그대로다");
    }

    #[test]
    fn upsert는_옛_행을_지우고_뒤에_붙여_pairedat을_갱신하고_lastseen을_버린다() {
        let (_tmp, home) = open("upsert");
        home.upsert_device(Device::new("A", "a", "2026-01-01T00:00:00.000Z")).unwrap();
        home.upsert_device(Device::new("B", "b", "2026-01-02T00:00:00.000Z")).unwrap();
        assert!(home.touch_device("A", NOW).unwrap());
        assert_eq!(home.find_device("A").unwrap().unwrap().last_seen_at.as_deref(), Some("2023-11-14T22:13:20.000Z"));
        home.upsert_device(Device::new("A", "새 이름", "2026-03-01T00:00:00.000Z")).unwrap();
        let devices = home.devices().unwrap();
        assert_eq!(devices.iter().map(|d| d.device_key.as_str()).collect::<Vec<_>>(), ["B", "A"]);
        assert_eq!(devices[1], Device::new("A", "새 이름", "2026-03-01T00:00:00.000Z"));
        assert!(!home.touch_device("없음", NOW).unwrap());
        assert_eq!(home.devices().unwrap(), devices, "없는 기기를 touch해도 아무것도 바뀌지 않는다");
    }

    #[test]
    fn 기기_이름은_기본값과_64_utf16_단위_한도와_js_문자열_변환을_따른다() {
        assert_eq!(normalize_device_name(None), "iPhone");
        assert_eq!(normalize_device_name(Some(&Value::Null)), "iPhone");
        assert_eq!(normalize_device_name(Some(&json!(""))), "", "빈 문자열은 `??`를 통과한다");
        assert_eq!(normalize_device_name(Some(&json!("가".repeat(70)))), "가".repeat(64));
        // 이모지는 UTF-16 두 단위다: 63 + 🙂 = 65 단위라 이모지는 빠진다.
        assert_eq!(normalize_device_name(Some(&json!(format!("{}🙂", "a".repeat(63))))), "a".repeat(63));
        assert_eq!(normalize_device_name(Some(&json!(format!("{}🙂", "a".repeat(62))))), format!("{}🙂", "a".repeat(62)));
        assert_eq!(normalize_device_name(Some(&json!(42))), "42");
        assert_eq!(normalize_device_name(Some(&json!(true))), "true");
        assert_eq!(normalize_device_name(Some(&json!([1, null, "x"]))), "1,,x");
        assert_eq!(normalize_device_name(Some(&json!({"a": 1}))), "[object Object]");
    }

    #[test]
    fn revoke는_키_접두사나_이름_정확_일치만_지우고_지운_행을_돌려준다() {
        let (_tmp, home) = open("revoke");
        for (key, name) in [("abcdef", "폰"), ("abxyz", "태블릿"), ("zzz", "ab"), ("qqq", "폰2")] {
            home.upsert_device(Device::new(key, name, "t")).unwrap();
        }
        assert!(home.revoke_device("없는것").unwrap().is_empty());
        assert_eq!(home.devices().unwrap().len(), 4);
        // 이름은 접두사가 아니라 정확히 같아야 한다: "폰"은 "폰2"를 지우지 않는다.
        let removed = home.revoke_device("폰").unwrap();
        assert_eq!(removed.iter().map(|d| d.device_key.as_str()).collect::<Vec<_>>(), ["abcdef"]);
        // "ab"는 키 접두사(abxyz)와 이름 일치(zzz) 둘 다 지운다.
        let removed = home.revoke_device("ab").unwrap();
        assert_eq!(removed.iter().map(|d| d.device_key.as_str()).collect::<Vec<_>>(), ["abxyz", "zzz"]);
        assert_eq!(home.devices().unwrap().iter().map(|d| d.device_key.as_str()).collect::<Vec<_>>(), ["qqq"]);
        assert_eq!(home.revoke_device("").unwrap().len(), 1, "빈 접두사는 전부 지운다");
        assert!(home.devices().unwrap().is_empty());
    }

    #[test]
    fn 파일이_없으면_빈_목록이고_아무것도_만들지_않는다() {
        let (_tmp, home) = open("nofile");
        assert!(home.devices().unwrap().is_empty());
        assert!(home.pending_pairings(NOW).unwrap().is_empty());
        assert!(home.find_device("x").unwrap().is_none());
        assert!(!home.dir().join("devices.json").exists());
        assert!(!home.dir().join("pairings.json").exists());
    }

    #[test]
    fn 원본_형식의_pairings_json을_읽고_만료_행은_읽을_때_파일에서_지운다() {
        let (_tmp, home) = open("pairread");
        let raw = "[\n  {\n    \"id\": \"old\",\n    \"secret\": \"s1\",\n    \"expiresAt\": \"2023-11-14T22:13:19.999Z\"\n  },\n  {\n    \"id\": \"edge\",\n    \"secret\": \"s2\",\n    \"expiresAt\": \"2023-11-14T22:13:20.000Z\"\n  },\n  {\n    \"id\": \"demo\",\n    \"secret\": \"s3\",\n    \"expiresAt\": \"2023-12-14T22:13:20.000Z\",\n    \"reusable\": true,\n    \"note\": 7\n  },\n  {\n    \"id\": \"live\",\n    \"secret\": \"s4\",\n    \"expiresAt\": \"2023-11-14T22:23:20.000Z\"\n  },\n  {\n    \"id\": \"nodate\",\n    \"secret\": \"s5\"\n  }\n]\n";
        let file = home.dir().join("pairings.json");
        fs::write(&file, raw).unwrap();
        let live = home.pending_pairings(NOW).unwrap();
        assert_eq!(live.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["demo", "live"], "만료 시각과 같은 순간은 만료(`>`), 날짜 없는 행도 만료");
        assert!(live[0].reusable && !live[1].reusable);
        assert_eq!(live[0].extra.get("note"), Some(&json!(7)));
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(on_disk.as_array().unwrap().len(), 2, "정리한 결과가 파일에 반영된다");
        assert_eq!(on_disk[0]["note"], 7);
        assert_eq!(on_disk[0].as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "secret", "expiresAt", "reusable", "note"]);
        let before = fs::read_to_string(&file).unwrap();
        home.pending_pairings(NOW).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), before, "정리할 게 없으면 다시 쓰지 않는다");
    }

    #[test]
    fn 코드를_만들면_id_secret_길이와_ttl과_키_순서가_원본과_같다() {
        let (_tmp, home) = open("create");
        let a = home.create_pairing(DEFAULT_PAIRING_TTL_MS, false, NOW).unwrap();
        let b = home.create_pairing(30 * 24 * 60 * 60_000, true, NOW).unwrap();
        assert_eq!((a.id.len(), a.secret.len()), (8, 43));
        assert_ne!(a.id, b.id);
        assert_eq!(a.expires_at, "2023-11-14T22:23:20.000Z");
        assert_eq!(b.expires_at, "2023-12-14T22:13:20.000Z");
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(home.dir().join("pairings.json")).unwrap()).unwrap();
        assert_eq!(on_disk[0].as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "secret", "expiresAt"], "reusable이 아니면 키가 없다");
        assert_eq!(on_disk[1].as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "secret", "expiresAt", "reusable"]);
        assert_eq!(on_disk[1]["reusable"], true);
        // 새 코드를 만들 때도 만료 행이 정리된다.
        let later = NOW + DEFAULT_PAIRING_TTL_MS + 1;
        home.create_pairing(DEFAULT_PAIRING_TTL_MS, false, later).unwrap();
        let ids: Vec<String> = home.pending_pairings(later).unwrap().into_iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(!ids.contains(&a.id) && ids.contains(&b.id));
    }

    #[test]
    fn 소비는_증명이_맞을_때만_일회용을_지우고_reusable은_남긴다() {
        let (_tmp, home) = open("consume");
        let once = home.create_pairing(DEFAULT_PAIRING_TTL_MS, false, NOW).unwrap();
        let demo = home.create_pairing(DEFAULT_PAIRING_TTL_MS, true, NOW).unwrap();
        assert!(home.consume_pairing("없는id", NOW, |_| true).unwrap().is_none());
        assert!(home.consume_pairing(&once.id, NOW, |_| false).unwrap().is_none(), "증명이 틀리면 태우지 않는다");
        assert_eq!(home.pending_pairings(NOW).unwrap().len(), 2);
        let got = home.consume_pairing(&once.id, NOW, |p| p.secret == once.secret).unwrap().unwrap();
        assert_eq!(got, once);
        assert!(home.consume_pairing(&once.id, NOW, |_| true).unwrap().is_none(), "같은 코드는 한 번만");
        for _ in 0..3 {
            assert!(home.consume_pairing(&demo.id, NOW, |_| true).unwrap().is_some(), "reusable은 계속 소비된다");
        }
        assert_eq!(home.pending_pairings(NOW).unwrap(), vec![demo.clone()]);
        assert!(home.consume_pairing(&demo.id, NOW + DEFAULT_PAIRING_TTL_MS, |_| true).unwrap().is_none(), "만료되면 소비할 수 없다");
    }

    #[test]
    fn 깨진_json이나_모양이_틀린_파일은_조용히_비우지_않고_오류다() {
        let (_tmp, home) = open("broken");
        let devices = home.dir().join("devices.json");
        let pairings = home.dir().join("pairings.json");
        fs::write(&devices, "[{\"deviceKey\":").unwrap();
        fs::write(&pairings, "not json").unwrap();
        assert!(matches!(home.devices(), Err(StateError::Json { .. })));
        assert!(matches!(home.find_device("x"), Err(StateError::Json { .. })));
        assert!(matches!(home.upsert_device(Device::new("a", "b", "c")), Err(StateError::Json { .. })));
        assert!(matches!(home.pending_pairings(NOW), Err(StateError::Json { .. })));
        assert!(matches!(home.create_pairing(1, false, NOW), Err(StateError::Json { .. })));
        assert_eq!(fs::read_to_string(&devices).unwrap(), "[{\"deviceKey\":", "실패해도 파일을 덮어쓰지 않는다");
        assert_eq!(fs::read_to_string(&pairings).unwrap(), "not json");

        fs::write(&devices, "{\"deviceKey\":\"a\"}").unwrap();
        assert!(matches!(home.devices(), Err(StateError::Format { .. })), "배열이 아님");
        fs::write(&devices, "[{\"deviceKey\":\"a\",\"name\":\"n\"}]").unwrap();
        assert!(matches!(home.devices(), Err(StateError::Format { .. })), "pairedAt 없음");
        fs::write(&devices, "[1]").unwrap();
        assert!(matches!(home.devices(), Err(StateError::Format { .. })), "객체가 아닌 행");
        fs::write(&pairings, "[{\"id\":\"a\",\"expiresAt\":\"2099-01-01T00:00:00.000Z\"}]").unwrap();
        assert!(matches!(home.pending_pairings(NOW), Err(StateError::Format { .. })), "secret 없음");
    }

    #[test]
    fn 기본_디렉터리는_gjcm_home을_먼저_쓰고_빈_값은_없는_것으로_본다() {
        let (g, h) = (OsString::from("/data/gjcm"), OsString::from("/home/me"));
        assert_eq!(default_dir(Some(&g), Some(&h)), Some(PathBuf::from("/data/gjcm")));
        assert_eq!(default_dir(None, Some(&h)), Some(PathBuf::from("/home/me/.gjc-mobile")));
        assert_eq!(default_dir(Some(OsStr::new("")), Some(&h)), Some(PathBuf::from("/home/me/.gjc-mobile")));
        assert_eq!(default_dir(None, None), None);
        assert_eq!(default_dir(Some(OsStr::new("")), Some(OsStr::new(""))), None);
    }

    #[test]
    fn iso_변환은_to_iso_string과_같고_역변환이_맞다() {
        assert_eq!(iso_from_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_from_ms(NOW + 123), "2023-11-14T22:13:20.123Z");
        assert_eq!(iso_from_ms(951_782_400_000), "2000-02-29T00:00:00.000Z", "400년 윤년");
        assert_eq!(iso_from_ms(1_709_164_799_999), "2024-02-28T23:59:59.999Z");
        assert_eq!(iso_from_ms(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
        assert_eq!(iso_from_ms(253_402_300_799_999), "9999-12-31T23:59:59.999Z");
        assert_eq!(iso_from_ms(253_402_300_800_000), "+010000-01-01T00:00:00.000Z");
        for ms in [0, 1, 86_399_999, 951_782_400_000, 1_709_164_800_000, NOW + 123, 4_102_444_800_000, 253_402_300_799_999] {
            assert_eq!(ms_from_iso(&iso_from_ms(ms)), Some(i64::try_from(ms).unwrap()), "{ms}");
        }
        assert_eq!(ms_from_iso("2023-11-15T07:13:20.123+09:00"), Some(i64::try_from(NOW).unwrap() + 123));
        assert_eq!(ms_from_iso("2023-11-14T16:43:20-05:30"), Some(i64::try_from(NOW).unwrap()));
        assert_eq!(ms_from_iso("2023-11-14T22:13Z"), Some(i64::try_from(NOW).unwrap() - 20_000));
        assert_eq!(ms_from_iso("2023-11-14T22:13:20.1239999Z"), Some(i64::try_from(NOW).unwrap() + 123), "소수부는 세 자리까지");
        assert_eq!(ms_from_iso("2023-11-14T22:13:20.5Z"), Some(i64::try_from(NOW).unwrap() + 500));
        assert_eq!(ms_from_iso("2023-11-14"), Some(1_699_920_000_000), "날짜만 있으면 UTC");
        assert_eq!(ms_from_iso("1969-12-31T23:59:59.000Z"), Some(-1000));
        for bad in ["", "garbage", "2023-02-30T00:00:00Z", "2023-13-01T00:00:00Z", "2023-11-14T22:13:20", "2023-11-14T24:00:00Z", "2023-11-14T22:13:20.Z", "2023-11-14 22:13:20Z", "+010000-01-01T00:00:00.000Z", "2023-11-14T22:13:20+0900", "2023-11-14T22:13:20Zjunk"] {
            assert_eq!(ms_from_iso(bad), None, "{bad:?}");
        }
        assert_eq!(ms_from_iso("2024-02-29"), Some(1_709_164_800_000));
        assert_eq!(ms_from_iso("2023-02-29"), None, "평년에 2월 29일은 없다");
    }
}
