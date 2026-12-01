use std::collections::BinaryHeap;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::Error;
use collab::core::origin::{CollabClient, CollabOrigin};
use collab::lock::Mutex;
use futures_util::SinkExt;
use tokio::sync::{broadcast, watch, Notify};
use tokio::time::{interval, sleep};
use tracing::{error, trace, warn};

use crate::collab_sync::collab_stream::SeqNumCounter;
use crate::collab_sync::{MissUpdateReason, SinkConfig, SyncError, SyncObject};
use client_api_entity::CollabType;
use collab_rt_entity::{AckCode, ClientCollabMessage, MsgId, ServerCollabMessage, SinkMessage};

pub struct CollabSink<Sink> {
  uid: i64,
  config: SinkConfig,
  object: SyncObject,
  /// The [Sink] is used to send the messages to the remote. It might be a websocket sink or
  /// other sink that implements the [SinkExt] trait.
  sender: Arc<Mutex<Sink>>,
  /// The [SinkQueue] is used to queue the messages that are waiting to be sent to the
  /// remote. It will merge the messages if possible.
  message_queue: Arc<parking_lot::Mutex<SinkQueue<ClientCollabMessage>>>,
  sending_messages: Arc<parking_lot::Mutex<HashSet<MsgId>>>,
  /// The [watch::Sender] is used to notify the [CollabSinkRunner] to process the pending messages.
  /// Sending `false` will stop the [CollabSinkRunner].
  notifier: Arc<watch::Sender<SinkSignal>>,
  sync_state_tx: broadcast::Sender<CollabSyncState>,
  state: Arc<CollabSinkState>,
  /// 最近一次本地更新入队的时刻，用于「编辑静默」判定。
  last_queued_at: Arc<parking_lot::Mutex<Instant>>,
  /// 当前这批待发消息中，最早一条的入队时刻；队列清空后复位为 `None`。
  /// 用于 [`SinkConfig::max_hold`] 的强制上推判定。
  first_pending_at: Arc<parking_lot::Mutex<Option<Instant>>>,
  force_notify: Arc<Notify>,
}

#[derive(Clone)]
pub struct SyncTrigger {
  notifier: Weak<watch::Sender<SinkSignal>>,
  message_queue: Weak<parking_lot::Mutex<SinkQueue<ClientCollabMessage>>>,
  force_notify: Weak<Notify>,
}

impl SyncTrigger {
  pub fn flush(&self) -> bool {
    let (Some(notifier), Some(force_notify)) =
      (self.notifier.upgrade(), self.force_notify.upgrade())
    else {
      return false;
    };
    force_notify.notify_one();
    notifier.send(SinkSignal::Proceed).is_ok()
  }

  pub fn is_finished(&self) -> bool {
    self.message_queue.upgrade().is_none_or(|queue| {
      !queue
        .lock()
        .iter()
        .any(|item| !item.message().is_ping_sync())
    })
  }
}

impl<Sink> Drop for CollabSink<Sink> {
  fn drop(&mut self) {
    if cfg!(feature = "sync_verbose_log") {
      trace!("Drop CollabSink {}", self.object.object_id);
    }

    //
    let _ = self.notifier.send(SinkSignal::Stop);
  }
}

