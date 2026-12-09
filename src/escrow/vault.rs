//! The daemon as a client of a personal vault: the keys a vault code yields
//! (as in the browsers' `mistvault` library) and its slots in a room this
//! daemon provides. Copies are made by the room's automatic replication.

use std::sync::Arc;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use hkdf::Hkdf;
use mistlib_core::storage::cid::{MULTICODEC_DAG_CBOR, MULTICODEC_RAW, compute_cid};
use mistlib_core::storage::{CHUNK_SIZE, FileManifest};
use sha2::Sha256;
use zeroize::Zeroizing;

use super::protocol::{self, Head, digest};
use super::{SLOT_WAIT, Service, local, mesh, sha2_byte, transfer};
use crate::daemon::AppState;

const CODE_PREFIX: &str = "tcv1-";
const CODE_CHARS: usize = 26;
const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const IV_BYTES: usize = 12;

/// A new code of 128 random bits.
pub(crate) fn generate_code() -> String {
    let bits = rand::random::<u128>();
    let mut code = String::from(CODE_PREFIX);
    for at in 0..CODE_CHARS {
        let shift = 123 - 5 * at as i32;
        let value = if shift >= 0 {
            bits >> shift
        } else {
            bits << -shift
        };
        code.push(char::from(ALPHABET[(value & 31) as usize]));
    }
    code
}

/// The canonical form of a code as people copy it, if it is one.
pub(crate) fn parse_code(input: &str) -> Option<String> {
    let text = input.trim().to_lowercase();
    let body: String = text
        .strip_prefix(CODE_PREFIX)?
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let mut last = 0;
    for byte in body.bytes() {
        last = ALPHABET.iter().position(|known| *known == byte)?;
    }
    // 128 bits leave the last two bits of the last character unused.
    (body.len() == CODE_CHARS && last & 3 == 0).then(|| format!("{CODE_PREFIX}{body}"))
}

/// What all keys of one app in one vault are derived from. Deriving it is slow
/// on purpose.
pub(crate) struct Master(Zeroizing<[u8; 32]>);

/// Keys of one slot.
pub(crate) struct Keys {
    pub slot: String,
    cipher: Aes256Gcm,
    signer: SigningKey,
}

impl Master {
    pub fn derive(app: &str, code: &str) -> Self {
        let mut master = Zeroizing::new([0; 32]);
        let password = Zeroizing::new(format!("tc-escrow/v1\n{app}\n{code}"));
        pbkdf2::pbkdf2_hmac::<Sha256>(
            password.as_bytes(),
            b"tc-escrow/v1/salt",
            200_000,
            &mut *master,
        );
        Self(master)
    }

    fn expand(&self, info: &str, out: &mut [u8]) {
        Hkdf::<Sha256>::new(None, &*self.0)
            .expand(info.as_bytes(), out)
            .expect("short HKDF output");
    }

    fn keys(&self, prefix: &str) -> Keys {
        let mut slot = [0; 16];
        let mut enc = Zeroizing::new([0; 32]);
        let mut seed = Zeroizing::new([0; 32]);
        self.expand(&format!("{prefix}slot"), &mut slot);
        self.expand(&format!("{prefix}enc"), &mut *enc);
        self.expand(&format!("{prefix}write"), &mut *seed);
        Keys {
            slot: hex::encode(slot),
            cipher: Aes256Gcm::new_from_slice(&*enc).expect("AES-256 key"),
            signer: SigningKey::from_bytes(&seed),
        }
    }

    /// The app's main slot.
    pub fn main(&self) -> Keys {
        self.keys("tc-escrow/v1/")
    }

    /// A further slot of the app. `name`: 1-128 of `[A-Za-z0-9_.:-]`.
    pub fn part(&self, name: &str) -> Keys {
        self.keys(&format!("tc-vault/v1/part\n{name}\n"))
    }
}

/// The room in which all apps of this vault meet their providers.
pub(crate) fn auto_room(code: &str) -> String {
    let mut room = [0; 12];
    Master::derive("tc-vault", code).expand("tc-escrow/v1/room", &mut room);
    format!("tce-{}", hex::encode(room))
}

