//! Stable, body-free failure categories. Never infer categories from error text.
use anyhow::Error;
use serde::Serialize;
use std::fmt;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Configuration,
    Session,
    Sandbox,
    Provider,
    ProviderTimeout,
    Compaction,
    RequestBudget,
    Output,
    Runtime,
    RunTimeout,
    Interrupted,
    Memory,
}

/// Safe metadata for a failure raised by the native HTTP transport.
///
/// This is deliberately a separate typed source from `DANSO_ERROR`: the
/// latter is the stable three-field failure category contract, while this
/// optional record carries only bounded, non-sensitive transport facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportPhase {
    Connect,
    BeforeResponseHeaders,
    ResponseBody,
}

impl TransportPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::BeforeResponseHeaders => "before_response_headers",
            Self::ResponseBody => "response_body",
        }
    }
}

#[derive(Debug)]
pub struct TransportDiagnostic {
    phase: TransportPhase,
    elapsed_ms: u64,
    request_bytes: u64,
    timed_out: bool,
    attempts: u32,
}

impl TransportDiagnostic {
    pub(crate) fn new(
        phase: TransportPhase,
        elapsed_ms: u64,
        request_bytes: u64,
        timed_out: bool,
    ) -> Self {
        Self {
            phase,
            elapsed_ms,
            request_bytes,
            timed_out,
            attempts: 1,
        }
    }

    /// Wire attempts made before this diagnostic fired (issue #67 B): 1 on
    /// the first try, more when bounded retries ran.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub(crate) fn with_attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts;
        self
    }

    pub fn phase(&self) -> TransportPhase {
        self.phase
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms
    }

    pub fn request_bytes(&self) -> u64 {
        self.request_bytes
    }
}

impl fmt::Display for TransportDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = if self.timed_out {
            "provider request timed out"
        } else if self.phase == TransportPhase::Connect {
            "provider connection failed"
        } else {
            "provider transport failed"
        };
        write!(
            f,
            "{message}: phase={} elapsed_ms={} request_bytes={}",
            self.phase.as_str(),
            self.elapsed_ms,
            self.request_bytes
        )
    }
}

impl std::error::Error for TransportDiagnostic {}

#[derive(Debug)]
struct Tagged {
    kind: Kind,
    source: Error,
}
impl fmt::Display for Tagged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(f)
    }
}
impl std::error::Error for Tagged {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub fn category(error: &Error) -> Option<Kind> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Tagged>().map(|e| e.kind))
}

pub fn transport(error: &Error) -> Option<&TransportDiagnostic> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<TransportDiagnostic>())
}

/// Closed vocabulary: never populate diagnostics from provider-controlled text.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderReason {
    HttpStatus,
    InvalidJson,
    ResponseTooLarge,
    StreamEnded,
    InvalidStream,
    UnsupportedStreamEvent,
    ResponseFailed,
    ResponseIncomplete,
    ResponseError,
    /// The provider stopped at its output token cap (issue #69 B):
    /// `stop_reason=max_tokens` / `stopReason=length` with no tool calls.
    MaxTokens,
}

#[derive(Debug, Serialize)]
pub struct ProviderDiagnostic {
    reason: ProviderReason,
    http_status: Option<u16>,
    output_tokens_max: Option<u32>,
}

impl ProviderDiagnostic {
    /// HTTP status when the failure came from an HTTP-level provider error.
    /// Diagnostic-only elsewhere; the distill drain classifier reads this to
    /// map provider failures onto retry classes (§4.7) without parsing text.
    pub fn http_status(&self) -> Option<u16> {
        self.http_status
    }

    /// Closed-vocabulary reason (tests and ccc-node validation read this;
    /// the record itself is already body-free JSON).
    pub fn reason(&self) -> ProviderReason {
        self.reason
    }
}

