// systemd-swap - Dynamic swap management for Linux
// SPDX-License-Identifier: GPL-3.0-or-later

//! `systemd-swap` CLI binary. Parses subcommands (start/status/autoconfig) and
//! drives the swap unit lifecycle using the `systemd_swap` library crate.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use clap::{Parser, Subcommand};

use systemd_swap::autoconfig::{RecommendedConfig, SwapMode as AutoSwapMode, SystemCapabilities};
use systemd_swap::config::{Config, WORK_DIR};
use systemd_swap::defaults;
use systemd_swap::helpers::{am_i_root, makedirs};
use systemd_swap::meminfo::get_mem_stats;
use systemd_swap::swapfile::SwapFile;
use systemd_swap::systemd::notify_ready;
use systemd_swap::zswap::ZswapBackup;
use systemd_swap::{error, info, request_shutdown, warn};

#[derive(Parser)]
#[command(name = "systemd-swap")]
#[command(about = "Dynamic swap management for zram, zswap, and swap files")]
#[command(version)]
struct Cli {
    // caveman: global --dry-run. prints plan, no mutations.
    // applies to start and downstream modprobe/fstab/sysfs writes.
    /// Show what would be done without mutating the system
    #[arg(long, global = true)]
    dry_run: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the swap management daemon
    Start,
    /// Show swap status information
    Status,
    /// Show recommended configuration for this system
    Autoconfig,
}

/// Swap strategy based on filesystem detection
#[derive(Debug, Clone, Copy, PartialEq)]
enum SwapMode {
    Auto,
    ZramSwapfc,  // zram + swap files for overflow
    ZswapSwapfc, // zswap + swapfc (preallocated files)
    ZramOnly,    // zram only
    Manual,      // Use explicit config values (zram_enabled, zswap_enabled, swapfile_enabled)
    Disabled,    // Swap management disabled (service exits cleanly)
}

fn main() {
    let cli = Cli::parse();
    // caveman: propagate dry-run to lib-level flag so deep call sites
    // (zram sysfs writes, writeback) can short-circuit.
    systemd_swap::set_dry_run(cli.dry_run);

    let result = match cli.command {
        Some(Commands::Start) => {
            if cli.dry_run {
                dry_run_plan()
            } else {
                start()
            }
        }
        Some(Commands::Status) => status(),
        Some(Commands::Autoconfig) => autoconfig(),
        None => {
            // No subcommand provided, show help
            use clap::CommandFactory;
            Cli::command().print_help().ok();
            println!();
            return;
        }
    };

    if let Err(e) = result {
        error!("{}", e);
        std::process::exit(1);
    }
}

/// Parse swap_mode from config
fn get_swap_mode(config: &Config) -> SwapMode {
    match config
        .get("swap_mode")
        .unwrap_or("auto")
        .to_lowercase()
        .as_str()
    {
        "zram+swapfc" | "zram_swapfc" => SwapMode::ZramSwapfc,
        "zswap+swapfc" | "zswap" | "zswap+swapfile" | "zswap+loopfile" | "zswap_loopfile" => {
            SwapMode::ZswapSwapfc
        }
        "zram" | "zram_only" => SwapMode::ZramOnly,
        "zram+swapfile" => SwapMode::ZramSwapfc,
        "disabled" => SwapMode::Disabled,
        "manual" => SwapMode::Manual,
        _ => SwapMode::Auto,
    }
}

/// Start a background thread that periodically logs zswap statistics.
/// Useful for observing pool growth and compression ratio.
fn start_zswap_monitor() {
    use std::thread;
    use std::time::Duration;
    use systemd_swap::zswap;

    thread::spawn(move || {
        // Initial delay to let zswap settle
        thread::sleep(Duration::from_secs(10));

        let mut last_wb_pages: u64 = 0;
        let mut last_pool_limit: u64 = 0;

        loop {
            match zswap::get_status() {
                Some(status) => {
                    status.log_summary();

                    // Warn if zswap shrinker is writing back pages rapidly
                    if status.written_back_pages > last_wb_pages + 1000 {
                        info!(
                            "Zswap: shrinker wrote {} pages to disk swap",
                            status.written_back_pages - last_wb_pages
                        );
                    }
                    last_wb_pages = status.written_back_pages;

                    // Warn if pool limit is being hit repeatedly
                    if status.pool_limit_hit > last_pool_limit {
                        warn!(
                            "Zswap: pool limit hit {} more time(s) - consider increasing max_pool_percent",
                            status.pool_limit_hit - last_pool_limit
                        );
                    }
                    last_pool_limit = status.pool_limit_hit;
                }
                None => {
                    warn!("Zswap monitor: failed to read status");
                }
            }

            thread::sleep(Duration::from_secs(30));
        }
    });
}

