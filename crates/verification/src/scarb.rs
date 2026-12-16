use crate::artifacts::{read_new_cairo_version_artifacts, read_old_cairo_version_artifacts};
use crate::binary_names::Tool;
use crate::manifest::Manifest;
use crate::utils::set_limits;

use anyhow::Result;
use cairo_lang_starknet_classes::contract_class::ContractClass;
use semver::Version;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{env, fs};
use tokio::process::Command;
use tracing::{error, info, warn};
use walnut_shared::tuple_to_version_string;

fn supported_old_cairo_versions() -> Vec<Version> {
    vec![
        Version::parse("2.6.3").unwrap(),
        Version::parse("2.6.4").unwrap(),
        Version::parse("2.7.0").unwrap(),
    ]
}

fn supported_old_dojo_versions() -> Vec<Version> {
    vec![
        Version::parse("1.0.1").unwrap(),
        Version::parse("1.0.12").unwrap(),
    ]
}

fn minimum_supported_new_cairo_version() -> Version {
    Version::parse("2.8.2").unwrap()
}

fn minimum_supported_new_dojo_version() -> Version {
    Version::parse("1.1.0").unwrap()
}

/// Per-process CPU-time limit (seconds) for build processes, from `BUILD_CPU_LIMIT` (default 600s).
fn build_cpu_limit_secs() -> Result<u64> {
    Ok(std::env::var("BUILD_CPU_LIMIT")
        .unwrap_or("600".to_string())
        .parse::<u64>()?)
}

/// Returns the default build timeout read from `BUILD_TIMEOUT_SECS` env var (default 300s).
/// Pass the result to `build_with_scarb_for_profile` / `compile_with_scarb_for_profile`.
/// Use `None` to skip the tokio timeout (background retries rely on OS CPU limit only).
///
/// The timeout must stay below `BUILD_CPU_LIMIT`: only a timeout is retried in the background
/// (without a wall-clock deadline), whereas a build killed by the CPU limit fails for good.
/// CPU time accrues across all of a build's threads, so with equal limits a parallel build is
/// killed by the CPU limit before the timeout can fire.
pub fn default_build_timeout() -> Option<Duration> {
    let secs: u64 = std::env::var("BUILD_TIMEOUT_SECS")
        .unwrap_or("300".to_string())
        .parse()
        .unwrap_or(300);
    static WARN_ONCE: std::sync::Once = std::sync::Once::new();
    WARN_ONCE.call_once(|| {
        if let Ok(cpu_limit) = build_cpu_limit_secs() {
            if secs >= cpu_limit {
                warn!(
                    "BUILD_TIMEOUT_SECS ({}) is not below BUILD_CPU_LIMIT ({}): builds will hit \
                     the CPU limit before timing out and won't be retried in the background",
                    secs, cpu_limit
                );
            }
        }
    });
    Some(Duration::from_secs(secs))
}

