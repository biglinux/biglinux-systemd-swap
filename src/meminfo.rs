// Memory information parser for /proc/meminfo
// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;
use std::fs::File;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum MemInfoError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Missing field: {0}")]
    MissingField(&'static str),
    #[error("Parse error: {0}")]
    ParseError(String),
}

pub type Result<T> = std::result::Result<T, MemInfoError>;

/// The `/proc/meminfo` fields this daemon decides on, in bytes, all from one
/// read so a monitor tick sees one consistent picture.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MemInfo {
    pub mem_total: u64,
    pub mem_available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    /// Compressed bytes in the zswap pool (`Zswap`); 0 on kernels without it.
    pub zswap_pool_bytes: u64,
    /// Original size of the pages zswap holds (`Zswapped`): their swap slots
    /// are allocated, but the data is still in RAM, not on disk.
    pub zswapped_bytes: u64,
}

impl MemInfo {
    pub fn read() -> Result<Self> {
        Self::parse(&std::fs::read_to_string("/proc/meminfo")?)
    }

    fn parse(text: &str) -> Result<Self> {
        let mut info = Self::default();
        let mut found = [false; 4];
        for line in text.lines() {
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            let (field, required) = match key {
                "MemTotal" => (&mut info.mem_total, Some(0)),
                "MemAvailable" => (&mut info.mem_available, Some(1)),
                "SwapTotal" => (&mut info.swap_total, Some(2)),
                "SwapFree" => (&mut info.swap_free, Some(3)),
                "Zswap" => (&mut info.zswap_pool_bytes, None),
                "Zswapped" => (&mut info.zswapped_bytes, None),
                _ => continue,
            };
            let mut parts = rest.split_whitespace();
            let value = parts.next().and_then(|v| v.parse::<u64>().ok());
            let scale = if parts.next() == Some("kB") { 1024 } else { 1 };
            match (value.and_then(|v| v.checked_mul(scale)), required) {
                (Some(v), required) => {
                    *field = v;
                    if let Some(i) = required {
                        found[i] = true;
                    }
                }
                (None, Some(_)) => {
                    return Err(MemInfoError::ParseError(format!("{key}:{rest}")));
                }
                // Zswap fields only add detail; an unreadable one counts as empty.
                (None, None) => {}
            }
        }
        for (present, name) in
            found
                .iter()
                .zip(["MemTotal", "MemAvailable", "SwapTotal", "SwapFree"])
        {
            if !present {
                return Err(MemInfoError::MissingField(name));
            }
        }
        Ok(info)
    }

    /// MemAvailable as a percentage of MemTotal (0-100). MemAvailable, not
    /// MemFree: it counts the cache the kernel can reclaim.
    pub fn free_ram_percent(&self) -> u8 {
        (self.mem_available * 100 / self.mem_total.max(1)).min(100) as u8
    }

    /// Whether zswap holds any pages.
    pub fn zswap_active(&self) -> bool {
        self.zswapped_bytes > 0 || self.zswap_pool_bytes > 0
    }

    /// Free swap as a percentage of SwapTotal (0-100), counting the slots of
    /// pages zswap still holds in RAM as free: they use no disk.
    ///
    /// Example: SwapTotal=24GB, SwapFree=5GB, Zswapped=10GB reads 62%, where
    /// SwapFree alone reads 21%.
    pub fn free_swap_percent_effective(&self) -> u8 {
        let free = self
            .swap_free
            .saturating_add(self.zswapped_bytes)
            .min(self.swap_total);
        (free * 100 / self.swap_total.max(1)) as u8
    }

    /// The zswap pool as a percentage of its `max_pool_percent` share of RAM.
    pub fn zswap_pool_percent(&self) -> u8 {
        if !self.zswap_active() {
            return 0;
        }
        let max_pool_percent: u64 =
            std::fs::read_to_string("/sys/module/zswap/parameters/max_pool_percent")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(20);
        let max_pool_size = self.mem_total * max_pool_percent / 100;
        (self.zswap_pool_bytes * 100)
            .checked_div(max_pool_size)
            .map_or(0, |pct| pct.min(100) as u8)
    }
}

/// One row of `/proc/swaps`, sizes in bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct SwapArea {
    /// The path as seen from the mount namespace that ran swapon.
    pub name: PathBuf,
    pub size_bytes: u64,
    pub used_bytes: u64,
    pub priority: i32,
}

