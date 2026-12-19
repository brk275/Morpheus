// Copyright 2026 Morpheus contributors.
// SPDX-License-Identifier: Apache-2.0

//! Exercise the path-patched crypto crate through the SDK's locked dependency
//! graph. Both machines are ephemeral. No login, server or key files are used.

use matrix_sdk_base::crypto::{
    OlmMachine,
    types::{CrossSigningKey, MasterPubkey, SelfSigningPubkey, UserSigningPubkey},
};
use matrix_sdk_test::{async_test, ruma_response_from_json};
use ruma::{TransactionId, api::client::keys::get_keys::v3::Response, device_id, user_id};
use serde_json::json;

#[async_test]
async fn test_cross_signing_roles_require_one_key() {
    let user = user_id!("@alice:example.org");
    let source = OlmMachine::new(user, device_id!("SOURCE")).await;
    let keys = source.bootstrap_cross_signing(false).await.unwrap().upload_signing_keys_req;
    let master = keys.master_key.unwrap();
    let devices = keys.self_signing_key.unwrap();
    let users = keys.user_signing_key.unwrap();

    fn check<T: TryFrom<CrossSigningKey>>(mut key: CrossSigningKey, extra: &CrossSigningKey) {
        assert!(T::try_from(key.clone()).is_ok());
        let (id, value) = extra.keys.iter().next().unwrap();
        assert!(key.keys.insert(id.clone(), value.clone()).is_none());
        assert!(T::try_from(key.clone()).is_err());
        key.keys = Default::default();
        assert!(T::try_from(key).is_err());
    }

    check::<MasterPubkey>(master.clone(), &devices);
    check::<SelfSigningPubkey>(devices, &master);
    check::<UserSigningPubkey>(users, &master);
}

#[async_test]
async fn test_recovery_needs_the_matching_private_master() {
    let user = user_id!("@alice:example.org");
    let source = OlmMachine::new(user, device_id!("SOURCE")).await;
    let target = OlmMachine::new(user, device_id!("TARGET")).await;
    let keys = source.bootstrap_cross_signing(false).await.unwrap().upload_signing_keys_req;
    let response: Response = ruma_response_from_json(&json!({
        "device_keys": {},
        "failures": {},
        "master_keys": { user: keys.master_key.unwrap() },
        "self_signing_keys": { user: keys.self_signing_key.unwrap() },
        "user_signing_keys": { user: keys.user_signing_key.unwrap() }
    }));
    target.mark_request_as_sent(&TransactionId::new(), &response).await.unwrap();

    async fn verified(machine: &OlmMachine) -> bool {
        machine.get_identity(machine.user_id(), None).await.unwrap().unwrap().is_verified()
    }

    assert!(!verified(&target).await);
    let empty = target.import_cross_signing_keys(Default::default()).await.unwrap();
    assert!(!empty.has_master);
    assert!(!verified(&target).await);

    let mut partial = source.export_cross_signing_keys().await.unwrap().unwrap();
    let mut master = matrix_sdk_base::crypto::store::types::CrossSigningKeyExport::default();
    master.master_key = partial.master_key.take();
    let status = target.import_cross_signing_keys(partial).await.unwrap();
    assert!(!status.has_master && status.has_self_signing && status.has_user_signing);
    assert!(!verified(&target).await);

    let restored = target.import_cross_signing_keys(master).await.unwrap();
    assert!(restored.has_master);
    assert!(verified(&target).await);
}
