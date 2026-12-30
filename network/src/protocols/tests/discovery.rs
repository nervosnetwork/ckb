use crate::protocols::{
    discovery::{
        RemoteAddress,
        protocol::{DiscoveryMessage, decode, encode},
    },
    identify::Flags,
};
use p2p::{multiaddr::Multiaddr, secio::PeerId};

#[test]
fn test_codec() {
    let msg1 = DiscoveryMessage::GetNodes {
        version: 0,
        count: 1,
        listen_port: Some(1),
        required_flags: Flags::COMPATIBILITY,
    };

    let msg2 = DiscoveryMessage::GetNodes {
        version: 0,
        count: 1,
        listen_port: Some(2),
        required_flags: Flags::COMPATIBILITY,
    };

    let b1 = encode(msg1.clone());

    let decode1 = decode(&b1).unwrap();
    assert_eq!(decode1, msg1);

    let b2 = encode(msg2.clone());

    let decode2 = decode(&b2).unwrap();
    assert_eq!(decode2, msg2);
}

#[test]
fn test_remote_address_skips_tcp_listen_port_and_reuse_for_quic() {
    let peer_id = PeerId::random().to_base58();
    let quic_ephemeral: Multiaddr = format!("/ip4/127.0.0.1/udp/53421/quic-v1/p2p/{peer_id}")
        .parse()
        .unwrap();
    let mut remote = RemoteAddress::Init(quic_ephemeral.clone());

    remote.update_port(8115);
    assert_eq!(remote, RemoteAddress::Init(quic_ephemeral.clone()));

    remote.change_to_listen();
    assert_eq!(remote, RemoteAddress::Init(quic_ephemeral));

    // TCP addresses continue to substitute the listen port and promote to Listen.
    let tcp_ephemeral: Multiaddr = format!("/ip4/127.0.0.1/tcp/53421/p2p/{peer_id}")
        .parse()
        .unwrap();
    let tcp_listen: Multiaddr = format!("/ip4/127.0.0.1/tcp/8115/p2p/{peer_id}")
        .parse()
        .unwrap();
    let mut tcp_remote = RemoteAddress::Init(tcp_ephemeral);
    tcp_remote.update_port(8115);
    assert_eq!(tcp_remote, RemoteAddress::Listen(tcp_listen));
}
