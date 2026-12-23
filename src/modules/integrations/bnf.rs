//! BNF (Bibliothèque nationale de France) integration via data.bnf.fr SPARQL endpoint
//!
//! This module provides search functionality for French books via the BNF's
//! Linked Open Data SPARQL endpoint.

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Simple in-memory cache with TTL for BNF queries
/// Avoids repeated slow SPARQL queries for the same search terms
struct CacheEntry {
    data: Vec<BnfBook>,
    created_at: Instant,
}

static BNF_CACHE: Lazy<Mutex<HashMap<String, CacheEntry>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Cache for BNF SRU queries (catalogue.bnf.fr)
static BNF_SRU_CACHE: Lazy<Mutex<HashMap<String, CacheEntry>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

const BNF_SRU_ENDPOINT: &str = "https://catalogue.bnf.fr/api/SRU";

const CACHE_TTL: Duration = Duration::from_secs(3600); // 1 hour
const MAX_CACHE_ENTRIES: usize = 100; // Limit memory usage

/// A book result from BNF search
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BnfBook {
    pub title: String,
    pub author: Option<String>,
    pub publisher: Option<String>,
    pub publication_year: Option<i32>,
    pub isbn: Option<String>,
    pub cover_url: Option<String>,
    pub bnf_uri: String,
    pub description: Option<String>,
    /// Page count read from the UNIMARC `215 $a` extent (SRU records only;
    /// the SPARQL endpoint does not expose it).
    #[serde(default)]
    pub page_count: Option<u32>,
}

/// SPARQL response structures
#[derive(Debug, Deserialize)]
struct SparqlResponse {
    results: SparqlResults,
}

#[derive(Debug, Deserialize)]
struct SparqlResults {
    bindings: Vec<SparqlBinding>,
}

#[derive(Debug, Deserialize)]
struct SparqlBinding {
    work: Option<SparqlValue>,
    title: Option<SparqlValue>,
    #[serde(rename = "author")]
    _author: Option<SparqlValue>,
    #[serde(rename = "authorName")]
    author_name: Option<SparqlValue>,
    publisher: Option<SparqlValue>,
    date: Option<SparqlValue>,
    isbn: Option<SparqlValue>,
    description: Option<SparqlValue>,
}

#[derive(Debug, Deserialize)]
struct SparqlValue {
    value: String,
}

/// Search for books on data.bnf.fr using SPARQL
///
/// # Arguments
/// * `query` - Search query (title, author, or general search)
///
/// # Returns
/// A vector of BnfBook results
pub async fn search_bnf(query: &str) -> Result<Vec<BnfBook>, String> {
    let cache_key = query.to_lowercase().trim().to_string();

    // Check cache first (use try_lock to avoid blocking/panics)
    if let Ok(cache) = BNF_CACHE.try_lock()
        && let Some(entry) = cache.get(&cache_key)
        && entry.created_at.elapsed() < CACHE_TTL
    {
        tracing::debug!("BNF cache hit for query: {}", query);
        return Ok(entry.data.clone());
    }

    tracing::debug!("BNF cache miss for query: {}", query);
    println!("DEBUG BNF: Starting search for '{}'", query);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30)) // Increased to 30s to avoid CI timeouts
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    // SPARQL query to search for books by title or author
    // Optimized with UNION to avoid slow full scans with OR filters
    let sparql_query = format!(
        r#"
PREFIX dcterms: <http://purl.org/dc/terms/>
PREFIX foaf: <http://xmlns.com/foaf/0.1/>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
PREFIX bnf-onto: <http://data.bnf.fr/ontology/bnf-onto/>
PREFIX rdarelationships: <http://rdvocab.info/RDARelationshipsWEMI/>

SELECT DISTINCT ?work ?title ?authorName ?publisher ?date ?isbn ?description
WHERE {{
    {{
        ?work dcterms:title ?title .
        FILTER(CONTAINS(LCASE(?title), LCASE("{search}")))
    }}
    UNION
    {{
        ?work dcterms:creator ?author .
        ?author foaf:name ?authorName .
        FILTER(CONTAINS(LCASE(?authorName), LCASE("{search}")))
        ?work dcterms:title ?title .
    }}
    
    OPTIONAL {{
        ?work dcterms:creator ?author .
        ?author foaf:name ?authorName .
    }}
    
    OPTIONAL {{
        ?work rdarelationships:expressionManifested ?manifestation .
        ?manifestation dcterms:publisher ?publisherEntity .
        ?publisherEntity foaf:name ?publisher .
    }}
    
    OPTIONAL {{
        ?work rdarelationships:expressionManifested ?manifestation .
        ?manifestation dcterms:date ?date .
    }}
    
    OPTIONAL {{
        ?work rdarelationships:expressionManifested ?manifestation .
        ?manifestation bnf-onto:isbn ?isbn .
    }}
    
    OPTIONAL {{
        ?work dcterms:description ?description .
    }}
}}
LIMIT 30
"#,
        search = query.replace('"', r#"\""#)
    );

    let response = client
        .get("https://data.bnf.fr/sparql")
        .query(&[
            ("query", sparql_query.as_str()),
            ("format", "application/sparql-results+json"),
        ])
        .send()
        .await
        .map_err(|e| format!("BNF API request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "BNF API returned error status: {}",
            response.status()
        ));
    }

    let sparql_result: SparqlResponse = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse BNF response: {}", e))?;

    let mut books: Vec<BnfBook> = Vec::new();
    let mut seen_uris: std::collections::HashSet<String> = std::collections::HashSet::new();

    for binding in sparql_result.results.bindings {
        let uri = binding
            .work
            .as_ref()
            .map(|w| w.value.clone())
            .unwrap_or_default();

        // Deduplicate by work URI
        if seen_uris.contains(&uri) {
            continue;
        }
        seen_uris.insert(uri.clone());

        let title = binding
            .title
            .as_ref()
            .map(|t| t.value.clone())
            .unwrap_or_default();

        if title.is_empty() {
            continue;
        }

        // Parse year from date string (could be "2020", "2020-01-01", etc.)
        let year = binding.date.as_ref().and_then(|d| {
            d.value
                .split('-')
                .next()
                .and_then(|y| y.parse::<i32>().ok())
        });

        // Generate cover URL from BNF if available
        // BNF provides covers via their Gallica service for some works
        let cover_url = generate_bnf_cover_url(&uri);

        let book = BnfBook {
            title,
            author: binding.author_name.map(|a| a.value),
            publisher: binding.publisher.map(|p| p.value),
            publication_year: year,
            isbn: binding.isbn.map(|i| i.value),
            cover_url,
            bnf_uri: uri,
            description: binding.description.map(|d| d.value),
            page_count: None,
        };

        books.push(book);
    }

    // Store in cache (with LRU-style eviction if full)
    // Use try_lock to avoid blocking - cache write is optional
    if let Ok(mut cache) = BNF_CACHE.try_lock() {
        // Evict oldest entries if cache is full
        if cache.len() >= MAX_CACHE_ENTRIES {
            // Remove expired entries first
            cache.retain(|_, entry| entry.created_at.elapsed() < CACHE_TTL);

            // If still full, remove oldest entry
            if cache.len() >= MAX_CACHE_ENTRIES
                && let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, e)| e.created_at)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest_key);
            }
        }

        cache.insert(
            cache_key,
            CacheEntry {
                data: books.clone(),
                created_at: Instant::now(),
            },
        );
    }

    println!("DEBUG BNF: Search completed with {} results", books.len());
    Ok(books)
}

