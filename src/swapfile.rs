// SwapFC - Dynamic swap file management
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::config::Config;
use crate::defaults;
use crate::helpers::{
    force_remove, get_fstype, makedirs, parse_size as parse_size_shared, run_cmd_output,
};
use crate::meminfo::MemInfo;
use crate::systemd::{
    activate_swap, gen_swap_unit, notify_ready, notify_status, remove_swap_unit, swap_area_free,
    swapoff, systemctl, unit_stopped, SystemctlAction, SystemdError,
};
use crate::{debug, info, is_shutdown, warn};

#[derive(Error, Debug)]
pub enum SwapFileError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Helper error: {0}")]
    Helper(#[from] crate::helpers::HelperError),
    #[error("Systemd error: {0}")]
    Systemd(#[from] crate::systemd::SystemdError),
    #[error("Invalid swapfile_path")]
    InvalidPath,
    #[error(
        "swapfile_path {0:?} is a plain directory in the subvolume of / or /home, and btrfs \
         cannot snapshot a subvolume holding an active swap file; use a subvolume of its own"
    )]
    InSnapshotSubvolume(PathBuf),
    #[error("Invalid swapfile_chunk_size: {0}")]
    InvalidChunkSize(String),
    #[error("Not enough space")]
    NoSpace,
}

pub type Result<T> = std::result::Result<T, SwapFileError>;

/// Information about an individual swap file from /proc/swaps
#[derive(Debug, Clone)]
pub struct SwapFileInfo {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub used_bytes: u64,
    pub priority: i32,
}

impl SwapFileInfo {
    /// Calculate usage percentage for this specific file
    pub fn usage_percent(&self) -> u8 {
        if self.size_bytes == 0 {
            return 0;
        }
        ((self.used_bytes * 100) / self.size_bytes) as u8
    }

    /// Check if file is nearly empty (candidate for removal)
    pub fn is_nearly_empty(&self, threshold: u8) -> bool {
        self.usage_percent() <= threshold
    }
}

const MB: u64 = 1024 * 1024;
/// How long expansion waits after finding no room before it asks again. Space
/// freed by anything other than our own files is only seen by asking.
const DISK_FULL_RETRY: Duration = Duration::from_secs(60);

/// SwapFree under which the disk tier grows while RAM is short: 15% of
/// SwapTotal, 5 points clear of systemd-oomd's default `SwapUsedLimit=90%`,
/// and never under two chunks, which is what small hosts reach first.
fn headroom_floor(total: u64, chunk: u64) -> u64 {
    (total / 100 * 15).max(chunk.saturating_mul(2))
}

/// Whether swap held still between two checks, each read as (free RAM %,
/// effective SwapFree MB, used MB of our files): RAM within a point, swap
/// within 64 MB.
fn swap_held_still(last: Option<(u8, u64, u64)>, now: (u8, u64, u64)) -> bool {
    last.is_some_and(|(ram, free, used)| {
        ram.abs_diff(now.0) <= 1 && free.abs_diff(now.1) < 64 && used.abs_diff(now.2) < 64
    })
}

/// Size of one file that brings SwapFree back to twice `floor`, never below
/// `chunk`, rounded up to whole MiB for mkswap.
///
/// Twice the floor, not a share of SwapTotal: on the 4 GB notebook the floor is
/// the two-chunk minimum, a 25% share sat under it, and the file came out at
/// one chunk -- 512 MB against random data arriving at 128 MB/s, with each
/// create taking 9 s on the saturated HDD. oomd killed the load 20 s later.
fn headroom_file_size(floor: u64, free: u64, chunk: u64) -> u64 {
    floor
        .saturating_mul(2)
        .saturating_sub(free)
        .div_ceil(MB)
        .saturating_mul(MB)
        .max(chunk)
}

/// Whether SwapFree stays clear of the headroom floor once a file of `size` is
/// gone; under it, the headroom trigger would create the file again as soon as
/// RAM runs short. Clear means twice the floor, the level `headroom_file_size`
/// restores, or 70% of the swap left where that is less: on small hosts twice
/// the floor can exceed all the swap there is. With under two chunks left the
/// trigger fires at any RAM dip, so the file stays.
fn headroom_survives_removal(size: u64, total: u64, free: u64, chunk: u64) -> bool {
    let left = total.saturating_sub(size);
    let floor = headroom_floor(left, chunk);
    free.saturating_sub(size) >= (left / 100 * 70).clamp(floor, floor.saturating_mul(2))
}

/// Size of a file the stress and normal triggers add: half of what our files
/// hold, never below `chunk`, rounded up to whole MiB for mkswap.
///
/// Fixed chunks use up the kernel's swap areas, which zram shares; growing by
/// half gets from one chunk to 31 GB in 11 files.
fn routine_file_size(own_total: u64, chunk: u64) -> u64 {
    (own_total / 2).div_ceil(MB).saturating_mul(MB).max(chunk)
}

/// SwapFC configuration
#[derive(Debug)]
pub struct SwapFileConfig {
    pub path: PathBuf,
    /// Base chunk size (initial allocation size)
    pub chunk_size: u64,
    pub max_count: u32,
    pub min_count: u32,
    pub free_ram_perc: u8,
    pub free_swap_perc: u8,
    pub remove_free_swap_perc: u8,
    pub frequency: u64,
    /// Priority for swap files (-1 = auto-calculate based on storage type)
    /// Individual file usage threshold for removal consideration (default: 30%)
    pub shrink_threshold: u8,
    /// Safe headroom percentage to maintain in other files after migration (default: 40%)
    pub safe_headroom: u8,
    /// Free space to keep on the filesystem, as a percentage ("5%") or a size
    /// ("2G"). None resolves to a percentage clamped into an absolute band.
    pub min_free_disk: Option<MinFree>,
}

/// An explicit `swapfile_min_free_disk`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MinFree {
    Percent(u64),
    Bytes(u64),
}

/// Parse a percentage of the filesystem ("5%", up to 100) or a size ("2G").
fn parse_min_free(s: &str) -> Option<MinFree> {
    let s = s.trim();
    match s.strip_suffix('%') {
        Some(pct) => pct
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&p| p <= 100)
            .map(MinFree::Percent),
        None => parse_size_shared(s).ok().map(MinFree::Bytes),
    }
}

/// Free space to keep on the filesystem after allocating a swap file.
///
/// An explicit value is taken as given; only the automatic default is clamped,
/// since an admin asking for a specific reserve has already made the judgement.
fn resolve_min_free(fs_total: u64, configured: Option<MinFree>) -> u64 {
    // Multiply before dividing, in u128 so a filesystem large enough to
    // overflow the intermediate cannot exist.
    let percent_of_total = |p: u64| -> u64 { ((fs_total as u128 * p as u128) / 100) as u64 };

    match configured {
        Some(MinFree::Percent(p)) => percent_of_total(p),
        Some(MinFree::Bytes(b)) => b,
        None => percent_of_total(defaults::SWAPFILE_MIN_FREE_PERCENT).clamp(
            defaults::SWAPFILE_MIN_FREE_FLOOR,
            defaults::SWAPFILE_MIN_FREE_CAP,
        ),
    }
}

/// `Device unallocated` and `Free (estimated)` from `btrfs filesystem usage -b`,
/// in bytes.
fn parse_btrfs_usage(output: &str) -> Option<(u64, u64)> {
    let field = |label: &str| {
        output.lines().find_map(|line| {
            line.trim()
                .strip_prefix(label)
                .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        })
    };
    Some((field("Device unallocated:")?, field("Free (estimated):")?))
}

/// First wait after a swap file failed past its allocation (mkswap, its unit,
/// swapon), doubling with each failure in a row up to `DISK_FULL_RETRY`. Five
/// seconds is the emergency cooldown a successful creation already imposes,
/// so the headroom file is retried no later than it would be created again.
const CREATION_RETRY_MIN: Duration = Duration::from_secs(5);

/// The wait after one more failed creation, given the wait after the last one.
fn next_creation_retry(last: Option<Duration>) -> Duration {
    last.map_or(CREATION_RETRY_MIN, |wait| (wait * 2).min(DISK_FULL_RETRY))
}

/// The wait after a failed creation that holds back a file of this urgency:
/// the backoff step, or only its first for the urgent headroom file.
fn creation_wait(step: Duration, urgent: bool) -> Duration {
    if urgent {
        CREATION_RETRY_MIN
    } else {
        step
    }
}

/// Whether a failed creation (`disk_full`: when, and whether that file was
/// urgent) still holds back a file of the given urgency. A failure at the
/// urgent file's smaller reserve holds back every file; one at the full reserve
/// leaves the urgent file free to try.
fn expansion_paused(disk_full: Option<(Instant, bool)>, urgent: bool) -> bool {
    disk_full
        .is_some_and(|(at, was_urgent)| at.elapsed() < DISK_FULL_RETRY && (was_urgent || !urgent))
}

