#!/usr/bin/env bash
# T9-CH: a CH deployment with `environment` must boot with a NoCloud cidata
# ISO attached, and that ISO must contain the user-data payload Ring
# generates (base64-encoded KEY=value lines).
#
# We don't introspect the guest filesystem — that would require SSH-ing into
# the VM, and Cirros's stripped-down cirros-init doesn't fully implement the
# cloud-config write_files spec anyway. What we *can* assert is the host-side
# contract: Ring builds the ISO, attaches it as a second disk, and the ISO
# really contains the env var when extracted. If Ring's contract is correct
# and the guest image has full cloud-init (Ubuntu/Fedora/Debian Cloud), the
# variables land in /etc/ring/env automatically.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lib.sh
source "$SCRIPT_DIR/../lib.sh"
# shellcheck source=./setup.sh
source "$SCRIPT_DIR/setup.sh"

log "== T9-CH: cloud-init environment variables =="

setup_ch
start_ring
ring_login

FIXTURE="$RING_TEST_DIR/env-vm.yaml"
cat > "$FIXTURE" <<EOF
deployments:
  env-vm:
    name: env-vm
    namespace: ring-e2e
    runtime: cloud-hypervisor
    image: "$RING_E2E_CH_IMAGE"
    replicas: 1
    environment:
      RING_TEST_VAR: "hello-from-ring"
      LOG_LEVEL: "debug"
    config:
      environment_units: ["app.service"]
    resources:
      limits:
        cpu: "1"
        memory: "256Mi"
EOF

"$RING_BIN" apply --file "$FIXTURE"

wait_deployment_state "ring-e2e" "env-vm" "running" 120

DEPLOYMENT_ID=$(get_deployment_id "ring-e2e" "env-vm")
[ -z "$DEPLOYMENT_ID" ] && fail "could not find deployment id after apply"
log "deployment id: $DEPLOYMENT_ID"

# Find the cidata ISO. There must be exactly one for the single replica.
log "looking for cidata ISO in $RING_E2E_CH_SOCKET_DIR..."
ISO_PATH=""
for _ in $(seq 1 30); do
  ISO_PATH=$(find "$RING_E2E_CH_SOCKET_DIR" -maxdepth 1 -name "ch-*.cidata.iso" 2>/dev/null | head -n1)
  [ -n "$ISO_PATH" ] && break
  sleep 1
done
if [ -z "$ISO_PATH" ]; then
  ls -la "$RING_E2E_CH_SOCKET_DIR" >&2 || true
  fail "no cidata ISO found in $RING_E2E_CH_SOCKET_DIR after 30s"
fi
log "cidata ISO: $ISO_PATH ($(du -h "$ISO_PATH" | cut -f1))"

# Verify the image is a vfat filesystem labelled CIDATA, the one stock
# cloud-init's NoCloud reads (the file only keeps its .iso name).
fstype=$(blkid -p -o value -s TYPE "$ISO_PATH" 2>&1)
label=$(blkid -p -o value -s LABEL "$ISO_PATH" 2>&1)
if [ "$fstype" != "vfat" ] || [ "$label" != "CIDATA" ]; then
  fail "expected a vfat cidata labelled 'CIDATA', got type '$fstype' label '$label'"
fi
log "vfat, label is CIDATA"

# Extract user-data and meta-data from the image so we can inspect them.
EXTRACT_DIR="$RING_TEST_DIR/extracted"
extract_cidata "$ISO_PATH" "$EXTRACT_DIR"

if [ ! -f "$EXTRACT_DIR/user-data" ]; then
  ls -la "$EXTRACT_DIR" >&2
  fail "user-data not found in the cidata image"
fi
if [ ! -f "$EXTRACT_DIR/meta-data" ]; then
  fail "meta-data not found in the cidata image"
fi
log "user-data and meta-data extracted"

# user-data must write /etc/ring/env, /etc/profile.d/ring-env.sh and the
# drop-in of the listed service only. Matched as `path:` entries of
# write_files: the drop-in paths also appear in the commands that remove them.
for path in "/etc/ring/env" "/etc/profile.d/ring-env.sh" "/etc/systemd/system/app.service.d/ring-env.conf"; do
  if ! grep -qE "^  - path: \"?${path//./\\.}\"?$" "$EXTRACT_DIR/user-data"; then
    cat "$EXTRACT_DIR/user-data" >&2
    fail "user-data does not write '$path'"
  fi
done
if grep -qE '^  - path: "?/etc/systemd/system/service\.d/' "$EXTRACT_DIR/user-data"; then
  cat "$EXTRACT_DIR/user-data" >&2
  fail "user-data writes the drop-in that gives every service the environment"
fi
log "user-data references all expected files"

# The KEY=value payload is base64-encoded inside user-data. Decode all base64
# blocks and look for our variables in the result.
all_b64=$(grep -oE "[A-Za-z0-9+/]{16,}={0,2}" "$EXTRACT_DIR/user-data" | head -n5)
decoded=""
for blob in $all_b64; do
  decoded+="$(echo "$blob" | base64 -d 2>/dev/null || true)"$'\n'
done
if ! echo "$decoded" | grep -qF "RING_TEST_VAR='hello-from-ring'"; then
  echo "--- decoded payloads ---" >&2
  echo "$decoded" >&2
  fail "RING_TEST_VAR not found in decoded user-data payloads"
fi
if ! echo "$decoded" | grep -qF "LOG_LEVEL='debug'"; then
  fail "LOG_LEVEL not found in decoded user-data payloads"
fi
log "both env vars present in decoded user-data"

# meta-data must carry the instance-id (NoCloud requires it).
if ! grep -qE '"instance-id":"ch-' "$EXTRACT_DIR/meta-data"; then
  cat "$EXTRACT_DIR/meta-data" >&2
  fail "meta-data missing or malformed instance-id"
fi
log "meta-data carries instance-id"

# Cleanup. The deletion must remove the cidata ISO too (caught by t1_ch
# already for sockets/disks, but doesn't hurt to be explicit here).
"$RING_BIN" deployment delete "$DEPLOYMENT_ID"
for _ in $(seq 1 60); do
  remaining=$(find "$RING_E2E_CH_SOCKET_DIR" -maxdepth 1 -name "ch-*.cidata.iso" 2>/dev/null | wc -l | tr -d ' ')
  [ "$remaining" -eq 0 ] && break
  sleep 1
done
if [ "$remaining" -ne 0 ]; then
  fail "cidata ISO leak: $remaining file(s) still present after delete"
fi
log "cidata ISO cleaned up"

log "== T9-CH: PASS =="
