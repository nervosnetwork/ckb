//! Notification service for blockchain events.
//!
//! This crate provides a publish-subscribe notification system for CKB blockchain events,
//! including new blocks and transactions. Components can register to receive
//! notifications about these events asynchronously.
use ckb_app_config::NotifyConfig;
use ckb_async_runtime::Handle;
use ckb_logger::{Level, debug, error, info, trace};
use ckb_stop_handler::{CancellationToken, new_tokio_exit_rx};
use ckb_types::core::{BlockView, tx_pool::Reject};
use ckb_types::packed::Byte32;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::sync::{
    mpsc::{self, Receiver, Sender},
    oneshot,
};
use tokio::time::timeout;

pub use ckb_types::core::tx_pool::PoolTransactionEntry;

/// A log entry containing the message and log level.
#[derive(Clone, Debug)]
pub struct LogEntry {
    /// The log message.
    pub message: String,
    /// The log level.
    pub level: Level,
    /// The log target
    pub target: String,
    /// The date
    pub date: String,
}

/// Asynchronous request sent to the service.
pub struct Request<A, R> {
    /// Oneshot channel for the service to send back the response.
    pub responder: oneshot::Sender<R>,
    /// Request arguments.
    pub arguments: A,
}

impl<A, R> Request<A, R> {
    /// Call the service with the arguments and wait for the response.
    pub async fn call(sender: &Sender<Request<A, R>>, arguments: A) -> Option<R> {
        let (responder, response) = oneshot::channel();
        let _ = sender
            .send(Request {
                responder,
                arguments,
            })
            .await;
        response.await.ok()
    }
}

/// Channel size for signal communication.
pub const SIGNAL_CHANNEL_SIZE: usize = 1;
/// Channel size for registration requests.
pub const REGISTER_CHANNEL_SIZE: usize = 2;
/// Channel size for notification messages.
pub const NOTIFY_CHANNEL_SIZE: usize = 128;

/// Type alias for notification registration sender.
pub type NotifyRegister<M> = Sender<Request<String, Receiver<M>>>;

/// watcher request type alias
pub type NotifyWatcher<M> = Sender<Request<String, watch::Receiver<M>>>;

const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_millis(10_000);

/// Controller for the notification service.
///
/// Provides methods to subscribe to various blockchain events and notify subscribers
/// of new blocks and transactions.
#[derive(Clone)]
pub struct NotifyController {
    new_block_register: NotifyRegister<BlockView>,
    new_block_watcher: NotifyWatcher<Byte32>,
    new_block_notifier: Sender<BlockView>,
    new_transaction_register: NotifyRegister<PoolTransactionEntry>,
    new_transaction_notifier: Sender<PoolTransactionEntry>,
    has_new_transaction_subscribers: Arc<AtomicBool>,
    proposed_transaction_register: NotifyRegister<PoolTransactionEntry>,
    proposed_transaction_notifier: Sender<PoolTransactionEntry>,
    has_proposed_transaction_subscribers: Arc<AtomicBool>,
    reject_transaction_register: NotifyRegister<(PoolTransactionEntry, Reject)>,
    reject_transaction_notifier: Sender<(PoolTransactionEntry, Reject)>,
    has_reject_transaction_subscribers: Arc<AtomicBool>,
    log_register: NotifyRegister<LogEntry>,
    log_notifier: Sender<LogEntry>,
    handle: Handle,
}

/// Background service that manages event subscriptions and notifications.
///
/// Runs asynchronously and dispatches events to registered subscribers.
pub struct NotifyService {
    config: NotifyConfig,
    new_block_subscribers: HashMap<String, Sender<BlockView>>,
    new_block_watchers: HashMap<String, watch::Sender<Byte32>>,
    new_transaction_subscribers: HashMap<String, Sender<PoolTransactionEntry>>,
    has_new_transaction_subscribers: Arc<AtomicBool>,
    proposed_transaction_subscribers: HashMap<String, Sender<PoolTransactionEntry>>,
    has_proposed_transaction_subscribers: Arc<AtomicBool>,
    reject_transaction_subscribers: HashMap<String, Sender<(PoolTransactionEntry, Reject)>>,
    has_reject_transaction_subscribers: Arc<AtomicBool>,
    log_subscribers: HashMap<String, Sender<LogEntry>>,
    script_timeout: Duration,
    handle: Handle,
}

