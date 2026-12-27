//! Managed hosted post-processing control and coordination.
//!
//! This module is deliberately an app-owned boundary rather than production wiring. It owns monotonic
//! request fences, lane scheduling, cancellation, exact-cache ordering, Vertex catch-up, and the encrypted
//! store journal protocol. Provider execution, credential resolution, the encrypted SQLite implementation,
//! and call-site integration are injected. In particular, no type in this module discovers ambient
//! credentials or opens a network connection.
//!
//! Content-bearing request/result types intentionally implement neither `Serialize` nor content-revealing
//! `Debug`. DTOs that can cross the Tauri/event boundary contain only fixed state, typed identifiers,
//! normalized accounting, and sanitized error codes.

// Production call sites land in a later integration slice. Keeping this module compiled now lets its pure,
// injected state machines be tested without weakening the capture/ASR hot paths.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fmt,
    sync::{
        Arc,
        mpsc::{Receiver, Sender, SyncSender, TryRecvError, TrySendError, sync_channel},
    },
};

use corti_postprocess::{
    CacheObservation, CachePolicy, CallId, CancellationReason, CancellationToken, CostEstimate,
    CredentialState, DigestKey, ErrorCode, EventContext, HostedRequest, Lane, LatencyFields,
    LocalCacheMode, ModelCatalog, ModelDescriptor, ModelId, MonotonicDeadline, NormalizedUsage,
    PostprocessError, PricingCatalog, PricingQuery, ProcessEpoch, ProviderAdapter,
    ProviderCacheMode, ProviderDescriptor, ProviderEvent, ProviderEventKind, ProviderEventSink,
    ProviderId, ProviderOutput, ProviderScope, RequestFence, RequestKey, RewriteValidationLimits,
    SupportTier, TranscriptRow, TransportId, ValidatedQuestion, ValidatedRewrite,
    parse_and_validate_question, parse_and_validate_rewrite,
};
use corti_postprocess_providers::{
    Clock as ProviderClock, VertexAutoPending, VertexCredentialResolver, VertexCredentialState,
    VertexDispatchDisposition, VertexResolutionAttempt, VertexResolutionOutcome,
    VertexResolverError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use unicode_segmentation::UnicodeSegmentation;

use crate::subscriptions::{
    ProgressLedger, SubscriptionId, SubscriptionPreset, SubscriptionSpec, meaningful_progress,
    partial_answer_from_json_prefix, rows_contain_question_for_me, validate_set,
};

pub const COORDINATOR_COMMAND_CAPACITY: usize = 256;
pub const PROVIDER_EVENT_CAPACITY: usize = 256;
pub const MAX_GLOBAL_PROVIDER_CALLS: usize = 4;
pub const MAX_PROVIDER_CALLS: usize = 2;
pub const MAX_FINAL_CALLS: usize = 2;
pub const MAX_QUEUED_AD_HOC_QUESTIONS: usize = 8;
pub const MAX_VISIBLE_AD_HOC_EXCHANGES: usize = 20;
pub const MAX_VISIBLE_ASSISTANT_BYTES: usize = 256 * 1024;
pub const MAX_QUESTION_TEXT_BYTES: usize = 32 * 1024;
pub const LIVE_DEBOUNCE_MICROS: u64 = 150_000;
/// Default first-text deadline for a Live call, measured from the response headers. Raw text is already
/// visible, so this bounds wasted work rather than perceived latency; thinking models need the headroom.
pub const LIVE_FIRST_TEXT_DEADLINE_MICROS: u64 = 8_000_000;
/// Default terminal deadline for a Live call from dispatch.
pub const LIVE_TERMINAL_DEADLINE_MICROS: u64 = 20_000_000;
/// Default terminal deadline for a question call from enqueue.
pub const QUESTION_DEADLINE_MICROS: u64 = 45_000_000;
pub const FINAL_PROMOTION_MICROS: u64 = 2_000_000;
/// A queued Live call may wait behind the in-flight one for this many terminal deadlines before it is
/// expired unsent; the deadline is reset to one terminal deadline at dispatch.
pub const LIVE_QUEUED_DEADLINE_MULTIPLIER: u64 = 3;

/// Per-lane timing the app configures from hosted preferences. Defaults are the constants above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneDeadlines {
    /// Coordinator-side debounce before a Live call becomes eligible. The app passes `0` when its own
    /// batcher already owns quiet-period timing, so the two never stack.
    pub live_debounce_micros: u64,
    pub live_first_text_micros: u64,
    pub live_terminal_micros: u64,
    pub question_micros: u64,
}

impl Default for LaneDeadlines {
    fn default() -> Self {
        Self {
            live_debounce_micros: LIVE_DEBOUNCE_MICROS,
            live_first_text_micros: LIVE_FIRST_TEXT_DEADLINE_MICROS,
            live_terminal_micros: LIVE_TERMINAL_DEADLINE_MICROS,
            question_micros: QUESTION_DEADLINE_MICROS,
        }
    }
}
/// Subscription calls that may be active at once (each subscription is itself single-flight). The
/// per-provider cap still applies, so with one provider this is Live plus one question in practice.
pub const MAX_SUBSCRIPTION_CALLS: usize = 2;
/// How much raw streamed output is kept per running question call for partial-answer display.
const MAX_PARTIAL_STREAM_BYTES: usize = 64 * 1024;
/// How long a subscription waits after its submission was refused before it is offered again.
pub const SUBSCRIPTION_RETRY_MICROS: u64 = 5_000_000;
const MAX_COORDINATOR_EVENTS: usize = 256;

/// App clock used for monotonic scheduling and truthful tariff timestamps.
///
/// Tests inject a manually advanced implementation. The provider crate's clock is a supertrait so the same
/// epoch drives the Vertex resolver and the coordinator without sleeping.
pub trait CoordinatorClock: ProviderClock {
    fn unix_millis(&self) -> i64;
}

struct VertexClock(Arc<dyn CoordinatorClock>);

