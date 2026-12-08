// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Step 6 of "Triggers and Authorization": who may start a run, and who may resume one
//! (ADR-0003).
//!
//! **Start.** Any one rule grants access, in this order:
//!
//! 1. the static allow-list of logins;
//! 2. the role of the sender on the repository, read from `role_name` of
//!    `GET /repos/{owner}/{repo}/collaborators/{username}/permission`, never from `permission`,
//!    which maps the Maintain role to `write` and the Triage role to `read`. Triage, Write, Maintain
//!    and Admin pass. Read, the Moderate role and custom roles are denied.
//!
//! A sender of type `Bot` or `Organization` passes only through the allow-list, and so does any
//! sender on a repository that an organization does not own: a repository of a personal account
//! has no Triage role, and its `role_name` values are not confirmed. No GitHub call is made then.
//!
//! **Resume.** A maintainer is on the static maintainer list, or has the Maintain or Admin role.
//! The requester may resume too, but the ingress cannot tell who the requester of a run is until a
//! comment finds its run, which is open: see [`ResumeDecision`].
//!
//! The `role_name` strings of the base roles are not confirmed by GitHub's documentation, which
//! shows only `admin` (ADR-0003, follow-up 1): the check accepts exactly `triage`, `write`,
//! `maintain` and `admin`, the lowercase names of the legacy `permission` values, and denies any
//! other string.

use krixis_core::intake::{AuthorizedBy, Role};

use crate::event::{AccountKind, Origin};
use crate::names::{Repository, is_user_login};
use crate::settings::IngressSettings;

/// What GitHub answered about the role of a login on a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleReply {
    /// The `role_name` of the reply, exactly as GitHub wrote it.
    RoleName(String),
    /// GitHub answered `404`: the login is not a collaborator, or not a user.
    NotCollaborator,
}

/// A role lookup that did not answer. Its message holds no token, no JWT and no key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LookupError {
    /// The role lookup App is not configured: its client ID or its key is missing or invalid.
    #[error("the role lookup App is not configured: {0}")]
    NotConfigured(String),
    /// GitHub did not answer: no reply, another status, a reply that cannot be read, or a token
    /// that reaches more than asked.
    #[error("{0}")]
    Failed(String),
}

/// Reads the role of a login on a repository, through the role lookup App.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and the Worker \
              awaits on one thread"
)]
pub trait RoleLookup {
    /// The role of `login` on `repository`.
    ///
    /// # Errors
    ///
    /// Returns a [`LookupError`] when GitHub cannot answer: the trigger is denied.
    async fn role(&self, repository: &Repository, login: &str) -> Result<RoleReply, LookupError>;
}

/// The outcome of the start rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartDecision {
    /// The sender may start a run.
    Allowed(AuthorizedBy),
    /// The sender may not.
    Denied(Denial),
}

/// The outcome of the resume rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeDecision {
    /// The author of the comment is a maintainer: on the static list, or with this role.
    Maintainer(Option<Role>),
    /// The author is not a maintainer. Only the requester of the run could resume it then, and the
    /// ingress does not know the run of a comment.
    NotMaintainer(Denial),
}

/// Why a sender is denied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denial {
    /// A bot or an organization, or an account of an unknown type, that no list names.
    NotAPerson(AccountKind),
    /// A repository that no organization owns: only the static lists apply.
    PersonalRepository,
    /// A login that the ingress will not put in a URL path.
    InvalidLogin,
    /// GitHub answered that the login is not a collaborator.
    NotCollaborator,
    /// A role that does not grant the right: Read, Moderate, a custom role, or any other string.
    Role(String),
    /// The factory's own GitHub App or bot account: step 5.
    Factory,
}

impl core::fmt::Display for Denial {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotAPerson(kind) => {
                write!(
                    formatter,
                    "a sender of type {kind:?} passes only through a static list"
                )
            }
            Self::PersonalRepository => formatter.write_str(
                "the repository belongs to a personal account: only the static lists apply",
            ),
            Self::InvalidLogin => formatter.write_str("the login is not a GitHub login"),
            Self::NotCollaborator => formatter.write_str("the sender is not a collaborator"),
            Self::Role(role) => write!(formatter, "the role {role:?} does not grant the right"),
            Self::Factory => formatter.write_str("the sender is the factory itself"),
        }
    }
}

/// The base role that `role_name` names, if it is one of the roles that may start a run.
#[must_use]
pub fn start_role(role_name: &str) -> Option<Role> {
    match role_name {
        "triage" => Some(Role::Triage),
        "write" => Some(Role::Write),
        "maintain" => Some(Role::Maintain),
        "admin" => Some(Role::Admin),
        _ => None,
    }
}

