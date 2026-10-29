#![cfg(feature = "protocol-openai")]
//! Exercise the real CLI with both default and explicitly enabled tokenizer builds.
use std::{path::Path, process::Command};

#[test]
fn local_tokenizer_configuration_requires_the_explicit_feature() {
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/count-tokens.toml");
    let output = Command::new(env!("CARGO_BIN_EXE_restai"))
        .arg("--config")
        .arg(config)
        .arg("--check")
        .output()
        .expect("run CLI configuration check");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if cfg!(feature = "local-tokenizers") {
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("configuration is valid"), "{stdout}");
    } else {
        assert!(!output.status.success(), "{stdout}\n{stderr}");
        assert!(
            stderr.contains("local tokenizers require the local-tokenizers feature"),
            "{stderr}"
        );
    }
}
