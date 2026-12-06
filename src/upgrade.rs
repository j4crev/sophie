use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use bebox_runtime::{HyperOutbound, HttpsClient};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};

use crate::service;

pub const DEFAULT_GITHUB_REPO: &str = "j4crev/sophie";

#[derive(Debug, Clone)]
pub struct UpgradeOptions {
    pub version: Option<String>,
    pub install_dir: Option<PathBuf>,
    pub check: bool,
    pub from_source: bool,
    pub verify: Option<String>,
    pub force: bool,
    pub restart_service: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeDecision {
    AlreadyUpToDate {
        current_tag: String,
        target_tag: String,
    },
    CurrentIsNewer {
        current_tag: String,
        latest_tag: String,
    },
    Proceed {
        current_tag: String,
        target_tag: String,
    },
}

fn github_repo() -> String {
    std::env::var("SOPHIE_GITHUB_REPO")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string())
}

pub fn resolve_upgrade_install_dir(
    explicit: Option<PathBuf>,
    env_dir: Option<String>,
    current_exe: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir);
    }
    if let Some(dir) = env_dir.filter(|s| !s.trim().is_empty()) {
        return Some(PathBuf::from(dir));
    }
    current_exe
        .and_then(|p| p.parent().map(PathBuf::from))
        .filter(|dir| !dir.as_os_str().is_empty() && !is_cargo_target_dir(dir))
}

fn is_cargo_target_dir(dir: &Path) -> bool {
    let s = dir.to_string_lossy().replace('\\', "/");
    s.ends_with("/target/debug")
        || s.ends_with("/target/release")
        || s.ends_with("/target/dist")
        || s.contains("/target/debug/")
        || s.contains("/target/release/")
        || s.contains("/target/dist/")
}

pub fn normalize_release_tag(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
    {
        format!("v{rest}")
    } else {
        format!("v{trimmed}")
    }
}

pub fn parse_semver_tag(tag: &str) -> Option<(u64, u64, u64, Option<&str>)> {
    let stripped = tag
        .trim()
        .strip_prefix('v')
        .or_else(|| tag.trim().strip_prefix('V'))
        .unwrap_or(tag.trim());
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p)),
        _ => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, pre))
}

pub fn cmp_semver_tags(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let (ma, mia, pa, pre_a) = parse_semver_tag(a)?;
    let (mb, mib, pb, pre_b) = parse_semver_tag(b)?;
    let core_ord = (ma, mia, pa).cmp(&(mb, mib, pb));
    if core_ord != std::cmp::Ordering::Equal {
        return Some(core_ord);
    }
    Some(match (pre_a, pre_b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(pa), Some(pb)) => pa.cmp(pb),
    })
}

pub fn decide_upgrade(
    current_ver: &str,
    target_tag: &str,
    explicit_version: bool,
    force: bool,
) -> UpgradeDecision {
    let current_tag = normalize_release_tag(current_ver);
    let target_tag = normalize_release_tag(target_tag);
    if !force {
        if current_tag == target_tag {
            return UpgradeDecision::AlreadyUpToDate {
                current_tag,
                target_tag,
            };
        }
        if !explicit_version
            && cmp_semver_tags(&current_tag, &target_tag) == Some(std::cmp::Ordering::Greater)
        {
            return UpgradeDecision::CurrentIsNewer {
                current_tag,
                latest_tag: target_tag,
            };
        }
    }
    UpgradeDecision::Proceed {
        current_tag,
        target_tag,
    }
}

