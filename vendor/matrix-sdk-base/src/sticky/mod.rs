// Copyright 2026 The Matrix.org Foundation C.I.C.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
// Modified by Morpheus. See MORPHEUS_PATCH.md in the matrix-sdk-base crate.
//! Sticky events ([MSC4354]), received over sliding sync through the
//! [MSC4480] extension.
//!
//! A sticky event is a message-like event that the server keeps delivering to
//! clients for a bounded duration (at most one hour), regardless of the
//! timeline limit. Clients fold the sticky events of a room into a map keyed by
//! `(sender, type, content.sticky_key)`, in which the event that is last to
//! expire wins, and from which entries disappear once they expire. MatrixRTC
//! uses this to track who is in a call.
//!
//! The map of a room is reachable through [`Room::sticky_events`]. It is fed
//! from the sync response, expires its entries in the background, and
//! broadcasts every visible change to its subscribers. Encrypted sticky events
//! that cannot be decrypted yet are kept aside and retried when their room key
//! arrives. Nothing is persisted: the server re-sends every sticky event that
//! is still live when the sliding sync connection starts over.
//!
//! [MSC4354]: https://github.com/matrix-org/matrix-spec-proposals/pull/4354
//! [MSC4480]: https://github.com/matrix-org/matrix-spec-proposals/pull/4480
//! [`Room::sticky_events`]: crate::Room::sticky_events

#[cfg(feature = "e2e-encryption")]
mod decrypt;
mod extract;
mod keyless;
#[cfg(all(test, feature = "e2e-encryption"))]
mod keyless_tests;
mod map;
mod task;

#[cfg(feature = "e2e-encryption")]
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use matrix_sdk_common::{
    deserialized_responses::{EncryptionInfo, TimelineEventKind},
    executor::AbortOnDrop,
};
use ruma::{
    MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId,
    events::{AnySyncTimelineEvent, TimelineEventType},
    serde::Raw,
};
use tokio::sync::{Notify, broadcast};
use tracing::{debug, warn};

#[cfg(feature = "e2e-encryption")]
pub(crate) use self::decrypt::{Decryption, decrypt, retry_pending, spawn_redecryptor};
pub use self::keyless::{
    KeylessStickyEvent, KeylessStickyEventsSnapshot, KeylessStickyEventsUpdate,
};
use self::map::EphemeralMap;
pub(crate) use self::{
    extract::{Payload, StickyMeta, classify, resolve, resolve_keyless},
    map::Candidate,
};

/// The maximum number of encrypted sticky events kept aside per room while
/// waiting for their room keys. Beyond that, the oldest (which are the closest
/// to expiring) make way for new ones.
const MAX_PENDING: usize = 5000;

/// The capacity of the broadcast channel behind [`StickyEvents::subscribe`].
const UPDATES_CHANNEL_CAPACITY: usize = 32;

/// The key of a sticky event in the map of a room.
///
/// MSC4354 keys the map by `(room_id, sender, type, content.sticky_key)`; the
/// room is implied by the map this key belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StickyKey {
    /// The sender of the event.
    pub sender: OwnedUserId,
    /// The type of the event, e.g. `m.rtc.member`.
    pub event_type: TimelineEventType,
    /// The `content.sticky_key` of the event.
    pub sticky_key: String,
}

/// A sticky event that is currently live in the map of a room.
#[derive(Clone, Debug)]
pub struct StickyEvent {
    /// The key of the event in the map.
    pub key: StickyKey,
    /// The event ID.
    pub event_id: OwnedEventId,
    /// The event, decrypted if it was encrypted, along with its encryption
    /// info.
    pub kind: TimelineEventKind,
    /// When the event stops being sticky.
    pub expires_at: MilliSecondsSinceUnixEpoch,
}

impl StickyEvent {
    /// The event, decrypted if it was encrypted.
    pub fn raw(&self) -> &Raw<AnySyncTimelineEvent> {
        self.kind.raw()
    }

    /// The encryption info of the event, if it was encrypted.
    pub fn encryption_info(&self) -> Option<&Arc<EncryptionInfo>> {
        self.kind.encryption_info()
    }
}

/// Why a sticky event disappeared from the map of a room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum RemovalReason {
    /// The event stopped being sticky.
    Expired,
    /// A newer event with the same key and an empty content (a removal, in
    /// MSC4354 terms) replaced it.
    Replaced,
    /// We left the room.
    RoomLeft,
}

