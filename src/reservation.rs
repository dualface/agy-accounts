//! In-memory 5h quota reservations held by the daemon between `agyc` launches
//! and the next covering quota refresh, plus handover snapshot types.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::model::ModelGroup;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Reservation {
    pub id: u64,
    pub account: u32,
    pub group: ModelGroup,
    pub amount_pct: f64,
    pub created_unix_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    #[serde(default)]
    pub committed: bool,
}

#[cfg(any(test, target_os = "linux"))]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReservationBookSnap {
    #[serde(default)]
    pub next_id: u64,
    #[serde(default)]
    pub reservations: Vec<Reservation>,
}

#[derive(Debug, Default)]
pub struct ReservationBook {
    next_id: u64,
    reservations: Vec<Reservation>,
}

impl ReservationBook {
    /// Snapshot for live handover: omits transient uncommitted reservations
    /// that are not yet bound to any instance connection (their in-flight
    /// `Acquire` RPC ends on `exec`, so the client retries cleanly).
    #[cfg(any(test, target_os = "linux"))]
    pub fn snapshot_for_handover(&self) -> ReservationBookSnap {
        ReservationBookSnap {
            next_id: self.next_id,
            reservations: self
                .reservations
                .iter()
                .filter(|r| r.committed || r.instance_id.is_some())
                .cloned()
                .collect(),
        }
    }

    #[cfg(any(test, target_os = "linux"))]
    pub fn restore(snap: ReservationBookSnap) -> Self {
        let max_id = snap.reservations.iter().map(|r| r.id).max().unwrap_or(0);
        Self {
            next_id: snap.next_id.max(max_id),
            reservations: snap.reservations,
        }
    }

    /// Capture the set of already-committed reservation IDs for `account` at
    /// the start of a usage poll. Uncommitted reservations (not yet launched)
    /// and reservations created during the poll are excluded so they cannot be
    /// cleared by a snapshot taken before those tasks started.
    pub fn committed_ids(&self, account: u32) -> HashSet<u64> {
        self.reservations
            .iter()
            .filter(|r| r.account == account && r.committed)
            .map(|r| r.id)
            .collect()
    }

    pub fn reserved_pct(&self, account: u32, group: ModelGroup) -> f64 {
        self.reservations
            .iter()
            .filter(|r| r.account == account && r.group == group)
            .map(|r| r.amount_pct)
            .sum()
    }

