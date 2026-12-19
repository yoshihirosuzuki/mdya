//! Cutting the snippet of a hit out of a chunk, around the first word of the
//! query that the chunk contains.

use std::collections::HashSet;

use lance_index::scalar::inverted::tokenizer::document_tokenizer::LanceTokenizer;
use lance_tokenizer::TokenStream;
use lancedb::index::scalar::FtsIndexBuilder;
use tokio::sync::OnceCell;
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::{IsNormalized, is_nfkc_quick};

use super::run_blocking;
use crate::index::fts_text;
use crate::types::{BoxError, FtsTokenizer};

#[cfg(test)]
mod tests;

const SNIPPET_CHARS: usize = 60;
const CHARS_BEFORE_THE_WORD: usize = 30;
const CUT_MARK: char = '…';

/// Builds the tokenizer of the full-text search settings of each tokenizer
/// once, on first use, because building one may load the dictionary. A
/// failure is not kept, so a later search tries again.
pub(super) struct Tokenizers {
    settings: fn(FtsTokenizer) -> FtsIndexBuilder,
    ipadic: OnceCell<Box<dyn LanceTokenizer>>,
    ngram: OnceCell<Box<dyn LanceTokenizer>>,
}

impl Tokenizers {
    pub(super) fn new(settings: fn(FtsTokenizer) -> FtsIndexBuilder) -> Self {
        Self {
            settings,
            ipadic: OnceCell::new(),
            ngram: OnceCell::new(),
        }
    }

    /// A tokenizer of `tokenizer`'s settings, for one search.
    pub(super) async fn get(
        &self,
        tokenizer: FtsTokenizer,
    ) -> Result<Box<dyn LanceTokenizer>, BoxError> {
        let cell = match tokenizer {
            FtsTokenizer::Ipadic => &self.ipadic,
            FtsTokenizer::Ngram => &self.ngram,
        };
        let built = cell.get_or_try_init(|| self.build(tokenizer)).await?;
        Ok(built.clone())
    }

    async fn build(&self, tokenizer: FtsTokenizer) -> Result<Box<dyn LanceTokenizer>, BoxError> {
        let settings = self.settings;
        Ok(run_blocking(move || settings(tokenizer).build()).await??)
    }
}

/// The words a search looks for, as the full-text search index sees them.
pub(super) fn query_words(tokenizer: &mut Box<dyn LanceTokenizer>, query: &str) -> HashSet<String> {
    let mut words = HashSet::new();
    let mut tokens = tokenizer.token_stream_for_search(query);
    while tokens.advance() {
        words.insert(tokens.token().text.clone());
    }
    words
}

/// The snippet of `chunk`: the text around the first of `words` it contains,
/// or its start when it contains none.
pub(super) fn snippet(
    tokenizer: &mut Box<dyn LanceTokenizer>,
    fts_tokenizer: FtsTokenizer,
    chunk: &str,
    words: &HashSet<String>,
) -> String {
    let word_at = match fts_tokenizer {
        FtsTokenizer::Ipadic => first_word_at(tokenizer, chunk, words),
        FtsTokenizer::Ngram => first_word_at_normalized(tokenizer, chunk, words),
    };
    // The offset of a token is a byte position in `chunk` as it was given,
    // before the tokenizer normalized its characters. If one ever fell inside
    // a character, the snippet would start at the start of the chunk.
    let chars_before = word_at
        .and_then(|at| chunk.get(..at))
        .map_or(0, |before| before.chars().count());
    cut(chunk, chars_before.saturating_sub(CHARS_BEFORE_THE_WORD))
}

fn first_word_at(
    tokenizer: &mut Box<dyn LanceTokenizer>,
    chunk: &str,
    words: &HashSet<String>,
) -> Option<usize> {
    let mut tokens = tokenizer.token_stream_for_doc(chunk);
    while tokens.advance() {
        if words.contains(&tokens.token().text) {
            return Some(tokens.token().offset_from);
        }
    }
    None
}

/// For `ngram`, whose index reads NFKC-normalized text that lance does not
/// normalize itself: the byte position in `chunk` of the first of `words`
/// found in `chunk` normalized. The chunk is normalized a piece at a time,
/// each piece starting at a character that normalizing never joins to what
/// comes before it (a character with NFKC_Quick_Check=Yes and canonical
/// combining class 0, UAX #15 section 9.1), so the pieces together are the
/// chunk normalized whole, and a word found in a piece's normalized text is
/// placed at the start of that piece.
fn first_word_at_normalized(
    tokenizer: &mut Box<dyn LanceTokenizer>,
    chunk: &str,
    words: &HashSet<String>,
) -> Option<usize> {
    let starts = piece_starts(chunk);
    let mut normalized = String::with_capacity(chunk.len());
    // Where each piece starts in the normalized text and in `chunk`.
    let mut pieces = Vec::with_capacity(starts.len());
    for (index, &start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(chunk.len());
        pieces.push((normalized.len(), start));
        normalized.push_str(&fts_text(FtsTokenizer::Ngram, chunk.get(start..end)?));
    }
    let at = first_word_at(tokenizer, &normalized, words)?;
    let piece = pieces.partition_point(|&(normalized_start, _)| normalized_start <= at);
    pieces
        .get(piece.checked_sub(1)?)
        .map(|&(_, chunk_start)| chunk_start)
}

/// The byte positions in `text` where its pieces start: the start, and each
/// character that normalizing with NFKC never joins to the text before it.
fn piece_starts(text: &str) -> Vec<usize> {
    text.char_indices()
        .filter(|&(at, character)| at == 0 || starts_a_piece(character))
        .map(|(at, _)| at)
        .collect()
}

fn starts_a_piece(character: char) -> bool {
    canonical_combining_class(character) == 0
        && is_nfkc_quick(std::iter::once(character)) == IsNormalized::Yes
}

/// Up to [`SNIPPET_CHARS`] characters of `chunk` from the character numbered
/// `start`, with each run of line breaks as one space and a mark on each side
/// that was cut. The limit counts the characters before the line breaks are
/// replaced.
fn cut(chunk: &str, start: usize) -> String {
    let mut rest = chunk.chars().skip(start);
    let kept: String = rest.by_ref().take(SNIPPET_CHARS).collect();
    let mut snippet = String::with_capacity(kept.len());
    if start > 0 {
        snippet.push(CUT_MARK);
    }
    push_with_spaces_for_line_breaks(&mut snippet, &kept);
    if rest.next().is_some() {
        snippet.push(CUT_MARK);
    }
    snippet
}

fn push_with_spaces_for_line_breaks(snippet: &mut String, text: &str) {
    let mut in_line_breaks = false;
    for character in text.chars() {
        let is_line_break = matches!(character, '\r' | '\n');
        if !is_line_break {
            snippet.push(character);
        } else if !in_line_breaks {
            snippet.push(' ');
        }
        in_line_breaks = is_line_break;
    }
}
