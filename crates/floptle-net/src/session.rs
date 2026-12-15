//! `NetSession` — one endpoint of a running multiplayer session
//! (`docs/multiplayer.md` §9). The driver (editor play loop, later the
//! headless runtime) owns one per world and calls it once per gameplay tick:
//!
//! - **Server**: [`NetSession::tick_server`] after physics — polls the
//!   transport (joins/leaves/RPCs), then at the snapshot cadence sends changed
//!   transforms + `synced` vars to every client (periodic keyframes heal loss).
//! - **Client**: [`NetSession::tick_client`] — polls (welcome/spawns/snapshots/
//!   RPCs), buffers snapshot samples, and writes interpolated transforms into
//!   the world a fixed delay behind the newest server tick.
//!
//! v1 scope (phase 2b): server-authoritative replication only — prediction
//! (2c) and lag compensation (2d) layer on top of exactly these seams.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use floptle_core::math::{DVec3, Quat};
use floptle_core::transform::Transform;
use floptle_core::{Entity, Replicated, World};

use crate::predict::PredictedState;
use crate::transport::{Channel, Incoming, LinkStats, PeerId, Transport, SERVER};
use crate::value::NetValue;
use crate::wire::{
    AnimEntry, AnimLayerWire, InputCmd, Msg, NetInput, SnapEntry, SyncedEntry, PROTO_VERSION,
};

/// Which side of the wire this session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetRole {
    Server,
    Client,
}

/// **How long a joiner waits on a waking server** before calling it refused.
///
/// W targets under thirty seconds from the wake request to a server answering,
/// so ninety is three times the expected worst case — long enough that a slow
/// box is not mistaken for a broken one, short enough that a player is not left
/// staring at a promise nothing is going to keep. `net.join{timeout = …}`
/// overrides it.
pub const DEFAULT_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// Session happenings for the game layer (`net.on(...)` in Lua).
#[derive(Clone, Debug, PartialEq)]
pub enum JoinState {
    /// Sent, nothing back yet. A relay round trip lives here.
    Connecting,
    /// In. The session is real.
    Joined,
    /// **The lobby is real and its server is waking up.** Carries words for a
    /// human, not a status noun.
    ///
    /// A dedicated server that was slept to free its machine is "not yet", and
    /// [`JoinState::Refused`] means "never" by definition — so a cold start
    /// gets its own state rather than borrowing one that would tell a player
    /// holding a good code that the game does not exist. Distinct from
    /// `Connecting` by *timing*: that one resolves in a relay round trip, and a
    /// lobby screen written against it treats thirty seconds as a hang.
    Starting(String),
    /// It will never succeed, and this is why — usually a code that matches
    /// no lobby.
    ///
    /// The distinction this exists to draw: `net.join` does not block and
    /// `net.role()` reads "client" from the frame it is called, so a game
    /// that trusts role congratulates a player on joining a lobby that was
    /// never there. Waiting on this separates "not yet" from "never",
    /// which elapsed time cannot.
    Refused(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum NetEvent {
    /// Client: the server accepted us.
    Connected,
    /// Client: the server refused / went away.
    Disconnected(String),
    /// A player joined (server: transport-level; client: relayed).
    PeerJoined(PeerId),
    /// A player left. The reason is present when the server decided — a kick,
    /// with the words the operator gave — and `None` when they simply went
    /// away, which is every other case.
    PeerLeft(PeerId, Option<String>),
    /// Client: the server removed us, and this is why. Distinct from
    /// `Disconnected` on purpose: a kick has an explanation a player is owed,
    /// where a dropped link has none.
    Kicked(String),
}

/// Where an outgoing RPC goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcTarget {
    /// Client → server (the only legal client target).
    Server,
    /// Server → every connected client.
    All,
    /// Server → one client.
    Peer(PeerId),
}

/// A received remote call, ready for `onRpc` dispatch. `sender` is stamped by
/// the receiving side's transport identity — a client can't spoof it. `tick`
/// (client → server, `{withInput = true}`) is the server tick the sender
/// Perceived when firing — what `net.rewind` rewinds combat queries to (§7).
#[derive(Clone, Debug)]
pub struct ReceivedRpc {
    pub name: String,
    pub args: NetValue,
    pub sender: PeerId,
    pub tick: Option<u64>,
    /// A whole bulk message (`net.send`) rather than an RPC, for `onData`.
    /// Carried in the same queue so RPCs and bulk messages reach scripts in
    /// the order they were sent: an RPC sent after a level is handled after
    /// the level.
    pub data: Option<Vec<u8>>,
}

/// A bulk message on its way in: who from, its name, and how much of it has
/// arrived — what a loading bar for a joiner reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataProgress {
    pub sender: PeerId,
    pub name: String,
    pub got: u32,
    pub total: u32,
}

/// The largest bulk message, bytes. A level, a drawing or a character is
/// kilobytes to a few megabytes; the cap is what stops one peer asking
/// another to hold arbitrary memory.
pub const MAX_DATA_BYTES: usize = 16 << 20;

/// The largest slice a bulk message is cut into, well inside the relay's
/// per-message limit for a host ([`crate::relay::MAX_HOST_RELIABLE`]).
pub const DATA_SLICE: usize = 32 * 1024;

/// One slice of a bulk message as it came off the wire.
struct DataSlice {
    id: u32,
    name: String,
    total: u32,
    offset: u32,
    bytes: Vec<u8>,
}

/// A transfer being reassembled.
struct PartialData {
    name: String,
    total: u32,
    buf: Vec<u8>,
}

/// One queued outgoing message. RPCs and bulk messages share a queue so they
/// leave, and arrive, in the order the script sent them.
enum Outgoing {
    Rpc { target: RpcTarget, name: String, args: NetValue, stamp: Option<u64> },
    Data { target: RpcTarget, id: u32, name: String, bytes: Vec<u8> },
}

/// Per-entity `synced` script vars: (entity, script kind, name→value pairs).
pub type SyncedVars = Vec<(Entity, String, Vec<(String, NetValue)>)>;

/// Per-entity live physics state fed by the driver each tick (velocity +
/// grounded), so physics-synced snapshot entries carry what prediction needs.
pub type BodyStates = Vec<(Entity, [f32; 3], bool)>;

/// One controller layer's live playback as fed by the driver (pre-quantization).
/// Mirrors `floptle_anim::NetLayerState` without coupling this crate to it.
/// `dur`/`looped`/`rate` never hit the wire — they power the send-side change
/// predictor: a playing clip's time is foreseeable (t + elapsed·rate, wrapped
/// on loops), so an undisturbed animation costs zero bytes after its
/// transition. Only surprises (transitions, seeks, speed/weight edits, drift)
/// are sent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnimSrcLayer {
    pub state: Option<u16>,
    pub t: f32,
    pub weight: f32,
    pub dur: f32,
    pub looped: bool,
    pub rate: f32,
}

/// Per-animator states fed by the driver each tick: (networked entity, sub
/// index — which animator under that node, see `wire::AnimEntry::sub` —
/// controller-global speed, layers).
pub type AnimStates = Vec<(Entity, u8, f32, Vec<AnimSrcLayer>)>;

/// One buffered inbound animator entry: (server tick, local arrival tick, entry).
type AnimBufEntry = (u64, u64, AnimEntry);

/// What the server last sent for one animator — the change predictor's base.
struct AnimSent {
    tick: u64,
    speed: i16,
    layers: Vec<(AnimLayerWire, f32, bool, f32)>, // (+ dur, looped, rate)
}

/// Bandwidth guardrail: layers per animator on the wire (controllers with more
/// are pathological; the tail is silently untracked).
const MAX_ANIM_LAYERS: usize = 8;
/// Send-side time-prediction tolerance, seconds — beyond this the sender
/// re-syncs the layer's clock (a seek, a hitch, a rate the predictor missed).
const ANIM_TIME_TOLERANCE: f32 = 0.1;

/// The longest RPC name a server accepts from a client. A name is a Lua
/// identifier; two hundred and fifty-six characters is not one.
const MAX_RPC_NAME: usize = 256;

/// How many recent input ticks ride in every input packet (redundancy: a lost
/// packet doesn't lose a tick's input — later packets re-carry it). Inputs are
/// tiny, so the window is deep: an input only goes missing if this many
/// Consecutive packets all drop (0.5^10 ≈ 0.1% per tick at 50% loss) — and a
/// missing input is a guaranteed visible correction, so depth is cheap
/// insurance.
const INPUT_WINDOW: usize = 10;
/// Server-side per-peer input backlog cap, ticks.
const INPUT_BUFFER_CAP: usize = 64;
/// How many of a peer's unconfirmed applied ticks ride in one rollback fan-out.
///
/// Per peer, so nobody can crowd anybody out, and generous next to what a
/// healthy session needs: a peer stalls once it is `max_depth` (8) past the
/// confirmed frontier, so in an ordinary match every ring holds well under this
/// and the cap never binds. It binds only when a peer has stopped confirming
/// entirely — where the oldest ticks are the ones that matter and the newest
/// are speculation nobody can use yet, which is why the fan-out takes from the
/// front.
const FANOUT_PER_PEER: usize = 24;

/// What one snapshot entry costs a client's byte budget: a NetId, a position,
/// a rotation. Approximate on purpose — the budget is a rationing policy, not
/// an accounting ledger, and encoding every candidate to measure it exactly
/// would cost more than the rationing saves.
const SNAP_ENTRY_BYTES: usize = 8 + 3 * 8 + 4 * 4;
/// A transform baseline: the position and rotation an audience was last told.
type Pose = ([f64; 3], [f32; 4]);
/// The extra a physics-synced entry carries: velocity plus a grounded flag.
const SNAP_BODY_BYTES: usize = 3 * 4 + 1;

/// One replicable node, gathered once per snapshot round and then reused for
/// every peer — walking the world per peer would put back exactly the
/// `players × entities` cost interest management exists to remove.
struct Replicable {
    id: u64,
    entity: Entity,
    rep: Replicated,
    pos: [f64; 3],
    rot: [f32; 4],
}

/// Client-side per-entity snapshot history for interpolation.
struct InterpBuf {
    samples: VecDeque<(u64, [f64; 3], [f32; 4])>,
    interp: bool,
    /// Per-node render delay behind the newest server tick, in ticks
    /// ([`Replicated::interp_delay`] — tweakable on the Networked component).
    delay: u64,
}

impl InterpBuf {
    fn new(rep: &Replicated) -> Self {
        Self { samples: VecDeque::new(), interp: rep.interp, delay: rep.interp_delay as u64 }
    }
}

const MAX_SAMPLES: usize = 32;
/// Default: snapshot every 2 ticks (30 Hz at the 60 Hz tick).
const SNAPSHOT_EVERY: u8 = 2;
/// A keyframe (full state) every N snapshots — heals unreliable-channel loss.
const KEYFRAME_EVERY: u32 = 30;

/// Ticks between per-peer [`Msg::InputAck`] sends (4 Hz at the 60 Hz tick).
const INPUT_ACK_EVERY: u64 = 15;

/// One additive layer a session is running.
#[derive(Clone, Debug)]
struct LayerRec {
    tag: String,
    scene: String,
    offset: [f64; 3],
    environment: bool,
    id_base: u64,
    ents: Vec<Entity>,
}

/// What the server told a client to do with a layer, for the driver: load the
/// scene (then [`NetSession::bind_layer`]) or take it away (after
/// [`NetSession::drop_layer`]).
#[derive(Clone, Debug, PartialEq)]
pub enum LayerEvent {
    Load { tag: String, scene: String, offset: [f64; 3], environment: bool, id_base: u64 },
    Unload { tag: String },
}

/// The most the auto-lead may add to a client's input lead, in ticks (half a
/// second at 60 Hz). Past it the margin is mis-measured, not short.
pub const MAX_AUTO_LEAD: i64 = 30;

/// A Hello-to-Welcome round trip longer than this measured a server waking
/// up, not the link, and is not used as the RTT.
const HANDSHAKE_RTT_MAX_MS: f32 = 2000.0;

