//! Choice of the databases removed to bring the cache under its size cap.

/// A template or a read copy that cleanup may remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub name: String,
    pub size_bytes: i64,
    /// Seconds since its last use.
    pub idle_seconds: i64,
    /// Connections open on it.
    pub connections: i64,
}

/// Candidates in the order they are removed: the least recently used first. A database with an
/// open connection, or used less than `min_age_seconds` ago, is never part of it.
pub(crate) fn eviction_order(candidates: Vec<Candidate>, min_age_seconds: i64) -> Vec<Candidate> {
    let mut eligible: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| candidate.connections == 0 && candidate.idle_seconds >= min_age_seconds)
        .collect();
    eligible.sort_by(|left, right| {
        right
            .idle_seconds
            .cmp(&left.idle_seconds)
            .then_with(|| right.size_bytes.cmp(&left.size_bytes))
            .then_with(|| left.name.cmp(&right.name))
    });
    eligible
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(name: &str, idle_seconds: i64, connections: i64) -> Candidate {
        Candidate {
            name: name.to_owned(),
            size_bytes: 10,
            idle_seconds,
            connections,
        }
    }

    fn names(order: &[Candidate]) -> Vec<&str> {
        order
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect()
    }

    #[test]
    fn the_least_recently_used_goes_first() {
        let order = eviction_order(
            vec![
                candidate("recent", 7_200, 0),
                candidate("oldest", 90_000, 0),
                candidate("older", 20_000, 0),
            ],
            3_600,
        );
        assert_eq!(names(&order), ["oldest", "older", "recent"]);
    }

    #[test]
    fn a_connected_database_is_never_chosen() {
        let order = eviction_order(
            vec![
                candidate("connected", 90_000, 1),
                candidate("idle", 7_200, 0),
            ],
            3_600,
        );
        assert_eq!(names(&order), ["idle"]);
    }

    #[test]
    fn a_database_used_within_the_minimum_age_is_never_chosen() {
        let order = eviction_order(
            vec![candidate("fresh", 120, 0), candidate("edge", 3_600, 0)],
            3_600,
        );
        assert_eq!(names(&order), ["edge"]);
    }
}
