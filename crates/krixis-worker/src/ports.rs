// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The ports of the run loop in the Worker: the sandbox Container, R2, the clock, AI Gateway over
//! `Fetch`, and the decider. [`FetchHttp`] also carries the calls of the GitHub client, and streams
//! the tarball of the target commit: see [`crate::github`]. [`StaticCrates`] streams the crates of
//! the lockfile from crates.io (issue #51).
//!
//! Each one is thin: the loop of `krixis-orchestrator` does the work, and these only move bytes.

use core::cell::RefCell;
use core::time::Duration;

use futures_util::StreamExt as _;
use krixis_agent::gateway::AiGateway;
use krixis_agent::{MessagesRequest, MessagesResponse, ModelClient};
use krixis_core::decision::ProviderRef;
use krixis_core::id::RunId;
use krixis_core::units::Timestamp;
use krixis_decider::{
    Context, DecideError, Decider, FallbackDecider, ModelAnswers, Rubric, TransportError,
};
use krixis_orchestrator::decider::{DeciderSettings, MessagesTransport};
use krixis_orchestrator::gateway::{
    GatewayClient, GatewayError, GatewayToken, Http, HttpError, HttpReply,
};
use krixis_orchestrator::github::{
    ArchiveLink, DownloadReply, GitHubHttp, Method as GitHubMethod, RedirectReply,
};
use krixis_orchestrator::lockfile::LockedCrate;
use krixis_orchestrator::prefetch::download_url;
use krixis_orchestrator::{
    ArchiveError, ArchiveStream, ArtifactError, ArtifactStore, AuditTrail, Clock, CrateRegistry,
    RegistryError, Sandbox, SandboxError, Stored, StoredRange, StoredRecord, TrailError,
    WorkspaceOrigin, layout,
};
use krixis_sandbox_client::container::{self, ContainerTransport};
use krixis_sandbox_client::protocol::{
    BaselineResponse, CrateResponse, CratesResponse, DiffRequest, ExecRequest, JobId, JobStatus,
    ReadRequest, ReadResponse, SecretScanResponse, SeedResponse, WriteRequest, WriteResponse,
};
use krixis_sandbox_client::{BodyChunks, ClientError, SandboxClient};
use worker::js_sys::Uint8Array;
use worker::{
    Bucket, ByteStream, Date, Delay, Env, Fetch, FixedLengthStream, Headers, Method, Range,
    Request, RequestInit, RequestRedirect, State,
};

use crate::run::SETTINGS_VAR;

/// The secret binding that holds the AI Gateway token: the only credential of the Worker for
/// model calls. Set it with `wrangler secret put AI_GATEWAY_TOKEN`, or in `.dev.vars` locally.
pub const GATEWAY_TOKEN_SECRET: &str = "AI_GATEWAY_TOKEN";
/// The variable that holds the Cloudflare account id of the gateway.
pub const GATEWAY_ACCOUNT_VAR: &str = "AI_GATEWAY_ACCOUNT_ID";
/// The variable that holds the id of the gateway in the account.
pub const GATEWAY_ID_VAR: &str = "AI_GATEWAY_ID";
/// The R2 binding of the run artifacts.
pub const ARTIFACTS_BINDING: &str = "ARTIFACTS";

/// How long AI Gateway waits for Anthropic, in milliseconds: below the 15 minutes of wall time of
/// an alarm handler.
const MODEL_TIMEOUT_MS: u64 = 10 * 60 * 1_000;
/// How many times the sandbox client asks the agent whether it is up, after a start.
const READY_ATTEMPTS: u32 = 100;
/// The delay between two of these attempts.
const READY_DELAY: Duration = Duration::from_millis(200);

/// The clock of the Worker. Time advances on I/O only, which is enough: the loop reads it at each
/// event.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerClock;

impl Clock for WorkerClock {
    fn now(&self) -> Timestamp {
        Timestamp(Date::now().as_millis())
    }
}

/// The sandbox Container of the run's Durable Object, started on the first call of a wake with
/// internet access off.
pub struct ContainerSandbox<'a> {
    state: &'a State,
    client: RefCell<Option<SandboxClient<ContainerTransport>>>,
}

