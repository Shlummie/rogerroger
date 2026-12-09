//! API keys in Windows Credential Manager (generic credentials, this user, this PC, not roaming).
//! Keys never go into settings.json, logs, history or the interpreter's context: the Settings
//! window saves them here, the API clients read them as a [`Secret`], which prints "[hidden]" and
//! is zeroed when dropped.
//!
//! Callers name a key by its model id (a slug: a–z, 0–9, "-", up to 64), and this module builds
//! the credential name "rogerroger/<id>" itself, so nothing here can read, replace or
//! delete another app's credentials. Tests use "rogerroger-test/<id>" instead.

use std::{fmt, ptr, slice};

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredEnumerateW, CredFree, CredReadW, CredWriteW,
};
use windows::core::{HSTRING, PWSTR};

/// Credential names start with this.
const PREFIX: &str = "rogerroger/";
/// Tests, and any process started with [`TEST_KEYS_ENV`] set (a live check), use this instead: a
/// namespace of its own, so they never meet a real key.
const TEST_PREFIX: &str = "rogerroger-test/";

/// Set (non-empty) in the environment: keys live under [`TEST_PREFIX`]. It can only move keys
/// into the test namespace, never name another app's credentials.
pub const TEST_KEYS_ENV: &str = "ROGERROGER_TEST_KEYS";

fn prefix() -> &'static str {
    if cfg!(test) || std::env::var_os(TEST_KEYS_ENV).is_some_and(|v| !v.is_empty()) {
        TEST_PREFIX
    } else {
        PREFIX
    }
}

/// Longest model id.
const MAX_ID_LEN: usize = 64;

/// A key read from Credential Manager. Debug and Display print "[hidden]"; [`Secret::expose`]
/// is the only way to the text. Never serialized; zeroed on drop (best effort: copies the
/// caller made of the exposed text are theirs).
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The key itself: put it in a request header and nowhere else.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[hidden]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[hidden]")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // SAFETY: zero bytes are valid UTF-8, and the string is never read again.
        zero(unsafe { self.0.as_mut_vec() });
    }
}