/// Overall time budget for Voyager compilations, read from `VOYAGER_COMPILATION_TIMEOUT_SECS`
/// (default 540s).
///
/// A debug-transaction request waits for every Voyager class it needs to compile, and the load
/// balancer cuts it off after 600s. Per-build timeouts alone don't bound that: one class runs up
/// to three builds (release, dev, inline), and a request may compile several classes in turn.
/// So the request takes one deadline when it starts and all of its compilations share it. Keep
/// this below the load balancer timeout, leaving room for the work around the compilations.
fn compilation_budget() -> Duration {
    let secs: u64 = std::env::var("VOYAGER_COMPILATION_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(540);
    Duration::from_secs(secs)
}

/// Deadline for all builds that share a compilation budget, starting now: every compilation of
/// one request, or one background pre-compilation. None when `build_timeout` is None
/// (background retries), which run without any deadline.
pub fn compilation_deadline(build_timeout: Option<Duration>) -> Option<Instant> {
    build_timeout.map(|_| Instant::now() + compilation_budget())
}

/// The timeout for the next build: `build_timeout`, shortened to what is left until `deadline`.
/// Once the deadline has passed this is zero, so the build fails right away with a timeout
/// error, which callers retry in the background.
pub fn build_timeout_within(
    build_timeout: Option<Duration>,
    deadline: Option<Instant>,
) -> Option<Duration> {
    match (build_timeout, deadline) {
        (Some(timeout), Some(deadline)) => {
            Some(timeout.min(deadline.saturating_duration_since(Instant::now())))
        }
        (timeout, _) => timeout,
    }
}

/// True if this error is the tokio timeout raised by `run_project_build_for_profile`.
/// Centralized so callers don't string-match on the message.
pub fn is_build_timeout_error(e: &anyhow::Error) -> bool {
    e.to_string().contains("Build timed out after")
}

/// `build_timeout`: `Some(d)` wraps with `tokio::time::timeout`; `None` waits without a deadline
/// (the OS-level CPU limit from `BUILD_CPU_LIMIT` still applies).
///
/// `workspace` passes `--workspace` so every member is built, not just the root package — the
/// contract may live in a member. Scarb only; `sozo` has no such flag.
async fn run_project_build_for_profile(
    tmp_dir: &PathBuf,
    path: &str,
    profile: &str,
    build_timeout: Option<Duration>,
    workspace: bool,
) -> Result<()> {
    if build_timeout.is_some_and(|t| t.is_zero()) {
        // The compilation deadline has already passed (see `build_timeout_within`).
        return Err(anyhow::anyhow!("Build timed out after 0s"));
    }

    let cpu_limit = build_cpu_limit_secs()?;

    let absolute_path = fs::canonicalize(path).map_err(|e| {
        let binary = path
            .split("binaries/")
            .nth(1)
            .unwrap_or("unknown component");
        error!("{}", e);
        anyhow::anyhow!("Cannot find {} for verification", binary)
    })?;

    let mut cmd = Command::new(&absolute_path);
    cmd.current_dir(tmp_dir)
        .arg("--profile")
        .arg(profile)
        .arg("build")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if workspace {
        cmd.arg("--workspace");
    }

    unsafe {
        cmd.pre_exec(move || {
            set_limits(cpu_limit)
                .map_err(|e| std::io::Error::other(format!("Failed to set resource limits: {}", e)))
        });
    }

    let build_start = std::time::Instant::now();
    let child = cmd.spawn()?;

    let wait_result = if let Some(timeout_duration) = build_timeout {
        match tokio::time::timeout(timeout_duration, child.wait_with_output()).await {
            Ok(inner) => inner,
            Err(_) => {
                return Err(anyhow::anyhow!(
                    "Build timed out after {}s",
                    timeout_duration.as_secs()
                ));
            }
        }
    } else {
        child.wait_with_output().await
    };

    match wait_result {
        Ok(output) => {
            let duration = build_start.elapsed();
            if output.status.success() {
                info!(
                    "Build completed successfully in {:.2}s with command: {:?} --profile {} build on {:?} ",
                    duration.as_secs_f64(),
                    absolute_path.display(),
                    profile,
                    tmp_dir
                );
                Ok(())
            } else {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let combined = format!("{}{}", stdout, stderr);
                error!(
                    "Build failed after {:.2}s with command: {:?} --profile {} build on {:?}. Status: {:?}\nOutput: {}",
                    duration.as_secs_f64(),
                    absolute_path.display(),
                    profile,
                    tmp_dir,
                    output.status,
                    combined
                );
                Err(anyhow::anyhow!("Project build failed: {}", combined))
            }
        }
        Err(e) => Err(anyhow::anyhow!("Failed to wait for process: {:?}", e)),
    }
}

/// Builds a project at a given path and with given profile using Scarb for Cairo version pre 2.8.0.
///
/// # Returns
///
/// A `Result` containing a vector of tuples with `ContractClass` and `Path`(to file that contain cairo locations) and a class hash (`String`)
/// if successful, or an error if the build fails.
pub async fn compile_with_scarb_for_profile(
    manifest: &Manifest,
    starknet_version: (u32, u32, u32),
    tmp_dir: &PathBuf,
    profile: &str,
    build_timeout: Option<Duration>,
) -> Result<Vec<(String, ContractClass, PathBuf)>> {
    if !is_cairo_version_supported(starknet_version) {
        return Err(anyhow::anyhow!(
            "Unsupported Cairo version {}. Contact us if you need support for a different version: https://t.me/walnuthq",
            tuple_to_version_string(starknet_version)
        ));
    }

    let binaries_save_directory_path =
        std::env::var("BINARIES_SAVE_DIRECTORY_PATH").unwrap_or("".to_string());
    let scarb_path = Tool::Scarb.binary_path(
        &binaries_save_directory_path,
        tuple_to_version_string(starknet_version),
    );

    run_project_build_for_profile(tmp_dir, &scarb_path, profile, build_timeout, true).await?;

    read_old_cairo_version_artifacts(tmp_dir, &manifest.package_name, profile)
}

/// Builds a project at a given path and with given profile using Scarb for Cairo version 2.8.0 or newer.
///
/// # Returns
///
/// A `Result` containing a vector of tuples with `ContractClass` and a class hash (`String`)
/// if successful, or an error if the build fails.
pub async fn build_with_scarb_for_profile(
    manifest: &Manifest,
    tmp_dir: &PathBuf,
    profile: &str,
    build_timeout: Option<Duration>,
) -> Result<Vec<(String, ContractClass)>> {
    if !is_new_cairo_version_supported(manifest.cairo_version) {
        error!(
            "Unsupported cairo version {}",
            tuple_to_version_string(manifest.cairo_version)
        );
        return Err(anyhow::anyhow!(
            "Unsupported Cairo version {}. Contact us if you need support for a different version: https://t.me/walnuthq",
            tuple_to_version_string(manifest.cairo_version)
        ));
    }

    if let Some(dojo_version) = &manifest.dojo_version {
        if !is_dojo_version_supported(dojo_version) {
            return Err(anyhow::anyhow!(
                "Unsupported Dojo version {}.",
                dojo_version
            ));
        }
        let binaries_save_directory_path =
            env::var("BINARIES_SAVE_DIRECTORY_PATH").unwrap_or("".to_string());
        let sozo_path = Tool::Sozo.binary_path(&binaries_save_directory_path, dojo_version);
        run_project_build_for_profile(tmp_dir, &sozo_path, profile, build_timeout, false).await?;
    } else {
        let binaries_save_directory_path =
            env::var("BINARIES_SAVE_DIRECTORY_PATH").unwrap_or("".to_string());
        let scarb_path = Tool::Scarb.binary_path(
            &binaries_save_directory_path,
            tuple_to_version_string(manifest.cairo_version),
        );
        run_project_build_for_profile(tmp_dir, &scarb_path, profile, build_timeout, true).await?;
    }
    read_new_cairo_version_artifacts(tmp_dir, &manifest.package_name, profile)
}

pub fn is_cairo_version_supported(version: (u32, u32, u32)) -> bool {
    is_old_cairo_version_supported(version) || is_new_cairo_version_supported(version)
}

pub fn is_old_cairo_version_supported(version: (u32, u32, u32)) -> bool {
    is_old_version_supported(
        tuple_to_version_string(version).as_str(),
        &supported_old_cairo_versions(),
        "cairo",
    )
}

pub fn is_new_cairo_version_supported(version: (u32, u32, u32)) -> bool {
    is_new_version_supported(
        tuple_to_version_string(version).as_str(),
        minimum_supported_new_cairo_version(),
        "cairo",
    )
}

pub fn is_dojo_version_supported(version: &str) -> bool {
    is_old_dojo_version_supported(version) || is_new_dojo_version_supported(version)
}

pub fn is_old_dojo_version_supported(version: &str) -> bool {
    is_old_version_supported(version, &supported_old_dojo_versions(), "dojo")
}

pub fn is_new_dojo_version_supported(version: &str) -> bool {
    is_new_version_supported(version, minimum_supported_new_dojo_version(), "dojo")
}

fn is_old_version_supported(
    version: &str,
    supported_old_versions: &[Version],
    tool_name: &str,
) -> bool {
    let version_stripped = version.strip_prefix('v').unwrap_or(version);
    match Version::parse(version_stripped) {
        Ok(ver) => supported_old_versions.contains(&ver),
        Err(_) => {
            error!(
                "Invalid {} version on support check: {}",
                tool_name, version
            );
            false
        }
    }
}

fn is_new_version_supported(
    version: &str,
    minimum_supported_version: Version,
    tool_name: &str,
) -> bool {
    let version_stripped = version.strip_prefix('v').unwrap_or(version);
    match Version::parse(version_stripped) {
        Ok(ver) => ver >= minimum_supported_version,
        Err(_) => {
            error!(
                "Invalid {} version on support check: {}",
                tool_name, version
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_timeout_is_capped_by_deadline() {
        let timeout = Some(Duration::from_secs(300));

        assert_eq!(build_timeout_within(timeout, None), timeout);
        assert_eq!(build_timeout_within(None, Some(Instant::now())), None);

        let far = Some(Instant::now() + Duration::from_secs(1000));
        assert_eq!(build_timeout_within(timeout, far), timeout);

        let near = Some(Instant::now() + Duration::from_secs(100));
        let capped = build_timeout_within(timeout, near).unwrap();
        assert!(capped <= Duration::from_secs(100) && capped > Duration::from_secs(90));

        let passed = Some(Instant::now() - Duration::from_secs(1));
        assert_eq!(build_timeout_within(timeout, passed), Some(Duration::ZERO));
    }
}