impl<E, Sink> CollabSink<Sink>
where
  E: Into<anyhow::Error> + Send + Sync + 'static,
  Sink: SinkExt<Vec<ClientCollabMessage>, Error = E> + Send + Sync + Unpin + 'static,
{
  pub fn new(
    uid: i64,
    object: SyncObject,
    sink: Sink,
    notifier: watch::Sender<SinkSignal>,
    sync_state_tx: broadcast::Sender<CollabSyncState>,
    config: SinkConfig,
  ) -> Self {
    let notifier = Arc::new(notifier);
    let sender = Arc::new(Mutex::from(sink));
    let message_queue = Arc::new(parking_lot::Mutex::new(SinkQueue::new()));
    let sending_messages = Arc::new(parking_lot::Mutex::new(HashSet::new()));
    let state = Arc::new(CollabSinkState::new());
    let send_timeout = config.send_timeout;
    let mut interval = interval(send_timeout);
    let weak_sending_messages = Arc::downgrade(&sending_messages);

    let _weak_notifier = Arc::downgrade(&notifier);
    let _origin = CollabOrigin::Client(CollabClient {
      uid,
      device_id: object.device_id.clone(),
    });

    let cloned_state = state.clone();
    let weak_notifier = Arc::downgrade(&notifier);
    tokio::spawn(async move {
      // Initial delay to make sure the first tick waits for the configured ACK timeout.
      sleep(send_timeout).await;
      loop {
        interval.tick().await;
        match weak_notifier.upgrade() {
          Some(notifier) => {
            if cloned_state.pause_sync.load(Ordering::SeqCst) {
              continue;
            }

            // Removing the flying messages allows for the re-sending of the top k messages in the message queue.
            if let Some(sending_messages) = weak_sending_messages.upgrade() {
              // Remove all in-flight messages after the ACK timeout so they can be retried.
              if cloned_state
                .latest_sync
                .is_time_for_next_sync(send_timeout)
                .await
              {
                sending_messages.lock().clear();
              }
            }

            if notifier.send(SinkSignal::Proceed).is_err() {
              break;
            }
          },
          None => break,
        }
      }
    });

    Self {
      uid,
      object,
      sender,
      message_queue,
      notifier,
      sync_state_tx,
      config,
      sending_messages,
      state,
      last_queued_at: Arc::new(parking_lot::Mutex::new(Instant::now())),
      first_pending_at: Arc::new(parking_lot::Mutex::new(None)),
      force_notify: Arc::new(Notify::new()),
    }
  }

  /// 距离可以推送还需等待多久。
  ///
  /// 返回 `None` 表示现在就可以推：要么未启用静默推送，要么本地已静默满
  /// [`SinkConfig::idle_flush`]，要么已 hold 满 [`SinkConfig::max_hold`]。
  /// 返回 `Some(d)` 表示还需再等 `d`（取「距静默达标」与「距触顶」的较小值，
  /// 保证两个条件谁先满足就谁生效）。
  fn remaining_idle_wait(&self) -> Option<Duration> {
    let idle = self.config.idle_flush?;
    let now = Instant::now();

    let since_last_edit = now.saturating_duration_since(*self.last_queued_at.lock());
    if since_last_edit >= idle {
      return None;
    }

    let held = self
      .first_pending_at
      .lock()
      .map(|t| now.saturating_duration_since(t))
      .unwrap_or_default();
    if held >= self.config.max_hold {
      return None;
    }

    let by_idle = idle - since_last_edit;
    let by_cap = self.config.max_hold - held;
    Some(by_idle.min(by_cap))
  }

  /// Put the message into the queue and notify the sink to process the next message.
  /// After the [Msg] was pushed into the [SinkQueue]. The queue will pop the next msg base on
  /// its priority. And the message priority is determined by the [Msg] that implement the [Ord] and
  /// [PartialOrd] trait. Check out the [CollabMessage] for more details.
  ///
  pub fn queue_msg(&self, f: impl FnOnce(MsgId) -> ClientCollabMessage) {
    let mut msg_queue = self.message_queue.lock();
    let msg_id = self.state.id_counter.next();
    let new_msg = f(msg_id);
    if new_msg.is_ping_sync() {
      if self.state.pause_sync.load(Ordering::SeqCst)
        || msg_queue.iter().any(|item| item.message().is_ping_sync())
      {
        return;
      }
      msg_queue.push_msg(msg_id, new_msg);
      let _ = self.notifier.send(SinkSignal::Proceed);
      return;
    }
    if !new_msg.is_awareness_sync() {
      let _ = self.sync_state_tx.send(CollabSyncState::Syncing);
    }
    msg_queue.push_msg(msg_id, new_msg);
    drop(msg_queue);
    self.merge();

    // 记录编辑时刻：每来一条本地更新都把静默窗口往后推，
    // 同时记下这批待发消息中最早一条的入队时刻（用于 max_hold 触顶）。
    let now = Instant::now();
    *self.last_queued_at.lock() = now;
    {
      let mut first = self.first_pending_at.lock();
      if first.is_none() {
        *first = Some(now);
      }
    }

    if self.state.pause_sync.load(Ordering::SeqCst) {
      return;
    }

    // Use a short batching window so adjacent CRDT transactions can be merged before sending.
    let _ = self
      .notifier
      .send(SinkSignal::ProcessAfter(self.config.send_delay));
  }

  /// Prioritize the new handshake. Keep unacknowledged document edits for replay,
  /// including when the peer still uses the old state-vector-only handshake.
  pub fn queue_init_sync(&self, f: impl FnOnce(MsgId) -> ClientCollabMessage) {
    let mut sending = self.sending_messages.lock();
    let mut msg_queue = self.message_queue.lock();
    let _ = self.sync_state_tx.send(CollabSyncState::Syncing);
    sending.clear();
    msg_queue.retain(|item| {
      self.object.collab_type == CollabType::Document && item.message().is_update_sync()
    });
    let msg_id = self.state.id_counter.next();
    let init_sync = f(msg_id);
    msg_queue.push_msg(msg_id, init_sync);
    self.state.did_queue_int_sync.store(true, Ordering::SeqCst);
    let _ = self.notifier.send(SinkSignal::Proceed);
  }

  pub fn did_queue_init_sync(&self) -> bool {
    self.state.did_queue_int_sync.load(Ordering::SeqCst)
  }

  /// Returns bool value to indicate whether the init sync message should be queued.
  /// The init sync message should be queued if the message queue is empty or the first message
  /// is not the init sync message.
  pub fn should_queue_init_sync(&self) -> bool {
    let msg_queue = self.message_queue.lock();
    if let Some(msg) = msg_queue.peek() {
      if msg.message().is_client_init_sync() {
        return false;
      }
    }
    true
  }

  pub fn clear(&self) {
    self.message_queue.lock().clear();
    self.sending_messages.lock().clear();
  }

  pub(crate) fn handle_missing_update_ack(&self, server_vector: &[u8]) -> SyncError {
    if self.object.collab_type == CollabType::Document {
      // Restart the two-way handshake. A negative ACK does not confirm any deletes.
      return SyncError::CannotApplyUpdate;
    }
    self.clear();
    SyncError::MissUpdates {
      state_vector_v1: Some(server_vector.to_vec()),
      reason: MissUpdateReason::ServerMissUpdates,
    }
  }

  pub fn pause(&self) {
    if cfg!(feature = "sync_verbose_log") {
      trace!("{}:{} pause", self.uid, self.object.object_id);
    }

    self.state.pause_sync.store(true, Ordering::SeqCst);
  }

  pub fn resume(&self) {
    if cfg!(feature = "sync_verbose_log") {
      trace!("{}:{} resume", self.uid, self.object.object_id);
    }

    self.state.pause_sync.store(false, Ordering::SeqCst);
  }

  pub fn sync_trigger(&self) -> SyncTrigger {
    SyncTrigger {
      notifier: Arc::downgrade(&self.notifier),
      message_queue: Arc::downgrade(&self.message_queue),
      force_notify: Arc::downgrade(&self.force_notify),
    }
  }

  pub(crate) fn awaiting_ack(&self, msg_id: MsgId) -> bool {
    self.sending_messages.lock().contains(&msg_id)
  }

  /// Notify the sink to process the next message and mark the current message as done.
  /// Returns bool value to indicate whether the message is valid.
  pub async fn validate_response(
    &self,
    msg_id: MsgId,
    server_message: &ServerCollabMessage,
    seq_num_counter: &Arc<SeqNumCounter>,
  ) -> Result<bool, SyncError> {
    let mut sending = self.sending_messages.lock();
    if !sending.remove(&msg_id) {
      return Ok(false);
    }
    let mut queue = self.message_queue.lock();
    // The heap is priority ordered. An ACK may refer to any in-flight item.
    let mut acknowledged = None;
    queue.retain(|item| {
      if item.msg_id() == msg_id {
        acknowledged = Some(item.message().clone());
        false
      } else {
        true
      }
    });
    let Some(message) = acknowledged else {
      return Ok(false);
    };
    if let ServerCollabMessage::ClientAck(ack) = server_message {
      let document = self.object.collab_type == CollabType::Document;
      let Some(seq) = ack.get_seq_num() else {
        if document
          && ack.get_code() == AckCode::PermissionDenied
          && (message.is_update_sync() || message.is_server_init_sync())
        {
          self.state.write_denied.store(true, Ordering::SeqCst);
        }
        return Ok(true);
      };
      if document {
        if message.is_server_init_sync() {
          self.state.write_denied.store(false, Ordering::SeqCst);
        }
        if message.is_client_init_sync() && !ack.payload.is_empty() {
          seq_num_counter.store_broadcast_seq_num(seq);
        } else if message.is_ping_sync() {
          seq_num_counter.check_document_sequence(seq)?;
        }
      } else {
        seq_num_counter.store_ack_seq_num(seq);
        seq_num_counter.check_ack_broadcast_contiguous(&self.object.object_id)?;
      }
    }

    let tracks_sync = |msg: &ClientCollabMessage| !msg.is_ping_sync() && !msg.is_awareness_sync();
    if tracks_sync(&message)
      && !queue.iter().any(|item| tracks_sync(item.message()))
      && !self.state.write_denied.load(Ordering::SeqCst)
    {
      let _ = self.sync_state_tx.send(CollabSyncState::Finished);
    }
    Ok(true)
  }

  async fn process_next_msg(&self) {
    let is_empty_queue = self
      .message_queue
      .try_lock()
      .map(|q| q.is_empty())
      .unwrap_or(true);
    if is_empty_queue {
      return;
    }

    let items = {
      let (mut msg_queue, mut sending_messages) = match (
        self.message_queue.try_lock(),
        self.sending_messages.try_lock(),
      ) {
        (Some(msg_queue), Some(sending_messages)) => (msg_queue, sending_messages),
        _ => {
          warn!(
            "{}: failed to acquire the lock of the sink, retry later",
            self.object.object_id
          );
          retry_later(Arc::downgrade(&self.notifier));
          return;
        },
      };
      let batch = get_next_batch_item(&self.state, &mut sending_messages, &mut msg_queue);
      // 队列取空即复位 max_hold 计时起点，否则下一批会带着上一批的 hold 时长，
      // 一入队就判定触顶，静默推送形同虚设。
      if msg_queue.is_empty() {
        *self.first_pending_at.lock() = None;
      }
      batch
    };
    self.send_immediately(items).await;
  }

  async fn send_immediately(&self, items: Vec<QueueItem<ClientCollabMessage>>) {
    if items.is_empty() {
      return;
    }

    let message_ids = items.iter().map(|item| item.msg_id()).collect::<Vec<_>>();
    let messages = items
      .into_iter()
      .map(|item| item.into_message())
      .collect::<Vec<_>>();
    match self.sender.try_lock() {
      Ok(mut sender) => {
        self.state.latest_sync.update_timestamp().await;
        match sender.send(messages).await {
          Ok(_) => {
            if cfg!(feature = "sync_verbose_log") {
              trace!(
                "🔥client sending {} messages {:?}",
                self.object.object_id,
                message_ids
              );
            }
          },
          Err(err) => {
            error!("Failed to send error: {:?}", err.into());
            self
              .sending_messages
              .lock()
              .retain(|id| !message_ids.contains(id));
          },
        }
      },
      Err(_) => {
        warn!("failed to acquire the lock of the sink, retry later");
        self
          .sending_messages
          .lock()
          .retain(|id| !message_ids.contains(id));
        retry_later(Arc::downgrade(&self.notifier));
      },
    }
  }

  fn merge(&self) {
    if let (Some(sending_messages), Some(mut msg_queue)) = (
      self.sending_messages.try_lock(),
      self.message_queue.try_lock(),
    ) {
      let mut items: Vec<QueueItem<ClientCollabMessage>> = Vec::with_capacity(msg_queue.len());
      let mut merged_ids = HashMap::new();
      while let Some(next) = msg_queue.pop() {
        // If the message is in the flying messages, it means the message is sending to the remote.
        // So don't merge the message.
        if sending_messages.contains(&next.msg_id()) {
          items.push(next);
          continue;
        }

        // Try to merge the next message with the last message. Only merge when:
        // 1. The last message is not in the flying messages.
        // 2. The last message can be merged and the next message can be merged.
        // 3. The last message's payload size is less than the maximum payload size.
        if let Some(last) = items.last_mut() {
          let can_merge = !sending_messages.contains(&last.msg_id())
            && last.message().payload_size() < self.config.maximum_payload_size
            && last.mergeable()
            && next.mergeable()
            && matches!(
              last.merge(&next, &self.config.maximum_payload_size),
              Ok(true)
            );
          if can_merge {
            merged_ids
              .entry(last.msg_id())
              .or_insert(vec![])
              .push(next.msg_id());

            // If the last message is merged with the next message, don't push the next message
            continue;
          }
        }
        items.push(next);
      }

      if cfg!(feature = "sync_verbose_log") {
        for (msg_id, merged_ids) in merged_ids {
          trace!(
            "{}: merged {:?} messages into: {:?}",
            self.object.object_id,
            merged_ids,
            msg_id
          );
        }
      }
      msg_queue.extend(items);
    }
  }

  /// Notify the sink to process the next message.
  pub(crate) fn notify_next(&self) {
    let _ = self.notifier.send(SinkSignal::Proceed);
  }
}