/// Build a catalogue.bnf.fr cover URL from an ARK ID.
/// Returns the URL string without validating it (call `validate_bnf_cover_url` to check).
fn catalogue_cover_url_from_ark(ark: &str) -> String {
    format!(
        "https://catalogue.bnf.fr/couverture?&appName=NE&idArk={}&couession=1",
        ark.trim_start_matches("ark:/12148/")
    )
}

/// Validate a catalogue.bnf.fr cover URL with a HEAD request.
/// Returns `Some(url)` only if the server responds with a success status and an image content type.
async fn validate_bnf_cover_url(url: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .ok()?;

    match client.head(url).send().await {
        Ok(resp) if resp.status().is_success() => {
            // Ensure we got an actual image, not an error page
            let is_image = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("image/"));
            if is_image {
                Some(url.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Generate a potential cover URL from BNF
/// BNF doesn't always have covers, but we can try the Gallica thumbnail service
fn generate_bnf_cover_url(bnf_uri: &str) -> Option<String> {
    // Extract the ARK identifier from the URI
    // URI format: http://data.bnf.fr/ark:/12148/cb123456789
    if let Some(ark_start) = bnf_uri.find("ark:/") {
        let ark = &bnf_uri[ark_start..];
        // Only generate thumbnail URLs for digitized documents (bpt6k, btv1b)
        // Notice ARKs (cb...) don't have thumbnails on Gallica - they cause connection errors
        let ark_id = ark.trim_start_matches("ark:/12148/");
        if !ark_id.starts_with("bpt6k") && !ark_id.starts_with("btv1b") {
            return None;
        }
        // Try Gallica thumbnail service
        return Some(format!(
            "https://gallica.bnf.fr/{}/thumbnail",
            ark.replace("ark:/", "ark:")
        ));
    }
    None
}

/// Search for a book by ISBN on data.bnf.fr
pub async fn lookup_bnf_isbn(isbn: &str) -> Result<Option<BnfBook>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    // SPARQL query to search for exact ISBN
    let sparql_query = format!(
        r#"
PREFIX dcterms: <http://purl.org/dc/terms/>
PREFIX foaf: <http://xmlns.com/foaf/0.1/>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
PREFIX bnf-onto: <http://data.bnf.fr/ontology/bnf-onto/>
PREFIX rdarelationships: <http://rdvocab.info/RDARelationshipsWEMI/>

SELECT DISTINCT ?work ?title ?authorName ?publisher ?date ?isbn ?description
WHERE {{
    ?manifestation bnf-onto:isbn "{isbn}" .
    ?work rdarelationships:expressionManifested ?manifestation ;
          dcterms:title ?title .
    
    OPTIONAL {{
        ?work dcterms:creator ?author .
        ?author foaf:name ?authorName .
    }}
    
    OPTIONAL {{
        ?manifestation dcterms:publisher ?publisherEntity .
        ?publisherEntity foaf:name ?publisher .
    }}
    
    OPTIONAL {{
        ?manifestation dcterms:date ?date .
    }}
    
    OPTIONAL {{
        ?work dcterms:description ?description .
    }}
}}
LIMIT 1
"#,
        isbn = isbn.replace('-', "")
    );

    let response = client
        .get("https://data.bnf.fr/sparql")
        .query(&[
            ("query", sparql_query.as_str()),
            ("format", "application/sparql-results+json"),
        ])
        .send()
        .await
        .map_err(|e| format!("BNF API request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "BNF API returned error status: {}",
            response.status()
        ));
    }

    let sparql_result: SparqlResponse = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse BNF response: {}", e))?;

    if let Some(binding) = sparql_result.results.bindings.first() {
        let uri = binding
            .work
            .as_ref()
            .map(|w| w.value.clone())
            .unwrap_or_default();

        let title = binding
            .title
            .as_ref()
            .map(|t| t.value.clone())
            .unwrap_or_default();

        // Parse year from date string
        let year = binding.date.as_ref().and_then(|d| {
            d.value
                .split('-')
                .next()
                .and_then(|y| y.parse::<i32>().ok())
        });

        let cover_url = generate_bnf_cover_url(&uri);

        Ok(Some(BnfBook {
            title,
            author: binding.author_name.as_ref().map(|a| a.value.clone()),
            publisher: binding.publisher.as_ref().map(|p| p.value.clone()),
            publication_year: year,
            isbn: Some(isbn.to_string()),
            cover_url,
            bnf_uri: uri,
            description: binding.description.as_ref().map(|d| d.value.clone()),
            page_count: None,
        }))
    } else {
        Ok(None)
    }
}

/// HTTP client for the SRU API. It must name itself: catalogue.bnf.fr answers
/// 403 to a request without a User-Agent.
fn sru_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(super::API_USER_AGENT)
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))
}