/// Whether a file of `required` bytes leaves btrfs enough unallocated space to
/// carve a metadata chunk. Assumes single-profile data, the only profile the
/// kernel activates a swap file on. Free space inside data chunks (the estimate minus
/// what is unallocated) takes the file first; only the rest comes out of
/// unallocated space, so a file that fits in the chunks costs nothing here.
fn btrfs_keeps_unallocated(required: u64, unallocated: u64, free_estimated: u64) -> bool {
    const DATA_CHUNK: u64 = 1024 * 1024 * 1024;
    let in_chunks = free_estimated.saturating_sub(unallocated);
    // A spill takes whole data chunks, 1 GiB on all but small filesystems.
    let from_unallocated = required.saturating_sub(in_chunks).div_ceil(DATA_CHUNK) * DATA_CHUNK;
    from_unallocated == 0
        || unallocated.saturating_sub(from_unallocated) >= defaults::SWAPFILE_BTRFS_MIN_UNALLOCATED
}

/// Whether a configured `swapfile_path` is one pre-systemd-swap prepares as
/// well: it refuses whitespace, and a line break would split its reading of the
/// configuration. A symbolic link it names may resolve to any path.
pub(crate) fn configured_path_is_plain(path: &str) -> bool {
    !path.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Reject paths that point at critical system directories or are not absolute.
///
/// Accepts paths under `/`, `/var`, `/home`, `/swap`, `/mnt`, `/media`, `/tmp`,
/// `/run/user` and similar writable locations. Rejects bare system directories
/// such as `/etc`, `/sys`, `/proc`, `/dev`, `/bin`, `/sbin`, `/usr`, `/lib`,
/// `/boot`, and `/run` itself.
pub(crate) fn validate_swapfile_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    // Exact directories that must never be used as a swap directory
    const FORBIDDEN: &[&str] = &[
        "/etc",
        "/sys",
        "/proc",
        "/dev",
        "/run",
        "/bin",
        "/sbin",
        "/usr",
        "/lib",
        "/lib64",
        "/boot",
        "/snap",
        "/lost+found",
    ];
    let path_str = path.to_string_lossy();
    for forbidden in FORBIDDEN {
        if path_str == *forbidden || path_str.starts_with(&format!("{}/", forbidden)) {
            return false;
        }
    }
    true
}

impl SwapFileConfig {
    /// Create config from parsed Config file
    pub fn from_config(config: &Config) -> Result<Self> {
        let path = config
            .get("swapfile_path")
            .unwrap_or(defaults::SWAPFILE_PATH)
            .to_string();
        if !configured_path_is_plain(&path) {
            return Err(SwapFileError::InvalidPath);
        }
        let path = PathBuf::from(path.trim_end_matches('/'));
        if !validate_swapfile_path(&path) {
            return Err(SwapFileError::InvalidPath);
        }

        let chunk_size_str = config
            .get("swapfile_chunk_size")
            .unwrap_or(defaults::SWAPFILE_CHUNK_SIZE)
            .to_string();
        let chunk_size =
            parse_size_shared(&chunk_size_str).map_err(SwapFileError::InvalidChunkSize)?;
        let chunk_size = chunk_size.max(512 * 1024 * 1024);

        let max_count = config
            .get_or("swapfile_max_count", defaults::SWAPFILE_MAX_COUNT)
            .clamp(1, 28);
        let min_count = config.get_or("swapfile_min_count", defaults::SWAPFILE_MIN_COUNT);
        let frequency = config.get_or("swapfile_frequency", defaults::SWAPFILE_FREQUENCY) as u64;
        let frequency = frequency.clamp(1, 86400);

        // Clamp while still u32: `as u8` first wraps, so 300 became 44
        // instead of the documented ceiling.
        let percent = |key: &str, default: u8, min: u32, max: u32| -> u8 {
            config.get_or::<u32>(key, default as u32).clamp(min, max) as u8
        };
        let shrink_threshold = percent(
            "swapfile_shrink_threshold",
            defaults::SWAPFILE_SHRINK_THRESHOLD,
            10,
            50,
        );
        let safe_headroom = percent(
            "swapfile_safe_headroom",
            defaults::SWAPFILE_SAFE_HEADROOM,
            20,
            60,
        );

        Ok(Self {
            path,
            chunk_size,
            max_count,
            min_count,
            free_ram_perc: percent(
                "swapfile_free_ram_perc",
                defaults::SWAPFILE_FREE_RAM_PERC,
                0,
                100,
            ),
            free_swap_perc: percent(
                "swapfile_free_swap_perc",
                defaults::SWAPFILE_FREE_SWAP_PERC,
                0,
                100,
            ),
            remove_free_swap_perc: percent(
                "swapfile_remove_free_swap_perc",
                defaults::SWAPFILE_REMOVE_FREE_SWAP_PERC,
                0,
                100,
            ),
            frequency,
            shrink_threshold,
            safe_headroom,
            min_free_disk: {
                let s = config.get("swapfile_min_free_disk").unwrap_or("").trim();
                let parsed = parse_min_free(s);
                if parsed.is_none() && !s.is_empty() {
                    warn!(
                        "swapFC: swapfile_min_free_disk={:?} is neither a percentage nor a size, \
                         keeping the automatic reserve",
                        s
                    );
                }
                parsed
            },
        })
    }
}

/// SwapFC manager - supports btrfs, ext4, and xfs
pub struct SwapFile {
    config: SwapFileConfig,
    /// How many of our files are active. Not the highest index: contraction
    /// removes whichever file is safest, so the numbers in use have gaps.
    allocated: u32,
    /// True if path is on btrfs (for subvolume/nodatacow handling)
    is_btrfs: bool,
    /// Cooldown: last time a swap file was created (prevents runaway creation)
    last_creation: Option<Instant>,
    /// Escalating cooldown in seconds (doubles on each creation, resets when swap is consumed)
    cooldown_secs: u64,
    /// Previous free_swap percentage (to detect when swap is actually being consumed)
    prev_free_swap: u8,
    /// Whether ZSWAP is active (kernel-level compression with writeback)
    is_zswap_active: bool,
    /// When creating a file last failed, and whether that file was urgent.
    /// Expansion pauses for `DISK_FULL_RETRY` after it, or until one of our
    /// files is removed.
    disk_full: Option<(Instant, bool)>,
    /// When a file last failed past its allocation, and the wait before the
    /// next attempt. Without it each tick wrote, and on ext4 zero-filled,
    /// another file for the same failure.
    creation_retry: Option<(Instant, Duration)>,
}

