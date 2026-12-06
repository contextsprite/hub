//! Two small ways to lock bytes.
//!
//! `seal` locks a message for the holder of an X25519 key, such as the key a
//! box makes afresh each time it starts. `wrap` locks bytes under a secret
//! both sides already hold, such as a lease key.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{ProtoError, random_bytes};

const NONCE: usize = 24;

/// A fresh X25519 pair: (secret, public).
pub fn sealing_keypair() -> ([u8; 32], [u8; 32]) {
    let secret = StaticSecret::from(random_bytes::<32>());
    let public = PublicKey::from(&secret);
    (secret.to_bytes(), public.to_bytes())
}

/// Lock `plaintext` under `key`. `context` is not secret; opening fails
/// unless the same context is given.
pub fn wrap(key: &[u8; 32], context: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let nonce: [u8; NONCE] = random_bytes();
    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    let body = cipher
        .encrypt(&XNonce::from(nonce), Payload { msg: plaintext, aad: context })
        .expect("encrypting in memory does not fail");
    [nonce.as_slice(), &body].concat()
}

pub fn unwrap(key: &[u8; 32], context: &[u8], wrapped: &[u8]) -> Result<Vec<u8>, ProtoError> {
    if wrapped.len() < NONCE {
        return Err(ProtoError::Sealed);
    }
    let (nonce, body) = wrapped.split_at(NONCE);
    let nonce: [u8; NONCE] = nonce.try_into().map_err(|_| ProtoError::Sealed)?;
    XChaCha20Poly1305::new(&Key::from(*key))
        .decrypt(&XNonce::from(nonce), Payload { msg: body, aad: context })
        .map_err(|_| ProtoError::Sealed)
}

fn shared_key(shared: &[u8; 32], sender_public: &[u8; 32], recipient: &[u8; 32], context: &[u8]) -> Result<[u8; 32], ProtoError> {
    // An all-zero result means the other side sent a degenerate public key.
    if shared.iter().all(|b| *b == 0) {
        return Err(ProtoError::Sealed);
    }
    let salt = [sender_public.as_slice(), recipient].concat();
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&salt), shared)
        .expand(&[b"sprite seal v1 ".as_slice(), context].concat(), &mut key)
        .map_err(|_| ProtoError::Sealed)?;
    Ok(key)
}

/// Lock `plaintext` so that only the holder of `recipient`'s secret can open
/// it. Each call uses a fresh sender key, so two seals never look alike.
pub fn seal(recipient: &[u8; 32], context: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, ProtoError> {
    let sender = StaticSecret::from(random_bytes::<32>());
    let sender_public = PublicKey::from(&sender).to_bytes();
    let shared = sender.diffie_hellman(&PublicKey::from(*recipient)).to_bytes();
    let key = shared_key(&shared, &sender_public, recipient, context)?;
    Ok([sender_public.as_slice(), &wrap(&key, context, plaintext)].concat())
}

pub fn open(secret: &[u8; 32], context: &[u8], sealed: &[u8]) -> Result<Vec<u8>, ProtoError> {
    if sealed.len() < 32 {
        return Err(ProtoError::Sealed);
    }
    let (sender_public, body) = sealed.split_at(32);
    let sender_public: [u8; 32] = sender_public.try_into().map_err(|_| ProtoError::Sealed)?;
    let secret = StaticSecret::from(*secret);
    let recipient = PublicKey::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&PublicKey::from(sender_public)).to_bytes();
    let key = shared_key(&shared, &sender_public, &recipient, context)?;
    unwrap(&key, context, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_opens_only_with_the_same_key_and_context() {
        let key: [u8; 32] = random_bytes();
        let wrapped = wrap(&key, b"box_1 d_1", b"the data key");
        assert_eq!(unwrap(&key, b"box_1 d_1", &wrapped).unwrap(), b"the data key");
        assert!(unwrap(&key, b"box_1 d_2", &wrapped).is_err());
        assert!(unwrap(&random_bytes(), b"box_1 d_1", &wrapped).is_err());
        let mut bent = wrapped.clone();
        *bent.last_mut().unwrap() ^= 1;
        assert!(unwrap(&key, b"box_1 d_1", &bent).is_err());
        assert!(unwrap(&key, b"box_1 d_1", &wrapped[..10]).is_err());
        assert_ne!(wrap(&key, b"c", b"same"), wrap(&key, b"c", b"same"));
    }

    #[test]
    fn seal_opens_only_for_the_recipient() {
        let (secret, public) = sealing_keypair();
        let sealed = seal(&public, b"boot_1", b"lease key").unwrap();
        assert_eq!(open(&secret, b"boot_1", &sealed).unwrap(), b"lease key");
        assert!(open(&secret, b"boot_2", &sealed).is_err());
        let (other, _) = sealing_keypair();
        assert!(open(&other, b"boot_1", &sealed).is_err());
        assert!(open(&secret, b"boot_1", &sealed[..40]).is_err());
        assert!(seal(&[0u8; 32], b"boot_1", b"x").is_err());
    }
}
