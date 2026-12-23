//! National library catalogues outside France, asked by ISBN over SRU.
//!
//! One row of [`CATALOGS`] per catalogue: the ISBN registration groups it is
//! asked for and how to write its query. All three answer in MARC21 (see
//! `marc21.rs`), need no key and no account, and receive nothing but the ISBN.
//! Adding a country is adding a row.
//!
//! Terms read on the official pages on 2026-12-23: the bibliographic records
//! of the three libraries are published under CC0 1.0. Their cover images and
//! the publishers' blurbs the DNB links to are not, and are not read here. A
//! summary written in the record itself (`520`, which LIBRIS often carries)
//! is read as part of the record.

use std::io::Read;
use std::time::Duration;

use once_cell::sync::Lazy;
use tokio::sync::Semaphore;

use super::API_USER_AGENT;
use super::marc21::{self, CatalogBook};

pub struct NationalCatalog {
    /// Name in the search source settings: `disable_fallback:<key>` in the
    /// profile's modules turns the catalogue off.
    pub key: &'static str,
    /// Name in the logs.
    pub name: &'static str,
    /// Starts of the ISBN-13 numbers this catalogue is asked for.
    isbn_prefixes: &'static [&'static str],
    /// The SRU request, complete but for the ISBN that ends it.
    query_url: &'static str,
    /// One request at a time per server.
    gate: Semaphore,
}

/// The catalogues, by ISBN registration group. The group is the publisher's
/// language area, not the reader's language: 978-3 covers Germany, Austria and
/// German-speaking Switzerland, and a French reader scanning a German book is
/// served like anyone else.
pub static CATALOGS: [NationalCatalog; 3] = [
    NationalCatalog {
        key: "dnb",
        name: "DNB",
        isbn_prefixes: &["9783"],
        query_url: "https://services.dnb.de/sru/dnb?version=1.1&operation=searchRetrieve&recordSchema=MARC21-xml&maximumRecords=3&query=num%3D",
        gate: Semaphore::const_new(1),
    },
    NationalCatalog {
        key: "bne",
        name: "BNE",
        isbn_prefixes: &["97884"],
        query_url: "https://catalogo.bne.es/view/sru/34BNE_INST?version=1.2&operation=searchRetrieve&recordSchema=marcxml&maximumRecords=3&query=alma.isbn%3D",
        gate: Semaphore::const_new(1),
    },
    NationalCatalog {
        key: "libris",
        name: "LIBRIS",
        isbn_prefixes: &["97891"],
        query_url: "https://libris.kb.se/sru/libris?version=1.2&operation=searchRetrieve&recordSchema=marcxml&maximumRecords=3&query=bath.isbn%3D",
        gate: Semaphore::const_new(1),
    },
];

/// The catalogue of the ISBN's registration group, if there is one. An ISBN-10
/// is read under its ISBN-13 form.
pub fn catalog_for_isbn(isbn: &str) -> Option<&'static NationalCatalog> {
    let isbn13 = crate::utils::isbn::to_isbn13(isbn)?;
    CATALOGS
        .iter()
        .find(|c| c.isbn_prefixes.iter().any(|p| isbn13.starts_with(p)))
}

/// Ask a catalogue for the book carrying this ISBN. `Ok(None)` when it has no
/// record of it.
pub async fn lookup_isbn(
    catalog: &NationalCatalog,
    isbn: &str,
) -> Result<Option<CatalogBook>, String> {
    // Only a checked ISBN is written into the URL: digits, and X for an
    // ISBN-10 check digit that the ISBN-13 form no longer has.
    let isbn13 = crate::utils::isbn::to_isbn13(isbn)
        .ok_or_else(|| format!("{}: not an ISBN", catalog.name))?;
    let url = format!("{}{}", catalog.query_url, isbn13);
    let _one_at_a_time = catalog
        .gate
        .acquire()
        .await
        .map_err(|e| format!("{}: {}", catalog.name, e))?;
    let xml = fetch(&url, catalog.name).await?;
    marc21::book_for_isbn(&xml, &isbn13)
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// The DNB refuses a request now and then (429) whatever the pace, with no
/// `Retry-After`; asked again a second later it answers. On 30 lookups one
/// second apart, 6 needed a second request and 1 a third (2026-12-23).
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(1);
const BUSY_RETRIES: usize = 2;
/// A LIBRIS record lists the holdings of every library that owns the book:
/// 107 kB for a popular title, 11 kB compressed.
const MAX_WIRE_BYTES: usize = 512 * 1024;
const MAX_XML_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

static CLIENT: Lazy<Result<reqwest::Client, String>> = Lazy::new(|| {
    reqwest::Client::builder()
        .user_agent(API_USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        // A catalogue that moves may redirect, but never off HTTPS: the
        // request carries the ISBN someone is looking up.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.url().scheme() != "https" {
                attempt.error("redirect to a non-HTTPS address refused")
            } else if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))
});

