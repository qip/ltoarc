//! Retention: which of a job's sessions have outlived its policy. Sessions expire in whole
//! chains, a full session together with the incremental and differential ones that build on
//! it, so no remaining session depends on an expired one. Append-only sessions stand alone,
//! each its own chain.
//!
//! Only a chain with a complete session counts as a backup kept: a partial full session (the
//! tape set ran out, a crash) holds part of the sources, and must not push out the last chain
//! that holds all of them. An incremental session after it completes the chain, since it saves
//! whatever the chain lacks. The newest chain with a complete session never expires, nor does
//! anything newer.

use ltoarc_catalog::SessionRow;

#[derive(Debug, Clone, Copy, Default)]
pub struct Policy {
    /// Keep this many of the newest chains with a complete session, and the partial ones
    /// among them.
    pub keep_fulls: Option<usize>,
    /// Keep chains with a session started in the last this many seconds.
    pub keep_secs: Option<i64>,
}

/// A job's sessions (oldest first) grouped into chains.
pub fn chains(sessions: &[SessionRow]) -> Vec<Vec<&SessionRow>> {
    let mut out: Vec<Vec<&SessionRow>> = Vec::new();
    for s in sessions {
        if s.level != "full" && s.level != "append" {
            // It builds on everything since the last full session, append-only sessions of a
            // job that changed its level included.
            if let Some(i) = out.iter().rposition(|c| c[0].level != "append") {
                let after: Vec<&SessionRow> = out.drain(i + 1..).flatten().collect();
                out[i].extend(after);
                out[i].push(s);
                continue;
            }
        }
        out.push(vec![s]);
    }
    out
}

/// Whether the chain holds all of the job's sources as they were at some time.
fn complete(chain: &[&SessionRow]) -> bool {
    chain.iter().any(|s| s.status == "complete")
}

