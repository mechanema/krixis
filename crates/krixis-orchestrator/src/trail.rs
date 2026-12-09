// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The audit trail of a run (issue #17): its decision records and its transition records, in one
//! hash chain, under `audit/<run_id>/` (section 8 of the specification, "R2 Layout", and section
//! 10, "Audit Trail and Retention").
//!
//! - The loop builds the chain in the commit that applies the event (ADR-0001). The commit stores
//!   each new record in the outbox of the trail, and the new head of the chain: the number of
//!   records and the hash of the last one. A replay of the event finds its id applied, and builds
//!   nothing.
//! - After the commit, the loop appends each record of the outbox to the [`AuditTrail`], then
//!   removes it from the outbox. A key is written once: an append that finds the same bytes is a
//!   retry and succeeds, and an append that finds other bytes is a [`TrailError::Conflict`].
//! - The body of a record is the canonical JSON of RFC 8785, as `krixis-decider` writes it for its
//!   cache key. Its `prev_hash` is the SHA-256 hash, in lower-case hexadecimal, of the stored body
//!   of the record before it. The first record of a run has no `prev_hash`.
//! - [`verify`] walks the stored records of a run from the first, and checks the walk against the
//!   head of the chain that the run's storage keeps. A `seq` with no record is a gap that the rule
//!   accepts: each attempt of a decision gate reserves its `seq` before it calls the Decision Model,
//!   and an attempt that a crash cuts leaves no record.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use krixis_core::audit::TransitionRecord;
use krixis_core::decision::DecisionRecord;
use krixis_core::id::RunId;
use krixis_decider::{CanonicalJsonError, to_canonical_json};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::layout;

/// The digits of a hash in lower-case hexadecimal.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// The head of the chain of a run: how many records it has, and the hash of the last one. The
/// run's storage keeps it, and the verifier checks the stored records against it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChainHead {
    /// The number of records in the chain.
    pub length: u64,
    /// The hash of the last record, or `None` before the first.
    pub hash: Option<String>,
}

/// A record of the outbox of the trail: built in a commit, not yet appended.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrailEntry {
    /// Its key, under `audit/<run_id>/`.
    pub key: String,
    /// Its body: canonical JSON.
    pub body: String,
}

/// A record as the trail stores it: the bytes under its key, which the verifier reads back.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoredRecord {
    /// Its key.
    pub key: String,
    /// The bytes stored under the key.
    pub body: Vec<u8>,
}

/// The audit trail of the runs: the `audit/` prefix of the R2 bucket in the run's Durable Object,
/// a directory in the local runner, [`MemoryTrail`] in the tests.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of the R2 binding are not Send, and both hosts \
              await on one thread"
)]
pub trait AuditTrail {
    /// Writes `body` under `key`, once. A key that holds the same bytes is a retry: nothing is
    /// written, and the append succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`TrailError::Conflict`] when the key holds other bytes, and
    /// [`TrailError::Backend`] when the store fails.
    async fn append(&self, key: &str, body: &[u8]) -> Result<(), TrailError>;

    /// Every record of the trail of `run`, in the order of their keys.
    ///
    /// # Errors
    ///
    /// Returns [`TrailError::Backend`] when the store fails.
    async fn list(&self, run: &RunId) -> Result<Vec<StoredRecord>, TrailError>;
}

/// An audit trail that failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrailError {
    /// The key holds another record. A retry cannot fix it: an operator looks into it.
    #[error("the audit trail holds another record under {key}")]
    Conflict {
        /// The key.
        key: String,
    },
    /// The store failed. A later append may succeed.
    #[error("the audit trail failed: {0}")]
    Backend(String),
}

/// An [`AuditTrail`] in memory, for the tests.
#[derive(Debug, Default)]
pub struct MemoryTrail {
    records: RefCell<BTreeMap<String, Vec<u8>>>,
}

