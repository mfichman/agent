//! At-rest sealing for daemon secrets (saved provider API keys, paired-device PSKs).
//!
//! This is a small encrypt-then-MAC sealed box built only from dependencies the crate
//! already has (`sha2`, `getrandom`): a SHA-256 counter keystream XORs the plaintext and
//! an HMAC-SHA256 tag over `magic || nonce || ciphertext` authenticates it. Tags are
//! verified (in constant-time-ish fashion) before any decryption, so tampered or
//! truncated blobs are rejected without releasing plaintext.
//!
//! Format: `MAGIC (4) || nonce (16) || ciphertext (n) || tag (32)`.
//! Subkeys for encryption and authentication are derived from the master key with
//! domain-separation labels, so the two never share key material.
//!
//! The master key lives in `<data dir>/secrets.key` (32 raw random bytes), created with
//! mode `0600` on Unix where feasible. Anyone who can read both the key file and the
//! database can open the secrets — this protects against database-only disclosure
//! (backups, exfiltrated `app.sqlite`, the agent's SQL views), not against a compromised
//! daemon host. On Windows the key file inherits the data directory's ACL, as with the
//! rest of the daemon's state.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const KEY_FILE_NAME: &str = "secrets.key";
/// Prefix marking the base64 text form produced by [`seal_text`] / [`SealedBox::seal_text`].
pub const SEALED_TEXT_PREFIX: &str = "sealed:v1:";

const MAGIC: &[u8; 4] = b"AGS1";
const NONCE_LEN: usize = 16;
const TAG_LEN: usize = 32;
const HEADER_LEN: usize = MAGIC.len() + NONCE_LEN;

/// A master key that can seal/open secrets. Load one with [`SealedBox::load_or_create`]
/// (backed by the data-directory key file) or construct from raw key bytes.
#[derive(Clone)]
pub struct SealedBox {
    master: [u8; 32],
}

impl SealedBox {
    pub fn from_key(master: [u8; 32]) -> Self {
        Self { master }
    }

    /// Load the data directory's key file, creating it (0600 on Unix) on first use.
    pub fn load_or_create(directory: &Path) -> Result<Self> {
        Ok(Self::from_key(load_or_create_key(directory)?))
    }

    pub fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        seal(&self.master, plaintext)
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>> {
        open(&self.master, sealed)
    }

    /// Seal as text (`sealed:v1:` + base64), suitable for a `TEXT` column.
    pub fn seal_text(&self, plaintext: &str) -> Result<String> {
        seal_text(&self.master, plaintext)
    }

    pub fn open_text(&self, sealed: &str) -> Result<String> {
        open_text(&self.master, sealed)
    }
}

fn key_file(directory: &Path) -> PathBuf {
    directory.join(KEY_FILE_NAME)
}

fn read_key(path: &Path) -> Result<[u8; 32]> {
    let bytes = std::fs::read(path).with_context(|| format!("Reading {}", path.display()))?;
    if bytes.len() != 32 {
        bail!("Key file {} must be exactly 32 bytes, found {}", path.display(), bytes.len());
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// Load the 32-byte master key from `<directory>/secrets.key`, generating and persisting a
/// fresh random key (0600 on Unix) if the file does not exist yet. An existing file of the
/// wrong length is an error rather than being silently overwritten.
pub fn load_or_create_key(directory: &Path) -> Result<[u8; 32]> {
    std::fs::create_dir_all(directory)
        .with_context(|| format!("Creating data directory {}", directory.display()))?;
    let path = key_file(directory);
    match std::fs::read(&path) {
        Ok(_) => {
            // Tighten permissions where feasible, then validate length.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            read_key(&path)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key)?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    use std::io::Write;
                    file.write_all(&key).with_context(|| format!("Writing {}", path.display()))?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
                    }
                    Ok(key)
                }
                // Lost a race with another opener: use the winner's key.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_key(&path),
                Err(error) => Err(error).with_context(|| format!("Creating {}", path.display())),
            }
        }
        Err(error) => Err(error).with_context(|| format!("Reading {}", path.display())),
    }
}

fn subkey(master: &[u8; 32], label: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(master);
    hasher.update(label);
    hasher.finalize().into()
}

