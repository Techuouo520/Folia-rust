// Platform sessions kept in the system keyring, one vault entry for all of them on macOS; every call blocks.

use std::collections::BTreeMap;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::OmniError;

// Rebuilt ad-hoc macOS apps re-ask per entry; Windows caps an entry at 1280 UTF-16 units, so only macOS merges.
const USE_VAULT: bool = cfg!(target_os = "macos");
const VAULT_ACCOUNT: &str = "accounts-vault";

// One keychain read per launch; held across read-modify-write so concurrent saves never drop each other.
static VAULT: Mutex<Option<(String, Vault)>> = Mutex::new(None);

#[derive(Clone, Default, Serialize, Deserialize)]
struct Vault {
    #[serde(default)]
    entries: BTreeMap<String, String>,
}

fn entry(service: &str, provider: &str) -> Result<keyring::Entry, OmniError> {
    Ok(keyring::Entry::new(service, &format!("{provider}-session"))?)
}

fn read_entry(entry: &keyring::Entry) -> Result<Option<String>, OmniError> {
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn remove_entry(entry: &keyring::Entry) -> Result<(), OmniError> {
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The vault as stored; a keyring failure is an error, never an empty vault that would drop every session.
fn current(slot: &mut Option<(String, Vault)>, service: &str) -> Result<Vault, OmniError> {
    if let Some((cached, vault)) = slot.as_ref()
        && cached == service
    {
        return Ok(vault.clone());
    }
    let vault = match read_entry(&keyring::Entry::new(service, VAULT_ACCOUNT)?)? {
        Some(raw) => serde_json::from_str(&raw).map_err(OmniError::SessionVault)?,
        None => Vault::default(),
    };
    *slot = Some((service.to_owned(), vault.clone()));
    Ok(vault)
}

/// The vault to change: one that no longer parses has lost its sessions already, so it is replaced, not kept forever.
fn writable(slot: &mut Option<(String, Vault)>, service: &str) -> Result<Vault, OmniError> {
    match current(slot, service) {
        Err(OmniError::SessionVault(err)) => {
            tracing::warn!(error = %err, "replacing the unreadable session vault");
            Ok(Vault::default())
        }
        other => other,
    }
}

fn store(slot: &mut Option<(String, Vault)>, service: &str, vault: Vault) -> Result<(), OmniError> {
    let raw = serde_json::to_string(&vault).map_err(OmniError::SessionVault)?;
    keyring::Entry::new(service, VAULT_ACCOUNT)?.set_password(&raw)?;
    *slot = Some((service.to_owned(), vault));
    Ok(())
}

pub(crate) fn load(service: &str, provider: &str) -> Result<Option<String>, OmniError> {
    let legacy = entry(service, provider)?;
    if !USE_VAULT {
        return read_entry(&legacy);
    }
    let mut slot = VAULT.lock();
    let mut vault = current(&mut slot, service)?;
    if let Some(value) = vault.entries.get(provider) {
        return Ok(Some(value.clone()));
    }
    let Some(value) = read_entry(&legacy)? else { return Ok(None) };
    // A session kept before the vault: the old entry goes only once the keychain has accepted the copy.
    vault.entries.insert(provider.to_owned(), value.clone());
    let moved = store(&mut slot, service, vault).and_then(|()| remove_entry(&legacy));
    if let Err(err) = moved {
        tracing::warn!(error = %err, provider, "cannot move the session into the vault");
    }
    Ok(Some(value))
}

pub(crate) fn save(service: &str, provider: &str, value: &str) -> Result<(), OmniError> {
    if USE_VAULT {
        let mut slot = VAULT.lock();
        let mut vault = writable(&mut slot, service)?;
        vault.entries.insert(provider.to_owned(), value.to_owned());
        store(&mut slot, service, vault)?;
    } else {
        entry(service, provider)?.set_password(value)?;
    }
    tracing::info!(provider, "session kept in the system keyring");
    Ok(())
}

pub(crate) fn delete(service: &str, provider: &str) -> Result<(), OmniError> {
    if USE_VAULT {
        let mut slot = VAULT.lock();
        let mut vault = writable(&mut slot, service)?;
        if vault.entries.remove(provider).is_some() {
            store(&mut slot, service, vault)?;
        }
    }
    remove_entry(&entry(service, provider)?)
}