impl NotifyService {
    /// Creates a new notification service with the given configuration and async runtime handle.
    pub fn new(config: NotifyConfig, handle: Handle) -> Self {
        let script_timeout = config
            .script_timeout
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_SCRIPT_TIMEOUT);

        Self {
            config,
            new_block_subscribers: HashMap::default(),
            new_block_watchers: HashMap::default(),
            new_transaction_subscribers: HashMap::default(),
            has_new_transaction_subscribers: Arc::new(AtomicBool::new(false)),
            proposed_transaction_subscribers: HashMap::default(),
            has_proposed_transaction_subscribers: Arc::new(AtomicBool::new(false)),
            reject_transaction_subscribers: HashMap::default(),
            has_reject_transaction_subscribers: Arc::new(AtomicBool::new(false)),
            log_subscribers: HashMap::default(),
            script_timeout,
            handle,
        }
    }

    /// start background tokio spawned task.
    pub fn start(mut self) -> NotifyController {
        let stop_token: CancellationToken = new_tokio_exit_rx();
        let handle = self.handle.clone();
        let has_new_transaction_subscribers = Arc::clone(&self.has_new_transaction_subscribers);
        let has_proposed_transaction_subscribers =
            Arc::clone(&self.has_proposed_transaction_subscribers);
        let has_reject_transaction_subscribers =
            Arc::clone(&self.has_reject_transaction_subscribers);

        let (new_block_register, mut new_block_register_receiver) =
            mpsc::channel(REGISTER_CHANNEL_SIZE);
        let (new_block_watcher, mut new_block_watcher_receiver) =
            mpsc::channel(REGISTER_CHANNEL_SIZE);
        let (new_block_sender, mut new_block_receiver) = mpsc::channel(NOTIFY_CHANNEL_SIZE);

        let (new_transaction_register, mut new_transaction_register_receiver) =
            mpsc::channel(REGISTER_CHANNEL_SIZE);
        let (new_transaction_sender, mut new_transaction_receiver) =
            mpsc::channel(NOTIFY_CHANNEL_SIZE);

        let (proposed_transaction_register, mut proposed_transaction_register_receiver) =
            mpsc::channel(REGISTER_CHANNEL_SIZE);
        let (proposed_transaction_sender, mut proposed_transaction_receiver) =
            mpsc::channel(NOTIFY_CHANNEL_SIZE);

        let (reject_transaction_register, mut reject_transaction_register_receiver) =
            mpsc::channel(REGISTER_CHANNEL_SIZE);
        let (reject_transaction_sender, mut reject_transaction_receiver) =
            mpsc::channel(NOTIFY_CHANNEL_SIZE);

        let (log_register, mut log_register_receiver) = mpsc::channel(REGISTER_CHANNEL_SIZE);
        let (log_sender, mut log_receiver) = mpsc::channel(NOTIFY_CHANNEL_SIZE);

        let stop_token_clone = stop_token;
        handle.spawn(async move {
            loop {
                tokio::select! {
                    Some(msg) = new_block_register_receiver.recv() => { self.handle_register_new_block(msg) },
                    Some(msg) = new_block_watcher_receiver.recv() => { self.handle_watch_new_block(msg) },
                    Some(msg) = new_block_receiver.recv() => { self.handle_notify_new_block(msg) },
                    Some(msg) = new_transaction_register_receiver.recv() => { self.handle_register_new_transaction(msg) },
                    Some(msg) = new_transaction_receiver.recv() => { self.handle_notify_new_transaction(msg) },
                    Some(msg) = proposed_transaction_register_receiver.recv() => { self.handle_register_proposed_transaction(msg) },
                    Some(msg) = proposed_transaction_receiver.recv() => { self.handle_notify_proposed_transaction(msg) },
                    Some(msg) = reject_transaction_register_receiver.recv() => { self.handle_register_reject_transaction(msg) },
                    Some(msg) = reject_transaction_receiver.recv() => { self.handle_notify_reject_transaction(msg) },
                    Some(msg) = log_register_receiver.recv() => { self.handle_register_log(msg) },
                    Some(msg) = log_receiver.recv() => { self.handle_notify_log(msg) },
                    _ = stop_token_clone.cancelled() => {
                        info!("NotifyService received exit signal, exit now");
                        break;
                    }
                    else => break,
                }
            }
        });

        NotifyController {
            new_block_register,
            new_block_watcher,
            new_block_notifier: new_block_sender,
            new_transaction_register,
            new_transaction_notifier: new_transaction_sender,
            has_new_transaction_subscribers,
            proposed_transaction_register,
            proposed_transaction_notifier: proposed_transaction_sender,
            has_proposed_transaction_subscribers,
            reject_transaction_register,
            reject_transaction_notifier: reject_transaction_sender,
            has_reject_transaction_subscribers,
            log_register,
            log_notifier: log_sender,
            handle,
        }
    }

    fn handle_watch_new_block(&mut self, msg: Request<String, watch::Receiver<Byte32>>) {
        let Request {
            responder,
            arguments: name,
        } = msg;
        debug!("Watch new_block {:?}", name);
        let (sender, receiver) = watch::channel(Byte32::zero());
        self.new_block_watchers.insert(name, sender);
        let _ = responder.send(receiver);
    }

    fn handle_register_new_block(&mut self, msg: Request<String, Receiver<BlockView>>) {
        let Request {
            responder,
            arguments: name,
        } = msg;
        debug!("Register new_block {:?}", name);
        let (sender, receiver) = mpsc::channel(NOTIFY_CHANNEL_SIZE);
        self.new_block_subscribers.insert(name, sender);
        let _ = responder.send(receiver);
    }

    fn handle_notify_new_block(&self, block: BlockView) {
        trace!("New block event {:?}", block);
        let block_hash = block.hash();
        // notify all subscribers
        for subscriber in self.new_block_subscribers.values() {
            let block = block.clone();
            let subscriber = subscriber.clone();
            self.handle.spawn(async move {
                if let Err(e) = subscriber.send(block).await {
                    error!("Failed to notify new block, error: {}", e);
                }
            });
        }

        // notify all watchers
        for watcher in self.new_block_watchers.values() {
            if let Err(e) = watcher.send(block_hash.clone()) {
                error!("Failed to notify new block watcher, error: {}", e);
            }
        }

        // notify script
        if let Some(script) = self.config.new_block_notify_script.clone() {
            let script_timeout = self.script_timeout;
            self.handle.spawn(async move {
                let args = [format!("{block_hash:#x}")];
                match timeout(script_timeout, Command::new(&script).args(&args).status()).await {
                    Ok(ret) => match ret {
                        Ok(status) => debug!("The new_block_notify script exited with: {status}"),
                        Err(e) => error!(
                            "Failed to run new_block_notify_script: {} {:?}, error: {}",
                            script, args[0], e
                        ),
                    },
                    Err(_) => ckb_logger::warn!("new_block_notify_script {script} timed out"),
                }
            });
        }
    }

    fn handle_register_new_transaction(
        &mut self,
        msg: Request<String, Receiver<PoolTransactionEntry>>,
    ) {
        let Request {
            responder,
            arguments: name,
        } = msg;
        debug!("Register new_transaction {:?}", name);
        let (sender, receiver) = mpsc::channel(NOTIFY_CHANNEL_SIZE);
        self.new_transaction_subscribers.insert(name, sender);
        self.has_new_transaction_subscribers
            .store(true, Ordering::Release);
        let _ = responder.send(receiver);
    }

    fn handle_notify_new_transaction(&self, tx_entry: PoolTransactionEntry) {
        trace!("New tx event {:?}", tx_entry);
        for subscriber in self.new_transaction_subscribers.values() {
            try_notify_transaction(subscriber, tx_entry.clone(), "subscriber");
        }
    }

    fn handle_register_proposed_transaction(
        &mut self,
        msg: Request<String, Receiver<PoolTransactionEntry>>,
    ) {
        let Request {
            responder,
            arguments: name,
        } = msg;
        debug!("Register proposed_transaction {:?}", name);
        let (sender, receiver) = mpsc::channel(NOTIFY_CHANNEL_SIZE);
        self.proposed_transaction_subscribers.insert(name, sender);
        self.has_proposed_transaction_subscribers
            .store(true, Ordering::Release);
        let _ = responder.send(receiver);
    }

    fn handle_notify_proposed_transaction(&self, tx_entry: PoolTransactionEntry) {
        trace!("Proposed tx event {:?}", tx_entry);
        for subscriber in self.proposed_transaction_subscribers.values() {
            try_notify_transaction(subscriber, tx_entry.clone(), "subscriber");
        }
    }

    fn handle_register_reject_transaction(
        &mut self,
        msg: Request<String, Receiver<(PoolTransactionEntry, Reject)>>,
    ) {
        let Request {
            responder,
            arguments: name,
        } = msg;
        debug!("Register reject_transaction {:?}", name);
        let (sender, receiver) = mpsc::channel(NOTIFY_CHANNEL_SIZE);
        self.reject_transaction_subscribers.insert(name, sender);
        self.has_reject_transaction_subscribers
            .store(true, Ordering::Release);
        let _ = responder.send(receiver);
    }

    fn handle_notify_reject_transaction(&self, tx_entry: (PoolTransactionEntry, Reject)) {
        trace!("Tx reject event {:?}", tx_entry);
        for subscriber in self.reject_transaction_subscribers.values() {
            try_notify_transaction(subscriber, tx_entry.clone(), "subscriber");
        }
    }

    fn handle_register_log(&mut self, msg: Request<String, Receiver<LogEntry>>) {
        let Request {
            responder,
            arguments: name,
        } = msg;
        debug!("Register log {:?}", name);
        let (sender, receiver) = mpsc::channel(NOTIFY_CHANNEL_SIZE);
        self.log_subscribers.insert(name, sender);
        let _ = responder.send(receiver);
    }

    fn handle_notify_log(&self, log_entry: LogEntry) {
        for subscriber in self.log_subscribers.values() {
            let log_entry = log_entry.clone();
            let subscriber = subscriber.clone();
            // Ignore failures
            subscriber.try_send(log_entry).ok();
        }
    }
}

