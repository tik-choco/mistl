#!/bin/sh
# Sign SHA256SUMS.txt for a release. See docs/release-signing.md.
#
#   sh scripts/sign-release.sh <dir with SHA256SUMS.txt> <version>
#
# Environment (an empty value counts as unset):
#   MINISIGN_SECRET_KEY, MINISIGN_PASSWORD  contents of the minisign key file
#   SLHDSA_SECRET_KEY, SLHDSA_PASSWORD      SLH-DSA-SHA2-192s key, encrypted PEM
#   MISTL_RELEASE_SLHDSA_PUBKEY             the key compiled into the builds
#
# Writes SHA256SUMS.txt.minisig and SHA256SUMS.txt.slhdsa. Without any key it
# warns and signs nothing. It cannot tell whether the keys are the ones installs
# trust: scripts/verify-release.sh checks that next. Needs minisign, and OpenSSL 3.5 for SLH-DSA.
set -eu
umask 077

sums="$1/SHA256SUMS.txt"
version="$2"
# Also in src/update/signature.rs and verify-release.sh; all must stay equal.
context="mistl-release/v1/minisign+slh-dsa-sha2-192s"

[ -f "$sums" ] || { echo "error: $sums not found" >&2; exit 1; }
rm -f "$sums.minisig" "$sums.slhdsa"

# Builds that pin both keys refuse a release with one signature, so never
# publish one.
if [ -n "${SLHDSA_SECRET_KEY:-}${MISTL_RELEASE_SLHDSA_PUBKEY:-}" ]; then
  if [ -z "${SLHDSA_SECRET_KEY:-}" ] || [ -z "${MINISIGN_SECRET_KEY:-}" ]; then
    echo "error: SLH-DSA signing is set up, so MINISIGN_SECRET_KEY and SLHDSA_SECRET_KEY are both required" >&2
    exit 1
  fi
fi
if [ -z "${MINISIGN_SECRET_KEY:-}" ]; then
  echo "::warning::MINISIGN_SECRET_KEY is not set; publishing without SHA256SUMS.txt.minisig"
  exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM

if [ -n "${SLHDSA_SECRET_KEY:-}" ]; then
  printf '%s\n' "$SLHDSA_SECRET_KEY" > "$work/slhdsa.key"
  export SLHDSA_PASSWORD="${SLHDSA_PASSWORD:-}"
  openssl pkey -in "$work/slhdsa.key" -passin env:SLHDSA_PASSWORD \
    -pubout -out "$work/slhdsa.pub"
  openssl pkey -pubin -in "$work/slhdsa.pub" -noout -text | grep -q 'SLH-DSA-SHA2-192s' || {
    echo "error: SLHDSA_SECRET_KEY is not an SLH-DSA-SHA2-192s key" >&2
    exit 1
  }
  openssl pkeyutl -sign -rawin -in "$sums" -out "$work/slhdsa.sig" \
    -inkey "$work/slhdsa.key" -passin env:SLHDSA_PASSWORD \
    -pkeyopt "context-string:$context"
  openssl pkeyutl -verify -rawin -in "$sums" -sigfile "$work/slhdsa.sig" \
    -pubin -inkey "$work/slhdsa.pub" -pkeyopt "context-string:$context"
fi

printf '%s\n' "$MINISIGN_SECRET_KEY" > "$work/minisign.key"
printf '%s\n' "${MINISIGN_PASSWORD:-}" | minisign -S -s "$work/minisign.key" \
  -m "$sums" -x "$work/minisig" -t "mistl v$version"

# Both succeeded: only now put them next to the checksums.
cp "$work/minisig" "$sums.minisig"
[ ! -f "$work/slhdsa.sig" ] || cp "$work/slhdsa.sig" "$sums.slhdsa"
chmod 644 "$sums".*
ls -l "$sums".*