impl<'a> ContainerSandbox<'a> {
    /// The sandbox of the Durable Object of `state`.
    pub const fn new(state: &'a State) -> Self {
        Self {
            state,
            client: RefCell::new(None),
        }
    }

    /// The client of the agent: starts the container if it does not run, then waits for the
    /// agent.
    async fn client(&self) -> Result<SandboxClient<ContainerTransport>, SandboxError> {
        if let Some(client) = self.client.borrow().as_ref() {
            return Ok(client.clone());
        }
        let container = self.state.container().ok_or_else(|| {
            SandboxError::Unreachable(
                "no container is configured for the run Durable Object".to_owned(),
            )
        })?;
        container::ensure_started(&container).map_err(sandbox_error)?;
        let client =
            SandboxClient::new(ContainerTransport::connect(&container).map_err(sandbox_error)?);
        client
            .wait_ready(READY_ATTEMPTS, || Delay::from(READY_DELAY))
            .await
            .map_err(sandbox_error)?;
        *self.client.borrow_mut() = Some(client.clone());
        Ok(client)
    }
}

/// The error of the sandbox client, as the loop reads it.
fn sandbox_error(error: ClientError) -> SandboxError {
    match error {
        ClientError::Agent { body, .. } => SandboxError::Agent {
            code: body.code,
            message: body.message,
        },
        other => SandboxError::Unreachable(other.to_string()),
    }
}

// The transport of the container reads the largest patch that the loop asks for: a patch that
// the settings allow never fails on the cap of the transport (issue #21).
const _: () = assert!(
    krixis_orchestrator::MAX_PATCH_BYTES <= krixis_sandbox_client::MAX_REPLY_BYTES,
    "the transport of the container must read the largest patch"
);

/// The tarball of the seed, or the `.crate` file of a crate, as the transport of the container
/// streams it: one chunk at a time.
struct BodyStream<A>(A);

impl<A: ArchiveStream> BodyChunks for BodyStream<A> {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        self.0.next_chunk().await.map_err(|error| error.to_string())
    }
}

impl Sandbox for ContainerSandbox<'_> {
    fn origin(&self) -> WorkspaceOrigin {
        // A Container starts with the empty workspace of its image.
        WorkspaceOrigin::Empty
    }

    async fn seed<A: ArchiveStream + 'static>(
        &self,
        commit: &str,
        archive: A,
    ) -> Result<SeedResponse, SandboxError> {
        self.client()
            .await?
            .transport()
            .seed_stream(commit, BodyStream(archive))
            .await
            .map_err(sandbox_error)
    }

    async fn crates(&self) -> Result<CratesResponse, SandboxError> {
        self.client().await?.crates().await.map_err(sandbox_error)
    }

    async fn install_crate<A: ArchiveStream + 'static>(
        &self,
        krate: &LockedCrate,
        body: A,
    ) -> Result<CrateResponse, SandboxError> {
        self.client()
            .await?
            .transport()
            .install_crate_stream(
                &krate.name,
                &krate.version,
                &krate.checksum,
                BodyStream(body),
            )
            .await
            .map_err(sandbox_error)
    }

    async fn baseline(&self) -> Result<BaselineResponse, SandboxError> {
        self.client().await?.baseline().await.map_err(sandbox_error)
    }

    async fn exec(&self, request: &ExecRequest) -> Result<JobStatus, SandboxError> {
        self.client()
            .await?
            .exec(request)
            .await
            .map_err(sandbox_error)
    }

    async fn job(&self, job: &JobId, wait_ms: u64) -> Result<JobStatus, SandboxError> {
        self.client()
            .await?
            .job(job, wait_ms)
            .await
            .map_err(sandbox_error)
    }

    async fn read(&self, request: &ReadRequest) -> Result<ReadResponse, SandboxError> {
        self.client()
            .await?
            .read(request)
            .await
            .map_err(sandbox_error)
    }

    async fn write(&self, request: &WriteRequest) -> Result<WriteResponse, SandboxError> {
        self.client()
            .await?
            .write(request)
            .await
            .map_err(sandbox_error)
    }

    async fn diff(&self, request: &DiffRequest) -> Result<Vec<u8>, SandboxError> {
        self.client()
            .await?
            .diff(request)
            .await
            .map_err(sandbox_error)
    }

    async fn secret_scan(&self, patch: Vec<u8>) -> Result<SecretScanResponse, SandboxError> {
        self.client()
            .await?
            .secret_scan(patch)
            .await
            .map_err(sandbox_error)
    }
}

