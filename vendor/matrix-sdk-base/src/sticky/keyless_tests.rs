// Copyright 2026 Morpheus contributors
// Licensed under the Apache License, Version 2.0.

//! These regressions exercise the real SDK sync/decrypt/room-key paths. They
//! need both `unstable-msc4354` and `e2e-encryption`; no native devices or server.

use std::{sync::Arc, time::Duration};

use matrix_sdk_common::deserialized_responses::{TimelineEventKind, VerificationState};
use matrix_sdk_crypto::{EncryptionSettings, OlmMachine};
use matrix_sdk_test::async_test;
use ruma::{
    api::client::sync::sync_events::v5 as http,
    device_id,
    events::{AnyMessageLikeEventContent, AnySyncTimelineEvent},
    room_id,
    serde::Raw,
    user_id,
};
use serde_json::json;
use tokio::sync::broadcast::error::TryRecvError;

use super::{Decryption, PendingEvent, classify, decrypt, now_ms, resolve_keyless, retry_pending};
use crate::{
    BaseClient, RequestedRequiredStates, response_processors::e2ee::E2EE,
    test_utils::logged_in_base_client,
};

async fn process(client: &BaseClient, response: &http::Response) {
    client
        .process_sliding_sync(
            response,
            &RequestedRequiredStates::default(),
            &client.state_store_lock().lock().await,
        )
        .await
        .unwrap();
}

async fn receiver() -> BaseClient {
    let client = logged_in_base_client(Some(user_id!("@bob:example.org"))).await;
    let mut response = http::Response::new("initial".into());
    response.rooms.insert(room_id!("!ring:example.org").to_owned(), http::response::Room::new());
    process(&client, &response).await;
    client
}

async fn encrypted_event() -> (OlmMachine, Raw<AnySyncTimelineEvent>) {
    encrypt_fixture(
        "m.rtc.notification",
        "$ring:example.org",
        json!({
            "notification_type": "ring", "sender_ts": now_ms(), "lifetime": 30_000,
            "application": {"type": "m.call", "device_id": "ALICE"},
            "m.relates_to": {"rel_type": "m.reference", "event_id": "$member:example.org"},
        }),
    )
    .await
}

async fn encrypted_member() -> (OlmMachine, Raw<AnySyncTimelineEvent>) {
    encrypt_fixture(
        "m.rtc.member",
        "$member:example.org",
        json!({ "msc4354_sticky_key": "slot", "application": "m.call" }),
    )
    .await
}

async fn encrypt_fixture(
    event_type: &str,
    event_id: &str,
    content: serde_json::Value,
) -> (OlmMachine, Raw<AnySyncTimelineEvent>) {
    let alice = OlmMachine::new(user_id!("@alice:example.org"), device_id!("ALICE")).await;
    let room_id = room_id!("!ring:example.org");
    alice.share_room_key(room_id, std::iter::empty(), EncryptionSettings::default()).await.unwrap();
    let content: Raw<AnyMessageLikeEventContent> =
        Raw::from_json_string(content.to_string()).unwrap();
    let encrypted = alice.encrypt_room_event_raw(room_id, event_type, &content).await.unwrap();
    let raw = Raw::from_json_string(
        json!({
            "type": "m.room.encrypted", "sender": "@alice:example.org",
            "event_id": event_id, "origin_server_ts": now_ms(),
            "content": encrypted.content,
            "msc4354_sticky": {"duration_ms": 60_000},
            "unsigned": {"msc4354_sticky_duration_ttl_ms": 60_000},
        })
        .to_string(),
    )
    .unwrap();
    (alice, raw)
}

async fn import_keys(alice: &OlmMachine, bob: &BaseClient) {
    let machine = bob.olm_machine().await;
    import_into_machine(alice, machine.as_ref().unwrap()).await;
}

