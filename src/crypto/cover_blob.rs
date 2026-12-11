//! Cover photos encrypted for the readers of a catalog (ADR-077).
//!
//! A cover photo the owner sends to the hub is encrypted under a key derived
//! from the catalog key of the library (ADR-072), so the hub stores bytes it
//! has no key for and a reader opens them with the wrap it already holds.
//!
//! ```text
//! cover_key = HKDF-SHA256(ikm = catalog key, salt = key_id, info = "bg-cover-v1")
//! blob      = "BGK1" || key_id(16) || nonce(12)
//!             || AES-256-GCM-SIV(cover_key, nonce = OsRng96,
//!                                aad = "bg-cover-v1|" || node_id || "|" || key_id_hex || "|" || book_id,
//!                                plaintext = jpeg)
//! ```
//! A derived key, so that covers do not share a key with the catalog
//! ciphertext. GCM-SIV because the key is long-lived and encrypts every
//! cover at every run (B6). The associated data binds the blob to the
//! library, the key and the book: the hub cannot serve one book's photo for
//! another, nor one library's for another. `node_id` and `book_id` are the
//! two segments of the cover path, byte for byte as the owner writes them.
//!
//! Raw bytes, no base64, no compression and no padding: a JPEG does not
//! compress, and the overhead stays a fixed [`COVER_BLOB_OVERHEAD`] bytes.
//! No version counter either: a hub that serves an older photo of the same
//! book under the same key is not detected (accepted in ADR-077).
//!
//! Rule A1: the derived key is zeroized on drop and never printed.

use aes_gcm_siv::{
    Aes256GcmSiv, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::catalog_key::CatalogKey;
use super::errors::CryptoError;

const MAGIC: &[u8; 4] = b"BGK1";
const HKDF_INFO: &[u8] = b"bg-cover-v1";
const AAD_PREFIX: &[u8] = b"bg-cover-v1|";
const KEY_ID_LEN: usize = 16;
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + KEY_ID_LEN + NONCE_LEN;

/// What an encrypted cover weighs on top of its JPEG: header and tag.
pub const COVER_BLOB_OVERHEAD: usize = HEADER_LEN + TAG_LEN;

/// The cover key of one library under one catalog key: derived from it, and
/// named by the same key id.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct CoverKey {
    key_id: [u8; KEY_ID_LEN],
    key: [u8; KEY_LEN],
}

