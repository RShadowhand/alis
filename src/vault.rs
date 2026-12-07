//! Encrypted password store.
//!
//! One JSON file holding an XChaCha20-Poly1305-sealed map of
//! `host id -> secrets`. The key is either derived from a master password
//! (Argon2id) or, when the user opted out of a master password, a random key
//! kept in `vault.key` next to it: protected with DPAPI on Windows (bound to
//! the user account) and by file permissions (0600) elsewhere. The key stays
//! in memory (zeroized on drop) while the vault is unlocked so entries can be
//! re-sealed with a fresh nonce on every save.

use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce, aead::Aead};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Secret {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    /// Passphrase of the private key file, if any.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passphrase: String,
}

impl Secret {
    pub fn is_empty(&self) -> bool {
        self.password.is_empty() && self.passphrase.is_empty()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.password.zeroize();
        self.passphrase.zeroize();
    }
}

#[derive(Serialize, Deserialize)]
struct VaultFile {
    version: u32,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
    salt: String,
    nonce: String,
    data: String,
    /// The key is not derived from a master password but stored in `vault.key`.
    #[serde(default)]
    keyfile: bool,
}

#[derive(Serialize, Deserialize)]
struct KeyFile {
    version: u32,
    /// "dpapi" (Windows, tied to the user account) or "file" (permissions only).
    protection: String,
    key: String,
}

struct Unlocked {
    key: Zeroizing<[u8; 32]>,
    salt: [u8; 16],
    entries: HashMap<String, Secret>,
    keyfile: bool,
}

pub struct Vault {
    path: PathBuf,
    key_path: PathBuf,
    open: Option<Unlocked>,
}

const M_COST: u32 = 19 * 1024; // KiB
const T_COST: u32 = 2;
const P_COST: u32 = 1;

type SecretKey = Zeroizing<[u8; 32]>;

fn derive(master: &str, salt: &[u8], m: u32, t: u32, p: u32) -> Result<SecretKey> {
    // Parameters may come from a file someone else wrote: refuse absurd ones.
    if m > 1024 * 1024 || t > 64 || p > 16 {
        bail!("refusing unreasonable key derivation parameters");
    }
    let params = Params::new(m, t, p, Some(32)).map_err(|e| anyhow!("bad KDF parameters: {e}"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(master.as_bytes(), salt, &mut key[..])
        .map_err(|e| anyhow!("key derivation failed: {e}"))?;
    Ok(key)
}

fn encrypt(key: &SecretKey, plain: &[u8]) -> Result<([u8; 24], Vec<u8>)> {
    let mut nonce = [0u8; 24];
    rand::fill(&mut nonce[..]);
    let data = XChaCha20Poly1305::new(&Key::from(**key))
        .encrypt(&XNonce::from(nonce), plain)
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok((nonce, data))
}

fn decrypt(key: &SecretKey, nonce: [u8; 24], data: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    XChaCha20Poly1305::new(&Key::from(**key)).decrypt(&XNonce::from(nonce), data).ok().map(Zeroizing::new)
}

fn unbase64<const N: usize>(text: &str) -> Result<[u8; N]> {
    B64.decode(text).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| anyhow!("file is corrupt"))
}

/// Write a file that only its owner should be able to read, atomically.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, contents).with_context(|| format!("writing {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Password-sealed blobs (used by export / import)
// ---------------------------------------------------------------------------

/// Data encrypted with a password: Argon2id + XChaCha20-Poly1305.
#[derive(Clone, Serialize, Deserialize)]
pub struct Sealed {
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
    pub salt: String,
    pub nonce: String,
    pub data: String,
}

pub fn seal(password: &str, plain: &[u8]) -> Result<Sealed> {
    if password.is_empty() {
        bail!("password must not be empty");
    }
    let mut salt = [0u8; 16];
    rand::fill(&mut salt[..]);
    let key = derive(password, &salt, M_COST, T_COST, P_COST)?;
    let (nonce, data) = encrypt(&key, plain)?;
    Ok(Sealed {
        m_cost: M_COST,
        t_cost: T_COST,
        p_cost: P_COST,
        salt: B64.encode(salt),
        nonce: B64.encode(nonce),
        data: B64.encode(data),
    })
}

pub fn unseal(password: &str, sealed: &Sealed) -> Result<Zeroizing<Vec<u8>>> {
    let salt: [u8; 16] = unbase64(&sealed.salt)?;
    let nonce: [u8; 24] = unbase64(&sealed.nonce)?;
    let data = B64.decode(&sealed.data).map_err(|_| anyhow!("file is corrupt"))?;
    let key = derive(password, &salt, sealed.m_cost, sealed.t_cost, sealed.p_cost)?;
    decrypt(&key, nonce, &data).ok_or_else(|| anyhow!("wrong password"))
}

// ---------------------------------------------------------------------------
// Key file (vault without a master password)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod dpapi {
    //! Windows Data Protection API: encrypts with a key only the logged-in
    //! user account can use.
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            input: *const Blob,
            description: *const u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    const UI_FORBIDDEN: u32 = 0x1;

    pub fn transform(protect: bool, input: &[u8]) -> Option<Vec<u8>> {
        let input = Blob { len: input.len() as u32, data: input.as_ptr() as *mut u8 };
        let mut output = Blob { len: 0, data: null_mut() };
        // SAFETY: both blobs are valid for the duration of the call; every
        // optional pointer is null; the API only reads `input`.
        let ok = unsafe {
            if protect {
                CryptProtectData(&input, null(), null(), null_mut(), null_mut(), UI_FORBIDDEN, &mut output)
            } else {
                CryptUnprotectData(&input, null_mut(), null(), null_mut(), null_mut(), UI_FORBIDDEN, &mut output)
            }
        };
        if ok == 0 || output.data.is_null() {
            return None;
        }
        // SAFETY: on success the API returned `len` bytes at `data`, allocated
        // with LocalAlloc; they are copied, wiped and freed exactly once.
        unsafe {
            let bytes = std::slice::from_raw_parts(output.data, output.len as usize).to_vec();
            std::ptr::write_bytes(output.data, 0, output.len as usize);
            LocalFree(output.data as *mut c_void);
            Some(bytes)
        }
    }
}

