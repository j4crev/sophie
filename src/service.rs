use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

use crate::harvest::sessions::home_dir;

pub const SYSTEMD_UNIT_NAME: &str = "sophie.service";
pub const LAUNCHD_LABEL: &str = "dev.sophie.server";

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub manager: String,
    pub supported: bool,
    pub unit_path: Option<String>,
    pub installed: bool,
    pub active: bool,
    pub enabled: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceActionReport {
    pub manager: String,
    pub unit_path: Option<String>,
    pub action: String,
    pub changed: bool,
    pub message: String,
}

/// Resolves the installed `sophie` binary path to embed in service units and MCP configs.
/// If running from a Cargo `target/` build directory and `~/.local/bin/sophie` exists, prefers
/// the installed `~/.local/bin/sophie` path.
pub fn resolve_sophie_binary() -> PathBuf {
    let exe = std::env::current_exe().ok();
    if let Some(ref p) = exe
        && !is_cargo_target_path(p)
    {
        return p.clone();
    }
    if let Some(home) = home_dir() {
        let installed = home.join(".local/bin/sophie");
        if installed.is_file() {
            return installed;
        }
    }
    exe.unwrap_or_else(|| PathBuf::from("sophie"))
}

fn is_cargo_target_path(path: &Path) -> bool {
    let s = path.to_string_lossy().replace('\\', "/");
    s.contains("/target/debug/") || s.contains("/target/release/") || s.contains("/target/dist/")
}

pub fn unit_file_path_for_home(home: &Path) -> Option<(&'static str, PathBuf)> {
    if cfg!(target_os = "linux") {
        Some((
            "systemd-user",
            home.join(".config/systemd/user").join(SYSTEMD_UNIT_NAME),
        ))
    } else if cfg!(target_os = "macos") {
        Some((
            "launchd",
            home.join("Library/LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist")),
        ))
    } else {
        None
    }
}

pub fn render_systemd_unit(bin_path: &Path, listen: &str, data_dir: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Sophie Engineering Flywheel Server (bebox + rodedb + /mcp)\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} serve --listen {} --data-dir {}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         Environment=RUST_LOG=info\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        bin_path.display(),
        listen,
        data_dir.display()
    )
}

pub fn render_launchd_plist(bin_path: &Path, listen: &str, data_dir: &Path) -> String {
    let log_dir = data_dir.join("logs");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>Label</key>\n\
           <string>{LAUNCHD_LABEL}</string>\n\
           <key>ProgramArguments</key>\n\
           <array>\n\
             <string>{}</string>\n\
             <string>serve</string>\n\
             <string>--listen</string>\n\
             <string>{}</string>\n\
             <string>--data-dir</string>\n\
             <string>{}</string>\n\
           </array>\n\
           <key>RunAtLoad</key>\n\
           <true/>\n\
           <key>KeepAlive</key>\n\
           <true/>\n\
           <key>StandardOutPath</key>\n\
           <string>{}</string>\n\
           <key>StandardErrorPath</key>\n\
           <string>{}</string>\n\
         </dict>\n\
         </plist>\n",
        xml_escape(&bin_path.display().to_string()),
        xml_escape(listen),
        xml_escape(&data_dir.display().to_string()),
        xml_escape(&log_dir.join("sophie.out.log").display().to_string()),
        xml_escape(&log_dir.join("sophie.err.log").display().to_string()),
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn install_service(
    listen: &str,
    data_dir: &Path,
    force: bool,
    dry_run: bool,
) -> Result<ServiceActionReport, String> {
    let Some(home) = home_dir() else {
        return Err("cannot determine home directory for service installation".to_string());
    };
    let Some((manager, unit_path)) = unit_file_path_for_home(&home) else {
        return Ok(ServiceActionReport {
            manager: "unsupported".to_string(),
            unit_path: None,
            action: "skipped".to_string(),
            changed: false,
            message: "No user service manager supported on this OS; sophie will auto-start on demand or you can run `sophie serve`.".to_string(),
        });
    };

    let already_exists = unit_path.is_file();
    if already_exists && !force {
        let status = service_status();
        if status.active || dry_run {
            return Ok(ServiceActionReport {
                manager: manager.to_string(),
                unit_path: Some(unit_path.display().to_string()),
                action: "already_installed".to_string(),
                changed: false,
                message: format!(
                    "{manager} service already installed at `{}` (untouched; pass `--force` to overwrite)",
                    unit_path.display()
                ),
            });
        }
        // Unit exists but is stopped: start it without modifying the user's unit file.
        enable_and_start(manager, &unit_path)?;
        return Ok(ServiceActionReport {
            manager: manager.to_string(),
            unit_path: Some(unit_path.display().to_string()),
            action: "started".to_string(),
            changed: true,
            message: format!(
                "started existing {manager} service at `{}` (unit file untouched)",
                unit_path.display()
            ),
        });
    }

    let bin = resolve_sophie_binary();
    let contents = if manager == "systemd-user" {
        render_systemd_unit(&bin, listen, data_dir)
    } else {
        render_launchd_plist(&bin, listen, data_dir)
    };

    if dry_run {
        return Ok(ServiceActionReport {
            manager: manager.to_string(),
            unit_path: Some(unit_path.display().to_string()),
            action: if already_exists {
                "would_overwrite".to_string()
            } else {
                "would_install".to_string()
            },
            changed: true,
            message: format!(
                "[dry-run] would write {manager} unit at `{}` using `{}`",
                unit_path.display(),
                bin.display()
            ),
        });
    }

    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating `{}`: {e}", parent.display()))?;
    }
    if manager == "launchd" {
        let _ = std::fs::create_dir_all(data_dir.join("logs"));
    }
    std::fs::write(&unit_path, contents)
        .map_err(|e| format!("failed writing `{}`: {e}", unit_path.display()))?;

    enable_and_start(manager, &unit_path)?;

    Ok(ServiceActionReport {
        manager: manager.to_string(),
        unit_path: Some(unit_path.display().to_string()),
        action: if already_exists {
            "reinstalled".to_string()
        } else {
            "installed".to_string()
        },
        changed: true,
        message: format!(
            "installed and started {manager} service at `{}`",
            unit_path.display()
        ),
    })
}

