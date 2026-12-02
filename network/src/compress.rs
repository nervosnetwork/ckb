//！ckb network compress module

use ckb_logger::debug;
use p2p::bytes::{BufMut, Bytes, BytesMut};
use snap::raw::{Decoder as SnapDecoder, Encoder as SnapEncoder, decompress_len};
use tokio_util::codec::length_delimited;

use std::{fmt, io};

pub(crate) const COMPRESSION_SIZE_THRESHOLD: usize = 1024;
pub(crate) const UNCOMPRESS_FLAG: u8 = 0b0000_0000;
pub(crate) const COMPRESS_FLAG: u8 = 0b1000_0000;
/// The maximum decompressed size of a message accepted by the decoder (8 MiB).
///
/// A compressed message that would decompress to more than this is rejected, even
/// if its compressed form fits the protocol frame limit.
pub const MAX_UNCOMPRESSED_LEN: usize = 1 << 23;
/// Maximum Snappy expansion ratio accepted before allocating the output buffer.
///
/// Snappy's copy-with-2-byte-offset tag encodes at most 64 bytes in 3 bytes
/// (~21.33x), so any stream claiming more than 22x its compressed length is
/// malformed and rejected prior to allocation.
pub(crate) const MAX_SNAPPY_EXPANSION_RATIO: usize = 22;

/// Marker error attached to `io::Error` when an outbound frame exceeds the
/// local codec's decoded or wire size limit.
///
/// Tentacle surfaces codec encode errors through `ServiceError::ProtocolError`
/// alongside inbound decode errors; tagging outbound size errors lets
/// `EventHandler::handle_protocol_error` log a dedicated warning and skip
/// banning the remote peer for a local oversized reply while keeping bans for
/// inbound `InvalidData` errors.
#[derive(Debug)]
struct OutboundPayloadTooLarge {
    protocol_id: p2p::ProtocolId,
    len: usize,
    limit: usize,
}

impl fmt::Display for OutboundPayloadTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "outbound data too large: protocol {}, len {}, limit {}",
            self.protocol_id, self.len, self.limit
        )
    }
}

impl std::error::Error for OutboundPayloadTooLarge {}

fn outbound_payload_too_large(protocol_id: p2p::ProtocolId, len: usize, limit: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        OutboundPayloadTooLarge {
            protocol_id,
            len,
            limit,
        },
    )
}

pub(crate) fn is_outbound_payload_too_large(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::InvalidInput
        && err
            .get_ref()
            .is_some_and(|inner| inner.is::<OutboundPayloadTooLarge>())
}