/// Disable zswap when using zram
/// According to kernel documentation, zswap and zram should not be used together
/// as both perform compression in RAM and can cause:
/// - Double compression (waste of CPU)
/// - LRU inversion issues
/// - Unpredictable memory pressure behavior
fn disable_zswap_for_zram() {
    use systemd_swap::zswap;

    if zswap::is_available() && zswap::is_enabled() {
        info!("Disabling zswap (recommended when using zram)");
        let zswap_enabled = "/sys/module/zswap/parameters/enabled";
        if let Err(e) = std::fs::write(zswap_enabled, "0") {
            warn!("Failed to disable zswap: {}", e);
        } else {
            info!("Zswap disabled successfully");
        }
    }
}

/// Configure MGLRU anti-thrashing protection
/// Sets min_ttl_ms which protects the working set from premature eviction
fn configure_mglru(config: &Config) {
    const MGLRU_MIN_TTL_PATH: &str = "/sys/kernel/mm/lru_gen/min_ttl_ms";

    // Check if MGLRU is available
    if !Path::new(MGLRU_MIN_TTL_PATH).exists() {
        return;
    }

    // Auto mode has injected the recommended value by now.
    let min_ttl_ms: u32 = config
        .get_opt("mglru_min_ttl_ms")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(defaults::MGLRU_MIN_TTL_MS);

    if min_ttl_ms == 0 {
        return;
    }

    // Apply the setting
    match fs::write(MGLRU_MIN_TTL_PATH, min_ttl_ms.to_string()) {
        Ok(_) => info!(
            "MGLRU: min_ttl_ms = {} (working set protection)",
            min_ttl_ms
        ),
        Err(e) => warn!("MGLRU: failed to set min_ttl_ms: {}", e),
    }
}

/// caveman: dry-run plan. mirrors start() resolution path but never touches
/// /sys, /proc, modprobe, swapon, fstab, or systemd. read-only detection only.
fn dry_run_plan() -> Result<(), Box<dyn std::error::Error>> {
    println!("[dry-run] no system state will be modified");

    let caps = SystemCapabilities::detect();
    let recommended = RecommendedConfig::from_capabilities(&caps);

    let config = Config::load()?;
    let swap_mode = get_swap_mode(&config);

    let effective_mode = match swap_mode {
        SwapMode::Auto => match recommended.swap_mode {
            AutoSwapMode::ZramSwapfc => SwapMode::ZramSwapfc,
            AutoSwapMode::ZramOnly => SwapMode::ZramOnly,
        },
        mode => mode,
    };

    println!("[dry-run] effective swap_mode: {:?}", effective_mode);
    println!("[dry-run] would configure MGLRU min_ttl_ms (if available)");

    match effective_mode {
        SwapMode::ZramSwapfc => {
            println!("[dry-run] would: add zram devices via sysfs hot_add");
            println!("[dry-run] would: disable zswap once zram is up, or use zswap with the swap files if zram cannot start");
            println!(
                "[dry-run] would: create initial swap file under {}",
                config
                    .get("swapfile_path")
                    .unwrap_or(defaults::SWAPFILE_PATH)
            );
            println!("[dry-run] would: NOT append to /etc/fstab (managed via /run units)");
        }
        SwapMode::ZswapSwapfc => {
            println!("[dry-run] would: create swap file as zswap backing");
            println!("[dry-run] would: write zswap sysfs parameters and save backup");
        }
        SwapMode::ZramOnly => {
            println!("[dry-run] would: disable zswap, then load zram pool only");
        }
        SwapMode::Manual => {
            println!("[dry-run] would: honor explicit flags (zram_enabled, zswap_enabled, swapfile_enabled)");
        }
        SwapMode::Disabled => {
            println!("[dry-run] swap management disabled in config; nothing to do");
        }
        SwapMode::Auto => unreachable!(),
    }

    println!("\n[dry-run] complete — no changes applied");
    Ok(())
}

