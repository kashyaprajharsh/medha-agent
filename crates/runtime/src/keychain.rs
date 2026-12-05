//! Saved keys in the system keychain, all in one entry so a new build asks for access once.
//! Windows keeps one entry per key: its store caps an entry's size and never asks for access.
//! Callers hold the credentials lock, since a write rewrites the whole entry.

use super::KEYRING_SERVICE;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The entry holding every key; no key id has this form.
const ALL_KEYS: &str = "medha://saved-keys";

type Keys = BTreeMap<String, String>;

/// Which Medha home the entries belong to: `None` for `~/.medha`, else its folder's fingerprint.
/// One keychain serves every home, so another home's names must differ from the default's.
struct Home(Option<String>);

impl Home {
    fn current() -> Home {
        let Ok(home) = super::medha_home().map(|home| resolved(&home)) else {
            return Home(None);
        };
        let default = dirs::home_dir().map(|home| resolved(&home.join(".medha")));
        if default.as_ref() == Some(&home) {
            return Home(None);
        }
        Home(Some(super::fingerprint(
            home.as_os_str().as_encoded_bytes(),
        )))
    }

    fn all_keys(&self) -> String {
        match &self.0 {
            None => ALL_KEYS.to_owned(),
            Some(tag) => format!("{ALL_KEYS}#{tag}"),
        }
    }

    /// A key's own entry: Windows keeps each key in one; earlier versions did everywhere.
    fn own(&self, id: &str) -> String {
        match &self.0 {
            None => id.to_owned(),
            Some(tag) => format!("{id}#home-{tag}"),
        }
    }

    /// Entries an earlier version saved one per key, which only `~/.medha` may claim.
    fn has_earlier_entries(&self) -> bool {
        self.0.is_none()
    }
}

/// The same folder however it is written: through links, relative or not.
fn resolved(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_owned())
}

fn entry(account: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, account)
}

fn read_all(home: &Home) -> keyring::Result<Keys> {
    match entry(&home.all_keys())?.get_password() {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|_| keyring::Error::BadEncoding(Vec::new()))
        }
        Err(keyring::Error::NoEntry) => Ok(Keys::new()),
        Err(error) => Err(error),
    }
}

/// An empty set removes the entry, so a move out of the keychain leaves nothing behind.
fn write_all(home: &Home, keys: &Keys) -> keyring::Result<()> {
    if keys.is_empty() {
        return match entry(&home.all_keys())?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error),
        };
    }
    let text = serde_json::to_string(keys).expect("a map of strings serializes");
    entry(&home.all_keys())?.set_password(&text)
}

fn read_own_entry(account: &str) -> keyring::Result<Option<String>> {
    match entry(account)?.get_password() {
        Ok(key) => Ok(Some(key)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error),
    }
}

fn forget_own_entry(account: &str) {
    let _ = entry(account).and_then(|old| old.delete_credential());
}

/// The key saved under `id`; an empty one counts as none.
pub(super) fn get(id: &str) -> keyring::Result<Option<String>> {
    let home = Home::current();
    let key = if cfg!(windows) {
        read_own_entry(&home.own(id))?
    } else {
        match read_all(&home)?.remove(id) {
            Some(key) => Some(key),
            None if home.has_earlier_entries() => read_own_entry(id)?,
            None => None,
        }
    };
    Ok(key.filter(|key| !key.is_empty()))
}

/// Like [`get`], and a key still in an earlier version's own entry moves into the shared one.
pub(super) fn get_and_adopt(id: &str) -> keyring::Result<Option<String>> {
    let home = Home::current();
    if cfg!(windows) || !home.has_earlier_entries() {
        return get(id);
    }
    let mut keys = read_all(&home)?;
    if let Some(key) = keys.get(id) {
        return Ok(Some(key.clone()).filter(|key| !key.is_empty()));
    }
    let Some(key) = read_own_entry(id)?.filter(|key| !key.is_empty()) else {
        return Ok(None);
    };
    keys.insert(id.to_owned(), key.clone());
    // The old entry goes only once the shared one holds the key.
    if write_all(&home, &keys).is_ok() {
        forget_own_entry(id);
    }
    Ok(Some(key))
}

pub(super) fn set(id: &str, key: &str) -> keyring::Result<()> {
    let home = Home::current();
    if cfg!(windows) {
        return entry(&home.own(id))?.set_password(key);
    }
    let mut keys = read_all(&home)?;
    keys.insert(id.to_owned(), key.to_owned());
    write_all(&home, &keys)?;
    // An earlier version's entry for this id would otherwise outlive the key it held.
    if home.has_earlier_entries() {
        forget_own_entry(id);
    }
    Ok(())
}

/// Removes the key from the shared entry and from any earlier version's own entry.
pub(super) fn delete(id: &str) {
    let home = Home::current();
    if !cfg!(windows)
        && let Ok(mut keys) = read_all(&home)
        && keys.remove(id).is_some()
    {
        let _ = write_all(&home, &keys);
    }
    if cfg!(windows) || home.has_earlier_entries() {
        forget_own_entry(&home.own(id));
    }
}
