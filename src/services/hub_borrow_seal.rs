//! Sealed hub borrow requests (ADR-076).
//!
//! A borrow request sent through the hub carries the book twice, sealed: one
//! copy for the lender's published X25519 key, one for the requester's own
//! key. The hub stores both as opaque text and serves each party its own.
//! This module holds the pure parts: the plaintext, its padding, the sealing
//! context, the checks a reader makes after opening (D3), and the ISBN
//! comparison used for duplicates (D4). Network calls live in
//! `hub_directory_service`.
//!
//! Nothing here logs an ISBN, a title or an opened plaintext (rule A2).

use serde::{Deserialize, Serialize};
use x25519_dalek::StaticSecret;

use crate::crypto::account_keys::{pad_bucket, unpad_bucket};
use crate::crypto::errors::CryptoError;
use crate::crypto::sealed_blob::{
    is_contributory_recipient_key, open_with_context, seal_with_context,
};
use crate::services::hub_directory_service::{HubBorrowRequest, HubDirectoryError, HubProfile};

/// The hub's answer to a clear duplicate, kept while clear requests last.
const HUB_DUPLICATE_MESSAGE: &str = "A pending request already exists for this book.";
/// The machine code the hub attaches to a refusal over the per-pair bound.
const HUB_PENDING_LIMIT_CODE: &str = "borrow_pending_limit";

/// Version of the sealed plaintext. A reader refuses any other (D3).
pub const BORROW_PAYLOAD_VERSION: u64 = 1;
/// Longest ISBN a reader accepts, in characters (the hub's former bound).
pub const MAX_ISBN_CHARS: usize = 20;
/// Longest title, in characters: the sender cuts there, a reader refuses more.
pub const MAX_TITLE_CHARS: usize = 500;
/// `pad_bucket` adds a 4-byte length prefix and keeps stepping above its
/// last bucket: the sender refuses by itself a plaintext that would leave
/// the 4096-byte step (D2).
pub const MAX_PLAINTEXT_BYTES: usize = 4092;
/// A reader does not even decode a sealed payload longer than this (D3).
pub const MAX_SEALED_PAYLOAD_CHARS: usize = 8192;

/// Which party a sealed copy is for. Part of the sealing context, so a copy
/// served as the other party's fails to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowRole {
    Lender,
    Requester,
}

impl BorrowRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lender => "lender",
            Self::Requester => "requester",
        }
    }
}

/// Whether a node id can go into a sealing context: the fields of
/// [`borrow_context`] are separated by `|`, so an id that holds one could
/// make two different pairs of ids read as the same context.
fn fits_context(node_id: &str) -> bool {
    !node_id.is_empty() && !node_id.contains('|')
}

/// `bg-borrow-v1|<role>|<requester_node_id>|<lender_node_id>` (ADR-076 D2).
pub fn borrow_context(role: BorrowRole, requester_node_id: &str, lender_node_id: &str) -> String {
    format!(
        "bg-borrow-v1|{}|{requester_node_id}|{lender_node_id}",
        role.as_str()
    )
}

#[derive(Serialize)]
struct PlaintextOut<'a> {
    v: u64,
    isbn: &'a str,
    title: &'a str,
}

#[derive(Deserialize)]
struct PlaintextIn {
    v: serde_json::Value,
    isbn: serde_json::Value,
    title: serde_json::Value,
}

/// The two sealed copies of one request.
#[derive(Debug, Clone)]
pub struct SealedBorrowCopies {
    pub for_lender: String,
    pub for_requester: String,
}

/// Why a request could not be sealed. No variant carries the book.
#[derive(Debug)]
pub enum BorrowSealError {
    /// The ISBN is empty or longer than [`MAX_ISBN_CHARS`]: a reader would
    /// refuse it.
    InvalidIsbn,
    /// A node id is empty or holds the context separator `|`.
    InvalidNodeId,
    /// The serialized plaintext exceeds [`MAX_PLAINTEXT_BYTES`].
    TooLarge,
    Crypto(CryptoError),
}

