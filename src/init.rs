use crate::{artifact, files, qubes};
#[path = "deployment.rs"]
mod deployment;
use serde::Deserialize;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// ─────────────────────────────────────────────────────────────────────────────
// Constants & colors
// ─────────────────────────────────────────────────────────────────────────────
pub const SUDO_BIN: &str = "sudo";
pub const ENV_ELEVATED_FLAG: &str = "CORKY_ELEVATED";
const ENV_RELEASE_PATH: &str = "CORKY_RELEASE_PATH";
const ENV_MANIFEST_SHA256: &str = "CORKY_MANIFEST_SHA256";
pub const ENV_BINARY_CHECKSUM: &str = "CORKY_BINARY_CHECKSUM";
pub const ENV_ORIGINAL_CWD: &str = "CORKY_ORIGINAL_CWD";
pub const ENV_INIT_BACKEND: &str = "CORKY_INIT_BACKEND";
pub const BIN_PATH_SYSTEM: &str = "/usr/local/bin";
const UNIT_DIR_SYSTEM: &str = "/etc/systemd/system";
const SUPERVISOR_CONF_DIR: &str = "/etc/supervisor/conf.d";

pub const C_RESET: &str = "\x1b[0m";
pub const C_BOLD: &str = "\x1b[1m";
pub const C_GREEN: &str = "\x1b[32m";
pub const C_BGREEN: &str = "\x1b[1;32m";
pub const C_RED: &str = "\x1b[31m";
pub const C_YELLOW: &str = "\x1b[33m";
pub const C_BLUE: &str = "\x1b[34m";
pub const C_WHITE: &str = "\x1b[37m";

// ─────────────────────────────────────────────────────────────────────────────
// Init backend enum
// ─────────────────────────────────────────────────────────────────────────────

/// Which init system manages services on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitBackend {
    Systemd { scope: String },
    Supervisor,
}

impl std::fmt::Display for InitBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitBackend::Systemd { .. } => write!(f, "systemd"),
            InitBackend::Supervisor => write!(f, "supervisor"),
        }
    }
}

