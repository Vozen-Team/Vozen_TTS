//! Refuses website sign-in for accounts the operator blocked after an under-13 report.
//!
//! Wraps the Discord identity check used by the account and billing APIs: a blocked account gets
//! the same answer as an invalid token, so no personal data is read or written for it. A store
//! fault also refuses the request (these are interactive web requests, not the bot's hot path).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vozen_store::SqliteStore;

use crate::premium_api::{DiscordIdentity, DiscordIdentityVerifier};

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
    async fn resolve_identity(&self, bearer: &str) -> Result<DiscordIdentity, ()> {
        let identity = self.inner.resolve_identity(bearer).await?;
        let blocked = self
            .store
            .lock()
            .map_err(|_| ())?
            .is_processing_blocked(&identity.id)
            .map_err(|_| ())?;
        if blocked { Err(()) } else { Ok(identity) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    #[async_trait]
    impl DiscordIdentityVerifier for Fixed {
        async fn resolve_identity(&self, bearer: &str) -> Result<DiscordIdentity, ()> {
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
        assert!(verifier.resolve_identity(CHILD).await.is_err());
        assert_eq!(verifier.resolve_identity(OTHER).await.unwrap().id, OTHER);
    }
}
