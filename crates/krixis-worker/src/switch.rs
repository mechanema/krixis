// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The global kill switch (issue #16), as the run's Durable Object reads it.
//!
//! The switch is one key, [`KillSwitch::KEY`], of one Workers KV namespace, bound as
//! [`KillSwitch::BINDING`] in this Worker and in `krixis-ingress`: both bindings name the same
//! namespace, so the ingress and every run read one source of truth. An operator turns it on with
//! `wrangler kv key put`, at runtime, with no deploy (`docs/how-to/shut-off-the-factory.md`).
//!
//! It fails closed: only the exact value `off` lets a run call ([`KillSwitch::from_stored`]). A
//! missing key, any other value, a missing binding and a failed read all count as on. A failed
//! read also logs an alert: one JSON line at error level, with the field `alert` set to
//! [`KillSwitch::UNREADABLE_ALERT`], as the alert of the daily write cap (see `cap.rs`).
//!
//! The read takes the default cache of Workers KV (60 seconds), and a change takes up to 60
//! seconds or more to reach every location: a run sees a change within about two minutes.

use krixis_core::run::KillSwitch;
use krixis_orchestrator::{KillSwitchSource, SwitchError};
use worker::{Env, KvStore, console_error};

/// The kill switch of the run's Durable Object: the key [`KillSwitch::KEY`] of the KV namespace
/// bound as [`KillSwitch::BINDING`].
pub struct KvSwitch {
    store: Result<KvStore, String>,
}

impl KvSwitch {
    /// The switch of `env`. A missing binding is an error at each read: the switch counts as on.
    pub fn from_env(env: &Env) -> Self {
        Self {
            store: env.kv(KillSwitch::BINDING).map_err(|error| {
                format!("the KV binding {} is missing: {error}", KillSwitch::BINDING)
            }),
        }
    }
}

impl KillSwitchSource for KvSwitch {
    async fn read(&self) -> Result<KillSwitch, SwitchError> {
        let value = match &self.store {
            Ok(store) => store
                .get(KillSwitch::KEY)
                .text()
                .await
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.clone()),
        };
        match value {
            Ok(value) => Ok(KillSwitch::from_stored(value.as_deref())),
            Err(error) => {
                console_error!("{}", unreadable_alert(&error));
                Err(SwitchError(error))
            }
        }
    }
}

/// The alert of a kill switch that cannot be read: one JSON line, which Workers Logs indexes by
/// its fields.
pub fn unreadable_alert(error: &str) -> serde_json::Value {
    serde_json::json!({
        "alert": KillSwitch::UNREADABLE_ALERT,
        "message": "the kill switch cannot be read: it counts as on",
        "error": error,
    })
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::unreadable_alert;

    #[test]
    fn the_alert_of_an_unreadable_switch_is_one_json_line_with_its_name() {
        let line = unreadable_alert("the KV binding KILL_SWITCH is missing");

        assert_eq!(line["alert"], "krixis.kill_switch.unreadable");
        assert_eq!(line["error"], "the KV binding KILL_SWITCH is missing");
        assert!(!line.to_string().contains('\n'), "one line");
    }

    #[test]
    fn the_shut_off_procedure_names_every_secret_of_both_workers() {
        let how_to = include_str!("../../../docs/how-to/shut-off-the-factory.md");
        let configs = [
            include_str!("../wrangler.jsonc"),
            include_str!("../../krixis-ingress/wrangler.jsonc"),
        ];

        let secrets: Vec<&str> = configs
            .iter()
            .flat_map(|wrangler| {
                let line = wrangler
                    .lines()
                    .find(|line| line.trim_start().starts_with("\"required\": ["))
                    .expect("wrangler.jsonc should list its required secrets");
                line.split('"')
                    .skip(3)
                    .step_by(2)
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>()
            })
            .collect();

        assert_eq!(secrets.len(), 4, "{secrets:?}");
        for secret in secrets {
            assert!(
                how_to.contains(&format!("`{secret}`")),
                "docs/how-to/shut-off-the-factory.md should name the secret {secret}"
            );
        }
    }

    #[test]
    fn both_workers_bind_the_kill_switch_namespace_and_set_no_variable_for_it() {
        let configs = [
            ("krixis-worker", include_str!("../wrangler.jsonc")),
            (
                "krixis-ingress",
                include_str!("../../krixis-ingress/wrangler.jsonc"),
            ),
        ];

        assert!(
            configs[0]
                .1
                .contains("\"observability\": {\n    \"enabled\": true\n  }"),
            "krixis-worker should keep Workers Logs on: its alerts are log lines"
        );
        for (name, wrangler) in configs {
            assert!(
                wrangler.contains("\"binding\": \"KILL_SWITCH\""),
                "{name} should bind the KV namespace KILL_SWITCH"
            );
            assert!(
                !wrangler.contains("\"KRIXIS_KILL_SWITCH\""),
                "{name} should not set the old variable KRIXIS_KILL_SWITCH"
            );
        }
    }
}