/// Search for a book by ISBN on catalogue.bnf.fr (SRU API)
/// This has better coverage than the SPARQL endpoint for recent books
pub async fn lookup_bnf_sru(isbn: &str) -> Result<Option<BnfBook>, String> {
    let clean_isbn = isbn.replace('-', "");
    let cache_key = format!("isbn:{}", clean_isbn);

    // Check cache first
    if let Ok(cache) = BNF_SRU_CACHE.try_lock()
        && let Some(entry) = cache.get(&cache_key)
        && entry.created_at.elapsed() < CACHE_TTL
    {
        return Ok(entry.data.first().cloned());
    }

    let client = sru_client()?;
    let url = format!(
        "https://catalogue.bnf.fr/api/SRU?version=1.2&operation=searchRetrieve&query=bib.isbn%20adj%20%22{}%22&recordSchema=unimarcxchange",
        clean_isbn
    );

    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("BNF SRU request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("BNF SRU returned error: {}", response.status()));
    }

    let xml = response
        .text()
        .await
        .map_err(|e| format!("Failed to read BNF SRU response: {}", e))?;

    // Check if any records found
    if xml.contains("<srw:numberOfRecords>0</srw:numberOfRecords>") {
        return Ok(None);
    }

    let parsed = match parse_bnf_sru_record(&xml, &clean_isbn)? {
        Some(p) => p,
        None => return Ok(None),
    };
    let (mut book, pending_cover_url) = parsed;

    // Validate cover URL asynchronously (catalogue.bnf.fr often returns 500)
    if let Some(url) = pending_cover_url {
        book.cover_url = validate_bnf_cover_url(&url).await;
    }

    // Store in cache
    if let Ok(mut cache) = BNF_SRU_CACHE.try_lock() {
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.retain(|_, entry| entry.created_at.elapsed() < CACHE_TTL);
        }
        cache.insert(
            cache_key,
            CacheEntry {
                data: vec![book.clone()],
                created_at: Instant::now(),
            },
        );
    }

    Ok(Some(book))
}