/// The run artifacts in R2. Each key is written once: a key that exists is never overwritten, so
/// that R2 bucket locks stay usable (section 8 of the specification).
pub struct R2Artifacts {
    bucket: Bucket,
}

impl R2Artifacts {
    /// The artifacts in `bucket`.
    pub const fn new(bucket: Bucket) -> Self {
        Self { bucket }
    }
}

impl ArtifactStore for R2Artifacts {
    async fn put(&self, key: &str, body: Vec<u8>) -> Result<Stored, ArtifactError> {
        // Only the run's Durable Object writes under its prefix, one wake at a time: no other
        // writer can create the key between the check and the write.
        let existing = self
            .bucket
            .head(key)
            .await
            .map_err(|error| ArtifactError(format!("cannot check {key}: {error}")))?;
        if existing.is_some() {
            return Ok(Stored::Existing);
        }
        self.bucket
            .put(key, body)
            .execute()
            .await
            .map_err(|error| ArtifactError(format!("cannot write {key}: {error}")))?;
        Ok(Stored::Created)
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, ArtifactError> {
        let object = self
            .bucket
            .get(key)
            .execute()
            .await
            .map_err(|error| ArtifactError(format!("cannot read {key}: {error}")))?;
        let Some(object) = object else {
            return Ok(None);
        };
        let body = object
            .body()
            .ok_or_else(|| ArtifactError(format!("{key} has no body")))?;
        body.bytes()
            .await
            .map(Some)
            .map_err(|error| ArtifactError(format!("cannot read {key}: {error}")))
    }

    /// A `head` for the size, then a ranged `get` of the bytes that exist: R2 sends the range
    /// only, so the object never crosses into the isolate whole (issue #22). A key is written once
    /// and never overwritten, so the size cannot change between the two calls.
    async fn get_range(
        &self,
        key: &str,
        offset: u64,
        length: u64,
    ) -> Result<Option<StoredRange>, ArtifactError> {
        let failed = |error: worker::Error| ArtifactError(format!("cannot read {key}: {error}"));
        let Some(head) = self.bucket.head(key).await.map_err(failed)? else {
            return Ok(None);
        };
        let size = head.size();
        let length = length.min(size.saturating_sub(offset));
        if length == 0 {
            return Ok(Some(StoredRange {
                offset,
                bytes: Vec::new(),
                size,
            }));
        }
        let object = self
            .bucket
            .get(key)
            .range(Range::OffsetWithLength { offset, length })
            .execute()
            .await
            .map_err(failed)?
            .ok_or_else(|| ArtifactError(format!("{key} is gone")))?;
        let body = object
            .body()
            .ok_or_else(|| ArtifactError(format!("{key} has no body")))?;
        let bytes = body.bytes().await.map_err(failed)?;
        Ok(Some(StoredRange {
            offset,
            bytes,
            size,
        }))
    }

    /// A `head` of `to`, then the body of `from` streamed into a `put` of `to` (issue #21).
    ///
    /// R2 takes a stream of a known length only: the body goes through a `FixedLengthStream` of
    /// the size of `from`, which errors on a body of another length, so a short read fails the
    /// write instead of storing a cut patch. The isolate holds one chunk of the body at a time.
    async fn copy(&self, from: &str, to: &str) -> Result<Option<Stored>, ArtifactError> {
        let existing = self
            .bucket
            .head(to)
            .await
            .map_err(|error| ArtifactError(format!("cannot check {to}: {error}")))?;
        if existing.is_some() {
            return Ok(Some(Stored::Existing));
        }
        let failed = |error: worker::Error| ArtifactError(format!("cannot read {from}: {error}"));
        let Some(object) = self.bucket.get(from).execute().await.map_err(failed)? else {
            return Ok(None);
        };
        let size = object.size();
        let stream = object
            .body()
            .ok_or_else(|| ArtifactError(format!("{from} has no body")))?
            .stream()
            .map_err(failed)?;
        self.bucket
            .put(to, FixedLengthStream::wrap(stream, size))
            .execute()
            .await
            .map_err(|error| ArtifactError(format!("cannot write {to}: {error}")))?;
        Ok(Some(Stored::Created))
    }
}

/// The audit trail in R2, under `audit/` in the bucket of the run artifacts (issue #17). A bucket
/// lock holds that prefix: an overwrite or a delete of a record fails.
impl AuditTrail for R2Artifacts {
    async fn append(&self, key: &str, body: &[u8]) -> Result<(), TrailError> {
        let same = |stored: Vec<u8>| {
            if stored == body {
                Ok(())
            } else {
                Err(TrailError::Conflict {
                    key: key.to_owned(),
                })
            }
        };
        if let Some(stored) = self.get(key).await.map_err(trail_error)? {
            return same(stored);
        }
        if let Err(error) = self.bucket.put(key, body.to_vec()).execute().await {
            // A delivery and a wake of the run can flush the same record at once: the write that
            // comes second is refused by the bucket lock, and finds the record of the first.
            return match self.get(key).await.map_err(trail_error)? {
                Some(stored) => same(stored),
                None => Err(TrailError::Backend(format!("cannot write {key}: {error}"))),
            };
        }
        Ok(())
    }

