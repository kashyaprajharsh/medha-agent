//! Keys in the keychain share one entry per Medha home; keys an earlier version saved one per
//! entry move into `~/.medha`'s, and no other home can reach them.
// Windows keeps one entry per key, and its home folder does not follow the `HOME` set here.
#![cfg(not(windows))]

use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi};
use runtime::config::{self, Config};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

type Entries = Arc<Mutex<BTreeMap<(String, String), Vec<u8>>>>;

/// A keychain in memory where every entry with the same name is the same entry, as in the real one.
#[derive(Debug)]
struct Keychain(Entries);

#[derive(Debug)]
struct Slot(Entries, (String, String));

impl CredentialApi for Slot {
    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(self.1.clone(), secret.to_vec());
        Ok(())
    }

    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .get(&self.1)
            .cloned()
            .ok_or(keyring::Error::NoEntry)
    }

    fn delete_credential(&self) -> keyring::Result<()> {
        self.0
            .lock()
            .unwrap()
            .remove(&self.1)
            .map(|_| ())
            .ok_or(keyring::Error::NoEntry)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl CredentialBuilderApi for Keychain {
    fn build(
        &self,
        _: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        Ok(Box::new(Slot(
            self.0.clone(),
            (service.into(), user.into()),
        )))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn names(entries: &Entries) -> Vec<String> {
    entries
        .lock()
        .unwrap()
        .keys()
        .map(|(_, name)| name.clone())
        .collect()
}

/// Runs Medha against `home`, or `~/.medha` when `None`.
fn use_home(home: Option<&Path>) {
    match home {
        // SAFETY: this integration binary has one test, so no other thread reads the environment.
        Some(home) => unsafe { std::env::set_var("MEDHA_HOME", home) },
        // SAFETY: as above.
        None => unsafe { std::env::remove_var("MEDHA_HOME") },
    }
}

const A: &str = "https://a.example/v1";
const B: &str = "https://b.example/v1";
const SEARCH: &str = "search://tavily";
const BRAVE: &str = "search://brave";
const ALL_KEYS: &str = "medha://saved-keys";

#[test]
fn each_home_keeps_its_keys_in_one_entry_of_its_own() {
    let files = tempfile::tempdir().unwrap();
    let other = files.path().join("other");
    let third = files.path().join("third");
    // SAFETY: as in `use_home`; `~/.medha` is then a folder inside this test's own directory.
    unsafe { std::env::set_var("HOME", files.path()) };
    use_home(None);
    let entries = Entries::default();
    keyring::set_default_credential_builder(Box::new(Keychain(entries.clone())));
    let cfg: Config = toml::from_str(&format!(
        "[models.a]\nprotocol = \"open-ai-chat\"\nbase_url = \"{A}\"\nmodel = \"m\"\nauth = \"bearer\"\n\n\
         [models.b]\nprotocol = \"open-ai-chat\"\nbase_url = \"{B}\"\nmodel = \"m\"\nauth = \"bearer\"\n"
    ))
    .unwrap();

    // An earlier version kept these keys in entries of their own.
    for (id, key) in [(A, "key-a"), (BRAVE, "key-old")] {
        keyring::Entry::new("medha", id)
            .unwrap()
            .set_password(key)
            .unwrap();
    }

    // `~/.medha`: the first read moves a key into the shared entry and removes its old one.
    config::move_keys(&cfg, true).unwrap();
    assert_eq!(config::load_key(A).as_deref(), Some("key-a"));
    assert_eq!(names(&entries), [ALL_KEYS, BRAVE]);
    config::store_key(B, "key-b").unwrap();
    config::store_key(SEARCH, "key-s").unwrap();
    assert_eq!(names(&entries), [ALL_KEYS, BRAVE]);
    for (id, key) in [(A, "key-a"), (B, "key-b"), (SEARCH, "key-s")] {
        assert_eq!(config::load_key(id).as_deref(), Some(key), "{id}");
    }

    // Another home with keys in its file finds none of `~/.medha`'s, old or new.
    use_home(Some(&other));
    for id in [A, SEARCH, BRAVE] {
        assert_eq!(config::load_key(id), None, "{id}");
    }

    // With the keychain chosen, it gets an entry of its own and leaves `~/.medha`'s alone.
    config::move_keys(&cfg, true).unwrap();
    config::store_key(A, "other-a").unwrap();
    assert_eq!(config::load_key(A).as_deref(), Some("other-a"));
    assert_eq!(config::load_key(BRAVE), None);
    let shared: Vec<_> = names(&entries)
        .into_iter()
        .filter(|name| name.starts_with(ALL_KEYS))
        .collect();
    assert_eq!(shared.len(), 2, "{shared:?}");

    // A third home sees neither, and the same home written another way is the same home.
    use_home(Some(&third));
    assert_eq!(config::load_key(A), None);
    use_home(Some(&other.join("..").join("other")));
    assert_eq!(config::load_key(A).as_deref(), Some("other-a"));

    // Removing it there leaves `~/.medha`'s key, and `~/.medha` named outright is still itself.
    config::remove_key(A).unwrap();
    use_home(Some(&files.path().join(".medha")));
    assert_eq!(config::load_key(A).as_deref(), Some("key-a"));
    use_home(None);
    assert_eq!(config::load_key(A).as_deref(), Some("key-a"));
    assert!(
        names(&entries).contains(&BRAVE.to_owned()),
        "only `~/.medha` may claim it"
    );

    // Back to the file and into the keychain again, as one entry.
    config::remove_key(B).unwrap();
    config::move_keys(&cfg, false).unwrap();
    assert!(!names(&entries).contains(&ALL_KEYS.to_owned()));
    assert_eq!(config::load_key(SEARCH).as_deref(), Some("key-s"));
    config::move_keys(&cfg, true).unwrap();
    assert!(names(&entries).contains(&ALL_KEYS.to_owned()));
    for (id, key) in [(A, Some("key-a")), (SEARCH, Some("key-s")), (B, None)] {
        assert_eq!(config::load_key(id).as_deref(), key, "{id}");
    }
}
