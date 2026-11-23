use ckb_network::compress::MAX_UNCOMPRESSED_LEN;
use std::time::Duration;

pub const BAD_MESSAGE_BAN_TIME: Duration = Duration::from_secs(5 * 60);

pub const GET_BLOCKS_PROOF_LIMIT: usize = 1000;
pub const GET_LAST_STATE_PROOF_LIMIT: usize = 1000;
pub const GET_TRANSACTIONS_PROOF_LIMIT: usize = 1000;

/// Upper bound on the size of a `SendTransactionsProof` response that a
/// `GetTransactionsProof` request may make us materialize.
///
/// Each of the `GET_TRANSACTIONS_PROOF_LIMIT` (1000) distinct transactions in a
/// request may be up to the consensus `TRANSACTION_SIZE_LIMIT` (512 KB), so an
/// unbounded handler would fetch, pack and retain hundreds of MiB before the
/// response reaches the transport. We accumulate the response size while
/// building it and stop as soon as this budget is crossed.
///
/// This mirrors the network codec's limit on the decompressed size of a
/// message (`ckb_network::compress::MAX_UNCOMPRESSED_LEN`): no peer can
/// accept a larger message, even if it compressed to within the LightClient
/// frame limit, so building past it is wasted work. Responses below this budget
/// are still only sent when their encoded frame fits the LightClient frame
/// limit, see `LightClientProtocol::reply_proof`.
pub const GET_TRANSACTIONS_PROOF_RESPONSE_SIZE_LIMIT: usize = MAX_UNCOMPRESSED_LEN;
