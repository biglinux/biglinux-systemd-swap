// Zswap configuration for systemd-swap
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::config::{Config, WORK_DIR};
use crate::defaults;
use crate::helpers::{read_file, write_file};
use crate::{error, info, warn};

const ZSWAP_MODULE: &str = "/sys/module/zswap";
const ZSWAP_PARAMS: &str = "/sys/module/zswap/parameters";

#[derive(Error, Debug)]
pub enum ZswapError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Helper error: {0}")]
    Helper(#[from] crate::helpers::HelperError),
    #[error("Zswap not supported on this kernel")]
    NotSupported,
    /// The originals could not be saved, so nothing was changed. Fatal to the
    /// daemon: a restart retries rather than running without the settings.
    #[error("cannot save the zswap backup: {0}")]
    Backup(std::io::Error),
}

pub type Result<T> = std::result::Result<T, ZswapError>;

/// The zswap parameters as this instance found them, one `path=value` file
/// each, for the next instance to put back.
fn backup_dir() -> PathBuf {
    Path::new(WORK_DIR).join("zswap_backup")
}

/// Check if zswap is available (module loaded)
pub fn is_available() -> bool {
    Path::new(ZSWAP_MODULE).is_dir()
}

/// A boolean module parameter as the kernel prints it.
fn param_is_set(value: &str) -> bool {
    matches!(value.trim(), "Y" | "1")
}

/// Check if zswap is currently enabled
pub fn is_enabled() -> bool {
    read_file(format!("{}/enabled", ZSWAP_PARAMS)).is_ok_and(|v| param_is_set(&v))
}

/// Enable or disable zswap
fn set_enabled(enable: bool) -> Result<()> {
    let enabled_path = format!("{}/enabled", ZSWAP_PARAMS);
    let value = if enable { "1" } else { "0" };
    write_file(&enabled_path, value)?;
    info!(
        "Zswap: {} zswap",
        if enable { "enabled" } else { "disabled" }
    );
    Ok(())
}

/// Turn zswap off in front of zram. Both compress in RAM, so together they
/// compress pages twice and zswap's LRU runs against zram's.
pub fn disable_for_zram() {
    if is_available() && is_enabled() {
        info!("Disabling zswap (recommended when using zram)");
        if let Err(e) = set_enabled(false) {
            warn!("Failed to disable zswap: {}", e);
        }
    }
}

/// Start and configure zswap, after saving the parameters it changes.
pub fn start(config: &Config) -> Result<()> {
    crate::systemd::notify_status("Setting up Zswap...");

    if !is_available() {
        return Err(ZswapError::NotSupported);
    }

    // Saved before any change: without the backup the next instance could
    // not put the originals back.
    info!("Zswap: backup current configuration: start");
    let backup = backup_dir();
    fs::create_dir_all(&backup).map_err(ZswapError::Backup)?;
    for entry in fs::read_dir(ZSWAP_PARAMS).map_err(ZswapError::Backup)? {
        let entry = entry.map_err(ZswapError::Backup)?;
        let path = entry.path();
        if path.is_file() {
            let content = fs::read_to_string(&path).map_err(ZswapError::Backup)?;
            fs::write(
                backup.join(entry.file_name()),
                format!("{}={}", path.display(), content),
            )
            .map_err(ZswapError::Backup)?;
        }
    }
    info!("Zswap: backup current configuration: complete");

    // Get config values with adaptive defaults
    let enabled = config.get("zswap_enabled").unwrap_or("1");
    let compressor = config
        .get("zswap_compressor")
        .unwrap_or(defaults::ZSWAP_COMPRESSOR);
    let zpool = config.get("zswap_zpool").unwrap_or(defaults::ZSWAP_ZPOOL);
    let shrinker_enabled = config
        .get("zswap_shrinker_enabled")
        .unwrap_or(defaults::ZSWAP_SHRINKER_ENABLED);
    let accept_threshold = config
        .get("zswap_accept_threshold")
        .unwrap_or(defaults::ZSWAP_ACCEPT_THRESHOLD);

    // Use config value if set, otherwise fall back to the well-tested default.
    let max_pool_percent =
        config.get_or("zswap_max_pool_percent", defaults::ZSWAP_MAX_POOL_PERCENT);
    let max_pool_str = max_pool_percent.to_string();

    info!(
        "Zswap: Enable: {}, Comp: {}, Zpool: {}, Max pool %: {} (default: {}%), Shrinker: {}, Accept threshold: {}%",
        enabled, compressor, zpool, max_pool_str, defaults::ZSWAP_MAX_POOL_PERCENT, shrinker_enabled, accept_threshold
    );

    info!("Zswap: set new parameters: start");

    // IMPORTANT: Some parameters (compressor) cannot be changed while zswap is enabled.
    // We must disable zswap first, configure parameters, then re-enable.
    let was_enabled = is_enabled();
    if was_enabled {
        info!("Zswap: temporarily disabling to change parameters");
        if let Err(e) = set_enabled(false) {
            warn!("Zswap: failed to disable temporarily: {}", e);
        }
    }

    // Write parameters (except enabled) - order matters for some kernels
    let params = [
        ("compressor", compressor),
        ("zpool", zpool),
        ("max_pool_percent", &max_pool_str),
        ("shrinker_enabled", shrinker_enabled),
        ("accept_threshold_percent", accept_threshold),
    ];

    for (name, value) in params {
        let path = format!("{}/{}", ZSWAP_PARAMS, name);
        if !Path::new(&path).exists() {
            warn!(
                "Zswap: {} not supported on this kernel (file not found)",
                name
            );
            continue;
        }
        if let Err(e) = write_file(&path, value) {
            if name == "shrinker_enabled" || name == "accept_threshold_percent" {
                warn!("Zswap: {} not writable on this kernel: {}", name, e);
            } else {
                error!("Failed to write zswap_{}: {}", name, e);
            }
        }
    }

    // Now enable zswap if requested
    // Unset means on: zswap mode turns zswap on unless told otherwise. A set
    // value reads as everywhere else, so manual mode's gate and this agree.
    let should_enable =
        config.get_opt("zswap_enabled").is_none() || config.get_bool("zswap_enabled");
    if should_enable {
        if let Err(e) = set_enabled(true) {
            error!("Failed to enable zswap: {}", e);
        }
    } else if was_enabled {
        info!("Zswap: keeping disabled as per configuration");
    }

    info!("Zswap: set new parameters: complete");

    Ok(())
}

