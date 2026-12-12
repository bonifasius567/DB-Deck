//! Encryption of connection settings in config.toml.
//!
//! Each value is sealed on its own with XChaCha20-Poly1305 and written as
//! `enc:v1:<base64 of nonce + ciphertext>`. The 256-bit key is created on
//! first use and kept in the desktop keyring (Secret Service: GNOME Keyring,
//! KWallet, ...). Without a keyring it is kept in an owner-only key file
//! (`~/.local/share/dbdeck/key`) instead, with a warning. `DBDECK_KEY_FILE`
//! forces a key file.
//!
//! A new key is only created when asked to (`create`): config.toml that already
//! holds sealed values must never be paired with a fresh, wrong key.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce, aead::Aead};

/// Marks a sealed value.
pub const PREFIX: &str = "enc:v1:";
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;

/// Keyring item attributes that identify the key.
const ATTRS: [(&str, &str); 2] = [("application", "dbdeck"), ("purpose", "config-encryption")];
const ITEM_LABEL: &str = "DB Deck configuration key";

pub fn is_sealed(s: &str) -> bool {
    s.starts_with(PREFIX)
}

pub struct Cipher {
    aead: XChaCha20Poly1305,
}

impl Cipher {
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        Self {
            aead: XChaCha20Poly1305::new_from_slice(key).expect("32-byte key"),
        }
    }

    pub fn seal(&self, plain: &str) -> String {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).expect("system random number generator");
        let ct = self
            .aead
            .encrypt(&XNonce::from(nonce), plain.as_bytes())
            .expect("XChaCha20-Poly1305 encryption cannot fail for small inputs");
        let mut blob = Vec::with_capacity(NONCE_LEN + ct.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ct);
        format!("{PREFIX}{}", B64.encode(blob))
    }

    pub fn open(&self, sealed: &str) -> Result<String> {
        let body = sealed
            .strip_prefix(PREFIX)
            .context("the value is not encrypted")?;
        let blob = B64
            .decode(body.trim())
            .context("the encrypted value is damaged (not base64)")?;
        if blob.len() < NONCE_LEN + 16 {
            bail!("the encrypted value is damaged (too short)");
        }
        let (nonce, ct) = blob.split_at(NONCE_LEN);
        let nonce: [u8; NONCE_LEN] = nonce.try_into().expect("checked length");
        let plain = self
            .aead
            .decrypt(&XNonce::from(nonce), ct)
            .map_err(|_| anyhow!("cannot decrypt: wrong key, or the value was changed"))?;
        String::from_utf8(plain).context("the decrypted value is not UTF-8 text")
    }
}

static CACHE: Mutex<Option<Arc<Cipher>>> = Mutex::new(None);
static FALLBACK: Mutex<Option<String>> = Mutex::new(None);

/// Unit tests use a fixed key and never touch the keyring. Live tests that read
/// the real config.toml set `DBDECK_TEST_REAL_KEY=1` to use the real key.
pub fn using_test_key() -> bool {
    cfg!(test) && std::env::var_os("DBDECK_TEST_REAL_KEY").is_none()
}

/// The process-wide cipher. Loads the key from the keyring (or key file) on
/// first use; with `create`, a missing key is generated and stored.
/// Failures are not cached, so a locked keyring can be retried.
pub fn cipher(create: bool) -> Result<Arc<Cipher>> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = cache.as_ref() {
        return Ok(c.clone());
    }
    let key = if using_test_key() {
        [7u8; KEY_LEN]
    } else {
        match load_key(create)? {
            Some(k) => k,
            None => bail!(
                "the encryption key of config.toml was not found in the desktop keyring \
                 (item \"{ITEM_LABEL}\") or in {}. Values written as enc:v1:… cannot be read; \
                 type them again in plain text and DB Deck encrypts them with a new key",
                key_file_path().display()
            ),
        }
    };
    let c = Arc::new(Cipher::new(&key));
    *cache = Some(c.clone());
    Ok(c)
}