fn get_next_batch_item(
  state: &Arc<CollabSinkState>,
  sending_messages: &mut HashSet<MsgId>,
  msg_queue: &mut SinkQueue<ClientCollabMessage>,
) -> Vec<QueueItem<ClientCollabMessage>> {
  let mut next_sending_items = vec![];
  let mut requeue_items = vec![];

  while let Some(item) = msg_queue.pop() {
    // If we've already selected 20 items for sending, or if the current message
    // is already being sent (exists in sending_messages), we requeue the current item
    // and break out of the loop to prevent sending too many messages at once or
    // sending the same message twice.
    if next_sending_items.len() >= 20 || sending_messages.contains(&item.msg_id()) {
      requeue_items.push(item);
      break;
    }

    // Check if the current item is an initial synchronization message.
    let is_init_sync = item.message().is_client_init_sync();

    // Determine if the message should be sent. Messages are sent if the initial sync
    // has already been queued (did_queue_int_sync is true) or if it's an initial sync message.
    // This ensures that initial sync messages are prioritized and that other messages
    // are only sent after the initial sync has been queued.
    if state.did_queue_int_sync.load(Ordering::SeqCst) || is_init_sync {
      next_sending_items.push(item.clone());
      requeue_items.push(item);
      // If the current item is an initial sync message, we've prioritized it for sending,
      // so break the loop to handle its sending immediately.
      if is_init_sync {
        break;
      }
    } else {
      // If the current message does not meet the conditions for immediate sending
      // (e.g., initial sync hasn't been queued yet and this isn't an initial sync message),
      // we requeue it to attempt sending later.
      requeue_items.push(item);
    }
  }

  msg_queue.extend(requeue_items);
  let message_ids = next_sending_items
    .iter()
    .map(|item| item.msg_id())
    .collect::<Vec<_>>();
  sending_messages.extend(message_ids);
  next_sending_items
}