impl std::fmt::Display for BorrowSealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidIsbn => f.write_str("isbn is required (max 20 chars)"),
            Self::InvalidNodeId => f.write_str("node id cannot bind a sealed borrow request"),
            Self::TooLarge => f.write_str("borrow request too large to seal"),
            Self::Crypto(e) => write!(f, "borrow request sealing failed: {e}"),
        }
    }
}

/// The title as the sender seals it: cut at [`MAX_TITLE_CHARS`] characters.
fn capped_title(title: &str) -> &str {
    match title.char_indices().nth(MAX_TITLE_CHARS) {
        Some((cut, _)) => &title[..cut],
        None => title,
    }
}

/// Seal `isbn` and `title` twice, for the lender and for the requester.
pub fn seal_borrow_request(
    requester_node_id: &str,
    lender_node_id: &str,
    lender_x25519_public: &[u8; 32],
    requester_x25519_public: &[u8; 32],
    isbn: &str,
    title: &str,
) -> Result<SealedBorrowCopies, BorrowSealError> {
    if !fits_context(requester_node_id) || !fits_context(lender_node_id) {
        return Err(BorrowSealError::InvalidNodeId);
    }
    let isbn = isbn.trim();
    if isbn.is_empty() || isbn.chars().count() > MAX_ISBN_CHARS {
        return Err(BorrowSealError::InvalidIsbn);
    }
    let plaintext = serde_json::to_vec(&PlaintextOut {
        v: BORROW_PAYLOAD_VERSION,
        isbn,
        title: capped_title(title.trim()),
    })
    .map_err(|e| BorrowSealError::Crypto(CryptoError::Serialization(e.to_string())))?;
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err(BorrowSealError::TooLarge);
    }
    // Rule B9: the blob length shows a step, not a title length. Not
    // compressed, on purpose.
    let padded = pad_bucket(&plaintext);

    let for_lender = seal_with_context(
        lender_x25519_public,
        &padded,
        borrow_context(BorrowRole::Lender, requester_node_id, lender_node_id).as_bytes(),
    )
    .map_err(BorrowSealError::Crypto)?;
    let for_requester = seal_with_context(
        requester_x25519_public,
        &padded,
        borrow_context(BorrowRole::Requester, requester_node_id, lender_node_id).as_bytes(),
    )
    .map_err(BorrowSealError::Crypto)?;

    Ok(SealedBorrowCopies {
        for_lender,
        for_requester,
    })
}

/// The book, as a reader found it in its copy after the checks of D3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedBorrow {
    pub isbn: String,
    pub title: String,
}

/// Open the copy sealed for `role` and check it (ADR-076 D3). `None` means
/// the request is unreadable: wrong key, altered blob, other row, other
/// version, or a field out of bounds. Unknown JSON fields are ignored.
pub fn open_borrow_copy(
    my_x25519_secret: &StaticSecret,
    sealed_payload: &str,
    role: BorrowRole,
    requester_node_id: &str,
    lender_node_id: &str,
) -> Option<OpenedBorrow> {
    if sealed_payload.len() > MAX_SEALED_PAYLOAD_CHARS
        || !fits_context(requester_node_id)
        || !fits_context(lender_node_id)
    {
        return None;
    }
    let context = borrow_context(role, requester_node_id, lender_node_id);
    let padded = open_with_context(my_x25519_secret, sealed_payload, context.as_bytes()).ok()?;
    let plaintext = unpad_bucket(&padded).ok()?;
    let parsed: PlaintextIn = serde_json::from_slice(&plaintext).ok()?;

    if parsed.v.as_u64() != Some(BORROW_PAYLOAD_VERSION) {
        return None;
    }
    let isbn = parsed.isbn.as_str()?;
    let title = parsed.title.as_str()?;
    if isbn.chars().count() > MAX_ISBN_CHARS || title.chars().count() > MAX_TITLE_CHARS {
        return None;
    }

    Some(OpenedBorrow {
        isbn: isbn.to_string(),
        // Rendered as plain text, as before; control characters dropped.
        title: title.chars().filter(|c| !c.is_control()).collect(),
    })
}

