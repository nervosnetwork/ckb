use p2p::bytes::{Bytes, BytesMut};
use std::io;
use tokio_util::codec::{Decoder, Encoder, LengthDelimitedCodec, length_delimited};

use crate::compress::{
    COMPRESS_FLAG, COMPRESSION_SIZE_THRESHOLD, LengthDelimitedCodecWithCompress,
    MAX_SNAPPY_EXPANSION_RATIO, MAX_UNCOMPRESSED_LEN, Message, UNCOMPRESS_FLAG,
    checked_decompressed_len, compress, decompress, is_outbound_payload_too_large,
};

fn decode_compressed_frame(
    raw_len: usize,
    max_frame_len: usize,
) -> Result<Option<BytesMut>, io::Error> {
    decode_compressed_frame_with_decoded_limit(
        raw_len,
        max_frame_len,
        max_frame_len.saturating_sub(1),
    )
}

fn decode_compressed_frame_with_decoded_limit(
    raw_len: usize,
    max_frame_len: usize,
    decoded_limit: usize,
) -> Result<Option<BytesMut>, io::Error> {
    let compressed = compress(Bytes::from(vec![1; raw_len]));
    assert!(
        compressed.len() <= max_frame_len,
        "compressed wire frame must pass the length-delimited limit"
    );

    let mut wire = BytesMut::new();
    let mut wire_codec = LengthDelimitedCodec::new();
    wire_codec.encode(compressed, &mut wire).unwrap();

    let mut codec = LengthDelimitedCodecWithCompress::new(
        true,
        length_delimited::Builder::new()
            .max_frame_length(max_frame_len)
            .new_codec(),
        1.into(),
    )
    .with_decoded_payload_limit(decoded_limit);

    codec.decode(&mut wire)
}

#[test]
fn test_no_need_compress() {
    let cmp_data = Message::from_raw(Bytes::from("1222")).compress();

    let msg = Message::from_compressed(BytesMut::from(cmp_data.as_ref()));

    assert!(!msg.compress_flag());

    let demsg = msg.decompress().unwrap();

    assert_eq!(Bytes::from("1222"), demsg)
}

#[test]
fn test_compress_and_decompress() {
    let raw_data = Bytes::from(vec![1; COMPRESSION_SIZE_THRESHOLD + 1]);
    let cmp_data = Message::from_raw(raw_data.clone()).compress();

    let msg = Message::from_compressed(BytesMut::from(cmp_data.as_ref()));
    assert!(msg.compress_flag());

    let demsg = msg.decompress().unwrap();

    assert_eq!(raw_data, demsg)
}

#[test]
fn test_compress_and_decompress_with_pub_fn() {
    let raw_data = Bytes::from(vec![1; COMPRESSION_SIZE_THRESHOLD + 1]);
    let cmp_data = compress(raw_data.clone());

    let demsg = decompress(BytesMut::from(cmp_data.as_ref())).unwrap();

    assert_eq!(raw_data, demsg)
}

#[test]
fn test_invalid_data() {
    let raw_data = Bytes::from(vec![1; COMPRESSION_SIZE_THRESHOLD + 1]);
    let cmp_data = compress(raw_data);

    assert!(decompress(BytesMut::from(&cmp_data.as_ref()[1..])).is_err());
    assert!(decompress(BytesMut::new()).is_err());
}

#[test]
fn test_length_delimited_codec_with_compress() {
    let mut codec_with_compress =
        LengthDelimitedCodecWithCompress::new(true, LengthDelimitedCodec::new(), 1.into());
    let mut codec = LengthDelimitedCodec::new();

    let raw_data = Bytes::from(vec![1; COMPRESSION_SIZE_THRESHOLD + 1]);
    let mut buf = BytesMut::new();
    codec_with_compress
        .encode(raw_data.clone(), &mut buf)
        .unwrap();

    let cmp_data = compress(raw_data);
    let mut buf_cmp = {
        let mut buf = BytesMut::new();
        codec.encode(cmp_data, &mut buf).unwrap();
        buf
    };

    assert_eq!(buf_cmp, buf);

    let decoded = codec_with_compress.decode(&mut buf).unwrap().unwrap();

    let decoded_cmp = codec.decode(&mut buf_cmp).unwrap().unwrap();

    let decoded_cmp = decompress(decoded_cmp).unwrap();

    assert_eq!(decoded, decoded_cmp);
}