/// Sessions the policy expires (ids), given the job's live sessions oldest first. A chain
/// expires when every rule given says so; with no rule, nothing expires.
pub fn expired(sessions: &[SessionRow], policy: Policy, now: i64) -> Vec<i64> {
    if policy.keep_fulls.is_none() && policy.keep_secs.is_none() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // Complete chains newer than the one looked at. Both rules keep whatever is newer than
    // what they keep, so what expires is always the oldest chains.
    let mut newer = 0;
    for chain in chains(sessions).iter().rev() {
        let newest = chain.iter().map(|s| s.started).max().unwrap_or(0);
        let by_count = policy.keep_fulls.is_none_or(|k| newer >= k);
        let by_age = policy.keep_secs.is_none_or(|k| newest < now - k);
        // Until a complete chain is passed, this one may be all there is.
        if newer > 0 && by_count && by_age {
            out.extend(chain.iter().rev().map(|s| s.id));
        }
        newer += usize::from(complete(chain));
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: i64, level: &str, started: i64) -> SessionRow {
        SessionRow { id, level: level.into(), started, status: "complete".into(), ..Default::default() }
    }

    fn partial(id: i64, level: &str, started: i64) -> SessionRow {
        SessionRow { status: "partial".into(), ..s(id, level, started) }
    }

    fn fulls(n: usize) -> Policy {
        Policy { keep_fulls: Some(n), keep_secs: None }
    }

    fn secs(n: i64) -> Policy {
        Policy { keep_fulls: None, keep_secs: Some(n) }
    }

    #[test]
    fn whole_chains_expire() {
        let day = 86400;
        let all = vec![
            s(1, "full", 0),
            s(2, "incremental", day),
            s(3, "differential", 2 * day),
            s(4, "full", 10 * day),
            s(5, "incremental", 11 * day),
            s(6, "full", 20 * day),
        ];
        assert_eq!(chains(&all).len(), 3);
        assert_eq!(expired(&all, Policy { keep_fulls: Some(2), keep_secs: None }, 21 * day), [1, 2, 3]);
        assert_eq!(expired(&all, Policy { keep_fulls: Some(1), keep_secs: None }, 21 * day), [1, 2, 3, 4, 5]);
        // The second chain's newest session is 10 days old: kept by a 15-day rule.
        assert_eq!(expired(&all, Policy { keep_fulls: None, keep_secs: Some(15 * day) }, 21 * day), [1, 2, 3]);
        assert_eq!(expired(&all, Policy { keep_fulls: Some(1), keep_secs: Some(15 * day) }, 21 * day), [1, 2, 3]);
        // The newest chain stays whatever the rules.
        assert_eq!(expired(&all, Policy { keep_fulls: Some(0), keep_secs: Some(0) }, 21 * day), [1, 2, 3, 4, 5]);
        assert!(expired(&all, Policy::default(), 21 * day).is_empty());
        let app = vec![s(1, "append", 0), s(2, "append", day), s(3, "append", 2 * day)];
        assert_eq!(expired(&app, Policy { keep_fulls: None, keep_secs: Some(day) }, 3 * day), [1, 2]);
    }

    /// A full session that ran out of cartridges does not take the place of the last chain
    /// that holds everything.
    #[test]
    fn partial_fulls_do_not_count() {
        let all = vec![s(1, "full", 0), s(2, "incremental", 1), partial(3, "full", 10)];
        assert!(expired(&all, fulls(1), 11).is_empty());
        assert!(expired(&all, fulls(0), 11).is_empty());
        // By age alone too: the newest complete chain stays, and what is newer.
        assert!(expired(&all, secs(1), 1000).is_empty());
        // Several partial ones in a row, newer than the last complete chain: all kept.
        let all = vec![s(1, "full", 0), s(2, "full", 10), partial(3, "full", 20), partial(4, "full", 30)];
        assert_eq!(expired(&all, fulls(1), 31), [1]);
        // Nothing but partial ones: they are all there is.
        let all = vec![partial(1, "full", 0), partial(2, "full", 10), partial(3, "incremental", 11)];
        assert!(expired(&all, Policy { keep_fulls: Some(1), keep_secs: Some(1) }, 1000).is_empty());
    }

    /// The incremental session that follows a partial full one saves what it lacks, so the
    /// chain then counts, and the older one may go.
    #[test]
    fn an_incremental_session_completes_a_partial_full() {
        let mut all = vec![s(1, "full", 0), partial(2, "full", 10), partial(3, "incremental", 11)];
        assert!(expired(&all, fulls(1), 20).is_empty());
        all.push(s(4, "incremental", 12));
        assert_eq!(expired(&all, fulls(1), 20), [1]);
        // One more cut short after it changes nothing: the chain has been complete.
        all.push(partial(5, "incremental", 13));
        assert_eq!(expired(&all, fulls(1), 20), [1]);
    }

    /// Partial chains go with the complete ones around them: kept among those kept, expired
    /// once older than the oldest of them.
    #[test]
    fn partial_chains_between_complete_ones() {
        let all = vec![
            partial(1, "full", 0),
            s(2, "full", 10),
            partial(3, "full", 20),
            s(4, "full", 30),
            partial(5, "full", 40),
        ];
        assert_eq!(expired(&all, fulls(1), 41), [1, 2, 3]);
        assert_eq!(expired(&all, fulls(2), 41), [1]);
        // Fewer complete chains than asked for: nothing has been replaced yet.
        assert!(expired(&all, fulls(3), 41).is_empty());
        assert_eq!(expired(&all, secs(15), 41), [1, 2, 3]);
        assert_eq!(expired(&all, secs(25), 41), [1, 2]);
        assert_eq!(expired(&all, Policy { keep_fulls: Some(1), keep_secs: Some(25) }, 41), [1, 2]);
    }

    /// Append-only sessions each hold files of their own: partial ones do not count either,
    /// and the newest complete one stays.
    #[test]
    fn partial_append_sessions() {
        let all = vec![s(1, "append", 0), partial(2, "append", 10), s(3, "append", 20), partial(4, "append", 30)];
        assert_eq!(expired(&all, fulls(1), 31), [1, 2]);
        assert!(expired(&all, fulls(2), 31).is_empty());
        assert_eq!(expired(&all, secs(5), 1000), [1, 2]);
    }

    /// A job that ran append-only for a while: the next incremental session builds on the
    /// full one before that and on the append-only ones between, so they stay together.
    #[test]
    fn incremental_after_append_joins_the_full_chain() {
        let all = vec![s(1, "full", 0), s(2, "append", 10), s(3, "incremental", 20), s(4, "append", 30)];
        assert_eq!(chains(&all).iter().map(|c| c.iter().map(|s| s.id).collect()).collect::<Vec<Vec<i64>>>(), [vec![1, 2, 3], vec![4]]);
        assert!(expired(&all[..3], fulls(1), 31).is_empty());
    }
}