impl NotifyController {
    /// Subscribes to new block notifications with the given name.
    ///
    /// Returns a receiver channel that will receive new block events.
    pub async fn subscribe_new_block<S: ToString>(&self, name: S) -> Receiver<BlockView> {
        Request::call(&self.new_block_register, name.to_string())
            .await
            .expect("Subscribe new block should be OK")
    }

    /// watch new block notify
    pub async fn watch_new_block<S: ToString>(&self, name: S) -> watch::Receiver<Byte32> {
        Request::call(&self.new_block_watcher, name.to_string())
            .await
            .expect("Watch new block should be OK")
    }

    /// Notifies all subscribers of a new block.
    pub fn notify_new_block(&self, block: BlockView) {
        let new_block_notifier = self.new_block_notifier.clone();
        self.handle.spawn(async move {
            if let Err(e) = new_block_notifier.send(block).await {
                error!("notify_new_block channel is closed: {}", e);
            }
        });
    }

    /// Subscribes to new transaction notifications with the given name.
    ///
    /// Returns a receiver channel that will receive new transaction events from the transaction pool.
    pub async fn subscribe_new_transaction<S: ToString>(
        &self,
        name: S,
    ) -> Receiver<PoolTransactionEntry> {
        Request::call(&self.new_transaction_register, name.to_string())
            .await
            .expect("Subscribe new transaction should be OK")
    }

