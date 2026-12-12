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
//! The requester's copy also carries a mark only the requester's device can
//! make (ADR-078 D5): an accepted request records a loan on that device, so
//! its copy must be one the device sealed itself, and sealed once.
//!
//! Nothing here logs an ISBN, a title, an opened plaintext, a nonce or a
//! mark (rule A2).

use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use x25519_dalek::StaticSecret;
use zeroize::Zeroizing;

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

/// HKDF info of the key the requester marks its own copy with (ADR-078 D5).
const REQUESTER_MARK_INFO: &[u8] = b"bg-borrow-v1|requester-mark";
/// Random bytes in the nonce of a requester's copy.
const MARK_NONCE_BYTES: usize = 16;
/// A copy sealed longer ago than this records no loan: it bounds what a hub
/// that keeps blobs can replay, and how long a recorded mark is kept.
pub const MARK_MAX_AGE_DAYS: i64 = 30;
/// A copy dated further ahead than this, by the reader's clock, records no
/// loan.
const MARK_MAX_AHEAD_DAYS: i64 = 1;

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
    /// The three fields of ADR-078 D5, in the requester's copy only.
    #[serde(skip_serializing_if = "Option::is_none")]
    nonce: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sealed_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mark: Option<&'a str>,
}

#[derive(Deserialize)]
struct PlaintextIn {
    v: serde_json::Value,
    isbn: serde_json::Value,
    title: serde_json::Value,
    #[serde(default)]
    nonce: Option<serde_json::Value>,
    #[serde(default)]
    sealed_at: Option<serde_json::Value>,
    #[serde(default)]
    mark: Option<serde_json::Value>,
}

/// The mark of a requester's copy that may record a loan (ADR-078 D5): made
/// by this device, for one request, sealed within the accepted window.
#[derive(Clone, PartialEq, Eq)]
pub struct RecordableMark {
    /// Lower-case hexadecimal. Names one request whatever id the hub gives it.
    pub mark: String,
    /// When the copy stops being recordable, hence how long the mark is kept.
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

impl std::fmt::Debug for RecordableMark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Rule A2: a mark never reaches a log through a derived Debug.
        f.write_str("RecordableMark([REDACTED])")
    }
}

