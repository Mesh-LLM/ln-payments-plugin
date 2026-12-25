//! The host probes a configured command for its manifest before it accepts the
//! `[[plugin]]` settings.
use std::process::Command;

#[test]
fn both_manifest_flags_print_the_same_manifest() {
    for binary in [
        env!("CARGO_BIN_EXE_pay-lightning"),
        #[cfg(feature = "offline-mock")]
        env!("CARGO_BIN_EXE_pay-lightning-mock"),
    ] {
        let print = |flag: &str| {
            let output = Command::new(binary).arg(flag).output().unwrap();
            assert!(output.status.success(), "{binary} {flag}");
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
        };
        let manifest = print("--print-package-manifest");
        assert!(manifest.get("config_schema").is_some());
        assert_eq!(manifest, print("--manifest"));
    }
}
