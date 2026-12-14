//! Secrets in the OS keyring: the Secret Service (GNOME keyring) on Linux, the
//! login Keychain on macOS. Where there is no keyring (a system service), in a folder
//! instead, one file per key, named after the key: set `MCP_HUB_SECRETS_DIR`. An in-memory
//! variant serves tests.
//!
//! Keys used: `hub:inbound-token`, `<server>:oauth` (OAuth credentials),
//! `<server>:bearer` (static tokens) and `<server>:env:<VAR>` (`secretEnv` values).
//!
//! On Linux each key is an item of its own. On macOS all of them are in one Keychain item
//! (see [`vault`]): macOS asks whether a program may read an item once per item, and asks
//! again for every new binary, which each update is.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use serde::{Serialize, de::DeserializeOwned};

pub use files::read as read_secret_file;

/// Names the folder of a file store, which then takes the keyring's place.
pub const SECRETS_DIR_ENV: &str = "MCP_HUB_SECRETS_DIR";

#[derive(Clone)]
pub enum SecretStore {
    Os,
    /// One file per key in this folder.
    Files(PathBuf),
    Memory(Arc<Mutex<HashMap<String, String>>>),
}

/// In a memory store: writes fail while it is there. Not a key [`check_key`] lets through.
const FAIL_WRITES: &str = "!fail-writes";

fn check_key(key: &str) -> Result<()> {
    let ok = (1..=128).contains(&key.len())
        && key.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || (i > 0 && matches!(b, b':' | b'.' | b'_' | b'-'))
        });
    if !ok {
        bail!("invalid secret key \"{key}\"");
    }
    Ok(())
}

impl SecretStore {
    pub fn os() -> Self {
        SecretStore::Os
    }

    /// The file store `MCP_HUB_SECRETS_DIR` names, or else the keyring.
    pub fn from_env() -> Result<Self> {
        match std::env::var_os(SECRETS_DIR_ENV) {
            Some(dir) if !dir.is_empty() => Self::files(PathBuf::from(dir)),
            _ => Ok(Self::os()),
        }
    }

    pub fn files(dir: PathBuf) -> Result<Self> {
        if !dir.is_absolute() {
            bail!("{SECRETS_DIR_ENV}: expected an absolute path");
        }
        Ok(SecretStore::Files(dir))
    }

    /// For a file store: that its folder and files can be trusted (see [`files::check_all`]).
    pub fn check(&self) -> Result<()> {
        match self {
            SecretStore::Files(dir) => files::check_all(dir),
            _ => Ok(()),
        }
    }

    /// Where the secrets are, to tell the user.
    pub fn describe(&self) -> String {
        match self {
            SecretStore::Os if cfg!(target_os = "macos") => "the login Keychain".into(),
            SecretStore::Os => "the keyring".into(),
            SecretStore::Files(dir) => format!("{}", dir.display()),
            SecretStore::Memory(_) => "memory".into(),
        }
    }

    pub fn memory() -> Self {
        SecretStore::Memory(Arc::default())
    }

    /// For tests: a memory store whose writes fail (with `on`) as a locked keyring's would.
    pub fn fail_writes(&self, on: bool) {
        if let SecretStore::Memory(m) = self {
            let mut m = m.lock().unwrap();
            match on {
                true => m.insert(FAIL_WRITES.into(), String::new()),
                false => m.remove(FAIL_WRITES),
            };
        }
    }

    pub async fn get(&self, key: &str) -> Result<Option<String>> {
        check_key(key)?;
        match self {
            SecretStore::Os => os::get(key).await,
            SecretStore::Files(dir) => files::get(dir, key),
            SecretStore::Memory(m) => Ok(m.lock().unwrap().get(key).cloned()),
        }
    }

    pub async fn set(&self, key: &str, value: &str) -> Result<()> {
        check_key(key)?;
        match self {
            SecretStore::Os => os::set(key, value).await,
            SecretStore::Files(dir) => files::set(dir, key, value),
            SecretStore::Memory(m) => {
                let mut m = m.lock().unwrap();
                if m.contains_key(FAIL_WRITES) {
                    bail!("the store is locked");
                }
                m.insert(key.to_owned(), value.to_owned());
                Ok(())
            }
        }
    }

