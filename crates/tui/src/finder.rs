//! Fuzzy ranking for the finder: agents, checkouts, workspaces and
//! directories in one list, by how recently their directory was visited, how
//! well their text matches the query, and how close they are to work in
//! progress.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// How close a row is to work in progress. A closer tier wins a near tie.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Agents, and checkouts with an agent or a session.
    Open,
    /// Workspaces to restore.
    Dormant,
    /// Directories opened before.
    Recent,
    /// Any other directory.
    Found,
}

impl Tier {
    /// What a tier adds to a match's score. A matched character scores
    /// about 16, so a tier is worth a character or two.
    fn bonus(self) -> u32 {
        match self {
            Self::Open => 36,
            Self::Dormant => 24,
            Self::Recent => 16,
            Self::Found => 0,
        }
    }
}

pub struct Candidate<K> {
    pub key: K,
    /// The text the row shows, which the query matches.
    pub text: String,
    pub tier: Tier,
    /// The place of the row's directory among the most frecent ones, 0 for
    /// the most frecent, or none when it was not visited.
    pub recency: Option<usize>,
}

/// What a row's recency adds to a match's score: as much as a tier for the
/// most frecent directory, and less further down.
fn recency_bonus(recency: Option<usize>) -> u32 {
    recency.map_or(0, |rank| 320 / (rank as u32 + 8))
}

/// A row that matches, with the characters of its text that the query
/// matched.
#[derive(Debug, PartialEq, Eq)]
pub struct Found<K> {
    pub key: K,
    pub matched: Vec<u32>,
}

/// The candidates that match `query`, best first. An empty query keeps them
/// all: the visited directories, most frecent first, then by tier and in
/// their order.
pub fn rank<K>(query: &str, candidates: Vec<Candidate<K>>) -> Vec<Found<K>> {
    if query.trim().is_empty() {
        let mut candidates: Vec<(usize, Candidate<K>)> =
            candidates.into_iter().enumerate().collect();
        candidates.sort_by_key(|(index, candidate)| {
            (
                candidate.recency.unwrap_or(usize::MAX),
                candidate.tier,
                *index,
            )
        });
        return candidates
            .into_iter()
            .map(|(_, candidate)| Found {
                key: candidate.key,
                matched: Vec::new(),
            })
            .collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buffer = Vec::new();
    let mut ranked: Vec<(u32, usize, usize, Found<K>, Tier)> = Vec::new();
    for (index, candidate) in candidates.into_iter().enumerate() {
        let mut matched = Vec::new();
        let text = Utf32Str::new(&candidate.text, &mut buffer);
        let Some(score) = pattern.indices(text, &mut matcher, &mut matched) else {
            continue;
        };
        matched.sort_unstable();
        matched.dedup();
        ranked.push((
            score + candidate.tier.bonus() + recency_bonus(candidate.recency),
            candidate.text.len(),
            index,
            Found {
                key: candidate.key,
                matched,
            },
            candidate.tier,
        ));
    }
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.4.cmp(&b.4))
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    ranked
        .into_iter()
        .map(|(_, _, _, found, _)| found)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(text: &str, tier: Tier) -> Candidate<String> {
        Candidate {
            key: text.to_string(),
            text: text.to_string(),
            tier,
            recency: None,
        }
    }

    fn visited(text: &str, tier: Tier, recency: usize) -> Candidate<String> {
        Candidate {
            recency: Some(recency),
            ..candidate(text, tier)
        }
    }

    fn keys(found: Vec<Found<String>>) -> Vec<String> {
        found.into_iter().map(|found| found.key).collect()
    }

    #[test]
    fn an_empty_query_lists_everything_by_tier_then_order() {
        let found = rank(
            "",
            vec![
                candidate("~/b", Tier::Found),
                candidate("~/a", Tier::Recent),
                candidate("~/c", Tier::Open),
                candidate("~/d", Tier::Found),
            ],
        );
        assert_eq!(keys(found), ["~/c", "~/a", "~/b", "~/d"]);
    }

    #[test]
    fn an_empty_query_lists_the_most_frecent_directories_first() {
        let found = rank(
            "",
            vec![
                candidate("~/c", Tier::Open),
                visited("~/a", Tier::Recent, 1),
                visited("~/b", Tier::Found, 0),
                candidate("~/d", Tier::Recent),
            ],
        );
        assert_eq!(keys(found), ["~/b", "~/a", "~/c", "~/d"]);
    }

    #[test]
    fn a_recent_visit_wins_a_tie() {
        let found = rank(
            "notes",
            vec![
                candidate("~/a/notes", Tier::Recent),
                visited("~/b/notes", Tier::Recent, 3),
            ],
        );
        assert_eq!(keys(found), ["~/b/notes", "~/a/notes"]);
    }

    #[test]
    fn open_work_wins_a_tie() {
        let found = rank(
            "mux",
            vec![
                candidate("~/dev/rust/agent-mux", Tier::Found),
                candidate("~/dev/rust/agent-mux", Tier::Open),
                candidate("~/notes", Tier::Open),
            ],
        );
        assert_eq!(found.len(), 2, "~/notes does not match");
        assert_eq!(found[0].matched, [17, 18, 19]);
        let mut open = rank(
            "mux",
            vec![
                Candidate {
                    key: "found",
                    text: "~/agent-mux".to_string(),
                    tier: Tier::Found,
                    recency: None,
                },
                Candidate {
                    key: "open",
                    text: "~/agent-mux".to_string(),
                    tier: Tier::Open,
                    recency: None,
                },
            ],
        );
        assert_eq!(open.remove(0).key, "open");
    }

    #[test]
    fn shorter_text_wins_an_equal_score() {
        let found = rank(
            "dots",
            vec![
                candidate("~/.dotfiles/scripts", Tier::Found),
                candidate("~/.dotfiles/scripts/sub", Tier::Found),
            ],
        );
        assert_eq!(
            keys(found),
            ["~/.dotfiles/scripts", "~/.dotfiles/scripts/sub"]
        );
    }
}
