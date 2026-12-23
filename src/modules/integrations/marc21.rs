//! Reader for MARC21 records in MARCXML ("MARC21 slim"), the format the
//! national catalogues outside France answer in (see `national_catalogs.rs`).
//!
//! The French catalogues answer in UNIMARC, whose field numbers differ: see
//! `unimarc.rs`, `sudoc.rs` and `bnf.rs`.

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use unicode_normalization::UnicodeNormalization;

/// What a lookup keeps from one bibliographic record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogBook {
    pub title: String,
    /// "Firstname Surname", without life dates.
    pub author: Option<String>,
    pub publisher: Option<String>,
    pub publication_year: Option<i32>,
    pub page_count: Option<u32>,
    pub summary: Option<String>,
}

/// One data field: its tag, its second indicator and its subfields in order.
struct Field {
    tag: String,
    ind2: char,
    subfields: Vec<(char, String)>,
}

impl Field {
    fn first(&self, code: char) -> Option<&str> {
        self.subfields
            .iter()
            .find(|(c, v)| *c == code && !v.is_empty())
            .map(|(_, v)| v.as_str())
    }

    fn all(&self, code: char) -> impl Iterator<Item = &str> {
        self.subfields
            .iter()
            .filter(move |(c, _)| *c == code)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct Record {
    /// Control field 008, whose positions 7 to 10 hold the publication year.
    fixed_008: Option<String>,
    fields: Vec<Field>,
}

impl Record {
    fn fields<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a Field> {
        self.fields.iter().filter(move |f| f.tag == tag)
    }
}

/// Read the book carrying `isbn` out of a MARCXML answer, whether the records
/// come bare, in a collection or wrapped in an SRU response.
///
/// A catalogue asked for an ISBN may answer with several records (reprints
/// share an ISBN) or with a record that only mentions the number (another
/// format of the same work, a cancelled ISBN). Only a record whose own `020 $a`
/// is this ISBN, under either of its 10 and 13 digit forms, is kept: a wrong
/// book is worse than no book. Among those, the first that names an author
/// wins (the volumes of a set share its ISBN and may name nobody), else the
/// first.
///
/// `Ok(None)` when no record carries the ISBN or the one that does has no
/// title.
pub fn book_for_isbn(xml: &str, isbn: &str) -> Result<Option<CatalogBook>, String> {
    let wanted = crate::utils::isbn::canonical(isbn);
    let mut books = parse_records(xml)?
        .iter()
        .filter(|record| carries_isbn(record, &wanted))
        .filter_map(book_from_record)
        .collect::<Vec<_>>()
        .into_iter();
    let first = books.next();
    if first.as_ref().is_some_and(|b| b.author.is_none())
        && let Some(with_author) = books.find(|b| b.author.is_some())
    {
        return Ok(Some(with_author));
    }
    Ok(first)
}

fn carries_isbn(record: &Record, wanted_canonical: &str) -> bool {
    record
        .fields("020")
        .flat_map(|f| f.all('a'))
        .any(|value| crate::utils::isbn::canonical(&leading_isbn(value)) == wanted_canonical)
}

/// The ISBN at the start of a `020 $a`, which older records follow with a
/// qualifier ("8420464538 (rust.)") and may write with hyphens.
fn leading_isbn(value: &str) -> String {
    value
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, 'X' | 'x' | '-'))
        .collect()
}

