# MISTL and MISTL OS stack preflight

Before running the installation-to-recovery E2E, verify that the ISO, the daemon
in the guest, and the source under test describe the **same build**. This is a
local, read-only check; Node.js 22+ and Git are required. It does not boot QEMU,
execute MISTL, fetch dependencies, touch a disk device, or prove interoperability.

## 1. Source pins

```sh
node scripts/check-stack-preflight.mjs --profile candidate --mode source \
  --mistl-src /work/mistl --os-src /work/mistl-os \
  --mistlib-src /work/resolved-mistlib --consensus-src /work/resolved-consensus
```

Use clean, exact detached checkouts. Pin inputs from the intended build, not
three repository tips. The release workflow's MistLib and MistLib Consensus
revisions must match OS `inputs.env`. The script separately prints the
developer-local defaults in `.env.example`: they are **not** the release pins.
The optional resolved dependency directories check the actual revisions rather
than just the declared pins; both are mandatory in artifact mode.

Use `--profile stock` to check an existing published baseline. Use
`--profile candidate` when the intended test requires MISTL LM: the selected
source must contain the LM crate. For example, selecting a current MISTL
development checkout with an OS manifest pinned to MISTL v0.3.0 correctly
fails; that ISO cannot be counted as a test of current development features.

If only the OS file is accessible through your authorized GitHub connector,
substitute `--os-inputs /work/inputs.env --os-ref FULL_COMMIT_SHA
--os-inputs-blob FULL_BLOB_SHA` for `--os-src`. Obtain all three together at
the same immutable revision. This checks the snapshot bytes against the blob
SHA, not the repository-to-blob relationship; the connector supplies that.

## 2. Artifact identity

Add `--mode artifact --iso /work/artifacts/mistl-os.iso
--guest-mistl-bin /work/evidence/guest-mistl` to the command, passing both
resolved source directories. `SHA256SUMS` and `sources.env` must be next to
the ISO. Use the standard ISO build's files, not a regenerated checksum list
with no provenance. The gate hashes the ISO, verifies the build manifest
checksum and pin agreement, then hashes a guest-reported copy of the actual
daemon binary without executing it. An artifact cannot prove how its reporting
files were made; use authenticated build outputs and a trusted VM separately.
Do not pass a host device. The command accepts regular files only.

Exit codes: `0` for the selected checks, `1` for mismatches, `2` for invalid
or missing inputs. A source-only pass has **no artifact evidence**. An artifact
pass has **no runtime evidence**. In the guest, separately record the version
and actual executable path, confirm `mistl lm --help` and `mistl vm doctor`
for candidate builds, and then exercise boot, setup, daemon startup,
independent-node networking, VM/HA, AI, storage, fault recovery and updates.
