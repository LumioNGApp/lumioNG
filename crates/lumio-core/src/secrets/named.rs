//! Secrets kept apart from the connection secrets: OIDC refresh tokens, Atlas Service Account
//! client secrets and CSFLE credentials. Each goes to the credential store under its own account, or
//! (without one) sealed by the vault into its own JSON file; never written in the clear.

use super::sealed::VaultCtx;
use super::{delete_value, read_value, write_value, OsEntries, OsKeychain, SecretStore, TokenStore, MAX_UNITS};
use crate::error::AppError;
use crate::registry;
use crate::vault;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ---- OIDC refresh tokens -------------------------------------------------------------------------

/// Where a refresh token ended up.
#[derive(Debug, PartialEq)]
pub enum TokenOutcome {
    Keychain,
    Vault,
    /// Not written anywhere (the caller keeps it in memory for this run). The reason never contains the token.
    NotPersisted(&'static str),
}

pub(super) fn tokens_path(ctx: &VaultCtx) -> PathBuf {
    ctx.path.with_file_name("oidc_tokens.json")
}

/// The stored refresh token of connection `id`: from the credential store, or (without one) opened
/// from the vault when it is unlocked. `None` when absent or unreadable.
pub fn oidc_token_load(store: &dyn TokenStore, ctx: &VaultCtx, id: u32) -> Option<String> {
    let stored = if store.available() { store.token_get(id).ok().flatten() } else { None };
    stored.or_else(|| open_named(ctx, &tokens_path(ctx), &id.to_string()))
}

/// Persists a refresh token: in the credential store, or sealed by the vault when there is no store.
/// A locked or uninitialized vault means it is NOT persisted (never written in the clear).
pub fn oidc_token_save(store: &dyn TokenStore, ctx: &VaultCtx, id: u32, token: &str) -> TokenOutcome {
    if store.available() {
        return match store.token_set(id, token) {
            Ok(()) => {
                drop_named(&tokens_path(ctx), &id.to_string());
                TokenOutcome::Keychain
            }
            Err(_) => TokenOutcome::NotPersisted("the credential store refused the write"),
        };
    }
    if !ctx.session.is_unlocked() {
        return TokenOutcome::NotPersisted(match vault::read_file(&ctx.path) {
            Ok(None) => "no master password is set up",
            _ => "the vault is locked",
        });
    }
    match seal_named(ctx, &tokens_path(ctx), &id.to_string(), token) {
        Ok(()) => TokenOutcome::Vault,
        Err(AppError::Vault(_)) => TokenOutcome::NotPersisted("the token could not be sealed"),
        Err(_) => TokenOutcome::NotPersisted("the token file could not be written"),
    }
}

/// Drops the stored refresh token of connection `id` (sign-out, or the connection was deleted). Needs no unlocked vault.
pub fn oidc_token_forget(store: &dyn TokenStore, ctx: &VaultCtx, id: u32) {
    if store.available() {
        let _ = store.token_delete(id);
    }
    drop_named(&tokens_path(ctx), &id.to_string());
}

// ---- Atlas Service Account secrets ---------------------------------------------------------------

/// Service Account client secrets for the Atlas Admin API: one credential per client id (account
/// `atlas-sa-<clientId>`), apart from every connection secret. Without a credential store the secret
/// is sealed by the vault into `atlas_secrets.json`; a locked or missing vault means it is refused
/// (never written in the clear).
pub trait NamedSecretStore {
    fn named_available(&self) -> bool;
    fn named_get(&self, account: &str) -> Result<Option<String>, String>;
    fn named_set(&self, account: &str, value: &str) -> Result<(), String>;
    fn named_delete(&self, account: &str) -> Result<(), String>;
}

impl NamedSecretStore for OsKeychain {
    fn named_available(&self) -> bool {
        SecretStore::available(self)
    }
    fn named_get(&self, account: &str) -> Result<Option<String>, String> {
        read_value(&OsEntries, account)
    }
    fn named_set(&self, account: &str, value: &str) -> Result<(), String> {
        write_value(&OsEntries, account, value, MAX_UNITS)
    }
    fn named_delete(&self, account: &str) -> Result<(), String> {
        delete_value(&OsEntries, account)
    }
}

/// Credential-store account of a Service Account.
pub fn atlas_account(client_id: &str) -> String {
    format!("atlas-sa-{client_id}")
}

const ATLAS_FILE: &str = "atlas_secrets.json";
/// Sealed fallback file of the CSFLE credentials (one entry per connection).
const CSFLE_FILE: &str = "csfle_secrets.json";

pub(super) fn atlas_path(ctx: &VaultCtx) -> PathBuf {
    ctx.path.with_file_name(ATLAS_FILE)
}

pub(super) fn csfle_path(ctx: &VaultCtx) -> PathBuf {
    ctx.path.with_file_name(CSFLE_FILE)
}

/// `account -> vault-sealed secret` (tokens: `connection id -> ...`); empty when there is no file. A
/// damaged file is set aside, never overwritten; one that cannot be read now is an error.
fn read_named(path: &Path) -> Result<BTreeMap<String, String>, AppError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(AppError::io(e)),
    };
    match serde_json::from_slice(&bytes) {
        Ok(map) => Ok(map),
        Err(e) => {
            tracing::warn!("{} is damaged ({e}); set aside", path.display());
            std::fs::rename(path, path.with_extension(format!("json.corrupt-{}", crate::util::now_ms()))).map_err(AppError::io)?;
            Ok(BTreeMap::new())
        }
    }
}