fn retry_later(weak_notifier: Weak<watch::Sender<SinkSignal>>) {
  if let Some(notifier) = weak_notifier.upgrade() {
    let _ = notifier.send(SinkSignal::ProcessAfter(Duration::from_millis(200)));
  }
}

pub struct CollabSinkRunner;

impl CollabSinkRunner {
  /// The runner will stop if the [CollabSink] was dropped or the notifier was closed.
  pub async fn run<E, Sink>(
    weak_sink: Weak<CollabSink<Sink>>,
    mut notifier: watch::Receiver<SinkSignal>,
  ) where
    E: Into<anyhow::Error> + Send + Sync + 'static,
    Sink: SinkExt<Vec<ClientCollabMessage>, Error = E> + Send + Sync + Unpin + 'static,
  {
    loop {
      // stops the runner if the notifier was closed.
      if notifier.changed().await.is_err() {
        break;
      }
      if let Some(sync_sink) = weak_sink.upgrade() {
        let value = notifier.borrow().clone();
        match value {
          SinkSignal::Stop => break,
          SinkSignal::Proceed => {
            sync_sink.process_next_msg().await;
          },
          SinkSignal::ProcessAfter(delay) => {
            tokio::select! {
              _ = sleep(delay) => {},
              _ = sync_sink.force_notify.notified() => {},
            }
            // 私有空间内容：等到本地停止编辑（静默满 idle_flush）再推，
            // 或自首条待发消息入队起已 hold 满 max_hold 时强制推。
            // 未启用时 remaining_idle_wait 恒为 None，行为与原先完全一致。
            while let Some(wait) = sync_sink.remaining_idle_wait() {
              tokio::select! {
                _ = sleep(wait) => {},
                _ = sync_sink.force_notify.notified() => break,
              }
            }
            sync_sink.process_next_msg().await;
          },
        }
      } else {
        break;
      }
    }
  }
}

