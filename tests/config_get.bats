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
    CONFIG_FILE="${BATS_TMPDIR_CASE}/swap.conf"
    SCRIPT="$(cd "${BATS_TEST_DIRNAME}/.." && pwd)/src/pre-systemd-swap"
    HELPER_FILE="${BATS_TMPDIR_CASE}/helper.sh"
    awk '/^config_get\(\) \{/ { in_fn=1 } in_fn { print } in_fn && $0 == "}" { exit }' \
        "$SCRIPT" > "$HELPER_FILE"
    # shellcheck disable=SC1090
    source "$HELPER_FILE"
}

teardown() {
    [ -n "${BATS_TMPDIR_CASE:-}" ] && rm -rf "$BATS_TMPDIR_CASE"
}

@test "config_get: spaces around the key and = are ignored" {
    printf '%s\n' '  swapfile_path = /fastswap  # moved' > "$CONFIG_FILE"
    [ "$(config_get swapfile_path)" = "/fastswap" ]
}

@test "config_get: the last assignment wins" {
    printf '%s\n' 'swapfile_path=/first' 'swapfile_path = /second' > "$CONFIG_FILE"
    [ "$(config_get swapfile_path)" = "/second" ]
}

@test "config_get: comments and longer keys do not match" {
    printf '%s\n' '# swapfile_path=/commented' 'swapfile_path_old=/other' > "$CONFIG_FILE"
    [ -z "$(config_get swapfile_path)" ]
}