async fn import_into_machine(alice: &OlmMachine, machine: &OlmMachine) {
    let keys = alice.store().export_room_keys(|_| true).await.unwrap();
    assert_eq!(keys.len(), 1);
    let result = machine.store().import_exported_room_keys(keys, |_, _| {}).await.unwrap();
    assert_eq!(result.imported_count, 1);
}

fn extension(raw: Raw<AnySyncTimelineEvent>) -> http::Response {
    let mut response = http::Response::new("extension-only".into());
    let mut room = http::response::StickyEventsRoom::default();
    room.events.push(raw);
    response.extensions.sticky_events.rooms.insert(room_id!("!ring:example.org").to_owned(), room);
    response
}

#[async_test]
async fn test_keyless_extension_decryption_keeps_actual_unverified_metadata_and_redaction() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_event().await;
    import_keys(&alice, &bob).await;
    let room = bob.get_room(room_id!("!ring:example.org")).unwrap();
    let sticky = room.sticky_events();
    let mut updates = sticky.subscribe_keyless();
    let generation = sticky.keyless_live().generation;
    process(&bob, &extension(raw.clone())).await;
    let wake = updates.try_recv().unwrap();
    assert!(!wake.invalidated);
    assert_eq!(wake.generation, generation);
    let snapshot = sticky.keyless_live();
    assert_eq!(snapshot.events.len(), 1);
    assert!(sticky.live().is_empty());
    let receipt = &snapshot.events[0];
    assert!(matches!(receipt.kind, TimelineEventKind::Decrypted(_)));
    let info = receipt.encryption_info().unwrap();
    // Exported keys carry no fabricated verification. Compare the complete
    // real decryption metadata, not a test-created Verified flag.
    assert_ne!(info.verification_state, VerificationState::Verified);
    let guard = bob.olm_machine().await;
    let e2ee = E2EE::new(guard.as_ref(), &bob.decryption_settings, false);
    let Decryption::Keyless(direct) = decrypt(
        &e2ee,
        room.room_id(),
        PendingEvent {
            keyless_generation: generation,
            meta: classify(now_ms(), &raw).unwrap(),
            event: raw.clone(),
        },
    )
    .await
    else {
        panic!("expected keyless SDK decryption")
    };
    assert_eq!(direct.encryption_info(), receipt.encryption_info());
    let original_info = direct.encryption_info().unwrap().clone();
    let preserved =
        resolve_keyless(classify(now_ms(), &raw).unwrap(), direct.kind.clone()).unwrap();
    assert!(Arc::ptr_eq(&original_info, preserved.encryption_info().unwrap()));
    drop(guard);

    let until = receipt.expires_at;
    process(&bob, &extension(raw.clone())).await;
    assert!(sticky.keyless_live().events[0].expires_at <= until);

    let mut response = http::Response::new("redaction".into());
    let mut update = http::response::Room::new();
    update.timeline.push(Raw::from_json_string(json!({
        "type": "m.room.redaction", "sender": "@alice:example.org", "event_id": "$redaction:example.org",
        "origin_server_ts": now_ms(), "redacts": "$ring:example.org",
        "content": {"redacts": "$ring:example.org"},
    }).to_string()).unwrap());
    response.rooms.insert(room.room_id().to_owned(), update);
    process(&bob, &response).await;
    assert!(sticky.keyless_live().events.is_empty());
    process(&bob, &extension(raw)).await;
    assert!(sticky.keyless_live().events.is_empty());
}

#[async_test]
async fn test_keyless_late_room_key_stream_delivers_extension_receipt() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_event().await;
    let room = bob.get_room(room_id!("!ring:example.org")).unwrap();
    let sticky = room.sticky_events();
    let mut updates = sticky.subscribe_keyless();
    process(&bob, &extension(raw)).await;
    assert!(sticky.keyless_live().events.is_empty());
    assert!(sticky.has_pending());
    import_keys(&alice, &bob).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            updates.recv().await.unwrap();
            let snapshot = sticky.keyless_live();
            assert!(!snapshot.invalidated);
            if snapshot.events.len() == 1 {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(sticky.keyless_live().events[0].encryption_info().is_some());
}