pub struct NetSession {
    role: NetRole,
    transport: Box<dyn Transport>,
    // --- identity ---
    net_to_ent: HashMap<u64, Entity>,
    ent_to_net: HashMap<Entity, u64>,
    next_id: u64,
    // --- server ---
    peers: Vec<PeerId>,
    /// Last transform sent per (audience, NetId) — the delta baseline.
    /// `None` is the broadcast audience: one baseline shared by every client,
    /// which is exactly right when every client gets the same snapshot.
    /// `Some(peer)` is that client's own, which interest management needs
    /// because no two clients are told the same thing any more.
    last_sent: HashMap<(Option<PeerId>, u64), Pose>,
    last_synced: HashMap<(Option<PeerId>, u64, String, String), NetValue>,
    /// Client: how the join attempt is going. `net.joinState()` reads it, so a
    /// lobby screen can say "no such lobby" instead of counting to ten.
    join_state: JoinState,
    /// When this client first heard that a server was waking,
    /// for the deadline below. `None` for a join that never waited on one.
    starting_since: Option<floptle_core::time::Instant>,
    /// How long to wait on a waking server before calling it refused.
    /// `net.join{timeout = …}`; see [`DEFAULT_JOIN_TIMEOUT`].
    join_timeout: std::time::Duration,
    /// Interest management (`docs/multiplayer.md` §5.2). Off by default.
    interest: crate::interest::InterestConfig,
    /// Per-client relevant sets and priority accumulators. Empty and unused
    /// while `interest.enabled` is false.
    interest_sets: crate::interest::InterestSets,
    /// What the last snapshot cost each client — read by the 🌐 panel so the
    /// feature is visible while it runs. Also empty while interest is off.
    interest_stats: HashMap<PeerId, crate::interest::InterestStat>,
    /// Who each connected peer is. An anonymous peer has an
    /// entry too — it says it is anonymous, which is different from having no
    /// answer at all.
    identities: HashMap<PeerId, crate::identity::Identity>,
    /// Who this server will admit, consulted before a join is accepted.
    join_policy: crate::identity::JoinPolicy,
    /// The most peers this server will carry at once, or `None` for no ceiling
    /// of its own. See [`NetSession::set_max_peers`].
    max_peers: Option<u32>,
    /// How a claim becomes an identity. `AssertedOnly` by default — see
    /// [`crate::identity`] for why that is the honest default rather than a
    /// stub.
    verifier: Box<dyn crate::identity::Verifier>,
    /// Join refusals and kicks, in words, for a process with no Console. Drained
    /// by the driver each tick.
    join_log: Vec<String>,
    /// Peers kicked last tick, whose links close this one — see [`Self::kick`].
    pending_hangup: Vec<PeerId>,
    /// Messages from clients the server refused to act on: a server-only
    /// variant a client had no business sending, or an RPC whose value broke
    /// the guardrails a stock client applies at queue time. Counted rather
    /// than only ignored, so a modified client shows up as a number.
    refused_from_clients: u64,
    /// Server: who may hear each speaker. `None` (absent) = everyone.
    ///
    /// **This is where proximity voice is enforced, and it has to be here.**
    /// Attenuating a stream every client already received is a volume slider a
    /// modified client turns back up — and in a game where hearing someone is
    /// knowing where they are, that is the difference between a mode that can
    /// ship competitively and one that cannot. So a speaker's frames are
    /// forwarded only to the peers the game names, and a client it does not
    /// name never receives the bytes at all.
    voice_forward: HashMap<PeerId, Vec<PeerId>>,
    /// Voice frames received since the last drain — (speaker, seq, payload).
    ///
    /// Bounded, because a driver that never drains it is a real configuration
    /// rather than a bug: a dedicated server forwards voice and listens to none
    /// of it, having no output device and nobody sitting at it. Unbounded, this
    /// would be a slow leak that only shows up on the machine expected to stay
    /// up for weeks.
    voice_in: Vec<(PeerId, u16, Vec<u8>)>,
    /// This endpoint's outgoing voice frame counter.
    voice_seq: u16,
    /// The game's own say on relevance, per (peer, NetId): `false` withholds a
    /// node from that client, `true` pins it regardless of distance or sight.
    /// Absent = the radius and the occlusion test decide. `net.setRelevant`.
    ///
    /// A pin can never expose or hide a client's own avatar: it is what that
    /// client reconciles its prediction against, and a game that hid it would
    /// get a player who cannot see themselves rather than an error.
    relevance_pins: HashMap<(PeerId, u64), bool>,
    /// Current synced values, refreshed by the driver each tick (diffed here).
    synced_now: SyncedVars,
    /// Runtime spawns alive right now, for late-joiner catch-up. Keyed by the
    /// subtree's root NetId; the string is a RON `Vec<NodeDoc>`.
    spawned_docs: HashMap<u64, (String, Option<PeerId>)>,
    /// Every entity a runtime spawn produced, root first — what a despawn has
    /// to take away. Held on both roles: a subtree's non-networked children
    /// (the camera, the arms mesh, the item socket) have no NetId of their own,
    /// so nothing else records that they belong to the root.
    spawned_ents: HashMap<u64, Vec<Entity>>,
    snap_count: u32,
    /// The scene generation: bumped by every [`Self::switch_scene`], carried on
    /// scene-scoped messages (snapshots/spawns/despawns) so old-scene state
    /// still in flight can't apply to the new scene's same-numbered NetIds.
    /// Clients adopt it from `Welcome` / `Scene`.
    scene_epoch: u8,
    /// The running scene, as a project-root-relative path — what `Welcome`
    /// tells late joiners. Set by the driver ([`Self::set_scene`]).
    scene: String,
    /// Client: a scene the server told us to be in (from `Scene` or a
    /// `Welcome` naming one), awaiting the driver's load + rebind.
    scene_switch_in: Option<String>,
    /// Client: a switch is announced but [`Self::rebind_scene`] hasn't run —
    /// scene-scoped messages are dropped until the driver rebinds (the old
    /// id map must never eat the new scene's snapshots).
    scene_pending: bool,
    /// Client: the new scene's spawns, despawns and owner changes that arrived
    /// while the swap was pending — sent by a server that switched and spawned
    /// in the same breath, received by a client still loading. Applied, in
    /// order, the moment the driver rebinds; a stale epoch's are still dropped.
    /// Bounded, so a client that never rebinds cannot grow it without limit.
    held_for_rebind: Vec<Msg>,
    /// The additive layers this session is running, in load order: on the
    /// server, what a late joiner is told to load; on a client, what the
    /// driver has bound.
    layers: Vec<LayerRec>,
    /// Client: layer loads and unloads the server announced, for the driver.
    layers_in: Vec<LayerEvent>,
    /// Live body states fed by the driver each tick (velocity + grounded per
    /// physics-synced entity) — carried in snapshots for prediction.
    body_states: HashMap<Entity, ([f32; 3], bool)>,
    /// Current animator states, refreshed by the driver each tick (diffed here
    /// against `last_anim`'s time prediction).
    anims_now: AnimStates,
    /// Per-(audience, NetId, sub) last-sent animator state — the change
    /// predictor's base. Audience as for [`Self::last_sent`].
    last_anim: HashMap<(Option<PeerId>, u64, u8), AnimSent>,
    /// Gameplay-tick length in seconds (the time predictor's clock); the
    /// driver sets it at session start. Default 60 Hz.
    tick_dt: f32,
    /// Server diagnostics: ticks where a peer's exact input hadn't arrived and
    /// repeat-last was used. Nonzero while moving = clock skew too tight
    /// (mispredictions on the owner) — the harness surfaces it.
    late_inputs: u64,
    /// Per-peer received input commands, keyed by tick (prediction §6: the
    /// server replays the owner's real input through the same script).
    peer_inputs: HashMap<PeerId, VecDeque<InputCmd>>,
    /// Per-peer last input actually used — the repeat-last fallback when a
    /// tick's command hasn't arrived (late/lost).
    last_input: HashMap<PeerId, NetInput>,
    /// This peer's action-map fingerprint, compared at hello time. Zero means
    /// "no map" — a project that hasn't defined actions yet, which is fine as
    /// long as both sides agree.
    input_map_hash: u64,
    /// Per-peer input-buffer margin, ewma over [`Self::input_for`] calls:
    /// newest buffered stamp − the tick being consumed. Shipped back in
    /// [`Msg::InputAck`] so the owner can auto-tune its lead.
    peer_margin: HashMap<PeerId, f32>,
    /// Per-peer repeat-last count (the per-peer breakdown of `late_inputs`).
    peer_late: HashMap<PeerId, u64>,
    // --- client ---
    connected: bool,
    /// Our peer id, from `Welcome` (None until connected).
    my_peer: Option<PeerId>,
    /// The server tick stamped in `Welcome` — the client's first fix on the
    /// server's clock (real links run two independent tick clocks).
    welcome_tick: Option<u64>,
    /// Added to every outgoing input tick stamp: translates the client's local
    /// tick numbering into the server's, plus a lead margin so inputs arrive
    /// before the server simulates their tick. 0 on the in-editor harness
    /// (client and hidden server share one clock). Set by the driver once the
    /// link's RTT is known; authoritative states translate back via
    /// [`Self::input_stamp_offset`].
    stamp_offset: i64,
    /// Auto-tune the stamp offset from [`Msg::InputAck`] margins (real links
    /// only — the in-editor harness shares one clock and must stay at 0).
    auto_lead: bool,
    /// Recent (stamp, local tick) pairs from [`Self::send_input`] — the exact
    /// translation reconcile needs, valid even across auto-lead nudges (the
    /// arithmetic `− stamp_offset` is only right for the current offset).
    sent_stamps: VecDeque<(u64, u64)>,
    /// The local tick of the newest [`Self::send_input`] (auto-tune cooldown).
    last_local_tick: u64,
    /// Local tick of the last auto-lead nudge.
    last_lead_change: u64,
    /// Latest [`Msg::InputAck`] payload from the server, if any.
    ack: Option<(i32, u64)>,
    /// Auto-lead adjustments since the last drain: (new offset, margin seen).
    lead_events: Vec<(i64, i32)>,
    /// Ticks the auto-lead has added in all, capped at [`MAX_AUTO_LEAD`].
    lead_added: i64,
    /// Client: when the Hello went out, and the round trip to the Welcome —
    /// a real RTT on a transport that reports none of its own (WebSocket).
    hello_sent_at: Option<floptle_core::time::Instant>,
    /// Client: the Hello is held for [`Self::present_identity`].
    hello_unsent: bool,
    handshake_rtt_ms: Option<f32>,
    interp: HashMap<u64, InterpBuf>,
    latest_server_tick: u64,
    /// Outgoing input window (last few ticks, resent redundantly).
    input_window: VecDeque<InputCmd>,
    /// Authoritative states received for our own predicted node, for the
    /// driver's reconcile step: (entity, server tick, state).
    predicted_in: Vec<(Entity, u64, PredictedState)>,
    /// Replicated spawns materialized since the last drain — (NetId, entity,
    /// owner). The driver registers physics bodies / binds prediction.
    ///
    /// Every entity the spawn created is listed, not only the replicated ones:
    /// a rig's collider, mesh and lights are as likely to hang off a child as
    /// off the root, and a child the driver never hears about is a body that
    /// never registers and a model that never imports. A child with no NetId of
    /// its own is listed under its root's id.
    spawned_in: Vec<(u64, Entity, Option<PeerId>)>,
    /// Entities despawned since the last drain (their bodies must go too).
    despawned_in: Vec<u32>,
    /// Ownership reassignments received since the last drain — (NetId, entity,
    /// new owner). The driver re-binds prediction: a node handed to us becomes
    /// the predicted avatar, one handed away becomes snapshot-driven.
    owner_changed_in: Vec<(u64, Entity, Option<PeerId>)>,
    /// Received animator entries per NetId, buffered as (server tick, local
    /// arrival tick, entry) so they apply on the same delayed timeline as the
    /// transforms they accompany — a jump animation lands with the jump arc,
    /// not `interp_delay` early. The local arrival tick bounds the wait when
    /// traffic is sparse (a still NPC emoting sends nothing else, so the
    /// server-tick clock stalls): an entry applies at most `delay` local
    /// ticks after it arrived.
    anim_bufs: HashMap<(u64, u8), VecDeque<AnimBufEntry>>,
    /// Local tick_client call counter (the sparse-traffic aging clock above).
    client_ticks: u64,
    /// (NetId, sub)s whose first animator state was already applied (the first
    /// skips the interp delay — a late joiner's baseline shows immediately).
    anim_started: HashSet<(u64, u8)>,
    /// Animator updates due this tick, for the driver's apply step.
    anims_due: Vec<(Entity, AnimEntry)>,
    // --- rollback (docs/multiplayer.md §5) ---
    /// Is this session simulating by rollback? Set by the driver from the
    /// scene's `Rollback` nodes. It changes what the host does with inputs
    /// (fan them out to everyone, rather than consume them itself) and turns
    /// auto input lead off, because the fixed delay replaces it.
    rollback: bool,
    /// Entity indices a local rollback driver is simulating right now, pushed
    /// in every frame by whoever owns the driver. See [`Session::set_locally_driven`].
    locally_driven: std::collections::HashSet<u32>,
    /// Snapshot samples refused because a driver owns the node, by entity.
    /// Non-empty means the session flag and the driver disagreed.
    driven_drops: std::collections::HashMap<u32, u64>,
    /// The session's fixed input delay in ticks (§2.2). Host-set, carried in
    /// `Welcome` + `RollbackStart`, identical on every peer — mismatched delay
    /// is mismatched simulation.
    input_delay: u8,
    /// Peer→slot assignment, index = slot. `slots[0]` is always the host.
    rollback_slots: Vec<PeerId>,
    /// The match's RNG seed (§3) — host-chosen, carried in `RollbackStart`,
    /// identical on every peer. What `net.random()` draws from.
    rollback_seed: u64,
    /// Every peer's recent applied-tick inputs, **one ring per peer** — the
    /// redundant window the host echoes to everyone each tick. On the host this
    /// is the session input log, which is what makes replays, the referee and
    /// (later) spectators nearly free (§5).
    ///
    /// Per peer, not one shared fifo, and the distinction is load-bearing.
    /// Shared, a peer that resends its window every tick (which every peer
    /// does, that being the whole loss strategy) evicts other peers' oldest
    /// entries — and the oldest entry is exactly the tick a starved peer is
    /// waiting for. That deadlocked a live match permanently off one lost
    /// datagram. Per-peer rings make crowding impossible.
    ///
    /// `BTreeMap`, not `HashMap`: the fan-out is built by iterating this, and a
    /// packet whose contents depend on hash order is a packet that differs
    /// between two runs of the same match.
    rollback_rings: BTreeMap<PeerId, VecDeque<InputCmd>>,
    /// What each peer has told us its rollback frontier is — the newest applied
    /// tick for which they hold every peer's real input (`Msg::Input`'s
    /// `confirmed`; our own entry is set locally by the driver).
    ///
    /// The retention floor comes from the minimum of these, never from our own
    /// frontier alone. "I have everyone's input for T" does not imply "everyone
    /// has everyone's input for T", and dropping on the former is the bug this
    /// field exists to make impossible.
    peer_confirmed: HashMap<PeerId, u64>,
    /// Our own driver's frontier, as last reported by
    /// [`Self::set_rollback_confirmed`] — what a client ships to the host.
    rollback_confirmed: u64,
    /// Applied-tick inputs received for other peers — from a client on the
    /// host, from the host's fan-out on a client. The driver drains these into
    /// `Rollback::add_remote`.
    rollback_in: Vec<(PeerId, u64, NetInput)>,
    /// Client: a `RollbackStart` received since the last drain — the cue to
    /// (re)start the local driver at tick 0.
    rollback_start_in: Option<(Vec<PeerId>, u8, u64)>,
    /// Host: the match input log, when recording. Inputs plus the seed are the
    /// replay (`crate::replay`) — and the same log is what the referee
    /// re-simulates from.
    record: Option<crate::replay::InputLog>,
    /// Round-trip probes in flight: `(id, peer)` ⏵ when it was sent. Cleared
    /// on reply and aged out, so a peer that stops answering doesn't leak one
    /// entry per probe.
    pings_out: HashMap<(u32, PeerId), floptle_core::time::Instant>,
    /// Next probe id.
    ping_id: u32,
    /// Smoothed application-level round trip per peer, milliseconds. This is
    /// the honest number through a relay, where the transport can only see its
    /// own leg.
    peer_rtt: HashMap<PeerId, f32>,
    /// Host: newly recorded log entries, drained by whoever is shadowing the
    /// match (the referee). Handed out as they arrive rather than by cloning
    /// the log, which would cost the whole match every tick.
    record_out: Vec<crate::replay::LogEntry>,
    /// Host: the referee's checksum per confirmed tick — from a simulation that
    /// never guessed. When one exists, peers are judged against it rather than
    /// against each other, which is the difference between "someone is wrong"
    /// and "peer 3 is wrong".
    referee_hashes: HashMap<u64, u64>,
    /// Host: `(tick, peer)` where a peer's state disagreed with the referee.
    referee_faults: Vec<(u64, PeerId)>,
    /// Ticks where the referee disagreed with every peer while the peers agreed
    /// with each other — the referee is the one that is wrong, and the match
    /// must not be killed for it.
    referee_outliers: Vec<u64>,
    /// Host: reported checksums per confirmed tick, `(peer, hash)` (§6).
    state_hashes: HashMap<u64, Vec<(PeerId, u64)>>,
    /// Post-mortem breakdowns for a tick that already desynced, per peer.
    /// Only ever populated after the match is lost.
    state_details: HashMap<u64, Vec<PeerDetail>>,
    /// Ticks a desync was detected or announced for, for the driver to surface.
    desyncs_in: Vec<u64>,
    // --- both ---
    events: Vec<NetEvent>,
    rpcs_in: Vec<ReceivedRpc>,
    /// Queued outgoing RPCs; the `Option<u64>` is the perceived-tick stamp
    /// (`withInput` on a client — captured at queue time, when the caller's
    /// view of the world is exactly what it acted on).
    rpcs_out: Vec<Outgoing>,
    /// Bulk messages still arriving, by (sender, transfer id).
    data_partial: HashMap<(PeerId, u32), PartialData>,
    /// The next outgoing transfer's id.
    next_data_id: u32,
    synced_in: SyncedVars,
}

/// One peer's labelled per-value breakdown of a desynced tick.
pub type PeerDetail = (PeerId, Vec<(String, u64)>);

/// Every labelled value the peers disagree about, in snapshot order.
///
/// A free function so the comparison can be tested without a live session on a
/// real transport — the reports it folds arrive from several machines over
/// several frames, which is not a shape a unit test can drive.
///
/// Only the values that actually differ come back: the report's whole job is to
/// point at one thing, and a list that also contains everything that agreed is
/// the report that named nothing.
#[allow(clippy::type_complexity)]
pub fn diff_details(reports: &[PeerDetail]) -> Vec<(String, Vec<(PeerId, u64)>)> {
    if reports.len() < 2 {
        return Vec::new();
    }
    // Union of labels, in the order the first reporter produced them, so the
    // output reads in the same order as the snapshot itself.
    let mut order: Vec<&String> = Vec::new();
    for (_, entries) in reports {
        for (label, _) in entries {
            if !order.contains(&label) {
                order.push(label);
            }
        }
    }
    let mut out = Vec::new();
    for label in order {
        let mut per_peer: Vec<(PeerId, u64)> = Vec::new();
        for (peer, entries) in reports {
            if let Some((_, h)) = entries.iter().find(|(l, _)| l == label) {
                per_peer.push((*peer, *h));
            }
        }
        // A value one peer does not have at all is also a divergence — the two
        // snapshots are a different shape, which is worth naming.
        let disagrees =
            per_peer.windows(2).any(|w| w[0].1 != w[1].1) || per_peer.len() < reports.len();
        if disagrees {
            out.push((label.clone(), per_peer));
        }
    }
    out
}

impl NetSession {
    /// `input_map_hash` is this peer's `floptle_input::InputMap::hash()`.
    /// Input commands index actions by position in that map, so a joiner whose
    /// map has a different shape is refused rather than allowed to desync.
    /// Anything the relay said that a developer should read, drained.
    ///
    /// Empty for every transport but a managed relay — see
    /// [`Transport::take_notices`]. The host drains it each tick and puts it
    /// wherever that host shows a developer things: the editor's console, a
    /// dedicated server's stdout, or the game's own UI.
    pub fn take_notices(&mut self) -> Vec<String> {
        self.transport.take_notices()
    }

    /// The lobby code players join with, **as the transport believes it right
    /// now** rather than as it was at startup.
    ///
    /// `None` on every transport but a relay host, and `None` on one whose
    /// relay is unreachable — see [`Transport::lobby_code`].
    pub fn lobby_code(&self) -> Option<String> {
        self.transport.lobby_code()
    }

    /// Put this session in the directory, or take it out — see
    /// [`Transport::set_listing`].
    pub fn set_listing(&mut self, listing: Option<crate::Listing>) -> Result<(), String> {
        self.transport.set_listing(listing)
    }

    /// Where this session's listing stands — see [`Transport::listing_status`].
    pub fn listing_status(&self) -> crate::ListingStatus {
        self.transport.listing_status()
    }

    pub fn server(transport: Box<dyn Transport>, input_map_hash: u64) -> Self {
        let mut s = Self::new(NetRole::Server, transport);
        s.input_map_hash = input_map_hash;
        s
    }

    /// Client: says hello immediately; `Connected` arrives via events once the
    /// server welcomes us.
    pub fn client(transport: Box<dyn Transport>, input_map_hash: u64) -> Self {
        Self::client_as(transport, input_map_hash, None)
    }

    /// [`Self::client`], presenting an account identity in the handshake.
    ///
    /// Optional by design: a LAN or friends game with nobody signed in has to
    /// keep working exactly as it does today, so an absent claim is a normal
    /// state and not an error. The server decides whether it will admit one
    /// (`net.host{ requireIdentity = true }`).
    pub fn client_as(
        transport: Box<dyn Transport>,
        input_map_hash: u64,
        identity: Option<crate::wire::IdentityClaim>,
    ) -> Self {
        let mut s = Self::client_awaiting_identity(transport, input_map_hash);
        s.present_identity(identity);
        s
    }

    /// A client whose handshake waits for [`Self::present_identity`]: the
    /// join is under way, but the Hello is held while the player's join token
    /// is fetched. The session reads as connecting meanwhile.
    pub fn client_awaiting_identity(transport: Box<dyn Transport>, input_map_hash: u64) -> Self {
        let mut s = Self::new(NetRole::Client, transport);
        s.input_map_hash = input_map_hash;
        s.hello_unsent = true;
        s
    }

    /// Send the held Hello with this identity. Once only; later calls do
    /// nothing, so a token that arrives after a timeout gave up on it is
    /// harmless.
    pub fn present_identity(&mut self, identity: Option<crate::wire::IdentityClaim>) {
        if !std::mem::take(&mut self.hello_unsent) {
            return;
        }
        let hello = Msg::Hello { proto: PROTO_VERSION, input_map: self.input_map_hash, identity };
        self.transport.send(SERVER, Channel::Reliable, &hello.encode());
        self.hello_sent_at = Some(floptle_core::time::Instant::now());
    }

    /// Is the Hello still held for an identity?
    pub fn awaiting_identity(&self) -> bool {
        self.hello_unsent
    }

    fn new(role: NetRole, transport: Box<dyn Transport>) -> Self {
        Self {
            role,
            transport,
            net_to_ent: HashMap::new(),
            ent_to_net: HashMap::new(),
            input_map_hash: 0,
            next_id: 1,
            peers: Vec::new(),
            last_sent: HashMap::new(),
            last_synced: HashMap::new(),
            join_state: JoinState::Connecting,
            starting_since: None,
            join_timeout: DEFAULT_JOIN_TIMEOUT,
            interest: crate::interest::InterestConfig::default(),
            interest_sets: crate::interest::InterestSets::default(),
            interest_stats: HashMap::new(),
            identities: HashMap::new(),
            join_policy: crate::identity::JoinPolicy::default(),
            max_peers: None,
            verifier: Box::new(crate::identity::AssertedOnly),
            join_log: Vec::new(),
            pending_hangup: Vec::new(),
            refused_from_clients: 0,
            voice_forward: HashMap::new(),
            voice_in: Vec::new(),
            voice_seq: 0,
            relevance_pins: HashMap::new(),
            synced_now: Vec::new(),
            spawned_docs: HashMap::new(),
            spawned_ents: HashMap::new(),
            snap_count: 0,
            scene_epoch: 0,
            scene: String::new(),
            scene_switch_in: None,
            scene_pending: false,
            held_for_rebind: Vec::new(),
            layers: Vec::new(),
            layers_in: Vec::new(),
            body_states: HashMap::new(),
            late_inputs: 0,
            peer_inputs: HashMap::new(),
            last_input: HashMap::new(),
            peer_margin: HashMap::new(),
            peer_late: HashMap::new(),
            connected: false,
            my_peer: None,
            welcome_tick: None,
            stamp_offset: 0,
            auto_lead: false,
            sent_stamps: VecDeque::new(),
            last_local_tick: 0,
            last_lead_change: 0,
            ack: None,
            lead_events: Vec::new(),
            lead_added: 0,
            hello_sent_at: None,
            hello_unsent: false,
            handshake_rtt_ms: None,
            interp: HashMap::new(),
            latest_server_tick: 0,
            input_window: VecDeque::new(),
            predicted_in: Vec::new(),
            spawned_in: Vec::new(),
            despawned_in: Vec::new(),
            owner_changed_in: Vec::new(),
            anim_bufs: HashMap::new(),
            anim_started: HashSet::new(),
            anims_due: Vec::new(),
            client_ticks: 0,
            rollback: false,
            locally_driven: std::collections::HashSet::new(),
            driven_drops: std::collections::HashMap::new(),
            input_delay: crate::rollback::DEFAULT_INPUT_DELAY,
            rollback_slots: Vec::new(),
            rollback_seed: 0,
            rollback_rings: BTreeMap::new(),
            peer_confirmed: HashMap::new(),
            rollback_confirmed: 0,
            rollback_in: Vec::new(),
            rollback_start_in: None,
            pings_out: HashMap::new(),
            ping_id: 0,
            peer_rtt: HashMap::new(),
            record: None,
            record_out: Vec::new(),
            referee_hashes: HashMap::new(),
            referee_faults: Vec::new(),
            referee_outliers: Vec::new(),
            state_hashes: HashMap::new(),
            state_details: HashMap::new(),
            desyncs_in: Vec::new(),
            events: Vec::new(),
            rpcs_in: Vec::new(),
            rpcs_out: Vec::new(),
            data_partial: HashMap::new(),
            next_data_id: 1,
            synced_in: Vec::new(),
            anims_now: Vec::new(),
            last_anim: HashMap::new(),
            tick_dt: 1.0 / 60.0,
        }
    }

    pub fn role(&self) -> NetRole {
        self.role
    }

    /// Client: has the server welcomed us yet?
    pub fn is_connected(&self) -> bool {
        self.role == NetRole::Server || self.connected
    }

    /// Client: how many replicated nodes the server is actually **sending state
    /// for** — not how many this client happens to know the ids of.
    ///
    /// The distinction is the whole point. `net_entities` counts what
    /// `register_scene` bound locally, which is every replicated node in the
    /// scene file whether or not a single byte about it ever arrives — so
    /// reading it as "what this client can see" reports a working interest
    /// filter as though it were doing nothing. This counts nodes with at least
    /// one snapshot sample, which is what `net.setRelevant(node, peer, false)`
    /// takes away and therefore the number a relevancy test has to read.
    ///
    /// It is a client-side measure and answers 0 on a server.
    pub fn nodes_receiving(&self) -> usize {
        self.interp.values().filter(|b| !b.samples.is_empty()).count()
    }

    /// Server: currently connected client peers.
    pub fn peers(&self) -> &[PeerId] {
        &self.peers
    }

    // -- identity and moderation -----------------------------

    /// Who a connected peer is. `None` for a peer that is not on the roster.
    ///
    /// Read [`crate::identity::Identity::verified`] before acting on `id`: an
    /// unverified claim is what the client said, and until an audience-scoped
    /// credential exists there is no other kind. See [`crate::identity`].
    pub fn identity(&self, peer: PeerId) -> Option<&crate::identity::Identity> {
        self.identities.get(&peer)
    }

    /// Server: who this server will admit. Consulted before a join is accepted,
    /// so a ban is a closed door rather than a kick you repeat forever.
    /// Cap how many peers this server carries at once (`--max-players`).
    ///
    /// **Refused at the door, never enforced by dropping somebody.** A ceiling
    /// that could remove a player who is already in would make reaching your
    /// own limit look like a crash to whoever got unlucky — so the only thing
    /// a full server does is turn away the next arrival, with a sentence that
    /// says the server is full rather than leaving them to guess.
    ///
    /// This is the *operator's* ceiling and it is not the plan's: a managed
    /// relay applies the subscription's CCU limit independently, and a
    /// dedicated server is reached directly, where nobody is metering.
    pub fn set_max_peers(&mut self, max: Option<u32>) {
        self.max_peers = max;
    }

    /// The ceiling in force, for whoever set it to check that it arrived.
    pub fn max_peers(&self) -> Option<u32> {
        self.max_peers
    }

    pub fn set_join_policy(&mut self, policy: crate::identity::JoinPolicy) {
        self.join_policy = policy;
    }

    pub fn join_policy(&self) -> &crate::identity::JoinPolicy {
        &self.join_policy
    }

