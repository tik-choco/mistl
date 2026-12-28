# mistl task runner — `just <recipe>` (run `just` or `just help` to list)
#
# Requires: `just` (cargo install just) and a Rust toolchain.
# On Windows the .cargo/config.toml statically links the MSVC CRT, so the
# release exe is a single standalone file (no VC++ redistributable needed).

set windows-shell := ["powershell.exe", "-NoLogo", "-NoProfile", "-Command"]

bin := "mistl"

# List available recipes
default:
    @just --list

# --- mistlib dependency ------------------------------------------------------

# Fetch/update mistlib into .mistlib-src (MISTLIB_REPO/MISTLIB_REF from .env)
[windows]
fetch-mistlib:
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/fetch-mistlib.ps1

[unix]
fetch-mistlib:
    sh scripts/fetch-mistlib.sh

# Clone mistlib on first build; run `just fetch-mistlib` to update it later
[windows]
_ensure-mistlib:
    if (-not (Test-Path .mistlib-src/.git)) { just fetch-mistlib }

[unix]
_ensure-mistlib:
    @test -d .mistlib-src/.git || just fetch-mistlib

# Point .mistlib-src at a snapshot copy of ../mistlib-dev instead of a git fetch —
# lets you build against engine changes before they're committed/pushed anywhere.
# Re-run after further mistlib-dev edits to refresh the snapshot.
mistlib-local:
    node scripts/mistlib-local.mjs on

# Drop the local snapshot and go back to the git-fetched mistlib (MISTLIB_REPO/REF in .env)
mistlib-npm:
    node scripts/mistlib-local.mjs off

# Show whether .mistlib-src is currently a local snapshot or a git clone
mistlib-status:
    node scripts/mistlib-local.mjs status

# Regression test: dependency fetches must never discover or mutate mistl's .git
test-fetch-safety:
    node scripts/test-fetch-safety.mjs

# Made-up releases signed with throwaway keys: wrong key settings are refused
# before publishing, a declared key rotation is not. Needs minisign, OpenSSL 3.5
# --updater: also build the updater with such keys and let it take or refuse them
test-release-signing *args:
    node scripts/test-release-signing.mjs {{args}}

# Offline check of the web hosting e2e report logic (no daemon, no network)
test-web-host-report:
    node scripts/test-web-host-e2e-report.mjs

# Live web hosting flow with three isolated daemons on this machine (needs
# network access): publish, first play, publisher stopped, second player, offline
test-web-host-e2e *args:
    node scripts/test-web-host-e2e.mjs {{args}}

# Live AgentNet demo flow with two isolated daemons on this machine (needs
# network access): discover, summarize, translate, agreements, with timings
test-agentnet-e2e *args:
    node scripts/test-agentnet-e2e.mjs {{args}}

# Three local daemons sharing a loopback relay, two tunnel rooms and live TCP echoes
test-tunnel-multi-room-e2e *args:
    node scripts/test-tunnel-multi-room-e2e.mjs {{args}}

# Live tunnel invite flow with two isolated daemons on this machine (needs
# network access): invite, join, approve once, reconnect after restarts
test-tunnel-invite-e2e *args:
    node scripts/test-tunnel-invite-e2e.mjs {{args}}

# A device returning after its grants expired, with two isolated daemons on
# this machine only (loopback relay): 29 days, 31 days, revoked
test-grant-recovery-e2e *args:
    node scripts/test-grant-recovery-e2e.mjs {{args}}

# A second mistl joins the root as its device, tunnels as the root, and is
# revoked: three isolated daemons, loopback relay only
test-key-join-e2e *args:
    node scripts/test-key-join-e2e.mjs {{args}}

# Vault codes from the root to its devices, with three isolated daemons on this
# machine only (loopback relay): first code, crash, a device removed. Debug build
test-vault-codes-e2e *args:
    node scripts/test-vault-codes-e2e.mjs {{args}}

# Two Chromium pages that cannot connect directly talk through a daemon with
# [peer_relay], on this machine only: --playwright DIR --mistlib DIR [--bin PATH]
test-peer-relay-e2e *args:
    node scripts/test-peer-relay-e2e.mjs {{args}}