    /// No error if the key does not exist.
    pub async fn delete(&self, key: &str) -> Result<()> {
        check_key(key)?;
        match self {
            SecretStore::Os => os::delete(key).await,
            SecretStore::Files(dir) => files::delete(dir, key),
            SecretStore::Memory(m) => {
                m.lock().unwrap().remove(key);
                Ok(())
            }
        }
    }

    pub async fn get_json<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        match self.get(key).await? {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub async fn set_json<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.set(key, &serde_json::to_string(value)?).await
    }
}

/// One file per key, named after the key (keys have no "/"). A file may hold a trailing
/// newline, which is not part of the secret.
///
/// Files and their folder are checked on every read: a file that others may write to, or a
/// folder anyone may write to, is refused; a file anyone may read gets a warning. Writes go
/// to a new file renamed over the old one, so a reader never sees half a token; the file
/// keeps its group and its mode (at most 0640), and a new file is 0600.
mod files {
    use std::collections::HashSet;
    use std::fs::{self, File, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use anyhow::{Context, Result, bail};

    fn check_dir(dir: &Path) -> Result<()> {
        let meta =
            fs::metadata(dir).with_context(|| format!("secrets folder {}", dir.display()))?;
        if !meta.is_dir() {
            bail!("secrets folder {} is not a folder", dir.display());
        }
        if meta.mode() & 0o002 != 0 {
            bail!(
                "secrets folder {} is writable by anyone; make it 0700 or 0750",
                dir.display()
            );
        }
        Ok(())
    }

    /// Refuses a file that others than its owner may change; warns, once per file, about
    /// one anyone may read.
    fn check_file(path: &Path, meta: &fs::Metadata) -> Result<()> {
        if !meta.is_file() {
            bail!("{} is not a file", path.display());
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o022 != 0 {
            bail!(
                "{} is writable by others than its owner (mode {mode:04o}); make it 0600 or 0640",
                path.display()
            );
        }
        if mode & 0o004 != 0 {
            static WARNED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
            let mut warned = WARNED.lock().unwrap();
            if warned.get_or_insert_default().insert(path.to_owned()) {
                tracing::warn!(
                    "{} can be read by anyone (mode {mode:04o}); make it 0600 or 0640",
                    path.display()
                );
            }
        }
        Ok(())
    }

    fn content(path: &Path, bytes: Vec<u8>) -> Result<String> {
        let text =
            String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", path.display()))?;
        Ok(text.trim_end_matches(['\n', '\r']).to_owned())
    }

    /// A secret kept in a file of its own (`bearerFile`, `envFiles`), checked like the
    /// store's files. Read fresh every time, so a new token is taken without a restart.
    pub fn read(path: &Path) -> Result<String> {
        let mut file =
            File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
        check_file(path, &file.metadata()?)?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let secret = content(path, bytes)?;
        if secret.is_empty() {
            bail!("{} is empty", path.display());
        }
        Ok(secret)
    }

    /// The folder and every file in it, for startup, so a mistake shows before a secret is
    /// needed. Files whose names are not keys (a `README`, an editor's leftovers) are let be.
    pub fn check_all(dir: &Path) -> Result<()> {
        check_dir(dir)?;
        for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(key) = name.to_str() else { continue };
            if super::check_key(key).is_err() {
                continue;
            }
            check_file(&entry.path(), &fs::metadata(entry.path())?)?;
        }
        Ok(())
    }

    pub fn get(dir: &Path, key: &str) -> Result<Option<String>> {
        check_dir(dir)?;
        let path = dir.join(key);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        check_file(&path, &file.metadata()?)?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let secret = content(&path, bytes)?;
        Ok((!secret.is_empty()).then_some(secret))
    }

    pub fn set(dir: &Path, key: &str, value: &str) -> Result<()> {
        check_dir(dir)?;
        let path = dir.join(key);
        let old = fs::metadata(&path).ok();
        let mode = old.as_ref().map_or(0o600, |m| m.mode() & 0o640);
        static WRITES: AtomicU64 = AtomicU64::new(0);
        let n = WRITES.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{key}.{}-{n}.tmp", std::process::id()));
        let write = || -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            if let Some(old) = &old {
                // Only works if this user is in the group; else the file stays in its own.
                let _ = std::os::unix::fs::fchown(&file, None, Some(old.gid()));
            }
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.write_all(value.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&tmp, &path)?;
            // So the rename itself survives a crash.
            File::open(dir)?.sync_all()?;
            Ok(())
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.context(format!("cannot write {}", path.display()))
        })
    }

    pub fn delete(dir: &Path, key: &str) -> Result<()> {
        let path = dir.join(key);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).with_context(|| format!("cannot delete {}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    //! Items carry the same attributes as libsecret's `secret_password_store`
    //! with schema `dev.mcp-hub.Secret`, so `secret-tool lookup key <key>` finds them.
    use std::collections::HashMap;

    use anyhow::{Context, Result};
    use secret_service::{EncryptionType, SecretService};

    const SCHEMA: &str = "dev.mcp-hub.Secret";

    fn attrs(key: &str) -> HashMap<&str, &str> {
        HashMap::from([("xdg:schema", SCHEMA), ("key", key)])
    }

    async fn connect() -> Result<SecretService<'static>> {
        SecretService::connect(EncryptionType::Dh)
            .await
            .context("cannot reach the Secret Service (GNOME keyring) on the session D-Bus")
    }

    pub async fn get(key: &str) -> Result<Option<String>> {
        let ss = connect().await?;
        let found = ss.search_items(attrs(key)).await?;
        let item = if let Some(item) = found.unlocked.into_iter().next() {
            item
        } else if let Some(item) = found.locked.into_iter().next() {
            // Shows the keyring's unlock prompt.
            item.unlock().await.context("keyring is locked")?;
            item
        } else {
            return Ok(None);
        };
        let secret = item.get_secret().await?;
        Ok(Some(
            String::from_utf8(secret).context("secret is not UTF-8")?,
        ))
    }

    pub async fn set(key: &str, value: &str) -> Result<()> {
        let ss = connect().await?;
        let collection = ss.get_default_collection().await?;
        if collection.is_locked().await? {
            collection.unlock().await.context("keyring is locked")?;
        }
        collection
            .create_item(
                &format!("mcp-hub: {key}"),
                attrs(key),
                value.as_bytes(),
                true,
                "text/plain",
            )
            .await?;
        Ok(())
    }

    pub async fn delete(key: &str) -> Result<()> {
        let ss = connect().await?;
        let found = ss.search_items(attrs(key)).await?;
        for item in found.unlocked {
            item.delete().await?;
        }
        for item in found.locked {
            item.unlock().await.context("keyring is locked")?;
            item.delete().await?;
        }
        Ok(())
    }
}

