//! Test and `feature = "internal"` store verification-observer helpers.

use super::Store;
use ckb_types::packed::Byte32;

impl Store {
    pub(crate) fn verify_observer_task(&self, hash: &Byte32) -> Option<Box<dyn FnOnce() + Send>> {
        let hook = self.verify_observer.lock().clone()?;
        let hash = hash.clone();
        Some(Box::new(move || hook(&hash)))
    }

    pub(crate) fn run_verify_observer(&self, hash: &Byte32) {
        let hook = self.verify_observer.lock().clone();
        if let Some(hook) = hook {
            hook(hash);
        }
    }
}