/// The active swap areas, in the kernel's order; empty when `/proc/swaps`
/// cannot be read.
pub fn active_swaps() -> Vec<SwapArea> {
    read_active_swaps().unwrap_or_default()
}

/// The active swap areas, or the error that kept `/proc/swaps` from being read.
pub fn read_active_swaps() -> std::io::Result<Vec<SwapArea>> {
    std::fs::read("/proc/swaps").map(|bytes| parse_swaps(&bytes))
}

/// Bytes, not text: a path is any bytes but NUL, so one name that is not
/// UTF-8 must not hide the other rows.
fn parse_swaps(bytes: &[u8]) -> Vec<SwapArea> {
    // Filename Type Size Used Priority, sizes in KiB, after one header line.
    bytes
        .split(|&b| b == b'\n')
        .skip(1)
        .filter_map(|line| {
            let mut fields = line
                .split(u8::is_ascii_whitespace)
                .filter(|field| !field.is_empty());
            let name = PathBuf::from(OsString::from_vec(unescape_path(fields.next()?)));
            let _kind = fields.next()?;
            let mut number = || std::str::from_utf8(fields.next()?).ok();
            let size_kib: u64 = number()?.parse().ok()?;
            let used_kib: u64 = number()?.parse().ok()?;
            let priority = number()?.parse().ok()?;
            Some(SwapArea {
                name,
                size_bytes: size_kib.saturating_mul(1024),
                used_bytes: used_kib.saturating_mul(1024),
                priority,
            })
        })
        .collect()
}

/// Undo the kernel's escaping of a path in /proc (`seq_file_path`): space,
/// tab, newline and backslash are written as a backslash and three octal
/// digits.
fn unescape_path(field: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&byte, tail)) = rest.split_first() {
        let code = tail
            .get(..3)
            .filter(|d| {
                byte == b'\\'
                    && (b'0'..=b'3').contains(&d[0])
                    && d[1..].iter().all(|d| (b'0'..=b'7').contains(d))
            })
            .map(|d| (d[0] - b'0') << 6 | (d[1] - b'0') << 3 | (d[2] - b'0'));
        match code {
            Some(code) => {
                path.push(code);
                rest = &tail[3..];
            }
            None => {
                path.push(byte);
                rest = tail;
            }
        }
    }
    path
}

/// Get total RAM in bytes
pub fn get_ram_size() -> Result<u64> {
    Ok(MemInfo::read()?.mem_total)
}

/// Get page size from system
pub fn get_page_size() -> u64 {
    nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .unwrap_or(4096) as u64
}

/// Get CPU count
pub fn get_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(1)
}

/// Sleep that ends early the moment memory pressure starts.
///
/// A PSI trigger (Documentation/accounting/psi.rst): the kernel wakes the
/// poller when tasks spend `STALL_US` stalled on memory within any `WINDOW_US`,
/// and costs nothing while they do not -- no reads, no wakeups. A fixed tick
/// cannot do both: at 5 s the zram monitor saw a 300 MB/s burst only after the
/// slots it needed were gone. The window is 2 s because that is the shortest
/// one the kernel accepts without CAP_SYS_RESOURCE, which the unit drops.
/// Without PSI (CONFIG_PSI off, `psi=0`) this is a plain sleep.
pub struct PressureWait {
    trigger: Option<File>,
}

impl PressureWait {
    const STALL_US: u32 = 100_000;
    const WINDOW_US: u32 = 2_000_000;

    pub fn new() -> Self {
        use std::io::Write;
        let trigger = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/proc/pressure/memory")
            .and_then(|mut f| {
                // With the NUL: the kernel overwrites the last byte written
                // with one, and without it the window loses a digit (2 s
                // becomes 200 ms, which it rejects as EINVAL).
                f.write_all(format!("some {} {}\0", Self::STALL_US, Self::WINDOW_US).as_bytes())?;
                Ok(f)
            });
        match trigger {
            Ok(f) => Self { trigger: Some(f) },
            Err(e) => {
                crate::info!(
                    "Memory pressure trigger unavailable ({}); polling on a timer",
                    e
                );
                Self { trigger: None }
            }
        }
    }