/// The form two ISBNs are compared in for duplicates (ADR-076 D4): without
/// hyphens or spaces, check character upper-cased. An ISBN-10 and the
/// ISBN-13 of the same book stay different.
pub fn isbn_match_key(isbn: &str) -> String {
    isbn.chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .flat_map(char::to_uppercase)
        .collect()
}

/// The lender's key to seal for, when its profile says it can open a sealed
/// request (ADR-076 D5): `sealed_borrow` true and an X25519 key of 64
/// hexadecimal characters that passes the contributory check. `None` means
/// the request goes in clear.
pub fn lender_sealing_key(profile: &HubProfile) -> Option<[u8; 32]> {
    if profile.sealed_borrow != Some(true) {
        return None;
    }
    let hex_key = profile.x25519_public_key.as_deref()?;
    if hex_key.len() != 64 {
        return None;
    }
    let key: [u8; 32] = hex::decode(hex_key).ok()?.try_into().ok()?;
    is_contributory_recipient_key(&key).then_some(key)
}

/// Turn a row as the hub serves it into the row the app reads (ADR-076 D3,
/// D6). A sealed row gets its book from the caller's copy, or is marked
/// unreadable; it never falls back on clear fields. A clear row is left as
/// it is. The sealed payload is consumed either way.
pub fn open_borrow_row(
    mut row: HubBorrowRequest,
    role: BorrowRole,
    identity: Option<&StaticSecret>,
) -> HubBorrowRequest {
    let payload = row.sealed_payload.take();
    // A clear request always carries an ISBN: an empty one is a sealed row
    // whose copy is missing.
    if payload.is_none() && !row.isbn.is_empty() {
        return row;
    }
    row.sealed = true;
    let opened = match (payload, identity) {
        (Some(payload), Some(secret)) if row.isbn.is_empty() && row.book_title.is_empty() => {
            open_borrow_copy(
                secret,
                &payload,
                role,
                &row.requester_node_id,
                &row.lender_node_id,
            )
        }
        _ => None,
    };
    match opened {
        Some(book) => {
            row.isbn = book.isbn;
            row.book_title = book.title;
        }
        None => {
            row.unreadable = true;
            row.isbn.clear();
            row.book_title.clear();
        }
    }
    row
}

fn is_expired(row: &HubBorrowRequest, now: chrono::DateTime<chrono::Utc>) -> bool {
    row.expires_at
        .as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| at <= now)
}

/// Whether `outgoing` holds a pending, unexpired, readable request toward
/// `lender_node_id` for the same ISBN (ADR-076 D4). A courtesy: the hub
/// serves the 50 most recent requests only.
pub fn has_pending_duplicate(
    outgoing: &[HubBorrowRequest],
    lender_node_id: &str,
    isbn: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let wanted = isbn_match_key(isbn);
    !wanted.is_empty()
        && outgoing.iter().any(|r| {
            r.lender_node_id == lender_node_id
                && r.status == "pending"
                && !r.unreadable
                && !is_expired(r, now)
                && isbn_match_key(&r.isbn) == wanted
        })
}

/// The key under which pending incoming requests count as one: same
/// requester, same ISBN. `None` for a row that is never grouped.
fn incoming_group(row: &HubBorrowRequest) -> Option<(String, String)> {
    let isbn = isbn_match_key(&row.isbn);
    (row.status == "pending" && !row.unreadable && !isbn.is_empty())
        .then(|| (row.requester_node_id.clone(), isbn))
}