/// Start the swap daemon
fn start() -> Result<(), Box<dyn std::error::Error>> {
    am_i_root()?;

    // Detect system capabilities for autoconfig
    let caps = SystemCapabilities::detect();
    let recommended = RecommendedConfig::from_capabilities(&caps);

    // Clean up after any previous instance
    clear_previous_instance();

    // Clean up legacy swapfc/swapfile path
    let legacy_path = Path::new("/swapfc/swapfile");
    if legacy_path.exists() && !legacy_path.is_symlink() {
        info!("Removing legacy path: {}", legacy_path.display());
        if legacy_path.is_dir() {
            let _ = fs::remove_dir_all(legacy_path);
        } else {
            let _ = fs::remove_file(legacy_path);
        }
    }

    // Initialize directories
    makedirs(WORK_DIR)?;
    makedirs(format!(
        "{}/system/local-fs.target.wants",
        systemd_swap::config::RUN_SYSD
    ))?;
    makedirs(format!(
        "{}/system/swap.target.wants",
        systemd_swap::config::RUN_SYSD
    ))?;

    let mut config = Config::load()?;
    let swap_mode = get_swap_mode(&config);

    // Register signal handlers once, before entering any mode
    ctrlc::set_handler(move || {
        request_shutdown();
    })?;

    // Apply autoconfig only in auto mode — for explicit modes, each subsystem
    // uses its own fallback defaults from unwrap_or() calls.
    if matches!(swap_mode, SwapMode::Auto) {
        config.apply_autoconfig(&recommended);
    }

    // Configure MGLRU early (protects working set during swap operations)
    configure_mglru(&config);

    // Determine effective mode
    let effective_mode = match swap_mode {
        SwapMode::Auto => match recommended.swap_mode {
            AutoSwapMode::ZramSwapfc => {
                info!("Auto-detected: using zram + swapfc");
                SwapMode::ZramSwapfc
            }
            AutoSwapMode::ZramOnly => {
                info!("Auto-detected: using zram only");
                SwapMode::ZramOnly
            }
        },
        mode => mode,
    };

    match effective_mode {
        SwapMode::ZramSwapfc => run_zram_swapfc(&config),
        SwapMode::ZswapSwapfc => run_zswap_swapfc(&config),
        SwapMode::ZramOnly => run_zram_only(&config),
        SwapMode::Manual => run_manual(&config),
        SwapMode::Disabled => {
            info!("Swap management disabled, service will exit");
            notify_ready();
            Ok(())
        }
        SwapMode::Auto => unreachable!("Auto mode should be resolved before this point"),
    }
}

/// ZramSwapfc: zram pool as primary + swapfc as overflow backing
fn run_zram_swapfc(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    // Desktop-optimized mode: zram pool for speed + swapfc for overflow
    // zram is faster than zswap because it's a dedicated block device

    let Some(zram) = spawn_zram_pool(config) else {
        // The swap files alone would hold pages uncompressed; zswap in front of
        // them gives the compression zram would have.
        warn!("zram unavailable, using zswap in front of the swap files instead");
        return run_zswap_swapfc(config);
    };

    // Disable zswap when using zram (per kernel documentation)
    disable_zswap_for_zram();

    // Create swapfc for overflow (lower priority) - non-critical
    info!("Setting up swapfc as secondary swap for overflow...");
    match SwapFile::new(config) {
        Ok(mut swapfc) => {
            // Create initial swap file to prevent OOM when zram fills.
            info!("Creating initial swap file for zram overflow protection...");
            if let Err(e) = swapfc.create_initial_swap() {
                warn!(
                    "Initial swapfile creation failed: {} (will retry on demand)",
                    e
                );
            }
            if let Err(e) = swapfc.run() {
                warn!("Swapfile monitor exited: {}", e);
            }
        }
        Err(e) => {
            warn!("Swapfile setup failed, continuing with zram only: {}", e);
            notify_ready();
            idle_until_shutdown();
        }
    }
    join_zram_monitor(Some(zram));
    Ok(())
}