    /// Whether memory pressure can end a wait, or only its timeout and shutdown.
    pub fn has_trigger(&self) -> bool {
        self.trigger.is_some()
    }

    /// Wait up to `timeout`; true when memory pressure ended the wait.
    /// Shutdown ends it too, and a wait asked for after shutdown returns at once.
    pub fn wait(&self, timeout: std::time::Duration) -> bool {
        use nix::poll::{poll, PollFd, PollFlags};
        use std::os::fd::AsFd;

        if crate::is_shutdown() {
            return false;
        }
        let Some(trigger) = &self.trigger else {
            sleep_until_shutdown(timeout);
            return false;
        };
        let mut fds = Vec::with_capacity(2);
        fds.push(PollFd::new(trigger.as_fd(), PollFlags::POLLPRI));
        if let Some(fd) = crate::shutdown_fd() {
            fds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        let result = loop {
            match poll(&mut fds, poll_timeout(timeout)) {
                // SIGTERM can land on this thread before ctrlc's thread sets
                // the flag; the pipe turns readable right after.
                Err(nix::errno::Errno::EINTR) => continue,
                other => break other,
            }
        };
        match result {
            Ok(n) if n > 0 => {
                if crate::is_shutdown() {
                    return false;
                }
                let revents = fds[0].revents().unwrap_or(PollFlags::empty());
                // POLLERR, with or without POLLPRI: the monitored cgroup went
                // away. Never true for the system-wide file, but a wait that
                // returns at once forever would turn this into a busy loop.
                if revents.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
                {
                    sleep_until_shutdown(timeout);
                    return false;
                }
                revents.contains(PollFlags::POLLPRI)
            }
            Ok(_) => false,
            Err(_) => {
                sleep_until_shutdown(timeout);
                false
            }
        }
    }
}

fn poll_timeout(timeout: std::time::Duration) -> nix::poll::PollTimeout {
    use nix::poll::PollTimeout;
    PollTimeout::try_from(timeout.as_millis().min(i32::MAX as u128) as i32)
        .unwrap_or(PollTimeout::MAX)
}

/// Sleep for `timeout`, or until shutdown is requested.
fn sleep_until_shutdown(timeout: std::time::Duration) {
    use nix::poll::{poll, PollFd, PollFlags};
    match crate::shutdown_fd() {
        Some(fd) => {
            let _ = poll(
                &mut [PollFd::new(fd, PollFlags::POLLIN)],
                poll_timeout(timeout),
            );
        }
        None => std::thread::sleep(timeout),
    }
}

/// Wait between two checks of a monitor: `min` while its readings move,
/// doubling up to `max` while they hold still.
///
/// The memory pressure trigger and shutdown end any wait at once, so `max`
/// only bounds how late a monitor sees a change that neither announces.
/// Without a trigger nothing announces a surge, and without the shutdown pipe
/// a stop would sit out the whole wait, so then the wait stays at `min`.
pub struct Backoff {
    min: std::time::Duration,
    max: std::time::Duration,
    current: std::time::Duration,
}

impl Backoff {
    /// 60 s: a host whose readings hold still is looked at once a minute. Swap
    /// filling fast enough to run out between two looks stalls tasks on
    /// memory, and the pressure trigger wakes the monitor for that.
    pub const SETTLED_MAX: std::time::Duration = std::time::Duration::from_secs(60);

    pub fn new(min: std::time::Duration, pressure: &PressureWait) -> Self {
        let max = if pressure.has_trigger() && crate::shutdown_fd().is_some() {
            Self::SETTLED_MAX.max(min)
        } else {
            min
        };
        Self {
            min,
            max,
            current: min,
        }
    }

    /// The next wait: back to `min` unless the last check found nothing moving.
    pub fn next(&mut self, settled: bool) -> std::time::Duration {
        self.current = if settled {
            (self.current * 2).min(self.max)
        } else {
            self.min
        };
        self.current
    }
}

impl Default for PressureWait {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_while_settled() {
        let secs = std::time::Duration::from_secs;
        // Any open file stands in for the trigger: only its presence counts.
        let pressure = PressureWait {
            trigger: Some(File::open("/dev/null").unwrap()),
        };
        let mut b = Backoff::new(secs(5), &pressure);
        let waits: Vec<u64> = [false, true, true, true, true, true, false]
            .iter()
            .map(|&settled| b.next(settled).as_secs())
            .collect();
        assert_eq!(waits, [5, 10, 20, 40, 60, 60, 5]);
        // A minimum above the settled cap is never shortened.
        assert_eq!(Backoff::new(secs(120), &pressure).next(true).as_secs(), 120);
    }

