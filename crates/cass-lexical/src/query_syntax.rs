pub use frankensearch_quill::query::{CassWildcardPattern, cass_sanitize_query};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CassQueryToken {
    Term(String),
    Phrase(String),
    And,
    Or,
    Not,
    LParen,
    RParen,
}

fn classify_word(word: String) -> CassQueryToken {
    if word.eq_ignore_ascii_case("AND") {
        CassQueryToken::And
    } else if word.eq_ignore_ascii_case("OR") {
        CassQueryToken::Or
    } else if word.eq_ignore_ascii_case("NOT") {
        CassQueryToken::Not
    } else {
        CassQueryToken::Term(word)
    }
}

/// Tokenize for CASS's SQLite and source-scan fallback grammar.
#[must_use]
pub fn cass_parse_boolean_query(query: &str) -> Vec<CassQueryToken> {
    let mut tokens = Vec::new();
    let mut chars = query.chars().peekable();
    let mut word = String::new();
    let mut open_groups = 0_usize;

    while let Some(character) = chars.next() {
        match character {
            '(' if word.is_empty() => {
                tokens.push(CassQueryToken::LParen);
                open_groups += 1;
            }
            ')' if open_groups > 0 => {
                if !word.is_empty() {
                    tokens.push(classify_word(std::mem::take(&mut word)));
                }
                tokens.push(CassQueryToken::RParen);
                open_groups -= 1;
            }
            '"' => {
                if !word.is_empty() {
                    tokens.push(CassQueryToken::Term(std::mem::take(&mut word)));
                }
                let phrase: String = chars.by_ref().take_while(|&next| next != '"').collect();
                if !phrase.is_empty() {
                    tokens.push(CassQueryToken::Phrase(phrase));
                }
            }
            '&' | '|' if chars.peek() == Some(&character) => {
                chars.next();
                if !word.is_empty() {
                    tokens.push(CassQueryToken::Term(std::mem::take(&mut word)));
                }
                tokens.push(if character == '&' {
                    CassQueryToken::And
                } else {
                    CassQueryToken::Or
                });
            }
            '-' if word.is_empty() => tokens.push(CassQueryToken::Not),
            ' ' | '\t' | '\n' => {
                if !word.is_empty() {
                    tokens.push(classify_word(std::mem::take(&mut word)));
                }
            }
            _ => word.push(character),
        }
    }

    if !word.is_empty() {
        tokens.push(classify_word(word));
    }
    tokens
}

/// Report whether a query needs fallback treatment for operators or phrases.
#[must_use]
pub fn cass_has_boolean_operators(query: &str) -> bool {
    cass_parse_boolean_query(query).iter().any(|token| {
        matches!(
            token,
            CassQueryToken::And
                | CassQueryToken::Or
                | CassQueryToken::Not
                | CassQueryToken::Phrase(_)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use CassQueryToken::{And, LParen, Not, Or, Phrase, RParen, Term};

    #[test]
    fn quoted_cyrillic_routes_to_phrase_fallback() {
        assert!(cass_has_boolean_operators("\"точная фраза\""));
        assert!(!cass_has_boolean_operators("точная фраза"));
        assert_eq!(
            cass_parse_boolean_query("\"точная фраза\""),
            [Phrase("точная фраза".into())],
        );
    }

    #[test]
    fn adjacency_preserves_a_literal_before_quotes_and_symbolic_operators() {
        assert_eq!(
            cass_parse_boolean_query("NOT&&OR||AND\"фраза\" -( foo(bar) )"),
            [
                Term("NOT".into()),
                And,
                Term("OR".into()),
                Or,
                Term("AND".into()),
                Phrase("фраза".into()),
                Not,
                LParen,
                Term("foo(bar".into()),
                RParen,
                Term(")".into()),
            ],
        );
    }
}