/// Start the zram pool as primary swap, its monitor on a background thread
/// (expansion/contraction). None when the pool could not start.
fn spawn_zram_pool(config: &Config) -> Option<std::thread::JoinHandle<()>> {
    info!("Setting up ZramPool as primary swap...");
    match systemd_swap::zram::ZramPool::new(config) {
        Ok(mut pool) => match pool.start_primary() {
            Ok(()) => Some(std::thread::spawn(move || {
                if let Err(e) = pool.run_monitor() {
                    warn!("ZramPool monitor error: {}", e);
                }
            })),
            Err(e) => {
                error!("ZramPool: start_primary failed: {}", e);
                None
            }
        },
        Err(e) => {
            error!("ZramPool: init failed: {}", e);
            None
        }
    }
}

/// Wait for the zram monitor to end its pass after shutdown: the process
/// exiting under it would leave a device half added.
fn join_zram_monitor(monitor: Option<std::thread::JoinHandle<()>>) {
    if let Some(monitor) = monitor {
        if monitor.join().is_err() {
            warn!("ZramPool monitor panicked");
        }
    }
}

/// ZswapSwapfc: create swapfile first (zswap needs a backing swap device), then enable zswap
fn run_zswap_swapfc(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    match SwapFile::new(config) {
        Ok(mut swapfc) => {
            swapfc.enable_zswap_mode();
            info!("Creating initial swap file for zswap backing...");
            swapfc.create_initial_swap()?;

            // Now configure zswap (after swap is available) - non-critical
            match systemd_swap::zswap::start(config) {
                Ok(backup) => {
                    let zswap_backup = Some(backup);
                    save_zswap_backup(&zswap_backup)?;
                }
                Err(e) => {
                    warn!("Zswap setup failed, continuing with swapfile only: {}", e);
                }
            }

            start_zswap_monitor();
            swapfc.run()?;
        }
        Err(e) => {
            error!("Swapfile setup failed (required for zswap backing): {}", e);
            return Err(e.into());
        }
    }
    Ok(())
}

/// ZramOnly: zram pool only, no swap files
fn run_zram_only(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    disable_zswap_for_zram();

    match systemd_swap::zram::ZramPool::new(config) {
        Ok(mut pool) => {
            let start_ok = match pool.start_primary() {
                Ok(()) => true,
                Err(e) => {
                    error!("ZramPool: {}", e);
                    false
                }
            };
            notify_ready();
            info!("ZramPool setup complete");

            if start_ok {
                if let Err(e) = pool.run_monitor() {
                    warn!("ZramPool monitor error: {}", e);
                }
            } else {
                // No devices — idle until shutdown instead of looping in monitor.
                idle_until_shutdown();
            }
        }
        Err(e) => {
            error!("ZramPool: {}", e);
            notify_ready();
            idle_until_shutdown();
        }
    }
    Ok(())
}

/// Keep the service alive with nothing to monitor until SIGTERM.
fn idle_until_shutdown() {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    while !systemd_swap::is_shutdown() {
        match systemd_swap::shutdown_fd() {
            Some(fd) => match poll(&mut [PollFd::new(fd, PollFlags::POLLIN)], PollTimeout::NONE) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(_) => std::thread::sleep(std::time::Duration::from_secs(60)),
            },
            None => std::thread::sleep(std::time::Duration::from_secs(60)),
        }
    }
}

