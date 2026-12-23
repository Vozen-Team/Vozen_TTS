//! Refuses website sign-in for accounts the operator blocked after an under-13 report.
//!
//! Wraps the Discord identity check used by the account and billing APIs: a blocked account gets
//! the same answer as an invalid token, so no personal data is read or written for it. A store
//! fault also refuses the request (these are interactive web requests, not the bot's hot path),
//! but as a temporary failure, so a valid login is not thrown away.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vozen_store::SqliteStore;

use crate::premium_api::{DiscordIdentity, DiscordIdentityVerifier, IdentityError};

pub struct ProcessingBlockIdentityVerifier {
    inner: Arc<dyn DiscordIdentityVerifier>,
    store: Arc<Mutex<SqliteStore>>,
}

impl ProcessingBlockIdentityVerifier {
    pub fn new(inner: Arc<dyn DiscordIdentityVerifier>, store: Arc<Mutex<SqliteStore>>) -> Self {
        Self { inner, store }
    }
}

#[async_trait]
impl DiscordIdentityVerifier for ProcessingBlockIdentityVerifier {
    async fn resolve_identity(&self, bearer: &str) -> Result<DiscordIdentity, IdentityError> {
        let identity = self.inner.resolve_identity(bearer).await?;
        let blocked = self
            .store
            .lock()
            .map_err(|_| IdentityError::Unavailable)?
            .is_processing_blocked(&identity.id)
            .map_err(|_| IdentityError::Unavailable)?;
        if blocked {
            Err(IdentityError::Invalid)
        } else {
            Ok(identity)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    #[async_trait]
    impl DiscordIdentityVerifier for Fixed {
        async fn resolve_identity(&self, bearer: &str) -> Result<DiscordIdentity, IdentityError> {
            Ok(DiscordIdentity {
                id: bearer.to_owned(),
                username: "fixture".into(),
                avatar: None,
                avatar_decoration_asset: None,
            })
        }
    }

    #[tokio::test]
    async fn blocked_accounts_cannot_sign_in() {
        const CHILD: &str = "123456789012345678";
        const OTHER: &str = "223456789012345678";
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        store
            .lock()
            .unwrap()
            .erase_and_block_user(CHILD, vozen_store::ProcessingBlockReason::UnderAge, 1)
            .expect("block");
        let verifier = ProcessingBlockIdentityVerifier::new(Arc::new(Fixed), store);
        assert_eq!(
            verifier.resolve_identity(CHILD).await,
            Err(IdentityError::Invalid)
        );
        assert_eq!(verifier.resolve_identity(OTHER).await.unwrap().id, OTHER);
    }

    #[tokio::test]
    async fn a_store_fault_is_temporary_and_not_a_refused_login() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let poisoned = store.clone();
        std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("fixture");
        })
        .join()
        .unwrap_err();
        let verifier = ProcessingBlockIdentityVerifier::new(Arc::new(Fixed), store);
        assert_eq!(
            verifier.resolve_identity("223456789012345678").await,
            Err(IdentityError::Unavailable)
        );
    }
}
