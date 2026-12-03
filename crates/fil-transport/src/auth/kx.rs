//! Hybrid post-quantum key exchange for direct (QUIC) mode: X25519MLKEM768 (DESIGN.md §11).
//!
//! rustls's `ring` provider has no ML-KEM, and its `aws-lc-rs` provider is off limits for its
//! license (Cargo.toml). This module supplies the hybrid group from `ring`'s X25519 and the
//! RustCrypto `ml-kem` crate, as `draft-ietf-tls-ecdhe-mlkem` defines it (group 0x11ec):
//!
//! - client share: the ML-KEM-768 encapsulation key (1184 bytes), then the X25519 public key (32)
//! - server share: the ML-KEM-768 ciphertext (1088 bytes), then the X25519 public key (32)
//! - shared secret: the ML-KEM shared secret (32 bytes), then the X25519 shared secret (32)
//!
//! The post-quantum part comes first in all three, unlike the other hybrids. The layout follows
//! rustls's own hybrid (`crypto::aws_lc_rs::pq::hybrid`), and the interop test against OpenSSL
//! (`tests/kx_interop.rs`) checks it byte for byte.
//!
//! The hybrid comes first in [`crypto_provider`]'s groups, with X25519 still offered: a peer
//! without it (fil before this change) negotiates X25519 as before, and the client's X25519 share
//! is the hybrid's own X25519 half ([`ActiveKeyExchange::hybrid_component`]), so that costs no
//! extra round trip. Nothing on fil's wire changes: TLS negotiates the group.

use ml_kem::array::Array;
use ml_kem::kem::Decapsulate;
use ml_kem::{B32, DecapsulationKey, EncapsulationKey, KeyExport, MlKem768, Seed};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::crypto::ring as ring_provider;
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroizing;

/// The ML-KEM-768 encapsulation key's length: the post-quantum half of a client share.
const MLKEM768_ENCAP_LEN: usize = 1184;
/// The ML-KEM-768 ciphertext's length: the post-quantum half of a server share.
const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
/// The X25519 public key's length: the classical half of both shares.
const X25519_LEN: usize = 32;

/// X25519MLKEM768, for TLS 1.3 only.
pub static X25519MLKEM768: &dyn SupportedKxGroup = &Hybrid;

/// The crypto provider of both ends of a direct-mode connection: `ring`'s, with the hybrid
/// group offered first and the classical groups after it.
pub fn crypto_provider() -> CryptoProvider {
    let mut provider = ring_provider::default_provider();
    provider.kx_groups = [X25519MLKEM768]
        .into_iter()
        .chain(ring_provider::ALL_KX_GROUPS.iter().copied())
        .collect();
    provider
}

fn invalid_share() -> Error {
    Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

/// Fills `out` from the system RNG, the one rustls's `ring` provider uses.
fn fill_random(out: &mut [u8]) -> Result<(), Error> {
    SystemRandom::new()
        .fill(out)
        .map_err(|_| Error::FailedToGetRandomBytes)
}

/// The X25519 group, which `ring_provider::ALL_KX_GROUPS` lists first.
fn x25519() -> &'static dyn SupportedKxGroup {
    ring_provider::kx_group::X25519
}

#[derive(Debug)]
struct Hybrid;

impl SupportedKxGroup for Hybrid {
    /// The client side: a fresh ML-KEM-768 key pair and a fresh X25519 key pair.
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = x25519().start()?;
        // The seed, the randomness and the ML-KEM secret are wiped when dropped (`Zeroizing`),
        // as the decapsulation key is (ml-kem's `zeroize`). Best effort: a copy moved into
        // ml-kem by value, or left in a register, is out of reach.
        let mut seed = Zeroizing::new(Seed::default());
        fill_random(&mut seed)?;
        let decap = DecapsulationKey::<MlKem768>::from_seed(*seed);
        let mut pub_key = Vec::with_capacity(MLKEM768_ENCAP_LEN + X25519_LEN);
        pub_key.extend_from_slice(&decap.encapsulation_key().to_bytes());
        pub_key.extend_from_slice(classical.pub_key());
        Ok(Box::new(ActiveHybrid {
            classical,
            decap,
            pub_key,
        }))
    }

    /// The server side: encapsulate to the client's key, and complete X25519 at once.
    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if client_share.len() != MLKEM768_ENCAP_LEN + X25519_LEN {
            return Err(invalid_share());
        }
        let (pq_share, classical_share) = client_share.split_at(MLKEM768_ENCAP_LEN);
        // FIPS 203's input check: an encapsulation key whose coefficients are not all reduced
        // modulo q is refused.
        let encap_bytes = Array::try_from(pq_share).map_err(|_| invalid_share())?;
        let encap = EncapsulationKey::<MlKem768>::new(&encap_bytes).map_err(|_| invalid_share())?;
        let classical = x25519().start_and_complete(classical_share)?;

        let mut m = Zeroizing::new(B32::default());
        fill_random(&mut m)?;
        let (ciphertext, pq_secret) = encap.encapsulate_deterministic(&m);
        let pq_secret = Zeroizing::new(pq_secret);

        let mut pub_key = Vec::with_capacity(MLKEM768_CIPHERTEXT_LEN + X25519_LEN);
        pub_key.extend_from_slice(&ciphertext);
        pub_key.extend_from_slice(&classical.pub_key);
        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key,
            secret: combine(&pq_secret, classical.secret.secret_bytes()),
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