# Live node ID reuse check with two isolated daemons (needs network access):
# restart one (stop, SIGKILL, network off/on) and time until DMs get through
test-node-reuse-e2e *args:
    node scripts/test-node-reuse-e2e.mjs {{args}}

# Spare key and takeover with isolated daemons on this machine only (loopback
# relay): root lost, takeover on a fresh instance, device restored
test-key-succession-e2e *args:
    node scripts/test-key-succession-e2e.mjs {{args}}

# Root key protection with one isolated, offline daemon: plain files gone after
# protecting, same DID after restarts and a lost key store. [--bin PATH]
# [--old PATH: an earlier release that must refuse, not make a new key]
test-key-protection-e2e *args:
    node scripts/test-key-protection-e2e.mjs {{args}}

# Loopback-only connection evaluation with isolated daemons (no external
# network): first connect, DM delivery and reconnect times
test-connect-eval *args:
    node scripts/test-connect-eval.mjs {{args}}

# Same isolated loopback setup: kill -9 a peer (never restarted / restarted 3 s
# later) and record peers.ls, DM statuses and what the messenger UI shows
test-peer-gone *args:
    node scripts/test-connect-eval.mjs --scenario peer-gone {{args}}

# Live companion flow with a real OpenClaw VM in an isolated daemon. Needs QEMU,
# network access and a model: --base-url URL --model MODEL [--accel kvm|tcg]
test-companion-e2e *args:
    node scripts/test-companion-e2e.mjs {{args}}

# The same through TC Space's real-space page in two browser profiles, with VM
# stop, crash and return: --tc-space DIR (built) --base-url URL --model MODEL
test-companion-tcspace *args:
    node scripts/test-companion-tcspace.mjs {{args}}

# Live event delivery of the embedded Nostr relay, with and without the
# subscription index (Linux, loopback only, about an hour; see
# docs/nostr-live-delivery.md): --out DIR [--max-conns N] [--stall-reps N]
bench-nostr-live *args:
    node scripts/bench-nostr-live.mjs {{args}}

# Offline check of the connection evaluation report logic (no daemon, no network)
test-connect-eval-report:
    node scripts/test-connect-eval-report.mjs

# Live self-update against the published release in an isolated home: needs
# network access and a stable-channel build with an older version, see the
# header of the script. <old-binary> <target-version> [--vm]
test-update-e2e *args:
    node scripts/test-update-e2e.mjs {{args}}

# Periodic cross-version matrix with isolated stable-channel daemons.
# Uses cached published binaries offline after fetching them. --p2p enables live DM checks.
test-compat-e2e *args:
    node scripts/test-compat-e2e.mjs {{args}}

# Board metadata with a published release that cannot read it, on this machine only:
# a mixed shared channel, downgrade and import. --old PATH [--new PATH]
test-board-compat-e2e *args:
    node scripts/test-board-compat-e2e.mjs {{args}}

# Linux files of a release (raw binary and .tar.gz) in stock Ubuntu 24.04 and
# Debian 13 containers without network: SHA-256, version, daemon start and stop.
# Needs Docker: DIR --version V [--commit SHA] [--target TRIPLE] [--image IMG]
test-linux-dist *args:
    node scripts/test-linux-dist.mjs {{args}}

# First move from a published release without rollback protection, with a real
# QEMU guest: the unmodified old release updates itself from a local stand-in
# for GitHub. Needs bwrap, openssl, cc, qemu and a newer stable-channel build,
# see the header of the script. <old-binary> <new-binary>
test-migration-e2e *args:
    node scripts/test-migration-e2e.mjs {{args}}

# Daemon restarts, crashes and replacement under a working QEMU guest ([vm]
# keep_on_restart), without network and with a temporary directory as the only
# writable place on the host. Needs bwrap, qemu
# and the base image: --image IMG [--bin PATH] [--next PATH] [--out FILE]
test-vm-keep *args:
    node scripts/test-vm-keep-e2e.mjs {{args}}

# Checkpoints and restores interrupted by a killed daemon, failing writes and a
# full disk, on one host and in an HA group: temporary data must go, complete
# checkpoints must stay. Made-up data, no other machine or base image. Needs bwrap,
# cc, prlimit and qemu: [--bin PATH] [--only local|ha] [--out FILE]
test-vm-checkpoint *args:
    node scripts/test-vm-checkpoint-e2e.mjs {{args}}