/// `HMAC-SHA256(mark_key, lp(context) || lp(isbn) || lp(title) || lp(nonce)
/// || lp(sealed_at))`, ready to be finalized or verified (ADR-078 D5).
/// `mark_key` is HKDF-SHA256 of the requester's X25519 secret (rule B3) and
/// is zeroized on return (rule A1). Each field is preceded by its length in
/// bytes, 4 bytes big-endian, so no two field lists share a byte string.
/// `nonce` and `sealed_at` enter as the text the sealed JSON carries.
fn requester_mark_mac(
    requester_x25519_secret: &StaticSecret,
    context: &str,
    isbn: &str,
    title: &str,
    nonce: &str,
    sealed_at: &str,
) -> Option<Hmac<Sha256>> {
    let ikm = Zeroizing::new(requester_x25519_secret.to_bytes());
    let mut mark_key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(None, ikm.as_slice())
        .expand(REQUESTER_MARK_INFO, mark_key.as_mut_slice())
        .ok()?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(mark_key.as_slice()).ok()?;
    for field in [context, isbn, title, nonce, sealed_at] {
        mac.update(&u32::try_from(field.len()).ok()?.to_be_bytes());
        mac.update(field.as_bytes());
    }
    Some(mac)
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

/// Serialize and pad one copy's plaintext. Rule B9: the blob length shows a
/// step, not a title length. Not compressed, on purpose.
fn padded_plaintext(plaintext: &PlaintextOut<'_>) -> Result<Vec<u8>, BorrowSealError> {
    let bytes = serde_json::to_vec(plaintext)
        .map_err(|e| BorrowSealError::Crypto(CryptoError::Serialization(e.to_string())))?;
    if bytes.len() > MAX_PLAINTEXT_BYTES {
        return Err(BorrowSealError::TooLarge);
    }
    Ok(pad_bucket(&bytes))
}

/// Seal `isbn` and `title` twice, for the lender and for the requester.
///
/// The requester's copy is sealed for the public half of
/// `requester_x25519_secret` and carries a nonce, the sealing time and the
/// mark of ADR-078 D5, which needs the secret half. The lender's copy
/// carries none of the three.
pub fn seal_borrow_request(
    requester_node_id: &str,
    lender_node_id: &str,
    lender_x25519_public: &[u8; 32],
    requester_x25519_secret: &StaticSecret,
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
    let title = capped_title(title.trim());
    let requester_context =
        borrow_context(BorrowRole::Requester, requester_node_id, lender_node_id);

    let mut nonce_bytes = [0u8; MARK_NONCE_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = hex::encode(nonce_bytes);
    let sealed_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    // Over the values exactly as they are sealed: the reader checks the mark
    // before it strips control characters from the title.
    let mark = requester_mark_mac(
        requester_x25519_secret,
        &requester_context,
        isbn,
        title,
        &nonce,
        &sealed_at,
    )
    .map(|mac| hex::encode(mac.finalize().into_bytes()))
    .ok_or(BorrowSealError::Crypto(CryptoError::KeyDerivationFailed))?;

    let for_lender = seal_with_context(
        lender_x25519_public,
        &padded_plaintext(&PlaintextOut {
            v: BORROW_PAYLOAD_VERSION,
            isbn,
            title,
            nonce: None,
            sealed_at: None,
            mark: None,
        })?,
        borrow_context(BorrowRole::Lender, requester_node_id, lender_node_id).as_bytes(),
    )
    .map_err(BorrowSealError::Crypto)?;
    let requester_x25519_public = x25519_dalek::PublicKey::from(requester_x25519_secret).to_bytes();
    let for_requester = seal_with_context(
        &requester_x25519_public,
        &padded_plaintext(&PlaintextOut {
            v: BORROW_PAYLOAD_VERSION,
            isbn,
            title,
            nonce: Some(&nonce),
            sealed_at: Some(&sealed_at),
            mark: Some(&mark),
        })?,
        requester_context.as_bytes(),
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

/// Whether the requester's copy just opened may record a loan (ADR-078
/// D5): it carries a nonce, a date and a mark, the mark is the one this
/// device's secret gives over the sealed values, and the date is neither
/// more than [`MARK_MAX_AGE_DAYS`] old nor more than a day ahead of `now`.
/// The comparison is constant-time (`verify_slice`).
fn recordable_mark(
    my_x25519_secret: &StaticSecret,
    context: &str,
    sealed_isbn: &str,
    sealed_title: &str,
    parsed: &PlaintextIn,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<RecordableMark> {
    let nonce = parsed.nonce.as_ref()?.as_str()?;
    let sealed_at = parsed.sealed_at.as_ref()?.as_str()?;
    let mark = parsed.mark.as_ref()?.as_str()?;
    if nonce.len() != 2 * MARK_NONCE_BYTES || sealed_at.len() > 40 || mark.len() != 64 {
        return None;
    }
    let mark_bytes = hex::decode(mark).ok()?;
    requester_mark_mac(
        my_x25519_secret,
        context,
        sealed_isbn,
        sealed_title,
        nonce,
        sealed_at,
    )?
    .verify_slice(&mark_bytes)
    .ok()?;

    let sealed_at = chrono::DateTime::parse_from_rfc3339(sealed_at)
        .ok()?
        .with_timezone(&chrono::Utc);
    let expires_at = sealed_at + chrono::Duration::days(MARK_MAX_AGE_DAYS);
    if now > expires_at || sealed_at > now + chrono::Duration::days(MARK_MAX_AHEAD_DAYS) {
        return None;
    }
    Some(RecordableMark {
        mark: hex::encode(mark_bytes),
        expires_at,
    })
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
    open_borrow_copy_at(
        my_x25519_secret,
        sealed_payload,
        role,
        requester_node_id,
        lender_node_id,
        chrono::Utc::now(),
    )
    .map(|(book, _)| book)
}

/// [`open_borrow_copy`], with the verdict of ADR-078 D5 on a requester's
/// copy: `Some` mark when the copy may record a loan at `now`. A copy whose
/// mark is missing, wrong or out of date still opens and shows its title.
/// Always `None` for the lender's copy, which carries no mark.
pub fn open_borrow_copy_at(
    my_x25519_secret: &StaticSecret,
    sealed_payload: &str,
    role: BorrowRole,
    requester_node_id: &str,
    lender_node_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(OpenedBorrow, Option<RecordableMark>)> {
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

    // Checked over the sealed values, before the title is cleaned below.
    let mark = match role {
        BorrowRole::Requester => {
            recordable_mark(my_x25519_secret, &context, isbn, title, &parsed, now)
        }
        BorrowRole::Lender => None,
    };

    Some((
        OpenedBorrow {
            isbn: isbn.to_string(),
            // Rendered as plain text, as before; control characters dropped.
            title: title.chars().filter(|c| !c.is_control()).collect(),
        },
        mark,
    ))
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
            open_borrow_copy_at(
                secret,
                &payload,
                role,
                &row.requester_node_id,
                &row.lender_node_id,
                chrono::Utc::now(),
            )
        }
        _ => None,
    };
    match opened {
        Some((book, mark)) => {
            row.isbn = book.isbn;
            row.book_title = book.title;
            row.loan_mark = mark;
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
        let (requester_secret, _) = keypair();
        let copies = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_secret,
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
        let (requester_secret, _) = keypair();
        let copies =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_secret, "123", "T").unwrap();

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
        let (requester_secret, _) = keypair();
        let (eve, _) = keypair();
        let copies =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_secret, "123", "T").unwrap();
        assert!(
            open_borrow_copy(&eve, &copies.for_lender, BorrowRole::Lender, REQ, LEND).is_none()
        );
    }

    #[test]
    fn padding_hides_the_title_length() {
        let (_, lender_public) = keypair();
        let (requester_secret, _) = keypair();
        let short =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_secret, "123", "A").unwrap();
        let long = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_secret,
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
        let (requester_secret, _) = keypair();
        // 500 characters that JSON escapes to six bytes each.
        let title = "\u{1}".repeat(MAX_TITLE_CHARS + 50);
        let copies = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_secret,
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
        let (requester_secret, _) = keypair();
        let copies = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_secret,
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
        let (secret, k) = keypair();
        assert!(matches!(
            seal_borrow_request(REQ, LEND, &k, &secret, "", "T"),
            Err(BorrowSealError::InvalidIsbn)
        ));
        assert!(matches!(
            seal_borrow_request(REQ, LEND, &k, &secret, &"1".repeat(21), "T"),
            Err(BorrowSealError::InvalidIsbn)
        ));
    }

    #[test]
    fn a_low_order_lender_key_is_refused() {
        let (requester_secret, _) = keypair();
        assert!(matches!(
            seal_borrow_request(REQ, LEND, &[0u8; 32], &requester_secret, "123", "T"),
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
        let refused =
            seal_borrow_request("r|x", "l", &lender_pub, &requester, "9782070360024", "T");
        assert!(matches!(refused, Err(BorrowSealError::InvalidNodeId)));

        let copies = seal_borrow_request("r", "l", &lender_pub, &requester, "9782070360024", "T")
            .expect("sealed");
        assert!(
            open_borrow_copy(&lender, &copies.for_lender, BorrowRole::Lender, "r", "l").is_some()
        );
        assert!(
            open_borrow_copy(&lender, &copies.for_lender, BorrowRole::Lender, "r", "l|").is_none()
        );
    }

    // ── The requester's mark (ADR-078 D5) ────────────────────────────────

    /// Open a requester's copy at `now` and say whether it may record a loan.
    fn read_requester(
        secret: &StaticSecret,
        sealed: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> (OpenedBorrow, Option<RecordableMark>) {
        open_borrow_copy_at(secret, sealed, BorrowRole::Requester, REQ, LEND, now)
            .expect("the copy opens")
    }

    /// A requester's copy as a forger or a faulty sender would write it:
    /// any JSON, sealed for `public` under the requester's context.
    fn requester_copy_with(public: &[u8; 32], plaintext: &serde_json::Value) -> String {
        seal_raw(
            public,
            BorrowRole::Requester,
            plaintext.to_string().as_bytes(),
        )
    }

    /// The fields of a copy `secret` marks itself, for a chosen date.
    fn marked_plaintext(secret: &StaticSecret, title: &str, sealed_at: &str) -> serde_json::Value {
        let nonce = "ab".repeat(MARK_NONCE_BYTES);
        let context = borrow_context(BorrowRole::Requester, REQ, LEND);
        let mark = requester_mark_mac(secret, &context, "123", title, &nonce, sealed_at)
            .map(|mac| hex::encode(mac.finalize().into_bytes()))
            .unwrap();
        serde_json::json!({
            "v": 1, "isbn": "123", "title": title,
            "nonce": nonce, "sealed_at": sealed_at, "mark": mark,
        })
    }

    #[test]
    fn the_requester_s_own_copy_is_recordable() {
        let (_, lender_public) = keypair();
        let (requester_secret, _) = keypair();
        let copies =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_secret, "123", "T").unwrap();

        let now = chrono::Utc::now();
        let (book, mark) = read_requester(&requester_secret, &copies.for_requester, now);
        assert_eq!(book.title, "T");
        let mark = mark.expect("recordable");
        assert_eq!(mark.mark.len(), 64);
        assert!(mark.expires_at > now + chrono::Duration::days(MARK_MAX_AGE_DAYS - 1));

        // Two requests for the same book to the same lender: two marks.
        let again =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_secret, "123", "T").unwrap();
        let (_, other) = read_requester(&requester_secret, &again.for_requester, now);
        assert_ne!(other.unwrap().mark, mark.mark);
    }

    #[test]
    fn the_lender_s_copy_holds_no_nonce_date_or_mark() {
        let (lender_secret, lender_public) = keypair();
        let (requester_secret, _) = keypair();
        let copies =
            seal_borrow_request(REQ, LEND, &lender_public, &requester_secret, "123", "T").unwrap();

        let context = borrow_context(BorrowRole::Lender, REQ, LEND);
        let padded =
            open_with_context(&lender_secret, &copies.for_lender, context.as_bytes()).unwrap();
        let plaintext: serde_json::Value =
            serde_json::from_slice(&unpad_bucket(&padded).unwrap()).unwrap();
        assert_eq!(
            plaintext,
            serde_json::json!({ "v": 1, "isbn": "123", "title": "T" })
        );
        let (_, mark) = open_borrow_copy_at(
            &lender_secret,
            &copies.for_lender,
            BorrowRole::Lender,
            REQ,
            LEND,
            chrono::Utc::now(),
        )
        .unwrap();
        assert!(mark.is_none());
    }

    #[test]
    fn a_copy_the_device_did_not_mark_opens_but_records_nothing() {
        let (my_secret, my_public) = keypair();
        let (forger_secret, _) = keypair();
        let now = chrono::Utc::now();
        let today = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        // Sealed by someone else for the requester's key, marked with the
        // only secret the forger holds: its own.
        let forged =
            requester_copy_with(&my_public, &marked_plaintext(&forger_secret, "T", &today));
        let (book, mark) = read_requester(&my_secret, &forged, now);
        assert_eq!(book.title, "T");
        assert!(mark.is_none(), "a forged mark recorded a loan");

        // A wrong mark: one byte of a good one changed.
        let mut wrong = marked_plaintext(&my_secret, "T", &today);
        let good = wrong["mark"].as_str().unwrap().to_string();
        let flipped = if good.starts_with('0') { "1" } else { "0" };
        wrong["mark"] = serde_json::json!(format!("{flipped}{}", &good[1..]));
        assert!(
            read_requester(&my_secret, &requester_copy_with(&my_public, &wrong), now)
                .1
                .is_none()
        );

        // A good mark moved onto another title.
        let mut moved = marked_plaintext(&my_secret, "T", &today);
        moved["title"] = serde_json::json!("Another book");
        assert!(
            read_requester(&my_secret, &requester_copy_with(&my_public, &moved), now)
                .1
                .is_none()
        );

        // No mark at all, the copy of a build before this one.
        let unmarked = serde_json::json!({ "v": 1, "isbn": "123", "title": "T" });
        let (book, mark) =
            read_requester(&my_secret, &requester_copy_with(&my_public, &unmarked), now);
        assert_eq!(book.title, "T");
        assert!(mark.is_none());

        // Fields of the wrong type or size do not verify either.
        for (field, value) in [
            ("nonce", serde_json::json!(7)),
            ("nonce", serde_json::json!("ab")),
            ("mark", serde_json::json!("zz".repeat(32))),
            ("sealed_at", serde_json::json!(null)),
        ] {
            let mut odd = marked_plaintext(&my_secret, "T", &today);
            odd[field] = value;
            assert!(
                read_requester(&my_secret, &requester_copy_with(&my_public, &odd), now)
                    .1
                    .is_none(),
                "{field}"
            );
        }
    }

    #[test]
    fn a_copy_out_of_date_records_nothing() {
        let (my_secret, my_public) = keypair();
        let now = chrono::Utc::now();
        let dated = |days: i64, minutes: i64| {
            let at = now + chrono::Duration::days(days) + chrono::Duration::minutes(minutes);
            let plaintext = marked_plaintext(
                &my_secret,
                "T",
                &at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            );
            read_requester(
                &my_secret,
                &requester_copy_with(&my_public, &plaintext),
                now,
            )
            .1
        };

        assert!(dated(0, 0).is_some());
        assert!(
            dated(-MARK_MAX_AGE_DAYS, 5).is_some(),
            "just inside the age limit"
        );
        assert!(
            dated(-MARK_MAX_AGE_DAYS, -5).is_none(),
            "older than the age limit"
        );
        assert!(
            dated(MARK_MAX_AHEAD_DAYS, -5).is_some(),
            "a clock slightly ahead"
        );
        assert!(
            dated(MARK_MAX_AHEAD_DAYS, 5).is_none(),
            "dated too far ahead"
        );

        // A date that is not one.
        let plaintext = marked_plaintext(&my_secret, "T", "yesterday");
        assert!(
            read_requester(
                &my_secret,
                &requester_copy_with(&my_public, &plaintext),
                now
            )
            .1
            .is_none()
        );
    }

    #[test]
    fn a_title_holding_a_tab_or_a_newline_still_verifies() {
        let (_, lender_public) = keypair();
        let (requester_secret, _) = keypair();
        let copies = seal_borrow_request(
            REQ,
            LEND,
            &lender_public,
            &requester_secret,
            "123",
            "Tab\there\nand a line",
        )
        .unwrap();
        let (book, mark) =
            read_requester(&requester_secret, &copies.for_requester, chrono::Utc::now());
        // The mark covers the title as sealed; the reader cleans it after.
        assert_eq!(book.title, "Tabhereand a line");
        assert!(mark.is_some());
    }

    #[test]
    fn a_mark_never_shows_in_debug_output() {
        let mark = RecordableMark {
            mark: "ab".repeat(32),
            expires_at: chrono::Utc::now(),
        };
        assert!(!format!("{mark:?}").contains("abab"));
    }
}
