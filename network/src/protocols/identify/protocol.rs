use ckb_logger::warn;
use p2p::{bytes::Bytes, multiaddr::Multiaddr};

use ckb_types::{packed, prelude::*};

fn pack_address(addr: Multiaddr) -> packed::Address {
    packed::Address::new_builder()
        .bytes(
            packed::Bytes::new_builder()
                .set(addr.to_vec().into_iter().map(Into::into).collect())
                .build(),
        )
        .build()
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IdentifyMessage<'a> {
    pub(crate) listen_addrs: Vec<Multiaddr>,
    pub(crate) observed_addr: Multiaddr,
    pub(crate) identify: &'a [u8],
}

impl<'a> IdentifyMessage<'a> {
    pub(crate) fn new(
        listen_addrs: Vec<Multiaddr>,
        observed_addr: Multiaddr,
        identify: &'a [u8],
    ) -> Self {
        IdentifyMessage {
            listen_addrs,
            observed_addr,
            identify,
        }
    }

    pub(crate) fn encode_within_limit(self, max_frame_length: usize) -> Result<Bytes, usize> {
        let identify = packed::Bytes::new_builder()
            .set(self.identify.iter().copied().map(Into::into).collect())
            .build();
        let observed_addr = pack_address(self.observed_addr);

        let builder = packed::IdentifyMessage::new_builder()
            .observed_addr(observed_addr)
            .identify(identify);
        let min_len = builder.expected_length();
        if min_len > max_frame_length {
            return Err(min_len);
        }
        let base_overhead = min_len - packed::AddressVec::default().as_slice().len();

        let candidate_count = self.listen_addrs.len();
        let mut listen_addrs = packed::AddressVec::new_builder();
        let mut included = 0usize;
        for addr in self.listen_addrs {
            let candidate = listen_addrs.clone().push(pack_address(addr));
            if base_overhead.saturating_add(candidate.expected_length()) <= max_frame_length {
                listen_addrs = candidate;
                included += 1;
            }
        }
        if included < candidate_count {
            warn!(
                "IdentifyMessage omitted {} listen_addrs to stay within {}-byte frame limit",
                candidate_count - included,
                max_frame_length
            );
        }

        Ok(builder
            .listen_addrs(listen_addrs.build())
            .build()
            .as_bytes())
    }

    pub(crate) fn decode(data: &'a [u8]) -> Option<Self> {
        let reader = packed::IdentifyMessageReader::from_compatible_slice(data).ok()?;

        let identify = reader.identify().raw_data();
        let observed_addr =
            Multiaddr::try_from(reader.observed_addr().bytes().raw_data().to_vec()).ok()?;
        let mut listen_addrs = Vec::with_capacity(reader.listen_addrs().len());
        for addr in reader.listen_addrs().iter() {
            match Multiaddr::try_from(addr.bytes().raw_data().to_vec()) {
                Ok(multi_addr) => {
                    listen_addrs.push(multi_addr);
                }
                Err(err) => warn!("failed to decode listen_addr to Multiaddr: {}", err),
            }
        }

        Some(IdentifyMessage {
            identify,
            observed_addr,
            listen_addrs,
        })
    }
}