#[test]
fn test_length_delimited_codec_with_no_need_compress() {
    let raw_data = Bytes::from("short data");
    let mut codec_with_compress =
        LengthDelimitedCodecWithCompress::new(true, LengthDelimitedCodec::new(), 1.into());
    let mut codec = LengthDelimitedCodec::new();

    let mut buf = BytesMut::new();
    codec_with_compress
        .encode(raw_data.clone(), &mut buf)
        .unwrap();

    let cmp_data = compress(raw_data);
    let mut buf_cmp = {
        let mut buf = BytesMut::new();
        codec.encode(cmp_data, &mut buf).unwrap();
        buf
    };

    assert_eq!(buf_cmp, buf);

    let decoded = codec_with_compress.decode(&mut buf).unwrap().unwrap();

    let decoded_cmp = codec.decode(&mut buf_cmp).unwrap().unwrap();

    let decoded_cmp = decompress(decoded_cmp).unwrap();

    assert_eq!(decoded, decoded_cmp);
}

#[test]
fn test_length_delimited_codec_with_compress_disabled() {
    let raw_data = Bytes::from(vec![1; COMPRESSION_SIZE_THRESHOLD + 1]);
    let mut codec_with_compress =
        LengthDelimitedCodecWithCompress::new(false, LengthDelimitedCodec::new(), 1.into());
    let mut codec = LengthDelimitedCodec::new();

    let mut buf = BytesMut::new();
    codec_with_compress
        .encode(raw_data.clone(), &mut buf)
        .unwrap();

    let cmp_data = vec![UNCOMPRESS_FLAG]
        .into_iter()
        .chain(raw_data.iter().cloned())
        .collect::<Vec<u8>>();
    let mut buf_cmp = {
        let mut buf = BytesMut::new();
        codec.encode(cmp_data.into(), &mut buf).unwrap();
        buf
    };

    assert_eq!(buf_cmp, buf);

    let decoded = codec_with_compress.decode(&mut buf).unwrap().unwrap();

    let decoded_cmp = codec.decode(&mut buf_cmp).unwrap().unwrap();

    assert_eq!(decoded, decoded_cmp[1..]);
    assert_eq!(UNCOMPRESS_FLAG, decoded_cmp[0]);
}

#[test]
fn test_length_delimited_codec_with_invalid_data() {
    let mut codec_with_compress =
        LengthDelimitedCodecWithCompress::new(true, LengthDelimitedCodec::new(), 1.into());

    let mut buf = BytesMut::from(&[0u8; 4][..]); // invalid data, length less than 2
    assert!(codec_with_compress.decode(&mut buf).is_err());

    let mut buf = BytesMut::from(&[0u8, 0, 0, 1, 0][..]); // invalid data, length 1
    assert!(codec_with_compress.decode(&mut buf).is_err());

    let mut buf = BytesMut::from(&[0u8, 0, 0, 5, 1, 2, 3][..]); // invalid data, length 5 but only 3 bytes
    assert!(codec_with_compress.decode(&mut buf).is_ok());
    assert!(codec_with_compress.decode(&mut buf).unwrap().is_none());
}

#[test]
fn test_decode_rejects_compressed_payload_over_frame_max() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD;

    // The compressed wire frame fits, but it inflates past the protocol's
    // max frame length.
    let err = decode_compressed_frame(max_frame_len + 1, max_frame_len).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // The one-byte compression flag is part of the frame, so a payload of
    // exactly max_frame_len bytes does not fit either.
    let err = decode_compressed_frame(max_frame_len, max_frame_len).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn test_decode_accepts_compressed_payload_at_frame_max_boundary() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD * 2;

    let decoded = decode_compressed_frame(max_frame_len - 1, max_frame_len)
        .unwrap()
        .unwrap();

    assert_eq!(decoded.len(), max_frame_len - 1);
}

#[test]
fn test_encode_rejects_payload_over_frame_max_before_compression() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD;
    let mut codec = LengthDelimitedCodecWithCompress::new(
        true,
        length_delimited::Builder::new()
            .max_frame_length(max_frame_len)
            .new_codec(),
        1.into(),
    );
    let mut wire = BytesMut::new();

    // Highly compressible: the compressed wire frame would fit, but the
    // decompressed payload exceeds the protocol frame budget.
    let payload = Bytes::from(vec![1; max_frame_len + 1]);
    let err = codec.encode(payload, &mut wire).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(wire.is_empty());

    // The one-byte compression flag is part of the frame, so a payload of
    // exactly max_frame_len bytes does not fit either.
    let payload = Bytes::from(vec![1; max_frame_len]);
    let err = codec.encode(payload, &mut wire).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(wire.is_empty());
}

