use std::collections::BTreeSet;

use mfleet_connectors::cache::ToolSummary;

pub(super) fn tokenize(text: &str) -> Vec<String> {
    let mut chars = text.chars().peekable();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut previous = None;
    while let Some(character) = chars.next() {
        let boundary = character.is_uppercase()
            && previous.is_some_and(|prev: char| {
                prev.is_lowercase()
                    || prev.is_numeric()
                    || (prev.is_uppercase() && chars.peek().is_some_and(|next| next.is_lowercase()))
            });
        if (boundary || !character.is_alphanumeric()) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if character.is_alphanumeric() {
            word.extend(character.to_lowercase());
        }
        previous = Some(character);
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

pub(super) fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        "a" | "an"
            | "and"
            | "as"
            | "at"
            | "by"
            | "for"
            | "from"
            | "in"
            | "is"
            | "of"
            | "on"
            | "or"
            | "the"
            | "to"
            | "with"
    )
}

fn match_weight(term: &String, words: &[String]) -> f64 {
    if words.contains(term) {
        1.0
    } else if term.chars().nth(2).is_some()
        && words.iter().any(|word| {
            word.starts_with(term) || (term.starts_with(word) && word.chars().nth(2).is_some())
        })
    {
        0.75
    } else {
        0.0
    }
}

struct Candidate<'a> {
    connector: &'a str,
    tool: &'a ToolSummary,
    exact: bool,
    weights: Vec<f64>,
    score: f64,
}

