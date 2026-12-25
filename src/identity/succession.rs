//! `key.next.*` and `key.succeed*`: the spare root key and taking over with it.
//! The spare file is the encrypted envelope of `key.export`.

use std::sync::{Mutex, PoisonError};

use mist_auth::grant::BROWSER_DEFAULT;
use mist_auth::state::Device;

use super::*;
use crate::auth_state;

/// DIDs of this identity and of the spare key created for it. The spare's
/// secret is not kept.
type PendingSpare = Mutex<Option<(String, String)>>;

static PENDING: PendingSpare = Mutex::new(None);

pub(super) async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    match cmd {
        "key.next.create" => {
            join::ensure_can_issue()?;
            let identity = current(state).await?;
            create(&PENDING, identity.did(), &args).await
        }
        "key.next.confirm" => {
            join::ensure_can_issue()?;
            let identity = current(state).await?;
            confirm(&PENDING, &identity, &args).await
        }
        "key.succeed" => succeed(&args).await,
        "key.succeed.devices" => {
            let identity = current(state).await?;
            Ok(json!({ "devices": candidates(identity.did())? }))
        }
        "key.succeed.restore" => {
            join::ensure_can_issue()?;
            let identity = current(state).await?;
            restore(&identity_dir()?.join("grants.json"), &identity, &args)
        }
        _ => bail!("unknown identity command: {cmd}"),
    }
}

async fn create(pending: &PendingSpare, own: &str, args: &Value) -> Result<Value> {
    let passphrase = args
        .get("passphrase")
        .and_then(Value::as_str)
        .context("missing `passphrase`")?
        .to_string();
    backup::validate_export_passphrase(&passphrase)?;
    auth_state::check_can_commit(own)?;
    let signing_key = SigningKey::generate(&mut OsRng);
    let spare = Identity {
        did: did_from_pubkey(&signing_key.verifying_key().to_bytes()),
        signing_key,
        created_at: Utc::now().to_rfc3339(),
    };
    let did = spare.did.clone();
    let mut result = tokio::task::spawn_blocking(move || backup::export(&spare, &passphrase))
        .await
        .context("export task")??;
    result["root"] = json!(own);
    *pending.lock().unwrap_or_else(PoisonError::into_inner) = Some((own.to_owned(), did));
    Ok(result)
}

/// `data` is what was read back from the saved file.
async fn confirm(pending: &PendingSpare, identity: &Identity, args: &Value) -> Result<Value> {
    let expected = pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .filter(|(own, _)| own == identity.did())
        .context("no spare key is waiting for confirmation; create one again")?
        .1;
    let spare = backup::decode_import(args).await?;
    if spare.did != expected {
        bail!("this file is not the spare key that was just created");
    }
    auth_state::check_can_commit(identity.did())?;
    auth_state::commit_next(identity, &spare.did)?;
    *pending.lock().unwrap_or_else(PoisonError::into_inner) = None;
    Ok(json!({ "did": spare.did, "root": identity.did() }))
}

async fn succeed(args: &Value) -> Result<Value> {
    let previous = args
        .get("previous")
        .and_then(Value::as_str)
        .context("missing `previous`")?;
    pubkey_from_did(previous).context("`previous` is not an Ed25519 did:key")?;
    let at = match args.get("at").filter(|at| !at.is_null()) {
        Some(at) => Some(at.as_i64().context("`at` must be milliseconds")?),
        None => None,
    };
    if at.is_some_and(|at| at < 0 || at > Utc::now().timestamp_millis()) {
        bail!("`at` must not be in the future");
    }
    let spare = backup::decode_import(args).await?;
    let plan = auth_state::takeover(spare.did(), previous)?;
    let flag = |name: &str| args.get(name).and_then(Value::as_bool).unwrap_or(false);
    if flag("dry_run") {
        return Ok(json!({
            "previous": previous, "did": spare.did(),
            "devices": plan.devices, "warnings": plan.warnings,
        }));
    }
    if !flag("confirm") {
        bail!("taking over stops the previous root for good; pass confirm=true");
    }
    // Saved before the identity changes, so that a rerun sends the same record.
    let at = auth_state::issue_succession(&spare, previous, at)?;
    let dir = config::data_dir()?.join("identity");
    backup::import_into(&dir, &spare, true, false)?;
    join::root_replaced(previous)?;
    let restart_required = IDENTITY.get().is_some_and(|own| own.did() != spare.did());
    Ok(json!({
        "did": spare.did(), "previous": previous, "at": at,
        "restart_required": restart_required, "warnings": plan.warnings,
    }))
}