/// Overwrites the whole allocation (spare capacity too) so the optimizer can't skip it.
fn zero<T: Copy + Default>(v: &mut Vec<T>) {
    let p = v.as_mut_ptr();
    for i in 0..v.capacity() {
        // SAFETY: `i` is inside the allocation; `T` is plain data with a valid default.
        unsafe { ptr::write_volatile(p.add(i), T::default()) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// The credential name for model `id`, after checking `id` is a slug.
fn target(id: &str) -> Result<String> {
    ensure!(
        (1..=MAX_ID_LEN).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "a model id is 1 to {MAX_ID_LEN} of a-z, 0-9 and -"
    );
    Ok(format!("{}{id}", prefix()))
}

/// Saves (or replaces) the key for model `id`. Surrounding spaces are dropped; a key is
/// printable ASCII without spaces (what API keys are, and what an HTTP header can carry).
pub fn set(id: &str, value: &str) -> Result<()> {
    let name = target(id)?;
    let value = value.trim();
    ensure!(!value.is_empty(), "the key is empty");
    ensure!(
        value.bytes().all(|b| b.is_ascii_graphic()),
        "the key has characters an API key can't have (spaces, line breaks, non-ASCII)"
    );
    ensure!(
        value.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
        "the key is longer than {CRED_MAX_CREDENTIAL_BLOB_SIZE} bytes"
    );
    let mut wide_name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(wide_name.as_mut_ptr()),
        CredentialBlobSize: value.len() as u32,
        // CredWriteW only reads the blob.
        CredentialBlob: value.as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    // SAFETY: every pointer in `cred` outlives the call.
    unsafe { CredWriteW(&cred, 0) }
        .with_context(|| format!("saving {name} in Windows Credential Manager"))
}

/// The key for model `id`, `None` when there is none. A key typed into the Credential Manager
/// window (stored as UTF-16) reads the same as one saved by [`set`] (UTF-8).
pub fn get(id: &str) -> Result<Option<Secret>> {
    read(&target(id)?, |blob| decode(blob).map(Secret))
}

/// Whether a key is saved for model `id` (the key is not decoded).
pub fn exists(id: &str) -> Result<bool> {
    Ok(read(&target(id)?, |_| Ok(()))?.is_some())
}

/// Deletes the key for model `id`; `false` when there was none.
pub fn delete(id: &str) -> Result<bool> {
    let name = target(id)?;
    // SAFETY: the name is a NUL-terminated wide string that outlives the call.
    match unsafe { CredDeleteW(&HSTRING::from(name.as_str()), CRED_TYPE_GENERIC, None) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(false),
        Err(e) => {
            Err(e).with_context(|| format!("deleting {name} from Windows Credential Manager"))
        }
    }
}

/// The model ids that have a key saved: this app's credentials only (names under its own
/// prefix that are model ids), never their keys.
pub fn ids() -> Result<Vec<String>> {
    let prefix = prefix();
    let mut count = 0u32;
    let mut creds: *mut *mut CREDENTIALW = ptr::null_mut();
    // SAFETY: the filter outlives the call; `creds` receives an array we free below.
    match unsafe { CredEnumerateW(&HSTRING::from(format!("{prefix}*")), None, &mut count, &mut creds) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(Vec::new()),
        Err(e) => return Err(e).context("listing this app's keys in Windows Credential Manager"),
    }
    let mut ids = Vec::new();
    // SAFETY: CredEnumerateW succeeded: `creds` holds `count` valid credential pointers until
    // CredFree. Only their type and name are read.
    unsafe {
        for &c in slice::from_raw_parts(creds, count as usize) {
            let c = &*c;
            if c.Type != CRED_TYPE_GENERIC || c.TargetName.is_null() {
                continue;
            }
            let Ok(name) = c.TargetName.to_string() else { continue };
            if let Some(id) = name.strip_prefix(prefix)
                && target(id).is_ok_and(|t| t == name)
            {
                ids.push(id.to_string());
            }
        }
        CredFree(creds.cast());
    }
    ids.sort();
    Ok(ids)
}

/// Reads the credential `name`, hands its blob to `f`, then zeroes the blob and frees it.
fn read<T>(name: &str, f: impl FnOnce(&[u8]) -> Result<T>) -> Result<Option<T>> {
    let mut cred: *mut CREDENTIALW = ptr::null_mut();
    // SAFETY: the name outlives the call; `cred` receives a buffer we free below.
    match unsafe { CredReadW(&HSTRING::from(name), CRED_TYPE_GENERIC, None, &mut cred) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(None),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("reading {name} from Windows Credential Manager"));
        }
    }
    // SAFETY: CredReadW succeeded, so `cred` points at a CREDENTIALW whose blob has
    // CredentialBlobSize bytes (or is null when empty); it stays valid until CredFree.
    let out = unsafe {
        let c = &*cred;
        let blob: &mut [u8] = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(c.CredentialBlob, c.CredentialBlobSize as usize)
        };
        let out = f(blob);
        for b in blob.iter_mut() {
            ptr::write_volatile(b, 0);
        }
        CredFree(cred.cast());
        out
    };
    out.with_context(|| format!("reading {name} from Windows Credential Manager"))
        .map(Some)
}