pub trait MsgIdCounter: Send + Sync + 'static {
  /// Get the next message id. The message id should be unique.
  fn next(&self) -> MsgId;
}

#[derive(Debug, Default)]
pub struct DefaultMsgIdCounter(Arc<AtomicU64>);

impl DefaultMsgIdCounter {
  pub fn new() -> Self {
    Self::default()
  }
  pub(crate) fn next(&self) -> MsgId {
    self.0.fetch_add(1, Ordering::SeqCst)
  }
}

pub(crate) struct SyncTimestamp {
  last_sync: Mutex<Instant>,
}

impl SyncTimestamp {
  fn new() -> Self {
    let now = Instant::now();
    SyncTimestamp {
      last_sync: Mutex::from(now.checked_sub(Duration::from_secs(60)).unwrap_or(now)),
    }
  }

  /// Indicate the duration is passed since the last sync. The last sync timestamp will be updated
  /// after sending a new message
  pub async fn is_time_for_next_sync(&self, duration: Duration) -> bool {
    Instant::now().duration_since(*self.last_sync.lock().await) > duration
  }

  async fn update_timestamp(&self) {
    let mut last_sync_locked = self.last_sync.lock().await;
    *last_sync_locked = Instant::now();
  }
}

pub(crate) struct CollabSinkState {
  pub(crate) latest_sync: SyncTimestamp,
  pub(crate) pause_sync: AtomicBool,
  write_denied: AtomicBool,
  pub(crate) id_counter: DefaultMsgIdCounter,
  pub(crate) did_queue_int_sync: AtomicBool,
}

