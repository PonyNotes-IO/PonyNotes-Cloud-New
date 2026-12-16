use std::collections::{BinaryHeap, HashMap};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::Error;
#[cfg(test)]
use collab::core::origin::{CollabClient, CollabOrigin};
use collab::lock::Mutex;
use futures_util::SinkExt;
use tokio::sync::{broadcast, watch, Notify};
use tokio::time::{sleep, timeout, timeout_at, Instant};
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
  sender: Mutex<Sink>,
  /// The [SinkQueue] is used to queue the messages that are waiting to be sent to the
  /// remote. It will merge the messages if possible.
  message_queue: Arc<parking_lot::Mutex<SinkQueue<ClientCollabMessage>>>,
  progress: watch::Sender<DocumentProgress>,
  /// The [watch::Sender] is used to notify the [CollabSinkRunner] to process the pending messages.
  /// Sending [SinkSignal::Stop] will stop the [CollabSinkRunner].
  notifier: Arc<watch::Sender<SinkSignal>>,
  sync_state_tx: broadcast::Sender<CollabSyncState>,
  state: CollabSinkState,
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
    let sender = Mutex::from(sink);
    let message_queue = Arc::new(parking_lot::Mutex::new(SinkQueue::new()));
    let state = CollabSinkState::new(config.start_paused);
    let (progress, _) = watch::channel(DocumentProgress::Idle);
    Self {
      uid,
      object,
      sender,
      message_queue,
      notifier,
      sync_state_tx,
      config,
      progress,
      state,
      last_queued_at: Arc::new(parking_lot::Mutex::new(Instant::now())),
      first_pending_at: Arc::new(parking_lot::Mutex::new(None)),
      force_notify: Arc::new(Notify::new()),
    }
  }

  pub(super) fn subscribe_progress(&self) -> watch::Receiver<DocumentProgress> {
    self.progress.subscribe()
  }

  // Only a content ACK can restart the clock for an unconfirmed edit.
  fn mark_pending(&self) {
    if self.object.collab_type == CollabType::Document
      && !self.state.pause_sync.load(Ordering::SeqCst)
    {
      self.progress.send_if_modified(|progress| {
        if *progress != DocumentProgress::Idle {
          return false;
        }
        *progress = DocumentProgress::Waiting(Instant::now());
        true
      });
    }
  }

  pub(super) async fn replace_sender(&self, sender: Sink) {
    *self.sender.lock().await = sender;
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
      drop(msg_queue);
      let _ = self.notifier.send(SinkSignal::Proceed);
      return;
    }
    if !new_msg.is_awareness_sync() {
      self.mark_pending();
      if !self.state.write_denied.load(Ordering::SeqCst) {
        let _ = self.sync_state_tx.send(CollabSyncState::Syncing);
      }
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
    let mut msg_queue = self.message_queue.lock();
    if self.state.write_denied.swap(false, Ordering::SeqCst) {
      self.progress.send_replace(DocumentProgress::Idle);
    }
    self.mark_pending();
    let _ = self.sync_state_tx.send(CollabSyncState::Syncing);
    msg_queue.in_flight.clear();
    msg_queue.retain(|item| {
      self.object.collab_type == CollabType::Document && item.message().is_update_sync()
    });
    let msg_id = self.state.id_counter.next();
    let init_sync = f(msg_id);
    msg_queue.push_msg(msg_id, init_sync);
    self.state.did_queue_int_sync.store(true, Ordering::SeqCst);
    drop(msg_queue);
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
    let mut queue = self.message_queue.lock();
    queue.clear();
    queue.in_flight.clear();
    self.progress.send_replace(DocumentProgress::Idle);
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

    // Serialize with mark_pending and ACK progress updates.
    let _queue = self.message_queue.lock();
    self.state.pause_sync.store(true, Ordering::SeqCst);
    self.progress.send_replace(DocumentProgress::Idle);
  }

  pub fn resume(&self) {
    if cfg!(feature = "sync_verbose_log") {
      trace!("{}:{} resume", self.uid, self.object.object_id);
    }

    let queue = self.message_queue.lock();
    self.state.pause_sync.store(false, Ordering::SeqCst);
    if queue.iter().any(|item| tracks_sync(item.message())) {
      self.mark_pending();
    }
  }

  pub fn sync_trigger(&self) -> SyncTrigger {
    SyncTrigger {
      notifier: Arc::downgrade(&self.notifier),
      message_queue: Arc::downgrade(&self.message_queue),
      force_notify: Arc::downgrade(&self.force_notify),
    }
  }

  pub(crate) fn awaiting_ack(&self, msg_id: MsgId) -> bool {
    self.message_queue.lock().in_flight.contains_key(&msg_id)
  }

  /// Notify the sink to process the next message and mark the current message as done.
  /// Returns bool value to indicate whether the message is valid.
  pub async fn validate_response(
    &self,
    msg_id: MsgId,
    server_message: &ServerCollabMessage,
    seq_num_counter: &Arc<SeqNumCounter>,
  ) -> Result<bool, SyncError> {
    let mut queue = self.message_queue.lock();
    if queue.in_flight.remove(&msg_id).is_none() {
      return Ok(false);
    }
    if let ServerCollabMessage::ClientAck(ack) = server_message {
      if self.object.collab_type == CollabType::Document
        && ack.get_code() == AckCode::PermissionDenied
        && queue
          .iter()
          .any(|item| item.msg_id() == msg_id && tracks_sync(item.message()))
      {
        // Keep the local edit for the next authorized handshake.
        self.state.write_denied.store(true, Ordering::SeqCst);
        queue.in_flight.clear();
        self.progress.send_replace(DocumentProgress::WriteDenied);
        warn!(
          "{}: write denied, msg_id={}, pending={}",
          self.object.object_id,
          msg_id,
          queue.len()
        );
        return Ok(true);
      }
    }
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
        return Ok(true);
      };
      if document {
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

    if tracks_sync(&message) && !self.state.write_denied.load(Ordering::SeqCst) {
      if !queue.iter().any(|item| tracks_sync(item.message())) {
        if let DocumentProgress::Waiting(since) = self.progress.send_replace(DocumentProgress::Idle)
        {
          if since.elapsed() >= self.config.send_timeout {
            tracing::info!(
              "{}: document sync recovered, msg_id={}, elapsed_ms={}",
              self.object.object_id,
              msg_id,
              since.elapsed().as_millis()
            );
          }
        }
        *self.first_pending_at.lock() = None;
        let _ = self.sync_state_tx.send(CollabSyncState::Finished);
      } else if self.object.collab_type == CollabType::Document
        && message.is_update_sync()
        && !self.state.pause_sync.load(Ordering::SeqCst)
        && !queue
          .iter()
          .any(|item| item.msg_id() < msg_id && item.message().is_update_sync())
      {
        self
          .progress
          .send_replace(DocumentProgress::Waiting(Instant::now()));
      }
    }
    Ok(true)
  }

  async fn process_next_msg(&self) -> Option<Instant> {
    let (items, deadline) = {
      let Some(mut queue) = self.message_queue.try_lock() else {
        warn!("{}: sync queue busy, retry in 200ms", self.object.object_id);
        return Some(Instant::now() + Duration::from_millis(200));
      };
      if self.state.pause_sync.load(Ordering::SeqCst) {
        return None;
      }
      let batch = get_next_batch_item(
        &self.state,
        &mut queue,
        self.config.send_timeout,
        &self.object,
      );
      let deadline = if self.object.collab_type == CollabType::Document {
        queue.in_flight.values().copied().min()
      } else {
        queue
          .peek()
          .and_then(|item| queue.in_flight.get(&item.msg_id()).copied())
      };
      (batch, deadline)
    };
    if !items.is_empty() {
      let message_ids: Vec<_> = items.iter().map(QueueItem::msg_id).collect();
      let messages = items.into_iter().map(QueueItem::into_message).collect();
      let mut sender = self.sender.lock().await;
      match timeout(self.config.send_timeout, sender.send(messages)).await {
        Ok(Ok(())) => {},
        Ok(Err(err)) => {
          error!(
            "{}: send failed for {:?}: {:?}",
            self.object.object_id,
            message_ids,
            err.into()
          );
        },
        Err(_) => warn!(
          "{}: send timed out for {:?}",
          self.object.object_id, message_ids
        ),
      }
    }
    deadline
  }

  fn merge(&self) {
    if let Some(mut msg_queue) = self.message_queue.try_lock() {
      let mut items: Vec<QueueItem<ClientCollabMessage>> = Vec::with_capacity(msg_queue.len());
      let mut merged_ids = HashMap::new();
      while let Some(next) = msg_queue.pop() {
        // If the message is in the flying messages, it means the message is sending to the remote.
        // So don't merge the message.
        if next.attempts > 0 {
          items.push(next);
          continue;
        }

        // Try to merge the next message with the last message. Only merge when:
        // 1. The last message is not in the flying messages.
        // 2. The last message can be merged and the next message can be merged.
        // 3. The last message's payload size is less than the maximum payload size.
        if let Some(last) = items.last_mut() {
          let can_merge = last.attempts == 0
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

fn tracks_sync(message: &ClientCollabMessage) -> bool {
  !message.is_ping_sync() && !message.is_awareness_sync()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DocumentProgress {
  Idle,
  Waiting(Instant),
  WriteDenied,
}

fn get_next_batch_item(
  state: &CollabSinkState,
  msg_queue: &mut SinkQueue<ClientCollabMessage>,
  timeout: Duration,
  object: &SyncObject,
) -> Vec<QueueItem<ClientCollabMessage>> {
  const MAX_IN_FLIGHT: usize = 20;
  if !state.did_queue_int_sync.load(Ordering::SeqCst) {
    return Vec::new();
  }
  let write_denied = state.write_denied.load(Ordering::SeqCst);
  let mut batch = Vec::new();
  let mut requeue = Vec::new();
  let now = Instant::now();
  while batch.len() < MAX_IN_FLIGHT {
    let Some(mut item) = msg_queue.pop() else {
      break;
    };
    let id = item.msg_id();
    let init = item.message().is_client_init_sync();
    // Read-only documents must still check for missed remote broadcasts.
    if write_denied && tracks_sync(item.message()) {
      requeue.push(item);
      continue;
    }
    if let Some(deadline) = msg_queue.in_flight.get(&id) {
      if now < *deadline {
        requeue.push(item);
        if init || object.collab_type != CollabType::Document {
          break;
        }
        continue;
      }
      warn!(
        "{}: ACK timeout, retry msg_id={}, attempt={}, pending={}",
        object.object_id,
        id,
        item.attempts.saturating_add(1),
        msg_queue.len() + requeue.len() + 1
      );
    } else if msg_queue.in_flight.len() >= MAX_IN_FLIGHT {
      requeue.push(item);
      if msg_queue
        .in_flight
        .values()
        .any(|deadline| *deadline <= now)
      {
        continue;
      }
      break;
    }

    // Keep a transmitted ID bound to its original payload even across a handshake.
    item.attempts = item.attempts.saturating_add(1);
    let delay = if object.collab_type == CollabType::Document && item.attempts > 3 {
      (timeout * (1 << (item.attempts - 3).min(3))).min(Duration::from_secs(60))
    } else {
      timeout
    };
    msg_queue.in_flight.insert(id, now + delay);
    batch.push(item.clone());
    requeue.push(item);
    if init {
      break;
    }
  }
  msg_queue.extend(requeue);
  batch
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
    let mut deadline = None;
    loop {
      let signal = if let Some(at) = deadline {
        match timeout_at(at, notifier.changed()).await {
          Ok(Ok(())) => notifier.borrow_and_update().clone(),
          Ok(Err(_)) => break,
          Err(_) => SinkSignal::Proceed,
        }
      } else {
        if notifier.changed().await.is_err() {
          break;
        }
        notifier.borrow_and_update().clone()
      };
      if let Some(sync_sink) = weak_sink.upgrade() {
        match signal {
          SinkSignal::Stop => break,
          SinkSignal::Proceed => {},
          SinkSignal::ProcessAfter(delay) => {
            // A new batch must not postpone an earlier ACK or lock retry.
            let delay = deadline.map_or(delay, |at| {
              delay.min(at.saturating_duration_since(Instant::now()))
            });
            tokio::select! {
              _ = sleep(delay) => {},
              _ = sync_sink.force_notify.notified() => {},
            }
            // 私有空间内容：等到本地停止编辑（静默满 idle_flush）再推，
            // 或自首条待发消息入队起已 hold 满 max_hold 时强制推。
            // 未启用时 remaining_idle_wait 恒为 None，行为与原先完全一致。
            while let Some(wait) = sync_sink.remaining_idle_wait() {
              let wait = deadline.map_or(wait, |at| {
                wait.min(at.saturating_duration_since(Instant::now()))
              });
              if wait.is_zero() {
                break;
              }
              tokio::select! {
                _ = sleep(wait) => {},
                _ = sync_sink.force_notify.notified() => break,
              }
            }
          },
        }
        deadline = sync_sink.process_next_msg().await;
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

pub(crate) struct CollabSinkState {
  pub(crate) pause_sync: AtomicBool,
  write_denied: AtomicBool,
  pub(crate) id_counter: DefaultMsgIdCounter,
  pub(crate) did_queue_int_sync: AtomicBool,
}

impl CollabSinkState {
  fn new(start_paused: bool) -> Self {
    let msg_id_counter = DefaultMsgIdCounter::new();
    CollabSinkState {
      pause_sync: AtomicBool::new(start_paused),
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
  // A single lock protects queue membership and each message's ACK deadline.
  in_flight: HashMap<MsgId, Instant>,
}

impl<Msg> SinkQueue<Msg>
where
  Msg: SinkMessage,
{
  pub(crate) fn new() -> Self {
    Self {
      queue: Default::default(),
      in_flight: HashMap::new(),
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
  attempts: u32,
}

impl<Msg> QueueItem<Msg>
where
  Msg: SinkMessage,
{
  pub fn new(msg: Msg, msg_id: MsgId) -> Self {
    Self {
      inner: msg,
      msg_id,
      attempts: 0,
    }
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