    async fn list(&self, run: &RunId) -> Result<Vec<StoredRecord>, TrailError> {
        let prefix = layout::audit(run);
        let mut records = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut listing = self.bucket.list().prefix(prefix.clone());
            if let Some(cursor) = cursor.take() {
                listing = listing.cursor(cursor);
            }
            let page = listing
                .execute()
                .await
                .map_err(|error| TrailError::Backend(format!("cannot list {prefix}: {error}")))?;
            for object in page.objects() {
                let key = object.key();
                let body =
                    self.get(&key).await.map_err(trail_error)?.ok_or_else(|| {
                        TrailError::Backend(format!("{key} is listed, not stored"))
                    })?;
                records.push(StoredRecord { key, body });
            }
            cursor = page.cursor().filter(|_| page.truncated());
            if cursor.is_none() {
                return Ok(records);
            }
        }
    }
}

fn trail_error(error: ArtifactError) -> TrailError {
    TrailError::Backend(error.0)
}

/// One HTTP request with the `Fetch` API of the Worker: the model calls through AI Gateway, and the
/// calls of the GitHub client.
#[derive(Debug, Clone, Copy, Default)]
pub struct FetchHttp;

impl FetchHttp {
    async fn fetch(
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> worker::Result<HttpReply> {
        let request_headers = Headers::new();
        for (name, value) in headers {
            request_headers.set(name, value)?;
        }
        let mut init = RequestInit::new();
        init.with_method(method);
        init.with_headers(request_headers);
        if let Some(body) = body {
            init.with_body(Some(Uint8Array::from(body.as_slice()).into()));
        }
        let request = Request::new_with_init(url, &init)?;
        let mut response = Fetch::Request(request).send().await?;
        Ok(HttpReply {
            status: response.status_code(),
            body: response.bytes().await?,
        })
    }
}

/// The body of a download, streamed one chunk at a time from the `Fetch` response.
pub struct FetchDownload(ByteStream);

impl ArchiveStream for FetchDownload {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        // The error of the runtime names no URL: it stays out of the message anyway, since the link
        // of a private archive carries a credential.
        self.0
            .next()
            .await
            .transpose()
            .map_err(|_| ArchiveError("the stream of the response failed".to_owned()))
    }
}

/// The registry of the crates of the lockfile: crates.io, through the `fetch` of the runtime
/// (issue #51). Each download is one `GET` of [`download_url`], on `static.crates.io`, with no
/// header and no credential. Its body streams to the sandbox, one chunk at a time.
#[derive(Debug, Clone, Copy, Default)]
pub struct StaticCrates;

impl CrateRegistry for StaticCrates {
    type Download = FetchDownload;

