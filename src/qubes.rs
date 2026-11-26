use crate::files::{current_file, install_file, remove_file, replace};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT_DIR: &str = "/usr/local/lib/systemd/system";
const BOOT_DIR: &str = "/rw/config/rc.local.d";
const RC_LOCAL: &str = "/rw/config/rc.local";
const SIGNATURE: &str = "# Managed by corky install";

pub fn persistent_appvm() -> io::Result<bool> {
    let read = |key| Command::new("/usr/bin/qubesdb-read").arg(key).output();
    match read("/qubes-vm-type") {
        Ok(vm) if vm.status.success() && vm.stdout.trim_ascii() == b"AppVM" => {}
        Ok(vm) if !vm.status.success() && Path::new("/run/qubes/qubesdb.sock").exists() => {
            return Err(io::Error::other("QubesDB could not read /qubes-vm-type"));
        }
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    let persistence = read("/qubes-vm-persistence")?;
    if !persistence.status.success() {
        return Err(io::Error::other(
            "QubesDB could not read /qubes-vm-persistence",
        ));
    }
    Ok(persistence.stdout.trim_ascii() == b"rw-only")
}

fn hook_path(name: &str) -> PathBuf {
    Path::new(BOOT_DIR).join(format!("{name}.rc"))
}

pub fn has_hook(name: &str) -> bool {
    let path = hook_path(name);
    path.symlink_metadata().is_ok_and(|m| m.is_file())
        && fs::read_to_string(path).is_ok_and(|s| s.lines().nth(1) == Some(SIGNATURE))
}

fn legacy_contents(name: &str, binary: &Path) -> String {
    format!(
        "# Start {name} after Qubes mounts the AppVM's private volume.\n\
             if [ -x {} ]; then\n    systemctl --no-block enable --now {name}.service\nfi\n",
        binary.display()
    )
}

// Migrate only the exact inline hook used before Corky owned the installation.
fn without_legacy(contents: &str, stanza: &str) -> io::Result<String> {
    let marker = stanza.lines().next();
    let mut rest = contents;
    let mut cleaned = String::with_capacity(contents.len());
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(stanza) {
            rest = after;
            continue;
        }
        let end = rest.find('\n').map_or(rest.len(), |n| n + 1);
        let (line, after) = rest.split_at(end);
        if Some(line.trim_end_matches('\n')) == marker {
            return Err(io::Error::other(format!(
                "modified Corky boot stanza in {RC_LOCAL}"
            )));
        }
        cleaned.push_str(line);
        rest = after;
    }
    Ok(cleaned)
}

pub fn affected_paths(name: &str, binary: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = vec![hook_path(name)];
    let rc = Path::new(RC_LOCAL);
    match fs::read_to_string(rc) {
        Ok(text) if without_legacy(&text, &legacy_contents(name, binary))? != text => {
            paths.push(rc.to_owned())
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(paths)
}

pub fn configure_hook(
    name: &str,
    binary: &Path,
    install: bool,
    skip_init: bool,
    dry_run: bool,
) -> io::Result<()> {
    let path = hook_path(name);
    let rc = Path::new(RC_LOCAL);
    let existing = match fs::read_to_string(rc) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let cleaned = without_legacy(&existing, &legacy_contents(name, binary))?;
    let migrate = cleaned != existing;
    if install {
        let enabled = !skip_init
            || (migrate && rc.metadata()?.mode() & 0o111 != 0)
            || path.metadata().is_ok_and(|m| m.mode() & 0o111 != 0);
        let mode = if enabled { 0o755 } else { 0o644 };
        let script = format!(
            "#!/bin/sh\n{SIGNATURE}\n[ -x {} ] || exit 0\nexec systemctl --no-block enable --now {name}.service\n",
            binary.display()
        );
        let current = current_file(&path, script.as_bytes(), mode)?;
        if current {
            println!("[Qubes] Boot hook verified at {}", path.display());
        } else {
            println!(
                "[Qubes] {} boot hook {}",
                if dry_run {
                    "Would install or repair"
                } else {
                    "Installing or repairing"
                },
                path.display()
            );
        }
        if dry_run {
            return Ok(());
        }
        if !current {
            install_file(&path, script.as_bytes(), mode)?;
        }
        if Path::new("/sys/fs/selinux/enforce").exists() {
            let status = Command::new("chcon")
                .arg("--reference=/usr/lib/qubes/init/misc-post.sh")
                .arg(&path)
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!("cannot label {}", path.display())));
            }
        }
    } else {
        println!(
            "[Qubes] {} boot hook {}",
            if dry_run { "Would remove" } else { "Removing" },
            path.display()
        );
        if path.try_exists()? && !has_hook(name) {
            return Err(io::Error::other(format!(
                "{} is not a Corky-managed hook",
                path.display()
            )));
        }
        if dry_run {
            return Ok(());
        }
        remove_file(&path)?;
    }
    if migrate {
        replace(rc, |temp| {
            if !Command::new("cp")
                .arg("--preserve=all")
                .arg(rc)
                .arg(temp)
                .status()?
                .success()
            {
                return Err(io::Error::other(format!(
                    "cannot preserve metadata for {RC_LOCAL}"
                )));
            }
            if fs::read_to_string(rc)? != existing {
                return Err(io::Error::other(format!(
                    "{RC_LOCAL} changed during migration"
                )));
            }
            fs::write(temp, &cleaned)
        })?;
    }
    Ok(())
}

pub fn set_enabled(name: &str, enabled: bool) -> io::Result<()> {
    if has_hook(name) && persistent_appvm()? {
        use std::os::unix::fs::OpenOptionsExt;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(hook_path(name))?;
        file.set_permissions(fs::Permissions::from_mode(if enabled {
            0o755
        } else {
            0o644
        }))?;
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_preserves_other_boot_commands_and_is_repeatable() {
        let legacy = legacy_contents("corky-telegram", Path::new("/usr/local/bin/corky-telegram"));
        let rc = format!("#!/bin/sh\necho before\n{legacy}{legacy}echo after\n");
        let cleaned = without_legacy(&rc, &legacy).unwrap();
        assert_eq!(cleaned, "#!/bin/sh\necho before\necho after\n");
        assert_eq!(without_legacy(&cleaned, &legacy).unwrap(), cleaned);
        assert!(without_legacy(&rc.replace("--no-block", "--quiet"), &legacy).is_err());
    }
}