/// Manual mode: legacy mode driven by explicit config flags
fn run_manual(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    warn!(
        "Manual mode: using explicit config flags (zram_enabled, zswap_enabled, swapfile_enabled)"
    );

    if config.get_bool("zswap_enabled") {
        match systemd_swap::zswap::start(config) {
            Ok(backup) => {
                let zswap_backup = Some(backup);
                save_zswap_backup(&zswap_backup)?;
            }
            Err(e) => error!("Zswap: {}", e),
        }
    }

    let mut zram = None;
    if config.get_bool("zram_enabled") {
        if !config.get_bool("zswap_enabled") {
            disable_zswap_for_zram();
        }
        // The same pool as every other zram mode: one legacy device sized
        // straight from zram_size had no RAM bound on its slots, the setup that
        // hung with writes failing and disk swap untouched.
        zram = spawn_zram_pool(config);
    }

    let swapfc = if config.get_bool("swapfile_enabled") {
        SwapFile::new(config).and_then(|mut swapfc| {
            swapfc.create_initial_swap()?;
            swapfc.run()
        })
    } else {
        notify_ready();
        info!("Manual mode swap setup complete");
        idle_until_shutdown();
        Ok(())
    };
    // A failed swapfile ends the daemon: stop the zram monitor first.
    if swapfc.is_err() {
        systemd_swap::request_shutdown();
    }
    join_zram_monitor(zram);
    Ok(swapfc?)
}

/// Save zswap backup for later restoration
fn save_zswap_backup(backup: &Option<ZswapBackup>) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(ref backup) = backup {
        let backup_path = format!("{}/zswap_backup", WORK_DIR);
        makedirs(&backup_path)?;
        for (path, value) in &backup.parameters {
            let filename = Path::new(path).file_name().unwrap_or_default();
            let save_path = format!("{}/{}", backup_path, filename.to_string_lossy());
            fs::write(&save_path, format!("{}={}", path, value))?;
        }
    }
    Ok(())
}

/// Undo what a previous instance left in the work directory, before this one
/// sets up.
///
/// Stopping the service never swaps off. A swapoff has to bring every page
/// back into RAM at once, and the moments the service stops — a restart, an
/// uninstall, a shutdown — are no reason to do that: measured on the notebook,
/// a restart under load sat in swapoff until `TimeoutStopSec` killed it, and
/// the live daemon meanwhile created swap files behind the teardown. So the
/// swap a stopped daemon leaves stays active: a new instance adopts its zram
/// devices and swap files, and at shutdown systemd deactivates the `.swap`
/// units itself.
fn clear_previous_instance() {
    // The previous instance's zswap settings go back to what it found, so this
    // instance backs up the originals rather than its predecessor's values.
    let backup_path = format!("{}/zswap_backup", WORK_DIR);
    if Path::new(&backup_path).is_dir() {
        info!("Zswap: restore configuration: start");
        if let Ok(entries) = fs::read_dir(&backup_path) {
            for entry in entries.flatten() {
                if let Ok(content) = fs::read_to_string(entry.path()) {
                    if let Some((path, value)) = content.split_once('=') {
                        if let Err(e) = fs::write(path, value) {
                            warn!("Failed to restore {}: {}", path, e);
                        }
                    }
                }
            }
        }
        info!("Zswap: restore configuration: complete");
    }

    info!("Removing working directory...");
    let _ = fs::remove_dir_all(WORK_DIR);
}