/// The value sealed under `account` in `file`, when the vault is unlocked.
fn open_named(ctx: &VaultCtx, file: &Path, account: &str) -> Option<String> {
    let sealed = read_named(file).ok()?.remove(account)?;
    ctx.session.with(|v| v.open(&sealed).ok()).flatten()
}

/// Seals `value` under `account` in `file`.
fn seal_named(ctx: &VaultCtx, file: &Path, account: &str, value: &str) -> Result<(), AppError> {
    let Some(Ok(sealed)) = ctx.session.with(|v| v.seal(value)) else {
        return Err(AppError::Vault("vault_seal_failed".into()));
    };
    let mut map = read_named(file)?;
    map.insert(account.to_string(), sealed);
    write_named(file, &map)
}

fn drop_named(file: &Path, account: &str) {
    let Ok(mut map) = read_named(file) else { return };
    if map.remove(account).is_some() {
        let _ = write_named(file, &map);
    }
}

/// Moves what an earlier run without a credential store had sealed into the store that is there now.
/// The vault must be unlocked; a value that cannot be moved stays in its file.
pub fn move_named_to_store<S: TokenStore + NamedSecretStore>(store: &S, ctx: &VaultCtx) {
    for file in [tokens_path(ctx), atlas_path(ctx), csfle_path(ctx)] {
        let Ok(map) = read_named(&file) else { continue };
        for account in map.keys() {
            let Some(value) = open_named(ctx, &file, account) else { continue };
            let moved = match account.parse::<u32>() {
                Ok(id) if file == tokens_path(ctx) => store.token_set(id, &value),
                _ => store.named_set(account, &value),
            };
            if moved.is_ok() {
                drop_named(&file, account);
            }
        }
    }
}

fn write_named(path: &Path, map: &BTreeMap<String, String>) -> Result<(), AppError> {
    if map.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(AppError::io(e)),
            _ => Ok(()),
        };
    }
    let s = serde_json::to_string_pretty(map).map_err(|e| AppError::Serialize(e.to_string()))?;
    registry::write_atomic(path, s.as_bytes())
}

/// Where a saved named secret (Atlas client secret, CSFLE credentials) ended up.
#[derive(Debug, PartialEq)]
pub enum AtlasSecretOutcome {
    Keychain,
    Vault,
}

fn named_load(store: &dyn NamedSecretStore, ctx: &VaultCtx, file: &Path, account: &str) -> Option<String> {
    let stored = if store.named_available() { store.named_get(account).ok().flatten() } else { None };
    stored.or_else(|| open_named(ctx, file, account))
}

