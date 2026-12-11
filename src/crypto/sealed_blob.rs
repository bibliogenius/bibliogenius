//! Sealed blob: one-shot asymmetric encryption for hub-mediated contact sharing.
//!
//! Uses ephemeral DH (X25519) + AES-256-GCM to encrypt data for a specific
//! recipient. The hub only sees opaque blobs - it never has access to the
//! plaintext or the decryption key.
//!
//! Wire format: ephemeral_public_key (32) || nonce (12) || ciphertext (variable)
//!
//! [`seal`] and [`open`] take no context: their blobs (contact card, catalog
//! key wraps, account bundle) are told apart by the shape of their plaintext.
//! [`seal_with_context`] and [`open_with_context`] (ADR-076 D2) keep the same
//! wire format but bind a context string as the AEAD's associated data, and
//! refuse a key exchange that is not contributory. A blob from one pair never
//! opens with the other.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey, SharedSecret, StaticSecret};
use zeroize::Zeroize;

use super::encryption::{
    decrypt_aes_gcm, decrypt_aes_gcm_with_aad, derive_aes_key, encrypt_aes_gcm,
    encrypt_aes_gcm_with_aad,
};
use super::errors::CryptoError;
use super::key_exchange::{receiver_key_exchange, sender_key_exchange};

const HEADER_LEN: usize = 32 + 12; // ephemeral_public_key + nonce

/// Encrypt `plaintext` so that only the holder of `recipient_x25519_secret` can decrypt it.
///
/// Returns a base64-encoded sealed blob ready for hub storage.
pub fn seal(recipient_x25519_public: &[u8; 32], plaintext: &[u8]) -> Result<String, CryptoError> {
    let public_key = X25519PublicKey::from(*recipient_x25519_public);
    let (ephemeral_pub, aes_key) = sender_key_exchange(&public_key)?;
    let (nonce, ciphertext) = encrypt_aes_gcm(&aes_key, plaintext)?;

    // Wire format: ephemeral_pub (32) || nonce (12) || ciphertext
    let mut blob = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    blob.extend_from_slice(&ephemeral_pub);
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&ciphertext);

    Ok(BASE64.encode(&blob))
}

/// Decrypt a base64-encoded sealed blob using the recipient's static secret.
pub fn open(my_x25519_secret: &StaticSecret, sealed_base64: &str) -> Result<Vec<u8>, CryptoError> {
    let blob = BASE64
        .decode(sealed_base64)
        .map_err(|e| CryptoError::Serialization(format!("base64 decode: {e}")))?;

    if blob.len() < HEADER_LEN + 1 {
        return Err(CryptoError::Serialization(
            "sealed blob too short".to_string(),
        ));
    }

    let ephemeral_pub: [u8; 32] = blob[..32]
        .try_into()
        .map_err(|_| CryptoError::Serialization("bad ephemeral key".to_string()))?;
    let nonce: [u8; 12] = blob[32..44]
        .try_into()
        .map_err(|_| CryptoError::Serialization("bad nonce".to_string()))?;
    let ciphertext = &blob[44..];

    let ephemeral_public = X25519PublicKey::from(ephemeral_pub);
    let aes_key = receiver_key_exchange(my_x25519_secret, &ephemeral_public)?;

    decrypt_aes_gcm(&aes_key, &nonce, ciphertext)
}

/// Whether sealing for `recipient_x25519_public` would give a key that
/// depends on a secret: false for a low-order point such as the all-zero
/// key, whose exchange yields the same shared secret whatever the other
/// side holds (ADR-076 D2, D5).
pub fn is_contributory_recipient_key(recipient_x25519_public: &[u8; 32]) -> bool {
    let probe = EphemeralSecret::random_from_rng(rand::rngs::OsRng);
    probe
        .diffie_hellman(&X25519PublicKey::from(*recipient_x25519_public))
        .was_contributory()
}

/// Derive the AES key from a shared secret, refusing a non-contributory one.
fn contributory_aes_key(shared: &SharedSecret) -> Result<[u8; 32], CryptoError> {
    if !shared.was_contributory() {
        return Err(CryptoError::NonContributoryKey);
    }
    derive_aes_key(shared.as_bytes())
}

