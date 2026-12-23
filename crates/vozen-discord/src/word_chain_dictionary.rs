//! Full word lists for the Word Chain game.
//!
//! The lists are derived from hermitdave/FrequencyWords (CC-BY-SA-4.0); see
//! `assets/wordlists/NOTICE.txt`. They are compiled in, so the runtime image needs no extra files.

use std::{
    collections::BTreeSet,
    sync::{Arc, OnceLock},
};

type Dictionary = Arc<BTreeSet<String>>;

/// Words accepted in `language`, parsed on first use and shared by every later match. A language
/// without a list plays in English.
pub(crate) fn word_chain_dictionary(language: &str) -> Dictionary {
    static EN: OnceLock<Dictionary> = OnceLock::new();
    static PT: OnceLock<Dictionary> = OnceLock::new();
    static ES: OnceLock<Dictionary> = OnceLock::new();
    static FR: OnceLock<Dictionary> = OnceLock::new();

    let (dictionary, list) = match language {
        "pt" => (&PT, include_str!("../assets/wordlists/pt.txt")),
        "es" => (&ES, include_str!("../assets/wordlists/es.txt")),
        "fr" => (&FR, include_str!("../assets/wordlists/fr.txt")),
        _ => (&EN, include_str!("../assets/wordlists/en.txt")),
    };
    Arc::clone(dictionary.get_or_init(|| Arc::new(parse(list))))
}

/// `trim` also covers a checkout with Windows line endings, where a leftover carriage return would
/// make every word fail.
fn parse(list: &str) -> BTreeSet<String> {
    list.lines()
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_chain_dictionaries_are_full_size() {
        for (language, common) in [
            ("en", ["cat", "dog", "house", "tree"]),
            ("pt", ["gato", "casa", "porta", "livro"]),
            ("es", ["gato", "casa", "perro", "libro"]),
            ("fr", ["chien", "maison", "arbre", "livre"]),
        ] {
            let words = word_chain_dictionary(language);
            assert!(words.len() > 10_000, "{language}: {} words", words.len());
            assert!(
                words
                    .iter()
                    .all(|word| word.len() >= 3 && word.bytes().all(|b| b.is_ascii_lowercase())),
                "{language} has a word that no player could type"
            );
            for word in common {
                assert!(words.contains(word), "{language} misses {word}");
            }
        }
    }

    #[test]
    fn dictionaries_are_parsed_once_and_unknown_languages_use_english() {
        let english = word_chain_dictionary("en");
        assert!(Arc::ptr_eq(&english, &word_chain_dictionary("en")));
        assert!(Arc::ptr_eq(&english, &word_chain_dictionary("de")));
        assert!(!Arc::ptr_eq(&english, &word_chain_dictionary("fr")));
    }

    #[test]
    fn windows_line_endings_do_not_reach_the_words() {
        assert_eq!(
            parse("cat\r\ndog\r\n\r\n"),
            BTreeSet::from(["cat".to_owned(), "dog".to_owned()])
        );
    }
}