impl CollabSinkState {
  fn new() -> Self {
    let msg_id_counter = DefaultMsgIdCounter::new();
    CollabSinkState {
      latest_sync: SyncTimestamp::new(),
      pause_sync: AtomicBool::new(false),
      write_denied: AtomicBool::new(false),
      id_counter: msg_id_counter,
      did_queue_int_sync: Default::default(),
    }
  }
}

#[derive(Clone, Debug)]
pub enum CollabSyncState {
  /// The sink is syncing the messages to the remote.
  Syncing,
  /// All the messages are synced to the remote.
  Finished,
}

impl CollabSyncState {
  pub fn is_syncing(&self) -> bool {
    matches!(self, CollabSyncState::Syncing)
  }
}

#[derive(Clone)]
pub enum SinkSignal {
  Stop,
  Proceed,
  ProcessAfter(Duration),
}

#[cfg(test)]
mod sync_trigger_tests {
  use super::*;

  #[tokio::test]
  async fn document_recovery_keeps_delete_until_its_ack() {
    use crate::yrs::updates::encoder::Encode;
    use crate::yrs::{Doc, ReadTxn, Text, Transact};
    use collab_rt_entity::{CollabAck, InitSync, UpdateSync};
    use collab_rt_protocol::{Message, SyncMessage};
    use uuid::Uuid;

    let object = SyncObject::new(Uuid::new_v4(), Uuid::new_v4(), CollabType::Document, "A");
    let (events, mut state) = broadcast::channel(32);
    let (wake, _rx) = watch::channel(SinkSignal::Stop);
    let (sender, _out) = futures::channel::mpsc::unbounded::<Vec<ClientCollabMessage>>();
    let sink = CollabSink::new(
      1,
      object.clone(),
      sender,
      wake,
      events,
      SinkConfig::default(),
    );
    let doc = Doc::new();
    let text = doc.get_or_insert_text("text");
    text.push(&mut doc.transact_mut(), "abc");
    let sv = doc.transact().state_vector();
    text.remove_range(&mut doc.transact_mut(), 1, 1);
    let delete = Message::Sync(SyncMessage::Update(doc.transact().encode_diff_v1(&sv))).encode_v1();
    let origin = CollabOrigin::Server;
    let update = |id, payload| {
      ClientCollabMessage::new_update_sync(UpdateSync::new(
        origin.clone(),
        object.object_id.to_string(),
        payload,
        id,
      ))
    };
    // An old periodic SyncStep1 and a deletion cannot merge, even though both
    // travel inside ClientUpdateSync envelopes.
    sink.queue_msg(|id| update(id, Message::Sync(SyncMessage::SyncStep1(sv)).encode_v1()));
    sink.queue_msg(|id| update(id, delete));
    assert_eq!(sink.message_queue.lock().len(), 2);
    sink.queue_init_sync(|id| {
      ClientCollabMessage::new_init_sync(InitSync::new(
        origin.clone(),
        object.object_id.to_string(),
        object.collab_type,
        object.workspace_id.to_string(),
        id,
        vec![],
      ))
    });
    assert_eq!(sink.message_queue.lock().len(), 3);
    sink.process_next_msg().await;
    let seq = Arc::new(SeqNumCounter::default());
    let ack = |id| {
      ServerCollabMessage::ClientAck(CollabAck::new(
        origin.clone(),
        object.object_id.to_string(),
        id,
        0,
      ))
    };
    assert!(sink.validate_response(2, &ack(2), &seq).await.unwrap());
    sink.process_next_msg().await;
    assert!(matches!(
      sink.handle_missing_update_ack(&[]),
      SyncError::CannotApplyUpdate
    ));
    assert!(sink.awaiting_ack(1));
    assert_eq!(sink.message_queue.lock().len(), 2);
    assert!(sink.validate_response(0, &ack(0), &seq).await.unwrap());
    while let Ok(event) = state.try_recv() {
      assert!(
        event.is_syncing(),
        "init and heartbeat ACKs cannot confirm the delete"
      );
    }
    assert!(sink.validate_response(1, &ack(1), &seq).await.unwrap());
    assert!(matches!(state.try_recv(), Ok(CollabSyncState::Finished)));
    assert!(
      seq.check_document_sequence(1).is_err(),
      "lost final broadcast after sequence zero"
    );
    seq.store_broadcast_seq_num(1);
    assert!(seq.check_document_sequence(1).is_ok());
  }