/// Format bytes as human-readable size
fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.0} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Show swap status
fn status() -> Result<(), Box<dyn std::error::Error>> {
    let swap_stats = get_mem_stats(&["SwapTotal", "SwapFree"])?;
    let swap_total = swap_stats["SwapTotal"];
    let swap_free = swap_stats["SwapFree"];
    let kernel_swap_used = swap_total.saturating_sub(swap_free);

    // Collect zswap usage once (used in both Zswap and Swap sections)
    let swap_usage = systemd_swap::meminfo::get_effective_swap_usage().ok();

    // --- Zswap ---
    if let Some(zswap) = systemd_swap::zswap::get_status() {
        if zswap.enabled {
            println!("Zswap ({}):", zswap.compressor);
            println!("  Pool limit:    {}% of RAM", zswap.max_pool_percent);
            if let Some(ref usage) = swap_usage {
                if usage.zswap_active {
                    let original = usage.zswapped_original_bytes;
                    let compressed = usage.zswap_pool_bytes;
                    let ratio = if compressed > 0 {
                        original as f64 / compressed as f64
                    } else {
                        0.0
                    };
                    println!(
                        "  Stored data:   {} → {} compressed ({:.1}x ratio)",
                        format_size(original),
                        format_size(compressed),
                        ratio
                    );
                    println!("  Pool fill:     {}%", usage.zswap_pool_percent);
                } else {
                    println!("  Pool:          empty");
                }
            }
        }
    }

    // --- Zram ---
    if let Some(stats) = systemd_swap::zram::get_zram_stats() {
        if stats.orig_data_size > 0 {
            println!("\nZram:");
            println!("  Capacity:      {}", format_size(stats.disksize));
            println!("  Stored data:   {}", format_size(stats.orig_data_size));
            println!(
                "  In RAM:        {} → {} compressed ({:.1}x ratio)",
                format_size(
                    stats
                        .orig_data_size
                        .saturating_sub(stats.written_back_bytes)
                ),
                format_size(stats.compr_data_size),
                stats.compression_ratio()
            );
            println!("  RAM allocated: {}", format_size(stats.mem_used_total));
            println!("  Written back:  {}", format_size(stats.written_back_bytes));
            println!("  Utilization:   {}%", stats.memory_utilization());
        }
    }

    // Parse swapon for individual file details (needed early for du calculation)
    struct SwapEntry {
        name: String,
        size: u64,
        used: u64,
    }

    let mut files: Vec<SwapEntry> = Vec::new();

    if let Ok(output) = Command::new("swapon")
        .args(["--raw", "--noheadings", "--bytes"])
        .stdout(Stdio::piped())
        .output()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 4 {
                let name = fields[0];
                if name.contains("swapfile") {
                    files.push(SwapEntry {
                        name: name.to_string(),
                        size: fields[2].parse().unwrap_or(0),
                        used: fields[3].parse().unwrap_or(0),
                    });
                }
            }
        }
    }

    // Actual disk usage (sparse/NOCOW files: real blocks, not apparent size)
    let disk_used = if !files.is_empty() {
        let swapfile_path = Config::load()
            .ok()
            .and_then(|c| c.get("swapfile_path").ok().map(|s| s.to_string()))
            .unwrap_or_else(|| defaults::SWAPFILE_PATH.to_string());
        Command::new("du")
            .args(["-s", "--block-size=1", &swapfile_path])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
            })
    } else {
        None
    };

    // --- Swap ---
    println!("\nSwap:");
    if swap_total > 0 {
        println!("  Total:         {}", format_size(swap_total));

        // Used = In zswap + Disk usage (when zswap active), else kernel metric
        let zswap_stored = swap_usage
            .as_ref()
            .filter(|u| u.zswap_active)
            .map(|u| u.zswapped_original_bytes)
            .unwrap_or(0);
        let du_bytes = disk_used.unwrap_or(0);
        let swap_used = if zswap_stored > 0 {
            zswap_stored + du_bytes
        } else {
            kernel_swap_used
        };

        let pct = swap_used as f64 / swap_total as f64 * 100.0;
        println!("  Used:          {} ({:.0}%)", format_size(swap_used), pct);

        // Breakdown: In zswap + On disk
        if let Some(ref usage) = swap_usage {
            if usage.zswap_active && swap_used > 0 {
                println!(
                    "  In zswap:      {} (compressed to {} in RAM)",
                    format_size(usage.zswapped_original_bytes),
                    format_size(usage.zswap_pool_bytes)
                );
            }
        }
        if du_bytes > 0 && swap_used > 0 {
            println!("  Disk allocated: {}", format_size(du_bytes));
        }

        if !files.is_empty() {
            let file_total: u64 = files.iter().map(|f| f.size).sum();
            println!(
                "\n  Swap files:    {} ({} capacity)",
                files.len(),
                format_size(file_total)
            );

            // Individual file list
            println!();
            println!("  {:<24} {:>12} {:>12}", "Device", "Size", "Used");
            println!("  {}", "-".repeat(50));
            for f in &files {
                println!(
                    "  {:<24} {:>12} {:>12}",
                    f.name,
                    format_size(f.size),
                    format_size(f.used)
                );
            }
        }
    } else {
        println!("  none");
    }

    Ok(())
}

