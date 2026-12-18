//! Call tracing in two passes: the real run through the transaction host is recorded as a
//! [`ReplaySnapshot`], then the debug engine replays it cycle by cycle and builds the call tree.
//!
//! The engine owns the trace. This file only holds the recording [`ProgramExecutor`], because the
//! engine cannot depend on `miden-tx`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

pub use miden_debug_engine::debug::{CallFrameRecord, CallTrace, TracedArg};
pub use miden_debug_engine::exec::{CallTraceReplay, ReplaySnapshot, replay_call_trace};
use miden_debug_engine::exec::{EventMutationRecorder, MastForestRecorder, RecordingHost};
use miden_processor::advice::AdviceInputs;
use miden_processor::{
    ExecutionError,
    ExecutionOptions,
    ExecutionOutput,
    FutureMaybeSend,
    Host,
    PackageSourceDebugContext,
    Processor,
    Program,
    StackInputs,
};
use miden_tx::ProgramExecutor;

use super::package::build_debug_package;
use crate::{Box, ClientError};

/// Errors of a traced execution that the executor itself does not report.
#[derive(Debug, thiserror::Error)]
pub enum TraceError {
    /// A second traced execution started while another one was still running.
    #[error("another traced execution is running in this process; run one at a time")]
    Busy,
}

impl From<TraceError> for ClientError {
    fn from(err: TraceError) -> Self {
        ClientError::Observer(Box::new(err))
    }
}

/// Slot for the last recording. `with_program_executor` takes a type, not a value, so the recording
/// cannot leave through a handle. The executor writes here and the caller reads it back.
static RECORDING: Mutex<Option<ReplaySnapshot>> = Mutex::new(None);

/// Set while a traced execution owns the slot.
static BUSY: AtomicBool = AtomicBool::new(false);

/// Exclusive use of the recording slot. The slot is per process, so two traced executions at the
/// same time would read each other's recording. The guard makes the second one fail instead.
pub(crate) struct TraceSlot(());

impl TraceSlot {
    /// Claims the slot, or `None` if another traced execution holds it. Drops a recording left by
    /// an earlier run that failed before it was read.
    pub(crate) fn acquire() -> Option<Self> {
        BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).ok()?;
        RECORDING.lock().expect("trace recording slot poisoned").take();
        Some(Self(()))
    }

    /// Takes the recording out of the slot, then releases the slot.
    pub(crate) fn take_recording(self) -> Option<ReplaySnapshot> {
        let recording = RECORDING.lock().expect("trace recording slot poisoned").take();
        drop(self);
        recording
    }
}

impl Drop for TraceSlot {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

/// Records the host responses for the call trace.
pub(crate) struct TraceProgramExecutor;

impl ProgramExecutor for TraceProgramExecutor {
    fn execute<'a, H: Host + Send + 'a>(
        program: &'a Program,
        stack_inputs: StackInputs,
        advice_inputs: AdviceInputs,
        options: ExecutionOptions,
        source_context: Option<PackageSourceDebugContext<'a>>,
        host: &'a mut H,
    ) -> Result<impl FutureMaybeSend<Result<ExecutionOutput, ExecutionError>> + 'a, ExecutionError>
    {
        let package = build_debug_package(program, source_context)?;
        let plan = Processor::new(program)
            .with_stack_inputs(stack_inputs)
            .with_advice(advice_inputs.clone())
            .with_options(options.clone())
            .with_source_context(source_context)
            .execute()
            .prepare()?;
        Ok(async move {
            let event_recorder = EventMutationRecorder::new();
            let forest_recorder = MastForestRecorder::new();
            let mut recording_host = RecordingHost::new(
                host,
                Some(event_recorder.clone()),
                Some(forest_recorder.clone()),
            );

            let result = plan.run(&mut recording_host).await;

            // Kept on failure too, for the trace up to the failure.
            let recording = ReplaySnapshot {
                package,
                stack_inputs,
                advice_inputs,
                options,
                event_log: event_recorder.take(),
                mast_forests: forest_recorder.snapshot(),
            };
            *RECORDING.lock().expect("trace recording slot poisoned") = Some(recording);

            result
        })
    }
}