/// Oldest first: creation date, then id.
fn age_order(a: &HubBorrowRequest, b: &HubBorrowRequest) -> std::cmp::Ordering {
    let at = |r: &HubBorrowRequest| chrono::DateTime::parse_from_rfc3339(&r.created_at).ok();
    at(a).cmp(&at(b)).then(a.id.cmp(&b.id))
}

/// Keep one request per requester and ISBN, the oldest (ADR-076 D4). The
/// order of the list is kept. Unreadable rows are never grouped.
pub fn collapse_incoming_duplicates(rows: Vec<HubBorrowRequest>) -> Vec<HubBorrowRequest> {
    let mut oldest: std::collections::HashMap<(String, String), &HubBorrowRequest> =
        std::collections::HashMap::new();
    for row in &rows {
        if let Some(group) = incoming_group(row) {
            oldest
                .entry(group)
                .and_modify(|kept| {
                    if age_order(row, kept).is_lt() {
                        *kept = row;
                    }
                })
                .or_insert(row);
        }
    }
    let kept_ids: std::collections::HashSet<i64> = oldest.values().map(|r| r.id).collect();
    rows.into_iter()
        .filter(|r| incoming_group(r).is_none() || kept_ids.contains(&r.id))
        .collect()
}

/// The ids of the other pending requests shown as `target` (ADR-076 D4).
pub fn duplicates_of(rows: &[HubBorrowRequest], target: &HubBorrowRequest) -> Vec<i64> {
    let Some(group) = incoming_group(target) else {
        return Vec::new();
    };
    rows.iter()
        .filter(|r| r.id != target.id && incoming_group(r).as_ref() == Some(&group))
        .map(|r| r.id)
        .collect()
}

