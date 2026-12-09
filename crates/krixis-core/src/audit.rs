// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The transition record: the stored state change of a run, `transition_record.json` in section 8
//! of the specification.
//!
//! The audit trail of a run is its decision records and its transition records, in one hash chain
//! (issue #17). Each record carries `prev_hash`, the hash of the record before it in the chain;
//! the first record of a run has none. `krixis-orchestrator` builds the chain in the commit that
//! applies the event, and writes each record once, under `audit/<run_id>/`.
//!
//! A transition record holds identifiers, states and numbers only: no prompt, no model reply, no
//! code and no free text. The audit trail outlives the run artifacts, and R2 bucket locks keep it
//! from being deleted (section 10, "Audit Trail and Retention").

use alloc::string::String;

use serde::{Deserialize, Serialize};

use crate::id::{EventId, RunId};
use crate::run::{EventKind, Phase};
use crate::units::{Cost, Timestamp};

/// The stored state change of a run: one per change, in the commit that changes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionRecord {
    /// The run identifier.
    pub run_id: RunId,
    /// The revision of the run after the change: its number of state changes so far, from 1.
    pub revision: u64,
    /// The state before the change, or `None` for the first change of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Phase>,
    /// The state after the change.
    pub to: Phase,
    /// The id of the event that changed the state.
    pub event: EventId,
    /// The kind of that event.
    pub event_kind: EventKind,
    /// The `seq` of the decision record that the event carried, for a `DecisionMade`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<u64>,
    /// What the run had spent after the change, in the unit of its budget.
    pub cost: Cost,
    /// When the state changed, from the clock of the loop.
    pub changed_at: Timestamp,
    /// The hash of the previous record of the run's audit trail, or `None` for the first record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_hash: Option<String>,
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned as _;
    use alloc::collections::BTreeSet;
    use alloc::string::String;

    use similar_asserts::assert_eq;

    use super::TransitionRecord;
    use crate::id::{EventId, RunId};
    use crate::run::{ActivePhase, EventKind, Phase};
    use crate::units::{Cost, Timestamp};

    /// The specification, whose section 8 holds the field table of `transition_record.json`.
    const SPECIFICATION: &str = include_str!("../../../docs/specification.md");

    fn section_8_fields() -> BTreeSet<String> {
        SPECIFICATION
            .lines()
            .skip_while(|line| *line != "### `transition_record.json`")
            .skip(1)
            .skip_while(|line| !line.starts_with('|'))
            .take_while(|line| line.starts_with('|'))
            // The header row and the separator row name no field.
            .skip(2)
            .filter_map(|row| row.split('|').nth(1))
            .map(|cell| cell.trim().trim_matches('`').to_owned())
            .collect()
    }

    fn record() -> TransitionRecord {
        TransitionRecord {
            run_id: RunId::new("krixis-octo-repo-7-1").expect("the run id should be valid"),
            revision: 3,
            from: Some(Phase::Active(ActivePhase::Planning)),
            to: Phase::Active(ActivePhase::PlanGate),
            event: EventId::new("command-4-0"),
            event_kind: EventKind::DecisionMade,
            decision: Some(2),
            cost: Cost(120),
            changed_at: Timestamp(1_700_000_000_000),
            prev_hash: Some("f00d".to_owned()),
        }
    }

    #[test]
    fn a_stored_record_has_the_fields_of_section_8_and_round_trips() {
        let original = record();

        let json = serde_json::to_value(&original).expect("a transition record should serialize");
        let fields: BTreeSet<String> = json
            .as_object()
            .expect("a transition record should serialize as a JSON object")
            .keys()
            .cloned()
            .collect();
        let parsed: TransitionRecord =
            serde_json::from_value(json).expect("a transition record should parse back");

        assert_eq!(fields, section_8_fields());
        assert_eq!(parsed, original);
    }

    #[test]
    fn the_first_record_of_a_run_has_no_previous_state_and_no_previous_hash() {
        let first = TransitionRecord {
            revision: 1,
            from: None,
            to: Phase::Active(ActivePhase::Triage),
            event_kind: EventKind::IntentReceived,
            decision: None,
            prev_hash: None,
            ..record()
        };

        let json = serde_json::to_value(&first).expect("a transition record should serialize");

        for field in ["from", "decision", "prev_hash"] {
            assert!(json.get(field).is_none(), "{field} should be left out");
        }
        assert_eq!(json["to"], serde_json::json!({"active": "triage"}));
        assert_eq!(json["event_kind"], "intent_received");
    }
}