impl InitBackend {
    pub fn display_label(&self) -> String {
        match self {
            InitBackend::Systemd { scope } => format!("systemd/{}", scope),
            InitBackend::Supervisor => "supervisor".to_string(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ServiceInfo
// ─────────────────────────────────────────────────────────────────────────────

/// A discovered corky service with its managing backend.
#[derive(Clone, Debug)]
pub struct ServiceInfo {
    pub name: String,
    pub backend: InitBackend,
}

// ─────────────────────────────────────────────────────────────────────────────
// Detection
// ─────────────────────────────────────────────────────────────────────────────

/// Detect which init system is available.
/// Priority: CORKY_INIT_BACKEND env > systemd > supervisor > error.
pub fn detect_backend() -> InitBackend {
    // 1. Explicit override via environment variable
    if let Ok(val) = env::var(ENV_INIT_BACKEND) {
        if let Some(backend) = backend_override(&val) {
            return backend;
        }
        eprintln!("{C_YELLOW}[WARN]{C_RESET} Unknown {ENV_INIT_BACKEND}={val:?}, auto-detecting.");
    }

    // 2. systemd: check /run/systemd/system
    if is_systemd_available() {
        return InitBackend::Systemd {
            scope: detect_systemd_scope(),
        };
    }

    // 3. supervisor: check socket then binary
    if is_supervisor_available() {
        return InitBackend::Supervisor;
    }

    // 4. Neither found
    exit_error(&format!(
        "No supported init system detected (checked systemd, supervisor).\n\
             Set {}=systemd|supervisor to override.",
        ENV_INIT_BACKEND
    ));
}

fn backend_override(value: &str) -> Option<InitBackend> {
    match value.to_ascii_lowercase().as_str() {
        "systemd" => Some(InitBackend::Systemd {
            scope: detect_systemd_scope(),
        }),
        "supervisor" | "supervisord" => Some(InitBackend::Supervisor),
        _ => None,
    }
}

fn detect_systemd_scope() -> String {
    if is_root() {
        "system".to_string()
    } else {
        "user".to_string()
    }
}

fn is_systemd_available() -> bool {
    Path::new("/run/systemd/system").exists()
}

fn is_supervisor_available() -> bool {
    // Check for supervisord socket
    if Path::new("/var/run/supervisor.sock").exists() {
        return true;
    }
    if Path::new("/run/supervisor.sock").exists() {
        return true;
    }
    // Fallback: try supervisorctl
    run_cmd_quiet("supervisorctl", &["version"])
}

/// Warn about orphaned configs from a different init system.
pub fn check_migration_warning(backend: &InitBackend) {
    match backend {
        InitBackend::Supervisor => {
            // Check for orphaned systemd units
            if let Ok(entries) = fs::read_dir(UNIT_DIR_SYSTEM) {
                let orphans: Vec<_> = entries
                    .flatten()
                    .filter(|e| {
                        let n = e.file_name();
                        let s = n.to_string_lossy();
                        s.starts_with("corky-") && s.ends_with(".service")
                    })
                    .collect();
                if !orphans.is_empty() {
                    eprintln!(
                        "{C_YELLOW}[WARN]{C_RESET} Found {} orphaned systemd unit file(s) but running under supervisor.",
                        orphans.len()
                    );
                    for o in &orphans {
                        eprintln!("  {}", o.path().display());
                    }
                }
            }
        }
        InitBackend::Systemd { .. } => {
            // Check for orphaned supervisor configs
            if let Ok(entries) = fs::read_dir(SUPERVISOR_CONF_DIR) {
                let orphans: Vec<_> = entries
                    .flatten()
                    .filter(|e| {
                        let n = e.file_name();
                        let s = n.to_string_lossy();
                        s.starts_with("corky-") && s.ends_with(".conf")
                    })
                    .collect();
                if !orphans.is_empty() {
                    eprintln!(
                        "{C_YELLOW}[WARN]{C_RESET} Found {} orphaned supervisor config(s) but running under systemd.",
                        orphans.len()
                    );
                    for o in &orphans {
                        eprintln!("  {}", o.path().display());
                    }
                }
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TOML structures for Cargo.toml parsing
// ─────────────────────────────────────────────────────────────────────────────
#[derive(Deserialize)]
struct CargoToml {
    #[serde(skip)]
    digest: String,
    package: Package,
    #[serde(default)]
    corky: CorkyConfig,
}

#[derive(Deserialize)]
struct Package {
    #[serde(rename = "default-run")]
    default_run: Option<String>,
    name: String,
    description: Option<String>,
}

#[derive(Default, Deserialize)]
struct CorkyConfig {
    #[serde(default)]
    is_corky_package: bool,
    #[serde(default)]
    qubes_autostart: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// Service listing
// ─────────────────────────────────────────────────────────────────────────────

pub fn list_corky_services(backend: &InitBackend) -> Vec<ServiceInfo> {
    match backend {
        InitBackend::Systemd { .. } => list_corky_services_systemd(),
        InitBackend::Supervisor => list_corky_services_supervisor(),
    }
    .unwrap_or_else(|e| exit_error(&format!("Discovering Corky services: {e}")))
}

fn list_corky_services_systemd() -> io::Result<Vec<ServiceInfo>> {
    let mut services = Vec::new();
    let mut reachable = false;
    let mut errors = Vec::new();
    for scope in ["user", "system"] {
        let mut cmd = Command::new("systemctl");
        if scope == "user" {
            cmd.arg("--user");
        }
        match cmd
            .args([
                "list-unit-files",
                "corky-*.service",
                "--no-legend",
                "--no-pager",
            ])
            .output()
        {
            Ok(output) if output.status.success() => {
                reachable = true;
                services.extend(
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .filter_map(|line| parse_systemd_service(line, scope)),
                );
            }
            Ok(output) => errors.push(format!(
                "{scope}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(e) => errors.push(format!("{scope}: {e}")),
        }
    }
    if reachable {
        Ok(services)
    } else {
        Err(io::Error::other(errors.join("; ")))
    }
}

fn parse_systemd_service(line: &str, scope: &str) -> Option<ServiceInfo> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if !parts.is_empty() {
        let first_part = parts[0];
        if first_part.starts_with("corky-")
            && first_part
                .strip_suffix(".service")
                .is_some_and(is_valid_service_name)
        {
            let name = first_part.trim_end_matches(".service").to_string();
            return Some(ServiceInfo {
                name,
                backend: InitBackend::Systemd {
                    scope: scope.to_string(),
                },
            });
        }
    }
    None
}

fn list_corky_services_supervisor() -> io::Result<Vec<ServiceInfo>> {
    let mut reachable = false;
    let mut services = Vec::new();

    // Method 1: Parse supervisorctl status output
    if let Ok(output) = deployment::manager("supervisorctl").arg("status").output() {
        // exit code 3 = some processes not running, still valid output
        if output.status.success() || output.status.code() == Some(3) {
            reachable = true;
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                let name = line.split_whitespace().next().unwrap_or("");
                if name.starts_with("corky-") && is_valid_service_name(name) {
                    services.push(ServiceInfo {
                        name: name.to_string(),
                        backend: InitBackend::Supervisor,
                    });
                }
            }
        }
    }

    // Method 2: Scan config directory for configs not yet loaded
    if let Ok(entries) = fs::read_dir(SUPERVISOR_CONF_DIR) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let fname = file_name.to_string_lossy();
            if fname.starts_with("corky-") && fname.ends_with(".conf") {
                let svc_name = fname.trim_end_matches(".conf").to_string();
                if is_valid_service_name(&svc_name) && !services.iter().any(|s| s.name == svc_name)
                {
                    services.push(ServiceInfo {
                        name: svc_name,
                        backend: InitBackend::Supervisor,
                    });
                }
            }
        }
    }

    if reachable || !services.is_empty() {
        Ok(services)
    } else {
        Err(io::Error::other(
            "Supervisor is unreachable and no Corky program configurations were found",
        ))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Service actions (start / stop / restart / status / enable / disable)
// ─────────────────────────────────────────────────────────────────────────────

pub fn run_service_action(action: &str, service_info: &ServiceInfo) {
    elevate_if_needed(service_info, action);
    let _lock = mutation_lock(
        action != "status"
            && is_root()
            && !matches!(&service_info.backend, InitBackend::Systemd{scope} if scope=="user"),
    );

    match &service_info.backend {
        InitBackend::Systemd { scope } => {
            let mut cmd = Command::new("systemctl");
            if scope == "user" {
                cmd.arg("--user");
            }

            println!(
                "{C_GREEN}[INFO]{C_RESET} Running: systemctl {} {}.service",
                action, service_info.name
            );

            if action == "status" {
                let status = cmd
                    .arg(action)
                    .arg(format!("{}.service", service_info.name))
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status()
                    .unwrap_or_else(|e| exit_error(&format!("Failed to run systemctl: {e}")));
                std::process::exit(status.code().unwrap_or(1));
            } else {
                match cmd
                    .arg(action)
                    .arg(format!("{}.service", service_info.name))
                    .output()
                {
                    Ok(output) => {
                        let exit_code = output.status.code().unwrap_or(1);
                        if !output.stdout.is_empty() {
                            println!("{}", String::from_utf8_lossy(&output.stdout));
                        }
                        if !output.stderr.is_empty() {
                            eprintln!("{}", String::from_utf8_lossy(&output.stderr));
                        }
                        if exit_code == 0 {
                            println!(
                                "{C_BGREEN}[OK]{C_RESET} Service {} {}",
                                service_info.name,
                                past_tense(action)
                            );
                        } else {
                            eprintln!(
                                "\n{C_RED}[ERROR]{C_RESET} Failed to {} service {}. Exit code: {}",
                                action, service_info.name, exit_code
                            );
                        }
                        std::process::exit(exit_code);
                    }
                    Err(e) => {
                        eprintln!("{C_RED}[ERROR]{C_RESET} Failed to execute systemctl: {}", e);
                        std::process::exit(1);
                    }
                }
            }
        }
        InitBackend::Supervisor => {
            println!(
                "{C_GREEN}[INFO]{C_RESET} Running: supervisorctl {} {}",
                action, service_info.name
            );

            let status = deployment::manager("supervisorctl")
                .args([action, &service_info.name])
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .unwrap_or_else(|e| exit_error(&format!("Failed to run supervisorctl: {e}")));

            let exit_code = status.code().unwrap_or(1);
            if action != "status" {
                if exit_code == 0 {
                    println!(
                        "{C_BGREEN}[OK]{C_RESET} Service {} {}",
                        service_info.name,
                        past_tense(action)
                    );
                } else {
                    eprintln!(
                        "\n{C_RED}[ERROR]{C_RESET} Failed to {} service {}. Exit code: {}",
                        action, service_info.name, exit_code
                    );
                }
            }
            std::process::exit(exit_code);
        }
    }
}

pub fn set_service_enabled(service: &ServiceInfo, enabled: bool) {
    let action = if enabled { "enable" } else { "disable" };
    elevate_if_needed(service, action);
    let system = !matches!(&service.backend, InitBackend::Systemd {scope} if scope == "user");
    let _lock = mutation_lock(system);
    let result = match &service.backend {
        InitBackend::Systemd { scope } => {
            let mut cmd = Command::new("systemctl");
            if scope == "user" {
                cmd.arg("--user");
            }
            let unit = format!("{}.service", service.name);
            let hook = system && qubes::has_hook(&service.name);
            let previous = if hook {
                Some(
                    cmd.arg("is-enabled")
                        .arg(&unit)
                        .output()
                        .unwrap_or_else(|e| exit_error(&e.to_string())),
                )
            } else {
                None
            };
            let mut args = Vec::new();
            if scope == "user" {
                args.push("--user");
            }
            args.extend([action, unit.as_str()]);
            deployment::checked("systemctl", &args).and_then(|()| {
                if !hook {
                    return Ok(());
                }
                if let Err(e) = qubes::set_enabled(&service.name, enabled) {
                    if let Some(state) = previous {
                        let previous_state = String::from_utf8_lossy(&state.stdout);
                        deployment::restore_enablement(&unit, previous_state.trim()).map_err(
                            |other| io::Error::other(format!("{e}; restoring boot state: {other}")),
                        )?;
                    }
                    return Err(e);
                }
                Ok(())
            })
        }
        InitBackend::Supervisor => deployment::change_supervisor_autostart(&service.name, enabled),
    };
    if let Err(e) = result {
        exit_error(&format!("{action} {}: {e}", service.name));
    }
    println!(
        "{C_BGREEN}[OK]{C_RESET} Service {} {}",
        service.name,
        past_tense(action)
    );
}

/// Follow/stream logs for a service.
pub fn run_service_logs(service_info: &ServiceInfo) -> ! {
    elevate_if_needed(service_info, "logs");

    match &service_info.backend {
        InitBackend::Systemd { scope } => {
            let mut cmd = Command::new("journalctl");
            if scope == "user" {
                cmd.arg("--user");
            }
            let status = cmd
                .arg("-u")
                .arg(format!("{}.service", service_info.name))
                .arg("-f")
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .unwrap_or_else(|e| exit_error(&format!("Failed to run journalctl: {e}")));
            std::process::exit(status.code().unwrap_or(1));
        }
        InitBackend::Supervisor => {
            let status = deployment::manager("supervisorctl")
                .args(["tail", "-f", &service_info.name])
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .unwrap_or_else(|e| exit_error(&format!("Failed to run supervisorctl tail: {e}")));
            std::process::exit(status.code().unwrap_or(1));
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Install / Uninstall
// ─────────────────────────────────────────────────────────────────────────────

pub fn install_service(backend: &InitBackend, dry_run: bool, skip_init: bool) {
    let manifest = load_package();
    let name = &manifest.package.name;
    let service_name = ensure_corky_prefix(name);
    let install_bin = Path::new(BIN_PATH_SYSTEM).join(name);
    let cwd = env::current_dir().unwrap_or_else(|e| exit_error(&format!("Working directory: {e}")));
    let workdir = config_path_value(&cwd, backend).unwrap_or_else(|e| exit_error(&e));
    let description = manifest
        .package
        .description
        .as_deref()
        .unwrap_or("corky service")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let user = installing_user();
    let appvm = qubes_layout(backend, &manifest, false);
    let release = if dry_run {
        println!(
            "[DRY-RUN] Would run: cargo build --release for {name} and install its executable at {}",
            install_bin.display()
        );
        None
    } else if elevated() {
        let path = env::var_os(ENV_RELEASE_PATH)
            .unwrap_or_else(|| exit_error("Missing release path from build"));
        let digest = env::var(ENV_BINARY_CHECKSUM)
            .unwrap_or_else(|_| exit_error("Missing release SHA-256 from build"));
        Some((PathBuf::from(path), digest))
    } else {
        section("Building (release)");
        let path = artifact::build(
            build_command(),
            name,
            manifest.package.default_run.as_deref(),
        )
        .unwrap_or_else(|e| exit_error(&format!("Building {name}: {e}")));
        let digest = artifact::checksum(&path)
            .unwrap_or_else(|e| exit_error(&format!("Reading release: {e}")));
        if !is_root() {
            let args: Vec<String> = env::args().skip(1).collect();
            let source = path
                .to_str()
                .unwrap_or_else(|| exit_error("Cargo returned a non-UTF-8 executable path"));
            elevate_privileges(
                &args,
                &[
                    (ENV_RELEASE_PATH, source),
                    (ENV_BINARY_CHECKSUM, &digest),
                    (ENV_MANIFEST_SHA256, &manifest.digest),
                    (ENV_INIT_BACKEND, &backend.to_string()),
                ],
            );
        }
        Some((path, digest))
    };

    let _lock = mutation_lock(!dry_run);
    let layout = deployment::Layout::new(backend, &service_name, &install_bin, appvm)
        .unwrap_or_else(|e| exit_error(&e.to_string()));
    let config = match backend {
        InitBackend::Systemd { .. } => systemd_config(&description, &install_bin, &workdir, &user),
        InitBackend::Supervisor => generate_supervisor_conf(
            &service_name,
            &description,
            &install_bin,
            Path::new(&workdir),
            &user,
        ),
    };
    layout
        .install(release, &config, dry_run, skip_init)
        .unwrap_or_else(|e| exit_error(&e.to_string()));
}

fn systemd_config(description: &str, binary: &Path, working_dir: &str, user: &str) -> String {
    let group = primary_group_for_user(user);
    let mut description = description.replace('%', "%%");
    if description.ends_with('\\') {
        description.push('.');
    }
    let exec_path = binary.display();
    format!(
        r#"# Managed by corky install
[Unit]
Description={description}
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
User={user}
Group={group}
WorkingDirectory={working_dir}
ExecStart={exec_path}
ExecStartPre=/usr/bin/test -x {exec_path}
Restart=on-failure
RestartSec=5s
ProtectHome=no

[Install]
WantedBy=multi-user.target
"#
    )
}

pub fn uninstall_service(backend: &InitBackend, dry_run: bool, skip_init: bool) {
    let manifest = load_package();
    if !dry_run && !is_root() {
        let args: Vec<String> = env::args().skip(1).collect();
        elevate_privileges(
            &args,
            &[
                (ENV_INIT_BACKEND, &backend.to_string()),
                (ENV_MANIFEST_SHA256, &manifest.digest),
            ],
        );
    }
    section("Uninstall service");
    let service_name = ensure_corky_prefix(&manifest.package.name);
    let bin_path = Path::new(BIN_PATH_SYSTEM).join(&manifest.package.name);
    let appvm = qubes_layout(backend, &manifest, true);
    let _lock = mutation_lock(!dry_run);
    let layout = deployment::Layout::new(backend, &service_name, &bin_path, appvm)
        .unwrap_or_else(|e| exit_error(&e.to_string()));
    layout
        .uninstall(dry_run, skip_init)
        .unwrap_or_else(|e| exit_error(&e.to_string()));
}

fn supervisor_conf_path(service_name: &str) -> PathBuf {
    PathBuf::from(SUPERVISOR_CONF_DIR).join(format!("{}.conf", service_name))
}

fn generate_supervisor_conf(
    service_name: &str,
    description: &str,
    exec_path: &Path,
    working_dir: &Path,
    user: &str,
) -> String {
    format!(
        r#"; {description}
; Managed by corky CLI -- do not edit manually
[program:{service_name}]
command={exec_path}
directory={working_dir}
user={user}
environment=RUST_LOG_STYLE="always"
autostart=true
autorestart=true
startsecs=1
startretries=3
redirect_stderr=true
stdout_logfile=/var/log/supervisor/{service_name}.log
stdout_logfile_maxbytes=10MB
stdout_logfile_backups=5
stopsignal=TERM
stopwaitsecs=10
stopasgroup=true
killasgroup=true
"#,
        description = description,
        service_name = service_name,
        exec_path = exec_path.display(),
        working_dir = working_dir.display(),
        user = user,
    )
}

fn supervisor_autostart(content: &str, service: &str, enabled: bool) -> io::Result<String> {
    let section = format!("[program:{service}]");
    let mut result = String::new();
    let mut inside = false;
    let mut found = false;
    let mut wrote = false;
    for line in content.lines() {
        let value = line.trim();
        if value.starts_with('[') && value.ends_with(']') {
            if inside && !wrote {
                result.push_str(&format!("autostart={enabled}\n"));
            }
            inside = value == section;
            if inside && found {
                return Err(io::Error::other("duplicate Supervisor program section"));
            }
            found |= inside;
        }
        if inside
            && value
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == "autostart")
        {
            if !wrote {
                result.push_str(&format!("autostart={enabled}\n"));
                wrote = true;
            }
        } else {
            result.push_str(line);
            result.push('\n');
        }
    }
    if !found {
        return Err(io::Error::other(format!("missing {section}")));
    }
    if inside && !wrote {
        result.push_str(&format!("autostart={enabled}\n"));
    }
    Ok(result)
}

// ─────────────────────────────────────────────────────────────────────────────
// Service resolution & interactive selection
// ─────────────────────────────────────────────────────────────────────────────

/// Service name specification - can be a special value or a custom name.
#[derive(Debug, Clone)]
pub enum ServiceName {
    Auto,
    All,
    Interactive,
    Custom(String),
}

impl std::str::FromStr for ServiceName {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "auto" => Ok(ServiceName::Auto),
            "all" => Ok(ServiceName::All),
            "interactive" => Ok(ServiceName::Interactive),
            _ => {
                if !is_valid_service_name(s) {
                    return Err(format!(
                        "Invalid service name '{}'. Only alphanumeric characters, underscores, and hyphens are allowed.",
                        s
                    ));
                }
                Ok(ServiceName::Custom(s.to_string()))
            }
        }
    }
}

impl std::fmt::Display for ServiceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceName::Auto => write!(f, "auto"),
            ServiceName::All => write!(f, "all"),
            ServiceName::Interactive => write!(f, "interactive"),
            ServiceName::Custom(s) => write!(f, "{}", s),
        }
    }
}

fn is_valid_service_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn resolve_service(backend: &InitBackend, arg: Option<ServiceName>) -> ServiceInfo {
    let mut services = list_corky_services(backend);
    if elevated() {
        services.retain(|s| !matches!(&s.backend, InitBackend::Systemd {scope} if scope=="user"));
    }
    if services.is_empty() {
        exit_error("No Corky services found. You may need to install a service first.");
    }

    match arg {
        Some(ServiceName::Auto) => {
            if services.len() == 1 {
                services[0].clone()
            } else {
                eprintln!("{C_YELLOW}[WARN]{C_RESET} Multiple services found. Please specify one:");
                for (i, s) in services.iter().enumerate() {
                    eprintln!("  {}. {} ({})", i + 1, s.name, s.backend.display_label());
                }
                std::process::exit(1);
            }
        }
        Some(ServiceName::All) => {
            exit_error("Cannot perform this operation on all services. Specify one.");
        }
        Some(ServiceName::Interactive) => interactive_select_service(&services),
        Some(ServiceName::Custom(name)) => {
            let name_with_prefix = ensure_corky_prefix(&name);
            let matches: Vec<_> = services
                .iter()
                .filter(|s| s.name == name_with_prefix)
                .collect();

            if matches.is_empty() {
                eprintln!(
                    "{C_RED}[ERROR]{C_RESET} No service found with name: {}",
                    name_with_prefix
                );
                eprintln!("Available services:");
                for s in &services {
                    eprintln!("  {} ({})", s.name, s.backend.display_label());
                }
                std::process::exit(1);
            } else if matches.len() > 1 {
                eprintln!(
                    "{C_YELLOW}[WARN]{C_RESET} Multiple services match: {}",
                    name_with_prefix
                );
                for (i, s) in matches.iter().enumerate() {
                    eprintln!("  {}. {} ({})", i + 1, s.name, s.backend.display_label());
                }
                std::process::exit(1);
            } else {
                matches[0].clone()
            }
        }
        None => {
            if services.len() == 1 {
                services[0].clone()
            } else {
                interactive_select_service(&services)
            }
        }
    }
}

fn interactive_select_service(services: &[ServiceInfo]) -> ServiceInfo {
    let options: Vec<String> = services
        .iter()
        .map(|s| {
            format!(
                "{} ({})",
                s.name.strip_prefix("corky-").unwrap_or(&s.name),
                s.backend.display_label()
            )
        })
        .collect();

    match inquire::Select::new("Select a service:", options).raw_prompt() {
        Ok(selected) => services
            .get(selected.index)
            .cloned()
            .unwrap_or_else(|| exit_error("Service selection was invalid")),
        Err(_) => {
            eprintln!("{C_YELLOW}[WARN]{C_RESET} Service selection cancelled.");
            std::process::exit(1);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Privilege helpers
// ─────────────────────────────────────────────────────────────────────────────

pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub fn elevate_privileges(args: &[String], extra_env: &[(&str, &str)]) -> ! {
    if env::var_os(ENV_ELEVATED_FLAG).is_some() {
        eprintln!("{C_RED}Elevation loop detected; aborting.{C_RESET}");
        std::process::exit(1);
    }
    let exe = env::current_exe()
        .unwrap_or_else(|e| exit_error(&format!("Failed to get current executable path: {e}")));

    let cwd = env::current_dir().unwrap_or_else(|e| exit_error(&format!("Working directory: {e}")));

    // Pass env vars as KEY=VALUE arguments to sudo (before the command).
    // This is more reliable than cmd.env() because sudo's default env_reset
    // policy strips inherited environment variables.
    let mut cmd = Command::new(SUDO_BIN);

    cmd.arg(format!("{}=1", ENV_ELEVATED_FLAG));

    let mut original = std::ffi::OsString::from(format!("{ENV_ORIGINAL_CWD}="));
    original.push(&cwd);
    cmd.arg(original);

    for (key, value) in extra_env {
        cmd.arg(format!("{}={}", key, value));
    }

    cmd.arg(exe.as_os_str())
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    cmd.current_dir(cwd);

    let status = cmd
        .status()
        .unwrap_or_else(|e| exit_error(&format!("Failed to execute sudo re-exec: {e}")));
    std::process::exit(status.code().unwrap_or(1));
}

fn elevate_if_needed(service: &ServiceInfo, action: &str) {
    if is_root() {
        return;
    }
    let required = match &service.backend {
        InitBackend::Systemd { scope } => scope == "system" && action != "status",
        InitBackend::Supervisor => {
            matches!(action, "enable" | "disable") || !run_cmd_quiet("supervisorctl", &["pid"])
        }
    };
    if required {
        // Keep an interactive user's exact choice when sudo changes the visible services.
        elevate_privileges(
            &[action.to_owned(), service.name.clone()],
            &[(ENV_INIT_BACKEND, &service.backend.to_string())],
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Generic helpers
// ─────────────────────────────────────────────────────────────────────────────

pub fn exit_error(msg: &str) -> ! {
    eprintln!("{C_RED}[ERROR]{C_RESET} {}", msg);
    std::process::exit(1);
}

pub fn ensure_corky_prefix(name: &str) -> String {
    if name.starts_with("corky-") {
        name.to_string()
    } else {
        format!("corky-{}", name)
    }
}

pub fn section(title: &str) {
    println!(
        "\n{C_BLUE}\u{2554}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2557}{C_RESET}"
    );
    println!(
        "{C_BLUE}\u{2551}{C_RESET} {C_WHITE}{C_BOLD}{:<54}{C_RESET} {C_BLUE}\u{2551}{C_RESET}",
        title
    );
    println!(
        "{C_BLUE}\u{255a}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{255d}{C_RESET}"
    );
}

fn run_cmd_quiet(cmd: &str, args: &[&str]) -> bool {
    let status = deployment::manager(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    status.map(|s| s.success()).unwrap_or(false)
}

fn past_tense(action: &str) -> &str {
    match action {
        "start" => "started",
        "stop" => "stopped",
        "restart" => "restarted",
        "enable" => "enabled",
        "disable" => "disabled",
        _ => "processed",
    }
}

fn load_package() -> CargoToml {
    if elevated() {
        if let Some(dir) = env::var_os(ENV_ORIGINAL_CWD) {
            env::set_current_dir(&dir).unwrap_or_else(|e| {
                exit_error(&format!(
                    "Working directory {}: {e}",
                    Path::new(&dir).display()
                ))
            });
        }
    }
    let cargo_toml = Path::new("Cargo.toml");
    if !cargo_toml.exists() {
        exit_error("No Cargo.toml found in the current directory.");
    }

    let content = match fs::read_to_string(cargo_toml) {
        Ok(c) => c,
        Err(e) => exit_error(&format!("Failed to read Cargo.toml: {}", e)),
    };

    let mut parsed: CargoToml = toml::from_str(&content)
        .unwrap_or_else(|e| exit_error(&format!("Invalid Cargo.toml: {}", e.message())));
    if !parsed.corky.is_corky_package {
        exit_error("Cargo.toml must set [corky] is_corky_package = true");
    }
    if !is_valid_service_name(&parsed.package.name)
        || parsed.package.name.starts_with('-')
        || ensure_corky_prefix(&parsed.package.name).len() + ".service".len() > 255
    {
        exit_error("Invalid Corky package name for a service or installation path");
    }
    if parsed
        .package
        .description
        .as_deref()
        .is_some_and(|s| s.chars().any(|c| c.is_control() && !c.is_whitespace()))
    {
        exit_error("Invalid control character in package description");
    }
    parsed.digest = artifact::digest_bytes(content.as_bytes());
    if elevated() && env::var(ENV_MANIFEST_SHA256).as_deref() != Ok(&parsed.digest) {
        exit_error("Cargo.toml changed during privilege elevation; retry from this checkout");
    }

    parsed
}

fn qubes_layout(backend: &InitBackend, manifest: &CargoToml, uninstalling: bool) -> bool {
    if !matches!(backend, InitBackend::Systemd { .. }) {
        return false;
    }
    let name = &manifest.package.name;
    let previously_managed =
        uninstalling && is_valid_service_name(name) && qubes::has_hook(&ensure_corky_prefix(name));
    if !(manifest.corky.qubes_autostart || previously_managed) {
        return false;
    }
    if !is_valid_service_name(name) {
        exit_error("Invalid service name for Qubes autostart");
    }
    qubes::persistent_appvm().unwrap_or_else(|e| exit_error(&format!("Reading QubesDB: {e}")))
}

fn mutation_lock(needed: bool) -> Option<fs::File> {
    needed
        .then(files::lock)
        .transpose()
        .unwrap_or_else(|e| exit_error(&format!("Locking Corky installation: {e}")))
}

fn elevated() -> bool {
    is_root() && env::var(ENV_ELEVATED_FLAG).as_deref() == Ok("1")
}

fn id_value(args: &[&str]) -> String {
    let output = Command::new("id")
        .args(args)
        .output()
        .unwrap_or_else(|e| exit_error(&format!("Resolving service account: {e}")));
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success()
        || value.is_empty()
        || value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '%')
    {
        exit_error("Cannot resolve the service account or primary group");
    }
    value
}

fn installing_user() -> String {
    if is_root() {
        if let Ok(uid) = env::var("SUDO_UID") {
            if uid.parse::<u32>().is_err() {
                exit_error("Invalid invoking user ID");
            }
            return id_value(&["-un", "--", &uid]);
        }
    }
    id_value(&["-un"])
}
fn primary_group_for_user(username: &str) -> String {
    id_value(&["-gn", "--", username])
}

fn build_command() -> Command {
    if is_root() && env::var("SUDO_UID").is_ok_and(|uid| uid != "0") {
        // A direct 'sudo corky install' still builds as the original user.
        let user = installing_user();
        let passwd = Command::new("getent")
            .args(["passwd", &user])
            .output()
            .unwrap_or_else(|e| exit_error(&e.to_string()));
        let entry = String::from_utf8_lossy(&passwd.stdout);
        let home = entry
            .split(':')
            .nth(5)
            .filter(|_| passwd.status.success())
            .unwrap_or_else(|| exit_error("Cannot locate invoking user's home"));
        let rustup_cargo = Path::new(home).join(".cargo/bin/cargo");
        let mut cmd = Command::new(SUDO_BIN);
        cmd.args(["-H", "-u", &user, "--"])
            .arg(if rustup_cargo.is_file() {
                rustup_cargo
            } else {
                PathBuf::from("cargo")
            });
        cmd
    } else {
        Command::new("cargo")
    }
}

fn config_path_value(path: &Path, backend: &InitBackend) -> Result<String, String> {
    let value = path
        .to_str()
        .ok_or("Working directory must be UTF-8 for service registration")?;
    if value.chars().any(char::is_control)
        || value.ends_with([' ', '\\'])
        || (matches!(backend, InitBackend::Supervisor)
            && (value.contains(" ;") || value.contains(" #")))
    {
        return Err(
            "Working directory cannot be represented literally in the service configuration".into(),
        );
    }
    Ok(value.replace('%', "%%"))
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_overrides_accept_supported_managers() {
        assert_eq!(
            backend_override("SUPERVISOR"),
            Some(InitBackend::Supervisor)
        );
        assert!(matches!(
            backend_override("systemd"),
            Some(InitBackend::Systemd { .. })
        ));
        assert!(backend_override("missing").is_none());
    }

    #[test]
    fn autostart_edits_only_the_selected_program() {
        let initial =
            "[program:corky-a]\ncommand=/a\nautostart_delay=1\n[program:corky-b]\nautostart=true\n";
        let updated = supervisor_autostart(initial, "corky-a", false).unwrap();
        assert!(
            updated
                .contains("autostart_delay=1\nautostart=false\n[program:corky-b]\nautostart=true")
        );
        assert!(supervisor_autostart(initial, "corky-c", false).is_err());
        assert_eq!(
            supervisor_autostart(&updated, "corky-a", false).unwrap(),
            updated
        );
    }

    #[test]
    fn registration_preserves_literal_percent_in_paths() {
        let b = InitBackend::Systemd {
            scope: "system".into(),
        };
        assert_eq!(
            config_path_value(Path::new("/opt/my 50% project"), &b).unwrap(),
            "/opt/my 50%% project"
        );
        assert!(config_path_value(Path::new("/opt/line\nbreak"), &b).is_err());
    }

    #[test]
    fn test_init_backend_display() {
        let systemd = InitBackend::Systemd {
            scope: "system".to_string(),
        };
        assert_eq!(format!("{}", systemd), "systemd");
        assert_eq!(systemd.display_label(), "systemd/system");

        let supervisor = InitBackend::Supervisor;
        assert_eq!(format!("{}", supervisor), "supervisor");
        assert_eq!(supervisor.display_label(), "supervisor");
    }

    #[test]
    fn test_ensure_corky_prefix() {
        assert_eq!(ensure_corky_prefix("zmq"), "corky-zmq");
        assert_eq!(ensure_corky_prefix("corky-zmq"), "corky-zmq");
        assert_eq!(ensure_corky_prefix("telegram"), "corky-telegram");
    }

    #[test]
    fn test_service_name_parsing() {
        assert!(matches!(
            "auto".parse::<ServiceName>(),
            Ok(ServiceName::Auto)
        ));
        assert!(matches!("all".parse::<ServiceName>(), Ok(ServiceName::All)));
        assert!(matches!(
            "interactive".parse::<ServiceName>(),
            Ok(ServiceName::Interactive)
        ));
        assert!(matches!(
            "zmq".parse::<ServiceName>(),
            Ok(ServiceName::Custom(_))
        ));
        assert!("foo bar".parse::<ServiceName>().is_err());
    }

    #[test]
    fn test_is_valid_service_name() {
        assert!(is_valid_service_name("corky-zmq"));
        assert!(is_valid_service_name("my_service"));
        assert!(is_valid_service_name("test123"));
        assert!(!is_valid_service_name(""));
        assert!(!is_valid_service_name("bad name"));
        assert!(!is_valid_service_name("bad;name"));
    }

    #[test]
    fn test_past_tense() {
        assert_eq!(past_tense("start"), "started");
        assert_eq!(past_tense("stop"), "stopped");
        assert_eq!(past_tense("restart"), "restarted");
        assert_eq!(past_tense("enable"), "enabled");
        assert_eq!(past_tense("disable"), "disabled");
        assert_eq!(past_tense("unknown"), "processed");
    }

    #[test]
    fn test_supervisor_conf_path() {
        let path = supervisor_conf_path("corky-zmq");
        assert_eq!(path, PathBuf::from("/etc/supervisor/conf.d/corky-zmq.conf"));
    }

    #[test]
    fn test_generate_supervisor_conf() {
        let conf = generate_supervisor_conf(
            "corky-test",
            "Test service",
            Path::new("/usr/local/bin/corky-test"),
            Path::new("/opt/corky"),
            "appuser",
        );
        assert!(conf.contains("[program:corky-test]"));
        assert!(conf.contains("command=/usr/local/bin/corky-test"));
        assert!(conf.contains("directory=/opt/corky"));
        assert!(conf.contains("user=appuser"));
        assert!(conf.contains("autostart=true"));
        assert!(conf.contains("autorestart=true"));
        assert!(conf.contains("stdout_logfile=/var/log/supervisor/corky-test.log"));
    }
}