    #[test]
    fn backoff_stays_put_without_trigger() {
        let pressure = PressureWait { trigger: None };
        let mut b = Backoff::new(std::time::Duration::from_secs(5), &pressure);
        assert_eq!(b.next(true).as_secs(), 5);
        assert_eq!(b.next(true).as_secs(), 5);
    }

    /// Oracle: proc(5) and a /proc/swaps captured on a host with a zram
    /// device and a swap file; escapes as the kernel's seq_file_path writes
    /// them.
    #[test]
    fn swaps_rows_parse_in_bytes() {
        let text: &[u8] = b"Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
                    /dev/zram0                              partition\t7864316\t\t1024\t\t32767\n\
                    /swap\\040dir/\xff1                         file\t\t524284\t\t0\t\t-2\n\
                    /broken file\n";
        let swaps = parse_swaps(text);
        assert_eq!(
            swaps,
            [
                SwapArea {
                    name: "/dev/zram0".into(),
                    size_bytes: 7_864_316 * 1024,
                    used_bytes: 1024 * 1024,
                    priority: 32767,
                },
                SwapArea {
                    name: PathBuf::from(OsString::from_vec(b"/swap dir/\xff1".to_vec())),
                    size_bytes: 524_284 * 1024,
                    used_bytes: 0,
                    priority: -2,
                },
            ]
        );
        assert!(parse_swaps(b"Filename Type Size Used Priority\n").is_empty());
    }

    #[test]
    fn path_escapes_decode_and_others_stay() {
        assert_eq!(unescape_path(br"/a\040b\011c\012d\134e"), b"/a b\tc\nd\\e");
        assert_eq!(unescape_path(br"/x\09\0\777"), br"/x\09\0\777");
    }

    /// Oracle: proc(5), values in kB scaled by hand.
    #[test]
    fn meminfo_parses_one_snapshot() {
        let text = "MemTotal:       16000000 kB\nMemFree:  1 kB\nMemAvailable:    4000000 kB\n\
                    SwapTotal:       8000000 kB\nSwapFree:        2000000 kB\n\
                    Zswap:            500000 kB\nZswapped:        3000000 kB\nHugePages_Total: 0\n";
        let m = MemInfo::parse(text).unwrap();
        assert_eq!(m.mem_total, 16_000_000 * 1024);
        assert_eq!(m.zswapped_bytes, 3_000_000 * 1024);
        assert_eq!(m.free_ram_percent(), 25);
        // (2 + 3) GB of 8 GB free once zswap's slots count as free.
        assert_eq!(m.free_swap_percent_effective(), 62);
        assert!(m.zswap_active());
    }

    #[test]
    fn meminfo_without_zswap_or_swap() {
        let text = "MemTotal: 1000 kB\nMemAvailable: 2000 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n";
        let m = MemInfo::parse(text).unwrap();
        assert!(!m.zswap_active());
        assert_eq!(m.free_ram_percent(), 100);
        assert_eq!(m.free_swap_percent_effective(), 0);
        assert_eq!(m.zswap_pool_percent(), 0);
    }

    #[test]
    fn meminfo_refuses_missing_or_garbled_fields() {
        assert!(matches!(
            MemInfo::parse("MemTotal: 1000 kB\nMemAvailable: 1 kB\nSwapTotal: 0 kB\n"),
            Err(MemInfoError::MissingField("SwapFree"))
        ));
        assert!(matches!(
            MemInfo::parse("MemTotal: x kB\n"),
            Err(MemInfoError::ParseError(_))
        ));
        assert!(matches!(
            MemInfo::parse(""),
            Err(MemInfoError::MissingField(_))
        ));
    }

    #[test]
    fn meminfo_reads_this_host() {
        let m = MemInfo::read().unwrap();
        assert!(m.mem_total > 0 && m.free_ram_percent() <= 100);
        assert!(m.free_swap_percent_effective() <= 100);
    }
}