impl ProviderClock for VertexClock {
    fn monotonic_micros(&self) -> u64 {
        self.0.monotonic_micros()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneFamily {
    Live,
    Final,
    Question,
}

impl LaneFamily {
    const fn contains(self, lane: Lane) -> bool {
        matches!(
            (self, lane),
            (Self::Live, Lane::Live)
                | (Self::Final, Lane::Final)
                | (Self::Question, Lane::AdHocQuestion | Lane::PinnedQuestion)
        )
    }

    pub const fn of(lane: Lane) -> Self {
        match lane {
            Lane::Live => Self::Live,
            Lane::Final => Self::Final,
            Lane::AdHocQuestion | Lane::PinnedQuestion => Self::Question,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaneSelectionDto {
    pub provider: Option<ProviderId>,
    pub transport: Option<TransportId>,
    pub model: Option<ModelId>,
    pub cache_policy: CachePolicy,
}

impl Default for LaneSelectionDto {
    fn default() -> Self {
        Self {
            provider: None,
            transport: None,
            model: None,
            cache_policy: CachePolicy {
                local: LocalCacheMode::Reusable,
                provider: corti_postprocess::ProviderCacheMode::Off,
            },
        }
    }
}

impl LaneSelectionDto {
    fn is_complete(&self) -> bool {
        self.provider.is_some() && self.transport.is_some() && self.model.is_some()
    }

    fn is_all_none(&self) -> bool {
        self.provider.is_none() && self.transport.is_none() && self.model.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaneControlDto {
    pub enabled: bool,
    pub revision: u64,
    pub selection: LaneSelectionDto,
}

impl Default for LaneControlDto {
    fn default() -> Self {
        Self {
            enabled: false,
            revision: 1,
            selection: LaneSelectionDto::default(),
        }
    }
}

/// Complete secret-free runtime control projection. Credential presence is projected separately and no
/// secret reference/value can be represented by this DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ControlSnapshotDto {
    pub process_epoch: ProcessEpoch,
    pub session_generation: u64,
    pub control_revision: u64,
    pub steering_revision: u64,
    pub bank_revision: u64,
    pub pinned_question_revision: u64,
    pub master_enabled: bool,
    pub egress_acknowledged: bool,
    pub pinned_auto_enabled: bool,
    pub live: LaneControlDto,
    pub final_lane: LaneControlDto,
    pub questions: LaneControlDto,
}

impl ControlSnapshotDto {
    fn defaults(process_epoch: ProcessEpoch) -> Self {
        Self {
            process_epoch,
            session_generation: 1,
            control_revision: 1,
            steering_revision: 1,
            bank_revision: 1,
            pinned_question_revision: 0,
            master_enabled: false,
            egress_acknowledged: false,
            pinned_auto_enabled: false,
            live: LaneControlDto::default(),
            final_lane: LaneControlDto::default(),
            questions: LaneControlDto::default(),
        }
    }

    fn lane(&self, family: LaneFamily) -> &LaneControlDto {
        match family {
            LaneFamily::Live => &self.live,
            LaneFamily::Final => &self.final_lane,
            LaneFamily::Question => &self.questions,
        }
    }

    fn lane_mut(&mut self, family: LaneFamily) -> &mut LaneControlDto {
        match family {
            LaneFamily::Live => &mut self.live,
            LaneFamily::Final => &mut self.final_lane,
            LaneFamily::Question => &mut self.questions,
        }
    }

    fn enabled_for(&self, lane: Lane) -> bool {
        self.master_enabled && self.lane(LaneFamily::of(lane)).enabled
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlPatch {
    SetEgressAcknowledged(bool),
    SetMaster(bool),
    SetLaneEnabled {
        lane: LaneFamily,
        enabled: bool,
    },
    SetLaneSelection {
        lane: LaneFamily,
        selection: LaneSelectionDto,
    },
    SetPinnedAuto(bool),
    /// Non-secret provider scope (account alias/project/region) changed. It fences every lane because more
    /// than one lane may select the same transport.
    ProviderScopeChanged,
    SteeringChanged,
    BankChanged,
    /// Session-only steering never enters the persisted hosted document, but still fences the next request.
    SessionSteeringChanged,
    /// Display-only changes deliberately do not alter any request generation.
    DisplayOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancellationScope {
    None,
    All(CancellationReason),
    Family(LaneFamily, CancellationReason),
    Pinned(CancellationReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ControlError {
    #[error("control generation overflow")]
    GenerationOverflow,
    #[error("hosted egress acknowledgement is required")]
    EgressNotAcknowledged,
    #[error("an enabled lane requires an exact provider, transport, and model")]
    IncompleteLaneSelection,
    #[error("lane selection must be either complete or empty")]
    PartialLaneSelection,
    #[error("the selected provider transport is unavailable")]
    ProviderUnavailable,
    #[error("the selected provider transport is blocked by policy")]
    ProviderBlocked,
    #[error("persisting hosted controls failed: {0}")]
    Persistence(ErrorCode),
}

pub trait ControlPersistence: Send {
    /// Persist only this secret-free projection. Implementations must durably replace the hosted document.
    fn persist(&mut self, snapshot: &ControlSnapshotDto) -> Result<(), ErrorCode>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOutcome {
    Unchanged(ControlSnapshotDto),
    Applied(ControlSnapshotDto),
    /// Disable is fail-safe: runtime is already off even though persistence failed.
    DisabledForSession {
        snapshot: ControlSnapshotDto,
        error: ErrorCode,
    },
}

struct PostprocessControl {
    snapshot: ControlSnapshotDto,
}

impl PostprocessControl {
    fn new(process_epoch: ProcessEpoch) -> Self {
        Self {
            snapshot: ControlSnapshotDto::defaults(process_epoch),
        }
    }

    fn snapshot(&self) -> &ControlSnapshotDto {
        &self.snapshot
    }

    fn preview(
        &self,
        patch: &ControlPatch,
    ) -> Result<(ControlSnapshotDto, CancellationScope), ControlError> {
        let mut next = self.snapshot.clone();
        let scope = match patch {
            ControlPatch::SetEgressAcknowledged(value) => {
                next.egress_acknowledged = *value;
                CancellationScope::None
            }
            ControlPatch::SetMaster(enabled) => {
                if next.master_enabled == *enabled {
                    return Ok((next, CancellationScope::None));
                }
                if *enabled && !next.egress_acknowledged {
                    return Err(ControlError::EgressNotAcknowledged);
                }
                next.master_enabled = *enabled;
                bump(&mut next.control_revision)?;
                if *enabled {
                    CancellationScope::None
                } else {
                    CancellationScope::All(CancellationReason::MasterDisabled)
                }
            }
            ControlPatch::SetLaneEnabled { lane, enabled } => {
                if next.lane(*lane).enabled == *enabled {
                    return Ok((next, CancellationScope::None));
                }
                if *enabled && !next.lane(*lane).selection.is_complete() {
                    return Err(ControlError::IncompleteLaneSelection);
                }
                let lane_state = next.lane_mut(*lane);
                lane_state.enabled = *enabled;
                bump(&mut lane_state.revision)?;
                if *enabled {
                    CancellationScope::None
                } else {
                    CancellationScope::Family(*lane, CancellationReason::LaneDisabled)
                }
            }
            ControlPatch::SetLaneSelection { lane, selection } => {
                if !selection.is_complete() && !selection.is_all_none() {
                    return Err(ControlError::PartialLaneSelection);
                }
                if next.lane(*lane).selection == *selection {
                    return Ok((next, CancellationScope::None));
                }
                if next.lane(*lane).enabled && !selection.is_complete() {
                    return Err(ControlError::IncompleteLaneSelection);
                }
                let lane_state = next.lane_mut(*lane);
                lane_state.selection = selection.clone();
                bump(&mut lane_state.revision)?;
                CancellationScope::Family(*lane, CancellationReason::ModelChanged)
            }
            ControlPatch::SetPinnedAuto(enabled) => {
                if next.pinned_auto_enabled == *enabled {
                    return Ok((next, CancellationScope::None));
                }
                next.pinned_auto_enabled = *enabled;
                // Pinned automation is independent of explicit ad-hoc FIFO work. Fence it with the pinned
                // question generation rather than invalidating the shared question-lane revision.
                bump(&mut next.pinned_question_revision)?;
                if *enabled {
                    CancellationScope::None
                } else {
                    CancellationScope::Pinned(CancellationReason::LaneDisabled)
                }
            }
            ControlPatch::ProviderScopeChanged => {
                bump(&mut next.control_revision)?;
                CancellationScope::All(CancellationReason::ModelChanged)
            }
            ControlPatch::SteeringChanged | ControlPatch::SessionSteeringChanged => {
                bump(&mut next.steering_revision)?;
                CancellationScope::All(CancellationReason::SteeringChanged)
            }
            ControlPatch::BankChanged => {
                bump(&mut next.bank_revision)?;
                CancellationScope::All(CancellationReason::WordBankChanged)
            }
            ControlPatch::DisplayOnly => CancellationScope::None,
        };
        Ok((next, scope))
    }

    fn commit(&mut self, snapshot: ControlSnapshotDto) {
        self.snapshot = snapshot;
    }

    fn begin_session(&mut self) -> Result<ControlSnapshotDto, ControlError> {
        bump(&mut self.snapshot.session_generation)?;
        Ok(self.snapshot.clone())
    }

    fn commit_pinned_question_revision(&mut self) -> Result<u64, ControlError> {
        bump(&mut self.snapshot.pinned_question_revision)?;
        Ok(self.snapshot.pinned_question_revision)
    }

    fn fence(
        &self,
        lane: Lane,
        watermark: TranscriptWatermark,
        question_revision: Option<u64>,
    ) -> RequestFence {
        RequestFence {
            process_epoch: self.snapshot.process_epoch,
            session_generation: self.snapshot.session_generation,
            transcript_revision: watermark.transcript_revision,
            control_revision: self.snapshot.control_revision,
            lane_revision: self.snapshot.lane(LaneFamily::of(lane)).revision,
            steering_revision: self.snapshot.steering_revision,
            bank_revision: self.snapshot.bank_revision,
            question_revision,
        }
    }

    fn fence_controls_are_current(&self, lane: Lane, fence: &RequestFence) -> bool {
        let current = &self.snapshot;
        current.enabled_for(lane)
            && fence.process_epoch == current.process_epoch
            && fence.session_generation == current.session_generation
            && fence.control_revision == current.control_revision
            && fence.lane_revision == current.lane(LaneFamily::of(lane)).revision
            && fence.steering_revision == current.steering_revision
            && fence.bank_revision == current.bank_revision
            && (lane != Lane::PinnedQuestion
                || fence.question_revision == Some(current.pinned_question_revision))
    }
}

fn bump(value: &mut u64) -> Result<(), ControlError> {
    *value = value
        .checked_add(1)
        .ok_or(ControlError::GenerationOverflow)?;
    Ok(())
}

/// Monotonic transcript watermark minted only by the coordinator after newly finalized rows arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TranscriptWatermark {
    pub session_generation: u64,
    pub transcript_revision: u64,
    pub finalized_word_tokens: u64,
    pub covered_speech_ms: u64,
    pub finalized_rows: u64,
}

impl TranscriptWatermark {
    fn initial(session_generation: u64) -> Self {
        Self {
            session_generation,
            transcript_revision: 0,
            finalized_word_tokens: 0,
            covered_speech_ms: 0,
            finalized_rows: 0,
        }
    }
}

/// A request plus encrypted-store metadata. Its debug representation delegates to the domain request, whose
/// prompt and rows are redacted; this type deliberately has no serialization implementation.
pub struct RequestSubmission {
    pub recording_id: String,
    pub request: HostedRequest,
    pub request_key: RequestKey,
    pub scope: ProviderScope,
    pub adapter_version: u32,
    pub request_max_output_bytes: usize,
    pub catalog_max_output_bytes: usize,
    pub expected_context_truncated: bool,
    /// A previous process durably reached ResultCached/Applied for this recording. The current
    /// credential-bound key must recover that journal; a cache miss is not permission for new egress.
    pub requires_final_recovery: bool,
}

impl fmt::Debug for RequestSubmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestSubmission")
            .field("recording_id", &self.recording_id)
            .field("request", &self.request)
            .field("request_key", &self.request_key)
            .field("scope", &self.scope)
            .field("adapter_version", &self.adapter_version)
            .field("request_max_output_bytes", &self.request_max_output_bytes)
            .field("catalog_max_output_bytes", &self.catalog_max_output_bytes)
            .field(
                "expected_context_truncated",
                &self.expected_context_truncated,
            )
            .field("requires_final_recovery", &self.requires_final_recovery)
            .finish()
    }
}

impl RequestSubmission {
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate fact of the request, and no caller holds them grouped"
    )]
    pub fn new(
        recording_id: impl Into<String>,
        request: HostedRequest,
        request_key: RequestKey,
        scope: ProviderScope,
        adapter_version: u32,
        request_max_output_bytes: usize,
        catalog_max_output_bytes: usize,
        expected_context_truncated: bool,
    ) -> Result<Self, SubmitError> {
        let recording_id = recording_id.into();
        if recording_id.is_empty()
            || recording_id.len() > 512
            || recording_id.chars().any(char::is_control)
        {
            return Err(SubmitError::InvalidRecordingId);
        }
        if request_max_output_bytes == 0 || catalog_max_output_bytes == 0 {
            return Err(SubmitError::InvalidOutputLimit);
        }
        Ok(Self {
            recording_id,
            request,
            request_key,
            scope,
            adapter_version,
            request_max_output_bytes,
            catalog_max_output_bytes,
            expected_context_truncated,
            requires_final_recovery: false,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SubmitError {
    #[error("the hosted lane is disabled")]
    Disabled,
    #[error("the request lane does not match the submission method")]
    WrongLane,
    #[error("the transcript watermark belongs to another session")]
    StaleWatermark,
    #[error("the request provider/model does not match the exact lane selection")]
    SelectionChanged,
    #[error("request deadline has expired")]
    Deadline,
    #[error("duplicate call id")]
    DuplicateCall,
    #[error("the ad-hoc question FIFO is full")]
    AdHocQueueFull,
    #[error("question text is empty or too large")]
    InvalidQuestion,
    #[error("invalid question subscriptions")]
    InvalidSubscriptions(#[source] crate::subscriptions::SubscriptionError),
    #[error("no such question subscription, or it is not runnable right now")]
    UnknownSubscription,
    #[error("invalid recording id")]
    InvalidRecordingId,
    #[error("invalid output limit")]
    InvalidOutputLimit,
    #[error("coordinator generation overflow")]
    GenerationOverflow,
    #[error("provider is unavailable or blocked")]
    ProviderBlocked,
}

/// Trusted plaintext returned by the encrypted exact store. The coordinator revalidates it against the
/// current immutable request before any application.
#[derive(Clone)]
pub enum ExactLookup {
    Miss,
    Hit(ProviderOutput),
    Corrupt,
}

impl fmt::Debug for ExactLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Miss => f.write_str("Miss"),
            Self::Hit(output) => f.debug_tuple("Hit").field(output).finish(),
            Self::Corrupt => f.write_str("Corrupt"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalJournalState {
    Prepared,
    Dispatched,
    ResultCached,
    Applied,
    Checkpointed,
    Abandoned,
}

#[derive(Clone, PartialEq, Eq)]
pub struct FinalJournalBoundary {
    pub recording_id: String,
    pub request_group_id: corti_postprocess::RequestGroupId,
    pub call_id: CallId,
    pub request_key: RequestKey,
    pub fence: RequestFence,
}

impl fmt::Debug for FinalJournalBoundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FinalJournalBoundary")
            .field("recording_id", &self.recording_id)
            .field("request_group_id", &self.request_group_id)
            .field("call_id", &self.call_id)
            .field("request_key", &self.request_key)
            .field("fence", &self.fence)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalRecoveryRecord {
    pub call_id: CallId,
    pub state: FinalJournalState,
}

pub struct FinalRecoveryHit {
    pub boundary: FinalJournalBoundary,
    pub state: FinalJournalState,
    pub output: ProviderOutput,
    pub terminal: Option<TerminalTelemetryDto>,
}

pub enum FinalRecoveryLookup {
    None,
    Hit(Box<FinalRecoveryHit>),
    /// A recoverable group exists for this recording, but the current credential-bound request key is not
    /// one of its chunks. Repeating provider egress would no longer be crash recovery.
    Mismatch,
}

impl fmt::Debug for FinalRecoveryLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("FinalRecoveryLookup::None"),
            Self::Mismatch => f.write_str("FinalRecoveryLookup::Mismatch"),
            Self::Hit(hit) => f
                .debug_struct("FinalRecoveryLookup::Hit")
                .field("boundary", &hit.boundary)
                .field("state", &hit.state)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FinalRecoveryDirective {
    None,
    ResumePrepared {
        call_id: CallId,
    },
    ResumeEncryptedResult {
        call_id: CallId,
    },
    ResumeCheckpoint {
        call_id: CallId,
    },
    Fallback {
        call_id: CallId,
        code: ErrorCode,
        explicit_retry_required: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcomeDto {
    Completed,
    Failed,
    Canceled,
    Superseded,
    Timeout,
}

/// Content-free terminal telemetry suitable for the encrypted outbox and eventual queue import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalTelemetryDto {
    pub call_id: CallId,
    pub recording_id: String,
    pub request_group_id: corti_postprocess::RequestGroupId,
    pub target_id: Option<corti_postprocess::TargetId>,
    pub lane: Lane,
    pub attempt_no: u64,
    pub fence: RequestFence,
    pub provider: ProviderId,
    pub transport: TransportId,
    pub model: ModelId,
    pub support_tier: SupportTier,
    pub adapter_version: u32,
    pub prompt_version: u32,
    pub output_schema_version: u32,
    pub outcome: TerminalOutcomeDto,
    pub error: Option<ErrorCode>,
    pub provider_request_sent: bool,
    pub late_content_discarded: bool,
    pub cache: CacheObservation,
    pub usage: NormalizedUsage,
    pub cost: CostEstimate,
    pub latency: LatencyFields,
    /// Wall time captured when the call entered the coordinator. Monotonic time remains the scheduling
    /// authority, but durable history needs a process-independent UTC timestamp.
    pub queued_at_unix_ms: i64,
    pub dispatched_at_unix_ms: Option<i64>,
    pub completed_at_unix_ms: i64,
}

/// Validated content remains private to app integration and the encrypted store. Debug output is redacted.
#[derive(Clone, PartialEq, Eq)]
pub enum ValidatedOutput {
    Rewrite {
        rows: Vec<TranscriptRow>,
    },
    Question {
        answer: String,
        cited_row_ids: Vec<corti_postprocess::RowId>,
        context_truncated: bool,
    },
}

impl fmt::Debug for ValidatedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rewrite { rows } => f
                .debug_struct("Rewrite")
                .field("row_count", &rows.len())
                .finish(),
            Self::Question {
                answer,
                cited_row_ids,
                context_truncated,
            } => f
                .debug_struct("Question")
                .field("answer_bytes", &answer.len())
                .field("citation_count", &cited_row_ids.len())
                .field("context_truncated", context_truncated)
                .finish(),
        }
    }
}

impl ValidatedOutput {
    pub fn rewritten_rows(&self) -> Option<&[TranscriptRow]> {
        match self {
            Self::Rewrite { rows } => Some(rows),
            Self::Question { .. } => None,
        }
    }

    pub fn answer(&self) -> Option<&str> {
        match self {
            Self::Rewrite { .. } => None,
            Self::Question { answer, .. } => Some(answer),
        }
    }
}

pub struct StoreCommit<'a> {
    pub request_key: RequestKey,
    pub lane: Lane,
    pub local_cache_mode: LocalCacheMode,
    /// Raw typed provider output is persisted only inside the encrypted store and revalidated on every hit.
    pub cache_output: &'a ProviderOutput,
    pub output: &'a ValidatedOutput,
    pub final_boundary: Option<&'a FinalJournalBoundary>,
    pub telemetry: &'a TerminalTelemetryDto,
}

/// One-owner encrypted store boundary. Implementations must keep result/ledger/recovery content encrypted;
/// only `TerminalTelemetryDto` is permitted in its plaintext outbox.
pub trait EncryptedPostprocessStore: Send {
    fn lookup_exact(&mut self, key: RequestKey) -> Result<ExactLookup, ErrorCode>;
    fn evict_corrupt(&mut self, key: RequestKey) -> Result<(), ErrorCode>;
    fn purge_reusable_cache(&mut self) -> Result<usize, ErrorCode> {
        Ok(0)
    }
    fn prepare_final(
        &mut self,
        boundary: &FinalJournalBoundary,
        output_reserve_bytes: usize,
    ) -> Result<(), ErrorCode>;
    fn prepare_final_group(
        &mut self,
        reservations: &[(FinalJournalBoundary, usize)],
    ) -> Result<(), ErrorCode> {
        for (boundary, output_reserve_bytes) in reservations {
            self.prepare_final(boundary, *output_reserve_bytes)?;
        }
        Ok(())
    }
    /// Persist the conservative ambiguous-dispatch state before a ticket may reach any egress transport.
    fn mark_final_dispatched(&mut self, boundary: &FinalJournalBoundary) -> Result<(), ErrorCode>;
    /// For final calls this must atomically persist encrypted output and move the journal to ResultCached.
    fn commit_validated(&mut self, commit: StoreCommit<'_>) -> Result<(), ErrorCode>;
    fn abandon_final(&mut self, boundary: &FinalJournalBoundary) -> Result<(), ErrorCode>;
    /// Move an entire final chunk group in one durable transaction; partial group publication is forbidden.
    fn mark_final_group_applied(
        &mut self,
        boundaries: &[FinalJournalBoundary],
    ) -> Result<(), ErrorCode>;
    fn mark_final_group_checkpointed(
        &mut self,
        boundaries: &[FinalJournalBoundary],
    ) -> Result<(), ErrorCode>;
    fn recover_final(
        &mut self,
        recording_id: &str,
    ) -> Result<Option<FinalRecoveryRecord>, ErrorCode>;
    fn lookup_final_recovery(
        &mut self,
        _recording_id: &str,
        _request_key: RequestKey,
    ) -> Result<FinalRecoveryLookup, ErrorCode> {
        Ok(FinalRecoveryLookup::None)
    }
    fn recover_final_boundaries(
        &mut self,
        _call_ids: &[CallId],
    ) -> Result<Vec<FinalJournalBoundary>, ErrorCode> {
        Err(ErrorCode::Cache)
    }
    fn record_terminal(&mut self, telemetry: &TerminalTelemetryDto) -> Result<(), ErrorCode>;
}

/// Injected, secret-free provider/auth/catalog directory. Implementations may communicate with dedicated
/// auth/provider workers, but the coordinator never receives a key/token and never performs discovery.
pub fn provider_support_catalog() -> Vec<ProviderDescriptor> {
    [
        corti_postprocess::KnownTransport::VertexDirect,
        corti_postprocess::KnownTransport::OpenAiDirect,
        corti_postprocess::KnownTransport::ChatGptSubscription,
        corti_postprocess::KnownTransport::AnthropicDirect,
        corti_postprocess::KnownTransport::ClaudeSubscription,
        corti_postprocess::KnownTransport::BedrockRuntime,
    ]
    .into_iter()
    .map(corti_postprocess::KnownTransport::descriptor)
    .collect()
}

pub trait ProviderAccess: Send + Sync {
    /// Provider-owned dynamic scope. ChatGPT derives this from the account id inside its credential so a
    /// crash can never pair a new credential with an old persisted cache fence.
    fn connection_scope(
        &self,
        _provider: &ProviderId,
        _transport: &TransportId,
    ) -> Option<ProviderScope> {
        None
    }

    fn descriptor(
        &self,
        provider: &ProviderId,
        transport: &TransportId,
    ) -> Option<ProviderDescriptor>;
    fn credential_state(&self, provider: &ProviderId, transport: &TransportId) -> CredentialState;
    /// Resolve only in response to explicit refresh or selected queued work. The default is sufficient for
    /// injected/direct providers whose projection lookup is already complete and non-networked.
    fn resolve_credential(
        &self,
        provider: &ProviderId,
        transport: &TransportId,
    ) -> CredentialState {
        self.credential_state(provider, transport)
    }
    /// Opaque identity of the credential lease actually selected by `resolve_credential`. Production
    /// overrides this for direct keys and Bedrock; injected providers retain a deterministic scope-bound id.
    fn credential_cache_identity(
        &self,
        provider: &ProviderId,
        transport: &TransportId,
        scope: &ProviderScope,
    ) -> Option<[u8; 32]> {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        digest.update(provider.as_str().as_bytes());
        digest.update(&[0]);
        digest.update(transport.as_str().as_bytes());
        digest.update(&[0]);
        digest.update(scope.connection_scope_id.as_str().as_bytes());
        digest.finish().as_ref().try_into().ok()
    }
    /// Clear cached/rejected credential state after an app-owned secret or account configuration changes.
    /// The default keeps injected and unsupported directories source-compatible.
    fn invalidate_credentials(&self, _provider: &ProviderId, _transport: &TransportId) {}
    fn catalog(
        &self,
        provider: &ProviderId,
        transport: &TransportId,
        scope: &ProviderScope,
    ) -> Result<ModelCatalog, PostprocessError>;
    fn refresh_catalog(
        &self,
        provider: &ProviderId,
        transport: &TransportId,
        scope: &ProviderScope,
    ) -> Result<ModelCatalog, PostprocessError> {
        self.catalog(provider, transport, scope)
    }
    fn invalidate_catalog(&self, _provider: &ProviderId, _transport: &TransportId) {}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderStateDto {
    pub descriptor: ProviderDescriptor,
    pub credential: CredentialState,
    pub models: Vec<ModelDescriptor>,
    /// Service/IAM/quota/model failure remains distinct from token readiness.
    pub service_error: Option<ErrorCode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneStateDto {
    Disabled,
    WaitingForPhrase,
    Debouncing,
    Queued,
    Arming,
    CatchingUp,
    Rewriting,
    Finalizing,
    Clean,
    UsingRaw,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiFenceDto {
    pub process_epoch: ProcessEpoch,
    pub session_generation: u64,
    pub control_revision: u64,
    pub lane_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaneStateEventDto {
    pub lane: Lane,
    pub state: LaneStateDto,
    pub code: Option<ErrorCode>,
    pub fence: UiFenceDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoticeDto {
    pub role: &'static str,
    pub visible_message: &'static str,
    pub episode: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountingFinalityDto {
    Provisional,
    Final,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountingEventDto {
    pub call_id: CallId,
    pub recording_id: String,
    pub lane: Lane,
    pub fence: RequestFence,
    pub finality: AccountingFinalityDto,
    pub usage: NormalizedUsage,
    pub cost: CostEstimate,
    pub late: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CoordinatorEventDto {
    ControlChanged(Box<ControlSnapshotDto>),
    LaneState(LaneStateEventDto),
    ProviderState(Box<ProviderStateDto>),
    Notice(NoticeDto),
    Accounting(Box<AccountingEventDto>),
    Terminal(Box<TerminalTelemetryDto>),
    PersistenceWarning { code: ErrorCode },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionStatusDto {
    Queued,
    WaitingForCredential,
    Running,
    Completed,
    Canceled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuestionSummaryDto {
    pub call_id: CallId,
    pub as_of_revision: u64,
    pub status: QuestionStatusDto,
    pub error: Option<ErrorCode>,
    pub usage: Option<NormalizedUsage>,
    pub cost: Option<CostEstimate>,
}

struct SensitiveText(String);

impl SensitiveText {
    fn new(value: String) -> Self {
        Self(value)
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for SensitiveText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SensitiveText")
            .field("bytes", &self.0.len())
            .finish()
    }
}

#[derive(Debug)]
struct AdHocEntry {
    call_id: CallId,
    as_of_revision: u64,
    question: SensitiveText,
    answer: Option<SensitiveText>,
    status: QuestionStatusDto,
    error: Option<ErrorCode>,
    usage: Option<NormalizedUsage>,
    cost: Option<CostEstimate>,
}

/// Borrowed content view for the assistant UI. It is intentionally non-serializable and redacted in Debug;
/// an eventual Tauri command must copy it only into the intended live window response.
pub struct QuestionContent<'a> {
    pub question: &'a str,
    pub answer: Option<&'a str>,
}

impl fmt::Debug for QuestionContent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuestionContent")
            .field("question_bytes", &self.question.len())
            .field("answer_bytes", &self.answer.map(str::len))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueStage {
    NeedsCache,
    NeedsAuth,
    WaitingCredential,
    WaitingVertex,
    ReadyForCatalog,
    PreparingProvider,
    WaitingIdentical,
    WaitingFinalReservation,
    Prepared,
}

struct QueuedCall {
    sequence: u64,
    queued_at_micros: u64,
    queued_at_unix_ms: i64,
    eligible_at_micros: u64,
    watermark: TranscriptWatermark,
    descriptor: ProviderDescriptor,
    submission: RequestSubmission,
    stage: QueueStage,
    final_prepared: bool,
}

impl fmt::Debug for QueuedCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueuedCall")
            .field("sequence", &self.sequence)
            .field("queued_at_micros", &self.queued_at_micros)
            .field("queued_at_unix_ms", &self.queued_at_unix_ms)
            .field("eligible_at_micros", &self.eligible_at_micros)
            .field("watermark", &self.watermark)
            .field("descriptor", &self.descriptor)
            .field("submission", &self.submission)
            .field("stage", &self.stage)
            .field("final_prepared", &self.final_prepared)
            .finish()
    }
}

/// Runtime state of one question subscription. The spec is what the owner saved; the rest is per
/// session and never persisted.
#[derive(Debug)]
struct SubscriptionState {
    spec: SubscriptionSpec,
    /// Progress at the moment the last accepted submission was built; runs are judged against it.
    baseline: ProgressLedger,
    /// The baseline before the current queued submission, restored if that call never dispatches.
    baseline_before_submit: Option<ProgressLedger>,
    run_count: u64,
    last_dispatched_at_micros: Option<u64>,
    /// `asked_of_me` only: a Them row passed the question pre-filter since the last run.
    cue_seen: bool,
    /// "Catch up now": run at the next opportunity regardless of thresholds and quiet.
    force_due: bool,
    /// Not offered again before this instant (set after a refused submission).
    defer_until_micros: u64,
}

impl SubscriptionState {
    fn new(spec: SubscriptionSpec) -> Self {
        Self {
            spec,
            baseline: ProgressLedger::default(),
            baseline_before_submit: None,
            run_count: 0,
            last_dispatched_at_micros: None,
            cue_seen: false,
            force_due: false,
            defer_until_micros: 0,
        }
    }

    fn reset_for_session(&mut self) {
        self.baseline = ProgressLedger::default();
        self.baseline_before_submit = None;
        self.run_count = 0;
        self.last_dispatched_at_micros = None;
        self.cue_seen = false;
        self.force_due = false;
        self.defer_until_micros = 0;
    }
}

/// Content-free per-subscription status for the assistant view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubscriptionStatusDto {
    pub id: SubscriptionId,
    pub run_count: u64,
    /// A call for this subscription is queued or running.
    pub in_flight: bool,
    /// The subscription has met its thresholds and will run once its quiet period passes.
    pub pending: bool,
}

struct TransientResult {
    output: ProviderOutput,
    remaining_waiters: usize,
}

#[derive(Clone)]
struct AwaitingFinalApply {
    boundary: FinalJournalBoundary,
    application_fence: RequestFence,
    terminal: TerminalTelemetryDto,
}

#[derive(Debug)]
struct ActiveCall {
    sequence: u64,
    request_key: RequestKey,
    recording_id: String,
    context: EventContext,
    cancel: CancellationToken,
    descriptor: ProviderDescriptor,
    final_boundary: Option<FinalJournalBoundary>,
    provider_request_sent: bool,
    dispatch_started_at_micros: Option<u64>,
    dispatched_at_unix_ms: Option<i64>,
    first_text_seen: bool,
    /// Bounded raw prefix of a streamed question answer (JSON), for partial display only.
    partial_stream: Option<String>,
    observed_terminal_usage: Option<NormalizedUsage>,
    model: ModelId,
    region: Option<String>,
    deadline: MonotonicDeadline,
}

/// Provider worker ticket. It owns the immutable request until completion, allowing late completions to
/// retain all content-free telemetry even after the request was canceled. It has no serialization surface.
pub struct DispatchTicket {
    sequence: u64,
    call: Arc<RequestSubmission>,
    descriptor: ProviderDescriptor,
    cancel: CancellationToken,
    queued_at_micros: u64,
    queued_at_unix_ms: i64,
}

impl fmt::Debug for DispatchTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DispatchTicket")
            .field("sequence", &self.sequence)
            .field("call_id", &self.call.request.call_id)
            .field("lane", &self.call.request.lane)
            .field("descriptor", &self.descriptor)
            .field("cancel", &self.cancel)
            .field("queued_at_micros", &self.queued_at_micros)
            .field("queued_at_unix_ms", &self.queued_at_unix_ms)
            .finish()
    }
}

impl DispatchTicket {
    pub fn request(&self) -> &HostedRequest {
        &self.call.request
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Execute only on a dedicated provider worker. The adapter is injected; this helper creates no
    /// transport and refuses descriptor substitution.
    pub fn execute_with(
        &self,
        adapter: &mut dyn ProviderAdapter,
        sink: &dyn ProviderEventSink,
    ) -> Result<corti_postprocess::ProviderTerminal, PostprocessError> {
        if adapter.descriptor() != self.descriptor {
            return Err(ErrorCode::PolicyBlocked.into());
        }
        adapter.execute(&self.call.request, &self.cancel, sink)
    }
}

/// Content-bearing result ready for the narrow live/pipeline integration boundary. Final output is always
/// recovery-committed before this value exists. Debug output cannot reveal replacement/answer text.
pub struct ApplyReady {
    pub call_id: CallId,
    /// Differs only when an encrypted Final journal from an earlier process is being resumed.
    pub journal_call_id: Option<CallId>,
    pub lane: Lane,
    pub fence: RequestFence,
    pub output: ValidatedOutput,
    pub recovery_committed: bool,
}

impl fmt::Debug for ApplyReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApplyReady")
            .field("call_id", &self.call_id)
            .field("journal_call_id", &self.journal_call_id)
            .field("lane", &self.lane)
            .field("fence", &self.fence)
            .field("output", &self.output)
            .field("recovery_committed", &self.recovery_committed)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ProviderPrepareSpec {
    pub provider: ProviderId,
    pub transport: TransportId,
    pub scope: ProviderScope,
    /// Vertex has its own asynchronous credential state machine; once it is Ready, catalog preparation uses
    /// that projection instead of asking the generic directory to rediscover ADC.
    pub credential_override: Option<CredentialState>,
    pub force_refresh: bool,
}

#[derive(Debug, Clone)]
pub struct QueuedProviderPrepare {
    pub call_id: CallId,
    pub spec: ProviderPrepareSpec,
}

#[derive(Debug, Clone)]
pub struct ProviderPreparation {
    pub credential: CredentialState,
    pub projected_credential: CredentialState,
    pub credential_identity: Option<[u8; 32]>,
    pub catalog: Result<ModelCatalog, ErrorCode>,
}

pub fn prepare_provider(
    providers: &dyn ProviderAccess,
    spec: &ProviderPrepareSpec,
) -> ProviderPreparation {
    let credential = spec
        .credential_override
        .clone()
        .unwrap_or_else(|| providers.resolve_credential(&spec.provider, &spec.transport));
    let credential_identity = matches!(credential, CredentialState::Ready { .. })
        .then(|| providers.credential_cache_identity(&spec.provider, &spec.transport, &spec.scope))
        .flatten();
    let catalog = if matches!(credential, CredentialState::Ready { .. }) {
        let result = if spec.force_refresh {
            providers.refresh_catalog(&spec.provider, &spec.transport, &spec.scope)
        } else {
            providers.catalog(&spec.provider, &spec.transport, &spec.scope)
        };
        result.map_err(|error| error.code)
    } else {
        Ok(ModelCatalog { models: Vec::new() })
    };
    let sampled = providers.credential_state(&spec.provider, &spec.transport);
    let projected_credential = if spec.credential_override.is_some()
        || matches!(sampled, CredentialState::Absent)
            && matches!(credential, CredentialState::Ready { .. })
    {
        credential.clone()
    } else {
        sampled
    };
    ProviderPreparation {
        credential,
        projected_credential,
        credential_identity,
        catalog,
    }
}

#[derive(Debug)]
pub enum DispatchOutcome {
    Prepare(QueuedProviderPrepare),
    Ticket(DispatchTicket),
    CacheApply(ApplyReady),
    Waiting,
    Backpressured,
    Failed { call_id: CallId, code: ErrorCode },
    Empty,
}

#[derive(Debug)]
pub enum CompletionOutcome {
    Apply(ApplyReady),
    Discarded { call_id: CallId, code: ErrorCode },
    Failed { call_id: CallId, code: ErrorCode },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CoordinatorError {
    #[error("provider event does not match an active request")]
    UnknownCall,
    #[error("provider event context does not match the immutable request")]
    EventFenceMismatch,
    #[error("Vertex resolver completion is stale")]
    StaleVertexAttempt,
    #[error("encrypted post-processing store failed: {0}")]
    Store(ErrorCode),
    #[error("final application fence is stale")]
    StaleApplication,
}

impl From<VertexResolverError> for CoordinatorError {
    fn from(_: VertexResolverError) -> Self {
        Self::StaleVertexAttempt
    }
}

/// Pure/injected coordinator. Drive it from its dedicated app thread; provider calls execute from tickets on
/// separate bounded workers. None of its submission methods are intended for HAL/capture threads—those use
/// [`CoordinatorIngress::try_send`] below.
pub struct PostprocessCoordinator {
    clock: Arc<dyn CoordinatorClock>,
    digest_key: Arc<DigestKey>,
    control: PostprocessControl,
    persistence: Box<dyn ControlPersistence>,
    store: Box<dyn EncryptedPostprocessStore>,
    providers: Arc<dyn ProviderAccess>,
    pricing: Arc<dyn PricingCatalog>,
    vertex: VertexCredentialResolver,
    provider_states: HashMap<(ProviderId, TransportId), ProviderStateDto>,
    queue: VecDeque<QueuedCall>,
    active: HashMap<CallId, ActiveCall>,
    transient_results: HashMap<RequestKey, TransientResult>,
    pending_live_applications: HashMap<CallId, TerminalTelemetryDto>,
    next_sequence: u64,
    next_question_revision: u64,
    watermark: TranscriptWatermark,
    last_progress_at_micros: u64,
    progress: ProgressLedger,
    subscriptions: BTreeMap<SubscriptionId, SubscriptionState>,
    ad_hoc: VecDeque<AdHocEntry>,
    awaiting_final_apply: HashMap<CallId, AwaitingFinalApply>,
    events: VecDeque<CoordinatorEventDto>,
    deadlines: LaneDeadlines,
}

impl fmt::Debug for PostprocessCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostprocessCoordinator")
            .field("control", &self.control.snapshot())
            .field("provider_state_count", &self.provider_states.len())
            .field("queued", &self.queue.len())
            .field("active", &self.active.len())
            .field("watermark", &self.watermark)
            .field("progress", &self.progress)
            .field("subscription_count", &self.subscriptions.len())
            .field("ad_hoc_count", &self.ad_hoc.len())
            .field("awaiting_final_apply", &self.awaiting_final_apply.len())
            .field("event_count", &self.events.len())
            .finish()
    }
}

impl PostprocessCoordinator {
    pub fn new(
        process_epoch: ProcessEpoch,
        clock: Arc<dyn CoordinatorClock>,
        digest_key: Arc<DigestKey>,
        persistence: Box<dyn ControlPersistence>,
        store: Box<dyn EncryptedPostprocessStore>,
        providers: Box<dyn ProviderAccess>,
        pricing: Arc<dyn PricingCatalog>,
    ) -> Self {
        Self::new_with_snapshot(
            ControlSnapshotDto::defaults(process_epoch),
            Vec::new(),
            clock,
            digest_key,
            persistence,
            store,
            providers,
            pricing,
        )
    }

    /// Restore the already-validated, secret-free hosted document at process startup. This avoids replaying
    /// Settings patches (and rewriting the file) merely to seed runtime state. Callers must always supply
    /// the current process epoch; stale persisted epochs are never accepted.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate fact of the request, and no caller holds them grouped"
    )]
    pub fn new_with_snapshot(
        snapshot: ControlSnapshotDto,
        subscriptions: Vec<SubscriptionSpec>,
        clock: Arc<dyn CoordinatorClock>,
        digest_key: Arc<DigestKey>,
        persistence: Box<dyn ControlPersistence>,
        store: Box<dyn EncryptedPostprocessStore>,
        providers: Box<dyn ProviderAccess>,
        pricing: Arc<dyn PricingCatalog>,
    ) -> Self {
        let providers: Arc<dyn ProviderAccess> = Arc::from(providers);
        let session_generation = snapshot.session_generation;
        let control = PostprocessControl { snapshot };
        let vertex = VertexCredentialResolver::new(Box::new(VertexClock(Arc::clone(&clock))));
        let provider_states = provider_support_catalog()
            .into_iter()
            .map(|descriptor| {
                let credential = match descriptor.support_tier {
                    SupportTier::Blocked => CredentialState::Unsupported {
                        code: ErrorCode::PolicyBlocked,
                    },
                    SupportTier::Documented | SupportTier::Experimental => {
                        providers.credential_state(&descriptor.provider, &descriptor.transport)
                    }
                };
                (
                    (descriptor.provider.clone(), descriptor.transport.clone()),
                    ProviderStateDto {
                        descriptor,
                        credential,
                        models: Vec::new(),
                        service_error: None,
                    },
                )
            })
            .collect();
        Self {
            clock,
            digest_key,
            control,
            persistence,
            store,
            providers,
            pricing,
            vertex,
            provider_states,
            queue: VecDeque::new(),
            active: HashMap::new(),
            transient_results: HashMap::new(),
            pending_live_applications: HashMap::new(),
            next_sequence: 1,
            next_question_revision: 1,
            watermark: TranscriptWatermark::initial(session_generation),
            last_progress_at_micros: 0,
            progress: ProgressLedger::default(),
            subscriptions: subscriptions
                .into_iter()
                .filter(|spec| spec.validate().is_ok())
                .map(|spec| (spec.id.clone(), SubscriptionState::new(spec)))
                .collect(),
            ad_hoc: VecDeque::new(),
            awaiting_final_apply: HashMap::new(),
            events: VecDeque::new(),
            deadlines: LaneDeadlines::default(),
        }
    }

    pub fn control_snapshot(&self) -> &ControlSnapshotDto {
        self.control.snapshot()
    }

    pub fn provider_states(&self) -> impl Iterator<Item = &ProviderStateDto> {
        self.provider_states.values()
    }

    pub fn provider_connection_scope(
        &self,
        provider: &ProviderId,
        transport: &TransportId,
    ) -> Option<ProviderScope> {
        self.providers.connection_scope(provider, transport)
    }

    pub fn provider_access(&self) -> Arc<dyn ProviderAccess> {
        Arc::clone(&self.providers)
    }

    pub fn watermark(&self) -> TranscriptWatermark {
        self.watermark
    }

    pub fn purge_reusable_cache(&mut self) -> Result<usize, ErrorCode> {
        self.store.purge_reusable_cache()
    }

    /// Explicit Settings refresh. Catalog discovery remains injected and returns only typed descriptors;
    /// credential bytes and provider response bodies can never cross this boundary.
    pub fn refresh_provider(
        &mut self,
        provider: &ProviderId,
        transport: &TransportId,
        scope: &ProviderScope,
    ) -> Result<ProviderStateDto, ErrorCode> {
        let descriptor = self
            .providers
            .descriptor(provider, transport)
            .ok_or(ErrorCode::PolicyBlocked)?;
        if descriptor.support_tier == SupportTier::Blocked || !descriptor.adapter_available {
            return Err(ErrorCode::PolicyBlocked);
        }
        let credential = if descriptor.transport
            == corti_postprocess::KnownTransport::VertexDirect
                .descriptor()
                .transport
        {
            self.vertex.state().credential_state()
        } else {
            self.providers.resolve_credential(provider, transport)
        };
        // A catalog failure is published on the card before it is returned. Reporting it only as a command
        // error left the pane saying "no models" for causes — an unbuildable connection scope, a region the
        // adapter was not built for — that say nothing about the catalog being empty.
        let catalog = match &credential {
            CredentialState::Ready { .. } => self
                .providers
                .refresh_catalog(provider, transport, scope)
                .map(|catalog| catalog.models)
                .map_err(|error| error.code),
            CredentialState::Absent
            | CredentialState::Resolving
            | CredentialState::AwaitingUser
            | CredentialState::DeviceAuthorization { .. }
            | CredentialState::Refreshing
            | CredentialState::Rejected
            | CredentialState::Unsupported { .. }
            | CredentialState::Error { .. } => Ok(Vec::new()),
        };
        let state = ProviderStateDto {
            descriptor: descriptor.clone(),
            credential,
            models: catalog.clone().unwrap_or_default(),
            service_error: catalog.as_ref().err().copied(),
        };
        self.provider_states.insert(
            (descriptor.provider.clone(), descriptor.transport.clone()),
            state.clone(),
        );
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state.clone())));
        catalog.map(|_| state)
    }

    /// Install a worker-produced explicit refresh without repeating credential/catalog I/O on the serial
    /// coordinator. Settings, cancellation, and deadline ticks remain serviceable while the worker is slow.
    pub fn complete_provider_refresh(
        &mut self,
        spec: &ProviderPrepareSpec,
        preparation: ProviderPreparation,
    ) -> Result<ProviderStateDto, ErrorCode> {
        let descriptor = self
            .providers
            .descriptor(&spec.provider, &spec.transport)
            .ok_or(ErrorCode::PolicyBlocked)?;
        if descriptor.support_tier == SupportTier::Blocked || !descriptor.adapter_available {
            return Err(ErrorCode::PolicyBlocked);
        }
        let catalog = if matches!(preparation.credential, CredentialState::Ready { .. }) {
            preparation.catalog.map(|catalog| {
                if matches!(
                    preparation.projected_credential,
                    CredentialState::Ready { .. }
                ) {
                    catalog.models
                } else {
                    Vec::new()
                }
            })
        } else {
            Ok(Vec::new())
        };
        let state = ProviderStateDto {
            descriptor: descriptor.clone(),
            credential: preparation.projected_credential,
            models: catalog.clone().unwrap_or_default(),
            service_error: catalog.as_ref().err().copied(),
        };
        self.provider_states.insert(
            (descriptor.provider.clone(), descriptor.transport.clone()),
            state.clone(),
        );
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state.clone())));
        catalog.map(|_| state)
    }

    /// Refresh only the secret-free credential projection. Device authorization uses this while a human
    /// completes the browser step; catalog discovery waits for both authorization and a persisted scope.
    pub fn sync_provider_credential(
        &mut self,
        provider: &ProviderId,
        transport: &TransportId,
    ) -> Result<ProviderStateDto, ErrorCode> {
        let descriptor = self
            .providers
            .descriptor(provider, transport)
            .ok_or(ErrorCode::PolicyBlocked)?;
        if descriptor.support_tier == SupportTier::Blocked {
            return Err(ErrorCode::PolicyBlocked);
        }
        let credential = if transport
            == &corti_postprocess::KnownTransport::VertexDirect
                .descriptor()
                .transport
        {
            self.vertex.state().credential_state()
        } else {
            self.providers.credential_state(provider, transport)
        };
        let models = if matches!(credential, CredentialState::Ready { .. }) {
            self.provider_states
                .get(&(provider.clone(), transport.clone()))
                .map(|state| state.models.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let state = ProviderStateDto {
            descriptor: descriptor.clone(),
            credential,
            models,
            service_error: None,
        };
        self.provider_states.insert(
            (descriptor.provider.clone(), descriptor.transport.clone()),
            state.clone(),
        );
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state.clone())));
        Ok(state)
    }

    pub fn take_events(&mut self) -> Vec<CoordinatorEventDto> {
        self.events.drain(..).collect()
    }

    pub fn apply_patch(&mut self, patch: ControlPatch) -> Result<PatchOutcome, ControlError> {
        let (proposed, scope) = self.control.preview(&patch)?;
        if proposed == *self.control.snapshot() {
            return Ok(PatchOutcome::Unchanged(proposed));
        }
        self.validate_control(&proposed)?;

        let disable_first = matches!(
            patch,
            ControlPatch::SetMaster(false)
                | ControlPatch::SetLaneEnabled { enabled: false, .. }
                | ControlPatch::SetPinnedAuto(false)
        );
        // These payloads are persisted by their narrow owner before this fence-only patch reaches the
        // coordinator (hosted preferences for scope/default steering, private word-bank document for bank).
        // Session steering is intentionally memory-only. Rewriting hosted.toml here adds no durability and
        // could leave newly persisted semantics active under an old fence if that unrelated write failed.
        let externally_persisted = matches!(
            patch,
            ControlPatch::ProviderScopeChanged
                | ControlPatch::SteeringChanged
                | ControlPatch::BankChanged
                | ControlPatch::SessionSteeringChanged
        );

        if disable_first {
            self.control.commit(proposed.clone());
            self.cancel_scope(scope);
            self.push_event(CoordinatorEventDto::ControlChanged(Box::new(
                proposed.clone(),
            )));
            if let Err(error) = self.persistence.persist(&proposed) {
                self.push_event(CoordinatorEventDto::PersistenceWarning { code: error });
                return Ok(PatchOutcome::DisabledForSession {
                    snapshot: proposed,
                    error,
                });
            }
        } else {
            if !externally_persisted {
                self.persistence
                    .persist(&proposed)
                    .map_err(ControlError::Persistence)?;
            }
            self.control.commit(proposed.clone());
            self.cancel_scope(scope);
            self.push_event(CoordinatorEventDto::ControlChanged(Box::new(
                proposed.clone(),
            )));
        }
        Ok(PatchOutcome::Applied(proposed))
    }

    fn validate_control(&mut self, snapshot: &ControlSnapshotDto) -> Result<(), ControlError> {
        if snapshot.master_enabled && !snapshot.egress_acknowledged {
            return Err(ControlError::EgressNotAcknowledged);
        }
        for lane in [&snapshot.live, &snapshot.final_lane, &snapshot.questions] {
            if !lane.selection.is_complete() && !lane.selection.is_all_none() {
                return Err(ControlError::PartialLaneSelection);
            }
            if lane.enabled && !lane.selection.is_complete() {
                return Err(ControlError::IncompleteLaneSelection);
            }
            let (Some(provider), Some(transport)) = (
                lane.selection.provider.as_ref(),
                lane.selection.transport.as_ref(),
            ) else {
                continue;
            };
            let Some(descriptor) = self.providers.descriptor(provider, transport) else {
                return Err(ControlError::ProviderUnavailable);
            };
            if descriptor.support_tier == SupportTier::Blocked || !descriptor.adapter_available {
                return Err(ControlError::ProviderBlocked);
            }
        }
        Ok(())
    }

    pub fn begin_session(&mut self) -> Result<ControlSnapshotDto, ControlError> {
        self.cancel_scope(CancellationScope::All(CancellationReason::SessionEnded));
        let pending_live = self
            .pending_live_applications
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for call_id in pending_live {
            noted(
                self.acknowledge_live_application(&call_id, Err(ErrorCode::Superseded)),
                "acknowledge_live_application",
            );
        }
        let snapshot = self.control.begin_session()?;
        self.queue.clear();
        self.ad_hoc.clear();
        for awaiting in self.awaiting_final_apply.values() {
            noted(
                self.store.abandon_final(&awaiting.boundary),
                "abandon_final",
            );
        }
        self.awaiting_final_apply.clear();
        self.vertex.clear_pending();
        self.watermark = TranscriptWatermark::initial(snapshot.session_generation);
        self.progress = ProgressLedger::default();
        for state in self.subscriptions.values_mut() {
            state.reset_for_session();
        }
        self.last_progress_at_micros = self.clock.monotonic_micros();
        self.push_event(CoordinatorEventDto::ControlChanged(Box::new(
            snapshot.clone(),
        )));
        Ok(snapshot)
    }

    /// Assign the next transcript revision and compute meaningful pinned progress from newly finalized rows.
    pub fn observe_finalized_rows(
        &mut self,
        rows: &[TranscriptRow],
    ) -> Result<TranscriptWatermark, SubmitError> {
        if rows.is_empty() {
            return Ok(self.watermark);
        }
        self.watermark.transcript_revision = self
            .watermark
            .transcript_revision
            .checked_add(1)
            .ok_or(SubmitError::GenerationOverflow)?;
        let words = rows.iter().try_fold(0u64, |sum, row| {
            let count = u64::try_from(row.text.unicode_words().count())
                .map_err(|std::num::TryFromIntError { .. }| SubmitError::GenerationOverflow)?;
            sum.checked_add(count)
                .ok_or(SubmitError::GenerationOverflow)
        })?;
        let speech_ms = rows.iter().try_fold(0u64, |sum, row| {
            let duration = row.end_ms.saturating_sub(row.start_ms);
            sum.checked_add(duration)
                .ok_or(SubmitError::GenerationOverflow)
        })?;
        self.watermark.finalized_word_tokens = self
            .watermark
            .finalized_word_tokens
            .checked_add(words)
            .ok_or(SubmitError::GenerationOverflow)?;
        self.watermark.covered_speech_ms = self
            .watermark
            .covered_speech_ms
            .checked_add(speech_ms)
            .ok_or(SubmitError::GenerationOverflow)?;
        self.watermark.finalized_rows = self
            .watermark
            .finalized_rows
            .checked_add(rows.len() as u64)
            .ok_or(SubmitError::GenerationOverflow)?;
        self.last_progress_at_micros = self.clock.monotonic_micros();
        self.progress.observe(rows, self.last_progress_at_micros);
        for state in self.subscriptions.values_mut() {
            if state.spec.preset == SubscriptionPreset::AskedOfMe
                && !state.cue_seen
                && rows_contain_question_for_me(rows, &state.spec.name_hints)
            {
                state.cue_seen = true;
            }
        }
        Ok(self.watermark)
    }

    /// Replace the saved subscription set. A subscription whose question, preset or context changed (or
    /// that is new) has its in-flight work canceled and its progress baseline reset so the transcript
    /// already on screen is answered; unchanged ones keep their state. Bumps the question revision so
    /// every earlier subscription call is fenced out.
    pub fn set_subscriptions(&mut self, specs: Vec<SubscriptionSpec>) -> Result<(), SubmitError> {
        validate_set(&specs).map_err(SubmitError::InvalidSubscriptions)?;
        let mut next: BTreeMap<SubscriptionId, SubscriptionState> = BTreeMap::new();
        for spec in specs {
            let state = match self.subscriptions.remove(&spec.id) {
                Some(mut existing) if !existing.spec.changes_question(&spec) => {
                    existing.spec = spec;
                    existing
                }
                Some(mut existing) => {
                    self.cancel_subscription(&existing.spec.id, CancellationReason::Superseded);
                    existing.spec = spec;
                    existing.baseline = ProgressLedger::default();
                    existing.baseline_before_submit = None;
                    existing.cue_seen = false;
                    existing.force_due = false;
                    existing.defer_until_micros = 0;
                    existing
                }
                None => SubscriptionState::new(spec),
            };
            next.insert(state.spec.id.clone(), state);
        }
        let removed: Vec<SubscriptionId> = self.subscriptions.keys().cloned().collect();
        for id in removed {
            self.cancel_subscription(&id, CancellationReason::Superseded);
        }
        self.subscriptions = next;
        self.control
            .commit_pinned_question_revision()
            .map_err(|error| noted_as(&error, SubmitError::GenerationOverflow))?;
        self.push_event(CoordinatorEventDto::ControlChanged(Box::new(
            self.control.snapshot().clone(),
        )));
        Ok(())
    }

    pub fn subscription_specs(&self) -> impl Iterator<Item = &SubscriptionSpec> {
        self.subscriptions.values().map(|state| &state.spec)
    }

    pub fn subscription_spec(&self, id: &SubscriptionId) -> Option<&SubscriptionSpec> {
        self.subscriptions.get(id).map(|state| &state.spec)
    }

    pub fn subscription_statuses(&self) -> Vec<SubscriptionStatusDto> {
        let now = self.clock.monotonic_micros();
        self.subscriptions
            .values()
            .map(|state| SubscriptionStatusDto {
                id: state.spec.id.clone(),
                run_count: state.run_count,
                in_flight: self.subscription_in_flight(&state.spec.id),
                pending: self.subscription_thresholds_met(state, now)
                    && self.control.snapshot().enabled_for(Lane::PinnedQuestion)
                    && self.control.snapshot().pinned_auto_enabled,
            })
            .collect()
    }

    pub fn subscription_run_count(&self, id: &SubscriptionId) -> u64 {
        self.subscriptions
            .get(id)
            .map_or(0, |state| state.run_count)
    }

    /// "Catch up now": run the subscription at the next opportunity whatever the thresholds say. A call
    /// already in flight is left to finish; the forced run follows it.
    pub fn run_subscription_now(&mut self, id: &SubscriptionId) -> Result<(), SubmitError> {
        let state = self
            .subscriptions
            .get_mut(id)
            .ok_or(SubmitError::UnknownSubscription)?;
        state.force_due = true;
        state.defer_until_micros = 0;
        Ok(())
    }

    /// Hold a subscription back (after its submission was refused) so the app is not asked to rebuild
    /// it every tick.
    pub fn defer_subscription(&mut self, id: &SubscriptionId, micros: u64) {
        if let Some(state) = self.subscriptions.get_mut(id) {
            state.defer_until_micros = self.clock.monotonic_micros().saturating_add(micros);
        }
    }

    fn subscription_in_flight(&self, id: &SubscriptionId) -> bool {
        let matches = |target: Option<&corti_postprocess::TargetId>| {
            target.is_some_and(|target| target.as_str() == id.as_str())
        };
        self.queue.iter().any(|queued| {
            queued.submission.request.lane == Lane::PinnedQuestion
                && matches(queued.submission.request.target_id.as_ref())
        }) || self.active.values().any(|active| {
            active.context.lane == Lane::PinnedQuestion
                && matches(active.context.target_id.as_ref())
        })
    }

    /// Thresholds only (not quiet, spacing, or in-flight state): enough relevant progress since the
    /// baseline, plus the `asked_of_me` cue, or an explicit "run now".
    fn subscription_thresholds_met(&self, state: &SubscriptionState, _now: u64) -> bool {
        if state.force_due {
            return true;
        }
        if !state.spec.enabled {
            return false;
        }
        if !meaningful_progress(&state.spec.trigger, &state.baseline, &self.progress) {
            return false;
        }
        state.spec.preset != SubscriptionPreset::AskedOfMe || state.cue_seen
    }

    /// The subscriptions the app should build and submit right now: enabled, automatic questions on,
    /// thresholds met, quiet period and minimum spacing elapsed, nothing in flight for the same id, and
    /// not deferred. Order is by id so the app's work is deterministic.
    pub fn due_subscriptions(&self, now: u64) -> Vec<SubscriptionId> {
        let control = self.control.snapshot();
        if !control.enabled_for(Lane::PinnedQuestion) || !control.pinned_auto_enabled {
            return Vec::new();
        }
        self.subscriptions
            .values()
            .filter(|state| now >= state.defer_until_micros)
            .filter(|state| !self.subscription_in_flight(&state.spec.id))
            .filter(|state| self.subscription_thresholds_met(state, now))
            .filter(|state| {
                if state.force_due {
                    return true;
                }
                let trigger = &state.spec.trigger;
                let quiet_since = self.progress.last_progress_at(trigger.on_speakers);
                let quiet_ok = now.saturating_sub(quiet_since) >= trigger.quiet_micros;
                let spacing_ok = state
                    .last_dispatched_at_micros
                    .is_none_or(|last| now.saturating_sub(last) >= trigger.min_interval_micros);
                quiet_ok && spacing_ok
            })
            .map(|state| state.spec.id.clone())
            .collect()
    }

    /// Submit the request the app built for a due subscription. The request must be on the
    /// `PinnedQuestion` lane and carry the subscription id as its `target_id`. It is fenced with the
    /// current question revision and runs FIFO behind other subscription work.
    pub fn submit_subscription(
        &mut self,
        id: &SubscriptionId,
        submission: RequestSubmission,
        watermark: TranscriptWatermark,
    ) -> Result<(), SubmitError> {
        if submission.request.lane != Lane::PinnedQuestion {
            return Err(SubmitError::WrongLane);
        }
        if submission
            .request
            .target_id
            .as_ref()
            .is_none_or(|target| target.as_str() != id.as_str())
        {
            return Err(SubmitError::UnknownSubscription);
        }
        if !self.subscriptions.contains_key(id) || self.subscription_in_flight(id) {
            return Err(SubmitError::UnknownSubscription);
        }
        self.validate_submission(&submission, watermark, Lane::PinnedQuestion)?;
        let question_revision = self.control.snapshot().pinned_question_revision;
        self.enqueue(submission, watermark, Some(question_revision), 0)?;
        let progress = self.progress;
        if let Some(state) = self.subscriptions.get_mut(id) {
            state.baseline_before_submit = Some(state.baseline);
            state.baseline = progress;
            state.cue_seen = false;
            state.force_due = false;
        }
        Ok(())
    }

    /// Cancel every queued or active call of one subscription.
    fn cancel_subscription(&mut self, id: &SubscriptionId, reason: CancellationReason) {
        let matches = |lane: Lane, target: Option<&corti_postprocess::TargetId>| {
            lane == Lane::PinnedQuestion
                && target.is_some_and(|target| target.as_str() == id.as_str())
        };
        for active in self.active.values() {
            if matches(active.context.lane, active.context.target_id.as_ref()) {
                active.cancel.cancel(reason);
            }
        }
        let mut retained = VecDeque::with_capacity(self.queue.len());
        let mut removed = Vec::new();
        while let Some(queued) = self.queue.pop_front() {
            if matches(
                queued.submission.request.lane,
                queued.submission.request.target_id.as_ref(),
            ) {
                removed.push(queued);
            } else {
                retained.push_back(queued);
            }
        }
        self.queue = retained;
        for queued in removed {
            self.finish_queued_canceled(&queued, reason);
        }
    }

    /// A subscription call that left the queue without dispatching gives its progress back so the
    /// next tick can offer the subscription again.
    fn restore_subscription_baseline(&mut self, request: &HostedRequest) {
        if request.lane != Lane::PinnedQuestion {
            return;
        }
        let Some(target) = request.target_id.as_ref() else {
            return;
        };
        let Ok(id) = SubscriptionId::new(target.as_str()) else {
            return;
        };
        if let Some(state) = self.subscriptions.get_mut(&id)
            && let Some(previous) = state.baseline_before_submit.take()
        {
            state.baseline = previous;
        }
    }

    /// The presentable prefix of a running question call's streamed answer, if any text has arrived.
    pub fn partial_answer(&self, call_id: &CallId) -> Option<String> {
        self.active
            .get(call_id)
            .and_then(|active| active.partial_stream.as_deref())
            .and_then(partial_answer_from_json_prefix)
    }

    pub fn submit_live(
        &mut self,
        submission: RequestSubmission,
        watermark: TranscriptWatermark,
    ) -> Result<(), SubmitError> {
        self.submit_auto(
            submission,
            watermark,
            Lane::Live,
            self.deadlines.live_debounce_micros,
            None,
        )
    }

    pub fn submit_final(
        &mut self,
        submission: RequestSubmission,
        watermark: TranscriptWatermark,
    ) -> Result<(), SubmitError> {
        self.submit_auto(submission, watermark, Lane::Final, 0, None)
    }

    pub fn submit_ad_hoc(
        &mut self,
        submission: RequestSubmission,
        watermark: TranscriptWatermark,
        question: String,
    ) -> Result<(), SubmitError> {
        if submission.request.lane != Lane::AdHocQuestion {
            return Err(SubmitError::WrongLane);
        }
        if question.trim().is_empty()
            || question.len() > MAX_QUESTION_TEXT_BYTES
            || question.chars().any(char::is_control)
        {
            return Err(SubmitError::InvalidQuestion);
        }
        let queued = self
            .ad_hoc
            .iter()
            .filter(|item| {
                matches!(
                    item.status,
                    QuestionStatusDto::Queued
                        | QuestionStatusDto::WaitingForCredential
                        | QuestionStatusDto::Running
                )
            })
            .count();
        if queued >= MAX_QUEUED_AD_HOC_QUESTIONS {
            return Err(SubmitError::AdHocQueueFull);
        }
        self.validate_submission(&submission, watermark, Lane::AdHocQuestion)?;
        let revision = self.next_question_revision()?;
        let call_id = submission.request.call_id.clone();
        self.ad_hoc.push_back(AdHocEntry {
            call_id: call_id.clone(),
            as_of_revision: watermark.transcript_revision,
            question: SensitiveText::new(question),
            answer: None,
            status: QuestionStatusDto::Queued,
            error: None,
            usage: None,
            cost: None,
        });
        self.enqueue(submission, watermark, Some(revision), 0)?;
        self.trim_ad_hoc();
        Ok(())
    }

    fn submit_auto(
        &mut self,
        submission: RequestSubmission,
        watermark: TranscriptWatermark,
        lane: Lane,
        debounce_micros: u64,
        question_revision: Option<u64>,
    ) -> Result<(), SubmitError> {
        if submission.request.lane != lane {
            return Err(SubmitError::WrongLane);
        }
        self.validate_submission(&submission, watermark, lane)?;
        // Live is FIFO and never-drop: the app's batcher decides which rows form a request and keeps
        // at most one Live call outstanding, so a queued Live call is never superseded here.
        // Subscription questions are single-flight per subscription and enqueue through
        // `submit_subscription`.
        self.enqueue(submission, watermark, question_revision, debounce_micros)
    }

    /// Replace the per-lane deadlines; applies to calls enqueued or dispatched from now on.
    pub fn set_deadlines(&mut self, deadlines: LaneDeadlines) {
        self.deadlines = deadlines;
    }

    pub const fn deadlines(&self) -> LaneDeadlines {
        self.deadlines
    }

    /// Whether the outstanding Live call is parked on a credential (Vertex unarmed or a provider still
    /// resolving) rather than executing — a backlog behind it is expected, not a sign of slowness.
    pub fn live_call_is_arming(&self) -> bool {
        self.queue.iter().any(|queued| {
            queued.submission.request.lane == Lane::Live
                && matches!(
                    queued.stage,
                    QueueStage::WaitingVertex | QueueStage::WaitingCredential
                )
        })
    }

    /// Whether a Live call is queued, active, or awaiting application — the app's batcher holds further
    /// rows until this is false so at most one Live batch is ever outstanding.
    pub fn live_work_pending(&self) -> bool {
        self.queue
            .iter()
            .any(|queued| queued.submission.request.lane == Lane::Live)
            || self
                .active
                .values()
                .any(|active| active.context.lane == Lane::Live)
            || !self.pending_live_applications.is_empty()
    }

    fn validate_submission(
        &mut self,
        submission: &RequestSubmission,
        watermark: TranscriptWatermark,
        lane: Lane,
    ) -> Result<(), SubmitError> {
        if !self.control.snapshot().enabled_for(lane) {
            return Err(SubmitError::Disabled);
        }
        if watermark.session_generation != self.control.snapshot().session_generation
            || watermark.transcript_revision > self.watermark.transcript_revision
        {
            return Err(SubmitError::StaleWatermark);
        }
        if submission
            .request
            .deadline
            .is_expired_at(self.clock.monotonic_micros())
        {
            return Err(SubmitError::Deadline);
        }
        let selection = &self.control.snapshot().lane(LaneFamily::of(lane)).selection;
        if selection.provider.as_ref() != Some(&submission.request.provider)
            || selection.transport.as_ref() != Some(&submission.request.transport)
            || selection.model.as_ref() != Some(&submission.request.model)
            || selection.cache_policy != submission.request.cache_policy
        {
            return Err(SubmitError::SelectionChanged);
        }
        if self.call_exists(&submission.request.call_id) {
            return Err(SubmitError::DuplicateCall);
        }
        let Some(descriptor) = self
            .providers
            .descriptor(&submission.request.provider, &submission.request.transport)
        else {
            return Err(SubmitError::ProviderBlocked);
        };
        if descriptor.support_tier == SupportTier::Blocked || !descriptor.adapter_available {
            return Err(SubmitError::ProviderBlocked);
        }
        Ok(())
    }

    fn enqueue(
        &mut self,
        mut submission: RequestSubmission,
        watermark: TranscriptWatermark,
        question_revision: Option<u64>,
        debounce_micros: u64,
    ) -> Result<(), SubmitError> {
        let lane = submission.request.lane;
        let descriptor = self
            .providers
            .descriptor(&submission.request.provider, &submission.request.transport)
            .ok_or(SubmitError::ProviderBlocked)?;
        submission.request.fence = self.control.fence(lane, watermark, question_revision);
        let now = self.clock.monotonic_micros();
        let queued_at_unix_ms = self.clock.unix_millis();
        if lane.is_question() {
            submission.request.deadline = MonotonicDeadline(
                submission
                    .request
                    .deadline
                    .0
                    .min(now.saturating_add(self.deadlines.question_micros)),
            );
        } else if lane == Lane::Live {
            // A Live call queued behind the in-flight one must survive that call; its own terminal
            // deadline is re-established at dispatch.
            submission.request.deadline = MonotonicDeadline(
                submission.request.deadline.0.max(
                    now.saturating_add(
                        self.deadlines
                            .live_terminal_micros
                            .saturating_mul(LIVE_QUEUED_DEADLINE_MULTIPLIER),
                    ),
                ),
            );
        }
        let sequence = self.next_sequence()?;
        let event_fence = ui_fence(&submission.request.fence);
        self.queue.push_back(QueuedCall {
            sequence,
            queued_at_micros: now,
            queued_at_unix_ms,
            eligible_at_micros: now.saturating_add(debounce_micros),
            watermark,
            descriptor,
            submission,
            stage: QueueStage::NeedsAuth,
            final_prepared: false,
        });
        self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
            lane,
            state: if debounce_micros > 0 {
                LaneStateDto::Debouncing
            } else {
                LaneStateDto::Queued
            },
            code: None,
            fence: event_fence,
        }));
        Ok(())
    }

    fn next_sequence(&mut self) -> Result<u64, SubmitError> {
        let value = self.next_sequence;
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or(SubmitError::GenerationOverflow)?;
        Ok(value)
    }

    fn next_question_revision(&mut self) -> Result<u64, SubmitError> {
        let value = self.next_question_revision;
        self.next_question_revision = self
            .next_question_revision
            .checked_add(1)
            .ok_or(SubmitError::GenerationOverflow)?;
        Ok(value)
    }

    fn call_exists(&self, call_id: &CallId) -> bool {
        self.active.contains_key(call_id)
            || self
                .queue
                .iter()
                .any(|queued| &queued.submission.request.call_id == call_id)
            || self.awaiting_final_apply.contains_key(call_id)
            || self.ad_hoc.iter().any(|item| &item.call_id == call_id)
    }

    pub fn question_summaries(&self) -> Vec<QuestionSummaryDto> {
        self.ad_hoc
            .iter()
            .map(|item| QuestionSummaryDto {
                call_id: item.call_id.clone(),
                as_of_revision: item.as_of_revision,
                status: item.status,
                error: item.error,
                usage: item.usage,
                cost: item.cost.clone(),
            })
            .collect()
    }

    pub fn question_content(&self, call_id: &CallId) -> Option<QuestionContent<'_>> {
        self.ad_hoc
            .iter()
            .find(|item| &item.call_id == call_id)
            .map(|item| QuestionContent {
                question: item.question.as_str(),
                answer: item.answer.as_ref().map(SensitiveText::as_str),
            })
    }

    /// Tick deterministic deadlines/debounces. Vertex resolution itself is driven separately so callers can
    /// hand the opaque attempt to an injected ADC worker. Subscription scheduling is pull-based: the app
    /// asks `due_subscriptions` after each tick and builds only the requests that are due.
    pub fn tick(&mut self) {
        let now = self.clock.monotonic_micros();
        self.expire_queued(now);
        self.expire_active(now);
        self.transient_results.retain(|key, _| {
            self.queue.iter().any(|queued| {
                queued.stage == QueueStage::WaitingIdentical
                    && queued.submission.request_key == *key
            })
        });
    }

    pub fn drive_vertex(&mut self) -> Option<VertexResolutionAttempt> {
        let attempt = self.vertex.drive()?;
        self.publish_vertex_state();
        Some(attempt)
    }

    pub fn complete_vertex(
        &mut self,
        attempt: VertexResolutionAttempt,
        outcome: VertexResolutionOutcome,
    ) -> Result<(), CoordinatorError> {
        let update = self.vertex.complete(attempt, outcome)?;
        self.publish_vertex_state();
        if matches!(update.state, VertexCredentialState::Ready { .. }) {
            let now = self.clock.monotonic_micros();
            let mut expired_calls = Vec::new();
            let mut catching_up = Vec::new();
            for queued in &mut self.queue {
                if queued.stage != QueueStage::WaitingVertex {
                    continue;
                }
                if queued.submission.request.lane == Lane::AdHocQuestion {
                    queued.stage = QueueStage::ReadyForCatalog;
                    continue;
                }
                let retained = update.catch_up.iter().any(|pending| {
                    pending.sequence() == queued.sequence
                        || (queued.submission.request.lane == Lane::Final
                            && pending.lane() == Lane::Final
                            && pending.fence() == &queued.submission.request.fence)
                });
                if retained && !queued.submission.request.deadline.is_expired_at(now) {
                    // The Vertex resolver intentionally keeps one newest slot per automatic lane. Every
                    // chunk in one final group shares the exact fence, so retain the complete group rather
                    // than dispatching only the last sequence and dropping otherwise valid chunks.
                    queued.stage = QueueStage::ReadyForCatalog;
                    catching_up.push((
                        queued.submission.request.lane,
                        ui_fence(&queued.submission.request.fence),
                    ));
                } else {
                    expired_calls.push(queued.submission.request.call_id.clone());
                }
            }
            for (lane, fence) in catching_up {
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane,
                    state: LaneStateDto::CatchingUp,
                    code: None,
                    fence,
                }));
            }
            for call_id in expired_calls {
                self.fail_queued_call(&call_id, ErrorCode::Timeout);
            }
        } else if let VertexCredentialState::Rejected { .. } = update.state {
            self.fail_waiting_vertex(ErrorCode::AuthRejected);
        } else if let VertexCredentialState::Error { code, .. } = update.state {
            self.fail_waiting_vertex(code);
        }
        Ok(())
    }

    pub fn mark_vertex_token_lost(&mut self) {
        self.vertex.mark_token_lost();
        self.publish_vertex_state();
    }

    fn fail_waiting_vertex(&mut self, code: ErrorCode) {
        let calls: Vec<CallId> = self
            .queue
            .iter()
            .filter(|queued| queued.stage == QueueStage::WaitingVertex)
            .map(|queued| queued.submission.request.call_id.clone())
            .collect();
        for call_id in calls {
            self.fail_queued_call(&call_id, code);
        }
    }

    fn publish_vertex_state(&mut self) {
        let descriptor = corti_postprocess::KnownTransport::VertexDirect.descriptor();
        let state = ProviderStateDto {
            descriptor: descriptor.clone(),
            credential: self.vertex.state().credential_state(),
            models: self
                .provider_states
                .get(&(descriptor.provider.clone(), descriptor.transport.clone()))
                .map_or_else(Vec::new, |state| state.models.clone()),
            service_error: self
                .provider_states
                .get(&(descriptor.provider.clone(), descriptor.transport.clone()))
                .and_then(|state| state.service_error),
        };
        self.provider_states.insert(
            (descriptor.provider.clone(), descriptor.transport.clone()),
            state.clone(),
        );
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state)));
    }

    /// Clear account/project-scoped catalog data after Settings changes a connection scope. Credential
    /// readiness may remain valid (notably Vertex ADC), but model availability must be refreshed for the
    /// new exact scope before another Settings selection is accepted.
    pub fn invalidate_provider_scope(&mut self, provider: &ProviderId, transport: &TransportId) {
        self.providers.invalidate_catalog(provider, transport);
        let key = (provider.clone(), transport.clone());
        if let Some(state) = self.provider_states.get_mut(&key) {
            state.models.clear();
            state.service_error = None;
            let state = state.clone();
            self.push_event(CoordinatorEventDto::ProviderState(Box::new(state)));
        }
    }

    /// Re-check direct credentials only after an injected auth manager reports a change. There is no ambient
    /// polling; Vertex's exact five-second cadence is handled by its dedicated resolver above.
    pub fn notify_credentials_changed(&mut self, provider: &ProviderId, transport: &TransportId) {
        self.providers.invalidate_credentials(provider, transport);
        let projected = self.providers.credential_state(provider, transport);
        if let Some(state) = self
            .provider_states
            .get_mut(&(provider.clone(), transport.clone()))
        {
            // Invalidation only makes a check pending. `Resolving` is reserved for a worker that is actually
            // running; projecting it here left Settings claiming an indefinite active check after Save.
            state.credential = projected;
            state.service_error = None;
            let state = state.clone();
            self.push_event(CoordinatorEventDto::ProviderState(Box::new(state)));
        }
        let mut ad_hoc_calls = Vec::new();
        for queued in &mut self.queue {
            if queued.stage == QueueStage::WaitingCredential
                && &queued.submission.request.provider == provider
                && &queued.submission.request.transport == transport
            {
                queued.stage = QueueStage::NeedsAuth;
                if queued.submission.request.lane == Lane::AdHocQuestion {
                    ad_hoc_calls.push(queued.submission.request.call_id.clone());
                }
            }
        }
        for call_id in ad_hoc_calls {
            self.set_question_status(&call_id, QuestionStatusDto::Queued, None);
        }
    }

    /// Fence only work routed through the changed provider. Persisted scope/credential identity is already
    /// part of new request keys, so unrelated transports neither need a global control revision nor a raw
    /// fallback when one provider is edited.
    pub fn cancel_provider_requests(&mut self, provider: &ProviderId, transport: &TransportId) {
        let reason = CancellationReason::ModelChanged;
        for active in self.active.values() {
            if &active.descriptor.provider == provider && &active.descriptor.transport == transport
            {
                active.cancel.cancel(reason);
                if let Some(boundary) = active.final_boundary.as_ref() {
                    noted(self.store.abandon_final(boundary), "abandon_final");
                }
            }
        }
        let pending_live = self
            .pending_live_applications
            .iter()
            .filter(|(_, telemetry)| {
                &telemetry.provider == provider && &telemetry.transport == transport
            })
            .map(|(call_id, _)| call_id.clone())
            .collect::<Vec<_>>();
        for call_id in pending_live {
            noted(
                self.acknowledge_live_application(&call_id, Err(ErrorCode::Superseded)),
                "acknowledge_live_application",
            );
        }
        let mut retained = VecDeque::with_capacity(self.queue.len());
        let mut removed = Vec::new();
        while let Some(queued) = self.queue.pop_front() {
            if &queued.descriptor.provider == provider && &queued.descriptor.transport == transport
            {
                removed.push(queued);
            } else {
                retained.push_back(queued);
            }
        }
        self.queue = retained;
        for queued in removed {
            self.finish_queued_canceled(&queued, reason);
        }
    }

    /// Perform one scheduler step. Repeated calls drain ready work; each returned ticket must go to a bounded
    /// provider worker rather than execute on this coordinator or a capture/ASR thread.
    pub fn dispatch_next(&mut self) -> DispatchOutcome {
        self.tick();
        let now = self.clock.monotonic_micros();
        let Some(index) = self.select_candidate(now) else {
            return if self.queue.iter().any(|queued| {
                now >= queued.eligible_at_micros
                    && !matches!(
                        queued.stage,
                        QueueStage::WaitingCredential
                            | QueueStage::WaitingVertex
                            | QueueStage::PreparingProvider
                            | QueueStage::WaitingIdentical
                            | QueueStage::WaitingFinalReservation
                    )
            }) {
                DispatchOutcome::Backpressured
            } else if self.queue.is_empty() {
                DispatchOutcome::Empty
            } else {
                DispatchOutcome::Waiting
            };
        };
        let Some(mut queued) = self.queue.remove(index) else {
            return DispatchOutcome::Waiting;
        };
        let call_id = queued.submission.request.call_id.clone();
        let lane = queued.submission.request.lane;
        if queued.stage == QueueStage::WaitingIdentical {
            queued.stage = QueueStage::NeedsCache;
        }

        if !self
            .control
            .fence_controls_are_current(lane, &queued.submission.request.fence)
        {
            self.finish_queued_failure(&queued, ErrorCode::Superseded);
            return DispatchOutcome::Failed {
                call_id,
                code: ErrorCode::Superseded,
            };
        }

        if queued.stage == QueueStage::NeedsCache {
            let transient = self
                .transient_results
                .get_mut(&queued.submission.request_key)
                .map(|entry| {
                    entry.remaining_waiters = entry.remaining_waiters.saturating_sub(1);
                    (entry.output.clone(), entry.remaining_waiters == 0)
                });
            if let Some((output, exhausted)) = transient {
                if exhausted {
                    self.transient_results
                        .remove(&queued.submission.request_key);
                }
                return self.finish_cache_hit(queued, output);
            }
            if lane == Lane::Final {
                match self.store.lookup_final_recovery(
                    &queued.submission.recording_id,
                    queued.submission.request_key,
                ) {
                    Ok(FinalRecoveryLookup::Hit(hit)) => {
                        return self.finish_recovery_hit(
                            queued,
                            hit.boundary,
                            hit.output,
                            hit.terminal,
                        );
                    }
                    Ok(FinalRecoveryLookup::Mismatch) | Err(_) => {
                        self.finish_queued_failure(&queued, ErrorCode::Cache);
                        return DispatchOutcome::Failed {
                            call_id,
                            code: ErrorCode::Cache,
                        };
                    }
                    Ok(FinalRecoveryLookup::None) if queued.submission.requires_final_recovery => {
                        self.finish_queued_failure(&queued, ErrorCode::Cache);
                        return DispatchOutcome::Failed {
                            call_id,
                            code: ErrorCode::Cache,
                        };
                    }
                    Ok(FinalRecoveryLookup::None) => {}
                }
            }
            match self.store.lookup_exact(queued.submission.request_key) {
                Ok(ExactLookup::Hit(output)) => {
                    return self.finish_cache_hit(queued, output);
                }
                Ok(ExactLookup::Corrupt) => {
                    if self
                        .store
                        .evict_corrupt(queued.submission.request_key)
                        .is_err()
                    {
                        self.finish_queued_failure(&queued, ErrorCode::Cache);
                        return DispatchOutcome::Failed {
                            call_id,
                            code: ErrorCode::Cache,
                        };
                    }
                    queued.stage = QueueStage::Prepared;
                }
                Ok(ExactLookup::Miss) => queued.stage = QueueStage::Prepared,
                Err(_) => {
                    self.finish_queued_failure(&queued, ErrorCode::Cache);
                    return DispatchOutcome::Failed {
                        call_id,
                        code: ErrorCode::Cache,
                    };
                }
            }
        }

        if lane == Lane::Final && queued.stage == QueueStage::Prepared && !queued.final_prepared {
            let group_id = queued.submission.request.group_id.clone();
            queued.stage = QueueStage::WaitingFinalReservation;
            self.queue.push_back(queued);
            match self.prepare_waiting_final_group(&group_id) {
                Ok(_) => return DispatchOutcome::Waiting,
                Err(code) => {
                    let calls = self
                        .queue
                        .iter()
                        .filter(|queued| queued.submission.request.group_id == group_id)
                        .map(|queued| queued.submission.request.call_id.clone())
                        .collect::<Vec<_>>();
                    for failed in calls {
                        self.fail_queued_call(&failed, code);
                    }
                    return DispatchOutcome::Failed { call_id, code };
                }
            }
        }

        if queued.stage == QueueStage::NeedsAuth {
            if is_vertex(&queued.submission.request) {
                if lane.is_automatic() {
                    let pending = match VertexAutoPending::new(
                        lane,
                        queued.sequence,
                        queued.submission.request.fence.clone(),
                        queued.submission.request.deadline,
                    ) {
                        Ok(pending) => pending,
                        Err(error) => {
                            let code = noted_as(&error, ErrorCode::Internal);
                            self.finish_queued_failure(&queued, code);
                            return DispatchOutcome::Failed { call_id, code };
                        }
                    };
                    let intent = self.vertex.intend_auto_dispatch(pending);
                    if let Some(warning) = intent.warning {
                        self.push_event(CoordinatorEventDto::Notice(NoticeDto {
                            role: warning.role(),
                            visible_message: warning.visible_message(),
                            episode: warning.episode(),
                        }));
                    }
                    match intent.disposition {
                        VertexDispatchDisposition::DispatchNow => {
                            queued.stage = QueueStage::ReadyForCatalog;
                        }
                        VertexDispatchDisposition::Arming(_)
                        | VertexDispatchDisposition::WaitingForRefresh(_) => {
                            queued.stage = QueueStage::WaitingVertex;
                            self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                                lane,
                                state: LaneStateDto::Arming,
                                code: None,
                                fence: ui_fence(&queued.submission.request.fence),
                            }));
                            self.queue.push_back(queued);
                            return DispatchOutcome::Waiting;
                        }
                        VertexDispatchDisposition::Blocked(code) => {
                            self.finish_queued_failure(&queued, code);
                            return DispatchOutcome::Failed { call_id, code };
                        }
                    }
                } else {
                    if let Some(warning) = self.vertex.observe_dispatch_intent() {
                        self.push_event(CoordinatorEventDto::Notice(NoticeDto {
                            role: warning.role(),
                            visible_message: warning.visible_message(),
                            episode: warning.episode(),
                        }));
                    }
                    match self.vertex.state() {
                        VertexCredentialState::Ready { .. } => {
                            queued.stage = QueueStage::ReadyForCatalog;
                        }
                        VertexCredentialState::Unarmed { .. }
                        | VertexCredentialState::Resolving { .. }
                        | VertexCredentialState::Refreshing { .. } => {
                            queued.stage = QueueStage::WaitingVertex;
                            self.set_question_status(
                                &call_id,
                                QuestionStatusDto::WaitingForCredential,
                                None,
                            );
                            self.queue.push_back(queued);
                            return DispatchOutcome::Waiting;
                        }
                        VertexCredentialState::Rejected { .. } => {
                            self.finish_queued_failure(&queued, ErrorCode::AuthRejected);
                            return DispatchOutcome::Failed {
                                call_id,
                                code: ErrorCode::AuthRejected,
                            };
                        }
                        VertexCredentialState::Error { code, .. } => {
                            self.finish_queued_failure(&queued, code);
                            return DispatchOutcome::Failed { call_id, code };
                        }
                    }
                }
            } else {
                let provider_key = (
                    queued.submission.request.provider.clone(),
                    queued.submission.request.transport.clone(),
                );
                if self
                    .provider_states
                    .get(&provider_key)
                    .is_some_and(|state| state.credential == CredentialState::Rejected)
                {
                    self.finish_queued_failure(&queued, ErrorCode::AuthRejected);
                    return DispatchOutcome::Failed {
                        call_id,
                        code: ErrorCode::AuthRejected,
                    };
                }
                queued.stage = QueueStage::ReadyForCatalog;
            }
        }

        if queued.stage == QueueStage::ReadyForCatalog {
            let credential_override = is_vertex(&queued.submission.request)
                .then(|| self.vertex.state().credential_state());
            let prepare = QueuedProviderPrepare {
                call_id: call_id.clone(),
                spec: ProviderPrepareSpec {
                    provider: queued.submission.request.provider.clone(),
                    transport: queued.submission.request.transport.clone(),
                    scope: queued.submission.scope.clone(),
                    credential_override,
                    force_refresh: false,
                },
            };
            queued.stage = QueueStage::PreparingProvider;
            self.queue.push_back(queued);
            return DispatchOutcome::Prepare(prepare);
        }

        if self
            .active
            .values()
            .any(|active| active.request_key == queued.submission.request_key)
        {
            // The first identical request owns provider egress. Re-enter exact lookup after it settles so a
            // validated result fans out through the encrypted/memory cache instead of issuing a duplicate.
            queued.stage = QueueStage::WaitingIdentical;
            self.queue.push_back(queued);
            return DispatchOutcome::Backpressured;
        }
        if !self.has_provider_capacity(&queued) {
            self.queue.push_back(queued);
            return DispatchOutcome::Backpressured;
        }

        if lane == Lane::Live {
            queued.submission.request.deadline =
                MonotonicDeadline(now.saturating_add(self.deadlines.live_terminal_micros));
        }
        if lane == Lane::Final {
            if !queued.final_prepared {
                let boundary = final_boundary(&queued.submission);
                if self
                    .store
                    .prepare_final(
                        &boundary,
                        queued
                            .submission
                            .request_max_output_bytes
                            .min(queued.submission.catalog_max_output_bytes),
                    )
                    .is_err()
                {
                    self.finish_queued_failure(&queued, ErrorCode::Cache);
                    return DispatchOutcome::Failed {
                        call_id,
                        code: ErrorCode::Cache,
                    };
                }
                queued.final_prepared = true;
            }
            // Persist the ambiguous-dispatch boundary before handing any ticket to a transport thread. A
            // crash after this point may require explicit retry even if the OS never scheduled the worker,
            // but it can never silently repeat a paid request whose body may have left the process.
            let boundary = final_boundary(&queued.submission);
            if self.store.mark_final_dispatched(&boundary).is_err() {
                self.finish_queued_failure(&queued, ErrorCode::Cache);
                return DispatchOutcome::Failed {
                    call_id,
                    code: ErrorCode::Cache,
                };
            }
        }
        let cancel = CancellationToken::new();
        let submission = Arc::new(queued.submission);
        let context = request_context(&submission.request);
        let final_boundary = (lane == Lane::Final).then(|| final_boundary(&submission));
        self.active.insert(
            call_id.clone(),
            ActiveCall {
                sequence: queued.sequence,
                request_key: submission.request_key,
                recording_id: submission.recording_id.clone(),
                context,
                cancel: cancel.clone(),
                descriptor: queued.descriptor.clone(),
                final_boundary,
                provider_request_sent: false,
                dispatch_started_at_micros: None,
                dispatched_at_unix_ms: None,
                first_text_seen: false,
                partial_stream: None,
                observed_terminal_usage: None,
                model: submission.request.model.clone(),
                region: submission.scope.region.clone(),
                deadline: submission.request.deadline,
            },
        );
        if lane == Lane::PinnedQuestion {
            let now = self.clock.monotonic_micros();
            if let Some(id) = submission
                .request
                .target_id
                .as_ref()
                .and_then(|target| SubscriptionId::new(target.as_str()).ok())
                && let Some(state) = self.subscriptions.get_mut(&id)
            {
                state.run_count = state.run_count.saturating_add(1);
                state.last_dispatched_at_micros = Some(now);
                state.baseline_before_submit = None;
            }
        }
        if lane == Lane::AdHocQuestion {
            self.set_question_status(&call_id, QuestionStatusDto::Running, None);
        }
        self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
            lane,
            state: match lane {
                Lane::Final => LaneStateDto::Finalizing,
                Lane::Live | Lane::PinnedQuestion | Lane::AdHocQuestion => LaneStateDto::Rewriting,
            },
            code: None,
            fence: ui_fence(&submission.request.fence),
        }));
        DispatchOutcome::Ticket(DispatchTicket {
            sequence: queued.sequence,
            call: submission,
            descriptor: queued.descriptor,
            cancel,
            queued_at_micros: queued.queued_at_micros,
            queued_at_unix_ms: queued.queued_at_unix_ms,
        })
    }

    pub fn provider_prepare_is_current(&self, request: &QueuedProviderPrepare) -> bool {
        self.queue.iter().any(|queued| {
            queued.submission.request.call_id == request.call_id
                && queued.stage == QueueStage::PreparingProvider
                && queued.submission.request.provider == request.spec.provider
                && queued.submission.request.transport == request.spec.transport
                && queued.submission.scope == request.spec.scope
        })
    }

    pub fn complete_provider_prepare(
        &mut self,
        request: QueuedProviderPrepare,
        preparation: ProviderPreparation,
    ) -> DispatchOutcome {
        let Some(index) = self.queue.iter().position(|queued| {
            queued.submission.request.call_id == request.call_id
                && queued.stage == QueueStage::PreparingProvider
                && queued.submission.request.provider == request.spec.provider
                && queued.submission.request.transport == request.spec.transport
                && queued.submission.scope == request.spec.scope
        }) else {
            // Cancellation, a deadline, or a settings fence may have removed the call while resolution was
            // blocked. Its late secret-free completion has no state to mutate.
            return DispatchOutcome::Waiting;
        };
        let Some(mut queued) = self.queue.remove(index) else {
            return DispatchOutcome::Waiting;
        };
        let call_id = queued.submission.request.call_id.clone();
        let lane = queued.submission.request.lane;
        self.publish_provider_credential(&queued, preparation.projected_credential);
        match preparation.credential {
            CredentialState::Ready { .. } => {
                let Some(credential_identity) = preparation.credential_identity else {
                    self.finish_queued_failure(&queued, ErrorCode::Internal);
                    return DispatchOutcome::Failed {
                        call_id,
                        code: ErrorCode::Internal,
                    };
                };
                queued.submission.request_key = queued
                    .submission
                    .request_key
                    .bind_credential(&self.digest_key, &credential_identity);
                if let Some(provider_key) = queued.submission.request.provider_cache_key.as_mut() {
                    *provider_key =
                        provider_key.bind_credential(&self.digest_key, &credential_identity);
                }
                let catalog = match preparation.catalog {
                    Ok(catalog) => catalog,
                    Err(code) => {
                        self.publish_service_error(&queued, code);
                        self.finish_queued_failure(&queued, code);
                        return DispatchOutcome::Failed { call_id, code };
                    }
                };
                self.publish_catalog(&queued, &catalog);
                if let Err(code) = validate_exact_model(&queued, &catalog) {
                    self.publish_service_error(&queued, code);
                    self.finish_queued_failure(&queued, code);
                    return DispatchOutcome::Failed { call_id, code };
                }
                queued.stage = QueueStage::NeedsCache;
                self.queue.push_back(queued);
                DispatchOutcome::Waiting
            }
            CredentialState::Absent
            | CredentialState::Resolving
            | CredentialState::AwaitingUser
            | CredentialState::DeviceAuthorization { .. }
            | CredentialState::Refreshing => {
                queued.stage = QueueStage::WaitingCredential;
                if lane.is_question() {
                    self.set_question_status(
                        &call_id,
                        QuestionStatusDto::WaitingForCredential,
                        None,
                    );
                }
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane,
                    state: LaneStateDto::Arming,
                    code: None,
                    fence: ui_fence(&queued.submission.request.fence),
                }));
                self.queue.push_back(queued);
                DispatchOutcome::Waiting
            }
            CredentialState::Rejected => {
                self.finish_queued_failure(&queued, ErrorCode::AuthRejected);
                DispatchOutcome::Failed {
                    call_id,
                    code: ErrorCode::AuthRejected,
                }
            }
            CredentialState::Unsupported { code } | CredentialState::Error { code } => {
                self.finish_queued_failure(&queued, code);
                DispatchOutcome::Failed { call_id, code }
            }
        }
    }

    fn prepare_waiting_final_group(
        &mut self,
        group_id: &corti_postprocess::RequestGroupId,
    ) -> Result<bool, ErrorCode> {
        let group = self
            .queue
            .iter()
            .filter(|queued| {
                queued.submission.request.lane == Lane::Final
                    && &queued.submission.request.group_id == group_id
            })
            .collect::<Vec<_>>();
        if group.is_empty()
            || group
                .iter()
                .any(|queued| queued.stage != QueueStage::WaitingFinalReservation)
        {
            return Ok(false);
        }
        let reservations = group
            .iter()
            .map(|queued| {
                (
                    final_boundary(&queued.submission),
                    queued
                        .submission
                        .request_max_output_bytes
                        .min(queued.submission.catalog_max_output_bytes),
                )
            })
            .collect::<Vec<_>>();
        self.store.prepare_final_group(&reservations)?;
        for queued in &mut self.queue {
            if queued.submission.request.lane == Lane::Final
                && &queued.submission.request.group_id == group_id
                && queued.stage == QueueStage::WaitingFinalReservation
            {
                queued.final_prepared = true;
                queued.stage = QueueStage::Prepared;
            }
        }
        Ok(true)
    }

    fn select_candidate(&self, now: u64) -> Option<usize> {
        let promoted_final = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, queued)| {
                queued.submission.request.lane == Lane::Final
                    && now.saturating_sub(queued.queued_at_micros) >= FINAL_PROMOTION_MICROS
                    && self.candidate_eligible(queued, now)
            })
            .min_by_key(|(_, queued)| queued.sequence)
            .map(|(index, _)| index);
        if promoted_final.is_some() {
            return promoted_final;
        }
        [
            Lane::Live,
            Lane::AdHocQuestion,
            Lane::PinnedQuestion,
            Lane::Final,
        ]
        .into_iter()
        .find_map(|lane| {
            self.queue
                .iter()
                .enumerate()
                .filter(|(_, queued)| {
                    queued.submission.request.lane == lane && self.candidate_eligible(queued, now)
                })
                .min_by_key(|(_, queued)| queued.sequence)
                .map(|(index, _)| index)
        })
    }

    fn candidate_eligible(&self, queued: &QueuedCall, now: u64) -> bool {
        if now < queued.eligible_at_micros
            || matches!(
                queued.stage,
                QueueStage::WaitingCredential
                    | QueueStage::WaitingVertex
                    | QueueStage::PreparingProvider
                    | QueueStage::WaitingFinalReservation
            )
            || (queued.stage == QueueStage::WaitingIdentical
                && self
                    .active
                    .values()
                    .any(|active| active.request_key == queued.submission.request_key))
        {
            return false;
        }
        let lane = queued.submission.request.lane;
        let lane_limit_reached = match lane {
            Lane::Live | Lane::AdHocQuestion => self.active_lane_count(lane) >= 1,
            Lane::PinnedQuestion => self.active_lane_count(lane) >= MAX_SUBSCRIPTION_CALLS,
            Lane::Final => self.active_lane_count(lane) >= MAX_FINAL_CALLS,
        };
        if lane_limit_reached {
            return false;
        }
        if matches!(queued.stage, QueueStage::NeedsCache | QueueStage::NeedsAuth) {
            return true;
        }
        self.has_provider_capacity(queued)
    }

    fn has_provider_capacity(&self, queued: &QueuedCall) -> bool {
        if self.active.len() >= MAX_GLOBAL_PROVIDER_CALLS {
            return false;
        }
        let provider_count = self
            .active
            .values()
            .filter(|active| {
                active.descriptor.provider == queued.descriptor.provider
                    && active.descriptor.transport == queued.descriptor.transport
            })
            .count();
        if provider_count >= MAX_PROVIDER_CALLS {
            return false;
        }
        // Final work cannot occupy the reserved fourth interactive slot.
        queued.submission.request.lane != Lane::Final
            || (self.active.len() < MAX_GLOBAL_PROVIDER_CALLS - 1
                && self.active_lane_count(Lane::Final) < MAX_FINAL_CALLS)
    }

    fn active_lane_count(&self, lane: Lane) -> usize {
        self.active
            .values()
            .filter(|active| active.context.lane == lane)
            .count()
    }

    fn finish_recovery_hit(
        &mut self,
        queued: QueuedCall,
        boundary: FinalJournalBoundary,
        output: ProviderOutput,
        terminal: Option<TerminalTelemetryDto>,
    ) -> DispatchOutcome {
        let call_id = queued.submission.request.call_id.clone();
        if !self.transcript_application_is_current(
            queued.submission.request.lane,
            &queued.submission.request.fence,
        ) {
            self.finish_queued_failure(&queued, ErrorCode::Superseded);
            return DispatchOutcome::Failed {
                call_id,
                code: ErrorCode::Superseded,
            };
        }
        let validated = match validate_output(&queued.submission, output) {
            Ok(output) => output,
            Err(code) => {
                self.finish_queued_failure(&queued, code);
                return DispatchOutcome::Failed { call_id, code };
            }
        };
        let mut terminal = terminal.unwrap_or_else(|| {
            self.telemetry_for_queued(
                &queued,
                TerminalOutcomeDto::Completed,
                None,
                false,
                false,
                CacheObservation::Local,
                NormalizedUsage::unknown(),
                CostEstimate::no_provider_request(),
                LatencyFields::default(),
                None,
            )
        });
        if let Err(code) = self.prepare_waiting_final_group(&queued.submission.request.group_id) {
            self.finish_queued_failure(&queued, code);
            return DispatchOutcome::Failed { call_id, code };
        }
        // Legacy journals may not contain terminal telemetry. Bind synthesized metadata to the durable call
        // rather than publishing the throwaway recovery-attempt identity.
        terminal.call_id = boundary.call_id.clone();
        terminal.request_group_id = boundary.request_group_id.clone();
        self.awaiting_final_apply.insert(
            boundary.call_id.clone(),
            AwaitingFinalApply {
                boundary: boundary.clone(),
                application_fence: queued.submission.request.fence.clone(),
                terminal,
            },
        );
        DispatchOutcome::CacheApply(ApplyReady {
            call_id,
            journal_call_id: Some(boundary.call_id),
            lane: Lane::Final,
            fence: queued.submission.request.fence,
            output: validated,
            recovery_committed: true,
        })
    }

    fn finish_cache_hit(
        &mut self,
        mut queued: QueuedCall,
        output: ProviderOutput,
    ) -> DispatchOutcome {
        let call_id = queued.submission.request.call_id.clone();
        if !self.transcript_application_is_current(
            queued.submission.request.lane,
            &queued.submission.request.fence,
        ) {
            self.finish_queued_failure(&queued, ErrorCode::Superseded);
            return DispatchOutcome::Failed {
                call_id,
                code: ErrorCode::Superseded,
            };
        }
        let cache_output = output.clone();
        let validated = match validate_output(&queued.submission, output) {
            Ok(output) => output,
            Err(code) => {
                noted(
                    self.store.evict_corrupt(queued.submission.request_key),
                    "evict_corrupt",
                );
                self.finish_queued_failure(&queued, code);
                return DispatchOutcome::Failed { call_id, code };
            }
        };
        let telemetry = self.telemetry_for_queued(
            &queued,
            TerminalOutcomeDto::Completed,
            None,
            false,
            false,
            CacheObservation::Local,
            NormalizedUsage::unknown(),
            CostEstimate::no_provider_request(),
            LatencyFields::default(),
            None,
        );
        let final_boundary = (queued.submission.request.lane == Lane::Final)
            .then(|| final_boundary(&queued.submission));
        if let Some(boundary) = final_boundary.as_ref()
            && !queued.final_prepared
        {
            if self
                .store
                .prepare_final(
                    boundary,
                    queued
                        .submission
                        .request_max_output_bytes
                        .min(queued.submission.catalog_max_output_bytes),
                )
                .is_err()
            {
                self.finish_queued_failure(&queued, ErrorCode::Cache);
                return DispatchOutcome::Failed {
                    call_id,
                    code: ErrorCode::Cache,
                };
            }
            queued.final_prepared = true;
        }
        let store_result = if let Some(boundary) = final_boundary.as_ref() {
            self.store.commit_validated(StoreCommit {
                request_key: queued.submission.request_key,
                lane: queued.submission.request.lane,
                local_cache_mode: queued.submission.request.cache_policy.local,
                cache_output: &cache_output,
                output: &validated,
                final_boundary: Some(boundary),
                telemetry: &telemetry,
            })
        } else {
            Ok(())
        };
        if store_result.is_err() {
            self.finish_queued_failure(&queued, ErrorCode::Cache);
            return DispatchOutcome::Failed {
                call_id,
                code: ErrorCode::Cache,
            };
        }
        if queued.submission.request.lane == Lane::Final
            && let Err(code) = self.prepare_waiting_final_group(&queued.submission.request.group_id)
        {
            if let Some(boundary) = final_boundary.as_ref() {
                noted(self.store.abandon_final(boundary), "abandon_final");
            }
            self.finish_queued_failure(&queued, code);
            return DispatchOutcome::Failed { call_id, code };
        }
        match queued.submission.request.lane {
            Lane::Final => {
                let Some(boundary) = final_boundary else {
                    let code = ErrorCode::Internal;
                    self.finish_queued_failure(&queued, code);
                    return DispatchOutcome::Failed { call_id, code };
                };
                self.awaiting_final_apply.insert(
                    call_id.clone(),
                    AwaitingFinalApply {
                        boundary,
                        application_fence: queued.submission.request.fence.clone(),
                        terminal: telemetry.clone(),
                    },
                );
            }
            Lane::Live => {
                self.pending_live_applications
                    .insert(call_id.clone(), telemetry.clone());
            }
            Lane::PinnedQuestion | Lane::AdHocQuestion => {
                noted(self.store.record_terminal(&telemetry), "record_terminal");
                self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
                self.finish_question_success(&call_id, &validated, &telemetry);
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane: queued.submission.request.lane,
                    state: LaneStateDto::Clean,
                    code: None,
                    fence: ui_fence(&queued.submission.request.fence),
                }));
                self.after_lane_completion(queued.submission.request.lane);
            }
        }
        DispatchOutcome::CacheApply(ApplyReady {
            call_id,
            journal_call_id: None,
            lane: queued.submission.request.lane,
            fence: queued.submission.request.fence.clone(),
            output: validated,
            recovery_committed: queued.submission.request.lane == Lane::Final,
        })
    }

    pub fn on_provider_event(&mut self, event: ProviderEvent) -> Result<(), CoordinatorError> {
        let call_id = event.context.call_id.clone();
        let Some(active) = self.active.get_mut(&call_id) else {
            return Err(CoordinatorError::UnknownCall);
        };
        if active.context != event.context {
            return Err(CoordinatorError::EventFenceMismatch);
        }
        match event.kind {
            ProviderEventKind::DispatchStarted => {
                active.provider_request_sent = true;
                active.dispatch_started_at_micros = Some(self.clock.monotonic_micros());
                active.dispatched_at_unix_ms = Some(self.clock.unix_millis());
            }
            ProviderEventKind::FirstText => {
                if !active.cancel.is_cancelled() {
                    active.first_text_seen = true;
                }
            }
            ProviderEventKind::TextDelta(delta) => {
                if !active.cancel.is_cancelled() {
                    active.first_text_seen = true;
                    // Question answers stream as one JSON object; keep a bounded prefix so the
                    // assistant can show the answer as it forms. Rewrite lanes never surface partials.
                    if active.context.lane.is_question() {
                        let stream = active.partial_stream.get_or_insert_with(String::new);
                        if stream.len().saturating_add(delta.as_str().len())
                            <= MAX_PARTIAL_STREAM_BYTES
                        {
                            stream.push_str(delta.as_str());
                        }
                    }
                }
            }
            ProviderEventKind::UsageProvisional(usage) => {
                if !active.cancel.is_cancelled() {
                    let cost = estimate_cost(
                        self.pricing.as_ref(),
                        &active.descriptor,
                        &active.model,
                        active.region.as_deref(),
                        active.dispatched_at_unix_ms,
                        active.provider_request_sent,
                        CacheObservation::None,
                        &usage,
                    );
                    let recording_id = active.recording_id.clone();
                    let fence = event.context.fence.clone();
                    self.push_event(CoordinatorEventDto::Accounting(Box::new(
                        AccountingEventDto {
                            call_id,
                            recording_id,
                            lane: event.context.lane,
                            fence,
                            finality: AccountingFinalityDto::Provisional,
                            usage,
                            cost,
                            late: false,
                        },
                    )));
                }
            }
            ProviderEventKind::Completed(usage) => {
                active.observed_terminal_usage = Some(usage);
            }
            ProviderEventKind::Canceled { terminal_usage, .. }
            | ProviderEventKind::Failed { terminal_usage, .. } => {
                if terminal_usage.is_some() {
                    active.observed_terminal_usage = terminal_usage;
                }
            }
            ProviderEventKind::Queued
            | ProviderEventKind::AuthWaiting
            | ProviderEventKind::Headers
            | ProviderEventKind::CacheObserved(_) => {}
        }
        Ok(())
    }

    pub fn complete(
        &mut self,
        ticket: DispatchTicket,
        result: Result<corti_postprocess::ProviderTerminal, PostprocessError>,
    ) -> CompletionOutcome {
        let call_id = ticket.call.request.call_id.clone();
        let lane = ticket.call.request.lane;
        let active = self.active.remove(&call_id);
        let (provider_sent, dispatched_at, observed_usage, canceled_reason, final_boundary) =
            if let Some(active) = active {
                if active.sequence != ticket.sequence {
                    return CompletionOutcome::Discarded {
                        call_id,
                        code: ErrorCode::Superseded,
                    };
                }
                (
                    active.provider_request_sent || result.is_ok(),
                    active.dispatched_at_unix_ms,
                    active.observed_terminal_usage,
                    active.cancel.reason(),
                    active.final_boundary,
                )
            } else {
                (
                    result.is_ok(),
                    None,
                    None,
                    Some(CancellationReason::Superseded),
                    (lane == Lane::Final).then(|| final_boundary(&ticket.call)),
                )
            };

        let controls_current = self
            .control
            .fence_controls_are_current(lane, &ticket.call.request.fence);
        let transcript_current =
            self.transcript_application_is_current(lane, &ticket.call.request.fence);
        let deadline_expired = ticket
            .call
            .request
            .deadline
            .is_expired_at(self.clock.monotonic_micros());
        let stale_reason = canceled_reason
            .or_else(|| {
                (!controls_current || !transcript_current).then_some(CancellationReason::Superseded)
            })
            .or_else(|| deadline_expired.then_some(CancellationReason::Deadline));

        let (terminal_usage, latency, cache, output) = match result {
            Ok(terminal) => (
                terminal.usage,
                terminal.latency,
                terminal.cache,
                Ok(terminal.output),
            ),
            Err(error) => (
                observed_usage.unwrap_or_else(NormalizedUsage::unknown),
                LatencyFields::default(),
                CacheObservation::None,
                Err(error.code),
            ),
        };
        let usage = if terminal_usage == NormalizedUsage::unknown() {
            observed_usage.unwrap_or(terminal_usage)
        } else {
            terminal_usage
        };
        let cost = estimate_cost(
            self.pricing.as_ref(),
            &ticket.descriptor,
            &ticket.call.request.model,
            ticket.call.scope.region.as_deref(),
            dispatched_at,
            provider_sent,
            cache,
            &usage,
        );

        if let Some(reason) = stale_reason {
            let (outcome, code) = cancellation_outcome(reason);
            tracing::warn!(
                target: "corti::hosted",
                call_id = %call_id,
                ?lane,
                ?reason,
                provider_sent,
                result_ok = output.is_ok(),
                "hosted result discarded"
            );
            let telemetry = self.telemetry_for_ticket(
                &ticket,
                outcome,
                Some(code),
                provider_sent,
                true,
                cache,
                usage,
                cost,
                latency,
                dispatched_at,
            );
            if let Some(boundary) = final_boundary.as_ref() {
                noted(self.store.abandon_final(boundary), "abandon_final");
            }
            noted(self.store.record_terminal(&telemetry), "record_terminal");
            self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
            self.finish_question_failure(&call_id, code, &telemetry);
            self.after_lane_completion(lane);
            return CompletionOutcome::Discarded { call_id, code };
        }

        let output = match output {
            Ok(output) => output,
            Err(code) => {
                tracing::warn!(
                    target: "corti::hosted",
                    call_id = %call_id,
                    ?lane,
                    ?code,
                    provider_sent,
                    "hosted call failed"
                );
                if code == ErrorCode::AuthRejected {
                    self.reject_provider_credential(&ticket);
                }
                let telemetry = self.telemetry_for_ticket(
                    &ticket,
                    TerminalOutcomeDto::Failed,
                    Some(code),
                    provider_sent,
                    false,
                    cache,
                    usage,
                    cost,
                    latency,
                    dispatched_at,
                );
                if let Some(boundary) = final_boundary.as_ref() {
                    noted(self.store.abandon_final(boundary), "abandon_final");
                }
                noted(self.store.record_terminal(&telemetry), "record_terminal");
                self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
                self.finish_question_failure(&call_id, code, &telemetry);
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane,
                    state: LaneStateDto::Failed,
                    code: Some(code),
                    fence: ui_fence(&ticket.call.request.fence),
                }));
                self.after_lane_completion(lane);
                return CompletionOutcome::Failed { call_id, code };
            }
        };
        let cache_output = output.clone();
        let validated = match validate_output(&ticket.call, output) {
            Ok(output) => output,
            Err(code) => {
                let telemetry = self.telemetry_for_ticket(
                    &ticket,
                    TerminalOutcomeDto::Failed,
                    Some(code),
                    provider_sent,
                    false,
                    cache,
                    usage,
                    cost,
                    latency,
                    dispatched_at,
                );
                if let Some(boundary) = final_boundary.as_ref() {
                    noted(self.store.abandon_final(boundary), "abandon_final");
                }
                noted(self.store.record_terminal(&telemetry), "record_terminal");
                self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
                self.finish_question_failure(&call_id, code, &telemetry);
                self.after_lane_completion(lane);
                return CompletionOutcome::Failed { call_id, code };
            }
        };
        let telemetry = self.telemetry_for_ticket(
            &ticket,
            TerminalOutcomeDto::Completed,
            None,
            provider_sent,
            false,
            cache,
            usage,
            cost,
            latency,
            dispatched_at,
        );
        let commit = self.store.commit_validated(StoreCommit {
            request_key: ticket.call.request_key,
            lane,
            local_cache_mode: ticket.call.request.cache_policy.local,
            cache_output: &cache_output,
            output: &validated,
            final_boundary: final_boundary.as_ref(),
            telemetry: &telemetry,
        });
        if commit.is_err() {
            if let Some(boundary) = final_boundary.as_ref() {
                noted(self.store.abandon_final(boundary), "abandon_final");
            }
            let mut failed = telemetry.clone();
            failed.outcome = TerminalOutcomeDto::Failed;
            failed.error = Some(ErrorCode::Cache);
            noted(self.store.record_terminal(&failed), "record_terminal");
            self.push_terminal_events(&failed, AccountingFinalityDto::Final);
            self.finish_question_failure(&call_id, ErrorCode::Cache, &failed);
            self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                lane,
                state: LaneStateDto::Failed,
                code: Some(ErrorCode::Cache),
                fence: ui_fence(&ticket.call.request.fence),
            }));
            self.after_lane_completion(lane);
            return CompletionOutcome::Failed {
                call_id,
                code: ErrorCode::Cache,
            };
        }
        let waiter_count = self
            .queue
            .iter()
            .filter(|queued| {
                queued.stage == QueueStage::WaitingIdentical
                    && queued.submission.request_key == ticket.call.request_key
            })
            .count();
        if waiter_count > 0 {
            self.transient_results.insert(
                ticket.call.request_key,
                TransientResult {
                    output: cache_output,
                    remaining_waiters: waiter_count,
                },
            );
        }
        match lane {
            Lane::Final => {
                let Some(boundary) = final_boundary else {
                    let code = ErrorCode::Internal;
                    self.finish_question_failure(&call_id, code, &telemetry);
                    self.after_lane_completion(lane);
                    return CompletionOutcome::Failed { call_id, code };
                };
                self.awaiting_final_apply.insert(
                    call_id.clone(),
                    AwaitingFinalApply {
                        boundary,
                        application_fence: ticket.call.request.fence.clone(),
                        terminal: telemetry.clone(),
                    },
                );
            }
            Lane::Live => {
                self.pending_live_applications
                    .insert(call_id.clone(), telemetry.clone());
            }
            Lane::PinnedQuestion | Lane::AdHocQuestion => {
                noted(self.store.record_terminal(&telemetry), "record_terminal");
                self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
                self.finish_question_success(&call_id, &validated, &telemetry);
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane,
                    state: LaneStateDto::Clean,
                    code: None,
                    fence: ui_fence(&ticket.call.request.fence),
                }));
                self.after_lane_completion(lane);
            }
        }
        CompletionOutcome::Apply(ApplyReady {
            call_id,
            journal_call_id: None,
            lane,
            fence: ticket.call.request.fence.clone(),
            output: validated,
            recovery_committed: lane == Lane::Final,
        })
    }

    fn after_lane_completion(&mut self, _lane: Lane) {
        // A subscription that progressed while its call ran is offered again by `due_subscriptions`
        // once the quiet period passes: the baseline moved at submission, so the comparison is exact.
        self.trim_ad_hoc();
    }

    /// A Live result is fenced per target row, not per transcript revision: newer rows arriving while a
    /// rewrite was in flight never invalidate it. The store's per-row identity check (row id, speaker,
    /// timing) is the remaining content fence, and a new session generation still discards everything.
    fn transcript_application_is_current(&self, lane: Lane, fence: &RequestFence) -> bool {
        lane != Lane::Live || fence.session_generation == self.watermark.session_generation
    }

    pub fn application_is_current(&self, apply: &ApplyReady) -> bool {
        self.control
            .fence_controls_are_current(apply.lane, &apply.fence)
            && self.transcript_application_is_current(apply.lane, &apply.fence)
    }

    pub fn acknowledge_live_application(
        &mut self,
        call_id: &CallId,
        result: Result<(), ErrorCode>,
    ) -> Result<(), CoordinatorError> {
        let mut telemetry = self
            .pending_live_applications
            .remove(call_id)
            .ok_or(CoordinatorError::UnknownCall)?;
        match result {
            Ok(()) => {
                if self.store.record_terminal(&telemetry).is_err() {
                    tracing::warn!(
                        target: "corti::hosted",
                        call_id = %call_id,
                        "Live application succeeded but history outbox persistence failed"
                    );
                }
                self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane: Lane::Live,
                    state: LaneStateDto::Clean,
                    code: None,
                    fence: ui_fence(&telemetry.fence),
                }));
            }
            Err(code) => {
                tracing::warn!(
                    target: "corti::hosted",
                    call_id = %call_id,
                    ?code,
                    "validated Live rewrite could not be applied to the live transcript"
                );
                telemetry.outcome = if code == ErrorCode::Superseded {
                    TerminalOutcomeDto::Superseded
                } else {
                    TerminalOutcomeDto::Failed
                };
                telemetry.error = Some(code);
                telemetry.late_content_discarded = true;
                noted(self.store.record_terminal(&telemetry), "record_terminal");
                self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane: Lane::Live,
                    state: LaneStateDto::UsingRaw,
                    code: Some(code),
                    fence: ui_fence(&telemetry.fence),
                }));
            }
        }
        self.after_lane_completion(Lane::Live);
        Ok(())
    }

    pub fn cancel_call(&mut self, call_id: &CallId, reason: CancellationReason) -> bool {
        if let Some(active) = self.active.get(call_id) {
            let canceled = active.cancel.cancel(reason);
            if canceled && let Some(boundary) = active.final_boundary.as_ref() {
                noted(self.store.abandon_final(boundary), "abandon_final");
            }
            return canceled;
        }
        if let Some(index) = self
            .queue
            .iter()
            .position(|queued| &queued.submission.request.call_id == call_id)
        {
            let Some(queued) = self.queue.remove(index) else {
                return false;
            };
            self.finish_queued_canceled(&queued, reason);
            return true;
        }
        if let Some(awaiting) = self.awaiting_final_apply.remove(call_id) {
            noted(
                self.store.abandon_final(&awaiting.boundary),
                "abandon_final",
            );
            return true;
        }
        false
    }

    pub fn mark_final_applied(&mut self, call_id: &CallId) -> Result<(), CoordinatorError> {
        self.mark_final_group_applied(std::slice::from_ref(call_id))
    }

    /// Validate every chunk fence before moving any journal row to Applied. Final chunking is
    /// all-or-nothing; a stale member must not leave a partially-applied journal group.
    pub fn mark_final_group_applied(
        &mut self,
        call_ids: &[CallId],
    ) -> Result<(), CoordinatorError> {
        let mut awaiting = Vec::with_capacity(call_ids.len());
        for call_id in call_ids {
            awaiting.push(
                self.awaiting_final_apply
                    .get(call_id)
                    .cloned()
                    .ok_or(CoordinatorError::UnknownCall)?,
            );
        }
        if awaiting.iter().any(|entry| {
            !self
                .control
                .fence_controls_are_current(Lane::Final, &entry.application_fence)
        }) {
            for entry in &awaiting {
                noted(self.store.abandon_final(&entry.boundary), "abandon_final");
            }
            return Err(CoordinatorError::StaleApplication);
        }
        let boundaries = awaiting
            .iter()
            .map(|entry| entry.boundary.clone())
            .collect::<Vec<_>>();
        self.store
            .mark_final_group_applied(&boundaries)
            .map_err(CoordinatorError::Store)
    }

    pub fn mark_final_checkpointed(&mut self, call_id: &CallId) -> Result<(), CoordinatorError> {
        self.mark_final_group_checkpointed(std::slice::from_ref(call_id))
    }

    pub fn mark_final_group_checkpointed(
        &mut self,
        call_ids: &[CallId],
    ) -> Result<(), CoordinatorError> {
        let awaiting = call_ids
            .iter()
            .map(|call_id| self.awaiting_final_apply.get(call_id).cloned())
            .collect::<Option<Vec<_>>>();
        let boundaries = if let Some(entries) = awaiting.as_ref() {
            entries
                .iter()
                .map(|entry| entry.boundary.clone())
                .collect::<Vec<_>>()
        } else {
            // A FilingCheckpoint can outlive the coordinator process. Recover its already-Applied journal
            // boundaries by the content-free call ids and make acknowledgement retryable after restart.
            self.store
                .recover_final_boundaries(call_ids)
                .map_err(CoordinatorError::Store)?
        };
        self.store
            .mark_final_group_checkpointed(&boundaries)
            .map_err(CoordinatorError::Store)?;
        if let Some(entries) = awaiting {
            for entry in entries {
                self.push_terminal_events(&entry.terminal, AccountingFinalityDto::Final);
            }
            if let Some(entry) = call_ids
                .first()
                .and_then(|call_id| self.awaiting_final_apply.get(call_id))
            {
                self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
                    lane: Lane::Final,
                    state: LaneStateDto::Clean,
                    code: None,
                    fence: ui_fence(&entry.application_fence),
                }));
            }
        }
        for call_id in call_ids {
            self.awaiting_final_apply.remove(call_id);
        }
        Ok(())
    }

    pub fn recover_final(
        &mut self,
        recording_id: &str,
    ) -> Result<FinalRecoveryDirective, CoordinatorError> {
        let record = self
            .store
            .recover_final(recording_id)
            .map_err(CoordinatorError::Store)?;
        Ok(match record {
            None
            | Some(FinalRecoveryRecord {
                state: FinalJournalState::Checkpointed,
                ..
            }) => FinalRecoveryDirective::None,
            Some(FinalRecoveryRecord {
                call_id,
                state: FinalJournalState::Prepared,
            }) => FinalRecoveryDirective::ResumePrepared { call_id },
            Some(FinalRecoveryRecord {
                call_id,
                state: FinalJournalState::ResultCached,
            }) => FinalRecoveryDirective::ResumeEncryptedResult { call_id },
            Some(FinalRecoveryRecord {
                call_id,
                state: FinalJournalState::Applied,
            }) => FinalRecoveryDirective::ResumeCheckpoint { call_id },
            Some(FinalRecoveryRecord {
                call_id,
                state: FinalJournalState::Dispatched,
            }) => FinalRecoveryDirective::Fallback {
                call_id,
                code: ErrorCode::AmbiguousDispatch,
                explicit_retry_required: true,
            },
            Some(FinalRecoveryRecord {
                call_id,
                state: FinalJournalState::Abandoned,
            }) => FinalRecoveryDirective::Fallback {
                call_id,
                code: ErrorCode::Canceled,
                explicit_retry_required: false,
            },
        })
    }

    fn reject_provider_credential(&mut self, ticket: &DispatchTicket) {
        let key = (
            ticket.descriptor.provider.clone(),
            ticket.descriptor.transport.clone(),
        );
        let state = ProviderStateDto {
            descriptor: ticket.descriptor.clone(),
            credential: CredentialState::Rejected,
            models: Vec::new(),
            service_error: Some(ErrorCode::AuthRejected),
        };
        self.provider_states.insert(key, state.clone());
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state)));

        let queued_peers = self
            .queue
            .iter()
            .filter(|queued| {
                queued.descriptor.provider == ticket.descriptor.provider
                    && queued.descriptor.transport == ticket.descriptor.transport
            })
            .map(|queued| queued.submission.request.call_id.clone())
            .collect::<Vec<_>>();
        for call_id in queued_peers {
            self.fail_queued_call(&call_id, ErrorCode::AuthRejected);
        }
    }

    fn publish_provider_credential(&mut self, queued: &QueuedCall, credential: CredentialState) {
        let key = (
            queued.descriptor.provider.clone(),
            queued.descriptor.transport.clone(),
        );
        let state = ProviderStateDto {
            descriptor: queued.descriptor.clone(),
            credential,
            models: self
                .provider_states
                .get(&key)
                .map_or_else(Vec::new, |state| state.models.clone()),
            service_error: None,
        };
        self.provider_states.insert(key, state.clone());
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state)));
    }

    fn publish_catalog(&mut self, queued: &QueuedCall, catalog: &ModelCatalog) {
        let key = (
            queued.descriptor.provider.clone(),
            queued.descriptor.transport.clone(),
        );
        let credential = if is_vertex(&queued.submission.request) {
            self.vertex.state().credential_state()
        } else {
            self.provider_states
                .get(&key)
                .map_or(CredentialState::Resolving, |state| state.credential.clone())
        };
        let state = ProviderStateDto {
            descriptor: queued.descriptor.clone(),
            credential,
            models: catalog.models.clone(),
            service_error: None,
        };
        self.provider_states.insert(key, state.clone());
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state)));
    }

    fn publish_service_error(&mut self, queued: &QueuedCall, code: ErrorCode) {
        let key = (
            queued.descriptor.provider.clone(),
            queued.descriptor.transport.clone(),
        );
        let mut state =
            self.provider_states
                .get(&key)
                .cloned()
                .unwrap_or_else(|| ProviderStateDto {
                    descriptor: queued.descriptor.clone(),
                    credential: if is_vertex(&queued.submission.request) {
                        self.vertex.state().credential_state()
                    } else {
                        CredentialState::Resolving
                    },
                    models: Vec::new(),
                    service_error: None,
                });
        state.service_error = Some(code);
        self.provider_states.insert(key, state.clone());
        self.push_event(CoordinatorEventDto::ProviderState(Box::new(state)));
    }

    fn expire_queued(&mut self, now: u64) {
        let expired: Vec<(CallId, Lane)> = self
            .queue
            .iter()
            .filter(|queued| queued.submission.request.deadline.is_expired_at(now))
            .map(|queued| {
                (
                    queued.submission.request.call_id.clone(),
                    queued.submission.request.lane,
                )
            })
            .collect();
        for (call_id, lane) in expired {
            tracing::warn!(
                target: "corti::hosted",
                call_id = %call_id,
                ?lane,
                provider_sent = false,
                "hosted call expired before it was dispatched"
            );
            self.fail_queued_call(&call_id, ErrorCode::Timeout);
        }
    }

    fn expire_active(&mut self, now: u64) {
        let mut cancellations = Vec::new();
        for (call_id, active) in &self.active {
            let live_first_text_expired = active.context.lane == Lane::Live
                && !active.first_text_seen
                && active.dispatch_started_at_micros.is_some_and(|started| {
                    now.saturating_sub(started) >= self.deadlines.live_first_text_micros
                });
            if live_first_text_expired || active.deadline.is_expired_at(now) {
                cancellations.push((call_id.clone(), live_first_text_expired));
            }
        }
        for (call_id, first_text_expired) in cancellations {
            if let Some(active) = self.active.get(&call_id) {
                tracing::warn!(
                    target: "corti::hosted",
                    call_id = %call_id,
                    lane = ?active.context.lane,
                    provider_sent = active.provider_request_sent,
                    first_text_expired,
                    "hosted call exceeded its deadline and was canceled"
                );
                active.cancel.cancel(CancellationReason::Deadline);
                if let Some(boundary) = active.final_boundary.as_ref() {
                    noted(self.store.abandon_final(boundary), "abandon_final");
                }
            }
        }
    }

    fn cancel_scope(&mut self, scope: CancellationScope) {
        let matches = |lane: Lane| match scope {
            CancellationScope::None => false,
            CancellationScope::All(_) => true,
            CancellationScope::Family(family, _) => family.contains(lane),
            CancellationScope::Pinned(_) => lane == Lane::PinnedQuestion,
        };
        let reason = match scope {
            CancellationScope::None => return,
            CancellationScope::All(reason)
            | CancellationScope::Family(_, reason)
            | CancellationScope::Pinned(reason) => reason,
        };
        for active in self.active.values() {
            if matches(active.context.lane) {
                active.cancel.cancel(reason);
                if let Some(boundary) = active.final_boundary.as_ref() {
                    noted(self.store.abandon_final(boundary), "abandon_final");
                }
            }
        }
        if matches(Lane::Live) {
            let pending_live = self
                .pending_live_applications
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            for call_id in pending_live {
                noted(
                    self.acknowledge_live_application(&call_id, Err(ErrorCode::Superseded)),
                    "acknowledge_live_application",
                );
            }
        }
        let mut retained = VecDeque::with_capacity(self.queue.len());
        let mut removed = Vec::new();
        while let Some(queued) = self.queue.pop_front() {
            if matches(queued.submission.request.lane) {
                removed.push(queued);
            } else {
                retained.push_back(queued);
            }
        }
        self.queue = retained;
        for queued in removed {
            self.finish_queued_canceled(&queued, reason);
        }
    }

    fn remove_queued_lane(&mut self, lane: Lane, reason: CancellationReason) {
        let mut retained = VecDeque::with_capacity(self.queue.len());
        let mut removed = Vec::new();
        while let Some(queued) = self.queue.pop_front() {
            if queued.submission.request.lane == lane {
                removed.push(queued);
            } else {
                retained.push_back(queued);
            }
        }
        self.queue = retained;
        for queued in removed {
            self.finish_queued_canceled(&queued, reason);
        }
    }

    fn fail_queued_call(&mut self, call_id: &CallId, code: ErrorCode) {
        let Some(index) = self
            .queue
            .iter()
            .position(|queued| &queued.submission.request.call_id == call_id)
        else {
            return;
        };
        if let Some(queued) = self.queue.remove(index) {
            self.finish_queued_failure(&queued, code);
        }
    }

    fn finish_queued_canceled(&mut self, queued: &QueuedCall, reason: CancellationReason) {
        self.restore_subscription_baseline(&queued.submission.request);
        let (outcome, code) = cancellation_outcome(reason);
        if let Some(boundary) = (queued.submission.request.lane == Lane::Final)
            .then(|| final_boundary(&queued.submission))
            .filter(|_| queued.final_prepared)
        {
            noted(self.store.abandon_final(&boundary), "abandon_final");
        }
        let telemetry = self.telemetry_for_queued(
            queued,
            outcome,
            Some(code),
            false,
            false,
            CacheObservation::None,
            NormalizedUsage::unknown(),
            CostEstimate::unavailable(),
            LatencyFields::default(),
            None,
        );
        noted(self.store.record_terminal(&telemetry), "record_terminal");
        self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
        self.finish_question_failure(&queued.submission.request.call_id, code, &telemetry);
    }

    fn finish_queued_failure(&mut self, queued: &QueuedCall, code: ErrorCode) {
        self.restore_subscription_baseline(&queued.submission.request);
        if let Some(boundary) = (queued.submission.request.lane == Lane::Final)
            .then(|| final_boundary(&queued.submission))
            .filter(|_| queued.final_prepared)
        {
            noted(self.store.abandon_final(&boundary), "abandon_final");
        }
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "every code that isn't a stop is a failure"
        )]
        let outcome = match code {
            ErrorCode::Timeout => TerminalOutcomeDto::Timeout,
            ErrorCode::Canceled => TerminalOutcomeDto::Canceled,
            ErrorCode::Superseded => TerminalOutcomeDto::Superseded,
            _ => TerminalOutcomeDto::Failed,
        };
        let telemetry = self.telemetry_for_queued(
            queued,
            outcome,
            Some(code),
            false,
            false,
            CacheObservation::None,
            NormalizedUsage::unknown(),
            CostEstimate::unavailable(),
            LatencyFields::default(),
            None,
        );
        noted(self.store.record_terminal(&telemetry), "record_terminal");
        self.push_terminal_events(&telemetry, AccountingFinalityDto::Final);
        self.finish_question_failure(&queued.submission.request.call_id, code, &telemetry);
        self.push_event(CoordinatorEventDto::LaneState(LaneStateEventDto {
            lane: queued.submission.request.lane,
            state: LaneStateDto::Failed,
            code: Some(code),
            fence: ui_fence(&queued.submission.request.fence),
        }));
    }

    fn finish_question_success(
        &mut self,
        call_id: &CallId,
        output: &ValidatedOutput,
        telemetry: &TerminalTelemetryDto,
    ) {
        let Some(item) = self.ad_hoc.iter_mut().find(|item| &item.call_id == call_id) else {
            return;
        };
        item.status = QuestionStatusDto::Completed;
        item.error = None;
        item.usage = Some(telemetry.usage);
        item.cost = Some(telemetry.cost.clone());
        item.answer = output
            .answer()
            .map(|answer| SensitiveText::new(answer.to_owned()));
    }

    fn finish_question_failure(
        &mut self,
        call_id: &CallId,
        code: ErrorCode,
        telemetry: &TerminalTelemetryDto,
    ) {
        let status = if matches!(code, ErrorCode::Canceled | ErrorCode::Superseded) {
            QuestionStatusDto::Canceled
        } else {
            QuestionStatusDto::Failed
        };
        if let Some(item) = self.ad_hoc.iter_mut().find(|item| &item.call_id == call_id) {
            item.status = status;
            item.error = Some(code);
            item.usage = Some(telemetry.usage);
            item.cost = Some(telemetry.cost.clone());
        }
    }

    fn set_question_status(
        &mut self,
        call_id: &CallId,
        status: QuestionStatusDto,
        error: Option<ErrorCode>,
    ) {
        if let Some(item) = self.ad_hoc.iter_mut().find(|item| &item.call_id == call_id) {
            item.status = status;
            item.error = error;
        }
    }

    fn trim_ad_hoc(&mut self) {
        loop {
            let bytes: usize = self
                .ad_hoc
                .iter()
                .map(|item| {
                    item.question
                        .len()
                        .saturating_add(item.answer.as_ref().map_or(0, SensitiveText::len))
                })
                .sum();
            if self.ad_hoc.len() <= MAX_VISIBLE_AD_HOC_EXCHANGES
                && bytes <= MAX_VISIBLE_ASSISTANT_BYTES
            {
                break;
            }
            let Some(index) = self.ad_hoc.iter().position(|item| {
                !matches!(
                    item.status,
                    QuestionStatusDto::Queued
                        | QuestionStatusDto::WaitingForCredential
                        | QuestionStatusDto::Running
                )
            }) else {
                break;
            };
            self.ad_hoc.remove(index);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate fact of the request, and no caller holds them grouped"
    )]
    fn telemetry_for_queued(
        &self,
        queued: &QueuedCall,
        outcome: TerminalOutcomeDto,
        error: Option<ErrorCode>,
        provider_request_sent: bool,
        late: bool,
        cache: CacheObservation,
        usage: NormalizedUsage,
        cost: CostEstimate,
        latency: LatencyFields,
        dispatched_at_unix_ms: Option<i64>,
    ) -> TerminalTelemetryDto {
        TerminalTelemetryDto {
            call_id: queued.submission.request.call_id.clone(),
            recording_id: queued.submission.recording_id.clone(),
            request_group_id: queued.submission.request.group_id.clone(),
            target_id: queued.submission.request.target_id.clone(),
            lane: queued.submission.request.lane,
            attempt_no: 1,
            fence: queued.submission.request.fence.clone(),
            provider: queued.submission.request.provider.clone(),
            transport: queued.submission.request.transport.clone(),
            model: queued.submission.request.model.clone(),
            support_tier: queued.descriptor.support_tier,
            adapter_version: queued.submission.adapter_version,
            prompt_version: corti_postprocess::PROMPT_TEMPLATE_VERSION,
            output_schema_version: corti_postprocess::OUTPUT_SCHEMA_VERSION,
            outcome,
            error,
            provider_request_sent,
            late_content_discarded: late,
            cache,
            usage,
            cost,
            latency,
            queued_at_unix_ms: queued.queued_at_unix_ms,
            dispatched_at_unix_ms,
            completed_at_unix_ms: self.clock.unix_millis(),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate fact of the request, and no caller holds them grouped"
    )]
    fn telemetry_for_ticket(
        &self,
        ticket: &DispatchTicket,
        outcome: TerminalOutcomeDto,
        error: Option<ErrorCode>,
        provider_request_sent: bool,
        late: bool,
        cache: CacheObservation,
        usage: NormalizedUsage,
        cost: CostEstimate,
        latency: LatencyFields,
        dispatched_at_unix_ms: Option<i64>,
    ) -> TerminalTelemetryDto {
        TerminalTelemetryDto {
            call_id: ticket.call.request.call_id.clone(),
            recording_id: ticket.call.recording_id.clone(),
            request_group_id: ticket.call.request.group_id.clone(),
            target_id: ticket.call.request.target_id.clone(),
            lane: ticket.call.request.lane,
            attempt_no: 1,
            fence: ticket.call.request.fence.clone(),
            provider: ticket.call.request.provider.clone(),
            transport: ticket.call.request.transport.clone(),
            model: ticket.call.request.model.clone(),
            support_tier: ticket.descriptor.support_tier,
            adapter_version: ticket.call.adapter_version,
            prompt_version: corti_postprocess::PROMPT_TEMPLATE_VERSION,
            output_schema_version: corti_postprocess::OUTPUT_SCHEMA_VERSION,
            outcome,
            error,
            provider_request_sent,
            late_content_discarded: late,
            cache,
            usage,
            cost,
            latency,
            queued_at_unix_ms: ticket.queued_at_unix_ms,
            dispatched_at_unix_ms,
            completed_at_unix_ms: self.clock.unix_millis(),
        }
    }

    fn push_terminal_events(
        &mut self,
        telemetry: &TerminalTelemetryDto,
        finality: AccountingFinalityDto,
    ) {
        self.push_event(CoordinatorEventDto::Accounting(Box::new(
            AccountingEventDto {
                call_id: telemetry.call_id.clone(),
                recording_id: telemetry.recording_id.clone(),
                lane: telemetry.lane,
                fence: telemetry.fence.clone(),
                finality,
                usage: telemetry.usage,
                cost: telemetry.cost.clone(),
                late: telemetry.late_content_discarded,
            },
        )));
        self.push_event(CoordinatorEventDto::Terminal(Box::new(telemetry.clone())));
    }

    fn push_event(&mut self, event: CoordinatorEventDto) {
        if self.events.len() >= MAX_COORDINATOR_EVENTS {
            // State/accounting events are repairable from snapshots/store. Keep the queue bounded rather than
            // ever applying backpressure to row publication.
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

fn final_boundary(submission: &RequestSubmission) -> FinalJournalBoundary {
    FinalJournalBoundary {
        recording_id: submission.recording_id.clone(),
        request_group_id: submission.request.group_id.clone(),
        call_id: submission.request.call_id.clone(),
        request_key: submission.request_key,
        fence: submission.request.fence.clone(),
    }
}

fn ui_fence(fence: &RequestFence) -> UiFenceDto {
    UiFenceDto {
        process_epoch: fence.process_epoch,
        session_generation: fence.session_generation,
        control_revision: fence.control_revision,
        lane_revision: fence.lane_revision,
    }
}

fn request_context(request: &HostedRequest) -> EventContext {
    EventContext {
        call_id: request.call_id.clone(),
        group_id: request.group_id.clone(),
        target_id: request.target_id.clone(),
        lane: request.lane,
        fence: request.fence.clone(),
    }
}

fn is_vertex(request: &HostedRequest) -> bool {
    let descriptor = corti_postprocess::KnownTransport::VertexDirect.descriptor();
    request.provider == descriptor.provider && request.transport == descriptor.transport
}

fn validate_exact_model(queued: &QueuedCall, catalog: &ModelCatalog) -> Result<(), ErrorCode> {
    let request = &queued.submission.request;
    let Some(model) = catalog.find_exact(&request.model, queued.submission.scope.region.as_deref())
    else {
        return Err(ErrorCode::ModelUnavailable);
    };
    if model.provider != request.provider
        || model.transport != request.transport
        || model.support_tier != queued.descriptor.support_tier
        || model.billing_basis != queued.descriptor.billing_basis
        || !model.account_scoped_available
        || model.deprecated
        || !model.capabilities.text_input
        || !model.capabilities.text_output
        || !model.capabilities.structured_output
    {
        return Err(ErrorCode::PolicyBlocked);
    }
    match request.cache_policy.provider {
        ProviderCacheMode::ExplicitStablePrefix if !model.capabilities.explicit_prefix_cache => {
            Err(ErrorCode::PolicyBlocked)
        }
        ProviderCacheMode::UnavoidableImplicit if !model.capabilities.implicit_cache_may_apply => {
            Err(ErrorCode::PolicyBlocked)
        }
        ProviderCacheMode::Off if model.capabilities.implicit_cache_may_apply => {
            Err(ErrorCode::PolicyBlocked)
        }
        ProviderCacheMode::Off
        | ProviderCacheMode::ExplicitStablePrefix
        | ProviderCacheMode::UnavoidableImplicit
        | ProviderCacheMode::Unavailable => Ok(()),
    }
}

fn validate_output(
    submission: &RequestSubmission,
    output: ProviderOutput,
) -> Result<ValidatedOutput, ErrorCode> {
    match (submission.request.lane, output) {
        (Lane::Live | Lane::Final, ProviderOutput::Rewrite(output)) => {
            let bytes = serde_json::to_vec(&output)
                .map_err(|error| noted_as(&error, ErrorCode::MalformedOutput))?;
            let validated: ValidatedRewrite = parse_and_validate_rewrite(
                &bytes,
                &submission.request.targets,
                RewriteValidationLimits {
                    request_max_output_bytes: submission.request_max_output_bytes,
                    catalog_max_output_bytes: submission.catalog_max_output_bytes,
                },
            )
            .map_err(|error| noted_as(&error, ErrorCode::MalformedOutput))?;
            let rows = validated
                .apply_to(&submission.request.targets)
                .map_err(|error| noted_as(&error, ErrorCode::MalformedOutput))?;
            Ok(ValidatedOutput::Rewrite { rows })
        }
        (Lane::AdHocQuestion | Lane::PinnedQuestion, ProviderOutput::Question(question)) => {
            let bytes = serde_json::to_vec(&question.output)
                .map_err(|error| noted_as(&error, ErrorCode::MalformedOutput))?;
            let validated: ValidatedQuestion = parse_and_validate_question(
                &bytes,
                &submission.request.context,
                submission.expected_context_truncated,
                submission
                    .request_max_output_bytes
                    .min(submission.catalog_max_output_bytes)
                    .min(MAX_VISIBLE_ASSISTANT_BYTES),
            )
            .map_err(|error| noted_as(&error, ErrorCode::MalformedOutput))?;
            Ok(ValidatedOutput::Question {
                answer: validated.answer().to_owned(),
                cited_row_ids: validated.cited_row_ids().to_vec(),
                context_truncated: validated.context_truncated(),
            })
        }
        _ => Err(ErrorCode::MalformedOutput),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate fact of the request, and no caller holds them grouped"
)]
fn estimate_cost(
    pricing: &dyn PricingCatalog,
    descriptor: &ProviderDescriptor,
    model: &ModelId,
    region: Option<&str>,
    dispatched_at_unix_ms: Option<i64>,
    provider_request_sent: bool,
    cache: CacheObservation,
    usage: &NormalizedUsage,
) -> CostEstimate {
    if !provider_request_sent {
        return if cache == CacheObservation::Local {
            CostEstimate::no_provider_request()
        } else {
            CostEstimate::unavailable()
        };
    }
    let Some(dispatch_unix_ms) = dispatched_at_unix_ms else {
        return CostEstimate::unavailable();
    };
    pricing
        .estimate(
            PricingQuery {
                provider: &descriptor.provider,
                exact_model_id: model,
                region,
                support_tier: descriptor.support_tier,
                dispatch_unix_ms,
                billing_basis: descriptor.billing_basis,
            },
            usage,
        )
        .unwrap_or_else(|_| CostEstimate::unavailable())
}

fn cancellation_outcome(reason: CancellationReason) -> (TerminalOutcomeDto, ErrorCode) {
    match reason {
        CancellationReason::Superseded
        | CancellationReason::SteeringChanged
        | CancellationReason::WordBankChanged
        | CancellationReason::ModelChanged => {
            (TerminalOutcomeDto::Superseded, ErrorCode::Superseded)
        }
        CancellationReason::Deadline => (TerminalOutcomeDto::Timeout, ErrorCode::Timeout),
        CancellationReason::Explicit
        | CancellationReason::MasterDisabled
        | CancellationReason::LaneDisabled
        | CancellationReason::SessionEnded
        | CancellationReason::Shutdown => (TerminalOutcomeDto::Canceled, ErrorCode::Canceled),
    }
}

/// Bounded hot-path handoff. Capture/live-ASR uses only `try_send`; the separate blocking barrier is reserved
/// for the already-finished ASR/final boundary and cannot enter a capture callback.
pub struct CoordinatorIngress {
    sender: SyncSender<HotPathCommand>,
}

impl Clone for CoordinatorIngress {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
        }
    }
}

