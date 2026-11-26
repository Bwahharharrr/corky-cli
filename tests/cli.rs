use std::{fs, process::Command};

#[test]
fn ordinary_cargo_project_cannot_be_uninstalled_as_a_corky_service() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname='example'\nversion='0.1.0'\n",
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_corky"))
        .args(["uninstall", "--dry-run"])
        .env("CORKY_INIT_BACKEND", "systemd")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("is_corky_package"));
}

#[test]
fn list_distinguishes_an_unreachable_manager_from_an_empty_list() {
    let dir = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_corky"))
        .arg("list")
        .env("CORKY_INIT_BACKEND", "systemd")
        .env("PATH", dir.path())
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Discovering Corky services"));
}