  #[tokio::test]
  async fn flush_wakes_a_live_sink_and_ignores_a_dropped_sink() {
    let (notifier, mut receiver) = watch::channel(SinkSignal::Stop);
    let notifier = Arc::new(notifier);
    let message_queue = Arc::new(parking_lot::Mutex::new(SinkQueue::new()));
    let force_notify = Arc::new(Notify::new());
    let trigger = SyncTrigger {
      notifier: Arc::downgrade(&notifier),
      message_queue: Arc::downgrade(&message_queue),
      force_notify: Arc::downgrade(&force_notify),
    };

    assert!(trigger.is_finished());
    assert!(trigger.flush());
    receiver.changed().await.unwrap();

    drop(notifier);
    assert!(!trigger.flush());
  }
}

pub(crate) struct SinkQueue<Msg> {
  queue: BinaryHeap<QueueItem<Msg>>,
}

impl<Msg> SinkQueue<Msg>
where
  Msg: SinkMessage,
{
  pub(crate) fn new() -> Self {
    Self {
      queue: Default::default(),
    }
  }

  pub(crate) fn push_msg(&mut self, msg_id: MsgId, msg: Msg) {
    if cfg!(feature = "sync_verbose_log") {
      trace!("📩 queue: {}", msg);
    }

    self.queue.push(QueueItem::new(msg, msg_id));
  }
}

impl<Msg> Deref for SinkQueue<Msg>
where
  Msg: SinkMessage,
{
  type Target = BinaryHeap<QueueItem<Msg>>;

  fn deref(&self) -> &Self::Target {
    &self.queue
  }
}

impl<Msg> DerefMut for SinkQueue<Msg>
where
  Msg: SinkMessage,
{
  fn deref_mut(&mut self) -> &mut Self::Target {
    &mut self.queue
  }
}

#[derive(Debug, Clone)]
pub(crate) struct QueueItem<Msg> {
  inner: Msg,
  msg_id: MsgId,
}