pub enum HotPathCommand {
    FinalizedRows {
        recording_id: String,
        rows: Vec<TranscriptRow>,
    },
    LiveRequest {
        submission: Box<RequestSubmission>,
        watermark: TranscriptWatermark,
    },
    /// Off-hot-path FIFO fence used after ASR is complete, before a final request snapshots the ledger.
    Barrier { reply: Sender<()> },
}

impl fmt::Debug for HotPathCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FinalizedRows { recording_id, rows } => f
                .debug_struct("FinalizedRows")
                .field("recording_id", recording_id)
                .field("row_count", &rows.len())
                .finish(),
            Self::LiveRequest {
                submission,
                watermark,
            } => f
                .debug_struct("LiveRequest")
                .field("submission", submission)
                .field("watermark", watermark)
                .finish(),
            Self::Barrier { .. } => f.write_str("Barrier(<reply>)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum IngressError {
    #[error("hosted coordinator is saturated")]
    Full,
    #[error("hosted coordinator has stopped")]
    Disconnected,
}

impl CoordinatorIngress {
    pub fn bounded(capacity: usize) -> (Self, Receiver<HotPathCommand>) {
        let (sender, receiver) = sync_channel(capacity);
        (Self { sender }, receiver)
    }

    pub fn standard() -> (Self, Receiver<HotPathCommand>) {
        Self::bounded(COORDINATOR_COMMAND_CAPACITY)
    }

