#!/usr/bin/env bash
# Manage pelagos-cri shim handlers (Kata, gVisor, ...) — epic #574.
#
#   pelagos-cri-shim-handlers list
#   pelagos-cri-shim-handlers add NAME=BINARY [NAME=BINARY ...]   [--no-restart]
#                                [--shm-pods N] [--size-dev-shm 70%|24G]
#       For a Kata handler, warns when /dev/shm (where Kata guest RAM lives) is
#       too small for N pods (default 20); --size-dev-shm installs a oneshot
#       unit that sizes it persistently (see docs/SHIM_HANDLERS_GUIDE.md, #669).
#   pelagos-cri-shim-handlers remove NAME [NAME ...]              [--no-restart]
#   pelagos-cri-shim-handlers runtimeclass NAME [NAME ...]        # kubectl apply
#
# Handlers live in PELAGOS_CRI_ARGS inside ENV_FILE (default
# /etc/pelagos/cri.env), which pelagos-cri.service reads. The script is
# idempotent; adding an existing NAME replaces its binary. Removing every
# handler leaves a native-only configuration. Restarting pelagos-cri re-adopts
# running shim pods (their shims live in their own systemd scopes), so it does
# not disturb running pods.
set -euo pipefail

ENV_FILE="${ENV_FILE:-/etc/pelagos/cri.env}"
UNIT="${UNIT:-pelagos-cri.service}"
KUBECTL="${KUBECTL:-kubectl}"
RESTART=1

die() { echo "pelagos-cri-shim-handlers: $*" >&2; exit 1; }