/// Parse a single BNF SRU record (one-result XML response) into a `BnfBook`,
/// alongside an unvalidated cover URL the caller may want to HEAD-check.
///
/// Sync, no I/O — extracted for testability with fixture XML.
fn parse_bnf_sru_record(
    xml: &str,
    clean_isbn: &str,
) -> Result<Option<(BnfBook, Option<String>)>, String> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(xml);
    // NOT trim_text(true): a subfield's text arrives in fragments whenever it
    // contains an entity, and trimming each fragment eats the spaces on either
    // side of it. The accumulated value is trimmed once, at its closing tag.
    reader.config_mut().trim_text(false);

    let mut builder = BnfBookBuilder::default();
    let mut buf = Vec::new();
    let mut current_tag = String::new();
    let mut current_code = String::new();
    let mut in_datafield = false;
    let mut in_subfield = false;
    // Accumulated and dispatched once, at the subfield's closing tag: quick-xml
    // reports `&amp;` and `&apos;` as their own events, so a dispatch on every
    // text event kept only the fragment after the last entity.
    let mut current_text = String::new();
    let mut in_controlfield = false;
    let mut controlfield_tag = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();

                if name.ends_with("datafield") {
                    in_datafield = true;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"tag" {
                            current_tag = String::from_utf8_lossy(&attr.value).to_string();
                        }
                    }
                } else if name.ends_with("subfield") && in_datafield {
                    in_subfield = true;
                    current_text.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"code" {
                            current_code = String::from_utf8_lossy(&attr.value).to_string();
                        }
                    }
                } else if name.ends_with("controlfield") {
                    in_controlfield = true;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"tag" {
                            controlfield_tag = String::from_utf8_lossy(&attr.value).to_string();
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                let text = super::xml_text_content(&e);

                if in_controlfield
                    && controlfield_tag == "003"
                    && let Some(ark_start) = text.find("ark:/12148/")
                {
                    builder.ark_id = Some(text[ark_start..].trim().to_string());
                }

                if in_subfield {
                    current_text.push_str(&text);
                }
            }
            // The other half of a fragmented value: `&amp;`, `&apos;` and
            // `&#233;` are all reported here rather than inside the text.
            Ok(Event::GeneralRef(e)) => {
                if in_subfield && let Some(resolved) = super::xml_entity_text(&e) {
                    current_text.push_str(&resolved);
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name.ends_with("datafield") {
                    in_datafield = false;
                    current_tag.clear();
                } else if name.ends_with("subfield") {
                    in_subfield = false;
                    let text = current_text.trim().to_string();
                    match (current_tag.as_str(), current_code.as_str()) {
                        // Only the first $a: an edition that bundles several works
                        // repeats $a for each of them ("X, suivi de Y").
                        ("200", "a") if builder.title.is_empty() => builder.title = text,
                        ("200", "f") if builder.responsibility_200f.is_none() => {
                            builder.responsibility_200f = Some(text)
                        }
                        ("700", "a") if builder.author_700.1.is_none() => {
                            builder.author_700.1 = Some(text)
                        }
                        ("700", "b") if builder.author_700.0.is_none() => {
                            builder.author_700.0 = Some(text)
                        }
                        ("701", "a") if builder.author_701.1.is_none() => {
                            builder.author_701.1 = Some(text)
                        }
                        ("701", "b") if builder.author_701.0.is_none() => {
                            builder.author_701.0 = Some(text)
                        }
                        ("702", "a") if builder.author_702.1.is_none() => {
                            builder.author_702.1 = Some(text)
                        }
                        ("702", "b") if builder.author_702.0.is_none() => {
                            builder.author_702.0 = Some(text)
                        }
                        ("214", "c") | ("210", "c") => builder.publisher = Some(text),
                        ("214", "d") | ("210", "d") => {
                            builder.year = text
                                .chars()
                                .filter(|c| c.is_ascii_digit())
                                .collect::<String>()
                                .get(0..4)
                                .and_then(|y| y.parse::<i32>().ok());
                        }
                        ("330", "a") => builder.description = Some(text),
                        ("215", "a") if builder.page_count.is_none() => {
                            builder.page_count = super::unimarc::page_count_from_extent(&text)
                        }
                        _ => {}
                    }
                    current_code.clear();
                } else if name.ends_with("controlfield") {
                    in_controlfield = false;
                    controlfield_tag.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("XML parse error: {}", e)),
            _ => {}
        }
        buf.clear();
    }

    // Default the ISBN to the lookup key when the record didn't carry it.
    if builder.isbn.is_none() {
        builder.isbn = Some(clean_isbn.to_string());
    }

    Ok(builder.build())
}

/// Search books by title/author on catalogue.bnf.fr (SRU API)
/// Returns up to 20 results for French books
///
/// The text is first searched as an exact phrase. When the catalogue answers
/// that it holds no such phrase, the same words are searched once more in any
/// order and any field (see [`sru_all_words_query`]).
pub async fn search_bnf_sru(
    query: &str,
    title: Option<&str>,
    author: Option<&str>,
) -> Result<Vec<BnfBook>, String> {
    search_bnf_sru_at(BNF_SRU_ENDPOINT, query, title, author).await
}

/// Query for text that is not a phrase of the catalogue: a title typed or
/// pasted together with its author or publisher. The words may sit in different
/// fields of the record, hence `bib.anywhere` even when the text came in as a
/// title. `None` when there are fewer than two words: the phrase search already
/// said all there is to say about a single one.
fn sru_all_words_query(query: &str, title: Option<&str>, author: Option<&str>) -> Option<String> {
    let fields = [title.unwrap_or(""), author.unwrap_or("")].join(" ");
    let text = if fields.trim().is_empty() {
        query
    } else {
        &fields
    };
    let text = text.replace('"', " ");
    let words: Vec<&str> = text.split_whitespace().collect();
    (words.len() >= 2).then(|| format!("bib.anywhere all \"{}\"", words.join(" ")))
}

/// Run one SRU search and return the raw XML, or `None` when the catalogue
/// answered that it has no matching record.
async fn fetch_sru_search(
    client: &reqwest::Client,
    endpoint: &str,
    sru_query: &str,
) -> Result<Option<String>, String> {
    let url = format!(
        "{}?version=1.2&operation=searchRetrieve&query={}&maximumRecords=20&recordSchema=unimarcxchange",
        endpoint,
        urlencoding::encode(sru_query)
    );

    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("BNF SRU search failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("BNF SRU returned error: {}", response.status()));
    }

    let xml = response
        .text()
        .await
        .map_err(|e| format!("Failed to read BNF SRU response: {}", e))?;

    let no_record = xml.contains("<srw:numberOfRecords>0</srw:numberOfRecords>");
    Ok((!no_record).then_some(xml))
}

