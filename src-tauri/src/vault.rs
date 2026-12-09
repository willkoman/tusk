//! Encryption at rest for files that hold what the user typed (query history).
//!
//! One 256-bit key, generated on first use, lives in the OS keychain (service
//! `tusk-vault`, a different service from the saved passwords so no profile id can
//! name it). A sealed file is one line of text: [`MARKER`] followed by
//! base64(nonce ‖ ciphertext ‖ tag) — AES-256-GCM with a random 96-bit nonce per
//! write and the marker as associated data. Text, so the file keeps its `.json`
//! name and anyone opening it sees what it is.
//!
//! This protects a copied file: a backup, a synced profile, a disk image, another
//! account on the machine. It does not protect against code running as the same
//! user, which can ask the keychain for the key exactly as Tusk does.
//!
//! When the keychain is unavailable nothing is ever written in plaintext instead:
//! [`key`] fails, the save fails, and the frontend keeps history in memory.

use crate::db::AppError;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
#[cfg(not(test))]
use std::sync::Mutex;

/// First bytes of every sealed file, and the associated data of its ciphertext.
pub const MARKER: &str = "tusk-encrypted-v1:";
const KEY_LEN: usize = 32;
#[cfg_attr(test, allow(dead_code))]
const KEYCHAIN_SERVICE: &str = "tusk-vault";
#[cfg_attr(test, allow(dead_code))]
const KEYCHAIN_ACCOUNT: &str = "history";

pub type Key = [u8; KEY_LEN];

/// Where the key is kept. The OS keychain in the app, a map in tests.
pub(crate) trait KeyStore {
    fn get(&self) -> Result<Option<String>, AppError>;
    fn set(&self, value: &str) -> Result<(), AppError>;
}

#[cfg_attr(test, allow(dead_code))]
struct Keychain;

#[cfg_attr(test, allow(dead_code))]
impl Keychain {
    fn entry() -> Result<keyring::Entry, AppError> {
        keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
            .map_err(|e| AppError::new(format!("cannot access the system keychain: {e}")))
    }
}

impl KeyStore for Keychain {
    fn get(&self) -> Result<Option<String>, AppError> {
        match Self::entry()?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(AppError::new(format!(
                "cannot read the history key from the system keychain: {e}"
            ))),
        }
    }
    fn set(&self, value: &str) -> Result<(), AppError> {
        Self::entry()?.set_password(value).map_err(|e| {
            AppError::new(format!(
                "cannot save the history key to the system keychain: {e}"
            ))
        })
    }
}

fn decode_key(text: &str) -> Result<Key, AppError> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .ok()
        .and_then(|bytes| Key::try_from(bytes).ok())
        .ok_or_else(|| {
            // Never replaced silently: whatever was sealed with the real key would
            // become unreadable for good.
            AppError::new("the history key in the system keychain is damaged")
        })
}

/// Read the key, creating it on first use. The value READ BACK after a create is
/// the one used, so two processes creating at once agree on whichever landed.
pub(crate) fn load_or_create(store: &dyn KeyStore) -> Result<Key, AppError> {
    if let Some(text) = store.get()? {
        return decode_key(&text);
    }
    let mut fresh = [0u8; KEY_LEN];
    SystemRandom::new()
        .fill(&mut fresh)
        .map_err(|_| AppError::new("the system random source is unavailable"))?;
    store.set(&base64::engine::general_purpose::STANDARD.encode(fresh))?;
    let stored = store
        .get()?
        .ok_or_else(|| AppError::new("the system keychain did not keep the history key"))?;
    decode_key(&stored)
}

/// The history key, from the OS keychain. BLOCKING (keychain IPC; a prompt on
/// some systems) — call it through `spawn_blocking`. Only a success is cached, so
/// a keychain that was locked at first is asked again.
///
/// Under `cfg(test)` it is a fixed key and the keychain is never touched, so no
/// test can create or read an entry in the developer's own keychain.
pub fn key() -> Result<Key, AppError> {
    #[cfg(test)]
    {
        Ok([7u8; KEY_LEN])
    }
    #[cfg(not(test))]
    {
        static CACHE: Mutex<Option<Key>> = Mutex::new(None);
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = *cache {
            return Ok(key);
        }
        let key = load_or_create(&Keychain)?;
        *cache = Some(key);
        Ok(key)
    }
}

pub fn is_sealed(text: &str) -> bool {
    text.starts_with(MARKER)
}

fn cipher(key: &Key) -> Result<LessSafeKey, AppError> {
    UnboundKey::new(&AES_256_GCM, key)
        .map(LessSafeKey::new)
        .map_err(|_| AppError::new("history encryption is unavailable"))
}

