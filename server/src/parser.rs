//! Parsers for uploaded clipping files.
//!
//! The clipping text is hashed for deduplication, so it has to come out byte for byte like it did
//! in the Python app, otherwise people get duplicates when they upload their file again. That is why Python's idea of whitespace and line breaks is replicated here.

use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

const BOUNDARY: &str = "==========\r\n";

static ANY_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"={10}\s*(?:\r\n|\n|\r)").unwrap());
/// Kindle location range, e.g. "location 123-124"
static LOCATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+\s*-\s*\d+").unwrap());
/// Kindle page format, e.g. "on page 40"
static PAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bpage\s+\d+\b").unwrap());
/// Highlights whose position is written differently, e.g. "Je highlight op pagina 40", "Subrayado
/// Pos. 123" or "Your Highlight on page xii". The words are those found in real uploads.
static HIGHLIGHT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^-.*(highlight|underline|markierung|subrayado|destaque|surlignement|evidenziazione|标注|標註|ハイライト)",
    )
    .unwrap()
});
static BLANK_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n[ \t]*\r?\n").unwrap());

/// Decodes an upload like Python's `errors='ignore'`. Also drops NUL, which Postgres can't store.
pub fn decode(bytes: &[u8]) -> String {
    let mut text: String = bytes.utf8_chunks().map(|chunk| chunk.valid()).collect();
    text.retain(|c| c != '\0');
    text
}

/// `str.isspace()`
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `str.splitlines()`, except that "\r\n" yields an extra empty line (callers skip empty lines)
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c| {
        matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    })
}

/// Why a section is not a clipping
#[derive(Debug, PartialEq)]
pub enum Skipped {
    /// Bookmarks have no text, and there is an empty section after the last boundary
    NoContent,
    /// Neither a position nor a highlight, mostly notes. Holds the line which should tell.
    NoPosition(String),
}

pub fn sections(text: &str) -> Vec<Result<(String, String), Skipped>> {
    let text = text.replace('\u{feff}', "");
    if text.contains(BOUNDARY) {
        text.split(BOUNDARY).map(parse_section).collect()
    } else {
        ANY_BOUNDARY.split(&text).map(parse_section).collect()
    }
}

/// Returns the book title and the clipping
fn parse_section(section: &str) -> Result<(String, String), Skipped> {
    let lines: Vec<&str> = lines(section)
        .map(|line| line.trim_matches(is_space))
        .filter(|line| !line.is_empty())
        .collect();
    match lines.as_slice() {
        [title, position, content @ ..] if !content.is_empty() => {
            if [&LOCATION, &PAGE, &HIGHLIGHT].iter().any(|regex| regex.is_match(position)) {
                Ok((title.to_string(), content.join("\n")))
            } else {
                Err(Skipped::NoPosition(position.to_string()))
            }
        }
        _ => Err(Skipped::NoContent),
    }
}

/// Clippings of a "My Clippings.txt", grouped by book in order of appearance
pub fn kindle(text: &str) -> Vec<(String, Vec<String>)> {
    let mut books: Vec<(String, Vec<String>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (title, content) in sections(text).into_iter().flatten() {
        let book = *index.entry(title).or_insert_with_key(|title| {
            books.push((title.clone(), Vec::new()));
            books.len() - 1
        });
        books[book].1.push(content);
    }
    books
}

/// Clippings separated by blank lines
pub fn plaintext(text: &str) -> Vec<String> {
    BLANK_LINE
        .split(text)
        .map(|clip| clip.trim_matches(is_space).to_owned())
        .filter(|clip| !clip.is_empty())
        .collect()
}