    pub fn reserve(
        &mut self,
        account: u32,
        group: ModelGroup,
        amount_pct: f64,
        created_unix_ms: i64,
    ) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.reservations.push(Reservation {
            id,
            account,
            group,
            amount_pct,
            created_unix_ms,
            instance_id: None,
            committed: false,
        });
        id
    }

    pub fn bind_instance(&mut self, id: u64, instance_id: u64) -> bool {
        if let Some(r) = self.reservations.iter_mut().find(|r| r.id == id) {
            r.instance_id = Some(instance_id);
            return true;
        }
        false
    }

    pub fn commit_for_instance(&mut self, instance_id: u64, id: u64) -> bool {
        if let Some(r) = self
            .reservations
            .iter_mut()
            .find(|r| r.id == id && r.instance_id == Some(instance_id))
        {
            r.committed = true;
            return true;
        }
        false
    }

    pub fn release(&mut self, id: u64) -> bool {
        let before = self.reservations.len();
        self.reservations.retain(|r| r.id != id);
        self.reservations.len() != before
    }

    pub fn release_for_instance(&mut self, instance_id: u64, id: u64) -> bool {
        let before = self.reservations.len();
        self.reservations
            .retain(|r| !(r.id == id && r.instance_id == Some(instance_id)));
        self.reservations.len() != before
    }

    pub fn release_uncommitted_for_instance(&mut self, instance_id: u64) -> usize {
        let before = self.reservations.len();
        self.reservations
            .retain(|r| !(r.instance_id == Some(instance_id) && !r.committed));
        before - self.reservations.len()
    }

    /// Clear reservations for `account` in `covered_groups` that were already
    /// committed when the poll began (`committed_at_start`).
    pub fn clear_covered(
        &mut self,
        account: u32,
        covered_groups: &[ModelGroup],
        committed_at_start: &HashSet<u64>,
    ) -> usize {
        let before = self.reservations.len();
        self.reservations.retain(|r| {
            !(r.account == account
                && covered_groups.contains(&r.group)
                && committed_at_start.contains(&r.id))
        });
        before - self.reservations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reservations.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.reservations.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_clearing_and_instance_scoping() {
        let mut book = ReservationBook::default();
        let r1 = book.reserve(1, ModelGroup::Gemini, 10.0, 1000);
        let r2 = book.reserve(1, ModelGroup::ThirdParty, 10.0, 1001);
        let r_uncommitted = book.reserve(1, ModelGroup::Gemini, 10.0, 1002);
        book.bind_instance(r1, 10);
        book.bind_instance(r2, 11);
        book.bind_instance(r_uncommitted, 13);
        assert!(!book.commit_for_instance(99, r1));
        assert!(book.commit_for_instance(10, r1));
        assert!(book.commit_for_instance(11, r2));

        // Poll starts while r1 & r2 are committed and r_uncommitted is not yet launched.
        let committed_at_start = book.committed_ids(1);
        assert!(committed_at_start.contains(&r1));
        assert!(committed_at_start.contains(&r2));
        assert!(!committed_at_start.contains(&r_uncommitted));

        // During poll: r_uncommitted commits, and a new r3 is created & committed.
        assert!(book.commit_for_instance(13, r_uncommitted));
        let r3 = book.reserve(1, ModelGroup::Gemini, 10.0, 2000);
        book.bind_instance(r3, 12);
        book.commit_for_instance(12, r3);

        // Only Gemini covered: clears r1, keeps r_uncommitted, r3, and uncovered r2.
        let cleared = book.clear_covered(1, &[ModelGroup::Gemini], &committed_at_start);
        assert_eq!(cleared, 1);
        assert!((book.reserved_pct(1, ModelGroup::Gemini) - 20.0).abs() < 1e-9);
        assert!((book.reserved_pct(1, ModelGroup::ThirdParty) - 10.0).abs() < 1e-9);

        // Uncommitted disconnect vs committed disconnect.
        let r4 = book.reserve(1, ModelGroup::ThirdParty, 10.0, 2001);
        book.bind_instance(r4, 14);
        assert_eq!(book.release_uncommitted_for_instance(14), 1);
        assert_eq!(book.release_uncommitted_for_instance(12), 0);

        // Duplicate/wrong-instance release is a safe no-op.
        assert!(!book.release_for_instance(14, r4));
        assert!(!book.release_for_instance(99, r3));
        assert!(book.release_for_instance(12, r3));
        assert_eq!(book.len(), 2);
    }

    #[test]
    fn handover_snapshot_excludes_unbound_uncommitted_and_advances_next_id() {
        let mut book = ReservationBook::default();
        let r1 = book.reserve(2, ModelGroup::Gemini, 10.0, 5000);
        book.bind_instance(r1, 42);
        book.commit_for_instance(42, r1);
        let r2 = book.reserve(2, ModelGroup::Gemini, 10.0, 5001);
        book.bind_instance(r2, 43); // bound but uncommitted -> preserved with its conn
        let _r_orphan = book.reserve(2, ModelGroup::Gemini, 10.0, 5002); // unbound -> excluded

        let snap = book.snapshot_for_handover();
        assert_eq!(snap.reservations.len(), 2);
        let json = serde_json::to_vec(&snap).unwrap();
        let mut restored = ReservationBook::restore(serde_json::from_slice(&json).unwrap());
        assert_eq!(restored.len(), 2);
        assert!((restored.reserved_pct(2, ModelGroup::Gemini) - 20.0).abs() < 1e-9);
        let r_next = restored.reserve(2, ModelGroup::Gemini, 10.0, 6000);
        assert!(r_next > _r_orphan);
    }
}