/// Whether the sender of `origin` may start a run.
///
/// # Errors
///
/// Returns a [`LookupError`] when the role lookup fails: the trigger is denied.
pub async fn authorize_start<R: RoleLookup>(
    settings: &IngressSettings,
    origin: &Origin,
    roles: &R,
) -> Result<StartDecision, LookupError> {
    if settings.allows(&origin.sender.login) {
        return Ok(StartDecision::Allowed(AuthorizedBy::AllowList));
    }
    let role_name = match role_of(origin, roles).await? {
        Ok(role_name) => role_name,
        Err(denial) => return Ok(StartDecision::Denied(denial)),
    };
    Ok(match start_role(&role_name) {
        Some(role) => StartDecision::Allowed(AuthorizedBy::RepositoryRole { role }),
        None => StartDecision::Denied(Denial::Role(role_name)),
    })
}

/// Whether the author of a comment, the sender of `origin`, is a maintainer.
///
/// # Errors
///
/// Returns a [`LookupError`] when the role lookup fails: the comment is not delivered.
pub async fn authorize_resume<R: RoleLookup>(
    settings: &IngressSettings,
    origin: &Origin,
    roles: &R,
) -> Result<ResumeDecision, LookupError> {
    if settings.is_maintainer(&origin.sender.login) {
        return Ok(ResumeDecision::Maintainer(None));
    }
    let role_name = match role_of(origin, roles).await? {
        Ok(role_name) => role_name,
        Err(denial) => return Ok(ResumeDecision::NotMaintainer(denial)),
    };
    Ok(match start_role(&role_name) {
        Some(role @ (Role::Maintain | Role::Admin)) => ResumeDecision::Maintainer(Some(role)),
        _ => ResumeDecision::NotMaintainer(Denial::Role(role_name)),
    })
}

