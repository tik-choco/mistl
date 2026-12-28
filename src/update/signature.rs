//! Release signatures over `SHA256SUMS.txt`: minisign (Ed25519) and, in builds
//! that pin a second key, SLH-DSA-SHA2-192s (FIPS 205). A build that pins both
//! accepts a release only if **both** signatures verify, so an update stays
//! safe while either scheme holds. See docs/release-signing.md.

use anyhow::{Context, Result, bail, ensure};
use fips205::slh_dsa_sha2_192s::{PK_LEN, PublicKey, SIG_LEN};
use fips205::traits::{SerDes, Verifier};
use tracing::debug;

use super::{ReleaseAsset, ReleaseInfo, SUMS_SIG_ASSET, parse_sha256sums, verify_sums_signature};

/// Release asset holding the raw SLH-DSA signature of `SHA256SUMS.txt`.
const SLHDSA_SIG_ASSET: &str = "SHA256SUMS.txt.slhdsa";
/// FIPS 205 context string, so that a signature made with this key for
/// anything else is not a release signature. Also in scripts/sign-release.sh
/// and scripts/verify-release.sh.
const SLHDSA_CONTEXT: &[u8] = b"mistl-release/v1/minisign+slh-dsa-sha2-192s";
/// A minisig file is ~350 bytes; anything bigger is not one.
const MAX_MINISIG_BYTES: u64 = 4 * 1024;

const SLHDSA_PUBKEY: Option<&str> = option_env!("MISTL_RELEASE_SLHDSA_PUBKEY");

// An SLH-DSA key alone would look like a signed build but is a mistake.
const _: () = assert!(
    !is_set(SLHDSA_PUBKEY) || is_set(super::RELEASE_PUBKEY),
    "MISTL_RELEASE_SLHDSA_PUBKEY needs MISTL_RELEASE_PUBKEY as well"
);

// Blank or only a comment: a mistake as well, not a build without keys.
const _: () = assert!(
    !is_set(super::RELEASE_PUBKEY) || has_key_line(super::RELEASE_PUBKEY),
    "MISTL_RELEASE_PUBKEY is set but contains no key"
);
const _: () = assert!(
    !is_set(SLHDSA_PUBKEY) || has_key_line(SLHDSA_PUBKEY),
    "MISTL_RELEASE_SLHDSA_PUBKEY is set but contains no key"
);

/// Only an empty value counts as "no key", like an unset one.
const fn is_set(key: Option<&str>) -> bool {
    matches!(key, Some(key) if !key.is_empty())
}

/// Whether any line is more than blanks or minisign's comment.
const fn has_key_line(key: Option<&str>) -> bool {
    const COMMENT: &[u8] = b"untrusted comment:";
    let Some(key) = key else { return false };
    let mut rest = key.as_bytes().trim_ascii();
    while !rest.is_empty() {
        let mut same = 0;
        while same < COMMENT.len() && same < rest.len() && rest[same] == COMMENT[same] {
            same += 1;
        }
        if same < COMMENT.len() {
            return true;
        }
        while let [byte, tail @ ..] = rest {
            if *byte == b'\n' {
                break;
            }
            rest = tail;
        }
        rest = rest.trim_ascii();
    }
    false
}

/// The public keys a build pins. `None` means that no signature of that kind is
/// asked for.
#[derive(Clone, Copy)]
pub(super) struct Keys<'k> {
    pub minisign: Option<&'k str>,
    pub slhdsa: Option<&'k str>,
}

impl<'k> Keys<'k> {
    /// The keys compiled into this build.
    pub fn pinned() -> Self {
        Self::from_settings(super::RELEASE_PUBKEY, SLHDSA_PUBKEY)
    }

    /// Anything but an empty value stays a key, so that an unusable one refuses
    /// every release instead of turning the check off.
    fn from_settings(minisign: Option<&'k str>, slhdsa: Option<&'k str>) -> Self {
        Self {
            minisign: minisign.filter(|key| !key.is_empty()),
            slhdsa: slhdsa.filter(|key| !key.is_empty()),
        }
    }
}

