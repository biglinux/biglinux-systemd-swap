#!/usr/bin/env bats
#
# config_get() in src/pre-systemd-swap must read swap.conf the way the daemon
# does (Config::parse_config in src/config.rs), or the boot helper prepares a
# different swapfile_path than the daemon uses.
#
# Run manually:
#   bats tests/config_get.bats

setup() {
    BATS_TMPDIR_CASE="$(mktemp -d)"
    CONFIG_FILE="${BATS_TMPDIR_CASE}/etc/swap.conf"
    VENDOR_CONFIG="${BATS_TMPDIR_CASE}/share/swap-default.conf"
    CONFIG_DIRS=("${BATS_TMPDIR_CASE}/lib" "${BATS_TMPDIR_CASE}/run" "${BATS_TMPDIR_CASE}/etc")
    mkdir -p "${CONFIG_DIRS[@]/%//swap.conf.d}" "${VENDOR_CONFIG%/*}"
    SCRIPT="$(cd "${BATS_TEST_DIRNAME}/.." && pwd)/src/pre-systemd-swap"
    HELPER_FILE="${BATS_TMPDIR_CASE}/helper.sh"
    awk '/^(config_files|config_get)\(\) \{/ { in_fn=1 } in_fn { print } in_fn && $0 == "}" { in_fn=0 }' \
        "$SCRIPT" > "$HELPER_FILE"
    # shellcheck disable=SC1090
    source "$HELPER_FILE"
}

# Read a key the way the boot helper does, from the files present now.
read_key() {
    config_files
    config_get "$1"
}

teardown() {
    [ -n "${BATS_TMPDIR_CASE:-}" ] && rm -rf "$BATS_TMPDIR_CASE"
}

@test "config_get: spaces around the key and = are ignored" {
    printf '%s\n' '  swapfile_path = /fastswap  # moved' > "$CONFIG_FILE"
    [ "$(read_key swapfile_path)" = "/fastswap" ]
}

@test "config_get: the last assignment wins" {
    printf '%s\n' 'swapfile_path=/first' 'swapfile_path = /second' > "$CONFIG_FILE"
    [ "$(read_key swapfile_path)" = "/second" ]
}

@test "config_get: comments and longer keys do not match" {
    printf '%s\n' '# swapfile_path=/commented' 'swapfile_path_old=/other' > "$CONFIG_FILE"
    [ -z "$(read_key swapfile_path)" ]
}

@test "config_get: drop-ins override swap.conf, by name, /etc over /usr/lib" {
    printf '%s\n' 'swapfile_path=/vendor' > "$VENDOR_CONFIG"
    printf '%s\n' 'swapfile_path=/etc-conf' > "$CONFIG_FILE"
    printf '%s\n' 'swapfile_path=/lib-b' > "${CONFIG_DIRS[0]}/swap.conf.d/b.conf"
    printf '%s\n' 'swapfile_path=/etc-b' > "${CONFIG_DIRS[2]}/swap.conf.d/b.conf"
    printf '%s\n' 'swapfile_path=/run-a' > "${CONFIG_DIRS[1]}/swap.conf.d/a.conf"
    # a.conf, then b.conf from /etc, which replaced the /usr/lib one.
    [ "$(read_key swapfile_path)" = "/etc-b" ]
    rm "${CONFIG_DIRS[2]}/swap.conf.d/b.conf"
    [ "$(read_key swapfile_path)" = "/lib-b" ]
}

@test "config_get: the vendor defaults apply when nothing overrides them" {
    printf '%s\n' 'swap_mode=auto' 'swapfile_path=/vendor' > "$VENDOR_CONFIG"
    printf '%s\n' 'swap_mode=zram' > "$CONFIG_FILE"
    [ "$(read_key swapfile_path)" = "/vendor" ]
    [ "$(read_key swap_mode)" = "zram" ]
}

@test "config_get: a drop-in linked to /dev/null masks the vendor one" {
    printf '%s\n' 'swapfile_path=/etc-conf' > "$CONFIG_FILE"
    printf '%s\n' 'swapfile_path=/lib-z' > "${CONFIG_DIRS[0]}/swap.conf.d/z.conf"
    ln -s /dev/null "${CONFIG_DIRS[2]}/swap.conf.d/z.conf"
    [ "$(read_key swapfile_path)" = "/etc-conf" ]
}