/// Show recommended configuration based on system hardware
fn autoconfig() -> Result<(), Box<dyn std::error::Error>> {
    println!("Detecting system capabilities...\n");

    let caps = SystemCapabilities::detect();
    let recommended = RecommendedConfig::from_capabilities(&caps);

    println!("=== System Information ===");
    println!("Swap path filesystem: {:?}", caps.swap_path_fstype);

    println!("\n=== Recommended Mode ===");
    println!("  swap_mode:  {:?}", recommended.swap_mode);

    println!("\n=== Config Keys (auto mode injects these) ===");
    for (key, value) in recommended.config_pairs() {
        println!("  {:<34} {}", key, value);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use systemd_swap::config::Config;

    fn cfg(pairs: &[(&str, &str)]) -> Config {
        Config::from_pairs_for_tests(pairs.iter().map(|(k, v)| (*k, *v)))
    }

    // ── get_swap_mode ────────────────────────────────────────────────────────

    #[test]
    fn swap_mode_defaults_to_auto_when_unset() {
        assert_eq!(get_swap_mode(&cfg(&[])), SwapMode::Auto);
    }

    #[test]
    fn swap_mode_auto_explicit() {
        assert_eq!(
            get_swap_mode(&cfg(&[("swap_mode", "auto")])),
            SwapMode::Auto
        );
    }

    #[test]
    fn swap_mode_case_insensitive() {
        assert_eq!(
            get_swap_mode(&cfg(&[("swap_mode", "AUTO")])),
            SwapMode::Auto
        );
        assert_eq!(
            get_swap_mode(&cfg(&[("swap_mode", "Zram_Only")])),
            SwapMode::ZramOnly
        );
    }

    #[test]
    fn swap_mode_zram_variants() {
        for v in &["zram", "zram_only"] {
            assert_eq!(
                get_swap_mode(&cfg(&[("swap_mode", v)])),
                SwapMode::ZramOnly,
                "'{}'",
                v
            );
        }
    }

    #[test]
    fn swap_mode_zram_swapfc_variants() {
        for v in &["zram+swapfc", "zram_swapfc", "zram+swapfile"] {
            assert_eq!(
                get_swap_mode(&cfg(&[("swap_mode", v)])),
                SwapMode::ZramSwapfc,
                "'{}'",
                v
            );
        }
    }

    #[test]
    fn swap_mode_zswap_variants() {
        for v in &[
            "zswap+swapfc",
            "zswap",
            "zswap+swapfile",
            "zswap+loopfile",
            "zswap_loopfile",
        ] {
            assert_eq!(
                get_swap_mode(&cfg(&[("swap_mode", v)])),
                SwapMode::ZswapSwapfc,
                "'{}'",
                v
            );
        }
    }

    #[test]
    fn swap_mode_disabled() {
        assert_eq!(
            get_swap_mode(&cfg(&[("swap_mode", "disabled")])),
            SwapMode::Disabled
        );
    }

    #[test]
    fn swap_mode_manual() {
        assert_eq!(
            get_swap_mode(&cfg(&[("swap_mode", "manual")])),
            SwapMode::Manual
        );
    }

    #[test]
    fn swap_mode_unknown_falls_back_to_auto() {
        assert_eq!(
            get_swap_mode(&cfg(&[("swap_mode", "gibberish")])),
            SwapMode::Auto
        );
    }

    // ── format_size ──────────────────────────────────────────────────────────

    #[test]
    fn format_size_bytes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
    }

    #[test]
    fn format_size_kib() {
        assert_eq!(format_size(1024), "1 KiB");
        assert_eq!(format_size(1024 * 100), "100 KiB");
    }

    #[test]
    fn format_size_mib() {
        assert_eq!(format_size(1024 * 1024), "1.0 MiB");
        assert_eq!(format_size(512 * 1024 * 1024), "512.0 MiB");
    }

    #[test]
    fn format_size_gib() {
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0 GiB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0 GiB");
    }

    #[test]
    fn format_size_crosses_boundary() {
        // 1 MiB - 1 byte still reported in KiB (1024 KiB rounds to 1024)
        assert_eq!(format_size(1024 * 1024 - 1), "1024 KiB");
    }
}
