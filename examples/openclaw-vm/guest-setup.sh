#!/bin/sh
# Run as root INSIDE the trial VM, from the directory holding the staged files:
#   node.tar.xz  openclaw-bundle.tgz  openclaw.json  openclaw-gateway.service
#   openclaw-trial  record-runs.mjs  mistl-api-token  api-forward.pub
# Usage: sudo sh guest-setup.sh MODEL_ID
set -eu
model=${1:?usage: guest-setup.sh MODEL_ID}
case $model in *[!A-Za-z0-9._:/-]*) echo "unsupported model id" >&2; exit 1;; esac

# Dedicated account: no password, no login shell, no sudo.
id openclaw >/dev/null 2>&1 ||
    useradd --system --user-group --home-dir /var/lib/openclaw --shell /usr/sbin/nologin openclaw

# Separate account for api-forward.sh. It can only listen on the guest's 16478: no
# shell, terminal, sudo or access to other guest ports. The `mistl` login account is
# then used by people only, so its logins can be told apart from the forward.
id mistl-fwd >/dev/null 2>&1 ||
    useradd --system --user-group --create-home --home-dir /var/lib/mistl-fwd \
        --shell /usr/sbin/nologin mistl-fwd
install -d -m 755 -o root -g root /var/lib/mistl-fwd/.ssh
install -m 644 -o root -g root api-forward.pub /var/lib/mistl-fwd/.ssh/authorized_keys
cat > /etc/ssh/sshd_config.d/60-mistl-fwd.conf <<'EOF'
Match User mistl-fwd
    AllowTcpForwarding remote
    PermitListen 127.0.0.1:16478
    PermitOpen none
    AllowStreamLocalForwarding no
    AllowAgentForwarding no
    X11Forwarding no
    PermitTTY no
    ForceCommand /usr/sbin/nologin
EOF
sshd -t
systemctl reload ssh

rm -rf /opt/openclaw
install -d -m 755 /opt/openclaw /opt/openclaw/node /opt/openclaw/app /opt/openclaw/bin
tar -xJf node.tar.xz -C /opt/openclaw/node --strip-components=1 --no-same-owner
tar -xzf openclaw-bundle.tgz -C /opt/openclaw/app --no-same-owner
# The bundle was fetched with --ignore-scripts. OpenClaw refuses to start until its own
# install scripts have run, so run only those, here inside the VM (no network needed).
(cd /opt/openclaw/app && PATH="/opt/openclaw/node/bin:$PATH" HOME="$(mktemp -d)" \
    npm rebuild openclaw --foreground-scripts --no-update-notifier)
chmod -R go-w /opt/openclaw
install -m 755 openclaw-trial record-runs.mjs /opt/openclaw/bin/

# The service can read its settings but cannot change them.
install -d -m 750 -o root -g openclaw /etc/openclaw
sed "s#@MODEL@#$model#g" openclaw.json > /etc/openclaw/openclaw.json
gateway_token=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')
umask 077
printf 'OPENCLAW_GATEWAY_TOKEN=%s\nMISTL_API_TOKEN=%s\n' \
    "$gateway_token" "$(cat mistl-api-token)" > /etc/openclaw/trial.env
rm -f mistl-api-token
chown root:openclaw /etc/openclaw/openclaw.json /etc/openclaw/trial.env
chmod 640 /etc/openclaw/openclaw.json /etc/openclaw/trial.env

install -d -m 700 -o openclaw -g openclaw \
    /var/lib/openclaw /var/lib/openclaw/state /var/lib/openclaw/workspace
install -m 644 openclaw-gateway.service /etc/systemd/system/openclaw-gateway.service
systemctl daemon-reload
systemctl enable openclaw-gateway.service
systemctl restart openclaw-gateway.service
