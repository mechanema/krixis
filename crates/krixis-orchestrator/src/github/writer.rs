// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The GitHub port of the loop: [`Ports::github`](crate::Ports::github).

use krixis_core::units::Timestamp;

use super::GitHubError;
use super::client::{GitHubClient, WriteRequest, Written};
use super::guard::WriteGuard;
use super::http::GitHubHttp;
use super::jwt::Signer;
use super::read::{ReadRequest, RunBase};
use alloc::vec::Vec;

use crate::ports::{ArchiveError, ArchiveStream};

/// Why [`NoGitHub`] fails every write.
pub const NO_GITHUB: &str = "this host has no GitHub App: it makes no GitHub write";

/// The GitHub calls of a run: one write, at the time of the clock of the run, and the reads that
/// the writes build on, the base of the run and the tarball of its target commit (issue #7), and
/// the gate file of the repository at that commit (issue #88).
///
/// [`GitHubClient`] implements it, with its check point; the Worker wraps one in its own port,
/// and a host without a GitHub App passes [`NoGitHub`].
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and both hosts \
              await on one thread"
)]
pub trait GitHubWriter {
    /// The tarball of a commit, as the host streams it.
    type Archive: ArchiveStream + 'static;

    /// The base of the run: `branch`, or the default branch of its managed repository, and
    /// `commit`, or the commit that the branch points at now.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`] when the read is denied, cannot be made, or fails.
    async fn resolve_base(
        &self,
        request: &ReadRequest<'_>,
        branch: Option<&str>,
        commit: Option<&str>,
        now: Timestamp,
    ) -> Result<RunBase, GitHubError>;

    /// The tarball of `commit` in the managed repository of the run.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`] when the read is denied, cannot be made, or fails.
    async fn archive(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Self::Archive, GitHubError>;

    /// The gate file of the managed repository of the run at `commit`
    /// ([`HARD_GATES_PATH`](crate::hard_gates::HARD_GATES_PATH)), or `None` when the commit holds
    /// no such file.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`] when the read is denied, cannot be made, or fails, and when the
    /// path is not a file of the size that the loop reads, or is a symbolic link.
    async fn hard_gate_file(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError>;

    /// Makes `request`, at `now`.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`] when the write is denied, cannot be made, or fails.
    async fn write(
        &self,
        request: &WriteRequest<'_>,
        now: Timestamp,
    ) -> Result<Written, GitHubError>;
}

impl<H: GitHubHttp, K: Signer, G: WriteGuard> GitHubWriter for GitHubClient<H, K, G> {
    type Archive = H::Download;

    async fn resolve_base(
        &self,
        request: &ReadRequest<'_>,
        branch: Option<&str>,
        commit: Option<&str>,
        now: Timestamp,
    ) -> Result<RunBase, GitHubError> {
        Self::resolve_base(self, request, branch, commit, now).await
    }

    async fn archive(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Self::Archive, GitHubError> {
        Self::archive(self, request, commit, now).await
    }

    async fn hard_gate_file(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError> {
        Self::hard_gate_file(self, request, commit, now).await
    }

    async fn write(
        &self,
        request: &WriteRequest<'_>,
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        Self::write(self, request, now).await
    }
}

impl<W: GitHubWriter> GitHubWriter for &W {
    type Archive = W::Archive;

    async fn resolve_base(
        &self,
        request: &ReadRequest<'_>,
        branch: Option<&str>,
        commit: Option<&str>,
        now: Timestamp,
    ) -> Result<RunBase, GitHubError> {
        (**self).resolve_base(request, branch, commit, now).await
    }

    async fn archive(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Self::Archive, GitHubError> {
        (**self).archive(request, commit, now).await
    }

    async fn hard_gate_file(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError> {
        (**self).hard_gate_file(request, commit, now).await
    }

    async fn write(
        &self,
        request: &WriteRequest<'_>,
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        (**self).write(request, now).await
    }
}

/// The GitHub port of a host without a GitHub App, such as the local runner (issue #23): every
/// write and every read fails with [`GitHubError::NotConfigured`] and [`NO_GITHUB`], before any
/// request.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoGitHub;

/// The archive of [`NoGitHub`], which never opens one.
#[derive(Debug, Clone, Copy)]
pub enum NoArchive {}

impl ArchiveStream for NoArchive {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        match *self {}
    }
}

impl GitHubWriter for NoGitHub {
    type Archive = NoArchive;

    async fn resolve_base(
        &self,
        _request: &ReadRequest<'_>,
        _branch: Option<&str>,
        _commit: Option<&str>,
        _now: Timestamp,
    ) -> Result<RunBase, GitHubError> {
        Err(GitHubError::NotConfigured(NO_GITHUB.into()))
    }

    async fn archive(
        &self,
        _request: &ReadRequest<'_>,
        _commit: &str,
        _now: Timestamp,
    ) -> Result<Self::Archive, GitHubError> {
        Err(GitHubError::NotConfigured(NO_GITHUB.into()))
    }

    async fn hard_gate_file(
        &self,
        _request: &ReadRequest<'_>,
        _commit: &str,
        _now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError> {
        Err(GitHubError::NotConfigured(NO_GITHUB.into()))
    }

    async fn write(
        &self,
        _request: &WriteRequest<'_>,
        _now: Timestamp,
    ) -> Result<Written, GitHubError> {
        Err(GitHubError::NotConfigured(NO_GITHUB.into()))
    }
}