pub(crate) fn checked_decompressed_len(
    compressed: &[u8],
    decoded_payload_limit: usize,
    protocol_id: Option<p2p::ProtocolId>,
) -> Result<usize, io::Error> {
    let decompressed_bytes_len = decompress_len(compressed).map_err(|e| {
        debug!("snappy decompress_len error: {:?}", e);
        io::Error::from(io::ErrorKind::InvalidData)
    })?;
    if decompressed_bytes_len > MAX_UNCOMPRESSED_LEN {
        debug!(
            "The limit for uncompressed bytes len is exceeded. limit: {}, len: {}",
            MAX_UNCOMPRESSED_LEN, decompressed_bytes_len
        );
        return Err(io::ErrorKind::InvalidData.into());
    }
    // The decoded-payload budget covers the decompressed message, not the
    // compressed wire frame.
    if decompressed_bytes_len > decoded_payload_limit {
        debug!(
            "The decoded payload limit is exceeded. protocol: {:?}, limit: {}, len: {}",
            protocol_id, decoded_payload_limit, decompressed_bytes_len
        );
        return Err(io::ErrorKind::InvalidData.into());
    }
    let max_expanded_len = compressed.len().saturating_mul(MAX_SNAPPY_EXPANSION_RATIO);
    if decompressed_bytes_len > max_expanded_len {
        debug!(
            "The snappy expansion ratio limit is exceeded. \
             protocol: {:?}, compressed: {}, limit: {}, len: {}",
            protocol_id,
            compressed.len(),
            max_expanded_len,
            decompressed_bytes_len
        );
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(decompressed_bytes_len)
}

/// Compressed decompression structure
///
/// If you want to support multiple compression formats in the future,
/// you can simply think that 0b1000 is in snappy format and 0b0000 is in uncompressed format.
///
/// # Message in Bytes:
///
/// +---------------------------------------------------------------+
/// | Bytes | Type | Function                                       |
/// |-------+------+------------------------------------------------|
/// |   0   |  u1  | Compress: true 1, false 0                      |
/// |       |  u7  | Reserved                                       |
/// +-------+------+------------------------------------------------+
/// |  1~   |      | Payload (Serialized Data with Compress)        |
/// +-------+------+------------------------------------------------+
#[derive(Clone, Debug)]
pub(crate) struct Message {
    inner: BytesMut,
}

impl Message {
    /// create from uncompressed raw data
    pub(crate) fn from_raw(data: Bytes) -> Self {
        let mut inner = BytesMut::with_capacity(data.len() + 1);
        inner.put_u8(UNCOMPRESS_FLAG);
        inner.put(data);
        Self { inner }
    }

    /// create from compressed data
    pub(crate) fn from_compressed(data: BytesMut) -> Self {
        Self { inner: data }
    }

    /// Compress message
    pub(crate) fn compress(mut self) -> Bytes {
        if self.inner.len() > COMPRESSION_SIZE_THRESHOLD {
            let input = self.inner.split_off(1);
            match SnapEncoder::new().compress_vec(&input) {
                Ok(res) => {
                    self.inner.extend_from_slice(&res);
                    self.set_compress_flag();
                }
                Err(e) => {
                    debug!("snappy compress error: {}", e);
                    self.inner.unsplit(input);
                }
            }
        }
        self.inner.freeze()
    }

    /// Decompress message
    pub(crate) fn decompress(mut self) -> Result<Bytes, io::Error> {
        if self.inner.is_empty() {
            Err(io::ErrorKind::InvalidData.into())
        } else if self.compress_flag() {
            let compressed = &self.inner[1..];
            let decompressed_bytes_len =
                checked_decompressed_len(compressed, MAX_UNCOMPRESSED_LEN, None)?;
            let mut buf = vec![0; decompressed_bytes_len];
            match SnapDecoder::new().decompress(compressed, &mut buf) {
                Ok(_) => Ok(buf.into()),
                Err(e) => {
                    debug!("snappy decompress error: {:?}", e);
                    Err(io::ErrorKind::InvalidData.into())
                }
            }
        } else {
            let _ = self.inner.split_to(1);
            Ok(self.inner.freeze())
        }
    }

    pub(crate) fn set_compress_flag(&mut self) {
        self.inner[0] = COMPRESS_FLAG;
    }

    pub(crate) fn compress_flag(&self) -> bool {
        (self.inner[0] & COMPRESS_FLAG) != 0
    }
}

/// Compress data
pub fn compress(src: Bytes) -> Bytes {
    Message::from_raw(src).compress()
}

/// Decompress data
pub fn decompress(src: BytesMut) -> Result<Bytes, io::Error> {
    Message::from_compressed(src).decompress()
}

/// Default decoded payload limit derived from a protocol's wire
/// `max_frame_length`, leaving room for the 1-byte compression flag and capped
/// at [`MAX_UNCOMPRESSED_LEN`].
pub(crate) fn default_decoded_payload_limit(max_frame_length: usize) -> usize {
    max_frame_length.saturating_sub(1).min(MAX_UNCOMPRESSED_LEN)
}

/// Clamp a configured decoded payload limit to at least the wire-derived
/// default and at most [`MAX_UNCOMPRESSED_LEN`].
pub(crate) fn clamp_decoded_payload_limit(limit: usize, max_frame_length: usize) -> usize {
    limit
        .max(max_frame_length.saturating_sub(1))
        .min(MAX_UNCOMPRESSED_LEN)
}

/// Per-protocol outbound size policy shared between the pre-queue send check
/// (`DefaultCKBProtocolContext`) and [`LengthDelimitedCodecWithCompress::encode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutboundPayloadLimits {
    pub(crate) enable_compress: bool,
    pub(crate) max_frame_length: usize,
    pub(crate) decoded_payload_limit: usize,
}

impl OutboundPayloadLimits {
    pub(crate) fn raw_payload_limit(&self) -> usize {
        self.max_frame_length.saturating_sub(1)
    }

    /// Maximum payload size accepted before compression for a send of `data_len`.
    ///
    /// When the send is already known to go out raw (compression disabled or
    /// `data_len <= COMPRESSION_SIZE_THRESHOLD`), it must fit
    /// `max_frame_length - 1`. Otherwise it may compress into the wire frame up
    /// to `decoded_payload_limit` (or still be sent raw up to
    /// `max_frame_length - 1` above the Snappy cap).
    pub(crate) fn max_payload_len_for(&self, data_len: usize) -> usize {
        if self.enable_compress && data_len > COMPRESSION_SIZE_THRESHOLD {
            self.decoded_payload_limit.max(self.raw_payload_limit())
        } else {
            self.raw_payload_limit()
        }
    }

    pub(crate) fn check(&self, data_len: usize) -> Result<(), usize> {
        let limit = self.max_payload_len_for(data_len);
        if data_len > limit { Err(limit) } else { Ok(()) }
    }
}

/// LengthDelimitedCodec with compress support
pub struct LengthDelimitedCodecWithCompress {
    length_delimited: length_delimited::LengthDelimitedCodec,
    enable_compress: bool,
    protocol_id: p2p::ProtocolId,
    decoded_payload_limit: usize,
}

impl LengthDelimitedCodecWithCompress {
    /// Create a new LengthDelimitedCodecWithCompress
    pub fn new(
        enable_compress: bool,
        length_delimited: length_delimited::LengthDelimitedCodec,
        protocol_id: p2p::ProtocolId,
    ) -> Self {
        let decoded_payload_limit =
            default_decoded_payload_limit(length_delimited.max_frame_length());
        Self {
            length_delimited,
            enable_compress,
            protocol_id,
            decoded_payload_limit,
        }
    }

