#!/usr/bin/env bats
#
# remove_unused_swap_files() in src/pre-systemd-swap deletes the daemon's
# unused swap files before a swap directory becomes a subvolume. These cases
# run it under bwrap with a swap table of their own in place of /proc/swaps.
#
# Run manually:
#   bats tests/remove_unused_swap_files.bats

bats_require_minimum_version 1.5.0

setup() {
    REPO="$(cd "${BATS_TEST_DIRNAME}/.." && pwd)"
    ROOT="$(mktemp -d)"
    DIR="$ROOT/swap"
    mkdir "$DIR"
    awk '/^remove_unused_swap_files\(\) \{/ { in_fn=1 } in_fn { print } in_fn && $0 == "}" { exit }' \
        "$REPO/src/pre-systemd-swap" > "$ROOT/helper.sh"
    printf 'Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n' > "$ROOT/swaps"
}

teardown() {
    rm -rf -- "$ROOT"
}

# Run the helper on $DIR, shown in the swap table as /swap.d.
run_helper() {
    run bwrap --dev-bind / / --ro-bind "$ROOT/swaps" /proc/swaps \
        bash -c 'log_info() { :; }; source "$1"; remove_unused_swap_files "$2" /swap.d' \
        _ "$ROOT/helper.sh" "$DIR"
}

@test "removes only the daemon's numbered files" {
    touch "$DIR/1" "$DIR/42" "$DIR/0" "$DIR/01" "$DIR/notes" "$DIR/4294967296"
    run_helper
    [ "$status" -eq 0 ]
    [ ! -e "$DIR/1" ]
    [ ! -e "$DIR/42" ]
    [ -e "$DIR/0" ]
    [ -e "$DIR/01" ]
    [ -e "$DIR/notes" ]
    [ -e "$DIR/4294967296" ]
}

@test "keeps a file in use and reports it" {
    touch "$DIR/1" "$DIR/2"
    printf '/swap.d/1\t\tfile\t\t524284\t\t0\t\t-2\n' >> "$ROOT/swaps"
    run_helper
    [ "$status" -eq 1 ]
    [ -e "$DIR/1" ]
    [ ! -e "$DIR/2" ]
}

@test "reads the swap table paths literally" {
    touch "$DIR/1"
    printf '/swapXd/1\t\tfile\t\t524284\t\t0\t\t-2\n/other/swap.d/1\t\tfile\t\t1\t\t0\t\t-3\n' >> "$ROOT/swaps"
    run_helper
    [ "$status" -eq 0 ]
    [ ! -e "$DIR/1" ]
}