/// A warning to show when the key is not protected by the keyring.
pub fn warning() -> Option<String> {
    FALLBACK.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_warning(w: String) {
    *FALLBACK.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
}

fn load_key(create: bool) -> Result<Option<[u8; KEY_LEN]>> {
    if let Ok(path) = std::env::var("DBDECK_KEY_FILE") {
        return file_key(&PathBuf::from(path), create);
    }
    // A key file in use stays in use, so the key never silently changes.
    let file = key_file_path();
    if file.exists() {
        set_warning(format!(
            "connection settings are encrypted with the key in {} (no desktop keyring was \
             available when it was created)",
            file.display()
        ));
        return file_key(&file, false);
    }
    // oo7 needs a tokio runtime; run it on its own thread so this works from
    // the GTK thread and from inside the app's runtime alike.
    let outcome = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| KeyringError::Failed(e.into()))?
            .block_on(keyring_key(create))
    })
    .join()
    .map_err(|_| anyhow!("the keyring thread panicked"))?;
    match outcome {
        Ok(k) => Ok(k),
        Err(KeyringError::Unavailable(e)) => {
            let key = file_key(&file, create)?;
            if key.is_some() {
                set_warning(format!(
                    "no desktop keyring ({e}): the key that encrypts connection settings is in \
                     {} (readable by you only)",
                    file.display()
                ));
            }
            Ok(key)
        }
        Err(KeyringError::Failed(e)) => {
            Err(e.context("reading the encryption key from the desktop keyring"))
        }
    }
}

enum KeyringError {
    /// No Secret Service on this session bus.
    Unavailable(String),
    /// The keyring exists but refused (locked and the prompt was dismissed, ...).
    Failed(anyhow::Error),
}

async fn keyring_key(create: bool) -> Result<Option<[u8; KEY_LEN]>, KeyringError> {
    let keyring = oo7::Keyring::new()
        .await
        .map_err(|e| KeyringError::Unavailable(e.to_string()))?;
    let failed = |e: oo7::Error| KeyringError::Failed(e.into());
    keyring.unlock().await.map_err(failed)?;
    if let Some(item) = keyring.search_items(&ATTRS).await.map_err(failed)?.first() {
        item.unlock().await.map_err(failed)?;
        let secret = item.secret().await.map_err(failed)?;
        return decode_key(&secret).map(Some).map_err(KeyringError::Failed);
    }
    if !create {
        return Ok(None);
    }
    let key = random_key();
    keyring
        .create_item(ITEM_LABEL, &ATTRS, oo7::Secret::text(B64.encode(key)), true)
        .await
        .map_err(failed)?;
    Ok(Some(key))
}

fn key_file_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("dbdeck")
        .join("key")
}

fn file_key(path: &PathBuf, create: bool) -> Result<Option<[u8; KEY_LEN]>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            crate::fsutil::restrict(path)?;
            decode_key(&bytes)
                .with_context(|| format!("reading {}", path.display()))
                .map(Some)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            if let Some(dir) = path.parent() {
                crate::fsutil::private_dir(dir)?;
            }
            let key = random_key();
            crate::fsutil::write_private(path, B64.encode(key))
                .with_context(|| format!("writing {}", path.display()))?;
            Ok(Some(key))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Keys are stored as base64 text, so they can be backed up from a keyring app.
fn decode_key(bytes: &[u8]) -> Result<[u8; KEY_LEN]> {
    let text = std::str::from_utf8(bytes).context("the key is not text")?;
    let raw = B64.decode(text.trim()).context("the key is not base64")?;
    raw.try_into()
        .map_err(|_| anyhow!("the key does not have {KEY_LEN} bytes"))
}

fn random_key() -> [u8; KEY_LEN] {
    let mut key = [0u8; KEY_LEN];
    getrandom::fill(&mut key).expect("system random number generator");
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open_roundtrip() {
        let c = Cipher::new(&[1; KEY_LEN]);
        let a = c.seal("p@ss \"word\"");
        let b = c.seal("p@ss \"word\"");
        assert!(is_sealed(&a));
        assert_ne!(a, b, "every value gets its own nonce");
        assert!(!a.contains("word"));
        assert_eq!(c.open(&a).unwrap(), "p@ss \"word\"");
    }

    #[test]
    fn wrong_key_or_tampering_fails() {
        let a = Cipher::new(&[1; KEY_LEN]).seal("secret");
        assert!(Cipher::new(&[2; KEY_LEN]).open(&a).is_err());
        let c = Cipher::new(&[1; KEY_LEN]);
        let mut blob = B64.decode(a.strip_prefix(PREFIX).unwrap()).unwrap();
        *blob.last_mut().unwrap() ^= 1;
        assert!(c.open(&format!("{PREFIX}{}", B64.encode(blob))).is_err());
        assert!(c.open("enc:v1:short").is_err());
    }

    #[test]
    fn key_file_is_created_owner_only_and_reused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dbdeck-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("key");
        assert!(file_key(&path, false).unwrap().is_none());
        let k1 = file_key(&path, true).unwrap().unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(file_key(&path, true).unwrap().unwrap(), k1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