/// Devices of the previous root that can still be brought back.
fn candidates(own: &str) -> Result<Vec<Device>> {
    let (mut devices, ours) = auth_state::restorable(own)?;
    devices.retain(|d| d.did != own && !ours.iter().any(|o| o.did == d.did));
    Ok(devices)
}

fn restore(path: &Path, identity: &Identity, args: &Value) -> Result<Value> {
    let wanted = args
        .get("devices")
        .and_then(Value::as_array)
        .context("missing `devices`")?;
    let (previous, _) = auth_state::restorable(identity.did())?;
    // All are checked before any is added.
    let devices = wanted
        .iter()
        .map(|did| {
            previous
                .iter()
                .find(|d| did.as_str() == Some(d.did.as_str()))
                .with_context(|| {
                    format!("{did} is not a device of the previous root, or was revoked")
                })
        })
        .collect::<Result<Vec<_>>>()?;
    let fresh = candidates(identity.did())?;
    let mut restored: Vec<&str> = Vec::new();
    for device in devices {
        let did = device.did.as_str();
        if !fresh.iter().any(|d| d.did == did) || restored.contains(&did) {
            continue;
        }
        let now = Utc::now().timestamp_millis();
        let issued = grants::issue_all(identity, did, &BROWSER_DEFAULT, None, now)?;
        grants::commit_in(path, identity, did, &issued, false, device.kind, true)?;
        restored.push(did);
    }
    Ok(json!({ "restored": restored }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mist_auth::state::DeviceKind;

    const PASS: &str = "test passphrase";

    fn with_file(envelope: &Value, passphrase: &str) -> Value {
        json!({ "data": envelope.to_string(), "passphrase": passphrase })
    }

    fn spare_set(own: &str) -> bool {
        auth_state::check_can_commit(own).is_err()
    }

    #[tokio::test]
    async fn next_is_only_set_by_the_file_of_the_last_create() {
        auth_state::init_for_test();
        let pending = PendingSpare::default();
        let root = for_test();
        let args = json!({ "passphrase": PASS });
        let other = backup::export(&for_test(), PASS).unwrap();
        let file = with_file(&other["envelope"], PASS);
        assert!(confirm(&pending, &root, &file).await.is_err(), "no pending");
        let first = create(&pending, root.did(), &args).await.unwrap();
        let second = create(&pending, root.did(), &args).await.unwrap();
        for bad in [
            file,
            with_file(&first["envelope"], PASS),
            with_file(&second["envelope"], "wrong passphrase"),
        ] {
            assert!(confirm(&pending, &root, &bad).await.is_err());
            assert!(!spare_set(root.did()));
        }
        let good = with_file(&second["envelope"], PASS);
        confirm(&pending, &root, &good).await.unwrap();
        assert!(spare_set(root.did()));
        assert!(create(&pending, root.did(), &args).await.is_err());
    }

    #[test]
    fn restored_grants_are_kept_until_the_device_connects() {
        auth_state::init_for_test();
        let (old, new, device, gone) = (for_test(), for_test(), for_test(), for_test());
        auth_state::commit_next(&old, new.did()).unwrap();
        auth_state::device_added(&old, device.did(), DeviceKind::Native).unwrap();
        auth_state::device_added(&old, gone.did(), DeviceKind::Native).unwrap();
        auth_state::revoke_device(&old, gone.did(), 1).unwrap();
        auth_state::issue_succession(&new, old.did(), None).unwrap();

        let path =
            std::env::temp_dir().join(format!("mistl-restore-{:016x}.json", rand::random::<u64>()));
        for refused in [gone.did(), for_test().did()] {
            let args = json!({ "devices": [device.did(), refused] });
            assert!(restore(&path, &new, &args).is_err());
            assert!(!path.exists());
        }
        let args = json!({ "devices": [device.did()] });
        let done = restore(&path, &new, &args).unwrap();
        assert_eq!(done["restored"][0], device.did());
        assert!(candidates(new.did()).unwrap().is_empty());
        assert_eq!(restore(&path, &new, &args).unwrap()["restored"], json!([]));
        grants::assert_first_delivery(&path, &new, device.did());
        std::fs::remove_file(path).unwrap();
    }
}
