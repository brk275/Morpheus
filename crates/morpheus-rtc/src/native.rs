use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub use matrix_rtc_call_sdk::livekit::MediaFailureSnapshot;
use matrix_rtc_call_sdk::{
    LiveKitCall, LiveKitCallOptions, Participant, close_slot, open_slot, open_slot_with_admission,
};
use matrix_rtc_core::compat::dialect_backend::MembershipWrite;
use matrix_rtc_core::{
    LiveKitCsApiTransport, LiveKitTransport, RtcTransport, SlotEncryption, compat::MembershipFormat,
};
use matrix_rtc_transport::{MediaStreamKind, livekit::LiveKitAuthDialect};
use matrix_sdk::{
    Client,
    ruma::{
        RoomId,
        api::{client::state::get_state_event_for_key, error::ErrorKind},
        events::StateEventType,
    },
};
use serde_json::Value;

use crate::{
    LiveKitDescriptor, RtcError, TransportSupport, VOICE_SPACE_EVENT_TYPE, VOICE_SPACE_STATE_KEY,
    VoiceSpaceMarker, classify_transports,
};

/// The membership format to publish. Legacy formats exist for interoperation
/// with Element Call generations that have not adopted the current MSC4143
/// event shape. They are distinct calls, not a transparent fallback.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InteropMode {
    #[default]
    Current,
    Sticky2025,
    RoomState,
}

impl From<InteropMode> for MembershipFormat {
    fn from(value: InteropMode) -> Self {
        match value {
            InteropMode::Current => Self::Current,
            InteropMode::Sticky2025 => Self::Sticky2025,
            InteropMode::RoomState => Self::RoomState,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallOptions {
    pub slot_id: String,
    pub interop_mode: InteropMode,
    /// Explicit service contract, independent of the membership carrier.
    /// None follows the account's advertised transport: OpenID for a legacy
    /// service, or the authenticated homeserver CS API for an SFU locator.
    /// DirectDraft is a deprecated, explicit historical/custom service scope;
    /// it is not compatible with current stock Element Call. No auth fallback
    /// is attempted, and explicit auth must match the advertised authority.
    pub auth_dialect: Option<LiveKitAuthDialect>,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            // The pinned RTC core's current room-wide slot sentinel.
            slot_id: "m.call#room".to_owned(),
            interop_mode: InteropMode::Current,
            auth_dialect: None,
        }
    }
}

impl CallOptions {
    /// Element Call's Matrix 2.0 setting still speaks the 2025 sticky dialect.
    /// Keep the core's lowercase slot; the pinned adapter converts its wire
    /// membership, slot state and authorization request together. This is never
    /// a fallback.
    pub fn element_call_matrix_2_0() -> Self {
        Self {
            slot_id: "m.call#room".to_owned(),
            interop_mode: InteropMode::Sticky2025,
            auth_dialect: None,
        }
    }

    /// Explicit stock-compatible room-wide intent. Literal/custom callers use
    /// the existing join APIs and retain their exact slot. The sticky and old
    /// room-state codecs already address the canonical wire room, m.call#ROOM.
    fn room_wide(self) -> Result<Self, RtcError> {
        if self.slot_id != "m.call#room" || self.interop_mode == InteropMode::Current {
            return Err(RtcError::Discovery(
                "room-wide calls require a supported room profile; use a literal join for explicit draft or custom slots"
                    .to_owned(),
            ));
        }
        Ok(self)
    }

    /// Preserve the advertised credential authority before the call SDK can
    /// publish membership or obtain a token. Membership mode never selects auth.
    fn transport(&self, descriptor: LiveKitDescriptor) -> Result<RtcTransport, RtcError> {
        match (descriptor, self.auth_dialect) {
            (
                LiveKitDescriptor::LegacyService { service_url },
                None | Some(LiveKitAuthDialect::LegacyService | LiveKitAuthDialect::DirectDraft),
            ) => {
                let room_slot = self.slot_id == "m.call#ROOM"
                    || (self.slot_id == "m.call#room"
                        && matches!(
                            self.interop_mode,
                            InteropMode::Sticky2025 | InteropMode::RoomState
                        ));
                if self.auth_dialect != Some(LiveKitAuthDialect::DirectDraft) && !room_slot {
                    return Err(RtcError::Discovery(
                        "the advertised legacy service cannot authorize this literal slot"
                            .to_owned(),
                    ));
                }
                Ok(RtcTransport::LiveKit(LiveKitTransport {
                    livekit_service_url: service_url,
                }))
            }
            (
                LiveKitDescriptor::CsApi { url, server_name },
                None | Some(LiveKitAuthDialect::CsApi),
            ) => Ok(RtcTransport::LiveKitCsApi(LiveKitCsApiTransport {
                url,
                server_name,
            })),
            _ => Err(RtcError::Discovery(
                "the explicit auth dialect conflicts with the advertised LiveKit transport"
                    .to_owned(),
            )),
        }
    }

    fn validate_encryption(&self, encrypted: bool) -> Result<(), RtcError> {
        if !encrypted && self.interop_mode != InteropMode::RoomState {
            return Err(RtcError::UnencryptedRoomUnsupported);
        }
        Ok(())
    }

