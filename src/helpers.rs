//! General-purpose utilities for systemd-swap.
//!
//! Provides config-value lookup helpers, unit conversions, and other
//! small functions shared across multiple modules.
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use thiserror::Error;

#[derive(Error, Debug)]
pub enum HelperError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("Command failed: {0}")]
    CommandFailed(String),
    #[error("Not running as root")]
    NotRoot,
}

pub type Result<T> = std::result::Result<T, HelperError>;

/// Check if running as root
pub fn am_i_root() -> Result<()> {
    if nix::unistd::geteuid().is_root() {
        Ok(())
    } else {
        Err(HelperError::NotRoot)
    }
}

/// Read entire file to string
pub fn read_file<P: AsRef<Path>>(path: P) -> Result<String> {
    Ok(fs::read_to_string(path)?)
}

/// Write string to file
/// For sysfs/procfs (virtual filesystems), writes without fsync.
/// For real filesystem paths, calls sync_all to ensure persistence.
pub fn write_file<P: AsRef<Path>>(path: P, content: &str) -> Result<()> {
    let path = path.as_ref();
    let mut file = fs::File::create(path)?;
    file.write_all(content.as_bytes())?;
    // Skip fsync for virtual filesystems (sysfs, procfs) where it's meaningless
    let path_str = path.to_string_lossy();
    if !path_str.starts_with("/sys/") && !path_str.starts_with("/proc/") {
        file.sync_all()?;
    }
    Ok(())
}

/// Force remove file, ignoring errors
pub fn force_remove<P: AsRef<Path>>(path: P, verbose: bool) {
    let path = path.as_ref();
    match fs::remove_file(path) {
        Ok(()) => {
            if verbose {
                println!("INFO: Removed {}", path.display());
            }
        }
        Err(e) => {
            if verbose {
                eprintln!("WARN: Cannot remove {}: {}", path.display(), e);
            }
        }
    }
}

/// Create directories recursively
pub fn makedirs<P: AsRef<Path>>(path: P) -> Result<()> {
    fs::create_dir_all(path)?;
    Ok(())
}

/// Create relative symlink
pub fn relative_symlink<P: AsRef<Path>, Q: AsRef<Path>>(target: P, link_name: Q) -> Result<()> {
    let link_name = link_name.as_ref();
    let target = target.as_ref();

    // Remove existing link
    let _ = fs::remove_file(link_name);

    // Calculate relative path
    let link_dir = link_name.parent().unwrap_or(Path::new("."));
    let relative = pathdiff::diff_paths(target, link_dir).unwrap_or(target.to_path_buf());

    symlink(&relative, link_name)?;
    Ok(())
}

/// Run `argv` without a shell and return its trimmed stdout. A non-zero exit
/// is an error carrying the command line and what it printed on stderr.
pub fn run_cmd_output(argv: &[&str]) -> Result<String> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| HelperError::CommandFailed("empty command line".to_string()))?;
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place that spawns commands"
    )]
    let output = Command::new(program).args(args).output()?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(HelperError::CommandFailed(format!(
            "`{}` exited with {}: {}",
            argv.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Find swap unit files in /run/systemd
pub fn find_swap_units() -> Vec<String> {
    let mut units = Vec::new();
    let paths = ["/run/systemd/system", "/run/systemd/generator"];

    for base_path in &paths {
        if let Ok(entries) = glob::glob(&format!("{}/**/*.swap", base_path)) {
            for entry in entries.flatten() {
                if entry.is_file() && !entry.is_symlink() {
                    if let Some(path_str) = entry.to_str() {
                        units.push(path_str.to_string());
                    }
                }
            }
        }
    }
    units
}

/// Cache for filesystem type detection (avoids repeated findmnt calls)
static FS_TYPE_CACHE: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

fn fs_cache() -> &'static Mutex<HashMap<PathBuf, String>> {
    FS_TYPE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Get the filesystem type of a given path (cached)
pub fn get_fstype<P: AsRef<Path>>(path: P) -> Option<String> {
    let path = path.as_ref();
    // Use parent if path doesn't exist
    let check_path = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|p| p.exists() && *p != Path::new("/"))
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| Path::new("/").to_path_buf())
    };

    // Check cache first
    if let Ok(cache) = fs_cache().lock() {
        if let Some(cached) = cache.get(&check_path) {
            return Some(cached.clone());
        }
    }

    // Exits non-zero for a path it cannot resolve: that falls back to `/`.
    let fstype = run_cmd_output(&[
        "findmnt",
        "-n",
        "-o",
        "FSTYPE",
        "--target",
        &check_path.to_string_lossy(),
    ])
    .unwrap_or_default()
    .to_lowercase();
    if fstype.is_empty() {
        // Fallback to root filesystem
        if check_path != Path::new("/") {
            get_fstype("/")
        } else {
            None
        }
    } else {
        // Store in cache
        if let Ok(mut cache) = fs_cache().lock() {
            cache.insert(check_path, fstype.clone());
        }
        Some(fstype)
    }
}