impl fmt::Display for ProviderDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "provider response failure: {:?}", self.reason)?;
        if let Some(status) = self.http_status {
            write!(f, " HTTP {status}")?;
        }
        if let Some(cap) = self.output_tokens_max {
            write!(f, " output token cap {cap}; raise --max-output-tokens")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProviderDiagnostic {}

pub fn provider(error: &Error) -> Option<&ProviderDiagnostic> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ProviderDiagnostic>())
}

pub fn provider_error(reason: ProviderReason) -> Error {
    Error::new(ProviderDiagnostic {
        reason,
        http_status: None,
        output_tokens_max: None,
    })
}

pub fn http_status_error(status: reqwest::StatusCode) -> Error {
    Error::new(ProviderDiagnostic {
        reason: ProviderReason::HttpStatus,
        http_status: Some(status.as_u16()),
        output_tokens_max: None,
    })
}

/// The response stopped at the output token cap (issue #69 B): terminal
/// `length` stop with no tool calls. Body-free diagnostic carries the cap;
/// the display text names the flag that raises it.
pub fn max_tokens_error(output_tokens_max: u32) -> Error {
    Error::new(ProviderDiagnostic {
        reason: ProviderReason::MaxTokens,
        http_status: None,
        output_tokens_max: Some(output_tokens_max),
    })
}

pub fn provider_context(reason: ProviderReason) -> impl FnOnce(Error) -> Error {
    move |error| {
        if provider(&error).is_some() || transport(&error).is_some() {
            error
        } else {
            provider_error(reason)
        }
    }
}

pub fn report_provider(diagnostic: &ProviderDiagnostic) {
    eprintln!(
        "DANSO_PROVIDER={}",
        serde_json::json!({
            "version": 1, "reason": diagnostic.reason, "http_status": diagnostic.http_status,
            "output_tokens_max": diagnostic.output_tokens_max,
        })
    );
}

/// Bounded recovery metadata, emitted separately from the strict DANSO_ERROR
/// contract. No journal IDs, paths, prompts, or underlying error text.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskRecoveryReason {
    ExplicitResumeRequired,
    UncertainWork,
    BudgetExhausted,
    TerminalTask,
}

#[derive(Debug, Serialize)]
pub struct TaskRecoveryDiagnostic {
    version: u8,
    reason: TaskRecoveryReason,
    state: &'static str,
    resume_allowed: bool,
    action: &'static str,
}

impl TaskRecoveryDiagnostic {
    pub(crate) fn new(
        state: &'static str,
        reason: TaskRecoveryReason,
        resume_allowed: bool,
    ) -> Self {
        Self {
            version: 1,
            reason,
            state,
            resume_allowed,
            action: if resume_allowed {
                "resume_task"
            } else {
                "new_session"
            },
        }
    }
}

impl fmt::Display for TaskRecoveryDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "long-task state={}: ", self.state)?;
        match self.reason {
            TaskRecoveryReason::ExplicitResumeRequired => write!(
                f,
                "unfinished long-task requires explicit --resume-task with no new prompt"
            ),
            TaskRecoveryReason::UncertainWork => write!(
                f,
                "long-task has uncertain work; resume is not allowed. Preserve the journal, inspect prior effects, and start a new session with a different --session path. No automatic replay"
            ),
            TaskRecoveryReason::BudgetExhausted => write!(
                f,
                "long-task cumulative budget exhausted; preserve the journal and start a new session with a different --session path"
            ),
            TaskRecoveryReason::TerminalTask => write!(
                f,
                "long-task is terminal; preserve the journal and start a new session with a different --session path"
            ),
        }
    }
}

impl std::error::Error for TaskRecoveryDiagnostic {}

pub fn task_recovery(error: &Error) -> Option<&TaskRecoveryDiagnostic> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<TaskRecoveryDiagnostic>())
}

pub fn report_task_recovery(diagnostic: &TaskRecoveryDiagnostic) {
    eprintln!(
        "DANSO_RECOVERY={}",
        serde_json::to_string(diagnostic).expect("fixed recovery diagnostic")
    );
}

