//! Shared filtering for local lists. Callers choose fields and keep their own ordering.

use tide_api::{Card, TrackItem};

pub(crate) trait Searchable {
    fn matches_query(&self, query: &SearchQuery) -> bool;
}

impl Searchable for TrackItem {
    fn matches_query(&self, query: &SearchQuery) -> bool {
        let fields = [
            self.title.as_str(),
            self.artist.as_str(),
            self.album.as_str(),
        ];
        let credits = self.artists.iter().map(|artist| artist.name.as_str());
        query.matches(fields.into_iter().chain(credits))
    }
}

impl Searchable for Card {
    fn matches_query(&self, query: &SearchQuery) -> bool {
        query.matches([
            self.title.as_str(),
            self.subtitle.as_str(),
            self.by.as_str(),
        ])
    }
}

pub(crate) struct SearchQuery {
    terms: Vec<String>,
}

impl SearchQuery {
    pub(crate) fn new(text: &str) -> Self {
        Self {
            terms: text.split_whitespace().map(str::to_lowercase).collect(),
        }
    }

    /// Keep TIDAL suggestions, preserving server order within each group.
    pub(crate) fn prioritize(&self, results: &mut [impl Searchable]) {
        results.sort_by_cached_key(|item| !item.matches_query(self));
    }

    /// Every term must match the same item, but may occur in a different field.
    pub(crate) fn matches<'a>(&self, fields: impl IntoIterator<Item = &'a str>) -> bool {
        if self.terms.is_empty() {
            return true;
        }
        let mut text = String::new();
        for field in fields {
            text.push(' ');
            text.push_str(field);
        }
        let text = text.to_lowercase();
        self.terms.iter().all(|term| matches_term(&text, term))
    }
}

fn matches_term(text: &str, term: &str) -> bool {
    // Keep short fragments contiguous. Longer terms can skip letters within a word.
    text.contains(term)
        || (term.chars().count() >= 4
            && text.split_whitespace().any(|word| {
                let mut letters = word.chars();
                term.chars().all(|ch| letters.any(|letter| letter == ch))
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_matches_come_first_without_losing_suggestions() {
        let mut cards = ["One", "Daylight", "Two", "Daydream"].map(|title| Card {
            title: title.into(),
            by: "Joji".into(),
            ..Default::default()
        });
        SearchQuery::new("joji day").prioritize(&mut cards);
        assert_eq!(
            cards.map(|c| c.title),
            ["Daylight", "Daydream", "One", "Two"]
        );
    }

    #[test]
    fn terms_are_case_insensitive_and_order_independent() {
        let fields = ["Daylight", "Joji", "Nectar"];
        assert!(SearchQuery::new("  NECT  joji\tday ").matches(fields));
        assert!(SearchQuery::new(" ").matches([]));
        assert!(!SearchQuery::new("joji love").matches(fields));
    }

    #[test]
    fn skipped_letters_must_stay_in_one_word_and_in_order() {
        assert!(SearchQuery::new("dylght").matches(["Daylight"]));
        assert!(!SearchQuery::new("dylght").matches(["Day", "Light"]));
        assert!(!SearchQuery::new("dylght").matches(["Lightday"]));
        assert!(!SearchQuery::new("dyt").matches(["Daylight"]));
    }
}
