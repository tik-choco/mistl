//! The authenticated, message-oriented provider boundary.

use anyhow::Result;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Effective session permissions supplied by the authenticator. Destructive
/// operations require an explicit grant, independently of ordinary writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Grant {
    pub read: bool,
    pub write: bool,
    pub destructive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderIdentity {
    pub origin: String,
    pub leaf_did: String,
    pub namespace: String,
    /// Initial permissions; a transport awaiting catalog review uses an empty
    /// grant and supplies its effective signed grant in `authorize_catalog`.
    pub granted: Grant,
}

/// One authenticated, authorized provider session, never a raw peer/room.
/// The implementor must enforce authentication, grant validity/expiry and
/// framing limits before delivery, and signal disconnection on revocation.
/// `send` and `recv` may run concurrently (one of each); both must be
/// cancellation-safe. `recv` returns None on EOF. Dropping the last link or
/// cancelling `closed()` terminates the transport; no automatic replay.
#[async_trait]
pub trait ProviderLink: Send + Sync + 'static {
    fn identity(&self) -> &ProviderIdentity;
    fn closed(&self) -> CancellationToken;
    /// Verify that the complete catalog (including all metadata) is covered
    /// by this session's authorization before it becomes visible. An eventual
    /// signed-grant adapter must check its catalog digest here, on every list.
    fn validate_catalog(&self, tools: &[Value]) -> Result<()>;
    /// An adapter may defer publication until the owner approves the actual
    /// authenticated catalog. No tool is forwarded while this is pending.
    async fn authorize_catalog(&self, tools: &[Value]) -> Result<Grant> {
        self.validate_catalog(tools)?;
        Ok(self.identity().granted)
    }
    async fn send(&self, message: Value) -> Result<()>;
    async fn recv(&self) -> Result<Option<Value>>;
}

#[cfg(test)]
pub(super) mod memory {
    use super::*;
    use tokio::sync::{Mutex, mpsc};

    pub struct MemoryLink {
        identity: ProviderIdentity,
        closed: CancellationToken,
        tx: mpsc::Sender<Value>,
        rx: Mutex<mpsc::Receiver<Value>>,
    }

    pub struct Provider {
        pub rx: mpsc::Receiver<Value>,
        pub tx: mpsc::Sender<Value>,
        pub closed: CancellationToken,
    }

    impl Drop for Provider {
        fn drop(&mut self) {
            self.closed.cancel();
        }
    }

    pub fn pair(identity: ProviderIdentity) -> (std::sync::Arc<MemoryLink>, Provider) {
        let (tx, rx) = mpsc::channel(16);
        let (reply, incoming) = mpsc::channel(16);
        let closed = CancellationToken::new();
        (
            std::sync::Arc::new(MemoryLink {
                identity,
                closed: closed.clone(),
                tx,
                rx: Mutex::new(incoming),
            }),
            Provider {
                rx,
                tx: reply,
                closed,
            },
        )
    }

    #[async_trait]
    impl ProviderLink for MemoryLink {
        fn identity(&self) -> &ProviderIdentity {
            &self.identity
        }
        fn closed(&self) -> CancellationToken {
            self.closed.clone()
        }
        fn validate_catalog(&self, _tools: &[Value]) -> Result<()> {
            Ok(())
        }
        async fn send(&self, message: Value) -> Result<()> {
            self.tx.send(message).await?;
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Value>> {
            Ok(self.rx.lock().await.recv().await)
        }
    }
}