#[async_test]
async fn test_keyless_key_before_initial_park_and_old_repark_generation_are_safe() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_event().await;
    let room = bob.get_room(room_id!("!ring:example.org")).unwrap();
    let sticky = room.sticky_events();
    let generation = sticky.keyless_live().generation;
    let guard = bob.olm_machine().await;
    let e2ee = E2EE::new(guard.as_ref(), &bob.decryption_settings, false);
    let Decryption::Pending(pending) = decrypt(
        &e2ee,
        room.room_id(),
        PendingEvent {
            keyless_generation: generation,
            meta: classify(now_ms(), &raw).unwrap(),
            event: raw.clone(),
        },
    )
    .await
    else {
        panic!("missing key must remain pending")
    };
    drop(guard);
    import_keys(&alice, &bob).await;
    // A key already in the store must work even if its notification preceded
    // the first park. The collector invokes this same post-park retry path.
    sticky.park(vec![pending]);
    let guard = bob.olm_machine().await;
    let e2ee = E2EE::new(guard.as_ref(), &bob.decryption_settings, false);
    retry_pending(sticky, &e2ee, None).await;
    assert_eq!(sticky.keyless_live().events.len(), 1);
    assert!(!sticky.has_pending());
    sticky.clear();
    sticky.activate_keyless();
    // Simulate an old retry re-parking after the room was left and rejoined.
    sticky.park(vec![PendingEvent {
        keyless_generation: generation,
        meta: classify(now_ms(), &raw).unwrap(),
        event: raw,
    }]);
    retry_pending(sticky, &e2ee, None).await;
    assert!(sticky.keyless_live().events.is_empty());
}

#[async_test]
async fn test_keyless_commit_releases_capacity_before_retry_cancellation() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_event().await;
    import_keys(&alice, &bob).await;
    // Isolate the queue from the background key stream. Use real decryption
    // metadata and two distinct pending allocations of the same envelope.
    let sticky = super::StickyEvents::new(room_id!("!ring:example.org").to_owned());
    let generation = sticky.keyless_live().generation;
    let pending = PendingEvent {
        keyless_generation: generation,
        meta: classify(now_ms(), &raw).unwrap(),
        event: raw,
    };
    let guard = bob.olm_machine().await;
    let e2ee = E2EE::new(guard.as_ref(), &bob.decryption_settings, false);
    let result = decrypt(&e2ee, sticky.room_id(), pending.clone()).await;
    let Decryption::Keyless(receipt) = result else { panic!("expected keyless SDK decryption") };
    drop(guard);
    let info = receipt.encryption_info().unwrap().clone();
    sticky.park(vec![pending.clone(), pending.clone()]);
    let batch = sticky.pending_snapshot(None);
    let mut updates = sticky.subscribe_keyless();
    let retry = async {
        let _retry = sticky.lock_pending_retries().await;
        sticky.finish_keyless(&batch[0], receipt.clone());
        std::future::pending::<()>().await;
    };
    let mut retry = Box::pin(retry);
    {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(retry.as_mut(), &mut context).is_pending());
    }
    // Cancel at the next await, before batch finalization.
    drop(retry);
    assert!(!updates.try_recv().unwrap().invalidated);
    let remaining = sticky.pending_snapshot(None);
    assert_eq!(remaining.len(), 1);
    assert!(Arc::ptr_eq(&remaining[0], &batch[1]));
    // A stale completion must not consume the other allocation.
    sticky.finish_keyless(&batch[0], receipt);
    assert_eq!(sticky.pending_snapshot(None).len(), 1);
    sticky.park(vec![pending.clone(); super::MAX_PENDING - 1]);
    assert_eq!(sticky.pending_snapshot(None).len(), super::MAX_PENDING);
    let snapshot = sticky.keyless_live();
    assert!(!snapshot.invalidated);
    assert_eq!(snapshot.generation, generation);
    assert_eq!(snapshot.events.len(), 1);
    assert!(Arc::ptr_eq(&info, snapshot.events[0].encryption_info().unwrap()));
    sticky.park(vec![pending]);
    assert!(updates.try_recv().unwrap().invalidated);
    assert!(sticky.keyless_live().invalidated);
    assert!(sticky.keyless_live().events.is_empty());
}