/// UTF-8 (saved by [`set`]) or UTF-16LE (typed into the Credential Manager window: every
/// second byte is 0 for an ASCII key; keys never contain NUL characters).
fn decode(blob: &[u8]) -> Result<String> {
    ensure!(!blob.is_empty(), "the saved key is empty");
    if blob.len().is_multiple_of(2) && blob.iter().skip(1).step_by(2).all(|&b| b == 0) {
        let mut wide: Vec<u16> = blob
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let s = String::from_utf16(&wide);
        zero(&mut wide);
        return s.context("the saved key isn't text");
    }
    match String::from_utf8(blob.to_vec()) {
        Ok(s) => Ok(s),
        Err(e) => {
            zero(&mut e.into_bytes());
            bail!("the saved key isn't text")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Deletes the test credential even when an assertion fails.
    struct Cleanup(String);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = delete(&self.0);
        }
    }

    fn unique_id() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("t-{}-{nanos:x}", std::process::id())
    }

    #[test]
    fn round_trip_in_credential_manager() {
        let id = unique_id();
        let _cleanup = Cleanup(id.clone());
        assert_eq!(target(&id).unwrap(), format!("rogerroger-test/{id}"));
        assert!(!exists(&id).unwrap());
        assert!(get(&id).unwrap().is_none());
        assert!(!delete(&id).unwrap());

        set(&id, "  test-value-1!#$%  \n").unwrap();
        assert!(exists(&id).unwrap());
        let s = get(&id).unwrap().unwrap();
        assert_eq!(s.expose(), "test-value-1!#$%");
        assert_eq!(format!("{s:?}"), "[hidden]");
        assert_eq!(format!("{s}"), "[hidden]");
        assert_eq!(format!("{:?}", Some(&s)), "Some([hidden])");

        set(&id, "test-value-2").unwrap();
        assert_eq!(get(&id).unwrap().unwrap().expose(), "test-value-2");

        assert!(delete(&id).unwrap());
        assert!(!exists(&id).unwrap());
        assert!(get(&id).unwrap().is_none());
        assert!(!delete(&id).unwrap());
    }

    #[test]
    fn ids_lists_this_apps_keys_by_model_id() {
        let id = unique_id();
        let _cleanup = Cleanup(id.clone());
        assert!(!ids().unwrap().contains(&id));
        set(&id, "test-value").unwrap();
        let listed = ids().unwrap();
        assert!(listed.contains(&id), "{listed:?}");
        // Only this app's (test) names, as model ids.
        assert!(listed.iter().all(|i| target(i).is_ok()));
        assert!(delete(&id).unwrap());
        assert!(!ids().unwrap().contains(&id));
    }

    #[test]
    fn only_model_ids_name_keys() {
        // Never another app's credential, nor a name outside our prefix.
        for bad in [
            "",
            "git:https://github.com",
            "../x",
            "a/b",
            "Upper",
            "a b",
            "a\0b",
            "ünï",
            &"a".repeat(MAX_ID_LEN + 1),
        ] {
            assert!(target(bad).is_err(), "{bad:?}");
            assert!(set(bad, "x").is_err(), "{bad:?}");
            assert!(get(bad).is_err(), "{bad:?}");
            assert!(exists(bad).is_err(), "{bad:?}");
            assert!(delete(bad).is_err(), "{bad:?}");
        }
        assert!(target(&"a".repeat(MAX_ID_LEN)).is_ok());
        assert_eq!(
            target("my-groq-2").unwrap(),
            "rogerroger-test/my-groq-2"
        );
    }

    #[test]
    fn refuses_bad_values() {
        let id = unique_id();
        assert_eq!(set(&id, "").unwrap_err().to_string(), "the key is empty");
        assert_eq!(set(&id, "   ").unwrap_err().to_string(), "the key is empty");
        for bad in ["sk abc", "sk-ab\r\nX: y", "sk-ünï"] {
            let err = set(&id, bad).unwrap_err().to_string();
            assert!(err.starts_with("the key has characters"), "{err}");
        }
        let long = "k".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let err = set(&id, &long).unwrap_err().to_string();
        assert!(!err.contains("kkkk"), "{err}");
        assert!(!exists(&id).unwrap());
    }

    #[test]
    fn decodes_utf8_and_utf16_blobs() {
        assert_eq!(decode(b"sk-abc").unwrap(), "sk-abc");
        let wide: Vec<u8> = "sk-abcd"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode(&wide).unwrap(), "sk-abcd");
        let err = decode(&[0xff, 0xfe, 0xfd]).unwrap_err().to_string();
        assert_eq!(err, "the saved key isn't text");
        assert!(decode(&[]).is_err());
    }

    #[test]
    fn zero_wipes_the_whole_allocation() {
        let mut v: Vec<u16> = Vec::with_capacity(8);
        v.extend([1, 2, 3]);
        zero(&mut v);
        assert_eq!(v, [0, 0, 0]);
        // SAFETY: the spare capacity was just written with zeros.
        let spare = unsafe { slice::from_raw_parts(v.as_ptr(), v.capacity()) };
        assert!(spare.iter().all(|&x| x == 0));
    }
}
