#!/bin/sh
# Hand the release public keys to the build steps that follow in a CI job, and
# stop on a setting that installs could not use. See docs/release-signing.md.
#
#   sh scripts/embed-release-keys.sh
#
# Environment (an empty value counts as unset):
#   MISTL_RELEASE_PUBKEY         the base64 line of a minisign key, or the .pub file
#   MISTL_RELEASE_SLHDSA_PUBKEY  the SLH-DSA key, 64 base64 characters
#   GITHUB_ENV                   the file that receives NAME=VALUE lines
#
# Without keys it only warns: the build then accepts unsigned releases.
set -eu

fail() {
  echo "::error::$*" >&2
  exit 1
}

# The same as in verify-release.sh. GITHUB_ENV takes one line per value, so a
# whole .pub file cannot be passed on as it is.
key_line() {
  printf '%s\n' "$1" | tr -d '\r' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' \
    -e '/^untrusted comment:/d' -e '/^$/d' | tail -n 1
}

# A setting that is there but holds no key, only blanks or a comment, is a
# mistake: taken for "no key", it would turn the signature check off.
# $1: the name, $2: its value.
require_key() {
  [ -z "$2" ] || [ -n "$(key_line "$2")" ] || fail "$1 is set but contains no key"
}

require_key MISTL_RELEASE_PUBKEY "${MISTL_RELEASE_PUBKEY:-}"
require_key MISTL_RELEASE_SLHDSA_PUBKEY "${MISTL_RELEASE_SLHDSA_PUBKEY:-}"
minisign=$(key_line "${MISTL_RELEASE_PUBKEY:-}")
slhdsa=$(key_line "${MISTL_RELEASE_SLHDSA_PUBKEY:-}")

# The values are not printed: someone may have pasted a secret key by mistake.
if [ -n "$minisign" ]; then
  printf '%s' "$minisign" | grep -Eq '^RW[A-Za-z0-9+/]{54}$' ||
    fail "MISTL_RELEASE_PUBKEY is not a minisign public key (RW... with 56 characters)"
elif [ -n "$slhdsa" ]; then
  fail "MISTL_RELEASE_SLHDSA_PUBKEY needs MISTL_RELEASE_PUBKEY as well"
else
  echo "::warning::MISTL_RELEASE_PUBKEY is not set; this build cannot verify update signatures"
  exit 0
fi
if [ -n "$slhdsa" ]; then
  printf '%s' "$slhdsa" | grep -Eq '^[A-Za-z0-9+/]{64}$' ||
    fail "MISTL_RELEASE_SLHDSA_PUBKEY is not an SLH-DSA-SHA2-192s public key (64 base64 characters)"
fi

echo "MISTL_RELEASE_PUBKEY=$minisign" >> "$GITHUB_ENV"
[ -z "$slhdsa" ] || echo "MISTL_RELEASE_SLHDSA_PUBKEY=$slhdsa" >> "$GITHUB_ENV"
echo "embedding: minisign${slhdsa:+ and SLH-DSA}"