/// A batch of visible changes to the map of a room.
///
/// One update is broadcast per processed sync response, and one per expiry
/// pass, so that subscribers see the net effect of each at once.
#[derive(Clone, Debug, Default)]
pub struct StickyEventsUpdate {
    /// The events that appeared under a key that had no live event.
    pub added: Vec<StickyEvent>,
    /// The events that replaced the live event of their key.
    pub updated: Vec<StickyEvent>,
    /// The keys whose live event disappeared, and why.
    pub removed: Vec<(StickyKey, RemovalReason)>,
}

impl StickyEventsUpdate {
    /// Whether this update carries no change at all.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.updated.is_empty() && self.removed.is_empty()
    }
}

/// An encrypted sticky event that couldn't be decrypted yet.
///
/// Without encryption support nothing ever reads the event back: it is kept
/// until it expires, like any other, for the sake of a single code path.
#[derive(Clone, Debug)]
pub(crate) struct PendingEvent {
    /// Receipt lifetime when the encrypted event was first collected. A retry
    /// may still finish after leave/rejoin; it must not revive that receipt.
    pub keyless_generation: u64,
    /// The sticky metadata of the event, with a [`Payload::Encrypted`].
    pub meta: StickyMeta,
    /// The encrypted event.
    #[cfg_attr(not(feature = "e2e-encryption"), allow(dead_code))]
    pub event: Raw<AnySyncTimelineEvent>,
}

impl PendingEvent {
    /// Return the Megolm session the event was encrypted with (if any).
    fn session_id(&self) -> Option<&str> {
        match &self.meta.payload {
            Payload::Encrypted { session_id } => session_id.as_deref(),
            Payload::Plain { .. } | Payload::Keyless => None,
        }
    }
}

/// The sticky events of a room.
///
/// This is a cheap-to-clone handle over the map of a room, which every clone
/// (and every clone of the [`Room`](crate::Room) it belongs to) shares.
#[derive(Clone, Debug)]
pub struct StickyEvents {
    inner: Arc<StickyEventsInner>,
}

#[derive(Debug)]
struct StickyEventsInner {
    /// The ID of the room these sticky events belong to.
    room_id: OwnedRoomId,
    /// The mutable state of the room's sticky events.
    state: Mutex<State>,
    /// Broadcasts the visible changes of the map to subscribers.
    updates: broadcast::Sender<StickyEventsUpdate>,
    keyless_updates: broadcast::Sender<KeylessStickyEventsUpdate>,
    #[cfg(feature = "e2e-encryption")]
    retry_lock: tokio::sync::Mutex<()>,
    /// Notified whenever the state changed in a way that may require the
    /// maintenance task to wake up earlier than planned.
    changed: Arc<Notify>,
    /// The background task expiring entries and pending events. Spawned the
    /// first time there is something to expire, so that a room without sticky
    /// events costs nothing, and aborted when the last handle is dropped.
    task: OnceLock<AbortOnDrop<()>>,
}

/// The mutable state of a room's sticky events.
#[derive(Debug, Default)]
struct State {
    /// The map of live (and tombstoned) sticky events.
    map: EphemeralMap,
    /// Encrypted sticky events awaiting their room key, oldest first.
    pending: Vec<Arc<PendingEvent>>,
    /// Continue before the last session offered, without retaining its ciphertext.
    #[cfg(feature = "e2e-encryption")]
    backup_cursor: Weak<PendingEvent>,
    keyless: keyless::KeylessState,
}

impl StickyEvents {
    pub(crate) fn new(room_id: OwnedRoomId) -> Self {
        let (updates, _) = broadcast::channel(UPDATES_CHANNEL_CAPACITY);
        let (keyless_updates, _) = broadcast::channel(UPDATES_CHANNEL_CAPACITY);

        Self {
            inner: Arc::new(StickyEventsInner {
                room_id,
                state: Default::default(),
                updates,
                keyless_updates,
                #[cfg(feature = "e2e-encryption")]
                retry_lock: Default::default(),
                changed: Default::default(),
                task: OnceLock::new(),
            }),
        }
    }

    /// The room these sticky events belong to.
    pub fn room_id(&self) -> &RoomId {
        &self.inner.room_id
    }