fn aad(slot: &str, seq: u64) -> String {
    format!("tc-escrow/v1|{slot}|{seq}")
}

impl Keys {
    /// Encrypt and sign the generation that follows `after`.
    fn seal(
        &self,
        after: Option<&Head>,
        schema: &str,
        data: &[u8],
    ) -> Result<(Head, Vec<u8>, Vec<u8>)> {
        let seq = after.map_or(0, |head| head.seq) + 1;
        let iv: [u8; IV_BYTES] = rand::random();
        let aad = aad(&self.slot, seq);
        let payload = Payload {
            msg: data,
            aad: aad.as_bytes(),
        };
        let mut blob = iv.to_vec();
        blob.extend(
            self.cipher
                .encrypt(Nonce::from_slice(&iv), payload)
                .map_err(|_| anyhow!("encrypting for the vault failed"))?,
        );
        let manifest = serde_cbor::to_vec(&FileManifest {
            name: "tc-escrow.bin".into(),
            size: blob.len() as u64,
            chunks: blob
                .chunks(CHUNK_SIZE)
                .map(|chunk| compute_cid(chunk, MULTICODEC_RAW))
                .collect(),
        })?;
        let mut head = Head {
            v: 1,
            kind: "tc-escrow-head".into(),
            slot: self.slot.clone(),
            seq,
            parent: after.map(Head::hash),
            cid: compute_cid(&manifest, MULTICODEC_DAG_CBOR),
            size: blob.len() as u64,
            sha256: digest(&blob),
            comp: "none".into(),
            schema: schema.into(),
            writer: self.writer(),
            at: crate::net::peer_auth::now_ms(),
            sig: String::new(),
        };
        head.sig = URL_SAFE_NO_PAD.encode(self.signer.sign(&head.signing_payload()).to_bytes());
        Ok((head, blob, manifest))
    }

    fn open(&self, head: &Head, blob: &[u8]) -> Option<Vec<u8>> {
        if head.comp != "none" || blob.len() < IV_BYTES {
            return None;
        }
        let (iv, sealed) = blob.split_at(IV_BYTES);
        let aad = aad(&self.slot, head.seq);
        let payload = Payload {
            msg: sealed,
            aad: aad.as_bytes(),
        };
        self.cipher.decrypt(Nonce::from_slice(iv), payload).ok()
    }

    fn writer(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.signer.verifying_key().as_bytes())
    }
}

pub(crate) enum Content {
    Absent,
    Data(Vec<u8>),
    /// Known to exist, but no reachable provider has it.
    Unreadable,
}

/// A slot as this daemon currently knows it.
pub(crate) struct Slot {
    head: Option<Head>,
    pub content: Content,
}

impl Slot {
    pub fn schema(&self) -> Option<&str> {
        match self.content {
            Content::Absent => None,
            _ => self.head.as_ref().map(|head| head.schema.as_str()),
        }
    }

    /// Identifies the generation.
    pub fn version(&self) -> Option<String> {
        self.head.as_ref().map(Head::hash)
    }
}

/// Slots of a vault in one room.
pub(crate) struct Vault {
    service: Arc<Service>,
    mesh: Arc<mesh::Mesh>,
    room: String,
}

/// Why `room` cannot hold a vault written by this daemon.
pub(crate) fn check_room(cfg: &crate::config::EscrowConfig, room: &str) -> Result<()> {
    ensure!(super::valid_room(room), "invalid vault room id");
    ensure!(
        cfg.auto_replicas >= 2,
        "escrow.auto_replicas = 1 turns off copies on other machines; set it to 2 or more"
    );
    ensure!(
        !cfg.replication.iter().any(|raft| raft.room == room),
        "rooms with Raft replication are not supported here"
    );
    Ok(())
}

impl Vault {
    pub async fn open(state: &Arc<AppState>, room: &str) -> Result<Self> {
        let cfg = state.config().escrow;
        check_room(&cfg, room)?;
        ensure!(
            cfg.enabled && cfg.rooms.iter().any(|known| known == room),
            "this daemon does not provide the vault's room (run `mistl board vault on`)"
        );
        Self::new(local(state).await?, room)
    }

