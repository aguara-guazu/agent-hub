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
