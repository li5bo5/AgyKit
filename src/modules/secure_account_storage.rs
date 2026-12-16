//! 单账号详情与敏感配置 AES-256-GCM 加密存储（索引明文；兼容读取历史明文，下次保存自动转密文）

use aes_gcm::aead::{rand_core::RngCore, Aead, OsRng};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::{engine::general_purpose, Engine as _};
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
    // 首次创建密钥时使用跨进程排他文件锁阻塞排队，避免并发初始化产生冲突密钥或瞬时假失败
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
    lock.lock()
        .map_err(|e| format!("获取账号详情加密密钥锁失败: {}", e))?;
    if path.exists() {
        return read_key(path);
    }

    let mut key = [0u8; 32];
    OsRng.fill_bytes(&mut key);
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

fn serialize_account_file<T: Serialize>(kind: &str, account: &T) -> Result<String, String> {
    let plaintext =
        serde_json::to_vec(account).map_err(|e| format!("序列化账号详情失败: {}", e))?;
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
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

/// 直接以 AES-256-GCM 加密并原子落盘（调用方已在 ACCOUNT_INDEX_LOCK 内基于最新磁盘对象更新）
pub(crate) fn write_account_encrypted(
    path: &Path,
    kind: &str,
    account: &crate::models::Account,
) -> Result<(), String> {
    let payload = serialize_account_file(kind, account)?;
    crate::modules::atomic_write::write_string_atomic(path, &payload)
}

/// 复用主密钥加密写入独立无 .bak 文件；空串时原子删除目标文件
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

fn decrypt_loaded_envelope<T: DeserializeOwned>(
    envelope: &SecureAccountEnvelope,
) -> Result<T, String> {
    let cipher = Aes256Gcm::new_from_slice(&read_key(&key_path()?)?)
        .map_err(|error| format!("Cannot initialize snapshot decryption: {error}"))?;
    decrypt_envelope(envelope, cipher)
}

/// 单遍尝试按加密信封解密，非加密信封时回退按历史明文 JSON 反序列化
pub(crate) fn decode_envelope_or_plaintext<T: DeserializeOwned>(
    content: &str,
) -> Result<T, String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    if let Ok(envelope) = serde_json::from_str::<SecureAccountEnvelope>(content) {
        return decrypt_loaded_envelope(&envelope);
    }
    serde_json::from_str::<T>(content).map_err(|e| format!("解析账号数据失败: {}", e))
}

/// 纯只读解密，不自动创建缺失密钥，供独立密文配置读取
fn deserialize_encrypted_snapshot<T: DeserializeOwned>(content: &str) -> Result<T, String> {
    let envelope: SecureAccountEnvelope = serde_json::from_str(content)
        .map_err(|error| format!("Invalid encrypted account snapshot: {error}"))?;
    decrypt_loaded_envelope(&envelope)
}

