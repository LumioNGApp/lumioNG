//! Keeps saved-connection secrets (passwords, passphrases) in the OS credential store instead of
//! `connections.json`: macOS Keychain, Windows Credential Manager, or the Secret Service on Linux.
//!
//! One credential per connection (service `LumioNG`, account `connection-<id>`) holding the
//! secret fields as JSON. The values are the frontend's obfuscated `*Enc` strings, so the IPC
//! contract is unchanged: the frontend still sends and receives them exactly as before. When no
//! credential store is available (e.g. a Linux session without a Secret Service), secrets stay in
//! the file, sealed by the master-password vault (`vault.rs`, see `sealed.rs`) once the user has set
//! one up, and merely obfuscated until then. Tokens and other named secrets: `named.rs`.

use crate::registry::SavedConnection;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

mod named;
mod sealed;
pub use named::*;
pub use sealed::*;

#[cfg(test)]
pub mod memory;
#[cfg(test)]
mod tests;

pub const SERVICE: &str = "LumioNG";

/// Where secrets of a saved connection live.
pub trait SecretStore {
    /// Whether the store can be used at all (checked before migrating).
    fn available(&self) -> bool;
    /// `Ok(None)` when there is no credential for `id`.
    fn get(&self, id: u32) -> Result<Option<String>, String>;
    fn set(&self, id: u32, value: &str) -> Result<(), String>;
    /// Deleting a credential that does not exist is not an error.
    fn delete(&self, id: u32) -> Result<(), String>;
}

/// The platform credential store.
pub struct OsKeychain;

/// Set after the first platform failure (store locked, unlock prompt dismissed, no service): the
/// store is then left alone until the next launch instead of prompting on every registry access.
static FAILED: AtomicBool = AtomicBool::new(false);

fn account(id: u32) -> String {
    format!("connection-{id}")
}

/// Runs a blocking store call off any tokio runtime thread. The Linux Secret Service backend (zbus)
/// blocks on its own tokio runtime, which panics on a runtime thread ("Cannot start a runtime from
/// within a runtime"); services call the store from async tasks.
fn off_runtime<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if tokio::runtime::Handle::try_current().is_err() {
        return f();
    }
    std::thread::scope(|s| s.spawn(f).join()).unwrap_or_else(|p| std::panic::resume_unwind(p))
}

fn guarded_account<T: Send>(account: &str, call: impl FnOnce(&keyring::Entry) -> keyring::Result<T> + Send) -> Result<Option<T>, String> {
    if FAILED.load(Ordering::Relaxed) {
        return Err("credential store unavailable".into());
    }
    off_runtime(|| match keyring::Entry::new(SERVICE, account).and_then(|e| call(&e)) {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => {
            // A value the store refuses says nothing about the other credentials.
            if !matches!(e, keyring::Error::TooLong(..) | keyring::Error::Invalid(..) | keyring::Error::BadEncoding(_) | keyring::Error::BadDataFormat(..) | keyring::Error::Ambiguous(_)) {
                FAILED.store(true, Ordering::Relaxed);
            }
            Err(e.to_string())
        }
    })
}

/// Raw credentials by account name.
trait Entries {
    fn get(&self, account: &str) -> Result<Option<String>, String>;
    fn set(&self, account: &str, value: &str) -> Result<(), String>;
    fn delete(&self, account: &str) -> Result<(), String>;
}

struct OsEntries;

impl Entries for OsEntries {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        guarded_account(account, |e| e.get_password())
    }
    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        guarded_account(account, |e| e.set_password(value)).map(|_| ())
    }
    fn delete(&self, account: &str) -> Result<(), String> {
        guarded_account(account, |e| e.delete_credential()).map(|_| ())
    }
}

/// Longest value one credential takes, in UTF-16 units: Windows allows 2560 bytes.
const MAX_UNITS: usize = if cfg!(windows) { 1200 } else { usize::MAX };
/// A longer value is stored in parts; its own credential then holds `<mark><tag>:<count>`.
const PARTS_MARK: &str = "lumiong-parts:";

