#!/usr/bin/env bats
#
# read_config() in src/pre-systemd-swap takes swap_mode and swapfile_path
# from `systemd-swap config`, so the boot helper prepares the directory the
# daemon uses. These cases run the built binary under bwrap, with the
# directories it reads swap.conf from replaced by temporary ones.
#
# Run manually, after `cargo build`:
#   bats tests/read_config.bats

bats_require_minimum_version 1.5.0

setup() {
    REPO="$(cd "${BATS_TEST_DIRNAME}/.." && pwd)"
    BIN="${SYSTEMD_SWAP_TEST_BIN:-$REPO/target/debug/systemd-swap}"
    [ -x "$BIN" ] || {
        echo "build the binary first: cargo build" >&2
        return 1
    }
    BATS_TMPDIR_CASE="$(mktemp -d)"
    ROOT="$BATS_TMPDIR_CASE"
    CONFIG_FILE="$ROOT/etc/swap.conf"
    VENDOR_CONFIG="$ROOT/share/swap-default.conf"
    CONFIG_DIRS=("$ROOT/lib" "$ROOT/run" "$ROOT/etc")
    mkdir -p "${CONFIG_DIRS[@]/%//swap.conf.d}" "$ROOT/share"
    HELPER_FILE="$ROOT/helper.sh"
    awk '/^read_config\(\) \{/ { in_fn=1 } in_fn { print } in_fn && $0 == "}" { exit }' \
        "$REPO/src/pre-systemd-swap" > "$HELPER_FILE"
    # shellcheck disable=SC1090
    source "$HELPER_FILE"
    SYSTEMD_SWAP=systemd_swap_in_root
}

# The built binary, seeing $ROOT where it looks for swap.conf and drop-ins.
systemd_swap_in_root() {
    bwrap --dev-bind / / \
        --tmpfs /usr/share --bind "$ROOT/share" /usr/share/systemd-swap \
        --bind "$ROOT/lib" /usr/lib/systemd \
        --bind "$ROOT/run" /run/systemd \
        --bind "$ROOT/etc" /etc/systemd \
        "$BIN" "$@"
}

# Read a key the way the boot helper does, from the files present now.
# shellcheck disable=SC2154 # swap_mode and swapfcpath are set by read_config
read_key() {
    read_config
    case $1 in
        swap_mode) printf '%s' "$swap_mode" ;;
        swapfile_path) printf '%s' "$swapfcpath" ;;
    esac
}

teardown() {
    [ -n "${BATS_TMPDIR_CASE:-}" ] && rm -rf "$BATS_TMPDIR_CASE"
}

@test "read_config: spaces around the key and = are ignored" {
    printf '%s\n' '  swapfile_path = /fastswap  # moved' > "$CONFIG_FILE"
    [ "$(read_key swapfile_path)" = "/fastswap" ]
}

@test "read_config: the last assignment wins" {
    printf '%s\n' 'swapfile_path=/first' 'swapfile_path = /second' > "$CONFIG_FILE"
    [ "$(read_key swapfile_path)" = "/second" ]
}

@test "read_config: comments and longer keys do not match" {
    printf '%s\n' '# swapfile_path=/commented' 'swapfile_path_old=/other' > "$CONFIG_FILE"
    [ -z "$(read_key swapfile_path)" ]
}

@test "read_config: drop-ins override swap.conf, by name, /etc over /usr/lib" {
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

@test "read_config: the vendor defaults apply when nothing overrides them" {
    printf '%s\n' 'swap_mode=auto' 'swapfile_path=/vendor' > "$VENDOR_CONFIG"
    printf '%s\n' 'swap_mode=zram' > "$CONFIG_FILE"
    [ "$(read_key swapfile_path)" = "/vendor" ]
    [ "$(read_key swap_mode)" = "zram" ]
}

@test "read_config: a drop-in linked to /dev/null masks the vendor one" {
    printf '%s\n' 'swapfile_path=/etc-conf' > "$CONFIG_FILE"
    printf '%s\n' 'swapfile_path=/lib-z' > "${CONFIG_DIRS[0]}/swap.conf.d/z.conf"
    ln -s /dev/null "${CONFIG_DIRS[2]}/swap.conf.d/z.conf"
    [ "$(read_key swapfile_path)" = "/etc-conf" ]
}

@test "read_config: values are expanded as the daemon expands them" {
    printf '%s\n' 'swapfile_path=/swap$((40 + 2))' > "$CONFIG_FILE"
    [ "$(read_key swapfile_path)" = "/swap42" ]
}

@test "read_config: a failing binary is reported, not read as unset" {
    # shellcheck disable=SC2034 # read by the sourced read_config
    SYSTEMD_SWAP=false
    run read_config
    [ "$status" -ne 0 ]
}

@test "read_config: systemd-swap config prints only the values" {
    printf '%s\n' 'swap_mode=auto' > "$VENDOR_CONFIG"
    printf '%s\n' 'swapfile_path=/fastswap' > "$CONFIG_FILE"
    printf '%s\n' 'zram_alg=lz4' > "${CONFIG_DIRS[0]}/swap.conf.d/a.conf"
    run --separate-stderr systemd_swap_in_root config swapfile_path swap_mode unset_key
    [ "$status" -eq 0 ]
    [ "$output" = $'swapfile_path=/fastswap\nswap_mode=auto' ]
}