# Does a tunnel come back without a daemon restart after a late relay, an outage
# or a suspended machine? Two daemons, loopback only, Linux with cc and openssl.
# [--bin [LABEL=]PATH[,PATH]]... [--cases LIST] [--trials N], see the header of
# the script and docs/tunnel-reconnect-2026-12-18.ja.md
test-tunnel-reconnect *args:
    node scripts/test-tunnel-reconnect.mjs {{args}}

# How soon the CLI reaches a daemon that was just started, and whether it ever
# fails to. Linux, offline. [--bin [LABEL=]PATH]... [--cases LIST] [--trials N]
# [--jobs N], see the header of the script and docs/daemon-ready-2026-12-18.ja.md
test-daemon-ready *args:
    node scripts/test-daemon-ready.mjs {{args}}

# Live `mistl lm` flow in an empty home: first download, chat, offline reuse,
# damaged files, background serving, kill -9. Needs network access (700 MB) the
# first time: [--bin PATH] [--cache DIR to reuse] [--log FILE]. --gpu instead
# measures qwen3:4b on the CPU and on the GPU
test-lm-e2e *args:
    node scripts/test-lm-e2e.mjs {{args}}

# Hardware, fit, speed, order and every option; downloads and runs nothing.
# [--bin PATH] [--cache DIR] [--simulate: CPU-only, two NVIDIA GPUs, low RAM;
# Linux with bwrap]. Exits 1 while a requirement is not met
# Acceptance check of `mistl lm search` on this machine
test-lm-search *args:
    node scripts/test-lm-search-acceptance.mjs {{args}}

# Needs a cache with all catalog models; see the header of the script and
# docs/lm-speed-estimate-2026-12-17.ja.md. --cache DIR --out FILE | --report FILE...
# Check CPU speed estimates of `mistl lm search` against measurements
eval-lm-speed *args:
    node scripts/eval-lm-speed-estimate.mjs {{args}}

# Paired CPU run of MISTL LM and Ollama (Linux, taskset, ollama installed):
# --mistl BIN --work DIR [--layout pinned|split|none --pairs 4 --cold 5 --direct 2
# --phases N (strace)]. DIR/cache must hold qwen3:0.6b; see docs/lm-benchmark.md
bench-lm-ollama-cpu *args:
    node scripts/run-lm-ollama-cpu.mjs {{args}}

# Offline checks of the LM benchmark harness with fake engines (no model, no
# Ollama; Linux, ports 21611-21615). CI runs this in the lm-benchmark job.
test-lm-benchmark:
    npm run test:lm-benchmark

# Model identity with the real engines, outside CI: --mistl BIN --work DIR
# [--ollama BIN --model qwen3:0.6b]. DIR/cache must hold the model, as for
# bench-lm-ollama-cpu; see scripts/test-lm-ollama-real.mjs
test-lm-ollama-real *args:
    node scripts/test-lm-ollama-real.mjs {{args}}

# Self-update during real `mistl lm` inference, without internet access: needs
# bwrap, openssl, cc, two stable-channel builds and a filled cache, see the header of the
# script. <old-binary> <new-binary> --cache DIR
test-lm-update-e2e *args:
    node scripts/test-lm-update-e2e.mjs {{args}}

# Self-update while a QEMU guest works and a model answers: the wait, the
# automatic restart and two bad versions. No network, only a temporary directory
# is writable. <old-binary> <new-binary> --image IMG --cache DIR [--out FILE]
test-update-busy *args:
    node scripts/test-update-busy-e2e.mjs {{args}}

# Needs the mistsign CLI (--mistsign PATH, $MISTL_MISTSIGN or PATH).
# Offline mistl <-> mistsign file signatures: link, sign, verify, revoke
test-mistsign-e2e *args:
    node scripts/test-mistsign-e2e.mjs {{args}}

# --- mistlib-consensus dependency -------------------------------------------

# Fetch/update mistlib-consensus into .mistlib-consensus-src
# (MISTLIB_CONSENSUS_REPO/MISTLIB_CONSENSUS_REF from .env)
[windows]
fetch-mistlib-consensus:
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/fetch-mistlib-consensus.ps1