    /// The sticky events that are currently live, in no particular order.
    pub fn live(&self) -> Vec<StickyEvent> {
        self.inner.state.lock().unwrap().map.live(now_ms()).collect()
    }

    /// Whether live encrypted sticky updates still await decryption.
    /// Their contents are unknown. Never infer a participant or trust from this.
    pub fn has_pending_decryption(&self) -> bool {
        let state = self.inner.state.lock().unwrap();
        let now = now_ms();
        state.pending.iter().any(|event| event.meta.expires_at > now)
    }

    /// Select at most eight small, live encrypted events from distinct sessions
    /// for the SDK backup worker. Never remove or mark an event decrypted here.
    #[cfg(feature = "e2e-encryption")]
    #[doc(hidden)]
    pub fn pending_backup_events(&self) -> Vec<Raw<AnySyncTimelineEvent>> {
        let mut state = self.inner.state.lock().unwrap();
        let now = now_ms();
        let pending = &state.pending;
        // Walk newest first, then wrap once. Expiry, decryption and eviction can
        // remove the anchor, in which case restart at the newest live event.
        let end = state
            .backup_cursor
            .upgrade()
            .and_then(|last| pending.iter().position(|event| Arc::ptr_eq(event, &last)))
            .unwrap_or(pending.len());
        let mut seen = BTreeSet::new();
        let mut cursor = Weak::new();
        let events = pending[..end]
            .iter()
            .rev()
            .chain(pending[end..].iter().rev())
            .filter(|event| event.meta.expires_at > now && event.event.json().get().len() <= 65_536)
            .filter_map(|event| {
                let id = event.session_id()?;
                // Megolm session IDs are unpadded base64-encoded 32-byte keys.
                let valid = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/');
                if id.len() != 43 || !id.bytes().all(valid) || !seen.insert(id) {
                    return None;
                }
                cursor = Arc::downgrade(event);
                Some(event.event.clone())
            })
            .take(8)
            .collect();
        state.backup_cursor = cursor;
        events
    }

    /// Subscribe to the changes of the map.
    ///
    /// A subscriber that falls behind receives a
    /// [`Lagged`](broadcast::error::RecvError::Lagged) error, after which it
    /// should reconcile with [`live`](Self::live).
    pub fn subscribe(&self) -> broadcast::Receiver<StickyEventsUpdate> {
        self.inner.updates.subscribe()
    }

    /// Read unexpired keyless receipts, retaining the original SDK encryption
    /// metadata. This never alters or invents a protocol sticky key.
    pub fn keyless_live(&self) -> KeylessStickyEventsSnapshot {
        self.inner.state.lock().unwrap().keyless.snapshot(now_ms())
    }

    /// Subscribe before calling [`Self::keyless_live`]. Updates are wake-ups:
    /// reread the complete snapshot and validate its generation/invalidation.
    /// On lag, cancel pending admission before reconciling. This API does not
    /// promise offline delivery or persistence; the server must replay live
    /// sticky events on a new sync connection.
    pub fn subscribe_keyless(&self) -> broadcast::Receiver<KeylessStickyEventsUpdate> {
        self.inner.keyless_updates.subscribe()
    }

    pub(crate) fn activate_keyless(&self) -> u64 {
        let (generation, update) = {
            let mut state = self.inner.state.lock().unwrap();
            let changed = state.keyless.activate();
            (state.keyless.generation(), changed.then(|| state.keyless.update()))
        };
        if let Some(update) = update {
            let _ = self.inner.keyless_updates.send(update);
        }
        generation
    }

    pub(crate) fn leave_keyless(&self) {
        let update = {
            let mut state = self.inner.state.lock().unwrap();
            state.keyless.leave().then(|| state.keyless.update())
        };
        if let Some(update) = update {
            let _ = self.inner.keyless_updates.send(update);
        }
    }

    pub(crate) fn redact_keyless(&self, event_id: &OwnedEventId) {
        self.ensure_task();
        let update = {
            let mut state = self.inner.state.lock().unwrap();
            state.keyless.redact(now_ms(), event_id).then(|| state.keyless.update())
        };
        self.inner.changed.notify_one();
        if let Some(update) = update {
            let _ = self.inner.keyless_updates.send(update);
        }
    }