impl MemoryTrail {
    /// An empty trail.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every key, in order.
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        self.records.borrow().keys().cloned().collect()
    }

    /// The bytes under `key`, if any.
    #[must_use]
    pub fn body(&self, key: &str) -> Option<Vec<u8>> {
        self.records.borrow().get(key).cloned()
    }

    /// Replaces the bytes under `key`, or removes the key with `None`: what a bucket lock forbids,
    /// for the tests of [`verify`].
    pub fn tamper(&self, key: &str, body: Option<Vec<u8>>) {
        let mut records = self.records.borrow_mut();
        match body {
            Some(body) => records.insert(key.to_owned(), body),
            None => records.remove(key),
        };
    }
}

impl AuditTrail for MemoryTrail {
    async fn append(&self, key: &str, body: &[u8]) -> Result<(), TrailError> {
        let mut records = self.records.borrow_mut();
        match records.get(key) {
            Some(stored) if stored.as_slice() == body => Ok(()),
            Some(_) => Err(TrailError::Conflict {
                key: key.to_owned(),
            }),
            None => {
                records.insert(key.to_owned(), body.to_vec());
                Ok(())
            }
        }
    }

    async fn list(&self, run: &RunId) -> Result<Vec<StoredRecord>, TrailError> {
        let prefix = layout::audit(run);
        Ok(self
            .records
            .borrow()
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, body)| StoredRecord {
                key: key.clone(),
                body: body.clone(),
            })
            .collect())
    }
}

/// The SHA-256 hash of `body`, in lower-case hexadecimal.
#[must_use]
pub fn hash(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    let mut hash = String::with_capacity(64);
    for byte in digest.as_slice() {
        hash.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hash.push(char::from(HEX_DIGITS[usize::from(byte & 0xf)]));
    }
    hash
}

/// The records that one commit adds to the chain of its run.
#[derive(Debug)]
pub(crate) struct Chain {
    head: ChainHead,
    appended: Vec<TrailEntry>,
}

impl Chain {
    /// The chain after `head`.
    pub(crate) const fn new(head: ChainHead) -> Self {
        Self {
            head,
            appended: Vec::new(),
        }
    }

    /// Adds a decision record, with the hash of the record before it.
    pub(crate) fn decision(&mut self, record: &DecisionRecord) -> Result<(), CanonicalJsonError> {
        let mut record = record.clone();
        record.prev_hash.clone_from(&self.head.hash);
        let key = layout::decision(&record.run_id, record.seq, record.gate());
        self.push(key, &record)
    }

    /// Adds a transition record, with the hash of the record before it.
    pub(crate) fn transition(
        &mut self,
        mut record: TransitionRecord,
    ) -> Result<(), CanonicalJsonError> {
        record.prev_hash.clone_from(&self.head.hash);
        let key = layout::transition(&record.run_id, record.revision);
        self.push(key, &record)
    }

    fn push(&mut self, key: String, record: &impl Serialize) -> Result<(), CanonicalJsonError> {
        let body = to_canonical_json(record)?;
        self.head = ChainHead {
            length: self.head.length.saturating_add(1),
            hash: Some(hash(body.as_bytes())),
        };
        self.appended.push(TrailEntry { key, body });
        Ok(())
    }

    /// The new head, and the records to append, in order. `None` when the commit adds none.
    pub(crate) fn into_parts(self) -> Option<(ChainHead, Vec<TrailEntry>)> {
        (!self.appended.is_empty()).then_some((self.head, self.appended))
    }
}

