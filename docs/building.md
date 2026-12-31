# Building from source

## Requirements

- Rust (edition 2024) and git (to clone the
  [mistlib](https://github.com/tik-choco-lab/mistlib) and
  [mistlib-consensus](https://github.com/tik-choco-lab/mistlib-consensus)
  source repositories)
- [just](https://github.com/casey/just) (optional but recommended task runner)
- [cmake](https://cmake.org/) on PATH at build time (libopus is compiled from source
  for the relay's audio pipeline). With cmake ≥ 4.0, also set
  `CMAKE_POLICY_VERSION_MINIMUM=3.5` in the build environment.
- Optional: [ffmpeg](https://ffmpeg.org/) on PATH, only if you switch
  `stream.capture_backend` to `"ffmpeg"` (the default `"native"` backend has no
  external dependencies)

## Build

mistlib is a path dependency fetched into `.mistlib-src/` (a plain git clone,
not committed) by `scripts/fetch-mistlib`, configured through `.env`:

```console
$ cp .env.example .env        # defaults to the public mistlib; no credentials needed
$ just release                # fetches mistlib on first build, then cargo build --release
```

`MISTLIB_REPO`/`MISTLIB_REF` in `.env` select the source: the public
[mistlib](https://github.com/tik-choco-lab/mistlib) at a pinned commit (the
default; `.env.example` and the release workflow carry the same commit) or
the private `mistlib-dev` (`develop`) for unreleased upstream commits — the
example file carries both, one commented out. Changing them re-points the
existing `.mistlib-src/` clone on the next fetch, so there is no need to delete
it. `MISTLIB_CONSENSUS_REPO`/`_REF` work the same way for
`.mistlib-consensus-src/`.

Without `just`: run `scripts/fetch-mistlib.sh` (or `scripts\fetch-mistlib.ps1`
on Windows) once, then `cargo build --release`. Re-run `just fetch-mistlib`
whenever you want to update to the latest `MISTLIB_REF`; the clone in
`.mistlib-src/` is a normal git checkout, so you can also edit, branch, and
push mistlib changes from there while developing against it.

### Building a Linux binary from Windows

```console
$ just release-linux           # builds via WSL2, packages to dist/mistl-linux-x86_64
```

This runs `cargo build` inside WSL2 against the same checkout rather than
true host cross-compiling, since mistlib links several C libraries
(openh264/opus via cmake, fdk-aac via cc, OpenSSL for reqwest's native-tls)
that need a real Linux toolchain/sysroot. Requires WSL2 with a distro that
has a Rust toolchain plus `build-essential cmake pkg-config libssl-dev`
(Ubuntu: `sudo apt install build-essential cmake pkg-config libssl-dev` and
[rustup](https://rustup.rs/)). The Linux build lands in
`target/x86_64-unknown-linux-gnu/release/`, kept separate from the Windows
build's `target/release/`.

## Releases

Releases are tag-driven: pushing a `v*` tag makes CI build every target and
publish a GitHub Release (a `-beta.N` tag becomes a prerelease; the updater
offers prereleases only with `update.prerelease = true` or when the running
build is itself a prerelease, so beta installs keep following betas).
`just install` stamps `<newest tag merged into HEAD>+local`; a stray local tag
from another history would otherwise make the build look newer than every
release and disable auto-update. `just publish` computes and creates the tag:

```
$ just publish status                 # current tags and the next versions; changes nothing
$ just publish beta --push            # on develop: v0.1.16 -> v0.2.0-beta.1 -> v0.2.0-beta.2 ...
$ just publish stable --push          # on main: v0.2.0-beta.N -> v0.2.0
```

Before anything is published, the `dist-smoke` job starts the packaged Linux
files (x86_64 and ARM64) in stock Ubuntu 24.04 and Debian 13 containers without
network: the raw binary and the one unpacked from the `.tar.gz`. It checks their
SHA-256, version and commit, and starts and stops a daemon. A failure stops the
release. The same check runs on a published release (needs Docker):

```console
$ gh release download v0.4.0-beta.3 --dir dist-check -p '*x86_64-unknown-linux-gnu*' -p SHA256SUMS.txt
$ just test-linux-dist dist-check --version 0.4.0-beta.3
```

To check the Linux files of a commit on develop before tagging it, start a dry
run by hand:

```console
$ gh workflow run release.yml --ref develop -f dist=true
```

It tests, builds, packages and smoke-tests x86_64 and ARM64 with the jobs a tag
uses, as version `<Cargo.toml version>-dryrun.<run number>`. The files stay
artifacts of the run for 7 days. No tag, signature or release is created: the
release job runs only for a tag push and is the only one with write access.
Start it on develop, not on a tag: GitHub uses the workflow file of the chosen
ref, and up to v0.4.0-beta.3 that one publishes for a tag even when started by
hand. Pushes to develop do not run any of this.

The release notes and the last line of `mistl --help` in a release link to
`docs/first-run.md` at that release's own tag. Before tagging, make the guides
match what the tag will contain, and before promoting a beta to stable, let
first-time users try it with the guide at its tag: see
[First-use check of a release candidate](first-use-check.ja.md) (Japanese).

The first release with mistlib 0.8.0-beta.10 or later also needs the notice in
[release-notes-draft.md](release-notes-draft.md): update every device in a room.