# Print the current "NAME=BINARY" pairs, one per line.
current() {
    [ -f "$ENV_FILE" ] || return 0
    local line
    line=$(grep -E '^PELAGOS_CRI_ARGS=' "$ENV_FILE" | tail -n1 || true)
    line=${line#PELAGOS_CRI_ARGS=}
    line=${line#\"}; line=${line%\"}
    # shellcheck disable=SC2086
    set -- $line
    while [ $# -gt 0 ]; do
        if [ "$1" = "--shim-handler" ] && [ $# -ge 2 ]; then echo "$2"; shift; fi
        shift
    done
}

# Non-handler flags in PELAGOS_CRI_ARGS are preserved.
other_flags() {
    [ -f "$ENV_FILE" ] || return 0
    local line out=""
    line=$(grep -E '^PELAGOS_CRI_ARGS=' "$ENV_FILE" | tail -n1 || true)
    line=${line#PELAGOS_CRI_ARGS=}
    line=${line#\"}; line=${line%\"}
    # shellcheck disable=SC2086
    set -- $line
    while [ $# -gt 0 ]; do
        if [ "$1" = "--shim-handler" ]; then shift; else out="$out $1"; fi
        shift
    done
    echo "${out# }"
}

write() { # args: handler pairs on stdin
    local pairs flags args tmp
    pairs=$(cat); flags=$(other_flags)
    args="$flags"
    while IFS= read -r p; do
        [ -n "$p" ] && args="$args --shim-handler $p"
    done <<<"$pairs"
    args="${args# }"
    mkdir -p "$(dirname "$ENV_FILE")"
    tmp=$(mktemp "$ENV_FILE.XXXXXX")
    { [ -f "$ENV_FILE" ] && grep -v -E '^PELAGOS_CRI_ARGS=' "$ENV_FILE" || true
      [ -n "$args" ] && echo "PELAGOS_CRI_ARGS=\"$args\"" || true; } >"$tmp"
    chmod 0644 "$tmp"; mv "$tmp" "$ENV_FILE"
}

restart() {
    if [ "$RESTART" = 1 ] && command -v systemctl >/dev/null 2>&1 \
        && systemctl cat "$UNIT" >/dev/null 2>&1; then
        systemctl daemon-reload
        systemctl restart "$UNIT"
        echo "restarted $UNIT"
    else
        echo "not restarting $UNIT (restart it to apply)"
    fi
}

# ── /dev/shm sizing for Kata (#669) ──────────────────────────────────────────
# Kata guest RAM is file-backed on /dev/shm, a tmpfs capped at 50% of RAM by
# default. When it fills, qemu takes SIGBUS and running sandboxes die (#659);
# pelagos-cri refuses new sandboxes before that, so a too-small /dev/shm shows
# up as a density limit. Warn at `add` time; --size-dev-shm installs a oneshot
# unit (NOT an /etc/fstab line: systemd-fstab-generator generates no
# dev-shm.mount for it, so the size silently never applies).
SHM_PATH="${SHM_PATH:-/dev/shm}"
MEMINFO="${MEMINFO:-/proc/meminfo}"
UNIT_DIR="${UNIT_DIR:-/etc/systemd/system}"
SHM_UNIT="${SHM_UNIT:-shm-size.service}"
SHM_PODS="${SHM_PODS:-20}"          # pods you expect to run per node
SHM_POD_MIB="${SHM_POD_MIB:-640}"   # guest RAM per pod (pelagos-cri guard default)
SHM_MARGIN_MIB=256                  # the guard's headroom
SHM_SIZE=""                         # --size-dev-shm value (e.g. 70% or 24G)

shm_size_mib() { # current size of $SHM_PATH in MiB (SHM_SIZE_KB overrides, for tests)
    if [ -n "${SHM_SIZE_KB:-}" ]; then echo $((SHM_SIZE_KB / 1024)); return; fi
    df -Pk "$SHM_PATH" 2>/dev/null | awk 'NR==2{print int($2/1024)}'
}
ram_mib() { awk '/^MemTotal:/{print int($2/1024)}' "$MEMINFO"; }

check_shm() {
    local cur ram need pct
    cur=$(shm_size_mib); ram=$(ram_mib)
    [ -n "$cur" ] && [ -n "$ram" ] && [ "$ram" -gt 0 ] || return 0
    need=$((SHM_PODS * SHM_POD_MIB + SHM_MARGIN_MIB))
    [ "$cur" -ge "$need" ] && return 0
    pct=$(( (need * 100 + ram - 1) / ram ))
    echo "warning: $SHM_PATH is ${cur} MiB but ${SHM_PODS} Kata pods need about ${need} MiB" \
         "(${SHM_POD_MIB} MiB guest RAM each + ${SHM_MARGIN_MIB} MiB headroom); Kata guest RAM lives there." >&2
    if [ "$pct" -gt 90 ]; then
        echo "warning: that is over 90% of this node's ${ram} MiB RAM; run fewer Kata pods per node (--shm-pods N)." >&2
    else
        echo "warning: pelagos-cri will refuse new sandboxes when it fills. Re-run with --size-dev-shm ${pct}%" \
             "(persistent oneshot unit), or see docs/SHIM_HANDLERS_GUIDE.md. tmpfs at a high share of RAM competes with everything else." >&2
    fi
}

install_shm_unit() {
    [[ "$SHM_SIZE" =~ ^[0-9]+(%|[KMG])$ ]] || die "--size-dev-shm '$SHM_SIZE' must look like 70% or 24G"
    if [[ "$SHM_SIZE" == *% ]]; then
        local p=${SHM_SIZE%\%}
        [ "$p" -ge 10 ] && [ "$p" -le 90 ] || die "--size-dev-shm percent must be 10-90 (tmpfs competes with all other memory)"
    fi
    mkdir -p "$UNIT_DIR"
    cat >"$UNIT_DIR/$SHM_UNIT" <<EOF
[Unit]
Description=Size /dev/shm for Kata guest RAM (pelagos#669)
DefaultDependencies=no
After=local-fs.target
Before=pelagos-cri.service k3s.service k3s-agent.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/mount -o remount,size=$SHM_SIZE /dev/shm

[Install]
WantedBy=multi-user.target
EOF
    echo "wrote $UNIT_DIR/$SHM_UNIT (size=$SHM_SIZE)"
    if [ "$RESTART" = 1 ] && command -v systemctl >/dev/null 2>&1 && [ "$UNIT_DIR" = /etc/systemd/system ]; then
        systemctl daemon-reload
        systemctl enable --now "$SHM_UNIT"
        echo "enabled $SHM_UNIT"
    else
        echo "not enabling $SHM_UNIT (systemctl enable --now $SHM_UNIT to apply)"
    fi
}

cmd=${1:-}; [ -n "$cmd" ] || die "usage: $0 list|add|remove|runtimeclass ..."; shift
args=()
while [ $# -gt 0 ]; do
    case "$1" in
    --no-restart) RESTART=0 ;;
    --size-dev-shm) [ $# -ge 2 ] || die "--size-dev-shm needs a value (e.g. 70%)"; SHM_SIZE=$2; shift ;;
    --shm-pods) [ $# -ge 2 ] || die "--shm-pods needs a number"; SHM_PODS=$2; shift ;;
    *) args+=("$1") ;;
    esac
    shift
done
[[ "$SHM_PODS" =~ ^[0-9]+$ ]] || die "--shm-pods must be a number"

case "$cmd" in
list) current ;;
add)
    [ ${#args[@]} -gt 0 ] || die "add needs NAME=BINARY"
    cur=$(current)
    for spec in "${args[@]}"; do
        name=${spec%%=*}; bin=${spec#*=}
        [[ "$spec" == *=* && -n "$name" && -n "$bin" ]] || die "bad spec '$spec' (want NAME=BINARY)"
        [[ "$name" =~ ^[a-z0-9]([-a-z0-9]*[a-z0-9])?$ ]] || die "NAME '$name' must be a DNS label (RuntimeClass handler)"
        [[ "$name" != pelagos ]] || die "'pelagos' is the built-in native handler"
        [ -x "$bin" ] || die "$bin is not an executable file"
        cur=$(printf '%s\n' "$cur" | grep -v -E "^${name}=" || true)
        cur=$(printf '%s\n%s=%s\n' "$cur" "$name" "$bin")
    done
    printf '%s\n' "$cur" | sed '/^$/d' | write
    kata=0
    for spec in "${args[@]}"; do [[ "$spec" == *kata* ]] && kata=1; done
    if [ "$kata" = 1 ]; then
        [ -n "$SHM_SIZE" ] && install_shm_unit
        [ -n "$SHM_SIZE" ] || check_shm
    fi
    restart ;;
remove)
    [ ${#args[@]} -gt 0 ] || die "remove needs NAME"
    cur=$(current)
    for name in "${args[@]}"; do
        cur=$(printf '%s\n' "$cur" | grep -v -E "^${name}=" || true)
    done
    printf '%s\n' "$cur" | sed '/^$/d' | write
    restart ;;
runtimeclass)
    [ ${#args[@]} -gt 0 ] || die "runtimeclass needs NAME"
    for name in "${args[@]}"; do
        printf 'apiVersion: node.k8s.io/v1\nkind: RuntimeClass\nmetadata:\n  name: %s\nhandler: %s\n' \
            "$name" "$name" | "$KUBECTL" apply -f -
    done ;;
*) die "unknown command '$cmd'" ;;
esac