fn part_accounts(account: &str, head: &str) -> Vec<String> {
    let parsed = head.strip_prefix(PARTS_MARK).and_then(|r| r.split_once(':')).and_then(|(tag, n)| Some((tag, n.parse::<usize>().ok()?)));
    parsed.map_or_else(Vec::new, |(tag, n)| (0..n.min(1000)).map(|i| format!("{account}#{tag}-{i}")).collect())
}

fn read_value(e: &dyn Entries, account: &str) -> Result<Option<String>, String> {
    let Some(head) = e.get(account)? else { return Ok(None) };
    let parts = part_accounts(account, &head);
    if parts.is_empty() {
        return Ok(Some(head));
    }
    parts.iter().map(|p| e.get(p)?.ok_or_else(|| "a part of the stored secret is missing".to_string())).collect::<Result<String, _>>().map(Some)
}

/// The parts are written first and the old ones removed last, so the value is whole at every step.
fn write_value(e: &dyn Entries, account: &str, value: &str, max_units: usize) -> Result<(), String> {
    let mut old = e.get(account).ok().flatten().map(|head| part_accounts(account, &head)).unwrap_or_default();
    if value.encode_utf16().count() <= max_units {
        e.set(account, value)?;
    } else {
        let mut parts = vec![String::new()];
        let mut units = 0;
        for c in value.chars() {
            if units + c.len_utf16() > max_units {
                parts.push(String::new());
                units = 0;
            }
            units += c.len_utf16();
            if let Some(p) = parts.last_mut() {
                p.push(c);
            }
        }
        let head = format!("{PARTS_MARK}{:x}:{}", crate::util::now_ms(), parts.len());
        let names = part_accounts(account, &head);
        for (name, part) in names.iter().zip(&parts) {
            e.set(name, part)?;
        }
        e.set(account, &head)?;
        old.retain(|o| !names.contains(o));
    }
    for p in old {
        let _ = e.delete(&p);
    }
    Ok(())
}

fn delete_value(e: &dyn Entries, account: &str) -> Result<(), String> {
    let parts = e.get(account).ok().flatten().map(|head| part_accounts(account, &head)).unwrap_or_default();
    e.delete(account)?;
    for p in parts {
        let _ = e.delete(&p);
    }
    Ok(())
}

impl SecretStore for OsKeychain {
    fn available(&self) -> bool {
        !FAILED.load(Ordering::Relaxed) && off_runtime(|| keyring::Entry::store_status().is_ok())
    }
    fn get(&self, id: u32) -> Result<Option<String>, String> {
        read_value(&OsEntries, &account(id))
    }
    fn set(&self, id: u32, value: &str) -> Result<(), String> {
        write_value(&OsEntries, &account(id), value, MAX_UNITS)
    }
    fn delete(&self, id: u32) -> Result<(), String> {
        delete_value(&OsEntries, &account(id))
    }
}

/// OIDC refresh tokens: one credential per connection id (account `oidc-refresh-<id>`), kept apart
/// from the connection secrets so saving or clearing a connection never touches them.
pub trait TokenStore: SecretStore {
    fn token_get(&self, id: u32) -> Result<Option<String>, String>;
    fn token_set(&self, id: u32, value: &str) -> Result<(), String>;
    fn token_delete(&self, id: u32) -> Result<(), String>;
}

fn token_account(id: u32) -> String {
    format!("oidc-refresh-{id}")
}

impl TokenStore for OsKeychain {
    fn token_get(&self, id: u32) -> Result<Option<String>, String> {
        read_value(&OsEntries, &token_account(id))
    }
    fn token_set(&self, id: u32, value: &str) -> Result<(), String> {
        write_value(&OsEntries, &token_account(id), value, MAX_UNITS)
    }
    fn token_delete(&self, id: u32) -> Result<(), String> {
        delete_value(&OsEntries, &token_account(id))
    }
}

/// The secret fields of a connection, as stored in one credential.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Secrets {
    pub password_enc: String,
    pub tls_certificate_key_file_password_enc: String,
    pub ssh_password_enc: String,
    pub ssh_passphrase_enc: String,
    pub proxy_password_enc: String,
    pub aws_session_token_enc: String,
}

