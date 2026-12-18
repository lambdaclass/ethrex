use std::sync::{Arc, Mutex, RwLock};

use ethereum_types::Address;
use serde::{Deserialize, Serialize};

/// `None`, which the zero address maps to, must reject every signature.
#[derive(Debug, Clone, Default)]
pub struct TrustedSequencer(Arc<RwLock<Option<Address>>>);

impl TrustedSequencer {
    pub fn new(address: Option<Address>) -> Self {
        let trusted = Self::default();
        if let Some(address) = address {
            trusted.set(address);
        }
        trusted
    }

    pub fn address(&self) -> Option<Address> {
        *self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set(&self, address: Address) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) =
            (address != Address::zero()).then_some(address);
    }

    pub fn clear(&self) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[derive(Debug, Clone)]
pub struct SequencerState(Arc<Mutex<SequencerStatus>>);

impl SequencerState {
    pub fn status(&self) -> SequencerStatus {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn new_status(&self, status: SequencerStatus) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = status;
    }
}

impl From<SequencerStatus> for SequencerState {
    fn from(status: SequencerStatus) -> Self {
        Self(Arc::new(Mutex::new(status)))
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, Copy)]
pub enum SequencerStatus {
    Sequencing,
    #[default]
    Syncing,
    Following,
}

impl std::fmt::Display for SequencerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SequencerStatus::Sequencing => write!(f, "Sequencing"),
            SequencerStatus::Syncing => write!(f, "Syncing"),
            SequencerStatus::Following => write!(f, "Following"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_address_is_not_trusted() {
        assert_eq!(TrustedSequencer::new(Some(Address::zero())).address(), None);
        assert_eq!(TrustedSequencer::new(None).address(), None);
        assert_eq!(TrustedSequencer::default().address(), None);

        let trusted = TrustedSequencer::new(Some(Address::repeat_byte(1)));
        trusted.set(Address::zero());
        assert_eq!(trusted.address(), None);
    }

    #[test]
    fn updates_are_seen_by_every_clone() {
        let trusted = TrustedSequencer::new(Some(Address::repeat_byte(1)));
        let shared = trusted.clone();
        assert_eq!(shared.address(), Some(Address::repeat_byte(1)));

        trusted.set(Address::repeat_byte(2));
        assert_eq!(shared.address(), Some(Address::repeat_byte(2)));

        trusted.clear();
        assert_eq!(shared.address(), None);
    }
}