impl std::fmt::Debug for CoverKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoverKey")
            .field("key_id", &self.key_id_hex())
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl CoverKey {
    /// Derives the cover key from a catalog key. The owner and every reader
    /// that holds the wrap get the same key; nothing new is transported.
    pub fn derive(catalog_key: &CatalogKey) -> Result<Self, CryptoError> {
        let key_id = *catalog_key.key_id();
        let ikm = catalog_key.export_secret();
        let mut key = [0u8; KEY_LEN];
        Hkdf::<Sha256>::new(Some(&key_id), ikm.as_slice())
            .expand(HKDF_INFO, &mut key)
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        Ok(Self { key_id, key })
    }

    pub fn key_id_hex(&self) -> String {
        hex::encode(self.key_id)
    }

    /// Encrypts one cover for the hub, bound to the library (`node_id`) and
    /// the book (`book_id`) it is stored under.
    pub fn encrypt(
        &self,
        node_id: &str,
        book_id: &str,
        jpeg: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let mut nonce = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        self.encrypt_with_nonce(node_id, book_id, jpeg, &nonce)
    }

    /// Opens a blob produced by [`Self::encrypt`] for the same library and
    /// the same book. A blob that is too short or does not start with the
    /// magic is refused, and a blob naming another key id fails with
    /// [`CryptoError::KeyIdMismatch`], both before any decryption.
    pub fn decrypt(
        &self,
        node_id: &str,
        book_id: &str,
        blob: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        check_header(blob)?;
        if blob[MAGIC.len()..MAGIC.len() + KEY_ID_LEN] != self.key_id {
            return Err(CryptoError::KeyIdMismatch);
        }
        let nonce = Nonce::from_slice(&blob[MAGIC.len() + KEY_ID_LEN..HEADER_LEN]);
        let cipher = Aes256GcmSiv::new_from_slice(&self.key)
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        cipher
            .decrypt(
                nonce,
                Payload {
                    msg: &blob[HEADER_LEN..],
                    aad: &self.aad(node_id, book_id),
                },
            )
            .map_err(|_| CryptoError::DecryptionFailed)
    }

    fn aad(&self, node_id: &str, book_id: &str) -> Vec<u8> {
        let mut aad = Vec::with_capacity(
            AAD_PREFIX.len() + node_id.len() + 1 + KEY_ID_LEN * 2 + 1 + book_id.len(),
        );
        aad.extend_from_slice(AAD_PREFIX);
        aad.extend_from_slice(node_id.as_bytes());
        aad.push(b'|');
        aad.extend_from_slice(self.key_id_hex().as_bytes());
        aad.push(b'|');
        aad.extend_from_slice(book_id.as_bytes());
        aad
    }

    fn encrypt_with_nonce(
        &self,
        node_id: &str,
        book_id: &str,
        jpeg: &[u8],
        nonce: &[u8; NONCE_LEN],
    ) -> Result<Vec<u8>, CryptoError> {
        let cipher = Aes256GcmSiv::new_from_slice(&self.key)
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: jpeg,
                    aad: &self.aad(node_id, book_id),
                },
            )
            .map_err(|_| CryptoError::DecryptionFailed)?;

        let mut blob = Vec::with_capacity(HEADER_LEN + ciphertext.len());
        blob.extend_from_slice(MAGIC);
        blob.extend_from_slice(&self.key_id);
        blob.extend_from_slice(nonce);
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }
}