/// Put back the zswap parameters a previous instance saved, so this one backs
/// up the originals rather than its predecessor's values.
pub fn restore_backup() {
    let Ok(entries) = fs::read_dir(backup_dir()) else {
        return;
    };
    info!("Zswap: restore configuration: start");
    for entry in entries.flatten() {
        if let Ok(content) = fs::read_to_string(entry.path()) {
            if let Some((path, value)) = content.split_once('=') {
                if let Err(e) = fs::write(path, value) {
                    warn!("Failed to restore {}: {}", path, e);
                }
            }
        }
    }
    info!("Zswap: restore configuration: complete");
}

/// Get zswap status information
pub fn get_status() -> Option<ZswapStatus> {
    if !is_available() {
        return None;
    }

    let params_dir = Path::new(ZSWAP_PARAMS);
    let debug_dir = Path::new("/sys/kernel/debug/zswap");

    let mut status = ZswapStatus::default();

    // Read parameters
    if let Ok(v) = read_file(params_dir.join("enabled")) {
        status.enabled = param_is_set(&v);
    }
    if let Ok(v) = read_file(params_dir.join("compressor")) {
        status.compressor = v.trim().to_string();
    }
    if let Ok(v) = read_file(params_dir.join("zpool")) {
        status.zpool = v.trim().to_string();
    }
    if let Ok(v) = read_file(params_dir.join("max_pool_percent")) {
        status.max_pool_percent = v.trim().parse().unwrap_or(20);
    }
    if let Ok(v) = read_file(params_dir.join("shrinker_enabled")) {
        status.shrinker_enabled = param_is_set(&v);
    }
    if let Ok(v) = read_file(params_dir.join("accept_threshold_percent")) {
        status.accept_threshold_percent = v.trim().parse().unwrap_or(90);
    }

    // Read debug stats (requires root)
    if debug_dir.is_dir() {
        let read_stat = |name: &str| -> u64 {
            read_file(debug_dir.join(name))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0)
        };

        status.pool_size = read_stat("pool_total_size");
        status.stored_pages = read_stat("stored_pages");
        status.written_back_pages = read_stat("written_back_pages");
        status.reject_reclaim_fail = read_stat("reject_reclaim_fail");
        status.same_filled_pages = read_stat("same_filled_pages");
        status.pool_limit_hit = read_stat("pool_limit_hit");
        status.duplicate_entry = read_stat("duplicate_entry");
        status.stored_incompressible_pages = read_stat("stored_incompressible_pages");
        status.reject_compress_fail = read_stat("reject_compress_fail");
        status.reject_compress_poor = read_stat("reject_compress_poor");
    }

    Some(status)
}

