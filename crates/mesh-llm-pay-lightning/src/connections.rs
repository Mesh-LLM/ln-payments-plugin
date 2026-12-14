//! Connection epochs keep detached recovery from reviving a disconnected peer.
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct Connections {
    peers: Mutex<BTreeMap<String, (u64, bool)>>,
    pub(crate) handshake: tokio::sync::Mutex<()>,
}
impl Connections {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (u64, bool)>> {
        self.peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(crate) fn begin(&self, peer: &str) -> Option<u64> {
        let mut peers = self.lock();
        let (epoch, connected) = peers.entry(peer.into()).or_default();
        (!*connected).then_some(*epoch)
    }
    pub(crate) fn complete(&self, peer: &str, epoch: u64) -> bool {
        let mut peers = self.lock();
        let state = peers.entry(peer.into()).or_default();
        if state.0 != epoch {
            return false;
        }
        state.1 = true;
        true
    }
    /// Current monotonic connection epoch for `peer`; incremented on every disconnect.
    pub(crate) fn epoch(&self, peer: &str) -> u64 {
        self.lock().get(peer).map_or(0, |(epoch, _)| *epoch)
    }
    /// A handshake this node initiated completed and the peer is still up.
    pub(crate) fn is_connected(&self, peer: &str) -> bool {
        self.lock()
            .get(peer)
            .is_some_and(|(_, connected)| *connected)
    }
    pub(crate) fn disconnect(&self, peer: &str) {
        let mut peers = self.lock();
        let state = peers.entry(peer.into()).or_default();
        state.0 = state.0.wrapping_add(1);
        state.1 = false;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disconnect_invalidates_pending_recovery_without_waiting_for_wallet() {
        let connections = Connections::default();
        let epoch = connections.begin("seller").unwrap();
        connections.disconnect("seller");
        assert!(!connections.complete("seller", epoch));
        let epoch = connections.begin("seller").unwrap();
        assert!(connections.complete("seller", epoch));
        assert!(connections.begin("seller").is_none());
    }
}