/// Whether these bytes claim to be an encrypted cover (they start with the
/// magic). A clear JPEG starts with `FF D8 FF` and never matches.
pub fn is_cover_blob(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// The key id a cover blob was produced under, read from its clear header.
/// Lets a reader tell "my key is outdated" from "the blob is broken" without
/// holding the right key.
pub fn key_id_of_blob(blob: &[u8]) -> Result<String, CryptoError> {
    check_header(blob)?;
    Ok(hex::encode(&blob[MAGIC.len()..MAGIC.len() + KEY_ID_LEN]))
}

/// Refuses bytes that cannot be a cover blob: shorter than the header and
/// the tag, or not starting with the magic.
fn check_header(blob: &[u8]) -> Result<(), CryptoError> {
    if blob.len() < COVER_BLOB_OVERHEAD || !is_cover_blob(blob) {
        return Err(CryptoError::Serialization(
            "not a cover ciphertext".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "0197f2a4-0000-7000-8000-00000000aaaa";
    const BOOK: &str = "0197f2a4-1111-7222-8333-444455556666";
    /// The smallest bytes that still look like a JPEG (magic and end marker).
    const JPEG: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0xff, 0xd9,
    ];

    fn cover_key() -> CoverKey {
        CoverKey::derive(&CatalogKey::generate()).unwrap()
    }

    #[test]
    fn encrypt_decrypt_roundtrip_gives_the_original_image() {
        let key = cover_key();
        let blob = key.encrypt(NODE, BOOK, JPEG).unwrap();

        assert_eq!(key.decrypt(NODE, BOOK, &blob).unwrap(), JPEG);
        assert_eq!(key_id_of_blob(&blob).unwrap(), key.key_id_hex());
    }

    #[test]
    fn the_owner_and_a_reader_derive_the_same_key() {
        // The reader rebuilds the catalog key from its wrap: same parts,
        // same cover key.
        let catalog_key = CatalogKey::generate();
        let readers_copy =
            CatalogKey::from_parts(*catalog_key.key_id(), *catalog_key.export_secret());
        let blob = CoverKey::derive(&catalog_key)
            .unwrap()
            .encrypt(NODE, BOOK, JPEG)
            .unwrap();

        let reader = CoverKey::derive(&readers_copy).unwrap();

        assert_eq!(reader.decrypt(NODE, BOOK, &blob).unwrap(), JPEG);
    }

    #[test]
    fn a_blob_is_not_a_jpeg_and_weighs_48_bytes_more() {
        let key = cover_key();
        let blob = key.encrypt(NODE, BOOK, JPEG).unwrap();

        assert_eq!(COVER_BLOB_OVERHEAD, 48);
        assert_eq!(blob.len(), JPEG.len() + 48);
        assert!(!blob.starts_with(&[0xff, 0xd8, 0xff]));
        assert!(is_cover_blob(&blob));
        assert!(!is_cover_blob(JPEG));
        // The image does not show through the ciphertext.
        assert!(!blob.windows(4).any(|w| w == &JPEG[..4]));
    }

    #[test]
    fn two_encryptions_of_one_cover_differ() {
        let key = cover_key();
        assert_ne!(
            key.encrypt(NODE, BOOK, JPEG).unwrap(),
            key.encrypt(NODE, BOOK, JPEG).unwrap()
        );
    }

    #[test]
    fn a_blob_moved_under_another_book_does_not_open() {
        let key = cover_key();
        let blob = key.encrypt(NODE, BOOK, JPEG).unwrap();

        assert!(matches!(
            key.decrypt(NODE, "0197f2a4-9999-7222-8333-444455556666", &blob),
            Err(CryptoError::DecryptionFailed)
        ));
    }

    #[test]
    fn a_blob_moved_under_another_node_does_not_open() {
        let key = cover_key();
        let blob = key.encrypt(NODE, BOOK, JPEG).unwrap();

        assert!(matches!(
            key.decrypt("0197f2a4-0000-7000-8000-00000000bbbb", BOOK, &blob),
            Err(CryptoError::DecryptionFailed)
        ));
    }

    #[test]
    fn ids_are_bound_byte_for_byte_without_case_folding() {
        let key = cover_key();
        let blob = key.encrypt(NODE, BOOK, JPEG).unwrap();

        assert!(key.decrypt(&NODE.to_uppercase(), BOOK, &blob).is_err());
        assert!(key.decrypt(NODE, &BOOK.to_uppercase(), &blob).is_err());
    }

    #[test]
    fn another_key_id_fails_as_a_mismatch_before_any_decryption() {
        // After a rotation the reader may still hold the old key.
        let old_key = cover_key();
        let new_key = cover_key();
        let blob = new_key.encrypt(NODE, BOOK, JPEG).unwrap();
        assert!(matches!(
            old_key.decrypt(NODE, BOOK, &blob),
            Err(CryptoError::KeyIdMismatch)
        ));

        // The verdict comes from the header alone: a blob that could not
        // decrypt under any key (random body) gets the same answer, not
        // `DecryptionFailed`.
        let mut broken = blob[..HEADER_LEN].to_vec();
        broken.extend_from_slice(&[0x5a; 40]);
        assert!(matches!(
            old_key.decrypt(NODE, BOOK, &broken),
            Err(CryptoError::KeyIdMismatch)
        ));
    }

    #[test]
    fn a_blob_under_48_bytes_is_refused() {
        let key = cover_key();
        // An empty image gives the shortest valid blob: header and tag.
        let shortest = key.encrypt(NODE, BOOK, b"").unwrap();
        assert_eq!(shortest.len(), 48);
        assert_eq!(key.decrypt(NODE, BOOK, &shortest).unwrap(), b"");

        let truncated = &shortest[..47];
        assert!(matches!(
            key.decrypt(NODE, BOOK, truncated),
            Err(CryptoError::Serialization(_))
        ));
        assert!(matches!(
            key_id_of_blob(truncated),
            Err(CryptoError::Serialization(_))
        ));
        assert!(key.decrypt(NODE, BOOK, b"").is_err());
    }

    #[test]
    fn a_blob_without_the_magic_is_refused_without_decrypting() {
        // The magic is not part of the associated data: with another magic
        // the rest of this blob would still decrypt. The refusal therefore
        // shows that the header is checked first.
        let key = cover_key();
        let mut blob = key.encrypt(NODE, BOOK, JPEG).unwrap();
        blob[..4].copy_from_slice(b"BGC1");

        assert!(matches!(
            key.decrypt(NODE, BOOK, &blob),
            Err(CryptoError::Serialization(_))
        ));
        assert!(matches!(
            key_id_of_blob(&blob),
            Err(CryptoError::Serialization(_))
        ));
        // A clear JPEG long enough to pass the length check is refused too.
        let mut jpeg = JPEG.to_vec();
        jpeg.resize(64, 0);
        assert!(matches!(
            key.decrypt(NODE, BOOK, &jpeg),
            Err(CryptoError::Serialization(_))
        ));
    }

    #[test]
    fn a_tampered_blob_is_rejected() {
        let key = cover_key();
        let mut blob = key.encrypt(NODE, BOOK, JPEG).unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 0x01;

        assert!(matches!(
            key.decrypt(NODE, BOOK, &blob),
            Err(CryptoError::DecryptionFailed)
        ));
    }

    #[test]
    fn the_derived_key_differs_from_the_catalog_key() {
        let catalog_key = CatalogKey::generate();
        let cover = CoverKey::derive(&catalog_key).unwrap();

        assert_ne!(cover.key, *catalog_key.export_secret());
        assert_eq!(cover.key_id, *catalog_key.key_id());

        // The key id salts the derivation: the same key bytes under another
        // id give another cover key.
        let same_bytes_other_id = CatalogKey::from_parts([0x42; 16], *catalog_key.export_secret());
        assert_ne!(
            CoverKey::derive(&same_bytes_other_id).unwrap().key,
            cover.key
        );
    }

    #[test]
    fn the_catalog_key_itself_does_not_open_a_cover() {
        // A cover encrypted under the catalog key bytes directly (what a
        // build without the derivation would produce) must not open.
        let catalog_key = CatalogKey::generate();
        let cover = CoverKey::derive(&catalog_key).unwrap();
        let underived = CoverKey {
            key_id: *catalog_key.key_id(),
            key: *catalog_key.export_secret(),
        };
        let blob = underived.encrypt(NODE, BOOK, JPEG).unwrap();

        assert!(matches!(
            cover.decrypt(NODE, BOOK, &blob),
            Err(CryptoError::DecryptionFailed)
        ));
    }

    #[test]
    fn test_vector_matches_an_independent_implementation() {
        // ADR-077 "Format". Expected values computed outside this code, with
        // Python `cryptography` (HKDF and AESGCMSIV).
        let mut catalog_key_bytes = [0u8; 32];
        hex::decode_to_slice(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            &mut catalog_key_bytes,
        )
        .unwrap();
        let mut key_id = [0u8; 16];
        hex::decode_to_slice("a0a1a2a3a4a5a6a7a8a9aaabacadaeaf", &mut key_id).unwrap();
        let mut nonce = [0u8; 12];
        hex::decode_to_slice("101112131415161718191a1b", &mut nonce).unwrap();

        let key = CoverKey::derive(&CatalogKey::from_parts(key_id, catalog_key_bytes)).unwrap();
        assert_eq!(
            hex::encode(key.key),
            "43e3f85e5730a169cea02835fdce920bbb07368963f4d6720156d297bebeedf4"
        );

        let blob = key.encrypt_with_nonce(NODE, BOOK, JPEG, &nonce).unwrap();
        assert_eq!(
            hex::encode(&blob),
            "42474b31a0a1a2a3a4a5a6a7a8a9aaabacadaeaf101112131415161718191a1b\
             cf06a3ec7d5463f1ced99d5e505cd2da328200475f29ca64c477e58b"
        );
        assert_eq!(key.decrypt(NODE, BOOK, &blob).unwrap(), JPEG);
    }

    #[test]
    fn debug_never_prints_the_key() {
        let key = cover_key();
        let printed = format!("{key:?}");
        assert!(printed.contains("[REDACTED]"));
        assert!(!printed.contains(&hex::encode(key.key)));
    }
}
