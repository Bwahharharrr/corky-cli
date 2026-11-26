//! Resolve Cargo's actual executable and verify the staged bytes before publishing.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Deserialize)]
struct Message {
    reason: String,
    manifest_path: Option<PathBuf>,
    executable: Option<PathBuf>,
    target: Option<Target>,
}
#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

pub fn build(mut cargo: Command, package: &str, default_run: Option<&str>) -> io::Result<PathBuf> {
    let manifest = fs::canonicalize("Cargo.toml")?;
    let mut child = cargo
        .args([
            "build",
            "--release",
            "--bins",
            "--package",
            package,
            "--message-format=json-render-diagnostics",
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bins = Vec::new();
    let result = (|| -> io::Result<()> {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing Cargo output"))?;
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            let Ok(msg) = serde_json::from_str::<Message>(&line) else {
                continue;
            };
            if msg.reason != "compiler-artifact" || msg.manifest_path.as_ref() != Some(&manifest) {
                continue;
            }
            if let (Some(target), Some(path)) = (msg.target, msg.executable) {
                if target.kind.iter().any(|k| k == "bin") {
                    bins.push((target.name, path));
                }
            }
        }
        Ok(())
    })();
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err(io::Error::other(format!("Cargo build failed ({status})")));
    }
    let wanted = default_run.unwrap_or(package);
    if let Some(index) = bins.iter().position(|(name, _)| name == wanted) {
        return Ok(bins.swap_remove(index).1);
    }
    if default_run.is_none() && bins.len() == 1 {
        return Ok(bins.remove(0).1);
    }
    Err(io::Error::other(format!(
        "cannot select the executable for package {package}; check its binary targets and package.default-run"
    )))
}

fn regular_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "expected a regular file at {}",
            path.display()
        )));
    }
    Ok(file)
}

fn copy_digest(input: &mut File, output: &mut impl Write) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut chunk = [0_u8; 64 * 1024];
    loop {
        let n = input.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        output.write_all(&chunk[..n])?;
        hash.update(&chunk[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub fn digest_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn checksum(path: &Path) -> io::Result<String> {
    copy_digest(&mut regular_file(path)?, &mut io::sink())
}

pub fn install(source: &Path, dest: &Path, expected: &str, managed: bool) -> io::Result<()> {
    crate::files::replace(dest, |staged| {
        let mut temp = OpenOptions::new().write(true).open(staged)?;
        let actual = copy_digest(&mut regular_file(source)?, &mut temp)?;
        if actual != expected {
            return Err(io::Error::other(
                "release checksum changed after build; rebuild and retry",
            ));
        }
        match fs::symlink_metadata(dest) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(io::Error::other(format!(
                    "expected a regular file at {}",
                    dest.display()
                )));
            }
            Ok(_) if !managed && checksum(dest)? != actual => {
                return Err(io::Error::other(format!(
                    "{} already contains a different binary without a matching Corky service configuration",
                    dest.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        temp.set_permissions(fs::Permissions::from_mode(0o755))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checksum_is_checked_before_replacing_the_existing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("built");
        let dest = dir.path().join("installed");
        fs::write(&src, b"candidate").unwrap();
        fs::write(&dest, b"original").unwrap();
        let digest = checksum(&src).unwrap();
        fs::write(&src, b"changed build").unwrap();
        assert!(install(&src, &dest, &digest, true).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"original");
        fs::write(&src, b"candidate").unwrap();
        assert!(install(&src, &dest, &digest, false).is_err());
        install(&src, &dest, &digest, true).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"candidate");
    }
}
