//! API key storage backed by Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`).
//!
//! Keys are stored as `CRED_TYPE_GENERIC` under target `Freefall/<ACCOUNT>`
//! (matching macOS `KeychainStore` service `ai.freefall.app`). They are never
//! written to disk files, logs, or WebSocket frames, and are only passed via
//! environment variables to a Brain process that this client spawns itself.

use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

pub const DEFAULT_PREFIX: &str = "Freefall";

/// Known provider API key environment variable names (matches `KeychainStore`).
pub const KNOWN_ACCOUNTS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "AI_GATEWAY_API_KEY",
    "OPENAI_COMPATIBLE_API_KEY",
    "TYPESAFE_API_KEY",
    "DEEPGRAM_API_KEY",
];

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn target_name(prefix: &str, account: &str) -> Vec<u16> {
    to_wide(&format!("{prefix}/{account}"))
}

/// Save or update a secret in Windows Credential Manager.
pub fn save_with_prefix(prefix: &str, account: &str, secret: &str) -> Result<(), String> {
    let mut target = target_name(prefix, account);
    let mut user = to_wide(account);
    let mut blob = secret.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(user.as_mut_ptr()),
        ..Default::default()
    };
    // SAFETY: all pointers in `cred` stay valid for the duration of CredWriteW.
    unsafe { CredWriteW(&cred, 0) }.map_err(|e| format!("CredWriteW({account}): {e}"))
}

/// Read a secret from Windows Credential Manager (`None` if not stored).
pub fn read_with_prefix(prefix: &str, account: &str) -> Option<String> {
    let target = target_name(prefix, account);
    let mut ptr: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `target` is NUL-terminated; `ptr` is freed via CredFree on success.
    let ok = unsafe { CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None, &mut ptr) };
    if ok.is_err() || ptr.is_null() {
        return None;
    }
    // SAFETY: CredReadW succeeded so `ptr` points to a valid CREDENTIALW.
    let result = unsafe {
        let cred = &*ptr;
        let out = if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
            Some(String::new())
        } else {
            let slice = std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize);
            String::from_utf8(slice.to_vec()).ok()
        };
        CredFree(ptr as *const _);
        out
    };
    result
}

/// Delete a stored secret (returns `Ok(())` if removed or already absent).
pub fn delete_with_prefix(prefix: &str, account: &str) -> Result<(), String> {
    let target = target_name(prefix, account);
    // SAFETY: `target` is NUL-terminated.
    match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
        Ok(()) => Ok(()),
        Err(e) if e.code().0 as u32 == 0x8007_0490 => Ok(()), // ERROR_NOT_FOUND
        Err(e) => Err(format!("CredDeleteW({account}): {e}")),
    }
}

pub fn save(account: &str, secret: &str) -> Result<(), String> {
    save_with_prefix(DEFAULT_PREFIX, account, secret)
}

pub fn read(account: &str) -> Option<String> {
    read_with_prefix(DEFAULT_PREFIX, account)
}

pub fn has(account: &str) -> bool {
    read(account).is_some_and(|v| !v.is_empty())
}

pub fn delete(account: &str) -> Result<(), String> {
    delete_with_prefix(DEFAULT_PREFIX, account)
}

/// Collect all saved `(ENV_VAR, value)` pairs for handing to our own Brain child process.
pub fn saved_env_keys() -> Vec<(String, String)> {
    KNOWN_ACCOUNTS
        .iter()
        .filter_map(|&name| read(name).filter(|v| !v.is_empty()).map(|v| (name.to_string(), v)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_manager_round_trip() {
        let prefix = "FreefallUnitTest";
        let acct = "TEST_EPHEMERAL_KEY";
        let _ = delete_with_prefix(prefix, acct);
        assert_eq!(read_with_prefix(prefix, acct), None);
        save_with_prefix(prefix, acct, "dummy-value-123").unwrap();
        assert_eq!(read_with_prefix(prefix, acct).as_deref(), Some("dummy-value-123"));
        save_with_prefix(prefix, acct, "updated-value-456").unwrap();
        assert_eq!(read_with_prefix(prefix, acct).as_deref(), Some("updated-value-456"));
        delete_with_prefix(prefix, acct).unwrap();
        assert_eq!(read_with_prefix(prefix, acct), None);
    }
}
