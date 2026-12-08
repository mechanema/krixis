// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! GitHub names that the ingress compares or puts in a URL path: repositories and logins.
//!
//! The rules are those of `Repository` in `krixis-orchestrator` (issue #14), which the ingress
//! does not depend on: owners and logins are 1 to 39 ASCII letters, digits or `-`, with no `-` at
//! either end; a repository name is 1 to 100 ASCII letters, digits, `.`, `-` or `_`, and not `.` or
//! `..`. GitHub compares them without case, and so does the ingress.

use core::fmt;

use serde::{Deserialize, Deserializer};
use thiserror::Error;

/// The longest owner or user login that GitHub accepts.
const MAX_LOGIN: usize = 39;
/// The longest repository name that GitHub accepts.
const MAX_NAME: usize = 100;
/// The suffix of the login of a GitHub App's bot account.
const BOT_SUFFIX: &str = "[bot]";

/// A repository name or a login that the ingress refuses.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NameError {
    /// The value is not `owner/name`.
    #[error("a repository is written `owner/name`, got {0:?}")]
    Form(String),
    /// The owner is not a GitHub login.
    #[error("{0:?} is not a GitHub owner")]
    Owner(String),
    /// The name is not a repository name.
    #[error("{0:?} is not a repository name")]
    Name(String),
    /// The login is not a GitHub login, nor the login of an App's bot.
    #[error("{0:?} is not a GitHub login")]
    Login(String),
}

/// A repository on GitHub, checked so that it is safe in a URL path.
#[derive(Clone, PartialEq, Eq)]
pub struct Repository {
    owner: String,
    name: String,
}

impl Repository {
    /// The repository `name` of `owner`.
    ///
    /// # Errors
    ///
    /// Returns a [`NameError`] when the owner or the name is not one that GitHub accepts.
    pub fn new(owner: &str, name: &str) -> Result<Self, NameError> {
        if !is_user_login(owner) {
            return Err(NameError::Owner(owner.to_owned()));
        }
        let valid = !name.is_empty()
            && name.len() <= MAX_NAME
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
        if !valid {
            return Err(NameError::Name(name.to_owned()));
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    /// Reads `owner/name`.
    ///
    /// # Errors
    ///
    /// Returns a [`NameError`] when `value` is not `owner/name`, or either part is invalid.
    pub fn parse(value: &str) -> Result<Self, NameError> {
        let (owner, name) = value
            .split_once('/')
            .ok_or_else(|| NameError::Form(value.to_owned()))?;
        Self::new(owner, name)
    }

    /// The owner: a user or an organization.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The name of the repository, without its owner.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether `other` is the same repository, ignoring case as GitHub does.
    #[must_use]
    pub fn same_as(&self, other: &Self) -> bool {
        self.owner.eq_ignore_ascii_case(&other.owner) && self.name.eq_ignore_ascii_case(&other.name)
    }

    /// Whether `full_name`, as GitHub returns it, names this repository, ignoring case.
    #[must_use]
    pub fn is_named(&self, full_name: &str) -> bool {
        full_name.split_once('/').is_some_and(|(owner, name)| {
            self.owner.eq_ignore_ascii_case(owner) && self.name.eq_ignore_ascii_case(name)
        })
    }
}

impl fmt::Display for Repository {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.owner, self.name)
    }
}

impl fmt::Debug for Repository {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Repository({}/{})", self.owner, self.name)
    }
}

impl<'de> Deserialize<'de> for Repository {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// A login of a configuration list: a user, or the bot of a GitHub App (`<slug>[bot]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedLogin(String);

impl ListedLogin {
    /// Checks `value`.
    ///
    /// # Errors
    ///
    /// Returns [`NameError::Login`] when `value` is not a login, nor the login of a bot.
    pub fn new(value: &str) -> Result<Self, NameError> {
        let user = value.strip_suffix(BOT_SUFFIX).unwrap_or(value);
        if is_user_login(user) {
            Ok(Self(value.to_owned()))
        } else {
            Err(NameError::Login(value.to_owned()))
        }
    }

    /// Whether `login` is this login, ignoring case as GitHub does.
    #[must_use]
    pub fn matches(&self, login: &str) -> bool {
        self.0.eq_ignore_ascii_case(login)
    }
}

impl<'de> Deserialize<'de> for ListedLogin {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(&value).map_err(serde::de::Error::custom)
    }
}

/// Whether `login` is the login of a user or an organization, safe in a URL path: 1 to 39 ASCII
/// letters, digits or `-`, with no `-` at either end.
#[must_use]
pub fn is_user_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= MAX_LOGIN
        && !login.starts_with('-')
        && !login.ends_with('-')
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::{ListedLogin, NameError, Repository, is_user_login};

    #[test]
    fn a_repository_is_owner_and_name() {
        let repository = Repository::parse("Mechanema/Krixis").expect("should parse");

        assert_eq!(repository.owner(), "Mechanema");
        assert_eq!(repository.name(), "Krixis");
        assert_eq!(repository.to_string(), "Mechanema/Krixis");
        assert!(repository.same_as(&Repository::parse("mechanema/krixis").expect("valid")));
        assert!(repository.is_named("MECHANEMA/krixis"));
        assert!(!repository.is_named("mechanema/other"));
    }

    #[test]
    fn invalid_repositories_are_refused() {
        for value in [
            "krixis",
            "/krixis",
            "mechanema/",
            "-mechanema/krixis",
            "mechanema/..",
            "mechanema/a/b",
            "mechanema/kri xis",
            "mech_anema/krixis",
        ] {
            assert!(
                Repository::parse(value).is_err(),
                "{value:?} should be refused"
            );
        }
        assert_eq!(
            Repository::parse("krixis"),
            Err(NameError::Form("krixis".to_owned()))
        );
    }

    #[test]
    fn a_listed_login_is_a_user_or_a_bot_and_matches_without_case() {
        let bot = ListedLogin::new("krixis-factory[bot]").expect("should accept a bot");

        assert!(bot.matches("Krixis-Factory[bot]"));
        assert!(!bot.matches("krixis-factory"));
        assert!(ListedLogin::new("nlamirault").is_ok());
        for value in ["", "a b", "[bot]", "a/b", "-a", "x[bot][bot]"] {
            assert!(
                ListedLogin::new(value).is_err(),
                "{value:?} should be refused"
            );
        }
    }

    #[test]
    fn a_user_login_is_safe_in_a_path() {
        assert!(is_user_login("octo-cat"));
        assert!(!is_user_login("octo-cat[bot]"));
        assert!(!is_user_login("../x"));
        assert!(!is_user_login(&"a".repeat(40)));
    }
}
