// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The settings of the ingress: its own copy of `managed_repositories`, the static allow-list, the
//! static maintainer list and the logins of the factory, read from the `KRIXIS_INGRESS_SETTINGS`
//! variable as JSON text, as `krixis-worker` reads `KRIXIS_RUN_SETTINGS`.
//!
//! Every list fails closed: an empty `managed_repositories` drops every trigger, an empty
//! allow-list grants nothing, and an empty maintainer list makes no maintainer. The logins of the
//! factory are required: without them, step 5 cannot deny the factory, so the settings are invalid.
//! An unknown field fails the settings too, so that a misspelt list is not silently empty.

use krixis_core::run::KillSwitch;
use serde::Deserialize;
use thiserror::Error;

use crate::names::{ListedLogin, Repository};

/// The variable that holds the settings, as JSON text.
pub const SETTINGS_VAR: &str = "KRIXIS_INGRESS_SETTINGS";
/// The variable of the kill switch, read as `krixis-worker` reads it, until issue #16 decides where
/// it lives.
pub const KILL_SWITCH_VAR: &str = "KRIXIS_KILL_SWITCH";

/// The settings of the ingress.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngressSettings {
    /// The repositories whose triggers the ingress keeps, as `owner/name`, compared without case.
    /// It must equal `managed_repositories` of `krixis-worker`.
    #[serde(default)]
    pub managed_repositories: Vec<Repository>,
    /// The logins that may start a run whatever their role: rule 1 of "Who may start a run".
    #[serde(default)]
    pub allow_list: Vec<ListedLogin>,
    /// The logins that may resume a run as a maintainer, whatever their role.
    #[serde(default)]
    pub maintainers: Vec<ListedLogin>,
    /// The logins of the factory: the bot of its GitHub App (`<slug>[bot]`), and any account it
    /// acts as. Their events are denied at step 5.
    pub factory_logins: Vec<ListedLogin>,
}

/// Settings that the ingress refuses. It then denies every delivery.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SettingsError {
    /// The variable is not set.
    #[error("the variable {SETTINGS_VAR} is not set")]
    Missing,
    /// The JSON is not the settings.
    #[error("{SETTINGS_VAR} is invalid: {0}")]
    Invalid(String),
    /// No login of the factory: step 5 cannot run.
    #[error("{SETTINGS_VAR} names no login in factory_logins: the factory could trigger itself")]
    NoFactory,
}

impl IngressSettings {
    /// Reads the settings from their JSON text.
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] when the text is not the settings, or names no login of the
    /// factory.
    pub fn parse(text: &str) -> Result<Self, SettingsError> {
        let settings: Self = serde_json::from_str(text)
            .map_err(|error| SettingsError::Invalid(error.to_string()))?;
        if settings.factory_logins.is_empty() {
            return Err(SettingsError::NoFactory);
        }
        Ok(settings)
    }

    /// Whether `repository` is a managed repository, ignoring case.
    #[must_use]
    pub fn manages(&self, repository: &Repository) -> bool {
        self.managed_repositories
            .iter()
            .any(|managed| managed.same_as(repository))
    }

    /// Whether `login` is the factory.
    #[must_use]
    pub fn is_factory(&self, login: &str) -> bool {
        listed(&self.factory_logins, login)
    }

    /// Whether `login` is on the static allow-list.
    #[must_use]
    pub fn allows(&self, login: &str) -> bool {
        listed(&self.allow_list, login)
    }

    /// Whether `login` is on the static maintainer list.
    #[must_use]
    pub fn is_maintainer(&self, login: &str) -> bool {
        listed(&self.maintainers, login)
    }
}

fn listed(list: &[ListedLogin], login: &str) -> bool {
    list.iter().any(|listed| listed.matches(login))
}

/// The kill switch, from the value of its variable. It fails closed: only `off` lets triggers in.
#[must_use]
pub fn kill_switch(value: Option<&str>) -> KillSwitch {
    match value {
        Some("off") => KillSwitch::Off,
        _ => KillSwitch::On,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use krixis_core::run::KillSwitch;
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{IngressSettings, SettingsError, kill_switch};
    use crate::names::Repository;

    /// Settings that manage `mechanema/krixis`, allow `alice`, list `mona` as a maintainer, and
    /// name the factory's bot.
    pub(crate) fn settings() -> IngressSettings {
        IngressSettings::parse(
            &json!({
                "managed_repositories": ["mechanema/krixis"],
                "allow_list": ["alice", "helper[bot]"],
                "maintainers": ["mona"],
                "factory_logins": ["krixis-factory[bot]"],
            })
            .to_string(),
        )
        .expect("should be valid settings")
    }

    #[test]
    fn the_lists_compare_logins_and_repositories_without_case() {
        let settings = settings();

        assert!(settings.manages(&Repository::parse("Mechanema/KRIXIS").expect("valid")));
        assert!(!settings.manages(&Repository::parse("mechanema/other").expect("valid")));
        assert!(settings.allows("ALICE"));
        assert!(!settings.allows("bob"));
        assert!(settings.is_maintainer("Mona"));
        assert!(settings.is_factory("Krixis-Factory[bot]"));
        assert!(!settings.is_factory("krixis-factory"));
    }

    #[test]
    fn missing_lists_are_empty_and_grant_nothing() {
        let settings = IngressSettings::parse(r#"{"factory_logins": ["krixis-factory[bot]"]}"#)
            .expect("valid");

        assert!(settings.managed_repositories.is_empty());
        assert!(!settings.allows("alice"));
        assert!(!settings.is_maintainer("alice"));
    }

    #[test]
    fn settings_without_the_factory_or_with_a_typo_are_refused() {
        assert_eq!(
            IngressSettings::parse(r#"{"factory_logins": []}"#),
            Err(SettingsError::NoFactory)
        );
        assert!(matches!(
            IngressSettings::parse(r#"{"allow_list": ["alice"]}"#),
            Err(SettingsError::Invalid(_))
        ));
        assert!(matches!(
            IngressSettings::parse(
                r#"{"factory_logins": ["krixis-factory[bot]"], "allowlist": ["alice"]}"#
            ),
            Err(SettingsError::Invalid(_))
        ));
        assert!(matches!(
            IngressSettings::parse(
                r#"{"factory_logins": ["krixis-factory[bot]"], "managed_repositories": ["krixis"]}"#
            ),
            Err(SettingsError::Invalid(_))
        ));
    }

    #[test]
    fn only_off_turns_the_kill_switch_off() {
        assert_eq!(kill_switch(Some("off")), KillSwitch::Off);
        for value in [None, Some(""), Some("on"), Some("OFF"), Some("false")] {
            assert_eq!(kill_switch(value), KillSwitch::On, "{value:?}");
        }
    }
}