    /// Returns `true` once at least one subscriber has registered for new
    /// transaction notifications.
    pub fn has_new_transaction_subscribers(&self) -> bool {
        self.has_new_transaction_subscribers.load(Ordering::Acquire)
    }

    /// Notifies all subscribers of a new transaction in the transaction pool.
    ///
    /// Best effort: omit the event if the service or subscriber channel is full
    /// or closed. Delivery never creates a task waiting for channel space.
    pub fn notify_new_transaction(&self, tx_entry: PoolTransactionEntry) {
        try_notify_transaction(&self.new_transaction_notifier, tx_entry, "service");
    }

    /// Subscribes to proposed transaction notifications with the given name.
    ///
    /// Returns a receiver channel that will receive proposed transaction events.
    pub async fn subscribe_proposed_transaction<S: ToString>(
        &self,
        name: S,
    ) -> Receiver<PoolTransactionEntry> {
        Request::call(&self.proposed_transaction_register, name.to_string())
            .await
            .expect("Subscribe proposed transaction should be OK")
    }

    /// Returns `true` once at least one subscriber has registered for proposed
    /// transaction notifications.
    pub fn has_proposed_transaction_subscribers(&self) -> bool {
        self.has_proposed_transaction_subscribers
            .load(Ordering::Acquire)
    }