/// All the secrets in one item of a store that keeps items by name (the macOS Keychain),
/// as a JSON object from key to value.
///
/// Up to 0.4 each key was an item of its own, named after the key. Such an item is moved
/// into the vault the first time its key is read, and deleted.
#[cfg(any(test, target_os = "macos"))]
mod vault {
    use std::collections::BTreeMap;

    use anyhow::{Context, Result};

    /// The vault's own item. Not a possible key: keys have no "/".
    pub const ITEM: &str = "mcp-hub/vault";

    /// The store the vault is kept in.
    pub trait Items {
        fn get(&self, item: &str) -> Result<Option<Vec<u8>>>;
        fn set(&self, item: &str, value: &[u8]) -> Result<()>;
        /// No error if there is no such item.
        fn delete(&self, item: &str) -> Result<()>;
        /// Run `change` while no other process or thread changes the vault.
        fn exclusively<T>(&self, change: impl FnOnce() -> Result<T>) -> Result<T>;
    }

    fn load(items: &impl Items) -> Result<BTreeMap<String, String>> {
        match items.get(ITEM)? {
            Some(bytes) => serde_json::from_slice(&bytes).context("the vault is not readable"),
            None => Ok(BTreeMap::new()),
        }
    }

    /// Read the vault, `change` it and write it back if it did change.
    fn update(
        items: &impl Items,
        change: impl FnOnce(&mut BTreeMap<String, String>),
    ) -> Result<()> {
        items.exclusively(|| {
            let mut secrets = load(items)?;
            let before = secrets.clone();
            change(&mut secrets);
            if secrets != before {
                items.set(ITEM, &serde_json::to_vec(&secrets)?)?;
            }
            Ok(())
        })
    }

