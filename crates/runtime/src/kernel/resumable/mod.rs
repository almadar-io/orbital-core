//! Resumable dispatch: a dispatch that stops at its I/O points and goes on when the host has answered.
//!
//! The kernel never performs I/O itself. Its reads, writes, service calls and substrate operators go
//! through an [`IoPort`]. Every dispatch is resumable: a host that answers synchronously (the Rust server, `orb`, tests)
//! has its asks answered at the ask point and journaled. An async host starts a dispatch with
//! [`RuntimeKernel::start_dispatch`], gets [`Progress::Await`] at the first I/O the in-flight step has no
//! answer for, and calls [`RuntimeKernel::resume`] with the answers, in any order and as late as it likes.
//! The step that asked is run again from the state the dispatch had before it, now with the answers in
//! hand, so a request is asked for once however often the step is replayed.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::effects::executor::{ServiceCaller, ServiceHandler, SubstrateFailure, SubstrateHandler};
use orbital_core_base::secret::Secret;
use orbital_core_eval::evaluator::context::StepLedgerRef;
use orbital_core_base::value::{Value, ValueMap};
use crate::credential_admin::{RotateCounts, StoreListing};
use crate::entity_source::{EntitySource, QueryAnswer};
use orbital_core_base::ir::effects::PageFactField;
use orbital_core_base::envelope::{Accepted, DeliverRefusal, DeliverRefusalKind, Envelope};
use crate::secret_source::SecretSource;
use crate::kernel::dispatch_run::DispatchRun;
use crate::kernel::KernelError;
use orbital_core_base::os::{OsError, OsErrorKind, OsOp};
use orbital_core_base::tab::{TabAsk, TabFailure, TabFailureKind};
use crate::process_result::ProcessEventResult;
use crate::row_query::{apply_write_batch_across, guard_unsupported_reason, member_chunks, narrowed_query, query_unsupported_reason, touched_ids, CreateIds, QueryCapabilities, RowCommit, RowCommitWrite, RowTable, QueryRun, RowIdPage, RowPage, RowProjection, RowWriteBatch, RowWriteFailureMode, RowWriteOp, RowWriteOutcome, ScanControl, WriteCapabilities};
use orbital_core_base::row_set::{RowQuery, RowSetRef};
use orbital_core_base::sync::{Mutex, MutexGuard, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// What a dispatch produced: one outcome per delivery, in dispatch order.
pub type DispatchOutcomes = Vec<(String, ProcessEventResult)>;

mod asks;
mod continuation;
mod ledger;
mod io_port;
mod io_port_rows;
mod io_port_calls;
mod hosts;
mod answer;
use ledger::*;
use io_port_calls::*;
use answer::*;
pub(crate) use answer::{accept_replies, ask_runs, os_completion_cancelled, AskRun};
pub(crate) use answer::{drive_turn_asking, Asking, Turn};
pub use answer::{answer_batch, answer_ports, drive_asked, drive_blocking, drive_concurrent};
pub use asks::{
    call_completion_event, call_key_session, call_key_trait, completion_event, host_call_key, site_call_key, CallOutcome, program_call_key, substrate_answer_event, substrate_completion_event, CallRoutes, CallSite,
    Asker, CallVerdict, CompletionKind, CompletionOutcome, CompletionPayload, GuestKernel, GuestWorkFn, GuestWorkOnce, GuestReply, IoAnswer, IoRequest, ModelFailure, ModelFailureKind, PageFacts, RequestId,
};
pub(crate) use asks::host_call_parts;
pub(crate) use asks::StartedWorks;
pub use asks::LaterDone;
pub(crate) use asks::GuestWorkLaterFn;
#[cfg(feature = "wire-drivers")]
pub(crate) use asks::OwnerLabel;
#[cfg(feature = "wire-drivers")]
pub(crate) use ledger::SocketCall;
pub(crate) use continuation::{accept_into, Judgement, ReadInstead, SeedClaim, ServiceRead, StoreLeg};
pub use continuation::{
    DispatchContinuation, DispatchError, IoReply, PendingRequest, Progress, ResolveContinuation,
    ResolveProgress, ResumeError,
};
pub use crate::kernel::call::Down;
pub use hosts::{BlockingHost, HostAnswered, PortHost};
pub(crate) use hosts::{unprovided_contract_message, unprovided_message};
pub(crate) use io_port::{DeferredCall, IoPort, KernelRowChecks, NowCall};
pub use io_port::{AnswerNow, DirectOs, NowFn};
pub(crate) use io_port_calls::{DeliverAsk, GuestDispatch};
pub(crate) use ledger::{
    Reads,
    number_requests, Asks, EnsureIndexes, Exchange, StepEnd, StepHandle, StoreAsk, AWAITING_HOST,
    NO_EMBED_HOST, NO_PAGE_FACTS_HOST, NO_PROMPT_HOST, NO_TAB_HOST, Scratch,
};

#[cfg(test)]
mod replay_tests;

#[cfg(test)]
mod read_cache_tests;

#[cfg(test)]
mod store_ask_tests;

#[cfg(test)]
mod runtime_row_tests;