fn parse_records(xml: &str) -> Result<Vec<Record>, String> {
    let mut reader = Reader::from_str(xml);
    // Not trimmed per text event: a value containing an entity arrives in
    // fragments, and trimming each one eats the spaces around the entity (see
    // `sudoc.rs`). The finished value is trimmed once instead.
    reader.config_mut().trim_text(false);

    let mut records = Vec::new();
    let mut record = Record::default();
    let mut field: Option<Field> = None;
    let mut subfield_code: Option<char> = None;
    let mut in_008 = false;
    let mut text = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"controlfield" => {
                    in_008 = attribute(&e, b"tag").as_deref() == Some("008");
                    text.clear();
                }
                b"datafield" => {
                    field = Some(Field {
                        tag: attribute(&e, b"tag").unwrap_or_default(),
                        ind2: attribute(&e, b"ind2")
                            .and_then(|v| v.chars().next())
                            .unwrap_or(' '),
                        subfields: Vec::new(),
                    });
                }
                b"subfield" => {
                    subfield_code = attribute(&e, b"code").and_then(|v| v.chars().next());
                    text.clear();
                }
                _ => {}
            },
            Ok(Event::Text(e)) if subfield_code.is_some() || in_008 => {
                text.push_str(&super::xml_text_content(&e));
            }
            Ok(Event::GeneralRef(e)) if subfield_code.is_some() => {
                if let Some(resolved) = super::xml_entity_text(&e) {
                    text.push_str(&resolved);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"controlfield" => {
                    if in_008 {
                        record.fixed_008 = Some(text.clone());
                    }
                    in_008 = false;
                }
                b"subfield" => {
                    if let (Some(code), Some(f)) = (subfield_code.take(), field.as_mut()) {
                        // Composed form: the DNB writes "ü" as "u" followed by
                        // a combining diaeresis, which looks the same and
                        // matches nothing typed on a keyboard.
                        f.subfields.push((code, text.trim().nfc().collect()));
                    }
                }
                b"datafield" => {
                    if let Some(f) = field.take() {
                        record.fields.push(f);
                    }
                }
                // An SRU response wraps each MARC record in a `record` element
                // of its own: that outer one closes with nothing collected.
                b"record" => {
                    let finished = std::mem::take(&mut record);
                    if !finished.fields.is_empty() {
                        records.push(finished);
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("MARCXML parse error: {}", e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(records)
}

fn attribute(e: &quick_xml::events::BytesStart, name: &[u8]) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == name)
        .map(|a| String::from_utf8_lossy(&a.value).to_string())
}

fn book_from_record(record: &Record) -> Option<CatalogBook> {
    let title = record
        .fields("245")
        .find(|f| f.first('a').is_some())
        .map(title_with_volume)
        .filter(|t| !t.is_empty())?;

    // 264 with second indicator 1 is the publication statement (the others
    // are the printer or the copyright date); 260 is its older form.
    let imprints: Vec<&Field> = record
        .fields("264")
        .filter(|f| f.ind2 == '1')
        .chain(record.fields("260"))
        .chain(record.fields("264").filter(|f| f.ind2 != '1'))
        .collect();
    let publisher = imprints
        .iter()
        .find_map(|f| f.first('b'))
        .map(strip_isbd_punctuation)
        .filter(|p| !p.is_empty());
    let publication_year = imprints
        .iter()
        .filter_map(|f| f.first('c'))
        .find_map(first_year)
        .or_else(|| {
            record
                .fixed_008
                .as_deref()
                .and_then(|f| f.get(7..11))
                .and_then(first_year)
        });

    Some(CatalogBook {
        title,
        author: author(record),
        publisher,
        publication_year,
        page_count: record
            .fields("300")
            .filter_map(|f| f.first('a'))
            .find_map(page_count_from_extent),
        summary: record
            .fields("520")
            .find_map(|f| f.first('a'))
            .map(str::to_string),
    })
}

/// Relator codes (`$4`) of people who are not the author of the text.
const NOT_AUTHOR_CODES: [&str; 12] = [
    "ill", "art", "trl", "pht", "nrt", "aui", "aft", "win", "wpr", "cov", "bkd", "oth",
];

/// Starts of the relator terms (`$e`, free text in the cataloguing language)
/// that older records carry instead of a code: illustrator and translator in
/// German, Spanish, Swedish and English.
const NOT_AUTHOR_TERMS: [&str; 8] = [
    "ill",
    "il.",
    "ilustr",
    "künstler",
    "trad",
    "übers",
    "övers",
    "transl",
];

#[derive(PartialEq)]
enum Role {
    Author,
    /// The editor of a collective work ("Hrsg.", "redaktör").
    Editor,
    Unstated,
    NotAuthor,
}

/// Starts of the relator terms (`$e`) naming the editor of a collective work,
/// in German, Swedish, Spanish and English.
const EDITOR_TERMS: [&str; 5] = ["herausg", "hrsg", "redakt", "edit", "ed."];

fn role(field: &Field) -> Role {
    let codes: Vec<String> = field.all('4').map(str::to_lowercase).collect();
    if codes.iter().any(|c| c == "aut") {
        return Role::Author;
    }
    if codes.iter().any(|c| NOT_AUTHOR_CODES.contains(&c.as_str())) {
        return Role::NotAuthor;
    }
    let is_not_author_term = |term: &str| {
        let term = term.to_lowercase();
        NOT_AUTHOR_TERMS.iter().any(|start| term.starts_with(start))
    };
    if field.all('e').any(is_not_author_term) {
        return Role::NotAuthor;
    }
    let is_editor_term = |term: &str| {
        let term = term.to_lowercase();
        EDITOR_TERMS.iter().any(|start| term.starts_with(start))
    };
    if codes.iter().any(|c| c == "edt") || field.all('e').any(is_editor_term) {
        return Role::Editor;
    }
    Role::Unstated
}

/// The author of the text, not the illustrator or the translator.
///
/// The main entry (`100`) is the author unless its role says otherwise. A
/// picture book is often catalogued without one, everybody sitting in added
/// entries (`700`): the one marked as author wins, then the only one whose
/// role is not stated. The LIBRIS record of a "Pippi Långstrump" board book
/// (9789129721591) lists its illustrator first, marked as such, and Astrid
/// Lindgren second with no role.
///
/// `None` when the record names only illustrators or translators, and when
/// several people have no stated role: the DNB record of "Der Grüffelo"
/// (9783407792303) lists its illustrator, then its author, both as plain
/// contributors, and nothing tells them apart. No author is better than a
/// wrong one, and the lookup takes it from another source when it can. An
/// added entry carrying a title (`$t`) names another work, not a contributor
/// of this one.
///
/// Last come the corporate author, then the first editor: the editors of a
/// collective work stand on the same footing, so the first listed is never
/// the wrong kind of person, only one of several.
fn author(record: &Record) -> Option<String> {
    let main = record.fields("100").find(|f| f.first('a').is_some());
    if let Some(f) = main
        && role(f) != Role::NotAuthor
    {
        return f.first('a').map(display_name);
    }
    let added: Vec<&Field> = record
        .fields("700")
        .filter(|f| f.first('a').is_some() && f.first('t').is_none())
        .collect();
    let mut unstated = added.iter().filter(|f| role(f) == Role::Unstated);
    let only_unstated = match (unstated.next(), unstated.next()) {
        (Some(f), None) => Some(f),
        _ => None,
    };
    added
        .iter()
        .find(|f| role(f) == Role::Author)
        .or(only_unstated)
        .and_then(|f| f.first('a'))
        .map(display_name)
        // A corporate author, written in direct order already.
        .or_else(|| {
            record
                .fields("110")
                .find_map(|f| f.first('a'))
                .map(strip_isbd_punctuation)
        })
        .or_else(|| {
            added
                .iter()
                .find(|f| role(f) == Role::Editor)
                .and_then(|f| f.first('a'))
                .map(display_name)
        })
}

/// "Lindgren, Astrid," becomes "Astrid Lindgren". Life dates sit in their own
/// subfield (`$d`) and are simply not read. A name without a comma (a
/// forename alone, a pseudonym) is kept as written.
fn display_name(heading: &str) -> String {
    let heading = strip_isbd_punctuation(heading);
    match heading.split_once(',') {
        Some((surname, forename)) if !forename.trim().is_empty() => {
            format!("{} {}", forename.trim(), surname.trim())
        }
        _ => heading,
    }
}

/// The title, followed by the volume number (`$n`) and the volume's own title
/// (`$p`) when the record describes one volume of a set: the DNB catalogues
/// every "One piece" volume under the title "One piece", and only these two
/// subfields tell them apart. "One piece, 1. Das Abenteuer beginnt".
fn title_with_volume(field: &Field) -> String {
    let title = field.first('a').map(clean_title).unwrap_or_default();
    let number = field.first('n');
    let part = field.first('p');
    if number.is_none() && part.is_none() {
        return title;
    }
    // "365 cuentos." before its volume: the full stop only closed the subfield.
    let title = title.trim_end_matches('.').to_string();
    let clean = |value: &str| {
        strip_isbd_punctuation(value)
            .trim_end_matches('.')
            .to_string()
    };
    let number = number.map(clean).filter(|v| !v.is_empty());
    let part = part.map(clean).filter(|v| !v.is_empty());
    match (number, part) {
        (Some(n), Some(p)) => format!("{title}, {n}. {p}"),
        (Some(v), None) | (None, Some(v)) => format!("{title}, {v}"),
        (None, None) => title,
    }
}

/// The title without the marks around it: the punctuation that introduces the
/// next subfield ("Pippi Långstrump /") and the control characters U+0098 and
/// U+009C the DNB puts around a leading article to keep it out of sorting.
fn clean_title(raw: &str) -> String {
    let without_sort_marks: String = raw
        .chars()
        .filter(|c| !matches!(c, '\u{0098}' | '\u{009C}'))
        .collect();
    strip_isbd_punctuation(&without_sort_marks)
}

/// Drop the trailing ISBD punctuation a subfield ends with to introduce the
/// next one ("Stockholm :", "Rabén & Sjögren,", "Bröderna Lejonhjärta /").
fn strip_isbd_punctuation(value: &str) -> String {
    value
        .trim()
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '/' | ':' | ';' | ',' | '='))
        .to_string()
}

