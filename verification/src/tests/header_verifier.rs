use crate::header_verifier::{
    EpochVerifier, HeaderVerifier, NumberVerifier, PowVerifier, TimestampVerifier,
};
use crate::{
    ALLOWED_FUTURE_BLOCKTIME, EpochError, NumberError, PowError, TimestampError, UnknownParentError,
};
use ckb_chain_spec::consensus::Consensus;
use ckb_error::assert_error_eq;
use ckb_pow::PowEngine;
use ckb_systemtime::unix_time_as_millis;
use ckb_test_chain_utils::{MOCK_MEDIAN_TIME_COUNT, MockMedianTime};
use ckb_traits::{HeaderFields, HeaderFieldsProvider};
use ckb_types::{
    core::{EpochNumberWithFraction, HeaderBuilder},
    packed::{Byte32, Header},
    prelude::*,
};
use ckb_verification_traits::Verifier;
use std::collections::HashMap;

use super::BuilderBaseOnBlockNumber;

fn mock_median_time_context() -> MockMedianTime {
    let now = unix_time_as_millis();
    let timestamps = (0..100).map(|_| now).collect();
    MockMedianTime::new(timestamps)
}

#[test]
fn test_timestamp() {
    let _faketime_guard = ckb_systemtime::faketime();
    _faketime_guard.set_faketime(100_000);
    let fake_block_median_time_context = mock_median_time_context();
    let parent_hash = fake_block_median_time_context.get_block_hash(99);
    let timestamp = unix_time_as_millis() + 1;
    let header = HeaderBuilder::new_with_number(100)
        .parent_hash(parent_hash)
        .timestamp(timestamp)
        .build();
    let timestamp_verifier = TimestampVerifier::new(
        &fake_block_median_time_context,
        &header,
        MOCK_MEDIAN_TIME_COUNT,
    );

    assert!(timestamp_verifier.verify().is_ok());
}

#[test]
fn test_header_version_is_not_reserved() {
    let context = mock_median_time_context();
    let consensus = Consensus::default();
    let header = HeaderBuilder::new_with_number(100)
        .parent_hash(context.get_block_hash(99))
        .epoch(EpochNumberWithFraction::new(99, 1, 1000))
        .timestamp(unix_time_as_millis() + 1)
        .version(consensus.block_version() + 1)
        .build();
    let verifier = HeaderVerifier::new(&context, &consensus);

    assert!(verifier.verify(&header).is_ok());
}

#[test]
fn test_timestamp_too_old() {
    let _faketime_guard = ckb_systemtime::faketime();
    _faketime_guard.set_faketime(100_000);
    let fake_block_median_time_context = mock_median_time_context();
    let parent_hash = fake_block_median_time_context.get_block_hash(99);

    let min = unix_time_as_millis();
    let timestamp = unix_time_as_millis() - 1;
    let header = HeaderBuilder::new_with_number(100)
        .parent_hash(parent_hash)
        .timestamp(timestamp)
        .build();
    let timestamp_verifier = TimestampVerifier::new(
        &fake_block_median_time_context,
        &header,
        MOCK_MEDIAN_TIME_COUNT,
    );

    assert_error_eq!(
        timestamp_verifier.verify().unwrap_err(),
        TimestampError::BlockTimeTooOld {
            min,
            actual: timestamp,
        },
    );
}

#[test]
fn test_timestamp_too_new() {
    let _faketime_guard = ckb_systemtime::faketime();
    _faketime_guard.set_faketime(100_000);
    let fake_block_median_time_context = mock_median_time_context();
    let parent_hash = fake_block_median_time_context.get_block_hash(99);

    let max = unix_time_as_millis() + ALLOWED_FUTURE_BLOCKTIME;
    let timestamp = max + 1;
    let header = HeaderBuilder::new_with_number(100)
        .parent_hash(parent_hash)
        .timestamp(timestamp)
        .build();
    let timestamp_verifier = TimestampVerifier::new(
        &fake_block_median_time_context,
        &header,
        MOCK_MEDIAN_TIME_COUNT,
    );
    assert_error_eq!(
        timestamp_verifier.verify().unwrap_err(),
        TimestampError::BlockTimeTooNew {
            max,
            actual: timestamp,
        },
    );
}

#[test]
fn test_number() {
    let header = HeaderBuilder::new_with_number(10).build();

    let verifier = NumberVerifier::new(10, &header);
    assert_error_eq!(
        verifier.verify().unwrap_err(),
        NumberError {
            expected: 11,
            actual: 10,
        },
    );
}