pub(super) fn rank<'a>(
    query: &str,
    terms: &BTreeSet<String>,
    catalogs: &'a [(String, Vec<ToolSummary>)],
    limit: usize,
) -> Vec<(&'a str, &'a ToolSummary)> {
    let query = query.trim().to_lowercase();
    let mut frequency = vec![0; terms.len()];
    let mut candidates = Vec::new();
    let mut total_tools = 0;
    for (connector, tools) in catalogs {
        total_tools += tools.len();
        for tool in tools {
            let name = tokenize(&tool.name);
            let description = tokenize(tool.description.as_deref().unwrap_or_default());
            // A shorter name is a closer match, and name hits outweigh description hits.
            let name_weight = 2.0 + 1.0 / name.len().max(1) as f64;
            let weights: Vec<_> = terms
                .iter()
                .zip(&mut frequency)
                .map(|(term, frequency)| {
                    let weight = (name_weight * match_weight(term, &name))
                        .max(match_weight(term, &description));
                    if weight > 0.0 {
                        *frequency += 1;
                    }
                    weight
                })
                .collect();
            let exact = tool.name.to_lowercase() == query;
            if exact || weights.iter().any(|&weight| weight > 0.0) {
                candidates.push(Candidate {
                    connector,
                    tool,
                    exact,
                    weights,
                    score: 0.0,
                });
            }
        }
    }

    // Use BM25's inverse document frequency, with one hit per field so
    // repeating a keyword in a long description never raises its score.
    let rarity: Vec<_> = frequency
        .into_iter()
        .map(|count| (1.0 + ((total_tools - count) as f64 + 0.5) / (count as f64 + 0.5)).ln())
        .collect();
    for candidate in &mut candidates {
        candidate.score = candidate
            .weights
            .iter()
            .zip(&rarity)
            .map(|(weight, rarity)| weight * rarity)
            .sum();
    }

    candidates.sort_unstable_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.connector.cmp(b.connector))
            .then_with(|| a.tool.name.cmp(&b.tool.name))
            .then_with(|| a.tool.description.cmp(&b.tool.description))
    });
    candidates
        .into_iter()
        .take(limit)
        .map(|match_| (match_.connector, match_.tool))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_identifiers_and_folds_case() {
        assert_eq!(
            tokenize("list_HTTPTools-getName CAFÉ"),
            ["list", "http", "tools", "get", "name", "café"]
        );
        assert_eq!(tokenize("get2FAKey"), ["get2", "fa", "key"]);
        assert!(tokenize("_-  ").is_empty());
    }

    #[test]
    fn ranks_exact_names_then_weighted_matches() {
        let catalogs = [(
            "connector".into(),
            [
                ("catalog", "Fetch a window. Window window."),
                ("fetch-window-details", ""),
                ("fetch", "A different tool"),
                ("window", ""),
                ("unrelated", ""),
                ("fetchWindow", ""),
            ]
            .into_iter()
            .map(|(name, description)| ToolSummary {
                name: name.into(),
                description: Some(description.into()),
            })
            .collect(),
        )];
        let query = "FETCH-WINDOW-DETAILS";
        let terms = tokenize(query).into_iter().collect();
        let names: Vec<_> = rank(query, &terms, &catalogs, 5)
            .into_iter()
            .map(|(_, tool)| tool.name.as_str())
            .collect();
        assert_eq!(
            &names[..4],
            ["fetch-window-details", "fetchWindow", "fetch", "window"]
        );
        assert_eq!(names.len(), 5);
        assert_eq!(
            rank("WINDOW", &BTreeSet::from(["window".into()]), &catalogs, 1)[0]
                .1
                .name,
            "window"
        );
    }

    #[test]
    fn ranks_natural_language_queries_and_issue_variants() {
        let catalogs = [(
            "github".into(),
            [
                ("open_pull_request", "Open a PR."),
                ("update_repository", "Update a repository."),
                ("get_repository", "Get a repository."),
                ("add_issue_comment", "Add a comment to an issue."),
                ("update_issue", "Update an existing issue."),
                ("get_issue", "Get an issue."),
                ("create_issue", "Create a new issue."),
                ("list_issues", "List issues for the repository."),
                ("search_issues", "Search open issues."),
            ]
            .into_iter()
            .map(|(name, description)| ToolSummary {
                name: name.into(),
                description: Some(description.into()),
            })
            .collect(),
        )];
        let names = |query| {
            let terms = tokenize(query)
                .into_iter()
                .filter(|word| !is_stopword(word))
                .collect();
            rank(query, &terms, &catalogs, 10)
                .into_iter()
                .map(|(_, tool)| tool.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("open a PR"), ["open_pull_request", "search_issues"]);
        assert_eq!(names("add a comment to an issue")[0], "add_issue_comment");
        let singular = names("issue");
        assert!(singular.starts_with(&["create_issue", "get_issue"]));
        assert!(singular.contains(&"list_issues"));
        assert!(singular.contains(&"search_issues"));
        let plural = names("issues");
        assert!(plural.starts_with(&["list_issues", "search_issues"]));
        assert!(plural.contains(&"create_issue"));
        assert_eq!(names("issu").len(), singular.len());
        assert!(names("is").is_empty());
    }

    #[test]
    fn balances_corpus_rarity_against_name_matches() {
        for (query, tools, expected) in [
            (
                "fork repository",
                &[
                    ("copy_project", "Fork a project."),
                    ("open_repository", ""),
                    ("catalog", "Repository."),
                ][..],
                "open_repository",
            ),
            (
                "fork open repository",
                &[
                    ("fork", ""),
                    ("open_repository", ""),
                    ("catalog", "Open a repository."),
                    ("unrelated", ""),
                ][..],
                "fork",
            ),
        ] {
            let catalogs = [(
                "github".into(),
                tools
                    .iter()
                    .map(|&(name, description)| ToolSummary {
                        name: name.into(),
                        description: Some(description.into()),
                    })
                    .collect(),
            )];
            let terms = tokenize(query).into_iter().collect();
            assert_eq!(rank(query, &terms, &catalogs, 1)[0].1.name, expected);
        }
    }

    #[test]
    fn a_rare_term_can_outweigh_two_common_terms() {
        let catalogs = [(
            "github".into(),
            [
                "find_repository",
                "get_repository",
                "list_repository",
                "search_repository",
                "show_repository",
                "update_repository",
                "create_repository",
                "read_repository",
            ]
            .into_iter()
            .map(|name| ToolSummary {
                name: name.into(),
                description: Some("Open a repository.".into()),
            })
            .chain([ToolSummary {
                name: "fork".into(),
                description: None,
            }])
            .collect(),
        )];
        let query = "fork open repository";
        let terms = tokenize(query).into_iter().collect();
        assert_eq!(rank(query, &terms, &catalogs, 1)[0].1.name, "fork");
    }
}
