// Copyright 2026 Morpheus contributors
// SPDX-License-Identifier: AGPL-3.0-only

//! One immutable auth contract and terminal admission latch for one call.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use matrix_rtc_core::{JoinedMembership, RtcTransport};
use matrix_rtc_transport::keys::KeyGeneration;
use matrix_rtc_transport::{OwnMemberClaims, livekit::LiveKitAuthDialect};
use tokio::sync::watch;

use crate::engine::{CallAdmission, EngineHandle};

// No eviction: losing an old binding could make a retained key alias unsafe.
// Exceeding these call-scoped bounds is an explicit terminal refusal.
const MAX_IDENTITY_BINDINGS: usize = 4_096;
const MAX_IDENTITY_FIELD_BYTES: usize = 1_024;
const MAX_IDENTITY_BYTES: usize = 4 * 1_024 * 1_024;

#[derive(Clone, PartialEq, Eq)]
struct Owner {
    user: String,
    device: String,
    member: String,
}

struct GenerationBinding {
    member: String,
    membership_ts: Option<u64>,
    publication: String,
    lease: KeyGeneration,
}

#[derive(Default)]
struct Bindings {
    members: BTreeMap<String, Owner>,
    identities: BTreeMap<String, Owner>,
    current: BTreeMap<String, GenerationBinding>,
    // Ephemeral verified snapshot attribution; immutable ownership excludes time.
    timestamps: BTreeMap<String, Option<u64>>,
    publications: BTreeMap<String, String>,
}

pub(super) struct AuthGuard {
    dialect: LiveKitAuthDialect,
    own_transport: Option<RtcTransport>,
    format: matrix_rtc_core::compat::MembershipFormat,
    own: Owner,
    memberships: watch::Receiver<Vec<JoinedMembership>>,
    pub(super) active: Arc<AtomicBool>,
    history: Mutex<Bindings>,
    seeded: AtomicBool,
    engine: Mutex<Option<EngineHandle>>,
}

impl Owner {
    fn valid(&self) -> bool {
        [&self.user, &self.device, &self.member]
            .iter()
            .all(|field| !field.is_empty() && field.len() <= MAX_IDENTITY_FIELD_BYTES)
    }

    fn same_principal(&self, other: &Self) -> bool {
        self.user == other.user && self.device == other.device
    }

    fn bytes(&self) -> usize {
        self.user.len() + self.device.len() + self.member.len()
    }
}

impl Bindings {
    fn bytes(&self) -> usize {
        self.members
            .iter()
            .chain(self.identities.iter())
            .map(|(key, owner)| key.len() + owner.bytes())
            .sum::<usize>()
            + self
                .current
                .iter()
                .map(|(id, value)| {
                    id.len()
                        + value.member.len()
                        + value.publication.len()
                        + std::mem::size_of::<Option<u64>>()
                })
                .sum::<usize>()
            + self
                .timestamps
                .keys()
                .map(|id| id.len() + std::mem::size_of::<Option<u64>>())
                .sum::<usize>()
            + self
                .publications
                .iter()
                .map(|(id, scope)| id.len() + scope.len())
                .sum::<usize>()
    }

    #[cfg(test)]
    fn extend_checked(&mut self, next: Bindings) -> bool {
        self.extend_owners(&next, false)
    }

    fn extend_owners(&mut self, next: &Bindings, _legacy: bool) -> bool {
        let members = next
            .members
            .iter()
            .filter(|(key, _)| !self.members.contains_key(*key));
        let identities = next
            .identities
            .iter()
            .filter(|(key, _)| !self.identities.contains_key(*key));
        let new_members = members.clone().count();
        let new_identities = identities.clone().count();
        let added_bytes: usize = members
            .chain(identities)
            .map(|(key, owner)| key.len() + owner.bytes())
            .sum();
        let valid = self.members.len() + new_members <= MAX_IDENTITY_BINDINGS
            && self.identities.len() + new_identities <= MAX_IDENTITY_BINDINGS
            && self.bytes() + added_bytes <= MAX_IDENTITY_BYTES
            && next
                .members
                .iter()
                .all(|(id, owner)| self.members.get(id).is_none_or(|held| held == owner))
            && next.identities.iter().all(|(id, owner)| {
                self.identities.get(id).is_none_or(|held| {
                    held == owner
                        || (id == &format!("{}:{}", owner.user, owner.device)
                            && held.same_principal(owner))
                })
            });
        if valid {
            for (id, owner) in &next.members {
                self.members
                    .entry(id.clone())
                    .or_insert_with(|| owner.clone());
            }
            for (id, owner) in &next.identities {
                self.identities
                    .entry(id.clone())
                    .or_insert_with(|| owner.clone());
            }
        }
        valid
    }