    pub fn try_send(&self, command: HotPathCommand) -> Result<(), IngressError> {
        self.sender.try_send(command).map_err(|error| match error {
            TrySendError::Full(_) => IngressError::Full,
            TrySendError::Disconnected(_) => IngressError::Disconnected,
        })
    }

    /// Wait until every earlier ingress item has been observed. This is intentionally blocking and may be
    /// called only after capture/ASR is complete; the hot path above exposes `try_send` only.
    pub fn barrier(&self) -> Result<(), IngressError> {
        let (reply, receive) = std::sync::mpsc::channel();
        self.sender
            .send(HotPathCommand::Barrier { reply })
            .map_err(|std::sync::mpsc::SendError(_)| IngressError::Disconnected)?;
        receive
            .recv()
            .map_err(|std::sync::mpsc::RecvError| IngressError::Disconnected)
    }
}

/// Bounded provider-event handoff for worker sinks. Workers may retry/coalesce off the hot path; this receiver
/// is drained by the coordinator and cannot grow without bound.
pub struct BoundedProviderEventSink {
    sender: SyncSender<ProviderEvent>,
}

impl BoundedProviderEventSink {
    pub fn channel() -> (Arc<Self>, Receiver<ProviderEvent>) {
        let (sender, receiver) = sync_channel(PROVIDER_EVENT_CAPACITY);
        (Arc::new(Self { sender }), receiver)
    }
}

