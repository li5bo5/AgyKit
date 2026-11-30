//! 账号详情文件 AES-256-GCM 静态加密封装。
//!
//! 索引摘要文件保持明文；仅单账号详情 JSON 加密落盘，兼容读取历史明文文件并在下次保存时转为密文。

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::{engine::general_purpose, Engine as _};
use rand::RngCore;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const KEY_FILE: &str = "secure-account-storage.key";
const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SecureAccountEnvelope {
    version: u32,
    kind: String,
    algorithm: String,
    key_id: String,
    nonce: String,
    ciphertext: String,
    encrypted_at: i64,
}

fn key_path() -> Result<PathBuf, String> {
    Ok(crate::modules::data_paths::get_data_dir()?.join(KEY_FILE))
}

fn read_or_create_key() -> Result<[u8; 32], String> {
    let path = key_path()?;
    read_or_create_key_at(&path)
}

fn read_key(path: &Path) -> Result<[u8; 32], String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("读取账号详情加密密钥失败: {}", e))?;
    let bytes = general_purpose::STANDARD
        .decode(raw.trim())
        .map_err(|e| format!("解析账号详情加密密钥失败: {}", e))?;
    bytes
        .try_into()
        .map_err(|_| "账号详情加密密钥长度无效".to_string())
}

fn read_or_create_key_at(path: &Path) -> Result<[u8; 32], String> {
    if path.exists() {
        return read_key(path);
    }
    // 首次创建密钥时使用跨进程排他文件锁，避免并发初始化产生冲突密钥
    let lock_path = path.with_extension("key.lock");
    if lock_path.is_symlink() {
        return Err("账号详情加密密钥锁无效".into());
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| format!("创建账号详情加密密钥锁失败: {}", e))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .map_err(|_| "账号详情加密密钥正在初始化，请重试".to_string())?;
    if path.exists() {
        return read_key(path);
    }

    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    let encoded = general_purpose::STANDARD.encode(key);
    crate::modules::atomic_write::write_secret_string_atomic(path, &encoded)
        .map_err(|e| format!("写入账号详情加密密钥失败: {}", e))?;
    Ok(key)
}

fn cipher() -> Result<Aes256Gcm, String> {
    Aes256Gcm::new_from_slice(&read_or_create_key()?)
        .map_err(|e| format!("初始化账号详情加密失败: {}", e))
}

fn decrypt_envelope<T: DeserializeOwned>(
    envelope: &SecureAccountEnvelope,
    cipher: Aes256Gcm,
) -> Result<T, String> {
    if envelope.version != VERSION || envelope.algorithm != "AES-256-GCM" {
        return Err("账号详情加密版本不受支持".to_string());
    }
    let nonce = general_purpose::STANDARD
        .decode(envelope.nonce.trim())
        .map_err(|e| format!("解析账号详情 nonce 失败: {}", e))?;
    if nonce.len() != 12 {
        return Err("账号详情 nonce 长度无效".to_string());
    }
    let ciphertext = general_purpose::STANDARD
        .decode(envelope.ciphertext.trim())
        .map_err(|e| format!("解析账号详情密文失败: {}", e))?;
    let plaintext = cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|e| format!("解密账号详情失败: {:?}", e))?;
    serde_json::from_slice(&plaintext).map_err(|e| format!("解析账号详情明文失败: {}", e))
}

pub fn serialize_account_file<T: Serialize>(kind: &str, account: &T) -> Result<String, String> {
    let plaintext =
        serde_json::to_vec(account).map_err(|e| format!("序列化账号详情失败: {}", e))?;
    let mut nonce_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let ciphertext = cipher()?
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext.as_ref())
        .map_err(|e| format!("加密账号详情失败: {:?}", e))?;
    let envelope = SecureAccountEnvelope {
        version: VERSION,
        kind: kind.to_string(),
        algorithm: "AES-256-GCM".to_string(),
        key_id: "local-secure-account-storage-v1".to_string(),
        nonce: general_purpose::STANDARD.encode(nonce_bytes),
        ciphertext: general_purpose::STANDARD.encode(ciphertext),
        encrypted_at: chrono::Utc::now().timestamp(),
    };
    serde_json::to_string_pretty(&envelope).map_err(|e| format!("序列化账号详情密文失败: {}", e))
}

/// 写入单账号详情并保留单调递增的 last_switched_at；若原磁盘文件损坏，仅记 warn 并允许新有效快照自愈覆盖
pub(crate) fn write_account_preserving_switch_time<T: Serialize>(
    path: &Path,
    kind: &str,
    account: &T,
) -> Result<(), String> {
    let mut next = serde_json::to_value(account).map_err(|error| error.to_string())?;
    crate::modules::atomic_write::update_string_atomic(path, |current| {
        if let Some(current) = current {
            let current = current.strip_prefix('\u{feff}').unwrap_or(current);
            let previous_res: Result<serde_json::Value, String> =
                serde_json::from_str::<serde_json::Value>(current)
                    .map_err(|error| format!("读取账号切号记录失败: {error}"))
                    .and_then(|envelope| {
                        if envelope.get("ciphertext").is_some() {
                            deserialize_encrypted_snapshot::<serde_json::Value>(current)
                        } else {
                            Ok(envelope)
                        }
                    });
            match previous_res {
                Ok(previous) if previous.get("id") == next.get("id") => {
                    let timestamp = previous
                        .get("last_switched_at")
                        .and_then(serde_json::Value::as_i64)
                        .max(
                            next.get("last_switched_at")
                                .and_then(serde_json::Value::as_i64),
                        );
                    if let Some(timestamp) = timestamp {
                        next["last_switched_at"] = timestamp.into();
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    crate::modules::logger::log_warn(&format!(
                        "[SecureStorage] 读取旧账号快照失败，将以新有效快照自愈覆盖: path={}, err={}",
                        path.display(),
                        err
                    ));
                }
            }
        }
        serialize_account_file(kind, &next)
    })
}

/// 使用同目录 AES-256-GCM 主密钥将敏感字符串写入独立无 .bak 密文文件；为空时原子移除
pub fn write_encrypted_secret_string(
    path: &Path,
    kind: &str,
    plaintext: &str,
) -> Result<(), String> {
    let trimmed = plaintext.trim();
    if trimmed.is_empty() {
        let _ = crate::modules::atomic_write::remove_file_locked(path)?;
        return Ok(());
    }
    let payload = serialize_account_file(kind, &trimmed)?;
    crate::modules::atomic_write::write_secret_string_atomic(path, &payload)
}

/// 读取独立密文文件中的敏感字符串（文件不存在返回 Ok(None)）
pub fn read_encrypted_secret_string(path: &Path) -> Result<Option<String>, String> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取加密配置失败: {}", error)),
    };
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let decoded: String = deserialize_encrypted_snapshot(trimmed)?;
    let normalized = decoded.trim().to_string();
    if normalized.is_empty() {
        Ok(None)
    } else {
        Ok(Some(normalized))
    }
}

/// 解密单账号密文快照（不覆盖文件、不重建缺失密钥，便于先校验再决定是否从备份恢复）
pub(crate) fn deserialize_encrypted_snapshot<T: DeserializeOwned>(
    content: &str,
) -> Result<T, String> {
    let envelope: SecureAccountEnvelope = serde_json::from_str(content)
        .map_err(|error| format!("Invalid encrypted account snapshot: {error}"))?;
    let cipher = Aes256Gcm::new_from_slice(&read_key(&key_path()?)?)
        .map_err(|error| format!("Cannot initialize snapshot decryption: {error}"))?;
    decrypt_envelope(&envelope, cipher)
}

