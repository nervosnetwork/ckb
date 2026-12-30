mod consensus;
mod dao;
mod fault_injection;
mod hardfork;
mod mining;
mod p2p;
mod relay;
mod rpc;
mod sync;
mod tor;
mod tx_pool;

pub use consensus::*;
pub use dao::*;
pub use fault_injection::*;
pub use hardfork::*;
pub use mining::*;
pub use p2p::*;
pub use relay::*;
pub use rpc::*;
pub use sync::*;
pub use tor::*;
pub use tx_pool::*;

use crate::Node;
use ckb_app_config::CKBAppConfig;

use ckb_chain_spec::ChainSpec;

pub struct Setup {
    pub num_nodes: usize,
    pub retry_failed: usize,
    pub env: Vec<(&'static str, &'static str)>,
}

pub trait Spec: Send {
    fn name(&self) -> &str {
        spec_name(self)
    }

    fn setup(&self) -> Setup {
        Default::default()
    }

    fn before_run(&self) -> Vec<Node> {
        let setup = self.setup();
        let mut nodes = (0..setup.num_nodes)
            .map(|i| {
                Node::new_with_modifiers(
                    self.name(),
                    &format!("node{i}"),
                    |config| self.modify_app_config(config),
                    |spec| self.modify_chain_spec(spec),
                )
            })
            .collect::<Vec<_>>();
        if nodes.len() <= 1 {
            if let Some(node) = nodes.first_mut() {
                node.start_with_env(&setup.env);
            }
        } else {
            let env = &setup.env;
            crate::utils::run_in_spec_scope(nodes.iter_mut(), |node| node.start_with_env(env));
        }
        nodes
    }

    fn run(&self, nodes: &mut Vec<Node>);

    fn modify_app_config(&self, _config: &mut CKBAppConfig) {}

    fn modify_chain_spec(&self, _spec: &mut ChainSpec) {}
}

pub fn spec_name<T: ?Sized>(_: &T) -> &str {
    let type_name = ::std::any::type_name::<T>();
    type_name.split_terminator("::").last().unwrap()
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            num_nodes: 1,
            retry_failed: 0,
            env: Vec::new(),
        }
    }
}

#[macro_export]
macro_rules! setup {
    ($($setup:tt)*) => {
        fn setup(&self) -> $crate::Setup{ $crate::setup_internal!($($setup)*) }
    };
}

#[macro_export]
macro_rules! setup_internal {
    ($field:ident: $value:expr,) => {
        $crate::setup_internal!($field: $value)
    };
    ($field:ident: $value:expr) => {
        $crate::Setup{ $field: $value, ..Default::default() }
    };
    ($field:ident: $value:expr, $($rest:tt)*) =>  {
        $crate::Setup{ $field: $value, ..$crate::setup_internal!($($rest)*) }
    };
}
