//! Incremental search: exact-substring ranking ahead of fuzzy matching, plus match highlighting.

use crate::model::TreeLine;
use crate::text::{
    SEARCH_CURRENT_END, SEARCH_CURRENT_START, SEARCH_MATCH_END, SEARCH_MATCH_START,
    colors_enabled, terminal_escape_end,
};

#[derive(Clone, Copy)]
pub(crate) enum SearchMove {
    /// Highest-ranked match, used when a query is accepted.
    Best,
    Next,
    Previous,
    Restore { offset: usize, current_match: usize },
}

#[derive(Clone, Copy)]
pub(crate) struct SearchMatches<'a> {
    /// Line indices in ascending order, for highlight lookups.
    pub(crate) highlighted: &'a [usize],
    /// The same lines in match-quality order: every exact substring hit first, ranked by where
    /// it starts, then the fuzzy-only hits ranked by how tightly their characters cluster.
    pub(crate) order: &'a [usize],
}

impl SearchMatches<'_> {
    pub(crate) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    pub(crate) fn line(&self, rank: usize) -> usize {
        self.order[rank]
    }

    pub(crate) fn rank_of(&self, line: usize) -> Option<usize> {
        self.order.iter().position(|candidate| *candidate == line)
    }

    pub(crate) fn contains(&self, line: usize) -> bool {
        self.highlighted.binary_search(&line).is_ok()
    }
}

#[derive(Default)]
pub(crate) struct SearchCache {
    pub(crate) query: String,
    pub(crate) fingerprint: u64,
    pub(crate) lines: Vec<usize>,
    pub(crate) ranked: Vec<(u8, usize, usize)>,
    pub(crate) order: Vec<usize>,
    pub(crate) scratch: Vec<usize>,
    pub(crate) plain: String,
    pub(crate) needle: String,
}

impl SearchCache {
    pub(crate) fn matches_for_revision(
        &mut self,
        lines: &[TreeLine],
        query: &str,
        fingerprint: u64,
    ) -> SearchMatches<'_> {
        if self.query != query || self.fingerprint != fingerprint {
            self.query.clear();
            self.query.push_str(query);
            self.fingerprint = fingerprint;
            self.lines.clear();
            self.ranked.clear();
            self.order.clear();
            if !query.is_empty() {
                self.needle.clear();
                lowercase_visible_into(query, &mut self.needle);
                for (line, value) in lines.iter().enumerate() {
                    let text = value.full_text();
                    self.plain.clear();
                    lowercase_visible_into(text, &mut self.plain);
                    let (tier, rank) = if let Some(at) = self.plain.find(self.needle.as_str()) {
                        (0, at)
                    } else if fuzzy_indices_into(text, query, &mut self.scratch) {
                        let first = self.scratch.first().copied().unwrap_or(0);
                        let last = self.scratch.last().copied().unwrap_or(first);
                        (1, last - first + 1)
                    } else {
                        continue;
                    };
                    self.lines.push(line);
                    self.ranked.push((tier, rank, line));
                }
                self.ranked.sort_unstable();
                self.order.extend(self.ranked.iter().map(|(_, _, line)| *line));
            }
        }
        SearchMatches {
            highlighted: &self.lines,
            order: &self.order,
        }
    }
}

/// Lowercased visible characters only, with terminal escapes dropped, so substring search sees
/// what the user sees.
pub(crate) fn lowercase_visible_into(text: &str, output: &mut String) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            index = terminal_escape_end(bytes, index);
            continue;
        }
        let Some(character) = text[index..].chars().next() else {
            break;
        };
        index += character.len_utf8();
        output.push(character.to_ascii_lowercase());
    }
}

pub(crate) fn fuzzy_contains(line: &str, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    let bytes = line.as_bytes();
    let mut byte_index = 0;
    for query_character in query
        .chars()
        .map(|character| character.to_ascii_lowercase())
    {
        let mut found = false;
        while byte_index < bytes.len() {
            if bytes[byte_index] == 0x1b {
                byte_index = terminal_escape_end(bytes, byte_index);
                continue;
            }
            let Some(character) = line[byte_index..].chars().next() else {
                break;
            };
            byte_index += character.len_utf8();
            if character.to_ascii_lowercase() == query_character {
                found = true;
                break;
            }
        }
        if !found {
            return false;
        }
    }
    true
}

pub(crate) fn fuzzy_indices_into(line: &str, query: &str, matches: &mut Vec<usize>) -> bool {
    matches.clear();
    if query.is_empty() || !fuzzy_contains(line, query) {
        return false;
    }
    let required = query.chars().count();
    if matches.capacity() < required {
        matches.reserve(required - matches.capacity());
    }
    let bytes = line.as_bytes();
    let mut byte_index = 0;
    let mut visible_index = 0;
    for query_character in query
        .chars()
        .map(|character| character.to_ascii_lowercase())
    {
        while byte_index < bytes.len() {
            if bytes[byte_index] == 0x1b {
                byte_index = terminal_escape_end(bytes, byte_index);
                continue;
            }
            let Some(character) = line[byte_index..].chars().next() else {
                return false;
            };
            byte_index += character.len_utf8();
            if character.to_ascii_lowercase() == query_character {
                matches.push(visible_index);
                visible_index += 1;
                break;
            }
            visible_index += 1;
        }
    }
    true
}

pub(crate) fn highlight_line_into(line: &str, matches: &[usize], current: bool, output: &mut String) {
    output.clear();
    if matches.is_empty() || !colors_enabled() {
        output.push_str(line);
        return;
    }
    let required_capacity = line.len() + matches.len() * 12;
    if output.capacity() < required_capacity {
        output.reserve(required_capacity - output.capacity());
    }
    let bytes = line.as_bytes();
    let mut index = 0;
    let mut visible_index = 0;
    let mut match_index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            let end = terminal_escape_end(bytes, index);
            output.push_str(&line[index..end]);
            index = end;
            continue;
        }
        let Some(character) = line[index..].chars().next() else {
            break;
        };
        if matches.get(match_index).copied() == Some(visible_index) {
            output.push_str(if current {
                SEARCH_CURRENT_START
            } else {
                SEARCH_MATCH_START
            });
            output.push(character);
            output.push_str(if current {
                SEARCH_CURRENT_END
            } else {
                SEARCH_MATCH_END
            });
            match_index += 1;
        } else {
            output.push(character);
        }
        visible_index += 1;
        index += character.len_utf8();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{TreeLine, overview_row};

    #[test]
    fn search_ranks_exact_matches_before_fuzzy_ones() {
        let rows: Vec<TreeLine> = [
            "s-c-a-n-n-e-r frame",          // fuzzy only, wide span
            "live_scanner.rs",              // exact, later in the line
            "scanner.rs",                   // exact, leftmost
            "unrelated.rs",                 // no match
            "s p a w n scanner helper",     // exact, latest position
        ]
        .iter()
        .map(|text| overview_row((*text).to_owned(), None))
        .collect();
        let mut cache = SearchCache::default();
        let matches = cache.matches_for_revision(&rows, "scanner", 1);
        assert_eq!(matches.order, &[2, 1, 4, 0], "exact hits rank by position, fuzzy hits last");
        assert_eq!(matches.highlighted, &[0, 1, 2, 4], "highlight lookups stay sorted by line");
        assert_eq!(matches.rank_of(0), Some(3));
        assert!(matches.contains(4) && !matches.contains(3));
    }
}
