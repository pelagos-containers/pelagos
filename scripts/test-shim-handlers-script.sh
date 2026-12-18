#!/usr/bin/env bash
# Offline test of scripts/pelagos-cri-shim-handlers.sh (no root, no systemd,
# no cluster): add/replace/remove/list, preserved extra flags, validation,
# and that the unit templates actually consume PELAGOS_CRI_ARGS.
set -euo pipefail
cd "$(dirname "$0")/.."
S=scripts/pelagos-cri-shim-handlers.sh
D=$(mktemp -d); trap 'rm -rf "$D"' EXIT
export ENV_FILE="$D/cri.env"
B1=$D/shim-a; B2=$D/shim-b; touch "$B1" "$B2"; chmod +x "$B1" "$B2"
fail() { echo "FAIL: $*" >&2; exit 1; }
eq() { [ "$1" = "$2" ] || fail "$3: got '$1' want '$2'"; }

$S add kata="$B1" --no-restart >/dev/null
eq "$($S list)" "kata=$B1" "add one"
$S add gvisor="$B2" --no-restart >/dev/null
eq "$($S list | sort | tr '\n' ' ')" "gvisor=$B2 kata=$B1 " "add two"
$S add kata="$B2" --no-restart >/dev/null
eq "$($S list | grep -c '^kata=')" 1 "replace keeps one entry"
eq "$($S list | grep '^kata=')" "kata=$B2" "replace updates binary"

# Unrelated flags and other variables survive.
echo 'RUST_LOG=debug' >>"$ENV_FILE"
sed -i 's|^PELAGOS_CRI_ARGS="|PELAGOS_CRI_ARGS="--metrics-addr 0.0.0.0:9091 |' "$ENV_FILE"
$S add extra="$B1" --no-restart >/dev/null
grep -q -- '--metrics-addr 0.0.0.0:9091' "$ENV_FILE" || fail "extra flag lost"
grep -q '^RUST_LOG=debug' "$ENV_FILE" || fail "other variable lost"

$S remove kata gvisor extra --no-restart >/dev/null
eq "$($S list)" "" "remove all"
grep -q -- '--metrics-addr' "$ENV_FILE" && true  # flag may remain; handlers must not
grep -q -- '--shim-handler' "$ENV_FILE" && fail "handler left behind"

# Validation.
$S add 'bad name'="$B1" --no-restart 2>/dev/null && fail "accepted bad name"
$S add pelagos="$B1" --no-restart 2>/dev/null && fail "accepted reserved name"
$S add kata="$D/missing" --no-restart 2>/dev/null && fail "accepted missing binary"
$S add kata --no-restart 2>/dev/null && fail "accepted spec without ="

# /dev/shm sizing (#669): 32 GiB node, 16 GiB /dev/shm (the 50% default).
printf 'MemTotal:       33554432 kB\n' >"$D/meminfo"
export MEMINFO="$D/meminfo" UNIT_DIR="$D/units"
export SHM_SIZE_KB=$((16 * 1024 * 1024))
# 20 pods need 20*640+256 = 13056 MiB: fits in 16 GiB, no warning.
out=$($S add kata="$B1" --no-restart 2>&1 >/dev/null)
eq "$out" "" "no warning when /dev/shm is large enough"
# 30 pods need 19456 MiB > 16384: warns and names the persistent fix (60%).
out=$($S add kata="$B1" --shm-pods 30 --no-restart 2>&1 >/dev/null)
echo "$out" | grep -q 'need about 19456 MiB' || fail "no sizing warning: $out"
echo "$out" | grep -q -- '--size-dev-shm 60%' || fail "warning missing suggested size: $out"
# Far more pods than the node can hold: tells the operator to run fewer, not to size past 90%.
out=$($S add kata="$B1" --shm-pods 60 --no-restart 2>&1 >/dev/null)
echo "$out" | grep -q 'over 90%' || fail "no over-90% warning: $out"
# Non-Kata handlers are never checked.
out=$($S add gvisor="$B2" --shm-pods 60 --no-restart 2>&1 >/dev/null)
eq "$out" "" "non-kata handler must not warn"
# --size-dev-shm writes a oneshot unit ordered before pelagos-cri, and no fstab.
$S add kata="$B1" --size-dev-shm 70% --no-restart >/dev/null
U=$D/units/shm-size.service
grep -q '^Type=oneshot' "$U" || fail "unit not oneshot"
grep -q '^Before=.*pelagos-cri.service' "$U" || fail "unit not ordered before pelagos-cri"
grep -q 'remount,size=70% /dev/shm' "$U" || fail "unit missing remount size"
# Validation of the size value.
$S add kata="$B1" --size-dev-shm 95% --no-restart 2>/dev/null && fail "accepted 95%"
$S add kata="$B1" --size-dev-shm lots --no-restart 2>/dev/null && fail "accepted junk size"
$S add kata="$B1" --shm-pods x --no-restart 2>/dev/null && fail "accepted junk --shm-pods"
$S remove kata gvisor --no-restart >/dev/null

# Units consume the variable (systemd expands $VAR in ExecStart).
for u in pelagos-cri/pelagos-cri-server.service pelagos-cri/pelagos-cri-agent.service pkg/nfpm/pelagos-cri.service; do
  grep -q '^EnvironmentFile=-/etc/pelagos/cri.env' "$u" || fail "$u: no EnvironmentFile"
  grep -q '^ExecStart=.*\$PELAGOS_CRI_ARGS' "$u" || fail "$u: ExecStart ignores PELAGOS_CRI_ARGS"
done
echo "ok: shim-handler script and unit wiring"
