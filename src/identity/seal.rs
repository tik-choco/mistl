//! Encryption of the root key at rest. A random wrapping key encrypts the
//! stored secrets, and the key store of the operating system (or a
//! passphrase) guards the wrapping key. This keeps leaked files and backups
//! from being usable; it does not stop another program of the same user.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::storage::crypto::{EncryptedPayload, decrypt_json, encrypt_json};

/// File with the passphrase, read when the daemon loads the identity.
pub(super) const PASSPHRASE_FILE: &str = "MISTL_IDENTITY_PASSPHRASE_FILE";
const NAME: &str = "mistl-identity-key";
const AAD: &[u8] = b"mistl-identity-key/v1";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

type Secret = Zeroizing<Vec<u8>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Method {
    /// `systemd-creds --user`: tied to this machine and user.
    SystemdCreds,
    /// The desktop keyring, through `secret-tool`.
    SecretService,
    /// The macOS login keychain, through `security`.
    Keychain,
    /// Windows DPAPI: tied to this Windows user.
    Dpapi,
    /// A passphrase in the file named by [`PASSPHRASE_FILE`].
    Passphrase,
    #[cfg(test)]
    Test,
}

impl Method {
    /// Key stores of this system, in the order they are tried.
    #[cfg(target_os = "linux")]
    const SYSTEM: &[Method] = &[Method::SystemdCreds, Method::SecretService];
    #[cfg(target_os = "macos")]
    const SYSTEM: &[Method] = &[Method::Keychain];
    #[cfg(windows)]
    const SYSTEM: &[Method] = &[Method::Dpapi];
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    const SYSTEM: &[Method] = &[];

    /// `None` for `auto`: the first key store of this system that works.
    pub(super) fn parse(name: &str) -> Result<Option<Self>> {
        if name == "auto" {
            return Ok(None);
        }
        serde_json::from_value(name.into())
            .map(Some)
            .with_context(|| format!("unknown protection `{name}`"))
    }

    pub(super) fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

/// How to get the wrapping key back. Stored next to everything it protects.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Protector {
    pub(super) method: Method,
    id: String,
    /// The wrapping key as encrypted by the method, unless the key store
    /// itself holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob: Option<String>,
}

/// Bytes encrypted with the wrapping key of `protector`.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Sealed {
    version: u32,
    pub(super) protector: Protector,
    iv: String,
    data: String,
}

/// A protector with its wrapping key.
pub(super) struct Unlocked {
    pub(super) protector: Protector,
    key: Zeroizing<[u8; 32]>,
}

impl Unlocked {
    /// Creates a wrapping key with `method`, or with the first key store of
    /// this system that returns the key it was given.
    pub(super) fn create(method: Option<Method>) -> Result<Self> {
        let Some(method) = method else {
            let mut failures = String::new();
            for &method in Method::SYSTEM {
                match Self::create(Some(method)) {
                    Ok(unlocked) => return Ok(unlocked),
                    Err(error) => failures.push_str(&format!("\n- {}: {error:#}", method.name())),
                }
            }
            bail!(
                "no key store of this system can be used; nothing was changed. \
                 A passphrase works too: see docs/identity.md{failures}"
            );
        };
        let mut key = Zeroizing::new([0u8; 32]);
        rand::rngs::OsRng.fill_bytes(key.as_mut());
        let mut id = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut id);
        let id = hex::encode(id);
        let blob = store_key(method, &id, &key)?;
        let protector = Protector { method, id, blob };
        let read = protector
            .unlock()
            .context("reading back the wrapping key")?;
        ensure!(read.key == key, "the key store returned a different key");
        Ok(read)
    }

    pub(super) fn seal(&self, bytes: &[u8]) -> Result<Sealed> {
        let mut iv = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut iv);
        let data = self
            .cipher()?
            .encrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: bytes,
                    aad: AAD,
                },
            )
            .map_err(|_| anyhow::anyhow!("encrypting the key failed"))?;
        Ok(Sealed {
            version: 1,
            protector: self.protector.clone(),
            iv: BASE64.encode(iv),
            data: BASE64.encode(data),
        })
    }

    pub(super) fn open(&self, sealed: &Sealed) -> Result<Secret> {
        ensure!(
            sealed.version == 1,
            "unsupported protection version {}; use a newer mistl",
            sealed.version
        );
        let iv = BASE64.decode(&sealed.iv).context("damaged iv")?;
        ensure!(iv.len() == 12, "damaged iv");
        let data = BASE64.decode(&sealed.data).context("damaged data")?;
        self.cipher()?
            .decrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: &data,
                    aad: AAD,
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| anyhow::anyhow!("the protected key does not match its wrapping key"))
    }

    fn cipher(&self) -> Result<Aes256Gcm> {
        Aes256Gcm::new_from_slice(self.key.as_ref()).context("initializing AES-256-GCM")
    }
}