/// Zswap status information
#[derive(Debug, Default)]
pub struct ZswapStatus {
    // Configuration parameters
    pub enabled: bool,
    pub compressor: String,
    pub zpool: String,
    pub max_pool_percent: u8,
    pub shrinker_enabled: bool,
    pub accept_threshold_percent: u8,

    // Runtime statistics (from debugfs, requires root)
    /// Total bytes used by zswap pool in RAM
    pub pool_size: u64,
    /// Pages currently stored in zswap pool
    pub stored_pages: u64,
    /// Pages written back to backing swap device
    pub written_back_pages: u64,
    /// Pages rejected due to reclaim failure
    pub reject_reclaim_fail: u64,
    /// Same-value filled pages (zeros, etc)
    pub same_filled_pages: u64,
    /// Number of times pool limit was hit
    pub pool_limit_hit: u64,
    /// Duplicate entries found
    pub duplicate_entry: u64,
    /// Incompressible pages stored
    pub stored_incompressible_pages: u64,
    /// Compression failures
    pub reject_compress_fail: u64,
    /// Poor compression rejections
    pub reject_compress_poor: u64,
}

impl ZswapStatus {
    /// Physical RAM usage by pool (percentage of total RAM)
    pub fn ram_usage_percent(&self) -> f64 {
        let ram_bytes = crate::meminfo::get_ram_size().unwrap_or(1);
        if ram_bytes == 0 {
            return 0.0;
        }
        (self.pool_size as f64 / ram_bytes as f64) * 100.0
    }

    /// Compression ratio (original / compressed)
    pub fn compression_ratio(&self) -> f64 {
        if self.pool_size == 0 || self.stored_pages == 0 {
            return 1.0;
        }
        let page_size = crate::meminfo::get_page_size();
        let original_bytes = self.stored_pages * page_size;
        original_bytes as f64 / self.pool_size as f64
    }

    /// One line on the pool, or None while zswap is disabled.
    pub fn summary(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let pool_mb = self.pool_size / (1024 * 1024);
        let page_size = crate::meminfo::get_page_size();
        let stored_mb = (self.stored_pages * page_size) / (1024 * 1024);
        Some(format!(
            "Zswap: pool={}MB ({}% of RAM), stored={}MB, ratio={:.2}x, wb={}, rejects={}/{}/{}",
            pool_mb,
            self.ram_usage_percent() as u32,
            stored_mb,
            self.compression_ratio(),
            self.written_back_pages,
            self.reject_compress_fail,
            self.reject_compress_poor,
            self.reject_reclaim_fail,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsaved_backup_is_a_backup_error() {
        // As root this would rewrite the host's zswap settings.
        if !is_available() || nix::unistd::geteuid().is_root() {
            return;
        }
        let config = Config::from_pairs_for_tests([("zswap_enabled", "0")]);
        assert!(matches!(start(&config), Err(ZswapError::Backup(_))));
    }

    fn sample_status() -> ZswapStatus {
        ZswapStatus {
            enabled: true,
            compressor: "zstd".to_string(),
            ..ZswapStatus::default()
        }
    }

    // ── compression_ratio ────────────────────────────────────────────────────

    #[test]
    fn compression_ratio_empty_pool_is_one() {
        let s = sample_status();
        assert!((s.compression_ratio() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn compression_ratio_zero_stored_pages_is_one() {
        let s = ZswapStatus {
            pool_size: 1024,
            stored_pages: 0,
            ..sample_status()
        };
        assert!((s.compression_ratio() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn compression_ratio_computed() {
        let page = crate::meminfo::get_page_size();
        // 1 page compressed into 1 page (worst case)
        let s = ZswapStatus {
            pool_size: page,
            stored_pages: 1,
            ..sample_status()
        };
        assert!((s.compression_ratio() - 1.0).abs() < 1e-9);

        // 4 pages of original data compressed to 1 page → ~4x
        let s = ZswapStatus {
            pool_size: page,
            stored_pages: 4,
            ..sample_status()
        };
        assert!((s.compression_ratio() - 4.0).abs() < 1e-9);
    }

    // ── ram_usage_percent ────────────────────────────────────────────────────

    #[test]
    fn ram_usage_percent_zero_when_pool_empty() {
        let s = sample_status();
        assert_eq!(s.ram_usage_percent(), 0.0);
    }

    #[test]
    fn ram_usage_percent_bounded() {
        // Real RAM size is unknown in test but must be >0.
        let s = ZswapStatus {
            pool_size: 1024 * 1024,
            ..sample_status()
        };
        let pct = s.ram_usage_percent();
        assert!(pct >= 0.0);
        assert!(pct <= 100.0, "got {}", pct);
    }
}