    /// Notifies all subscribers of a proposed transaction.
    ///
    /// Best effort: omit the event if the service or subscriber channel is full
    /// or closed. Delivery never creates a task waiting for channel space.
    pub fn notify_proposed_transaction(&self, tx_entry: PoolTransactionEntry) {
        try_notify_transaction(&self.proposed_transaction_notifier, tx_entry, "service");
    }

    /// Subscribes to rejected transaction notifications with the given name.
    ///
    /// Returns a receiver channel that will receive rejected transaction events.
    pub async fn subscribe_reject_transaction<S: ToString>(
        &self,
        name: S,
    ) -> Receiver<(PoolTransactionEntry, Reject)> {
        Request::call(&self.reject_transaction_register, name.to_string())
            .await
            .expect("Subscribe rejected transaction should be OK")
    }

    /// Returns `true` once at least one subscriber has registered for rejected
    /// transaction notifications.
    pub fn has_reject_transaction_subscribers(&self) -> bool {
        self.has_reject_transaction_subscribers
            .load(Ordering::Acquire)
    }

    /// Notifies all subscribers of a rejected transaction.
    ///
    /// Best effort: omit the event if the service or subscriber channel is full
    /// or closed. Delivery never creates a task waiting for channel space.
    pub fn notify_reject_transaction(&self, tx_entry: PoolTransactionEntry, reject: Reject) {
        try_notify_transaction(
            &self.reject_transaction_notifier,
            (tx_entry, reject),
            "service",
        );
    }

    /// Subscribes to log notifications with the given name.
    ///
    /// Returns a receiver channel that will receive log events.
    pub async fn subscribe_log<S: ToString>(&self, name: S) -> Receiver<LogEntry> {
        Request::call(&self.log_register, name.to_string())
            .await
            .expect("Subscribe log should be OK")
    }

    /// Notifies all subscribers of a log entry.
    pub fn notify_log(&self, log_entry: LogEntry) {
        let log_notifier = self.log_notifier.clone();
        // Ignore failures
        log_notifier.try_send(log_entry).ok();
    }
}

// One nonblocking handoff policy at both transaction notification boundaries.
// A failed send owns the payload until this call returns; no deferred task or
// retry retains it after a full or closed channel refuses it.
fn try_notify_transaction<T>(sender: &Sender<T>, notification: T, boundary: &'static str) {
    if let Err(error) = sender.try_send(notification) {
        if let Some(metrics) = ckb_metrics::handle() {
            let reason = match &error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => "full",
                tokio::sync::mpsc::error::TrySendError::Closed(_) => "closed",
            };
            metrics
                .ckb_notify_transaction_dropped
                .with_label_values(&[boundary, reason])
                .inc();
        }
        debug!("Transaction notification omitted: {}", error);
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;
