use std::time::Duration;

pub const BAD_MESSAGE_BAN_TIME: Duration = Duration::from_secs(5 * 60);

pub const GET_BLOCKS_PROOF_LIMIT: usize = 1000;
pub const GET_LAST_STATE_PROOF_LIMIT: usize = 1000;
pub const GET_TRANSACTIONS_PROOF_LIMIT: usize = 1000;

/// Upper bound on the total serialized size of the transaction bodies a single
/// `GetTransactionsProof` response may carry.
///
/// The requested transactions dominate the size of a `SendTransactionsProof`
/// response. Even with the `GET_TRANSACTIONS_PROOF_LIMIT` (1000) distinct
/// hashes accepted per request, each transaction may be up to the consensus
/// `TRANSACTION_SIZE_LIMIT` (512 KB), so an unbounded handler would fetch,
/// pack and retain hundreds of MiB before the response is handed to the
/// transport. We accumulate the transaction sizes while fetching and reject
/// the request once this budget is crossed, so the work and memory a single
/// request can trigger stay bounded.
///
/// This must stay comfortably below the LightClient network frame limit
/// (`SupportProtocols::LightClient::max_frame_length`, 2 MiB); the remaining
/// headroom is reserved for the verifiable header, the MMR proof, the missing
/// hashes and molecule framing overhead, so a response that passes this check
/// still fits within one frame.
pub const GET_TRANSACTIONS_PROOF_TXS_SIZE_LIMIT: usize = 1024 * 1024;