    pub fn get(items: &impl Items, key: &str) -> Result<Option<String>> {
        if let Some(value) = load(items)?.remove(key) {
            return Ok(Some(value));
        }
        // Kept by an earlier version: move it in.
        let Some(old) = items.get(key)? else {
            return Ok(None);
        };
        let old = String::from_utf8(old).context("secret is not UTF-8")?;
        let mut value = old.clone();
        update(items, |secrets| {
            // Unless another process just stored a newer one.
            value = secrets.entry(key.to_owned()).or_insert(old).clone();
        })?;
        if let Err(e) = items.delete(key) {
            tracing::warn!("cannot delete the old keychain item {key}: {e:#}");
        }
        Ok(Some(value))
    }

    pub fn set(items: &impl Items, key: &str, value: &str) -> Result<()> {
        update(items, |secrets| {
            secrets.insert(key.to_owned(), value.to_owned());
        })
    }

    pub fn delete(items: &impl Items, key: &str) -> Result<()> {
        update(items, |secrets| {
            secrets.remove(key);
        })?;
        // Else it would be moved back in on the next read.
        items.delete(key)
    }

    /// Hold an exclusive lock on the file at `path` until the file returned is dropped.
    #[cfg(unix)]
    pub fn lock(path: &std::path::Path) -> Result<std::fs::File> {
        use std::os::fd::AsRawFd;
        if let Some(dir) = path.parent() {
            crate::stats::private_dir(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        // SAFETY: flock on a descriptor this function owns; it is released when it closes.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("cannot lock {}", path.display()));
        }
        Ok(file)
    }
}

#[cfg(target_os = "macos")]
mod os {
    //! One generic password in the login Keychain, service "mcp-hub", account
    //! [`super::vault::ITEM`], holds every secret.
    use anyhow::{Result, anyhow};
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };

    use super::vault;

    const SERVICE: &str = "mcp-hub";
    const NOT_FOUND: i32 = -25300; // errSecItemNotFound

    struct Keychain;

    impl vault::Items for Keychain {
        fn get(&self, item: &str) -> Result<Option<Vec<u8>>> {
            match get_generic_password(SERVICE, item) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.code() == NOT_FOUND => Ok(None),
                Err(e) => Err(anyhow!("keychain get {item} failed: {e}")),
            }
        }

        fn set(&self, item: &str, value: &[u8]) -> Result<()> {
            set_generic_password(SERVICE, item, value)
                .map_err(|e| anyhow!("keychain set {item} failed: {e}"))
        }

