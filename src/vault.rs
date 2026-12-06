//! Versioned, authenticated session encryption.
use std::num::NonZeroU32;

use anyhow::{anyhow, bail, Result};
use ring::{
    aead, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use zeroize::Zeroizing;

const MAGIC: &[u8] = b"myterm-session-vault\0";
/// Written format version. Version 1 is still read; 2 tells older clients
/// that this file may contain a history key they would silently drop.
const VERSION: u8 = 2;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const ROUNDS: u32 = 600_000;
#[cfg(test)]
const HEADER_LEN: usize = MAGIC.len() + 1 + SALT_LEN + NONCE_LEN;

#[derive(Clone)]
pub(crate) struct Key {
    bytes: Zeroizing<[u8; 32]>,
    salt: [u8; SALT_LEN],
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key { .. }")
    }
}

pub(crate) fn is_encrypted(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

impl Key {
    /// A key that is not derived from a password.
    ///
    /// Command history uses one of these so a password change only re-wraps
    /// the key inside the session vault; the history file itself stays put.
    pub(crate) fn random() -> Result<Self> {
        let mut bytes = Zeroizing::new([0; 32]);
        let mut salt = [0; SALT_LEN];
        let random = SystemRandom::new();
        random
            .fill(bytes.as_mut())
            .map_err(|_| anyhow!("Random generator failed"))?;
        random
            .fill(&mut salt)
            .map_err(|_| anyhow!("Random generator failed"))?;
        Ok(Self { bytes, salt })
    }

    /// Encode the key for the encrypted session payload.
    pub(crate) fn to_hex(&self) -> String {
        let mut out = String::with_capacity((32 + SALT_LEN) * 2);
        for byte in self.bytes.iter().chain(self.salt.iter()) {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Read a key written by [`Key::to_hex`]; malformed text is no key at all.
    pub(crate) fn from_hex(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.len() != (32 + SALT_LEN) * 2 {
            return None;
        }
        let mut raw = Vec::with_capacity(32 + SALT_LEN);
        for at in (0..text.len()).step_by(2) {
            raw.push(u8::from_str_radix(text.get(at..at + 2)?, 16).ok()?);
        }
        let mut bytes = Zeroizing::new([0; 32]);
        bytes.copy_from_slice(&raw[..32]);
        let mut salt = [0; SALT_LEN];
        salt.copy_from_slice(&raw[32..]);
        Some(Self { bytes, salt })
    }

    pub(crate) fn same_secret(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;
        self.salt == other.salt
            && bool::from(self.bytes.as_ref().ct_eq(other.bytes.as_ref()))
    }

    pub(crate) fn new(password: &str) -> Result<Self> {
        if password.is_empty() {
            bail!("Password cannot be empty");
        }
        let mut salt = [0; SALT_LEN];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| anyhow!("Random generator failed"))?;
        Ok(Self::derive(password, salt))
    }

    fn derive(password: &str, salt: [u8; SALT_LEN]) -> Self {
        let mut bytes = Zeroizing::new([0; 32]);
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(ROUNDS).unwrap(),
            &salt,
            password.as_bytes(),
            bytes.as_mut(),
        );
        Self { bytes, salt }
    }

    fn cipher(&self) -> Result<aead::LessSafeKey> {
        Ok(aead::LessSafeKey::new(
            aead::UnboundKey::new(&aead::AES_256_GCM, self.bytes.as_ref())
                .map_err(|_| anyhow!("Invalid encryption key"))?,
        ))
    }

    pub(crate) fn seal(&self, plain: &[u8]) -> Result<Vec<u8>> {
        self.seal_for(MAGIC, plain)
    }

    pub(crate) fn seal_for(&self, magic: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
        self.seal_with_version(magic, plain, VERSION)
    }

    fn seal_with_version(&self, magic: &[u8], plain: &[u8], version: u8) -> Result<Vec<u8>> {
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("Random generator failed"))?;
        let mut out = magic.to_vec();
        out.push(version);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&nonce);
        let mut body = Zeroizing::new(plain.to_vec());
        self.cipher()?
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(out.as_slice()),
                &mut *body,
            )
            .map_err(|_| anyhow!("Encryption failed"))?;
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decrypt bytes sealed with this key, without re-deriving it.
    ///
    /// The header still has to carry this key's salt and authenticate it, so
    /// a history file from another key fails exactly like a wrong password.
    pub(crate) fn open_sealed_for(
        &self,
        magic: &[u8],
        data: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>> {
        let header_len = magic.len() + 1 + SALT_LEN + NONCE_LEN;
        if data.len() < header_len + aead::AES_256_GCM.tag_len() || !data.starts_with(magic) {
            bail!("Invalid encrypted file");
        }
        match data[magic.len()] {
            1 | 2 => {}
            _ => bail!("Unsupported encryption version"),
        }
        let salt_start = magic.len() + 1;
        if data[salt_start..salt_start + SALT_LEN] != self.salt {
            bail!("The file was encrypted with another key");
        }
        let nonce = data[salt_start + SALT_LEN..header_len].try_into().unwrap();
        let mut body = Zeroizing::new(data[header_len..].to_vec());
        let len = self
            .cipher()?
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(&data[..header_len]),
                &mut body,
            )
            .map_err(|_| anyhow!("Incorrect key or damaged file"))?
            .len();
        body.truncate(len);
        Ok(body)
    }

    pub(crate) fn open(data: &[u8], password: &str) -> Result<(Self, Zeroizing<Vec<u8>>)> {
        Self::open_for(MAGIC, data, password)
    }

    pub(crate) fn open_for(
        magic: &[u8],
        data: &[u8],
        password: &str,
    ) -> Result<(Self, Zeroizing<Vec<u8>>)> {
        let header_len = magic.len() + 1 + SALT_LEN + NONCE_LEN;
        if data.len() < header_len + aead::AES_256_GCM.tag_len() || !data.starts_with(magic) {
            bail!("Invalid encrypted session file");
        }
        match data[magic.len()] {
            1 | 2 => {}
            _ => bail!("Unsupported session encryption version"),
        }
        let salt_start = magic.len() + 1;
        let salt = data[salt_start..salt_start + SALT_LEN].try_into().unwrap();
        let nonce = data[salt_start + SALT_LEN..header_len].try_into().unwrap();
        let key = Self::derive(password, salt);
        let mut body = Zeroizing::new(data[header_len..].to_vec());
        let len = key
            .cipher()?
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(&data[..header_len]),
                &mut body,
            )
            .map_err(|_| anyhow!("Incorrect password or damaged session file"))?
            .len();
        body.truncate(len);
        Ok((key, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_two_is_written_and_version_one_is_still_read() {
        let key = Key::new("version test").unwrap();
        let data = key.seal(b"payload").unwrap();
        assert_eq!(data[MAGIC.len()], 2);
        let old = key.seal_with_version(MAGIC, b"payload", 1).unwrap();
        assert_eq!(
            Key::open(&old, "version test").unwrap().1.as_slice(),
            b"payload"
        );
        let mut future = data.clone();
        future[MAGIC.len()] = 3;
        assert!(Key::open(&future, "version test").is_err());
    }

    #[test]
    fn a_stored_history_key_round_trips_and_rejects_another_key() {
        let key = Key::random().unwrap();
        let other = Key::random().unwrap();
        let data = key.seal_for(b"myterm-history-v1\0", b"payload").unwrap();
        assert_eq!(
            key.open_sealed_for(b"myterm-history-v1\0", &data)
                .unwrap()
                .as_slice(),
            b"payload"
        );
        assert!(other
            .open_sealed_for(b"myterm-history-v1\0", &data)
            .is_err());
        let restored = Key::from_hex(&key.to_hex()).unwrap();
        assert_eq!(
            restored
                .open_sealed_for(b"myterm-history-v1\0", &data)
                .unwrap()
                .as_slice(),
            b"payload"
        );
        assert!(Key::from_hex("not hex").is_none());
    }

    #[test]
    fn encryption_authenticates_password_header_and_contents() {
        let key = Key::new("测试 master password").unwrap();
        let data = key.seal(b"session secret").unwrap();
        assert!(!data.windows(6).any(|w| w == b"secret"));
        assert_ne!(data, key.seal(b"session secret").unwrap());
        assert_eq!(
            Key::open(&data, "测试 master password")
                .unwrap()
                .1
                .as_slice(),
            b"session secret"
        );
        assert!(Key::open(&data, "wrong").is_err());
        for offset in [
            MAGIC.len(),
            MAGIC.len() + 1,
            HEADER_LEN - 1,
            HEADER_LEN,
            data.len() - 1,
        ] {
            let mut damaged = data.clone();
            damaged[offset] ^= 1;
            assert!(Key::open(&damaged, "测试 master password").is_err());
        }
        assert!(Key::open(&data[..HEADER_LEN], "测试 master password").is_err());
        assert!(Key::new("").is_err());
    }
}