fn named_exists(store: &dyn NamedSecretStore, file: &Path, account: &str) -> bool {
    store.named_available() && store.named_get(account).ok().flatten().is_some() || read_named(file).is_ok_and(|m| m.contains_key(account))
}

/// `Vault("vault_locked" | "vault_uninitialized" | "vault_seal_failed")` when there is no credential
/// store and the vault cannot seal the value, `Vault("keychain_refused")` when the store refuses.
fn named_save(store: &dyn NamedSecretStore, ctx: &VaultCtx, file: &Path, account: &str, secret: &str) -> Result<AtlasSecretOutcome, AppError> {
    if store.named_available() {
        store.named_set(account, secret).map_err(|_| AppError::Vault("keychain_refused".into()))?;
        drop_named(file, account);
        return Ok(AtlasSecretOutcome::Keychain);
    }
    if !ctx.session.is_unlocked() {
        return Err(AppError::Vault(match vault::read_file(&ctx.path) {
            Ok(None) => "vault_uninitialized".into(),
            _ => "vault_locked".into(),
        }));
    }
    seal_named(ctx, file, account, secret)?;
    Ok(AtlasSecretOutcome::Vault)
}

fn named_forget(store: &dyn NamedSecretStore, file: &Path, account: &str) {
    if store.named_available() {
        let _ = store.named_delete(account);
    }
    drop_named(file, account);
}

/// The stored client secret, or `None` when absent / unreadable (locked vault).
pub fn atlas_secret_load(store: &dyn NamedSecretStore, ctx: &VaultCtx, client_id: &str) -> Option<String> {
    named_load(store, ctx, &atlas_path(ctx), &atlas_account(client_id))
}

/// Whether a secret is stored for `client_id` (a sealed one counts even while the vault is locked).
pub fn atlas_secret_exists(store: &dyn NamedSecretStore, ctx: &VaultCtx, client_id: &str) -> bool {
    named_exists(store, &atlas_path(ctx), &atlas_account(client_id))
}

/// Persists the client secret (see `named_save` for the refusal codes).
pub fn atlas_secret_save(store: &dyn NamedSecretStore, ctx: &VaultCtx, client_id: &str, secret: &str) -> Result<AtlasSecretOutcome, AppError> {
    named_save(store, ctx, &atlas_path(ctx), &atlas_account(client_id), secret)
}

/// Drops the stored secret (needs no unlocked vault).
pub fn atlas_secret_forget(store: &dyn NamedSecretStore, ctx: &VaultCtx, client_id: &str) {
    named_forget(store, &atlas_path(ctx), &atlas_account(client_id));
}

// ---- CSFLE (KMS credentials + local master key) ------------------------------------------------------

/// Credential-store account of connection `id`'s CSFLE secret (see `csfle::KmsSecrets`).
pub fn csfle_account(id: u32) -> String {
    format!("csfle-{id}")
}

/// The stored KMS credentials JSON, or `None` when absent / unreadable (locked vault).
pub fn csfle_secret_load(store: &dyn NamedSecretStore, ctx: &VaultCtx, id: u32) -> Option<String> {
    named_load(store, ctx, &csfle_path(ctx), &csfle_account(id))
}

pub fn csfle_secret_exists(store: &dyn NamedSecretStore, ctx: &VaultCtx, id: u32) -> bool {
    named_exists(store, &csfle_path(ctx), &csfle_account(id))
}

pub fn csfle_secret_save(store: &dyn NamedSecretStore, ctx: &VaultCtx, id: u32, json: &str) -> Result<AtlasSecretOutcome, AppError> {
    named_save(store, ctx, &csfle_path(ctx), &csfle_account(id), json)
}

/// Drops the stored credentials (the connection or its encryption setup was removed).
pub fn csfle_secret_forget(store: &dyn NamedSecretStore, ctx: &VaultCtx, id: u32) {
    named_forget(store, &csfle_path(ctx), &csfle_account(id));
}
