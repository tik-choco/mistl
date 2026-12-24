//! Who sent a message, as far as this node can tell.

use std::fmt;
use std::sync::Arc;

/// The other end of an authenticated session: it holds the key of [`did`] and
/// encrypted the message at hand for this node, room and purpose.
///
/// Only the session layer creates one, from a frame it decrypted. A node id or
/// a DID hello is not enough.
///
/// [`did`]: AuthenticatedPeer::did
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct AuthenticatedPeer {
    room: Arc<str>,
    node: Arc<str>,
    did: Arc<str>,
}

impl AuthenticatedPeer {
    /// `None` when the DID does not belong to `node`.
    pub(super) fn new(room: &str, node: &str, did: &str) -> Option<Self> {
        crate::identity::did_has_node_id(did, node).then(|| Self {
            room: room.into(),
            node: node.into(),
            did: did.into(),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(room: &str, did: &str) -> Self {
        Self::new(room, &crate::identity::node_id_for_did(did), did).unwrap()
    }

    /// A peer that uses its key-bound node id.
    #[cfg(test)]
    pub(crate) fn key_bound_for_test(room: &str, did: &str) -> Self {
        Self::new(room, &crate::identity::key_bound_node_id_for_did(did), did).unwrap()
    }

    pub fn room(&self) -> &str {
        &self.room
    }
    pub fn node(&self) -> &str {
        &self.node
    }
    pub fn did(&self) -> &str {
        &self.did
    }
    /// The node id this peer is metered under: the 64-bit one, whichever of
    /// its ids it uses, so a second id brings no second quota.
    pub fn account(&self) -> String {
        if crate::identity::is_key_bound_node_id(&self.node) {
            crate::identity::node_id_for_did(&self.did)
        } else {
            self.node().to_owned()
        }
    }
}

/// Unit tests name peers freely; such a DID belongs to no key.
#[cfg(test)]
impl From<&str> for AuthenticatedPeer {
    fn from(node: &str) -> Self {
        Self {
            room: "test-room".into(),
            node: node.into(),
            did: format!("did:test:{node}").into(),
        }
    }
}

impl fmt::Debug for AuthenticatedPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AuthenticatedPeer({} in {})", self.did, self.room)
    }
}

/// The sender of an inbound message. `Unverified` holds the node id that the
/// sender states itself: good for replies and rate limits, never for access.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Sender {
    Authenticated(AuthenticatedPeer),
    Unverified(String),
}

impl Sender {
    pub fn node(&self) -> &str {
        match self {
            Self::Authenticated(peer) => peer.node(),
            Self::Unverified(node) => node,
        }
    }
    /// The key for quotas and limits: a claimed node id never shares it with
    /// the peer that really has that id.
    pub fn account(&self) -> String {
        match self {
            Self::Authenticated(peer) => peer.account(),
            Self::Unverified(node) => format!("unverified:{node}"),
        }
    }
    pub fn authenticated(&self) -> Option<&AuthenticatedPeer> {
        match self {
            Self::Authenticated(peer) => Some(peer),
            Self::Unverified(_) => None,
        }
    }
}

/// A bare node id is always unverified.
impl From<&str> for Sender {
    fn from(node: &str) -> Self {
        Self::Unverified(node.to_owned())
    }
}
impl From<&String> for Sender {
    fn from(node: &String) -> Self {
        Self::Unverified(node.clone())
    }
}
impl From<String> for Sender {
    fn from(node: String) -> Self {
        Self::Unverified(node)
    }
}
impl From<AuthenticatedPeer> for Sender {
    fn from(peer: AuthenticatedPeer) -> Self {
        Self::Authenticated(peer)
    }
}