async fn search_bnf_sru_at(
    endpoint: &str,
    query: &str,
    title: Option<&str>,
    author: Option<&str>,
) -> Result<Vec<BnfBook>, String> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    // Build SRU query for cache key
    let mut query_parts = Vec::new();

    if let Some(t) = title
        && !t.trim().is_empty()
    {
        query_parts.push(format!("bib.title adj \"{}\"", t.replace('"', " ")));
    }

    if let Some(a) = author
        && !a.trim().is_empty()
    {
        query_parts.push(format!("bib.author adj \"{}\"", a.replace('"', " ")));
    }

    // If no specific fields, use general query
    if query_parts.is_empty() && !query.trim().is_empty() {
        query_parts.push(format!("bib.anywhere adj \"{}\"", query.replace('"', " ")));
    }

    if query_parts.is_empty() {
        return Ok(Vec::new());
    }

    let sru_query = query_parts.join(" and ");
    let cache_key = format!("search:{}", sru_query.to_lowercase());

    // Check cache first
    if let Ok(cache) = BNF_SRU_CACHE.try_lock()
        && let Some(entry) = cache.get(&cache_key)
        && entry.created_at.elapsed() < CACHE_TTL
    {
        return Ok(entry.data.clone());
    }

    let client = sru_client()?;

    let mut xml = fetch_sru_search(&client, endpoint, &sru_query).await?;
    if xml.is_none()
        && let Some(all_words) = sru_all_words_query(query, title, author)
    {
        xml = fetch_sru_search(&client, endpoint, &all_words).await?;
    }
    let Some(xml) = xml else {
        return Ok(Vec::new());
    };

    // Parse multiple MARC records
    let mut books = Vec::new();
    let mut reader = Reader::from_str(&xml);
    // NOT trim_text(true): a subfield's text arrives in fragments whenever it
    // contains an entity, and trimming each fragment eats the spaces on either
    // side of it. The accumulated value is trimmed once, at its closing tag.
    reader.config_mut().trim_text(false);

    let mut current_book = BnfBookBuilder::default();
    let mut buf = Vec::new();
    let mut current_tag = String::new();
    let mut current_code = String::new();
    let mut in_datafield = false;
    let mut in_subfield = false;
    // Accumulated and dispatched once, at the subfield's closing tag: quick-xml
    // reports `&amp;` and `&apos;` as their own events, so a dispatch on every
    // text event kept only the fragment after the last entity.
    let mut current_text = String::new();
    let mut in_controlfield = false;
    let mut in_record = false;
    let mut controlfield_tag = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();

                if name.ends_with("record") {
                    in_record = true;
                } else if name.ends_with("datafield") && in_record {
                    in_datafield = true;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"tag" {
                            current_tag = String::from_utf8_lossy(&attr.value).to_string();
                        }
                    }
                } else if name.ends_with("subfield") && in_datafield {
                    in_subfield = true;
                    current_text.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"code" {
                            current_code = String::from_utf8_lossy(&attr.value).to_string();
                        }
                    }
                } else if name.ends_with("controlfield") && in_record {
                    in_controlfield = true;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"tag" {
                            controlfield_tag = String::from_utf8_lossy(&attr.value).to_string();
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                let text = super::xml_text_content(&e);

                if in_controlfield
                    && controlfield_tag == "003"
                    && let Some(ark_start) = text.find("ark:/12148/")
                {
                    current_book.ark_id = Some(text[ark_start..].trim().to_string());
                }

                if in_subfield {
                    current_text.push_str(&text);
                }
            }
            // The other half of a fragmented value: `&amp;`, `&apos;` and
            // `&#233;` are all reported here rather than inside the text.
            Ok(Event::GeneralRef(e)) => {
                if in_subfield && let Some(resolved) = super::xml_entity_text(&e) {
                    current_text.push_str(&resolved);
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name.ends_with("record") {
                    in_record = false;
                    // Build and save book if it has a title
                    let book = std::mem::take(&mut current_book);
                    if !book.title.is_empty()
                        && let Some((b, pending_cover)) = book.build()
                    {
                        books.push((b, pending_cover));
                    }
                } else if name.ends_with("datafield") {
                    in_datafield = false;
                    current_tag.clear();
                } else if name.ends_with("subfield") {
                    in_subfield = false;
                    let text = current_text.trim().to_string();
                    match (current_tag.as_str(), current_code.as_str()) {
                        ("200", "a") if current_book.title.is_empty() => current_book.title = text,
                        ("200", "f") if current_book.responsibility_200f.is_none() => {
                            current_book.responsibility_200f = Some(text)
                        }
                        ("700", "a") if current_book.author_700.1.is_none() => {
                            current_book.author_700.1 = Some(text)
                        }
                        ("700", "b") if current_book.author_700.0.is_none() => {
                            current_book.author_700.0 = Some(text)
                        }
                        ("701", "a") if current_book.author_701.1.is_none() => {
                            current_book.author_701.1 = Some(text)
                        }
                        ("701", "b") if current_book.author_701.0.is_none() => {
                            current_book.author_701.0 = Some(text)
                        }
                        ("702", "a") if current_book.author_702.1.is_none() => {
                            current_book.author_702.1 = Some(text)
                        }
                        ("702", "b") if current_book.author_702.0.is_none() => {
                            current_book.author_702.0 = Some(text)
                        }
                        ("214", "c") | ("210", "c") => current_book.publisher = Some(text),
                        ("214", "d") | ("210", "d") => {
                            current_book.year = text
                                .chars()
                                .filter(|c| c.is_ascii_digit())
                                .collect::<String>()
                                .get(0..4)
                                .and_then(|y| y.parse::<i32>().ok());
                        }
                        ("010", "a") | ("073", "a") => {
                            // ISBN
                            let isbn = text.replace('-', "");
                            if isbn.len() == 13 || isbn.len() == 10 {
                                current_book.isbn = Some(isbn);
                            }
                        }
                        ("330", "a") => current_book.description = Some(text),
                        ("215", "a") if current_book.page_count.is_none() => {
                            current_book.page_count = super::unimarc::page_count_from_extent(&text)
                        }
                        _ => {}
                    }
                    current_code.clear();
                } else if name.ends_with("controlfield") {
                    in_controlfield = false;
                    controlfield_tag.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("XML parse error: {}", e)),
            _ => {}
        }
        buf.clear();
    }

    // Set pending cover URLs directly without validation to avoid burning
    // the search time budget on HEAD requests to catalogue.bnf.fr (which often
    // returns 500). Cover validation is deferred to book creation/display.
    let validated_books: Vec<BnfBook> = books
        .into_iter()
        .map(|(mut b, pending_cover)| {
            b.cover_url = pending_cover;
            b
        })
        .collect();

    // Store in cache
    if let Ok(mut cache) = BNF_SRU_CACHE.try_lock() {
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.retain(|_, entry| entry.created_at.elapsed() < CACHE_TTL);
        }
        cache.insert(
            cache_key,
            CacheEntry {
                data: validated_books.clone(),
                created_at: Instant::now(),
            },
        );
    }

    Ok(validated_books)
}