/// Fetch one SRU answer as text: compressed on the wire, bounded in size both
/// before and after decompression, asked again when the server is busy.
async fn fetch(url: &str, name: &str) -> Result<String, String> {
    let client = CLIENT.as_ref().map_err(Clone::clone)?;
    let mut response = send(client, url, name).await?;
    for _ in 0..BUSY_RETRIES {
        if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            break;
        }
        tokio::time::sleep(BUSY_RETRY_DELAY).await;
        response = send(client, url, name).await?;
    }
    if !response.status().is_success() {
        return Err(format!("{} answered {}", name, response.status()));
    }

    let gzipped = response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("{}: reading the answer failed: {}", name, e))?
    {
        if body.len() + chunk.len() > MAX_WIRE_BYTES {
            return Err(format!("{}: answer too large", name));
        }
        body.extend_from_slice(&chunk);
    }

    let mut xml = String::new();
    let read = if gzipped {
        flate2::read::GzDecoder::new(body.as_slice())
            .take(MAX_XML_BYTES + 1)
            .read_to_string(&mut xml)
    } else {
        body.as_slice()
            .take(MAX_XML_BYTES + 1)
            .read_to_string(&mut xml)
    };
    read.map_err(|e| format!("{}: unreadable answer: {}", name, e))?;
    if xml.len() as u64 > MAX_XML_BYTES {
        return Err(format!("{}: answer too large", name));
    }
    Ok(xml)
}

async fn send(
    client: &reqwest::Client,
    url: &str,
    name: &str,
) -> Result<reqwest::Response, String> {
    client
        .get(url)
        // Asked for by hand: the HTTP client is built without transparent
        // decompression, and these answers shrink about tenfold.
        .header(reqwest::header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .map_err(|e| format!("{} request failed: {}", name, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn the_registration_group_chooses_the_catalogue() {
        let key = |isbn: &str| catalog_for_isbn(isbn).map(|c| c.key);
        assert_eq!(key("9783551518415"), Some("dnb"));
        assert_eq!(key("978-3-551-51841-5"), Some("dnb"));
        assert_eq!(key("9788420464534"), Some("bne"));
        assert_eq!(key("9789129721591"), Some("libris"));
    }

    #[test]
    fn an_isbn_10_is_read_under_its_isbn_13_form() {
        assert_eq!(catalog_for_isbn("3522105907").map(|c| c.key), Some("dnb"));
        assert_eq!(
            catalog_for_isbn("84-204-6453-8").map(|c| c.key),
            Some("bne")
        );
    }

    #[test]
    fn french_english_and_invalid_isbns_have_no_national_catalogue_here() {
        assert!(catalog_for_isbn("9782070361335").is_none());
        assert!(catalog_for_isbn("9791032305690").is_none());
        assert!(catalog_for_isbn("9780261103573").is_none());
        // Spanish-language, but registered in Mexico.
        assert!(catalog_for_isbn("9786073193009").is_none());
        assert!(catalog_for_isbn("").is_none());
        assert!(catalog_for_isbn("978355151841&x=1").is_none());
    }

    #[test]
    fn every_query_goes_over_https_and_ends_where_the_isbn_goes() {
        for c in &CATALOGS {
            assert!(c.query_url.starts_with("https://"), "{}", c.name);
            assert!(c.query_url.ends_with("%3D"), "{}", c.name);
        }
    }

    const RECORD: &str = r#"<searchRetrieveResponse><records><record><recordData><record>
<datafield tag="020" ind1=" " ind2=" "><subfield code="a">9783551518415</subfield></datafield>
<datafield tag="245" ind1="1" ind2="0"><subfield code="a">Das Neinhorn</subfield></datafield>
</record></recordData></record></records></searchRetrieveResponse>"#;

    fn gzip(text: &str) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn a_compressed_answer_is_read() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sru"))
            .and(header("accept-encoding", "gzip"))
            .and(header("user-agent", API_USER_AGENT))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_bytes(gzip(RECORD)),
            )
            .mount(&server)
            .await;

        let xml = fetch(&format!("{}/sru", server.uri()), "Test")
            .await
            .unwrap();

        assert_eq!(xml, RECORD);
    }

    #[tokio::test]
    async fn an_uncompressed_answer_is_read_too() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(RECORD))
            .mount(&server)
            .await;

        let xml = fetch(&server.uri(), "Test").await.unwrap();

        assert!(
            marc21::book_for_isbn(&xml, "9783551518415")
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_busy_server_is_asked_again() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(RECORD))
            .mount(&server)
            .await;

        let xml = fetch(&server.uri(), "Test").await.unwrap();

        assert_eq!(xml, RECORD);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_server_that_stays_busy_is_an_error_after_a_bounded_number_of_requests() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let error = fetch(&server.uri(), "Test").await.unwrap_err();

        assert!(error.contains("429"), "{error}");
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1 + BUSY_RETRIES
        );
    }

    #[tokio::test]
    async fn a_redirect_off_https_is_not_followed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sru"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/moved", server.uri())),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(ResponseTemplate::new(200).set_body_string(RECORD))
            .mount(&server)
            .await;

        let error = fetch(&format!("{}/sru", server.uri()), "Test")
            .await
            .unwrap_err();

        assert!(error.contains("request failed"), "{error}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_oversized_answer_is_refused() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'a'; MAX_WIRE_BYTES + 1]))
            .mount(&server)
            .await;

        let error = fetch(&server.uri(), "Test").await.unwrap_err();

        assert!(error.contains("too large"), "{error}");
    }

    #[tokio::test]
    async fn an_answer_that_inflates_past_the_bound_is_refused() {
        let server = MockServer::start().await;
        let bomb = gzip(&"a".repeat(MAX_XML_BYTES as usize + 1));
        assert!(bomb.len() < MAX_WIRE_BYTES);
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_bytes(bomb),
            )
            .mount(&server)
            .await;

        let error = fetch(&server.uri(), "Test").await.unwrap_err();

        assert!(error.contains("too large"), "{error}");
    }
}