impl Protector {
    pub(super) fn unlock(&self) -> Result<Unlocked> {
        let key = read_key(self)?;
        Ok(Unlocked {
            protector: self.clone(),
            key,
        })
    }

    /// What to do when [`Protector::unlock`] fails.
    pub(super) fn hint(&self) -> String {
        let first = match self.method {
            Method::Passphrase => {
                format!("Start mistl with {PASSPHRASE_FILE} naming the passphrase file.")
            }
            _ => "Sign in as the same user on the same machine, unlock its key store, \
                  and restart mistl."
                .to_owned(),
        };
        format!(
            "{first} If it is lost, import an exported identity (`mistl key import`) \
             or take over with the spare key (`mistl key succeed`)."
        )
    }
}

fn decode(hex_key: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(hex_key.trim_ascii(), key.as_mut())
        .map_err(|_| anyhow::anyhow!("the key store returned something else than the key"))?;
    Ok(key)
}

/// Hands the wrapping key to `method`; the result goes into the files.
fn store_key(method: Method, id: &str, key: &[u8; 32]) -> Result<Option<String>> {
    let text = Zeroizing::new(hex::encode(key));
    match method {
        // The host key, not the TPM: a firmware update must not lock the
        // identity out.
        Method::SystemdCreds => {
            let name = format!("--name={NAME}");
            let args = ["--user", "--with-key=host", &name, "encrypt", "-", "-"];
            let out = run("systemd-creds", &args, text.as_bytes())?;
            let blob: String = std::str::from_utf8(&out)
                .context("unexpected output of systemd-creds")?
                .split_ascii_whitespace()
                .collect();
            Ok(Some(blob))
        }
        Method::SecretService => {
            let args = [
                "store",
                "--label=mistl identity key",
                "service",
                NAME,
                "id",
                id,
            ];
            run("secret-tool", &args, text.as_bytes())?;
            Ok(None)
        }
        // `security -i` takes the command from stdin: arguments would show the
        // key to every process. It exits with 0 even if the command failed;
        // the caller reads the key back.
        Method::Keychain => {
            let line = Zeroizing::new(format!(
                "add-generic-password -U -s {NAME} -a {id} -w {}\n",
                text.as_str()
            ));
            run("/usr/bin/security", &["-i"], line.as_bytes())?;
            Ok(None)
        }
        Method::Dpapi => dpapi(key, true).map(|blob| Some(BASE64.encode(blob.as_slice()))),
        Method::Passphrase => {
            let envelope = encrypt_json(&text.as_str(), &passphrase()?)?;
            Ok(Some(serde_json::to_string(&envelope)?))
        }
        #[cfg(test)]
        Method::Test => {
            ensure!(!tests::broken(id), "test key store is broken");
            Ok(Some(text.to_string()))
        }
    }
}

fn read_key(protector: &Protector) -> Result<Zeroizing<[u8; 32]>> {
    let blob = || {
        protector
            .blob
            .as_deref()
            .context("the protected key names no wrapping key")
    };
    let id = protector.id.as_str();
    match protector.method {
        Method::SystemdCreds => {
            let name = format!("--name={NAME}");
            let args = ["--user", &name, "decrypt", "-", "-"];
            decode(&run("systemd-creds", &args, blob()?.as_bytes())?)
        }
        Method::SecretService => {
            let args = ["lookup", "service", NAME, "id", id];
            decode(&run("secret-tool", &args, b"")?)
        }
        Method::Keychain => {
            let args = ["find-generic-password", "-s", NAME, "-a", id, "-w"];
            decode(&run("/usr/bin/security", &args, b"")?)
        }
        Method::Dpapi => {
            let blob = BASE64.decode(blob()?).context("damaged DPAPI data")?;
            let plain = dpapi(&blob, false)?;
            let mut key = Zeroizing::new([0u8; 32]);
            ensure!(plain.len() == key.len(), "damaged DPAPI data");
            key.copy_from_slice(&plain);
            Ok(key)
        }
        Method::Passphrase => {
            let envelope: EncryptedPayload =
                serde_json::from_str(blob()?).context("damaged passphrase envelope")?;
            let text: Zeroizing<String> = Zeroizing::new(decrypt_json(&envelope, &passphrase()?)?);
            decode(text.as_bytes())
        }
        #[cfg(test)]
        Method::Test => {
            ensure!(!tests::broken(id), "test key store is broken");
            decode(blob()?.as_bytes())
        }
    }
}