    pub(super) fn new(service: Arc<Service>, room: &str) -> Result<Self> {
        let mesh = service
            .mesh(room)
            .context("the vault's room opens when the daemon has restarted")?;
        Ok(Self {
            service,
            mesh,
            room: room.into(),
        })
    }

    /// Whether writing is safe: until then a newer generation may exist that
    /// this daemon has not heard of. Returns the number of other providers.
    pub fn ready(&self) -> Result<usize> {
        ensure!(
            self.service.joined.lock().unwrap().contains(&self.room),
            "not connected to the vault's room yet"
        );
        self.mesh
            .settled(&self.room)
            .context("still looking for other providers of the vault")
    }

    /// The generation this daemon knows, and whether the slot is free again.
    fn latest(&self, slot: &str) -> Option<(Head, bool)> {
        self.service.repo.latest(&self.room, slot)
    }

    pub fn version(&self, keys: &Keys) -> Option<String> {
        self.latest(&keys.slot).map(|(head, _)| head.hash())
    }

    /// Providers hold different generations with the same number. The next
    /// write settles it.
    pub fn conflict(&self, keys: &Keys) -> bool {
        self.mesh.conflict(&self.room, &keys.slot)
    }

    pub async fn get(&self, keys: &Keys) -> Result<Slot> {
        let Some((head, deleted)) = self.latest(&keys.slot) else {
            return Ok(Slot {
                head: None,
                content: Content::Absent,
            });
        };
        ensure!(
            head.writer == keys.writer(),
            "a slot of this vault is taken by another key"
        );
        if deleted {
            return Ok(Slot {
                head: Some(head),
                content: Content::Absent,
            });
        }
        let (service, room, wanted) = (self.service.clone(), self.room.clone(), head.clone());
        let held =
            tokio::task::spawn_blocking(move || service.repo.generation_bytes(&room, &wanted))
                .await?;
        let found = match held {
            Ok(Some(found)) => Some(found),
            // Not stored here: read it through another provider.
            _ => {
                let me = self.mesh.node();
                let (mesh, room, me) = (&self.mesh, &self.room, &me);
                transfer::local_generation(
                    &head,
                    self.service.cfg.max_blob_bytes,
                    |cid| async move { Ok(mesh.proxy(room, me, &cid).await) },
                )
                .await
                .unwrap_or(None)
            }
        };
        let data = found.and_then(|(blob, _)| keys.open(&head, &blob));
        Ok(Slot {
            head: Some(head),
            content: data.map_or(Content::Unreadable, Content::Data),
        })
    }

    /// Replace what `get` returned. Fails if the slot has changed since.
    /// Returns the new version.
    pub async fn put(&self, keys: &Keys, over: &Slot, schema: &str, data: &[u8]) -> Result<String> {
        let (head, blob, manifest) = keys.seal(over.head.as_ref(), schema, data)?;
        let version = head.hash();
        let stripe = usize::from(sha2_byte(&self.room, &head.slot));
        let _slot = tokio::time::timeout(SLOT_WAIT, self.service.slots[stripe].lock())
            .await
            .map_err(|_| explain("busy"))?;
        if self.mesh.behind(&self.room, &head.slot) {
            bail!("another provider has a newer version");
        }
        let (service, room, next) = (self.service.clone(), self.room.clone(), head.clone());
        tokio::task::spawn_blocking(move || -> Result<(), protocol::Error> {
            if let Some(_reservation) = service.repo.reserve(&room, &next, None, None)? {
                service.repo.commit(&room, &next, &blob, &manifest)?;
            }
            Ok(())
        })
        .await?
        .map_err(|error| explain(error.code))?;
        self.service
            .publish(&self.room, &head)
            .await
            .map_err(|error| explain(error.code))?;
        Ok(version)
    }