#[async_test]
async fn test_keyless_delayed_key_after_redaction_does_not_revive_receipt() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_event().await;
    let room = bob.get_room(room_id!("!ring:example.org")).unwrap();
    let sticky = room.sticky_events();
    process(&bob, &extension(raw)).await;
    sticky.redact_keyless(&"$ring:example.org".try_into().unwrap());
    import_keys(&alice, &bob).await;
    let guard = bob.olm_machine().await;
    let e2ee = E2EE::new(guard.as_ref(), &bob.decryption_settings, false);
    retry_pending(sticky, &e2ee, None).await;
    assert!(sticky.keyless_live().events.is_empty());
    assert!(!sticky.has_pending());
}

#[async_test]
async fn test_sticky_backup_selection_preserves_pending_until_the_key_arrives() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_member().await;
    let room = bob.get_room(room_id!("!ring:example.org")).unwrap();
    let sticky = room.sticky_events();
    let mut updates = sticky.subscribe();
    process(&bob, &extension(raw.clone())).await;
    process(&bob, &extension(raw.clone())).await;
    let selected = sticky.pending_backup_events();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].json().get(), raw.json().get());
    assert!(sticky.has_pending_decryption());
    assert!(sticky.live().is_empty());
    import_keys(&alice, &bob).await;
    let update = tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("membership should be visible after the room key arrives")
        .unwrap();
    assert_eq!(update.added.len(), 1);
    assert!(sticky.pending_backup_events().is_empty());
    assert_eq!(sticky.live().len(), 1);
}

#[async_test]
async fn test_keyed_late_room_key_commits_once_with_real_metadata() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_member().await;
    let room = bob.get_room(room_id!("!ring:example.org")).unwrap();
    let sticky = room.sticky_events();
    let mut updates = sticky.subscribe();
    process(&bob, &extension(raw)).await;
    assert!(sticky.live().is_empty());
    assert!(sticky.has_pending());

    import_keys(&alice, &bob).await;
    let update = tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("membership should be visible after the room key arrives")
        .unwrap();
    assert_eq!(update.added.len(), 1);
    assert!(update.updated.is_empty());
    assert_eq!(update.added[0].key.sticky_key, "slot");
    assert!(update.removed.is_empty());
    assert!(!sticky.has_pending());
    let live = sticky.live();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].event_id.as_str(), "$member:example.org");
    let info = live[0].encryption_info().unwrap();
    assert_ne!(info.verification_state, VerificationState::Verified);
    assert!(sticky.keyless_live().events.is_empty());

    let guard = bob.olm_machine().await;
    let e2ee = E2EE::new(guard.as_ref(), &bob.decryption_settings, false);
    retry_pending(sticky, &e2ee, None).await;
    assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
}

