//! Program executor used by the client's DAP debugging path.
//!
//! The transaction executor is generic over the VM program executor. This wrapper selects the
//! debug-aware executor used by
//! [`Client::execute_program_with_dap`](crate::Client::execute_program_with_dap), allowing a DAP
//! client to attach before execution, set breakpoints, step through the transaction script, inspect
//! VM state, and request restart without changing the normal transaction setup.

use miden_processor::advice::AdviceInputs;
use miden_processor::{
    ExecutionError,
    ExecutionOptions,
    ExecutionOutput,
    FutureMaybeSend,
    Host,
    PackageSourceDebugContext,
    Program,
    StackInputs,
};
use miden_tx::ProgramExecutor;

use super::package::build_debug_package;

/// [`ProgramExecutor`] adapter for [`miden_debug::DapExecutor`].
pub struct DapProgramExecutor;

impl ProgramExecutor for DapProgramExecutor {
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
        let executor = miden_debug::DapExecutor::new(stack_inputs, advice_inputs, options);
        Ok(async move { executor.execute_async(package, host).await })
    }
}