    /// Join the pre-sticky Element Call room-state dialect. Its empty legacy
    /// `call_id` maps to the RTC core's lowercase `room` sentinel. Element
    /// Call's current-mode uppercase `ROOM` slot has separate interoperability
    /// requirements and is not enabled by this option.
    pub fn room_state_compatibility() -> Self {
        Self {
            slot_id: "m.call#room".to_owned(),
            interop_mode: InteropMode::RoomState,
            auth_dialect: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallInfo {
    pub room_id: String,
    pub slot_id: String,
    pub membership_id: String,
    pub local_identity: String,
}

/// Identity and lifetime of one join on one Matrix account and device.
/// Handles created for this join become invalid as soon as it leaves.
#[derive(Clone, Debug)]
pub(crate) struct CallLease {
    pub info: CallInfo,
    pub account_user_id: String,
    pub account_device_id: String,
    active: Arc<AtomicBool>,
}

impl CallLease {
    pub(crate) fn new(info: CallInfo, account_user_id: String, account_device_id: String) -> Self {
        Self {
            info,
            account_user_id,
            account_device_id,
            active: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub(crate) fn revoke(&self) {
        self.active.store(false, Ordering::Release);
    }

    pub fn same_join(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.active, &other.active)
            && self.info == other.info
            && self.account_user_id == other.account_user_id
            && self.account_device_id == other.account_device_id
    }
}

/// Share the delayed backup budget across all roster readers for one join.
/// Allow a new episode after the queue drains, preserving the cooldown
/// even across UI restarts and rapid changes to the pending queue.
struct PendingRecovery {
    next: Instant,
    remaining: u8,
}

impl PendingRecovery {
    fn new(now: Instant) -> Self {
        Self {
            next: now + Duration::from_secs(10),
            remaining: 3,
        }
    }

    fn claim(&mut self, now: Instant, pending: bool) -> bool {
        if !pending {
            self.remaining = 3;
            return false;
        }
        if self.remaining == 0 || now < self.next {
            return false;
        }
        self.remaining -= 1;
        self.next = now + Duration::from_secs(30);
        true
    }
}

struct ActiveCall {
    call: LiveKitCall,
    lease: CallLease,
    recovery: Option<Mutex<PendingRecovery>>,
    /// Subscribed as soon as the join returns, so a host that starts watching
    /// later still sees an early end or connection-health change.
    events: Option<tokio::sync::broadcast::Receiver<crate::RtcCallEvent>>,
}

/// Morpheus-owned roster vocabulary. The call SDK's participant and stream
/// structs remain inside this integration boundary while they evolve.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtcStreamKind {
    Microphone,
    Camera,
    ScreenShare,
    ScreenShareAudio,
    Data,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParticipantStreamInfo {
    pub kind: RtcStreamKind,
    pub muted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParticipantInfo {
    /// MatrixRTC membership key, unique for each join.
    pub member_id: String,
    pub user_id: String,
    pub device_id: Option<String>,
    pub is_local: bool,
    /// False when this participant advertises no transport this client can use.
    pub reachable: bool,
    pub streams: Vec<ParticipantStreamInfo>,
    pub hand_raised_at_ms: Option<u64>,
    pub joined_at_ms: Option<u64>,
}

impl From<Participant> for ParticipantInfo {
    fn from(participant: Participant) -> Self {
        Self {
            member_id: participant.member_id,
            user_id: participant.user_id,
            device_id: participant.device_id,
            is_local: participant.is_local,
            reachable: participant.reachable,
            streams: participant
                .streams
                .into_iter()
                .map(|stream| ParticipantStreamInfo {
                    kind: match stream.kind {
                        MediaStreamKind::Microphone => RtcStreamKind::Microphone,
                        MediaStreamKind::Camera => RtcStreamKind::Camera,
                        MediaStreamKind::ScreenShare => RtcStreamKind::ScreenShare,
                        MediaStreamKind::ScreenShareAudio => RtcStreamKind::ScreenShareAudio,
                        MediaStreamKind::Data => RtcStreamKind::Data,
                    },
                    muted: stream.muted,
                })
                .collect(),
            hand_raised_at_ms: participant.hand_raised_at_ms,
            joined_at_ms: participant.joined_at_ms,
        }
    }
}

/// One account's active native MatrixRTC calls.
///
/// The host must run matrix-sdk-ui's SyncService with MSC4354 sticky events,
/// keep this account's Tokio runtime running, and call `leave` before dropping
/// the service. MatrixRTC uses that sync feed for memberships and media keys.
/// `LiveKitCall` exposes frame streams. Optional device features add native
/// microphone capture, bounded group-audio playback, and video capture. The
/// host still owns permissions, video rendering, and device controls.
pub struct RtcService {
    client: Client,
    calls: HashMap<String, ActiveCall>,
}

impl RtcService {
    pub fn new(client: Client) -> Self {
        install_crypto_provider();
        Self {
            client,
            calls: HashMap::new(),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Query the SDK's MSC4143 transport discovery (including its well-known
    /// fallback) for a usable native LiveKit focus. A failed request remains an
    /// error; absence is `NoLiveKitTransport`.
    pub async fn discover_transport(&self) -> Result<TransportSupport, RtcError> {
        install_crypto_provider();
        if self.client.user_id().is_none() {
            return Err(RtcError::SignedOut);
        }
        let advertised = self
            .client
            .discover_rtc_transports()
            .await
            .map_err(|error| RtcError::Discovery(error.to_string()))?
            .unwrap_or_default();
        let value = serde_json::to_value(advertised)
            .map_err(|error| RtcError::Discovery(error.to_string()))?;
        Ok(classify_transports(&value))
    }

    async fn room_transport(&self) -> Result<TransportSupport, RtcError> {
        let transport = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.discover_transport(),
        )
        .await
        .map_err(|_| RtcError::Discovery("room transport discovery timed out".to_owned()))??;
        if !transport.is_supported() {
            return Err(RtcError::NoLiveKitTransport);
        }
        Ok(transport)
    }

    async fn ensure_sticky_support(&self) -> Result<(), RtcError> {
        if !self
            .client
            .supports_sticky_events()
            .await
            .map_err(|error| RtcError::Discovery(error.to_string()))?
        {
            return Err(RtcError::StickyEventsUnsupported);
        }
        Ok(())
    }

    /// Publish `m.rtc.slot` before starting a new call. This requires room
    /// state-event power. For encrypted rooms, use `encrypted = true` to select
    /// MatrixRTC's `m.per_member` media-key policy.
    pub async fn open_slot(
        &self,
        room_id: &str,
        slot_id: &str,
        encrypted: bool,
    ) -> Result<(), RtcError> {
        self.open_slot_inner(room_id, slot_id, encrypted, None, None)
            .await
    }

    /// Explicit app action with original account-operation authority. The
    /// mode is captured from that room's saved preference, never inferred.
    pub async fn open_outgoing_slot(
        &self,
        room_id: &str,
        slot_id: &str,
        encrypted: bool,
        mode: InteropMode,
        admit: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), RtcError> {
        self.open_slot_inner(room_id, slot_id, encrypted, Some((mode, admit)), None)
            .await
    }

    /// Open the stock-compatible room-wide slot using one explicit profile.
    /// Discovery and admission run once in the existing slot-writing path.
    pub async fn open_outgoing_room(
        &self,
        room_id: &str,
        encrypted: bool,
        mode: InteropMode,
        admit: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), RtcError> {
        let options = CallOptions {
            interop_mode: mode,
            ..CallOptions::default()
        }
        .room_wide()?;
        let transport = self.room_transport().await?;
        self.open_slot_inner(
            room_id,
            &options.slot_id,
            encrypted,
            Some((mode, admit)),
            Some(transport),
        )
        .await
    }

    async fn open_slot_inner(
        &self,
        room_id: &str,
        slot_id: &str,
        encrypted: bool,
        outgoing: Option<(InteropMode, Arc<dyn Fn() -> bool + Send + Sync>)>,
        selected: Option<TransportSupport>,
    ) -> Result<(), RtcError> {
        let room = self.ensure_loaded_room(room_id)?;
        let encryption_state = room
            .latest_encryption_state()
            .await
            .map_err(|error| RtcError::EncryptionReadiness(error.to_string()))?;
        if encryption_state.is_unknown() {
            return Err(RtcError::UnknownEncryptionState);
        }
        // Current MSC4143 cleartext memberships have no attributable sender
        // device. The pinned LiveKit transport needs that device to map a
        // membership onto the peer's pseudonymous SFU identity, so opening a
        // slot here would produce a roster with no remote media.
        if !encryption_state.is_encrypted() {
            return Err(RtcError::UnencryptedRoomUnsupported);
        }
        // Reject unsupported homeservers before writing a slot that nobody
        // using Morpheus can join. Joining performs the same discovery again
        // because the advertised service may change between these actions.
        let transport = match selected {
            Some(transport) => transport,
            None => self.discover_transport().await?,
        };
        if matches!(transport, TransportSupport::NoLiveKitTransport) {
            return Err(RtcError::NoLiveKitTransport);
        }
        self.ensure_sticky_support().await?;
        if encrypted {
            self.ensure_encrypted_call_ready().await?;
        }
        let encryption = encrypted.then(|| SlotEncryption {
            encryption_type: "m.per_member".to_owned(),
            extra: Default::default(),
        });
        if let Some((mode, admit)) = outgoing {
            let original_room = room.clone();
            let handoff_admit: Arc<dyn Fn() -> bool + Send + Sync> =
                Arc::new(move || admit() && original_room.state() == matrix_sdk::RoomState::Joined);
            crate::outgoing_preflight::handover(
                crate::outgoing_preflight::check(
                    &self.client,
                    &room,
                    mode,
                    true,
                    handoff_admit.as_ref(),
                ),
                handoff_admit.as_ref(),
                || async {
                    let wire_slot_id = MembershipFormat::from(mode).token_slot_id(slot_id);
                    open_slot_with_admission(
                        &self.client,
                        room_id,
                        &wire_slot_id,
                        "m.call",
                        encryption,
                        handoff_admit.clone(),
                    )
                    .await?;
                    Ok(())
                },
            )
            .await?;
        } else {
            open_slot(&self.client, room_id, slot_id, "m.call", encryption).await?;
        }
        Ok(())
    }

    /// Close a slot that this account has permission to manage. Peers in the
    /// slot are forced to leave by the MatrixRTC call engine.
    pub async fn close_slot(&self, room_id: &str, slot_id: &str) -> Result<(), RtcError> {
        self.ensure_loaded_room(room_id)?;
        close_slot(&self.client, room_id, slot_id).await?;
        Ok(())
    }

    /// Join a loaded room's open call slot, publishing MatrixRTC membership and
    /// connecting the native E2EE LiveKit media transport.
    pub async fn join(
        &mut self,
        room_id: &str,
        options: CallOptions,
    ) -> Result<CallInfo, RtcError> {
        self.join_tracked(room_id, options, &mut None).await
    }

    /// Keep one fresh pending marker per attempt outside the timeout.
    pub async fn join_tracked(
        &mut self,
        room_id: &str,
        options: CallOptions,
        pending: &mut Option<MembershipWrite>,
    ) -> Result<CallInfo, RtcError> {
        *pending = None;
        self.join_inner(room_id, options, None, None, pending).await
    }

    /// Ordinary outgoing admission only. Incoming Answer and reconnect keep
    /// their original call authorization and never choose another format.
    pub async fn join_outgoing(
        &mut self,
        room_id: &str,
        options: CallOptions,
        admit: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<CallInfo, RtcError> {
        self.join_inner(room_id, options, Some(admit), None, &mut None)
            .await
    }

    /// Join the explicitly chosen stock-compatible room-wide profile. Generic
    /// join remains literal; no transport discovery or auth fallback is added.
    pub async fn join_room(
        &mut self,
        room_id: &str,
        options: CallOptions,
    ) -> Result<CallInfo, RtcError> {
        let options = options.room_wide()?;
        let transport = self.room_transport().await?;
        self.join_inner(room_id, options, None, Some(transport), &mut None)
            .await
    }

    /// Outgoing room-wide intent with the same admission fence as a literal
    /// outgoing join. The returned concrete slot is retained by the caller.
    pub async fn join_outgoing_room(
        &mut self,
        room_id: &str,
        options: CallOptions,
        admit: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<CallInfo, RtcError> {
        self.join_outgoing_room_tracked(room_id, options, admit, &mut None)
            .await
    }

    /// As for join_tracked, retaining outgoing admission through handover.
    pub async fn join_outgoing_room_tracked(
        &mut self,
        room_id: &str,
        options: CallOptions,
        admit: &(dyn Fn() -> bool + Send + Sync),
        pending: &mut Option<MembershipWrite>,
    ) -> Result<CallInfo, RtcError> {
        *pending = None;
        let options = options.room_wide()?;
        let transport = self.room_transport().await?;
        self.join_inner(room_id, options, Some(admit), Some(transport), pending)
            .await
    }

    async fn join_inner(
        &mut self,
        room_id: &str,
        options: CallOptions,
        outgoing: Option<&(dyn Fn() -> bool + Send + Sync)>,
        selected: Option<TransportSupport>,
        pending: &mut Option<MembershipWrite>,
    ) -> Result<CallInfo, RtcError> {
        let room = self.ensure_loaded_room(room_id)?;
        if self.calls.contains_key(room_id) {
            return Err(RtcError::AlreadyJoined);
        }
        let encryption_state = room
            .latest_encryption_state()
            .await
            .map_err(|error| RtcError::EncryptionReadiness(error.to_string()))?;
        if encryption_state.is_unknown() {
            return Err(RtcError::UnknownEncryptionState);
        }
        options.validate_encryption(encryption_state.is_encrypted())?;
        let selected = match selected {
            Some(transport) => transport,
            None => self.discover_transport().await?,
        };
        let transport = match selected {
            TransportSupport::LiveKit { transport } => options.transport(transport)?,
            TransportSupport::NoLiveKitTransport => return Err(RtcError::NoLiveKitTransport),
        };
        if options.interop_mode != InteropMode::RoomState {
            self.ensure_sticky_support().await?;
        }
        if encryption_state.is_encrypted() {
            self.ensure_encrypted_call_ready().await?;
        }
        let account_user_id = self
            .client
            .user_id()
            .ok_or(RtcError::SignedOut)?
            .to_string();
        let account_device_id = self
            .client
            .device_id()
            .ok_or(RtcError::SignedOut)?
            .to_string();

        install_crypto_provider();
        let call_options = LiveKitCallOptions {
            slot_id: options.slot_id.clone(),
            format: options.interop_mode.into(),
            auth_dialect: options.auth_dialect,
            rtc_transport: Some(transport),
            ..LiveKitCallOptions::default()
        };
        let target = &room;
        let join = move || async move {
            LiveKitCall::join_tracked(target, call_options, pending)
                .await
                .map_err(RtcError::from)
        };
        let call = if let Some(admit) = outgoing {
            let handoff_admit = || admit() && room.state() == matrix_sdk::RoomState::Joined;
            crate::outgoing_preflight::handover(
                crate::outgoing_preflight::check(
                    &self.client,
                    &room,
                    options.interop_mode,
                    encryption_state.is_encrypted(),
                    &handoff_admit,
                ),
                &handoff_admit,
                join,
            )
            .await?
        } else {
            join().await?
        };
        // Extension-only memberships bypass the timeline decryption handler.
        // Queue one bounded backup pass after a successful encrypted join.
        let encrypted_sticky =
            options.interop_mode != InteropMode::RoomState && encryption_state.is_encrypted();
        if encrypted_sticky {
            room.recover_pending_sticky_events();
        }
        let info = CallInfo {
            room_id: room_id.to_owned(),
            slot_id: options.slot_id,
            membership_id: call.membership_id().to_owned(),
            local_identity: call.local_identity().to_owned(),
        };
        let lease = CallLease::new(info.clone(), account_user_id, account_device_id);
        let events = Some(call.subscribe_call_events());
        let active = ActiveCall {
            call,
            lease,
            recovery: encrypted_sticky.then(|| Mutex::new(PendingRecovery::new(Instant::now()))),
            events,
        };
        self.calls.insert(room_id.to_owned(), active);
        Ok(info)
    }

    /// Leave a call cleanly. The call is removed even when the Matrix leave
    /// send fails, because the upstream `leave` consumes its call handle.
    pub async fn leave(&mut self, room_id: &str) -> Result<(), RtcError> {
        let active = self.calls.remove(room_id).ok_or(RtcError::NotJoined)?;
        active.lease.revoke();
        active.call.leave().await?;
        Ok(())
    }

    /// Check the current join before consulting its encrypted room. A pending
    /// update is opaque and does not establish that anyone is in the call.
    pub fn pending_call_updates(&self, room_id: &str, recover: bool) -> bool {
        let Some(active) = self.calls.get(room_id) else {
            return false;
        };
        let lease = &active.lease;
        let user = self.client.user_id().map(|id| id.as_str());
        let device = self.client.device_id().map(|id| id.as_str());
        let Some(recovery) = &active.recovery else {
            return false;
        };
        if !lease.is_active()
            || user != Some(lease.account_user_id.as_str())
            || device != Some(lease.account_device_id.as_str())
        {
            return false;
        }
        let Ok(room) = self.ensure_loaded_room(room_id) else {
            return false;
        };
        if room.state() != matrix_sdk::RoomState::Joined {
            return false;
        }
        let pending = room.sticky_events().has_pending_decryption();
        if recover {
            let due = recovery
                .lock()
                .is_ok_and(|mut budget| budget.claim(Instant::now(), pending));
            if due && lease.is_active() {
                room.recover_pending_sticky_events();
            }
        }
        pending
    }

    pub fn call(&self, room_id: &str) -> Option<&LiveKitCall> {
        self.calls.get(room_id).map(|active| &active.call)
    }

    /// Failure-localizing positive media observations, never call acceptance.
    /// The caller owns the deadline and must revalidate its generation afterward.
    pub async fn media_failure_snapshot(&self, room_id: &str) -> Option<MediaFailureSnapshot> {
        Some(self.call(room_id)?.media_failure_snapshot().await)
    }

    pub fn call_mut(&mut self, room_id: &str) -> Option<&mut LiveKitCall> {
        self.calls.get_mut(room_id).map(|active| &mut active.call)
    }

    /// The joined call's unified event stream: connection health, the end
    /// reason, and participant/stream changes used to reconcile after a
    /// transport reconnect. The first call returns the receiver subscribed
    /// when the join completed, so no early event is missed; later calls
    /// subscribe afresh.
    pub fn take_call_events(
        &mut self,
        room_id: &str,
    ) -> Result<tokio::sync::broadcast::Receiver<crate::RtcCallEvent>, RtcError> {
        let active = self.calls.get_mut(room_id).ok_or(RtcError::NotJoined)?;
        let events = match active.events.take() {
            Some(events) => events,
            None => active.call.subscribe_call_events(),
        };
        Ok(events)
    }

    pub(crate) fn call_lease(&self, room_id: &str) -> Option<&CallLease> {
        self.calls.get(room_id).map(|active| &active.lease)
    }

    /// Latest MatrixRTC signalling roster, including our own membership.
    /// A caller can use `call(room_id).subscribe_participants()` as its change
    /// signal, then read this stable Morpheus snapshot after each update.
    pub fn participants(&self, room_id: &str) -> Result<Vec<ParticipantInfo>, RtcError> {
        self.participant_snapshot(room_id)
            .map(|(members, _)| members)
    }

    /// Read the roster and whether encrypted updates are still pending. Roster
    /// polling drives bounded backup recovery even without a video presenter.
    pub fn participant_snapshot(
        &self,
        room_id: &str,
    ) -> Result<(Vec<ParticipantInfo>, bool), RtcError> {
        let call = self.calls.get(room_id).ok_or(RtcError::NotJoined)?;
        let pending = self.pending_call_updates(room_id, true);
        let members = call
            .call
            .participants()
            .into_iter()
            .map(Into::into)
            .collect();
        Ok((members, pending))
    }

    /// Read the optional Morpheus presentation marker from the homeserver.
    /// Native sliding sync may omit custom state types, so a cached state
    /// lookup cannot reliably discover a marker another member just wrote.
    /// `None` means this room has no shared voice-space designation.
    /// MatrixRTC slots and room permissions remain authoritative for joining.
    pub async fn voice_space_marker(
        &self,
        room_id: &str,
    ) -> Result<Option<VoiceSpaceMarker>, RtcError> {
        let room = self.ensure_loaded_room(room_id)?;
        let request = get_state_event_for_key::v3::Request::new(
            room.room_id().to_owned(),
            StateEventType::from(VOICE_SPACE_EVENT_TYPE),
            VOICE_SPACE_STATE_KEY.to_owned(),
        );
        let response = match self.client.send(request).await {
            Ok(response) => response,
            Err(error) if error.client_api_error_kind() == Some(&ErrorKind::NotFound) => {
                return Ok(None);
            }
            Err(error) => return Err(RtcError::RoomState(error.to_string())),
        };
        let content: Value = serde_json::from_str(response.event_or_content.get())
            .map_err(|error| RtcError::RoomState(error.to_string()))?;
        Ok(Some(VoiceSpaceMarker::parse_content(&content)?))
    }

    /// Set the shared room hint when the current account has state-event
    /// power. The user must explicitly request this; a local designation can
    /// be used in settings instead when room power is unavailable.
    pub async fn set_voice_space_marker(
        &self,
        room_id: &str,
        enabled: bool,
    ) -> Result<(), RtcError> {
        let room = self.ensure_loaded_room(room_id)?;
        room.send_state_event_raw(
            VOICE_SPACE_EVENT_TYPE,
            VOICE_SPACE_STATE_KEY,
            VoiceSpaceMarker { enabled }.content(),
        )
        .await
        .map_err(|error| RtcError::RoomState(error.to_string()))?;
        Ok(())
    }

    pub fn active_room_ids(&self) -> impl Iterator<Item = &str> {
        self.calls.keys().map(String::as_str)
    }

    fn ensure_loaded_room(&self, room_id: &str) -> Result<matrix_sdk::Room, RtcError> {
        let room_id = RoomId::parse(room_id).map_err(|_| RtcError::InvalidRoomId)?;
        self.client
            .get_room(&room_id)
            .ok_or(RtcError::RoomNotLoaded)
    }

    async fn ensure_encrypted_call_ready(&self) -> Result<(), RtcError> {
        // The pinned native SDK sends media keys using MSC4153's identity-based
        // strategy. Without a verified own cross-signing identity and a signed
        // current device, joining can appear to succeed while peers receive no
        // media key. Report that requirement before opening the SFU session.
        let user_id = self.client.user_id().ok_or(RtcError::SignedOut)?;
        let encryption = self.client.encryption();
        let identity = encryption
            .get_user_identity(user_id)
            .await
            .map_err(|error| RtcError::EncryptionReadiness(error.to_string()))?;
        if !identity.is_some_and(|identity| identity.is_verified()) {
            return Err(RtcError::EncryptionIdentityNotReady);
        }
        let own_device = encryption
            .get_own_device()
            .await
            .map_err(|error| RtcError::EncryptionReadiness(error.to_string()))?;
        if !own_device.is_some_and(|device| device.is_verified_with_cross_signing()) {
            return Err(RtcError::EncryptionIdentityNotReady);
        }
        Ok(())
    }
}

impl Drop for RtcService {
    fn drop(&mut self) {
        for active in self.calls.values() {
            active.lease.revoke();
        }
    }
}

/// Install rustls's AWS-LC provider before the application's first HTTPS or
/// WSS request. The Matrix SDK and LiveKit graph enables two providers, so
/// rustls cannot select one on its own. Safe to call again if the app already
/// installed a provider.
pub fn install_crypto_provider() {
    // The dependency graph brings both ring and aws-lc-rs to rustls. Pick the
    // same provider as matrix-sdk before either Matrix HTTPS or LiveKit WSS is
    // used, unless the application already installed its own provider.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

#[cfg(test)]
mod slot_authority_tests;

#[cfg(test)]
mod tests {
    use matrix_rtc_call_sdk::StreamState;

    use super::*;

    #[test]
    fn delayed_membership_recovery_is_shared_and_bounded_per_join() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let budget = Mutex::new(PendingRecovery::new(start));
        let poll = |time, pending| budget.lock().unwrap().claim(at(time), pending);
        assert!(!poll(9, true));
        for seconds in [20, 50, 80] {
            assert!(poll(seconds, true));
            assert!(!poll(seconds, true));
            assert!(!poll(seconds + 29, true));
        }
        assert!(!poll(500, true));
        assert!(!poll(501, false));
        assert!(poll(502, true));
        assert!(!poll(503, false));
        assert!(!poll(504, true));
        assert!(poll(532, true));
        let mut rejoined = PendingRecovery::new(at(501));
        assert!(!rejoined.claim(at(502), true));
        assert!(rejoined.claim(at(511), true));
    }

    #[test]
    fn default_slot_matches_pinned_rtc_room_slot() {
        assert_eq!(CallOptions::default().slot_id, "m.call#room");
        assert_eq!(CallOptions::default().interop_mode, InteropMode::Current);
    }

    #[test]
    fn element_matrix_2_0_converts_wire_slot_without_changing_core_slot() {
        let options = CallOptions::element_call_matrix_2_0();
        assert_eq!(options.slot_id, "m.call#room");
        let format = MembershipFormat::from(options.interop_mode);
        assert_eq!(format, MembershipFormat::Sticky2025);
        assert_eq!(format.token_slot_id(&options.slot_id), "m.call#ROOM");
        assert_eq!(
            MembershipFormat::Current.token_slot_id(&options.slot_id),
            "m.call#room"
        );
    }

    #[test]
    fn membership_modes_keep_advertised_auth_authority() {
        for options in [
            CallOptions::element_call_matrix_2_0(),
            CallOptions::room_state_compatibility(),
        ] {
            let options = options.room_wide().unwrap();
            assert_eq!(options.auth_dialect, None);
            assert_eq!(
                options
                    .transport(LiveKitDescriptor::LegacyService {
                        service_url: "https://auth.example.test".into(),
                    })
                    .unwrap(),
                RtcTransport::LiveKit(LiveKitTransport {
                    livekit_service_url: "https://auth.example.test".into(),
                })
            );
            assert_eq!(
                options
                    .transport(LiveKitDescriptor::CsApi {
                        url: "wss://sfu.example.test".into(),
                        server_name: None,
                    })
                    .unwrap(),
                RtcTransport::LiveKitCsApi(LiveKitCsApiTransport {
                    url: "wss://sfu.example.test".into(),
                    server_name: None,
                })
            );
        }
    }

    #[test]
    fn room_intent_never_renames_a_literal_or_experimental_profile() {
        assert!(CallOptions::default().room_wide().is_err());
        let custom = CallOptions {
            slot_id: "m.call#standup".into(),
            ..CallOptions::element_call_matrix_2_0()
        };
        assert!(custom.clone().room_wide().is_err());
        let literal = CallOptions {
            auth_dialect: Some(LiveKitAuthDialect::DirectDraft),
            ..custom
        };
        assert!(
            literal
                .transport(LiveKitDescriptor::LegacyService {
                    service_url: "https://auth.example.test".into(),
                })
                .is_ok()
        );
        assert_eq!(literal.slot_id, "m.call#standup");
        assert!(
            CallOptions::default()
                .transport(LiveKitDescriptor::LegacyService {
                    service_url: "https://auth.example.test".into(),
                })
                .is_err()
        );
    }

    #[test]
    fn a_csapi_server_name_is_preserved_as_descriptor_data() {
        assert_eq!(
            CallOptions::default()
                .transport(LiveKitDescriptor::CsApi {
                    url: "wss://sfu.example.test".into(),
                    server_name: Some("operator.example.test:8448".into()),
                })
                .unwrap(),
            RtcTransport::LiveKitCsApi(LiveKitCsApiTransport {
                url: "wss://sfu.example.test".into(),
                server_name: Some("operator.example.test:8448".into()),
            })
        );
    }

    #[test]
    fn explicit_auth_cannot_change_credential_authority() {
        for dialect in [
            LiveKitAuthDialect::LegacyService,
            LiveKitAuthDialect::DirectDraft,
        ] {
            let options = CallOptions {
                auth_dialect: Some(dialect),
                ..CallOptions::element_call_matrix_2_0()
            };
            assert!(matches!(
                options.transport(LiveKitDescriptor::CsApi {
                    url: "wss://sfu.example.test".into(),
                    server_name: None,
                }),
                Err(RtcError::Discovery(_))
            ));
            assert!(matches!(
                options.transport(LiveKitDescriptor::LegacyService {
                    service_url: "https://auth.example.test".into(),
                }),
                Ok(RtcTransport::LiveKit(_))
            ));
            assert_eq!(options.auth_dialect, Some(dialect));
        }
        let options = CallOptions {
            auth_dialect: Some(LiveKitAuthDialect::CsApi),
            ..CallOptions::default()
        };
        assert!(matches!(
            options.transport(LiveKitDescriptor::LegacyService {
                service_url: "https://auth.example.test".into(),
            }),
            Err(RtcError::Discovery(_))
        ));
        assert!(matches!(
            options.transport(LiveKitDescriptor::CsApi {
                url: "wss://sfu.example.test".into(),
                server_name: None,
            }),
            Ok(RtcTransport::LiveKitCsApi(_))
        ));
    }

    fn wire_slot(key: &str, event_type: &str, content: Value) -> matrix_rtc_core::EventIn {
        matrix_rtc_core::EventIn {
            event_id: "$original-slot:example.test".into(),
            sender: "@alice:example.test".into(),
            event_type: event_type.into(),
            state_key: Some(key.into()),
            origin_server_ts: 1,
            content,
            encryption: matrix_rtc_core::EventEncryption::Cleartext,
        }
    }

    fn stock_open_slot() -> Value {
        serde_json::json!({
            "status": "open",
            "application": { "type": "m.call" },
            "encryption": { "type": "org.matrix.msc4143.per_member" }
        })
    }

    #[tokio::test]
    async fn sticky_slot_projection_uses_original_upper_authority_and_stable_precedence() {
        use matrix_rtc_call_sdk::SdkMatrixBackend;
        use matrix_rtc_core::{BaseRtcRoom, SlotState, feeder::IngestDialect};

        let upper = |content| wire_slot("m.call#ROOM", "m.rtc.slot", content);
        let lower = |content| wire_slot("m.call#room", "m.rtc.slot", content);
        let unstable_upper =
            |content| wire_slot("m.call#ROOM", "org.matrix.msc4143.rtc.slot", content);
        let closed = serde_json::json!({ "status": "closed" });
        let cases = [
            (
                vec![upper(stock_open_slot()), lower(closed.clone())],
                vec![],
                true,
            ),
            (
                vec![upper(closed.clone()), lower(stock_open_slot())],
                vec![],
                false,
            ),
            (vec![lower(stock_open_slot())], vec![], false),
            (
                vec![upper(closed.clone())],
                vec![unstable_upper(stock_open_slot())],
                false,
            ),
            (
                vec![upper(stock_open_slot())],
                vec![unstable_upper(closed.clone())],
                true,
            ),
            (
                vec![lower(closed.clone())],
                vec![unstable_upper(stock_open_slot())],
                true,
            ),
            (
                vec![upper(Value::Null)],
                vec![unstable_upper(stock_open_slot())],
                false,
            ),
        ];
        for (stable, unstable, expected_open) in cases {
            // The production feeder supplies each original type's current
            // snapshot; the SAME collector projects it before core resolution.
            let projected =
                MembershipFormat::Sticky2025.current_slots("!room:example.test", stable, unstable);
            assert!(projected.iter().all(|event| event.slot_id != "m.call#ROOM"));
            let mut room = BaseRtcRoom::<SdkMatrixBackend>::new("!room:example.test");
            room.on_encryption_received(true).await;
            room.on_slots_received(projected).await;
            assert_eq!(
                room.slot_state("m.call#room")
                    .as_ref()
                    .map(SlotState::is_open),
                Some(expected_open),
            );
            assert!(!room.has_backend());
        }
    }

    #[tokio::test]
    async fn slot_projection_refresh_removal_and_custom_ids_are_format_and_room_scoped() {
        use matrix_rtc_call_sdk::SdkMatrixBackend;
        use matrix_rtc_core::{BaseRtcRoom, SlotState, feeder::IngestDialect};

        let original = vec![
            wire_slot("m.call#ROOM", "m.rtc.slot", stock_open_slot()),
            wire_slot(
                "m.call#room",
                "m.rtc.slot",
                serde_json::json!({"status":"closed"}),
            ),
            wire_slot("m.call#breakout", "m.rtc.slot", stock_open_slot()),
            wire_slot("m.call#breakout#ROOM", "m.rtc.slot", stock_open_slot()),
        ];
        let mut sticky = BaseRtcRoom::<SdkMatrixBackend>::new("!room:example.test");
        let mut current = BaseRtcRoom::<SdkMatrixBackend>::new("!room:example.test");
        sticky.on_encryption_received(true).await;
        current.on_encryption_received(true).await;
        sticky
            .on_slots_received(MembershipFormat::Sticky2025.current_slots(
                "!room:example.test",
                original.clone(),
                vec![],
            ))
            .await;
        current
            .on_slots_received(MembershipFormat::Current.current_slots(
                "!room:example.test",
                original,
                vec![],
            ))
            .await;
        assert!(sticky.slot_state("m.call#room").unwrap().is_open());
        assert_eq!(current.slot_state("m.call#room"), Some(SlotState::Closed));
        assert!(current.slot_state("m.call#ROOM").unwrap().is_open());
        for custom in ["m.call#breakout", "m.call#breakout#ROOM"] {
            assert!(sticky.slot_state(custom).unwrap().is_open());
            assert!(current.slot_state(custom).unwrap().is_open());
            assert_eq!(MembershipFormat::Sticky2025.token_slot_id(custom), custom);
        }
        // Refresh replaces only the original uppercase authority; an open
        // lower Current slot cannot revive it, including after its removal.
        sticky
            .on_slots_received(MembershipFormat::Sticky2025.current_slots(
                "!room:example.test",
                vec![wire_slot(
                    "m.call#ROOM",
                    "m.rtc.slot",
                    serde_json::json!({"status":"closed"}),
                )],
                vec![wire_slot(
                    "m.call#room",
                    "org.matrix.msc4143.rtc.slot",
                    stock_open_slot(),
                )],
            ))
            .await;
        assert_eq!(sticky.slot_state("m.call#room"), Some(SlotState::Closed));
        sticky
            .on_slots_received(MembershipFormat::Sticky2025.current_slots(
                "!room:example.test",
                vec![],
                vec![wire_slot(
                    "m.call#room",
                    "org.matrix.msc4143.rtc.slot",
                    stock_open_slot(),
                )],
            ))
            .await;
        assert_eq!(sticky.slot_state("m.call#room"), Some(SlotState::Closed));
        sticky
            .on_slots_received(MembershipFormat::Sticky2025.current_slots(
                "!other:example.test",
                vec![wire_slot("m.call#ROOM", "m.rtc.slot", stock_open_slot())],
                vec![],
            ))
            .await;
        assert_eq!(sticky.slot_state("m.call#room"), Some(SlotState::Closed));
        // RoomState still requests no slot subject: its existing no-slot policy
        // is distinct from either of these slot-bearing dialects.
        assert!(!MembershipFormat::RoomState.reads_slots());
        assert_eq!(
            MembershipFormat::RoomState.slot_id("m.call#ROOM"),
            Some("m.call#ROOM".into())
        );
        assert!(!sticky.has_backend() && !current.has_backend());
    }

    #[tokio::test]
    async fn projected_stock_slot_keeps_application_and_encrypted_room_requirements() {
        use matrix_rtc_call_sdk::SdkMatrixBackend;
        use matrix_rtc_core::{BaseRtcRoom, EncryptionMechanism, SlotState, feeder::IngestDialect};

        let stock = stock_open_slot();
        let projected = MembershipFormat::Sticky2025.current_slots(
            "!room:example.test",
            vec![wire_slot("m.call#ROOM", "m.rtc.slot", stock.clone())],
            vec![],
        );
        assert_eq!(serde_json::to_value(&projected[0].content).unwrap(), stock);
        let mut room = BaseRtcRoom::<SdkMatrixBackend>::new("!room:example.test");
        room.on_encryption_received(true).await;
        room.on_slots_received(projected).await;
        assert_eq!(
            room.slot_state("m.call#room")
                .unwrap()
                .open()
                .unwrap()
                .mechanism,
            Some(EncryptionMechanism::PerMember)
        );
        for invalid in [
            serde_json::json!({"status":"open", "application":{"type":"m.call"}}),
            serde_json::json!({"status":"open", "application":{"type":"m.call"}, "encryption":{"type":"unknown"}}),
            serde_json::json!({"status":"open", "application":{"type":"other"}, "encryption":{"type":"org.matrix.msc4143.per_member"}}),
            serde_json::json!({"status":"unknown", "application":{"type":"m.call"}, "encryption":{"type":"org.matrix.msc4143.per_member"}}),
        ] {
            room.on_slots_received(MembershipFormat::Sticky2025.current_slots(
                "!room:example.test",
                vec![wire_slot("m.call#ROOM", "m.rtc.slot", invalid)],
                vec![],
            ))
            .await;
            assert_eq!(room.slot_state("m.call#room"), Some(SlotState::Closed));
        }
    }

    #[test]
    fn exposed_sticky_modes_reject_plaintext_without_changing_legacy_policy() {
        for options in [
            CallOptions::default(),
            CallOptions::element_call_matrix_2_0(),
            CallOptions {
                auth_dialect: Some(LiveKitAuthDialect::LegacyService),
                ..CallOptions::element_call_matrix_2_0()
            },
            CallOptions {
                auth_dialect: Some(LiveKitAuthDialect::DirectDraft),
                ..CallOptions::element_call_matrix_2_0()
            },
        ] {
            assert!(matches!(
                options.validate_encryption(false),
                Err(RtcError::UnencryptedRoomUnsupported)
            ));
            assert!(options.validate_encryption(true).is_ok());
        }
        assert!(
            CallOptions::room_state_compatibility()
                .validate_encryption(false)
                .is_ok()
        );
    }

    #[test]
    fn legacy_room_state_options_use_the_pre_sticky_room_sentinel() {
        let options = CallOptions::room_state_compatibility();
        assert_eq!(options.interop_mode, InteropMode::RoomState);
        assert_eq!(options.slot_id, "m.call#room");
        assert_eq!(CallOptions::default().slot_id, "m.call#room");
    }

    #[test]
    fn roster_conversion_preserves_membership_and_media_state() {
        let info = ParticipantInfo::from(Participant {
            member_id: "membership-1".into(),
            user_id: "@alice:example.test".into(),
            device_id: Some("DEVICE".into()),
            is_local: false,
            reachable: true,
            streams: vec![
                StreamState {
                    kind: MediaStreamKind::Microphone,
                    muted: true,
                },
                StreamState {
                    kind: MediaStreamKind::ScreenShare,
                    muted: false,
                },
            ],
            hand_raised_at_ms: Some(42),
            joined_at_ms: None,
        });
        assert_eq!(info.member_id, "membership-1");
        assert_eq!(info.user_id, "@alice:example.test");
        assert_eq!(info.device_id.as_deref(), Some("DEVICE"));
        assert!(!info.is_local);
        assert!(info.reachable);
        assert_eq!(info.hand_raised_at_ms, Some(42));
        assert_eq!(
            info.streams,
            vec![
                ParticipantStreamInfo {
                    kind: RtcStreamKind::Microphone,
                    muted: true,
                },
                ParticipantStreamInfo {
                    kind: RtcStreamKind::ScreenShare,
                    muted: false,
                },
            ]
        );
    }
}
