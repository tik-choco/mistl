#!/bin/sh
# Runs as root on every boot, early, from a copy of the host's template files.
# It must not need the network. The slow part is left to the setup service.
set -eu
here=/var/lib/mistl-template
cd "$here"

# Account for the host's SSH forward. It can only listen on two guest loopback
# ports: no shell, terminal, sudo or access to other guest ports.
id mistl-fwd >/dev/null 2>&1 ||
    useradd --system --user-group --create-home --home-dir /var/lib/mistl-fwd \
        --shell /usr/sbin/nologin mistl-fwd
install -d -m 755 -o root -g root /var/lib/mistl-fwd/.ssh
install -m 644 -o root -g root forward.pub /var/lib/mistl-fwd/.ssh/authorized_keys
cat > /etc/ssh/sshd_config.d/60-mistl-fwd.conf <<'EOF'
Match User mistl-fwd
    AllowTcpForwarding remote
    PermitListen 127.0.0.1:16478 127.0.0.1:16479
    PermitOpen none
    AllowStreamLocalForwarding no
    AllowAgentForwarding no
    X11Forwarding no
    PermitTTY no
    ForceCommand /usr/sbin/nologin
EOF

# Runs OpenClaw and the board worker: no password, login shell or sudo.
id openclaw >/dev/null 2>&1 ||
    useradd --system --user-group --home-dir /var/lib/openclaw --shell /usr/sbin/nologin openclaw
install -d -m 700 -o openclaw -g openclaw \
    /var/lib/openclaw /var/lib/openclaw/state /var/lib/openclaw/workspace /var/lib/openclaw/board

# The services can read their settings but not change them.
install -d -m 750 -o root -g openclaw /etc/openclaw
install -m 640 -o root -g openclaw openclaw.json /etc/openclaw/openclaw.json
. ./template.env
umask 077
[ -s /etc/openclaw/gateway.token ] ||
    head -c 32 /dev/urandom | od -An -tx1 | tr -d " \n" > /etc/openclaw/gateway.token
printf 'OPENCLAW_GATEWAY_TOKEN=%s\nMISTL_API_TOKEN=%s\n' \
    "$(cat /etc/openclaw/gateway.token)" "$API_TOKEN" > /etc/openclaw/gateway.env
printf 'MISTL_BRIDGE_TOKEN=%s\n' "$BRIDGE_TOKEN" > /etc/openclaw/bridge.env
chown root:openclaw /etc/openclaw/gateway.env
chmod 640 /etc/openclaw/gateway.env

install -m 644 mistl-template-setup.service openclaw-gateway.service openclaw-board.service \
    /etc/systemd/system/
systemctl daemon-reload
systemctl enable --quiet mistl-template-setup.service
# On the first boot the unit above was not part of the boot yet.
systemctl start --no-block mistl-template-setup.service
