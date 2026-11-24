use anyhow::Result;
#[cfg(target_os = "linux")]
use libc::{rlimit, setrlimit, RLIMIT_CPU};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::{collections::HashMap, fs::File};
use tracing::{error, info, warn};

/// Writes the submitted source files under `dir_path`.
///
/// Files under `target/` are skipped: verification reads build artifacts from there, so a
/// submitted `target/` could plant artifacts that Scarb never built. Paths that are absolute or
/// contain `..` are rejected, as they would write outside `dir_path`.
pub fn create_files_from_map(source_code: &HashMap<String, String>, dir_path: &Path) -> Result<()> {
    for (path, content) in source_code {
        let relative_path = Path::new(path);
        if !relative_path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err(anyhow::anyhow!("Invalid source file path: {}", path));
        }
        if relative_path
            .components()
            .find(|c| matches!(c, Component::Normal(_)))
            .is_some_and(|c| c.as_os_str() == "target")
        {
            warn!("Skipping submitted build artifact: {}", path);
            continue;
        }

        let full_path = dir_path.join(relative_path);

        if let Some(dir) = full_path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = File::create(&full_path)?;
        file.write_all(content.as_bytes())?;
    }
    Ok(())
}
pub fn read_file(file_path: &PathBuf) -> Result<String> {
    fs::read_to_string(file_path).map_err(|e| {
        let error_message = format!("Failed to read file {:?}: {:?}", file_path, e);
        error!("{}", error_message);
        anyhow::anyhow!(error_message)
    })
}

pub fn deserialize_json<T: serde::de::DeserializeOwned>(
    json_str: &str,
    context: &str,
) -> Result<T> {
    serde_json::from_str(json_str).map_err(|e| {
        let error_message = format!("Failed to deserialize {}: {:?}", context, e);
        error!("{}", error_message);
        anyhow::anyhow!(error_message)
    })
}

pub fn create_temp_directory(verification_id: String) -> Result<PathBuf> {
    let tmp_dir = PathBuf::from("tmp/verification").join(&verification_id);
    fs::create_dir_all(&tmp_dir)?;
    Ok(tmp_dir)
}

// Failed verifications data for further investigation.
// There is no auto removal from this location.
pub fn move_failed_verification_to_failed_tmp(tmp_dir: &PathBuf) -> Result<()> {
    let failed_tmp_dir = PathBuf::from("tmp/failed-verification");

    if !failed_tmp_dir.exists() {
        fs::create_dir_all(&failed_tmp_dir)?;
    }

    let dir_name = tmp_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Cannot get directory name from {:?}", tmp_dir))?;
    let dest = failed_tmp_dir.join(dir_name);

    info!(
        "Moving failed verification {} to {}",
        tmp_dir.display(),
        dest.display(),
    );

    fs::rename(tmp_dir, &dest)
        .map_err(|e| anyhow::anyhow!("rename {:?} -> {:?} failed: {}", tmp_dir, dest, e))?;

    Ok(())
}

pub fn remove_walnut_debug_from_scarb(source_code: &mut HashMap<String, String>) {
    if let Some(scarb_toml_contents) = source_code.get("Scarb.toml") {
        if let Ok(mut scarb_toml_parsed) = scarb_toml_contents.parse::<toml::Value>() {
            if let Some(profile_table) = scarb_toml_parsed
                .get_mut("profile")
                .and_then(toml::Value::as_table_mut)
            {
                profile_table.remove("walnut-debug");
                match toml::to_string(&scarb_toml_parsed) {
                    Ok(updated_scarb_config) => {
                        source_code.insert("Scarb.toml".to_string(), updated_scarb_config);
                    }
                    Err(e) => {
                        error!("Failed to serialize and update Scarb.toml: {}", e);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn set_limit_linux(cpu_limit: u64) -> std::io::Result<()> {
    let cpu_limit_struct = rlimit {
        rlim_cur: cpu_limit,
        rlim_max: cpu_limit,
    };

    // Set RLIMIT_CPU to limit CPU time (seconds) the process can use
    let cpu_result = unsafe { setrlimit(RLIMIT_CPU, &cpu_limit_struct) };
    if cpu_result != 0 {
        return Err(std::io::Error::other(
            "Linux setrlimit (RLIMIT_CPU) failed".to_string(),
        ));
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn set_limit_macos(_cpu_limit: u64) -> std::io::Result<()> {
    // No memory or CPU limits set on macOS
    Ok(())
}

pub fn set_limits(cpu_limit: u64) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    return set_limit_linux(cpu_limit);

    #[cfg(target_os = "macos")]
    return set_limit_macos(cpu_limit);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(files: &[(&str, &str)]) -> (PathBuf, Result<()>) {
        let dir = std::env::temp_dir().join(format!("create-files-{}", uuid::Uuid::new_v4()));
        let map = files
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect();
        let result = create_files_from_map(&map, &dir);
        (dir, result)
    }

    #[test]
    fn skips_submitted_target_dir() {
        let (dir, result) = write(&[
            ("Scarb.toml", "[package]"),
            ("src/lib.cairo", ""),
            ("target/release/x.starknet_artifacts.json", "{}"),
            ("./target/dev/y.json", "{}"),
        ]);
        result.unwrap();
        assert!(dir.join("src/lib.cairo").exists());
        assert!(!dir.join("target").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keeps_nested_target_dirs() {
        let (dir, result) = write(&[("src/target/lib.cairo", "")]);
        result.unwrap();
        assert!(dir.join("src/target/lib.cairo").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_paths_escaping_dir() {
        for path in ["../evil", "src/../../evil", "/tmp/evil"] {
            let (dir, result) = write(&[(path, "")]);
            assert!(result.is_err(), "{path} should be rejected");
            let _ = fs::remove_dir_all(dir);
        }
    }
}
