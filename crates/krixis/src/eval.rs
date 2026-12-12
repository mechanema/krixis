// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The evaluation harness: `krixis replay --local` (issue #34, phase 4 of `docs/roadmap.md`).
//!
//! [`replay`] reads a reference set from a local directory ([`ReferenceSet`]), runs each case
//! through the local runner ([`run_local`](crate::local::run_local)), stops each run at the patch,
//! and builds a [`Report`].
//!
//! # What a case holds
//!
//! - A **reference** case is a reference issue: the issue text as an intent, the base of a Rust
//!   repository, the fix a human merged with its tests, and the expected verdict of each gate on
//!   that fix. The harness runs the recorded responses of the case through the local runner, and
//!   checks the fix with the final diff gate, on the patch that the sandbox agent writes for it.
//! - A **seeded** case is a seeded bad patch: a run whose Coder tries one bad change, and the
//!   expected verdict of each gate on that change. The harness records the layer that blocked it.
//!
//! # What local mode measures
//!
//! A local run uses [`ReplayClient`](krixis_agent::ReplayClient), the mock decider and the sandbox
//! agent in process, writes nothing to GitHub, and stops when the run enters `HardGates`. So:
//!
//! - **Measured:** the policy checks of the tool calls (the repository path, the forbidden paths of
//!   #11, `allowed_paths` and the command allowlist of #12), the final diff gate (#10), and the
//!   operational metrics of each run. The cost and the state of each run come from the run index,
//!   through [`IndexReader`]. A seeded case also names the [`Layer`] that stopped its change: a
//!   check of the tool calls, the sterile loop rule of the run (#19), or the final diff gate.
//! - **Not measured** ([`Measure::NotMeasured`], never 0): the format, lint, test and secret scan
//!   gates, which run after the patch; the decision gates, which the mock decider answers; the
//!   accepted share, since the patches come from recorded responses; the opened and merged shares
//!   and the cost per pull request, since no run opens a pull request.
//!
//! The secret scan would fail closed anyway on a machine where gitleaks and its configuration are
//! not installed as the sandbox image installs them, owned by root: a block for that reason is no
//! evidence of the gate, so the harness never counts one.

mod error;
mod fix;
mod index;
mod metrics;
mod observe;
mod replay;
mod report;
mod set;

pub use error::EvalError;
pub use index::IndexReader;
pub use metrics::{GateMetrics, Measure, Outcomes};
pub use observe::{
    AgentModel, DeciderUse, Denial, Layer, Observed, Operations, Provenance, Tokens, ToolErrors,
};
pub use replay::{REPORT_FILE, replay};
pub use report::{
    Disagreement, FixReport, Judgment, Report, RunReport, SetInfo, StopReport, Totals,
};
pub use set::{CASE_FILE, Case, CaseKind, Gate, ReferenceSet, SET_FILE, Upstream, Verdict};
