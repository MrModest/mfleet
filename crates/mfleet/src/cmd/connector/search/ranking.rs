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

struct Candidate<'a> {
    connector: &'a str,
    tool: &'a ToolSummary,
    exact: bool,
    covered: usize,
    weights: Vec<u8>,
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
            let mut covered = 0;
            let weights = terms
                .iter()
                .zip(&mut frequency)
                .map(|(term, frequency)| {
                    let weight = if name.contains(term) {
                        3
                    } else {
                        u8::from(description.contains(term))
                    };
                    if weight > 0 {
                        *frequency += 1;
                        covered += 1;
                    }
                    weight
                })
                .collect();
            if covered > 0 {
                candidates.push(Candidate {
                    connector,
                    tool,
                    exact: tool.name.to_lowercase() == query,
                    covered,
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
            .map(|(&weight, rarity)| f64::from(weight) * rarity)
            .sum();
    }

    candidates.sort_unstable_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then_with(|| b.covered.cmp(&a.covered))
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
    fn ranks_exact_names_then_coverage_then_name_weight() {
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
            &names[..3],
            ["fetch-window-details", "fetchWindow", "catalog"]
        );
        assert_eq!(names.len(), 5);
        assert_eq!(
            rank("WINDOW", &BTreeSet::from(["window".into()]), &catalogs, 1)[0]
                .1
                .name,
            "window"
        );
    }
}