/// Whether the block device under `path` is rotational, from lsblk's ROTA of
/// the mount source. `None` when either tool gives no answer.
pub fn is_rotational(path: &Path) -> Option<bool> {
    let path = path.to_string_lossy();
    let sources =
        run_cmd_output(&["findmnt", "-n", "-v", "-o", "SOURCE", "--target", &path]).ok()?;
    // Stacked mounts (the unit's ReadWritePaths= bind, an automount) print one
    // line each, bottom first; the last one is the device the path reaches.
    let source = sources.lines().rev().find(|line| !line.is_empty())?;
    match run_cmd_output(&["lsblk", "-n", "-d", "-o", "ROTA", source])
        .ok()?
        .as_str()
    {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Common size-unit constants
pub const KB: u64 = 1024;
pub const MB: u64 = 1024 * KB;
pub const GB: u64 = 1024 * MB;

/// Parse size string to bytes.
///
/// Accepts: `"512M"`, `"1G"`, `"256K"`, `"2T"`, `"50%"` (percentage of RAM),
/// or raw bytes `"1073741824"`.
pub fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("Empty size string".to_string());
    }

    // Handle percentage (e.g., "50%", "100%")
    if let Some(pct) = s.strip_suffix('%') {
        let percent: u64 = pct
            .parse()
            .map_err(|_| format!("Invalid percentage: {}", s))?;
        let ram =
            crate::meminfo::get_ram_size().map_err(|e| format!("Failed to get RAM size: {}", e))?;
        return ram
            .checked_mul(percent)
            .map(|bytes| bytes / 100)
            .ok_or_else(|| format!("Size too large: {}", s));
    }

    // Handle size with suffix (e.g., "1G", "512M")
    if s.len() > 1 {
        let (num_part, suffix) = s.split_at(s.len() - 1);
        let multiplier = match suffix.to_ascii_uppercase().as_str() {
            "K" => Some(KB),
            "M" => Some(MB),
            "G" => Some(GB),
            "T" => Some(GB * 1024),
            _ => None,
        };
        if let Some(m) = multiplier {
            let n = num_part
                .parse::<u64>()
                .map_err(|_| format!("Invalid size: {}", s))?;
            return n
                .checked_mul(m)
                .ok_or_else(|| format!("Size too large: {}", s));
        }
    }

    // No suffix — treat as raw bytes
    s.parse::<u64>().map_err(|_| format!("Invalid size: {}", s))
}