[unix]
fetch-mistlib-consensus:
    sh scripts/fetch-mistlib-consensus.sh

# Clone mistlib-consensus on first build; run `just fetch-mistlib-consensus`
# to update it later
[windows]
_ensure-mistlib-consensus:
    if (-not (Test-Path .mistlib-consensus-src/.git)) { just fetch-mistlib-consensus }

[unix]
_ensure-mistlib-consensus:
    @test -d .mistlib-consensus-src/.git || just fetch-mistlib-consensus

# --- release ---------------------------------------------------------------

# Optimized local build (channel remains dev unless explicitly stamped).
# Does not start/stop any daemon. Use `just dev` or `just watch` to run.
[windows]
release: fetch-mistlib fetch-mistlib-consensus
    cargo build --release --locked

[unix]
release: fetch-mistlib fetch-mistlib-consensus
    cargo build --release --locked

# Stamped stable with version `<latest tag>+local` so the self-updater keeps it
# until the next release. Builds into target/install (target/release stays a
# dev build) and restarts the installed daemon if it was running.
# Args go to `mistl install`, e.g. `just install --no-autostart`.
# Build this checkout as-is and install it as the per-user stable mistl
install *args: _ensure-mistlib _ensure-mistlib-consensus
    node scripts/install.mjs {{args}}

# Same as `install`, on other machines over SSH by ssh config alias:
#   just install-ssh tc2 ki2-exp-1 [--start] [--release] [--no-autostart]
# x86_64 Linux hosts are built through WSL (see release-linux); targets this
# machine can't build get the newest GitHub release (betas included).
# --start also starts a daemon that was not running; --release always uses a
# release binary.
# Install mistl on other machines over SSH (by ssh config alias)
install-ssh +args: _ensure-mistlib _ensure-mistlib-consensus
    node scripts/install-ssh.mjs {{args}}

# Checks run by automation from a fresh clone: fetches the pinned dependencies,
# then builds and tests. An existing .env is kept.
[unix]
ci:
    [ -f .env ] || cp .env.example .env
    sh scripts/fetch-mistlib.sh
    sh scripts/fetch-mistlib-consensus.sh
    cargo build --workspace --locked
    cargo test --workspace --locked

# Validate the current dependency checkout without updating it.
verify: _ensure-mistlib _ensure-mistlib-consensus fmt-check lint test test-fetch-safety

# Fetch BEFORE validation; build the same checkout without another fetch.
# This does not start or stop the user's daemon.
dist: fetch-mistlib fetch-mistlib-consensus verify
    cargo build --release --locked
    @echo "release binary: target/release/{{bin}}"

# Copy the release exe into ./dist for handoff
package: dist
    just _copy-exe

[windows]
_copy-exe:
    New-Item -ItemType Directory -Force dist | Out-Null
    Copy-Item "target/release/{{bin}}.exe" "dist/" -Force
    Write-Host "packaged: dist/{{bin}}.exe"

[unix]
_copy-exe:
    mkdir -p dist
    cp "target/release/{{bin}}" "dist/"
    @echo "packaged: dist/{{bin}}"

# --- publish (GitHub Release) ------------------------------------------------

# Tag a GitHub release; CI builds and publishes on tag push.
#   just publish status                                # current/next versions, changes nothing
#   just publish beta [minor|patch|major] [--push]     # v0.1.16 -> v0.2.0-beta.1 -> -beta.2 ...
#   just publish stable [--push] [--allow-changes]     # v0.2.0-beta.N -> v0.2.0 (on main)
publish *args:
    node scripts/publish.mjs {{args}}

# --- cross build: Linux binary via WSL --------------------------------------