/// Map the hub's refusal of a new request to the codes the app translates:
/// the per-pair bound, and the clear duplicate the hub still detects.
pub fn borrow_create_error(status: u16, body: String) -> HubDirectoryError {
    let parsed = serde_json::from_str::<serde_json::Value>(&body).ok();
    let field = |name: &str| {
        parsed
            .as_ref()
            .and_then(|v| v.get(name))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    if status == 403 && field("code").as_deref() == Some(HUB_PENDING_LIMIT_CODE) {
        return HubDirectoryError::BorrowPendingLimit;
    }
    if status == 403 && field("error").as_deref() == Some(HUB_DUPLICATE_MESSAGE) {
        return HubDirectoryError::BorrowDuplicate;
    }
    HubDirectoryError::Hub(status, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use x25519_dalek::PublicKey as X25519PublicKey;

    const REQ: &str = "req-node";
    const LEND: &str = "lend-node";

    fn keypair() -> (StaticSecret, [u8; 32]) {
        let secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let public = *X25519PublicKey::from(&secret).as_bytes();
        (secret, public)
    }

    /// Seal an arbitrary plaintext the way a (possibly faulty) sender would.
    fn seal_raw(public: &[u8; 32], role: BorrowRole, plaintext: &[u8]) -> String {
        seal_with_context(
            public,
            &pad_bucket(plaintext),
            borrow_context(role, REQ, LEND).as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn both_parties_open_their_own_copy() {
        let (lender_secret, lender_public) = keypair();
        let (requester_secret, requester_public) = keypair();
        let copies = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_public,
            "9782070360024",
            "L'Étranger",
        )
        .unwrap();

        let expected = OpenedBorrow {
            isbn: "9782070360024".into(),
            title: "L'Étranger".into(),
        };
        assert_eq!(
            open_borrow_copy(
                &lender_secret,
                &copies.for_lender,
                BorrowRole::Lender,
                REQ,
                LEND
            ),
            Some(expected.clone())
        );
        assert_eq!(
            open_borrow_copy(
                &requester_secret,
                &copies.for_requester,
                BorrowRole::Requester,
                REQ,
                LEND
            ),
            Some(expected)
        );
    }

    #[test]
    fn a_copy_never_opens_as_the_other_role_or_row() {
        let (lender_secret, lender_public) = keypair();
        let (requester_secret, requester_public) = keypair();
        let copies =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_public, "123", "T").unwrap();

        // The requester's copy served to the lender, and the reverse.
        assert!(
            open_borrow_copy(
                &lender_secret,
                &copies.for_requester,
                BorrowRole::Lender,
                REQ,
                LEND
            )
            .is_none()
        );
        assert!(
            open_borrow_copy(
                &requester_secret,
                &copies.for_lender,
                BorrowRole::Requester,
                REQ,
                LEND
            )
            .is_none()
        );
        // The lender's copy moved to another requester's or lender's row.
        assert!(
            open_borrow_copy(
                &lender_secret,
                &copies.for_lender,
                BorrowRole::Lender,
                "other",
                LEND
            )
            .is_none()
        );
        assert!(
            open_borrow_copy(
                &lender_secret,
                &copies.for_lender,
                BorrowRole::Lender,
                REQ,
                "other"
            )
            .is_none()
        );
    }

    #[test]
    fn a_blob_for_another_key_is_unreadable() {
        let (_, lender_public) = keypair();
        let (_, requester_public) = keypair();
        let (eve, _) = keypair();
        let copies =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_public, "123", "T").unwrap();
        assert!(
            open_borrow_copy(&eve, &copies.for_lender, BorrowRole::Lender, REQ, LEND).is_none()
        );
    }

    #[test]
    fn padding_hides_the_title_length() {
        let (_, lender_public) = keypair();
        let (_, requester_public) = keypair();
        let short =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_public, "123", "A").unwrap();
        let long = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_public,
            "9782070360024",
            &"B".repeat(400),
        )
        .unwrap();
        assert_eq!(short.for_lender.len(), long.for_lender.len());
        assert_eq!(short.for_requester.len(), long.for_requester.len());
    }

    #[test]
    fn the_largest_request_stays_under_both_bounds() {
        let (lender_secret, lender_public) = keypair();
        let (_, requester_public) = keypair();
        // 500 characters that JSON escapes to six bytes each.
        let title = "\u{1}".repeat(MAX_TITLE_CHARS + 50);
        let copies = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_public,
            &"9".repeat(20),
            &title,
        )
        .unwrap();
        assert!(copies.for_lender.len() <= MAX_SEALED_PAYLOAD_CHARS);
        let opened = open_borrow_copy(
            &lender_secret,
            &copies.for_lender,
            BorrowRole::Lender,
            REQ,
            LEND,
        )
        .unwrap();
        // Cut at 500 by the sender, control characters dropped by the reader.
        assert_eq!(opened.title, "");
    }

    #[test]
    fn the_sender_cuts_the_title_at_500_characters() {
        let (lender_secret, lender_public) = keypair();
        let (_, requester_public) = keypair();
        let copies = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_public,
            "123",
            &"é".repeat(600),
        )
        .unwrap();
        let opened = open_borrow_copy(
            &lender_secret,
            &copies.for_lender,
            BorrowRole::Lender,
            REQ,
            LEND,
        )
        .unwrap();
        assert_eq!(opened.title.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn the_sender_refuses_an_isbn_a_reader_would_refuse() {
        let (_, k) = keypair();
        assert!(matches!(
            seal_borrow_request(REQ, LEND, &k, &k, "", "T"),
            Err(BorrowSealError::InvalidIsbn)
        ));
        assert!(matches!(
            seal_borrow_request(REQ, LEND, &k, &k, &"1".repeat(21), "T"),
            Err(BorrowSealError::InvalidIsbn)
        ));
    }

    #[test]
    fn a_low_order_lender_key_is_refused() {
        let (_, requester_public) = keypair();
        assert!(matches!(
            seal_borrow_request(REQ, LEND, &[0u8; 32], &requester_public, "123", "T"),
            Err(BorrowSealError::Crypto(CryptoError::NonContributoryKey))
        ));
    }

    #[test]
    fn reader_checks_version_and_bounds() {
        let (secret, public) = keypair();
        let read = |plaintext: &str| {
            open_borrow_copy(
                &secret,
                &seal_raw(&public, BorrowRole::Lender, plaintext.as_bytes()),
                BorrowRole::Lender,
                REQ,
                LEND,
            )
        };

        assert!(read(r#"{"v":1,"isbn":"123","title":"T"}"#).is_some());
        // Unknown fields are ignored, for a later version that adds some.
        assert!(read(r#"{"v":1,"isbn":"123","title":"T","extra":[1,2]}"#).is_some());
        assert!(read(r#"{"v":2,"isbn":"123","title":"T"}"#).is_none());
        assert!(read(r#"{"v":"1","isbn":"123","title":"T"}"#).is_none());
        assert!(read(r#"{"isbn":"123","title":"T"}"#).is_none());
        assert!(read(r#"{"v":1,"isbn":123,"title":"T"}"#).is_none());
        assert!(read(r#"{"v":1,"isbn":"123"}"#).is_none());
        assert!(
            read(&format!(
                r#"{{"v":1,"isbn":"{}","title":"T"}}"#,
                "1".repeat(21)
            ))
            .is_none()
        );
        assert!(
            read(&format!(
                r#"{{"v":1,"isbn":"1","title":"{}"}}"#,
                "t".repeat(501)
            ))
            .is_none()
        );
        assert!(read("not json").is_none());
    }

    #[test]
    fn reader_drops_control_characters_from_the_title() {
        let (secret, public) = keypair();
        let sealed = seal_raw(
            &public,
            BorrowRole::Lender,
            r#"{"v":1,"isbn":"123","title":"A\u0000B\nC\u202eD"}"#.as_bytes(),
        );
        let opened = open_borrow_copy(&secret, &sealed, BorrowRole::Lender, REQ, LEND).unwrap();
        // Control characters (Cc) only: a format character such as U+202E stays.
        assert_eq!(opened.title, "ABC\u{202e}D");
        assert!(!opened.title.chars().any(char::is_control));
    }

    #[test]
    fn an_oversized_payload_is_not_decoded() {
        let (secret, _) = keypair();
        let huge = BASE64.encode(vec![0u8; 7000]);
        assert!(huge.len() > MAX_SEALED_PAYLOAD_CHARS);
        assert!(open_borrow_copy(&secret, &huge, BorrowRole::Lender, REQ, LEND).is_none());
    }

    #[test]
    fn isbn_match_key_ignores_hyphens_spaces_and_case() {
        assert_eq!(isbn_match_key("978-2-07-036002-4"), "9782070360024");
        assert_eq!(isbn_match_key(" 2 07 036002 x "), "207036002X");
        assert_ne!(
            isbn_match_key("2070360024"),
            isbn_match_key("9782070360024")
        );
    }

    #[test]
    fn a_node_id_holding_the_separator_neither_seals_nor_opens() {
        let lender = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let requester = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let lender_pub = *x25519_dalek::PublicKey::from(&lender).as_bytes();
        let requester_pub = *x25519_dalek::PublicKey::from(&requester).as_bytes();
        let refused = seal_borrow_request(
            "r|x",
            "l",
            &lender_pub,
            &requester_pub,
            "9782070360024",
            "T",
        );
        assert!(matches!(refused, Err(BorrowSealError::InvalidNodeId)));

        let copies =
            seal_borrow_request("r", "l", &lender_pub, &requester_pub, "9782070360024", "T")
                .expect("sealed");
        assert!(
            open_borrow_copy(&lender, &copies.for_lender, BorrowRole::Lender, "r", "l").is_some()
        );
        assert!(
            open_borrow_copy(&lender, &copies.for_lender, BorrowRole::Lender, "r", "l|").is_none()
        );
    }
}
