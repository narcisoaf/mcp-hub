//! The file secret store (`MCP_HUB_SECRETS_DIR`) and secrets read from files of their own.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use mcp_hub::secrets::{SecretStore, read_secret_file};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mcp-hub-secrets-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().mode() & 0o777
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[tokio::test]
async fn keeps_each_key_in_a_file_of_its_own() {
    let dir = temp_dir("store");
    let store = SecretStore::files(dir.clone()).unwrap();
    store.check().unwrap();
    assert_eq!(store.get("github:bearer").await.unwrap(), None);

    store.set("github:bearer", "abc").await.unwrap();
    store.set("hub:inbound-token", "tok").await.unwrap();
    let file = dir.join("github:bearer");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "abc\n");
    assert_eq!(mode(&file), 0o600);
    assert_eq!(
        store.get("github:bearer").await.unwrap().as_deref(),
        Some("abc")
    );

    // A file written by hand, with its trailing newline, and the group may read it: a
    // rewrite (an OAuth refresh) keeps that, and leaves no temporary file behind.
    std::fs::write(dir.join("x:oauth"), "{\"a\":1}\r\n").unwrap();
    chmod(&dir.join("x:oauth"), 0o640);
    assert_eq!(
        store.get("x:oauth").await.unwrap().as_deref(),
        Some("{\"a\":1}")
    );
    store.set("x:oauth", "{\"a\":2}").await.unwrap();
    assert_eq!(mode(&dir.join("x:oauth")), 0o640);
    assert_eq!(
        store.get("x:oauth").await.unwrap().as_deref(),
        Some("{\"a\":2}")
    );
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["github:bearer", "hub:inbound-token", "x:oauth"]);

    // An empty file holds no secret.
    std::fs::write(dir.join("y:bearer"), "\n").unwrap();
    chmod(&dir.join("y:bearer"), 0o600);
    assert_eq!(store.get("y:bearer").await.unwrap(), None);

    store.delete("github:bearer").await.unwrap();
    store.delete("github:bearer").await.unwrap();
    assert_eq!(store.get("github:bearer").await.unwrap(), None);
    assert!(store.get("../escape").await.is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn refuses_files_others_may_change() {
    let dir = temp_dir("modes");
    let store = SecretStore::files(dir.clone()).unwrap();
    store.set("a:bearer", "abc").await.unwrap();

    // Readable by anyone: only a warning.
    chmod(&dir.join("a:bearer"), 0o644);
    assert_eq!(store.get("a:bearer").await.unwrap().as_deref(), Some("abc"));
    store.check().unwrap();

    for bad in [0o660, 0o602, 0o666] {
        chmod(&dir.join("a:bearer"), bad);
        let error = format!("{:#}", store.get("a:bearer").await.unwrap_err());
        assert!(error.contains("writable by others"), "{bad:o}: {error}");
        assert!(store.check().is_err());
    }
    chmod(&dir.join("a:bearer"), 0o600);
    // Files that are not keys are let be.
    std::fs::write(dir.join("README"), "notes").unwrap();
    chmod(&dir.join("README"), 0o666);
    store.check().unwrap();

    chmod(&dir, 0o777);
    assert!(store.get("a:bearer").await.is_err());
    assert!(store.set("a:bearer", "new").await.is_err());
    assert!(store.check().is_err());
    chmod(&dir, 0o700);

    let missing = SecretStore::files(dir.join("nowhere")).unwrap();
    assert!(missing.check().is_err());
    assert!(SecretStore::files("relative".into()).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn reads_a_secret_from_a_file_of_its_own() {
    let dir = temp_dir("file");
    let path = dir.join("public-token");
    std::fs::write(&path, "ghp_example\n").unwrap();
    chmod(&path, 0o640);
    assert_eq!(read_secret_file(&path).unwrap(), "ghp_example");

    chmod(&path, 0o664);
    assert!(read_secret_file(&path).is_err());
    std::fs::write(&path, "\n").unwrap();
    chmod(&path, 0o600);
    assert!(format!("{:#}", read_secret_file(&path).unwrap_err()).contains("empty"));
    assert!(read_secret_file(&dir.join("missing")).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}
