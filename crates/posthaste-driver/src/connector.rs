use posthaste_port::Port;

/// Establishes an open, authenticated [`Port`] connection for one account.
///
/// The driver claims commands only while holding a live `Port` returned by
/// `connect` (`claim-when-reachable`). On `PullError::Unreachable` or
/// `Err(Unsent)`, the driver drops the `Port` and retries `connect` under its
/// reconnect backoff.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
pub trait Connector: Send + 'static {
    type Port: Port + Send;

    fn connect(&mut self) -> impl std::future::Future<Output = Result<Self::Port, String>> + Send;
}