# Build a native Linux release binary by running cargo inside WSL2 against
# this same checkout, rather than a true host cross-compile. mistlib links
# several C libraries (openh264/opus built via cmake, fdk-aac via cc, OpenSSL
# for reqwest's native-tls), which need a real Linux toolchain/sysroot to
# link against -- running inside WSL sidesteps setting one up on Windows.
# `wsl --cd <path>` accepts an absolute Windows path directly, so no
# `wslpath` translation is needed; `just fetch-mistlib fetch-mistlib-consensus`
# runs its [unix] variant automatically once inside WSL's Linux shell.
# Requires WSL2 with a distro that has: rustup (with `cargo`), gcc, cmake,
# pkg-config, and libssl-dev -- e.g. on Ubuntu:
#   sudo apt install build-essential cmake pkg-config libssl-dev
#   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
# Uses --target explicitly so the Linux build lands in
# target/x86_64-unknown-linux-gnu/release, kept separate from the Windows
# build's target/release.
[windows]
release-linux:
    wsl --cd "{{justfile_directory()}}" -- bash -lc "just fetch-mistlib fetch-mistlib-consensus && cargo build --release --target x86_64-unknown-linux-gnu"
    just _copy-linux-exe

[windows]
_copy-linux-exe:
    New-Item -ItemType Directory -Force dist | Out-Null
    Copy-Item "target/x86_64-unknown-linux-gnu/release/{{bin}}" "dist/{{bin}}-linux-x86_64" -Force
    Write-Host "packaged: dist/{{bin}}-linux-x86_64"

# --- dev -------------------------------------------------------------------

# Start only this worktree's isolated development daemon.
dev: _ensure-mistlib _ensure-mistlib-consensus
    node scripts/dev.mjs

# Stop this worktree's development daemon without rebuilding
stop:
    node scripts/dev.mjs --stop

# Debug build
build: _ensure-mistlib _ensure-mistlib-consensus
    cargo build

# Run the release binary, passing through args: `just run daemon start`
run *args: _ensure-mistlib _ensure-mistlib-consensus
    cargo run --release -- {{args}}

# Fast type-check without codegen
check: _ensure-mistlib _ensure-mistlib-consensus
    cargo check

# Run the test suite
test: _ensure-mistlib _ensure-mistlib-consensus
    cargo test --workspace --locked

# Build the fast-rebuilding `lab` profile, then run the automated screen-share
# relay measurement (tools/stream-lab, docs/stream-lab.md). Pass --bin <exe> to
# measure another build instead.
stream-lab *args: _ensure-mistlib _ensure-mistlib-consensus
    cargo build --profile lab --bin mistl
    just _stream-lab-run {{args}}

[positional-arguments]
[script("node")]
_stream-lab-run *args:
    const { pathToFileURL } = require('node:url');
    import(pathToFileURL(`${process.cwd()}/tools/stream-lab/run.mjs`)).then(({ runCli }) => runCli(process.argv.slice(2)));

# Rebuild (debug) and restart the daemon on every src/ change; the dashboard
# HTML gets a debug-only live-reload poll (src/web/server.rs) so a browser
# tab left open on it reloads itself once the new daemon is back up --
# no need to close/reopen the tab between edits. Ctrl+C stops the rebuild
# loop but leaves the last-built daemon running (same as `just release`).
[windows]
watch: _ensure-mistlib _ensure-mistlib-consensus
    node scripts/dev.mjs --watch

[unix]
watch: _ensure-mistlib _ensure-mistlib-consensus
    node scripts/dev.mjs --watch

# --- quality ---------------------------------------------------------------

# Format this workspace's crates only. NOT `--all`: the mistlib/mistlib-consensus path
# dependencies live in .mistlib-src/.mistlib-consensus-src, and `--all` reaches
# into them and reformats upstream sources. That leaves the vendored clones
# dirty, which makes `just fetch-mistlib*` hit a stash conflict and silently
# keep the old commit -- how mistl once drifted 91 commits behind mistlib.
fmt:
    cargo fmt -p mistl -p mist-auth -p mistlm

# Verify formatting (used by `dist`/CI). Same `-p mistl` scoping as `fmt`.
fmt-check:
    cargo fmt -p mistl -p mist-auth -p mistlm -- --check

# Clippy with warnings promoted to errors
lint:
    cargo clippy --workspace --all-targets --locked -- -D warnings

# --- housekeeping ----------------------------------------------------------

# Remove build artifacts and ./dist
clean:
    cargo clean
    -just _rm-dist

[windows]
_rm-dist:
    if (Test-Path dist) { Remove-Item -Recurse -Force dist }

[unix]
_rm-dist:
    rm -rf dist
