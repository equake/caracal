use nvr_core::Secrets;
use nvr_secrets::Keychain;

/// Touches the real vault of whoever runs it, so it only runs when asked to.
#[test]
#[ignore = "writes a test entry to the system vault"]
fn round_trip() {
    let vault = Keychain::new("caracal-test");
    vault.delete("a").unwrap();
    assert_eq!(vault.get("a").unwrap(), None);
    vault.set("a", "pässword 1").unwrap();
    vault.set("a", "pässword 2").unwrap();
    assert_eq!(vault.get("a").unwrap().as_deref(), Some("pässword 2"));
    vault.set("a", "").unwrap();
    assert_eq!(vault.get("a").unwrap().as_deref(), Some(""));
    vault.delete("a").unwrap();
    vault.delete("a").unwrap();
    assert_eq!(vault.get("a").unwrap(), None);
}