#[async_test]
async fn test_key_import_survives_cancellation_of_a_waiting_retry() {
    let bob = receiver().await;
    let (alice, raw) = encrypted_member().await;
    let room = bob.get_room(room_id!("!ring:example.org")).unwrap();
    let sticky = room.sticky_events();
    let mut updates = sticky.subscribe();
    let mut response = extension(raw.clone());
    let mut update = http::response::Room::new();
    update.timeline.push(raw);
    response.rooms.insert(room.room_id().to_owned(), update);
    process(&bob, &response).await;
    let before = sticky.pending_snapshot(None);
    assert_eq!(before.len(), 1);

    let update = tokio::time::timeout(Duration::from_secs(5), async {
        {
            let machine = bob.olm_machine().await;
            let e2ee = E2EE::new(machine.as_ref(), &bob.decryption_settings, false);
            let _busy = sticky.lock_pending_retries().await;
            let mut waiting = Box::pin(retry_pending(sticky, &e2ee, None));
            {
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(std::future::Future::poll(waiting.as_mut(), &mut cx).is_pending());
            }
            import_into_machine(&alice, machine.as_ref().unwrap()).await;
            drop(waiting);
            let after = sticky.pending_snapshot(None);
            assert_eq!(after.len(), 1);
            assert!(Arc::ptr_eq(&before[0], &after[0]));
            assert!(sticky.live().is_empty());
            assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
        }
        // No manual retry or second sync. Only the room-key stream can deliver.
        updates.recv().await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(update.added.len(), 1);
    assert_eq!(update.added[0].event_id.as_str(), "$member:example.org");
    assert!(update.updated.is_empty());
    assert!(update.removed.is_empty());
    assert!(update.added[0].encryption_info().is_some());
    assert!(!sticky.has_pending());
    assert_eq!(sticky.live().len(), 1);
}

#[async_test]
async fn test_classic_leave_clears_sliding_membership_and_pending_ciphertext() {
    assert_leave_clears_sticky(true).await;
}

#[async_test]
async fn test_direct_leave_clears_sliding_membership_and_pending_ciphertext() {
    assert_leave_clears_sticky(false).await;
}

async fn assert_leave_clears_sticky(classic_sync: bool) {
    use matrix_sdk_test::{LeftRoomBuilder, SyncResponseBuilder};

    let bob = receiver().await;
    let room_id = room_id!("!ring:example.org");
    let room = bob.get_room(room_id).unwrap();
    let sticky = room.sticky_events();
    let (_alice, raw) = encrypted_member().await;
    // Same event ID, distinct envelope. Only the exact repeat may collapse.
    let mut changed: serde_json::Value = serde_json::from_str(raw.json().get()).unwrap();
    changed["unsigned"]["msc4354_sticky_duration_ttl_ms"] = json!(55_000);
    let mut response = extension(raw.clone());
    let events = &mut response.extensions.sticky_events.rooms.get_mut(room_id).unwrap().events;
    events.push(Raw::from_json_string(changed.to_string()).unwrap());
    events.push(raw);
    let published: Raw<AnySyncTimelineEvent> = serde_json::from_value(json!({
        "type": "m.rtc.member", "sender": "@alice:example.org",
        "event_id": "$existing:example.org", "origin_server_ts": now_ms(),
        "content": { "msc4354_sticky_key": "existing", "application": "m.call" },
        "msc4354_sticky": { "duration_ms": 60_000 },
        "unsigned": { "msc4354_sticky_duration_ttl_ms": 60_000 },
    }))
    .unwrap();
    response.extensions.sticky_events.rooms.get_mut(room_id).unwrap().events.push(published);
    process(&bob, &response).await;
    assert_eq!(room.state(), crate::RoomState::Joined);
    assert_eq!(sticky.live().len(), 1);
    assert_eq!(sticky.pending_snapshot(None).len(), 2);
    let mut updates = sticky.subscribe();

    if classic_sync {
        let leave = SyncResponseBuilder::new()
            .add_left_room(LeftRoomBuilder::new(room_id))
            .build_sync_response();
        bob.receive_sync_response(leave).await.unwrap();
    } else {
        bob.room_left(room_id).await.unwrap();
    }
    assert_eq!(room.state(), crate::RoomState::Left);
    assert!(sticky.live().is_empty());
    assert!(!sticky.has_pending());
    assert!(sticky.keyless_live().invalidated);
    let update = updates.try_recv().unwrap();
    assert!(update.added.is_empty());
    assert!(update.updated.is_empty());
    assert_eq!(update.removed.len(), 1);
    assert_eq!(update.removed[0].0.sticky_key, "existing");
    assert!(matches!(update.removed[0].1, super::RemovalReason::RoomLeft));
    assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
}