/// Why the session journal could not be used (issue #262). Both cases share
/// the `session` category of DANSO_ERROR; this names which one it was.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionReason {
    /// The journal is full, or too full to continue safely.
    SessionCapacity,
    /// Another process holds the journal lock.
    SessionInUse,
}

/// Where the journal was refused.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionStage {
    Open,
    /// Before the turn's request was recorded: no model request, no tool.
    TurnStart,
    /// Between model requests: every executed tool is settled.
    NextRequest,
    /// A model response was not recorded, and none of its tools ran.
    Response,
    /// The store refused one record at its hard limit.
    Append,
}

/// Size-only record of a session refusal, emitted separately from the strict
/// DANSO_ERROR contract. No journal path, session id or record content.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SessionDiagnostic {
    version: u8,
    reason: SessionReason,
    stage: SessionStage,
    journal_bytes: Option<u64>,
    limit: Option<u64>,
}

impl SessionDiagnostic {
    pub fn reason(&self) -> SessionReason {
        self.reason
    }

    pub fn stage(&self) -> SessionStage {
        self.stage
    }
}

impl fmt::Display for SessionDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match (self.reason, self.stage) {
            (SessionReason::SessionInUse, _) => "session is already in use",
            (_, SessionStage::Open) => "session exceeds 16 MiB import budget",
            (_, SessionStage::Append) => {
                "session reached 16 MiB journal budget; original records retained"
            }
            _ => {
                "session journal is too close to its 16 MiB budget to continue; original records retained. Start a new session with a different --session path"
            }
        })
    }
}

impl std::error::Error for SessionDiagnostic {}

pub fn session_capacity(stage: SessionStage, size: crate::contracts::JournalSize) -> Error {
    Error::new(SessionDiagnostic {
        version: 1,
        reason: SessionReason::SessionCapacity,
        stage,
        journal_bytes: Some(size.bytes),
        limit: Some(size.limit),
    })
}

pub fn session_in_use() -> Error {
    Error::new(SessionDiagnostic {
        version: 1,
        reason: SessionReason::SessionInUse,
        stage: SessionStage::Open,
        journal_bytes: None,
        limit: None,
    })
}

pub fn session(error: &Error) -> Option<&SessionDiagnostic> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<SessionDiagnostic>())
}

pub fn report_session(diagnostic: &SessionDiagnostic) {
    eprintln!(
        "DANSO_SESSION={}",
        serde_json::to_string(diagnostic).expect("fixed session diagnostic")
    );
}

/// Composition step that exceeded the combined context budget (issue #257).
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextStage {
    /// Discovered instruction files alone.
    Instructions,
    /// Instructions plus the smallest complete skill catalog.
    Skills,
    /// Instructions, catalog and run-local memory/caller context.
    Memory,
}

/// Size-only record of a context-budget refusal, emitted separately from the
/// strict DANSO_ERROR contract. No paths, skill names or context text.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ContextDiagnostic {
    version: u8,
    reason: &'static str,
    stage: ContextStage,
    limit: usize,
    instructions_bytes: usize,
    catalog_bytes: usize,
    catalog_compact: bool,
    suffix_bytes: usize,
    #[serde(skip)]
    message: &'static str,
}

impl ContextDiagnostic {
    /// `catalog_bytes` is the smallest complete catalog form the step tried;
    /// `suffix_bytes` covers native memory plus explicit caller context.
    pub(crate) fn new(
        stage: ContextStage,
        instructions_bytes: usize,
        catalog_bytes: usize,
        catalog_compact: bool,
        suffix_bytes: usize,
        message: &'static str,
    ) -> Self {
        Self {
            version: 1,
            reason: "context_budget",
            stage,
            limit: crate::context::CONTEXT_LIMIT,
            instructions_bytes,
            catalog_bytes,
            catalog_compact,
            suffix_bytes,
            message,
        }
    }

    pub fn stage(&self) -> ContextStage {
        self.stage
    }