#[test]
fn test_encode_accepts_payload_at_frame_max_boundary() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD * 2;
    let mut codec = LengthDelimitedCodecWithCompress::new(
        true,
        length_delimited::Builder::new()
            .max_frame_length(max_frame_len)
            .new_codec(),
        1.into(),
    );
    let mut wire = BytesMut::new();
    let payload = Bytes::from(vec![1; max_frame_len - 1]);

    codec.encode(payload.clone(), &mut wire).unwrap();

    // A peer applies the same budget while decoding.
    let mut decoder = LengthDelimitedCodecWithCompress::new(
        true,
        length_delimited::Builder::new()
            .max_frame_length(max_frame_len)
            .new_codec(),
        1.into(),
    );
    let decoded = decoder.decode(&mut wire).unwrap().unwrap();

    assert_eq!(decoded, payload);
}

#[test]
fn test_decoded_payload_limit_allows_larger_compressed_payload() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD;
    let decoded_limit = COMPRESSION_SIZE_THRESHOLD * 2;

    // 1500 bytes and exact decoded_limit (2048) compress below the 1 KiB wire
    // limit and fit the decoded budget.
    let decoded = decode_compressed_frame_with_decoded_limit(1500, max_frame_len, decoded_limit)
        .unwrap()
        .unwrap();
    assert_eq!(decoded.len(), 1500);

    let decoded =
        decode_compressed_frame_with_decoded_limit(decoded_limit, max_frame_len, decoded_limit)
            .unwrap()
            .unwrap();
    assert_eq!(decoded.len(), decoded_limit);

    // 2049 bytes exceed the decoded budget even though the wire frame fits.
    let err =
        decode_compressed_frame_with_decoded_limit(decoded_limit + 1, max_frame_len, decoded_limit)
            .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn test_decoded_payload_limit_never_lowers_the_wire_budget() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD * 2;

    // Asking for a decoded budget below what the wire frame already allows must
    // not reject a message that fits the frame uncompressed.
    let make_codec = || {
        LengthDelimitedCodecWithCompress::new(
            true,
            length_delimited::Builder::new()
                .max_frame_length(max_frame_len)
                .new_codec(),
            1.into(),
        )
        .with_decoded_payload_limit(COMPRESSION_SIZE_THRESHOLD)
    };

    let payload = Bytes::from(vec![1; max_frame_len - 1]);
    let mut encoder = make_codec();
    let mut wire = BytesMut::new();
    encoder.encode(payload.clone(), &mut wire).unwrap();

    let mut decoder = make_codec();
    let decoded = decoder.decode(&mut wire).unwrap().unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn test_encode_applies_decoded_payload_limit() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD;
    let decoded_limit = COMPRESSION_SIZE_THRESHOLD * 2;
    let make_codec = || {
        LengthDelimitedCodecWithCompress::new(
            true,
            length_delimited::Builder::new()
                .max_frame_length(max_frame_len)
                .new_codec(),
            1.into(),
        )
        .with_decoded_payload_limit(decoded_limit)
    };

    let mut codec = make_codec();
    let mut wire = BytesMut::new();
    codec.encode(Bytes::from(vec![1; 1500]), &mut wire).unwrap();
    assert!(!wire.is_empty());

    let mut codec = make_codec();
    let mut wire = BytesMut::new();
    codec
        .encode(Bytes::from(vec![1; decoded_limit]), &mut wire)
        .unwrap();
    assert!(!wire.is_empty());

    let mut codec = make_codec();
    let mut wire = BytesMut::new();
    let err = codec
        .encode(Bytes::from(vec![1; decoded_limit + 1]), &mut wire)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(wire.is_empty());
}