    async fn download(&self, krate: &LockedCrate) -> Result<FetchDownload, RegistryError> {
        let response = async {
            let mut init = RequestInit::new();
            init.with_method(Method::Get);
            // `manual`: a download goes to no other host than the one of its URL.
            init.with_redirect(RequestRedirect::Manual);
            let request = Request::new_with_init(&download_url(krate), &init)?;
            Fetch::Request(request).send().await
        };
        let mut response = response
            .await
            .map_err(|error| RegistryError::Unreachable(error.to_string()))?;
        let status = response.status_code();
        if status != 200 {
            return Err(RegistryError::Status(status));
        }
        response
            .stream()
            .map(FetchDownload)
            .map_err(|error| RegistryError::Unreachable(error.to_string()))
    }
}

/// The headers of a request.
fn request_headers(headers: &[(&str, &str)]) -> worker::Result<Headers> {
    let request_headers = Headers::new();
    for (name, value) in headers {
        request_headers.set(name, value)?;
    }
    Ok(request_headers)
}

impl Http for FetchHttp {
    async fn post(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<HttpReply, HttpError> {
        // The error of a fetch names no header: the gateway token stays out of it.
        Self::fetch(Method::Post, url, headers, Some(body))
            .await
            .map_err(|error| HttpError(error.to_string()))
    }
}

impl GitHubHttp for FetchHttp {
    type Download = FetchDownload;

    async fn get_redirect(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<RedirectReply, HttpError> {
        let reply = async {
            let mut init = RequestInit::new();
            init.with_method(Method::Get);
            init.with_headers(request_headers(headers)?);
            // `manual`: the runtime would forward the token of the request to the target of the
            // redirect, whatever its host.
            init.with_redirect(RequestRedirect::Manual);
            let request = Request::new_with_init(url, &init)?;
            let mut response = Fetch::Request(request).send().await?;
            let location = response.headers().get("location")?;
            Ok::<_, worker::Error>(RedirectReply {
                status: response.status_code(),
                location: location.map(ArchiveLink::new),
                body: response.bytes().await?,
            })
        };
        // The error of a fetch names no header: the token stays out of it.
        reply.await.map_err(|error| HttpError(error.to_string()))
    }

    async fn download(
        &self,
        link: &ArchiveLink,
        headers: &[(&str, &str)],
    ) -> Result<DownloadReply<Self::Download>, HttpError> {
        let reply = async {
            let mut init = RequestInit::new();
            init.with_method(Method::Get);
            init.with_headers(request_headers(headers)?);
            let request = Request::new_with_init(link.url(), &init)?;
            let mut response = Fetch::Request(request).send().await?;
            Ok::<_, worker::Error>(DownloadReply {
                status: response.status_code(),
                body: FetchDownload(response.stream()?),
            })
        };
        // The error of the runtime could quote the URL, which carries a credential: dropped.
        reply
            .await
            .map_err(|_| HttpError("the download of the archive got no reply".to_owned()))
    }

    async fn send(
        &self,
        method: GitHubMethod,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<HttpReply, HttpError> {
        let method = match method {
            GitHubMethod::Get => Method::Get,
            GitHubMethod::Post => Method::Post,
            GitHubMethod::Patch => Method::Patch,
            GitHubMethod::Delete => Method::Delete,
        };
        // The error of a fetch names no header: the JWT and the installation token stay out of
        // it.
        Self::fetch(method, url, headers, body)
            .await
            .map_err(|error| HttpError(error.to_string()))
    }
}

/// The model of the agents: AI Gateway, or the reason it is not configured.
pub enum ModelPort {
    /// The Anthropic Messages API through AI Gateway.
    Gateway(GatewayClient<FetchHttp>),
    /// The gateway is not configured: every call fails with this reason.
    Missing(String),
}

impl ModelPort {
    /// The model client of `env`: AI Gateway, with the token of its secret binding.
    pub fn from_env(env: &Env) -> Self {
        let var = |name: &str| {
            env.var(name)
                .map(|value| value.to_string())
                .map_err(|_| format!("the variable {name} is not set"))
        };
        let gateway = match (var(GATEWAY_ACCOUNT_VAR), var(GATEWAY_ID_VAR)) {
            (Ok(account_id), Ok(gateway_id)) => AiGateway {
                account_id,
                gateway_id,
            },
            (Err(reason), _) | (_, Err(reason)) => return Self::Missing(reason),
        };
        let Ok(token) = env.secret(GATEWAY_TOKEN_SECRET) else {
            return Self::Missing(format!("the secret {GATEWAY_TOKEN_SECRET} is not set"));
        };
        let token = GatewayToken::new(token.to_string());
        Self::Gateway(GatewayClient::new(
            FetchHttp,
            &gateway,
            &token,
            MODEL_TIMEOUT_MS,
        ))
    }
}

/// A model call that failed.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// The call through AI Gateway failed, error 2044 included.
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    /// AI Gateway is not configured.
    #[error("AI Gateway is not configured: {0}")]
    Missing(String),
}

impl ModelClient for ModelPort {
    type Error = ModelError;