fn write_key_file(path: &Path, key: &SecretKey) -> Result<()> {
    #[cfg(windows)]
    let (protection, bytes) = (
        "dpapi",
        dpapi::transform(true, &key[..]).ok_or_else(|| anyhow!("Windows could not protect the vault key"))?,
    );
    #[cfg(not(windows))]
    let (protection, bytes) = ("file", Zeroizing::new(key.to_vec()));
    let file = KeyFile { version: 1, protection: protection.into(), key: B64.encode(&bytes[..]) };
    write_private(path, serde_json::to_string_pretty(&file)?.as_bytes())
}

fn read_key_file(path: &Path) -> Result<SecretKey> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("this vault is unlocked by {}, which cannot be read", path.display()))?;
    let file: KeyFile = serde_json::from_str(&text).context("vault key file is corrupt")?;
    let raw = Zeroizing::new(B64.decode(&file.key).map_err(|_| anyhow!("vault key file is corrupt"))?);
    let bytes: Zeroizing<Vec<u8>> = match file.protection.as_str() {
        "file" => raw,
        #[cfg(windows)]
        "dpapi" => Zeroizing::new(dpapi::transform(false, &raw).ok_or_else(|| {
            anyhow!("the vault key belongs to a different Windows account or computer")
        })?),
        other => bail!("vault key file uses unsupported protection '{other}'"),
    };
    let mut key = Zeroizing::new([0u8; 32]);
    if bytes.len() != key.len() {
        bail!("vault key file is corrupt");
    }
    key.copy_from_slice(&bytes);
    Ok(key)
}

// ---------------------------------------------------------------------------
// The vault
// ---------------------------------------------------------------------------

impl Vault {
    pub fn new(path: PathBuf) -> Vault {
        let key_path = path.with_extension("key");
        Vault { path, key_path, open: None }
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    pub fn is_unlocked(&self) -> bool {
        self.open.is_some()
    }

    /// Unlocked without a master password (key file).
    pub fn is_keyfile(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.keyfile)
    }

    fn read_file(&self) -> Result<VaultFile> {
        let text = std::fs::read_to_string(&self.path)
            .with_context(|| format!("reading {}", self.path.display()))?;
        let file: VaultFile = serde_json::from_str(&text).context("vault file is corrupt")?;
        if file.version != 1 {
            bail!("unsupported vault version {}", file.version);
        }
        Ok(file)
    }