fn enable_and_start(manager: &str, unit_path: &Path) -> Result<(), String> {
    if manager == "systemd-user" {
        run_cmd("systemctl", &["--user", "daemon-reload"])?;
        run_cmd("systemctl", &["--user", "enable", SYSTEMD_UNIT_NAME])?;
        run_cmd("systemctl", &["--user", "restart", SYSTEMD_UNIT_NAME])?;
        Ok(())
    } else if manager == "launchd" {
        let p = unit_path.to_string_lossy().to_string();
        let _ = Command::new("launchctl").args(["unload", &p]).status();
        run_cmd("launchctl", &["load", "-w", &p])?;
        Ok(())
    } else {
        Ok(())
    }
}

pub fn uninstall_service(dry_run: bool) -> Result<ServiceActionReport, String> {
    let Some(home) = home_dir() else {
        return Err("cannot determine home directory".to_string());
    };
    let Some((manager, unit_path)) = unit_file_path_for_home(&home) else {
        return Ok(ServiceActionReport {
            manager: "unsupported".to_string(),
            unit_path: None,
            action: "skipped".to_string(),
            changed: false,
            message: "No user service manager supported on this OS.".to_string(),
        });
    };

    if !unit_path.is_file() {
        return Ok(ServiceActionReport {
            manager: manager.to_string(),
            unit_path: Some(unit_path.display().to_string()),
            action: "not_installed".to_string(),
            changed: false,
            message: format!("{manager} service is not installed"),
        });
    }

    if dry_run {
        return Ok(ServiceActionReport {
            manager: manager.to_string(),
            unit_path: Some(unit_path.display().to_string()),
            action: "would_uninstall".to_string(),
            changed: true,
            message: format!(
                "[dry-run] would disable and remove `{}`",
                unit_path.display()
            ),
        });
    }

    if manager == "systemd-user" {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", SYSTEMD_UNIT_NAME])
            .status();
        let _ = std::fs::remove_file(&unit_path);
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
    } else if manager == "launchd" {
        let p = unit_path.to_string_lossy().to_string();
        let _ = Command::new("launchctl").args(["unload", "-w", &p]).status();
        let _ = std::fs::remove_file(&unit_path);
    }

    Ok(ServiceActionReport {
        manager: manager.to_string(),
        unit_path: Some(unit_path.display().to_string()),
        action: "uninstalled".to_string(),
        changed: true,
        message: format!("removed {manager} service at `{}`", unit_path.display()),
    })
}