    pub(crate) fn ingest_keyless(
        &self,
        now: u64,
        generation: u64,
        events: Vec<KeylessStickyEvent>,
    ) {
        if events.is_empty() {
            return;
        }
        self.ensure_task();
        let update = {
            let mut state = self.inner.state.lock().unwrap();
            state.keyless.ingest(now, generation, events).then(|| state.keyless.update())
        };
        self.inner.changed.notify_one();
        if let Some(update) = update {
            let _ = self.inner.keyless_updates.send(update);
        }
    }

    #[cfg(feature = "e2e-encryption")]
    pub(crate) async fn lock_pending_retries(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.retry_lock.lock().await
    }

    /// Apply resolved sticky events received at `now` to the map.
    pub(crate) fn ingest(&self, now: u64, candidates: Vec<Candidate>) {
        if candidates.is_empty() {
            return;
        }

        self.ensure_task();

        let update = self.inner.state.lock().unwrap().map.apply(now, candidates);
        self.inner.changed.notify_one();
        self.publish(update);
    }

    /// Keep encrypted sticky events aside until their room key arrives.
    pub(crate) fn park(&self, pending: Vec<PendingEvent>) {
        if pending.is_empty() {
            return;
        }

        self.ensure_task();

        let keyless_update = {
            let mut state = self.inner.state.lock().unwrap();

            for event in pending {
                if event.session_id().is_none() {
                    debug!(
                        room_id = %self.inner.room_id,
                        event_id = %event.meta.event_id,
                        "Dropping an encrypted sticky event without a session ID"
                    );
                    continue;
                }

                state.pending.push(Arc::new(event));
            }

            if state.pending.len() > MAX_PENDING {
                warn!(
                    room_id = %self.inner.room_id,
                    "Too many encrypted sticky events await their room key, dropping the oldest"
                );
                let excess = state.pending.len() - MAX_PENDING;
                state.pending.drain(..excess);
                state.keyless.invalidate_capacity().then(|| state.keyless.update())
            } else {
                None
            }
        };

        if let Some(update) = keyless_update {
            let _ = self.inner.keyless_updates.send(update);
        }
        self.inner.changed.notify_one();
    }

    /// A cancelled retry must leave the queue intact. Keep the original entries
    /// visible to room clearing, capacity eviction and expiry across each await.
    #[cfg(feature = "e2e-encryption")]
    fn pending_snapshot(&self, session_ids: Option<&BTreeSet<String>>) -> Vec<Arc<PendingEvent>> {
        let state = self.inner.state.lock().unwrap();
        state
            .pending
            .iter()
            .filter(|event| {
                session_ids.is_none_or(|ids| event.session_id().is_some_and(|id| ids.contains(id)))
            })
            .cloned()
            .collect()
    }

    /// A keyless receipt is immediately observable. Retire its own pending
    /// slot at the same time, before another decryption can suspend the retry.
    #[cfg(feature = "e2e-encryption")]
    fn finish_keyless(&self, event: &Arc<PendingEvent>, receipt: KeylessStickyEvent) {
        let update = {
            let mut state = self.inner.state.lock().unwrap();
            let Some(index) = state.pending.iter().position(|item| Arc::ptr_eq(item, event)) else {
                return;
            };
            state.pending.remove(index);
            state
                .keyless
                .ingest(now_ms(), event.keyless_generation, vec![receipt])
                .then(|| state.keyless.update())
        };
        self.inner.changed.notify_one();
        if let Some(update) = update {
            let _ = self.inner.keyless_updates.send(update);
        }
    }

    /// Commit keyed decryptions and terminal drops in queue order. Only
    /// the same allocation can match, even if the room rejoined and parked
    /// an identical event. Keep all Arcs alive until the comparison is done.
    #[cfg(feature = "e2e-encryption")]
    fn finish_pending(&self, mut done: Vec<(Arc<PendingEvent>, Option<Candidate>)>) {
        if done.is_empty() {
            return;
        }
        let mut outcomes: std::collections::HashMap<_, _> =
            done.iter_mut().map(|(event, result)| (Arc::as_ptr(event), result.take())).collect();
        let mut state = self.inner.state.lock().unwrap();
        let now = now_ms();
        let mut resolved = Vec::new();
        state.pending.retain(|event| {
            let Some(result) = outcomes.remove(&Arc::as_ptr(event)) else {
                return true;
            };
            if let Some(candidate) = result {
                resolved.push(candidate);
            }
            false
        });
        // Apply under the same lock as pending removal and room clearing.
        let update = state.map.apply(now, resolved);
        drop(state);
        self.inner.changed.notify_one();
        self.publish(update);
    }