pub fn extract_release_tag_from_location(location: &str) -> Option<String> {
    let (_, tag) = location.rsplit_once("/tag/")?;
    let clean = tag.split(['?', '#']).next()?.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

async fn fetch_latest_release_tag(
    client: &HttpsClient,
    latest_url: &str,
    user_agent: &str,
) -> Result<String, String> {
    let req = http::Request::builder()
        .method(http::Method::HEAD)
        .uri(latest_url)
        .header("user-agent", user_agent)
        .body(Full::new(Bytes::new()))
        .map_err(|e| format!("error building release check request: {e}"))?;
    let resp = client
        .request(req)
        .await
        .map_err(|e| format!("failed checking latest GitHub release: {e}"))?;
    let loc = resp
        .headers()
        .get(http::header::LOCATION)
        .and_then(|v| v.to_str().ok());
    loc.and_then(extract_release_tag_from_location)
        .ok_or_else(|| {
            format!(
                "could not determine latest release from {latest_url} (HTTP {}; no published release yet?)",
                resp.status().as_u16()
            )
        })
}

pub async fn run_upgrade(opts: UpgradeOptions) -> Result<(), String> {
    let current_ver = env!("CARGO_PKG_VERSION");
    let user_agent = format!("sophie/{current_ver}");
    let repo = github_repo();
    let git_url = format!("https://github.com/{repo}");
    let latest_url = format!("{git_url}/releases/latest");
    let install_script_url =
        format!("https://raw.githubusercontent.com/{repo}/main/install.sh");

    let version = opts.version.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("latest") {
            None
        } else {
            Some(trimmed.to_string())
        }
    });

    let outbound = HyperOutbound::new(tokio::runtime::Handle::current());
    let client = outbound.client().clone();

    if opts.check {
        let latest_tag = fetch_latest_release_tag(&client, &latest_url, &user_agent).await?;
        match decide_upgrade(current_ver, &latest_tag, false, false) {
            UpgradeDecision::AlreadyUpToDate { current_tag, .. } => {
                println!("sophie {current_tag} is already up to date ({git_url}).");
            }
            UpgradeDecision::CurrentIsNewer {
                current_tag,
                latest_tag,
            } => {
                println!(
                    "sophie {current_tag} is newer than the latest published release ({latest_tag})."
                );
            }
            UpgradeDecision::Proceed {
                current_tag,
                target_tag,
            } => {
                println!(
                    "sophie update available: {current_tag} -> {target_tag}\nRun `sophie upgrade` to install from GitHub ({git_url})."
                );
            }
        }
        return Ok(());
    }

    if opts.from_source {
        if let Some(ref tag) = version
            && let UpgradeDecision::AlreadyUpToDate { current_tag, .. } =
                decide_upgrade(current_ver, tag, true, opts.force)
        {
            println!("sophie {current_tag} is already installed (use --force to reinstall).");
            return Ok(());
        }
        let mut cmd = Command::new("cargo");
        cmd.args(["install", "--git", &git_url, "sophie", "--force"]);
        if let Some(ref tag) = version {
            cmd.args(["--tag", tag]);
        }
        println!(
            "sophie: upgrading from source ({git_url}{})",
            version
                .as_deref()
                .map(|t| format!(" @ {t}"))
                .unwrap_or_default()
        );
        let status = cmd
            .status()
            .map_err(|e| format!("failed to run `cargo`: {e}"))?;
        if !status.success() {
            return Err(format!("cargo install exited with status {status}"));
        }
        maybe_restart_service(opts.restart_service);
        return Ok(());
    }

    let (resolved_tag, explicit_version) = match version {
        Some(ver) => (normalize_release_tag(&ver), true),
        None => (
            fetch_latest_release_tag(&client, &latest_url, &user_agent).await?,
            false,
        ),
    };

    match decide_upgrade(current_ver, &resolved_tag, explicit_version, opts.force) {
        UpgradeDecision::AlreadyUpToDate { current_tag, .. } => {
            if explicit_version {
                println!("sophie {current_tag} is already installed (use --force to reinstall).");
            } else {
                println!("sophie {current_tag} is already up to date ({git_url}).");
            }
            return Ok(());
        }
        UpgradeDecision::CurrentIsNewer {
            current_tag,
            latest_tag,
        } => {
            println!(
                "sophie {current_tag} is newer than the latest published release ({latest_tag}); skipping upgrade (use --version {latest_tag} or --force to install it)."
            );
            return Ok(());
        }
        UpgradeDecision::Proceed {
            current_tag,
            target_tag,
        } => {
            println!("sophie: upgrading {current_tag} -> {target_tag}");
        }
    }

    let req = http::Request::builder()
        .method(http::Method::GET)
        .uri(&install_script_url)
        .header("user-agent", &user_agent)
        .body(Full::new(Bytes::new()))
        .map_err(|e| format!("error building upgrade request: {e}"))?;
    let resp = client
        .request(req)
        .await
        .map_err(|e| format!("failed downloading installer script from {install_script_url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "failed downloading installer script from {install_script_url}: HTTP {}",
            resp.status().as_u16()
        ));
    }
    let script_bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("failed reading installer script: {e}"))?
        .to_bytes();

    let target_dir = resolve_upgrade_install_dir(
        opts.install_dir,
        std::env::var("SOPHIE_INSTALL_DIR").ok(),
        std::env::current_exe().ok(),
    );

    let mut sh = Command::new("sh");
    sh.arg("-s")
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    sh.env("SOPHIE_VERSION", &resolved_tag);
    sh.env("SOPHIE_GITHUB_REPO", &repo);
    if let Some(ref dir) = target_dir {
        sh.env("SOPHIE_INSTALL_DIR", dir);
    }
    if let Some(ref v) = opts.verify {
        sh.env("SOPHIE_VERIFY", v);
    }

    let mut child = sh
        .spawn()
        .map_err(|e| format!("failed spawning `sh` to run installer: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&script_bytes)
            .map_err(|e| format!("failed streaming installer script to `sh`: {e}"))?;
    }
    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for upgrade installer: {e}"))?;
    if !status.success() {
        return Err(format!("upgrade installer exited with status {status}"));
    }

    maybe_restart_service(opts.restart_service);
    Ok(())
}

