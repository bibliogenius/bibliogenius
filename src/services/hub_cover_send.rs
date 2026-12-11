//! What a cover photo leaves the device as (ADR-077): a clear JPEG, or a
//! blob encrypted under the cover key of the push under way.
//!
//! The format of the covers follows the format of the catalog at each push,
//! and the key changes at each rotation. The upload memory therefore records
//! what each cover was sent as ([`CoverSentAs`]), and a remembered upload
//! counts only when it matches the push under way: a rotation or a change
//! of mode inside one run sends every cover again without an explicit purge.

use crate::crypto::cover_blob::CoverKey;
use crate::crypto::errors::CryptoError;

const CONTENT_TYPE_JPEG: &str = "image/jpeg";
const CONTENT_TYPE_ENCRYPTED: &str = "application/octet-stream";

/// How the covers of one catalog push are sent to the hub.
pub enum CoverSendMode<'a> {
    /// A plain JPEG, readable by the hub.
    Clear,
    /// Encrypted under this key, derived from the catalog key of the push.
    Encrypted(&'a CoverKey),
}

/// What a remembered upload was sent as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoverSentAs {
    Clear,
    /// Encrypted under the key with this id (lowercase hex).
    UnderKey(String),
}

impl CoverSendMode<'_> {
    pub(crate) fn sent_as(&self) -> CoverSentAs {
        match self {
            Self::Clear => CoverSentAs::Clear,
            Self::Encrypted(key) => CoverSentAs::UnderKey(key.key_id_hex()),
        }
    }

    /// The request body and its content type for one cover. `node_id` and
    /// `book_id` are the two segments of the upload path, byte for byte:
    /// the reader binds the blob to the same two values, read from the
    /// cover address.
    pub(crate) fn body(
        &self,
        node_id: &str,
        book_id: &str,
        jpeg: Vec<u8>,
    ) -> Result<(Vec<u8>, &'static str), CryptoError> {
        match self {
            Self::Clear => Ok((jpeg, CONTENT_TYPE_JPEG)),
            Self::Encrypted(key) => Ok((
                key.encrypt(node_id, book_id, &jpeg)?,
                CONTENT_TYPE_ENCRYPTED,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::catalog_key::CatalogKey;
    use crate::crypto::cover_blob::is_cover_blob;

    const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0xff, 0xd9];

    #[test]
    fn a_clear_cover_leaves_as_the_jpeg_itself() {
        let (body, content_type) = CoverSendMode::Clear
            .body("node", "book", JPEG.to_vec())
            .unwrap();

        assert_eq!(body, JPEG);
        assert_eq!(content_type, "image/jpeg");
        assert_eq!(CoverSendMode::Clear.sent_as(), CoverSentAs::Clear);
    }

    #[test]
    fn an_encrypted_cover_leaves_as_a_blob_bound_to_its_path() {
        let key = CoverKey::derive(&CatalogKey::generate()).unwrap();
        let mode = CoverSendMode::Encrypted(&key);

        let (body, content_type) = mode.body("node", "book", JPEG.to_vec()).unwrap();

        assert_eq!(content_type, "application/octet-stream");
        assert!(is_cover_blob(&body));
        assert_eq!(key.decrypt("node", "book", &body).unwrap(), JPEG);
        assert!(key.decrypt("node", "another-book", &body).is_err());
        assert_eq!(mode.sent_as(), CoverSentAs::UnderKey(key.key_id_hex()));
    }

    #[test]
    fn two_keys_are_two_different_memories() {
        let one = CoverKey::derive(&CatalogKey::generate()).unwrap();
        let other = CoverKey::derive(&CatalogKey::generate()).unwrap();

        assert_ne!(
            CoverSendMode::Encrypted(&one).sent_as(),
            CoverSendMode::Encrypted(&other).sent_as()
        );
        assert_ne!(CoverSendMode::Encrypted(&one).sent_as(), CoverSentAs::Clear);
    }
}