#[test]
fn test_epoch() {
    {
        let parent = EpochNumberWithFraction::new(1, 1, 10);
        let epochs_malformed = vec![
            EpochNumberWithFraction::new_unchecked(1, 0, 0),
            EpochNumberWithFraction::new_unchecked(1, 10, 0),
            EpochNumberWithFraction::new_unchecked(1, 10, 5),
            EpochNumberWithFraction::new_unchecked(1, 10, 10),
        ];

        for epoch_malformed in epochs_malformed {
            let malformed = HeaderBuilder::default().epoch(epoch_malformed).build();
            let result = EpochVerifier::new(parent, &malformed).verify();
            assert!(result.is_err(), "input: {epoch_malformed:#}");
            assert_error_eq!(
                result.unwrap_err(),
                EpochError::Malformed {
                    value: epoch_malformed
                },
            );
        }
    }
    {
        let epochs = vec![
            (
                EpochNumberWithFraction::new_unchecked(1, 5, 10),
                EpochNumberWithFraction::new_unchecked(1, 5, 10),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 5, 10),
                EpochNumberWithFraction::new_unchecked(1, 5, 11),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 5, 10),
                EpochNumberWithFraction::new_unchecked(2, 5, 10),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 5, 10),
                EpochNumberWithFraction::new_unchecked(1, 6, 11),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 5, 10),
                EpochNumberWithFraction::new_unchecked(2, 6, 10),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 9, 10),
                EpochNumberWithFraction::new_unchecked(2, 1, 10),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 9, 10),
                EpochNumberWithFraction::new_unchecked(3, 0, 10),
            ),
        ];

        for (parent, epoch_current) in epochs {
            let current = HeaderBuilder::default().epoch(epoch_current).build();

            let result = EpochVerifier::new(parent, &current).verify();
            assert!(result.is_err(), "current: {current:#}, parent: {parent:#}");
            assert_error_eq!(
                result.unwrap_err(),
                EpochError::NonContinuous {
                    current: epoch_current,
                    parent,
                },
            );
        }
    }
    {
        let epochs = vec![
            (
                EpochNumberWithFraction::new_unchecked(1, 5, 10),
                EpochNumberWithFraction::new_unchecked(1, 6, 10),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 9, 10),
                EpochNumberWithFraction::new_unchecked(2, 0, 10),
            ),
            (
                EpochNumberWithFraction::new_unchecked(1, 9, 10),
                EpochNumberWithFraction::new_unchecked(2, 0, 11),
            ),
        ];
        for (parent, epoch_current) in epochs {
            let current = HeaderBuilder::default().epoch(epoch_current).build();

            let result = EpochVerifier::new(parent, &current).verify();
            assert!(result.is_ok(), "current: {current:#}, parent: {parent:#}");
        }
    }
}

struct FakePowEngine;

impl PowEngine for FakePowEngine {
    fn verify(&self, _header: &Header) -> bool {
        false
    }
}

#[test]
fn test_pow_verifier() {
    let header = HeaderBuilder::default().build();
    let fake_pow_engine: &dyn PowEngine = &FakePowEngine;
    let verifier = PowVerifier::new(&header, fake_pow_engine);

    assert_error_eq!(verifier.verify().unwrap_err(), PowError::InvalidNonce);
}

/// A provider that knows a contiguous chain except for one block, which is what the node's header
/// map looks like after an orphan that a descendant was built on has expired: the descendant is
/// still known, its ancestor is gone.
struct MissingAncestor {
    headers: HashMap<Byte32, HeaderFields>,
    last: Byte32,
}

impl MissingAncestor {
    fn new(count: u64, skip: u64) -> Self {
        let mut headers = HashMap::new();
        let mut parent_hash = Byte32::zero();
        let mut hash = parent_hash.clone();
        for number in 0..count {
            let fields = HeaderFields {
                hash: hash.clone(),
                number,
                epoch: EpochNumberWithFraction::new(number, 0, 1000),
                timestamp: 1000 + number,
                parent_hash: parent_hash.clone(),
            };
            if number != skip {
                headers.insert(hash.clone(), fields);
            }
            parent_hash = hash;
            let mut raw = [0u8; 32];
            raw[..8].copy_from_slice(&(number + 1).to_le_bytes());
            hash = Byte32::from_slice(&raw).expect("32 bytes");
        }
        Self {
            headers,
            last: parent_hash,
        }
    }
}

impl HeaderFieldsProvider for MissingAncestor {
    fn get_header_fields(&self, hash: &Byte32) -> Option<HeaderFields> {
        self.headers.get(hash).map(|fields| HeaderFields {
            hash: fields.hash.clone(),
            number: fields.number,
            epoch: fields.epoch,
            timestamp: fields.timestamp,
            parent_hash: fields.parent_hash.clone(),
        })
    }
}

// sec-desk 1798: a header built on the descendant of an expired orphan makes the median-time walk
// reach a header the node no longer has. The verifier must report an unknown parent (which the
// sync layer treats as temporarily invalid and retries) instead of panicking the protocol task.
#[test]
fn test_timestamp_with_missing_ancestor_is_an_unknown_parent() {
    let context = MissingAncestor::new(100, 89);
    let parent_hash = context.last.clone();
    let header = HeaderBuilder::new_with_number(100)
        .parent_hash(parent_hash.clone())
        .timestamp(unix_time_as_millis() + 1)
        .build();
    let timestamp_verifier = TimestampVerifier::new(&context, &header, MOCK_MEDIAN_TIME_COUNT);

    assert_error_eq!(
        timestamp_verifier
            .verify()
            .expect_err("a missing ancestor must not be treated as a valid chain"),
        UnknownParentError { parent_hash },
    );
}