    async fn send(&self, request: &MessagesRequest) -> Result<MessagesResponse, Self::Error> {
        match self {
            Self::Gateway(client) => Ok(client.send(request).await?),
            Self::Missing(reason) => Err(ModelError::Missing(reason.clone())),
        }
    }
}

/// The Decision Model of the run (issue #86): the fallback decider, which sends each decision
/// through the AI Gateway of the agents, or the reason it cannot.
///
/// A call that fails gives the run `CommandFailed`, and the run escalates once its retries run
/// out. The mock decider never runs here: it would pass every gate.
pub enum DeciderPort {
    /// The fallback decider over [`ModelPort`]: the gateway, the token and the timeout of the
    /// agents. A gateway that is not configured fails each call with its reason.
    Fallback(FallbackDecider<MessagesTransport<ModelPort>>),
    /// The settings of the loop have no `decider`: every call fails with this reason.
    Missing {
        /// The provider that the loop reads before a call: no provider.
        provider: ProviderRef,
        /// Why the run has no decider.
        reason: String,
    },
}

impl DeciderPort {
    /// The decider of `env`, with the `decider` settings of the loop.
    pub fn from_env(env: &Env, settings: Option<&DeciderSettings>) -> Self {
        Self::new(ModelPort::from_env(env), settings)
    }

    /// The fallback decider over `model`, with `settings`, or the reason it is missing.
    pub fn new(model: ModelPort, settings: Option<&DeciderSettings>) -> Self {
        match settings {
            Some(settings) => Self::Fallback(FallbackDecider::new(
                settings.provider(),
                MessagesTransport::new(model, settings),
            )),
            None => Self::Missing {
                provider: ProviderRef::new("none", "none", "0"),
                reason: format!(
                    "no Decision Model is configured: set `decider` in the variable {SETTINGS_VAR}"
                ),
            },
        }
    }
}

impl Decider for DeciderPort {
    fn provider(&self) -> &ProviderRef {
        match self {
            Self::Fallback(decider) => decider.provider(),
            Self::Missing { provider, .. } => provider,
        }
    }

