// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The HTTP port of the GitHub client: one request, as the host sends it, and the download of an
//! archive, which the host streams.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::gateway::{HttpError, HttpReply};
use crate::ports::ArchiveStream;

/// The link of an archive: the `Location` of the redirect that
/// `GET /repos/{owner}/{repo}/tarball/{ref}` answers.
///
/// GitHub documents that, for a private repository, the link is temporary and expires after five
/// minutes. It opens the archive with no `Authorization` header, so it carries its own credential:
/// the client treats it as a token. It is never logged, stored, put in an error message or sent to
/// the sandbox, and has no `Display`; its `Debug` is redacted.
pub struct ArchiveLink(String);

impl ArchiveLink {
    /// The link of `url`, the `Location` header of the redirect.
    #[must_use]
    pub const fn new(url: String) -> Self {
        Self(url)
    }

    /// The URL, for the host that downloads it. Never log it.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.0
    }

    /// Whether the link uses HTTPS: the client refuses any other scheme.
    #[must_use]
    pub fn is_https(&self) -> bool {
        self.0
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    }
}

impl fmt::Debug for ArchiveLink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ArchiveLink(<redacted>)")
    }
}

/// The reply to a request that does not follow a redirect.
#[derive(Debug)]
pub struct RedirectReply {
    /// The HTTP status.
    pub status: u16,
    /// The `Location` header, if the reply has one.
    pub location: Option<ArchiveLink>,
    /// The body: an error message when the status is not a redirect.
    pub body: Vec<u8>,
}

/// The reply to the download of an archive: its status, and its body as a stream.
#[derive(Debug)]
pub struct DownloadReply<B> {
    /// The HTTP status.
    pub status: u16,
    /// The body, which the host streams.
    pub body: B,
}

/// The HTTP methods of the GitHub client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PATCH`.
    Patch,
    /// `DELETE`.
    Delete,
}

/// One HTTP request to the GitHub API, as the host sends it: `worker::Fetch` in the Worker.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and both hosts \
              await on one thread"
)]
pub trait GitHubHttp {
    /// The body of a download, streamed by the host: in the Worker, the chunks of the `Fetch`
    /// response, one at a time.
    type Download: ArchiveStream + 'static;

    /// Sends one request and reads the whole reply.
    ///
    /// The headers hold a credential: the host never logs them, and never puts them in an error.
    ///
    /// # Errors
    ///
    /// Returns an [`HttpError`] when no reply came. An HTTP error status is a reply.
    async fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<HttpReply, HttpError>;

    /// Sends a `GET` that does not follow a redirect, and reads its reply, with its `Location`
    /// header. The Workers runtime forwards every header to the target of a redirect it follows,
    /// `Authorization` included: a request with a token never follows one.
    ///
    /// The headers hold a credential: the host never logs them, and never puts them in an error.
    ///
    /// # Errors
    ///
    /// Returns an [`HttpError`] when no reply came.
    async fn get_redirect(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<RedirectReply, HttpError>;

    /// Sends a `GET` to `link`, with `headers`, and streams the body of the reply.
    ///
    /// The link holds a credential: the host never logs it, and never puts it in an error.
    ///
    /// # Errors
    ///
    /// Returns an [`HttpError`] when no reply came. Its message never quotes the link.
    async fn download(
        &self,
        link: &ArchiveLink,
        headers: &[(&str, &str)],
    ) -> Result<DownloadReply<Self::Download>, HttpError>;
}