    /// Bytes beyond the limit for the measured parts.
    pub fn over_bytes(&self) -> usize {
        (self.instructions_bytes + self.catalog_bytes + self.suffix_bytes)
            .saturating_sub(self.limit)
    }
}

impl fmt::Display for ContextDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for ContextDiagnostic {}

pub fn context_budget(error: &Error) -> Option<&ContextDiagnostic> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ContextDiagnostic>())
}

pub fn report_context(diagnostic: &ContextDiagnostic) {
    eprintln!(
        "DANSO_CONTEXT={}",
        serde_json::to_string(diagnostic).expect("fixed context diagnostic")
    );
}

pub fn at(kind: Kind) -> impl FnOnce(Error) -> Error {
    move |error| {
        if category(&error).is_some() {
            error
        } else {
            Error::new(Tagged {
                kind,
                source: error,
            })
        }
    }
}

pub fn report(kind: Kind, exit_code: i32) {
    eprintln!(
        "DANSO_ERROR={}",
        serde_json::json!({
            "version": 1, "category": kind, "exit_code": exit_code
        })
    );
}

pub fn report_transport(diagnostic: &TransportDiagnostic) {
    eprintln!(
        "DANSO_TRANSPORT={}",
        serde_json::json!({
            "version": 1,
            "phase": diagnostic.phase.as_str(),
            "elapsed_ms": diagnostic.elapsed_ms,
            "request_bytes": diagnostic.request_bytes,
            "attempts": diagnostic.attempts,
        })
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_diagnostic_survives_category_without_copying_error_text() {
        let error = provider_context(ProviderReason::InvalidStream)(anyhow::anyhow!("PRIVATE"));
        let error = at(Kind::Provider)(error).context("outer PRIVATE context");
        let error = provider_context(ProviderReason::ResponseError)(error);
        assert_eq!(category(&error), Some(Kind::Provider));
        assert_eq!(
            provider(&error).unwrap().reason,
            ProviderReason::InvalidStream
        );
        assert_eq!(
            serde_json::to_value(provider(&error).unwrap()).unwrap(),
            serde_json::json!({"reason":"invalid_stream", "http_status":null, "output_tokens_max":null})
        );
        let transport_error = Error::new(TransportDiagnostic::new(
            TransportPhase::ResponseBody,
            1,
            1,
            false,
        ));
        let error = provider_context(ProviderReason::InvalidStream)(transport_error);
        assert!(provider(&error).is_none());
        assert!(transport(&error).is_some());
    }

    #[test]
    fn typed_categories_survive_context_and_ignore_untrusted_text() {
        let error = anyhow::anyhow!("PRIVATE provider_timeout compaction request_budget");
        assert_eq!(category(&error), None);
        let error = at(Kind::ProviderTimeout)(error).context("PRIVATE extra context");
        let error = at(Kind::Compaction)(error);
        assert_eq!(category(&error), Some(Kind::ProviderTimeout));
        assert_eq!(
            serde_json::to_string(&category(&error)).unwrap(),
            "\"provider_timeout\""
        );
    }

    #[test]
    fn transport_record_is_bounded_and_body_free() {
        let diagnostic =
            TransportDiagnostic::new(TransportPhase::ResponseBody, u64::MAX, 512 * 1024, true);
        assert_eq!(diagnostic.phase(), TransportPhase::ResponseBody);
        assert_eq!(diagnostic.elapsed_ms(), u64::MAX);
        assert_eq!(diagnostic.request_bytes(), 512 * 1024);
        let error = at(Kind::ProviderTimeout)(Error::new(diagnostic));
        assert_eq!(category(&error), Some(Kind::ProviderTimeout));
        let diagnostic = transport(&error).unwrap();
        assert_eq!(diagnostic.phase(), TransportPhase::ResponseBody);
        assert!(!diagnostic.to_string().contains("http"));
        assert!(!diagnostic.to_string().contains("PRIVATE"));
    }
}
