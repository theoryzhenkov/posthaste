use posthaste_port::Tier;

/// The shell's numbers and the account's tier, passed to every transaction.
///
/// @spec docs/kernel/L2-driver#2-the-loop
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// The planner and mailbox unit's numbers. The driver sets `batch_limit`
    /// to the smaller of the configured limit and `Promises::max_batch`.
    pub planner: posthaste_planner::Config,
    pub send: posthaste_send::Config,
    /// The account's ordering tier, fixed at connect time.
    pub tier: Tier,
}
