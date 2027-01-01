//! Secret files and the environment override of the backup key; the system store is not touched.

#![allow(clippy::unwrap_used, clippy::panic)]
#![cfg(unix)]

use hub_store::Secret;
use hub_store::vault::Vault;
use std::os::unix::fs::PermissionsExt;

#[test]
fn private_files() {
    let directory = std::env::temp_dir().join(format!("hub-store-{}", uuid::Uuid::new_v4()));
    let vault = Vault::new(&directory);
    assert!(vault.read("google").unwrap().is_none());
    let value = hub_js::parse(r#"{"b":1,"a":"ñ"}"#).unwrap();
    vault.save("google", &Secret::new(value.clone())).unwrap();
    let file = directory.join("secrets/google.json");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        r#"{"b":1,"a":"ñ"}"#
    );
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(vault.read("google").unwrap().unwrap().expose(), &value);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(vault.read("google").is_err());
    vault.delete("google").unwrap();
    vault.delete("google").unwrap();
    for key in ["../x", "", "a.b"] {
        assert_eq!(vault.has(key).unwrap_err().status(), 400);
    }
    let first = vault.mcp_credential().unwrap();
    let again = vault.mcp_credential().unwrap();
    assert!(first.token.expose().starts_with("Bearer ") && first.token.expose().len() == 50);
    assert!(first.token.expose() == again.token.expose());
    assert!(first.reference.starts_with("file:///") && first.reference.ends_with("/memory-mcp"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn a_damaged_token_of_the_memory_is_made_again() {
    let directory = std::env::temp_dir().join(format!("hub-store-{}", uuid::Uuid::new_v4()));
    let vault = Vault::new(&directory);
    let file = directory.join("secrets").join("memory-mcp");
    let mode = |mode| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode));
    vault.mcp_credential().unwrap();
    for content in [&b""[..], b"Bearer 0123", &[0xFF; 64]] {
        std::fs::write(&file, content).unwrap();
        let made = vault.mcp_credential().unwrap();
        assert_eq!(made.token.expose().len(), 50);
        assert_eq!(
            &std::fs::read_to_string(&file).unwrap(),
            made.token.expose()
        );
    }
    let kept = std::fs::read_to_string(&file).unwrap();
    for closed in [0o200, 0o644] {
        mode(closed).unwrap();
        assert!(vault.mcp_credential().unwrap().token.expose() == &kept);
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    std::fs::write(file.join("kept"), "x").unwrap();
    vault.mcp_credential().unwrap();
    assert!(file.join("kept").exists());
    std::fs::remove_dir_all(directory).unwrap();
}
