#!/bin/sh
# Installs OpenClaw once and starts its services. Runs as root on every boot and
# is repeated until it succeeds. Everything it downloads comes through the host,
# which only passes on the pinned files.
set -eu
here=/var/lib/mistl-template
bridge=http://127.0.0.1:16479
. "$here/template.env"
version="$NODE_VERSION openclaw-$OPENCLAW_VERSION $(sha256sum < "$here/package-lock.json" | cut -c1-16)"

umask 077
auth=$(mktemp)
trap 'rm -f "$auth"' EXIT
printf 'header = "Authorization: Bearer %s"\n' "$BRIDGE_TOKEN" > "$auth"
report() {
    curl -fsS -m 20 -K "$auth" -H 'Content-Type: application/json' \
        -d "{\"phase\":\"$1\",\"message\":\"$2\"}" "$bridge/status" >/dev/null 2>&1 || true
}
fail() {
    report error "$1"
    echo "$1" >&2
    exit 1
}

if [ "$(cat /opt/openclaw/.installed 2>/dev/null)" != "$version" ]; then
    until curl -fsS -m 10 -K "$auth" -H 'Content-Type: application/json' \
        -d '{"phase":"installing","message":"Downloading Node.js"}' "$bridge/status" >/dev/null 2>&1; do
        sleep 3
    done
    systemctl stop openclaw-board.service openclaw-gateway.service 2>/dev/null || true
    work=/var/lib/mistl-template-work
    rm -rf "$work" /opt/openclaw
    install -d -m 700 "$work"
    umask 022
    install -d -m 755 /opt/openclaw /opt/openclaw/node /opt/openclaw/app /opt/openclaw/bin

    curl -fsS --retry 3 -K "$auth" -o "$work/node.tar.xz" "$bridge/install/node.tar.xz" ||
        fail "Could not download Node.js through the host"
    echo "$NODE_SHA256  $work/node.tar.xz" | sha256sum -c --quiet || fail "Node.js has an unexpected checksum"
    tar -xJf "$work/node.tar.xz" -C /opt/openclaw/node --strip-components=1 --no-same-owner

    report installing "Installing OpenClaw $OPENCLAW_VERSION"
    export PATH="/opt/openclaw/node/bin:$PATH" HOME="$work"
    (
        umask 077
        printf '//127.0.0.1:16479/install/npm/:_authToken=%s\n' "$BRIDGE_TOKEN" > "$work/npmrc"
    )
    export npm_config_userconfig="$work/npmrc" npm_config_cache="$work/cache" \
        npm_config_registry="$bridge/install/npm/" npm_config_audit=false npm_config_fund=false \
        npm_config_update_notifier=false
    cp "$here/package.json" "$here/package-lock.json" /opt/openclaw/app/
    cd /opt/openclaw/app
    # npm checks every package against the pinned lock file. Package scripts are
    # skipped, except OpenClaw's own, which it needs before it starts.
    npm ci --ignore-scripts --loglevel=error || fail "npm could not install OpenClaw"
    npm rebuild openclaw --loglevel=error || fail "OpenClaw's install step failed"
    cd /
    rm -rf "$work"
    install -m 644 "$here/board-worker.mjs" /opt/openclaw/bin/
    install -m 755 "$here/openclaw-cli" /opt/openclaw/bin/
    chmod -R go-w /opt/openclaw
    sync
    printf '%s\n' "$version" > /opt/openclaw/.installed
else
    install -m 644 "$here/board-worker.mjs" /opt/openclaw/bin/
    install -m 755 "$here/openclaw-cli" /opt/openclaw/bin/
fi

report starting "Starting the OpenClaw gateway"
# Only started from here, so that they never run during an installation.
systemctl start --no-block openclaw-gateway.service openclaw-board.service