    /// Server: how a presented claim becomes an identity. The seam an
    /// audience-scoped provider check plugs into.
    pub fn set_verifier(&mut self, verifier: Box<dyn crate::identity::Verifier>) {
        self.verifier = verifier;
    }

    /// Server: remove a peer, telling it why.
    ///
    /// The reason travels first, so the client's UI can say what happened
    /// instead of showing the generic "connection lost" that every unexplained
    /// drop produces. Then the roster entry goes on this side of the wire: a
    /// client that ignores the message is off the session regardless, and its
    /// traffic is dropped rather than merely discouraged.
    ///
    /// Kicking is not banning. Without a stable id a kick lasts until the
    /// offender reconnects — pair it with [`Self::set_join_policy`].
    pub fn kick(&mut self, peer: PeerId, reason: &str) -> bool {
        debug_assert_eq!(self.role, NetRole::Server, "only the server kicks");
        if !self.peers.contains(&peer) {
            return false;
        }
        let msg = Msg::Kicked { reason: reason.to_string() }.encode();
        self.transport.send(peer, Channel::Reliable, &msg);
        let who = self
            .identities
            .get(&peer)
            .map(|i| i.label())
            .unwrap_or_else(|| "an unknown peer".into());
        self.log_join(format!("kicked peer {peer} ({who}): {reason}"));
        // The roster entry goes now — that is the removal, and it is what stops
        // the peer's traffic being acted on. Hanging up the link is deferred by
        // a tick, because closing a connection discards whatever has not gone
        // out yet, and the one thing that must go out is the reason. Kicking
        // somebody and leaving them staring at a generic "connection lost" is
        // the failure this whole card exists to remove.
        self.pending_hangup.push(peer);
        self.drop_peer_with(peer, Some(reason.to_string()));
        true
    }

    // -- voice chat ------------------------------------------

    /// Client: send one encoded 20 ms frame from this machine's microphone.
    ///
    /// Fire and forget on the unreliable channel. A frame that does not arrive
    /// is a gap the listener's decoder conceals; a frame that arrives late is
    /// worse than one that never arrives at all.
    pub fn send_voice(&mut self, frame: &[u8]) {
        if self.role != NetRole::Client || !self.connected {
            return;
        }
        let seq = self.voice_seq;
        self.voice_seq = self.voice_seq.wrapping_add(1);
        let msg = Msg::VoiceUp { seq, frame: frame.to_vec() }.encode();
        self.transport.send(SERVER, Channel::UnreliableSequenced, &msg);
    }

    /// Server: speak as the host — the host is a player too, and its voice
    /// reaches the same peers under the same forwarding rules.
    pub fn host_voice(&mut self, frame: &[u8]) {
        if self.role != NetRole::Server {
            return;
        }
        let seq = self.voice_seq;
        self.voice_seq = self.voice_seq.wrapping_add(1);
        self.forward_voice(SERVER, seq, frame);
    }

    /// Server: restrict who hears `speaker`. An empty list means nobody; call
    /// [`Self::clear_voice_forward`] to go back to everyone.
    ///
    /// A game using proximity voice sets this from distance every tick or so.
    pub fn set_voice_forward(&mut self, speaker: PeerId, to: Vec<PeerId>) {
        self.voice_forward.insert(speaker, to);
    }

    /// Server: `speaker` is heard by everyone again (the default).
    pub fn clear_voice_forward(&mut self, speaker: PeerId) {
        self.voice_forward.remove(&speaker);
    }

    /// Who may currently hear `speaker`, or `None` for everyone.
    pub fn voice_forward(&self, speaker: PeerId) -> Option<&[PeerId]> {
        self.voice_forward.get(&speaker).map(|v| v.as_slice())
    }

    /// Voice frames received since the last drain — (speaker, sequence, Opus
    /// payload). The driver hands each to that speaker's jitter buffer.
    pub fn take_voice(&mut self) -> Vec<(PeerId, u16, Vec<u8>)> {
        std::mem::take(&mut self.voice_in)
    }

    /// The most undrained voice frames to hold — a second of eight people all
    /// talking. Past that the oldest go: this queue is live audio, and audio
    /// nobody collected a second ago is worthless.
    const MAX_VOICE_IN: usize = 8 * 50;

    /// server, harness only: play a frame in as though `speaker` had sent it.
    ///
    /// Goes through the real forwarding rules — the same
    /// [`Self::forward_voice`] a genuine datagram reaches — so what it proves
    /// is the routing a live session would do, not a shortcut around it. This
    /// is what lets voice be tested on one desk with no second machine and no
    /// microphone.
    pub fn inject_voice_from(&mut self, speaker: PeerId, seq: u16, frame: &[u8]) {
        if self.role != NetRole::Server {
            return;
        }
        self.forward_voice(speaker, seq, frame);
    }

    /// Server: relay one speaker's frame to whoever is allowed to hear it.
    fn forward_voice(&mut self, speaker: PeerId, seq: u16, frame: &[u8]) {
        let msg = Msg::Voice { speaker, seq, frame: frame.to_vec() }.encode();
        // Collected first: the borrow checker aside, the allow list is what
        // decides, and reading it once per frame keeps that decision in one
        // place instead of inside the send loop.
        let allowed = self.voice_forward.get(&speaker).cloned();
        let targets: Vec<PeerId> = match &allowed {
            Some(list) => list.iter().copied().filter(|p| self.peers.contains(p)).collect(),
            None => self.peers.clone(),
        };
        for p in targets {
            if p == speaker {
                continue; // a speaker never gets their own voice back
            }
            self.transport.send(p, Channel::UnreliableSequenced, &msg);
        }
        // The host hears remote speakers locally, and only if allowed to.
        if speaker != SERVER
            && allowed.as_ref().map(|l| l.contains(&SERVER)).unwrap_or(true)
        {
            if self.voice_in.len() >= Self::MAX_VOICE_IN {
                self.voice_in.remove(0);
            }
            self.voice_in.push((speaker, seq, frame.to_vec()));
        }
    }

