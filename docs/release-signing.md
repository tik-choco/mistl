# Release signing

The self-updater (`mistl update`, `[update] auto_apply`) downloads the binary
and checks its SHA-256 against `SHA256SUMS.txt` from the same GitHub release.
That alone does not detect a tampered release, so `SHA256SUMS.txt` is signed
with [minisign](https://jedisct1.github.io/minisign/) and the updater verifies
the detached signature `SHA256SUMS.txt.minisig` with a public key compiled into
the binary **before** trusting any checksum.

## Behaviour

- Build has a public key (`MISTL_RELEASE_PUBKEY` set at compile time): a
  missing, malformed or invalid signature (including the trusted comment
  signature) aborts the update. There is no fallback.
- Build has no public key (local/dev builds, or until the key is set up): the
  updater keeps the old unsigned behaviour and logs a warning. `update.check`
  is never affected; only staging a download is.
- Only prehashed (`ED`, the minisign default) signatures are accepted. Do not
  sign with `minisign -l` (legacy).
- The updater downloads the `.tar.gz`/`.zip` when it can. The archive must match
  its own line in `SHA256SUMS.txt`, and the binary unpacked from it must match
  the raw binary's line, so the signature covers both.
- The key is pinned for every `update.repo`. A fork releasing from its own repo
  must build with its own key. Non-default repos still never auto-apply.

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

If the secret is absent the signing step is skipped with a warning, and if the
variable is absent the build embeds no key, so CI keeps working while unset.

Local builds can embed a key too:
`MISTL_RELEASE_PUBKEY=RWQ... cargo build --release`.

## Verifying by hand

```sh
minisign -Vm SHA256SUMS.txt -P <public key>
```

## Public keys

Keep this table on `main` current. It is where people updating by hand get the
key, so add the new key before publishing the first release signed with it, and
keep old rows.

| Public key | Signs releases | Status |
| --- | --- | --- |
| (none yet) | | Signing is not set up; releases have no `.minisig` |

## Rotation

Installed binaries only trust the key they were built with. A **transitional
release**, signed with the OLD key but embedding the NEW public key, carries
them over. An install that skips it keeps the old key and refuses every later
release, and automatic updates never recover on their own because they only try
the newest release.

1. Set `MISTL_RELEASE_PUBKEY` to the new key while `MINISIGN_SECRET_KEY` still
   holds the old one, and publish the transitional release. It must be a stable
   release: installs on the stable track are never offered a beta.
2. Check the published files before going on:
   - `minisign -Vm SHA256SUMS.txt -P <old public key>` succeeds.
   - The binary embeds the new key: `grep -ac '<new public key>' <binary>`
     prints 1 or more.
3. Add the new key to [Public keys](#public-keys) on `main`.
4. Give users time to update. Some installs will still miss the transitional
   release, so prepare the notice in step 6 whatever the wait.
5. Switch `MINISIGN_SECRET_KEY` / `MINISIGN_PASSWORD` to the new key. Later
   releases are signed with the new key.
6. In the notes of the first release signed with the new key, and of later ones
   while old installs remain, name the transitional version and link to
   [Installs that missed the transitional release](#installs-that-missed-the-transitional-release).

Keep the transitional release and its assets published. After step 5, do not
re-run its release workflow: that would sign it again with the new key, and old
installs could no longer use it.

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
2. Verify the signature, then the archive. Stop if either check fails.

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