impl ProviderEventSink for BoundedProviderEventSink {
    fn emit(&self, event: ProviderEvent) {
        // Provider workers are explicitly allowed to block off the capture/ASR path. A bounded blocking send
        // preserves terminal usage instead of allocating an unbounded event queue.
        if self.sender.send(event).is_err() {
            tracing::debug!(target: "corti::hosted", "the coordinator stopped before a provider event");
        }
    }
}

pub fn drain_provider_events(
    receiver: &Receiver<ProviderEvent>,
    coordinator: &mut PostprocessCoordinator,
) -> Result<usize, CoordinatorError> {
    let mut drained = 0;
    loop {
        match receiver.try_recv() {
            Ok(event) => {
                coordinator.on_provider_event(event)?;
                drained += 1;
            }
            Err(TryRecvError::Empty) => return Ok(drained),
            Err(TryRecvError::Disconnected) => return Ok(drained),
        }
    }
}

/// Logs a store or bookkeeping failure that doesn't change the outcome being reported.
fn noted<T, E: fmt::Display>(result: Result<T, E>, step: &'static str) {
    if let Err(error) = result {
        tracing::warn!(target: "corti::hosted", step, %error, "hosted bookkeeping step failed");
    }
}

fn noted_as<C: fmt::Display>(cause: &impl fmt::Display, outcome: C) -> C {
    tracing::warn!(target: "corti::hosted", %cause, %outcome, "hosted step failed");
    outcome
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicI64, AtomicU64, Ordering},
    };

    use corti_postprocess::{
        AdapterCapabilities, BillingBasis, CachePolicy, CanonicalPrompt, ConnectionScopeId,
        CredentialSourceKind, CurrencyCode, DigestKey, InputTokenAccounting, KnownTransport,
        ModelId, NormalizedUsage, OUTPUT_SCHEMA_VERSION, OutputTokenAccounting,
        PROMPT_TEMPLATE_VERSION, PricingError, QuestionOutput, QuestionTerminal, RawUsage,
        Replacement, RequestGroupId, RequestKeyMaterial, RewriteOutput, RowId, TargetId, Tariff,
        TariffCatalog, TariffRates, TextDelta, WordBankDocument,
    };

    use super::*;
    use crate::subscriptions::DEFAULT_QUIET_MICROS;

    #[derive(Clone)]
    struct FakeClock {
        monotonic: Arc<AtomicU64>,
        wall: Arc<AtomicI64>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                monotonic: Arc::new(AtomicU64::new(0)),
                wall: Arc::new(AtomicI64::new(1_800_000_000_000)),
            }
        }

        fn now(&self) -> u64 {
            self.monotonic.load(Ordering::SeqCst)
        }

        fn set(&self, value: u64) {
            self.monotonic.store(value, Ordering::SeqCst);
        }

        fn advance(&self, micros: u64) {
            self.monotonic.fetch_add(micros, Ordering::SeqCst);
            let millis = i64::try_from(micros / 1_000).unwrap();
            self.wall.fetch_add(millis, Ordering::SeqCst);
        }
    }

    impl ProviderClock for FakeClock {
        fn monotonic_micros(&self) -> u64 {
            self.now()
        }
    }

    impl CoordinatorClock for FakeClock {
        fn unix_millis(&self) -> i64 {
            self.wall.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct PersistenceState {
        snapshots: Vec<ControlSnapshotDto>,
        fail: bool,
    }

    struct FakePersistence(Arc<Mutex<PersistenceState>>);

    impl ControlPersistence for FakePersistence {
        fn persist(&mut self, snapshot: &ControlSnapshotDto) -> Result<(), ErrorCode> {
            let mut state = self.0.lock().unwrap();
            if state.fail {
                return Err(ErrorCode::Cache);
            }
            state.snapshots.push(snapshot.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct StoreState {
        lookups: VecDeque<ExactLookup>,
        trace: Vec<&'static str>,
        commits: Vec<(CallId, ValidatedOutput)>,
        telemetry: Vec<TerminalTelemetryDto>,
        journal: Vec<(CallId, FinalJournalState)>,
        recovery: Option<FinalRecoveryRecord>,
    }

    struct FakeStore(Arc<Mutex<StoreState>>);

    impl EncryptedPostprocessStore for FakeStore {
        fn lookup_exact(&mut self, _key: RequestKey) -> Result<ExactLookup, ErrorCode> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("lookup");
            Ok(state.lookups.pop_front().unwrap_or(ExactLookup::Miss))
        }

        fn evict_corrupt(&mut self, _key: RequestKey) -> Result<(), ErrorCode> {
            self.0.lock().unwrap().trace.push("evict");
            Ok(())
        }

        fn prepare_final(
            &mut self,
            boundary: &FinalJournalBoundary,
            _output_reserve_bytes: usize,
        ) -> Result<(), ErrorCode> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("prepared");
            state
                .journal
                .push((boundary.call_id.clone(), FinalJournalState::Prepared));
            Ok(())
        }

        fn mark_final_dispatched(
            &mut self,
            boundary: &FinalJournalBoundary,
        ) -> Result<(), ErrorCode> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("dispatched");
            state
                .journal
                .push((boundary.call_id.clone(), FinalJournalState::Dispatched));
            Ok(())
        }

        fn commit_validated(&mut self, commit: StoreCommit<'_>) -> Result<(), ErrorCode> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("commit");
            state
                .commits
                .push((commit.telemetry.call_id.clone(), commit.output.clone()));
            state.telemetry.push(commit.telemetry.clone());
            if let Some(boundary) = commit.final_boundary {
                state
                    .journal
                    .push((boundary.call_id.clone(), FinalJournalState::ResultCached));
            }
            Ok(())
        }

        fn abandon_final(&mut self, boundary: &FinalJournalBoundary) -> Result<(), ErrorCode> {
            self.0
                .lock()
                .unwrap()
                .journal
                .push((boundary.call_id.clone(), FinalJournalState::Abandoned));
            Ok(())
        }

        fn mark_final_group_applied(
            &mut self,
            boundaries: &[FinalJournalBoundary],
        ) -> Result<(), ErrorCode> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("group_applied");
            state.journal.extend(
                boundaries
                    .iter()
                    .map(|boundary| (boundary.call_id.clone(), FinalJournalState::Applied)),
            );
            Ok(())
        }

        fn mark_final_group_checkpointed(
            &mut self,
            boundaries: &[FinalJournalBoundary],
        ) -> Result<(), ErrorCode> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("group_checkpointed");
            state.journal.extend(
                boundaries
                    .iter()
                    .map(|boundary| (boundary.call_id.clone(), FinalJournalState::Checkpointed)),
            );
            Ok(())
        }

        fn recover_final(
            &mut self,
            _recording_id: &str,
        ) -> Result<Option<FinalRecoveryRecord>, ErrorCode> {
            Ok(self.0.lock().unwrap().recovery.clone())
        }

        fn record_terminal(&mut self, telemetry: &TerminalTelemetryDto) -> Result<(), ErrorCode> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("telemetry");
            state.telemetry.push(telemetry.clone());
            Ok(())
        }
    }

    struct ProviderState {
        trace: Vec<&'static str>,
        credential: CredentialState,
        catalog_error: Option<ErrorCode>,
    }

    struct FakeProviders(Arc<Mutex<ProviderState>>);

    impl ProviderAccess for FakeProviders {
        fn descriptor(
            &self,
            provider: &ProviderId,
            transport: &TransportId,
        ) -> Option<ProviderDescriptor> {
            self.0.lock().unwrap().trace.push("descriptor");
            known_descriptor(provider, transport)
        }

        fn credential_state(
            &self,
            _provider: &ProviderId,
            _transport: &TransportId,
        ) -> CredentialState {
            let mut state = self.0.lock().unwrap();
            state.trace.push("auth");
            state.credential.clone()
        }

        fn catalog(
            &self,
            provider: &ProviderId,
            transport: &TransportId,
            scope: &ProviderScope,
        ) -> Result<ModelCatalog, PostprocessError> {
            let mut state = self.0.lock().unwrap();
            state.trace.push("catalog");
            if let Some(code) = state.catalog_error {
                return Err(code.into());
            }
            let descriptor = known_descriptor(provider, transport).ok_or(PostprocessError {
                code: ErrorCode::ModelUnavailable,
            })?;
            Ok(ModelCatalog {
                models: vec![model_descriptor(&descriptor, scope.region.clone(), true)],
            })
        }
    }

    fn known_descriptor(
        provider: &ProviderId,
        transport: &TransportId,
    ) -> Option<ProviderDescriptor> {
        [
            KnownTransport::OpenAiDirect,
            KnownTransport::VertexDirect,
            KnownTransport::AnthropicDirect,
            KnownTransport::ChatGptSubscription,
            KnownTransport::ClaudeSubscription,
            KnownTransport::BedrockRuntime,
        ]
        .into_iter()
        .map(KnownTransport::descriptor)
        .find(|descriptor| &descriptor.provider == provider && &descriptor.transport == transport)
    }

    fn model_descriptor(
        descriptor: &ProviderDescriptor,
        region: Option<String>,
        benchmarked_for_live: bool,
    ) -> ModelDescriptor {
        ModelDescriptor {
            provider: descriptor.provider.clone(),
            transport: descriptor.transport.clone(),
            support_tier: descriptor.support_tier,
            exact_model_id: ModelId::new("fixture-model-v1").unwrap(),
            account_scoped_available: true,
            region,
            max_context_tokens: 32_000,
            max_output_tokens: 4_096,
            capabilities: AdapterCapabilities {
                text_input: true,
                text_output: true,
                streaming: true,
                structured_output: true,
                explicit_prefix_cache: true,
                implicit_cache_may_apply: false,
            },
            billing_basis: descriptor.billing_basis,
            tariff_version: Some("fixture-tariff-v1".into()),
            deprecated: false,
            benchmarked_for_live,
        }
    }

    struct Harness {
        coordinator: PostprocessCoordinator,
        clock: FakeClock,
        persistence: Arc<Mutex<PersistenceState>>,
        store: Arc<Mutex<StoreState>>,
        providers: Arc<Mutex<ProviderState>>,
    }

    impl Harness {
        fn new() -> Self {
            let clock = FakeClock::new();
            let persistence = Arc::new(Mutex::new(PersistenceState::default()));
            let store = Arc::new(Mutex::new(StoreState::default()));
            let providers = Arc::new(Mutex::new(ProviderState {
                trace: Vec::new(),
                credential: CredentialState::Ready {
                    expires_at_unix_ms: None,
                    source: CredentialSourceKind::Keychain,
                },
                catalog_error: None,
            }));
            let pricing = Arc::new(pricing_catalog());
            let coordinator = PostprocessCoordinator::new(
                ProcessEpoch(77),
                Arc::new(clock.clone()),
                Arc::new(DigestKey::new([77; 32])),
                Box::new(FakePersistence(Arc::clone(&persistence))),
                Box::new(FakeStore(Arc::clone(&store))),
                Box::new(FakeProviders(Arc::clone(&providers))),
                pricing,
            );
            Self {
                coordinator,
                clock,
                persistence,
                store,
                providers,
            }
        }

        fn configure(&mut self, family: LaneFamily, transport: KnownTransport) {
            let descriptor = transport.descriptor();
            let selection = LaneSelectionDto {
                provider: Some(descriptor.provider),
                transport: Some(descriptor.transport),
                model: Some(ModelId::new("fixture-model-v1").unwrap()),
                cache_policy: fixture_cache_policy(),
            };
            self.coordinator
                .apply_patch(ControlPatch::SetLaneSelection {
                    lane: family,
                    selection,
                })
                .unwrap();
            self.coordinator
                .apply_patch(ControlPatch::SetLaneEnabled {
                    lane: family,
                    enabled: true,
                })
                .unwrap();
        }

        fn enable_master(&mut self) {
            self.coordinator
                .apply_patch(ControlPatch::SetEgressAcknowledged(true))
                .unwrap();
            self.coordinator
                .apply_patch(ControlPatch::SetMaster(true))
                .unwrap();
        }

        /// Most coordinator unit tests are about scheduling after provider preparation. Drive the injected
        /// fake synchronously here; service-level tests exercise the real asynchronous worker boundary.
        fn dispatch_next(&mut self) -> DispatchOutcome {
            loop {
                match self.coordinator.dispatch_next() {
                    DispatchOutcome::Prepare(request) => {
                        let providers = self.coordinator.provider_access();
                        let preparation = prepare_provider(providers.as_ref(), &request.spec);
                        let outcome = self
                            .coordinator
                            .complete_provider_prepare(request, preparation);
                        if matches!(outcome, DispatchOutcome::Failed { .. }) {
                            return outcome;
                        }
                    }
                    DispatchOutcome::Waiting
                        if self.coordinator.queue.iter().any(|queued| {
                            queued.stage == QueueStage::Prepared
                                && queued.eligible_at_micros <= self.clock.now()
                        }) => {}
                    outcome @ (DispatchOutcome::Ticket(_)
                    | DispatchOutcome::CacheApply(_)
                    | DispatchOutcome::Waiting
                    | DispatchOutcome::Backpressured
                    | DispatchOutcome::Failed { .. }
                    | DispatchOutcome::Empty) => return outcome,
                }
            }
        }
    }

    fn fixture_cache_policy() -> CachePolicy {
        CachePolicy {
            local: LocalCacheMode::Reusable,
            provider: ProviderCacheMode::Off,
        }
    }

    fn pricing_catalog() -> TariffCatalog {
        let tariffs = [
            KnownTransport::OpenAiDirect.descriptor(),
            KnownTransport::VertexDirect.descriptor(),
            KnownTransport::AnthropicDirect.descriptor(),
        ]
        .into_iter()
        .map(|descriptor| Tariff {
            tariff_id: format!("fixture-{}", descriptor.provider.as_str()),
            provider: descriptor.provider,
            exact_model_id: ModelId::new("fixture-model-v1").unwrap(),
            region: None,
            support_tier: descriptor.support_tier,
            effective_from_unix_ms: 0,
            effective_until_unix_ms: None,
            currency: CurrencyCode::usd(),
            input_accounting: InputTokenAccounting::ClassesDisjoint,
            output_accounting: OutputTokenAccounting::IncludesReasoning,
            rates: TariffRates {
                input_micros_per_million: Some(1_000_000),
                output_micros_per_million: Some(2_000_000),
                cached_read_micros_per_million: None,
                cached_write_micros_per_million: None,
                reasoning_micros_per_million: None,
            },
        })
        .collect();
        TariffCatalog {
            version: "fixture-pricing-v1".into(),
            source_url: "https://fixture.invalid/pricing".into(),
            retrieved_at_unix_ms: 0,
            valid_until_unix_ms: i64::MAX,
            tariffs,
        }
    }

    fn row(id: u64, text: impl Into<String>, start_ms: u64, end_ms: u64) -> TranscriptRow {
        TranscriptRow {
            row_id: RowId::new(format!("fixture-row-{id}")).unwrap(),
            speaker: "Fixture speaker".into(),
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    fn dummy_fence() -> RequestFence {
        RequestFence {
            process_epoch: ProcessEpoch(1),
            session_generation: 0,
            transcript_revision: 0,
            control_revision: 0,
            lane_revision: 0,
            steering_revision: 0,
            bank_revision: 0,
            question_revision: None,
        }
    }

    fn submission(
        call: &str,
        lane: Lane,
        transport: KnownTransport,
        now: u64,
        target_rows: Vec<TranscriptRow>,
        context_rows: Vec<TranscriptRow>,
    ) -> RequestSubmission {
        let descriptor = transport.descriptor();
        let model = ModelId::new("fixture-model-v1").unwrap();
        let scope_id = ConnectionScopeId::new("fixture-scope").unwrap();
        let scope = ProviderScope {
            connection_scope_id: scope_id.clone(),
            region: None,
        };
        let bank = WordBankDocument::empty();
        let prompt = if lane.is_question() {
            CanonicalPrompt::question(
                &bank,
                "fixture steering",
                &context_rows,
                "fixture question",
                false,
            )
            .unwrap()
        } else {
            CanonicalPrompt::rewrite(&bank, "fixture steering", &context_rows, &target_rows)
                .unwrap()
        };
        let request_key = RequestKey::derive(
            &DigestKey::new([9; 32]),
            &RequestKeyMaterial {
                provider: &descriptor.provider,
                transport: &descriptor.transport,
                support_tier: descriptor.support_tier,
                connection_scope_id: &scope_id,
                region: None,
                exact_model_id: &model,
                adapter_version: 1,
                prompt_template_version: PROMPT_TEMPLATE_VERSION,
                output_schema_version: OUTPUT_SCHEMA_VERSION,
                chunker_version: 1,
                lane,
                billing_basis: descriptor.billing_basis,
                cache_policy: fixture_cache_policy(),
                word_bank_canonical_digest: bank.content_digest(),
                lexicon_canonical_digest: "",
                effective_steering: "fixture steering",
                targets: &target_rows,
                context: &context_rows,
                context_truncated: false,
                question: lane.is_question().then_some("fixture question"),
            },
        );
        let request = HostedRequest {
            call_id: CallId::new(call).unwrap(),
            group_id: RequestGroupId::new(format!("group-{call}")).unwrap(),
            target_id: Some(TargetId::new(format!("target-{call}")).unwrap()),
            lane,
            fence: dummy_fence(),
            provider: descriptor.provider,
            transport: descriptor.transport,
            model,
            targets: target_rows,
            context: context_rows,
            prompt,
            provider_cache_key: None,
            deadline: MonotonicDeadline(now.saturating_add(120_000_000)),
            cache_policy: fixture_cache_policy(),
        };
        RequestSubmission::new(
            format!("recording-{call}"),
            request,
            request_key,
            scope,
            1,
            64 * 1024,
            64 * 1024,
            false,
        )
        .unwrap()
    }

    fn rewrite_output(target: &TranscriptRow, text: &str) -> ProviderOutput {
        ProviderOutput::Rewrite(RewriteOutput {
            schema: 1,
            replacements: vec![Replacement {
                row_id: target.row_id.clone(),
                text: text.into(),
            }],
        })
    }

    fn question_output(context: &TranscriptRow, answer: &str) -> ProviderOutput {
        ProviderOutput::Question(QuestionTerminal {
            output: QuestionOutput {
                schema: 1,
                answer: answer.into(),
                cited_row_ids: vec![context.row_id.clone()],
                context_truncated: false,
            },
        })
    }

    fn terminal(
        output: ProviderOutput,
        usage: NormalizedUsage,
    ) -> corti_postprocess::ProviderTerminal {
        corti_postprocess::ProviderTerminal {
            output,
            usage,
            latency: LatencyFields {
                total_us: Some(42_000),
                ..LatencyFields::default()
            },
            cache: CacheObservation::None,
        }
    }

    fn complete_usage() -> NormalizedUsage {
        NormalizedUsage::try_from(RawUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_read_tokens: None,
            cached_write_tokens: None,
            reasoning_tokens: None,
            usage_complete: true,
        })
        .unwrap()
    }

    fn provider_event(ticket: &DispatchTicket, kind: ProviderEventKind) -> ProviderEvent {
        ProviderEvent {
            context: request_context(ticket.request()),
            kind,
        }
    }

    fn ticket(outcome: DispatchOutcome) -> DispatchTicket {
        let DispatchOutcome::Ticket(ticket) = outcome else {
            panic!("expected dispatch ticket")
        };
        ticket
    }

    #[test]
    fn controls_are_monotonic_independent_and_disable_is_fail_safe() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.configure(LaneFamily::Final, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let before = harness.coordinator.control_snapshot().clone();

        harness.persistence.lock().unwrap().fail = true;
        let outcome = harness
            .coordinator
            .apply_patch(ControlPatch::SetLaneEnabled {
                lane: LaneFamily::Final,
                enabled: false,
            })
            .unwrap();
        assert!(matches!(outcome, PatchOutcome::DisabledForSession { .. }));
        let after = harness.coordinator.control_snapshot();
        assert!(!after.final_lane.enabled);
        assert!(after.live.enabled);
        assert_eq!(after.live.revision, before.live.revision);
        assert!(after.final_lane.revision > before.final_lane.revision);
        assert_eq!(after.control_revision, before.control_revision);

        let mut fresh = Harness::new();
        fresh.persistence.lock().unwrap().fail = true;
        assert_eq!(
            fresh
                .coordinator
                .apply_patch(ControlPatch::SetEgressAcknowledged(true)),
            Err(ControlError::Persistence(ErrorCode::Cache))
        );
        assert!(!fresh.coordinator.control_snapshot().egress_acknowledged);
    }

    #[test]
    fn provider_configuration_fence_does_not_cancel_unrelated_transports() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let target = row(1, "fixture live", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&target))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "provider-specific-fence",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![target],
                    Vec::new(),
                ),
                watermark,
            )
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        let dispatched = ticket(harness.dispatch_next());
        let anthropic = KnownTransport::AnthropicDirect.descriptor();
        harness
            .coordinator
            .cancel_provider_requests(&anthropic.provider, &anthropic.transport);
        assert!(!dispatched.cancellation().is_cancelled());

        let openai = KnownTransport::OpenAiDirect.descriptor();
        harness
            .coordinator
            .cancel_provider_requests(&openai.provider, &openai.transport);
        assert!(dispatched.cancellation().is_cancelled());
    }

    #[test]
    fn final_auth_identity_precedes_exact_cache_and_recovery_is_committed_before_apply() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Final, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let target = row(1, "fixture raw", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&target))
            .unwrap();
        harness
            .store
            .lock()
            .unwrap()
            .lookups
            .push_back(ExactLookup::Hit(rewrite_output(&target, "fixture clean")));
        harness.store.lock().unwrap().trace.clear();
        harness.providers.lock().unwrap().trace.clear();
        harness
            .coordinator
            .submit_final(
                submission(
                    "cache-final",
                    Lane::Final,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![target.clone()],
                    Vec::new(),
                ),
                watermark,
            )
            .unwrap();

        let DispatchOutcome::CacheApply(apply) = harness.dispatch_next() else {
            panic!("expected cache apply")
        };
        assert!(apply.recovery_committed);
        assert!(harness.coordinator.application_is_current(&apply));
        assert_eq!(
            harness.store.lock().unwrap().trace,
            ["lookup", "prepared", "commit"]
        );
        assert!(harness.providers.lock().unwrap().trace.contains(&"auth"));
        let telemetry = harness
            .store
            .lock()
            .unwrap()
            .telemetry
            .last()
            .unwrap()
            .clone();
        assert!(!telemetry.provider_request_sent);
        assert_eq!(telemetry.usage, NormalizedUsage::unknown());
        assert_eq!(telemetry.cost.render(), "Local cache · no provider request");

        harness
            .coordinator
            .mark_final_applied(&apply.call_id)
            .unwrap();
        harness
            .coordinator
            .mark_final_checkpointed(&apply.call_id)
            .unwrap();
        assert_eq!(
            harness
                .store
                .lock()
                .unwrap()
                .journal
                .iter()
                .map(|(_, state)| *state)
                .collect::<Vec<_>>(),
            [
                FinalJournalState::Prepared,
                FinalJournalState::ResultCached,
                FinalJournalState::Applied,
                FinalJournalState::Checkpointed,
            ]
        );
    }

    #[test]
    fn live_submissions_are_fifo_and_never_dropped() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let first = row(1, "fixture one", 0, 500);
        let first_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&first))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "live-old",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![first.clone()],
                    Vec::new(),
                ),
                first_mark,
            )
            .unwrap();
        let second = row(2, "fixture two", 500, 1_000);
        let second_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&second))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "live-new",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![second],
                    Vec::new(),
                ),
                second_mark,
            )
            .unwrap();

        harness.clock.advance(LIVE_DEBOUNCE_MICROS - 1);
        assert!(matches!(harness.dispatch_next(), DispatchOutcome::Waiting));
        harness.clock.advance(1);
        let dispatched = ticket(harness.dispatch_next());
        assert_eq!(
            dispatched.request().call_id.as_str(),
            "live-old",
            "the older batch dispatches first"
        );
        assert!(
            harness.coordinator.queue.iter().any(|queued| queued
                .submission
                .request
                .call_id
                .as_str()
                == "live-new"),
            "the newer batch stays queued instead of superseding the older one"
        );
        assert!(harness.coordinator.live_work_pending());
        assert!(
            matches!(
                harness.dispatch_next(),
                DispatchOutcome::Backpressured | DispatchOutcome::Waiting
            ),
            "Live is single-flight while a call is active"
        );

        let first_call = dispatched.request().call_id.clone();
        let outcome = harness.coordinator.complete(
            dispatched,
            Ok(terminal(
                rewrite_output(&first, "fixture one, cleaned"),
                complete_usage(),
            )),
        );
        assert!(!matches!(outcome, CompletionOutcome::Discarded { .. }));
        harness
            .coordinator
            .acknowledge_live_application(&first_call, Ok(()))
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        let next = ticket(harness.dispatch_next());
        assert_eq!(
            next.request().call_id.as_str(),
            "live-new",
            "the queued batch follows once the first completes"
        );
        assert!(harness.coordinator.live_work_pending());
    }

    #[test]
    fn late_live_result_applies_despite_newer_rows() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let first = row(1, "first fixture phrase", 0, 1_000);
        let first_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&first))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "late-live",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![first.clone()],
                    Vec::new(),
                ),
                first_mark,
            )
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        let dispatched = ticket(harness.dispatch_next());

        // Two newer batches land while the rewrite is in flight; they never invalidate it.
        let newer = row(2, "newer fixture phrase", 1_000, 2_000);
        harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&newer))
            .unwrap();
        let newest = row(3, "newest fixture phrase", 2_000, 3_000);
        harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&newest))
            .unwrap();
        let call_id = dispatched.request().call_id.clone();
        let outcome = harness.coordinator.complete(
            dispatched,
            Ok(terminal(
                rewrite_output(&first, "late clean text"),
                complete_usage(),
            )),
        );
        assert!(
            !matches!(outcome, CompletionOutcome::Discarded { .. }),
            "a validated rewrite of still-present rows applies: {outcome:?}"
        );
        assert_eq!(harness.store.lock().unwrap().commits.len(), 1);
        assert!(harness.coordinator.live_work_pending());
        harness
            .coordinator
            .acknowledge_live_application(&call_id, Ok(()))
            .unwrap();
        assert!(!harness.coordinator.live_work_pending());

        // A new session generation still fences everything from the old one.
        let stale_fence = RequestFence {
            session_generation: harness
                .coordinator
                .control_snapshot()
                .session_generation
                .saturating_add(1),
            ..harness
                .coordinator
                .control
                .fence(Lane::Live, harness.coordinator.watermark, None)
        };
        assert!(
            !harness
                .coordinator
                .transcript_application_is_current(Lane::Live, &stale_fence)
        );
    }

    #[test]
    fn live_terminal_success_waits_for_atomic_application_acknowledgement() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let target = row(1, "fixture raw", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&target))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "live-apply-ack",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![target.clone()],
                    Vec::new(),
                ),
                watermark,
            )
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        let dispatched = ticket(harness.dispatch_next());
        let CompletionOutcome::Apply(apply) = harness.coordinator.complete(
            dispatched,
            Ok(terminal(
                rewrite_output(&target, "fixture clean"),
                complete_usage(),
            )),
        ) else {
            panic!("expected application boundary")
        };
        let before_ack = harness.coordinator.take_events();
        assert!(!before_ack.iter().any(|event| matches!(
            event,
            CoordinatorEventDto::Terminal(terminal)
                if terminal.outcome == TerminalOutcomeDto::Completed
        )));

        harness
            .coordinator
            .acknowledge_live_application(&apply.call_id, Err(ErrorCode::Superseded))
            .unwrap();
        let after_ack = harness.coordinator.take_events();
        assert!(after_ack.iter().any(|event| matches!(
            event,
            CoordinatorEventDto::Terminal(terminal)
                if terminal.outcome == TerminalOutcomeDto::Superseded
        )));
        assert!(!after_ack.iter().any(|event| matches!(
            event,
            CoordinatorEventDto::Terminal(terminal)
                if terminal.outcome == TerminalOutcomeDto::Completed
        )));
        assert!(after_ack.iter().any(|event| matches!(
            event,
            CoordinatorEventDto::LaneState(state)
                if state.lane == Lane::Live && state.state == LaneStateDto::UsingRaw
        )));
    }

    #[test]
    fn ad_hoc_questions_are_visible_bounded_fifo_and_single_flight() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Question, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let context = row(1, "fixture context", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&context))
            .unwrap();
        for index in 0..MAX_QUEUED_AD_HOC_QUESTIONS {
            harness
                .coordinator
                .submit_ad_hoc(
                    submission(
                        &format!("question-{index}"),
                        Lane::AdHocQuestion,
                        KnownTransport::OpenAiDirect,
                        harness.clock.now(),
                        Vec::new(),
                        vec![context.clone()],
                    ),
                    watermark,
                    format!("fixture question {index}"),
                )
                .unwrap();
        }
        let overflow = harness.coordinator.submit_ad_hoc(
            submission(
                "question-overflow",
                Lane::AdHocQuestion,
                KnownTransport::OpenAiDirect,
                harness.clock.now(),
                Vec::new(),
                vec![context.clone()],
            ),
            watermark,
            "fixture overflow".into(),
        );
        assert_eq!(overflow, Err(SubmitError::AdHocQueueFull));
        assert_eq!(harness.coordinator.question_summaries().len(), 8);

        let first = ticket(harness.dispatch_next());
        assert_eq!(first.request().call_id.as_str(), "question-0");
        assert!(matches!(
            harness.dispatch_next(),
            DispatchOutcome::Backpressured | DispatchOutcome::Waiting
        ));
        let first_id = first.request().call_id.clone();
        let outcome = harness.coordinator.complete(
            first,
            Ok(terminal(
                question_output(&context, "fixture answer"),
                complete_usage(),
            )),
        );
        assert!(matches!(outcome, CompletionOutcome::Apply(_)));
        assert_eq!(
            harness
                .coordinator
                .question_content(&first_id)
                .unwrap()
                .answer,
            Some("fixture answer")
        );
        let second = ticket(harness.dispatch_next());
        assert_eq!(second.request().call_id.as_str(), "question-1");
    }

    #[test]
    fn terminal_auth_rejection_updates_coordinator_and_cancels_queued_peers() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Question, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let context = row(1, "fixture context", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&context))
            .unwrap();
        for index in 0..3 {
            harness
                .coordinator
                .submit_ad_hoc(
                    submission(
                        &format!("auth-question-{index}"),
                        Lane::AdHocQuestion,
                        KnownTransport::OpenAiDirect,
                        harness.clock.now(),
                        Vec::new(),
                        vec![context.clone()],
                    ),
                    watermark,
                    format!("fixture question {index}"),
                )
                .unwrap();
        }
        let first = ticket(harness.dispatch_next());
        let outcome = harness
            .coordinator
            .complete(first, Err(ErrorCode::AuthRejected.into()));
        assert!(matches!(
            outcome,
            CompletionOutcome::Failed {
                code: ErrorCode::AuthRejected,
                ..
            }
        ));
        assert!(harness.coordinator.queue.is_empty());
        assert!(
            harness
                .coordinator
                .question_summaries()
                .iter()
                .all(|summary| summary.status == QuestionStatusDto::Failed
                    && summary.error == Some(ErrorCode::AuthRejected))
        );
        let descriptor = KnownTransport::OpenAiDirect.descriptor();
        let state = harness
            .coordinator
            .provider_states()
            .find(|state| state.descriptor == descriptor)
            .unwrap();
        assert_eq!(state.credential, CredentialState::Rejected);
        assert!(state.models.is_empty());
        assert!(
            harness
                .store
                .lock()
                .unwrap()
                .telemetry
                .iter()
                .all(|telemetry| telemetry.cost.render() == "Cost unavailable"),
            "pre-egress auth failures must never be mislabeled as local cache hits"
        );
    }

    fn subscription_submission(
        call: &str,
        id: &str,
        now: u64,
        context_rows: Vec<TranscriptRow>,
    ) -> RequestSubmission {
        let mut submission = submission(
            call,
            Lane::PinnedQuestion,
            KnownTransport::OpenAiDirect,
            now,
            Vec::new(),
            context_rows,
        );
        submission.request.target_id = Some(TargetId::new(id).unwrap());
        submission
    }

    fn speaker_row(
        id: u64,
        speaker: &str,
        text: impl Into<String>,
        start_ms: u64,
        end_ms: u64,
    ) -> TranscriptRow {
        let mut row = row(id, text, start_ms, end_ms);
        row.speaker = speaker.into();
        row
    }

    fn enable_subscriptions(harness: &mut Harness, specs: Vec<SubscriptionSpec>) {
        harness.configure(LaneFamily::Question, KnownTransport::OpenAiDirect);
        harness.enable_master();
        harness
            .coordinator
            .apply_patch(ControlPatch::SetPinnedAuto(true))
            .unwrap();
        harness.coordinator.set_subscriptions(specs).unwrap();
    }

    #[test]
    fn subscription_policy_hits_exact_thresholds_and_reruns_after_completion() {
        let mut harness = Harness::new();
        let summary = SubscriptionSpec::from_preset(
            SubscriptionId::new("summary").unwrap(),
            SubscriptionPreset::RunningSummary,
        );
        let id = summary.id.clone();
        enable_subscriptions(&mut harness, vec![summary]);
        assert_eq!(
            harness
                .coordinator
                .control_snapshot()
                .pinned_question_revision,
            2,
            "enabling automatic questions and saving the set each commit one revision"
        );

        let words_39 = (0..39)
            .map(|index| format!("w{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let context_39 = row(1, words_39, 0, 29_999);
        harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&context_39))
            .unwrap();
        harness.clock.advance(DEFAULT_QUIET_MICROS);
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "39 words and under 30 s of speech is below both thresholds"
        );

        let threshold = row(2, "w39", 29_999, 30_000);
        let mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&threshold))
            .unwrap();
        harness.clock.advance(DEFAULT_QUIET_MICROS - 1);
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "the quiet period has not elapsed"
        );
        harness.clock.advance(1);
        assert_eq!(
            harness.coordinator.due_subscriptions(harness.clock.now()),
            vec![id.clone()]
        );
        harness
            .coordinator
            .submit_subscription(
                &id,
                subscription_submission(
                    "sub-1",
                    "summary",
                    harness.clock.now(),
                    vec![context_39.clone(), threshold.clone()],
                ),
                mark,
            )
            .unwrap();
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "a queued call makes the subscription single-flight"
        );
        let first = ticket(harness.dispatch_next());
        assert_eq!(first.request().call_id.as_str(), "sub-1");
        assert_eq!(
            first.request().target_id.as_ref().unwrap().as_str(),
            "summary"
        );
        assert_eq!(harness.coordinator.subscription_run_count(&id), 1);

        let more_words = (0..40)
            .map(|index| format!("n{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let newer = row(3, more_words, 30_000, 31_000);
        let newer_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&newer))
            .unwrap();
        harness.clock.advance(DEFAULT_QUIET_MICROS);
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "progress while the call runs waits for it to finish"
        );
        let completed = harness.coordinator.complete(
            first,
            Ok(terminal(
                question_output(&threshold, "- fixture summary"),
                complete_usage(),
            )),
        );
        assert!(matches!(completed, CompletionOutcome::Apply(_)));
        assert_eq!(
            harness.coordinator.due_subscriptions(harness.clock.now()),
            vec![id.clone()],
            "the words that arrived during the run count against the new baseline"
        );
        harness
            .coordinator
            .submit_subscription(
                &id,
                subscription_submission(
                    "sub-2",
                    "summary",
                    harness.clock.now(),
                    vec![newer.clone()],
                ),
                newer_mark,
            )
            .unwrap();
        let rerun = ticket(harness.dispatch_next());
        assert_eq!(rerun.request().call_id.as_str(), "sub-2");
        assert_eq!(harness.coordinator.subscription_run_count(&id), 2);
        let done = harness.coordinator.complete(
            rerun,
            Ok(terminal(
                question_output(&newer, "- fixture summary\n- second point"),
                complete_usage(),
            )),
        );
        assert!(matches!(done, CompletionOutcome::Apply(_)));
        harness.clock.advance(DEFAULT_QUIET_MICROS);
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "nothing new since the second run"
        );
    }

    #[test]
    fn asked_of_me_runs_only_after_a_them_row_that_looks_like_a_question_for_the_owner() {
        let mut harness = Harness::new();
        let mut asked = SubscriptionSpec::from_preset(
            SubscriptionId::new("asked-of-me").unwrap(),
            SubscriptionPreset::AskedOfMe,
        );
        asked.name_hints = vec!["Xavier".into()];
        let id = asked.id.clone();
        enable_subscriptions(&mut harness, vec![asked]);

        harness
            .coordinator
            .observe_finalized_rows(&[speaker_row(
                1,
                "Them",
                "Let's go through the roadmap first",
                0,
                3_000,
            )])
            .unwrap();
        harness.clock.advance(1_000_000);
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "a Them statement is progress but not a question"
        );

        harness
            .coordinator
            .observe_finalized_rows(&[speaker_row(
                2,
                "Me",
                "What do you all think about it?",
                3_000,
                5_000,
            )])
            .unwrap();
        harness.clock.advance(1_000_000);
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "the owner's own question does not count"
        );

        let directed = speaker_row(
            3,
            "Them",
            "Xavier could you own the migration",
            5_000,
            7_000,
        );
        let mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&directed))
            .unwrap();
        harness.clock.advance(999_999);
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty(),
            "one second of quiet after the question"
        );
        harness.clock.advance(1);
        assert_eq!(
            harness.coordinator.due_subscriptions(harness.clock.now()),
            vec![id.clone()]
        );
        let statuses = harness.coordinator.subscription_statuses();
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].pending && !statuses[0].in_flight);

        harness
            .coordinator
            .submit_subscription(
                &id,
                subscription_submission(
                    "asked-1",
                    "asked-of-me",
                    harness.clock.now(),
                    vec![directed],
                ),
                mark,
            )
            .unwrap();
        let in_flight = harness.coordinator.subscription_statuses();
        assert!(in_flight[0].in_flight && !in_flight[0].pending);
        let ticket = ticket(harness.dispatch_next());
        assert_eq!(ticket.request().call_id.as_str(), "asked-1");
    }

    #[test]
    fn run_now_bypasses_thresholds_and_a_changed_question_cancels_in_flight_work() {
        let mut harness = Harness::new();
        let mut custom = SubscriptionSpec::from_preset(
            SubscriptionId::new("custom").unwrap(),
            SubscriptionPreset::None,
        );
        custom.template = "What did we decide?".into();
        let id = custom.id.clone();
        enable_subscriptions(&mut harness, vec![custom.clone()]);
        let context = row(1, "a few words", 0, 1_000);
        let mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&context))
            .unwrap();
        assert!(
            harness
                .coordinator
                .due_subscriptions(harness.clock.now())
                .is_empty()
        );
        harness.coordinator.run_subscription_now(&id).unwrap();
        assert_eq!(
            harness.coordinator.due_subscriptions(harness.clock.now()),
            vec![id.clone()],
            "catch up now ignores thresholds and quiet"
        );
        harness
            .coordinator
            .submit_subscription(
                &id,
                subscription_submission("custom-1", "custom", harness.clock.now(), vec![context]),
                mark,
            )
            .unwrap();
        let ticket = ticket(harness.dispatch_next());
        assert!(!ticket.cancellation().is_cancelled());

        let mut replaced = custom;
        replaced.template = "What is still open?".into();
        harness
            .coordinator
            .set_subscriptions(vec![replaced])
            .unwrap();
        assert!(
            ticket.cancellation().is_cancelled(),
            "a changed question supersedes the running call"
        );
        assert_eq!(
            harness
                .coordinator
                .control_snapshot()
                .pinned_question_revision,
            3
        );
        let discarded = harness
            .coordinator
            .complete(ticket, Err(PostprocessError::from(ErrorCode::Canceled)));
        assert!(matches!(
            discarded,
            CompletionOutcome::Failed { .. } | CompletionOutcome::Discarded { .. }
        ));
        assert!(
            !harness.coordinator.subscription_statuses()[0].in_flight,
            "the canceled call is no longer in flight"
        );

        let unknown = SubscriptionId::new("missing").unwrap();
        assert_eq!(
            harness.coordinator.run_subscription_now(&unknown),
            Err(SubmitError::UnknownSubscription)
        );
    }

    #[test]
    fn streamed_text_deltas_expose_a_partial_answer_for_question_calls() {
        let mut harness = Harness::new();
        let summary = SubscriptionSpec::from_preset(
            SubscriptionId::new("summary").unwrap(),
            SubscriptionPreset::RunningSummary,
        );
        let id = summary.id.clone();
        enable_subscriptions(&mut harness, vec![summary]);
        let context = row(1, "some words", 0, 1_000);
        let mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&context))
            .unwrap();
        harness.coordinator.run_subscription_now(&id).unwrap();
        harness
            .coordinator
            .submit_subscription(
                &id,
                subscription_submission(
                    "stream-1",
                    "summary",
                    harness.clock.now(),
                    vec![context.clone()],
                ),
                mark,
            )
            .unwrap();
        let ticket = ticket(harness.dispatch_next());
        let call_id = ticket.request().call_id.clone();
        assert_eq!(harness.coordinator.partial_answer(&call_id), None);
        harness
            .coordinator
            .on_provider_event(provider_event(&ticket, ProviderEventKind::DispatchStarted))
            .unwrap();
        harness
            .coordinator
            .on_provider_event(provider_event(
                &ticket,
                ProviderEventKind::TextDelta(
                    TextDelta::new("{\"schema\":1,\"answer\":\"- First").unwrap(),
                ),
            ))
            .unwrap();
        harness
            .coordinator
            .on_provider_event(provider_event(
                &ticket,
                ProviderEventKind::TextDelta(TextDelta::new(" point\\n- Sec").unwrap()),
            ))
            .unwrap();
        assert_eq!(
            harness.coordinator.partial_answer(&call_id).as_deref(),
            Some("- First point\n- Sec")
        );
        let completed = harness.coordinator.complete(
            ticket,
            Ok(terminal(
                question_output(&context, "- First point\n- Second point"),
                complete_usage(),
            )),
        );
        assert!(matches!(completed, CompletionOutcome::Apply(_)));
        assert_eq!(
            harness.coordinator.partial_answer(&call_id),
            None,
            "partials live only while the call is active"
        );
    }

    #[test]
    fn recovery_only_identical_finals_share_one_provider_egress_via_transient_fanout() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Final, KnownTransport::OpenAiDirect);
        let mut selection = harness
            .coordinator
            .control_snapshot()
            .final_lane
            .selection
            .clone();
        selection.cache_policy.local = LocalCacheMode::RecoveryOnly;
        harness
            .coordinator
            .apply_patch(ControlPatch::SetLaneSelection {
                lane: LaneFamily::Final,
                selection,
            })
            .unwrap();
        harness.enable_master();
        let target = row(1, "identical final fixture", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&target))
            .unwrap();
        for call in ["identical-final-a", "identical-final-b"] {
            let mut request = submission(
                call,
                Lane::Final,
                KnownTransport::OpenAiDirect,
                harness.clock.now(),
                vec![target.clone()],
                Vec::new(),
            );
            request.request.cache_policy.local = LocalCacheMode::RecoveryOnly;
            harness
                .coordinator
                .submit_final(request, watermark)
                .unwrap();
        }

        let first = ticket(harness.dispatch_next());
        assert!(matches!(
            harness.dispatch_next(),
            DispatchOutcome::Backpressured
        ));
        let cached_output = rewrite_output(&target, "shared clean fixture");
        assert!(matches!(
            harness
                .coordinator
                .complete(first, Ok(terminal(cached_output, complete_usage()))),
            CompletionOutcome::Apply(_)
        ));
        assert!(matches!(
            harness.dispatch_next(),
            DispatchOutcome::CacheApply(_)
        ));
        assert_eq!(
            harness
                .store
                .lock()
                .unwrap()
                .trace
                .iter()
                .filter(|entry| **entry == "dispatched")
                .count(),
            1
        );
    }

    #[test]
    fn promoted_final_prevents_continuous_interactive_starvation() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.configure(LaneFamily::Final, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let final_row = row(1, "fixture final", 0, 1_000);
        let final_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&final_row))
            .unwrap();
        harness
            .coordinator
            .submit_final(
                submission(
                    "promoted-final",
                    Lane::Final,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![final_row],
                    Vec::new(),
                ),
                final_mark,
            )
            .unwrap();
        harness.clock.advance(FINAL_PROMOTION_MICROS);
        let live_row = row(2, "fixture live", 1_000, 2_000);
        let live_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&live_row))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "new-live",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![live_row],
                    Vec::new(),
                ),
                live_mark,
            )
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        let first = ticket(harness.dispatch_next());
        assert_eq!(first.request().call_id.as_str(), "promoted-final");
    }

    #[test]
    fn per_provider_backpressure_caps_calls_while_preserving_raw_pending_work() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.configure(LaneFamily::Final, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let live_row = row(1, "fixture live capacity", 0, 1_000);
        let mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&live_row))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "capacity-live",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![live_row],
                    Vec::new(),
                ),
                mark,
            )
            .unwrap();
        for index in 0..2 {
            let final_row = row(
                u64::try_from(index + 2).unwrap(),
                format!("fixture final capacity {index}"),
                1_000,
                2_000,
            );
            harness
                .coordinator
                .submit_final(
                    submission(
                        &format!("capacity-final-{index}"),
                        Lane::Final,
                        KnownTransport::OpenAiDirect,
                        harness.clock.now(),
                        vec![final_row],
                        Vec::new(),
                    ),
                    mark,
                )
                .unwrap();
        }
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        let live = ticket(harness.dispatch_next());
        assert_eq!(live.request().call_id.as_str(), "capacity-live");
        let first_final = ticket(harness.dispatch_next());
        assert_eq!(first_final.request().call_id.as_str(), "capacity-final-0");
        assert!(matches!(
            harness.dispatch_next(),
            DispatchOutcome::Backpressured
        ));
        assert!(
            harness.coordinator.queue.iter().any(|queued| queued
                .submission
                .request
                .call_id
                .as_str()
                == "capacity-final-1")
        );
    }

    #[test]
    fn cancellation_discards_late_content_but_retains_terminal_usage_and_cost() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let target = row(1, "fixture source", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&target))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "late-live",
                    Lane::Live,
                    KnownTransport::OpenAiDirect,
                    harness.clock.now(),
                    vec![target.clone()],
                    Vec::new(),
                ),
                watermark,
            )
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        let dispatched = ticket(harness.dispatch_next());
        harness
            .coordinator
            .on_provider_event(provider_event(
                &dispatched,
                ProviderEventKind::DispatchStarted,
            ))
            .unwrap();
        harness
            .coordinator
            .on_provider_event(provider_event(
                &dispatched,
                ProviderEventKind::UsageProvisional(NormalizedUsage {
                    input_tokens: Some(50),
                    output_tokens: Some(5),
                    usage_complete: true,
                    ..NormalizedUsage::default()
                }),
            ))
            .unwrap();
        harness
            .coordinator
            .apply_patch(ControlPatch::SetLaneEnabled {
                lane: LaneFamily::Live,
                enabled: false,
            })
            .unwrap();
        assert!(dispatched.cancellation().is_cancelled());
        let outcome = harness.coordinator.complete(
            dispatched,
            Ok(terminal(
                rewrite_output(&target, "fixture late replacement"),
                complete_usage(),
            )),
        );
        assert!(matches!(
            outcome,
            CompletionOutcome::Discarded {
                code: ErrorCode::Canceled,
                ..
            }
        ));
        let telemetry = harness
            .store
            .lock()
            .unwrap()
            .telemetry
            .last()
            .unwrap()
            .clone();
        assert!(telemetry.late_content_discarded);
        assert!(telemetry.provider_request_sent);
        assert_eq!(telemetry.usage, complete_usage());
        assert_eq!(telemetry.cost.cost_micros(), Some(140));
        assert!(harness.store.lock().unwrap().commits.is_empty());
        let accounting: Vec<_> = harness
            .coordinator
            .take_events()
            .into_iter()
            .filter_map(|event| {
                if let CoordinatorEventDto::Accounting(event) = event {
                    Some(event)
                } else {
                    None
                }
            })
            .collect();
        assert!(
            accounting.iter().any(|event| {
                event.finality == AccountingFinalityDto::Provisional && !event.late
            })
        );
        assert!(
            accounting
                .iter()
                .any(|event| { event.finality == AccountingFinalityDto::Final && event.late })
        );
    }

    #[test]
    fn vertex_warns_once_polls_exactly_and_catches_up_newest_auto_plus_fifo_questions() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::VertexDirect);
        harness.configure(LaneFamily::Final, KnownTransport::VertexDirect);
        harness.configure(LaneFamily::Question, KnownTransport::VertexDirect);
        harness.enable_master();
        let first_row = row(1, "fixture first", 0, 500);
        let first_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&first_row))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "vertex-old",
                    Lane::Live,
                    KnownTransport::VertexDirect,
                    harness.clock.now(),
                    vec![first_row],
                    Vec::new(),
                ),
                first_mark,
            )
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        assert!(matches!(harness.dispatch_next(), DispatchOutcome::Waiting));

        let newest_row = row(2, "fixture newest", 500, 1_000);
        let newest_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&newest_row))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "vertex-new",
                    Lane::Live,
                    KnownTransport::VertexDirect,
                    harness.clock.now(),
                    vec![newest_row],
                    Vec::new(),
                ),
                newest_mark,
            )
            .unwrap();
        let context = row(3, "fixture context", 1_000, 1_500);
        let context_mark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&context))
            .unwrap();
        for index in 0..2 {
            harness
                .coordinator
                .submit_ad_hoc(
                    submission(
                        &format!("vertex-question-{index}"),
                        Lane::AdHocQuestion,
                        KnownTransport::VertexDirect,
                        harness.clock.now(),
                        Vec::new(),
                        vec![context.clone()],
                    ),
                    context_mark,
                    format!("fixture vertex question {index}"),
                )
                .unwrap();
        }
        let mut expiring_final = submission(
            "vertex-expiring-final",
            Lane::Final,
            KnownTransport::VertexDirect,
            harness.clock.now(),
            vec![context.clone()],
            Vec::new(),
        );
        expiring_final.request.deadline =
            MonotonicDeadline(harness.clock.now().saturating_add(1_000_000));
        harness
            .coordinator
            .submit_final(expiring_final, context_mark)
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        for _ in 0..4 {
            assert!(matches!(harness.dispatch_next(), DispatchOutcome::Waiting));
        }
        let notices: Vec<_> = harness
            .coordinator
            .take_events()
            .into_iter()
            .filter_map(|event| {
                if let CoordinatorEventDto::Notice(notice) = event {
                    Some(notice)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].role, "alert");
        assert_eq!(notices[0].visible_message, "gcloud token isn't armed");

        let first_attempt = harness.coordinator.drive_vertex().unwrap();
        harness
            .coordinator
            .complete_vertex(first_attempt, VertexResolutionOutcome::Unarmed)
            .unwrap();
        harness.clock.advance(4_999_999);
        assert!(harness.coordinator.drive_vertex().is_none());
        harness.clock.advance(1);
        let second_attempt = harness.coordinator.drive_vertex().unwrap();
        harness
            .coordinator
            .complete_vertex(
                second_attempt,
                VertexResolutionOutcome::Ready {
                    expires_at_unix_ms: Some(1_900_000_000_000),
                },
            )
            .unwrap();
        assert!(
            !harness.coordinator.queue.iter().any(|queued| queued
                .submission
                .request
                .call_id
                .as_str()
                == "vertex-expiring-final")
        );
        assert!(
            !harness
                .store
                .lock()
                .unwrap()
                .journal
                .iter()
                .any(|(call, _)| call.as_str() == "vertex-expiring-final"),
            "a credential-waiting request that expires before egress needs no recovery journal"
        );

        let live = ticket(harness.dispatch_next());
        assert_eq!(live.request().call_id.as_str(), "vertex-new");
        let question = ticket(harness.dispatch_next());
        assert_eq!(question.request().call_id.as_str(), "vertex-question-0");
        assert_eq!(
            harness
                .coordinator
                .question_summaries()
                .iter()
                .filter(|question| {
                    matches!(
                        question.status,
                        QuestionStatusDto::Running
                            | QuestionStatusDto::Queued
                            | QuestionStatusDto::WaitingForCredential
                    )
                })
                .count(),
            2
        );
    }

    #[test]
    fn vertex_ready_catches_up_every_final_chunk_sharing_the_atomic_fence() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Final, KnownTransport::VertexDirect);
        harness.enable_master();
        let first_row = row(1, "first final chunk", 0, 1_000);
        let second_row = row(2, "second final chunk", 1_000, 2_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(&[first_row.clone(), second_row.clone()])
            .unwrap();
        harness
            .coordinator
            .submit_final(
                submission(
                    "vertex-final-a",
                    Lane::Final,
                    KnownTransport::VertexDirect,
                    harness.clock.now(),
                    vec![first_row],
                    Vec::new(),
                ),
                watermark,
            )
            .unwrap();
        harness
            .coordinator
            .submit_final(
                submission(
                    "vertex-final-b",
                    Lane::Final,
                    KnownTransport::VertexDirect,
                    harness.clock.now(),
                    vec![second_row],
                    Vec::new(),
                ),
                watermark,
            )
            .unwrap();
        assert!(matches!(harness.dispatch_next(), DispatchOutcome::Waiting));
        assert!(matches!(harness.dispatch_next(), DispatchOutcome::Waiting));
        let attempt = harness.coordinator.drive_vertex().unwrap();
        harness
            .coordinator
            .complete_vertex(
                attempt,
                VertexResolutionOutcome::Ready {
                    expires_at_unix_ms: None,
                },
            )
            .unwrap();
        let first = ticket(harness.dispatch_next());
        let second = ticket(harness.dispatch_next());
        let calls = [
            first.request().call_id.as_str(),
            second.request().call_id.as_str(),
        ];
        assert_eq!(calls, ["vertex-final-a", "vertex-final-b"]);
    }

    #[test]
    fn vertex_token_ready_and_service_failure_remain_distinct() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::VertexDirect);
        harness.enable_master();
        let attempt = harness.coordinator.drive_vertex().unwrap();
        harness
            .coordinator
            .complete_vertex(
                attempt,
                VertexResolutionOutcome::Ready {
                    expires_at_unix_ms: None,
                },
            )
            .unwrap();
        harness.providers.lock().unwrap().catalog_error = Some(ErrorCode::Permission);
        let target = row(1, "fixture service", 0, 1_000);
        let watermark = harness
            .coordinator
            .observe_finalized_rows(std::slice::from_ref(&target))
            .unwrap();
        harness
            .coordinator
            .submit_live(
                submission(
                    "vertex-service",
                    Lane::Live,
                    KnownTransport::VertexDirect,
                    harness.clock.now(),
                    vec![target],
                    Vec::new(),
                ),
                watermark,
            )
            .unwrap();
        harness.clock.advance(LIVE_DEBOUNCE_MICROS);
        assert!(matches!(
            harness.dispatch_next(),
            DispatchOutcome::Failed {
                code: ErrorCode::Permission,
                ..
            }
        ));
        let state = harness
            .coordinator
            .provider_states()
            .find(|state| state.descriptor.transport.as_str() == "vertex_api")
            .unwrap();
        assert!(matches!(state.credential, CredentialState::Ready { .. }));
        assert_eq!(state.service_error, Some(ErrorCode::Permission));
    }

    #[test]
    fn a_refresh_catalog_failure_is_published_on_the_card() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::VertexDirect);
        let attempt = harness.coordinator.drive_vertex().unwrap();
        harness
            .coordinator
            .complete_vertex(
                attempt,
                VertexResolutionOutcome::Ready {
                    expires_at_unix_ms: None,
                },
            )
            .unwrap();
        harness.providers.lock().unwrap().catalog_error = Some(ErrorCode::PolicyBlocked);
        let descriptor = KnownTransport::VertexDirect.descriptor();
        let scope = ProviderScope {
            connection_scope_id: ConnectionScopeId::new("fixture-scope").unwrap(),
            region: Some("global".to_owned()),
        };

        assert_eq!(
            harness.coordinator.refresh_provider(
                &descriptor.provider,
                &descriptor.transport,
                &scope
            ),
            Err(ErrorCode::PolicyBlocked)
        );
        // Without this the pane fell through to "No selectable models returned", which is a different fact.
        let state = harness
            .coordinator
            .provider_states()
            .find(|state| state.descriptor.transport == descriptor.transport)
            .unwrap();
        assert_eq!(state.service_error, Some(ErrorCode::PolicyBlocked));
        assert!(state.models.is_empty());
    }

    #[test]
    fn ambiguous_recovery_never_schedules_an_automatic_paid_repeat() {
        let mut harness = Harness::new();
        let call_id = CallId::new("ambiguous-call").unwrap();
        harness.store.lock().unwrap().recovery = Some(FinalRecoveryRecord {
            call_id: call_id.clone(),
            state: FinalJournalState::Dispatched,
        });
        assert_eq!(
            harness
                .coordinator
                .recover_final("recording-fixture")
                .unwrap(),
            FinalRecoveryDirective::Fallback {
                call_id: call_id.clone(),
                code: ErrorCode::AmbiguousDispatch,
                explicit_retry_required: true,
            }
        );
        assert!(harness.coordinator.queue.is_empty());

        harness.store.lock().unwrap().recovery = Some(FinalRecoveryRecord {
            call_id: call_id.clone(),
            state: FinalJournalState::ResultCached,
        });
        assert_eq!(
            harness
                .coordinator
                .recover_final("recording-fixture")
                .unwrap(),
            FinalRecoveryDirective::ResumeEncryptedResult { call_id }
        );
        assert!(harness.coordinator.queue.is_empty());
    }

    #[test]
    fn dto_surfaces_are_secret_free_content_debug_is_redacted_and_hot_path_is_nonblocking() {
        let mut harness = Harness::new();
        harness.configure(LaneFamily::Live, KnownTransport::OpenAiDirect);
        harness.enable_master();
        let serialized = serde_json::to_string(harness.coordinator.control_snapshot()).unwrap();
        for forbidden in [
            "api_key",
            "access_token",
            "refresh_token",
            "credential_path",
            "provider_body",
        ] {
            assert!(!serialized.contains(forbidden), "{serialized}");
        }
        let sensitive_fixture = "fixture-private-transcript-marker";
        let target = row(1, sensitive_fixture, 0, 1_000);
        let request = submission(
            "redacted",
            Lane::Live,
            KnownTransport::OpenAiDirect,
            harness.clock.now(),
            vec![target.clone()],
            Vec::new(),
        );
        assert!(!format!("{request:?}").contains(sensitive_fixture));
        let apply = ApplyReady {
            call_id: CallId::new("redacted-apply").unwrap(),
            journal_call_id: None,
            lane: Lane::Live,
            fence: dummy_fence(),
            output: ValidatedOutput::Rewrite { rows: vec![target] },
            recovery_committed: false,
        };
        assert!(!format!("{apply:?}").contains(sensitive_fixture));

        let (ingress, receiver) = CoordinatorIngress::bounded(1);
        let command = || HotPathCommand::FinalizedRows {
            recording_id: "fixture-recording".into(),
            rows: Vec::new(),
        };
        ingress.try_send(command()).unwrap();
        assert_eq!(ingress.try_send(command()), Err(IngressError::Full));
        drop(receiver);
        assert_eq!(ingress.try_send(command()), Err(IngressError::Disconnected));

        assert_eq!(
            KnownTransport::ClaudeSubscription.descriptor().support_tier,
            SupportTier::Blocked
        );
        assert_eq!(
            KnownTransport::ChatGptSubscription
                .descriptor()
                .billing_basis,
            BillingBasis::IncludedSubscription
        );
        assert_eq!(
            KnownTransport::BedrockRuntime.descriptor().support_tier,
            SupportTier::Documented
        );
        assert_eq!(provider_support_catalog().len(), 6);
        let claude_state = harness
            .coordinator
            .provider_states()
            .find(|state| state.descriptor.transport.as_str() == "claude_subscription")
            .unwrap();
        assert!(matches!(
            claude_state.credential,
            CredentialState::Unsupported {
                code: ErrorCode::PolicyBlocked
            }
        ));
        assert!(
            provider_support_catalog()
                .iter()
                .all(|descriptor| descriptor.transport.as_str() != "codex_app_server")
        );
    }

    #[test]
    fn pricing_fixture_remains_truthful_for_unknown_and_negative_usage() {
        let catalog = pricing_catalog();
        let descriptor = KnownTransport::OpenAiDirect.descriptor();
        let model = ModelId::new("fixture-model-v1").unwrap();
        let unknown = catalog
            .estimate(
                PricingQuery {
                    provider: &descriptor.provider,
                    exact_model_id: &model,
                    region: None,
                    support_tier: descriptor.support_tier,
                    dispatch_unix_ms: 1,
                    billing_basis: BillingBasis::MeteredEstimate,
                },
                &NormalizedUsage::unknown(),
            )
            .unwrap();
        assert_eq!(unknown.render(), "Cost unavailable");
        assert_eq!(
            NormalizedUsage::try_from(RawUsage {
                input_tokens: Some(-1),
                ..RawUsage::default()
            }),
            Err(PricingError::NegativeUsage)
        );
    }
}
