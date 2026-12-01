//! 설치 호스트 id. 원본 `config/machine-identity.ts`(`loadInstallationHostId`·`loadLegacyInstallationHostId`)와
//! `sdk/broker/lock-host-identity.ts`(`brokerLockHostIdentity`)의 Linux 갈래.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::{Result, io};

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

fn write_secret_exclusive(target: &Path, secret: &str) -> std::io::Result<()> {
    let mut handle = OpenOptions::new().write(true).create_new(true).mode(0o600).open(target)?;
    handle.write_all(format!("{secret}\n").as_bytes())?;
    handle.set_permissions(fs::Permissions::from_mode(0o600))?;
    handle.sync_all()
}

/// `<설정 루트>/machine-identity.secret`(원본 `loadInstallationSecret`): 없으면 무작위 32바이트를 임시 파일에 쓰고 하드링크로 올린다.
/// 하드링크를 못 쓰는 파일시스템(EPERM·EOPNOTSUPP·ENOSYS·EXDEV)이면 배타 생성으로 쓴다.
fn installation_secret(config_root: &Path) -> Result<String> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(config_root).map_err(io)?;
    fs::set_permissions(config_root, fs::Permissions::from_mode(0o700)).map_err(io)?;
    let file = config_root.join("machine-identity.secret");
    let mut unsettled = 0;
    loop {
        match fs::symlink_metadata(&file) {
            Ok(before) => {
                if !before.is_file() {
                    return Err(format!("installation identity secret is not a regular file at {}", file.display()));
                }
                let mut handle = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&file).map_err(io)?;
                use std::os::unix::fs::MetadataExt;
                let stat = handle.metadata().map_err(io)?;
                if !stat.is_file() || stat.dev() != before.dev() || stat.ino() != before.ino() {
                    return Err(format!("installation identity secret changed while opening at {}", file.display()));
                }
                let _ = handle.set_permissions(fs::Permissions::from_mode(0o600));
                let mut text = String::new();
                handle.read_to_string(&mut text).map_err(io)?;
                let secret = text.trim().to_string();
                if is_hex(&secret, 64) {
                    return Ok(secret);
                }
                if unsettled < 4 {
                    unsettled += 1;
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                return Err(format!("installation identity secret is malformed at {}", file.display()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
        let mut random = [0u8; 32];
        File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut random)).map_err(io)?;
        let secret = hex(&random);
        let temporary = config_root.join(format!(".machine-identity.secret-{}", uuid::Uuid::new_v4().simple()));
        let outcome = (|| -> Result<Option<String>> {
            write_secret_exclusive(&temporary, &secret).map_err(io)?;
            match fs::hard_link(&temporary, &file) {
                Ok(()) => {
                    sync_dir(config_root);
                    Ok(Some(secret.clone()))
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EXDEV)) => match write_secret_exclusive(&file, &secret) {
                    Ok(()) => {
                        sync_dir(config_root);
                        Ok(Some(secret.clone()))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
                    Err(e) => Err(io(e)),
                },
                Err(e) => Err(io(e)),
            }
        })();
        let _ = fs::remove_file(&temporary);
        if let Some(secret) = outcome? {
            return Ok(secret);
        }
    }
}

/// 원본 `loadRawMachineIdentity`(linux): `/etc/machine-id`, `/var/lib/dbus/machine-id` 중 32자리 16진·0이 아닌 첫 값.
fn raw_machine_identity() -> Result<String> {
    for file in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        match fs::read_to_string(file) {
            Ok(text) => {
                let value = text.trim().to_lowercase();
                if is_hex(&value, 32) && !value.bytes().all(|b| b == b'0') {
                    return Ok(value);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
    }
    Err("machine-local identity is unavailable or malformed".into())
}

/// 원본 `loadInstallationHostId`: HMAC-SHA256(설치 비밀, `gajae-code:machine-identity:v2\0` + 기계 id).
pub fn installation_host_id(config_root: &Path) -> Result<String> {
    let raw = raw_machine_identity()?;
    let secret = installation_secret(config_root)?;
    let key: Vec<u8> = (0..32).map(|i| u8::from_str_radix(&secret[i * 2..i * 2 + 2], 16).unwrap_or(0)).collect();
    Ok(hex(&hmac_sha256(&key, &[b"gajae-code:machine-identity:v2\0", raw.as_bytes()])))
}

/// 원본 `loadLegacyInstallationHostId`: SHA-256(`gajae-code:telegram-daemon:machine-identity:v1\0` + 기계 id).
pub fn legacy_installation_host_id() -> Result<String> {
    let raw = raw_machine_identity()?;
    let mut hasher = Sha256::new();
    hasher.update(b"gajae-code:telegram-daemon:machine-identity:v1\0");
    hasher.update(raw.as_bytes());
    Ok(hex(&hasher.finalize()))
}

/// 원본 `BrokerLockHostIdentity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerLockHostIdentity {
    pub owner_host_id: String,
    pub previous_owner_host_ids: Vec<String>,
}

/// 원본 `brokerLockHostIdentity(agentDir)`: 설정 루트는 `<agentDir>/sdk`, 옛 id가 다르면 `previousOwnerHostIds`에 든다.
pub fn broker_lock_host_identity(agent_dir: &Path) -> Result<BrokerLockHostIdentity> {
    let coordination_root: PathBuf = std::path::absolute(agent_dir.join("sdk")).map_err(io)?;
    let owner = installation_host_id(&coordination_root)?;
    let legacy = legacy_installation_host_id()?;
    let previous = if legacy == owner { vec![] } else { vec![legacy] };
    Ok(BrokerLockHostIdentity { owner_host_id: owner, previous_owner_host_ids: previous })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        assert_eq!(hex(&mac), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn host_id_is_stable_and_secret_persists() {
        if raw_machine_identity().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sdk");
        let a = installation_host_id(&root).unwrap();
        let b = installation_host_id(&root).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        let mode = fs::metadata(root.join("machine-identity.secret")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let other = tempfile::tempdir().unwrap();
        assert_ne!(a, installation_host_id(&other.path().join("sdk")).unwrap());
    }
}
