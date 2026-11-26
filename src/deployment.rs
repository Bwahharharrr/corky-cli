//! Install and remove a single service. The caller holds the installation lock.
use super::{InitBackend, UNIT_DIR_SYSTEM, supervisor_conf_path};
use crate::{artifact, files, qubes};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

pub(super) fn manager(program: &str) -> Command {
    let mut cmd = Command::new(program);
    // supervisorctl searches the working directory for configuration.
    if program == "supervisorctl" {
        cmd.current_dir("/");
    }
    cmd
}

fn failure(program: &str, output: &Output) -> io::Error {
    io::Error::other(format!(
        "{program} returned {}: {} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim(),
        String::from_utf8_lossy(&output.stdout).trim()
    ))
}

pub(super) fn checked(program: &str, args: &[&str]) -> io::Result<()> {
    let output = manager(program).args(args).output()?;
    if !output.status.success() {
        return Err(failure(program, &output));
    }
    Ok(())
}

pub(super) fn restore_enablement(unit: &str, state: &str) -> io::Result<()> {
    match state {
        "enabled-runtime" => {
            checked("systemctl", &["disable", unit])?;
            checked("systemctl", &["enable", "--runtime", unit])
        }
        "enabled" => checked("systemctl", &["enable", unit]),
        "disabled" => checked("systemctl", &["disable", unit]),
        _ => Ok(()),
    }
}

pub(super) fn supervisor_update(name: &str) -> io::Result<()> {
    checked("supervisorctl", &["reread"])?;
    checked("supervisorctl", &["update", name])
}

#[derive(Default)]
struct State {
    loaded: bool,
    running: bool,
    enabled: String,
    pid: Option<u32>,
    starting: bool,
}

fn supervisor_state(name: &str) -> io::Result<State> {
    let out = manager("supervisorctl").args(["status", name]).output()?;
    let body = String::from_utf8_lossy(&out.stdout);
    if body.trim() == format!("{}: ERROR (no such process)", name)
        || body.trim() == format!("{}: ERROR (no such group)", name)
    {
        return Ok(State::default());
    }
    let mut fields = body.split_whitespace();
    if fields.next() != Some(name) {
        return Err(failure("supervisorctl status", &out));
    }
    let status = fields.next().unwrap_or_default();
    if !matches!(
        status,
        "RUNNING"
            | "STARTING"
            | "STOPPED"
            | "EXITED"
            | "FATAL"
            | "BACKOFF"
            | "STOPPING"
            | "UNKNOWN"
    ) {
        return Err(failure("supervisorctl status", &out));
    }
    let pid = fields
        .skip_while(|v| *v != "pid")
        .nth(1)
        .and_then(|s| s.trim_end_matches(',').parse().ok());
    Ok(State {
        loaded: true,
        running: matches!(status, "RUNNING" | "STARTING"),
        starting: status == "STARTING",
        pid,
        ..State::default()
    })
}

pub(super) fn change_supervisor_autostart(name: &str, enabled: bool) -> io::Result<()> {
    let path = supervisor_conf_path(name);
    let before = supervisor_state(name)?;
    let old = fs::read_to_string(&path)?;
    let new = super::supervisor_autostart(&old, name, enabled)?;
    let snapshot = files::Snapshot::capture(&path)?;
    let apply = || -> io::Result<()> {
        supervisor_update(name)?;
        if before.loaded {
            let current = supervisor_state(name)?;
            if current.running != before.running {
                checked(
                    "supervisorctl",
                    &[if before.running { "start" } else { "stop" }, name],
                )?;
            }
        }
        Ok(())
    };
    if let Err(error) = files::install_file(&path, new.as_bytes(), 0o644).and_then(|()| apply()) {
        snapshot.restore()?;
        apply().map_err(|other| {
            io::Error::other(format!("{error}; restoring Supervisor config: {other}"))
        })?;
        return Err(error);
    }
    Ok(())
}

pub(super) struct Layout<'a> {
    backend: &'a InitBackend,
    name: &'a str,
    binary: &'a Path,
    configs: Vec<PathBuf>,
    managed: bool,
    appvm: bool,
}