/// The first run of exactly four digits: "[2020]", "cop. 2013", "1998".
fn first_year(value: &str) -> Option<i32> {
    value
        .split(|c: char| !c.is_ascii_digit())
        .find(|run| run.len() == 4)
        .and_then(|run| run.parse().ok())
}

/// Page count of a `300 $a` extent: "335 S.", "134 p.", "248 s.". An extent
/// that counts unnumbered pages in words ("16 onumrerade sidor") gives none.
fn page_count_from_extent(extent: &str) -> Option<u32> {
    // Named words only: "any word in p" would read "1 partitura (24 p.)" or
    // "12 Postkarten" as one page and twelve.
    super::unimarc::page_count_before_unit(extent, |word| {
        word.starts_with("pag")
            || word.starts_with("pág")
            || matches!(
                word,
                "p" | "pp" | "s" | "sid" | "sidor" | "seite" | "seiten"
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DNB, "Das Neinhorn" (Carlsen 2019): author in `100` with the code
    /// `aut`, the illustrator in `700` as `art` ("Künstler").
    const DNB_NEINHORN: &str = include_str!("../../../tests/fixtures/dnb_sru_9783551518415.xml");
    /// DNB, "Der Grüffelo" (Beltz 1999): no `100`, three `700`, the last one
    /// the translator (`trl`).
    const DNB_GRUFFELO: &str = include_str!("../../../tests/fixtures/dnb_sru_9783407792303.xml");
    /// DNB, "Der Räuber Hotzenplotz": 24 printings share the ISBN, 5 returned.
    const DNB_HOTZENPLOTZ: &str = include_str!("../../../tests/fixtures/dnb_sru_9783522105903.xml");
    /// BNE, "Manolito Gafotas" (Alfaguara 2005): `020` holds the hyphenated
    /// ISBN-10, the illustrator sits in `700` with no role at all.
    const BNE_MANOLITO: &str = include_str!("../../../tests/fixtures/bne_sru_9788420464534.xml");
    /// LIBRIS, "Pippi Långstrump" board book (2020): no `100`, the illustrator
    /// first in `700`.
    const LIBRIS_PIPPI: &str = include_str!("../../../tests/fixtures/libris_sru_9789129721591.xml");
    /// DNB, "One piece" volume 1 (Carlsen): the set title in `245 $a`, the
    /// volume number in `$n`, the volume's own title in `$p`.
    const DNB_ONE_PIECE: &str = include_str!("../../../tests/fixtures/dnb_sru_9783551745811.xml");
    const LIBRIS_NO_RECORD: &str = include_str!("../../../tests/fixtures/libris_sru_no_record.xml");

    fn book(xml: &str, isbn: &str) -> CatalogBook {
        book_for_isbn(xml, isbn)
            .expect("the answer parses")
            .expect("the record is found")
    }

    #[test]
    fn reads_a_german_record() {
        let b = book(DNB_NEINHORN, "9783551518415");
        assert_eq!(b.title, "Das Neinhorn");
        assert_eq!(b.author.as_deref(), Some("Marc-Uwe Kling"));
        assert_eq!(b.publisher.as_deref(), Some("Carlsen"));
        assert_eq!(b.publication_year, Some(2019));
        // "44 ungezählte Seiten": unnumbered pages, counted in words.
        assert_eq!(b.page_count, None);
    }

    #[test]
    fn reads_a_spanish_record_stored_under_its_hyphenated_isbn_10() {
        let b = book(BNE_MANOLITO, "9788420464534");
        assert_eq!(b.title, "Manolito Gafotas");
        assert_eq!(b.author.as_deref(), Some("Elvira Lindo"));
        assert_eq!(b.publisher.as_deref(), Some("Alfaguara"));
        assert_eq!(b.publication_year, Some(2005));
        assert_eq!(b.page_count, Some(134));
    }

    #[test]
    fn reads_a_swedish_record() {
        let b = book(LIBRIS_PIPPI, "9789129721591");
        assert_eq!(b.title, "Pippi Långstrump");
        assert_eq!(b.publisher.as_deref(), Some("Rabén & Sjögren"));
        assert_eq!(b.publication_year, Some(2020));
        assert!(
            b.summary
                .as_deref()
                .is_some_and(|s| s.starts_with("Läs och lek med Pippi"))
        );
    }

    #[test]
    fn the_author_is_not_the_illustrator_listed_first() {
        let b = book(LIBRIS_PIPPI, "9789129721591");
        assert_eq!(b.author.as_deref(), Some("Astrid Lindgren"));
    }

    #[test]
    fn two_contributors_nothing_tells_apart_give_no_author() {
        let b = book(DNB_GRUFFELO, "9783407792303");
        assert_eq!(b.title, "Der Grüffelo");
        assert_eq!(b.author, None);
    }

    #[test]
    fn the_translator_is_set_aside_from_the_people_with_no_stated_role() {
        let xml = r#"<record>
  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">9783407792303</subfield></datafield>
  <datafield tag="245" ind1="0" ind2="0"><subfield code="a">Der Grüffelo</subfield></datafield>
  <datafield tag="700" ind1="1" ind2=" "><subfield code="a">Osberghaus, Monika</subfield><subfield code="4">trl</subfield></datafield>
  <datafield tag="700" ind1="1" ind2=" "><subfield code="a">Donaldson, Julia</subfield><subfield code="4">ctb</subfield></datafield>
</record>"#;
        assert_eq!(
            book(xml, "9783407792303").author.as_deref(),
            Some("Julia Donaldson")
        );
    }

    fn people(entries: &[(&str, &str)]) -> Option<String> {
        let fields: String = entries
            .iter()
            .map(|(name, code)| {
                format!(
                    "<datafield tag=\"700\" ind1=\"1\" ind2=\" \"><subfield code=\"a\">{name}</subfield><subfield code=\"4\">{code}</subfield></datafield>"
                )
            })
            .collect();
        let xml = format!(
            "<record><datafield tag=\"020\" ind1=\" \" ind2=\" \"><subfield code=\"a\">9783551745811</subfield></datafield>\
<datafield tag=\"245\" ind1=\"0\" ind2=\"0\"><subfield code=\"a\">Titel</subfield></datafield>{fields}</record>"
        );
        book(&xml, "9783551745811").author
    }

    /// Shapes of real records (2026-12-23): DNB 9783802516870, LIBRIS
    /// 9789174241273 and DNB 9783407795687.
    #[test]
    fn a_contributor_comes_before_an_editor_and_editors_before_nobody() {
        assert_eq!(
            people(&[("Sandsmark, Joanna", "ctb"), ("Büsgen, Michael", "edt")]).as_deref(),
            Some("Joanna Sandsmark")
        );
        assert_eq!(
            people(&[
                ("Wretman, Tore,", "edt"),
                ("Tunberger, Pernilla,", "edt"),
                ("Bernhard, Kerstin,", "pht")
            ])
            .as_deref(),
            Some("Tore Wretman")
        );
        assert_eq!(
            people(&[
                ("Baumann, Anne-Sophie", "ctb"),
                ("Boutin, Anne-Lise", "ctb"),
                ("Scheffel, Tobias", "trl")
            ]),
            None
        );
    }

    #[test]
    fn a_volume_of_a_set_keeps_its_number_and_its_own_title() {
        let b = book(DNB_ONE_PIECE, "9783551745811");
        assert_eq!(b.title, "One piece, 1. Das Abenteuer beginnt");
        assert_eq!(b.author.as_deref(), Some("Eiichirō Oda"));
    }

    #[test]
    fn a_volume_number_alone_or_a_part_title_alone_follows_the_title() {
        let titled = |n: &str, p: &str| {
            let part = |code: &str, value: &str| {
                if value.is_empty() {
                    String::new()
                } else {
                    format!("<subfield code=\"{code}\">{value}</subfield>")
                }
            };
            let xml = format!(
                "<record><datafield tag=\"020\" ind1=\" \" ind2=\" \"><subfield code=\"a\">9783551745811</subfield></datafield>\
<datafield tag=\"245\" ind1=\"1\" ind2=\"0\"><subfield code=\"a\">Kriegstagebücher</subfield>{}{}</datafield></record>",
                part("n", n),
                part("p", p)
            );
            book(&xml, "9783551745811").title
        };
        assert_eq!(titled("Band 2.", ""), "Kriegstagebücher, Band 2");
        assert_eq!(
            titled("", "Russlandfeldzug"),
            "Kriegstagebücher, Russlandfeldzug"
        );
        assert_eq!(titled("", ""), "Kriegstagebücher");
        let xml = "<record><datafield tag=\"020\" ind1=\" \" ind2=\" \"><subfield code=\"a\">9783551745811</subfield></datafield>\
<datafield tag=\"245\" ind1=\"1\" ind2=\"0\"><subfield code=\"a\">365 cuentos.</subfield><subfield code=\"n\">Volumen 2</subfield></datafield></record>";
        assert_eq!(book(xml, "9783551745811").title, "365 cuentos, Volumen 2");
    }

    #[test]
    fn a_record_naming_only_an_illustrator_has_no_author() {
        let xml = r#"<record xmlns="http://www.loc.gov/MARC21/slim">
  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">9789129721591</subfield></datafield>
  <datafield tag="245" ind1="1" ind2="0"><subfield code="a">Bilderbok /</subfield></datafield>
  <datafield tag="700" ind1="1" ind2=" "><subfield code="a">Wikland, Ilon,</subfield><subfield code="d">1930-</subfield><subfield code="4">ill</subfield></datafield>
  <datafield tag="700" ind1="1" ind2=" "><subfield code="a">Urberuaga, Emilio</subfield><subfield code="e">il.</subfield></datafield>
</record>"#;
        let b = book(xml, "9789129721591");
        assert_eq!(b.title, "Bilderbok");
        assert_eq!(b.author, None);
    }

    #[test]
    fn an_added_entry_naming_another_work_is_not_a_contributor() {
        let xml = r#"<record>
  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">9783551551672</subfield></datafield>
  <datafield tag="245" ind1="1" ind2="0"><subfield code="a">Harry Potter</subfield></datafield>
  <datafield tag="700" ind1="1" ind2=" "><subfield code="a">Rowling, J. K.</subfield><subfield code="t">Harry Potter and the philosopher's stone</subfield></datafield>
  <datafield tag="700" ind1="1" ind2=" "><subfield code="a">Fritz, Klaus</subfield></datafield>
</record>"#;
        assert_eq!(
            book(xml, "9783551551672").author.as_deref(),
            Some("Klaus Fritz")
        );
    }

    #[test]
    fn names_are_put_in_reading_order_without_dates() {
        assert_eq!(display_name("Lindgren, Astrid,"), "Astrid Lindgren");
        assert_eq!(display_name("Rowling, J. K."), "J. K. Rowling");
        assert_eq!(
            display_name("Cervantes Saavedra, Miguel de"),
            "Miguel de Cervantes Saavedra"
        );
        assert_eq!(display_name("Voltaire"), "Voltaire");
        assert_eq!(display_name("Hergé,"), "Hergé");
    }

    #[test]
    fn accents_come_out_composed() {
        let xml = "<record>\
<datafield tag=\"020\" ind1=\" \" ind2=\" \"><subfield code=\"a\">9783407792303</subfield></datafield>\
<datafield tag=\"245\" ind1=\"0\" ind2=\"0\"><subfield code=\"a\">Gru\u{308}ffelo</subfield></datafield>\
</record>";
        assert_eq!(book(xml, "9783407792303").title, "Gr\u{fc}ffelo");
    }

    #[test]
    fn several_printings_of_one_isbn_give_the_first() {
        let b = book(DNB_HOTZENPLOTZ, "9783522105903");
        assert_eq!(b.title, "Der Räuber Hotzenplotz");
        assert_eq!(b.author.as_deref(), Some("Otfried Preußler"));
        assert_eq!(b.publication_year, Some(1994));
        assert_eq!(b.page_count, Some(124));
    }

    #[test]
    fn a_record_naming_its_author_is_preferred_to_one_naming_nobody() {
        let xml = r#"<collection>
<record>
  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">9783412513573</subfield></datafield>
  <datafield tag="245" ind1="0" ind2="0"><subfield code="a">Kriegstagebücher</subfield><subfield code="n">Band 1</subfield></datafield>
</record>
<record>
  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">9783412513573</subfield></datafield>
  <datafield tag="245" ind1="0" ind2="0"><subfield code="a">Kriegstagebücher</subfield></datafield>
  <datafield tag="700" ind1="1" ind2=" "><subfield code="a">Haertle, Clemens Maria</subfield><subfield code="4">edt</subfield></datafield>
</record>
</collection>"#;
        assert_eq!(
            book(xml, "9783412513573").author.as_deref(),
            Some("Clemens Maria Haertle")
        );
    }

    #[test]
    fn the_isbn_10_form_finds_the_same_record() {
        assert_eq!(
            book(DNB_HOTZENPLOTZ, "3522105907").title,
            "Der Räuber Hotzenplotz"
        );
    }

    #[test]
    fn a_record_for_another_isbn_is_not_this_book() {
        assert_eq!(book_for_isbn(DNB_NEINHORN, "9783522105903"), Ok(None));
    }

    #[test]
    fn an_answer_without_record_is_no_book() {
        assert_eq!(book_for_isbn(LIBRIS_NO_RECORD, "9789199999999"), Ok(None));
    }

    #[test]
    fn a_page_that_is_not_xml_records_is_no_book() {
        let html = "<html><head><title>429 Too Many Requests</title></head><body></body></html>";
        assert_eq!(book_for_isbn(html, "9783551518415"), Ok(None));
    }

    #[test]
    fn keeps_a_value_whole_around_an_entity() {
        let xml = r#"<record>
  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">91-29-68831-0</subfield></datafield>
  <datafield tag="245" ind1="1" ind2="0"><subfield code="a">Br&#246;derna &amp; systrarna /</subfield></datafield>
  <datafield tag="264" ind1=" " ind2="3"><subfield code="a">Lettland</subfield></datafield>
  <datafield tag="264" ind1=" " ind2="1"><subfield code="a">Stockholm :</subfield><subfield code="b">Rab&#233;n &amp; Sj&#246;gren,</subfield><subfield code="c">cop. 2013</subfield></datafield>
  <datafield tag="300" ind1=" " ind2=" "><subfield code="a">248 s.</subfield></datafield>
</record>"#;
        let b = book(xml, "9789129688313");
        assert_eq!(b.title, "Bröderna & systrarna");
        assert_eq!(b.publisher.as_deref(), Some("Rabén & Sjögren"));
        assert_eq!(b.publication_year, Some(2013));
        assert_eq!(b.page_count, Some(248));
    }

    #[test]
    fn the_year_falls_back_to_the_fixed_field() {
        let xml = r#"<record>
  <controlfield tag="001">1</controlfield>
  <controlfield tag="008">050920s2005    sp |          ||| ||spa  </controlfield>
  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">84-204-6453-8 (rust.)</subfield></datafield>
  <datafield tag="245" ind1="1" ind2="0"><subfield code="a">Sin pie de imprenta</subfield></datafield>
</record>"#;
        assert_eq!(book(xml, "9788420464534").publication_year, Some(2005));
    }

    #[test]
    fn page_counts_are_read_in_the_three_languages() {
        assert_eq!(page_count_from_extent("335 S."), Some(335));
        assert_eq!(page_count_from_extent("[28] S."), Some(28));
        assert_eq!(page_count_from_extent("134 p."), Some(134));
        assert_eq!(page_count_from_extent("248 s."), Some(248));
        assert_eq!(page_count_from_extent("312 sidor"), Some(312));
        assert_eq!(page_count_from_extent("16 onumrerade sidor"), None);
        assert_eq!(page_count_from_extent("1 CD"), None);
        assert_eq!(page_count_from_extent("210 páginas"), Some(210));
        assert_eq!(page_count_from_extent("1 partitura (24 p.)"), Some(24));
        assert_eq!(page_count_from_extent("12 Postkarten"), None);
    }
}
