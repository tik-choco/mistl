#!/bin/sh
# Check, before publishing, that installs can take the release: the signatures
# must come from the keys that installs trust, not just be valid for whatever
# key signed them. Uses public keys only. See docs/release-signing.md.
#
#   sh scripts/verify-release.sh <dir with SHA256SUMS.txt> <version>
#
# Environment (an empty value counts as unset):
#   MISTL_RELEASE_PUBKEY, MISTL_RELEASE_SLHDSA_PUBKEY
#       the public keys compiled into the builds of this release
#   MISTL_RELEASE_TRANSITION_VERSION
#       the one version that is a transitional release (key rotation)
#   MISTL_RELEASE_OLD_PUBKEY, MISTL_RELEASE_OLD_SLHDSA_PUBKEY
#       the keys that sign the transitional release; only for keys that change
#
# In a normal release the embedded keys must have made the signatures. In the
# transitional release the OLD key must have, and must differ from the embedded
# one. Needs minisign, and OpenSSL 3.5 for SLH-DSA.
set -eu

dir="$1"
version="${2#v}"
sums="$dir/SHA256SUMS.txt"
# Also in src/update/signature.rs and sign-release.sh; all must stay equal.
context="mistl-release/v1/minisign+slh-dsa-sha2-192s"

fail() {
  echo "::error::$*" >&2
  exit 1
}

# The base64 line of a minisign key, given alone or as a whole .pub file.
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

[ -f "$sums" ] || fail "$sums not found"
require_key MISTL_RELEASE_PUBKEY "${MISTL_RELEASE_PUBKEY:-}"
require_key MISTL_RELEASE_SLHDSA_PUBKEY "${MISTL_RELEASE_SLHDSA_PUBKEY:-}"
pin_minisign=$(key_line "${MISTL_RELEASE_PUBKEY:-}")
pin_slhdsa=$(key_line "${MISTL_RELEASE_SLHDSA_PUBKEY:-}")
if [ -n "$pin_slhdsa" ] && [ -z "$pin_minisign" ]; then
  fail "MISTL_RELEASE_SLHDSA_PUBKEY needs MISTL_RELEASE_PUBKEY as well"
fi

# What the signatures must verify with.
signer_minisign="$pin_minisign"
signer_slhdsa="$pin_slhdsa"
kind=normal
transition="${MISTL_RELEASE_TRANSITION_VERSION:-}"
if [ "${transition#v}" = "$version" ]; then
  kind=transitional
  case "$version" in
    *-*) fail "transitional release v$version is a prerelease; stable installs would never get it" ;;
  esac
  require_key MISTL_RELEASE_OLD_PUBKEY "${MISTL_RELEASE_OLD_PUBKEY:-}"
  require_key MISTL_RELEASE_OLD_SLHDSA_PUBKEY "${MISTL_RELEASE_OLD_SLHDSA_PUBKEY:-}"
  old_minisign=$(key_line "${MISTL_RELEASE_OLD_PUBKEY:-}")
  old_slhdsa=$(key_line "${MISTL_RELEASE_OLD_SLHDSA_PUBKEY:-}")
  [ -n "$old_minisign$old_slhdsa" ] ||
    fail "transitional release v$version: set MISTL_RELEASE_OLD_PUBKEY or MISTL_RELEASE_OLD_SLHDSA_PUBKEY to the key being replaced"
  if [ -n "$old_minisign" ]; then
    [ -n "$pin_minisign" ] && [ "$old_minisign" != "$pin_minisign" ] ||
      fail "transitional release v$version: MISTL_RELEASE_PUBKEY must be the new minisign key, not empty or the old one"
    signer_minisign="$old_minisign"
  fi
  if [ -n "$old_slhdsa" ]; then
    [ -n "$pin_slhdsa" ] && [ "$old_slhdsa" != "$pin_slhdsa" ] ||
      fail "transitional release v$version: MISTL_RELEASE_SLHDSA_PUBKEY must be the new SLH-DSA key, not empty or the old one"
    signer_slhdsa="$old_slhdsa"
  fi
elif [ -n "$transition" ]; then
  echo "v$version is not the transitional release (v${transition#v}); the OLD keys are ignored"
fi

# $1: the scheme, $2: the key it had to be, $3: the embedded key.
mismatch() {
  if [ "$2" != "$3" ]; then
    fail "$1 signature is not from the OLD key declared for transitional release v$version; installs could not update"
  fi
  fail "$1 signature is not from the key embedded in this release; installs that trust that key could not update. Fix the key settings, or declare a transitional release (docs/release-signing.md#rotation)"
}

if [ -n "$signer_minisign" ]; then
  [ -f "$sums.minisig" ] || fail "the builds pin a minisign key, but there is no SHA256SUMS.txt.minisig"
  # -H: the updater refuses legacy signatures too.
  minisign -V -H -q -m "$sums" -x "$sums.minisig" -P "$signer_minisign" ||
    mismatch minisign "$signer_minisign" "$pin_minisign"
elif [ -f "$sums.minisig" ]; then
  echo "::warning::MISTL_RELEASE_PUBKEY is not set; the minisign signature was not checked against a key"
fi

if [ -n "$signer_slhdsa" ]; then
  [ -f "$sums.slhdsa" ] || fail "the builds pin an SLH-DSA key, but there is no SHA256SUMS.txt.slhdsa"
  # 48 bytes in base64; the prefix makes it a SubjectPublicKeyInfo.
  printf '%s' "$signer_slhdsa" | grep -Eq '^[A-Za-z0-9+/]{64}$' ||
    fail "the SLH-DSA public key is not 64 base64 characters"
  printf '%s\n' "-----BEGIN PUBLIC KEY-----" "MEAwCwYJYIZIAWUDBAMWAzEA" \
    "$signer_slhdsa" "-----END PUBLIC KEY-----" |
    openssl pkeyutl -verify -rawin -in "$sums" -sigfile "$sums.slhdsa" \
      -pubin -inkey /dev/stdin -pkeyopt "context-string:$context" ||
    mismatch SLH-DSA "$signer_slhdsa" "$pin_slhdsa"
elif [ -f "$sums.slhdsa" ]; then
  echo "::warning::MISTL_RELEASE_SLHDSA_PUBKEY is not set; the SLH-DSA signature was not checked against a key"
fi

# The settings may have changed since the build jobs read them.
if [ -n "$pin_minisign" ]; then
  binaries=0
  for file in "$dir/mistl-v$version-"*; do
    case "$file" in *.tar.gz | *.zip) continue ;; esac
    [ -f "$file" ] || continue
    binaries=$((binaries + 1))
    for key in "$pin_minisign" "$pin_slhdsa"; do
      [ -z "$key" ] || grep -aqF -e "$key" "$file" ||
        fail "${file##*/} does not embed the public key $key; build it again with the current settings"
    done
  done
  [ "$binaries" -gt 0 ] || fail "no mistl-v$version binary in $dir"
  echo "$kind release v$version: signatures and the keys in $binaries binaries match"
fi