impl<'a> Layout<'a> {
    pub fn new(
        backend: &'a InitBackend,
        name: &'a str,
        binary: &'a Path,
        appvm: bool,
    ) -> io::Result<Self> {
        let unit = |dir: &str| Path::new(dir).join(format!("{name}.service"));
        let configs = match backend {
            InitBackend::Systemd { .. } if appvm => {
                let mut paths = vec![unit(qubes::UNIT_DIR)];
                let old = unit(UNIT_DIR_SYSTEM);
                match old.symlink_metadata() {
                    Ok(_) => paths.push(old),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                paths
            }
            InitBackend::Systemd { .. } => vec![unit(UNIT_DIR_SYSTEM)],
            InitBackend::Supervisor => vec![supervisor_conf_path(name)],
        };
        let mut managed = false;
        for path in &configs {
            match path.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
                Ok(m) if !m.is_file() => {
                    return Err(io::Error::other(format!(
                        "{} is an override or special file",
                        path.display()
                    )));
                }
                Ok(_) => {}
            }
            let content = fs::read_to_string(path)?;
            let line = |s: &str| content.lines().any(|v| v == s);
            let ours = match backend {
                InitBackend::Systemd { .. } => {
                    line("[Service]")
                        && line(&format!("ExecStart={}", binary.display()))
                        && (line("# Managed by corky install")
                            || line(&format!(
                                "ExecStartPre=/usr/bin/test -x {}",
                                binary.display()
                            )))
                }
                InitBackend::Supervisor => {
                    content
                        .lines()
                        .map(str::trim)
                        .filter(|line| line.starts_with('[') && line.ends_with(']'))
                        .eq([format!("[program:{name}]").as_str()])
                        && line(&format!("command={}", binary.display()))
                        && line("; Managed by corky CLI -- do not edit manually")
                }
            };
            if !ours {
                return Err(io::Error::other(format!(
                    "{} belongs to a different configuration",
                    path.display()
                )));
            }
            managed = true;
        }
        Ok(Self {
            backend,
            name,
            binary,
            configs,
            managed,
            appvm,
        })
    }

    fn state(&self) -> io::Result<State> {
        match self.backend {
            InitBackend::Systemd { .. } => {
                let unit = format!("{}.service", self.name);
                let out = manager("systemctl")
                    .args([
                        "show",
                        "-p",
                        "LoadState",
                        "-p",
                        "ActiveState",
                        "-p",
                        "UnitFileState",
                        "-p",
                        "FragmentPath",
                        &unit,
                    ])
                    .output()?;
                let body = String::from_utf8_lossy(&out.stdout);
                let value = |key: &str| body.lines().find_map(|s| s.strip_prefix(key));
                match value("LoadState=") {
                    Some("not-found") if out.status.success() || out.status.code() == Some(4) => {
                        Ok(State::default())
                    }
                    Some("loaded")
                        if value("FragmentPath=").is_some_and(|path| {
                            !self
                                .configs
                                .iter()
                                .any(|managed| managed == Path::new(path))
                        }) =>
                    {
                        Err(io::Error::other(format!(
                            "{unit} is loaded from a different unit file"
                        )))
                    }
                    Some("loaded") if out.status.success() => Ok(State {
                        loaded: true,
                        running: matches!(
                            value("ActiveState="),
                            Some("active" | "activating" | "reloading")
                        ),
                        enabled: value("UnitFileState=").unwrap_or_default().to_string(),
                        ..State::default()
                    }),
                    _ => Err(io::Error::other(format!(
                        "cannot manage {unit} ({})",
                        failure("systemctl show", &out)
                    ))),
                }
            }
            InitBackend::Supervisor => supervisor_state(self.name),
        }
    }

    fn stop(&self, old: &State) -> io::Result<()> {
        if !old.loaded {
            return Ok(());
        }
        match self.backend {
            InitBackend::Systemd { .. } => {
                checked("systemctl", &["stop", self.name])?;
                checked("systemctl", &["disable", self.name])
            }
            InitBackend::Supervisor if old.running => {
                checked("supervisorctl", &["stop", self.name])
            }
            InitBackend::Supervisor => Ok(()),
        }
    }