        fn delete(&self, item: &str) -> Result<()> {
            match delete_generic_password(SERVICE, item) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == NOT_FOUND => Ok(()),
                Err(e) => Err(anyhow!("keychain delete {item} failed: {e}")),
            }
        }

        fn exclusively<T>(&self, change: impl FnOnce() -> Result<T>) -> Result<T> {
            // Released when it goes out of scope, after `change`.
            let _lock = vault::lock(&crate::stats::state_dir().join("keychain.lock"))?;
            change()
        }
    }

    async fn blocking<T: Send + 'static>(
        f: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        tokio::task::spawn_blocking(f).await?
    }

    pub async fn get(key: &str) -> Result<Option<String>> {
        let key = key.to_owned();
        blocking(move || vault::get(&Keychain, &key)).await
    }

    pub async fn set(key: &str, value: &str) -> Result<()> {
        let (key, value) = (key.to_owned(), value.to_owned());
        blocking(move || vault::set(&Keychain, &key, &value)).await
    }

    pub async fn delete(key: &str) -> Result<()> {
        let key = key.to_owned();
        blocking(move || vault::delete(&Keychain, &key)).await
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod os {
    use anyhow::{Result, bail};

    pub async fn get(_: &str) -> Result<Option<String>> {
        bail!("no OS keyring support on this platform")
    }
    pub async fn set(_: &str, _: &str) -> Result<()> {
        bail!("no OS keyring support on this platform")
    }
    pub async fn delete(_: &str) -> Result<()> {
        bail!("no OS keyring support on this platform")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Items in memory, locked with a file as on macOS.
    struct Items {
        items: Mutex<HashMap<String, Vec<u8>>>,
        lock: std::path::PathBuf,
    }

    impl vault::Items for Items {
        fn get(&self, item: &str) -> Result<Option<Vec<u8>>> {
            Ok(self.items.lock().unwrap().get(item).cloned())
        }
        fn set(&self, item: &str, value: &[u8]) -> Result<()> {
            // Slow, so that writes that are not exclusive would lose each other's change.
            let mut items = self.items.lock().unwrap().clone();
            std::thread::sleep(std::time::Duration::from_millis(1));
            items.insert(item.to_owned(), value.to_vec());
            *self.items.lock().unwrap() = items;
            Ok(())
        }
        fn delete(&self, item: &str) -> Result<()> {
            self.items.lock().unwrap().remove(item);
            Ok(())
        }
        fn exclusively<T>(&self, change: impl FnOnce() -> Result<T>) -> Result<T> {
            let _lock = vault::lock(&self.lock)?;
            change()
        }
    }

    #[test]
    fn vault() {
        let dir = std::env::temp_dir().join(format!("mcp-hub-vault-{}", std::process::id()));
        let items = Arc::new(Items {
            items: Mutex::default(),
            lock: dir.join("keychain.lock"),
        });
        let names = |items: &Items| {
            let mut names: Vec<_> = items.items.lock().unwrap().keys().cloned().collect();
            names.sort();
            names
        };
        // As 0.4 left them: one item per key.
        for (key, value) in [("hub:inbound-token", "t"), ("sentry:oauth", "{}")] {
            vault::Items::set(&*items, key, value.as_bytes()).unwrap();
        }

        assert_eq!(vault::get(&*items, "nothing").unwrap(), None);
        assert_eq!(names(&items), ["hub:inbound-token", "sentry:oauth"]);
        // Moved in when read.
        let token = vault::get(&*items, "hub:inbound-token").unwrap();
        assert_eq!(token.as_deref(), Some("t"));
        assert_eq!(names(&items), [vault::ITEM, "sentry:oauth"]);
        assert_eq!(
            vault::get(&*items, "hub:inbound-token").unwrap().unwrap(),
            "t"
        );

        vault::set(&*items, "a:bearer", "b").unwrap();
        vault::set(&*items, "hub:inbound-token", "t2").unwrap();
        assert_eq!(
            vault::get(&*items, "hub:inbound-token").unwrap().unwrap(),
            "t2"
        );
        // Deleted also where it was before, so that it does not come back.
        vault::delete(&*items, "sentry:oauth").unwrap();
        assert_eq!(vault::get(&*items, "sentry:oauth").unwrap(), None);
        assert_eq!(names(&items), [vault::ITEM]);

        // Writers at the same time lose nothing.
        let writers: Vec<_> = (0..8)
            .map(|n| {
                let items = items.clone();
                std::thread::spawn(move || {
                    for m in 0..5 {
                        vault::set(&*items, &format!("s{n}:env:V{m}"), "x").unwrap();
                    }
                })
            })
            .collect();
        writers.into_iter().for_each(|w| w.join().unwrap());
        for n in 0..8 {
            for m in 0..5 {
                let value = vault::get(&*items, &format!("s{n}:env:V{m}")).unwrap();
                assert_eq!(value.as_deref(), Some("x"));
            }
        }
        assert_eq!(vault::get(&*items, "a:bearer").unwrap().unwrap(), "b");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keys() {
        for ok in [
            "hub:inbound-token",
            "sentry:oauth",
            "a",
            "my-server.v2:bearer",
        ] {
            assert!(check_key(ok).is_ok(), "{ok}");
        }
        for bad in ["", ":x", "A", "a b", "a/b", &"a".repeat(129)] {
            assert!(check_key(bad).is_err(), "{bad}");
        }
    }
}