#[test]
fn test_decoded_payload_limit_clamps_to_global_max_uncompressed_len() {
    let max_frame_len = 2 * 1024 * 1024;
    let make_codec = || {
        LengthDelimitedCodecWithCompress::new(
            true,
            length_delimited::Builder::new()
                .max_frame_length(max_frame_len)
                .new_codec(),
            1.into(),
        )
        .with_decoded_payload_limit(MAX_UNCOMPRESSED_LEN + 1024)
    };

    // Exact global cap (8 MiB) compresses well below 2 MiB and succeeds.
    let mut encoder = make_codec();
    let mut wire = BytesMut::new();
    encoder
        .encode(Bytes::from(vec![1; MAX_UNCOMPRESSED_LEN]), &mut wire)
        .unwrap();
    let mut decoder = make_codec();
    let decoded = decoder.decode(&mut wire).unwrap().unwrap();
    assert_eq!(decoded.len(), MAX_UNCOMPRESSED_LEN);

    // Anything above MAX_UNCOMPRESSED_LEN is rejected on both encode and decode
    // even when a higher limit was requested.
    let mut encoder = make_codec();
    let mut wire = BytesMut::new();
    let err = encoder
        .encode(Bytes::from(vec![1; MAX_UNCOMPRESSED_LEN + 1]), &mut wire)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(wire.is_empty());

    let err = decode_compressed_frame_with_decoded_limit(
        MAX_UNCOMPRESSED_LEN + 1,
        max_frame_len,
        MAX_UNCOMPRESSED_LEN + 1024,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

fn encode_snappy_varint(mut len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
    out
}

fn forged_snappy_payload(claimed_len: usize, compressed_len: usize) -> Vec<u8> {
    let mut payload = encode_snappy_varint(claimed_len);
    assert!(payload.len() <= compressed_len);
    payload.resize(compressed_len, 0);
    payload
}

fn incompressible_bytes(len: usize) -> Bytes {
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut buf = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        buf.push(state as u8);
    }
    Bytes::from(buf)
}

#[test]
fn test_snappy_expansion_ratio_boundary() {
    let compressed_len = 16;
    let at_boundary =
        forged_snappy_payload(compressed_len * MAX_SNAPPY_EXPANSION_RATIO, compressed_len);
    assert_eq!(
        checked_decompressed_len(&at_boundary, MAX_UNCOMPRESSED_LEN, None).unwrap(),
        compressed_len * MAX_SNAPPY_EXPANSION_RATIO
    );

    let above_boundary = forged_snappy_payload(
        compressed_len * MAX_SNAPPY_EXPANSION_RATIO + 1,
        compressed_len,
    );
    let err = checked_decompressed_len(&above_boundary, MAX_UNCOMPRESSED_LEN, None).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Both decompress() and LengthDelimitedCodecWithCompress::decode() enforce
    // the 22x expansion bound even when the claimed length is well below
    // decoded_payload_limit and MAX_UNCOMPRESSED_LEN.
    let mut frame = Vec::with_capacity(1 + above_boundary.len());
    frame.push(COMPRESS_FLAG);
    frame.extend_from_slice(&above_boundary);

    let err = decompress(BytesMut::from(frame.as_slice())).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let mut wire = BytesMut::new();
    LengthDelimitedCodec::new()
        .encode(Bytes::from(frame), &mut wire)
        .unwrap();
    let mut codec = LengthDelimitedCodecWithCompress::new(
        true,
        length_delimited::Builder::new()
            .max_frame_length(COMPRESSION_SIZE_THRESHOLD)
            .new_codec(),
        1.into(),
    )
    .with_decoded_payload_limit(MAX_UNCOMPRESSED_LEN);
    let err = codec.decode(&mut wire).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Real maximally compressible Snappy payload (8 MiB of identical bytes,
    // ~21.33x ratio) is accepted by both decode paths.
    let compressed = compress(Bytes::from(vec![1; MAX_UNCOMPRESSED_LEN]));
    let decoded = decompress(BytesMut::from(compressed.as_ref())).unwrap();
    assert_eq!(decoded.len(), MAX_UNCOMPRESSED_LEN);
}

#[test]
fn test_outbound_size_errors_are_tagged() {
    let max_frame_len = COMPRESSION_SIZE_THRESHOLD * 2;
    let decoded_limit = COMPRESSION_SIZE_THRESHOLD * 4;
    let make_codec = || {
        LengthDelimitedCodecWithCompress::new(
            true,
            length_delimited::Builder::new()
                .max_frame_length(max_frame_len)
                .new_codec(),
            1.into(),
        )
        .with_decoded_payload_limit(decoded_limit)
    };

    // Exceeding decoded_payload_limit in encode() returns a tagged InvalidInput.
    let mut codec = make_codec();
    let mut wire = BytesMut::new();
    let err = codec
        .encode(Bytes::from(vec![1; decoded_limit + 1]), &mut wire)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(is_outbound_payload_too_large(&err));

    // Passing decoded_payload_limit in encode() but exceeding max_frame_length
    // in process() (incompressible payload) also returns a tagged InvalidInput.
    let mut codec = make_codec();
    let mut wire = BytesMut::new();
    let err = codec
        .encode(incompressible_bytes(max_frame_len + 512), &mut wire)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(is_outbound_payload_too_large(&err));

    // Inbound decode errors and untagged InvalidInput errors are NOT tagged.
    let decode_err =
        decode_compressed_frame_with_decoded_limit(decoded_limit + 1, max_frame_len, decoded_limit)
            .unwrap_err();
    assert_eq!(decode_err.kind(), io::ErrorKind::InvalidData);
    assert!(!is_outbound_payload_too_large(&decode_err));

    let untagged = io::Error::new(io::ErrorKind::InvalidInput, "unrelated");
    assert!(!is_outbound_payload_too_large(&untagged));
}

#[test]
fn test_large_wire_frame_sends_raw_above_snappy_cap() {
    let max_frame_len = 16 * 1024 * 1024;
    let raw_len = 9 * 1024 * 1024;
    let payload = Bytes::from(vec![1u8; raw_len]);

    // Both compression-disabled and compression-enabled codecs must accept
    // payloads fitting `max_frame_length - 1` above the 8 MiB Snappy cap and
    // emit them raw (UNCOMPRESS_FLAG) so the decoder reads them cleanly.
    for enable_compress in [false, true] {
        let mut encoder = LengthDelimitedCodecWithCompress::new(
            enable_compress,
            length_delimited::Builder::new()
                .max_frame_length(max_frame_len)
                .new_codec(),
            1.into(),
        );
        let mut wire = BytesMut::new();
        encoder.encode(payload.clone(), &mut wire).unwrap();

        // 4-byte length prefix + 1-byte UNCOMPRESS_FLAG + raw payload.
        assert_eq!(wire.len(), 4 + 1 + raw_len);
        assert_eq!(wire[4], UNCOMPRESS_FLAG);

        let mut decoder = LengthDelimitedCodecWithCompress::new(
            enable_compress,
            length_delimited::Builder::new()
                .max_frame_length(max_frame_len)
                .new_codec(),
            1.into(),
        );
        let decoded = decoder.decode(&mut wire).unwrap().unwrap();
        assert_eq!(decoded.len(), raw_len);

        // Payloads exceeding `max_frame_length - 1` are still rejected with a
        // tagged InvalidInput error.
        let mut wire = BytesMut::new();
        let err = encoder
            .encode(Bytes::from(vec![1u8; max_frame_len]), &mut wire)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(is_outbound_payload_too_large(&err));
        assert!(wire.is_empty());
    }

    // Compressed frames claiming > MAX_UNCOMPRESSED_LEN are still rejected on decode.
    let compressed = compress(payload);
    let mut wire = BytesMut::new();
    length_delimited::Builder::new()
        .max_frame_length(max_frame_len)
        .new_codec()
        .encode(compressed, &mut wire)
        .unwrap();
    let mut decoder = LengthDelimitedCodecWithCompress::new(
        true,
        length_delimited::Builder::new()
            .max_frame_length(max_frame_len)
            .new_codec(),
        1.into(),
    );
    let err = decoder.decode(&mut wire).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn test_with_decoded_payload_limit_never_lowers_current_limit() {
    let max_frame_len = 4 * 1024 * 1024;
    let payload = Bytes::from(vec![1u8; 7 * 1024 * 1024]);

    let make_codec = || {
        LengthDelimitedCodecWithCompress::new(
            true,
            length_delimited::Builder::new()
                .max_frame_length(max_frame_len)
                .new_codec(),
            1.into(),
        )
        .with_decoded_payload_limit(MAX_UNCOMPRESSED_LEN)
        .with_decoded_payload_limit(6 * 1024 * 1024)
    };

    let mut encoder = make_codec();
    let mut wire = BytesMut::new();
    encoder.encode(payload.clone(), &mut wire).unwrap();

    let mut decoder = make_codec();
    let decoded = decoder.decode(&mut wire).unwrap().unwrap();
    assert_eq!(decoded.len(), payload.len());
}
