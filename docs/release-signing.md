# Release signing

The self-updater (`mistl update`, `[update] auto_apply`) downloads the binary
and checks its SHA-256 against `SHA256SUMS.txt` from the same GitHub release.
That alone does not detect a tampered release, so `SHA256SUMS.txt` is signed
with [minisign](https://jedisct1.github.io/minisign/) and the updater verifies
the detached signature `SHA256SUMS.txt.minisig` with a public key compiled into
the binary **before** trusting any checksum.

A build can pin a second key, for SLH-DSA-SHA2-192s (FIPS 205, a hash-based
scheme that quantum computers are not known to break). It then accepts a release
only if **both** signatures are valid, so breaking one scheme or stealing one
key is not enough to forge an update. The second signature is
`SHA256SUMS.txt.slhdsa`: exactly 16,224 raw bytes, made with the context string
`mistl-release/v1/minisign+slh-dsa-sha2-192s`.

## Behaviour

| Keys in the build | Accepted releases |
| --- | --- |
| None | Any with matching checksums, with a logged warning |
| `MISTL_RELEASE_PUBKEY` | Valid minisign signature; the SLH-DSA one is ignored |
| `MISTL_RELEASE_PUBKEY` and `MISTL_RELEASE_SLHDSA_PUBKEY` | Both signatures valid |
| `MISTL_RELEASE_SLHDSA_PUBKEY` only | Does not compile |

- Build has a public key (`MISTL_RELEASE_PUBKEY` set at compile time): a
  missing, malformed or invalid signature (including the trusted comment
  signature) aborts the update. There is no fallback, also not from two
  signatures to one.
- Build has no public key (local/dev builds, or until the key is set up): the
  updater keeps the old unsigned behaviour and logs a warning. `update.check`
  is never affected; only staging a download is.
- Only prehashed (`ED`, the minisign default) signatures are accepted. Do not
  sign with `minisign -l` (legacy).
- The updater downloads the `.tar.gz`/`.zip` when it can. The archive must match
  its own line in `SHA256SUMS.txt`, and the binary unpacked from it must match
  the raw binary's line, so the signature covers both.
- The file names in `SHA256SUMS.txt` contain the version, so the signed files of
  an old release are refused when offered under a newer version number. An older
  release is installed only when its version is given explicitly.
- The keys are pinned for every `update.repo`. A fork releasing from its own repo
  must build with its own keys. Non-default repos still never auto-apply.

## One-time setup

1. Generate a keypair (on a trusted machine):

   ```sh
   minisign -G -p mistl-release.pub -s mistl-release.key
   ```

   Choose a password. Keep `mistl-release.key` out of the repository.
2. Repository secrets (Settings > Secrets and variables > Actions > Secrets):
   - `MINISIGN_SECRET_KEY`: the full contents of `mistl-release.key`.
   - `MINISIGN_PASSWORD`: the password chosen above.
3. Repository variable (same page > Variables):
   - `MISTL_RELEASE_PUBKEY`: the second line of `mistl-release.pub` (the
     `RW...` base64 string; the whole file also works).
4. Add the public key to [Public keys](#public-keys) below.
5. Publish a release (`just publish`). The release job signs `SHA256SUMS.txt`
   and uploads `SHA256SUMS.txt.minisig`; build jobs embed the public key.

While neither the secret nor the variable is set, releases are built without a
key and published unsigned, with a warning. A variable without its secret stops
the release: installs that pin the key would refuse it.

Local builds can embed a key too:
`MISTL_RELEASE_PUBKEY=RWQ... cargo build --release`.

### Second key (SLH-DSA)

Set this up together with minisign or later; it does not work alone. It needs
OpenSSL 3.5 or newer (`openssl version`; Ubuntu 26.04 has it, 24.04 does not).

1. Generate the key on a trusted machine. OpenSSL asks for a password; choose a
   different one from minisign's. The second command prints the public key, 64
   base64 characters.

   ```sh
   openssl genpkey -algorithm SLH-DSA-SHA2-192s -aes256 -out mistl-release-slhdsa.key
   openssl pkey -in mistl-release-slhdsa.key -pubout -outform DER | tail -c 48 | base64
   ```

   Keep the key file out of the repository, and an offline backup of it.
2. Add the repository secrets `SLHDSA_SECRET_KEY` (the full contents of
   `mistl-release-slhdsa.key`) and `SLHDSA_PASSWORD`. From now on releases carry
   both signatures. Installs that pin only the minisign key are not affected.
3. Add the public key to [Public keys](#public-keys).
4. Set the repository variable `MISTL_RELEASE_SLHDSA_PUBKEY` to the public key.
   Installs of releases built from then on require both signatures.

Once the variable or `SLHDSA_SECRET_KEY` is set, the release job fails if a
secret key is missing instead of publishing with one signature. Do not remove
either key again without a [rotation](#rotation): installs that pin both keep
requiring both.

### Check before publishing

A signature can be valid and still be useless to users: the updater accepts only
the keys compiled into the installed build. So the release job runs
`scripts/verify-release.sh` after signing and before uploading. It uses public
keys only and publishes nothing unless

- both signatures come from the keys embedded in this release, or, for the
  version declared as [transitional](#rotation), from the declared old keys, and
- every binary of the release contains the embedded keys.

An embedded key without its signature also stops the release. A key that is not
embedded is not asked for, and without any key releases stay unsigned as before.
If the check fails, correct the settings and re-run **all** jobs: re-running only
the failed job keeps binaries with the old public key.

The check compares the release with itself and with what is declared. It does not
look at earlier releases, so switching secrets and variables at the same time
passes, as intended for a leaked key. For any other key change use a transitional
release.

`just test-release-signing` tries wrong settings and rotations with throwaway
keys and made-up files. It needs minisign and OpenSSL 3.5; CI runs it on every
push.

### Trying it with test keys

`scripts/sign-release.sh` is what the release job runs. It signs
`<dir>/SHA256SUMS.txt` with the keys in the environment, so throwaway keys can be
tried locally without touching the repository settings:

```sh
MINISIGN_SECRET_KEY="$(cat test.key)" MINISIGN_PASSWORD=dummy \
SLHDSA_SECRET_KEY="$(cat test-slhdsa.key)" SLHDSA_PASSWORD=dummy \
  sh scripts/sign-release.sh dist 0.0.0
```

The files in `src/update/testdata` were made this way, and the update tests check
them with the code the updater uses. Their secret keys were not kept; to replace
the files, make new keys and sign both versions again.

## Verifying by hand

```sh
minisign -Vm SHA256SUMS.txt -P <public key>
```

For SLH-DSA, OpenSSL 3.5 needs the public key as a file. The fixed prefix turns
the 64 characters into one:

```sh
(printf 'MEAwCwYJYIZIAWUDBAMWAzEA'; echo '<SLH-DSA public key>') | base64 -d > slhdsa.der
openssl pkeyutl -verify -rawin -in SHA256SUMS.txt -sigfile SHA256SUMS.txt.slhdsa \
  -pubin -keyform DER -inkey slhdsa.der \
  -pkeyopt context-string:mistl-release/v1/minisign+slh-dsa-sha2-192s
```

## Public keys

Keep this table on `main` current. It is where people updating by hand get the
key, so add the new key before publishing the first release signed with it, and
keep old rows.

| Scheme | Public key | Signs releases | Status |
| --- | --- | --- | --- |
| minisign | (none yet) | | Signing is not set up; releases have no `.minisig` |
| SLH-DSA-SHA2-192s | (none yet) | | Signing is not set up; releases have no `.slhdsa` |

## Rotation

The steps name the minisign key. For the SLH-DSA key they are the same with
`MISTL_RELEASE_SLHDSA_PUBKEY`, `MISTL_RELEASE_OLD_SLHDSA_PUBKEY`,
`SLHDSA_SECRET_KEY` and `SLHDSA_PASSWORD`, and the
check in step 2 is the OpenSSL command [above](#verifying-by-hand). If only one
key changes, the other keeps signing every release, the transitional one too.

Installed binaries only trust the key they were built with. A **transitional
release**, signed with the OLD key but embedding the NEW public key, carries
them over. An install that skips it keeps the old key and refuses every later
release, and automatic updates never recover on their own because they only try
the newest release.

1. Set `MISTL_RELEASE_PUBKEY` to the new key while `MINISIGN_SECRET_KEY` still
   holds the old one. Declare the transitional release with two more repository
   variables, then publish it:
   - `MISTL_RELEASE_TRANSITION_VERSION`: its version, such as `1.2.3`.
   - `MISTL_RELEASE_OLD_PUBKEY`: the old public key
     (`MISTL_RELEASE_OLD_SLHDSA_PUBKEY` for SLH-DSA; set only what changes).

   It must be a stable release: installs on the stable track are never offered a
   beta. Without the declaration the release job takes the difference for a
   mistake and [stops](#check-before-publishing).
2. Check the published files before going on:
   - `minisign -Vm SHA256SUMS.txt -P <old public key>` succeeds.
   - The binary embeds the new key: `grep -ac '<new public key>' <binary>`
     prints 1 or more.
3. Add the new key to [Public keys](#public-keys) on `main`.
4. Give users time to update. Some installs will still miss the transitional
   release, so prepare the notice in step 6 whatever the wait.
5. Switch `MINISIGN_SECRET_KEY` / `MINISIGN_PASSWORD` to the new key. Later
   releases are signed with the new key. The declaration may stay: it applies to
   that one version only. Forgetting this step stops the next release.
6. In the notes of the first release signed with the new key, and of later ones
   while old installs remain, name the transitional version and link to
   [Installs that missed the transitional release](#installs-that-missed-the-transitional-release).

Keep the transitional release and its assets published. After step 5, do not
re-run its release workflow: that would sign it again with the new key, and old
installs could no longer use it. While the declaration is in place, the release
job refuses to do so.

If the old key is compromised, or lost before a transitional release was
signed, there is no safe in-band path: anyone holding a leaked key can sign
updates for old binaries. Switch both the variable and the secrets to a new key
at once, skip the transitional release, mark a leaked key as compromised in
[Public keys](#public-keys), and publish a notice telling everyone to
[update manually](#manual-update).

## Installs that missed the transitional release

Symptom: `mistl update apply` fails with `SHA256SUMS.txt signature check
failed`, or `mistl update status` shows that error in `last_result`. The same
error can mean a tampered release, so continue only if the release notes
announce a key rotation and the [Public keys](#public-keys) table on `main`
lists the new key.

If the old key is not compromised, install the transitional version by number.
It is signed with the key the install already trusts, so the updater still
verifies it:

```sh
mistl update install <transitional version> --restart
mistl update apply --restart
```

After more than one missed rotation, install each transitional version in
order, oldest first. If this fails, or the old key was compromised, update
manually.

### Manual update

The old binary cannot vouch for the new key here, so where the files and the
key come from matters. Use only these sources, not a mirror, a forwarded file
or a link in a message:

- Files: <https://github.com/tik-choco/mistl/releases>
- Public key: the [Public keys](#public-keys) table on the `main` branch of
  <https://github.com/tik-choco/mistl>. Do not take the key from the release
  you are checking.

1. Download the archive for your platform, `SHA256SUMS.txt` and
   `SHA256SUMS.txt.minisig` from the same release into a new folder.
2. Verify the signature, then the archive. Stop if either check fails. If the
   table lists a current SLH-DSA key, download `SHA256SUMS.txt.slhdsa` as well and
   also run the OpenSSL command from [Verifying by hand](#verifying-by-hand).

   ```sh
   minisign -Vm SHA256SUMS.txt -P <current public key>
   sha256sum --ignore-missing -c SHA256SUMS.txt
   ```

   Without `sha256sum`, compare the archive's line in `SHA256SUMS.txt` with
   `shasum -a 256 <archive>` (macOS) or `Get-FileHash <archive>` (PowerShell).
3. Run `mistl daemon stop`, extract the archive, and run `install` with the
   extracted binary (`.\mistl.exe install` on Windows):

   ```sh
   ./mistl install
   ```

   This replaces the per-user install and keeps settings and data. It also
   turns on start at login; add `--no-autostart` if you had that off. If you
   run mistl from another location (`exe_path` in `mistl update status`),
   replace that file instead.
4. Run `mistl daemon start`, then check that `mistl daemon status` reports the
   new version. Updates work normally from here.

Do not work around the error with a build that has no embedded key: it accepts
unsigned releases.
