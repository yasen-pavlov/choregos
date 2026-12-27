#[cfg(unix)]
#[test]
fn a_non_utf8_machine_token_fails_startup_instead_of_disabling_the_api() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::Path, process::Command};

    let mut invalid = vec![b'X'; 31];
    invalid.push(0xff);
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("choregos.example.toml");
    let output = Command::new(env!("CARGO_BIN_EXE_choregos"))
        .args(["check-config", "--config"])
        .arg(config)
        .env_clear()
        .envs([
            ("CHOREGOS_MQTT_PASSWORD", "fixture"),
            ("CHOREGOS_HA_TOKEN", "fixture"),
            (
                "CHOREGOS_SESSION_SECRET",
                "00000000000000000000000000000000",
            ),
            ("CHOREGOS_OIDC_CLIENT_SECRET", "fixture"),
            ("CHOREGOS_LOCAL_PASSWORD", "fixture"),
            ("CHOREGOS_TV_KEY", "fixture"),
        ])
        .env("CHOREGOS_API_TOKEN", OsString::from_vec(invalid))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("CHOREGOS_API_TOKEN must contain at least 32 visible ASCII bytes"));
    assert!(!error.contains("XXXXX"));
}