// Logging macros
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        println!("INFO: {}", format!($($arg)*))
    };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {
        eprintln!("WARN: {}", format!($($arg)*))
    };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => {
        eprintln!("ERRO: {}", format!($($arg)*))
    };
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => {
        if std::env::var("DEBUG").is_ok() {
            eprintln!("DEBUG: {}", format!($($arg)*))
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── parse_size (pure logic) ──────────────────────────────────────────────

    #[test]
    fn parse_size_kib_suffix() {
        assert_eq!(parse_size("512K").unwrap(), 512 * KB);
    }

    #[test]
    fn parse_size_mib_suffix() {
        assert_eq!(parse_size("128M").unwrap(), 128 * MB);
    }

    #[test]
    fn parse_size_gib_suffix() {
        assert_eq!(parse_size("2G").unwrap(), 2 * GB);
    }

    #[test]
    fn parse_size_tib_suffix() {
        assert_eq!(parse_size("1T").unwrap(), 1024 * GB);
    }

    #[test]
    fn parse_size_lowercase_suffix() {
        assert_eq!(parse_size("100m").unwrap(), 100 * MB);
    }

    #[test]
    fn parse_size_raw_bytes() {
        assert_eq!(parse_size("1048576").unwrap(), 1_048_576);
    }

    #[test]
    fn parse_size_trims_whitespace() {
        assert_eq!(parse_size("  4K  ").unwrap(), 4 * KB);
    }

    #[test]
    fn parse_size_zero_with_or_without_suffix() {
        for v in ["0", "0M", "0G", "0%"] {
            assert_eq!(parse_size(v).unwrap(), 0, "{v}");
        }
    }

    #[test]
    fn parse_size_percent_is_of_total_ram() {
        let ram = crate::meminfo::get_ram_size().unwrap();
        assert_eq!(parse_size("100%").unwrap(), ram);
        assert_eq!(parse_size("150%").unwrap(), ram * 150 / 100);
    }

    #[test]
    fn parse_size_leading_plus_sign_accepted() {
        // `u64::from_str` accepts a leading '+', so this works by design.
        assert_eq!(parse_size("+10M").unwrap(), 10 * MB);
    }

    #[test]
    fn parse_size_overflow_errors() {
        // 2^24 TiB is 2^64 bytes, one past u64::MAX.
        assert_eq!(parse_size("16777215T").unwrap(), u64::MAX - (1 << 40) + 1);
        assert!(parse_size("16777216T").is_err());
        assert!(parse_size(&format!("{}%", u64::MAX / 2)).is_err());
    }

    #[test]
    fn parse_size_float_errors() {
        assert!(parse_size("1.5G").is_err());
    }

    #[test]
    fn parse_size_empty_errors() {
        assert!(parse_size("").is_err());
    }

    #[test]
    fn parse_size_garbage_errors() {
        assert!(parse_size("abc").is_err());
    }

    #[test]
    fn parse_size_negative_errors() {
        assert!(parse_size("-100").is_err());
    }

    #[test]
    fn parse_size_invalid_suffix_errors() {
        assert!(parse_size("10Q").is_err());
    }

    // ── run_cmd_output ───────────────────────────────────────────────────────

    #[test]
    fn run_cmd_output_reports_failures() {
        assert_eq!(run_cmd_output(&["echo", " hi "]).unwrap(), "hi");
        assert!(run_cmd_output(&[]).is_err());
        let missing = "/nonexistent/systemd-swap-test";
        let Err(HelperError::CommandFailed(message)) = run_cmd_output(&["ls", missing]) else {
            panic!("ls of a missing path succeeded");
        };
        // The command line, then ls's own complaint, which names the path.
        assert_eq!(message.matches(missing).count(), 2, "{message}");
        assert!(matches!(
            run_cmd_output(&["/nonexistent/binary"]),
            Err(HelperError::Io(_))
        ));
    }

    // ── relative_symlink ─────────────────────────────────────────────────────

    #[test]
    fn relative_symlink_creates_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "data").unwrap();
        let link = dir.path().join("sub/link.txt");
        makedirs(link.parent().unwrap()).unwrap();
        relative_symlink(&target, &link).unwrap();
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            std::path::Path::new("../target.txt")
        );
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "data");
    }

    #[test]
    fn relative_symlink_overwrites_existing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "data").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink("/nonexistent", &link).unwrap();
        relative_symlink(&target, &link).unwrap();
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "data");
    }
}