fn maybe_restart_service(should_restart: bool) {
    if !should_restart {
        return;
    }
    match service::restart_if_installed() {
        Ok(true) => println!("sophie: restarted background user service"),
        Ok(false) => {}
        Err(e) => eprintln!("warning: upgraded binary, but failed restarting service: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_decision_handles_semver_and_flags() {
        assert_eq!(
            decide_upgrade("0.1.0", "v0.1.0", false, false),
            UpgradeDecision::AlreadyUpToDate {
                current_tag: "v0.1.0".to_string(),
                target_tag: "v0.1.0".to_string(),
            }
        );
        assert_eq!(
            decide_upgrade("0.2.0", "v0.1.0", false, false),
            UpgradeDecision::CurrentIsNewer {
                current_tag: "v0.2.0".to_string(),
                latest_tag: "v0.1.0".to_string(),
            }
        );
        assert_eq!(
            decide_upgrade("0.1.0", "v0.2.0", false, false),
            UpgradeDecision::Proceed {
                current_tag: "v0.1.0".to_string(),
                target_tag: "v0.2.0".to_string(),
            }
        );
        assert_eq!(
            decide_upgrade("0.1.0", "v0.1.0", false, true),
            UpgradeDecision::Proceed {
                current_tag: "v0.1.0".to_string(),
                target_tag: "v0.1.0".to_string(),
            }
        );
    }

    #[test]
    fn resolves_install_dir_avoiding_cargo_target() {
        assert_eq!(
            resolve_upgrade_install_dir(
                Some(PathBuf::from("/opt/bin")),
                None,
                Some(PathBuf::from("/home/dev/.local/bin/sophie"))
            ),
            Some(PathBuf::from("/opt/bin"))
        );
        assert_eq!(
            resolve_upgrade_install_dir(
                None,
                None,
                Some(PathBuf::from("/home/dev/code/sophie/target/dist/sophie"))
            ),
            None
        );
        assert_eq!(
            resolve_upgrade_install_dir(
                None,
                None,
                Some(PathBuf::from("/home/dev/.local/bin/sophie"))
            ),
            Some(PathBuf::from("/home/dev/.local/bin"))
        );
    }

    #[test]
    fn extracts_release_tag_from_redirect() {
        assert_eq!(
            extract_release_tag_from_location("https://github.com/j4crev/sophie/releases/tag/v0.2.0"),
            Some("v0.2.0".to_string())
        );
    }
}