/// Encrypt `plain` into the one-line text form.
pub fn seal(key: &Key, plain: &[u8]) -> Result<String, AppError> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| AppError::new("the system random source is unavailable"))?;
    let mut sealed = Vec::with_capacity(NONCE_LEN + plain.len() + AES_256_GCM.tag_len());
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(plain);
    let tag = cipher(key)?
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(MARKER.as_bytes()),
            &mut sealed[NONCE_LEN..],
        )
        .map_err(|_| AppError::new("history encryption failed"))?;
    sealed.extend_from_slice(tag.as_ref());
    let mut text = String::with_capacity(MARKER.len() + sealed.len().div_ceil(3) * 4);
    text.push_str(MARKER);
    base64::engine::general_purpose::STANDARD.encode_string(&sealed, &mut text);
    Ok(text)
}

/// Decrypt the text form. Fails on a wrong key and on any change to the file.
pub fn open(key: &Key, text: &str) -> Result<Vec<u8>, AppError> {
    let unreadable = || {
        AppError::new(
            "encrypted history could not be read: the file is damaged or was written with another key",
        )
    };
    let body = text.strip_prefix(MARKER).ok_or_else(unreadable)?;
    let mut sealed = base64::engine::general_purpose::STANDARD
        .decode(body.trim_end())
        .map_err(|_| unreadable())?;
    if sealed.len() < NONCE_LEN + AES_256_GCM.tag_len() {
        return Err(unreadable());
    }
    let nonce = Nonce::try_assume_unique_for_key(&sealed[..NONCE_LEN]).map_err(|_| unreadable())?;
    let plain_len = cipher(key)?
        .open_in_place(
            nonce,
            Aad::from(MARKER.as_bytes()),
            &mut sealed[NONCE_LEN..],
        )
        .map_err(|_| unreadable())?
        .len();
    sealed.drain(..NONCE_LEN);
    sealed.truncate(plain_len);
    Ok(sealed)
}

/// Largest sealed text a plaintext of `plain` bytes can produce.
pub const fn sealed_len(plain: usize) -> usize {
    MARKER.len() + (NONCE_LEN + plain + 16).div_ceil(3) * 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct MemStore {
        value: RefCell<Option<String>>,
        sets: RefCell<u32>,
    }
    impl KeyStore for MemStore {
        fn get(&self) -> Result<Option<String>, AppError> {
            Ok(self.value.borrow().clone())
        }
        fn set(&self, value: &str) -> Result<(), AppError> {
            *self.sets.borrow_mut() += 1;
            *self.value.borrow_mut() = Some(value.to_string());
            Ok(())
        }
    }
    struct NoKeychain;
    impl KeyStore for NoKeychain {
        fn get(&self) -> Result<Option<String>, AppError> {
            Err(AppError::new("no keychain"))
        }
        fn set(&self, _: &str) -> Result<(), AppError> {
            Err(AppError::new("no keychain"))
        }
    }

    #[test]
    fn key_is_created_once_and_reused() {
        let store = MemStore::default();
        let first = load_or_create(&store).unwrap();
        let second = load_or_create(&store).unwrap();
        assert_eq!(first, second);
        assert_eq!(*store.sets.borrow(), 1);
        assert_ne!(first, [0u8; KEY_LEN]);
    }

    #[test]
    fn a_damaged_key_is_never_replaced() {
        let store = MemStore::default();
        *store.value.borrow_mut() = Some("not a key".into());
        assert!(load_or_create(&store)
            .unwrap_err()
            .message
            .contains("damaged"));
        assert_eq!(*store.sets.borrow(), 0);
        assert!(load_or_create(&NoKeychain).is_err());
    }

    #[test]
    fn seal_round_trips_and_hides_the_text() {
        let key = load_or_create(&MemStore::default()).unwrap();
        let plain = br#"[{"sql":"ALTER ROLE app PASSWORD 'hunter2'"}]"#;
        let sealed = seal(&key, plain).unwrap();
        assert!(is_sealed(&sealed));
        assert!(!sealed.contains("hunter2") && !sealed.contains("ALTER"));
        assert!(sealed.len() <= sealed_len(plain.len()));
        assert_eq!(open(&key, &sealed).unwrap(), plain);
        // A trailing newline some editor added is tolerated.
        assert_eq!(open(&key, &format!("{sealed}\n")).unwrap(), plain);
        // Every write uses a fresh nonce.
        assert_ne!(sealed, seal(&key, plain).unwrap());
        assert_eq!(open(&key, &seal(&key, b"").unwrap()).unwrap(), b"");
    }

    #[test]
    fn open_refuses_another_key_and_any_change() {
        let key = load_or_create(&MemStore::default()).unwrap();
        let other = load_or_create(&MemStore::default()).unwrap();
        let sealed = seal(&key, b"[]").unwrap();
        assert!(open(&other, &sealed).is_err());
        assert!(open(&key, "[]").is_err());
        assert!(open(&key, MARKER).is_err());
        assert!(open(&key, &format!("{MARKER}!!!")).is_err());
        // Flip one character of the body.
        let mut bytes = sealed.clone().into_bytes();
        let at = MARKER.len() + 20;
        bytes[at] = if bytes[at] == b'A' { b'B' } else { b'A' };
        assert!(open(&key, std::str::from_utf8(&bytes).unwrap()).is_err());
        assert!(!is_sealed("[]"));
    }
}