    fn reconcile(&mut self, next: &Bindings) -> bool {
        // Only the borrowed core callback (or once-only initial seed) reaches
        // this transition. Membership ids can legitimately return, but every
        // old lease stays revoked; a returning id receives a fresh lease.
        for (identity, held) in &self.current {
            if !next.identities.contains_key(identity) {
                held.lease.active.store(false, Ordering::Release);
            }
        }
        for (identity, owner) in &next.identities {
            let membership_ts = next.timestamps[identity];
            let publication = &next.publications[identity];
            let held = self.current.get(identity);
            if held.is_some_and(|held| {
                held.member == owner.member
                    && held.membership_ts == membership_ts
                    && &held.publication == publication
                    && held.lease.active.load(Ordering::Acquire)
            }) {
                continue;
            }
            let extra = match held {
                Some(held) => {
                    self.bytes() - held.member.len() - held.publication.len()
                        + owner.member.len()
                        + publication.len()
                }
                None => {
                    self.bytes()
                        + identity.len()
                        + owner.member.len()
                        + publication.len()
                        + std::mem::size_of::<Option<u64>>()
                }
            };
            if extra > MAX_IDENTITY_BYTES {
                return false;
            }
            let serial = match self.current.get(identity) {
                Some(held) => {
                    held.lease.active.store(false, Ordering::Release);
                    Arc::clone(&held.lease.serial)
                }
                None => Arc::new(tokio::sync::Mutex::new(())),
            };
            self.current.insert(
                identity.clone(),
                GenerationBinding {
                    member: owner.member.clone(),
                    membership_ts,
                    publication: publication.clone(),
                    lease: KeyGeneration {
                        active: Arc::new(AtomicBool::new(true)),
                        serial,
                    },
                },
            );
        }
        true
    }
}

