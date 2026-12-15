//! A swap file directory in the root subvolume is refused on btrfs.
//!
//! Needs `/var/tmp` on the same btrfs subvolume as `/`; elsewhere the test
//! returns without asserting.
// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;

use systemd_swap::config::Config;
use systemd_swap::helpers::run_cmd_output;
use systemd_swap::swapfile::{SwapFile, SwapFileError};

fn rootid(path: &Path) -> Option<String> {
    run_cmd_output(&[
        "btrfs",
        "inspect-internal",
        "rootid",
        &path.to_string_lossy(),
    ])
    .ok()
}

#[test]
fn plain_directory_in_root_subvolume_refused() {
    let var_tmp = Path::new("/var/tmp");
    let root = rootid(Path::new("/"));
    if root.is_none() || rootid(var_tmp) != root {
        return;
    }
    let dir = tempfile::Builder::new()
        .prefix("swapfile-root-subvolume")
        .tempdir_in(var_tmp)
        .unwrap();
    let path = dir.path().to_string_lossy().into_owned();
    let cfg = Config::from_pairs_for_tests([("swapfile_path", path.as_str())]);
    assert!(matches!(
        SwapFile::new(&cfg),
        Err(SwapFileError::InRootSubvolume(_))
    ));
}