    #[cfg(all(feature = "e2e-encryption", test))]
    pub(crate) fn has_pending(&self) -> bool {
        !self.inner.state.lock().unwrap().pending.is_empty()
    }

    /// Forget every sticky event, e.g. because we left the room.
    pub(crate) fn clear(&self) {
        self.leave_keyless();
        let removed = {
            let mut state = self.inner.state.lock().unwrap();
            state.pending.clear();
            #[cfg(feature = "e2e-encryption")]
            {
                state.backup_cursor = Weak::new();
            }
            state.map.clear(now_ms())
        };

        self.publish(StickyEventsUpdate { removed, ..Default::default() });
    }

    fn publish(&self, update: StickyEventsUpdate) {
        if !update.is_empty() {
            // Failing to send only means there is no subscriber.
            let _ = self.inner.updates.send(update);
        }
    }

    fn ensure_task(&self) {
        self.inner
            .task
            .get_or_init(|| task::spawn(Arc::downgrade(&self.inner), self.inner.changed.clone()));
    }
}

impl StickyEventsInner {
    /// Drop what has expired at `now`, broadcast the visible removals, and
    /// return when the next entry is due to expire, if any.
    fn expire(&self, now: u64) -> Option<u64> {
        let (removed, next, keyless_update) = {
            let mut state = self.state.lock().unwrap();

            let removed = state.map.evict_expired(now);
            state.pending.retain(|event| event.meta.expires_at > now);
            let keyless_update = state.keyless.expire(now).then(|| state.keyless.update());

            let next_pending = state.pending.iter().map(|event| event.meta.expires_at).min();
            let next = match (state.map.next_expiry(), next_pending) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };

            let next = match (next, state.keyless.next_expiry()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            (removed, next, keyless_update)
        };

        if !removed.is_empty() {
            let _ = self.updates.send(StickyEventsUpdate {
                removed: removed.into_iter().map(|key| (key, RemovalReason::Expired)).collect(),
                ..Default::default()
            });
        }

        if let Some(update) = keyless_update {
            let _ = self.keyless_updates.send(update);
        }

        next
    }
}

/// The current time, in milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    MilliSecondsSinceUnixEpoch::now().get().into()
}