/// A defect that [`verify`] found in the trail of a run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Finding {
    /// The key is not a record key of the run, or its body is not a record.
    Unreadable {
        /// The key.
        key: String,
    },
    /// The record names another key than its own: it was moved, or two records were swapped.
    Misplaced {
        /// The key.
        key: String,
    },
    /// The record names a previous record that the trail does not hold: the previous record was
    /// changed or removed.
    BrokenLink {
        /// The key of the record whose link is broken.
        key: String,
    },
    /// Two records name the same previous record, or two records are first: the chain forks.
    Fork {
        /// The key of the previous record, or `None` for two first records.
        previous: Option<String>,
        /// The keys of the records that follow it.
        keys: Vec<String>,
    },
    /// The record is not reached from the first record of the run.
    Unlinked {
        /// The key.
        key: String,
    },
    /// The record breaks the order of the run: a `seq` that does not grow, or a revision that is
    /// not the next one.
    OutOfOrder {
        /// The key.
        key: String,
    },
    /// The transition names a decision record that does not come just before it.
    DecisionMismatch {
        /// The key of the transition record.
        key: String,
    },
    /// The chain that the walk reaches is not the chain that the run's storage holds: records were
    /// removed from its end, added to it, or its last record was changed.
    HeadMismatch {
        /// The head that the run's storage holds.
        expected: ChainHead,
        /// The head that the walk reached.
        found: ChainHead,
    },
}

/// What [`verify`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verification {
    /// The head of the chain that the walk reached.
    pub head: ChainHead,
    /// The `seq` with no decision record, below the last one. The rule accepts them.
    pub gaps: Vec<u64>,
    /// The defects, in the order they were found. None when the trail is intact.
    pub findings: Vec<Finding>,
}

impl Verification {
    /// Whether the trail is intact: no finding. A gap is no finding.
    #[must_use]
    pub fn is_intact(&self) -> bool {
        self.findings.is_empty()
    }
}

/// A record that parses.
struct Parsed<'a> {
    key: &'a str,
    hash: String,
    prev: Option<String>,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Decision {
        seq: u64,
    },
    Transition {
        revision: u64,
        decision: Option<u64>,
    },
}

/// Walks the trail of `run` from its first record, and checks it.
///
/// It hashes the stored bytes of each record, never a record parsed and written again. It finds
/// the first record, the one with no `prev_hash`, and follows the links. It reports a record that
/// does not parse, sits under another key, links to a record the trail does not hold, forks the
/// chain or is not reached; a decision `seq` that does not grow; a transition revision that is not
/// the next one, from 1; and, given `anchor`, the head that the run's storage holds, a walk that
/// ends elsewhere. A gap of `seq` is accepted.
#[must_use]
pub fn verify(run: &RunId, records: &[StoredRecord], anchor: Option<&ChainHead>) -> Verification {
    let mut findings = Vec::new();
    let mut parsed = Vec::new();
    for record in records {
        match parse(run, record) {
            Ok(record) => parsed.push(record),
            Err(finding) => findings.push(finding),
        }
    }
    parsed.sort_by(|left, right| left.key.cmp(right.key));

    let by_hash: BTreeMap<&str, usize> = parsed
        .iter()
        .enumerate()
        .map(|(index, record)| (record.hash.as_str(), index))
        .collect();
    let mut successors: BTreeMap<Option<&str>, Vec<usize>> = BTreeMap::new();
    let mut broken = BTreeSet::new();
    for (index, record) in parsed.iter().enumerate() {
        match record.prev.as_deref() {
            Some(prev) if !by_hash.contains_key(prev) => {
                findings.push(Finding::BrokenLink {
                    key: record.key.to_owned(),
                });
                broken.insert(index);
            }
            prev => successors.entry(prev).or_default().push(index),
        }
    }
    for (prev, next) in &successors {
        if next.len() > 1 {
            findings.push(Finding::Fork {
                previous: prev
                    .and_then(|prev| by_hash.get(prev))
                    .map(|&index| parsed[index].key.to_owned()),
                keys: next
                    .iter()
                    .map(|&index| parsed[index].key.to_owned())
                    .collect(),
            });
        }
    }

    // The walk follows the first successor, by key, of each record.
    let mut walk = Vec::new();
    let mut reached = BTreeSet::new();
    let mut current: Option<&str> = None;
    while let Some(&next) = successors.get(&current).and_then(|next| next.first()) {
        if !reached.insert(next) {
            break;
        }
        walk.push(next);
        current = Some(parsed[next].hash.as_str());
    }
    for (index, record) in parsed.iter().enumerate() {
        if !reached.contains(&index) && !broken.contains(&index) {
            findings.push(Finding::Unlinked {
                key: record.key.to_owned(),
            });
        }
    }

    let mut seqs = BTreeSet::new();
    let mut last_seq = 0;
    let mut next_revision = 1;
    let mut previous: Option<Kind> = None;
    for &index in &walk {
        let record = &parsed[index];
        match record.kind {
            Kind::Decision { seq } => {
                if seq <= last_seq {
                    findings.push(Finding::OutOfOrder {
                        key: record.key.to_owned(),
                    });
                }
                last_seq = last_seq.max(seq);
                seqs.insert(seq);
            }
            Kind::Transition { revision, decision } => {
                if revision != next_revision {
                    findings.push(Finding::OutOfOrder {
                        key: record.key.to_owned(),
                    });
                }
                next_revision = revision.saturating_add(1);
                let follows = match (decision, previous) {
                    (None, _) => true,
                    (Some(seq), Some(Kind::Decision { seq: before })) => seq == before,
                    (Some(_), _) => false,
                };
                if !follows {
                    findings.push(Finding::DecisionMismatch {
                        key: record.key.to_owned(),
                    });
                }
            }
        }
        previous = Some(record.kind);
    }
    let gaps = (1..last_seq).filter(|seq| !seqs.contains(seq)).collect();

    let head = ChainHead {
        length: u64::try_from(walk.len()).unwrap_or(u64::MAX),
        hash: walk.last().map(|&index| parsed[index].hash.clone()),
    };
    if let Some(anchor) = anchor
        && *anchor != head
    {
        findings.push(Finding::HeadMismatch {
            expected: anchor.clone(),
            found: head.clone(),
        });
    }
    Verification {
        head,
        gaps,
        findings,
    }
}

