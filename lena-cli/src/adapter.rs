//! Unified Adapter Management, Binary Resolution & Version-Drift Detection.

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tracing::{info, warn};

const KNOWN_ADAPTERS: &[&str] = &[
    "lena-adapter-rust",
    "lena-adapter-go",
    "lena-adapter-clojure",
    "lena-adapter-treesitter",
];

pub async fn run(action: &str, name: Option<&str>) -> Result<()> {
    match action {
        "list" => list_adapters().await,
        "install" => {
            if let Some(n) = name {
                install_adapter(n).await
            } else {
                anyhow::bail!("Adapter name required. Example: lena adapter install rust");
            }
        }
        _ => anyhow::bail!("Invalid action. Use 'list' or 'install'."),
    }
}

/// Resolves an adapter executable using strict priority:
/// 1. Sibling directory of `std::env::current_exe()` (ensures release builds run release adapters).
/// 2. Workspace `target/debug/` (when running inside the Leña repository).
/// 3. `~/.lena/bin/` (managed installs).
/// 4. `$PATH`.
#[must_use]
pub fn resolve_binary(command_name: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|mut p| p.pop().then_some(p));
    let workspace_root = Path::new("Cargo.toml").exists().then(|| PathBuf::from("."));
    let home_dir = dirs::home_dir();

    resolve_binary_with(
        command_name,
        exe_dir.as_deref(),
        workspace_root.as_deref(),
        home_dir.as_deref(),
        |filename| which::which(filename).ok(),
    )
}

#[must_use]
fn resolve_binary_with<F>(
    command_name: &str,
    exe_dir: Option<&Path>,
    workspace_root: Option<&Path>,
    home_dir: Option<&Path>,
    path_lookup: F,
) -> Option<PathBuf>
where
    F: FnOnce(&str) -> Option<PathBuf>,
{
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    let adapter_filename = if command_name.ends_with(exe_suffix) {
        command_name.to_string()
    } else {
        format!("{command_name}{exe_suffix}")
    };

    // 1. Sibling directory of the running `lena` executable
    if let Some(dir) = exe_dir {
        let sibling_path = dir.join(&adapter_filename);
        if sibling_path.exists() {
            return Some(sibling_path);
        }
    }

    // 2. Local workspace target/debug/ (if running inside the Leña repo)
    if let Some(root) = workspace_root {
        let workspace_bin = root.join("target").join("debug").join(&adapter_filename);
        if workspace_bin.exists() {
            return Some(workspace_bin);
        }
    }

    // 3. ~/.lena/bin/ (Managed installs)
    if let Some(home) = home_dir {
        let managed_bin = home.join(".lena").join("bin").join(&adapter_filename);
        if managed_bin.exists() {
            return Some(managed_bin);
        }
    }

    // 4. $PATH
    path_lookup(&adapter_filename)
}

/// Extracts the trailing semver-like token from `--version` output (handling both
/// `"lena-adapter-rust 0.2.1"` and bare `"0.2.0"` / `"v0.2.1"`).
#[must_use]
pub fn parse_version_token(raw_output: &str) -> Option<String> {
    let first_line = raw_output.lines().next()?.trim();
    if first_line.is_empty() {
        return None;
    }
    let token = first_line.split_whitespace().last()?;
    let trimmed = token.trim_start_matches(['v', 'V']);
    let looks_semver =
        trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) && trimmed.contains('.');
    looks_semver.then(|| trimmed.to_string())
}

/// Compares an adapter's `--version` stdout against `expected_version` and returns a non-blocking
/// warning message if a mismatch is detected.
#[must_use]
pub fn format_version_drift_warning(
    adapter_label: &str,
    expected_version: &str,
    raw_output: &str,
) -> Option<String> {
    let found = parse_version_token(raw_output)?;
    let expected = expected_version.trim_start_matches(['v', 'V']);
    if found == expected {
        None
    } else {
        Some(format!(
            "Adapter '{adapter_label}' version mismatch: installed v{found}, expected v{expected} (run `lena adapter install` to sync)"
        ))
    }
}