    fn open_with(&mut self, file: &VaultFile, key: SecretKey, wrong: &str) -> Result<()> {
        let salt: [u8; 16] = unbase64(&file.salt).context("vault")?;
        let nonce: [u8; 24] = unbase64(&file.nonce).context("vault")?;
        let data = B64.decode(&file.data).map_err(|_| anyhow!("vault file is corrupt"))?;
        let plain = decrypt(&key, nonce, &data).ok_or_else(|| anyhow!("{wrong}"))?;
        let entries: HashMap<String, Secret> =
            serde_json::from_slice(&plain).context("vault contents are corrupt")?;
        self.open = Some(Unlocked { key, salt, entries, keyfile: file.keyfile });
        Ok(())
    }

    /// Create a brand-new, empty vault. An empty `master` stores the key in
    /// a key file instead, so the vault opens without asking.
    pub fn create(&mut self, master: &str) -> Result<()> {
        self.open = Some(Unlocked {
            key: Zeroizing::new([0u8; 32]),
            salt: [0u8; 16],
            entries: HashMap::new(),
            keyfile: false,
        });
        let result = self.rekey(master);
        if result.is_err() {
            self.open = None;
        }
        result
    }

    /// Change the master password of the unlocked vault; an empty one
    /// switches to the key file (no password at all).
    pub fn rekey(&mut self, master: &str) -> Result<()> {
        let open = self.open.as_mut().ok_or_else(|| anyhow!("vault is locked"))?;
        let mut salt = [0u8; 16];
        rand::fill(&mut salt[..]);
        let keyfile = master.is_empty();
        let key = if keyfile {
            let mut key = Zeroizing::new([0u8; 32]);
            rand::fill(&mut key[..]);
            key
        } else {
            derive(master, &salt, M_COST, T_COST, P_COST)?
        };
        let old = (std::mem::replace(&mut open.key, key), open.salt, open.keyfile);
        open.salt = salt;
        open.keyfile = keyfile;
        // The key file goes first: a vault nothing can open is the worst
        // outcome, a stale key file is harmless.
        let result = if keyfile {
            let key = self.open.as_ref().map(|o| o.key.clone()).unwrap_or_default();
            write_key_file(&self.key_path, &key).and_then(|()| self.save())
        } else {
            self.save()
        };
        match result {
            Ok(()) => {
                if !keyfile {
                    let _ = std::fs::remove_file(&self.key_path);
                }
                Ok(())
            }
            Err(e) => {
                if let Some(open) = self.open.as_mut() {
                    (open.key, open.salt, open.keyfile) = old;
                    if open.keyfile {
                        let _ = write_key_file(&self.key_path, &open.key);
                    }
                }
                Err(e)
            }
        }
    }

    /// Open a vault that has no master password. Returns `Ok(false)` when
    /// there is no vault or it needs a master password.
    pub fn auto_unlock(&mut self) -> Result<bool> {
        if self.is_unlocked() {
            return Ok(true);
        }
        if !self.exists() {
            return Ok(false);
        }
        let file = self.read_file()?;
        if !file.keyfile {
            return Ok(false);
        }
        let key = read_key_file(&self.key_path)?;
        self.open_with(&file, key, "the vault key file does not match the vault")?;
        Ok(true)
    }

    pub fn unlock(&mut self, master: &str) -> Result<()> {
        let file = self.read_file()?;
        if file.keyfile {
            let key = read_key_file(&self.key_path)?;
            return self.open_with(&file, key, "the vault key file does not match the vault");
        }
        let salt: [u8; 16] = unbase64(&file.salt).context("vault")?;
        let key = derive(master, &salt, file.m_cost, file.t_cost, file.p_cost)?;
        self.open_with(&file, key, "wrong master password")?;
        // Re-derive with current parameters on next save if they were weaker.
        if (file.m_cost, file.t_cost, file.p_cost) != (M_COST, T_COST, P_COST) {
            let key = derive(master, &salt, M_COST, T_COST, P_COST)?;
            if let Some(open) = self.open.as_mut() {
                open.key = key;
            }
        }
        Ok(())
    }

    pub fn lock(&mut self) {
        self.open = None;
    }

    pub fn get(&self, id: &str) -> Option<&Secret> {
        self.open.as_ref()?.entries.get(id)
    }