fn require_context(context: &[u8]) -> Result<(), CryptoError> {
    // GCM treats empty associated data as none: an empty context would let a
    // blob from `seal` open here, and the reverse.
    if context.is_empty() {
        return Err(CryptoError::Serialization("empty seal context".to_string()));
    }
    Ok(())
}

/// Like [`seal`], with `context` bound as associated data (ADR-076 D2).
///
/// The blob opens only through [`open_with_context`] with the same context.
/// A low-order recipient key is refused with
/// [`CryptoError::NonContributoryKey`]: it would give a constant encryption
/// key anyone could derive.
pub fn seal_with_context(
    recipient_x25519_public: &[u8; 32],
    plaintext: &[u8],
    context: &[u8],
) -> Result<String, CryptoError> {
    require_context(context)?;
    let recipient = X25519PublicKey::from(*recipient_x25519_public);
    let ephemeral_secret = EphemeralSecret::random_from_rng(rand::rngs::OsRng);
    let ephemeral_pub = X25519PublicKey::from(&ephemeral_secret);
    let shared = ephemeral_secret.diffie_hellman(&recipient);

    let mut aes_key = contributory_aes_key(&shared)?;
    let sealed = encrypt_aes_gcm_with_aad(&aes_key, plaintext, context);
    aes_key.zeroize();
    let (nonce, ciphertext) = sealed?;

    let mut blob = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    blob.extend_from_slice(ephemeral_pub.as_bytes());
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&ciphertext);

    Ok(BASE64.encode(&blob))
}

/// Open a blob made by [`seal_with_context`] with the same `context`.
pub fn open_with_context(
    my_x25519_secret: &StaticSecret,
    sealed_base64: &str,
    context: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    require_context(context)?;
    let blob = BASE64
        .decode(sealed_base64)
        .map_err(|e| CryptoError::Serialization(format!("base64 decode: {e}")))?;

    if blob.len() < HEADER_LEN + 1 {
        return Err(CryptoError::Serialization(
            "sealed blob too short".to_string(),
        ));
    }

    let ephemeral_pub: [u8; 32] = blob[..32]
        .try_into()
        .map_err(|_| CryptoError::Serialization("bad ephemeral key".to_string()))?;
    let nonce: [u8; 12] = blob[32..HEADER_LEN]
        .try_into()
        .map_err(|_| CryptoError::Serialization("bad nonce".to_string()))?;
    let ciphertext = &blob[HEADER_LEN..];

    let shared = my_x25519_secret.diffie_hellman(&X25519PublicKey::from(ephemeral_pub));
    let mut aes_key = contributory_aes_key(&shared)?;
    let opened = decrypt_aes_gcm_with_aad(&aes_key, &nonce, ciphertext, context);
    aes_key.zeroize();
    opened
}

#[cfg(test)]
mod tests {
    use super::*;
    use x25519_dalek::StaticSecret;

