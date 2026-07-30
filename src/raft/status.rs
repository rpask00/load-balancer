//! A plain summary of the cluster as seen by this node, for the TUI.

use super::{Raft, TypeConfig};
use crate::load_balancer::state::NodeId;
use openraft::async_runtime::WatchReceiver;
use openraft::{Instant, RaftMetrics, ServerState};
use std::time::Duration;

/// A member the leader hasn't heard from for this long is shown as
/// unreachable (about one election timeout).
pub const UNREACHABLE_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
pub struct ClusterStatus {
    pub node_id: NodeId,
    pub role: ServerState,
    pub term: u64,
    pub leader: Option<NodeId>,
    pub last_log_index: Option<u64>,
    pub last_applied: Option<u64>,
    pub members: Vec<MemberStatus>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemberStatus {
    pub id: NodeId,
    pub raft_addr: String,
    pub http_addr: String,
    /// Voters elect the leader and count towards the majority; learners only
    /// receive the log.
    pub voter: bool,
    /// Known on the leader only.
    pub replication: Replication,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replication {
    /// Not the leader: replication progress is unknown here.
    Unknown,
    /// This member is the leader itself.
    Leader,
    /// Has every entry the leader has.
    UpToDate,
    /// Missing this many entries.
    Behind(u64),
    /// No response for [`UNREACHABLE_AFTER`] or never.
    Unreachable,
}

impl ClusterStatus {
    pub fn of(raft: &Raft) -> Self {
        Self::from_metrics(&raft.metrics().borrow_watched())
    }

    pub fn from_metrics(m: &RaftMetrics<TypeConfig>) -> Self {
        let membership = m.membership_config.membership();
        let voters: Vec<NodeId> = membership.voter_ids().collect();
        let is_leader = m.state == ServerState::Leader;
        let last_log = m.last_log_index;

        let members = membership
            .nodes()
            .map(|(&id, node)| {
                let replication = if !is_leader {
                    Replication::Unknown
                } else if id == m.id {
                    Replication::Leader
                } else {
                    let matched = m
                        .replication
                        .as_ref()
                        .and_then(|r| r.get(&id).copied().flatten())
                        .map(|log_id| log_id.index);
                    let last_ack = m
                        .heartbeat
                        .as_ref()
                        .and_then(|h| h.get(&id).cloned().flatten())
                        .map(|at| at.elapsed());
                    replication_of(matched, last_log, last_ack)
                };

                MemberStatus {
                    id,
                    raft_addr: node.raft_addr.clone(),
                    http_addr: node.data.clone(),
                    voter: voters.contains(&id),
                    replication,
                }
            })
            .collect();

        ClusterStatus {
            node_id: m.id,
            role: m.state,
            term: m.current_term,
            leader: m.current_leader,
            last_log_index: last_log,
            last_applied: m.last_applied.map(|log_id| log_id.index),
            members,
        }
    }

    pub fn voters(&self) -> usize {
        self.members.iter().filter(|m| m.voter).count()
    }

    /// Voters the leader can currently reach (itself included). `None` when
    /// this node isn't the leader and can't tell.
    pub fn reachable_voters(&self) -> Option<usize> {
        if self.role != ServerState::Leader {
            return None;
        }
        Some(
            self.members
                .iter()
                .filter(|m| m.voter && m.replication != Replication::Unreachable)
                .count(),
        )
    }
}

fn replication_of(matched: Option<u64>, last_log: Option<u64>, last_ack: Option<Duration>) -> Replication {
    if last_ack.is_none_or(|elapsed| elapsed > UNREACHABLE_AFTER) {
        return Replication::Unreachable;
    }
    let behind = last_log.unwrap_or(0).saturating_sub(matched.unwrap_or(0));
    match (matched, behind) {
        (Some(_), 0) => Replication::UpToDate,
        (None, _) if last_log.is_none() => Replication::UpToDate,
        (None, _) => Replication::Behind(last_log.unwrap_or(0) + 1),
        (Some(_), n) => Replication::Behind(n),
    }
}

pub fn role_name(role: ServerState) -> &'static str {
    match role {
        ServerState::Leader => "Leader",
        ServerState::Follower => "Follower",
        ServerState::Candidate => "Candidate",
        ServerState::Learner => "Learner",
        ServerState::Shutdown => "Shutdown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECENT: Option<Duration> = Some(Duration::from_millis(100));

    #[test]
    fn replication_progress() {
        assert_eq!(replication_of(Some(10), Some(10), RECENT), Replication::UpToDate);
        assert_eq!(replication_of(Some(7), Some(10), RECENT), Replication::Behind(3));
        // Nothing replicated yet: index 0..=10 are missing.
        assert_eq!(replication_of(None, Some(10), RECENT), Replication::Behind(11));
        assert_eq!(replication_of(None, None, RECENT), Replication::UpToDate);
    }

    #[test]
    fn silent_members_are_unreachable() {
        assert_eq!(replication_of(Some(10), Some(10), None), Replication::Unreachable);
        let stale = Some(UNREACHABLE_AFTER + Duration::from_millis(1));
        assert_eq!(replication_of(Some(10), Some(10), stale), Replication::Unreachable);
    }
}