    /// Join refusals and kicks since the last drain, in words.
    ///
    /// A dedicated server has nobody watching a Console, so this is the only
    /// place a moderation decision can be seen at all — and a moderation action
    /// nobody can audit is not a moderation tool.
    pub fn take_join_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.join_log)
    }

    fn log_join(&mut self, line: String) {
        // Bounded: a server under a reconnect storm must not grow a log until
        // it dies, and the driver drains this every tick in normal operation.
        if self.join_log.len() < 512 {
            self.join_log.push(line);
        }
    }

    ///
    /// A transport that measures no round trip of its own (a page's
    /// WebSocket leg reports 0) is answered from the session's own end-to-end
    /// pings, and before the first of those from the join handshake itself:
    /// Hello out to Welcome back is one round trip through the same relay.
    pub fn stats(&self, peer: PeerId) -> LinkStats {
        let mut s = self.transport.stats(peer);
        if s.rtt_ms <= 0.0
            && let Some(rtt) = self.peer_rtt_ms(peer).or(if peer == SERVER { self.handshake_rtt_ms } else { None })
        {
            s.rtt_ms = rtt;
        }
        s
    }

    /// Assign deterministic ids to the scene-authored `Replicated` nodes. Both
    /// sides call this at session start on the same scene (`docs/multiplayer.md`
    /// §4.1). Iterates in node order (the `Transform` column — the order
    /// `spawn_into`/`to_doc` write nodes), not `Replicated`-insertion order:
    /// a Networked component added in the Inspector mid-session lands at an
    /// arbitrary point in its own column, but node order round-trips the doc.
    pub fn register_scene(&mut self, world: &World) {
        let nodes: Vec<Entity> = world.query::<Transform>().map(|(e, _)| e).collect();
        for e in nodes {
            let Some(rep) = world.get::<Replicated>(e) else { continue };
            let id = self.next_id;
            self.next_id += 1;
            self.net_to_ent.insert(id, e);
            self.ent_to_net.insert(e, id);
            if self.role == NetRole::Client {
                self.interp.insert(id, InterpBuf::new(rep));
            }
        }
    }

    /// Driver, at session start: the scene the session is running, as a
    /// project-root-relative path — what `Welcome` tells late joiners to load.
    pub fn set_scene(&mut self, scene: &str) {
        self.scene = scene.to_string();
    }

    /// The current scene generation (tests / diagnostics).
    pub fn scene_epoch(&self) -> u8 {
        self.scene_epoch
    }

    /// Server: the session is switching scenes. Bumps the epoch and announces
    /// the new scene to every client (reliable). The driver loads the scene
    /// into its own world, then calls [`Self::rebind_scene`].
    pub fn switch_scene(&mut self, scene: &str) {
        debug_assert_eq!(self.role, NetRole::Server, "only the server switches scenes");
        self.scene = scene.to_string();
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        let msg = Msg::Scene { epoch: self.scene_epoch, scene: self.scene.clone() }.encode();
        for &p in &self.peers {
            self.transport.send(p, Channel::Reliable, &msg);
        }
    }

    /// Both roles, right after the driver loaded the (new) scene into `world`:
    /// drop every id binding and scene-scoped buffer from the old scene, then
    /// assign fresh deterministic NetIds against the new one. Peer links,
    /// input timing, and pending events survive — only scene-scoped state
    /// resets. The next server snapshot is a keyframe (the new baseline).
    pub fn rebind_scene(&mut self, world: &mut World) {
        self.net_to_ent.clear();
        self.ent_to_net.clear();
        self.next_id = 1;
        // Server baselines.
        self.last_sent.clear();
        self.last_synced.clear();
        self.interest_sets.clear();
        // NetIds only mean anything within one scene, so a pin held across a
        // scene swap would name a stranger.
        self.relevance_pins.clear();
        self.spawned_docs.clear();
        self.spawned_ents.clear();
        self.body_states.clear();
        self.anims_now.clear();
        self.last_anim.clear();
        self.snap_count = 0;
        // Client buffers.
        self.interp.clear();
        self.anim_bufs.clear();
        self.anim_started.clear();
        self.anims_due.clear();
        self.predicted_in.clear();
        self.spawned_in.clear();
        self.despawned_in.clear();
        self.owner_changed_in.clear();
        self.synced_in.clear();
        self.scene_pending = false;
        // Layers belonged to the scene that went; the driver's load of the new
        // one took their nodes with it.
        self.layers.clear();
        self.layers_in.clear();
        self.register_scene(world);
        // What the server sent for this scene while the swap was pending —
        // the first spawn after its `scene.load`, typically — lands now, in
        // the order it was sent, against the ids the rebind just built.
        for msg in std::mem::take(&mut self.held_for_rebind) {
            self.client_message(world, msg);
        }
    }

    /// Client: a scene the server told us to be in (a mid-session `Scene`
    /// switch, or the `Welcome` naming the session's current scene), drained
    /// once. The driver loads it locally (if it isn't already the running
    /// scene), then must call [`Self::rebind_scene`] — scene-scoped messages
    /// stay dropped until it does.
    pub fn take_scene_switch(&mut self) -> Option<String> {
        self.scene_switch_in.take()
    }

    /// The entity a `NetId` maps to locally (if it exists here).
    pub fn entity_of(&self, id: u64) -> Option<Entity> {
        self.net_to_ent.get(&id).copied()
    }

    /// The `NetId` an entity replicates as (if it's networked + registered).
    pub fn net_id_of(&self, e: Entity) -> Option<u64> {
        self.ent_to_net.get(&e).copied()
    }

    /// Every registered `(NetId, entity)` pair — what the lag-comp history
    /// records each server tick.
    pub fn net_entities(&self) -> impl Iterator<Item = (u64, Entity)> + '_ {
        self.net_to_ent.iter().map(|(&id, &e)| (id, e))
    }

    /// Queue an outgoing RPC. Guardrails apply: an over-limit value is dropped
    /// whole with an error string returned (surface it in the Console).
    pub fn send_rpc(
        &mut self,
        name: &str,
        args: NetValue,
        target: RpcTarget,
    ) -> Result<(), String> {
        self.send_rpc_stamped(name, args, target, false)
    }

    /// [`Self::send_rpc`] with the `{withInput = true}` option: on a client the
    /// call is stamped with the newest server tick this session had applied —
    /// the tick whose (interp-delayed) world the player was looking at when
    /// they acted. The server hands it to lag compensation (§7). On a server
    /// the flag is a no-op (its view is the authority).
    pub fn send_rpc_stamped(
        &mut self,
        name: &str,
        args: NetValue,
        target: RpcTarget,
        with_input: bool,
    ) -> Result<(), String> {
        args.validate().map_err(|e| format!("net.rpc(\"{name}\"): {e}"))?;
        let stamp = (with_input && self.role == NetRole::Client && self.latest_server_tick > 0)
            .then_some(self.latest_server_tick);
        self.rpcs_out.push(Outgoing::Rpc { target, name: name.to_string(), args, stamp });
        Ok(())
    }

    /// Queue a bulk message (`net.send`): any bytes up to [`MAX_DATA_BYTES`],
    /// cut into slices on the way out and put back together on arrival. It
    /// takes its place in the same queue as RPCs, so an RPC sent after it
    /// arrives after it.
    pub fn send_data(&mut self, name: &str, bytes: Vec<u8>, target: RpcTarget) -> Result<(), String> {
        if name.len() > MAX_RPC_NAME {
            return Err(format!("net.send: a name is at most {MAX_RPC_NAME} bytes"));
        }
        if bytes.len() > MAX_DATA_BYTES {
            return Err(format!(
                "net.send(\"{name}\"): {} bytes is over the {} MB a single message may be",
                bytes.len(),
                MAX_DATA_BYTES >> 20
            ));
        }
        let id = self.next_data_id;
        self.next_data_id = self.next_data_id.wrapping_add(1).max(1);
        self.rpcs_out.push(Outgoing::Data { target, id, name: name.to_string(), bytes });
        Ok(())
    }

    /// Bulk messages still on their way in.
    pub fn data_progress(&self) -> Vec<DataProgress> {
        let mut out: Vec<DataProgress> = self
            .data_partial
            .iter()
            .map(|(&(sender, _), p)| DataProgress {
                sender,
                name: p.name.clone(),
                got: p.buf.len() as u32,
                total: p.total,
            })
            .collect();
        out.sort_by(|a, b| (a.sender, &a.name).cmp(&(b.sender, &b.name)));
        out
    }

    /// The slices of one outgoing bulk message, encoded.
    fn data_slices(id: u32, name: &str, bytes: &[u8], sender: PeerId) -> Vec<Vec<u8>> {
        let total = bytes.len() as u32;
        let mut out = Vec::new();
        let mut offset = 0usize;
        loop {
            let end = (offset + DATA_SLICE).min(bytes.len());
            out.push(
                Msg::Data {
                    id,
                    name: name.to_string(),
                    total,
                    offset: offset as u32,
                    bytes: bytes[offset..end].to_vec(),
                    sender,
                }
                .encode(),
            );
            offset = end;
            if offset >= bytes.len() {
                return out;
            }
        }
    }

    /// Take in one slice from `from`. `false` for a slice that does not fit
    /// the transfer it claims to belong to: over the size cap, out of order,
    /// or past its own end.
    fn receive_data_slice(&mut self, from: PeerId, slice: DataSlice, sender: PeerId) -> bool {
        let DataSlice { id, name, total, offset, bytes } = slice;
        if total as usize > MAX_DATA_BYTES || name.len() > MAX_RPC_NAME {
            return false;
        }
        let key = (from, id);
        let p = self
            .data_partial
            .entry(key)
            .or_insert_with(|| PartialData { name: name.clone(), total, buf: Vec::new() });
        if p.total != total || p.name != name || offset as usize != p.buf.len() || p.buf.len() + bytes.len() > total as usize {
            self.data_partial.remove(&key);
            return false;
        }
        p.buf.extend_from_slice(&bytes);
        if p.buf.len() == total as usize {
            let p = self.data_partial.remove(&key).expect("just inserted");
            self.rpcs_in.push(ReceivedRpc { name: p.name, args: NetValue::Nil, sender, tick: None, data: Some(p.buf) });
        }
        true
    }

    /// Received RPCs and whole bulk messages since the last drain, in the
    /// order they arrived, for `onRpc` and `onData` dispatch.
    pub fn take_rpcs(&mut self) -> Vec<ReceivedRpc> {
        std::mem::take(&mut self.rpcs_in)
    }

    /// Session events since the last drain, for `net.on` dispatch.
    pub fn take_events(&mut self) -> Vec<NetEvent> {
        std::mem::take(&mut self.events)
    }

    /// Client: received `synced` var updates (entity, script kind, changed vars).
    pub fn take_synced(&mut self) -> SyncedVars {
        std::mem::take(&mut self.synced_in)
    }

    /// Server: refresh the current `synced` values (the driver collects them from
    /// the script layer each tick; the session diffs + sends at snapshot time).
    pub fn update_synced(&mut self, values: SyncedVars) {
        self.synced_now = values;
    }

    /// Server: refresh live body states (velocity + grounded per physics-synced
    /// entity) — carried in snapshot entries so owners can reconcile predictions.
    pub fn update_body_states(&mut self, states: BodyStates) {
        self.body_states = states.into_iter().map(|(e, v, g)| (e, (v, g))).collect();
    }

    /// Server: refresh live animator states (the driver reads each networked
    /// controller each tick; the session diffs against its time prediction and
    /// sends only surprises — see [`AnimSrcLayer`]).
    pub fn update_anim_states(&mut self, states: AnimStates) {
        self.anims_now = states;
    }

    /// The gameplay-tick length in seconds — the animator time predictor's
    /// clock. Set once at session start (defaults to 60 Hz).
    pub fn set_tick_dt(&mut self, dt: f32) {
        if dt > 0.0 {
            self.tick_dt = dt;
        }
    }

    /// Client: animator updates that came due this tick (per entity, already
    /// delayed onto the same timeline as interpolated transforms). The driver
    /// applies them to its animation system.
    pub fn take_anim_updates(&mut self) -> Vec<(Entity, AnimEntry)> {
        std::mem::take(&mut self.anims_due)
    }

    /// Client: our peer id, once welcomed.
    pub fn my_peer(&self) -> Option<PeerId> {
        self.my_peer
    }

    /// Client: the server tick carried by `Welcome` (the first fix on the
    /// server's clock — real links run independent tick clocks).
    pub fn welcome_tick(&self) -> Option<u64> {
        self.welcome_tick
    }

    /// Client: translate outgoing input stamps into the server's tick domain
    /// (local tick + offset). The driver sets it once on a real link (welcome
    /// tick + RTT + a lead margin − the local tick); the harness leaves it 0.
    pub fn set_input_stamp_offset(&mut self, offset: i64) {
        self.stamp_offset = offset;
    }

    /// The active stamp offset — subtract it from an authoritative state's
    /// tick to get back into the local (prediction-ring) tick domain.
    pub fn input_stamp_offset(&self) -> i64 {
        self.stamp_offset
    }

    /// Client: let the session retune its own input lead from the server's
    /// [`Msg::InputAck`] margins. Real links only — the in-editor harness
    /// shares one clock with its hidden server and must stay at offset 0.
    pub fn set_auto_input_lead(&mut self, on: bool) {
        self.auto_lead = on;
    }

    /// Client: the exact local tick whose input the server consumed at
    /// `stamp` (from the recent-sends map — see [`Self::send_input`]).
    /// Oldest match wins: after a −1 nudge two locals carry the same stamp
    /// and the server's monotonic ingest kept the first.
    pub fn local_tick_for_stamp(&self, stamp: u64) -> Option<u64> {
        self.sent_stamps.iter().find(|(s, _)| *s == stamp).map(|(_, t)| *t)
    }

    /// Client: the latest server-reported input margin (ticks of runway our
    /// inputs have when consumed; negative = arriving late) and the server's
    /// repeat-last count for us. `None` until the first ack lands.
    pub fn input_ack(&self) -> Option<(i32, u64)> {
        self.ack
    }

    /// Auto-lead adjustments since the last drain: (ticks added to the lead —
    /// negative trims it, margin seen). The driver surfaces them (console).
    pub fn take_lead_events(&mut self) -> Vec<(i64, i32)> {
        std::mem::take(&mut self.lead_events)
    }

    /// One auto-lead step, if due: keep the server-side margin inside [1, 6].
    /// Too little runway → raise the lead fast (late inputs are misprediction
    /// storms); too much → shave one tick at a time (extra lead is only added
    /// latency). Cooldown one second so the server's ewma can settle between
    /// nudges. A +N nudge skips N stamps (the server repeats-last once); a −1
    /// nudge duplicates one stamp (the server's monotonic ingest drops it) —
    /// both self-heal through the redundant input window.
    fn auto_tune_lead(&mut self) {
        let Some((margin, _)) = self.ack else { return };
        if !self.auto_lead || self.last_local_tick.saturating_sub(self.last_lead_change) < 60 {
            return;
        }
        let mut delta: i64 = match margin {
            m if m < 1 => i64::from(1 - m).min(10),
            m if m > 6 => -1,
            _ => 0,
        };
        // A lead that keeps climbing is answering a margin that does not
        // move — added runway that never shows up is not runway. Stop at the
        // cap and say so once (a 0 event), rather than adding latency forever.
        if delta > 0 {
            delta = delta.min(MAX_AUTO_LEAD - self.lead_added);
            if delta <= 0 {
                self.auto_lead = false;
                self.lead_events.push((0, margin));
                return;
            }
        }
        if delta != 0 {
            self.stamp_offset += delta;
            self.lead_added += delta;
            self.last_lead_change = self.last_local_tick;
            self.lead_events.push((delta, margin));
        }
    }

    /// Client: queue this tick's input for the server (sent with the last few
    /// ticks as a redundant window on the next [`Self::tick_client`]). `tick`
    /// is local; the stamp offset translates it to the server's clock.
    pub fn send_input(&mut self, tick: u64, input: NetInput) {
        let stamped = (tick as i64 + self.stamp_offset).max(0) as u64;
        self.last_local_tick = tick;
        // Remember the exact stamp→local pairing: reconcile translates the
        // server's authoritative tick back through this map, so auto-lead
        // nudges (which change the offset mid-flight) can't skew it.
        self.sent_stamps.push_back((stamped, tick));
        while self.sent_stamps.len() > 128 {
            self.sent_stamps.pop_front();
        }
        self.input_window.push_back(InputCmd { tick: stamped, input });
        while self.input_window.len() > INPUT_WINDOW {
            self.input_window.pop_front();
        }
    }

    /// Server: the input to run `tick` with for `peer` — the exact command if
    /// it arrived, else a repeat of the last known input (late/lost packets
    /// must not freeze the character; the correction flows back as prediction
    /// error on the owner, which is the standard, honest tradeoff).
    pub fn input_for(&mut self, peer: PeerId, tick: u64) -> NetInput {
        let buf = self.peer_inputs.entry(peer).or_default();
        // Timing margin before consuming: how many ticks of runway the newest
        // buffered stamp still has past this tick. Negative = this peer's
        // inputs run late. Smoothed (ewma) and shipped back via `InputAck` so
        // the owner can retune its lead.
        let now = buf.back().map(|c| c.tick as i64 - tick as i64).unwrap_or(-1) as f32;
        let m = self.peer_margin.entry(peer).or_insert(now);
        *m += 0.1 * (now - *m);
        // Drop stale ticks; adopt an exact match if present.
        while buf.front().is_some_and(|c| c.tick < tick) {
            let old = buf.pop_front().unwrap();
            self.last_input.insert(peer, old.input);
        }
        if let Some(cmd) = buf.pop_front_if(|c| c.tick == tick) {
            self.last_input.insert(peer, cmd.input.clone());
            return cmd.input;
        }
        self.late_inputs += 1;
        *self.peer_late.entry(peer).or_default() += 1;
        self.last_input.get(&peer).cloned().unwrap_or_default()
    }

    /// Server diagnostics: how many tick-inputs missed their tick (repeat-last
    /// used). Should sit near zero with a healthy clock skew.
    pub fn late_inputs(&self) -> u64 {
        self.late_inputs
    }

    // -----------------------------------------------------------------------
    // Rollback (docs/multiplayer.md §5)
    // -----------------------------------------------------------------------

    /// Server: turn interest management on or off, and configure it. Off is
    /// the default: below a few dozen players broadcasting is cheaper, and a
    /// feature that changes what reaches the wire is one a project asks for.
    ///
    /// Switching modes drops every delta baseline: the two paths keep different
    /// ones (shared vs per-client), and carrying one across would leave clients
    /// diffing against state nobody sent them. The next snapshot is a keyframe
    /// by construction, because nothing is baselined.
    pub fn set_interest(&mut self, cfg: crate::interest::InterestConfig) {
        if cfg == self.interest {
            return;
        }
        self.interest = cfg;
        self.interest_sets.clear();
        self.interest_stats.clear();
        // The game's filters are the game's; only the engine's own bookkeeping
        // resets when the settings change.
        self.last_sent.clear();
        self.last_synced.clear();
        self.last_anim.clear();
        self.snap_count = 0;
    }

    /// The interest settings in force.
    pub fn interest(&self) -> crate::interest::InterestConfig {
        self.interest
    }

    /// Server: the game's own say on whether `peer` may be told about `e`.
    /// `Some(false)` withholds it, `Some(true)` pins it regardless of distance
    /// or line of sight, `None` hands the decision back to the two tests.
    ///
    /// This is the hidden-role hook. It is a **server-side**
    /// decision by construction: attenuating, hiding or not drawing something a
    /// client has already been sent is a volume slider a modified client turns
    /// back up, and in a game where hearing or seeing someone is knowing where
    /// they are, that is the difference between a mode that can ship
    /// competitively and one that cannot.
    ///
    /// Returns whether the node is replicated at all — a caller can say so
    /// rather than pinning nothing and reporting success.
    pub fn set_relevant(&mut self, e: Entity, peer: PeerId, relevant: Option<bool>) -> bool {
        let Some(&id) = self.ent_to_net.get(&e) else { return false };
        match relevant {
            Some(v) => {
                self.relevance_pins.insert((peer, id), v);
            }
            None => {
                self.relevance_pins.remove(&(peer, id));
            }
        }
        true
    }

    /// Every game filter in force, for the 🌐 panel and for tests.
    pub fn relevance_pins(&self) -> impl Iterator<Item = ((PeerId, u64), bool)> + '_ {
        self.relevance_pins.iter().map(|(&k, &v)| (k, v))
    }

    /// What the last snapshot cost each connected client, in join order.
    ///
    /// Empty while interest management is off, which is the honest answer:
    /// with it off every client is told about everything, so there is no set
    /// to report and nothing being held back.
    /// Client: how the join attempt is going.
    ///
    /// Worth preferring over [`Self::role`] on a lobby screen: joining does not
    /// block, so role reads `Client` from the frame `net.join` was called,
    /// whether or not that lobby exists.
    /// How long to wait on a **waking** server before giving up on it.
    ///
    /// Only the wake is bounded by this — an ordinary join is answered in a
    /// relay round trip and never reaches it.
    pub fn set_join_timeout(&mut self, t: std::time::Duration) {
        self.join_timeout = t;
    }

    pub fn join_state(&self) -> &JoinState {
        &self.join_state
    }

    pub fn interest_stats(&self) -> Vec<(PeerId, crate::interest::InterestStat)> {
        self.peers
            .iter()
            .filter_map(|p| self.interest_stats.get(p).map(|s| (*p, *s)))
            .collect()
    }

    /// The entity indices a local rollback driver is currently simulating.
    ///
    /// Published every frame by whoever owns the driver. The session's own
    /// `rollback` flag answers the same question and can get out of step: a
    /// `Msg::Scene` clears it, a `RollbackStart` sets it, and the driver is
    /// installed a frame later from a queued signal. A set refreshed from the
    /// driver itself cannot disagree with the driver, and a guard that read
    /// only the flag would write a stale snapshot pose over a
    /// locally-simulated node forever after.
    ///
    /// Samples already buffered for a newly-driven node are dropped here for
    /// the same reason `RollbackStart` drops them: `apply_interpolation`
    /// keeps applying the newest sample it holds whether or not new ones
    /// arrive.
    pub fn set_locally_driven(&mut self, ids: std::collections::HashSet<u32>) {
        for (id, &e) in &self.net_to_ent {
            if ids.contains(&e.index())
                && !self.locally_driven.contains(&e.index())
                && let Some(buf) = self.interp.get_mut(id)
            {
                buf.samples.clear();
            }
        }
        self.locally_driven = ids;
    }

    /// Nodes whose snapshots were refused because a driver owns them, and how
    /// many samples were dropped. Drained by the caller for the Console: a
    /// count that keeps climbing means the host is still shipping a fighter's
    /// transform to a peer that simulates it, which is bandwidth spent to
    /// produce a value that is thrown away.
    pub fn take_driven_snapshot_drops(&mut self) -> Vec<(u32, u64)> {
        std::mem::take(&mut self.driven_drops).into_iter().collect()
    }

    /// Host: put this session into (or out of) rollback mode with a fixed
    /// input delay, and announce the peer→slot roster to every client.
    ///
    /// Announcing is also the tick origin: every peer starts its rollback
    /// clock at 0 on receiving it, so a bare applied-tick number means the
    /// same instant everywhere. Calling it again (a peer joined or left)
    /// restarts the match clock, which is why joining a rollback match in
    /// progress is not supported.
    pub fn set_rollback(&mut self, on: bool, input_delay: u8, seed: u64) {
        self.rollback = on;
        self.rollback_seed = seed;
        self.input_delay = input_delay.min(crate::rollback::MAX_DELAY);
        self.rollback_rings.clear();
        self.rollback_in.clear();
        // A new match is a new tick origin: every frontier restarts at 0, or the
        // retention floor would inherit the last match's numbers and immediately
        // discard the new match's opening ticks.
        self.peer_confirmed.clear();
        self.rollback_confirmed = 0;
        self.state_hashes.clear();
        self.state_details.clear();
        if self.role != NetRole::Server {
            return;
        }
        self.rollback_slots = if on {
            std::iter::once(SERVER).chain(self.peers.iter().copied()).collect()
        } else {
            Vec::new()
        };
        if on {
            let msg = Msg::RollbackStart {
                peers: self.rollback_slots.clone(),
                input_delay: self.input_delay,
                seed: self.rollback_seed,
            }
            .encode();
            for &p in &self.peers {
                self.transport.send(p, Channel::Reliable, &msg);
            }
        }
    }

    pub fn is_rollback(&self) -> bool {
        self.rollback
    }

    /// The session's fixed input delay in ticks.
    pub fn input_delay(&self) -> u8 {
        self.input_delay
    }

    /// The peer→slot roster (index = slot; the host is slot 0).
    pub fn rollback_slots(&self) -> &[PeerId] {
        &self.rollback_slots
    }

    /// The match's RNG seed (§3).
    pub fn rollback_seed(&self) -> u64 {
        self.rollback_seed
    }

    /// Client: this tick's local input for its applied tick.
    ///
    /// Deliberately not [`Self::send_input`]: that stamps through
    /// `stamp_offset`, the adaptive lead the `Predicted` path uses to keep
    /// inputs arriving just ahead of the server. In a rollback session the
    /// fixed delay is the lead and the tick origin is shared, so applying an
    /// offset on top would shift one peer's inputs relative to everyone else's
    /// — the two mechanisms fight, and the delay loses.
    pub fn send_rollback_input(&mut self, applied: u64, input: NetInput) {
        self.input_window.push_back(InputCmd { tick: applied, input });
        while self.input_window.len() > INPUT_WINDOW {
            self.input_window.pop_front();
        }
    }

    /// Host: record its own local input into the log it fans out. The host is a
    /// player too, and its inputs reach the clients by exactly the same path as
    /// everyone else's.
    pub fn push_rollback_input(&mut self, applied: u64, input: NetInput) {
        self.note_rollback_input(SERVER, InputCmd { tick: applied, input });
    }

    /// Start recording this match (host only). Inputs are the replay file;
    /// nothing else needs capturing, because a rollback match is a pure
    /// function of them plus the seed.
    pub fn start_recording(&mut self, scene: &str) {
        if self.role != NetRole::Server {
            return;
        }
        let mut log = crate::replay::InputLog::new(
            scene,
            self.rollback_seed,
            self.input_delay,
            self.rollback_slots.clone(),
            self.input_map_hash,
        );
        // Everything already banked this match — the warm-up ticks land before
        // anyone thinks to press record.
        for (peer, ring) in &self.rollback_rings {
            for cmd in ring {
                log.record(*peer, cmd.tick, &cmd.input);
            }
        }
        self.record = Some(log);
    }

    /// A probe came back: fold its round trip into the smoothed estimate.
    fn note_pong(&mut self, id: u32, from: PeerId) {
        let Some(sent) = self.pings_out.remove(&(id, from)) else {
            return; // aged out, or never ours
        };
        let ms = sent.elapsed().as_secs_f32() * 1000.0;
        // Smoothed, because one probe is a sample of a jittery link and a
        // number that jumps is one nobody can act on. Weighted towards the
        // history at 0.7/0.3 — roughly a two-second memory at this cadence.
        let e = self.peer_rtt.entry(from).or_insert(ms);
        *e = *e * 0.7 + ms * 0.3;
    }

    /// Drop probes nobody answered, so a silent peer costs one entry rather
    /// than one per probe forever.
    fn expire_pings(&mut self, now: floptle_core::time::Instant) {
        self.pings_out
            .retain(|_, sent| now.duration_since(*sent) < std::time::Duration::from_secs(5));
    }

    /// Measured round trip to a peer in milliseconds, application level.
    ///
    /// Prefer this to `Transport::stats().rtt_ms` whenever the answer matters:
    /// through a relay the transport can only see its own leg, so it reports
    /// host↔relay and calls it the player's ping. This is host↔player, and it
    /// is measured the same way over every transport.
    pub fn peer_rtt_ms(&self, peer: PeerId) -> Option<f32> {
        self.peer_rtt.get(&peer).copied()
    }

    /// Every peer's measured round trip, for the panel.
    pub fn peer_rtts(&self) -> Vec<(PeerId, f32)> {
        let mut v: Vec<(PeerId, f32)> = self.peer_rtt.iter().map(|(p, r)| (*p, *r)).collect();
        v.sort_by_key(|(p, _)| *p);
        v
    }

    /// Log entries recorded since the last drain — what a shadow simulation
    /// feeds on.
    pub fn take_log_entries(&mut self) -> Vec<crate::replay::LogEntry> {
        std::mem::take(&mut self.record_out)
    }

    /// The referee's verdict for a confirmed tick: the state a simulation that
    /// never guessed arrived at. Peers are judged against this once it exists.
    pub fn set_referee_hash(&mut self, tick: u64, hash: u64) {
        if self.role != NetRole::Server {
            return;
        }
        self.referee_hashes.insert(tick, hash);
        // Judge anything that already reported for this tick and was waiting —
        // through the same rule, so a verdict does not depend on whether the
        // referee or the players got there first.
        self.judge_against_referee(tick);
        // A long match must not accumulate one entry per checksum forever.
        let floor = tick.saturating_sub(600);
        self.referee_hashes.retain(|t, _| *t >= floor);
    }

    /// `(tick, peer)` pairs where a peer's reported state disagreed with the
    /// referee's. Empty unless a referee is running.
    pub fn take_referee_faults(&mut self) -> Vec<(u64, PeerId)> {
        std::mem::take(&mut self.referee_faults)
    }

    /// Ticks where the referee disagreed with every peer while the peers agreed
    /// with each other — i.e. the referee is the one that is wrong.
    pub fn take_referee_outliers(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.referee_outliers)
    }

    /// The referee's verdict on one tick, once every peer has reported.
    ///
    /// Deliberately not decided on first arrival. **The referee can be wrong
    /// too, and when it is, it is wrong about everybody at once** — a cheat
    /// changes one machine, an engine or content fault in the referee changes
    /// only the referee. So "every peer disagrees with the referee, and they all
    /// agree with each other" is overwhelmingly the second case, and answering
    /// it by desyncing the whole match is the worst available response.
    ///
    /// It is also what shipped: v0.10.4's referee ran the match in freefall with
    /// no floor while both players stood on a stage, so every online match died
    /// at its first checksum with both players told they had desynced.
    /// The anti-cheat property is unchanged — a single peer that
    /// disagrees is still judged against the referee, not against a quorum.
    fn judge_against_referee(&mut self, tick: u64) {
        let Some(&truth) = self.referee_hashes.get(&tick) else { return };
        let expected = self.rollback_slots.len().max(1);
        let Some(entry) = self.state_hashes.get(&tick) else { return };
        if entry.len() < expected {
            return;
        }
        let entry = self.state_hashes.remove(&tick).unwrap_or_default();
        self.state_hashes.retain(|t, _| *t > tick);
        let peers_agree = entry.windows(2).all(|w| w[0].1 == w[1].1);
        if peers_agree && entry.len() >= 2 && entry.iter().all(|(_, h)| *h != truth) {
            self.referee_outliers.push(tick);
            return;
        }
        let mut any = false;
        for (p, h) in &entry {
            if *h != truth {
                self.referee_faults.push((tick, *p));
                any = true;
            }
        }
        if any {
            self.desyncs_in.push(tick);
            let msg = Msg::Desync { tick }.encode();
            for &p in &self.peers {
                self.transport.send(p, Channel::Reliable, &msg);
            }
        }
    }

    /// The match log so far, if recording.
    pub fn recording(&self) -> Option<&crate::replay::InputLog> {
        self.record.as_ref()
    }

    /// Stop recording and take the log.
    pub fn take_recording(&mut self) -> Option<crate::replay::InputLog> {
        self.record.take()
    }

    fn note_rollback_input(&mut self, peer: PeerId, cmd: InputCmd) {
        // The redundant window re-carries recent ticks in every packet; the
        // duplicate is free (the driver's `add_remote` ignores it) but the log
        // must not grow one entry per resend. Deduped against this peer's ring
        // — a shared one made the answer depend on how chatty everybody else
        // had been, so an entry could age out of the dedup and be re-admitted
        // as though it were new.
        let ring = self.rollback_rings.entry(peer).or_default();
        if ring.iter().any(|c| c.tick == cmd.tick) {
            return;
        }
        // Sorted by tick: arrivals are near-ordered but not guaranteed ordered
        // (the window re-carries, and a resend can overtake), and the fan-out
        // sends oldest first. A ring that is only nearly sorted would put the
        // urgent tick in the middle of the packet instead of at its head.
        let at = ring.iter().position(|c| c.tick > cmd.tick).unwrap_or(ring.len());
        ring.insert(at, cmd.clone());
        self.rollback_in.push((peer, cmd.tick, cmd.input.clone()));
        // Recorded here because this is the one funnel every peer's input
        // passes through exactly once, the host's own included — recording at
        // the send sites instead would miss whatever path was added last.
        if let Some(log) = self.record.as_mut()
            && log.record(peer, cmd.tick, &cmd.input)
        {
            self.record_out.push(crate::replay::LogEntry {
                tick: cmd.tick,
                peer,
                input: cmd.input.clone(),
            });
        }
        self.trim_rollback_rings();
    }

    /// The oldest applied tick still worth carrying: one past the newest tick
    /// every peer has confirmed. Below it, everyone already has everything.
    ///
    /// Unknown frontiers count as 0, so a peer that has not reported yet holds
    /// the floor down rather than letting the session drop what it needs.
    fn rollback_retain_floor(&self) -> u64 {
        // A client's rings are dedup memory, not a fan-out source: it is the
        // only consumer of what it holds, so its own frontier is the whole
        // answer. Asking the roster instead would pin the floor at 0 forever
        // (nobody reports theirs to a client) and the rings would only ever be
        // bounded by the hard cap.
        if self.role != NetRole::Server {
            return self.rollback_confirmed;
        }
        self.rollback_rings
            .keys()
            .chain(self.rollback_slots.iter())
            .map(|p| self.peer_confirmed.get(p).copied().unwrap_or(0))
            .min()
            .unwrap_or(0)
    }

    /// Drop what every peer has confirmed, keeping a little history for
    /// ordinary redundancy — and hard-cap each ring so a peer that never
    /// confirms costs bounded memory instead of unbounded.
    fn trim_rollback_rings(&mut self) {
        let floor = self.rollback_retain_floor().saturating_sub(INPUT_WINDOW as u64);
        for ring in self.rollback_rings.values_mut() {
            while ring.front().is_some_and(|c| c.tick <= floor) {
                ring.pop_front();
            }
            // The backstop. A wedged peer means the match is already over one
            // way or another; it must not also mean unbounded growth.
            while ring.len() > crate::rollback::INPUT_RING {
                ring.pop_front();
            }
        }
    }

    /// The fan-out payload: every peer's unconfirmed applied ticks, oldest
    /// first, capped per peer.
    ///
    /// Oldest first is the whole point. A starved peer is waiting on the oldest
    /// tick it is missing, so that tick has to be in the packet — and it has to
    /// stay in the packet on every resend until it is confirmed, which is what
    /// the floor guarantees. Capping per peer (rather than in total) is what
    /// stops one chatty or wedged peer from squeezing everyone else out.
    fn rollback_fanout(&self) -> Vec<(PeerId, InputCmd)> {
        let floor = self.rollback_retain_floor();
        let mut out = Vec::new();
        for (&peer, ring) in &self.rollback_rings {
            out.extend(
                ring.iter()
                    .filter(|c| c.tick > floor)
                    .take(FANOUT_PER_PEER)
                    .map(|c| (peer, c.clone())),
            );
        }
        out
    }

    /// Record a peer's reported rollback frontier, ignoring a value that would
    /// move it backwards (a stale resend must not un-confirm anything).
    fn note_peer_confirmed(&mut self, peer: PeerId, confirmed: u64) {
        let e = self.peer_confirmed.entry(peer).or_insert(0);
        if confirmed > *e {
            *e = confirmed;
            self.trim_rollback_rings();
        }
    }

    /// The local driver's rollback frontier, for retention and for the fan-out.
    ///
    /// A client also ships it to the host on the next `Msg::Input`; the host is
    /// a peer like any other and records its own here.
    pub fn set_rollback_confirmed(&mut self, confirmed: u64) {
        let me = if self.role == NetRole::Server { SERVER } else { self.my_peer.unwrap_or(SERVER) };
        self.rollback_confirmed = confirmed;
        self.note_peer_confirmed(me, confirmed);
    }

    /// Every peer's reported rollback frontier — the host's view of who is
    /// keeping up and who is starved, for the 🌐 panel and the console line.
    pub fn rollback_frontiers(&self) -> Vec<(PeerId, u64)> {
        let mut v: Vec<(PeerId, u64)> =
            self.peer_confirmed.iter().map(|(p, t)| (*p, *t)).collect();
        v.sort_unstable();
        v
    }

    /// How many applied ticks we are still holding for each peer — a ring that
    /// keeps growing is a peer that has stopped confirming.
    pub fn rollback_backlog(&self) -> Vec<(PeerId, usize)> {
        self.rollback_rings.iter().map(|(p, r)| (*p, r.len())).collect()
    }

    /// Every peer's applied-tick inputs received since the last drain, for the
    /// driver to feed [`crate::Rollback::add_remote`].
    pub fn take_rollback_inputs(&mut self) -> Vec<(PeerId, u64, NetInput)> {
        std::mem::take(&mut self.rollback_in)
    }

    /// Client: a `RollbackStart` received since the last drain — `(roster,
    /// input delay, match seed)`. The driver (re)starts its rollback clock at 0
    /// on it.
    pub fn take_rollback_start(&mut self) -> Option<(Vec<PeerId>, u8, u64)> {
        self.rollback_start_in.take()
    }

    /// Publish this peer's state checksum for a confirmed tick (§6). On a
    /// client it goes to the host; on the host it enters the comparison
    /// directly.
    /// Send this peer's labelled breakdown of a tick that already desynced.
    /// The host folds them together and names the first value that differs.
    pub fn send_state_detail(&mut self, tick: u64, entries: Vec<(String, u64)>) {
        match self.role {
            NetRole::Server => {
                self.state_details.entry(tick).or_default().push((SERVER, entries));
            }
            NetRole::Client => {
                let msg = Msg::StateDetail { tick, entries }.encode();
                self.transport.send(SERVER, Channel::Reliable, &msg);
            }
        }
    }

    /// Every value two peers disagree about at `tick`, most useful first.
    ///
    /// Returns `(label, [(peer, hash)])`. Consumed once — the caller reports it.
    #[allow(clippy::type_complexity)]
    pub fn take_desync_detail(&mut self, tick: u64) -> Vec<(String, Vec<(PeerId, u64)>)> {
        let Some(reports) = self.state_details.remove(&tick) else { return Vec::new() };
        diff_details(&reports)
    }

    pub fn send_state_hash(&mut self, tick: u64, hash: u64) {
        match self.role {
            NetRole::Server => self.compare_state_hash(SERVER, tick, hash),
            NetRole::Client => {
                let msg = Msg::StateHash { tick, hash }.encode();
                self.transport.send(SERVER, Channel::Reliable, &msg);
            }
        }
    }

    /// Host: fold one peer's checksum in and, once everyone has reported for
    /// that tick, decide.
    ///
    /// Loud on mismatch, by design. The alternative — carrying on — is the one
    /// outcome the design refuses to allow: two machines playing a subtly
    /// different match, each convinced it is right.
    fn compare_state_hash(&mut self, peer: PeerId, tick: u64, hash: u64) {
        let expected = self.rollback_slots.len().max(1);
        let entry = self.state_hashes.entry(tick).or_default();
        if entry.iter().any(|(p, _)| *p == peer) {
            return;
        }
        entry.push((peer, hash));
        // With a referee running, peers are judged against a simulation that
        // never guessed rather than against a quorum of other players who might
        // all be running the same modified build.
        //
        // Judged once every peer has reported, though, not on arrival — because
        // the referee can be wrong too, and when it is, it is wrong about
        // everybody at once. A cheat changes one machine; an engine or content
        // fault in the referee changes only the referee. So "every peer
        // disagrees with the referee, and they all agree with each other" is
        // overwhelmingly the second case, and answering it by desyncing the
        // whole match is the worst available response. It is what shipped:
        // 0.10.4's referee ran the match in freefall with no floor while both
        // players stood on a stage, so every online match died at its first
        // checksum with both players told they had desynced.
        if self.referee_hashes.contains_key(&tick) {
            self.judge_against_referee(tick);
            return;
        }
        if entry.len() < expected {
            return;
        }
        let agreed = entry.iter().all(|(_, h)| *h == hash);
        self.state_hashes.remove(&tick);
        // Anything older is moot now — a peer that never reported for it never
        // will, and holding the entries forever is a slow leak over a long set.
        self.state_hashes.retain(|t, _| *t > tick);
        if agreed {
            return;
        }
        self.desyncs_in.push(tick);
        let msg = Msg::Desync { tick }.encode();
        for &p in &self.peers {
            self.transport.send(p, Channel::Reliable, &msg);
        }
    }

    /// Ticks a desync was detected (host) or announced (client) for, since the
    /// last drain.
    pub fn take_desyncs(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.desyncs_in)
    }

    /// Client: authoritative states received for our own predicted node —
    /// (entity, server tick, state) — the driver's reconcile input.
    pub fn take_predicted_updates(&mut self) -> Vec<(Entity, u64, PredictedState)> {
        std::mem::take(&mut self.predicted_in)
    }

    /// Client: replicated spawns materialized since the last drain — the
    /// driver registers physics bodies and (for a spawn it owns) binds
    /// prediction to it.
    /// Server: the driver loaded `scene` as the additive layer `tag` and
    /// spawned `ents` (in node order). Numbers its `Replicated` nodes from the
    /// next free id, and tells every client to load the same layer. A late
    /// joiner is told too, in load order, after its `Welcome`.
    pub fn load_layer(
        &mut self,
        world: &World,
        tag: &str,
        scene: &str,
        offset: [f64; 3],
        environment: bool,
        ents: &[Entity],
    ) {
        debug_assert_eq!(self.role, NetRole::Server, "only the server loads a session's layers");
        let id_base = self.next_id;
        self.next_id += self.bind_layer_ids(world, ents, id_base);
        self.layers.push(LayerRec {
            tag: tag.to_string(),
            scene: scene.to_string(),
            offset,
            environment,
            id_base,
            ents: ents.to_vec(),
        });
        let msg = Msg::LayerLoad {
            epoch: self.scene_epoch,
            tag: tag.to_string(),
            scene: scene.to_string(),
            offset,
            environment,
            id_base,
        }
        .encode();
        for &p in &self.peers {
            self.transport.send(p, Channel::Reliable, &msg);
        }
    }

    /// Server: the layer `tag` is going. Its nodes stop replicating and every
    /// client is told to unload it; the driver despawns them. False when the
    /// session is running no such layer.
    pub fn unload_layer(&mut self, tag: &str) -> bool {
        let Some(i) = self.layers.iter().position(|l| l.tag == tag) else { return false };
        let rec = self.layers.remove(i);
        self.forget_layer_ents(&rec.ents);
        let msg = Msg::LayerUnload { epoch: self.scene_epoch, tag: tag.to_string() }.encode();
        for &p in &self.peers {
            self.transport.send(p, Channel::Reliable, &msg);
        }
        true
    }

    /// Whether this session is running the layer `tag` (either role).
    pub fn has_layer(&self, tag: &str) -> bool {
        self.layers.iter().any(|l| l.tag == tag)
    }

    /// Client: layer loads and unloads the server announced since the last
    /// call, in order.
    pub fn take_layer_events(&mut self) -> Vec<LayerEvent> {
        std::mem::take(&mut self.layers_in)
    }

    /// Client: the driver loaded the layer a [`LayerEvent::Load`] named and
    /// spawned `ents` (in node order). Numbers them from the server's
    /// `id_base`, keeping whatever the snapshots already sent for those ids.
    pub fn bind_layer(&mut self, world: &World, tag: &str, scene: &str, offset: [f64; 3], id_base: u64, ents: &[Entity]) {
        self.bind_layer_ids(world, ents, id_base);
        self.layers.push(LayerRec {
            tag: tag.to_string(),
            scene: scene.to_string(),
            offset,
            environment: false,
            id_base,
            ents: ents.to_vec(),
        });
    }

    /// Client: the layer `tag` is going; its ids stop meaning anything here.
    pub fn drop_layer(&mut self, tag: &str) {
        if let Some(i) = self.layers.iter().position(|l| l.tag == tag) {
            let rec = self.layers.remove(i);
            self.forget_layer_ents(&rec.ents);
        }
    }

    /// Number a layer's `Replicated` nodes from `base`, in node order — the
    /// same walk on both ends, which is what lets the server send one number.
    /// Returns how many ids it used.
    fn bind_layer_ids(&mut self, world: &World, ents: &[Entity], base: u64) -> u64 {
        let mut id = base;
        for &e in ents {
            let Some(rep) = world.get::<Replicated>(e) else { continue };
            self.net_to_ent.insert(id, e);
            self.ent_to_net.insert(e, id);
            if self.role == NetRole::Client {
                // Snapshots for these ids may have arrived before the driver
                // finished loading the layer; their samples stay.
                self.interp.entry(id).or_insert_with(|| InterpBuf::new(rep));
            }
            id += 1;
        }
        id - base
    }

    fn forget_layer_ents(&mut self, ents: &[Entity]) {
        for e in ents {
            if let Some(nid) = self.ent_to_net.remove(e) {
                self.net_to_ent.remove(&nid);
                self.interp.remove(&nid);
                self.last_sent.retain(|(_, sid), _| *sid != nid);
                self.anim_bufs.retain(|(bid, _), _| *bid != nid);
                self.anim_started.retain(|(bid, _)| *bid != nid);
            }
        }
    }

    pub fn take_spawned(&mut self) -> Vec<(u64, Entity, Option<PeerId>)> {
        std::mem::take(&mut self.spawned_in)
    }

    /// Client: entities despawned since the last drain (entity indices) — the
    /// driver removes their physics bodies.
    pub fn take_despawned(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.despawned_in)
    }

    /// Client: ownership reassignments since the last drain — (NetId, entity,
    /// new owner). Drained like spawns because they need the same answer: who
    /// predicts this node from now on.
    pub fn take_owner_changed(&mut self) -> Vec<(u64, Entity, Option<PeerId>)> {
        std::mem::take(&mut self.owner_changed_in)
    }

    /// Server: spawn a replicated runtime **subtree** — locally now, on every
    /// client via a reliable `Spawn`, and re-sent to late joiners. `nodes[0]`
    /// is the root; the returned entities are in the same order.
    ///
    /// Only the root is replicated by default: its children are ordinary local
    /// nodes that follow it, their scripts running on every peer exactly as an
    /// authored child of a networked node does. A child that carries its own
    /// `Networked` component is replicated in its own right, under the same
    /// owner, and keeps its parent link on the clients.
    pub fn spawn_subtree(
        &mut self,
        world: &mut World,
        nodes: &[floptle_scene::NodeDoc],
        owner: Option<PeerId>,
    ) -> Vec<Entity> {
        debug_assert_eq!(self.role, NetRole::Server, "only the server spawns");
        if nodes.is_empty() {
            return Vec::new();
        }
        let ents = floptle_scene::spawn_nodes(nodes, world);
        // NetIds are handed out per subtree position rather than one at a time,
        // so a client can derive a replicated descendant's id from the vector
        // it was sent instead of needing one message per node. Ids stay
        // reserved for the whole subtree even where a node does not use one.
        let id = self.next_id;
        self.next_id += ents.len() as u64;
        Self::bind_spawned(
            &mut self.net_to_ent,
            &mut self.ent_to_net,
            None,
            world,
            &ents,
            id,
            owner,
        );
        let ron = ron::to_string(&nodes.to_vec()).unwrap_or_default();
        self.spawned_docs.insert(id, (ron.clone(), owner));
        self.spawned_ents.insert(id, ents.clone());
        let msg = Msg::Spawn { epoch: self.scene_epoch, id, nodes_ron: ron, owner }.encode();
        for &p in &self.peers {
            self.transport.send(p, Channel::Reliable, &msg);
        }
        ents
    }

    /// Register a freshly spawned subtree's NetIds, on either role.
    ///
    /// The root always replicates — spawning through the session is the intent
    /// to replicate, so a doc without the component still gets one. A
    /// descendant replicates only if its own doc asked to.
    #[allow(clippy::too_many_arguments)]
    fn bind_spawned(
        net_to_ent: &mut HashMap<u64, Entity>,
        ent_to_net: &mut HashMap<Entity, u64>,
        mut interp: Option<&mut HashMap<u64, InterpBuf>>,
        world: &mut World,
        ents: &[Entity],
        base: u64,
        owner: Option<PeerId>,
    ) {
        for (i, &e) in ents.iter().enumerate() {
            let existing = world.get::<Replicated>(e).copied();
            // A child with no Networked component of its own is a local node
            // that follows its parent — not a replicated one.
            if i > 0 && existing.is_none() {
                continue;
            }
            let mut rep = existing.unwrap_or_default();
            rep.owner = owner;
            world.insert(e, rep);
            let id = base + i as u64;
            net_to_ent.insert(id, e);
            ent_to_net.insert(e, id);
            if let Some(interp) = interp.as_deref_mut() {
                interp.insert(id, InterpBuf::new(&rep));
            }
        }
    }

    /// Server: hand a node to a different owner, or release it (`None`).
    ///
    /// A scene's authored player slots are assigned this way, and a player
    /// who dropped gets their slot back. Returns whether the node was a
    /// replicated one, so a caller can say so rather than failing silently.
    pub fn set_owner(&mut self, world: &mut World, e: Entity, owner: Option<PeerId>) -> bool {
        debug_assert_eq!(self.role, NetRole::Server, "only the server assigns owners");
        let Some(&id) = self.ent_to_net.get(&e) else { return false };
        let mut rep = world.get::<Replicated>(e).copied().unwrap_or_default();
        rep.owner = owner;
        world.insert(e, rep);
        if let Some(entry) = self.spawned_docs.get_mut(&id) {
            entry.1 = owner;
        }
        let msg = Msg::SetOwner { epoch: self.scene_epoch, id, owner }.encode();
        for &p in &self.peers {
            self.transport.send(p, Channel::Reliable, &msg);
        }
        true
    }

    /// Server: the runtime spawns owned by `peer` — what a disconnect should
    /// clean up (their player left; their avatar goes with them).
    pub fn owned_runtime_spawns(&self, peer: PeerId) -> Vec<Entity> {
        self.spawned_docs
            .iter()
            .filter(|(_, (_, o))| *o == Some(peer))
            .filter_map(|(id, _)| self.net_to_ent.get(id).copied())
            .collect()
    }

    /// Server: despawn a replicated node everywhere — with the whole subtree it
    /// spawned with, if it was a runtime spawn.
    pub fn despawn(&mut self, world: &mut World, e: Entity) {
        debug_assert_eq!(self.role, NetRole::Server, "only the server despawns");
        let Some(&id) = self.ent_to_net.get(&e) else { return };
        // A subtree's children go with the root. Everything the spawn created
        // is despawned, whether or not it carried a NetId of its own — a
        // player's camera and arms are not separately addressable, and leaving
        // them behind would leave a headless rig standing in the world.
        let ents = self.spawned_ents.remove(&id).unwrap_or_else(|| vec![e]);
        self.spawned_docs.remove(&id);
        for &ent in &ents {
            let Some(nid) = self.ent_to_net.remove(&ent) else {
                world.despawn(ent);
                continue;
            };
            self.net_to_ent.remove(&nid);
            self.last_sent.retain(|(_, sid), _| *sid != nid);
            self.last_synced.retain(|(_, sid, _, _), _| *sid != nid);
            self.last_anim.retain(|(_, aid, _), _| *aid != nid);
            self.interest_sets.forget_everywhere(nid);
            self.relevance_pins.retain(|(_, pid), _| *pid != nid);
            world.despawn(ent);
        }
        let msg = Msg::Despawn { epoch: self.scene_epoch, id }.encode();
        for &p in &self.peers {
            self.transport.send(p, Channel::Reliable, &msg);
        }
    }

    // -----------------------------------------------------------------------
    // Server tick
    // -----------------------------------------------------------------------

    /// Server: poll + process incoming traffic (joins/leaves/RPCs/inputs).
    /// The prediction-era driver calls this at tick start — before scripts run
    /// — so [`Self::input_for`] hands `fixedUpdate` this tick's freshest client
    /// inputs. [`Self::tick_server`] also calls it, so a simple driver that
    /// only ticks at the end still works.
    pub fn pump_server(&mut self, world: &World, tick: u64) {
        // Last tick's kicks: the reason has been on the wire for a whole tick
        // by now, so the link can go.
        for p in std::mem::take(&mut self.pending_hangup) {
            self.transport.disconnect(p);
        }
        for inc in self.transport.poll() {
            match inc {
                Incoming::Connected(_) => { /* wait for Hello to admit */ }
                Incoming::Disconnected(p, _) => self.drop_peer(p),
                Incoming::Message(p, _, bytes) => {
                    let Some(msg) = Msg::decode(&bytes) else { continue };
                    self.server_message(world, p, msg, tick);
                }
            }
        }
    }

    /// Server, once per gameplay tick after physics: handle joins/leaves/RPCs,
    /// then (at the snapshot cadence) send changed state.
    pub fn tick_server(&mut self, world: &World, tick: u64) {
        self.tick_server_seen(world, tick, &crate::interest::NoOcclusion)
    }

    /// [`Self::tick_server`], with the line-of-sight test that decides what
    /// each client may be told about (`net.host{ interestOcclusion = … }`).
    ///
    /// A separate entry point rather than a parameter on the existing one: most
    /// drivers have no ray to offer — and none of this crate's own tests does —
    /// so the common call stays two arguments and the occluding one says what
    /// it is doing at the call site. Only the outgoing half needs it; pumping
    /// incoming traffic decides nothing about who hears what.
    pub fn tick_server_seen(
        &mut self,
        world: &World,
        tick: u64,
        occl: &dyn crate::interest::Occluder,
    ) {
        self.pump_server(world, tick);
        // Flush queued RPCs (server → clients; no perceived-tick stamp — the
        // server's view is the authority).
        for out in std::mem::take(&mut self.rpcs_out) {
            let (target, msgs) = match out {
                Outgoing::Rpc { target, name, args, .. } => {
                    if target == RpcTarget::Server {
                        // server → server: loop back locally
                        self.rpcs_in.push(ReceivedRpc { name, args, sender: SERVER, tick: None, data: None });
                        continue;
                    }
                    (target, vec![Msg::Rpc { name, args, sender: SERVER, tick: None }.encode()])
                }
                Outgoing::Data { target, id, name, bytes } => {
                    if target == RpcTarget::Server {
                        self.rpcs_in.push(ReceivedRpc { name, args: NetValue::Nil, sender: SERVER, tick: None, data: Some(bytes) });
                        continue;
                    }
                    (target, Self::data_slices(id, &name, &bytes, SERVER))
                }
            };
            for msg in &msgs {
                match target {
                    RpcTarget::All => {
                        for &p in &self.peers {
                            self.transport.send(p, Channel::Reliable, msg);
                        }
                    }
                    RpcTarget::Peer(p) => self.transport.send(p, Channel::Reliable, msg),
                    RpcTarget::Server => {}
                }
            }
        }
        // Rollback fan-out: every peer's recent applied-tick inputs, to every
        // peer, every tick. Sequenced-unreliable because the window is already
        // the redundancy — a lost packet costs nothing, and a retransmit would
        // arrive after the tick it was needed for.
        if self.rollback && !self.peers.is_empty() {
            let entries = self.rollback_fanout();
            if !entries.is_empty() {
                let msg = Msg::Inputs { entries }.encode();
                for &p in &self.peers {
                    self.transport.send(p, Channel::UnreliableSequenced, &msg);
                }
            }
        }
        // Input-timing feedback, a few times a second: each peer learns how
        // much runway its inputs have (auto-lead reads this client-side).
        if !self.peers.is_empty() && tick.is_multiple_of(INPUT_ACK_EVERY) {
            self.ping_id = self.ping_id.wrapping_add(1);
            let id = self.ping_id;
            let probe = Msg::Ping { id }.encode();
            let now = floptle_core::time::Instant::now();
            for i in 0..self.peers.len() {
                let p = self.peers[i];
                // Only a margin that was measured. A peer whose input the
                // server never consumes (no predicted node of theirs — a game
                // that sends its own poses) has none, and an ack of 0 for it
                // read as "late" and raised that client's lead a tick every
                // second for as long as it stayed.
                if let Some(m) = self.peer_margin.get(&p) {
                    let late = self.peer_late.get(&p).copied().unwrap_or(0);
                    let ack = Msg::InputAck { margin: m.round() as i32, late }.encode();
                    self.transport.send(p, Channel::UnreliableSequenced, &ack);
                }
                // Unreliable on purpose: a probe that was retransmitted would
                // measure the retransmission, not the link.
                self.transport.send(p, Channel::Unreliable, &probe);
                self.pings_out.insert((id, p), now);
            }
            self.expire_pings(now);
        }
        if self.peers.is_empty() || !tick.is_multiple_of(SNAPSHOT_EVERY as u64) {
            return;
        }
        self.snap_count += 1;
        let keyframe = self.snap_count % KEYFRAME_EVERY == 1;
        if self.interest.enabled {
            self.send_interest_snapshots(world, tick, keyframe, occl, self.interest);
            return;
        }
        // A relevance pin holds whether or not interest management is on. A
        // pin read only inside the interest path would make `net.setRelevant`
        // without interest on a call that returns success and does nothing,
        // with the broadcast below sending the hidden player's position to
        // everyone every snapshot. For the one feature whose purpose is that a
        // client is never told a thing, silently not withholding it is the
        // worst failure available.
        //
        // So a pinned-off node takes the per-peer path — with every other test
        // disabled, because the game asked to hide one node, not to opt into
        // radius culling. Nothing is out of range, nothing is occluded and the
        // budget is not a limit; the pin is the only thing that withholds.
        if self.relevance_pins.values().any(|v| !v) {
            let unbounded = crate::interest::InterestConfig {
                radius: f64::INFINITY,
                hysteresis: 0.0,
                budget_bytes_per_sec: u32::MAX,
                occlusion: false,
                ..self.interest
            };
            self.send_interest_snapshots(
                world,
                tick,
                keyframe,
                &crate::interest::NoOcclusion,
                unbounded,
            );
            return;
        }
        // Broadcast: one snapshot, encoded once, identical for everyone. Below
        // a few dozen players this is both cheaper and simpler than working out
        // who deserves what, which is why interest management is opt-in.
        let snapshot = self.build_snapshot(world, tick, keyframe);
        if let Some(msg) = snapshot {
            let bytes = msg.encode();
            for &p in &self.peers {
                self.transport.send(p, Channel::UnreliableSequenced, &bytes);
            }
        }
    }

    /// One snapshot per client, carrying only what that client is near enough
    /// to care about and only as much of it as its byte budget allows
    /// (`docs/multiplayer.md` §5.2, [`crate::interest`]).
    ///
    /// `cfg` is the settings to cull by, rather than `self.interest`, because
    /// this path also runs with interest management off — to honour a
    /// relevance pin and nothing else. See the caller.
    fn send_interest_snapshots(
        &mut self,
        world: &World,
        tick: u64,
        keyframe: bool,
        occl: &dyn crate::interest::Occluder,
        cfg: crate::interest::InterestConfig,
    ) {
        let snaps_per_sec = if self.tick_dt > 0.0 {
            1.0 / (self.tick_dt * SNAPSHOT_EVERY as f32)
        } else {
            30.0
        };
        let budget = cfg.budget_per_snapshot(snaps_per_sec);
        let (radius, hyst) = (cfg.radius, cfg.hysteresis);
        let (occlusion, grace) = (cfg.occlusion, cfg.occlusion_grace);

        // Everything replicable this tick, gathered once and reused per peer —
        // the whole point is to scale with player count, so an O(players ×
        // entities) walk of the world (rather than of this list) would put the
        // cost straight back.
        let mut all: Vec<Replicable> = Vec::new();
        for (e, rep) in world.query::<Replicated>() {
            if !rep.transform {
                continue;
            }
            let (Some(&id), Some(tr)) = (self.ent_to_net.get(&e), world.get::<Transform>(e))
            else {
                continue;
            };
            let pos = [tr.translation.x, tr.translation.y, tr.translation.z];
            all.push(Replicable { id, entity: e, rep: *rep, pos, rot: tr.rotation.to_array() });
        }

        for pi in 0..self.peers.len() {
            let peer = self.peers[pi];
            // Where this client is standing: its own avatar. A spectator has
            // none, and then nothing is far away rather than everything being —
            // it still pays the budget, so it degrades instead of going blind.
            let eye = all.iter().find(|r| r.rep.owner == Some(peer)).map(|r| r.pos);

            let mut relevant: std::collections::HashSet<u64> = std::collections::HashSet::new();
            let mut candidates: Vec<crate::interest::Candidate> = Vec::new();
            let (mut withheld_radius, mut withheld_occluded, mut withheld_filter) = (0, 0, 0);
            for r in &all {
                let (id, rep, pos, rot) = (&r.id, &r.rep, &r.pos, &r.rot);
                let owned = rep.owner == Some(peer);
                let distance = eye.map(|c| {
                    let (dx, dy, dz) = (pos[0] - c[0], pos[1] - c[1], pos[2] - c[2]);
                    (dx * dx + dy * dy + dz * dz).sqrt()
                });
                let held = self.interest_sets.get_mut(peer).is_live(*id);
                // A client's own avatar and anything flagged never-cull are
                // decided before any test runs. Prediction reconciles against
                // the first, and the second is the match clock, the objective,
                // the boss — the things every player must agree on from
                // anywhere.
                if !(rep.always_relevant || owned) {
                    // The game's answer wins over both tests. This is the
                    // hidden-role hook: a survivor is simply not told about the
                    // killer, whatever the geometry says.
                    match self.relevance_pins.get(&(peer, *id)).copied() {
                        Some(false) => {
                            withheld_filter += 1;
                            continue;
                        }
                        Some(true) => {}
                        None => {
                            // Hysteresis applies only on the way out. Something
                            // already being tracked gets to drift a little past
                            // the edge before it goes quiet, so a node hovering
                            // on the boundary doesn't enter and leave every
                            // single snapshot.
                            let reach = if held { radius + hyst } else { radius };
                            if !distance.is_none_or(|d| d <= reach) {
                                withheld_radius += 1;
                                continue;
                            }
                            // Near enough — but can this client see it? A
                            // spectator has no eye to look from, and then
                            // nothing is hidden rather than everything.
                            if occlusion
                                && let Some(c) = eye
                                && self.interest_sets.get_mut(peer).occluded(
                                    *id,
                                    occl.blocked(c, *pos),
                                    grace,
                                )
                            {
                                withheld_occluded += 1;
                                continue;
                            }
                        }
                    }
                }
                relevant.insert(*id);
                let base = self.last_sent.get(&(Some(peer), *id));
                let changed = base.is_none_or(|(p, r)| p != pos || r != rot);
                if !(keyframe || changed || !held) {
                    continue; // relevant, but this client is already current
                }
                candidates.push(crate::interest::Candidate {
                    id: *id,
                    distance,
                    changed,
                    is_player: rep.owner.is_some(),
                    is_owned: owned,
                    always: rep.always_relevant,
                    cost: SNAP_ENTRY_BYTES + if rep.physics { SNAP_BODY_BYTES } else { 0 },
                });
            }

            // What this client holds but may no longer hear about. Runtime
            // spawns are despawned there (the server can recreate them from
            // `spawned_docs` on re-entry); scene-authored nodes are only muted,
            // because the client already has them from the scene file and
            // nothing could bring one back.
            let stale = self.interest_sets.get_mut(peer).stale(&relevant);
            for id in stale {
                self.interest_sets.get_mut(peer).forget(id);
                self.last_sent.retain(|(a, sid), _| !(*a == Some(peer) && *sid == id));
                if self.spawned_docs.contains_key(&id) {
                    let msg = Msg::Despawn { epoch: self.scene_epoch, id }.encode();
                    self.transport.send(peer, Channel::Reliable, &msg);
                }
            }

            let chosen = self.interest_sets.get_mut(peer).choose(&candidates, radius, budget);
            // What this client's snapshot cost, before the entries are built —
            // `candidates` is everything that wanted a turn, `chosen` is what
            // got one, and the difference is the budget doing its job.
            self.interest_stats.insert(
                peer,
                crate::interest::InterestStat {
                    relevant: relevant.len(),
                    sent: chosen.len(),
                    deferred: candidates.len().saturating_sub(chosen.len()),
                    bytes: candidates
                        .iter()
                        .filter(|c| chosen.contains(&c.id))
                        .map(|c| c.cost)
                        .sum(),
                    withheld_radius,
                    withheld_occluded,
                    withheld_filter,
                },
            );
            let mut entries = Vec::new();
            for id in &chosen {
                let Some(r) = all.iter().find(|r| r.id == *id) else { continue };
                self.last_sent.insert((Some(peer), *id), (r.pos, r.rot));
                let body =
                    r.rep.physics.then(|| self.body_states.get(&r.entity).copied()).flatten();
                entries.push(SnapEntry {
                    id: *id,
                    pos: r.pos,
                    rot: r.rot,
                    vel: body.map(|(v, _)| v),
                    grounded: body.map(|(_, g)| g),
                });
            }

            // `synced` vars and animators ride the relevant set too, but are
            // not rationed: they are small, they are usually idle, and a stale
            // gameplay flag is a correctness problem where a stale position is
            // only a cosmetic one.
            let synced = self.build_synced_for(peer, &relevant, keyframe);
            let anims = self.collect_anim_entries(tick, keyframe, Some(peer), Some(&relevant));
            if entries.is_empty() && synced.is_empty() && anims.is_empty() && !keyframe {
                continue;
            }
            let msg = Msg::Snapshot {
                epoch: self.scene_epoch,
                tick,
                keyframe,
                entries,
                synced,
                anims,
            }
            .encode();
            self.transport.send(peer, Channel::UnreliableSequenced, &msg);
        }
    }

    /// Per-peer `synced` diff, restricted to what that peer can see.
    fn build_synced_for(
        &mut self,
        peer: PeerId,
        relevant: &std::collections::HashSet<u64>,
        keyframe: bool,
    ) -> Vec<SyncedEntry> {
        let mut out = Vec::new();
        for (e, script, vars) in &self.synced_now {
            let Some(&id) = self.ent_to_net.get(e) else { continue };
            if !relevant.contains(&id) {
                continue;
            }
            let mut changed = Vec::new();
            for (k, v) in vars {
                let key = (Some(peer), id, script.clone(), k.clone());
                if keyframe || self.last_synced.get(&key) != Some(v) {
                    self.last_synced.insert(key, v.clone());
                    changed.push((k.clone(), v.clone()));
                }
            }
            if !changed.is_empty() {
                out.push(SyncedEntry { id, script: script.clone(), vars: changed });
            }
        }
        out
    }

    fn server_message(&mut self, world: &World, from: PeerId, msg: Msg, tick: u64) {
        match msg {
            Msg::VoiceUp { seq, frame } => {
                if !self.peers.contains(&from) {
                    return; // not on the roster: a kicked peer stops being heard
                }
                self.forward_voice(from, seq, &frame);
            }
            Msg::Hello { proto, input_map, identity } => {
                if proto != PROTO_VERSION {
                    let refuse = Msg::Refused {
                        reason: format!("protocol {proto} != {PROTO_VERSION}"),
                    };
                    self.transport.send(from, Channel::Reliable, &refuse.encode());
                    return;
                }
                // Input commands index actions by their position in input.ron.
                // A joiner whose map has a different shape would decode every
                // command as the wrong actions — and nothing would report an
                // error, it would just play wrong. Refuse instead.
                if input_map != self.input_map_hash {
                    let refuse = Msg::Refused {
                        reason: "input.ron differs from the host's — actions are indexed by \
                                 their order in the map, so the two builds must match"
                            .to_string(),
                    };
                    self.transport.send(from, Channel::Reliable, &refuse.encode());
                    return;
                }
                // Who is this, and will this server have them? Both questions
                // are answered before the peer is on the roster, so a refused
                // join never becomes a `playerJoined` the game has to undo.
                let (who, note) = self.verifier.verify_noting(identity.as_ref());
                if let Some(note) = note {
                    self.log_join(format!("peer {from}: {note}"));
                }
                if let Some(reason) = self.join_policy.refuse(&who) {
                    self.log_join(format!(
                        "refused peer {from} ({}): {reason}",
                        who.label()
                    ));
                    let refuse = Msg::Refused { reason };
                    self.transport.send(from, Channel::Reliable, &refuse.encode());
                    return;
                }
                // Full is a different answer to refused, and it comes after
                // the policy on purpose: somebody on the deny list is told they
                // are denied whether or not there is room.
                if self.max_peers.is_some_and(|m| self.peers.len() as u32 >= m) {
                    let max = self.max_peers.unwrap_or(0);
                    self.log_join(format!("refused peer {from} ({}): server full", who.label()));
                    let refuse = Msg::Refused {
                        reason: format!("the server is full ({max} players)"),
                    };
                    self.transport.send(from, Channel::Reliable, &refuse.encode());
                    return;
                }
                self.log_join(format!("peer {from} joined as {}", who.label()));
                self.identities.insert(from, who);
                self.peers.push(from);
                self.events.push(NetEvent::PeerJoined(from));
                let welcome = Msg::Welcome {
                    peer: from,
                    tick,
                    snapshot_every: SNAPSHOT_EVERY,
                    scene: self.scene.clone(),
                    epoch: self.scene_epoch,
                    input_delay: self.input_delay,
                };
                self.transport.send(from, Channel::Reliable, &welcome.encode());
                // Tell everyone else, and tell the joiner about existing peers.
                let joined = Msg::PeerJoined { peer: from }.encode();
                for &p in &self.peers {
                    if p != from {
                        self.transport.send(p, Channel::Reliable, &joined);
                        self.transport
                            .send(from, Channel::Reliable, &Msg::PeerJoined { peer: p }.encode());
                    }
                }
                // Late-join catch-up: runtime spawns, then a full keyframe.
                let spawns: Vec<Msg> = self
                    .spawned_docs
                    .iter()
                    .map(|(&id, (ron, owner))| Msg::Spawn {
                        epoch: self.scene_epoch,
                        id,
                        nodes_ron: ron.clone(),
                        owner: *owner,
                    })
                    .collect();
                for s in spawns {
                    self.transport.send(from, Channel::Reliable, &s.encode());
                }
                // …and the layers the session is running, in the order they
                // were loaded, so the joiner's ids line up with everyone's.
                let layers: Vec<Msg> = self
                    .layers
                    .iter()
                    .map(|l| Msg::LayerLoad {
                        epoch: self.scene_epoch,
                        tag: l.tag.clone(),
                        scene: l.scene.clone(),
                        offset: l.offset,
                        environment: l.environment,
                        id_base: l.id_base,
                    })
                    .collect();
                for m in layers {
                    self.transport.send(from, Channel::Reliable, &m.encode());
                }
                // The joiner's baseline. Under interest management there is no
                // such thing as "the whole world's state" to hand someone —
                // sending it would blast every entity in the map at exactly the
                // moment the feature exists to stop that. A client with no
                // interest set yet counts everything relevant as never-seen, so
                // its neighbourhood arrives in full over the next few
                // snapshots, budgeted, nearest first.
                if !self.interest.enabled
                    && let Some(kf) = self.build_full_snapshot(world, tick)
                {
                    // Reliable: the joiner must get its baseline.
                    self.transport.send(from, Channel::Reliable, &kf.encode());
                }
                if self.rollback {
                    // A new player means a new roster and a new match clock —
                    // every peer restarts at tick 0 together.
                    let (delay, seed) = (self.input_delay, self.rollback_seed);
                    self.set_rollback(true, delay, seed);
                }
            }
            Msg::Rpc { name, args, tick: perceived, .. } => {
                // **Validated on receipt, not only at the sender's queue.** A
                // stock client refuses to queue a value past the §13.2
                // guardrails; a modified one sends whatever fits in a frame,
                // and the host would hand it to Lua. The same rule, applied
                // here, is what makes the guardrail a guardrail.
                if args.validate().is_err() || name.len() > MAX_RPC_NAME {
                    self.refused_from_clients += 1;
                    return;
                }
                // Stamp the true sender — never trust the payload's claim. The
                // perceived tick is clamped at rewind time, not here.
                self.rpcs_in.push(ReceivedRpc { name, args, sender: from, tick: perceived, data: None });
            }
            Msg::Data { id, name, total, offset, bytes, .. } => {
                // The true sender again, and the same refusal count: a client
                // that sends a slice that fits no transfer is not a stock one.
                if !self.receive_data_slice(from, DataSlice { id, name, total, offset, bytes }, from) {
                    self.refused_from_clients += 1;
                }
            }
            Msg::Input { entries, confirmed } => {
                if self.rollback {
                    // Rollback: the host doesn't consume a peer's input, it
                    // relays it. Everyone simulates everyone, so an input is
                    // only useful once every peer has it.
                    //
                    // Their frontier first: it is what tells us we may stop
                    // re-sending a tick, and applying it before the arrivals
                    // keeps the ring from being trimmed against a stale floor.
                    self.note_peer_confirmed(from, confirmed);
                    for cmd in entries {
                        self.note_rollback_input(from, cmd);
                    }
                    return;
                }
                let buf = self.peer_inputs.entry(from).or_default();
                for cmd in entries {
                    // The window re-carries recent ticks; keep each tick once,
                    // in order (sequenced channel ⇒ arrivals are monotonic).
                    if buf.back().is_none_or(|last| cmd.tick > last.tick) {
                        buf.push_back(cmd);
                    }
                }
                while buf.len() > INPUT_BUFFER_CAP {
                    buf.pop_front();
                }
            }
            Msg::Ping { id } => {
                let pong = Msg::Pong { id }.encode();
                self.transport.send(from, Channel::Unreliable, &pong);
            }
            Msg::Pong { id } => self.note_pong(id, from),
            Msg::StateHash { tick, hash } => self.compare_state_hash(from, tick, hash),
            Msg::StateDetail { tick, entries } => {
                self.state_details.entry(tick).or_default().push((from, entries));
            }
            Msg::Bye => self.drop_peer(from),
            // Everything else is the server's to send — a spawn, a scene switch,
            // a kick, a snapshot, a roster change. From a client it is ignored,
            // and counted: a client sending one is not a stock client.
            _ => self.refused_from_clients += 1,
        }
    }

    /// How many client messages the server refused to act on — see
    /// `refused_from_clients`. Zero for every stock client in existence.
    pub fn refused_from_clients(&self) -> u64 {
        self.refused_from_clients
    }

    /// Put raw bytes on the wire to the server, bypassing every queue-time
    /// guardrail — what a modified client does. Test-only: the guard that
    /// proves the server checks on its own side needs a client that does not.
    #[cfg(test)]
    pub(crate) fn send_raw_to_server(&mut self, bytes: &[u8]) {
        self.transport.send(SERVER, Channel::Reliable, bytes);
    }

    fn drop_peer(&mut self, p: PeerId) {
        self.drop_peer_with(p, None)
    }

    fn drop_peer_with(&mut self, p: PeerId, why: Option<String>) {
        self.identities.remove(&p);
        if let Some(i) = self.peers.iter().position(|&x| x == p) {
            self.peers.remove(i);
            self.peer_inputs.remove(&p);
            self.last_input.remove(&p);
            self.peer_margin.remove(&p);
            self.peer_late.remove(&p);
            self.interest_sets.drop_peer(p);
            self.interest_stats.remove(&p);
            self.relevance_pins.retain(|(peer, _), _| *peer != p);
            self.voice_forward.remove(&p);
            for list in self.voice_forward.values_mut() {
                list.retain(|q| *q != p);
            }
            self.peer_rtt.remove(&p);
            // A peer that left must stop holding the retention floor down —
            // otherwise every ring grows to its cap for the rest of the session
            // waiting on a frontier that will never move again.
            self.peer_confirmed.remove(&p);
            self.rollback_rings.remove(&p);
            self.pings_out.retain(|(_, q), _| *q != p);
            self.last_sent.retain(|(a, _), _| *a != Some(p));
            self.last_synced.retain(|(a, _, _, _), _| *a != Some(p));
            self.last_anim.retain(|(a, _, _), _| *a != Some(p));
            self.data_partial.retain(|(from, _), _| *from != p);
            self.events.push(NetEvent::PeerLeft(p, why));
            let left = Msg::PeerLeft { peer: p }.encode();
            for &q in &self.peers {
                self.transport.send(q, Channel::Reliable, &left);
            }
            if self.rollback {
                let (delay, seed) = (self.input_delay, self.rollback_seed);
                self.set_rollback(true, delay, seed);
            }
        }
    }

    /// Changed-only snapshot (or a keyframe: everything, healing lost sends).
    fn build_snapshot(&mut self, world: &World, tick: u64, keyframe: bool) -> Option<Msg> {
        let mut entries = Vec::new();
        for (e, rep) in world.query::<Replicated>() {
            if !rep.transform {
                continue;
            }
            // In a rollback session, a rollback node's transform is bytes
            // nobody will read: every peer simulates these locally from
            // inputs, `driven_locally` refuses them on arrival, and
            // `drop_locally_driven_buffers` throws away anything that slipped
            // in before the match began. Packed into every snapshot anyway they
            // are 234 kbps per player, 487 bytes a frame, for a game whose
            // whole netcode is a handful of input bits.
            //
            // Gated on `self.rollback` and nothing else, so the two sides stay
            // symmetric by construction: the server sends precisely what the
            // client will accept. Before the match starts the flag is false and
            // these nodes replicate normally, which puts a late joiner in the
            // right place before its driver takes over.
            if self.rollback && rep.mode.is_rollback() {
                continue;
            }
            let Some(&id) = self.ent_to_net.get(&e) else { continue };
            let Some(tr) = world.get::<Transform>(e) else { continue };
            let pos = [tr.translation.x, tr.translation.y, tr.translation.z];
            let rot = tr.rotation.to_array();
            let changed =
                self.last_sent.get(&(None, id)).is_none_or(|(p, r)| *p != pos || *r != rot);
            if keyframe || changed {
                self.last_sent.insert((None, id), (pos, rot));
                let body = rep.physics.then(|| self.body_states.get(&e).copied()).flatten();
                entries.push(SnapEntry {
                    id,
                    pos,
                    rot,
                    vel: body.map(|(v, _)| v),
                    grounded: body.map(|(_, g)| g),
                });
            }
        }
        let mut synced = Vec::new();
        for (e, script, vars) in &self.synced_now {
            let Some(&id) = self.ent_to_net.get(e) else { continue };
            let mut changed_vars = Vec::new();
            for (k, v) in vars {
                let key = (None, id, script.clone(), k.clone());
                if keyframe || self.last_synced.get(&key) != Some(v) {
                    self.last_synced.insert(key, v.clone());
                    changed_vars.push((k.clone(), v.clone()));
                }
            }
            if !changed_vars.is_empty() {
                synced.push(SyncedEntry { id, script: script.clone(), vars: changed_vars });
            }
        }
        let anims = self.collect_anim_entries(tick, keyframe, None, None);
        if entries.is_empty() && synced.is_empty() && anims.is_empty() && !keyframe {
            return None;
        }
        Some(Msg::Snapshot { epoch: self.scene_epoch, tick, keyframe, entries, synced, anims })
    }

    /// Encode the animator states that need sending: everything on a keyframe,
    /// else only the surprised ones — a changed state/weight/speed, or a clock
    /// the time predictor couldn't foresee (a seek, a hitch). An undisturbed
    /// looping animation costs zero bytes here.
    fn collect_anim_entries(
        &mut self,
        tick: u64,
        keyframe: bool,
        who: Option<PeerId>,
        relevant: Option<&std::collections::HashSet<u64>>,
    ) -> Vec<AnimEntry> {
        let mut out = Vec::new();
        for (e, sub, speed, layers) in &self.anims_now {
            let Some(&id) = self.ent_to_net.get(e) else { continue };
            if relevant.is_some_and(|r| !r.contains(&id)) {
                continue;
            }
            let speed_q = AnimEntry::quantize_speed(*speed);
            let wire: Vec<AnimLayerWire> = layers
                .iter()
                .take(MAX_ANIM_LAYERS)
                .map(|l| AnimLayerWire::quantize(l.state, l.t, l.weight))
                .collect();
            let dirty = match self.last_anim.get(&(who, id, *sub)) {
                None => true,
                Some(sent) => {
                    sent.speed != speed_q
                        || sent.layers.len() != wire.len()
                        || sent.layers.iter().zip(wire.iter().zip(layers.iter())).any(
                            |((sw, dur, looped, rate), (w, src))| {
                                if sw.state != w.state || sw.weight != w.weight {
                                    return true;
                                }
                                if w.state == AnimLayerWire::STOPPED {
                                    return false;
                                }
                                // Where should its clock be, from what we last
                                // sent? (Wrapped on loops, clamped one-shots.)
                                let elapsed =
                                    tick.saturating_sub(sent.tick) as f32 * self.tick_dt;
                                let mut pt = sw.t_secs() + elapsed * rate;
                                if *looped && *dur > 1e-6 {
                                    pt = pt.rem_euclid(*dur);
                                } else if *dur > 1e-6 {
                                    pt = pt.clamp(0.0, *dur);
                                }
                                let lin = (pt - src.t).abs();
                                let dist = if *looped && *dur > 1e-6 {
                                    lin.min(*dur - lin)
                                } else {
                                    lin
                                };
                                dist > ANIM_TIME_TOLERANCE
                            },
                        )
                }
            };
            if keyframe || dirty {
                self.last_anim.insert(
                    (who, id, *sub),
                    AnimSent {
                        tick,
                        speed: speed_q,
                        layers: wire
                            .iter()
                            .zip(layers.iter())
                            .map(|(w, l)| (*w, l.dur, l.looped, l.rate))
                            .collect(),
                    },
                );
                out.push(AnimEntry { id, sub: *sub, speed: speed_q, layers: wire });
            }
        }
        out
    }

    /// A full-state snapshot regardless of change detection (late-join baseline).
    fn build_full_snapshot(&mut self, world: &World, tick: u64) -> Option<Msg> {
        let mut entries = Vec::new();
        for (e, rep) in world.query::<Replicated>() {
            if !rep.transform {
                continue;
            }
            let (Some(&id), Some(tr)) = (self.ent_to_net.get(&e), world.get::<Transform>(e))
            else {
                continue;
            };
            let body = rep.physics.then(|| self.body_states.get(&e).copied()).flatten();
            entries.push(SnapEntry {
                id,
                pos: [tr.translation.x, tr.translation.y, tr.translation.z],
                rot: tr.rotation.to_array(),
                vel: body.map(|(v, _)| v),
                grounded: body.map(|(_, g)| g),
            });
        }
        let synced = self
            .synced_now
            .iter()
            .filter_map(|(e, script, vars)| {
                let &id = self.ent_to_net.get(e)?;
                Some(SyncedEntry { id, script: script.clone(), vars: vars.clone() })
            })
            .collect::<Vec<_>>();
        let anims = self
            .anims_now
            .iter()
            .filter_map(|(e, sub, speed, layers)| {
                let &id = self.ent_to_net.get(e)?;
                Some(AnimEntry {
                    id,
                    sub: *sub,
                    speed: AnimEntry::quantize_speed(*speed),
                    layers: layers
                        .iter()
                        .take(MAX_ANIM_LAYERS)
                        .map(|l| AnimLayerWire::quantize(l.state, l.t, l.weight))
                        .collect(),
                })
            })
            .collect::<Vec<_>>();
        if entries.is_empty() && synced.is_empty() && anims.is_empty() {
            return None;
        }
        Some(Msg::Snapshot {
            epoch: self.scene_epoch,
            tick,
            keyframe: true,
            entries,
            synced,
            anims,
        })
    }

    // -----------------------------------------------------------------------
    // Client tick
    // -----------------------------------------------------------------------

    /// Client, once per gameplay tick: poll, buffer snapshots, apply the
    /// interpolated state a fixed delay behind the server.
    pub fn tick_client(&mut self, world: &mut World) {
        // **A waking server, before the traffic.** Only while the join is still
        // outstanding: once `Joined` or `Refused` has been decided, a late
        // `Starting` from a relay must not drag the session backwards into a
        // waiting state it has already left.
        if let Some(detail) = self.transport.take_join_progress()
            && matches!(self.join_state, JoinState::Connecting | JoinState::Starting(_))
        {
            // The clock starts at the first word of a wake, not at each one, or
            // a relay that keeps saying "starting" would push the deadline back
            // forever and the timeout would never fire.
            self.starting_since.get_or_insert_with(floptle_core::time::Instant::now);
            self.join_state = JoinState::Starting(detail);
        }
        // ⚠ **A wake that never lands has to end somewhere.** Without this the
        // joiner sits on "about 30 seconds" indefinitely for a server that is
        // never coming — a box that is full, a deployment that fails to start —
        // which is the hang this whole state exists to replace. Past the
        // deadline it becomes what it actually is: never.
        if let Some(since) = self.starting_since
            && matches!(self.join_state, JoinState::Starting(_))
            && since.elapsed() >= self.join_timeout
        {
            self.starting_since = None;
            self.join_state = JoinState::Refused("took too long to start".into());
            self.connected = false;
        }
        for inc in self.transport.poll() {
            match inc {
                Incoming::Message(_, _, bytes) => {
                    let Some(msg) = Msg::decode(&bytes) else { continue };
                    self.client_message(world, msg);
                }
                Incoming::Disconnected(_, why) => {
                    self.connected = false;
                    // Whatever the transport knew. "server closed" is the
                    // honest fallback for a link that simply ended, and a poor
                    // description of a lobby code that was never valid.
                    self.join_state = match &why {
                        Some(r) => JoinState::Refused(r.clone()),
                        None => JoinState::Refused("the connection ended".into()),
                    };
                    self.events.push(NetEvent::Disconnected(
                        why.unwrap_or_else(|| "server closed".into()),
                    ));
                }
                Incoming::Connected(_) => {}
            }
        }
        // Flush queued client → server RPCs (perceived-tick stamps ride along).
        for out in std::mem::take(&mut self.rpcs_out) {
            match out {
                Outgoing::Rpc { name, args, stamp, .. } => {
                    let msg = Msg::Rpc { name, args, sender: SERVER /* stamped by server */, tick: stamp };
                    self.transport.send(SERVER, Channel::Reliable, &msg.encode());
                }
                Outgoing::Data { id, name, bytes, .. } => {
                    for msg in Self::data_slices(id, &name, &bytes, SERVER) {
                        self.transport.send(SERVER, Channel::Reliable, &msg);
                    }
                }
            }
        }
        // Retune the input lead from the server's latest margin feedback
        // (window entries are already stamped — a nudge takes effect on the
        // next `send_input`).
        self.auto_tune_lead();
        // Ship the input window (this tick + the last few, redundantly).
        // Probe the host on the same cadence the host probes us, so a client's
        // own ping display is honest through a relay as well.
        if self.connected && self.client_ticks.is_multiple_of(INPUT_ACK_EVERY) {
            self.ping_id = self.ping_id.wrapping_add(1);
            let id = self.ping_id;
            self.transport.send(SERVER, Channel::Unreliable, &Msg::Ping { id }.encode());
            let now = floptle_core::time::Instant::now();
            self.pings_out.insert((id, SERVER), now);
            self.expire_pings(now);
        }
        if self.connected && !self.input_window.is_empty() {
            let msg = Msg::Input {
                entries: self.input_window.iter().cloned().collect(),
                confirmed: self.rollback_confirmed,
            };
            self.transport.send(SERVER, Channel::UnreliableSequenced, &msg.encode());
        }
        self.apply_interpolation(world);
        self.client_ticks += 1;
        self.collect_due_anims();
    }

    /// Move buffered animator entries whose tick has come due (latest − that
    /// node's interp delay, or `delay` local ticks after arrival — whichever
    /// first) into the drain list, newest-due winning — animator changes land
    /// on the same delayed timeline as the transforms around them, and never
    /// stall behind sparse traffic. A node's first state applies immediately:
    /// a late joiner's baseline pose must not idle out the interp delay.
    fn collect_due_anims(&mut self) {
        let latest = self.latest_server_tick;
        let now = self.client_ticks;
        self.anim_bufs.retain(|key, buf| {
            let Some(&e) = self.net_to_ent.get(&key.0) else {
                return false; // entity gone — drop the buffer
            };
            let delay = self
                .interp
                .get(&key.0)
                .map(|b| b.delay)
                .unwrap_or(Replicated::DEFAULT_INTERP_DELAY as u64);
            let target = latest.saturating_sub(delay);
            let mut due = None;
            while buf
                .front()
                .is_some_and(|(t, arrived, _)| *t <= target || now.saturating_sub(*arrived) >= delay)
            {
                due = buf.pop_front().map(|(_, _, en)| en);
            }
            if due.is_none() && !self.anim_started.contains(key) && !buf.is_empty() {
                due = buf.pop_front().map(|(_, _, en)| en);
            }
            if let Some(en) = due {
                self.anim_started.insert(*key);
                self.anims_due.push((e, en));
            }
            true
        });
    }

    /// Is this node simulated here rather than received?
    ///
    /// True only for a `Rollback` node in a live rollback session — every peer
    /// simulates it from the shared input stream, so the host's snapshot of it
    /// is not authority, it is a second opinion arriving a round trip late. Let
    /// it land and the node is tugged between the driver's tick pose and an
    /// interpolated pose from the past, every single frame.
    ///
    /// Deliberately gated on the session's rollback flag rather than on the
    /// mode alone. Before `RollbackStart` there is no driver yet: the fighters
    /// are parked and snapshot-driven exactly like anything else, which is what
    /// puts a joining client's scene in the right place before the match
    /// begins. The flag flips at the same moment the driver takes over.
    fn driven_locally(&self, world: &World, id: u64) -> bool {
        let Some(&e) = self.net_to_ent.get(&id) else { return false };
        // The driver's own answer, which cannot get out of step with the
        // driver. Checked first and without the session flag, because the two
        // disagreeing is precisely the failure this is here to survive.
        if self.locally_driven.contains(&e.index()) {
            return true;
        }
        if !self.rollback {
            return false;
        }
        world.get::<Replicated>(e).is_some_and(|rep| rep.mode.is_rollback())
    }

    /// Drop everything buffered FOR locally-simulated nodes. Called when a
    /// rollback session starts: samples that arrived a moment before the match
    /// did are still in the interpolation buffers, and `apply_interpolation`
    /// keeps applying the newest sample it holds whether or not new ones come —
    /// so refusing to buffer any more is not enough on its own.
    fn drop_locally_driven_buffers(&mut self, world: &World) {
        let ids: Vec<u64> = self
            .net_to_ent
            .iter()
            .filter(|(_, e)| {
                world.get::<Replicated>(**e).is_some_and(|rep| rep.mode.is_rollback())
            })
            .map(|(&id, _)| id)
            .collect();
        for id in &ids {
            // Cleared, not removed: the buffer carries the node's own `interp`
            // and `interp_delay`, which it would silently lose to defaults if
            // the session ever stopped being a rollback one.
            if let Some(buf) = self.interp.get_mut(id) {
                buf.samples.clear();
            }
        }
        self.anim_bufs.retain(|(id, _), _| !ids.contains(id));
        self.anim_started.retain(|(id, _)| !ids.contains(id));
        self.anims_due.retain(|(e, _)| {
            !world.get::<Replicated>(*e).is_some_and(|rep| rep.mode.is_rollback())
        });
    }

    /// How many of the new scene's messages a client keeps while its swap is
    /// pending. Well above what a server sends in the seconds a load takes;
    /// past it the oldest goes, and a keyframe heals what a dropped one named.
    const MAX_HELD_FOR_REBIND: usize = 1024;

    /// Keep a scene-scoped message of the current epoch for the rebind.
    fn hold_for_rebind(&mut self, msg: Msg) {
        if self.held_for_rebind.len() >= Self::MAX_HELD_FOR_REBIND {
            self.held_for_rebind.remove(0);
        }
        self.held_for_rebind.push(msg);
    }

    fn client_message(&mut self, world: &mut World, msg: Msg) {
        match msg {
            Msg::Welcome { peer, tick, scene, epoch, input_delay, .. } => {
                // The handshake's round trip — unless the join waited on a
                // server that was starting, which measures the wait instead.
                if let Some(at) = self.hello_sent_at.take() {
                    let ms = at.elapsed().as_secs_f32() * 1000.0;
                    if ms < HANDSHAKE_RTT_MAX_MS {
                        self.handshake_rtt_ms = Some(ms);
                    }
                }
                self.connected = true;
                self.join_state = JoinState::Joined;
                self.my_peer = Some(peer);
                self.welcome_tick = Some(tick);
                self.scene_epoch = epoch;
                self.input_delay = input_delay;
                if !scene.is_empty() {
                    // The session's scene: the driver compares against what it
                    // has loaded, switches if needed, and rebinds either way.
                    self.scene = scene.clone();
                    self.scene_switch_in = Some(scene);
                    self.scene_pending = true;
                }
                self.events.push(NetEvent::Connected);
            }
            Msg::Refused { reason } => {
                // The join state too, not only the event: through a relay the
                // link stays open after a refusal, so nothing else would ever
                // move it off "connecting".
                self.connected = false;
                self.join_state = JoinState::Refused(reason.clone());
                self.events.push(NetEvent::Disconnected(reason));
            }
            Msg::Voice { speaker, seq, frame } => {
                if self.voice_in.len() >= Self::MAX_VOICE_IN {
                    self.voice_in.remove(0);
                }
                self.voice_in.push((speaker, seq, frame));
            }
            Msg::Kicked { reason } => {
                // Both events, in this order: `Kicked` is what a game shows the
                // player ("you were removed: <why>"), `Disconnected` is what
                // every teardown path listens for. A kick that fired only the
                // first would leave a game that listens for the second sitting
                // in a session that no longer exists.
                self.connected = false;
                self.join_state = JoinState::Refused(reason.clone());
                self.events.push(NetEvent::Kicked(reason.clone()));
                self.events.push(NetEvent::Disconnected(reason));
            }
            Msg::Scene { epoch, scene } => {
                self.scene_epoch = epoch;
                self.scene = scene.clone();
                self.scene_switch_in = Some(scene);
                // Everything buffered belongs to the old scene; scene-scoped
                // messages stay dropped until the driver rebinds.
                self.scene_pending = true;
                self.held_for_rebind.clear();
                self.interp.clear();
                self.anim_bufs.clear();
                self.anim_started.clear();
                self.anims_due.clear();
                self.predicted_in.clear();
                // A scene switch ends the match. The tick origin, the roster's
                // slot order and the state ring are all indexed against the
                // scene that just went away, and the new scene's fighters are
                // different nodes. If it has any, the host announces a fresh
                // `RollbackStart` — with a new seed and a new tick 0 — right
                // behind this message, and the session starts again from there.
                self.rollback = false;
                self.rollback_slots.clear();
                self.rollback_rings.clear();
                self.rollback_in.clear();
                self.peer_confirmed.clear();
                self.rollback_confirmed = 0;
                self.state_hashes.clear();
            }
            Msg::Spawn { epoch, id, nodes_ron, owner } => {
                if epoch != self.scene_epoch {
                    return; // another scene's spawn — stale
                }
                if self.scene_pending {
                    // This scene's spawn, ahead of the rebind: held, not lost.
                    self.hold_for_rebind(Msg::Spawn { epoch, id, nodes_ron, owner });
                    return;
                }
                if self.net_to_ent.contains_key(&id) {
                    return; // duplicate catch-up
                }
                let Ok(nodes) = ron::from_str::<Vec<floptle_scene::NodeDoc>>(&nodes_ron) else {
                    return;
                };
                if nodes.is_empty() {
                    return;
                }
                // The same call the server made, on the same vector, in the
                // same order — which is what makes `base + index` mean the
                // same node on both ends without sending a single id.
                let ents = floptle_scene::spawn_nodes(&nodes, world);
                Self::bind_spawned(
                    &mut self.net_to_ent,
                    &mut self.ent_to_net,
                    Some(&mut self.interp),
                    world,
                    &ents,
                    id,
                    owner,
                );
                for &e in &ents {
                    let nid = self.ent_to_net.get(&e).copied().unwrap_or(id);
                    self.spawned_in.push((nid, e, owner));
                }
                self.spawned_ents.insert(id, ents);
            }
            Msg::LayerLoad { epoch, tag, scene, offset, environment, id_base } => {
                if epoch != self.scene_epoch {
                    return; // another scene's layer — stale
                }
                if self.scene_pending {
                    self.hold_for_rebind(Msg::LayerLoad { epoch, tag, scene, offset, environment, id_base });
                    return;
                }
                if self.has_layer(&tag) {
                    return; // duplicate catch-up
                }
                self.layers_in.push(LayerEvent::Load { tag, scene, offset, environment, id_base });
            }
            Msg::LayerUnload { epoch, tag } => {
                if epoch != self.scene_epoch {
                    return;
                }
                if self.scene_pending {
                    self.hold_for_rebind(Msg::LayerUnload { epoch, tag });
                    return;
                }
                self.layers_in.push(LayerEvent::Unload { tag });
            }
            Msg::Despawn { epoch, id } => {
                if epoch != self.scene_epoch {
                    return;
                }
                if self.scene_pending {
                    self.hold_for_rebind(Msg::Despawn { epoch, id });
                    return;
                }
                let Some(&root) = self.net_to_ent.get(&id) else { return };
                let ents = self.spawned_ents.remove(&id).unwrap_or_else(|| vec![root]);
                for e in ents {
                    if let Some(nid) = self.ent_to_net.remove(&e) {
                        self.net_to_ent.remove(&nid);
                        self.interp.remove(&nid);
                        self.anim_bufs.retain(|(bid, _), _| *bid != nid);
                        self.anim_started.retain(|(bid, _)| *bid != nid);
                    }
                    self.despawned_in.push(e.index());
                    world.despawn(e);
                }
            }
            Msg::SetOwner { epoch, id, owner } => {
                if epoch != self.scene_epoch {
                    return;
                }
                if self.scene_pending {
                    self.hold_for_rebind(Msg::SetOwner { epoch, id, owner });
                    return;
                }
                let Some(&e) = self.net_to_ent.get(&id) else { return };
                let mut rep = world.get::<Replicated>(e).copied().unwrap_or_default();
                rep.owner = owner;
                world.insert(e, rep);
                self.owner_changed_in.push((id, e, owner));
            }
            Msg::Snapshot { epoch, tick, entries, synced, anims, .. } => {
                if epoch != self.scene_epoch || self.scene_pending {
                    return; // another scene's state — the id map doesn't apply
                }
                if tick <= self.latest_server_tick && tick != 0 && !entries.is_empty() {
                    // Sequenced channel already drops stale, but the reliable
                    // late-join keyframe can race a newer unreliable snapshot.
                    if tick < self.latest_server_tick {
                        return;
                    }
                }
                self.latest_server_tick = self.latest_server_tick.max(tick);
                for an in anims {
                    if self.driven_locally(world, an.id) {
                        continue;
                    }
                    // our own predicted node's animator is locally driven (its
                    // scripts run here, ahead of the server) — never overwrite.
                    if let Some(&e) = self.net_to_ent.get(&an.id)
                        && let Some(rep) = world.get::<Replicated>(e)
                        && rep.mode == floptle_core::ReplicationMode::Predicted
                        && rep.owner.is_some()
                        && rep.owner == self.my_peer
                    {
                        continue;
                    }
                    let buf = self.anim_bufs.entry((an.id, an.sub)).or_default();
                    buf.push_back((tick, self.client_ticks, an));
                    while buf.len() > MAX_SAMPLES {
                        buf.pop_front();
                    }
                }
                for en in entries {
                    if self.driven_locally(world, en.id) {
                        continue;
                    }
                    // our own predicted node never interpolates — its
                    // authoritative states go to the reconcile queue instead
                    // (docs/multiplayer.md §6).
                    if let Some(&e) = self.net_to_ent.get(&en.id)
                        && let Some(rep) = world.get::<Replicated>(e)
                        && rep.mode == floptle_core::ReplicationMode::Predicted
                        && rep.owner.is_some()
                        && rep.owner == self.my_peer
                    {
                        self.predicted_in.push((
                            e,
                            tick,
                            PredictedState {
                                pos: en.pos,
                                rot: en.rot,
                                vel: en.vel.unwrap_or([0.0; 3]),
                                grounded: en.grounded.unwrap_or(false),
                            },
                        ));
                        continue;
                    }
                    let buf = self
                        .interp
                        .entry(en.id)
                        .or_insert_with(|| InterpBuf::new(&Replicated::default()));
                    buf.samples.push_back((tick, en.pos, en.rot));
                    while buf.samples.len() > MAX_SAMPLES {
                        buf.samples.pop_front();
                    }
                }
                for s in synced {
                    if self.driven_locally(world, s.id) {
                        continue;
                    }
                    if let Some(&e) = self.net_to_ent.get(&s.id) {
                        self.synced_in.push((e, s.script, s.vars));
                    }
                }
            }
            Msg::Ping { id } => {
                let pong = Msg::Pong { id }.encode();
                self.transport.send(SERVER, Channel::Unreliable, &pong);
            }
            Msg::Pong { id } => self.note_pong(id, SERVER),
            Msg::Rpc { name, args, sender, tick } => {
                self.rpcs_in.push(ReceivedRpc { name, args, sender, tick, data: None });
            }
            Msg::Data { id, name, total, offset, bytes, sender } => {
                let _ = self.receive_data_slice(SERVER, DataSlice { id, name, total, offset, bytes }, sender);
            }
            Msg::PeerJoined { peer } => self.events.push(NetEvent::PeerJoined(peer)),
            Msg::PeerLeft { peer } => self.events.push(NetEvent::PeerLeft(peer, None)),
            Msg::RollbackStart { peers, input_delay, seed } => {
                // The host set the roster and the parameters; this is also the
                // shared tick origin, so the driver restarts at 0 on it.
                self.rollback = true;
                self.input_delay = input_delay.min(crate::rollback::MAX_DELAY);
                self.rollback_slots = peers.clone();
                self.rollback_seed = seed;
                self.rollback_rings.clear();
                self.rollback_in.clear();
                self.peer_confirmed.clear();
                self.rollback_confirmed = 0;
                // The fixed delay replaces the adaptive lead — leaving both on
                // has one mechanism shifting the stamps the other assumes are
                // stable (§0.5.1).
                self.auto_lead = false;
                self.stamp_offset = 0;
                self.input_window.clear();
                self.drop_locally_driven_buffers(world);
                self.rollback_start_in = Some((peers, self.input_delay, seed));
            }
            Msg::Inputs { entries } => {
                let me = self.my_peer;
                for (peer, cmd) in entries {
                    // Our own input echoed back: we are the authority on it and
                    // already simulated with it.
                    if Some(peer) == me {
                        continue;
                    }
                    self.note_rollback_input(peer, cmd);
                }
            }
            Msg::Desync { tick } => self.desyncs_in.push(tick),
            Msg::InputAck { margin, late } => self.ack = Some((margin, late)),
            Msg::Bye => {
                self.connected = false;
                self.events.push(NetEvent::Disconnected("server said bye".into()));
            }
            _ => {}
        }
    }

    /// Write each replicated entity's transform at `latest - its interp delay`
    /// (per-node, from the Networked component), lerped between the two
    /// bracketing samples (`interp = false` snaps to the newest instead).
    fn apply_interpolation(&mut self, world: &mut World) {
        let latest = self.latest_server_tick;
        for (id, buf) in &mut self.interp {
            let target = latest.saturating_sub(buf.delay);
            let Some(&e) = self.net_to_ent.get(id) else { continue };
            // Belt and suspenders over the ingest guard in `client_message`:
            // this is the line that would actually move a locally-simulated
            // fighter, so it refuses on its own terms rather than trusting that
            // nothing upstream ever buffers one.
            //
            // Two questions: the driver's set (which cannot get
            // out of step with the driver) and the session flag (which can, and
            // once did). Either one is enough to refuse.
            let driven = self.locally_driven.contains(&e.index())
                || (self.rollback
                    && world.get::<Replicated>(e).is_some_and(|rep| rep.mode.is_rollback()));
            if driven {
                // Anything still buffered here got past the ingest guard, which
                // means the two answers disagreed at the moment it arrived.
                // Say so once per node rather than silently dropping it: this
                // is the only place that can see the disagreement, and the
                // symptom downstream is a fighter facing the wrong way with a
                // green checksum.
                if !buf.samples.is_empty() {
                    *self.driven_drops.entry(e.index()).or_insert(0) +=
                        buf.samples.len() as u64;
                    buf.samples.clear();
                }
                continue;
            }
            let Some(last) = buf.samples.back().copied() else { continue };
            let (pos, rot) = if !buf.interp || buf.samples.len() == 1 {
                (last.1, last.2)
            } else {
                // Find the pair bracketing `target`.
                let mut a = *buf.samples.front().unwrap();
                let mut b = last;
                for w in buf.samples.iter().copied().collect::<Vec<_>>().windows(2) {
                    if w[0].0 <= target && target <= w[1].0 {
                        a = w[0];
                        b = w[1];
                        break;
                    }
                    if w[1].0 <= target {
                        a = w[1];
                        b = last;
                    }
                }
                if b.0 <= a.0 {
                    (b.1, b.2)
                } else {
                    let t = ((target.saturating_sub(a.0)) as f32 / (b.0 - a.0) as f32)
                        .clamp(0.0, 1.0);
                    let pa = DVec3::from_array(a.1);
                    let pb = DVec3::from_array(b.1);
                    let p = pa.lerp(pb, t as f64);
                    let qa = Quat::from_array(a.2);
                    let qb = Quat::from_array(b.2);
                    let q = qa.slerp(qb, t);
                    (p.to_array(), q.to_array())
                }
            };
            if let Some(tr) = world.get_mut::<Transform>(e) {
                tr.translation = DVec3::from_array(pos);
                tr.rotation = Quat::from_array(rot).normalize();
            }
            // Trim samples far behind the target so the buffer stays small.
            while buf.samples.len() > 2
                && buf.samples[1].0 < target.saturating_sub(buf.delay)
            {
                buf.samples.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floptle_core::transform::Transform;

    /// A client session with one rollback node mapped and one snapshot sample
    /// already buffered for it.
    /// A transport that says a server is waking, on demand.
    struct WakingRelay {
        progress: Option<String>,
    }
    impl Transport for WakingRelay {
        fn send(&mut self, _p: PeerId, _c: Channel, _b: &[u8]) {}
        fn poll(&mut self) -> Vec<Incoming> {
            Vec::new()
        }
        fn stats(&self, _p: PeerId) -> LinkStats {
            LinkStats::default()
        }
        fn take_join_progress(&mut self) -> Option<String> {
            self.progress.take()
        }
    }

    /// ⚠ **A waking server reads as `Starting`, not as `Refused`.**
    ///
    /// `Refused` means *this will never succeed* — that is the entire reason
    /// the state exists. A dedicated server slept to free its machine is "not
    /// yet", and answering a join to one with a refusal tells a player holding
    /// a perfectly good lobby code that their friend's game does not exist.
    #[test]
    fn a_waking_server_is_not_a_refusal() {
        let mut s = NetSession::client(
            Box::new(WakingRelay { progress: Some("about 20 seconds".into()) }),
            0,
        );
        let mut w = World::default();
        assert_eq!(*s.join_state(), JoinState::Connecting, "a fresh join is connecting");
        s.tick_client(&mut w);
        assert_eq!(
            *s.join_state(),
            JoinState::Starting("about 20 seconds".into()),
            "a waking server must not land in Connecting or Refused"
        );
    }

    /// ⚠ **A late `Starting` must not drag a settled join backwards.**
    ///
    /// The relay is a network away, so a wake notice can arrive after the
    /// server finished waking and the client already got in. A session that
    /// applied it unconditionally would put a player who is *in the game* back
    /// onto the loading screen — and the lobby screen is driven by exactly this
    /// value, so they would watch their own session disappear.
    #[test]
    fn a_late_wake_notice_does_not_unjoin_a_joined_client() {
        let mut s = NetSession::client(
            Box::new(WakingRelay { progress: Some("about 20 seconds".into()) }),
            0,
        );
        let mut w = World::default();
        s.join_state = JoinState::Joined;
        s.tick_client(&mut w);
        assert_eq!(*s.join_state(), JoinState::Joined, "a joined client was un-joined");

        // And the same for a decision that has already gone the other way: a
        // refusal is final, and a stray notice must not reopen it.
        let mut s = NetSession::client(
            Box::new(WakingRelay { progress: Some("about 20 seconds".into()) }),
            0,
        );
        s.join_state = JoinState::Refused("no lobby QK7RM".into());
        s.tick_client(&mut w);
        assert!(
            matches!(s.join_state(), JoinState::Refused(_)),
            "a refusal was reopened by a stray wake notice"
        );
    }

    /// ⚠ **A rollback session does not ship state nobody will read**.
    ///
    /// A real ten-minute match measured **234 kbps per player — 487 bytes a
    /// frame** for a game whose netcode is a handful of input bits. The cause
    /// was here: the server packed every rollback node's transform into every
    /// snapshot, and the receiving side threw all of it away, because those
    /// nodes are simulated locally on every peer.
    ///
    /// The asymmetry is what made it invisible. Nothing was wrong on the wire
    /// and nothing desynced — it just cost an order of magnitude more bandwidth
    /// than it needed to, and every capacity figure for the relay was derived
    /// from the inflated number.
    #[test]
    fn a_rollback_session_stops_sending_state_its_peers_already_simulate() {
        use floptle_core::{ReplicationMode, Transform};

        fn session_with(mode: ReplicationMode, rollback: bool) -> (NetSession, World) {
            let hub = crate::MemoryHub::new();
            let mut s = NetSession::client(Box::new(hub.connect()), 0);
            let mut w = World::default();
            let e = w.spawn();
            w.insert(e, Transform::IDENTITY);
            w.insert(e, Replicated { mode, ..Default::default() });
            s.ent_to_net.insert(e, 1);
            s.net_to_ent.insert(1, e);
            s.rollback = rollback;
            (s, w)
        }

        // The entry is there when the session is not a rollback one…
        let (mut s, w) = session_with(ReplicationMode::Rollback, false);
        let before = s.build_snapshot(&w, 1, true);
        assert!(
            matches!(&before, Some(Msg::Snapshot { entries, .. }) if !entries.is_empty()),
            "a rollback NODE outside a rollback SESSION still replicates — that is what \
             puts a late joiner in the right place before its driver takes over"
        );

        // …and gone once the match is actually running.
        let (mut s, w) = session_with(ReplicationMode::Rollback, true);
        let during = s.build_snapshot(&w, 1, true);
        let entries = match &during {
            Some(Msg::Snapshot { entries, .. }) => entries.len(),
            None => 0,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(entries, 0, "a rollback session is still shipping locally-simulated state");

        // ⚠ And an ordinary networked node is untouched. Skipping those would
        // not be a saving, it would be a desync.
        let (mut s, w) = session_with(ReplicationMode::Authority, true);
        assert!(
            matches!(s.build_snapshot(&w, 1, true), Some(Msg::Snapshot { entries, .. }) if !entries.is_empty()),
            "an authority-replicated node stopped replicating inside a rollback session"
        );
    }

    /// ⚠ **A wake that never lands becomes a refusal, not a permanent wait**.
    ///
    /// Without a deadline a joiner sits on "about 30 seconds" forever for a
    /// server that is never coming — a box that is full, a deployment that
    /// fails to start. That is the hang this state was introduced to replace,
    /// reappearing with friendlier wording, which is worse than the original
    /// because it looks like it is working.
    #[test]
    fn a_server_that_never_wakes_ends_as_refused_rather_than_waiting_forever() {
        let mut s = NetSession::client(
            Box::new(WakingRelay { progress: Some("about 30 seconds".into()) }),
            0,
        );
        let mut w = World::default();
        s.set_join_timeout(std::time::Duration::from_millis(40));
        s.tick_client(&mut w);
        assert!(matches!(s.join_state(), JoinState::Starting(_)), "it should wait first");

        std::thread::sleep(std::time::Duration::from_millis(60));
        s.tick_client(&mut w);
        match s.join_state() {
            JoinState::Refused(why) => assert!(
                why.contains("too long"),
                "a game needs to be able to say what happened, got {why:?}"
            ),
            other => panic!("a wake that never landed left the player waiting: {other:?}"),
        }
    }

    /// ⚠ **The deadline runs from the first word of a wake, not the latest.**
    ///
    /// The relay repeats `starting` on every retry — every two seconds. If each
    /// one reset the clock the timeout could never fire at all, and the guard
    /// above would pass while protecting nothing.
    #[test]
    fn a_repeated_wake_notice_does_not_push_the_deadline_back_forever() {
        struct Always;
        impl Transport for Always {
            fn send(&mut self, _p: PeerId, _c: Channel, _b: &[u8]) {}
            fn poll(&mut self) -> Vec<Incoming> {
                Vec::new()
            }
            fn stats(&self, _p: PeerId) -> LinkStats {
                LinkStats::default()
            }
            // A fresh notice every single tick, as a real relay sends.
            fn take_join_progress(&mut self) -> Option<String> {
                Some("about 30 seconds".into())
            }
        }
        let mut s = NetSession::client(Box::new(Always), 0);
        let mut w = World::default();
        s.set_join_timeout(std::time::Duration::from_millis(40));
        for _ in 0..8 {
            s.tick_client(&mut w);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        s.tick_client(&mut w);
        assert!(
            matches!(s.join_state(), JoinState::Refused(_)),
            "each notice reset the clock, so the deadline can never fire"
        );
    }

    fn client_with_fighter() -> (NetSession, World, floptle_core::Entity) {
        let hub = crate::MemoryHub::new();
        let mut s = NetSession::client(Box::new(hub.connect()), 0);
        let mut world = World::default();
        let e = world.spawn();
        world.insert(e, Transform::IDENTITY);
        world.insert(
            e,
            Replicated {
                mode: floptle_core::ReplicationMode::Rollback,
                ..Default::default()
            },
        );
        s.net_to_ent.insert(1, e);
        s.latest_server_tick = 100;
        let buf = s.interp.entry(1).or_insert_with(|| InterpBuf::new(&Replicated::default()));
        buf.delay = 0;
        // A pose from the past, ninety degrees off whatever the driver computed.
        buf.samples.push_back((100, [9.0, 9.0, 9.0], [0.0, 0.707, 0.0, 0.707]));
        (s, world, e)
    }

    /// field regression: a stale snapshot pose must not be
    /// written over a node the local driver is simulating — **even when the
    /// session's own `rollback` flag says the match is not running**.
    ///
    /// The flag and the driver are two answers to one question and they can
    /// come apart: `Msg::Scene` clears the flag, `RollbackStart` sets it, and
    /// the driver is installed a frame later from a queued signal. With the
    /// flag off, every guard was off, and the client wrote a round-trip-old
    /// rotation over its own fighter every frame. Nothing detected it: the fight
    /// was identical on both machines and the checksum does not hash rotation.
    #[test]
    fn a_driver_owned_node_is_not_moved_by_a_snapshot_even_with_the_flag_off() {
        let (mut s, mut world, e) = client_with_fighter();
        // The flag is off — the exact state the bug needs.
        assert!(!s.rollback);
        // Reproduce it first, so the test is honest about what it checks.
        s.apply_interpolation(&mut world);
        assert_eq!(
            world.get::<Transform>(e).unwrap().translation.x,
            9.0,
            "with no guard at all the stale pose lands; if it doesn't, this test proves nothing"
        );

        // The fix: the driver publishes what it owns, and that answer does not
        // depend on the flag.
        let (mut s2, mut world2, e2) = client_with_fighter();
        s2.set_locally_driven(std::collections::HashSet::from([e2.index()]));
        s2.apply_interpolation(&mut world2);
        let tr = world2.get::<Transform>(e2).unwrap();
        assert_eq!(tr.translation.x, 0.0, "the driver's node is left exactly where it was");
        assert_eq!(tr.rotation, floptle_core::math::Quat::IDENTITY, "…rotation included");
    }

    /// The samples buffered before the driver arrived are dropped, not merely
    /// skipped. `apply_interpolation` keeps applying the newest sample it
    /// holds whether or not new ones arrive, so a guard that only refuses to
    /// buffer more would still be re-applying the last stale one forever.
    #[test]
    fn publishing_the_driven_set_clears_what_was_already_buffered() {
        let (mut s, _world, e) = client_with_fighter();
        assert_eq!(s.interp[&1].samples.len(), 1);
        s.set_locally_driven(std::collections::HashSet::from([e.index()]));
        assert!(s.interp[&1].samples.is_empty());
    }

    /// A sample that gets past the ingest guard is reported, not silently
    /// dropped. It fires on the machine
    /// that has the problem, while it has it, naming the node.
    #[test]
    fn a_snapshot_that_slips_past_the_guard_is_reported_once() {
        let (mut s, mut world, e) = client_with_fighter();
        // The driver owns it, but a sample arrived anyway (which is what
        // happens when the two answers disagree for a frame).
        s.locally_driven.insert(e.index());
        s.apply_interpolation(&mut world);
        let drops = s.take_driven_snapshot_drops();
        assert_eq!(drops, vec![(e.index(), 1)]);
        // Drained, and nothing new arrives, so it does not repeat.
        s.apply_interpolation(&mut world);
        assert!(s.take_driven_snapshot_drops().is_empty());
    }

    /// The ordinary case is untouched: a node no driver owns still interpolates.
    #[test]
    fn an_ordinary_synced_node_still_interpolates() {
        let (mut s, mut world, e) = client_with_fighter();
        if let Some(r) = world.get_mut::<Replicated>(e) {
            r.mode = floptle_core::ReplicationMode::Authority;
        }
        s.rollback = true;
        s.apply_interpolation(&mut world);
        assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 9.0);
    }
}