/// Queries `<bin> --version` and returns the trimmed stdout if the binary succeeded.
pub async fn get_adapter_version(path: &Path) -> Option<String> {
    match Command::new(path).arg("--version").output().await {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// Checks an adapter binary's `--version` against the current `lena` CLI version and returns a
/// warning message if version drift is detected.
pub async fn check_adapter_version_drift(adapter_label: &str, path: &Path) -> Option<String> {
    let raw = get_adapter_version(path).await?;
    format_version_drift_warning(adapter_label, env!("CARGO_PKG_VERSION"), &raw)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

async fn list_adapters() -> Result<()> {
    let bin_dir = get_bin_dir()?;
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|mut p| p.pop().then_some(p));
    let is_lena_repo = Path::new("Cargo.toml").exists();

    println!("Checking for installed adapters...\n");
    let mut found_any = false;

    for adapter in KNOWN_ADAPTERS {
        let filename = format!("{adapter}{}", std::env::consts::EXE_SUFFIX);
        let mut entries: Vec<(&'static str, PathBuf)> = Vec::new();

        if let Some(ref dir) = exe_dir {
            let p = dir.join(&filename);
            if p.exists() {
                entries.push(("Sibling", p));
            }
        }

        if is_lena_repo {
            let p = PathBuf::from("target").join("debug").join(&filename);
            if p.exists() && !entries.iter().any(|(_, existing)| same_path(existing, &p)) {
                entries.push(("Local Dev", p));
            }
        }

        let managed = bin_dir.join(&filename);
        if managed.exists()
            && !entries
                .iter()
                .any(|(_, existing)| same_path(existing, &managed))
        {
            entries.push(("Managed", managed));
        }

        if let Ok(p) = which::which(&filename)
            && !entries.iter().any(|(_, existing)| same_path(existing, &p))
        {
            entries.push(("System", p));
        }

        if entries.is_empty() {
            continue;
        }
        found_any = true;

        for (idx, (source_label, path)) in entries.iter().enumerate() {
            let raw_version = get_adapter_version(path).await;
            let version_display = raw_version.as_deref().unwrap_or("unknown version");
            println!(
                "- {adapter} ({version_display}) [{source_label}: {}]",
                path.display()
            );

            if let Some(ref raw) = raw_version
                && let Some(msg) =
                    format_version_drift_warning(adapter, env!("CARGO_PKG_VERSION"), raw)
            {
                warn!("  ⚠️  {msg}");
            }

            if idx > 0 {
                let (active_source, active_path) = &entries[0];
                warn!(
                    "  ⚠️  Shadowed by higher-priority [{active_source}: {}].",
                    active_path.display()
                );
            }
        }
    }

    if !found_any {
        println!("No Leña adapters found in ~/.lena/bin/ or $PATH.");
    }

    Ok(())
}

async fn install_adapter(name: &str) -> Result<()> {
    let bin_dir = get_bin_dir()?;
    fs::create_dir_all(&bin_dir)?;

    info!("Installing lena-adapter-{name}...");

    match name {
        "rust" | "clojure" | "treesitter" => {
            let crate_name = format!("lena-adapter-{name}");
            let lena_root = dirs::home_dir().context("No home directory")?.join(".lena");

            let status = Command::new("cargo")
                .arg("install")
                .arg(&crate_name)
                .arg("--root")
                .arg(&lena_root)
                .status()
                .await?;

            if status.success() {
                info!("Successfully installed {crate_name} to ~/.lena/bin/");
            } else {
                anyhow::bail!("Failed to install {crate_name} via Cargo.");
            }
        }
        "go" => {
            let local_main = PathBuf::from("./lena-adapter-go/src/main.go");
            let go_bin_name = format!("lena-adapter-go{}", std::env::consts::EXE_SUFFIX);

            let status = if local_main.exists() {
                info!("Local workspace detected. Building Go adapter from source...");
                Command::new("go")
                    .arg("build")
                    .arg("-o")
                    .arg(bin_dir.join(&go_bin_name))
                    .arg("./src")
                    .current_dir("./lena-adapter-go")
                    .status()
                    .await?
            } else {
                let cli_ver = env!("CARGO_PKG_VERSION");
                let tagged_target =
                    format!("github.com/yeajustmars/lena/lena-adapter-go/src@v{cli_ver}");
                info!(
                    "Remote user mode. Installing Go adapter ({tagged_target}) via Go toolchain..."
                );
                let tagged_status = Command::new("go")
                    .arg("install")
                    .arg(&tagged_target)
                    .env("GOBIN", &bin_dir)
                    .status()
                    .await?;

                if tagged_status.success() {
                    tagged_status
                } else {
                    warn!("Versioned Go tag v{cli_ver} install failed; falling back to @main...");
                    Command::new("go")
                        .arg("install")
                        .arg("github.com/yeajustmars/lena/lena-adapter-go/src@main")
                        .env("GOBIN", &bin_dir)
                        .status()
                        .await?
                }
            };

            if status.success() {
                info!("Successfully installed lena-adapter-go to ~/.lena/bin/");
            } else {
                anyhow::bail!("Failed to install lena-adapter-go.");
            }
        }
        _ => {
            anyhow::bail!("Unknown adapter '{name}'. Available: rust, clojure, treesitter, go");
        }
    }
    Ok(())
}

/// Returns `~/.lena/bin/`.
///
/// # Errors
/// Returns an error if the current user's home directory cannot be determined.
pub fn get_bin_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not determine home directory")?;
    Ok(home.join(".lena").join("bin"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_get_bin_dir() {
        let bin_dir = get_bin_dir().expect("Failed to get bin dir");
        assert!(bin_dir.ends_with(".lena/bin"));
    }

    #[test]
    fn test_managed_adapter_names() {
        let supported = ["rust", "clojure", "treesitter", "go"];
        assert_eq!(supported.len(), 4);
        assert!(supported.contains(&"go"));
        assert!(supported.contains(&"rust"));
    }

    #[test]
    fn test_resolve_binary_precedence_sibling_first() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let exe_dir = root.join("target/release");
        let debug_dir = root.join("target/debug");
        let home_dir = root.join("home");
        let managed_dir = home_dir.join(".lena/bin");
        let path_dir = root.join("usr_bin");

        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&debug_dir).unwrap();
        fs::create_dir_all(&managed_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let bin = format!("lena-adapter-rust{}", std::env::consts::EXE_SUFFIX);
        let sibling_bin = exe_dir.join(&bin);
        let debug_bin = debug_dir.join(&bin);
        let managed_bin = managed_dir.join(&bin);
        let system_bin = path_dir.join(&bin);

        fs::write(&debug_bin, "debug").unwrap();
        fs::write(&managed_bin, "managed").unwrap();
        fs::write(&system_bin, "system").unwrap();

        // Without sibling binary, falls back to workspace target/debug/
        let resolved_debug = resolve_binary_with(
            "lena-adapter-rust",
            Some(&exe_dir),
            Some(root),
            Some(&home_dir),
            |_| Some(system_bin.clone()),
        );
        assert_eq!(resolved_debug, Some(debug_bin.clone()));

        // Once sibling release binary exists, it MUST win over target/debug/ and ~/.lena/bin/
        fs::write(&sibling_bin, "release").unwrap();
        let resolved_sibling = resolve_binary_with(
            "lena-adapter-rust",
            Some(&exe_dir),
            Some(root),
            Some(&home_dir),
            |_| Some(system_bin.clone()),
        );
        assert_eq!(resolved_sibling, Some(sibling_bin));

        // Without sibling or workspace repo, ~/.lena/bin/ wins over $PATH
        let resolved_managed =
            resolve_binary_with("lena-adapter-rust", None, None, Some(&home_dir), |_| {
                Some(system_bin.clone())
            });
        assert_eq!(resolved_managed, Some(managed_bin));

        // Without sibling, workspace, or managed, falls back to $PATH
        let resolved_path = resolve_binary_with("lena-adapter-rust", None, None, None, |_| {
            Some(system_bin.clone())
        });
        assert_eq!(resolved_path, Some(system_bin));
    }

    #[test]
    fn test_version_token_parsing_and_drift_warning() {
        assert_eq!(
            parse_version_token("lena-adapter-rust 0.2.1\n").as_deref(),
            Some("0.2.1")
        );
        assert_eq!(
            parse_version_token("lena-adapter-go v0.2.1").as_deref(),
            Some("0.2.1")
        );
        assert_eq!(parse_version_token("0.2.0").as_deref(), Some("0.2.0"));
        assert_eq!(parse_version_token("unknown"), None);

        assert!(
            format_version_drift_warning("lena-adapter-rust", "0.2.1", "lena-adapter-rust 0.2.1")
                .is_none()
        );
        let warning = format_version_drift_warning("lena-adapter-go", "0.2.1", "0.2.0").unwrap();
        assert!(warning.contains("v0.2.0"));
        assert!(warning.contains("v0.2.1"));
    }
}