    /// Raise the maximum decompressed payload size accepted for this protocol.
    ///
    /// The wire frame limit is unchanged; this only allows protocols whose
    /// legitimate messages compress below the wire limit but decompress above
    /// it (LightClient, RelayV3, and Sync on custom chains). The decoded budget
    /// is never lowered below its current value or the wire-derived default.
    pub fn with_decoded_payload_limit(mut self, limit: usize) -> Self {
        self.decoded_payload_limit = self.decoded_payload_limit.max(clamp_decoded_payload_limit(
            limit,
            self.length_delimited.max_frame_length(),
        ));
        self
    }

    fn process(&self, data: &[u8], flag: u8, dst: &mut BytesMut) -> Result<(), io::Error> {
        let len = data.len() + 1;
        let limit = self.length_delimited.max_frame_length();
        if len > limit {
            return Err(outbound_payload_too_large(self.protocol_id, len, limit));
        }
        dst.reserve(4 + len);
        dst.put_uint(len as u64, 4);
        dst.put_u8(flag);
        dst.extend_from_slice(data);
        Ok(())
    }
}

impl tokio_util::codec::Encoder<Bytes> for LengthDelimitedCodecWithCompress {
    type Error = io::Error;
    fn encode(&mut self, data: Bytes, dst: &mut BytesMut) -> Result<(), io::Error> {
        // Payloads within `decoded_payload_limit` may be compressed when
        // compression is enabled and `data.len() > COMPRESSION_SIZE_THRESHOLD`;
        // payloads known to go out raw must fit `max_frame_length - 1`.
        let limits = OutboundPayloadLimits {
            enable_compress: self.enable_compress,
            max_frame_length: self.length_delimited.max_frame_length(),
            decoded_payload_limit: self.decoded_payload_limit,
        };
        if let Err(limit) = limits.check(data.len()) {
            return Err(outbound_payload_too_large(
                self.protocol_id,
                data.len(),
                limit,
            ));
        }
        if self.enable_compress
            && data.len() > COMPRESSION_SIZE_THRESHOLD
            && data.len() <= self.decoded_payload_limit
        {
            match SnapEncoder::new().compress_vec(&data) {
                Ok(res) => {
                    debug!(
                        "protocol {} message snappy compress result: raw: {}, compressed: {}, ratio: {:.2}%",
                        self.protocol_id,
                        data.len(),
                        res.len(),
                        (res.len() as f64 / data.len() as f64 * 100.0)
                    );
                    if let Some(metrics) = ckb_metrics::handle() {
                        metrics
                            .ckb_network_compress
                            .with_label_values(&[
                                self.protocol_id.to_string().as_str(),
                                "succeeded",
                                "compressed ratio",
                            ])
                            .observe(res.len() as f64 / data.len() as f64);
                    }
                    // compressed data is larger than or equal to uncompressed data
                    if res.len() >= data.len() {
                        self.process(&data, UNCOMPRESS_FLAG, dst)?;
                    } else {
                        self.process(&res, COMPRESS_FLAG, dst)?;
                    }
                }
                Err(e) => {
                    debug!(
                        "protocol {} message snappy compress error: {}",
                        self.protocol_id, e
                    );
                    if let Some(metrics) = ckb_metrics::handle() {
                        metrics
                            .ckb_network_compress
                            .with_label_values(&[
                                self.protocol_id.to_string().as_str(),
                                "failed",
                                "compressed ratio",
                            ])
                            .observe(1.0);
                    }
                    self.process(&data, UNCOMPRESS_FLAG, dst)?;
                }
            }
        } else {
            if let Some(metrics) = ckb_metrics::handle() {
                metrics
                    .ckb_network_not_compress_count
                    .with_label_values(&[self.protocol_id.to_string().as_str()])
                    .inc();
            }
            self.process(&data, UNCOMPRESS_FLAG, dst)?;
        }
        Ok(())
    }
}

impl tokio_util::codec::Decoder for LengthDelimitedCodecWithCompress {
    type Item = BytesMut;
    type Error = io::Error;
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<BytesMut>, io::Error> {
        if src.is_empty() {
            return Ok(None);
        }
        match self.length_delimited.decode(src)? {
            Some(mut data) => {
                if data.len() < 2 {
                    return Err(io::ErrorKind::InvalidData.into());
                }

                if (data[0] & COMPRESS_FLAG) != 0 {
                    let compressed = &data[1..];
                    let decompressed_bytes_len = checked_decompressed_len(
                        compressed,
                        self.decoded_payload_limit,
                        Some(self.protocol_id),
                    )?;
                    let mut buf = BytesMut::zeroed(decompressed_bytes_len);
                    match SnapDecoder::new().decompress(compressed, &mut buf) {
                        Ok(_) => Ok(Some(buf)),
                        Err(e) => {
                            debug!("snappy decompress error: {:?}", e);
                            Err(io::ErrorKind::InvalidData.into())
                        }
                    }
                } else {
                    Ok(Some(data.split_off(1)))
                }
            }
            None => Ok(None),
        }
    }
}