    #[test]
    fn seal_open_roundtrip() {
        let recipient_secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let recipient_public = X25519PublicKey::from(&recipient_secret);

        let plaintext = b"Contact: alice@example.com - Available Tue/Thu 2-6pm";
        let sealed = seal(recipient_public.as_bytes(), plaintext).unwrap();

        let decrypted = open(&recipient_secret, &sealed).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn wrong_key_cannot_open() {
        let recipient_secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let recipient_public = X25519PublicKey::from(&recipient_secret);

        let eve_secret = StaticSecret::random_from_rng(rand::rngs::OsRng);

        let sealed = seal(recipient_public.as_bytes(), b"secret contact").unwrap();

        let result = open(&eve_secret, &sealed);
        assert!(result.is_err());
    }

    #[test]
    fn tampered_blob_fails() {
        let recipient_secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let recipient_public = X25519PublicKey::from(&recipient_secret);

        let sealed = seal(recipient_public.as_bytes(), b"secret").unwrap();
        let mut bytes = BASE64.decode(&sealed).unwrap();
        // Flip a byte in the ciphertext
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let tampered = BASE64.encode(&bytes);

        let result = open(&recipient_secret, &tampered);
        assert!(result.is_err());
    }

    #[test]
    fn too_short_blob_fails() {
        let secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let short = BASE64.encode([0u8; 10]);
        let result = open(&secret, &short);
        assert!(result.is_err());
    }

    #[test]
    fn empty_plaintext_works() {
        let recipient_secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let recipient_public = X25519PublicKey::from(&recipient_secret);

        let sealed = seal(recipient_public.as_bytes(), b"").unwrap();
        let decrypted = open(&recipient_secret, &sealed).unwrap();
        assert!(decrypted.is_empty());
    }

    fn keypair() -> (StaticSecret, [u8; 32]) {
        let secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let public = *X25519PublicKey::from(&secret).as_bytes();
        (secret, public)
    }

    const CTX: &[u8] = b"bg-borrow-v1|lender|req-node|lend-node";

    #[test]
    fn context_seal_open_roundtrip() {
        let (secret, public) = keypair();
        let sealed = seal_with_context(&public, b"payload", CTX).unwrap();
        assert_eq!(
            open_with_context(&secret, &sealed, CTX).unwrap(),
            b"payload"
        );
    }

    #[test]
    fn context_mismatch_fails() {
        let (secret, public) = keypair();
        let sealed = seal_with_context(&public, b"payload", CTX).unwrap();
        for other in [
            b"bg-borrow-v1|lender|req-node|other-node".as_slice(),
            b"bg-borrow-v1|requester|req-node|lend-node",
            b"bg-borrow-v1|lender|lend-node|req-node",
            b"bg-borrow-v2|lender|req-node|lend-node",
        ] {
            assert!(open_with_context(&secret, &sealed, other).is_err());
        }
    }

    #[test]
    fn context_wrong_key_fails() {
        let (_, public) = keypair();
        let (eve, _) = keypair();
        let sealed = seal_with_context(&public, b"payload", CTX).unwrap();
        assert!(open_with_context(&eve, &sealed, CTX).is_err());
    }

    #[test]
    fn context_tampered_byte_fails() {
        let (secret, public) = keypair();
        let sealed = seal_with_context(&public, b"payload", CTX).unwrap();
        let mut bytes = BASE64.decode(&sealed).unwrap();
        for index in [0, 40, bytes.len() - 1] {
            bytes[index] ^= 0x01;
            assert!(open_with_context(&secret, &BASE64.encode(&bytes), CTX).is_err());
            bytes[index] ^= 0x01;
        }
        assert!(open_with_context(&secret, &BASE64.encode(&bytes), CTX).is_ok());
    }

    #[test]
    fn low_order_recipient_key_is_refused() {
        // The all-zero point and another point of small order on Curve25519.
        let low_order: [[u8; 32]; 2] = [[0u8; 32], {
            let mut k = [0u8; 32];
            k[0] = 1;
            k
        }];
        for key in low_order {
            assert!(!is_contributory_recipient_key(&key));
            assert!(matches!(
                seal_with_context(&key, b"payload", CTX),
                Err(CryptoError::NonContributoryKey)
            ));
        }
        let (_, good) = keypair();
        assert!(is_contributory_recipient_key(&good));
    }

    #[test]
    fn low_order_ephemeral_key_is_refused_on_open() {
        let (secret, public) = keypair();
        let sealed = seal_with_context(&public, b"payload", CTX).unwrap();
        let mut bytes = BASE64.decode(&sealed).unwrap();
        bytes[..32].copy_from_slice(&[0u8; 32]);
        assert!(matches!(
            open_with_context(&secret, &BASE64.encode(&bytes), CTX),
            Err(CryptoError::NonContributoryKey)
        ));
    }

    #[test]
    fn blobs_do_not_cross_between_the_two_pairs() {
        let (secret, public) = keypair();
        let plain = seal(&public, b"payload").unwrap();
        assert!(open_with_context(&secret, &plain, CTX).is_err());

        let bound = seal_with_context(&public, b"payload", CTX).unwrap();
        assert!(open(&secret, &bound).is_err());
    }

    #[test]
    fn empty_context_is_refused() {
        let (secret, public) = keypair();
        assert!(seal_with_context(&public, b"payload", b"").is_err());
        let plain = seal(&public, b"payload").unwrap();
        assert!(open_with_context(&secret, &plain, b"").is_err());
    }
}