    /// Copies of the least replicated of `slots`, and how many there should be.
    pub fn copies(&self, slots: &[String]) -> Option<(u64, u64)> {
        let report = self.mesh.slots(&self.room);
        report["slots"]
            .as_array()?
            .iter()
            .filter(|slot| slots.iter().any(|known| slot["slot"] == known.as_str()))
            .filter_map(|slot| Some((slot["confirmed"].as_u64()?, slot["target"].as_u64()?)))
            .min()
    }
}

fn explain(code: &str) -> anyhow::Error {
    match code {
        "quota" => anyhow!(
            "the vault is full or not writable (see `mistl escrow status`, \
             escrow.max_total_bytes and escrow.max_slots_per_room)"
        ),
        "too_large" => anyhow!("a part of the board exceeds escrow.max_blob_bytes"),
        "conflict" | "deleted" => anyhow!("the vault was changed by another daemon meanwhile"),
        code => anyhow!("writing to the vault failed: {code}"),
    }
}

#[cfg(test)]
impl Vault {
    /// A connected room with this daemon as its only provider.
    pub async fn for_test(dir: std::path::PathBuf) -> Self {
        let room = "vault-test";
        let cfg = crate::config::EscrowConfig {
            enabled: true,
            rooms: vec![room.into()],
            ..Default::default()
        };
        let service = Arc::new(Service::open(dir, cfg).unwrap());
        let identity = Arc::new(crate::identity::for_test());
        let mut mesh = mesh::Mesh::new(&service, identity);
        Arc::get_mut(&mut mesh).unwrap().settle_for_test();
        *service.mesh.lock().unwrap() = Some(mesh);
        service.joined.lock().unwrap().insert(room.into());
        Self::new(service, room).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "tcv1-aaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn codes_match_the_browser_library() {
        let code = generate_code();
        assert_eq!(parse_code(&code).as_ref(), Some(&code));
        assert_ne!(code, generate_code());
        assert_eq!(
            parse_code(" TCV1-AAAA AAAA-AAAA AAAA-AAAA AAAA-AA ").as_deref(),
            Some(CODE)
        );
        let a = "a".repeat(25);
        assert!(parse_code(&format!("tcv1-{a}4")).is_some());
        for bad in [
            String::new(),
            format!("tcv1{a}a"),
            format!("tcv1-{a}"),
            format!("tcv1-{a}b"),
            format!("tcv1-{a}0"),
        ] {
            assert!(parse_code(&bad).is_none(), "{bad}");
        }
    }

    // The shared tc-escrow v1 vectors, and those for the automatic room and for
    // parts in mistvault (src/core/vectors.fixture.ts and src/parts.test.ts).
    #[test]
    fn keys_match_the_browser_library() {
        let vector: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/vectors.json")).unwrap();
        let input = |name: &str| vector["input"][name].as_str().unwrap();
        let main = Master::derive(input("app"), input("roomId"));
        let keys = main.main();
        assert_eq!(vector["slot"], keys.slot);
        assert_eq!(vector["writer_b64u"], keys.writer());
        let mut room = [0; 12];
        main.expand("tc-escrow/v1/room", &mut room);
        assert_eq!(hex::encode(room), "75ccfa7c694d3c53f7a8f4bf");

        let keys = Master::derive("tc-books", CODE).part("f:0123456789abcdef");
        assert_eq!(keys.slot, "8806befe3e3003e8185b498fdcfee507");
        assert_eq!(keys.writer(), "-vkNOQaAFiQ117-Q5mwB2XVmFRPfS_958t00UMWWYlM");
        let (mut head, _, _) = keys.seal(None, "test/1", b"").unwrap();
        assert_eq!((head.seq, &head.parent), (1, &None));
        head.verify().unwrap();
        head.seq = 1;
        let mut blob = vec![0; IV_BYTES];
        blob.extend(hex::decode("fc53f13d09ee76e08eed30641bd8b21bfca3dfc498bf056bc1e15d").unwrap());
        assert_eq!(
            keys.open(&head, &blob).as_deref(),
            Some(&b"part vector"[..])
        );
        // Another generation's number does not decrypt it.
        head.seq = 2;
        assert!(keys.open(&head, &blob).is_none());
    }
}