    async fn decide(
        &self,
        rubric: &Rubric,
        context: &Context,
    ) -> Result<ModelAnswers, DecideError> {
        match self {
            Self::Fallback(decider) => decider.decide(rubric, context).await,
            Self::Missing { reason, .. } => {
                Err(DecideError::Transport(TransportError::new(reason.clone())))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use krixis_agent::messages::Effort;
    use krixis_core::decision::ProviderRef;
    use krixis_core::gate::Gate;
    use krixis_core::retention::{ARTIFACTS_BUCKET, DataKind, Retention};
    use krixis_decider::{Context, Decider as _};
    use krixis_orchestrator::Rubrics;
    use krixis_orchestrator::decider::DeciderSettings;
    use similar_asserts::assert_eq;

    use super::{ARTIFACTS_BINDING, DeciderPort, ModelPort};

    fn decider_settings() -> DeciderSettings {
        DeciderSettings {
            model: "claude-opus-5-5".to_owned(),
            max_tokens: 16_000,
            effort: Some(Effort::Low),
        }
    }

    /// The error of one decision of `decider`, on the compiled rubric of the tool watchdog.
    fn failure(decider: &DeciderPort) -> String {
        let rubrics = Rubrics::compiled().expect("the compiled rubrics should load");
        let rubric = rubrics
            .of(Gate::ToolWatchdog)
            .expect("the tool watchdog should have a rubric");
        let context = Context::new().with_section("command", "cargo test");
        pollster::block_on(decider.decide(rubric, &context))
            .expect_err("the decision should fail")
            .to_string()
    }

    #[test]
    fn a_worker_with_no_gateway_fails_each_decision_with_the_reason() {
        let decider = DeciderPort::new(
            ModelPort::Missing("the variable AI_GATEWAY_ID is not set".to_owned()),
            Some(&decider_settings()),
        );

        assert_eq!(
            decider.provider(),
            &ProviderRef::new("anthropic", "claude-opus-5-5", "claude-opus-5-5")
        );
        assert_eq!(
            failure(&decider),
            "the call to the Decision Model failed: AI Gateway is not configured: the variable \
             AI_GATEWAY_ID is not set"
        );
    }

    #[test]
    fn settings_with_no_decider_fail_each_decision_with_the_reason() {
        let decider = DeciderPort::new(
            ModelPort::Missing("the variable AI_GATEWAY_ID is not set".to_owned()),
            None,
        );

        assert_eq!(
            failure(&decider),
            "the call to the Decision Model failed: no Decision Model is configured: set \
             `decider` in the variable KRIXIS_RUN_SETTINGS"
        );
    }

    const WORKER: &str = include_str!("../wrangler.jsonc");
    const INGRESS: &str = include_str!("../../krixis-ingress/wrangler.jsonc");
    const GITIGNORE: &str = include_str!("../../../.gitignore");
    const DOCKERIGNORE: &str = include_str!("../../../.dockerignore");
    /// The instance type of the sandbox Container once deployed, which `wrangler.jsonc` sets:
    /// `basic`, 1/4 vCPU, 1 GiB of memory and 4 GB of disk (issue #87). The default type, `lite`,
    /// has 256 MiB of memory, and rustc ran out of it in the sandbox image.
    const SANDBOX_INSTANCE_TYPE: &str = "basic";

    #[test]
    fn the_bucket_of_wrangler_is_the_bucket_of_the_retention_rules() {
        let binding = format!(
            "{{\n      \"binding\": \"{ARTIFACTS_BINDING}\",\n      \"bucket_name\": \"{ARTIFACTS_BUCKET}\"\n    }}"
        );

        assert!(
            WORKER.contains(&binding),
            "wrangler.jsonc should bind {ARTIFACTS_BUCKET} as {ARTIFACTS_BINDING}: the lock and \
             lifecycle rules of docs/how-to/lock-the-audit-trail.md name that bucket"
        );
    }

    #[test]
    fn both_workers_keep_traces_off() {
        for (name, wrangler) in [("krixis-worker", WORKER), ("krixis-ingress", INGRESS)] {
            assert!(
                wrangler.contains("\"traces\": {\n      \"enabled\": false\n    }"),
                "{name} should turn Workers traces off explicitly"
            );
        }
    }

    #[test]
    fn the_sandbox_sets_its_instance_type() {
        let setting = format!("\"instance_type\": \"{SANDBOX_INSTANCE_TYPE}\"");

        assert_eq!(
            WORKER.matches("\"instance_type\"").count(),
            1,
            "the one container of krixis-worker should set one instance type"
        );
        assert!(
            WORKER.contains(&setting),
            "the container of krixis-worker should set {setting}: without it, a deployed sandbox \
             gets `lite` and its 256 MiB of memory"
        );
    }

    #[test]
    fn the_deployment_copies_stay_out_of_git_and_of_the_image() {
        let copies = "crates/*/wrangler.deploy.jsonc";

        assert!(
            GITIGNORE.lines().any(|line| line == copies),
            ".gitignore should ignore {copies}: they hold the ids and variables of one account"
        );
        assert!(
            DOCKERIGNORE.lines().any(|line| line == copies),
            ".dockerignore should leave {copies} out of the context of the sandbox image: a change \
             to one would rebuild the agent"
        );
    }

    #[test]
    fn the_sandbox_takes_no_snapshot() {
        // Snapshots need the `durable_object` scheduling policy; the default policy takes none.
        assert!(
            !WORKER.contains("\"scheduling_policy\""),
            "the container of krixis-worker should keep the default scheduling policy"
        );
        assert_eq!(DataKind::SandboxSnapshots.retention(), Retention::NotKept);
    }
}
