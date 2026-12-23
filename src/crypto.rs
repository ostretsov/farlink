//! The cryptography behind every TLS connection: the relay's HTTPS and
//! WebSockets, the programs' connections to it, and the direct QUIC path.
//!
//! AWS-LC through rustls. The key exchange offered first is X25519MLKEM768
//! (X25519 and the post-quantum ML-KEM-768 together): traffic recorded today
//! can't be opened later with a quantum computer, and it is no weaker than
//! X25519 if ML-KEM turns out to have a flaw. Older hosts, browsers and
//! proxies that don't know it still agree on X25519 as before.

use rustls::crypto::{CryptoProvider, aws_lc_rs};
use std::sync::Arc;

/// What every TLS setup in Farlink is built with.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

/// Make [`provider`] the process default, for the libraries that make their
/// own TLS setup (ureq, tokio-tungstenite, rustls-acme). Call before using them; more
/// than once does no harm.
pub fn init() {
    let _ = aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn the_post_quantum_key_exchange_comes_first_and_x25519_stays() {
        let groups: Vec<NamedGroup> = provider().kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(groups[0], NamedGroup::X25519MLKEM768, "{groups:?}");
        assert!(
            groups.contains(&NamedGroup::X25519),
            "hosts before the change need it: {groups:?}"
        );
    }
}
