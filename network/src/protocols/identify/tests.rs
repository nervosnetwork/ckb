use super::{Callback, IdentifyProtocol, is_allowed_remote_addr, is_observed_addr_allowed};
use p2p::multiaddr::Multiaddr;

impl<T: Callback> IdentifyProtocol<T> {
    pub fn global_ip_only(mut self, only: bool) -> Self {
        self.global_ip_only = only;
        self
    }
}

#[test]
fn test_identify_observed_addr_allowed_by_policy() {
    let global: Multiaddr = "/ip4/8.8.8.8/tcp/8115".parse().unwrap();
    let loopback: Multiaddr = "/ip4/127.0.0.1/tcp/8115".parse().unwrap();
    let private: Multiaddr = "/ip4/192.168.1.1/tcp/8115".parse().unwrap();
    let dns: Multiaddr = "/dns4/example.com/tcp/8115".parse().unwrap();
    let mixed_dns: Multiaddr = "/ip4/8.8.8.8/tcp/8115/dns4/localhost/tcp/8116"
        .parse()
        .unwrap();
    assert!(!is_observed_addr_allowed(&mixed_dns, true));
    assert!(!is_observed_addr_allowed(&mixed_dns, false));

    assert!(is_observed_addr_allowed(&global, true));
    assert!(!is_observed_addr_allowed(&loopback, true));
    assert!(!is_observed_addr_allowed(&private, true));
    assert!(!is_observed_addr_allowed(&dns, true));
    let mapped_global: Multiaddr = "/ip6/::ffff:8.8.8.8/tcp/8115".parse().unwrap();
    let mapped_private: Multiaddr = "/ip6/::ffff:192.168.1.1/tcp/8115".parse().unwrap();
    let mapped_loopback: Multiaddr = "/ip6/::ffff:127.0.0.1/tcp/8115".parse().unwrap();
    assert!(is_observed_addr_allowed(&mapped_global, true));
    assert!(!is_observed_addr_allowed(&mapped_private, true));
    assert!(!is_observed_addr_allowed(&mapped_loopback, true));
    assert!(is_allowed_remote_addr(&mapped_global, true));
    assert!(!is_allowed_remote_addr(&mapped_private, true));
    assert!(!is_allowed_remote_addr(&mapped_loopback, true));

    assert!(is_observed_addr_allowed(&loopback, false));
    assert!(is_observed_addr_allowed(&private, false));
    assert!(!is_observed_addr_allowed(&dns, false));
}
