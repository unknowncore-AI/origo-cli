use aros_execution::{BackendConfig, ExecutionError, LocalExecutor};
use aros_protocol::{ErrorInfo, OutputChunk, OutputStream};
use serde_json::json;

pub(crate) fn read(
    executor: &LocalExecutor,
    execution_id: &str,
    stream: OutputStream,
    offset: u64,
    max_bytes: usize,
) -> Result<OutputChunk, ErrorInfo> {
    executor.read_output(execution_id, stream, offset, max_bytes).map_err(|error| {
        let retryable = matches!(&error, ExecutionError::Io(error) if matches!(error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::BrokenPipe))
            && matches!(executor.execution_backend(execution_id),
                Ok(BackendConfig::Ssh { .. } | BackendConfig::Container { .. }));
        ErrorInfo {
            code: "execution_output_unavailable".into(),
            message: error.to_string(),
            retryable,
            details: [("read".into(), json!({
                "tool":"job", "arguments":{
                    "action":"output", "execution_id":execution_id, "stream":stream, "offset":offset,
                },
            }))].into(),
        }
    })
}