fn hmac_sha256(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    const BLOCK_LEN: usize = 64;
    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5cu8; BLOCK_LEN];
    for (i, byte) in key.iter().enumerate() {
        ipad[i] ^= byte;
        opad[i] ^= byte;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    for part in parts {
        inner.update(part);
    }
    let inner_hash: [u8; 32] = inner.finalize().into();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn apply_keystream(enc_key: &[u8; 32], nonce: &[u8], data: &mut [u8]) {
    for (block_index, chunk) in data.chunks_mut(32).enumerate() {
        let mut hasher = Sha256::new();
        hasher.update(enc_key);
        hasher.update(nonce);
        hasher.update((block_index as u64).to_be_bytes());
        let block: [u8; 32] = hasher.finalize().into();
        for (byte, key_byte) in chunk.iter_mut().zip(block.iter()) {
            *byte ^= key_byte;
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Seal `plaintext` under a fresh random nonce. The result authenticates itself:
/// [`open`] rejects any modification.
pub fn seal(master: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>> {
    let enc_key = subkey(master, b"agent-secrets-enc-v1");
    let mac_key = subkey(master, b"agent-secrets-mac-v1");
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce)?;
    let mut ciphertext = plaintext.to_vec();
    apply_keystream(&enc_key, &nonce, &mut ciphertext);
    let tag = hmac_sha256(&mac_key, &[MAGIC, &nonce, &ciphertext]);
    let mut sealed = Vec::with_capacity(HEADER_LEN + ciphertext.len() + TAG_LEN);
    sealed.extend_from_slice(MAGIC);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    sealed.extend_from_slice(&tag);
    Ok(sealed)
}

/// Open a blob produced by [`seal`]. Returns an error (never partial plaintext) if the
/// blob is truncated, malformed, tampered with, or sealed under a different key.
pub fn open(master: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>> {
    if sealed.len() < HEADER_LEN + TAG_LEN {
        bail!("Sealed secret is truncated");
    }
    let (header, rest) = sealed.split_at(HEADER_LEN);
    let (magic, nonce) = header.split_at(MAGIC.len());
    if !constant_time_eq(magic, MAGIC) {
        bail!("Sealed secret has an unrecognized format");
    }
    let (ciphertext, tag) = rest.split_at(rest.len() - TAG_LEN);
    let mac_key = subkey(master, b"agent-secrets-mac-v1");
    let expected = hmac_sha256(&mac_key, &[MAGIC, nonce, ciphertext]);
    if !constant_time_eq(&expected, tag) {
        bail!("Sealed secret failed authentication");
    }
    let enc_key = subkey(master, b"agent-secrets-enc-v1");
    let mut plaintext = ciphertext.to_vec();
    apply_keystream(&enc_key, nonce, &mut plaintext);
    Ok(plaintext)
}

/// Seal a string as `sealed:v1:` + base64, for storage in a `TEXT` column.
pub fn seal_text(master: &[u8; 32], plaintext: &str) -> Result<String> {
    use base64::Engine;
    Ok(format!(
        "{SEALED_TEXT_PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(seal(master, plaintext.as_bytes())?)
    ))
}

/// Open a string produced by [`seal_text`]. Values without the prefix are rejected, so
/// callers can distinguish sealed values from legacy plaintext explicitly.
pub fn open_text(master: &[u8; 32], sealed: &str) -> Result<String> {
    use base64::Engine;
    let encoded = sealed.strip_prefix(SEALED_TEXT_PREFIX).context("Value is not a sealed secret")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("Sealed secret is not valid base64")?;
    let plaintext = open(master, &bytes)?;
    String::from_utf8(plaintext).context("Sealed secret is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> [u8; 32] {
        [seed; 32]
    }

    #[test]
    fn round_trip_covers_empty_binary_and_multi_block() -> Result<()> {
        let master = key(7);
        for plaintext in [
            Vec::new(),
            b"sk-test-key".to_vec(),
            vec![0u8, 255, 1, 2, 0, 10],
            (0..1000u32).map(|i| (i % 251) as u8).collect(),
        ] {
            let sealed = seal(&master, &plaintext)?;
            assert_eq!(sealed.len(), HEADER_LEN + plaintext.len() + TAG_LEN);
            assert_eq!(open(&master, &sealed)?, plaintext);
        }
        // Text form round-trips and is marked so legacy plaintext is distinguishable.
        let text = seal_text(&master, "secret-value")?;
        assert!(text.starts_with(SEALED_TEXT_PREFIX));
        assert_eq!(open_text(&master, &text)?, "secret-value");
        assert!(open_text(&master, "secret-value").is_err());
        Ok(())
    }

    #[test]
    fn tampering_anywhere_is_rejected() -> Result<()> {
        let master = key(9);
        let sealed = seal(&master, b"top secret value")?;
        // Flip a byte in each region: magic, nonce, ciphertext, tag.
        for index in [0, MAGIC.len(), HEADER_LEN, sealed.len() - 1] {
            let mut tampered = sealed.clone();
            tampered[index] ^= 0x01;
            assert!(open(&master, &tampered).is_err(), "byte {index} flip accepted");
        }
        // Truncation and extension are rejected too.
        assert!(open(&master, &sealed[..sealed.len() - 1]).is_err());
        assert!(open(&master, &sealed[..HEADER_LEN + TAG_LEN - 1]).is_err());
        assert!(open(&master, b"").is_err());
        let mut extended = sealed.clone();
        extended.push(0);
        assert!(open(&master, &extended).is_err());
        // A different key cannot open it.
        assert!(open(&key(10), &sealed).is_err());
        // Text form: corrupted characters are rejected. Flip one payload
        // character deterministically (a blanket A→B map is a no-op when the
        // random base64 happens to contain no 'A').
        let text = seal_text(&master, "top secret")?;
        let mut chars: Vec<char> = text.chars().collect();
        let at = SEALED_TEXT_PREFIX.len() + 2;
        chars[at] = if chars[at] == 'A' { 'B' } else { 'A' };
        let flipped: String = chars.into_iter().collect();
        assert!(open_text(&master, &flipped).is_err());
        assert!(open_text(&key(10), &text).is_err());
        Ok(())
    }

    #[test]
    fn sealing_uses_a_fresh_nonce() -> Result<()> {
        let master = key(3);
        let a = seal(&master, b"same plaintext")?;
        let b = seal(&master, b"same plaintext")?;
        assert_ne!(a, b);
        assert_eq!(open(&master, &a)?, open(&master, &b)?);
        Ok(())
    }

    #[test]
    fn key_file_is_created_once_and_persists() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = load_or_create_key(dir.path())?;
        assert!(dir.path().join(KEY_FILE_NAME).exists());
        assert_eq!(load_or_create_key(dir.path())?, first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(KEY_FILE_NAME))?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "key file mode {mode:o}");
        }
        // A sealed value survives a reload through the file-backed box.
        let boxed = SealedBox::load_or_create(dir.path())?;
        let sealed = boxed.seal_text("persisted")?;
        assert_eq!(boxed.open_text(&sealed)?, "persisted");
        Ok(())
    }
}