fn passphrase() -> Result<Zeroizing<String>> {
    let path = std::env::var_os(PASSPHRASE_FILE)
        .with_context(|| format!("the daemon was started without {PASSPHRASE_FILE}"))?;
    let text = Zeroizing::new(
        std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", std::path::Path::new(&path).display()))?,
    );
    let text = Zeroizing::new(text.trim_end_matches(['\r', '\n']).to_owned());
    super::backup::validate_export_passphrase(&text)?;
    Ok(text)
}

/// Runs a key store command. Its output is a secret and appears in no error.
fn run(program: &str, args: &[&str], input: &[u8]) -> Result<Secret> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    // The input is far below the pipe size. A command that failed early
    // reports the reason itself.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} did not answer (is the key store locked?)");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut error = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        stderr.by_ref().take(500).read_to_end(&mut error)?;
    }
    if !status.success() {
        bail!(
            "{program} failed: {}",
            String::from_utf8_lossy(&error).trim()
        );
    }
    let mut out = Zeroizing::new(Vec::with_capacity(8192));
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_end(&mut out)?;
    }
    Ok(out)
}

#[cfg(windows)]
fn dpapi(input: &[u8], protect: bool) -> Result<Secret> {
    use std::ptr::null;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use zeroize::Zeroize;
    let data = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len())?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: `data` points to `input` for the whole call and is only read.
    // On success `out` is a LocalAlloc buffer of `cbData` bytes that is
    // copied, wiped and freed once.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &data,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &data,
                std::ptr::null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error()).context("Windows DPAPI failed");
        }
        let buffer = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let copy = Zeroizing::new(buffer.to_vec());
        buffer.zeroize();
        LocalFree(out.pbData.cast());
        Ok(copy)
    }
}

#[cfg(not(windows))]
fn dpapi(_input: &[u8], _protect: bool) -> Result<Secret> {
    bail!("DPAPI is only available on Windows")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::Mutex;

    static BROKEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(super) fn broken(id: &str) -> bool {
        BROKEN.lock().unwrap().iter().any(|b| b == id)
    }

    /// Makes the test key store forget the key of `sealed`.
    pub(in crate::identity) fn break_store(sealed: &Sealed) {
        BROKEN.lock().unwrap().push(sealed.protector.id.clone());
    }

    #[test]
    fn sealed_bytes_open_only_with_their_own_key() {
        let one = Unlocked::create(Some(Method::Test)).unwrap();
        let two = Unlocked::create(Some(Method::Test)).unwrap();
        let sealed = one.seal(b"secret").unwrap();
        assert_eq!(one.open(&sealed).unwrap().as_slice(), b"secret");
        assert!(two.open(&sealed).is_err());
        let mut altered = sealed.clone();
        altered.data = BASE64.encode([0; 22]);
        assert!(one.open(&altered).is_err());
        let mut newer = sealed;
        newer.version = 2;
        assert!(one.open(&newer).is_err());
    }

    #[test]
    fn a_passphrase_file_unlocks_and_a_wrong_or_missing_one_does_not() {
        let file = std::env::temp_dir().join(format!("mistl-pass-{:016x}", rand::random::<u64>()));
        let with = |text: Option<&str>, f: &dyn Fn()| {
            if let Some(text) = text {
                std::fs::write(&file, text).unwrap();
            }
            temp_env::with_var(PASSPHRASE_FILE, text.map(|_| &file), f);
        };
        let made = Mutex::new(None);
        with(Some("dummy passphrase\n"), &|| {
            let unlocked = Unlocked::create(Some(Method::Passphrase)).unwrap();
            *made.lock().unwrap() = Some(unlocked.seal(b"secret").unwrap());
        });
        let sealed = made.into_inner().unwrap().unwrap();
        with(Some("dummy passphrase"), &|| {
            let unlocked = sealed.protector.unlock().unwrap();
            assert_eq!(unlocked.open(&sealed).unwrap().as_slice(), b"secret");
        });
        with(Some("another passphrase"), &|| {
            assert!(sealed.protector.unlock().is_err());
        });
        with(None, &|| assert!(sealed.protector.unlock().is_err()));
        std::fs::remove_file(&file).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn command_errors_do_not_show_the_output() {
        let error = run("sh", &["-c", "echo secret; echo reason >&2; exit 3"], b"").unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("reason") && !error.contains("secret"));
        assert!(run("mistl-no-such-command", &[], b"").is_err());
    }
}