/// The client's half-done exchange: its keys, waiting for the server's share.
struct ActiveHybrid {
    classical: Box<dyn ActiveKeyExchange>,
    decap: DecapsulationKey<MlKem768>,
    pub_key: Vec<u8>,
}

impl ActiveKeyExchange for ActiveHybrid {
    fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
        if server_share.len() != MLKEM768_CIPHERTEXT_LEN + X25519_LEN {
            return Err(invalid_share());
        }
        let (pq_share, classical_share) = server_share.split_at(MLKEM768_CIPHERTEXT_LEN);
        let ciphertext = Array::try_from(pq_share).map_err(|_| invalid_share())?;
        // Decapsulation cannot fail: a bad ciphertext yields an unrelated secret (implicit
        // rejection), and the handshake then fails at Finished.
        let pq_secret = Zeroizing::new(self.decap.decapsulate(&ciphertext));
        let classical = self.classical.complete(classical_share)?;
        Ok(combine(&pq_secret, classical.secret_bytes()))
    }

    /// The X25519 half, offered on its own too: a server without the hybrid picks it with no
    /// HelloRetryRequest.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.classical.group(), self.classical.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        server_share: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.classical.complete(server_share)
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

/// The hybrid secret: ML-KEM's, then X25519's. `SharedSecret` wipes it when dropped.
fn combine(pq: &[u8], classical: &[u8]) -> SharedSecret {
    let mut secret = Vec::with_capacity(pq.len() + classical.len());
    secret.extend_from_slice(pq);
    secret.extend_from_slice(classical);
    SharedSecret::from(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let client = X25519MLKEM768.start().unwrap();
        let client_share = client.pub_key().to_vec();
        let server = X25519MLKEM768.start_and_complete(&client_share).unwrap();
        let client_secret = client.complete(&server.pub_key).unwrap();
        (
            client_share,
            server.pub_key,
            client_secret.secret_bytes().to_vec(),
            server.secret.secret_bytes().to_vec(),
        )
    }

    #[test]
    fn both_sides_agree_on_a_64_byte_secret() {
        let (client_share, server_share, client_secret, server_secret) = exchange();
        assert_eq!(client_share.len(), MLKEM768_ENCAP_LEN + X25519_LEN);
        assert_eq!(server_share.len(), MLKEM768_CIPHERTEXT_LEN + X25519_LEN);
        assert_eq!(client_secret.len(), 64);
        assert_eq!(client_secret, server_secret);
    }

    #[test]
    fn every_exchange_is_fresh() {
        let a = exchange();
        let b = exchange();
        assert_ne!(a.0, b.0, "client shares repeat");
        assert_ne!(a.1, b.1, "server shares repeat");
        assert_ne!(a.2, b.2, "secrets repeat");
    }

    #[test]
    fn the_x25519_half_is_last_and_completes_alone() {
        let client = X25519MLKEM768.start().unwrap();
        let (group, share) = client.hybrid_component().unwrap();
        assert_eq!(group, NamedGroup::X25519);
        assert_eq!(share, &client.pub_key()[MLKEM768_ENCAP_LEN..]);

        let share = share.to_vec();
        let server = x25519().start_and_complete(&share).unwrap();
        let secret = client.complete_hybrid_component(&server.pub_key).unwrap();
        assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn the_secret_is_mlkem_then_x25519() {
        // The client computes the X25519 half alone, from the last 32 bytes of the server's
        // share: it is the second half of the server's combined secret.
        let client = X25519MLKEM768.start().unwrap();
        let share = client.pub_key().to_vec();
        let server = X25519MLKEM768.start_and_complete(&share).unwrap();
        let x_only = client
            .complete_hybrid_component(&server.pub_key[MLKEM768_CIPHERTEXT_LEN..])
            .unwrap();
        assert_eq!(&server.secret.secret_bytes()[32..], x_only.secret_bytes());
    }

    #[test]
    fn wrong_lengths_are_refused() {
        let client = X25519MLKEM768.start().unwrap();
        let share = client.pub_key().to_vec();
        for bad in [
            &share[..share.len() - 1],
            &[share.as_slice(), &[0]].concat()[..],
            &[],
        ] {
            assert!(matches!(
                X25519MLKEM768.start_and_complete(bad),
                Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
            ));
        }
        let server = X25519MLKEM768.start_and_complete(&share).unwrap();
        let short = &server.pub_key[..server.pub_key.len() - 1];
        assert!(matches!(
            client.complete(short),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    #[test]
    fn an_unreduced_encapsulation_key_is_refused() {
        // 0xff bytes decode to coefficients of 4095, above q = 3329: FIPS 203's modulus check.
        let mut share = X25519MLKEM768.start().unwrap().pub_key().to_vec();
        share[..MLKEM768_ENCAP_LEN].fill(0xff);
        assert!(matches!(
            X25519MLKEM768.start_and_complete(&share),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    #[test]
    fn a_tampered_ciphertext_changes_the_secret() {
        let client = X25519MLKEM768.start().unwrap();
        let share = client.pub_key().to_vec();
        let mut server = X25519MLKEM768.start_and_complete(&share).unwrap();
        server.pub_key[0] ^= 1;
        let secret = client.complete(&server.pub_key).unwrap();
        assert_ne!(secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn the_provider_offers_the_hybrid_first_and_keeps_x25519() {
        let groups: Vec<_> = crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(groups[0], NamedGroup::X25519MLKEM768);
        assert!(groups.contains(&NamedGroup::X25519));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
    }
}