    /// Store (or, when empty, remove) the secrets for a host and persist.
    pub fn set(&mut self, id: &str, secret: Secret) -> Result<()> {
        let open = self.open.as_mut().ok_or_else(|| anyhow!("vault is locked"))?;
        if secret.is_empty() {
            open.entries.remove(id);
        } else {
            open.entries.insert(id.to_string(), secret);
        }
        self.save()
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        let removed = self.open.as_mut().is_some_and(|open| open.entries.remove(id).is_some());
        if removed { self.save() } else { Ok(()) }
    }

    fn save(&self) -> Result<()> {
        let open = self.open.as_ref().ok_or_else(|| anyhow!("vault is locked"))?;
        let plain = Zeroizing::new(serde_json::to_vec(&open.entries)?);
        let (nonce, data) = encrypt(&open.key, &plain)?;
        let file = VaultFile {
            version: 1,
            m_cost: M_COST,
            t_cost: T_COST,
            p_cost: P_COST,
            salt: B64.encode(open.salt),
            nonce: B64.encode(nonce),
            data: B64.encode(data),
            keyfile: open.keyfile,
        };
        write_private(&self.path, serde_json::to_string_pretty(&file)?.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("alis-vault-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn secret(password: &str) -> Secret {
        Secret { password: password.into(), passphrase: String::new() }
    }

    #[test]
    fn roundtrip_and_wrong_password() {
        let dir = temp("pw");
        let path = dir.join("vault.json");
        let mut v = Vault::new(path.clone());
        assert!(!v.exists());
        v.create("master").unwrap();
        v.set("h1", secret("hunter2")).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("hunter2"));
        assert!(!dir.join("vault.key").exists());

        let mut v2 = Vault::new(path.clone());
        assert!(!v2.auto_unlock().unwrap(), "a master password must be asked for");
        assert!(v2.unlock("nope").is_err());
        assert!(!v2.is_unlocked());
        v2.unlock("master").unwrap();
        assert_eq!(v2.get("h1").unwrap().password, "hunter2");
        v2.set("h1", Secret::default()).unwrap();
        assert!(v2.get("h1").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_file_vault_opens_without_a_password() {
        let dir = temp("key");
        let path = dir.join("vault.json");
        let mut v = Vault::new(path.clone());
        v.create("").unwrap();
        assert!(v.is_keyfile());
        v.set("h1", secret("hunter2")).unwrap();
        let key_raw = std::fs::read_to_string(dir.join("vault.key")).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("hunter2"));

        let mut v2 = Vault::new(path.clone());
        assert!(v2.auto_unlock().unwrap());
        assert_eq!(v2.get("h1").unwrap().password, "hunter2");

        // Adding a master password removes the key file ...
        v2.rekey("master").unwrap();
        assert!(!v2.is_keyfile() && !dir.join("vault.key").exists());
        let mut v3 = Vault::new(path.clone());
        assert!(!v3.auto_unlock().unwrap());
        // ... and the old key no longer opens anything.
        std::fs::write(dir.join("vault.key"), &key_raw).unwrap();
        assert!(!v3.auto_unlock().unwrap());
        assert!(v3.unlock("wrong").is_err());
        v3.unlock("master").unwrap();
        assert_eq!(v3.get("h1").unwrap().password, "hunter2");

        // Dropping it again brings the key file back.
        v3.rekey("").unwrap();
        let mut v4 = Vault::new(path.clone());
        assert!(v4.auto_unlock().unwrap());
        assert_eq!(v4.get("h1").unwrap().password, "hunter2");
        // Without the key file nothing opens it.
        std::fs::remove_file(dir.join("vault.key")).unwrap();
        let mut v5 = Vault::new(path);
        assert!(v5.auto_unlock().is_err());
        assert!(v5.unlock("master").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sealed_blobs() {
        let sealed = seal("pw", b"top secret").unwrap();
        assert!(!sealed.data.contains("top"));
        assert_eq!(&unseal("pw", &sealed).unwrap()[..], b"top secret");
        assert_eq!(unseal("other", &sealed).unwrap_err().to_string(), "wrong password");
        assert!(seal("", b"x").is_err());
        let greedy = Sealed { m_cost: u32::MAX, ..sealed };
        assert!(unseal("pw", &greedy).is_err());
    }
}