/// Parses one stored record of `run`, and checks that its key is the key of its content.
fn parse<'a>(run: &RunId, record: &'a StoredRecord) -> Result<Parsed<'a>, Finding> {
    let key = record.key.as_str();
    let unreadable = || Finding::Unreadable {
        key: key.to_owned(),
    };
    let misplaced = || Finding::Misplaced {
        key: key.to_owned(),
    };
    let rest = key
        .strip_prefix(&layout::audit(run))
        .ok_or_else(unreadable)?;
    let hash = hash(&record.body);
    if rest.starts_with(layout::DECISIONS) {
        let decision: DecisionRecord =
            serde_json::from_slice(&record.body).map_err(|_| unreadable())?;
        if decision.run_id != *run || layout::decision(run, decision.seq, decision.gate()) != key {
            return Err(misplaced());
        }
        Ok(Parsed {
            key,
            hash,
            prev: decision.prev_hash,
            kind: Kind::Decision { seq: decision.seq },
        })
    } else if rest.starts_with(layout::TRANSITIONS) {
        let transition: TransitionRecord =
            serde_json::from_slice(&record.body).map_err(|_| unreadable())?;
        if transition.run_id != *run || layout::transition(run, transition.revision) != key {
            return Err(misplaced());
        }
        Ok(Parsed {
            key,
            hash,
            prev: transition.prev_hash,
            kind: Kind::Transition {
                revision: transition.revision,
                decision: transition.decision,
            },
        })
    } else {
        Err(unreadable())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use krixis_core::audit::TransitionRecord;
    use krixis_core::decision::{DecisionRecord, ProviderRef, RubricRef, RubricVersion, Verdict};
    use krixis_core::gate::{Gate, PlanOutcome};
    use krixis_core::id::{EventId, RunId};
    use krixis_core::run::{ActivePhase, EventKind, Phase};
    use krixis_core::units::{Cost, Timestamp};
    use similar_asserts::assert_eq;

    use super::{
        AuditTrail as _, Chain, ChainHead, Finding, MemoryTrail, StoredRecord, TrailError, hash,
        verify,
    };
    use crate::layout;

    fn run() -> RunId {
        RunId::new("krixis-audit-test").expect("the run id should be valid")
    }

    fn decision(seq: u64) -> DecisionRecord {
        DecisionRecord {
            run_id: run(),
            seq,
            rubric: RubricRef {
                id: "plan".to_owned(),
                version: RubricVersion::try_from(1).expect("1 should be a rubric version"),
            },
            provider: ProviderRef::new("mock", "mock", "1"),
            cache_key: "c0ffee".to_owned(),
            answers: Vec::new(),
            verdict: Verdict::Plan(PlanOutcome::Revise),
            prev_hash: None,
            decided_at: Timestamp(1_000),
        }
    }

    fn transition(revision: u64, decision: Option<u64>) -> TransitionRecord {
        TransitionRecord {
            run_id: run(),
            revision,
            from: (revision > 1).then_some(Phase::Active(ActivePhase::Triage)),
            to: Phase::Active(ActivePhase::Planning),
            event: EventId::new(format!("event-{revision}")),
            event_kind: if decision.is_some() {
                EventKind::DecisionMade
            } else {
                EventKind::IntentReceived
            },
            decision,
            cost: Cost(10),
            changed_at: Timestamp(1_700_000_000_000),
            prev_hash: None,
        }
    }

    /// A trail of a run: transition 1, decision 2 (seq 1 is a gap), transition 2, decision 3.
    fn trail() -> (MemoryTrail, ChainHead) {
        let mut chain = Chain::new(ChainHead::default());
        chain
            .transition(transition(1, None))
            .expect("the record should chain");
        chain
            .decision(&decision(2))
            .expect("the record should chain");
        chain
            .transition(transition(2, Some(2)))
            .expect("the record should chain");
        chain
            .decision(&decision(3))
            .expect("the record should chain");
        let (head, entries) = chain.into_parts().expect("the chain should grow");
        let trail = MemoryTrail::new();
        for entry in entries {
            pollster::block_on(trail.append(&entry.key, entry.body.as_bytes()))
                .expect("the append should succeed");
        }
        (trail, head)
    }

    fn records(trail: &MemoryTrail) -> Vec<StoredRecord> {
        pollster::block_on(trail.list(&run())).expect("the trail should list")
    }

    #[test]
    fn an_intact_trail_verifies_and_its_gaps_are_accepted() {
        let (trail, head) = trail();

        let verification = verify(&run(), &records(&trail), Some(&head));

        assert_eq!(verification.findings, Vec::new());
        assert_eq!(verification.gaps, [1]);
        assert_eq!(verification.head, head);
        assert_eq!(head.length, 4);
    }

    #[test]
    fn each_record_links_to_the_stored_bytes_of_the_one_before() {
        let (trail, _) = trail();
        let first = trail
            .body(&layout::transition(&run(), 1))
            .expect("the first record should be stored");
        let second: DecisionRecord = serde_json::from_slice(
            &trail
                .body(&layout::decision(&run(), 2, Gate::Plan))
                .expect("the second record should be stored"),
        )
        .expect("the second record should parse");

        assert_eq!(second.prev_hash, Some(hash(&first)));
        assert!(
            !String::from_utf8_lossy(&first).contains("prev_hash"),
            "the first record has no prev_hash"
        );
    }

    #[test]
    fn a_changed_record_breaks_the_link_of_the_next() {
        let (trail, head) = trail();
        let key = layout::transition(&run(), 1);
        let changed = String::from_utf8(trail.body(&key).expect("stored"))
            .expect("utf-8")
            .replace("\"cost\":10", "\"cost\":11");
        trail.tamper(&key, Some(changed.into_bytes()));

        let verification = verify(&run(), &records(&trail), Some(&head));

        assert_eq!(
            verification.findings.first(),
            Some(&Finding::BrokenLink {
                key: layout::decision(&run(), 2, Gate::Plan)
            })
        );
        assert!(!verification.is_intact());
    }

    #[test]
    fn a_changed_last_record_or_a_removed_tail_misses_the_anchored_head() {
        for tamper in [Some(Vec::from(&b"{}"[..])), None] {
            let (trail, head) = trail();
            let last = layout::decision(&run(), 3, Gate::Plan);
            trail.tamper(&last, tamper.clone());

            let verification = verify(&run(), &records(&trail), Some(&head));

            assert!(
                verification
                    .findings
                    .iter()
                    .any(|finding| matches!(finding, Finding::HeadMismatch { .. })),
                "{tamper:?}: {:?}",
                verification.findings
            );
        }
    }

    #[test]
    fn a_removed_record_in_the_middle_breaks_the_chain() {
        let (trail, head) = trail();
        trail.tamper(&layout::decision(&run(), 2, Gate::Plan), None);

        let verification = verify(&run(), &records(&trail), Some(&head));

        assert!(verification.findings.contains(&Finding::BrokenLink {
            key: layout::transition(&run(), 2)
        }));
    }

    #[test]
    fn two_swapped_records_are_misplaced() {
        let (trail, head) = trail();
        let second = layout::decision(&run(), 2, Gate::Plan);
        let fourth = layout::decision(&run(), 3, Gate::Plan);
        let (left, right) = (trail.body(&second), trail.body(&fourth));
        trail.tamper(&second, right);
        trail.tamper(&fourth, left);

        let verification = verify(&run(), &records(&trail), Some(&head));

        assert!(
            verification
                .findings
                .contains(&Finding::Misplaced { key: second })
        );
        assert!(
            verification
                .findings
                .contains(&Finding::Misplaced { key: fourth })
        );
    }

    #[test]
    fn a_second_record_after_the_same_record_forks_the_chain() {
        let (trail, head) = trail();
        let mut chain = Chain::new(ChainHead {
            length: 1,
            hash: Some(hash(
                &trail
                    .body(&layout::transition(&run(), 1))
                    .expect("the first record should be stored"),
            )),
        });
        chain
            .decision(&decision(9))
            .expect("the record should chain");
        let (_, entries) = chain.into_parts().expect("the chain should grow");
        for entry in entries {
            pollster::block_on(trail.append(&entry.key, entry.body.as_bytes()))
                .expect("the append should succeed");
        }

        let verification = verify(&run(), &records(&trail), Some(&head));

        assert!(
            verification.findings.iter().any(|finding| matches!(
                finding,
                Finding::Fork { previous: Some(previous), .. } if *previous == layout::transition(&run(), 1)
            )),
            "{:?}",
            verification.findings
        );
    }

    #[test]
    fn a_transition_that_skips_a_revision_is_out_of_order() {
        let mut chain = Chain::new(ChainHead::default());
        chain
            .transition(transition(1, None))
            .expect("the record should chain");
        chain
            .transition(transition(3, None))
            .expect("the record should chain");
        let (head, entries) = chain.into_parts().expect("the chain should grow");
        let records: Vec<StoredRecord> = entries
            .into_iter()
            .map(|entry| StoredRecord {
                key: entry.key,
                body: entry.body.into_bytes(),
            })
            .collect();

        let verification = verify(&run(), &records, Some(&head));

        assert_eq!(
            verification.findings,
            [Finding::OutOfOrder {
                key: layout::transition(&run(), 3)
            }]
        );
    }

    #[test]
    fn an_append_of_the_same_bytes_is_a_retry_and_of_other_bytes_a_conflict() {
        let trail = MemoryTrail::new();
        let key = layout::transition(&run(), 1);

        let first = pollster::block_on(trail.append(&key, b"a"));
        let retry = pollster::block_on(trail.append(&key, b"a"));
        let other = pollster::block_on(trail.append(&key, b"b"));

        assert_eq!(first, Ok(()));
        assert_eq!(retry, Ok(()));
        assert_eq!(other, Err(TrailError::Conflict { key: key.clone() }));
        assert_eq!(trail.body(&key), Some(Vec::from(&b"a"[..])));
    }
}