impl<Msg> QueueItem<Msg>
where
  Msg: SinkMessage,
{
  pub fn new(msg: Msg, msg_id: MsgId) -> Self {
    Self { inner: msg, msg_id }
  }

  pub fn message(&self) -> &Msg {
    &self.inner
  }

  pub fn into_message(self) -> Msg {
    self.inner
  }

  pub fn msg_id(&self) -> MsgId {
    self.msg_id
  }
}

impl<Msg> QueueItem<Msg>
where
  Msg: SinkMessage,
{
  pub fn mergeable(&self) -> bool {
    self.inner.mergeable()
  }

  pub fn merge(&mut self, other: &Self, max_size: &usize) -> Result<bool, Error> {
    self.inner.merge(other.message(), max_size)
  }
}

impl<Msg> Eq for QueueItem<Msg> where Msg: Eq {}

impl<Msg> PartialEq for QueueItem<Msg>
where
  Msg: PartialEq,
{
  fn eq(&self, other: &Self) -> bool {
    self.inner == other.inner
  }
}

impl<Msg> PartialOrd for QueueItem<Msg>
where
  Msg: PartialOrd + Ord,
{
  fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
    Some(self.cmp(other))
  }
}

impl<Msg> Ord for QueueItem<Msg>
where
  Msg: Ord,
{
  fn cmp(&self, other: &Self) -> std::cmp::Ordering {
    self.inner.cmp(&other.inner)
  }
}

#[cfg(test)]
mod ack_removal_tests {
  use super::*;
  use bytes::Bytes;
  use client_api_entity::CollabType;
  use collab_rt_entity::{InitSync, UpdateSync};

  fn origin() -> CollabOrigin {
    CollabOrigin::Client(CollabClient {
      uid: 1,
      device_id: "test-device".to_string(),
    })
  }

  fn update(msg_id: MsgId) -> ClientCollabMessage {
    ClientCollabMessage::new_update_sync(UpdateSync {
      origin: origin(),
      object_id: "obj".to_string(),
      msg_id,
      payload: Bytes::from_static(b"u"),
    })
  }

  fn init(msg_id: MsgId) -> ClientCollabMessage {
    ClientCollabMessage::new_init_sync(InitSync {
      origin: origin(),
      object_id: "obj".to_string(),
      collab_type: CollabType::Document,
      workspace_id: "ws".to_string(),
      msg_id,
      payload: Bytes::from_static(b"i"),
    })
  }

  /// 【回归防护 2026-07-30】InitSync 会插到队首，先前普通更新的 ack 因此与队首错配。
  /// 旧实现只比对队首、错配即丢弃该 ack，消息滞留 8 秒后被超时清理并重发，
  /// 与新的 InitSync 再次错配，形成"错配 → 重发 → 再错配"的循环，
  /// 表现为协作编辑一开始正常、过一会儿就不同步。
  #[test]
  fn init_sync_jumps_queue_head() {
    let mut q: SinkQueue<ClientCollabMessage> = SinkQueue::new();
    q.push_msg(128, update(128));
    q.push_msg(129, update(129));
    q.push_msg(137, init(137));

    // 队首是后入队的 InitSync，而非 msg_id 最小的 128 —— 这正是错配的成因
    assert_eq!(
      q.peek().map(|i| i.msg_id()),
      Some(137),
      "InitSync 应插队到队首"
    );
  }

  /// ack 必须按 msg_id 精确移除，即使目标不在队首；且不得误伤其他在途消息。
  #[test]
  fn ack_removes_target_not_at_head() {
    let mut q: SinkQueue<ClientCollabMessage> = SinkQueue::new();
    q.push_msg(128, update(128));
    q.push_msg(129, update(129));
    q.push_msg(137, init(137));

    let before = q.len();
    q.retain(|item| item.msg_id() != 128); // validate_response 中的同一操作
    assert_eq!(q.len(), before - 1, "128 应被移除");

    let left: Vec<MsgId> = q.iter().map(|i| i.msg_id()).collect();
    assert!(!left.contains(&128), "目标未被移除");
    assert!(left.contains(&129), "误伤了其他在途消息");
    assert!(left.contains(&137), "误删了队首");
  }
}