pub fn restart_service() -> Result<ServiceActionReport, String> {
    let Some(home) = home_dir() else {
        return Err("cannot determine home directory".to_string());
    };
    let Some((manager, unit_path)) = unit_file_path_for_home(&home) else {
        return Ok(ServiceActionReport {
            manager: "unsupported".to_string(),
            unit_path: None,
            action: "skipped".to_string(),
            changed: false,
            message: "No user service manager supported on this OS.".to_string(),
        });
    };
    if !unit_path.is_file() {
        return Err(format!(
            "{manager} service is not installed at `{}` (run `sophie service install` or `sophie init`)",
            unit_path.display()
        ));
    }

    if manager == "systemd-user" {
        run_cmd("systemctl", &["--user", "restart", SYSTEMD_UNIT_NAME])?;
    } else if manager == "launchd" {
        let p = unit_path.to_string_lossy().to_string();
        let _ = Command::new("launchctl").args(["unload", &p]).status();
        run_cmd("launchctl", &["load", "-w", &p])?;
    }

    Ok(ServiceActionReport {
        manager: manager.to_string(),
        unit_path: Some(unit_path.display().to_string()),
        action: "restarted".to_string(),
        changed: true,
        message: format!("restarted {manager} service"),
    })
}

/// Restarts the user service if installed; returns `Ok(true)` if restarted, `Ok(false)` if not installed.
pub fn restart_if_installed() -> Result<bool, String> {
    let Some(home) = home_dir() else {
        return Ok(false);
    };
    let Some((_, unit_path)) = unit_file_path_for_home(&home) else {
        return Ok(false);
    };
    if !unit_path.is_file() {
        return Ok(false);
    }
    restart_service()?;
    Ok(true)
}

pub fn service_status() -> ServiceStatus {
    let Some(home) = home_dir() else {
        return ServiceStatus {
            manager: "unknown".to_string(),
            supported: false,
            unit_path: None,
            installed: false,
            active: false,
            enabled: false,
            detail: "home directory unavailable".to_string(),
        };
    };
    let Some((manager, unit_path)) = unit_file_path_for_home(&home) else {
        return ServiceStatus {
            manager: "unsupported".to_string(),
            supported: false,
            unit_path: None,
            installed: false,
            active: false,
            enabled: false,
            detail: "user service management is supported on Linux (systemd) and macOS (launchd)"
                .to_string(),
        };
    };
    let installed = unit_path.is_file();
    if manager == "systemd-user" {
        let active = Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", SYSTEMD_UNIT_NAME])
            .status()
            .is_ok_and(|s| s.success());
        let enabled = Command::new("systemctl")
            .args(["--user", "is-enabled", "--quiet", SYSTEMD_UNIT_NAME])
            .status()
            .is_ok_and(|s| s.success());
        let detail = if !installed {
            "not installed".to_string()
        } else if active {
            "active (running)".to_string()
        } else {
            "installed (inactive)".to_string()
        };
        ServiceStatus {
            manager: manager.to_string(),
            supported: true,
            unit_path: Some(unit_path.display().to_string()),
            installed,
            active,
            enabled,
            detail,
        }
    } else {
        let active = Command::new("launchctl")
            .args(["list", LAUNCHD_LABEL])
            .output()
            .is_ok_and(|o| o.status.success());
        let detail = if !installed {
            "not installed".to_string()
        } else if active {
            "loaded".to_string()
        } else {
            "installed (not loaded)".to_string()
        };
        ServiceStatus {
            manager: manager.to_string(),
            supported: true,
            unit_path: Some(unit_path.display().to_string()),
            installed,
            active,
            enabled: installed,
            detail,
        }
    }
}

fn run_cmd(prog: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("failed executing `{prog}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`{prog} {}` failed ({}): {}",
            args.join(" "),
            out.status,
            stderr.trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_systemd_and_launchd_units() {
        let bin = Path::new("/home/dev/.local/bin/sophie");
        let data = Path::new("/home/dev/.local/share/sophie");
        let unit = render_systemd_unit(bin, "127.0.0.1:47291", data);
        assert!(unit.contains("ExecStart=/home/dev/.local/bin/sophie serve --listen 127.0.0.1:47291 --data-dir /home/dev/.local/share/sophie"));
        assert!(unit.contains("WantedBy=default.target"));

        let plist = render_launchd_plist(bin, "127.0.0.1:47291", data);
        assert!(plist.contains("<string>dev.sophie.server</string>"));
        assert!(plist.contains("<string>/home/dev/.local/bin/sophie</string>"));
    }
}