impl SwapFile {
    /// Create new SwapFC manager
    pub fn new(config: &Config) -> Result<Self> {
        let swapfile_config = SwapFileConfig::from_config(config)?;

        info!(
            "swapFC: chunk={}MB",
            swapfile_config.chunk_size / (1024 * 1024)
        );

        notify_status("Monitoring memory status...");

        // Create parent directories
        makedirs(swapfile_config.path.parent().unwrap_or(Path::new("/")))?;

        // Detect filesystem type
        let fstype = get_fstype(&swapfile_config.path);
        let is_btrfs = fstype.as_deref() == Some("btrfs");

        // Verify supported filesystem
        match fstype.as_deref() {
            Some("btrfs") | Some("ext4") | Some("xfs") => {}
            Some(fs) => {
                warn!(
                    "swapFC: unsupported filesystem '{}', swap files may not work correctly",
                    fs
                );
            }
            None => {
                warn!("swapFC: could not detect filesystem type");
            }
        }

        // Setup swap directory based on filesystem type
        if is_btrfs {
            // For btrfs: create subvolume with nodatacow for swap
            let is_subvolume = is_btrfs_subvolume(&swapfile_config.path);

            if !is_subvolume && swapfile_config.path.is_dir() {
                // An existing directory is kept as it stands, empty or not. It
                // may hold the swap files this instance is about to adopt, or a
                // zram writeback store, and under ProtectSystem=strict a path in
                // ReadWritePaths= is a bind mount that cannot be removed anyway.
                // It goes without the snapshot isolation a subvolume adds; the
                // NOCOW flag below is what swapon needs.
                info!(
                    "swapFC: {:?} is a directory, not a subvolume; using it as it is",
                    swapfile_config.path
                );
            } else if !is_subvolume {
                if swapfile_config.path.exists() {
                    warn!(
                        "swapFC: {:?} is not a directory, removing it",
                        swapfile_config.path
                    );
                    fs::remove_file(&swapfile_config.path)?;
                }
                // Try to create btrfs subvolume
                let created = run_cmd_output(&[
                    "btrfs",
                    "subvolume",
                    "create",
                    &swapfile_config.path.to_string_lossy(),
                ]);

                if let Err(e) = created {
                    warn!("swapFC: btrfs subvolume create failed: {}", e);

                    // Fallback: try creating as regular directory
                    info!("swapFC: falling back to regular directory");
                    fs::create_dir_all(&swapfile_config.path)?;

                    info!(
                        "swapFC: created directory (non-subvolume) at {:?}",
                        swapfile_config.path
                    );
                } else {
                    info!(
                        "swapFC: created btrfs subvolume at {:?}",
                        swapfile_config.path
                    );
                }
            }

            // The kernel refuses to snapshot a subvolume holding an active
            // swap file, and restore points copy those of `/` and `/home`.
            // btrfs gives each subvolume its own device number.
            let device = |path: &Path| fs::metadata(path).ok().map(|meta| meta.dev());
            if !is_btrfs_subvolume(&swapfile_config.path)
                && device(&swapfile_config.path).is_some_and(|dev| {
                    device(Path::new("/")) == Some(dev) || device(Path::new("/home")) == Some(dev)
                })
            {
                return Err(SwapFileError::InSnapshotSubvolume(swapfile_config.path));
            }

            // NOCOW on the directory, so every file created in it inherits it:
            // btrfs refuses swapon on a copy-on-write file, and block allocation
            // during swap writes can deadlock under memory pressure.
            if let Err(e) =
                run_cmd_output(&["chattr", "+C", &swapfile_config.path.to_string_lossy()])
            {
                warn!("swapFC: {}", e);
            }
        } else {
            // For ext4/xfs: just create directory
            if !swapfile_config.path.exists() {
                fs::create_dir_all(&swapfile_config.path)?;
                info!(
                    "swapFC: created swap directory at {:?}",
                    swapfile_config.path
                );
            }
        }

        // The kernel lists a swap file by its resolved path; ours must match
        // for the file to count as active.
        let mut swapfile_config = swapfile_config;
        swapfile_config.path = fs::canonicalize(&swapfile_config.path)?;
        if !validate_swapfile_path(&swapfile_config.path) {
            return Err(SwapFileError::InvalidPath);
        }

        // Check if ZSWAP is active
        let is_zswap_active = crate::zswap::is_enabled();
        if is_zswap_active {
            info!("swapFC: ZSWAP detected active - swapfiles serve as writeback backing");
        }

        Ok(Self {
            config: swapfile_config,
            allocated: 0,
            is_btrfs,
            last_creation: None,
            cooldown_secs: if is_zswap_active { 5 } else { 15 },
            prev_free_swap: 100,
            is_zswap_active,
            disk_full: None,
            creation_retry: None,
        })
    }

    /// Enable zswap mode: set is_zswap_active and adjust cooldown.
    /// Call this BEFORE create_initial_swap() when SwapMode is ZswapSwapfc.
    pub fn enable_zswap_mode(&mut self) {
        if !self.is_zswap_active {
            self.is_zswap_active = true;
            self.cooldown_secs = 5;
            info!(
                "swapFC: ZSWAP mode enabled - initial_count={} chunk={}MB",
                self.config.min_count,
                self.config.chunk_size / (1024 * 1024)
            );
        }
    }

    /// Read information about all swap files from /proc/swaps
    fn get_swapfiles_info(&self) -> Vec<SwapFileInfo> {
        self.own_files(crate::meminfo::active_swaps())
    }

    /// Our files among the kernel's swap areas.
    fn own_files(&self, areas: Vec<crate::meminfo::SwapArea>) -> Vec<SwapFileInfo> {
        let mut files = Vec::new();

        for swap in areas {
            // The kernel prints the path as seen from the mount namespace
            // that ran swapon. Our swapon runs in this unit's namespace, where
            // the swap directory is a mount of its own, so a file a previous
            // instance activated reads `/1` once that instance has exited.
            // Without this the next instance saw none of its files, called
            // them stale and could neither delete nor recreate them.
            let mut path = swap.name;
            if !path.starts_with(&self.config.path) {
                let name = path.to_str().unwrap_or_default().trim_start_matches('/');
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
                    continue; // not ours: only our files are numbered
                }
                path = self.config.path.join(name);
            }

            files.push(SwapFileInfo {
                path,
                size_bytes: swap.size_bytes,
                used_bytes: swap.used_bytes,
                priority: swap.priority,
            });
        }

