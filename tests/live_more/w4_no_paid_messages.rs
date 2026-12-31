// Run with `cargo test --test live_more w4_no_paid_messages:: -- --ignored`; see tests/support/mod.rs for the env.
// Unverified against a live account. Only exports with `revoke` off, so no existing link is cancelled.

use crate::support;

#[tokio::test]
#[ignore = "uses a logged-in user session"]
async fn export_no_paid_messages_token_returns_link() {
    let Some(kit) = support::Kit::from_env().await else { return };
    let token = kit.user.client.export_no_paid_messages_token().await.unwrap();
    assert!(!token.token.is_empty());
    assert!(token.link.contains(&token.token));
}