/// Download `SHA256SUMS.txt` and every signature `keys` asks for, and return
/// the checksums only if all of them verify, together with the checksum of
/// `asset`. The file names in there contain the version, so correctly signed
/// files of an older release do not pass as `release`.
pub(super) async fn fetch_sums<'a, F>(
    release: &'a ReleaseInfo,
    asset: &ReleaseAsset,
    keys: Keys<'_>,
    get: impl Fn(&'a ReleaseAsset, u64) -> F,
) -> Result<(Vec<u8>, String)>
where
    F: Future<Output = Result<Vec<u8>>>,
{
    ensure!(
        keys.minisign.is_some() || keys.slhdsa.is_none(),
        "update: this build pins an SLH-DSA key but no minisign key; refusing to update"
    );
    let sums_asset = release
        .assets
        .iter()
        .find(|asset| asset.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .with_context(|| {
            format!(
                "release v{} has no SHA256SUMS.txt; refusing to install an unverifiable binary \
                 (see {})",
                release.version, release.notes_url
            )
        })?;
    let sums = get(sums_asset, super::MAX_DOWNLOAD_BYTES).await?;

    let minisig = match (keys.minisign, release.asset(SUMS_SIG_ASSET)) {
        (Some(_), Some(sig)) => Some(get(sig, MAX_MINISIG_BYTES).await?),
        _ => None,
    };
    verify_sums_signature(keys.minisign, &sums, minisig.as_deref())?;
    if let Some(key) = keys.slhdsa {
        let sig = release.asset(SLHDSA_SIG_ASSET).with_context(|| {
            format!("update: release has no {SLHDSA_SIG_ASSET}; refusing a half-signed release")
        })?;
        verify_slhdsa(key, &sums, &get(sig, SIG_LEN as u64).await?)?;
    }

    let expected = parse_sha256sums(&String::from_utf8_lossy(&sums), &asset.name)
        .with_context(|| format!("update: SHA256SUMS.txt has no entry for {}", asset.name))?;
    Ok((sums, expected))
}

fn verify_slhdsa(key: &str, sums: &[u8], sig: &[u8]) -> Result<()> {
    use base64::Engine;
    let key: [u8; PK_LEN] = base64::engine::general_purpose::STANDARD
        .decode(key.trim())
        .ok()
        .and_then(|key| key.try_into().ok())
        .context("update: embedded SLH-DSA public key is invalid")?;
    let key = PublicKey::try_from_bytes(key)
        .map_err(|error| anyhow::anyhow!("update: embedded SLH-DSA public key: {error}"))?;
    let sig: &[u8; SIG_LEN] = sig.try_into().map_err(|_| {
        anyhow::anyhow!(
            "update: malformed {SLHDSA_SIG_ASSET}: {} bytes instead of {SIG_LEN}",
            sig.len()
        )
    })?;
    if !key.verify(sums, sig, SLHDSA_CONTEXT) {
        bail!("update: SHA256SUMS.txt signature check failed: SLH-DSA; refusing");
    }
    debug!("update: checksums SLH-DSA signature verified");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{TARGET, asset_name, fetch_binary, sha256_hex, should_stage};
    use super::*;

    // Made with throwaway keys by scripts/sign-release.sh (minisign 0.12,
    // OpenSSL 3.5.5); the secret keys were not kept.
    const MINISIGN: &str = include_str!("testdata/test.minisign.pub");
    const SLHDSA: &str = include_str!("testdata/test.slhdsa.pub");
    const OTHER_MINISIGN: &str = include_str!("testdata/other.minisign.pub");
    const OTHER_SLHDSA: &str = include_str!("testdata/other.slhdsa.pub");
    const BOTH: Keys = Keys {
        minisign: Some(MINISIGN),
        slhdsa: Some(SLHDSA),
    };
    const SUMS: &str = "SHA256SUMS.txt";

    type Files = Vec<(&'static str, Vec<u8>)>;

    macro_rules! release_files {
        ($dir:literal) => {
            vec![
                (
                    SUMS,
                    include_bytes!(concat!("testdata/", $dir, "/SHA256SUMS.txt")).to_vec(),
                ),
                (
                    SUMS_SIG_ASSET,
                    include_bytes!(concat!("testdata/", $dir, "/SHA256SUMS.txt.minisig")).to_vec(),
                ),
                (
                    SLHDSA_SIG_ASSET,
                    include_bytes!(concat!("testdata/", $dir, "/SHA256SUMS.txt.slhdsa")).to_vec(),
                ),
            ]
        };
    }

    fn new_files() -> Files {
        release_files!("v2.0.0")
    }

    fn old_files() -> Files {
        release_files!("v1.0.0")
    }

    fn without(name: &str) -> Files {
        let mut files = new_files();
        files.retain(|(file, _)| *file != name);
        files
    }

    fn with(name: &str, change: impl Fn(&mut Vec<u8>)) -> Files {
        let mut files = new_files();
        change(&mut files.iter_mut().find(|(file, _)| *file == name).unwrap().1);
        files
    }

    /// What the updater does with a release `version` that has `files`, up to
    /// the checksum it would hold the binary to.
    async fn check(version: &str, files: &Files, keys: Keys<'_>) -> Result<String> {
        let asset = |name: &str| ReleaseAsset {
            name: name.to_string(),
            download_url: String::new(),
        };
        let release = ReleaseInfo {
            version: version.to_string(),
            notes_url: String::new(),
            prerelease: false,
            published_at: None,
            assets: files.iter().map(|(name, _)| asset(name)).collect(),
        };
        let binary = asset(&asset_name(version, "x86_64-unknown-linux-gnu"));
        let get = |asset: &ReleaseAsset, max: u64| {
            let (_, body) = files.iter().find(|(name, _)| *name == asset.name).unwrap();
            let body = (body.len() as u64 <= max).then(|| body.clone());
            async move { body.context("exceeded") }
        };
        Ok(fetch_sums(&release, &binary, keys, get).await?.1)
    }

    async fn refused(version: &str, files: &Files, keys: Keys<'_>, why: &str) {
        let error = check(version, files, keys).await.expect_err(why);
        assert!(format!("{error:#}").contains(why), "{why}: {error:#}");
    }

    #[tokio::test]
    async fn a_release_with_both_signatures_is_accepted() {
        for (version, files) in [("1.0.0", old_files()), ("2.0.0", new_files())] {
            let expected = sha256_hex(format!("dummy release binary {version}").as_bytes());
            assert_eq!(check(version, &files, BOTH).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn both_signatures_must_be_there() {
        let unsigned = vec![new_files().swap_remove(0)];
        refused("2.0.0", &unsigned, BOTH, "unsigned release").await;
        refused("2.0.0", &without(SUMS_SIG_ASSET), BOTH, "unsigned release").await;
        let files = without(SLHDSA_SIG_ASSET);
        refused("2.0.0", &files, BOTH, "half-signed release").await;
    }

    #[tokio::test]
    async fn one_valid_signature_does_not_make_up_for_the_other() {
        // Correct signatures by the right keys, but over the older checksums.
        let old = old_files();
        let mixed = with(SUMS_SIG_ASSET, |sig| sig.clone_from(&old[1].1));
        refused("2.0.0", &mixed, BOTH, "signature check failed").await;
        let mixed = with(SLHDSA_SIG_ASSET, |sig| sig.clone_from(&old[2].1));
        refused("2.0.0", &mixed, BOTH, "check failed: SLH-DSA").await;
    }

    #[tokio::test]
    async fn a_signature_by_another_key_is_refused() {
        let files = new_files();
        let keys = Keys {
            minisign: Some(OTHER_MINISIGN),
            ..BOTH
        };
        refused("2.0.0", &files, keys, "signature check failed").await;
        let keys = Keys {
            slhdsa: Some(OTHER_SLHDSA),
            ..BOTH
        };
        refused("2.0.0", &files, keys, "check failed: SLH-DSA").await;
    }

    #[tokio::test]
    async fn altered_files_are_refused() {
        let flip = |at: usize| move |bytes: &mut Vec<u8>| bytes[at] ^= 1;
        let files = with(SUMS, flip(0));
        refused("2.0.0", &files, BOTH, "signature check failed").await;
        // SLH-DSA refuses it as well, not only minisign, which is checked first.
        let error = verify_slhdsa(SLHDSA, &files[0].1, &files[2].1).unwrap_err();
        assert!(error.to_string().contains("check failed: SLH-DSA"));

        // The randomizer, the few-time signature and the end of the hypertree.
        for at in [0, 24, SIG_LEN - 1] {
            let files = with(SLHDSA_SIG_ASSET, flip(at));
            refused("2.0.0", &files, BOTH, "check failed: SLH-DSA").await;
        }
        let files = with(SLHDSA_SIG_ASSET, |sig| sig.truncate(SIG_LEN - 1));
        refused("2.0.0", &files, BOTH, "malformed").await;
        let files = with(SLHDSA_SIG_ASSET, Vec::clear);
        refused("2.0.0", &files, BOTH, "malformed").await;
        let files = with(SLHDSA_SIG_ASSET, |sig| sig.push(0));
        refused("2.0.0", &files, BOTH, "exceeded").await;
    }

    #[tokio::test]
    async fn an_old_release_is_not_an_update() {
        // Offered as what it is: without an explicit version, updates only go up.
        assert!(!should_stage("2.0.0", "1.0.0", false));
        // Its correctly signed files under a newer version number.
        refused("3.0.0", &old_files(), BOTH, "no entry for mistl-v3.0.0").await;
    }

    #[tokio::test]
    async fn builds_with_fewer_keys() {
        let minisign_only = Keys {
            slhdsa: None,
            ..BOTH
        };
        // Installs from before the second key take releases with and without it.
        for files in [new_files(), without(SLHDSA_SIG_ASSET)] {
            check("2.0.0", &files, minisign_only).await.unwrap();
        }
        let files = without(SUMS_SIG_ASSET);
        refused("2.0.0", &files, minisign_only, "unsigned release").await;

        let none = Keys {
            minisign: None,
            slhdsa: None,
        };
        let unsigned = vec![new_files().swap_remove(0)];
        check("2.0.0", &unsigned, none).await.unwrap();

        let slhdsa_only = Keys {
            minisign: None,
            ..BOTH
        };
        refused("2.0.0", &new_files(), slhdsa_only, "no minisign key").await;
    }

    #[tokio::test]
    async fn an_unusable_pinned_key_refuses_everything() {
        for key in ["", "not-a-key", MINISIGN, &SLHDSA[4..]] {
            let keys = Keys {
                slhdsa: Some(key),
                ..BOTH
            };
            refused("2.0.0", &new_files(), keys, "public key is invalid").await;
        }
    }

    /// Releases signed just now, judged with the keys compiled into this build:
    /// everything the updater does before it touches the installed program,
    /// except the transfer itself. `just test-release-signing --updater` makes
    /// the files and builds this with throwaway keys.
    #[tokio::test]
    #[ignore = "needs files from scripts/test-release-signing.mjs --updater"]
    async fn offered_releases() {
        #[derive(serde::Deserialize)]
        struct Offers {
            keys: [String; 2],
            installed: String,
            cases: Vec<Case>,
        }
        #[derive(serde::Deserialize)]
        struct Case {
            title: String,
            dir: std::path::PathBuf,
            version: String,
            want: Option<String>,
        }

        async fn offer(installed: &str, case: &Case) -> Result<()> {
            let mut assets = Vec::new();
            for file in std::fs::read_dir(&case.dir)? {
                assets.push(ReleaseAsset {
                    name: file?.file_name().into_string().unwrap(),
                    download_url: String::new(),
                });
            }
            let release = ReleaseInfo {
                version: case.version.clone(),
                notes_url: String::new(),
                prerelease: false,
                published_at: None,
                assets,
            };
            ensure!(
                should_stage(installed, &release.version, false),
                "not newer than {installed}"
            );
            // An older release under a newer number has no file of that name,
            // but an attacker would add one.
            let name = asset_name(&release.version, TARGET);
            let asset = ReleaseAsset {
                name,
                download_url: String::new(),
            };
            let read = |asset: &ReleaseAsset| std::fs::read(case.dir.join(&asset.name));
            let (sums, expected) = fetch_sums(&release, &asset, Keys::pinned(), |asset, max| {
                let body = read(asset);
                async move {
                    let body = body?;
                    ensure!(body.len() as u64 <= max, "exceeded");
                    Ok(body)
                }
            })
            .await?;
            let binary = fetch_binary(&release, &asset, &sums, &expected, |asset| {
                let body = read(asset);
                async move { Ok(body?) }
            })
            .await?;
            ensure!(binary == format!("dummy binary {}", case.version).as_bytes());
            Ok(())
        }

        let list = std::env::var("MISTL_TEST_RELEASES").expect("MISTL_TEST_RELEASES");
        let offers: Offers = serde_json::from_slice(&std::fs::read(list).unwrap()).unwrap();
        let pinned = Keys::pinned();
        assert_eq!(pinned.minisign, Some(offers.keys[0].as_str()));
        assert_eq!(pinned.slhdsa, Some(offers.keys[1].as_str()));

        let mut failed = 0;
        for case in &offers.cases {
            let result = offer(&offers.installed, case).await;
            let good = match (&result, &case.want) {
                (Ok(()), None) => true,
                (Err(error), Some(want)) => format!("{error:#}").contains(want),
                _ => false,
            };
            failed += usize::from(!good);
            let mark = if good { "ok  " } else { "FAIL" };
            let kind = if case.want.is_none() {
                "update "
            } else {
                "refuse "
            };
            println!("{mark} {kind} updater: {}", case.title);
            if !good {
                println!("  got {result:?}");
            }
        }
        assert_eq!(failed, 0);
    }

    #[tokio::test]
    async fn a_setting_without_a_key_does_not_turn_the_check_off() {
        const COMMENT: &str = "untrusted comment: minisign public key 0123456789ABCDEF";
        let comment_crlf = format!(" \r\n{COMMENT}\r\n\r\n");
        for blank in [" ", "\n", "\r\n\t ", COMMENT, &comment_crlf] {
            // Refused when compiling, and if that were missed, when updating.
            assert!(is_set(Some(blank)) && !has_key_line(Some(blank)));
            let keys = Keys::from_settings(Some(blank), None);
            refused("2.0.0", &new_files(), keys, "public key is empty").await;
            let keys = Keys::from_settings(Some(MINISIGN), Some(blank));
            refused("2.0.0", &new_files(), keys, "public key is invalid").await;
        }

        let file = format!("{COMMENT}\r\n{MINISIGN}\r\n");
        for key in [MINISIGN, SLHDSA, &file] {
            assert!(has_key_line(Some(key)));
        }
        for unset in [None, Some("")] {
            assert!(!is_set(unset));
            let keys = Keys::from_settings(unset, unset);
            assert!(keys.minisign.is_none() && keys.slhdsa.is_none());
        }
    }

    #[test]
    fn the_release_scripts_use_the_same_context_and_names() {
        let context = std::str::from_utf8(SLHDSA_CONTEXT).unwrap();
        for script in [
            include_str!("../../scripts/sign-release.sh"),
            include_str!("../../scripts/verify-release.sh"),
        ] {
            assert!(script.contains(&format!("context=\"{context}\"\n")));
            for name in [SUMS_SIG_ASSET, SLHDSA_SIG_ASSET] {
                let suffix = name.strip_prefix(SUMS).unwrap();
                assert!(script.contains(&format!("\"$sums{suffix}\"")), "{name}");
            }
        }
    }
}
