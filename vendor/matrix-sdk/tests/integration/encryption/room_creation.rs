// Adapted from matrix-org/matrix-rust-sdk 0.20.1 (Apache-2.0).
// SPDX-License-Identifier: Apache-2.0

use matrix_sdk::{
    Client, Room, SlidingSyncList, config::RequestConfig, encryption::EncryptionSettings,
    test_utils::mocks::MatrixMockServer,
};
use matrix_sdk_test::{JoinedRoomBuilder, async_test, event_factory::EventFactory};
use ruma::{
    RoomId, RoomVersionId,
    api::client::{room::create_room::v3::Request as CreateRoomRequest, sync::sync_events::v5},
    assign, device_id, event_id,
    events::{
        AnyGlobalAccountDataEvent, InitialStateEvent, StateEventType,
        room::{
            encryption::RoomEncryptionEventContent, history_visibility::HistoryVisibility,
            message::RoomMessageEventContent,
        },
    },
    mxc_uri, room_id,
    serde::Raw,
    user_id,
};

const MESSAGE: &str = "Synthetic message before the first sync";

/// Set up a client for Alice and let her create a room, enabling encryption
/// through the room's initial state.
async fn create_encrypted_room(server: &MatrixMockServer, configured: bool) -> (Client, Room) {
    let alice = server
        .client_builder_for_crypto_end_to_end(user_id!("@alice:localhost"), device_id!("ALICE"))
        .build()
        .await;
    alice.encryption().wait_for_e2ee_initialization_tasks().await;

    server.mock_create_room().expect_any_access_token().ok().mock_once().mount().await;

    let encryption = InitialStateEvent::new(
        Default::default(),
        RoomEncryptionEventContent::with_recommended_defaults(),
    );
    let request = assign!(CreateRoomRequest::new(), {
        initial_state: vec![Raw::new(&encryption).unwrap().cast()],
    });

    let room = if configured {
        let config = RequestConfig::new().disable_retry().disable_auth_refresh();
        let response = alice.send_create_room(request, config).await.unwrap();
        alice.get_room(&response.room_id).unwrap()
    } else {
        alice.create_room(request).await.unwrap()
    };
    assert!(room.encryption_state().is_encrypted());
    assert!(!room.is_state_partially_or_fully_synced());
    let saved = alice.state_store().get_room_infos(&Default::default()).await.unwrap();
    assert!(saved.iter().any(|info| {
        info.room_id() == room.room_id() && info.encryption_state().is_encrypted()
    }));

    (alice, room)
}

/// Send a message into the room and assert that it reached the server
/// encrypted.
async fn assert_message_is_sent_encrypted(server: &MatrixMockServer, alice: &Client, room: &Room) {
    let alice_user_id = alice.user_id().unwrap();
    let event_factory = EventFactory::new().room(room.room_id()).sender(alice_user_id);

    server
        .mock_get_members()
        .ok(vec![event_factory.member(alice_user_id).into_raw()])
        .mock_once()
        .mount()
        .await;

    let (event_receiver, mock) =
        server.mock_room_send().ok_with_capture(event_id!("$event"), alice_user_id);
    mock.mock_once().mount().await;

    room.send(RoomMessageEventContent::text_plain(MESSAGE))
        .await
        .expect("Alice should be able to send a message");

    let event = event_receiver.await.expect("The message should have been sent");
    let event_type = event.get_field::<String>("type").unwrap();

    assert_eq!(
        event_type.as_deref(),
        Some("m.room.encrypted"),
        "The message was sent unencrypted into an encrypted room"
    );
    assert!(!event.json().get().contains(MESSAGE), "The server should not see the plaintext body");
}

/// A message sent into a freshly created room, which had encryption enabled
/// via its initial state, must be encrypted, even if no sync for the room has
/// been received yet.
#[async_test]
async fn test_message_in_newly_created_encrypted_room_is_encrypted() {
    let server = MatrixMockServer::new().await;
    server.mock_crypto_endpoints_preset().await;

    // A server response cannot be the source of the initial encryption decision.
    server.mock_room_state_encryption().expect_any_access_token().plain().never().mount().await;

    let (alice, room) = create_encrypted_room(&server, false).await;

    assert_message_is_sent_encrypted(&server, &alice, &room).await;
}