/// The `role_name` of the sender, or why it is not read: the rules that need no GitHub call come
/// first.
async fn role_of<R: RoleLookup>(
    origin: &Origin,
    roles: &R,
) -> Result<Result<String, Denial>, LookupError> {
    if origin.sender.kind != AccountKind::User {
        return Ok(Err(Denial::NotAPerson(origin.sender.kind)));
    }
    if origin.owner_kind != AccountKind::Organization {
        return Ok(Err(Denial::PersonalRepository));
    }
    if !is_user_login(&origin.sender.login) {
        return Ok(Err(Denial::InvalidLogin));
    }
    Ok(
        match roles.role(&origin.repository, &origin.sender.login).await? {
            RoleReply::RoleName(role_name) => Ok(role_name),
            RoleReply::NotCollaborator => Err(Denial::NotCollaborator),
        },
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use core::cell::RefCell;

    use krixis_core::intake::{AuthorizedBy, Role};
    use similar_asserts::assert_eq;

    use super::{
        Denial, LookupError, ResumeDecision, RoleLookup, RoleReply, StartDecision,
        authorize_resume, authorize_start,
    };
    use crate::event::{Account, AccountKind, Origin};
    use crate::names::Repository;
    use crate::settings::tests::settings;

    /// Answers every lookup with one reply, and keeps the logins it was asked about.
    pub(crate) struct FakeRoles {
        reply: Result<RoleReply, LookupError>,
        pub(crate) asked: RefCell<Vec<String>>,
    }

    impl FakeRoles {
        pub(crate) fn answering(reply: Result<RoleReply, LookupError>) -> Self {
            Self {
                reply,
                asked: RefCell::new(Vec::new()),
            }
        }

        pub(crate) fn role(role_name: &str) -> Self {
            Self::answering(Ok(RoleReply::RoleName(role_name.to_owned())))
        }
    }

    impl RoleLookup for FakeRoles {
        async fn role(
            &self,
            _repository: &Repository,
            login: &str,
        ) -> Result<RoleReply, LookupError> {
            self.asked.borrow_mut().push(login.to_owned());
            self.reply.clone()
        }
    }

    pub(crate) fn origin(login: &str, kind: AccountKind, owner_kind: AccountKind) -> Origin {
        Origin {
            repository: Repository::parse("mechanema/krixis").expect("valid"),
            owner_kind,
            sender: Account {
                login: login.to_owned(),
                kind,
            },
        }
    }

    fn start(origin: &Origin, roles: &FakeRoles) -> Result<StartDecision, LookupError> {
        pollster::block_on(authorize_start(&settings(), origin, roles))
    }

    fn resume(origin: &Origin, roles: &FakeRoles) -> Result<ResumeDecision, LookupError> {
        pollster::block_on(authorize_resume(&settings(), origin, roles))
    }

    #[test]
    fn the_allow_list_grants_without_a_github_call() {
        let roles = FakeRoles::role("read");

        let decision = start(
            &origin("Alice", AccountKind::User, AccountKind::Organization),
            &roles,
        );

        assert_eq!(
            decision,
            Ok(StartDecision::Allowed(AuthorizedBy::AllowList))
        );
        assert!(roles.asked.borrow().is_empty(), "no lookup");
    }

    #[test]
    fn each_role_name_is_read_as_github_writes_it() {
        for (role_name, expected) in [
            ("triage", Some(Role::Triage)),
            ("write", Some(Role::Write)),
            ("maintain", Some(Role::Maintain)),
            ("admin", Some(Role::Admin)),
            ("read", None),
            ("none", None),
            ("moderate", None),
            ("security-reviewer", None),
            ("Admin", None),
            ("", None),
        ] {
            let roles = FakeRoles::role(role_name);

            let decision = start(
                &origin("bob", AccountKind::User, AccountKind::Organization),
                &roles,
            );

            let wanted = match expected {
                Some(role) => StartDecision::Allowed(AuthorizedBy::RepositoryRole { role }),
                None => StartDecision::Denied(Denial::Role(role_name.to_owned())),
            };
            assert_eq!(decision, Ok(wanted), "role_name {role_name:?}");
            assert_eq!(*roles.asked.borrow(), ["bob"]);
        }
    }

    #[test]
    fn a_bot_or_an_organization_passes_only_through_the_allow_list() {
        for kind in [
            AccountKind::Bot,
            AccountKind::Organization,
            AccountKind::Other,
        ] {
            let roles = FakeRoles::role("admin");

            let decision = start(&origin("bob", kind, AccountKind::Organization), &roles);

            assert_eq!(
                decision,
                Ok(StartDecision::Denied(Denial::NotAPerson(kind)))
            );
            assert!(roles.asked.borrow().is_empty(), "no lookup for {kind:?}");
        }
        let roles = FakeRoles::role("admin");
        assert_eq!(
            start(
                &origin("helper[bot]", AccountKind::Bot, AccountKind::Organization),
                &roles
            ),
            Ok(StartDecision::Allowed(AuthorizedBy::AllowList)),
            "a listed bot passes"
        );
    }

    #[test]
    fn a_personal_repository_relies_on_the_allow_list() {
        let roles = FakeRoles::role("admin");

        let decision = start(&origin("bob", AccountKind::User, AccountKind::User), &roles);

        assert_eq!(
            decision,
            Ok(StartDecision::Denied(Denial::PersonalRepository))
        );
        assert!(roles.asked.borrow().is_empty());
    }

    #[test]
    fn a_non_collaborator_is_denied_and_a_failed_lookup_is_an_error() {
        let not_collaborator = FakeRoles::answering(Ok(RoleReply::NotCollaborator));
        let failing =
            FakeRoles::answering(Err(LookupError::Failed("GitHub answered HTTP 502".into())));
        let sender = origin("bob", AccountKind::User, AccountKind::Organization);

        assert_eq!(
            start(&sender, &not_collaborator),
            Ok(StartDecision::Denied(Denial::NotCollaborator))
        );
        assert_eq!(
            start(&sender, &failing),
            Err(LookupError::Failed("GitHub answered HTTP 502".into()))
        );
        assert_eq!(
            start(
                &origin("../admin", AccountKind::User, AccountKind::Organization),
                &FakeRoles::role("admin")
            ),
            Ok(StartDecision::Denied(Denial::InvalidLogin))
        );
    }

    #[test]
    fn a_maintainer_is_listed_or_has_maintain_or_admin() {
        let sender = origin("bob", AccountKind::User, AccountKind::Organization);

        assert_eq!(
            resume(
                &origin("mona", AccountKind::User, AccountKind::Organization),
                &FakeRoles::role("read")
            ),
            Ok(ResumeDecision::Maintainer(None))
        );
        assert_eq!(
            resume(&sender, &FakeRoles::role("maintain")),
            Ok(ResumeDecision::Maintainer(Some(Role::Maintain)))
        );
        assert_eq!(
            resume(&sender, &FakeRoles::role("admin")),
            Ok(ResumeDecision::Maintainer(Some(Role::Admin)))
        );
        for role_name in ["write", "triage", "read"] {
            assert_eq!(
                resume(&sender, &FakeRoles::role(role_name)),
                Ok(ResumeDecision::NotMaintainer(Denial::Role(
                    role_name.to_owned()
                ))),
                "{role_name}"
            );
        }
        assert_eq!(
            resume(
                &origin("alice", AccountKind::User, AccountKind::Organization),
                &FakeRoles::role("read")
            ),
            Ok(ResumeDecision::NotMaintainer(Denial::Role(
                "read".to_owned()
            ))),
            "the allow-list does not make a maintainer"
        );
    }
}