impl Secrets {
    pub fn of(c: &SavedConnection) -> Self {
        Secrets {
            password_enc: c.password_enc.clone(),
            tls_certificate_key_file_password_enc: c.tls_certificate_key_file_password_enc.clone(),
            ssh_password_enc: c.ssh_password_enc.clone(),
            ssh_passphrase_enc: c.ssh_passphrase_enc.clone(),
            proxy_password_enc: c.proxy_password_enc.clone(),
            aws_session_token_enc: c.aws_session_token_enc.clone(),
        }
    }
    pub fn is_empty(&self) -> bool {
        *self == Secrets::default()
    }
    fn apply(self, c: &mut SavedConnection) {
        c.password_enc = self.password_enc;
        c.tls_certificate_key_file_password_enc = self.tls_certificate_key_file_password_enc;
        c.ssh_password_enc = self.ssh_password_enc;
        c.ssh_passphrase_enc = self.ssh_passphrase_enc;
        c.proxy_password_enc = self.proxy_password_enc;
        c.aws_session_token_enc = self.aws_session_token_enc;
    }
}

/// Connections whose credential exists but could not be read this time (store locked or gone).
pub type Locked = HashSet<u32>;

/// Fills in the secrets of every connection kept in the store. A connection whose credential has
/// vanished drops its flag; one whose credential can't be read now is reported in `Locked` and keeps
/// its flag, so a later save doesn't mistake "unreadable" for "cleared".
pub fn fill(list: &mut [SavedConnection], store: &dyn SecretStore) -> Locked {
    let mut locked = Locked::new();
    for c in list.iter_mut().filter(|c| c.secrets_in_keychain) {
        match store.get(c.id) {
            Ok(Some(json)) => match serde_json::from_str::<Secrets>(&json) {
                Ok(s) => s.apply(c),
                Err(_) => c.secrets_in_keychain = false,
            },
            Ok(None) => c.secrets_in_keychain = false,
            Err(_) => {
                locked.insert(c.id);
            }
        }
    }
    locked
}

/// Whether some connection still has secrets in the file that the store could take.
pub fn needs_migration(list: &[SavedConnection], store: &dyn SecretStore) -> bool {
    list.iter().any(|c| !c.secrets_in_keychain && !Secrets::of(c).is_empty()) && store.available()
}

/// Whether `file` (from [`sync`]) still shows a secret that is new or changed since `before`.
pub fn refused(before: &[SavedConnection], file: &[SavedConnection]) -> bool {
    file.iter().any(|c| {
        let s = Secrets::of(c);
        !s.is_empty() && before.iter().find(|b| b.id == c.id).is_none_or(|b| Secrets::of(b) != s)
    })
}

/// Brings the store in line with `after` (the full list, secrets included) given `before` (as
/// loaded), and returns what goes into the file: secrets blanked for every connection kept in the
/// store, left in place where the store refused them.
pub fn sync(before: &[SavedConnection], after: &[SavedConnection], locked: &Locked, store: &dyn SecretStore) -> Vec<SavedConnection> {
    let mut file = Vec::with_capacity(after.len());
    for a in after {
        let mut c = a.clone();
        let secrets = Secrets::of(a);
        let prev = before.iter().find(|b| b.id == a.id);
        if locked.contains(&a.id) && secrets.is_empty() {
            // Unreadable right now: leave the credential alone.
        } else if secrets.is_empty() {
            if c.secrets_in_keychain {
                let _ = store.delete(c.id);
            }
            c.secrets_in_keychain = false;
        } else if c.secrets_in_keychain && prev.is_some_and(|b| b.secrets_in_keychain && Secrets::of(b) == secrets) {
            // Unchanged and already stored.
        } else {
            let json = serde_json::to_string(&secrets).unwrap_or_default();
            c.secrets_in_keychain = store.set(c.id, &json).is_ok();
        }
        if c.secrets_in_keychain {
            Secrets::default().apply(&mut c);
        }
        file.push(c);
    }
    for b in before.iter().filter(|b| b.secrets_in_keychain && !after.iter().any(|a| a.id == b.id)) {
        let _ = store.delete(b.id);
    }
    file
}