/// A message sent into a freshly created room, which had encryption enabled
/// via its initial state, must be encrypted, even if the server sent us a
/// sync response for the room which doesn't contain the `m.room.encryption`
/// event.
///
/// Such a response might be computed while the room is still being created.
/// Since we requested the `m.room.encryption` event, the response marks the
/// encryption state of the room as synced, and the missing event makes the
/// room look unencrypted.
#[async_test]
async fn test_message_in_newly_created_encrypted_room_is_encrypted_after_incomplete_sync() {
    let server = MatrixMockServer::new().await;
    server.mock_crypto_endpoints_preset().await;

    let (alice, room) = create_encrypted_room(&server, true).await;
    let room_id: &RoomId = room_id!("!room:example.org");
    assert_eq!(room.room_id(), room_id);

    // The server sends us a sliding sync response for the new room. We
    // requested the `m.room.encryption` state event, but the response doesn't
    // contain it.
    let alice_user_id = alice.user_id().unwrap();
    let event_factory = EventFactory::new().room(room_id).sender(alice_user_id);

    let sliding_sync_room = assign!(v5::response::Room::new(), {
        initial: Some(true),
        required_state: vec![
            event_factory.create(alice_user_id, RoomVersionId::V11).into_raw_sync_state(),
            event_factory.member(alice_user_id).into_raw_sync_state(),
        ],
    });
    let mut response = v5::Response::new("pos".to_owned());
    response.rooms.insert(room_id.to_owned(), sliding_sync_room);

    server
        .mock_sliding_sync()
        .ok_and_run(
            &alice,
            |builder| {
                builder.add_list(
                    SlidingSyncList::builder("all")
                        .required_state(vec![(StateEventType::RoomEncryption, "".to_owned())]),
                )
            },
            response,
        )
        .await;

    assert!(room.is_state_partially_or_fully_synced());
    assert!(room.encryption_state().is_encrypted());
    assert_message_is_sent_encrypted(&server, &alice, &room).await;
}

/// A verification invite to a former DM member must skip history sharing,
/// even when ordinary invitations share keys and the room has shareable keys.
#[async_test]
async fn test_verification_request_does_not_share_history() {
    let server = MatrixMockServer::new().await;
    server.mock_crypto_endpoints_preset().await;
    let alice_id = user_id!("@alice:localhost");
    let bob_id = user_id!("@bob:localhost");
    let room_id = room_id!("!dm:localhost");
    let settings = EncryptionSettings { auto_enable_cross_signing: true, ..Default::default() };
    let alice = server
        .client_builder_for_crypto_end_to_end(alice_id, device_id!("ALICE"))
        .on_builder(|b| {
            b.with_enable_share_history_on_invite(true).with_encryption_settings(settings)
        })
        .build()
        .await;
    let bob = server
        .client_builder_for_crypto_end_to_end(bob_id, device_id!("BOB"))
        .on_builder(|b| b.with_encryption_settings(settings))
        .build()
        .await;
    alice.encryption().wait_for_e2ee_initialization_tasks().await;
    bob.encryption().wait_for_e2ee_initialization_tasks().await;
    server.exchange_e2ee_identities(&alice, &bob).await;
    let identity = alice.encryption().request_user_identity(bob_id).await.unwrap().unwrap();
    assert!(alice.encryption().get_user_identity(alice_id).await.unwrap().is_some());

    // Alice still lists the DM, but only Alice is currently a member.
    let events = EventFactory::new().room(room_id).sender(alice_id);
    server
        .mock_sync()
        .ok_and_run(&alice, |builder| {
            let direct = serde_json::json!({
                "type": "m.direct", "content": { (bob_id.as_str()): [room_id] }
            });
            let direct: Raw<AnyGlobalAccountDataEvent> = serde_json::from_value(direct).unwrap();
            builder.add_global_account_data(direct);
            builder.add_joined_room(
                JoinedRoomBuilder::new(room_id)
                    .add_state_event(events.create(alice_id, RoomVersionId::V11))
                    .add_state_event(events.room_encryption())
                    .add_state_event(events.room_history_visibility(HistoryVisibility::Shared)),
            );
        })
        .await;
    let room = alice.get_dm_room(bob_id).unwrap();
    assert_eq!(room.room_id(), room_id);
    server.mock_get_members().ok(vec![events.member(alice_id).into_raw()]).mount().await;
    server.mock_room_send().ok(event_id!("$prior")).mock_once().mount().await;
    room.send(RoomMessageEventContent::text_plain(MESSAGE)).await.unwrap();
    {
        let machine = alice.olm_machine_for_testing().await;
        let store = machine.as_ref().unwrap().store();
        let bundle = store.build_room_key_bundle(room_id).await.unwrap();
        assert!(!bundle.room_keys.is_empty());
    }

    server.mock_authenticated_media_config().ok_default().mount().await;
    server.mock_upload().ok(mxc_uri!("mxc://localhost/bundle")).never().mount().await;
    server.mock_invite_user_by_id().ok().mock_once().mount().await;
    server.mock_room_send().ok(event_id!("$verification")).mock_once().mount().await;
    identity.request_verification().await.unwrap();
}