/// Helper struct for building BnfBook from MARC fields
#[derive(Default)]
struct BnfBookBuilder {
    title: String,
    /// UNIMARC `200 $f` — statement of responsibility (free text). Used as a
    /// last-resort fallback only; structured `7XX` fields take precedence.
    responsibility_200f: Option<String>,
    /// (firstname, surname) from UNIMARC `700` (main author).
    author_700: (Option<String>, Option<String>),
    /// `701` (alternative author).
    author_701: (Option<String>, Option<String>),
    /// `702` (secondary contributor — translator/editor/annotator).
    author_702: (Option<String>, Option<String>),
    publisher: Option<String>,
    year: Option<i32>,
    isbn: Option<String>,
    description: Option<String>,
    /// From the `215 $a` extent, first occurrence that carries a page number.
    page_count: Option<u32>,
    ark_id: Option<String>,
}

impl BnfBookBuilder {
    /// Returns the book and an optional pending cover URL to validate asynchronously.
    fn build(self) -> Option<(BnfBook, Option<String>)> {
        if self.title.is_empty() {
            return None;
        }

        let author = super::unimarc::compose_author(
            self.author_700,
            self.author_701,
            self.author_702,
            self.responsibility_200f,
        );

        // Cover URL is NOT set here (sync context). The caller must validate
        // asynchronously via `validate_bnf_cover_url` after build.
        let pending_cover_url = self
            .ark_id
            .as_ref()
            .map(|ark| catalogue_cover_url_from_ark(ark));

        Some((
            BnfBook {
                title: self.title,
                author,
                publisher: self.publisher,
                publication_year: self.year,
                isbn: self.isbn,
                cover_url: None, // validated later
                bnf_uri: self
                    .ark_id
                    .map(|a| format!("https://catalogue.bnf.fr/{}", a))
                    .unwrap_or_default(),
                description: self.description,
                page_count: self.page_count,
            },
            pending_cover_url,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real BNF SRU record for ISBN 9782752905536 (Martin Eden, Phébus): the
    /// `215 $a` extent reads "1 volume 438 p" and there is no `330` abstract.
    const BNF_SRU_MARTIN_EDEN_FIXTURE: &str =
        include_str!("../../../tests/fixtures/bnf_sru_9782752905536.xml");

    #[test]
    fn sru_reads_the_page_count_from_215() {
        let (book, _) = parse_bnf_sru_record(BNF_SRU_MARTIN_EDEN_FIXTURE, "9782752905536")
            .expect("record parses")
            .expect("record found");

        assert_eq!(book.title, "Martin Eden");
        assert_eq!(book.page_count, Some(438));
        assert_eq!(book.description, None);
    }

    /// Real BNF SRU UNIMARC record for ISBN 9782367321257
    /// (Le voyage de Magellan, Pigafetta / Castro).
    /// This record has no `700` (main author) and only a `702` for Castro,
    /// plus a `200 $f` free-text statement of responsibility. The parser must
    /// fall back to `702`, never to the `200 $f` sentence.
    const BNF_SRU_PIGAFETTA_FIXTURE: &str =
        include_str!("../../../tests/fixtures/bnf_sru_9782367321257.xml");

    /// The same fragmentation trap as the SUDOC's, on the source that
    /// actually serves it: the BnF returns "Orgueil &amp; prejuges", and
    /// quick-xml reports the `&amp;` as its own event. A dispatch on every
    /// text event kept only what followed it.
    #[test]
    fn sru_keeps_a_title_broken_by_an_entity() {
        let xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<srw:searchRetrieveResponse xmlns:srw="http://www.loc.gov/zing/srw/">
<srw:records><srw:record><srw:recordData>
<mxc:record xmlns:mxc="info:lc/xmlns/marcxchange-v2">
  <mxc:datafield tag="200" ind1="1" ind2=" ">
    <mxc:subfield code="a">Orgueil &amp; pr&#233;jug&#233;s</mxc:subfield>
  </mxc:datafield>
  <mxc:datafield tag="700" ind1="#" ind2="1">
    <mxc:subfield code="a">Austen</mxc:subfield>
    <mxc:subfield code="b">Jane</mxc:subfield>
  </mxc:datafield>
</mxc:record>
</srw:recordData></srw:record></srw:records>
</srw:searchRetrieveResponse>"##;

        let parsed = parse_bnf_sru_record(xml, "9782322182510")
            .expect("record parses")
            .expect("record found");

        assert_eq!(parsed.0.title, "Orgueil & préjugés");
    }

    /// An edition that bundles two works carries two `200 $a` (UNIMARC
    /// convention, e.g. SUDOC PPN 067830994 for ISBN 9782246639718). The title
    /// is the first one; the parser used to let the second overwrite it.
    #[test]
    fn sru_keeps_the_first_200a_when_the_edition_bundles_two_works() {
        let xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<srw:searchRetrieveResponse xmlns:srw="http://www.loc.gov/zing/srw/">
<srw:records><srw:record><srw:recordData>
<mxc:record xmlns:mxc="info:lc/xmlns/marcxchange-v2">
  <mxc:datafield tag="200" ind1="1" ind2=" ">
    <mxc:subfield code="a">Lettres à un jeune poète</mxc:subfield>
    <mxc:subfield code="f">Rainer Maria Rilke</mxc:subfield>
    <mxc:subfield code="g">traduit de l'allemand par Bernard Grasset et Rainer Biemel</mxc:subfield>
    <mxc:subfield code="a">suivies de Réflexions sur la vie créatrice</mxc:subfield>
    <mxc:subfield code="f">par Bernard Grasset</mxc:subfield>
  </mxc:datafield>
  <mxc:datafield tag="700" ind1="#" ind2="1">
    <mxc:subfield code="a">Rilke</mxc:subfield>
    <mxc:subfield code="b">Rainer Maria</mxc:subfield>
  </mxc:datafield>
</mxc:record>
</srw:recordData></srw:record></srw:records>
</srw:searchRetrieveResponse>"##;

        let (book, _) = parse_bnf_sru_record(xml, "9782246639718")
            .expect("record parses")
            .expect("record found");
        assert_eq!(book.title, "Lettres à un jeune poète");
        assert_eq!(book.author.as_deref(), Some("Rainer Maria Rilke"));
    }

    #[test]
    fn parse_bnf_sru_record_falls_back_to_702_over_200f() {
        let parsed = parse_bnf_sru_record(BNF_SRU_PIGAFETTA_FIXTURE, "9782367321257")
            .expect("parser must not error on real BNF response")
            .expect("record must be parsed into a book");
        let (book, _pending_cover) = parsed;
        assert_eq!(book.title, "Le voyage de Magellan, 1519-1522");
        assert_eq!(
            book.author.as_deref(),
            Some("Xavier de Castro"),
            "Author must come from UNIMARC 702 (no 700/701 in this record), \
             not the 200$f responsibility statement",
        );
        assert_eq!(book.isbn.as_deref(), Some("9782367321257"));
    }

    #[test]
    fn bnf_book_builder_prefers_700_over_responsibility() {
        let builder = BnfBookBuilder {
            title: "T".into(),
            author_700: (Some("Antonio".into()), Some("Pigafetta".into())),
            responsibility_200f: Some("présenté par Xavier de Castro".into()),
            ..Default::default()
        };
        let (book, _) = builder.build().expect("build should succeed");
        assert_eq!(book.author.as_deref(), Some("Antonio Pigafetta"));
    }

    #[test]
    fn bnf_book_builder_uses_responsibility_when_no_7xx() {
        let builder = BnfBookBuilder {
            title: "T".into(),
            responsibility_200f: Some("anonymous".into()),
            ..Default::default()
        };
        let (book, _) = builder.build().expect("build should succeed");
        assert_eq!(book.author.as_deref(), Some("anonymous"));
    }

    const SRU_NO_RECORD: &str = "<srw:searchRetrieveResponse>\
        <srw:numberOfRecords>0</srw:numberOfRecords></srw:searchRetrieveResponse>";

    /// Mount an answer for one exact SRU query, expected `times` times.
    async fn mount_sru(
        server: &wiremock::MockServer,
        sru_query: &str,
        response: wiremock::ResponseTemplate,
        times: u64,
    ) {
        wiremock::Mock::given(wiremock::matchers::query_param("query", sru_query))
            .respond_with(response)
            .expect(times)
            .mount(server)
            .await;
    }

    fn sru_body(xml: &str) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_string(xml)
    }

    // The SRU cache is shared by the whole process: each test below searches
    // its own text, and they run one at a time because the cache is skipped
    // while another search holds its lock.
    static SRU_CACHE_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn sru_search_that_finds_the_phrase_sends_a_single_request() {
        let _turn = SRU_CACHE_TURN.lock().await;
        let server = wiremock::MockServer::start().await;
        mount_sru(
            &server,
            "bib.title adj \"phrase connue\" and bib.author adj \"castro\"",
            sru_body(BNF_SRU_PIGAFETTA_FIXTURE),
            1,
        )
        .await;

        let books = search_bnf_sru_at(&server.uri(), "", Some("phrase connue"), Some("castro"))
            .await
            .expect("search succeeds");

        assert_eq!(books.len(), 1);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        // The real catalogue refuses anonymous clients with a 403.
        assert_eq!(
            requests[0].headers.get("user-agent").unwrap(),
            crate::modules::integrations::API_USER_AGENT
        );
    }

    #[tokio::test]
    async fn sru_search_without_phrase_match_retries_on_all_words_and_caches() {
        let _turn = SRU_CACHE_TURN.lock().await;
        let server = wiremock::MockServer::start().await;
        mount_sru(
            &server,
            "bib.title adj \"Castro voyage de Magellan Chandeigne\"",
            sru_body(SRU_NO_RECORD),
            1,
        )
        .await;
        mount_sru(
            &server,
            "bib.anywhere all \"Castro voyage de Magellan Chandeigne\"",
            sru_body(BNF_SRU_PIGAFETTA_FIXTURE),
            1,
        )
        .await;

        // The second call must be served by the cache (each mock expects 1).
        for _ in 0..2 {
            let books = search_bnf_sru_at(
                &server.uri(),
                "",
                Some("Castro voyage de Magellan Chandeigne"),
                None,
            )
            .await
            .expect("search succeeds");
            assert_eq!(books.len(), 1);
            assert_eq!(books[0].title, "Le voyage de Magellan, 1519-1522");
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn sru_search_does_not_retry_after_a_server_error() {
        let _turn = SRU_CACHE_TURN.lock().await;
        let server = wiremock::MockServer::start().await;
        mount_sru(
            &server,
            "bib.anywhere adj \"serveur en panne\"",
            wiremock::ResponseTemplate::new(500),
            1,
        )
        .await;

        let result = search_bnf_sru_at(&server.uri(), "serveur en panne", None, None).await;

        assert!(result.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn sru_all_words_query_merges_fields_and_skips_single_words() {
        assert_eq!(
            sru_all_words_query("ignored", Some(" L'été \"grec\" "), Some("Lacarrière")).as_deref(),
            Some("bib.anywhere all \"L'été grec Lacarrière\"")
        );
        assert_eq!(
            sru_all_words_query("Lacarrière été", None, None).as_deref(),
            Some("bib.anywhere all \"Lacarrière été\"")
        );
        assert_eq!(sru_all_words_query("Germinal", None, None), None);
        assert_eq!(sru_all_words_query("", Some("Germinal"), None), None);
    }

    #[tokio::test]
    #[ignore] // Flaky in CI due to external network request
    async fn test_search_bnf_sru_title_mixed_with_author_and_publisher() {
        let books = search_bnf_sru(
            "",
            Some("Jules Verne voyage au centre de la terre Hetzel"),
            None,
        )
        .await
        .expect("BNF SRU search failed");
        assert!(
            books
                .iter()
                .any(|b| b.title.to_lowercase().contains("centre de la terre")),
            "got: {:?}",
            books.iter().map(|b| &b.title).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    #[ignore] // Flaky in CI due to external network request
    async fn test_search_bnf() {
        let results = search_bnf("Victor Hugo").await;
        if let Err(e) = &results {
            println!("BNF Search failed: {}", e);
        }
        assert!(results.is_ok(), "BNF search failed: {:?}", results.err());
    }

    #[tokio::test]
    #[ignore] // Flaky in CI due to external network request
    async fn test_lookup_bnf_sru() {
        // ISBN not found in SPARQL but available in SRU
        let result = lookup_bnf_sru("9782226468345").await;
        assert!(result.is_ok(), "BNF SRU lookup failed: {:?}", result.err());
        let book = result.unwrap();
        assert!(book.is_some(), "Book should be found via BNF SRU");
        let book = book.unwrap();
        println!("Found: {} by {:?}", book.title, book.author);
        assert!(!book.title.is_empty(), "Title should not be empty");
    }

    #[tokio::test]
    #[ignore] // Flaky in CI due to external network request
    async fn test_search_bnf_sru() {
        // Search by title
        let result = search_bnf_sru("", Some("Geronimo Stilton"), None).await;
        assert!(result.is_ok(), "BNF SRU search failed: {:?}", result.err());
        let books = result.unwrap();
        println!("Found {} books for 'Geronimo Stilton'", books.len());
        assert!(!books.is_empty(), "Should find books");
        // Check first result
        let first = &books[0];
        println!("First result: {} by {:?}", first.title, first.author);
    }
}
