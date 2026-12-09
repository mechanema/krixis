-- SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
-- SPDX-License-Identifier: Apache-2.0
--
-- Migration number: 0001 	 2026-12-09T07:15:56.600Z
--
-- The run index (issue #74): one row per run, which the run's Durable Object writes on each state change. It is a
-- derived view: when it disagrees with the storage of the run, the storage wins (ADR-0001). The columns are the
-- fields of IndexRow in krixis-orchestrator (src/index.rs); src/index.rs of krixis-worker writes and reads them, and
-- a test keeps both in step. A change of the schema is a new migration, never an edit of this one.
--
-- STRICT, as the D1 documentation recommends: the Worker binds each number as a JavaScript number, which D1 writes
-- as REAL, and a STRICT INTEGER column stores it as an integer, or refuses it when it has a fraction.
CREATE TABLE run_index (
  -- The run: the key of the row.
  run_id TEXT NOT NULL PRIMARY KEY,
  -- The managed repository, `owner/name` in lowercase, or NULL when the intent names none.
  repository TEXT,
  -- The number of the issue of the run, or NULL when the intent names none.
  issue INTEGER,
  -- The name of the state in the specification, such as `HardGates`.
  state TEXT NOT NULL,
  -- The state as JSON, with the reason of an escalation or a close, such as {"escalated":"stuck"}.
  phase TEXT NOT NULL,
  -- 1 when the state is terminal (Delivered, Escalated, Closed), else 0.
  terminal INTEGER NOT NULL CHECK (terminal IN (0, 1)),
  -- When the run entered its state, in milliseconds since 1970-01-01 UTC.
  changed_at INTEGER NOT NULL,
  -- The cost that the run had spent then, in the unit of its budget.
  cost INTEGER NOT NULL,
  -- The number of state changes of the run then: a write replaces the row only with a higher revision.
  revision INTEGER NOT NULL
) STRICT;

-- The query of the stuck-run detector: the runs that are not terminal and quiet since a time.
CREATE INDEX run_index_quiet ON run_index (terminal, changed_at);