        // Sort by priority (higher priority first - used first by kernel)
        files.sort_by_key(|f| std::cmp::Reverse(f.priority));
        files
    }

    /// Find a safe candidate for removal
    /// Returns None if no removal is safe
    fn find_safe_removal_candidate<'a>(
        &self,
        files: &'a [SwapFileInfo],
        swap_total: u64,
        swap_free: u64,
    ) -> Option<&'a SwapFileInfo> {
        if files.len() <= self.config.min_count as usize {
            return None; // Don't remove below minimum
        }

        // Find files with low usage (< shrink_threshold%)
        let mut candidates: Vec<&SwapFileInfo> = files
            .iter()
            .filter(|f| f.is_nearly_empty(self.config.shrink_threshold))
            .collect();

        if candidates.is_empty() {
            return None; // No file is empty enough
        }

        // Lowest priority first, then largest: every file sits at -1, and the
        // file kept at `min_count` should be the smallest, not the largest one
        // the last pressure episode added.
        candidates.sort_by_key(|c| (c.priority, std::cmp::Reverse(c.size_bytes)));

        // For each candidate, verify if it's SAFE to remove
        candidates
            .into_iter()
            .find(|&candidate| self.can_safely_remove(candidate, files))
            // Waits for this one instead of trying a smaller file, which would
            // leave the largest as the file kept at `min_count`.
            .filter(|candidate| {
                headroom_survives_removal(
                    candidate.size_bytes,
                    swap_total,
                    swap_free,
                    self.config.chunk_size,
                )
            })
    }

    /// Verify if it's safe to remove a specific file
    /// Safe if: data from the file can be absorbed by others with headroom
    fn can_safely_remove(&self, target: &SwapFileInfo, all_files: &[SwapFileInfo]) -> bool {
        // Calculate free space in OTHER files
        let mut other_total_size: u64 = 0;
        let mut other_total_used: u64 = 0;

        for file in all_files {
            if file.path != target.path {
                other_total_size += file.size_bytes;
                other_total_used += file.used_bytes;
            }
        }

        // If no other files, not safe to remove
        if other_total_size == 0 {
            return false;
        }

        // Free space in other files
        let other_free_space = other_total_size.saturating_sub(other_total_used);

        // Data that needs to be migrated from target file
        let data_to_migrate = target.used_bytes;

        // Verify if there's enough space WITH safety margin
        // Want to maintain at least safe_headroom% free after migration
        let required_headroom = (other_total_size * self.config.safe_headroom as u64) / 100;
        let required_free = data_to_migrate + required_headroom;

        if other_free_space < required_free {
            debug!(
                "swapFC: removing {} not safe - needs {}MB free, has {}MB",
                target.path.display(),
                required_free / (1024 * 1024),
                other_free_space / (1024 * 1024)
            );
            return false;
        }

        true
    }

    /// Remove a specific swap file by path
    fn destroy_swapfile_by_path(&mut self, path: &Path) -> Result<()> {
        // Find which index this file corresponds to
        let file_index = self.find_file_index(path);

        notify_status(&format!("Deallocating swap file {}...", path.display()));

        // First: swapoff (kernel will migrate data to other files)
        if let Err(e) = swapoff(&path.to_string_lossy()) {
            warn!("swapFC: swapoff failed for {}: {}", path.display(), e);
            return Err(SwapFileError::Io(std::io::Error::other("swapoff failed")));
        }

        force_remove(path, false);
        if let Some(unit) = file_index.and_then(|index| own_unit(index, path)) {
            remove_swap_unit(&unit);
        }

        self.allocated = self.allocated.saturating_sub(1);

        info!("swapFC: {} removed successfully", path.display());
        notify_status("Monitoring memory status...");
        Ok(())
    }

    /// Index of one of our swap files: its file name.
    fn find_file_index(&self, path: &Path) -> Option<u32> {
        if path.parent() != Some(self.config.path.as_path()) {
            return None;
        }
        // Only the names this daemon writes: `01` or `+1` would name file 1.
        let name = path.file_name()?.to_str()?;
        let index: u32 = name.parse().ok()?;
        (index > 0 && index.to_string() == name).then_some(index)
    }

    /// Active files that are ours: numbered, in our directory.
    fn own_file_count(&self, files: &[SwapFileInfo]) -> u32 {
        files
            .iter()
            .filter(|f| self.find_file_index(&f.path).is_some())
            .count() as u32
    }

    /// Adopt swap files that already exist from a previous run.
    /// Called before create_initial_swap() so we never swapoff active files on restart.
    fn adopt_existing_swapfiles(&mut self) {
        let count = self.own_file_count(&self.get_swapfiles_info());
        if count > 0 {
            info!("swapFC: adopting {} existing file(s)", count);
            self.allocated = count;
        }
    }

    /// Create initial swap files (needed for zswap backing / zram overflow)
    pub fn create_initial_swap(&mut self) -> Result<()> {
        // Adopt any files left from a previous run before creating new ones.
        // This prevents swapping off active files under memory pressure on restart.
        self.adopt_existing_swapfiles();

        // After adoption, eagerly shed empty surplus files without waiting for the
        // 60-second contraction cooldown. Prevents accumulating ghost swapfiles from
        // previous sessions (e.g. benchmarks) that left multiple empty files active.
        if self.allocated > self.config.min_count {
            self.shed_excess_empty_adopted();
        }

        // Remove physical files in our directory that are NOT in /proc/swaps.
        // These are stale from crashes or force-reboots and waste disk space.
        self.remove_inactive_files(&self.get_swapfiles_info());

        while self.allocated < self.config.min_count {
            if let Err(e) = self.create_swapfile(self.config.chunk_size, false) {
                warn!(
                    "swapFC: initial swap creation stopped at {}/{}: {}",
                    self.allocated, self.config.min_count, e
                );
                break;
            }
        }
        if self.allocated == 0 {
            return Err(SwapFileError::NoSpace);
        }

        Ok(())
    }

    /// Remove empty adopted swapfiles above min_count at startup (no cooldown).
    /// Largest first, as in the monitor, so the smallest is the one kept.
    fn shed_excess_empty_adopted(&mut self) {
        // The same RAM guard as the monitor's contraction. A restart no longer
        // swaps anything off, so it can land under load: measured on the
        // notebook, file #2 went at 4% free RAM and the emergency path created
        // it again seconds later.
        let ram_comfortable =
            MemInfo::read().is_ok_and(|m| m.free_ram_percent() > self.config.free_ram_perc);
        if !ram_comfortable {
            return;
        }
        let swap_files = self.get_swapfiles_info();

        let mut to_remove: Vec<&SwapFileInfo> =
            swap_files.iter().filter(|f| f.used_bytes == 0).collect();
        to_remove.sort_by_key(|f| std::cmp::Reverse(f.size_bytes));

        for file in to_remove {
            // Read again for each file: the one just removed took its free swap.
            let headroom_survives = MemInfo::read().is_ok_and(|m| {
                headroom_survives_removal(
                    file.size_bytes,
                    m.swap_total,
                    m.swap_free,
                    self.config.chunk_size,
                )
            });
            if self.allocated <= self.config.min_count || !headroom_survives {
                break;
            }
            info!(
                "swapFC: startup cleanup: removing empty surplus file {} ({} active, min {})",
                file.path.display(),
                self.allocated,
                self.config.min_count
            );
            let _ = self.destroy_swapfile_by_path(&file.path);
        }
    }

    /// Our numbered files in the swap directory that the kernel does not list.
    fn inactive_files(&self, active: &[SwapFileInfo]) -> Vec<(u32, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(&self.config.path) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.path())
            .filter(|path| active.iter().all(|f| &f.path != path))
            .filter_map(|path| Some((self.find_file_index(&path)?, path)))
            .collect()
    }

    /// Remove our files the kernel does not list, with their units: left by a
    /// crash, a reboot, a swapon that failed or a swapoff run by hand. A file
    /// goes only when a fresh read of /proc/swaps still leaves it out and
    /// systemd holds its unit stopped: a start job may still be activating it.
    fn remove_inactive_files(&self, active: &[SwapFileInfo]) {
        for (index, path) in self.inactive_files(active) {
            let Ok(areas) = crate::meminfo::read_active_swaps() else {
                return;
            };
            if self.own_files(areas).iter().any(|f| f.path == path) {
                continue;
            }
            let unit = own_unit(index, &path);
            let unit_name = unit
                .as_deref()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned());
            if unit_name.as_deref().is_some_and(|name| !unit_stopped(name)) {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => info!("swapFC: removed {}: not in use as swap", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    warn!("swapFC: cannot remove {}: {}", path.display(), e);
                    continue;
                }
            }
            if let (Some(unit), Some(unit_name)) = (unit, unit_name) {
                remove_swap_unit(&unit);
                let _ = systemctl(SystemctlAction::ResetFailed, &unit_name);
            }
        }
    }

    /// Run the swap monitoring loop with controlled expansion/contraction
    ///
    /// Adds a file when all swap runs out while RAM is short, or when our own
    /// files fill up. Removes one when our files are mostly free, RAM is not
    /// short and the swap left keeps its headroom.
    pub fn run(&mut self) -> Result<()> {
        notify_ready();

        // Woken early when memory pressure starts; see `PressureWait`.
        let pressure = crate::meminfo::PressureWait::new();
        let mut backoff =
            crate::meminfo::Backoff::new(Duration::from_secs(self.config.frequency), &pressure);
        let mut settled = false;
        // (free RAM %, effective SwapFree MB, used MB of our files) at the last check.
        let mut last_reading: Option<(u8, u64, u64)> = None;

        loop {
            let woke = pressure.wait(backoff.next(settled));

            if is_shutdown() {
                break;
            }

            // Use zswap-aware swap calculation: pages in zswap RAM pool
            // are NOT consuming disk swap, so don't count them as "used"
            let usage = MemInfo::read().ok();
            let free_swap = usage.map_or(100, |m| m.free_swap_percent_effective());
            let free_ram = usage.map_or(100, |m| m.free_ram_percent());

            // Get individual file statistics from /proc/swaps
            let swap_files = self.get_swapfiles_info();
            // What is active, not what was asked for: a file whose activation
            // failed must not count toward `max_count`, or no trigger could
            // replace it.
            self.allocated = self.own_file_count(&swap_files);
            self.remove_inactive_files(&swap_files);

            // How full OUR files are, from their own /proc/swaps rows.
            //
            // `free_swap` above is a fraction of SwapTotal, and SwapTotal is
            // dominated by zram: at a zram disksize of 150% of RAM it is 46 GB
            // of the 47 GB total, so the figure reports how empty zram is and
            // says nothing about disk. Two decisions below were reading it and
            // both were wrong in the same direction. Growth asked for
            // `free_swap` under 40%, which needs zram 60% full -- around 28 GB
            // of compressed pages, more than a 31 GB host can hold -- so it
            // never fired and only the RAM emergency path ever created a file.
            // Removal asked for `free_swap` above 70%, which is true whenever
            // zram is under 30% full, so it deleted the disk chunk while RAM
            // was already short. Observed on one host: the last chunk went at
            // 13:57:06 on a `free_swap=71%` reading and the reclaim deadlock
            // followed at 15:23:15 with 512 MB of disk swap left.
            let disk_free_percent: u8 = {
                let total: u64 = swap_files.iter().map(|f| f.size_bytes).sum();
                let used: u64 = swap_files.iter().map(|f| f.used_bytes).sum();
                if total == 0 {
                    100
                } else {
                    ((total.saturating_sub(used) * 100) / total).min(100) as u8
                }
            };

            // Settled: RAM within a point and swap within 64 MB of the last
            // check, and every expansion trigger clear by a margin, since a
            // long wait leaves kswapd room to fill a file without a stall:
            // RAM more than 5 points above `free_ram_perc`, SwapFree above
            // twice the headroom floor, our files at least 10 points above
            // `free_swap_perc` free and not all 75% full.
            let reading = (
                free_ram,
                usage.as_ref().map_or(0, |u| u.swap_free / MB),
                swap_files.iter().map(|f| f.used_bytes).sum::<u64>() / MB,
            );
            let far_from_triggers = free_ram > self.config.free_ram_perc.saturating_add(5)
                && usage.as_ref().is_some_and(|u| {
                    // With no swap at all, only RAM can trigger a file: waiting
                    // on SwapFree would keep a host with no files at 1 s.
                    (u.swap_total == 0 && swap_files.is_empty())
                        || u.swap_free > 2 * headroom_floor(u.swap_total, self.config.chunk_size)
                })
                && disk_free_percent >= self.config.free_swap_perc.saturating_add(10)
                && (swap_files.is_empty() || swap_files.iter().any(|f| f.usage_percent() < 75));
            settled = !woke && far_from_triggers && swap_held_still(last_reading, reading);
            last_reading = Some(reading);

            // Cooldown: prevent creating swapfiles too fast
            // ZSWAP: shorter cooldown since writeback consumes swapfiles quickly
            let cooldown_ok = self
                .last_creation
                .map(|t| t.elapsed() >= Duration::from_secs(self.cooldown_secs))
                .unwrap_or(true);

            // Emergency cooldown: short 5s for critical RAM/zswap situations
            let emergency_cooldown_ok = self
                .last_creation
                .map(|t| t.elapsed() >= Duration::from_secs(5))
                .unwrap_or(true);

            // Detect if swap is being actively consumed (free_swap dropped)
            // If so, the previous creation was justified — reset cooldown
            if free_swap < self.prev_free_swap.saturating_sub(5) {
                // Free swap dropped by more than 5% — swap is being consumed, reset cooldown
                self.cooldown_secs = 30;
            }
            self.prev_free_swap = free_swap;

            // EXPANSION TRIGGERS, in every mode. With zswap each stored page
            // holds a slot in these files, so their fill is what zswap uses up.
            // Zswap mode used to skip all of this and grow only through the
            // removed sparse loop path, which left it at `min_count` files.
            if self.allocated < self.config.max_count {
                // Count files with no data yet to avoid pre-allocating more than needed
                let unused_count = swap_files.iter().filter(|f| f.used_bytes == 0).count();

                // HEADROOM TRIGGER: the whole swap stack is running out while
                // RAM is short. systemd-oomd's `ManagedOOMSwap=kill` acts once
                // MemAvailable and SwapFree are both under 10% of their totals
                // (SwapUsedLimit=90%), so the disk tier has to grow before that
                // line, not after. The old gate -- free RAM under 10% and
                // SwapFree under two chunks -- sat past it: 1 GB of a 16.8 GB
                // stack is 94% used, and on the reference host oomd killed the
                // browser in the same second the emergency file was created.
                //
                // Both halves are needed. These files sit at priority -1, below
                // zram, so while the stack has headroom every page goes to zram
                // and a new file stays at Used=0; contraction then deletes it
                // and the next tick recreates it (observed: 9 creates, 7 deletes
                // in one boot, none ever used). Keying on the whole stack keeps
                // the file for when zram is nearly spent. RAM hovering at
                // `free_ram_perc` crosses that line every minute, so what keeps
                // the two from flapping is `headroom_survives_removal`.
                let (swap_total, swap_free) = usage
                    .as_ref()
                    .map(|u| (u.swap_total, u.swap_free))
                    .unwrap_or((0, u64::MAX));
                let floor = headroom_floor(swap_total, self.config.chunk_size);
                if free_ram <= self.config.free_ram_perc
                    && swap_free < floor
                    && unused_count < 2
                    && emergency_cooldown_ok
                    && !self.expansion_held(true)
                    && swap_area_free()
                {
                    // One file sized to restore the headroom, not a 512 MB
                    // chunk every 5 s: the reference load moved 4 GB into swap
                    // in 30 s.
                    let size = self.file_size(
                        headroom_file_size(floor, swap_free, self.config.chunk_size),
                        true,
                    );
                    info!(
                        "swapFC: swap headroom low! free_ram={}% swap_free={}MB/{}MB - creating {}MB",
                        free_ram,
                        swap_free / MB,
                        swap_total / MB,
                        size / MB
                    );
                    settled = false;
                    if self.create_swapfile(size, true).is_ok() {
                        self.last_creation = Some(Instant::now());
                        self.cooldown_secs = 30;
                    }
                    continue;
                }

                let swap_threshold = self.config.free_swap_perc;

                let routine_size = || {
                    let own_total = swap_files.iter().map(|f| f.size_bytes).sum();
                    self.file_size(routine_file_size(own_total, self.config.chunk_size), false)
                };

                // STRESS TRIGGER: existing files filling up (bypasses long cooldown).
                let files_stressed =
                    !swap_files.is_empty() && swap_files.iter().all(|f| f.usage_percent() >= 85);

                // `files_stressed` already means every file we own is 85% full,
                // so the extra `free_swap` term added nothing but the chance to
                // veto a justified expansion on a reading about zram.
                if files_stressed
                    && unused_count < 2
                    && emergency_cooldown_ok
                    && !self.expansion_held(false)
                    && swap_area_free()
                {
                    info!(
                        "swapFC: all {} file(s) >= 85% full, disk_free={}% - expanding (stress trigger)",
                        swap_files.len(),
                        disk_free_percent
                    );
                    settled = false;
                    if self.create_swapfile(routine_size(), false).is_ok() {
                        self.last_creation = Some(Instant::now());
                        self.cooldown_secs = 30;
                    }
                    continue;
                }

                // NORMAL TRIGGER: our own disk swap running low.
                if cooldown_ok
                    && disk_free_percent < swap_threshold
                    && unused_count < 2
                    && !self.expansion_held(false)
                    && swap_area_free()
                {
                    info!(
                        "swapFC: disk swap pressure! disk_free={}% < {}% (thresh) - expanding (cooldown={}s)",
                        disk_free_percent, swap_threshold, self.cooldown_secs
                    );
                    settled = false;
                    if self.create_swapfile(routine_size(), false).is_ok() {
                        self.last_creation = Some(Instant::now());
                        self.cooldown_secs = (self.cooldown_secs * 2).min(120);
                    }
                    continue;
                }
            }

            // CONTRACTION DECISION: check if swap is abundant enough to remove files
            if self.allocated > self.config.min_count {
                // ZSWAP: must always keep at least 2 unused reserve files.
                // Never remove if it would drop below the reserve threshold.
                if self.is_zswap_active {
                    let unused_count = swap_files.iter().filter(|f| f.used_bytes == 0).count();
                    if unused_count <= 2 {
                        // At or below minimum reserve — skip contraction
                        continue;
                    }
                }

                // ZSWAP: be conservative — swapfiles are writeback targets.
                let remove_threshold = if self.is_zswap_active {
                    85
                } else {
                    self.config.remove_free_swap_perc
                };

                // ZSWAP: 5 minutes minimum cooldown to prevent create-remove cycles
                let removal_cooldown_secs = if self.is_zswap_active { 300 } else { 60 };
                let removal_cooldown_ok = self
                    .last_creation
                    .map(|t| t.elapsed() >= Duration::from_secs(removal_cooldown_secs))
                    .unwrap_or(true);

                // Shed a file only when OUR files are the thing that is idle,
                // and only while RAM is still comfortable. The reading used to
                // be `free_swap`, so a mostly-empty zram read as abundant swap
                // and the chunk went away exactly when RAM was getting short.
                let ram_comfortable = free_ram > self.config.free_ram_perc;
                if disk_free_percent > remove_threshold && ram_comfortable && removal_cooldown_ok {
                    let (swap_total, swap_free) = usage
                        .as_ref()
                        .map_or((0, 0), |u| (u.swap_total, u.swap_free));
                    if let Some(candidate) =
                        self.find_safe_removal_candidate(&swap_files, swap_total, swap_free)
                    {
                        info!(
                            "swapFC: disk_free={}% > {}% (thresh), free_ram={}%, removing {} (usage: {}%)",
                            disk_free_percent,
                            remove_threshold,
                            free_ram,
                            candidate.path.display(),
                            candidate.usage_percent()
                        );
                        let path = candidate.path.clone();
                        settled = false;
                        if self.destroy_swapfile_by_path(&path).is_ok() {
                            self.disk_full = None; // Space freed, allow expansion again
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// `wanted` where the file is preallocated and the filesystem keeps its
    /// reserve with it, else one chunk: zero-filling gigabytes elsewhere would
    /// add writeback under pressure.
    fn file_size(&self, wanted: u64, urgent: bool) -> u64 {
        if wanted > self.config.chunk_size
            && self.is_btrfs
            && self.space_refusal(wanted, urgent).is_none()
        {
            wanted
        } else {
            self.config.chunk_size
        }
    }

    /// Why a file of `required_size` cannot be created and still leave the
    /// filesystem its reserve, or None when it can. The reserve is what has to survive the
    /// allocation, so it scales with the filesystem and not with the file.
    ///
    /// An `urgent` file, the headroom ahead of systemd-oomd's limit, keeps only
    /// the 1 GiB floor of the automatic reserve: losing a process costs more
    /// than a fuller disk. An explicit `swapfile_min_free_disk` holds for both.
    fn space_refusal(&self, required_size: u64, urgent: bool) -> Option<String> {
        let stat = match nix::sys::statvfs::statvfs(&self.config.path) {
            Ok(stat) => stat,
            Err(e) => return Some(format!("statvfs failed: {}", e)),
        };

        let block_size = stat.block_size();
        let free = stat.blocks_available() * block_size;
        let total = stat.blocks() * block_size;
        let reserve = match self.config.min_free_disk {
            None if urgent => defaults::SWAPFILE_MIN_FREE_FLOOR,
            configured => resolve_min_free(total, configured),
        };

        if free < required_size.saturating_add(reserve) {
            return Some(format!(
                "{}MB free, {}MB reserve to keep",
                free / MB,
                reserve / MB
            ));
        }

        // btrfs reports space inside allocated data chunks as free even when
        // nothing is left to carve a metadata chunk from. Writing into that
        // window is how a filesystem ends up ENOSPC with free space showing,
        // so ask btrfs directly rather than trusting statvfs alone. `timeout`
        // bounds a hang that a signal can end, so a stuck ioctl does not stall
        // the monitor, which also creates the headroom file.
        if self.is_btrfs {
            let path = self.config.path.to_string_lossy();
            let usage = run_cmd_output(&[
                "timeout",
                "-k",
                "1",
                "5",
                "btrfs",
                "filesystem",
                "usage",
                "-b",
                &path,
            ]);
            match usage.ok().as_deref().and_then(parse_btrfs_usage) {
                Some((unallocated, free_estimated)) => {
                    if !btrfs_keeps_unallocated(required_size, unallocated, free_estimated) {
                        return Some(format!(
                            "btrfs would keep under {}MB unallocated ({}MB now)",
                            defaults::SWAPFILE_BTRFS_MIN_UNALLOCATED / MB,
                            unallocated / MB
                        ));
                    }
                }
                None => warn!(
                    "swapFC: could not read `btrfs filesystem usage` for {}, checking free space only",
                    path
                ),
            }
        }

        None
    }

    fn create_swapfile(&mut self, chunk_size: u64, urgent: bool) -> Result<()> {
        // The lowest number no active file of ours holds. `allocated + 1` was
        // used before, and after contraction left only `/swapfile/3` a restart
        // counted three files and shed the one real file as surplus.
        // A numbered file still on disk keeps its index: it may have a start
        // job running.
        let on_disk: Vec<PathBuf> = fs::read_dir(&self.config.path)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<_>>()?;
        let in_use: Vec<u32> = self
            .get_swapfiles_info()
            .into_iter()
            .map(|f| f.path)
            .chain(on_disk)
            .filter_map(|path| self.find_file_index(&path))
            .collect();
        let index = (1..).find(|n| !in_use.contains(n)).unwrap_or(1);

        if let Some(reason) = self.space_refusal(chunk_size, urgent) {
            warn!(
                "swapFC: no room for a {}MB file: {} - pausing expansion for {}s",
                chunk_size / MB,
                reason,
                DISK_FULL_RETRY.as_secs()
            );
            self.disk_full = Some((Instant::now(), urgent));
            return Err(SwapFileError::NoSpace);
        }

        notify_status(&format!(
            "Allocating swap file #{} ({}MB)...",
            index,
            chunk_size / (1024 * 1024)
        ));
        self.allocated += 1;

        let swapfile_path = self.config.path.join(index.to_string());

        // One cleanup for every failure: a partial file would hold disk space
        // and the counters would name a swap file that does not exist.
        info!(
            "swapFC: creating preallocated file #{} ({}MB)",
            index,
            chunk_size / MB
        );
        if let Err(e) = self.allocate_file(&swapfile_path, chunk_size) {
            // The space check is a snapshot; other writers can fill the
            // filesystem before the file does. Pause as for a refused check, or
            // the next tick writes the same zeros again.
            warn!(
                "swapFC: could not fill {}: {} - pausing expansion for {}s",
                swapfile_path.display(),
                e,
                DISK_FULL_RETRY.as_secs()
            );
            force_remove(&swapfile_path, false);
            self.allocated -= 1;
            self.disk_full = Some((Instant::now(), urgent));
            return Err(e);
        }
        let swapfile = swapfile_path.to_string_lossy().to_string();

        // mkswap
        let fs_label = format!("SWAP_btrfs_{}", index);
        let unit_name = run_cmd_output(&["mkswap", "-L", &fs_label, &swapfile])
            .map_err(SwapFileError::from)
            .and_then(|_| {
                let tag = format!("swapfile_{}", index);
                gen_swap_unit(Path::new(&swapfile), None, None, None, &tag)
                    .map_err(SwapFileError::from)
            });
        let unit_name = match unit_name {
            Ok(unit_name) => unit_name,
            Err(e) => {
                force_remove(&swapfile_path, false);
                self.allocated -= 1;
                self.hold_creation_after_failure(urgent);
                return Err(e);
            }
        };

        match activate_swap(&swapfile, None, false, &unit_name) {
            Ok(()) => {}
            // No backoff: the triggers ask the kernel for a free area first.
            Err(SystemdError::NoSwapArea) => {
                info!(
                    "swapFC: removing {}: the kernel has no swap area left for it",
                    swapfile_path.display()
                );
                force_remove(&swapfile_path, false);
                self.allocated -= 1;
                return Err(SystemdError::NoSwapArea.into());
            }
            // The file stays for the next pass, which removes it unless systemd
            // still runs its start job.
            Err(e) => {
                self.hold_creation_after_failure(urgent);
                return Err(e.into());
            }
        }

        self.creation_retry = None;
        notify_status("Monitoring memory status...");
        Ok(())
    }

    /// Whether expansion waits: after a refused or failed allocation, or a file
    /// that failed past it. The urgent headroom file waits only the first step
    /// of the backoff, the cooldown a success would impose: a formatter that
    /// recovered must not leave it out for a minute.
    fn expansion_held(&self, urgent: bool) -> bool {
        expansion_paused(self.disk_full, urgent)
            || self
                .creation_retry
                .is_some_and(|(at, wait)| at.elapsed() < creation_wait(wait, urgent))
    }

    /// Starts the next backoff step and logs the wait that applies to a file of
    /// the same urgency.
    fn hold_creation_after_failure(&mut self, urgent: bool) {
        let wait = next_creation_retry(self.creation_retry.map(|(_, wait)| wait));
        warn!(
            "swapFC: swap file creation failed; next attempt in {}s",
            creation_wait(wait, urgent).as_secs()
        );
        self.creation_retry = Some((Instant::now(), wait));
    }

    /// Create `swapfile_path` and reserve `chunk_size` bytes for it. The caller
    /// removes the file on error.
    fn allocate_file(&self, swapfile_path: &Path, chunk_size: u64) -> Result<()> {
        // Create file with secure permissions (0600)
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(swapfile_path)?;
        }

        // NOCOW on btrfs — prevents deadlock under memory pressure.
        if self.is_btrfs {
            if let Err(e) = run_cmd_output(&["chattr", "+C", &swapfile_path.to_string_lossy()]) {
                warn!("swapFC: {}", e);
            }
        }

        // Btrfs supports preallocated NOCOW swapfiles. Avoid writing the
        // entire file under memory pressure just to reserve its extents.
        if self.is_btrfs {
            run_cmd_output(&[
                "fallocate",
                "--length",
                &chunk_size.to_string(),
                "--",
                &swapfile_path.to_string_lossy(),
            ])?;
        } else {
            use std::io::Write;
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(swapfile_path)?;
            let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, f);
            let zeros = vec![0u8; 1024 * 1024];
            let chunks = chunk_size / (1024 * 1024);
            for _ in 0..chunks {
                writer.write_all(&zeros)?;
            }
            let remainder = (chunk_size % (1024 * 1024)) as usize;
            if remainder > 0 {
                writer.write_all(&vec![0u8; remainder])?;
            }
            writer.flush()?;
        }
        Ok(())
    }
}

/// The unit `gen_swap_unit` wrote for swap file `index` at `path`.
fn own_unit(index: u32, path: &Path) -> Option<PathBuf> {
    // The whole tag line: a substring test for `swapfile_1` also matched
    // `swapfile_12` and deleted that file's unit instead. The path tells
    // apart a unit left from another `swapfile_path` with the same number.
    let tag_line = format!("# Tag=swapfile_{}", index);
    let what_line = format!("What={}", path.display());
    crate::helpers::find_swap_units()
        .into_iter()
        .find(|unit| {
            crate::helpers::read_file(unit).is_ok_and(|content| {
                content.lines().any(|line| line.trim() == tag_line)
                    && content.lines().any(|line| line.trim() == what_line)
            })
        })
        .map(PathBuf::from)
}

/// Check if path is a btrfs subvolume
fn is_btrfs_subvolume(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }

    run_cmd_output(&["btrfs", "subvolume", "show", &path.to_string_lossy()]).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Free space reserve ───────────────────────────────────────────────────

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn reserve_is_a_percentage_between_the_bounds() {
        assert_eq!(resolve_min_free(100 * GIB, None), 5 * GIB);
    }

    #[test]
    fn reserve_floors_on_small_filesystems() {
        // 5% of 8 GiB is 409 MiB, under one btrfs metadata chunk plus its
        // global reserve, so the floor takes over.
        assert_eq!(resolve_min_free(8 * GIB, None), GIB);
        assert_eq!(resolve_min_free(GIB, None), GIB);
    }

    #[test]
    fn reserve_caps_on_large_filesystems() {
        // 5% of 4 TiB would withhold 200 GiB for no additional safety.
        assert_eq!(resolve_min_free(4096 * GIB, None), 8 * GIB);
    }

    #[test]
    fn reserve_honours_an_explicit_size_or_percentage() {
        assert_eq!(resolve_min_free(100 * GIB, parse_min_free("2G")), 2 * GIB);
        assert_eq!(resolve_min_free(100 * GIB, parse_min_free("10%")), 10 * GIB);
        // An explicit value is not clamped: the admin has made the call.
        assert_eq!(
            resolve_min_free(4096 * GIB, parse_min_free("50%")),
            2048 * GIB
        );
        assert_eq!(
            resolve_min_free(100 * GIB, parse_min_free("64M")),
            64 * 1024 * 1024
        );
    }

    #[test]
    fn reserve_rejects_nonsense() {
        assert_eq!(parse_min_free("banana"), None);
        assert_eq!(parse_min_free("%"), None);
        assert_eq!(parse_min_free("101%"), None);
        assert_eq!(parse_min_free(""), None);
    }

    #[test]
    fn routine_files_reach_31_gb_in_eleven() {
        let chunk = 512 * MB;
        assert_eq!(routine_file_size(0, chunk), chunk);
        assert_eq!(routine_file_size(3 * MB, chunk), chunk);
        assert_eq!(routine_file_size(2 * GIB + 3, chunk), GIB + MB);
        let (mut total, mut files) = (chunk, 1);
        while total < 31 * GIB {
            let size = routine_file_size(total, chunk);
            assert_eq!(size % MB, 0);
            total += size;
            files += 1;
        }
        assert_eq!(files, 11);
    }

    #[test]
    fn urgent_file_waits_only_the_first_step() {
        // The wait the failure message names is the one the trigger observes.
        assert_eq!(creation_wait(DISK_FULL_RETRY, true), CREATION_RETRY_MIN);
        assert_eq!(creation_wait(DISK_FULL_RETRY, false), DISK_FULL_RETRY);
    }

    #[test]
    fn failed_creation_waits_double_up_to_a_minute() {
        let mut last = None;
        let waits: Vec<u64> = (0..6)
            .map(|_| {
                let wait = next_creation_retry(last);
                last = Some(wait);
                wait.as_secs()
            })
            .collect();
        assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
    }

    fn swapfc() -> SwapFile {
        SwapFile {
            config: SwapFileConfig::from_config(&cfg(&[])).unwrap(),
            allocated: 1,
            is_btrfs: false,
            last_creation: None,
            cooldown_secs: 15,
            prev_free_swap: 100,
            is_zswap_active: false,
            disk_full: None,
            creation_retry: None,
        }
    }

    #[test]
    fn contraction_removes_the_largest_idle_file_first() {
        let files: Vec<SwapFileInfo> = [("/swapfile/1", 512), ("/swapfile/9", 7500)]
            .iter()
            .map(|&(p, mb)| SwapFileInfo {
                path: PathBuf::from(p),
                priority: -1,
                ..info(mb * MB, 0)
            })
            .collect();
        let candidate = swapfc().find_safe_removal_candidate(&files, 20_000 * MB, 20_000 * MB);
        assert_eq!(
            candidate.map(|f| f.path.as_path()),
            Some(Path::new("/swapfile/9"))
        );
    }

    /// The sizes one laptop logged while it recreated a file every minute.
    #[test]
    fn headroom_file_outlives_a_ram_dip() {
        let chunk = 512 * MB;
        let (total, free) = (27_109 * MB, 3_641 * MB);
        let size = headroom_file_size(headroom_floor(total, chunk), free, chunk);
        let files = [
            info(4_127 * MB, 600 * MB),
            SwapFileInfo {
                path: PathBuf::from("/swapfile/2"),
                ..info(size, 0)
            },
        ];
        let removable = |free: u64| {
            swapfc()
                .find_safe_removal_candidate(&files, total + size, free)
                .map(|f| f.path.clone())
        };
        assert_eq!(removable(free + size), None);
        // Twice 15% of the 27109 MB left without it is 8132 MB. At 8100 MB the
        // smaller file could go, but then the largest would be the one kept.
        assert_eq!(removable(8_100 * MB + size), None);
        assert_eq!(
            removable(8_200 * MB + size),
            Some(PathBuf::from("/swapfile/2"))
        );
    }

    #[test]
    fn small_hosts_shed_the_headroom_file() {
        // (swap left without the file, SwapFree needed there) in MB, with
        // 512 MB chunks: 70% of the swap left, never under two chunks.
        for (left, needed) in [(2303, 1612), (1463, 1024)] {
            let size = 1090;
            let survives = |free: u64| {
                headroom_survives_removal(
                    size * MB,
                    (left + size) * MB,
                    (free + size) * MB,
                    512 * MB,
                )
            };
            assert!(survives(needed + 1), "{left} MB left, {needed} MB free");
            assert!(!survives(needed - 1), "{left} MB left, under {needed} MB");
        }
        // Two chunks is the least the trigger accepts, so even 1000 MB left
        // entirely free would bring the file back.
        assert!(!headroom_survives_removal(
            512 * MB,
            1512 * MB,
            1512 * MB,
            512 * MB
        ));
    }

    #[test]
    fn inactive_files_are_our_unlisted_ones() {
        let dir = tempfile::tempdir().unwrap();
        // `01` and `+1` would parse as file 1, which is active.
        for name in ["1", "4", "0", "01", "+1", "zram-writeback-1"] {
            fs::write(dir.path().join(name), b"").unwrap();
        }
        fs::create_dir(dir.path().join("5")).unwrap();
        let mut swapfc = swapfc();
        swapfc.config.path = dir.path().to_path_buf();
        let active = [SwapFileInfo {
            path: dir.path().join("1"),
            ..info(512 * MB, 0)
        }];
        assert_eq!(
            swapfc.inactive_files(&active),
            vec![(4, dir.path().join("4"))]
        );
    }

    #[test]
    fn only_numbered_files_count_as_ours() {
        let files: Vec<SwapFileInfo> =
            ["/swapfile/1", "/swapfile/extra", "/swapfile/12", "/other/3"]
                .iter()
                .map(|p| SwapFileInfo {
                    path: PathBuf::from(p),
                    ..info(0, 0)
                })
                .collect();
        assert_eq!(swapfc().own_file_count(&files), 2);
    }

    #[test]
    fn failed_creation_holds_every_trigger() {
        let mut swapfc = swapfc();
        assert!(!swapfc.expansion_held(true));
        swapfc.hold_creation_after_failure(false);
        assert!(swapfc.expansion_held(true) && swapfc.expansion_held(false));
        let Some(old) = Instant::now().checked_sub(CREATION_RETRY_MIN) else {
            return; // Boot too recent to go back five seconds.
        };
        swapfc.creation_retry = Some((old, CREATION_RETRY_MIN));
        assert!(!swapfc.expansion_held(true));
        // After failures in a row, routine files wait out the longer backoff;
        // the urgent one only the first step.
        swapfc.creation_retry = Some((old, DISK_FULL_RETRY));
        assert!(swapfc.expansion_held(false));
        assert!(!swapfc.expansion_held(true));
    }

    // ── btrfs unallocated ────────────────────────────────────────────────────

    #[test]
    fn full_reserve_failure_spares_headroom() {
        let now = Instant::now();
        assert!(!expansion_paused(None, false));
        assert!(expansion_paused(Some((now, false)), false));
        assert!(!expansion_paused(Some((now, false)), true));
        assert!(expansion_paused(Some((now, true)), false));
        assert!(expansion_paused(Some((now, true)), true));
        let Some(old) = now.checked_sub(DISK_FULL_RETRY) else {
            return; // Boot too recent to go back a minute.
        };
        assert!(!expansion_paused(Some((old, true)), true));
    }

    #[test]
    fn parses_btrfs_usage() {
        let out = "\
Overall:
    Device size:                 999930462208
    Device allocated:            901976686592
    Device unallocated:           97953775616
    Used:                        870399021056
    Free (estimated):            120930316288      (min: 120930316288)
";
        assert_eq!(parse_btrfs_usage(out), Some((97953775616, 120930316288)));
    }

    #[test]
    fn btrfs_usage_absent_when_unparseable() {
        assert_eq!(parse_btrfs_usage(""), None);
        assert_eq!(
            parse_btrfs_usage("    Device unallocated:\t  91.23GiB\n    Free (estimated): 1\n"),
            None
        );
    }

    #[test]
    fn btrfs_file_in_chunks_costs_nothing() {
        // 512 MB fits in the 2 GiB free inside data chunks: allowed even with
        // unallocated space already under the floor.
        assert!(btrfs_keeps_unallocated(
            512 * MB,
            512 * MB,
            512 * MB + 2 * GIB
        ));
        // A 512 MB spill takes a 1 GiB chunk: out of 2 GiB unallocated that
        // leaves 1 GiB, allowed; out of 1.5 GiB it leaves 512 MB, refused.
        assert!(btrfs_keeps_unallocated(GIB, 2 * GIB, 2 * GIB + 512 * MB));
        assert!(!btrfs_keeps_unallocated(
            GIB,
            3 * GIB / 2,
            3 * GIB / 2 + 512 * MB
        ));
    }

    // ── SwapFileInfo ─────────────────────────────────────────────────────────

    fn info(size: u64, used: u64) -> SwapFileInfo {
        SwapFileInfo {
            path: PathBuf::from("/swapfile/1"),
            size_bytes: size,
            used_bytes: used,
            priority: 0,
        }
    }

    #[test]
    fn swap_held_still_thresholds() {
        // swap.conf(5): a point of RAM, 64 MB of swap.
        assert!(!swap_held_still(None, (50, 1000, 100)));
        assert!(swap_held_still(Some((50, 1000, 100)), (51, 1063, 37)));
        assert!(!swap_held_still(Some((50, 1000, 100)), (52, 1000, 100)));
        assert!(!swap_held_still(Some((50, 1000, 100)), (50, 1064, 100)));
        assert!(!swap_held_still(Some((50, 1000, 100)), (50, 1000, 164)));
    }

    #[test]
    fn headroom_file_doubles_the_floor() {
        // The 2026-09-27 kill: 16.8 GB of swap with 1 GB free. 15% binds.
        let (total, free) = (16_875_577_344u64, 1_013_567_488u64);
        let floor = headroom_floor(total, 512 * MB);
        assert_eq!(floor, total / 100 * 15);
        let size = headroom_file_size(floor, free, 512 * MB);
        assert_eq!(size % MB, 0);
        assert!((0..MB).contains(&(free + size - 2 * floor)));
    }

    #[test]
    fn small_hosts_double_the_two_chunk_floor() {
        // The notebook: 2303 MB of swap, 809 MB free when the trigger fired.
        let floor = headroom_floor(2303 * MB, 512 * MB);
        assert_eq!(floor, 1024 * MB);
        assert_eq!(headroom_file_size(floor, 809 * MB, 512 * MB), 1239 * MB);
    }

    #[test]
    fn headroom_file_is_never_below_one_chunk() {
        assert_eq!(headroom_file_size(1024 * MB, 2048 * MB, 512 * MB), 512 * MB);
        assert_eq!(headroom_file_size(0, 0, 512 * MB), 512 * MB);
    }

    #[test]
    fn usage_percent_zero_size_is_zero() {
        assert_eq!(info(0, 0).usage_percent(), 0);
    }

    #[test]
    fn usage_percent_half_full() {
        assert_eq!(info(1000, 500).usage_percent(), 50);
    }

    #[test]
    fn usage_percent_full() {
        assert_eq!(info(1000, 1000).usage_percent(), 100);
    }

    #[test]
    fn is_nearly_empty_true_below_threshold() {
        assert!(info(1000, 100).is_nearly_empty(30));
    }

    #[test]
    fn is_nearly_empty_equal_threshold_true() {
        // Uses <= for boundary
        assert!(info(1000, 300).is_nearly_empty(30));
    }

    #[test]
    fn is_nearly_empty_false_above_threshold() {
        assert!(!info(1000, 500).is_nearly_empty(30));
    }

    // ── validate_swapfile_path ───────────────────────────────────────────────

    #[test]
    fn validate_rejects_relative_path() {
        assert!(!validate_swapfile_path(Path::new("relative/path")));
        assert!(!validate_swapfile_path(Path::new("swapfile")));
    }

    #[test]
    fn validate_rejects_forbidden_system_dirs() {
        for p in &[
            "/etc",
            "/etc/swap",
            "/sys",
            "/proc",
            "/dev",
            "/run",
            "/bin",
            "/sbin",
            "/usr",
            "/lib",
            "/lib64",
            "/boot",
            "/snap",
            "/lost+found",
            "/usr/local/swap",
            "/boot/swap",
        ] {
            assert!(
                !validate_swapfile_path(Path::new(p)),
                "{} should be rejected",
                p
            );
        }
    }

    #[test]
    fn validate_accepts_normal_swap_paths() {
        for p in &[
            "/swapfile",
            "/swap",
            "/var/swapfile",
            "/home/swap",
            "/mnt/swap",
            "/tmp/swap",
        ] {
            assert!(
                validate_swapfile_path(Path::new(p)),
                "{} should be accepted",
                p
            );
        }
    }

    #[test]
    fn configured_path_rejects_whitespace_and_control() {
        for p in [
            "/swap file",
            "/swap\nswapfile_path=/other",
            "/swap\tx",
            "/swap\u{7f}",
        ] {
            assert!(!configured_path_is_plain(p), "{p:?} should be rejected");
        }
        assert!(configured_path_is_plain("/swapfile"));
    }

    #[test]
    fn validate_rejects_prefix_only_when_full_component() {
        // "/etcd" must NOT be rejected even though it starts with "/etc".
        // The validator checks "/etc/" (with trailing slash) or exact "/etc".
        assert!(validate_swapfile_path(Path::new("/etcd")));
        assert!(validate_swapfile_path(Path::new("/developer")));
    }

    // ── SwapFileConfig::from_config ──────────────────────────────────────────

    fn cfg(pairs: &[(&str, &str)]) -> crate::config::Config {
        crate::config::Config::from_pairs_for_tests(pairs.iter().map(|(k, v)| (*k, *v)))
    }

    #[test]
    fn from_config_rejects_invalid_path() {
        let c = cfg(&[("swapfile_path", "/etc")]);
        assert!(matches!(
            SwapFileConfig::from_config(&c),
            Err(SwapFileError::InvalidPath)
        ));
    }

    #[test]
    fn from_config_clamps_max_count_to_28() {
        for (v, want) in [("28", 28), ("29", 28), ("99", 28)] {
            let c = cfg(&[("swapfile_max_count", v)]);
            assert_eq!(SwapFileConfig::from_config(&c).unwrap().max_count, want);
        }
    }

    #[test]
    fn from_config_clamps_max_count_min_1() {
        let c = cfg(&[("swapfile_max_count", "0")]);
        let sc = SwapFileConfig::from_config(&c).unwrap();
        assert_eq!(sc.max_count, 1);
    }

    #[test]
    fn from_config_clamps_shrink_threshold_10_50() {
        for (v, want) in [("5", 10), ("10", 10), ("50", 50)] {
            let c = cfg(&[("swapfile_shrink_threshold", v)]);
            assert_eq!(
                SwapFileConfig::from_config(&c).unwrap().shrink_threshold,
                want
            );
        }

        // 300 used to wrap through `as u8` to 44 before the clamp saw it.
        for v in ["99", "300"] {
            let c = cfg(&[("swapfile_shrink_threshold", v)]);
            assert_eq!(
                SwapFileConfig::from_config(&c).unwrap().shrink_threshold,
                50
            );
        }
    }

    #[test]
    fn from_config_clamps_safe_headroom_20_60() {
        for (v, want) in [("5", 20), ("20", 20), ("60", 60), ("99", 60)] {
            let c = cfg(&[("swapfile_safe_headroom", v)]);
            assert_eq!(SwapFileConfig::from_config(&c).unwrap().safe_headroom, want);
        }
    }

    #[test]
    fn from_config_clamps_frequency_1_86400() {
        let c = cfg(&[("swapfile_frequency", "0")]);
        assert_eq!(SwapFileConfig::from_config(&c).unwrap().frequency, 1);
    }

    #[test]
    fn from_config_names_a_bad_chunk_size() {
        let c = cfg(&[("swapfile_chunk_size", "512MB")]);
        assert!(matches!(
            SwapFileConfig::from_config(&c),
            Err(SwapFileError::InvalidChunkSize(_))
        ));
    }

    #[test]
    fn from_config_enforces_min_chunk() {
        let mb = 1024 * 1024;
        for (v, want) in [("64M", 512 * mb), ("512M", 512 * mb), ("2G", 2048 * mb)] {
            let c = cfg(&[("swapfile_chunk_size", v)]);
            assert_eq!(SwapFileConfig::from_config(&c).unwrap().chunk_size, want);
        }
    }

    #[test]
    fn from_config_trailing_slash_stripped() {
        let c = cfg(&[("swapfile_path", "/swap/")]);
        let sc = SwapFileConfig::from_config(&c).unwrap();
        assert_eq!(sc.path, PathBuf::from("/swap"));
    }
}