/// A weak handle to the state of a room's sticky events, for background
/// tasks.
type WeakStickyEvents = Weak<StickyEventsInner>;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use matrix_sdk_common::deserialized_responses::TimelineEventKind;
    use matrix_sdk_test::async_test;
    use ruma::{
        events::{AnySyncTimelineEvent, TimelineEventType},
        owned_event_id, owned_user_id, room_id,
        serde::Raw,
    };
    use serde_json::json;
    use strass::assert_let;
    use tokio::sync::broadcast::error::TryRecvError;

    use super::{
        Candidate, PendingEvent, RemovalReason, StickyEvents, StickyKey, StickyMeta, now_ms,
    };
    use crate::sticky::Payload;

    fn raw_event() -> Raw<AnySyncTimelineEvent> {
        serde_json::from_value(json!({
            "type": "m.rtc.member",
            "sender": "@alice:localhost",
            "event_id": "$a:localhost",
            "origin_server_ts": 1,
            "content": { "msc4354_sticky_key": "slot" },
        }))
        .unwrap()
    }

    fn candidate(sticky_key: &str, expires_at: u64) -> Candidate {
        Candidate {
            key: StickyKey {
                sender: owned_user_id!("@alice:localhost"),
                event_type: TimelineEventType::from("m.rtc.member"),
                sticky_key: sticky_key.to_owned(),
            },
            event_id: owned_event_id!("$a:localhost"),
            order_ts: expires_at,
            expires_at,
            is_tombstone: false,
            kind: TimelineEventKind::PlainText { event: raw_event() },
        }
    }

    fn pending(session_id: Option<&str>, expires_at: u64) -> PendingEvent {
        PendingEvent {
            keyless_generation: 1,
            meta: StickyMeta {
                sender: owned_user_id!("@alice:localhost"),
                event_id: owned_event_id!("$a:localhost"),
                order_ts: expires_at,
                expires_at,
                payload: Payload::Encrypted { session_id: session_id.map(ToOwned::to_owned) },
            },
            event: raw_event(),
        }
    }

    #[async_test]
    async fn test_ingest_broadcasts_and_exposes_live_events() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        let mut subscriber = sticky.subscribe();

        let now = now_ms();
        sticky.ingest(now, vec![candidate("slot", now + 60_000)]);

        let live = sticky.live();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].key.sticky_key, "slot");
        assert!(live[0].encryption_info().is_none());

        let update = subscriber.try_recv().unwrap();
        assert_eq!(update.added.len(), 1);
        assert_eq!(update.added[0].key.sticky_key, "slot");
    }

    #[async_test]
    async fn test_expired_events_are_evicted_in_the_background() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        let mut subscriber = sticky.subscribe();

        let now = now_ms();
        sticky.ingest(now, vec![candidate("slot", now + 50)]);
        assert_let!(Ok(update) = subscriber.try_recv());
        assert_eq!(update.added.len(), 1);

        // No further action on our side: the maintenance task must notice the
        // expiry and tell us.
        let update = tokio::time::timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("the expiry should be broadcast in time")
            .unwrap();
        assert_let!([(key, RemovalReason::Expired)] = update.removed.as_slice());
        assert_eq!(key.sticky_key, "slot");

        assert!(sticky.live().is_empty());
    }

    #[async_test]
    async fn test_clear_broadcasts_removals() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        let mut subscriber = sticky.subscribe();

        let now = now_ms();
        sticky.ingest(now, vec![candidate("slot", now + 60_000)]);
        sticky.park(vec![pending(Some("session"), now + 60_000)]);
        let _ = subscriber.try_recv().unwrap();

        sticky.clear();

        let update = subscriber.try_recv().unwrap();
        assert_let!([(key, RemovalReason::RoomLeft)] = update.removed.as_slice());
        assert_eq!(key.sticky_key, "slot");
        assert!(sticky.live().is_empty());
        assert_let!(Err(TryRecvError::Empty) = subscriber.try_recv());
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_pending_decryption_only_reports_live_room_updates() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        sticky.park(vec![pending(Some("expired"), 1)]);
        assert!(!sticky.has_pending_decryption());
        sticky.park(vec![pending(Some("live"), now_ms() + 60_000)]);
        assert!(sticky.has_pending_decryption());
        sticky.clear();
        assert!(!sticky.has_pending_decryption());
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_backup_selection_is_bounded_and_skips_invalid_events() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        let deadline = now_ms() + 60_000;
        let mut large = pending(Some(&"a".repeat(43)), deadline);
        large.event = serde_json::from_value(json!({ "data": "x".repeat(65_536) })).unwrap();
        sticky.park(vec![
            large,
            pending(Some(&"b".repeat(43)), 1),
            pending(Some(&"/".repeat(42)), deadline),
            pending(Some(&"?".repeat(43)), deadline),
        ]);
        assert!(sticky.pending_backup_events().is_empty());
        sticky.park((0..10).map(|i| pending(Some(&format!("{i:043}")), deadline)).collect());
        assert_eq!(sticky.pending_backup_events().len(), 8);
        sticky.clear();
        assert!(sticky.pending_backup_events().is_empty());
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_backup_selection_rotates_without_reordering_the_queue() {
        use std::sync::Arc;

        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        let deadline = now_ms() + 60_000;
        let mut batch = Vec::new();
        for i in 0..10 {
            let mut item = pending(Some(&format!("{i:043}")), deadline);
            item.event = serde_json::from_value(json!({ "n": i })).unwrap();
            batch.push(item);
        }
        sticky.park(batch);
        let original = sticky.pending_snapshot(None);
        let select = || {
            sticky
                .pending_backup_events()
                .iter()
                .map(|event| event.get_field::<u32>("n").unwrap().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(select(), [9, 8, 7, 6, 5, 4, 3, 2]);
        assert_eq!(select(), [1, 0, 9, 8, 7, 6, 5, 4]);
        let after = sticky.pending_snapshot(None);
        assert_eq!(original.len(), after.len());
        assert!(original.iter().zip(&after).all(|(a, b)| Arc::ptr_eq(a, b)));
        sticky.clear();
        assert!(select().is_empty());
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_pending_events_are_selected_by_session_id() {
        use std::collections::BTreeSet;

        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());

        let now = now_ms();
        sticky.park(vec![
            pending(Some("session1"), now + 60_000),
            pending(Some("session2"), now + 60_000),
            // Nothing could ever decrypt this one: it isn't kept.
            pending(None, now + 60_000),
        ]);

        let taken = sticky.pending_snapshot(Some(&BTreeSet::from(["session2".to_owned()])));
        assert_eq!(taken.len(), 1);
        assert_let!(Payload::Encrypted { session_id } = &taken[0].meta.payload);
        assert_eq!(session_id.as_deref(), Some("session2"));

        assert_eq!(sticky.pending_snapshot(None).len(), 2);
        sticky.finish_pending(vec![(taken[0].clone(), None)]);
        assert!(sticky.has_pending());
        let taken = sticky.pending_snapshot(None);
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].session_id(), Some("session1"));
        sticky.finish_pending(vec![(taken[0].clone(), None)]);
        assert!(!sticky.has_pending());
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_cancelled_retry_leaves_pending_in_order() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        let until = now_ms() + 60_000;
        sticky.park(vec![pending(Some("first"), until), pending(Some("second"), until)]);
        let retry = async {
            let _guard = sticky.lock_pending_retries().await;
            let batch = sticky.pending_snapshot(None);
            assert_eq!(batch.len(), 2);
            std::future::pending::<()>().await;
            drop(batch);
        };
        let mut retry = Box::pin(retry);
        {
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(std::future::Future::poll(retry.as_mut(), &mut context).is_pending());
        }
        drop(retry);
        let _guard = sticky.lock_pending_retries().await;
        let batch = sticky.pending_snapshot(None);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].session_id(), Some("first"));
        assert_eq!(batch[1].session_id(), Some("second"));
        sticky.finish_pending(vec![(batch[0].clone(), Some(candidate("slot", until)))]);
        assert_eq!(sticky.live().len(), 1);
        let remaining = sticky.pending_snapshot(None);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].session_id(), Some("second"));
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_retry_cannot_restore_a_cleared_room_or_consume_a_replay() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());
        let until = now_ms() + 60_000;
        let event = pending(Some("session"), until);
        sticky.activate_keyless();
        sticky.park(vec![event.clone()]);
        let old = sticky.pending_snapshot(None);
        sticky.clear();
        sticky.activate_keyless();
        sticky.park(vec![event]);
        let mut subscriber = sticky.subscribe();
        sticky.finish_pending(vec![(old[0].clone(), Some(candidate("slot", until)))]);
        assert!(sticky.live().is_empty());
        assert_let!(Err(TryRecvError::Empty) = subscriber.try_recv());
        let fresh = sticky.pending_snapshot(None);
        assert_eq!(fresh.len(), 1);
        sticky.finish_pending(vec![(fresh[0].clone(), Some(candidate("slot", until)))]);
        assert_eq!(sticky.live().len(), 1);
        assert!(!sticky.has_pending());
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_pending_events_are_capped() {
        use std::collections::BTreeSet;

        use super::MAX_PENDING;

        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());

        let now = now_ms();
        // One more than the cap, the oldest first.
        sticky.park(vec![pending(Some("oldest"), now + 60_000)]);
        let batch = sticky.pending_snapshot(None);
        sticky.park((0..MAX_PENDING).map(|_| pending(Some("newer"), now + 60_000)).collect());
        sticky.finish_pending(vec![(batch[0].clone(), Some(candidate("slot", now + 60_000)))]);
        assert!(sticky.live().is_empty());

        // The oldest made way.
        assert!(sticky.pending_snapshot(Some(&BTreeSet::from(["oldest".to_owned()]))).is_empty());
        assert_eq!(sticky.pending_snapshot(None).len(), MAX_PENDING);
    }

    #[cfg(feature = "e2e-encryption")]
    #[async_test]
    async fn test_expired_pending_events_are_pruned_in_the_background() {
        let sticky = StickyEvents::new(room_id!("!room:localhost").to_owned());

        sticky.park(vec![pending(Some("session"), now_ms() + 50)]);
        assert!(sticky.has_pending());

        tokio::time::timeout(Duration::from_secs(5), async {
            while sticky.has_pending() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pending event should be pruned in time");
    }
}
