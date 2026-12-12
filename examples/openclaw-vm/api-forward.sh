#!/bin/sh
# Run on the HOST. Makes the host's loopback MISTL API reachable at the VM's own
# 127.0.0.1:16478 through the VM's SSH connection, and reconnects after VM restarts.
# No listener is opened on the host, and the VM network can stay "isolated".
# Usage: sh api-forward.sh MISTL_DATA_DIR VM_ID SSH_PORT API_PORT KEY
# KEY is the private half of the api-forward.pub that guest-setup.sh installed.
set -eu
data=${1:?data dir} id=${2:?vm id} ssh_port=${3:?ssh port} api_port=${4:?api port} key=${5:?key}
child=
trap '[ -z "$child" ] || kill "$child"; exit 0' INT TERM
while :; do
    ssh -N -p "$ssh_port" -i "$key" \
        -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=10 \
        -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$data/vm/ssh/known_hosts" \
        -o HostKeyAlias="mistl-vm-$id" -o ExitOnForwardFailure=yes \
        -o ServerAliveInterval=5 -o ServerAliveCountMax=3 \
        -R "127.0.0.1:16478:127.0.0.1:$api_port" mistl-fwd@127.0.0.1 &
    child=$!
    wait "$child" || true
    child=
    sleep 3
done
