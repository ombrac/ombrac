//! How the two sides prove to each other that they know the secret
//!
//! The secret is never sent. Each side sends a [`Proof`], which it computes from
//! the secret and from the [`Binding`] of the connection. The binding is a value
//! that TLS gives to the two ends of a connection and to nobody else, so a proof
//! is worth nothing on another connection.
//!
//! This protects a client that does not verify the certificate of the server:
//! somebody in between gets a proof, but can neither use it to connect to the
//! server, nor answer with one of its own. All that is left is to try secrets
//! until one of them leads to the same proof, which takes forever if the secret
//! is long and random.

use crate::protocol::Secret;

/// Identifies a connection, see the [module documentation](self).
pub type Binding = [u8; 32];

/// Shows that the sender knows the secret, see the [module documentation](self).
pub type Proof = [u8; 32];

/// Derives the secret of the protocol from the one that the user has chosen.
///
/// Earlier versions sent a plain hash. This one differs from it, so whoever got
/// hold of that hash can't do anything with it.
pub fn derive_secret(secret: &str) -> Secret {
    blake3::derive_key("ombrac protocol 2 shared secret", secret.as_bytes())
}

/// What a client sends to prove that it knows the secret.
pub fn client_proof(secret: &Secret, binding: &Binding) -> Proof {
    prove(secret, b"client", binding)
}

/// What a server answers to prove that it knows the secret as well.
///
/// Differs from the proof of the client, which could just be sent back
/// otherwise.
pub fn server_proof(secret: &Secret, binding: &Binding) -> Proof {
    prove(secret, b"server", binding)
}

/// Compares two proofs in the same time wherever the first difference is.
pub fn matches(proof: &Proof, expected: &Proof) -> bool {
    blake3::Hash::from(*proof) == blake3::Hash::from(*expected)
}

fn prove(secret: &Secret, side: &[u8; 6], binding: &Binding) -> Proof {
    let mut hasher = blake3::Hasher::new_keyed(secret);
    hasher.update(side);
    hasher.update(binding);
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_depends_on_everything() {
        let (secret, binding) = (derive_secret("secret"), [1; 32]);
        let proof = client_proof(&secret, &binding);
        assert!(matches(&proof, &client_proof(&secret, &binding)));

        for other in [
            server_proof(&secret, &binding),
            client_proof(&secret, &[2; 32]),
            client_proof(&derive_secret("Secret"), &binding),
        ] {
            assert!(!matches(&proof, &other));
        }
    }

    #[test]
    fn the_secret_is_not_the_hash_that_version_1_sent() {
        assert_ne!(derive_secret("secret"), *blake3::hash(b"secret").as_bytes());
    }
}