impl AuthGuard {
    pub(super) fn new(
        dialect: LiveKitAuthDialect,
        own_transport: Option<RtcTransport>,
        format: matrix_rtc_core::compat::MembershipFormat,
        own: OwnMemberClaims,
        memberships: watch::Receiver<Vec<JoinedMembership>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            dialect,
            own_transport,
            format,
            own: Owner {
                user: own.user_id,
                device: own.device_id,
                member: own.member_id,
            },
            memberships,
            active: Arc::new(AtomicBool::new(true)),
            history: Mutex::new(Bindings::default()),
            seeded: AtomicBool::new(false),
            engine: Mutex::new(None),
        })
    }

    fn fail(&self) {
        if self.active.swap(false, Ordering::AcqRel) {
            let engine = self
                .engine
                .lock()
                .expect("auth guard mutex poisoned")
                .clone();
            if let Some(engine) = engine {
                engine.reject_identity_contract();
            }
        }
    }

    fn malformed_livekit(transport: &RtcTransport) -> bool {
        matches!(
            transport,
            RtcTransport::Unsupported(raw)
                if matches!(raw.transport_type.as_str(), "livekit" | "m.livekit")
        )
    }

    pub(super) fn include_member(&self, member: &JoinedMembership) -> bool {
        member.sender != self.own.user
            || member.origin.sender_device_id() != Some(self.own.device.as_str())
            || member.member_id == self.own.member
    }

    fn derive(&self, snapshot: &[JoinedMembership]) -> Option<Bindings> {
        if !self.own.valid() || snapshot.len() > MAX_IDENTITY_BINDINGS {
            return None;
        }
        let mut snapshot_bytes = self.own.bytes();
        for member in snapshot {
            let device = member.origin.sender_device_id()?;
            for field in [member.sender.as_str(), device, member.member_id.as_str()] {
                if field.is_empty() || field.len() > MAX_IDENTITY_FIELD_BYTES {
                    return None;
                }
                snapshot_bytes += field.len();
                if snapshot_bytes > MAX_IDENTITY_BYTES {
                    return None;
                }
            }
        }
        let mut bindings = Bindings::default();
        let own_identity =
            self.dialect
                .identity(&self.own.user, &self.own.device, &self.own.member)?;
        bindings
            .members
            .insert(self.own.member.clone(), self.own.clone());
        bindings.timestamps.insert(own_identity.clone(), None);
        let own_publication = match &self.own_transport {
            Some(transport) => {
                let (dialect, publication) =
                    self.publication(&self.own.user, std::slice::from_ref(transport))?;
                if dialect != self.dialect {
                    return None;
                }
                publication
            }
            None => "receive-only".to_owned(),
        };
        bindings
            .publications
            .insert(own_identity.clone(), own_publication.clone());
        bindings.identities.insert(own_identity, self.own.clone());
        for member in snapshot {
            if member.transports.iter().any(Self::malformed_livekit) {
                return None;
            }
            let owner = Owner {
                user: member.sender.clone(),
                device: member.origin.sender_device_id()?.to_owned(),
                member: member.member_id.clone(),
            };
            if bindings
                .members
                .get(&owner.member)
                .is_some_and(|held| held != &owner)
            {
                return None;
            }
            bindings.members.insert(owner.member.clone(), owner.clone());
            // A stale membership of our own exact device cannot own this join's
            // media. Keep its immutable identity history, omit its roster/keys.
            if !self.include_member(member) {
                continue;
            }
            // Receive-only members have no publisher identity or media keys.
            if !member
                .transports
                .iter()
                .any(|transport| transport.is_livekit())
            {
                continue;
            }
            let (dialect, publication) = self.publication(&owner.user, &member.transports)?;
            dialect
                .validate_slot(&crate::attach::token_slot_id(self.format, &member.slot_id))
                .ok()?;
            if owner == self.own && (dialect != self.dialect || publication != own_publication) {
                return None;
            }
            let identity = dialect.identity(&owner.user, &owner.device, &owner.member)?;
            if bindings
                .identities
                .get(&identity)
                .is_some_and(|held| held != &owner)
            {
                return None;
            }
            let timestamp = if owner == self.own {
                None
            } else {
                member.membership_ts
            };
            if bindings
                .timestamps
                .get(&identity)
                .is_some_and(|held| *held != timestamp)
            {
                return None;
            }
            bindings.timestamps.insert(identity.clone(), timestamp);
            bindings.publications.insert(identity.clone(), publication);
            bindings.identities.insert(identity, owner);
        }
        (bindings.bytes() <= MAX_IDENTITY_BYTES).then_some(bindings)
    }

    /// One exact publisher identity contract per membership. Multiple endpoints
    /// with the same contract are permitted, but a single membership cannot
    /// ambiguously own both a legacy and a CSAPI identity. No alias fallback.
    fn publication(
        &self,
        user: &str,
        transports: &[RtcTransport],
    ) -> Option<(LiveKitAuthDialect, String)> {
        if transports.len() > 16 {
            return None;
        }
        let historical = self.dialect == LiveKitAuthDialect::DirectDraft;
        let mut selected = None;
        let mut endpoints = Vec::new();
        for transport in transports {
            let (kind, endpoint, server_name) = match transport {
                RtcTransport::LiveKit(t) => ("service", t.livekit_service_url.as_str(), None),
                RtcTransport::LiveKitCsApi(t) => {
                    ("csapi", t.url.as_str(), t.server_name.as_deref())
                }
                _ if Self::malformed_livekit(transport) => return None,
                _ => continue,
            };
            if endpoint.is_empty() || endpoint.len() > MAX_IDENTITY_FIELD_BYTES {
                return None;
            }
            if server_name.is_some_and(|server| {
                server.is_empty()
                    || server.len() > MAX_IDENTITY_FIELD_BYTES
                    || matrix_rtc_transport::livekit::publisher_server_name(&format!(
                        "@publisher:{server}"
                    ))
                    .is_none()
            }) {
                return None;
            }
            let dialect = LiveKitAuthDialect::for_transport(transport, historical)?;
            if selected.is_some_and(|held| held != dialect) {
                return None;
            }
            selected = Some(dialect);
            endpoints.push((kind, endpoint, server_name));
        }
        // Preference order determines the selected transport in the pool.
        // Reordering publications is therefore an epoch change too.
        // Debug quoting length-preserves and escapes every bounded field;
        // this is an internal epoch discriminator, never a wire identity.
        let scope = format!("{user:?}{endpoints:?}");
        Some((selected?, scope))
    }

    /// The only pre-install transition. The view is borrowed and bounded; a
    /// second call cannot seed a newer or older view into an installed guard.
    pub(super) fn seed_initial(&self) -> bool {
        if self.seeded.swap(true, Ordering::AcqRel) {
            return self.active.load(Ordering::Acquire);
        }
        let initial = self.memberships.borrow();
        self.on_core_snapshot(&initial)
    }

    pub(super) fn admit(&self, snapshot: &[JoinedMembership]) -> bool {
        self.admit_view(snapshot, false)
    }

    pub(super) fn on_core_snapshot(&self, snapshot: &[JoinedMembership]) -> bool {
        self.admit_view(snapshot, true)
    }

    fn admit_view(&self, snapshot: &[JoinedMembership], authoritative: bool) -> bool {
        if !self.active.load(Ordering::Acquire) {
            return false;
        }
        let Some(bindings) = self.derive(snapshot) else {
            self.fail();
            return false;
        };
        let accepted = {
            let mut history = self.history.lock().expect("auth history mutex poisoned");
            history.extend_owners(&bindings, self.dialect == LiveKitAuthDialect::LegacyService)
                && (!authoritative || history.reconcile(&bindings))
        };
        if !accepted {
            self.fail();
        }
        accepted && self.active.load(Ordering::Acquire)
    }

    pub(super) fn member_lease(
        &self,
        identity: &str,
        member: &str,
        membership_ts: Option<u64>,
    ) -> Option<KeyGeneration> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let history = self.history.lock().expect("auth history mutex poisoned");
        let held = history.current.get(identity)?;
        if held.member != member
            || held.membership_ts != membership_ts
            || !held.lease.active.load(Ordering::Acquire)
        {
            return None;
        }
        Some(held.lease.clone())
    }

    pub(super) fn map(
        &self,
        user: &str,
        device: &str,
        member: &str,
        observation: Option<&[JoinedMembership]>,
    ) -> Option<String> {
        let current;
        let snapshot = match observation {
            Some(snapshot) => snapshot,
            None => {
                current = self.memberships.borrow();
                &current
            }
        };
        // Both optional slices and watch views are observations, not temporal
        // authority. They may validate immutable ownership but never reconcile
        // epochs or resurrect/revoke another participation's lease.
        if !self.admit(snapshot) {
            return None;
        }
        if [user, device, member]
            .iter()
            .any(|field| field.is_empty() || field.len() > MAX_IDENTITY_FIELD_BYTES)
        {
            self.fail();
            return None;
        }
        let target = Owner {
            user: user.into(),
            device: device.into(),
            member: member.into(),
        };
        // A key can beat its membership. Retain its immutable tuple ownership
        // without guessing any publisher identity from the local auth choice.
        let mut tuple = Bindings::default();
        tuple.members.insert(member.into(), target.clone());
        if !self
            .history
            .lock()
            .expect("auth history mutex poisoned")
            .extend_owners(&tuple, false)
        {
            self.fail();
            return None;
        }
        let own = user == self.own.user && device == self.own.device && member == self.own.member;
        let (dialect, publication) = if own {
            match &self.own_transport {
                Some(transport) => self.publication(user, std::slice::from_ref(transport))?,
                None => (self.dialect, "receive-only".to_owned()),
            }
        } else {
            let entry = snapshot.iter().find(|entry| {
                entry.sender == user
                    && entry.member_id == member
                    && entry.origin.sender_device_id() == Some(device)
                    && self.include_member(entry)
            })?;
            self.publication(user, &entry.transports)?
        };
        let identity = dialect.identity(user, device, member)?;
        let mut binding = Bindings::default();
        binding.members.insert(member.into(), target.clone());
        binding.identities.insert(identity.clone(), target);
        let accepted = self
            .history
            .lock()
            .expect("auth history mutex poisoned")
            .extend_owners(&binding, self.dialect == LiveKitAuthDialect::LegacyService);
        if !accepted {
            self.fail();
            return None;
        }
        let present = snapshot.iter().any(|entry| {
            entry.sender == user
                && entry.member_id == member
                && entry.origin.sender_device_id() == Some(device)
                && self.include_member(entry)
        });
        let membership_ts = if own {
            None
        } else {
            snapshot
                .iter()
                .find(|entry| entry.member_id == member)?
                .membership_ts
        };
        if (!own && !present)
            || self
                .member_lease(&identity, member, membership_ts)
                .is_none()
        {
            return None;
        }
        if self
            .history
            .lock()
            .expect("auth history mutex poisoned")
            .current
            .get(&identity)
            .is_none_or(|held| held.publication != publication)
        {
            return None;
        }
        Some(identity)
    }

    pub(super) fn admission(self: &Arc<Self>) -> CallAdmission {
        let check = Arc::clone(self);
        let include = Arc::clone(self);
        let bind = Arc::clone(self);
        CallAdmission {
            active: Arc::clone(&self.active),
            check: Arc::new(move |snapshot| check.admit(snapshot)),
            include: Arc::new(move |member| include.include_member(member)),
            bind: Arc::new(move |engine| {
                *bind.engine.lock().expect("auth guard mutex poisoned") = Some(engine.clone());
                if !bind.active.load(Ordering::Acquire) {
                    engine.reject_identity_contract();
                }
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_rtc_core::EventOrigin;

    fn member(user: &str, device: Option<&str>, id: &str) -> JoinedMembership {
        JoinedMembership {
            room_id: "!room:example.org".into(),
            slot_id: "m.call#ROOM".into(),
            sender: user.into(),
            origin: EventOrigin::encrypted(device.map(str::to_owned)),
            sticky_key: id.into(),
            member_id: id.into(),
            membership_event_id: None,
            membership_ts: None,
            origin_server_ts: None,
            application: "m.call".into(),
            transports: vec![RtcTransport::LiveKit(matrix_rtc_core::LiveKitTransport {
                livekit_service_url: "https://auth.example.org".into(),
            })],
            can_subscribe: Vec::new(),
        }
    }

    fn guard() -> Arc<AuthGuard> {
        let (_tx, rx) = watch::channel(Vec::new());
        let guard = AuthGuard::new(
            LiveKitAuthDialect::LegacyService,
            Some(RtcTransport::LiveKit(matrix_rtc_core::LiveKitTransport {
                livekit_service_url: "https://auth.example.org".into(),
            })),
            matrix_rtc_core::compat::MembershipFormat::Current,
            OwnMemberClaims {
                user_id: "@alice:example.org".into(),
                device_id: "ALICE".into(),
                member_id: "alice-member".into(),
            },
            rx,
        );
        assert!(guard.seed_initial());
        guard
    }

    #[test]
    fn standard_mixed_publishers_derive_only_their_own_attested_contract() {
        let guard = guard();
        let bob = member("@bob:example.org", Some("BOB"), "bob");
        let mut carol = member("@carol:elsewhere.test", Some("CAROL"), "carol");
        carol.transports = vec![RtcTransport::LiveKitCsApi(
            matrix_rtc_core::LiveKitCsApiTransport {
                url: "wss://media.elsewhere.test".into(),
                server_name: None,
            },
        )];
        let snapshot = vec![bob, carol];
        assert!(guard.on_core_snapshot(&snapshot));
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "bob", Some(&snapshot)),
            Some("@bob:example.org:BOB".into())
        );
        assert_eq!(
            guard.map("@carol:elsewhere.test", "CAROL", "carol", Some(&snapshot)),
            Some(matrix_rtc_transport::livekit::identity::csapi_identity(
                "@carol:elsewhere.test",
                "carol"
            ))
        );
        assert_eq!(
            guard.map("@carol:elsewhere.test", "WRONG", "carol", Some(&snapshot)),
            None
        );
    }

    #[test]
    fn publication_change_revokes_old_lease_and_old_observation_cannot_restore_it() {
        let guard = guard();
        let first = member("@bob:example.org", Some("BOB"), "bob");
        assert!(guard.on_core_snapshot(std::slice::from_ref(&first)));
        let old = guard
            .member_lease("@bob:example.org:BOB", "bob", None)
            .unwrap();
        let mut next = first.clone();
        next.transports = vec![RtcTransport::LiveKit(matrix_rtc_core::LiveKitTransport {
            livekit_service_url: "https://other.example.org".into(),
        })];
        assert!(guard.on_core_snapshot(std::slice::from_ref(&next)));
        assert!(!old.active.load(Ordering::Acquire));
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "bob", Some(&[first])),
            None
        );
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "bob", Some(&[next])),
            Some("@bob:example.org:BOB".into())
        );
        assert!(guard.active.load(Ordering::Acquire));
    }

    #[test]
    fn ambiguous_publisher_contract_or_cross_device_member_reuse_is_terminal() {
        let guard = guard();
        let mut bob = member("@bob:example.org", Some("BOB"), "bob");
        bob.transports.push(RtcTransport::LiveKitCsApi(
            matrix_rtc_core::LiveKitCsApiTransport {
                url: "wss://other.example.org".into(),
                server_name: None,
            },
        ));
        assert!(!guard.on_core_snapshot(&[bob]));
        assert!(!guard.active.load(Ordering::Acquire));
    }

    #[test]
    fn historical_direct_scope_is_explicit_and_cannot_adopt_a_modern_publisher() {
        let (_tx, rx) = watch::channel(Vec::new());
        let guard = AuthGuard::new(
            LiveKitAuthDialect::DirectDraft,
            Some(RtcTransport::LiveKit(matrix_rtc_core::LiveKitTransport {
                livekit_service_url: "https://auth.example.org".into(),
            })),
            matrix_rtc_core::compat::MembershipFormat::Current,
            OwnMemberClaims {
                user_id: "@alice:example.org".into(),
                device_id: "ALICE".into(),
                member_id: "alice-member".into(),
            },
            rx,
        );
        assert!(guard.seed_initial());
        let bob = member("@bob:example.org", Some("BOB"), "bob");
        assert!(guard.on_core_snapshot(std::slice::from_ref(&bob)));
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "bob", Some(&[bob])),
            Some(
                matrix_rtc_transport::livekit::identity::pseudonymous_identity(
                    "@bob:example.org",
                    "BOB",
                    "bob"
                )
            )
        );
        let mut modern = member("@carol:elsewhere.test", Some("CAROL"), "carol");
        modern.transports = vec![RtcTransport::LiveKitCsApi(
            matrix_rtc_core::LiveKitCsApiTransport {
                url: "wss://media.elsewhere.test".into(),
                server_name: None,
            },
        )];
        assert!(!guard.on_core_snapshot(&[modern]));
        assert!(!guard.active.load(Ordering::Acquire));
    }

    #[test]
    fn pending_absence_can_resolve_without_rejecting_the_call() {
        let guard = guard();
        assert_eq!(guard.map("@bob:example.org", "BOB", "bob", Some(&[])), None);
        assert!(guard.active.load(Ordering::Acquire));
        let bob = member("@bob:example.org", Some("BOB"), "bob");
        assert!(guard.on_core_snapshot(std::slice::from_ref(&bob)));
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "bob", Some(&[bob])),
            Some("@bob:example.org:BOB".into())
        );
    }

    #[test]
    fn previously_verified_absent_tuple_cannot_replay_under_a_new_owner() {
        let guard = guard();
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "shared", Some(&[])),
            None
        );
        assert!(!guard.on_core_snapshot(&[member(
            "@mallory:example.org",
            Some("MALLORY"),
            "shared"
        )]));
        assert!(!guard.active.load(Ordering::Acquire));
        let present = self::guard();
        let replacement = member("@mallory:example.org", Some("MALLORY"), "shared");
        assert_eq!(
            present.map("@bob:example.org", "BOB", "shared", Some(&[replacement])),
            None
        );
        assert!(!present.active.load(Ordering::Acquire));
    }

    #[test]
    fn history_and_snapshot_bounds_refuse_without_eviction() {
        let guard = guard();
        let too_long = "x".repeat(MAX_IDENTITY_FIELD_BYTES + 1);
        assert!(!guard.on_core_snapshot(&[member("@bob:example.org", Some("BOB"), &too_long)]));
        let snapshot = self::guard();
        let bob = member("@bob:example.org", Some("BOB"), "bob");
        assert!(!snapshot.on_core_snapshot(&vec![bob; MAX_IDENTITY_BINDINGS + 1]));
        let mut bindings = Bindings::default();
        let owner = Owner {
            user: "u".into(),
            device: "d".into(),
            member: "m".into(),
        };
        for index in 0..MAX_IDENTITY_BINDINGS {
            bindings.members.insert(index.to_string(), owner.clone());
        }
        let mut next = Bindings::default();
        next.members.insert("another".into(), owner.clone());
        assert!(!bindings.extend_checked(next));
        assert_eq!(bindings.members.len(), MAX_IDENTITY_BINDINGS);
        let mut bytes = Bindings::default();
        for index in 0..1_000 {
            let large = Owner {
                user: "u".repeat(1_024),
                device: "d".repeat(1_024),
                member: index.to_string(),
            };
            bytes.members.insert(index.to_string(), large.clone());
            bytes.identities.insert(format!("alias{index}"), large);
        }
        assert!(bytes.bytes() < MAX_IDENTITY_BYTES);
        let mut next = Bindings::default();
        for index in 1_000..1_030 {
            let large = Owner {
                user: "u".repeat(1_024),
                device: "d".repeat(1_024),
                member: index.to_string(),
            };
            next.members.insert(index.to_string(), large.clone());
            next.identities.insert(format!("alias{index}"), large);
        }
        assert!(!bytes.extend_checked(next));
        assert_eq!(bytes.members.len(), 1_000);
    }

    #[test]
    fn own_alias_is_reserved_before_echo_and_refusal_is_latched() {
        let guard = guard();
        let collision = member("@mallory:example.org", Some("MALLORY"), "alice-member");
        assert!(!guard.on_core_snapshot(&[collision]));
        assert!(!guard.on_core_snapshot(&[]));
        assert_eq!(
            guard.map("@alice:example.org", "ALICE", "alice-member", Some(&[])),
            None
        );
    }

    #[test]
    fn malformed_livekit_publication_cannot_hide_beside_a_valid_one() {
        for kind in ["m.livekit", "livekit"] {
            let guard = guard();
            let mut bob = member("@bob:example.org", Some("BOB"), "bob");
            let raw = matrix_rtc_core::RawRtcTransport {
                transport_type: kind.into(),
                extra_fields: BTreeMap::new(),
            };
            bob.transports.push(raw.into_typed());
            assert!(!guard.on_core_snapshot(&[bob]));
            assert!(!guard.on_core_snapshot(&[]));
        }
    }

    #[test]
    fn duplicate_aliases_on_different_foci_are_still_ambiguous() {
        let guard = guard();
        let mut bob = member("@bob:example.org", Some("BOB"), "bob");
        let mut duplicate = member("@bob:example.org", Some("BOB"), "other-bob");
        bob.transports = vec![RtcTransport::LiveKit(matrix_rtc_core::LiveKitTransport {
            livekit_service_url: "https://first.example.org".into(),
        })];
        duplicate.transports = vec![RtcTransport::LiveKit(matrix_rtc_core::LiveKitTransport {
            livekit_service_url: "https://second.example.org".into(),
        })];
        assert!(!guard.on_core_snapshot(&[bob, duplicate]));
    }

    #[test]
    fn initial_seed_is_once_and_mapper_views_never_advance_generations() {
        let first = member("@bob:example.org", Some("BOB"), "first");
        let second = member("@bob:example.org", Some("BOB"), "second");
        let (tx, rx) = watch::channel(vec![first.clone()]);
        let guard = AuthGuard::new(
            LiveKitAuthDialect::LegacyService,
            Some(RtcTransport::LiveKit(matrix_rtc_core::LiveKitTransport {
                livekit_service_url: "https://auth.example.org".into(),
            })),
            matrix_rtc_core::compat::MembershipFormat::Current,
            OwnMemberClaims {
                user_id: "@alice:example.org".into(),
                device_id: "ALICE".into(),
                member_id: "alice-member".into(),
            },
            rx,
        );
        let identity = "@bob:example.org:BOB";
        assert!(guard.seed_initial());
        let old = guard.member_lease(identity, "first", None).unwrap();
        tx.send(vec![second.clone()]).unwrap();
        assert!(guard.seed_initial());
        assert!(guard.member_lease(identity, "second", None).is_none());
        assert!(old.active.load(Ordering::Acquire));
        assert_eq!(
            guard.map(
                "@bob:example.org",
                "BOB",
                "second",
                Some(std::slice::from_ref(&second))
            ),
            None
        );
        assert!(old.active.load(Ordering::Acquire));
        assert!(guard.on_core_snapshot(std::slice::from_ref(&second)));
        let current = guard.member_lease(identity, "second", None).unwrap();
        assert!(!old.active.load(Ordering::Acquire));
        tx.send(Vec::new()).unwrap();
        assert_eq!(guard.map("@bob:example.org", "BOB", "second", None), None);
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "second", Some(&[])),
            None
        );
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "first", Some(&[first])),
            None
        );
        assert!(current.active.load(Ordering::Acquire));
        assert!(guard.member_lease(identity, "second", None).is_some());
    }

    #[test]
    fn stable_member_id_can_return_with_a_fresh_irreversible_lease() {
        let guard = guard();
        let first = member("@bob:example.org", Some("BOB"), "stable");
        let second = member("@bob:example.org", Some("BOB"), "transient");
        let identity = "@bob:example.org:BOB";
        assert!(guard.on_core_snapshot(std::slice::from_ref(&first)));
        let a = guard.member_lease(identity, "stable", None).unwrap();
        assert!(guard.on_core_snapshot(&[second]));
        let b = guard.member_lease(identity, "transient", None).unwrap();
        assert!(guard.on_core_snapshot(&[first]));
        let returned = guard.member_lease(identity, "stable", None).unwrap();
        assert!(!a.active.load(Ordering::Acquire));
        assert!(!b.active.load(Ordering::Acquire));
        assert!(returned.active.load(Ordering::Acquire));
        assert!(!Arc::ptr_eq(&a.active, &returned.active));
        assert!(Arc::ptr_eq(&a.serial, &returned.serial));
        assert!(Arc::ptr_eq(&b.serial, &returned.serial));
        assert!(guard.active.load(Ordering::Acquire));
    }

    #[test]
    fn same_principal_rejoin_retires_old_generation_without_ending_call() {
        let guard = guard();
        let bob = member("@bob:example.org", Some("BOB"), "bob");
        let identity = "@bob:example.org:BOB";
        assert!(guard.on_core_snapshot(std::slice::from_ref(&bob)));
        let old = guard.member_lease(identity, "bob", None).unwrap();
        assert!(guard.on_core_snapshot(&[]));
        assert!(!old.active.load(Ordering::Acquire));
        let replacement = member("@bob:example.org", Some("BOB"), "replacement");
        assert!(guard.on_core_snapshot(std::slice::from_ref(&replacement)));
        let new = guard.member_lease(identity, "replacement", None).unwrap();
        assert!(Arc::ptr_eq(&old.serial, &new.serial));
        assert!(new.active.load(Ordering::Acquire));
        assert!(guard.active.load(Ordering::Acquire));
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "bob", Some(&[replacement])),
            None
        );
        assert!(guard.admit(std::slice::from_ref(&bob)));
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "bob", Some(&[bob])),
            None
        );
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "replacement", Some(&[])),
            None
        );
        assert!(!old.active.load(Ordering::Acquire));
        assert!(new.active.load(Ordering::Acquire));
        assert!(guard.member_lease(identity, "bob", None).is_none());
    }

    #[test]
    fn direct_snapshot_handover_and_stale_own_membership_are_safe() {
        let guard = guard();
        let first = member("@bob:example.org", Some("BOB"), "first");
        assert!(guard.on_core_snapshot(&[first]));
        let old = guard
            .member_lease("@bob:example.org:BOB", "first", None)
            .unwrap();
        let second = member("@bob:example.org", Some("BOB"), "second");
        let ghost = member("@alice:example.org", Some("ALICE"), "old-alice");
        assert!(!guard.include_member(&ghost));
        assert!(guard.on_core_snapshot(&[second, ghost.clone()]));
        assert!(!old.active.load(Ordering::Acquire));
        assert!(
            guard
                .member_lease("@bob:example.org:BOB", "second", None)
                .is_some()
        );
        assert_eq!(
            guard.map("@alice:example.org", "ALICE", "old-alice", Some(&[ghost])),
            None
        );
        assert!(guard.active.load(Ordering::Acquire));
    }

    #[test]
    fn a_legacy_alias_cannot_change_authenticated_principal() {
        let guard = guard();
        let first = member("@bob:example.org:8448", Some("DEVICE"), "first");
        let collision = member("@bob:example.org", Some("8448:DEVICE"), "second");
        assert!(guard.on_core_snapshot(&[first]));
        assert!(!guard.on_core_snapshot(&[collision]));
        assert!(!guard.active.load(Ordering::Acquire));
    }

    #[test]
    fn same_member_identity_change_and_missing_device_are_terminal() {
        let guard = guard();
        let bob = member("@bob:example.org", Some("BOB"), "bob");
        assert!(guard.on_core_snapshot(&[bob]));
        assert!(!guard.on_core_snapshot(&[member("@mallory:example.org", Some("BOB"), "bob")]));
        let missing = self::guard();
        assert!(!missing.on_core_snapshot(&[member("@bob:example.org", None, "bob")]));
    }

    #[test]
    fn same_owner_membership_refresh_remains_valid() {
        let guard = guard();
        let mut bob = member("@bob:example.org", Some("BOB"), "bob");
        bob.membership_ts = Some(1);
        assert!(guard.on_core_snapshot(std::slice::from_ref(&bob)));
        let first = guard
            .member_lease("@bob:example.org:BOB", "bob", Some(1))
            .unwrap();
        bob.origin_server_ts = Some(2);
        assert!(guard.on_core_snapshot(&[bob]));
        let refreshed = guard
            .member_lease("@bob:example.org:BOB", "bob", Some(1))
            .unwrap();
        assert!(Arc::ptr_eq(&first.active, &refreshed.active));
        assert!(first.active.load(Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn same_id_timestamp_rejoin_revokes_delayed_and_replayed_imports() {
        use matrix_rtc_core::{EncryptionKeySignalHandler, KeyMaterialSignal};
        use matrix_rtc_transport::keys::{FrameKeyRing, MediaKeyHandler};

        struct Ring(Mutex<Vec<u8>>);
        #[async_trait::async_trait]
        impl FrameKeyRing for Ring {
            fn ring_size(&self) -> u16 {
                255
            }
            async fn set_key(&self, _identity: &str, _index: u8, key: Vec<u8>) -> bool {
                self.0.lock().unwrap().push(key[0]);
                true
            }
        }
        let mut first = member("@bob:example.org", Some("BOB"), "stable");
        first.membership_ts = Some(1_000);
        let guard = guard();
        assert!(guard.on_core_snapshot(std::slice::from_ref(&first)));
        let old = guard
            .member_lease("@bob:example.org:BOB", "stable", Some(1_000))
            .unwrap();
        let ring = Arc::new(Ring(Mutex::new(Vec::new())));
        let checked = Arc::clone(&guard);
        let handler = MediaKeyHandler::with_ring(ring.clone())
            .with_call_admission(Arc::clone(&guard.active))
            .with_member_admission(Arc::new(move |identity, member, timestamp| {
                checked.member_lease(identity, member, timestamp)
            }));
        let signal = |value, delay| KeyMaterialSignal {
            key: vec![value],
            key_index: 0,
            rtc_backend_identity: "@bob:example.org:BOB".into(),
            use_after_ms: delay,
        };
        handler
            .on_new_key_material_for_member(signal(1, 0), "stable", Some(1_000))
            .await;
        handler
            .on_new_key_material_for_member(signal(3, 5_000), "stable", Some(1_000))
            .await;
        let mut second = first.clone();
        second.membership_ts = Some(4_000);
        assert!(guard.on_core_snapshot(std::slice::from_ref(&second)));
        let current = guard
            .member_lease("@bob:example.org:BOB", "stable", Some(4_000))
            .unwrap();
        assert!(!old.active.load(Ordering::Acquire));
        assert!(!Arc::ptr_eq(&old.active, &current.active));
        assert!(Arc::ptr_eq(&old.serial, &current.serial));
        assert!(
            guard
                .member_lease("@bob:example.org:BOB", "stable", Some(1_000))
                .is_none()
        );
        assert!(handler.keys().is_empty());
        assert_eq!(
            guard.map("@bob:example.org", "BOB", "stable", Some(&[first])),
            None
        );
        handler
            .on_new_key_material_for_member(signal(4, 0), "stable", Some(1_000))
            .await;
        handler
            .on_new_key_material_for_member(signal(2, 0), "stable", Some(4_000))
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(5_100)).await;
        assert_eq!(*ring.0.lock().unwrap(), vec![1, 2]);
        assert_eq!(
            handler.key_for("@bob:example.org:BOB").unwrap().key,
            vec![2]
        );
        // Missing and explicit timestamps are different verified generations.
        second.membership_ts = None;
        assert!(guard.on_core_snapshot(std::slice::from_ref(&second)));
        assert!(!current.active.load(Ordering::Acquire));
        let without_time = guard
            .member_lease("@bob:example.org:BOB", "stable", None)
            .unwrap();
        assert!(Arc::ptr_eq(&current.serial, &without_time.serial));
        assert!(handler.keys().is_empty());
        assert!(guard.active.load(Ordering::Acquire));
    }
}