    fn activate(&self, original: &State) -> io::Result<()> {
        match self.backend {
            InitBackend::Systemd { .. } => {
                checked("systemctl", &["daemon-reload"])?;
                if self.appvm {
                    checked("systemctl", &["enable", "--force", self.name])?;
                } else {
                    checked("systemctl", &["enable", self.name])?;
                }
                checked("systemctl", &["restart", self.name])?;
                checked("systemctl", &["is-active", "--quiet", self.name])
            }
            InitBackend::Supervisor => {
                supervisor_update(self.name)?;
                let after = self.state()?;
                if !after.running {
                    checked("supervisorctl", &["start", self.name])?;
                } else if original.loaded
                    && (original.pid.is_none() || after.pid.is_none() || original.pid == after.pid)
                {
                    checked("supervisorctl", &["restart", self.name])?;
                }
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let current = self.state()?;
                    if current.running && !current.starting {
                        return Ok(());
                    }
                    if !current.starting || Instant::now() >= deadline {
                        return Err(io::Error::other(format!(
                            "Supervisor did not bring {} to RUNNING",
                            self.name
                        )));
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    fn reload_after_remove(&self, before: &State) -> io::Result<()> {
        match self.backend {
            InitBackend::Systemd { .. } => checked("systemctl", &["daemon-reload"]),
            InitBackend::Supervisor if before.loaded => supervisor_update(self.name),
            InitBackend::Supervisor => checked("supervisorctl", &["reread"]),
        }
    }

    fn restore_manager(&self, old: &State) -> io::Result<()> {
        match self.backend {
            InitBackend::Systemd { .. } => {
                checked("systemctl", &["daemon-reload"])?;
                if old.loaded {
                    restore_enablement(self.name, &old.enabled)?;
                    checked(
                        "systemctl",
                        &[if old.running { "restart" } else { "stop" }, self.name],
                    )?;
                }
                Ok(())
            }
            InitBackend::Supervisor => {
                if old.loaded || self.state()?.loaded {
                    supervisor_update(self.name)?;
                }
                if !old.loaded {
                    return Ok(());
                }
                let now = self.state()?;
                if old.running {
                    checked(
                        "supervisorctl",
                        &[if now.running { "restart" } else { "start" }, self.name],
                    )?;
                } else if now.running {
                    checked("supervisorctl", &["stop", self.name])?;
                }
                Ok(())
            }
        }
    }

    pub fn install(
        &self,
        release: Option<(PathBuf, String)>,
        config: &str,
        dry: bool,
        skip: bool,
    ) -> io::Result<()> {
        if dry {
            println!(
                "[DRY-RUN] Would write service configuration {}\n{config}",
                self.configs[0].display()
            );
            if self.appvm {
                qubes::configure_hook(self.name, self.binary, true, skip, true)?;
            }
            println!(
                "[DRY-RUN] Would {} init registration",
                if skip { "skip" } else { "apply" }
            );
            return Ok(());
        }
        let (source, digest) =
            release.ok_or_else(|| io::Error::other("missing built executable"))?;
        self.change(Some((&source, &digest, config)), skip)?;
        println!(
            "Installed {}{}.",
            self.name,
            if skip {
                " (init skipped)"
            } else {
                " and started service"
            }
        );
        Ok(())
    }

    pub fn uninstall(&self, dry: bool, skip: bool) -> io::Result<()> {
        if !self.managed {
            match self.binary.symlink_metadata() {
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "No matching Corky service configuration for {}; preserving the binary",
                        self.binary.display()
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if dry {
            for path in self
                .configs
                .iter()
                .map(PathBuf::as_path)
                .chain([self.binary])
            {
                println!("[DRY-RUN] Would remove {}", path.display());
            }
            if self.appvm {
                qubes::configure_hook(self.name, self.binary, false, skip, true)?;
            }
            return Ok(());
        }
        self.change(None, skip)?;
        println!("Uninstalled {}.", self.name);
        Ok(())
    }

    fn change(&self, release: Option<(&Path, &str, &str)>, skip: bool) -> io::Result<()> {
        let before = if skip {
            State::default()
        } else {
            self.state()?
        };
        if !self.managed && before.loaded {
            return Err(io::Error::other(format!(
                "{} already exists outside this Corky installation",
                self.name
            )));
        }
        let mut paths = self.configs.clone();
        paths.push(self.binary.to_owned());
        if self.appvm {
            paths.extend(qubes::affected_paths(self.name, self.binary)?);
        }
        let snapshots = paths
            .iter()
            .map(|p| files::Snapshot::capture(p))
            .collect::<io::Result<Vec<_>>>()?;
        let mut manager_touched = false;
        let result = (|| -> io::Result<()> {
            if let Some((source, digest, config)) = release {
                artifact::install(source, self.binary, digest, self.managed)?;
                println!("Verified release binary {}", self.binary.display());
                for path in &self.configs {
                    files::install_file(path, config.as_bytes(), 0o644)?;
                }
                if let InitBackend::Systemd { .. } = self.backend {
                    for path in self
                        .configs
                        .iter()
                        .map(PathBuf::as_path)
                        .chain([self.binary])
                    {
                        if Path::new("/sys/fs/selinux/enforce").exists() {
                            let status = Command::new("restorecon").arg(path).status()?;
                            if !status.success() {
                                return Err(io::Error::other(format!(
                                    "restorecon failed for {}",
                                    path.display()
                                )));
                            }
                        }
                    }
                }
                if self.appvm {
                    qubes::configure_hook(self.name, self.binary, true, skip, false)?;
                }
                if !skip {
                    manager_touched = true;
                    self.activate(&before)?;
                }
            } else {
                if !skip && before.loaded {
                    manager_touched = true;
                    self.stop(&before)?;
                }
                if self.appvm {
                    qubes::configure_hook(self.name, self.binary, false, skip, false)?;
                }
                files::remove_file(self.binary)?;
                for path in &self.configs {
                    files::remove_file(path)?;
                }
                if !skip {
                    manager_touched = true;
                    self.reload_after_remove(&before)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            let mut errors = vec![e.to_string()];
            if manager_touched
                && !before.loaded
                && matches!(self.backend, InitBackend::Systemd { .. })
            {
                if let Err(e) = self.state().and_then(|state| self.stop(&state)) {
                    errors.push(format!("rollback stop: {e}"));
                }
            }
            for snapshot in snapshots.into_iter().rev() {
                if let Err(e) = snapshot.restore() {
                    errors.push(format!("rollback files: {e}"));
                }
            }
            if manager_touched {
                if let Err(e) = self.restore_manager(&before) {
                    errors.push(format!("rollback service: {e}"));
                }
            }
            return Err(io::Error::other(errors.join("; ")));
        }
        Ok(())
    }
}
