//! In-editor multiplayer: drives `floptle-net` sessions from the play loop and
//! provides the **"Host & Join locally"** test harness (`docs/multiplayer.md`
//! §12/§13.3) — the play world hosts, a hidden ghost world joins over an
//! in-process [`floptle_net::MemoryHub`] with latency/loss sliders, and cyan
//! ghost gizmos show exactly what a remote client would see (interp delay,
//! loss stutter, the works) without a second editor instance.

use std::collections::HashMap;

use floptle_core::transform::Transform;
use floptle_core::{Entity, ReplicationMode, World};
use floptle_net::{NetEvent, NetSession, PredictedState, RpcTarget};
use floptle_physics::BodySnapshot;
use floptle_script::{NetCmd, NetRoleState, NetState};

use crate::{anim, Editor};

/// Line of sight against the level, for interest management
/// (`net.host{ interestOcclusion = "Level" }`).
///
/// The ray stops a hair short of the target: a node standing on the floor, or
/// with a collider of its own, would otherwise be blocked by the very surface
/// it is sitting on and never be relevant to anybody.
struct LevelSight<'a> {
    sim: &'a floptle_physics::Sim,
    /// The layer bit walls are on. Only that layer blocks — a trigger volume, a
    /// water surface and another player's capsule are all "in the way" and none
    /// of them is a wall.
    mask: u32,
}

/// How far short of the target the sight ray stops, metres.
const SIGHT_EPSILON: f32 = 0.35;

impl floptle_net::Occluder for LevelSight<'_> {
    fn blocked(&self, from: [f64; 3], to: [f64; 3]) -> bool {
        let a = floptle_core::math::DVec3::from_array(from);
        let b = floptle_core::math::DVec3::from_array(to);
        let d = b - a;
        let len = d.length();
        if len <= SIGHT_EPSILON as f64 {
            return false; // close enough to be touching: never hide it
        }
        let dir = (d / len).as_vec3();
        self.sim
            .raycast_masked(a, dir, len as f32 - SIGHT_EPSILON, self.mask)
            .is_some()
    }
}

/// The rewound world for a stamped combat intent (`docs/multiplayer.md`
/// §7): every networked node's pose (+ its scripts' `synced` vars) at the
/// tick the sender perceived — their stamp minus each node's interp delay,
/// clamped to the rewind window. Poses only exist for transform-synced nodes;
/// synced vars rewind for every networked node.
fn build_rewind_scope(
    world: &World,
    session: &NetSession,
    history: &floptle_net::LagHistory,
    now: u64,
    sender: u64,
    stamp: u64,
) -> floptle_script::RewindScope {
    let mut poses = Vec::new();
    let mut synced = Vec::new();
    for (nid, e) in session.net_entities() {
        let Some(rep) = world.get::<floptle_core::Replicated>(e) else { continue };
        let target =
            floptle_net::LagHistory::clamp_rewind(now, stamp.saturating_sub(rep.interp_delay as u64));
        let Some(h) = history.state_at(nid, target) else { continue };
        if rep.transform {
            poses.push((e.index(), h.pos));
        }
        for (kind, vars) in &h.synced {
            synced.push((e.index(), kind.clone(), vars.clone()));
        }
    }
    floptle_script::RewindScope { peer: sender, poses, synced }
}

/// The hidden authoritative server behind "Test as remote player": a full
/// second simulation (world + physics + its own Lua host) consuming the play
/// world's replayed inputs, exactly like a dedicated server would
/// (`docs/multiplayer.md` §6/§12 2c).
pub(crate) struct HiddenServer {
    pub session: NetSession,
    pub world: World,
    pub sim: floptle_physics::Sim,
    pub host: floptle_script::ScriptHost,
    /// The play-world client's peer id on this server.
    pub peer: floptle_net::PeerId,
    /// The next server tick to simulate. The server chases a target of
    /// `client_tick − (latency + 1)` computed live from the slider: raising
    /// latency makes it pause while the input pipeline refills; lowering makes
    /// it catch up — so inputs labeled T always arrive before the server
    /// simulates tick T, and mid-session slider drags don't cause repeat-last
    /// mispredictions (= jitter) on the owner. 0 = not yet started.
    pub next_tick: u64,
    /// Lag-compensation history (`docs/multiplayer.md` §7): the last ~600 ms
    /// of authoritative poses + synced vars, per networked node — what
    /// `net.rewind` re-poses combat queries to.
    pub history: floptle_net::LagHistory,
    /// The server's own animator runtimes: server scripts' `anim:play(...)`
    /// drives real controllers here (state machines + scene-binding transform
    /// writes + gameplay events — hit windows are server-authoritative), and
    /// their (state, time) per layer is what replicates to clients.
    pub anim: crate::anim::AnimSystem,
}

/// Why a second session is refused, or `None` when there is nothing to refuse.
///
/// Split out from [`Editor::refuse_second_session`] so the decision can be
/// asserted without standing up a session: the failure this exists to fix was a
/// Silent one, and a message that stopped being produced would leave no trace
/// in any other test.
pub(crate) fn second_session_reason(hosting: bool, is_client: bool) -> Option<&'static str> {
    if hosting {
        Some(
            "this peer is already HOSTING — something called net.host first (a scene that \
             opens straight into a lobby usually has). Call net.leave() to end it",
        )
    } else if is_client {
        Some("this peer is already a CLIENT in a session — call net.leave() first")
    } else {
        None
    }
}

/// What a joiner is told when no Predicted node is theirs at the Welcome.
///
/// A scene with no authored slot is a game that spawns avatars, and one round
/// trip of spectating is its normal state — so that reads as information. A
/// scene that has slots and none for this peer is the tutorial's one-`Player`
/// platformer with a friend in it, and that is a warning: nothing else will
/// ever say the friend has nothing to control.
pub(crate) fn spectating_notice(any_slot: bool) -> (floptle_script::LogLevel, &'static str) {
    if any_slot {
        (
            floptle_script::LogLevel::Warn,
            "no Predicted node is yours — spectating. The scene's Predicted slots are taken \
             (node #1 = host, #2+ = joiners in arrival order): add a slot per player, or spawn \
             an avatar per joiner (net.spawn in a playerJoined handler)",
        )
    } else {
        (
            floptle_script::LogLevel::Debug,
            "no Predicted node is yours yet — spectating until the game spawns one \
             (net.spawn with owner = peer in a playerJoined handler)",
        )
    }
}

/// `cloud`, `cloud:us-east`: a relay field that names Floptle Cloud rather
/// than a host. Empty means the same — the managed service is the default.
pub(crate) fn is_cloud_relay(field: &str) -> bool {
    let f = field.trim();
    f.is_empty() || f == "cloud" || f.starts_with("cloud:")
}

/// The address the 🌐 panel's "Join by code" sends for what its two fields
/// hold. A managed code is routed by its first letter (`cloud://CODE`), so a
/// second region works the day it opens; a `host:port` in the relay field
/// is somebody's own `floptle-relay` and the code goes through it.
pub(crate) fn lobby_join_target(relay_field: &str, code: &str) -> String {
    let code = code.trim();
    if is_cloud_relay(relay_field) {
        format!("cloud://{code}")
    } else {
        format!("relay://{}/{code}", relay_field.trim())
    }
}

/// The address half of `net.join`, with the scheme off if it was spelled.
///
/// **`quic://host:port` and `host:port`, because both are spelled in public.**
/// `net.join` takes the URL form and strips the scheme before it gets here;
/// `floptle run --join` hands its argument straight in, and the help text and
/// every error message use the URL form. So a person who copied the spelling out
/// of the help got `quic://quic://127.0.0.1:30040` and a DNS failure naming a
/// hostname they never typed. Accepting both here is what makes the two callers
/// agree, rather than each caller remembering.
pub(crate) fn quic_addr(addr: &str) -> &str {
    addr.strip_prefix("quic://").unwrap_or(addr)
}


impl Editor {
    /// Once per gameplay tick, after physics (`docs/multiplayer.md` §9):
    /// drain Lua session commands, advance the hub clock, run the server and
    /// ghost-client sessions, and dispatch received RPCs/events into scripts.
    pub(crate) fn net_tick(&mut self, tick: u64) {
        self.voice_tick();
        self.net_relay_notices();
        self.net_identity_server_tick();
        if let Some(s) = self.net_server.as_mut() {
            let said = s.take_notices();
            if let Some(last) = said.last() {
                // Kept for `net.notice()` so a game can put it on its own lobby
                // screen, where the players who cannot get in are looking.
                self.net_notice = Some(last.clone());
            }
            // A dedicated server's journal is its only log, and the Console
            // mirrors only warnings there: who joined, who was refused and
            // what the relay said are the lines an operator needs.
            let level =
                if self.dedicated { floptle_script::LogLevel::Warn } else { floptle_script::LogLevel::Debug };
            for line in said.into_iter().chain(s.take_join_log()) {
                self.console.push(level, line, None);
            }
        }
        self.apply_net_commands();
        if let Some(hub) = &self.net_hub {
            hub.set_conditions(self.net_latency_ticks, self.net_loss);
            hub.set_now(tick);
        }
        // --- "Test as remote player" (2c): client prediction + hidden server ---
        if self.net_play_client.is_some() {
            self.net_identity_client_tick();
            self.net_client_tick(tick);
            self.net_hidden_tick(tick);
            return; // this mode owns the state mirror; 2b paths don't apply
        }
        // --- server: synced collection → tick → dispatch received RPC/events ---
        let (rpcs, events) = self.net_server_tick(tick);
        self.net_dispatch(tick, rpcs, events);
        self.net_ghost_tick();
        self.net_mirror_server_state();
    }

    /// What the relay had to say to the developer, and the lobby code it
    /// minted — followed from the transport each tick.
    fn net_relay_notices(&mut self) {
        // **What the relay had to say to the developer**.
        // A managed relay runs on somebody else's machine, so "your game
        // filled up, here is where to raise the ceiling" reaches the operator's
        // journal there and nobody here unless it is carried back. Drained
        // before anything else so a message about this tick's refusals is on
        // the console in the same frame.
        //
        // The `print()` level, not a warning: nothing is broken,
        // nobody was disconnected, and a game filling up is the best news a
        // developer gets all week. A warning icon would say the opposite of
        // what the sentence says.
        // The lobby code is the relay's fact, not ours, so it is followed from
        // the transport each tick, which reports `None` whenever there is no
        // live lobby. Latched at host time, a relay restart would leave every
        // server advertising six characters that refuse everybody who types
        // them.
        if self.net_relay_hosting.is_some()
            && let Some(s) = self.net_server.as_ref()
        {
            let now = s.lobby_code();
            if now != self.net_lobby_code {
                let addr = self.net_relay_hosting.clone().unwrap_or_default();
                match (&self.net_lobby_code, &now) {
                    // Gone: say it as a warning, because unlike a game filling
                    // up this one is broken — nobody can join until it is back.
                    (Some(_), None) => self.console.push(
                        floptle_script::LogLevel::Warn,
                        format!(
                            "the relay at {addr} is unreachable — the lobby code is not valid \
                             and nobody can join until it is back. Reconnecting."
                        ),
                        None,
                    ),
                    // Back, with a new code: the relay lost every lobby, so the
                    // old six characters are gone for good and anybody who was
                    // told them needs the new ones.
                    (None, Some(c)) => self.console.push(
                        // The  level: this one is good news, and a
                        // warning icon beside "you are back" says the opposite.
                        floptle_script::LogLevel::Debug,
                        format!("back on the relay at {addr} — LOBBY CODE {c}"),
                        None,
                    ),
                    _ => {}
                }
                self.net_lobby_code = now;
            }
        }
    }

    /// The `net.*` commands scripts queued this frame: host, join, leave,
    /// RPCs, spawns, kicks, relevance and ownership.
    fn apply_net_commands(&mut self) {
        for cmd in self.script_host.take_net_commands() {
            match cmd {
                NetCmd::Host {
                    relay,
                    port,
                    interest,
                    interest_budget,
                    interest_occlusion,
                    input_delay,
                    require_identity,
                    require_verified,
                    address,
                    allow: allow_ids,
                    deny: deny_ids,
                    max_players,
                    listed,
                } => {
                    // What a listing says the session takes. Kept for a later
                    // `net.setListing`, which carries only what the game knows.
                    self.net_listing_max = max_players;
                    // A new session starts unlisted, whatever the last one was
                    // told.
                    self.net_listing_refused = None;
                    // Recorded before the session comes up: `net_rollback_host_setup`
                    // runs inside the host call and reads it.
                    self.net_input_delay = input_delay;
                    self.net_ident.address = address.map(|a| a.trim().trim_start_matches("quic://").to_string());
                    self.net_ident.required = require_verified;
                    match (relay, port) {
                        (Some(addr), _) => self.net_host_relay_addr(&addr),
                        (None, Some(p)) => self.net_host_quic(p),
                        (None, None) => self.net_start_hosting(),
                    }
                    // Applied after the session exists, so it reaches whichever
                    // of the three transports actually came up — and only when
                    // the game asked for it (`net.host{ interest = <metres> }`).
                    if let Some(radius) = interest
                        && let Some(s) = self.net_server.as_mut()
                    {
                        let d = floptle_net::InterestConfig::default();
                        s.set_interest(floptle_net::InterestConfig {
                            enabled: true,
                            radius,
                            occlusion: interest_occlusion.is_some(),
                            budget_bytes_per_sec: interest_budget
                                .unwrap_or(d.budget_bytes_per_sec),
                            ..d
                        });
                        self.console.push(
                            floptle_script::LogLevel::Debug,
                            format!(
                                "🌐 interest management ON — {radius:.0} m radius, \
                                 {} KB/s per client. Clients hear about their neighbourhood \
                                 only; flag global objects \"always relevant\" on their \
                                 Networked component.",
                                interest_budget.unwrap_or(d.budget_bytes_per_sec) / 1024,
                            ),
                            None,
                        );
                    }
                    // Who this server will have. Applied after the session
                    // exists, like interest, so it reaches whichever transport
                    // came up.
                    if let Some(s) = self.net_server.as_mut() {
                        let policy = floptle_net::JoinPolicy {
                            require_identity,
                            require_verified,
                            allow: allow_ids.iter().cloned().collect(),
                            deny: deny_ids.iter().cloned().collect(),
                        };
                        let unproven_ids_count = policy.is_active() && !require_verified;
                        s.set_join_policy(policy);
                        if unproven_ids_count {
                            self.console.push(
                                floptle_script::LogLevel::Warn,
                                "🌐 a join policy is in force without requireVerified, so an \
                                 account claim counts whether or not fopull.com proved it. \
                                 allow/deny lists then keep out the careless, not the \
                                 determined: add requireVerified = true to net.host{} to \
                                 accept only proven accounts."
                                    .into(),
                                None,
                            );
                        }
                        if require_verified && port.is_some() && self.net_ident.address.is_none() {
                            self.console.push(
                                floptle_script::LogLevel::Warn,
                                "🌐 requireVerified on a direct host needs address = \"host:port\" \
                                 (the address players join), or no join token can name this \
                                 server and every player is refused."
                                    .into(),
                                None,
                            );
                        }
                    }
                    // Listed once the session is up, on whichever transport
                    // came up — a direct or LAN host is told why it cannot be.
                    if let Some(l) = listed {
                        self.net_set_listing(Some(l));
                    }
                    self.net_occlusion_layer = interest_occlusion.clone();
                    if let Some(layer) = &interest_occlusion {
                        // `None` = no sim to ask yet, which is not the same as
                        // "no such layer". Warning about an unknown layer on the
                        // strength of a question nobody answered sends someone
                        // to Project Settings to look for a layer that is
                        // already there.
                        let known = self.sim.as_ref().map(|s| s.layers().index_of(layer).is_some());
                        let (level, line) = if interest.is_none() {
                            (
                                floptle_script::LogLevel::Warn,
                                format!(
                                    "net.host{{ interestOcclusion = \"{layer}\" }} without \
                                     `interest` does nothing — line of sight narrows the \
                                     radius, it does not replace it. Add `interest = <metres>`."
                                ),
                            )
                        } else if known == Some(false) {
                            (
                                floptle_script::LogLevel::Warn,
                                format!(
                                    "net.host{{ interestOcclusion = \"{layer}\" }}: no layer \
                                     named that in this project, so NOTHING blocks sight and \
                                     every client is told about its whole radius. Add the \
                                     layer in Project Settings, or name the one your walls \
                                     are on."
                                ),
                            )
                        } else {
                            (
                                floptle_script::LogLevel::Debug,
                                format!(
                                    "🌐 line-of-sight interest ON — a client is told about a \
                                     node only when nothing on \"{layer}\" stands between \
                                     them. This is a security boundary, not a bandwidth one: \
                                     a radius alone still hands a modified client every \
                                     position inside it."
                                ),
                            )
                        };
                        self.console.push(level, line, None);
                    }
                }
                NetCmd::SetListing { listing } => self.net_set_listing(listing),
                NetCmd::SetInputDelay { ticks } => {
                    let n = ticks.min(floptle_net::MAX_DELAY);
                    self.net_input_delay = Some(n);
                    // Deliberately not applied to a match in flight: the delay
                    // is fixed for a session because changing it changes how
                    // the game feels while you are playing it. It takes effect
                    // at the next `RollbackStart`, which is the roster
                    // re-announce a rematch already does.
                    self.console.push(
                        floptle_script::LogLevel::Debug,
                        format!(
                            "⚔ input delay set to {n} tick(s) ({:.0} ms) — takes effect at the \
                             next match, not this one",
                            f32::from(n) * 1000.0 / 60.0
                        ),
                        None,
                    );
                    if ticks > floptle_net::MAX_DELAY {
                        self.console.push(
                            floptle_script::LogLevel::Warn,
                            format!(
                                "net.setInputDelay({ticks}) clamped to {} — the state ring only \
                                 holds so many ticks, and a delay past it could not be rolled \
                                 back to",
                                floptle_net::MAX_DELAY
                            ),
                            None,
                        );
                    }
                }
                NetCmd::Join { addr, timeout_s } => self.net_join_addr(&addr, timeout_s),
                NetCmd::Leave => self.net_stop("left the session"),
                NetCmd::Rpc { name, args, to, with_input } => {
                    if let Some(s) = self.net_server.as_mut() {
                        let target = to.map(RpcTarget::Peer).unwrap_or(RpcTarget::All);
                        if let Err(e) = s.send_rpc(&name, args, target) {
                            self.console.push(floptle_script::LogLevel::Warn, e, None);
                        }
                    } else if let Some(c) = self.net_play_client.as_mut() {
                        // On a client, rpcs are intents for the server;
                        // `{withInput = true}` stamps the perceived tick for
                        // lag compensation (§7).
                        if let Err(e) = c.send_rpc_stamped(&name, args, RpcTarget::Server, with_input)
                        {
                            self.console.push(floptle_script::LogLevel::Warn, e, None);
                        }
                    }
                }
                NetCmd::Send { name, data, to } => {
                    let r = if let Some(s) = self.net_server.as_mut() {
                        s.send_data(&name, data, to.map(RpcTarget::Peer).unwrap_or(RpcTarget::All))
                    } else if let Some(c) = self.net_play_client.as_mut() {
                        c.send_data(&name, data, RpcTarget::Server)
                    } else {
                        Ok(())
                    };
                    if let Err(e) = r {
                        self.console.push(floptle_script::LogLevel::Warn, e, None);
                    }
                }
                NetCmd::Spawn { path, pos, owner } => self.net_spawn_path(&path, pos, owner),
                NetCmd::Despawn { eid } => {
                    if self.net_server.is_some() {
                        let ent = self
                            .world
                            .entity_with::<Transform>(eid);
                        if let (Some(s), Some(e)) = (self.net_server.as_mut(), ent) {
                            s.despawn(&mut self.world, e);
                            if let Some(sim) = self.sim.as_mut() {
                                sim.remove_body(eid);
                            }
                            let n = self.net_remote_predicted.len();
                            self.net_remote_predicted.retain(|(re, _)| *re != e);
                            if self.net_remote_predicted.len() != n {
                                self.net_apply_host_filters();
                            }
                        }
                    }
                }
                NetCmd::Kick { peer, reason } => {
                    let known = self
                        .net_server
                        .as_mut()
                        .map(|s| s.kick(peer, &reason))
                        .unwrap_or(false);
                    if !known {
                        self.console.push(
                            floptle_script::LogLevel::Warn,
                            format!("net.kick({peer}): no such peer in this session"),
                            None,
                        );
                    }
                }
                NetCmd::SetRelevant { eid, peer, relevant } => {
                    let ent = self.world.entity_with::<Transform>(eid);
                    if let (Some(s), Some(e)) = (self.net_server.as_mut(), ent)
                        && !s.set_relevant(e, peer, relevant)
                    {
                        self.console.push(
                            floptle_script::LogLevel::Warn,
                            "net.setRelevant: that node is not replicated, so there is \
                             nothing to withhold — give it a Networked component"
                                .into(),
                            None,
                        );
                    }
                }
                NetCmd::SetOwner { eid, owner } => {
                    let ent = self.world.entity_with::<Transform>(eid);
                    if let (Some(s), Some(e)) = (self.net_server.as_mut(), ent) {
                        if !s.set_owner(&mut self.world, e, owner) {
                            self.console.push(
                                floptle_script::LogLevel::Warn,
                                "net.setOwner: that node is not replicated — give it a \
                                 Networked component, or spawn it with net.spawn"
                                    .into(),
                                None,
                            );
                            continue;
                        }
                        // Whoever drives it changed: a Predicted node handed to
                        // a peer runs on their replayed input from now on, and
                        // one released stops being replayed at all.
                        self.net_remote_predicted.retain(|(re, _)| *re != e);
                        if let Some(rep) = self.world.get::<floptle_core::Replicated>(e)
                            && rep.mode == ReplicationMode::Predicted
                            && let Some(p) = owner
                        {
                            self.net_remote_predicted.push((e, p));
                        }
                        self.net_apply_host_filters();
                    }
                }
            }
        }
    }

    /// The host side of a tick: collect synced state, tick the session, and
    /// return the RPCs and events that arrived.
    fn net_server_tick(&mut self, tick: u64) -> (Vec<floptle_net::ReceivedRpc>, Vec<floptle_net::NetEvent>) {
        let hosting = self.net_server.is_some();
        let (rpcs, events) = if hosting {
            // exact post-tick poses first: the frame-end writeback renders
            // partway into a tick (alpha < 1), so the Transforms still hold
            // last frame's render pose — 1–2 ticks stale. Snapshots and the
            // lag-comp history read Transforms; shipping the stale pose makes
            // every moving owner mispredict by ~a tick of motion and scoot at
            // the snapshot cadence. The hidden-server harness always did this
            // (writeback at alpha 1.0) — the real host must too. The frame's
            // later interpolated writeback re-smooths what's rendered here.
            if let Some(sim) = self.sim.as_ref() {
                sim.writeback_interpolated(&mut self.world, 1.0);
            }
            let raw = self.script_host.collect_synced();
            let ents: HashMap<u32, Entity> =
                self.world.query::<Transform>().map(|(e, _)| (e.index(), e)).collect();
            // Record this tick into the lag-comp history (post-physics poses +
            // the synced values just collected) — what net.rewind rewinds to.
            if let Some(s) = self.net_server.as_ref() {
                let mut hist: Vec<(u64, floptle_net::HistEntry)> = Vec::new();
                for (nid, e) in s.net_entities() {
                    let Some(tr) = self.world.get::<Transform>(e) else { continue };
                    let synced = raw
                        .iter()
                        .filter(|(eid, _, _)| *eid == e.index())
                        .map(|(_, kind, vars)| (kind.clone(), vars.clone()))
                        .collect();
                    hist.push((
                        nid,
                        floptle_net::HistEntry {
                            pos: [tr.translation.x, tr.translation.y, tr.translation.z],
                            synced,
                        },
                    ));
                }
                self.net_history.record(tick, hist);
            }
            let synced = raw
                .into_iter()
                .filter_map(|(eid, kind, vars)| ents.get(&eid).map(|e| (*e, kind, vars)))
                .collect();
            // Live body states ride the snapshots (velocity + grounded) — a
            // predicted node's owner reconciles against them; without this,
            // every correction restores zero velocity + airborne (dead jumps,
            // ground-sticking stutter).
            let bstates: floptle_net::BodyStates = self
                .sim
                .as_ref()
                .map(|sim| {
                    sim.body_states()
                        .map(|r| (r.entity, r.vel.to_array(), r.grounded))
                        .collect()
                })
                .unwrap_or_default();
            // Networked animators: the host's play loop already advanced every
            // controller — ship each one's (state, time, weight) per layer for
            // snapshot diffing (transitions cost bytes; steady loops cost none).
            let anims = anim::collect_net_states(&self.world, &self.mesh_registry, &self.anim);
            // Line-of-sight interest, when the game asked for it: the mask is
            // resolved once per tick rather than once per ray, and an unknown
            // layer name resolves to nothing — which blocks nothing, so the
            // session degrades to plain radius interest instead of going dark.
            // (`net.host` already said so in the Console when it came up.)
            let sight = self.net_occlusion_layer.as_ref().and_then(|name| {
                let sim = self.sim.as_ref()?;
                let bit = sim.layers().index_of(name)?;
                Some(LevelSight { sim, mask: 1u32 << bit })
            });
            if let Some(s) = self.net_server.as_mut() {
                s.update_synced(synced);
                s.update_body_states(bstates);
                s.update_anim_states(anims);
                match &sight {
                    Some(o) => s.tick_server_seen(&self.world, tick, o),
                    None => s.tick_server(&self.world, tick),
                }
                (s.take_rpcs(), s.take_events())
            } else {
                (Vec::new(), Vec::new())
            }
        } else {
            (Vec::new(), Vec::new())
        };
        (rpcs, events)
    }

    /// Dispatch received RPCs and events to the scripts, with the colliders
    /// lent so their handlers can raycast.
    fn net_dispatch(&mut self, tick: u64, rpcs: Vec<floptle_net::ReceivedRpc>, events: Vec<floptle_net::NetEvent>) {
        if !rpcs.is_empty() || !events.is_empty() {
            // Lend colliders + hulls so onRpc / net.on handlers can raycast
            // (physics already stepped this tick; reclaimed right after).
            if let Some(sim) = self.sim.as_mut() {
                self.script_host
                    .set_colliders(std::mem::take(&mut sim.world.colliders), sim.world.origin);
            }
            if let Some(sim) = self.sim.as_ref() {
                self.script_host.set_hulls(sim.body_hulls(&self.world));
            }
            for r in rpcs {
                // A stamped intent gets the lag-comp rewind scope (§7).
                let scope = match (r.tick, self.net_server.as_ref()) {
                    (Some(stamp), Some(s)) => Some(build_rewind_scope(
                        &self.world,
                        s,
                        &self.net_history,
                        tick,
                        r.sender,
                        stamp,
                    )),
                    _ => None,
                };
                self.script_host.set_rewind(scope);
                match &r.data {
                    Some(data) => self.script_host.dispatch_data(&mut self.world, &r.name, data, r.sender),
                    None => self.script_host.dispatch_rpc(&mut self.world, &r.name, &r.args, r.sender),
                }
                self.script_host.set_rewind(None);
            }
            for ev in events {
                match ev {
                    NetEvent::PeerJoined(p) => {
                        // **A dedicated server hands out a slot here.** Nobody
                        // is at this keyboard, so the authored slots start
                        // unowned; the first one nobody has taken goes to this
                        // peer before `playerJoined` runs, because a script
                        // that asks what the joiner drives must not be answered
                        // "nothing". A game that assigns its own (net.setOwner,
                        // net.spawn{owner=…}) has already claimed one, and this
                        // leaves it alone.
                        if self.dedicated {
                            let claimed = match self.net_server.as_mut() {
                                Some(s) => {
                                    crate::dedicated::claim_free_slot(s, &mut self.world, p)
                                }
                                None => None,
                            };
                            if let Some(name) = claimed {
                                self.console.push(
                                    floptle_script::LogLevel::Debug,
                                    format!(
                                        "🎮 peer {p} drives authored player slot \"{name}\""
                                    ),
                                    None,
                                );
                                self.net_refresh_remote_predicted();
                            }
                        }
                        // A new roster means a new match clock: the session has
                        // already re-announced `RollbackStart`, so the host
                        // restarts its own driver on the same roster.
                        self.net_rollback_resync();
                        self.script_host.fire_net_event(&mut self.world, "playerJoined", Some(p), None)
                    }
                    NetEvent::PeerLeft(p, why) => {
                        // Their voice goes with them, before anything else —
                        // a stream left playing is a stream that never ends.
                        self.voice_drop_peer(p);
                        // Their avatar leaves with them: every runtime spawn
                        // that peer owned despawns everywhere, automatically.
                        let owned = self
                            .net_server
                            .as_ref()
                            .map(|s| s.owned_runtime_spawns(p))
                            .unwrap_or_default();
                        let cleaned = !owned.is_empty();
                        for e in owned {
                            if let Some(s) = self.net_server.as_mut() {
                                s.despawn(&mut self.world, e);
                            }
                            if let Some(sim) = self.sim.as_mut() {
                                sim.remove_body(e.index());
                            }
                            self.net_remote_predicted.retain(|(re, _)| *re != e);
                        }
                        if cleaned {
                            self.net_apply_host_filters();
                        }
                        // The other half of the same rule, and it is
                        // not the same half. A rig the game spawned FOR a player
                        // belongs to that player and left with them, just above.
                        // An authored slot belongs to the scene: it stays in the
                        // world and becomes free, so the next joiner can have it
                        // instead of the lobby shrinking by one every time
                        // somebody's wifi drops.
                        if self.dedicated {
                            if let Some(s) = self.net_server.as_mut() {
                                crate::dedicated::release_slots(s, &mut self.world, p);
                            }
                            self.net_refresh_remote_predicted();
                        }
                        self.net_rollback_resync();
                        self.script_host.fire_net_event(&mut self.world, "playerLeft", Some(p), why.as_deref())
                    }
                    _ => {}
                }
            }
            if let Some(sim) = self.sim.as_mut() {
                sim.world.colliders = self.script_host.take_colliders();
            }
        }
    }

    /// The ghost client: apply snapshots into its hidden world and follow
    /// scene switches like a remote client would.
    fn net_ghost_tick(&mut self) {
        // --- ghost client: apply snapshots into its hidden world ---
        if let Some((c, cw)) = self.net_client.as_mut() {
            c.tick_client(cw);
            // The ghost world runs no scripts (it's a replication viewer) —
            // drain its inboxes so they don't grow.
            let _ = c.take_rpcs();
            let _ = c.take_events();
            let _ = c.take_synced();
            let _ = c.take_anim_updates();
        }
        // The ghost follows scene switches exactly like a remote client:
        // reload the scene from disk into its hidden world, rebind NetIds.
        let ghost_switch = self.net_client.as_mut().and_then(|(c, _)| c.take_scene_switch());
        if let Some(scene) = ghost_switch {
            let loaded = self
                .resolve_scene_request(&scene)
                .and_then(|p| floptle_scene::load(&p).ok());
            match (loaded, self.net_client.as_mut()) {
                (Some(doc), Some((c, cw))) => {
                    *cw = World::default();
                    floptle_scene::spawn_into(&doc, cw);
                    c.rebind_scene(cw);
                }
                _ => {
                    self.net_client = None;
                    self.console.push(
                        floptle_script::LogLevel::Warn,
                        format!("ghost client left — it couldn't load \"{scene}\""),
                        None,
                    );
                }
            }
        }
    }

    /// Mirror the server session's state into Lua — `net.role()`, `net.peers()`,
    /// `net.ping()`, `net.isMine()`, the lobby code.
    ///
    /// **Called when the session comes up as well as at the end of every tick**,
    /// and the first of those is not tidiness. A peer can be on the roster
    /// before the host's first tick ends — an in-process client, a LAN join, a
    /// relay reconnect — and `playerJoined` fires from inside that tick, ahead
    /// of the mirror at the bottom of it. `net.role()` still said `offline`
    /// there, so every server-only call the handler made (`net.spawn`,
    /// `net.kick`, `net.setOwner`, `net.setRelevant`) was refused with "only
    /// the server does this — ignored". The first player to join a session got
    /// no avatar and no moderation; the second onwards were fine, which is
    /// exactly the shape that reads as a flaky network rather than a bug.
    pub(crate) fn net_mirror_server_state(&mut self) {
        let state = if let Some(s) = &self.net_server {
            let identities = Self::mirror_identities(s);
            NetState {
                role: NetRoleState::Server,
                // The one session fact a game cannot infer: is anybody here.
                dedicated: self.dedicated,
                notice: self.net_notice.clone(),
                peers: s.peers().to_vec(),
                rtt_ms: s.peers().first().map(|&p| s.stats(p).rtt_ms).unwrap_or(0.0),
                my_peer: None,
                // A host is not joining anything — but a relay host can stop
                // being reachable while it carries on simulating perfectly, and
                // a lobby screen that reads "joined" through a relay outage is
                // lying to the person staring at it.
                join_state: match (&self.net_relay_hosting, &self.net_lobby_code) {
                    (Some(_), None) => "reconnecting",
                    _ => "joined",
                },
                join_error: match (&self.net_relay_hosting, &self.net_lobby_code) {
                    (Some(addr), None) => Some(format!(
                        "the relay at {addr} is unreachable — nobody can join until it is back"
                    )),
                    _ => None,
                },
                // The relay's answer, so a game can put the code on its own
                // lobby screen instead of sending players to the 🌐 panel.
                lobby_code: self.net_lobby_code.clone(),
                identities,
                receiving: Self::mirror_receiving(s),
                // Followed from the transport, like the lobby code: the relay
                // decides, and says so later.
                listing: match &self.net_listing_refused {
                    Some(_) => "refused",
                    None => s.listing_status().as_str(),
                },
                listing_error: self
                    .net_listing_refused
                    .clone()
                    .or_else(|| s.listing_status().why().map(str::to_string)),
            }
        } else {
            // No session, so nothing to list — but a game that asked is told
            // why, rather than reading "none" as though it never had.
            NetState {
                listing: if self.net_listing_refused.is_some() { "refused" } else { "none" },
                listing_error: self.net_listing_refused.clone(),
                ..NetState::default()
            }
        };
        let owners = if self.net_server.is_some() {
            Self::collect_net_owners(&self.world)
        } else {
            HashMap::new()
        };
        self.script_host.set_net_owners(owners);
        self.script_host.set_net_state(state);
    }

    /// `net.setListing` and `net.host{ listed }`: put this session in the
    /// directory, or take it out.
    ///
    /// A host whose transport cannot be listed — a direct or LAN host, the
    /// in-editor harness, or no session at all — is told why through
    /// `net.listing()`, rather than left reading "pending" for ever.
    pub(crate) fn net_set_listing(&mut self, listing: Option<floptle_net::Listing>) {
        let listing = listing.map(|mut l| {
            // `net.host`'s own default when nothing set it, as on a dedicated
            // server started without --max-players.
            let max = if self.net_listing_max == 0 { 16 } else { self.net_listing_max };
            l.max = max.clamp(1, floptle_net::MAX_LISTED_PLAYERS);
            l
        });
        self.net_listing_refused = None;
        let res = match self.net_server.as_mut() {
            Some(s) => s.set_listing(listing.clone()),
            #[cfg(target_arch = "wasm32")]
            None => Err("a browser build cannot host, so it has no session to list; it finds and joins \
                         sessions with net.findSessions"
                .into()),
            #[cfg(not(target_arch = "wasm32"))]
            None => Err("there is no session to list — call net.host{ relay = \"cloud\" } first".into()),
        };
        if let Err(why) = res {
            // Withdrawing what was never listed is not worth a refusal.
            if listing.is_some() {
                self.console.push(floptle_script::LogLevel::Warn, format!("net.setListing: {why}"), None);
                self.net_listing_refused = Some(why);
            }
        }
        self.net_mirror_server_state();
    }

    /// `net.host{ relay = … }` and the 🌐 panel's host button, one door.
    ///
    /// `relay = "cloud"` is not an address, it is an ask: put me on Floptle
    /// Cloud's nearest managed relay. Resolved here rather than in the
    /// transport so the Console carries the reason when it cannot be.
    pub(crate) fn net_host_relay_addr(&mut self, addr: &str) {
        if is_cloud_relay(addr) {
            // A missing game key is answered here, before a packet leaves. A
            // managed relay refuses a keyless host with good words, but only
            // if it can be reached — on a plane, behind a firewall, or in a
            // headless harness the developer got a connection error about a
            // project that was simply never connected. The engine already
            // knows.
            match self.cloud_key_or_reason() {
                Err(why) => self.console.push(floptle_script::LogLevel::Warn, why, None),
                Ok(()) => match self.cloud_relay_addr(addr) {
                    Ok(real) => self.net_host_relay(&real),
                    Err(why) => self.console.push(floptle_script::LogLevel::Warn, why, None),
                },
            }
        } else {
            self.net_host_relay(addr);
        }
    }

    /// `net.join(addr)` and the 🌐 panel's join buttons, one door: every
    /// address form the docs name, and one line naming them all for anything
    /// else.
    pub(crate) fn net_join_addr(&mut self, addr: &str, timeout_s: Option<f32>) {
        // What a join token for this join names: the address as the player
        // typed it, before `cloud://` is resolved to a relay. `None` for the
        // forms a token cannot name, which join without one.
        self.net_ident.next_audience = floptle_net::normalise_audience(addr);
        if addr.starts_with("local") {
            self.net_join_timeout = timeout_s;
            self.net_join_local();
        } else if let Some(code) = addr.strip_prefix("cloud://") {
            // The code's first letter names the region, and the region list
            // is already on disk, so this resolves without asking fopull.com
            // anything. That is the whole reason the join path never depends
            // on the control plane: a player typing a friend's code gets in
            // during an outage exactly as they would on a good day.
            self.net_join_timeout = timeout_s;
            let code = code.trim().to_string();
            // A page joins the same region over its browser leg.
            #[cfg(not(target_arch = "wasm32"))]
            let target = Self::cloud_relay_for_code(&code);
            #[cfg(target_arch = "wasm32")]
            let target = Self::browser_relay_for_code(&Self::cloud_regions(), &code);
            match target {
                #[cfg(not(target_arch = "wasm32"))]
                Ok(raddr) => self.net_join_relay(&raddr, &code),
                #[cfg(target_arch = "wasm32")]
                Ok(url) => self.net_join_ws(&url, &code),
                Err(why) => self.console.push(floptle_script::LogLevel::Warn, why, None),
            }
        } else if addr.starts_with("ws://") || addr.starts_with("wss://") {
            self.net_join_timeout = timeout_s;
            match split_ws_target(addr) {
                Some((url, code)) => self.net_join_ws(&url, &code),
                None => self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("net.join(\"{addr}\"): expected wss://host:port/CODE"),
                    None,
                ),
            }
        } else if let Some(rest) = addr.strip_prefix("relay://") {
            self.net_join_timeout = timeout_s;
            match rest.rsplit_once('/') {
                Some((raddr, code)) => self.net_join_relay(raddr, code),
                None => self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("net.join(\"{addr}\"): expected relay://host:port/CODE"),
                    None,
                ),
            }
        } else if let Some(a) = addr.strip_prefix("quic://") {
            self.net_join_timeout = timeout_s;
            self.net_join_quic(a);
        } else {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "net.join(\"{addr}\"): use cloud://CODE (a Floptle Cloud lobby code), \
                     relay://relayaddr/CODE (a code through your own relay), \
                     wss://relayaddr/CODE (the same, over a relay's browser leg), \
                     quic://host:port (a server directly), or local:// (the in-editor \
                     harness)"
                ),
                None,
            );
        }
    }

    /// Become the authoritative host of an in-editor session (Lua `net.host{}`
    /// or the harness panel). Captures the scene doc at this moment — it's the
    /// baseline a ghost client loads, exactly like a remote client loading the
    /// scene from disk.
    pub(crate) fn net_start_hosting(&mut self) {
        if !self.playing {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "net.host: enter Play mode first".into(),
                None,
            );
            return;
        }
        // The same door the real transports have: a client that calls
        // `net.host{}` mid-session would otherwise get a loopback hub beside
        // its live session, and from then on predict whichever avatar peer 1
        // owns — somebody else's — while its own never runs.
        if self.refuse_second_session("net.host{}") {
            return;
        }
        let hub = floptle_net::MemoryHub::new();
        // **Impairment reaches the loopback harness too**.
        // `net_impair_wrap` was applied at the two real tails — quic and the
        // relay — so `FLOPTLE_NET_IMPAIR` did nothing at all to an in-process
        // session. That was invisible while the harness was only reachable from
        // the 🌐 panel beside a live link; now that `run --ghosts` makes it the
        // way multiplayer is tested headlessly, a knob that silently does
        // nothing is a test that silently passes under conditions nobody set.
        let mut s = NetSession::server(
            Self::net_impair_wrap(Box::new(hub.server_endpoint())),
            self.input_map_hash(),
        );
        s.set_tick_dt(self.game_tick.step); // the animator time predictor's clock
        s.set_scene(&self.scene_rel_or_default());
        s.register_scene(&self.world);
        self.net_scene_doc = Some(floptle_scene::to_doc("net-baseline", &self.world));
        self.net_hub = Some(hub);
        self.net_server = Some(s);
        self.net_rollback_host_setup();
        self.console.push(
            floptle_script::LogLevel::Debug,
            "🌐 hosting an in-editor session (join a local ghost client from the 🌐 panel)".into(),
            None,
        );
    }

    /// Join a local ghost client to the in-editor session (hosting first if
    /// needed): a hidden world that receives real snapshots over the simulated
    /// link and shows up as cyan ghosts in the viewport.
    pub(crate) fn net_join_local(&mut self) {
        if self.net_server.is_none() {
            self.net_start_hosting();
        }
        if self.net_client.is_some() || self.net_hub.is_none() {
            return;
        }
        let Some(doc) = self.net_scene_doc.clone() else { return };
        let mut cw = World::default();
        floptle_scene::spawn_into(&doc, &mut cw);
        let hub = self.net_hub.as_ref().unwrap();
        let mut c =
            NetSession::client(Self::net_impair_wrap(Box::new(hub.connect())), self.input_map_hash());
        c.register_scene(&cw);
        self.net_client = Some((c, cw));
        self.net_ghosts = true;
        self.console.push(
            floptle_script::LogLevel::Debug,
            "🌐 local ghost client joined — cyan ghosts = what a remote player sees".into(),
            None,
        );
    }
}

/// What [`Editor::net_client_side_setup`] decided, before any of it is
/// applied — split out so the join seam can be tested without an `Editor`.
/// The bugs this shape exists to prevent are both invisible from inside a
/// single call: they only appear when this runs a second time, mid-match,
/// on the next replicated spawn.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientSidePlan {
    /// Entities whose scripts sit out every pass.
    pub skip: std::collections::HashSet<u32>,
    /// Entities that sit out the per-frame pass, or `None` to leave the
    /// frame filter exactly as it was (no local avatar, no driver — the
    /// pure-`Authority` client, whose behaviour must not change).
    pub fskip: Option<std::collections::HashSet<u32>>,
    /// Entities whose ticks the rollback driver owns. Kept out of `skip`: that
    /// set gates every pass including `lateUpdate`, which no driver replays,
    /// so folding them in here silently killed their cosmetic pass in net play
    /// only.
    pub dskip: std::collections::HashSet<u32>,
    /// Bodies to deactivate: snapshots own their motion from here.
    pub park: Vec<u32>,
    /// Our own avatar, if this client has one yet.
    pub predicted: Option<Entity>,
}

/// Decide the client's filters and body parking from the replicated set.
///
/// `rollback` is the live driver's node set (empty when none is running).
/// Those nodes are the exception to every rule here: every peer simulates
/// them, so they are filtered out of both passes (the driver runs their
/// hooks itself) but their bodies stay awake (the driver steps them itself).
/// Both halves are unioned onto whatever the session decided rather than
/// replacing it, because this function and the rollback start each own only
/// part of the answer.
pub(crate) fn plan_client_side(
    reps: &[(Entity, floptle_core::Replicated)],
    my_owner: Option<u64>,
    rollback: &std::collections::HashSet<u32>,
) -> ClientSidePlan {
    let mut plan = ClientSidePlan::default();
    for (e, r) in reps {
        let mine =
            r.mode == ReplicationMode::Predicted && r.owner.is_some() && r.owner == my_owner;
        if mine && plan.predicted.is_none() {
            plan.predicted = Some(*e);
            continue;
        }
        if !(r.transform || r.physics) {
            continue; // var-only: scripts run on the client too
        }
        // A node the driver owns is locally simulated — only the scheduling of
        // its ticks moved. So it goes in `dskip`, not `skip`: `skip` gates
        // every pass including `lateUpdate`, which no driver replays, and a
        // fighter writing its model yaw there silently stopped in net play.
        //
        // Its body is not parked either: `step_body` early-returns on an
        // inactive body, so parking would leave the fighter inert on every
        // client — and because this runs again on each replicated spawn, it
        // would freeze one mid-match. Before the driver engages the node parks
        // like any other synced one, so it cannot drift under local input
        // between joining and `RollbackStart`.
        if r.mode.is_rollback() && rollback.contains(&e.index()) {
            continue;
        }
        plan.skip.insert(e.index());
        plan.park.push(e.index());
    }
    // The driver's nodes go in their own set: they leave `fixedUpdate` and
    // `update` (the driver replays those) but keep `lateUpdate`, which nothing
    // else runs.
    plan.dskip = rollback.clone();
    // The predicted node's `update` moves to the tick clock (the server
    // integrates it per tick — the client must match or they fight). `None`
    // leaves the frame filter exactly as it was.
    plan.fskip = plan.predicted.map(|pe| std::collections::HashSet::from([pe.index()]));
    plan
}

impl Editor {
    /// Client-side session setup shared by the 2c harness and a real
    /// `quic://` join: every transform/physics-synced authority node becomes
    /// snapshot-driven (scripts skipped, body deactivated — snapshots own it);
    /// var-only Networked nodes keep running everywhere (the door pattern).
    /// The Predicted node owned by `my_owner` (if any) becomes the local
    /// player: body re-activated, physics sync forced on (prediction needs
    /// vel+grounded on the wire), its `update` moved to the tick clock, the
    /// Predictor armed. A real join calls this twice: with `None` at join
    /// time (my peer id is unknown — everything snapshot-driven), then with
    /// `Some(my_peer)` when the Welcome lands.
    fn net_client_side_setup(&mut self, my_owner: Option<u64>, warn_if_none: bool) -> Option<Entity> {
        let roll = self.rollback_filter_eids();
        let reps: Vec<(Entity, floptle_core::Replicated)> = self
            .world
            .query::<floptle_core::Replicated>()
            .map(|(e, r)| (e, *r))
            .collect();
        let ClientSidePlan { skip, fskip, dskip, park, predicted } =
            plan_client_side(&reps, my_owner, &roll);
        for eid in park {
            if let Some(sim) = self.sim.as_mut() {
                sim.set_body_active(eid, false);
            }
        }
        self.script_host.set_script_filter(skip);
        self.script_host.set_driver_filter(dskip);
        if let Some(pe) = predicted {
            if let Some(r) = self.world.get_mut::<floptle_core::Replicated>(pe)
                && !r.physics
            {
                r.physics = true;
            }
            // Deferred bind: the node was snapshot-driven until the Welcome
            // told us it's ours — its body simulates locally again.
            if let Some(sim) = self.sim.as_mut() {
                sim.set_body_active(pe.index(), true);
            }
        }
        if let Some(fskip) = fskip {
            self.script_host.set_frame_filter(fskip);
        }
        // Keep an existing predictor when it's still the same node — this
        // setup re-runs whenever a replicated spawn/despawn arrives, and that
        // must not reset prediction state mid-flight.
        let keep = matches!(
            (&self.net_predictor, predicted),
            (Some((e, _)), Some(pe)) if *e == pe
        );
        if !keep {
            self.net_predictor = predicted.map(|e| (e, floptle_net::Predictor::new()));
        }
        if predicted.is_none() && warn_if_none {
            let any_slot = reps.iter().any(|(_, r)| r.mode == ReplicationMode::Predicted);
            let (level, line) = spectating_notice(any_slot);
            self.console.push(level, line.into(), None);
        }
        predicted
    }

    /// The session ownership convention, applied identically on every machine
    /// at session start: scene-authored Predicted nodes, in node order, belong
    /// to — #1 the host (owner None: it runs under the host's live input),
    /// #2 the first joiner (peer 1), #3 the second (peer 2), and so on. No
    /// negotiation needed; registration, snapshot routing, and input routing
    /// all agree. Runtime avatars carry explicit owners via `net.spawn`.
    ///
    /// **A dedicated server has no host, so it reserves nothing.** Slot #1's
    /// owner is `None` above because somebody is sitting at that keyboard;
    /// with `dedicated` set nobody is, so every slot starts unowned and is
    /// handed out from #1 as peers arrive (`dedicated::claim_free_slot`).
    /// Reserving it there would leave an avatar in the world that nobody
    /// controls and no client predicts, and the first joiner would spectate
    /// their own body.
    fn net_assign_scene_owners(world: &mut World, dedicated: bool) {
        let preds: Vec<Entity> = world
            .query::<Transform>()
            .map(|(e, _)| e)
            .filter(|e| {
                world
                    .get::<floptle_core::Replicated>(*e)
                    .map(|r| r.mode == ReplicationMode::Predicted)
                    .unwrap_or(false)
            })
            .collect();
        for (i, e) in preds.iter().enumerate() {
            if let Some(r) = world.get_mut::<floptle_core::Replicated>(*e) {
                r.owner = match (dedicated, i) {
                    (true, _) => None,
                    (false, 0) => None,
                    (false, i) => Some(i as u64),
                };
                // Prediction needs vel+grounded in snapshots on both ends.
                if !r.physics {
                    r.physics = true;
                }
            }
        }
    }

    /// Pick up a finished "test voice from a WAV" file dialog and start it.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn poll_voice_test_pick(&mut self) {
        let Some(rx) = self.voice_test_pick.as_ref() else { return };
        let paths = match crate::native_dialog::poll(rx) {
            crate::native_dialog::Answer::Waiting => return,
            crate::native_dialog::Answer::Chose(p) => p,
            crate::native_dialog::Answer::Closed => {
                self.voice_test_pick = None;
                return;
            }
        };
        self.voice_test_pick = None;
        let Some(path) = paths.first() else { return };
        match floptle_audio::load_clip(path) {
            Ok(clip) => {
                // Whoever is not us: a test voice attributed to our own peer id
                // would be filtered out as our own microphone coming back.
                let peer = self
                    .net_server
                    .as_ref()
                    .and_then(|s| s.peers().first().copied())
                    .unwrap_or(1);
                self.voice.set_test_speaker(peer, std::sync::Arc::new(clip));
                self.console.push(
                    floptle_script::LogLevel::Debug,
                    format!(
                        "🎤 playing \"{}\" as peer {peer}'s microphone — through the real \
                         forwarding rules, jitter buffer and spatial voice",
                        path.display()
                    ),
                    None,
                );
            }
            Err(e) => self.console.push(
                floptle_script::LogLevel::Warn,
                format!("test voice: {} — {e}", path.display()),
                None,
            ),
        }
    }

    /// One tick of voice chat: apply the game's `voice.*`
    /// calls, ship what the microphone heard, hand arriving frames to the right
    /// speaker, keep every voice attached to its node, and mirror the result
    /// back to Lua.
    ///
    /// Runs whether or not a session exists, because the settings screen does:
    /// a player has to be able to pick a device and watch the level meter move
    /// before they join anything.
    /// A departing peer's voice stream stops. **A stream left playing is a
    /// stream that never ends.**
    ///
    /// These three exist as methods, in a gated pair each, for two reasons: the
    /// `mem::take`/restore dance around the split borrow was written out four
    /// times, and a dedicated server has no `voice` field to dance with. A
    /// no-op on a server is the truth there — nobody is listening — rather than
    /// a silence that hides something.
    #[cfg(feature = "devices")]
    fn voice_drop_peer(&mut self, peer: u64) {
        let mut v = std::mem::take(&mut self.voice);
        v.drop_peer(peer, &mut self.audio);
        self.voice = v;
    }

    #[cfg(not(feature = "devices"))]
    fn voice_drop_peer(&mut self, _peer: u64) {}

    /// The conversation outlives the map: only the node attachments go, because
    /// the nodes they named are gone.
    #[cfg(feature = "devices")]
    fn voice_rebind_scene(&mut self) {
        let mut v = std::mem::take(&mut self.voice);
        v.rebind_scene(&mut self.audio);
        self.voice = v;
    }

    #[cfg(not(feature = "devices"))]
    fn voice_rebind_scene(&mut self) {}

    /// The session ended — close the microphone and every stream with it. A mic
    /// left open after a failed host is the one bug in this feature nobody
    /// would notice from inside the game.
    #[cfg(feature = "devices")]
    fn voice_shutdown(&mut self) {
        let mut v = std::mem::take(&mut self.voice);
        v.shutdown(&mut self.audio);
        self.voice = v;
    }

    #[cfg(not(feature = "devices"))]
    fn voice_shutdown(&mut self) {}

    /// Who a game says may hear whom (`voice.setForward`), out of this tick's
    /// voice commands.
    ///
    /// **A rule, not a sound**, which is why it lives here rather than in
    /// `voice.rs`: it is the server's decision and it has to be applied on a
    /// dedicated server, which has no audio device, no microphone, and no
    /// `voice` module compiled into it at all. Attenuating a stream every
    /// client already received is not proximity voice — it is a volume slider a
    /// modified client turns back up — so this half of voice is exactly the
    /// half that must survive a headless build.
    fn voice_forwards(cmds: &[floptle_script::VoiceCmd]) -> Vec<(u64, Option<Vec<u64>>)> {
        cmds.iter()
            .filter_map(|c| match c {
                floptle_script::VoiceCmd::SetForward { peer, to } => Some((*peer, to.clone())),
                _ => None,
            })
            .collect()
    }

    fn voice_tick(&mut self) {
        let cmds = self.script_host.take_voice_commands();
        // The server's say on who hears whom goes to the session, not to this
        // machine's audio path — that is the whole point of it being a rule
        // rather than a volume.
        for (peer, to) in Self::voice_forwards(&cmds) {
            if let Some(s) = self.net_server.as_mut() {
                match to {
                    Some(list) => s.set_voice_forward(peer, list),
                    None => s.clear_voice_forward(peer),
                }
            }
        }
        // Everything past here is this machine's microphone and speakers, and a
        // dedicated server has neither.
        #[cfg(feature = "devices")]
        self.voice_devices_tick(cmds);
        #[cfg(not(feature = "devices"))]
        let _ = cmds;
    }

    /// The half of [`Self::voice_tick`] that needs a sound card: the
    /// microphone, the encoder, the jitter buffers and the speakers.
    #[cfg(feature = "devices")]
    fn voice_devices_tick(&mut self, cmds: Vec<floptle_script::VoiceCmd>) {
        // Split the borrow: `apply_commands` reads the world, the rest doesn't.
        let mut voice = std::mem::take(&mut self.voice);
        voice.apply_commands(cmds, &self.world);

        // The harness microphone: a WAV played in as though a peer were
        // speaking, through the real forwarding rules. Voice normally needs two
        // machines and two people to try at all, which is what makes it the
        // feature most likely to ship broken.
        // One 20 ms frame per tick: this is real time, not a dump.
        if let Some((peer, seq, packet)) = voice.next_test_frame() {
            if let Some(s) = self.net_server.as_mut() {
                s.inject_voice_from(peer, seq, &packet);
            } else {
                // No session: play it straight into our own ears, so the
                // spatial routing can still be checked with nothing hosted.
                voice.receive(peer, seq, &packet);
            }
        }
        // Ship the microphone. A client sends to the server; a host is a
        // player too and forwards its own voice under the same rules.
        for frame in voice.encode_captured() {
            if let Some(c) = self.net_play_client.as_mut() {
                c.send_voice(&frame);
            } else if let Some(s) = self.net_server.as_mut() {
                s.host_voice(&frame);
            }
        }
        // Take delivery. Both roles receive: the host hears its players, and
        // each player hears whoever the host forwarded.
        let incoming = match (self.net_play_client.as_mut(), self.net_server.as_mut()) {
            (Some(c), _) => c.take_voice(),
            (None, Some(s)) => s.take_voice(),
            _ => Vec::new(),
        };
        for (peer, seq, frame) in incoming {
            voice.receive(peer, seq, &frame);
        }

        voice.advance(self.game_tick.step * 1000.0, &self.world, &mut self.audio);
        for line in std::mem::take(&mut voice.notices) {
            self.console.push(floptle_script::LogLevel::Debug, line, None);
        }
        let is_server = self.net_server.is_some();
        self.script_host.set_voice_state(voice.state(is_server));
        self.voice = voice;
    }

    /// This machine's account claim, for the join handshake.
    ///
    /// `None` when nobody is signed in, which is a normal state: a LAN or
    /// friends game works exactly as it always has, and the server decides for
    /// itself whether it will admit an anonymous peer.
    ///
    /// **The access token never travels.** What goes out is the account's
    /// public claim (subject id, display name, tier) with `proof: None`. The
    /// join then fills `proof` with a join token naming this one server, minted
    /// by fopull.com; see `net_identity.rs`.
    pub(crate) fn net_identity_claim(&self) -> Option<floptle_net::IdentityClaim> {
        let who = self.account.as_ref()?.session()?;
        Some(floptle_net::IdentityClaim {
            id: who.sub.clone(),
            // **Never the email.** This name is sent to every other player in
            // the match and handed to their game scripts as
            // `net.identity(peer).name`; falling back to the account's email
            // address published it to strangers because somebody had not
            // filled a display name in. An account with no display name has no
            // display name — the game shows whatever it shows for an anonymous
            // peer, which it already has to have for a LAN player with nobody
            // signed in.
            name: who.name.clone().unwrap_or_default(),
            tier: who.tier.clone(),
            proof: None,
        })
    }

    /// The bulk messages a session is still receiving, as `net.receiving()`
    /// reads them.
    fn mirror_receiving(s: &floptle_net::NetSession) -> Vec<(u64, String, u32, u32)> {
        s.data_progress().into_iter().map(|p| (p.sender, p.name, p.got, p.total)).collect()
    }

    /// Each connected peer's account identity, mirrored into Lua for
    /// `net.identity(peer)`.
    fn mirror_identities(
        s: &floptle_net::NetSession,
    ) -> HashMap<u64, floptle_script::PeerIdentity> {
        s.peers()
            .iter()
            .filter_map(|&p| {
                let who = s.identity(p)?;
                Some((
                    p,
                    floptle_script::PeerIdentity {
                        id: who.id.clone(),
                        name: who.name.clone(),
                        tier: who.tier.clone(),
                        verified: who.verified,
                    },
                ))
            })
            .collect()
    }

    /// Networked nodes' owners, mirrored into Lua for `net.isMine(node)`.
    fn collect_net_owners(world: &World) -> HashMap<u32, Option<u64>> {
        world.query::<floptle_core::Replicated>().map(|(e, r)| (e.index(), r.owner)).collect()
    }

    /// Recompute who drives what, from the world, and reapply the filters.
    ///
    /// Ownership moves for four reasons — the session came up, a scene
    /// switched, `net.setOwner` ran, or a dedicated server handed a joiner a
    /// slot (or took one back) — and every one of them has to end here, or a
    /// node keeps running under the wrong input for the rest of the session.
    pub(crate) fn net_refresh_remote_predicted(&mut self) {
        self.net_remote_predicted = self
            .world
            .query::<floptle_core::Replicated>()
            .filter(|(_, r)| r.mode == ReplicationMode::Predicted)
            .filter_map(|(e, r)| r.owner.map(|p| (e, p)))
            .collect();
        self.net_apply_host_filters();
    }

    /// (Re)apply the host's script filters from the remote-owned Predicted
    /// set: those nodes leave the global passes (they run per tick with their
    /// owner's replayed input) — everything else runs under the host normally.
    pub(crate) fn net_apply_host_filters(&mut self) {
        let mut skip = std::collections::HashSet::new();
        let mut fskip = std::collections::HashSet::new();
        for (e, _) in &self.net_remote_predicted {
            skip.insert(e.index());
            fskip.insert(e.index());
        }
        // **A dedicated server drives no slot itself.** On a hosted session the
        // slots left out of `net_remote_predicted` are the host's own, and they
        // run in the global passes under the keyboard. Here there is no
        // keyboard: an authored slot nobody has claimed is driven by nobody, so
        // running its controller against permanently-empty input would simulate
        // a player who is not there — and then hand every client snapshots of
        // it. It comes alive when a joiner claims it.
        if self.dedicated {
            let idle: Vec<u32> = self
                .world
                .query::<floptle_core::Replicated>()
                .filter(|(_, r)| r.mode == ReplicationMode::Predicted && r.owner.is_none())
                .map(|(e, _)| e.index())
                .collect();
            for eid in idle {
                skip.insert(eid);
                fskip.insert(eid);
            }
        }
        // Same split as the client side: the driver's nodes run their ticks
        // under it, so they leave both global tick passes — but their
        // `lateUpdate` has no substitute anywhere and stays here.
        self.script_host.set_driver_filter(self.rollback_filter_eids());
        self.script_host.set_script_filter(skip);
        self.script_host.set_frame_filter(fskip);
    }

    /// Offline play: only player slot #1 (the first Predicted node) takes
    /// input — the other slots exist for joiners, and running their identical
    /// controllers against the same keyboard would move every copy at once.
    /// Applied at Play start and again when a session ends.
    pub(crate) fn net_apply_offline_slots(&mut self) {
        // A dedicated server is never offline in this sense: it hosts the
        // instant Play starts, and `net_apply_host_filters` has the stricter
        // rule (every unclaimed slot idles, not just the ones after #1). Saying
        // "idle offline" here would also be the first thing an operator read in
        // the log of a server that is about to come up.
        if self.dedicated {
            return;
        }
        let preds: Vec<Entity> = self
            .world
            .query::<Transform>()
            .map(|(e, _)| e)
            .filter(|e| {
                self.world
                    .get::<floptle_core::Replicated>(*e)
                    .map(|r| r.mode == ReplicationMode::Predicted)
                    .unwrap_or(false)
            })
            .collect();
        let skip: std::collections::HashSet<u32> =
            preds.iter().skip(1).map(|e| e.index()).collect();
        if !skip.is_empty() {
            self.console.push(
                floptle_script::LogLevel::Debug,
                format!(
                    "{} extra player slot(s) idle offline — they come alive when peers join",
                    skip.len()
                ),
                None,
            );
        }
        self.script_host.set_script_filter(skip);
    }

    /// Client: act on the layer loads and unloads the server announced.
    fn net_client_apply_layers(&mut self, my_peer: Option<floptle_net::PeerId>) {
        let events = self.net_play_client.as_mut().map(|cs| cs.take_layer_events()).unwrap_or_default();
        if events.is_empty() {
            return;
        }
        for ev in events {
            match ev {
                floptle_net::LayerEvent::Load { tag, scene, offset, environment, id_base } => {
                    let ents = self.perform_scene_additive(&scene, environment, Some(offset));
                    if let Some(cs) = self.net_play_client.as_mut() {
                        cs.bind_layer(&self.world, &tag, &scene, offset, id_base, &ents);
                    }
                }
                floptle_net::LayerEvent::Unload { tag } => {
                    if let Some(cs) = self.net_play_client.as_mut() {
                        cs.drop_layer(&tag);
                    }
                    self.perform_scene_unload(&tag);
                }
            }
        }
        // The layer's networked nodes are snapshot-driven here, and one the
        // server handed to us is ours to predict.
        let owner = if self.net_hub.is_some() { Some(1) } else { my_peer };
        self.net_client_side_setup(owner, false);
    }

    /// A queued `scene.load(...)` from a script, routed by session role:
    /// offline = plain switch; hosting = switch locally, announce to every
    /// client (they load + rebind), rebuild the session against the new scene;
    /// a joined client = refused (the server drives scenes — ask it via an
    /// RPC). Runs at the top of a frame, never mid-frame under the scripts.
    pub(crate) fn perform_scene_request(&mut self, req: &floptle_script::SceneRequest) {
        use floptle_script::SceneRequest;
        // Additive loads and unloads are local: they add or remove scenery on
        // top of the scene everyone agreed on, and the session's identity (its
        // announced scene, its NetIds, its slot order) is untouched. A client
        // may do them; a swap is still the server's alone.
        match req {
            SceneRequest::Additive { name, environment, offset, replicate, parent } => {
                // The parent is named by index: it must still be that node.
                let under = match parent {
                    Some(id) => match self.world.entity_at(*id) {
                        Some(p) => Some(p),
                        None => {
                            self.console.push(
                                floptle_script::LogLevel::Error,
                                format!("scene.load(\"{name}\", {{additive = true}}): the `parent` node is gone"),
                                None,
                            );
                            return;
                        }
                    },
                    None => None,
                };
                let ents = self.perform_scene_additive_under(name, *environment, *offset, under);
                // A hosting server's layer is the session's: every client loads
                // it, late joiners too, and its Networked nodes replicate.
                if *replicate
                    && !ents.is_empty()
                    && let Some(s) = self.net_server.as_mut()
                {
                    s.load_layer(&self.world, name.trim(), name.trim(), offset.unwrap_or([0.0; 3]), *environment, &ents);
                }
                return;
            }
            SceneRequest::Unload { name } => {
                if let Some(s) = self.net_server.as_mut() {
                    s.unload_layer(name.trim());
                }
                self.perform_scene_unload(name);
                return;
            }
            SceneRequest::Load { .. } => {}
        }
        let req = req.name();
        if self.net_play_client.is_some() {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "scene.load(\"{req}\"): only the server switches scenes in a session — \
                     send it an RPC (net.send) and let ITS script call scene.load"
                ),
                None,
            );
            return;
        }
        // A scene transition ends every conversation the old scene started: a
        // reply's callback closes over its nodes, and this world is about to
        // stop having them.
        self.script_host.cancel_web_requests();
        // And everything its scripts made on the GPU, by the same rule.
        self.reset_compute();
        // Leaving a scene with a save slot active (exit-to-menu): the slot's
        // terrain edits must be on disk before the world unloads — the flush a
        // script queued this same frame hasn't run yet, and the background
        // pipeline may be mid-encode. Synchronous, settles the in-flight job.
        let t0 = floptle_core::profile::Span::new();
        self.flush_slot_terrains_sync();
        self.script_host.profile().borrow_mut().record_part("sceneSave", t0.ms());
        let Some(rel) = self.switch_scene_during_play(req) else { return };
        // The old world's drawn bone poses name nodes that are gone; a node
        // of the new one may reuse an id.
        self.script_host.bone_poses().forget_drawn();
        let t0 = floptle_core::profile::Span::new();
        // The new scene's input model is its own business — release any cursor
        // grab the old scene earned (game trap / script mouse lock), or a
        // cursor-driven scene (a main menu) arrives with the mouse frozen.
        // Its scripts re-lock via input.setMouseLocked if they want free-look.
        if self.game_trap || self.script_mouse_lock {
            self.game_trap = false;
            self.script_mouse_lock = false;
            if let Some(window) = self.window.as_ref() {
                self.cursor_lock_soft = crate::grab_cursor(window, false);
            }
        }
        // The override belongs to the scene that earned it, same as the locks.
        self.cursor_freed = false;
        // And so do its input contexts. A dialogue that pushed "talk" and
        // loaded the next scene before popping it left jump, attack and the
        // inventory masked there for good: the new scene's scripts start
        // fresh and cannot know the context is on the stack. A script that
        // survives the load pushes its context again in onSceneLoaded.
        self.script_host.input_system().borrow_mut().clear_contexts();
        if self.net_server.is_some() {
            // Re-run the host's per-scene session setup against the new world:
            // slot ownership, script filters, fresh NetIds, a clean lag-comp
            // ring — and the announcement that makes every client follow.
            Self::net_assign_scene_owners(&mut self.world, self.dedicated);
            self.net_refresh_remote_predicted();
            self.net_history = floptle_net::LagHistory::new();
            if let Some(s) = self.net_server.as_mut() {
                s.switch_scene(&rel);
                s.rebind_scene(&mut self.world);
            }
            // The conversation outlives the map. Only the node attachments go —
            // the nodes they named are gone — and the game re-attaches in the
            // new scene without the stream ever having restarted.
            self.voice_rebind_scene();
            self.net_scene_doc = Some(floptle_scene::to_doc("net-baseline", &self.world));
            // A scene switch ends the match rather than carrying it across. The
            // state ring is indexed by node position, the slot order comes from
            // scene order, and the new scene's fighters are different nodes —
            // none of that survives. `switch_scene` above already told the
            // clients (their `Msg::Scene` ends their half), so this drops ours
            // and, if the new scene has fighters at all, starts a genuinely new
            // match: fresh seed, fresh tick 0, announced to every peer.
            self.net_rollback_stop();
            if self.scene_has_rollback() {
                self.net_rollback_host_setup();
            } else if let Some(s) = self.net_server.as_mut()
                && s.is_rollback()
            {
                // The new scene has no fighters. Leaving the session claiming a
                // match would leave every peer waiting on inputs for nodes that
                // no longer exist.
                let (delay, seed) = (s.input_delay(), s.rollback_seed());
                s.set_rollback(false, delay, seed);
            }
        } else {
            self.net_apply_offline_slots();
        }
        // Tell whatever survived the swap that the new world is whole. Last:
        // a loading screen's job is to go away once the thing it
        // was covering exists, so being told any earlier would be a lie.
        self.script_host.profile().borrow_mut().record_part("sceneSession", t0.ms());
        let t0 = floptle_core::profile::Span::new();
        let name = self.scene_name.clone();
        self.script_host.fire_scene_loaded(&mut self.world, &name, false);
        self.script_host.profile().borrow_mut().record_part("sceneScripts", t0.ms());
    }

    /// **Already in a session — and say which, rather than doing nothing.**
    ///
    /// Every way into a session (`net.host` over quic or a relay, `net.join`
    /// over either, and the in-editor client) refuses while one is already
    /// running, which is correct: a second one must not tear down the first.
    /// What was wrong was refusing in silence. Five call sites each returned
    /// with no console entry, so a script that called `net.host` twice, or a
    /// scene that hosted on open and then tried to join, got a no-op it could
    /// not distinguish from success — `net.role()` reads the same either way.
    ///
    /// `floptle run --join` is where that surfaced: it reports "could not join
    /// … (the reason is in the log above)" whenever no client appeared, so the
    /// silent path printed a message whose entire content was a pointer at an
    /// empty log.
    ///
    /// Returns true when the caller should stop.
    fn refuse_second_session(&mut self, what: &str) -> bool {
        let Some(being) =
            second_session_reason(self.net_server.is_some(), self.net_play_client.is_some())
        else {
            return false;
        };
        self.console.push(floptle_script::LogLevel::Warn, format!("{what}: ignored, {being}."), None);
        true
    }

    /// Host a real session on a UDP port (quic): other machines running the
    /// same project join with `net.join("quic://<ip>:port")`. The play world
    /// is the authoritative server — and scene-authored Predicted nodes belong
    /// to the first joining peer, whose replayed inputs drive them in the tick
    /// loop (the one-script model, server side).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn net_host_quic(&mut self, port: u16) {
        if !self.playing {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "net.host{port}: enter Play mode first".into(),
                None,
            );
            return;
        }
        if self.refuse_second_session(&format!("net.host{{ port = {port} }}")) {
            return;
        }
        // A browser build has no UDP socket to bind. Said out loud, because a
        // game whose host button does nothing is worse than one that says why.
        #[cfg(target_arch = "wasm32")]
        {
            let _ = port;
            self.console.push(
                floptle_script::LogLevel::Warn,
                "net.host: hosting is not available in a browser build yet — a browser has \
                 no UDP socket for the QUIC transport. Desktop builds are unaffected."
                    .into(),
                None,
            );
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        let transport = match floptle_net::QuicServer::bind(port) {
            Ok(t) => t,
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("net.host{{port = {port}}}: {e}"),
                    None,
                );
                return;
            }
        };
        let bound = transport.local_port();
        self.net_host_with(
            Box::new(transport),
            &format!(
                "on UDP port {bound} — friends with this project join via the 🌐 panel or \
                 net.join(\"quic://<your-LAN-ip>:{bound}\")"
            ),
        );
    }

    /// Host a real session through a rendezvous relay: nobody port-forwards —
    /// the relay hands out a lobby code and friends join with it from
    /// anywhere that can reach the relay. Self-host `floptle-relay`, or use a
    /// managed one (Floptle Cloud).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn net_host_relay(&mut self, relay_addr: &str) {
        if !self.playing {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "net.host{relay}: enter Play mode first".into(),
                None,
            );
            return;
        }
        if self.refuse_second_session(&format!("net.host{{ relay = \"{relay_addr}\" }}")) {
            return;
        }
        // Drop any previous code before trying, so a failed host can never
        // leave the last session's code on screen looking live. A player would
        // read those five letters out and their friend would get "no such
        // lobby" — with the game insisting it is hosting.
        self.net_lobby_code = None;
        self.net_relay_hosting = None;
        // **Present the game key if this project has one.** A managed relay
        // refuses a keyless host — that is the whole point of it — and a
        // self-hosted relay ignores the key, so sending it whenever we have one
        // is right in both directions. A `cloud:` block with an empty key is a
        // connection somebody started and did not finish, and is not a key.
        let cloud = self.project.cloud.clone().filter(|c| c.is_connected());
        let hosted = match (&cloud, self.net_reclaim_code.as_deref()) {
            // **Reclaim**: a managed server brings the code it
            // already had. The relay honours it only when its snapshot reserves
            // that code for this key, so asking costs nothing when we are wrong
            // — a fresh code comes back exactly as before. A fleet server also
            // says which deployment it is, first start included, so its own
            // restart is recognised as the same server.
            (Some(c), code) if code.is_some() || self.net_deployment.is_some() => {
                floptle_net::RelayHost::host_keyed_as(
                    relay_addr,
                    &c.key,
                    self.build_id.as_deref(),
                    code,
                    self.net_deployment.as_deref(),
                )
            }
            // An exported build names itself, so one leaked copy of the key
            // can be switched off by build rather than by rotating the key.
            (Some(c), _) => floptle_net::RelayHost::host_keyed(relay_addr, &c.key, self.build_id.as_deref()),
            // A code without a key is not a claim anybody can honour — the key
            // is the proof of ownership — so it is ignored rather than sent.
            (None, _) => floptle_net::RelayHost::host(relay_addr),
        };
        let (mut transport, code) = match hosted {
            Ok(t) => t,
            Err(e) => {
                // The relay's own words, when it had any — "connect your
                // project at fopull.com/cloud", "this game is at its 20-player
                // limit". Prefixing them with the call that failed keeps the
                // Console readable without burying the sentence a player needs.
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("net.host{{relay = \"{relay_addr}\"}}: {e}"),
                    None,
                );
                return;
            }
        };
        // **Say what kind of host this is, or the relay counts the box as a
        // player**. A relay's occupancy is a lobby's clients
        // plus its host, which is right for a listen host and wrong for a
        // machine nobody is sitting at — it showed "1 in this game right now"
        // on an empty server and held one of the account's ceiling for as long
        // as the server ran.
        if self.dedicated {
            transport.declare_dedicated();
        }
        self.net_lobby_code = Some(code.clone());
        self.net_relay_hosting = Some(relay_addr.to_string());
        self.net_host_with(
            Box::new(transport),
            &format!(
                "via relay {relay_addr} — LOBBY CODE {code}. Friends join with \
                 net.join(\"relay://{relay_addr}/{code}\") or the 🌐 panel"
            ),
        );
    }

    /// The transport-agnostic tail of hosting a real session: the ownership
    /// convention, per-owner routing filters, the session itself.
    /// The dev-only link-impairment knob, or `None` when `FLOPTLE_NET_IMPAIR`
    /// is unset — which is every build nobody asked to degrade.
    ///
    /// Process-global because the environment is: read once, at first use. The
    /// handle is shared with every transport opened afterwards, which is what
    /// lets the panel retune a live session instead of restarting it.
    pub(crate) fn net_impair() -> Option<&'static floptle_net::ImpairHandle> {
        static KNOB: std::sync::OnceLock<Option<floptle_net::ImpairHandle>> =
            std::sync::OnceLock::new();
        KNOB.get_or_init(|| floptle_net::Impairment::from_env().map(floptle_net::ImpairHandle::new))
            .as_ref()
    }

    /// Put the bad link in front of a real transport, if this build has one.
    /// Applied at the two tails every real session funnels through, so quic and
    /// the relay are covered by construction rather than by remembering.
    pub(crate) fn net_impair_wrap(
        t: Box<dyn floptle_net::Transport>,
    ) -> Box<dyn floptle_net::Transport> {
        match Self::net_impair() {
            Some(k) => Box::new(floptle_net::Impaired::new(t, k.clone())),
            None => t,
        }
    }

    /// What the 🌐 panel says while a link is being degraded on purpose.
    fn net_impair_note(&mut self) {
        let Some(imp) = Self::net_impair().map(|k| k.get()) else { return };
        if !imp.is_active() {
            return;
        }
        self.console.push(
            floptle_script::LogLevel::Warn,
            format!(
                "⚠ LINK IMPAIRMENT ACTIVE — {} ms one way ({} ms RTT), {:.1}% loss. This is a \
                 dev-build rehearsal knob ({}); unset it for a real session.",
                imp.latency_ms,
                imp.rtt_ms(),
                imp.loss * 100.0,
                floptle_net::IMPAIR_ENV,
            ),
            None,
        );
    }

    pub(crate) fn net_host_with(
        &mut self,
        transport: Box<dyn floptle_net::Transport>,
        how: &str,
    ) {
        let transport = Self::net_impair_wrap(transport);
        self.net_impair_note();
        Self::net_assign_scene_owners(&mut self.world, self.dedicated);
        // Remote-owned Predicted nodes (slots #2, #3, …): skipped in the
        // global script passes, run per-tick with their owner's replayed
        // input instead. Slot #1 (owner None) is the host's — it stays in the
        // global passes under the host's live keyboard. On a dedicated server
        // there is no host, so nothing is pre-assigned and this starts empty:
        // the slots are handed out as peers arrive.
        self.net_refresh_remote_predicted();
        let slots = self.net_remote_predicted.len();
        let mut s = NetSession::server(transport, self.input_map_hash());
        s.set_tick_dt(self.game_tick.step); // the animator time predictor's clock
        s.set_scene(&self.scene_rel_or_default()); // joiners land in OUR scene
        s.register_scene(&self.world);
        #[cfg(not(target_arch = "wasm32"))]
        self.net_identity_server_setup(&mut s);
        self.net_server = Some(s);
        self.net_scene_doc = Some(floptle_scene::to_doc("net-baseline", &self.world));
        self.net_rollback_host_setup();
        // **Before anyone can join, not at the end of the first tick.** A peer
        // on the roster inside that tick fires `playerJoined` ahead of the
        // mirror at the bottom of it, and a handler that ran while `net.role()`
        // still said `offline` had every server-only call refused.
        self.net_mirror_server_state();
        let who = if self.dedicated {
            // No local player, so nothing is pre-assigned and `slots` is zero:
            // count the authored slots that are waiting to be handed out.
            let waiting = self
                .world
                .query::<floptle_core::Replicated>()
                .filter(|(_, r)| r.mode == ReplicationMode::Predicted)
                .count();
            format!(
                "🌐 hosting {how}. No local player: {waiting} authored slot(s) go to joiners \
                 in node order as they arrive (or spawn avatars per joiner — see \
                 player_spawner.lua)."
            )
        } else {
            format!(
                "🌐 hosting {how}. Predicted node #1 is YOURS; {slots} joiner slot(s) follow \
                 in node order (or spawn avatars per joiner — see player_spawner.lua)."
            )
        };
        self.console.push(floptle_script::LogLevel::Debug, who, None);
    }

    /// Join a real session at `host:port` (quic). The play world becomes a
    /// predicting client of a server on another machine — same machinery as
    /// "Test as remote player", minus the hidden server.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn net_join_quic(&mut self, addr: &str) {
        // Both spellings — see `quic_addr`.
        let addr = quic_addr(addr);
        if !self.playing {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "net.join: enter Play mode first".into(),
                None,
            );
            return;
        }
        if self.refuse_second_session(&format!("net.join(\"quic://{addr}\")")) {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = addr;
            self.console.push(
                floptle_script::LogLevel::Warn,
                "net.join: joining is not available in a browser build yet — a browser has \
                 no UDP socket for the QUIC transport. Desktop builds are unaffected."
                    .into(),
                None,
            );
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        let transport = match floptle_net::QuicClient::connect(addr) {
            Ok(t) => t,
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("net.join(\"quic://{addr}\"): {e}"),
                    None,
                );
                return;
            }
        };
        self.net_join_with(Box::new(transport), &format!("quic://{addr}"));
    }

    /// Join a session through a relay by lobby code.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn net_join_relay(&mut self, relay_addr: &str, code: &str) {
        if !self.playing {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "net.join: enter Play mode first".into(),
                None,
            );
            return;
        }
        if self.refuse_second_session(&format!("net.join(\"relay://{relay_addr}/{code}\")")) {
            return;
        }
        let transport = match floptle_net::RelayClient::join(relay_addr, code) {
            Ok(t) => t,
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("net.join(\"relay://{relay_addr}/{code}\"): {e}"),
                    None,
                );
                return;
            }
        };
        self.net_join_with(Box::new(transport), &format!("relay://{relay_addr}/{code}"));
    }

    /// The transport-agnostic tail of joining a real session.
    pub(crate) fn net_join_with(&mut self, transport: Box<dyn floptle_net::Transport>, what: &str) {
        let transport = Self::net_impair_wrap(transport);
        self.net_impair_note();
        Self::net_assign_scene_owners(&mut self.world, self.dedicated);
        let mut client = self.net_identity_client(transport);
        // `net.join(addr, {timeout = …})` — only ever bounds a waking server
        //; an ordinary join is answered in a round trip.
        if let Some(t) = self.net_join_timeout.take() {
            client.set_join_timeout(std::time::Duration::from_secs_f32(t));
        }
        client.register_scene(&self.world);
        // Which slot is ours depends on the peer id the server assigns —
        // everything is snapshot-driven until the Welcome binds our avatar.
        self.net_client_side_setup(None, false);
        self.net_play_client = Some(client);
        self.console.push(
            floptle_script::LogLevel::Debug,
            format!("🌐 joining {what} — your avatar binds when the server welcomes us"),
            None,
        );
    }

    /// "Test as remote player" (2c): the play world becomes a predicted client
    /// and a hidden authoritative server (full second sim + Lua host) runs
    /// behind the simulated link. Your character predicts locally, the server
    /// re-runs your inputs, divergences rewind-replay — the real netcode feel,
    /// alone, in one editor.
    pub(crate) fn net_play_as_client(&mut self) {
        if !self.playing {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "test as remote player: enter Play mode first".into(),
                None,
            );
            return;
        }
        if self.refuse_second_session("joining the in-editor session") {
            return;
        }
        // The hidden server world: the scene as it stands right now.
        let doc = floptle_scene::to_doc("net-server", &self.world);
        let mut sworld = World::default();
        floptle_scene::spawn_into(&doc, &mut sworld);
        // Harness convenience: every Predicted node belongs to the one joining
        // client (peer 1) — on both sides, so registration + routing agree.
        let assign_owner = |w: &mut World| {
            let preds: Vec<Entity> = w
                .query::<floptle_core::Replicated>()
                .filter(|(_, r)| r.mode == ReplicationMode::Predicted)
                .map(|(e, _)| e)
                .collect();
            for e in preds {
                if let Some(r) = w.get_mut::<floptle_core::Replicated>(e) {
                    r.owner = Some(1);
                }
            }
        };
        assign_owner(&mut sworld);
        assign_owner(&mut self.world);
        // The hidden server's physics: same terrain anchors (identical scene),
        // its own bodies/static colliders from its world. same sim origin as
        // the client's — different origins mean different f32 quantization and
        // the two sims drift apart at the bit level.
        let origin = self.sim.as_ref().map(|s| s.world.origin).unwrap_or_else(|| self.sim_origin_hint());
        let gravity = Self::build_gravity_field(&sworld, origin);
        let layers = self.project.build_layers();
        let terrain_vols = self.terrain_volumes(&layers);
        let mut ssim =
            floptle_physics::Sim::build_layered(&sworld, &terrain_vols, gravity, origin, layers);
        drop(terrain_vols);
        self.add_static_colliders_for_world(&sworld, &mut ssim);
        self.project_physics_into(&mut ssim);
        // Seed the server bodies with the client's live dynamic state (the doc
        // only carries transforms): the session starts mid-play, and a
        // vel-zero server character instantly disagrees with a moving client.
        if let Some(csim) = self.sim.as_ref() {
            let mine: Vec<Entity> = self
                .world
                .query::<Transform>()
                .map(|(e, _)| e)
                .filter(|e| self.world.get::<floptle_core::RigidBody>(*e).is_some())
                .collect();
            let theirs: Vec<Entity> = sworld
                .query::<Transform>()
                .map(|(e, _)| e)
                .filter(|e| sworld.get::<floptle_core::RigidBody>(*e).is_some())
                .collect();
            for (me, them) in mine.iter().zip(theirs.iter()) {
                if let Some(bs) = csim.body_snapshot(me.index()) {
                    ssim.restore_body(them.index(), &bs);
                }
            }
            ssim.writeback_interpolated(&mut sworld, 1.0);
        }
        // Sessions over the simulated link; skew frozen from the current slider.
        let hub = floptle_net::MemoryHub::new();
        hub.set_conditions(self.net_latency_ticks, self.net_loss);
        let mut server = NetSession::server(Box::new(hub.server_endpoint()), self.input_map_hash());
        server.register_scene(&sworld);
        let mut client = NetSession::client(Box::new(hub.connect()), self.input_map_hash());
        client.register_scene(&self.world);
        let predicted = self.net_client_side_setup(Some(1), true);
        if let Some(pe) = predicted {
            // The harness's hidden server needs physics sync force-enabled on
            // its copy of the predicted node too (the setup did the play
            // world's). Same node = same position in Replicated node order.
            let spred: Option<Entity> = {
                let mine: Vec<Entity> = self
                    .world
                    .query::<Transform>()
                    .map(|(e, _)| e)
                    .filter(|e| self.world.get::<floptle_core::Replicated>(*e).is_some())
                    .collect();
                let theirs: Vec<Entity> = sworld
                    .query::<Transform>()
                    .map(|(e, _)| e)
                    .filter(|e| sworld.get::<floptle_core::Replicated>(*e).is_some())
                    .collect();
                mine.iter().position(|e| *e == pe).and_then(|i| theirs.get(i).copied())
            };
            if let Some(se) = spred
                && let Some(r) = sworld.get_mut::<floptle_core::Replicated>(se)
                && !r.physics
            {
                r.physics = true;
            }
        }
        let host = floptle_script::ScriptHost::new();
        host.set_project_root(self.project_root.clone());
        host.set_data_root(self.data_root.clone());
        // The hidden server runs the same controller scripts, so it needs the
        // same action map — its own ScriptHost starts with an empty one, and an
        // empty map resolves every `input.action(...)` to false. The server
        // would then compute a motionless character while the client predicted
        // a moving one: a total desync that looks like rubber-banding.
        host.set_input_map(self.script_host.input_system().borrow().map().clone());
        server.set_tick_dt(self.game_tick.step);
        // The hidden server runs real animators (state machines, no rendering):
        // same clip/controller registries as the editor, its own instances.
        let sanim = {
            let mut a = crate::anim::AnimSystem::default();
            a.rescan(&self.project_root);
            a
        };
        self.net_hidden = Some(HiddenServer {
            session: server,
            world: sworld,
            sim: ssim,
            host,
            peer: 1,
            next_tick: 0,
            history: floptle_net::LagHistory::new(),
            anim: sanim,
        });
        self.net_play_client = Some(client);
        self.net_hub = Some(hub);
        self.net_ghosts = true;
        self.console.push(
            floptle_script::LogLevel::Debug,
            "🎮 you are now a REMOTE PLAYER: predicting locally against a hidden server \
             (clock skew tracks the latency slider live). Orange ghosts = the server's truth."
                .into(),
            None,
        );
    }

    /// Run the hidden server up to its target tick (`client_tick − latency − 1`,
    /// tracked live from the slider): consume the client's replayed input, run
    /// the full authoritative sim (scripts + physics), snapshot back. Raising
    /// the latency slider pauses the server briefly (pipeline refill); lowering
    /// it catches up (≤ 4 ticks per editor tick).
    fn net_hidden_tick(&mut self, client_tick: u64) {
        let target = client_tick.saturating_sub(self.net_latency_ticks + 1);
        for _ in 0..4 {
            let Some(hs) = self.net_hidden.as_mut() else { return };
            if hs.next_tick == 0 {
                hs.next_tick = target.max(1); // first run: start at the skewed clock
            }
            if hs.next_tick > target {
                return; // caught up (or pausing while the pipeline refills)
            }
            let st = hs.next_tick;
            hs.next_tick += 1;
            self.net_hidden_run_one(st);
        }
    }

    /// One authoritative server tick at server-tick `st`.
    fn net_hidden_run_one(&mut self, st: u64) {
        let Some(hs) = self.net_hidden.as_mut() else { return };
        let step = self.game_tick.step;
        hs.session.pump_server(&hs.world, st);
        // The one-script model: the server's `input.*` is the client's
        // replayed input for this tick (single-client harness).
        let inp = hs.session.input_for(hs.peer, st);
        crate::input_actions::apply_net_input_to(&hs.host, &inp);
        hs.host.set_net_state(NetState {
            role: NetRoleState::Server,
            // The in-editor harness has somebody sitting at it, by definition.
            dedicated: false,
            // A hidden local server talks to nobody's relay.
            notice: None,
            peers: hs.session.peers().to_vec(),
            rtt_ms: hs.session.stats(hs.peer).rtt_ms,
            my_peer: None,
            join_state: "joined",
            join_error: None,
            // The hidden harness server is loopback: no relay, no code.
            lobby_code: None,
            identities: Self::mirror_identities(&hs.session),
            receiving: Self::mirror_receiving(&hs.session),
            ..NetState::default()
        });
        hs.host.set_net_owners(Self::collect_net_owners(&hs.world));
        // Feed body state + lend colliders, run scripts (server frame = tick).
        let mut states = HashMap::new();
        for r in hs.sim.body_states() {
            states.insert(r.entity.index(), crate::play::body_state(&r));
        }
        hs.host.set_bodies(states);
        hs.host.set_project_root(self.project_root.clone());
        hs.host.set_data_root(self.data_root.clone());
        hs.host
            .set_colliders(std::mem::take(&mut hs.sim.world.colliders), hs.sim.world.origin);
        hs.host.set_hulls(hs.sim.body_hulls(&hs.world));
        // Dispatch the client intents that arrived by tick start (the pump
        // above), before this tick's scripts — with lag compensation: an rpc
        // stamped `{withInput = true}` gets a rewind scope holding every
        // networked node's pose + synced vars at the tick its sender perceived
        // (their stamp minus that node's interp delay, clamped to the rewind
        // window). `net.rewind(peer, fn)` applies it around the handler's
        // queries (`docs/multiplayer.md` §7).
        for r in hs.session.take_rpcs() {
            let scope = r
                .tick
                .map(|stamp| build_rewind_scope(&hs.world, &hs.session, &hs.history, st, r.sender, stamp));
            hs.host.set_rewind(scope);
            match &r.data {
                Some(data) => hs.host.dispatch_data(&mut hs.world, &r.name, data, r.sender),
                None => hs.host.dispatch_rpc(&mut hs.world, &r.name, &r.args, r.sender),
            }
            hs.host.set_rewind(None);
        }
        let dir = self.project_root.join("scripts");
        let t = st as f32 * step;
        // Server scripts can query animator state (`anim:state()` etc.).
        hs.host.set_anim_info(anim::build_info(&hs.anim));
        hs.host.run(&mut hs.world, &dir, step, t);
        hs.host.run_fixed(&mut hs.world, step, t);
        // Animation runs server-side for real (scripts → anim → physics, the
        // same order as the play loop): `anim:play` transitions actual
        // controllers, scene-binding clips move actual transforms (they
        // replicate as transforms), and clip events fire into server scripts —
        // hit windows are server-authoritative. Poses aren't rendered; the
        // (state, time) per layer replicates and every client samples locally.
        let anim_cmds = hs.host.take_anim_commands();
        let fired = anim::advance_animators(
            &mut hs.anim,
            &mut hs.world,
            &self.mesh_registry,
            step,
            anim_cmds,
            anim::CullBy::Nothing,
        );
        for (eid, func) in fired {
            hs.host.call_function(&mut hs.world, eid, &func);
        }
        for msg in hs.anim.warnings.drain(..) {
            self.console.push(floptle_script::LogLevel::Warn, format!("[server] {msg}"), None);
        }
        hs.sim.world.colliders = hs.host.take_colliders();
        // Terrain edits aren't wired through the hidden-server harness yet (the ghost
        // world has no render/authority terrain of its own) — drop them loudly rather
        // than let the queue grow. Real sessions apply them on each machine normally.
        if !hs.host.take_terrain_ops().is_empty() && !self.net_terrain_warned {
            self.net_terrain_warned = true;
            self.console.push(
                floptle_script::LogLevel::Warn,
                "[server] terrain.* edits aren't supported in the local test harness yet \
                 (they apply normally offline and in real sessions)"
                    .into(),
                None,
            );
        }
        // Apply writes, step physics one tick, publish transforms.
        hs.sim.world.gravity = Self::build_gravity_field(&hs.world, hs.sim.world.origin);
        hs.sim.sync_dynamic_params(&hs.world);
        hs.sim.sync_joints(&mut hs.world);
        hs.sim.sync_surface_friction(&hs.world);
        for (eid, v) in hs.host.take_body_changes() {
            hs.sim.set_body_velocity(eid, floptle_core::math::Vec3::new(v[0], v[1], v[2]));
        }
        for (eid, h) in hs.host.take_body_height_changes() {
            hs.sim.set_body_height(eid, h);
        }
        hs.sim.step_tick(step, None);
        hs.sim.writeback_interpolated(&mut hs.world, 1.0);
        // Server-side session commands from its scripts (rpc/spawn/despawn).
        let mut spawns: Vec<(String, Option<[f64; 3]>, Option<u64>)> = Vec::new();
        for cmd in hs.host.take_net_commands() {
            match cmd {
                NetCmd::Rpc { name, args, to, .. } => {
                    let target = to.map(RpcTarget::Peer).unwrap_or(RpcTarget::All);
                    let _ = hs.session.send_rpc(&name, args, target);
                }
                NetCmd::Send { name, data, to } => {
                    let _ = hs.session.send_data(&name, data, to.map(RpcTarget::Peer).unwrap_or(RpcTarget::All));
                }
                NetCmd::Despawn { eid } => {
                    let ent =
                        hs.world.entity_with::<Transform>(eid);
                    if let Some(e) = ent {
                        hs.session.despawn(&mut hs.world, e);
                        hs.sim.remove_body(eid);
                    }
                }
                NetCmd::SetOwner { eid, owner } => {
                    if let Some(e) = hs.world.entity_with::<Transform>(eid) {
                        hs.session.set_owner(&mut hs.world, e, owner);
                    }
                }
                // Deferred, not handled here: resolving what the path names
                // needs `self` (the prefab registry, the project root) and the
                // hidden server is holding a mutable borrow of it.
                NetCmd::Spawn { path, pos, owner } => spawns.push((path, pos, owner)),
                _ => {}
            }
        }
        // Synced vars + body states → snapshots out.
        let raw = hs.host.collect_synced();
        // Record this tick into the lag-comp history: every networked node's
        // post-tick pose plus its scripts' synced values — the world state
        // `net.rewind` can later re-judge combat against.
        {
            let mut hist: Vec<(u64, floptle_net::HistEntry)> = Vec::new();
            for (nid, e) in hs.session.net_entities() {
                let Some(tr) = hs.world.get::<Transform>(e) else { continue };
                let synced = raw
                    .iter()
                    .filter(|(eid, _, _)| *eid == e.index())
                    .map(|(_, kind, vars)| (kind.clone(), vars.clone()))
                    .collect();
                hist.push((
                    nid,
                    floptle_net::HistEntry {
                        pos: [tr.translation.x, tr.translation.y, tr.translation.z],
                        synced,
                    },
                ));
            }
            hs.history.record(st, hist);
        }
        let ents: HashMap<u32, Entity> =
            hs.world.query::<Transform>().map(|(e, _)| (e.index(), e)).collect();
        let synced = raw
            .into_iter()
            .filter_map(|(eid, kind, vars)| ents.get(&eid).map(|e| (*e, kind, vars)))
            .collect();
        hs.session.update_synced(synced);
        let bstates: floptle_net::BodyStates = hs
            .sim
            .body_states()
            .map(|r| (r.entity, r.vel.to_array(), r.grounded))
            .collect();
        hs.session.update_body_states(bstates);
        hs.session
            .update_anim_states(anim::collect_net_states(&hs.world, &self.mesh_registry, &hs.anim));
        hs.session.tick_server(&hs.world, st);
        // Received events dispatch into the server's scripts. (RPCs are not
        // dispatched here — they wait for the next tick's start, where the
        // colliders are lent and the lag-comp rewind scope can be staged.)
        let events = hs.session.take_events();
        for ev in events {
            match ev {
                NetEvent::PeerJoined(p) => {
                    hs.host.fire_net_event(&mut hs.world, "playerJoined", Some(p), None)
                }
                NetEvent::PeerLeft(p, why) => {
                    hs.host.fire_net_event(&mut hs.world, "playerLeft", Some(p), why.as_deref())
                }
                _ => {}
            }
        }
        // The hidden server renders nothing: drain its cosmetic queues so they
        // don't grow unboundedly. (Animator commands are real now — consumed
        // by the advance above, not drained.)
        let _ = hs.host.take_vfx_commands();
        let _ = hs.host.take_gizmos();
        let _ = hs.host.take_spawn_effects();
        let _ = hs.host.take_model_changes();
        let _ = hs.host.take_mouse_lock();
        if !hs.host.take_scene_requests().is_empty() {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "[server] scene.load isn't supported in the in-editor remote-player harness \
                 yet — host a real (LAN) session to test scene switching"
                    .into(),
                None,
            );
        }
        // Surface server-side script output in the Console, tagged.
        for log in hs.host.drain_logs() {
            self.console.push(log.level, format!("[server] {}", log.msg), log.source);
        }
        self.net_hidden_spawn(spawns);
    }

    /// `net.spawn(...)` from a hidden-server script — the local harness's half
    /// of runtime spawning, so per-player avatars can be tested with one
    /// machine and one keyboard instead of two of each.
    ///
    /// Runs after the tick rather than inside it because resolving what a path
    /// names needs `self`, which the hidden server is holding. The delay is
    /// invisible: the spawn lands before the next tick reads the world, which
    /// is the same guarantee the real host gives.
    fn net_hidden_spawn(&mut self, spawns: Vec<(String, Option<[f64; 3]>, Option<u64>)>) {
        for (path, pos, owner) in spawns {
            let Some(nodes) = self.net_spawn_node_doc(&path, pos) else { continue };
            let Some(hs) = self.net_hidden.as_mut() else { return };
            let ents = hs.session.spawn_subtree(&mut hs.world, &nodes, owner);
            // A runtime spawn simulates immediately on the server, exactly as
            // it does in a real session — otherwise a spawned avatar would
            // stand still here and move over a real link, which is the worst
            // possible way for a harness to differ.
            for e in ents {
                hs.sim.add_body_for(e, &hs.world);
            }
        }
    }

    /// Replicated spawns and despawns materialize live on a client: bodies
    /// register or go, and a spawned mesh gets its GPU import. Runs before
    /// the ownership pass, so a rig this client is about to predict has its
    /// body from the first tick its scripts run.
    fn net_client_materialize(
        &mut self,
        spawned: &[(u64, Entity, Option<floptle_net::PeerId>)],
        despawned: &[u32],
    ) {
        for eid in despawned {
            if let Some(sim) = self.sim.as_mut() {
                sim.remove_body(*eid);
            }
        }
        let mut mesh = false;
        for (_, e, _) in spawned {
            if let Some(sim) = self.sim.as_mut() {
                sim.add_body_for(*e, &self.world);
            }
            mesh |= matches!(
                self.world.get::<floptle_core::Matter>(*e),
                Some(floptle_core::Matter::Mesh { .. })
            );
        }
        let arrived: Vec<Entity> = spawned.iter().map(|(_, e, _)| *e).collect();
        self.add_static_colliders_for(&arrived);
        if mesh {
            self.load_script_swapped_models();
        }
    }

    /// The play world's client tick: ship input, record the prediction, apply
    /// snapshots (others interpolate; our node reconciles + rewind-replays).
    fn net_client_tick(&mut self, tick: u64) {
        let step = self.game_tick.step;
        if self.net_play_client.is_none() {
            return;
        }
        // Read the tick's actions before borrowing the session mutably.
        let ni = self.current_net_input();
        let Some(cs) = self.net_play_client.as_mut() else { return };
        // A rollback session ships its own inputs, at their applied tick and
        // with no stamp offset (`net_rollback_tick`). Sending here too would put
        // the same tick on the wire twice under two different numbering schemes.
        if !cs.is_rollback() {
            cs.send_input(tick, ni.clone());
        }
        // Record this tick's prediction (post-physics state of our node).
        if let (Some((pe, pred)), Some(sim)) = (self.net_predictor.as_mut(), self.sim.as_ref())
            && let Some(bs) = sim.body_snapshot(pe.index()) {
                let rot = self
                    .world
                    .get::<Transform>(*pe)
                    .map(|t| t.rotation.to_array())
                    .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                pred.record(
                    tick,
                    ni,
                    PredictedState {
                        pos: bs.pos.to_array(),
                        rot,
                        vel: bs.vel.to_array(),
                        grounded: bs.grounded,
                    },
                );
            }
        // Poll: snapshots interpolate others + ship the input window.
        cs.tick_client(&mut self.world);
        // The host announced a rollback match (or re-announced it on a roster
        // change): start our driver on the same roster, at the same tick 0.
        // Deferred past this borrow — the restart rebinds the world.
        let rollback_start = cs.take_rollback_start().map(|(peers, delay, seed)| {
            (cs.my_peer().unwrap_or(floptle_net::SERVER), peers, delay, seed)
        });
        // Synced vars from the server land in our scripts.
        for (e, kind, vars) in cs.take_synced() {
            self.script_host.apply_synced(e.index(), &kind, &vars);
        }
        // Networked animators: remote proxies take the server's (state, time)
        // per layer, already delayed onto the interpolation timeline — the
        // local controllers then extrapolate by advancing normally until the
        // next update. Our own predicted node never appears here (its scripts
        // drive its animator locally).
        let anim_updates = cs.take_anim_updates();
        anim::apply_net_states(&mut self.anim, &mut self.world, &self.mesh_registry, anim_updates);
        // Reconcile our own node against authoritative states. On a real link
        // the server ticks in its own clock domain: translate each state's
        // tick back through the exact stamp→local map (correct even across
        // auto-lead nudges), falling back to offset arithmetic (harness: 0).
        let stamp_off = cs.input_stamp_offset();
        let updates: Vec<_> = cs
            .take_predicted_updates()
            .into_iter()
            .map(|(e, stick, state)| {
                let local = cs
                    .local_tick_for_stamp(stick)
                    .unwrap_or(((stick as i64) - stamp_off).max(0) as u64);
                (e, local, state)
            })
            .collect();
        let lead_events = cs.take_lead_events();
        let rpcs = cs.take_rpcs();
        let events = cs.take_events();
        let spawned = cs.take_spawned();
        let despawned = cs.take_despawned();
        let reowned = cs.take_owner_changed();
        let my_peer = cs.my_peer();
        let scene_switch = cs.take_scene_switch();
        for (delta, margin) in lead_events {
            let line = if delta == 0 {
                format!(
                    "🌐 input lead stopped growing at its {}-tick cap — the server's margin \
                     (still {margin}) never answered more lead, so it is mis-measured, not short",
                    floptle_net::MAX_AUTO_LEAD
                )
            } else {
                format!("🌐 input lead retuned by {delta:+} tick(s) — server margin was {margin}")
            };
            self.console.push(floptle_script::LogLevel::Debug, line, None);
        }
        // Replicated spawns/despawns materialize live: bodies register or go,
        // and ownership re-evaluates — a spawn owned by us becomes the
        // predicted avatar (the net.spawn player-avatar flow), everyone
        // else's becomes snapshot-driven. A `net.setOwner` re-runs the same
        // evaluation: being handed a node mid-session is the reconnecting
        // player getting their slot back, and it has to start predicting.
        if !spawned.is_empty() || !despawned.is_empty() || !reowned.is_empty() {
            self.net_client_materialize(&spawned, &despawned);
            let was = self.net_predictor.as_ref().map(|(e, _)| *e);
            let owner = if self.net_hub.is_some() { Some(1) } else { my_peer };
            self.net_client_side_setup(owner, false);
            let now = self.net_predictor.as_ref().map(|(e, _)| *e);
            if now != was && let Some(pe) = now {
                let name = self
                    .world
                    .get::<floptle_core::Name>(pe)
                    .map(|n| n.0.clone())
                    .unwrap_or_else(|| "?".into());
                self.console.push(
                    floptle_script::LogLevel::Debug,
                    format!("🎮 your avatar spawned — predicting \"{name}\""),
                    None,
                );
            }
        }
        for (e, stick, state) in updates {
            let Some((pe, pred)) = self.net_predictor.as_mut() else { continue };
            if e != *pe {
                continue;
            }
            let eid = pe.index();
            // A touch looser than the library default: absorbs camera-yaw
            // integration noise (per-frame vs per-tick smoothing) so only real
            // divergence triggers a correction. 5 mm is invisible.
            let Some(replay) = pred.reconcile(stick, &state, 5e-3) else {
                continue; // prediction confirmed
            };
            // Rewind to the server's word…
            if let Some(sim) = self.sim.as_mut() {
                // The wire carries no turn: a predicted body keeps its own.
                let (orient, ang_vel) = sim
                    .body_snapshot(eid)
                    .map(|s| (s.orient, s.ang_vel))
                    .unwrap_or((floptle_core::math::Quat::IDENTITY, floptle_core::math::Vec3::ZERO));
                sim.restore_body(
                    eid,
                    &BodySnapshot {
                        orient,
                        ang_vel,
                        pos: floptle_core::math::DVec3::from_array(state.pos),
                        vel: floptle_core::math::Vec3::from_array(state.vel),
                        grounded: state.grounded,
                        // The wire state carries no sleep info
                        // — a corrected body starts awake and re-settles on
                        // its own through the replay below, exactly as a
                        // genuinely-at-rest body would within a few ticks.
                        // Unlike the solo-body rollback replay
                        // (`rollback.rs`), a client reconciliation is not a
                        // bit-exact contract with the server to begin with.
                        asleep: false,
                        sleep_time: 0.0,
                        drop_through: 0.0,
                    },
                );
            }
            if let Some(tr) = self.world.get_mut::<Transform>(*pe) {
                tr.translation = floptle_core::math::DVec3::from_array(state.pos);
                tr.rotation = floptle_core::math::Quat::from_array(state.rot);
            }
            // …and replay the unacknowledged inputs through the same script —
            // both hooks, exactly as the tick originally ran (update rides the
            // tick clock for a predicted node), including component writes
            // (e.g. a controller's rig.friction toggle) reaching the body.
            for (rtick, rinput) in replay {
                let rt = rtick as f32 * step;
                crate::input_actions::apply_net_input_to(&self.script_host, &rinput);
                // Body state for the replayed tick: the body's current
                // (being-replayed) state, so node.grounded/vx reads are right.
                if let Some(sim) = self.sim.as_ref()
                    && let Some(bs) = sim.body_snapshot(eid)
                {
                    let mut states = HashMap::new();
                    // up/height: reuse the live values (not part of rollback).
                    if let Some(r) = sim.body_states().find(|r| r.entity.index() == eid) {
                        states.insert(
                            eid,
                            floptle_script::BodyState {
                                vel: bs.vel.to_array(),
                                grounded: bs.grounded,
                                pos: bs.pos.to_array(),
                                ..crate::play::body_state(&r)
                            },
                        );
                    }
                    self.script_host.set_bodies(states);
                }
                // Lend colliders so the replayed hooks can raycast (ground
                // probes!) — a nil raycast mid-replay corrupts grounded /
                // friction logic and the correction never converges. Reclaimed
                // before the body steps.
                if let Some(sim) = self.sim.as_mut() {
                    self.script_host.set_colliders(
                        std::mem::take(&mut sim.world.colliders),
                        sim.world.origin,
                    );
                }
                // Hulls too — the live tick saw them, so the replay must
                // (other bodies at their current pose: the standard tradeoff).
                if let Some(sim) = self.sim.as_ref() {
                    self.script_host.set_hulls(sim.body_hulls(&self.world));
                }
                self.script_host.run_frame_for(&mut self.world, eid, step, rt);
                self.script_host.run_fixed_for(&mut self.world, eid, step, rt);
                if let Some(sim) = self.sim.as_mut() {
                    sim.world.colliders = self.script_host.take_colliders();
                }
                for (id, v) in self.script_host.take_body_changes() {
                    if id == eid && let Some(sim) = self.sim.as_mut() {
                        sim.set_body_velocity(id, floptle_core::math::Vec3::new(v[0], v[1], v[2]));
                    }
                }
                for (id, h) in self.script_host.take_body_height_changes() {
                    if id == eid && let Some(sim) = self.sim.as_mut() {
                        sim.set_body_height(id, h);
                    }
                }
                if let Some(sim) = self.sim.as_mut() {
                    // Component writes (friction etc.) land on the body too.
                    sim.sync_dynamic_params(&self.world);
                    // A swell is read at the replayed tick's own time.
                    let live = sim.water_time();
                    sim.set_water_time(rtick as f64 * step as f64);
                    sim.step_body_tick(eid, step);
                    sim.set_water_time(live);
                    if let Some(bs) = sim.body_snapshot(eid) {
                        let rot = self
                            .world
                            .get::<Transform>(*pe)
                            .map(|t| t.rotation.to_array())
                            .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                        pred.rerecord(
                            rtick,
                            PredictedState {
                                pos: bs.pos.to_array(),
                                rot,
                                vel: bs.vel.to_array(),
                                grounded: bs.grounded,
                            },
                        );
                    }
                }
            }
        }
        // Client-side RPC/event dispatch (onRpc handlers, net.on) — with
        // colliders + hulls lent so handlers can raycast (cosmetic hit FX).
        let dispatching = !rpcs.is_empty() || !events.is_empty();
        if dispatching {
            if let Some(sim) = self.sim.as_mut() {
                self.script_host
                    .set_colliders(std::mem::take(&mut sim.world.colliders), sim.world.origin);
            }
            if let Some(sim) = self.sim.as_ref() {
                self.script_host.set_hulls(sim.body_hulls(&self.world));
            }
        }
        for r in rpcs {
            match &r.data {
                Some(data) => self.script_host.dispatch_data(&mut self.world, &r.name, data, r.sender),
                None => self.script_host.dispatch_rpc(&mut self.world, &r.name, &r.args, r.sender),
            }
        }
        for ev in events {
            match ev {
                NetEvent::Connected => {
                    // Real link (no hub = independent tick clocks): translate
                    // our input stamps into the server's domain, leading it by
                    // the RTT plus a small margin so inputs labeled T arrive
                    // before the server simulates T. The harness's hidden
                    // server slaves to our clock instead — offset stays 0.
                    if self.net_hub.is_none() {
                        let mut my_peer = None;
                        if let Some(cs) = self.net_play_client.as_mut() {
                            my_peer = cs.my_peer();
                            if let Some(wt) = cs.welcome_tick() {
                                let rtt_ticks = (cs.stats(floptle_net::SERVER).rtt_ms / 1000.0
                                    * 60.0)
                                    .ceil() as i64;
                                let offset = wt as i64 + rtt_ticks + 3 - tick as i64;
                                cs.set_input_stamp_offset(offset);
                                // The Welcome-time RTT is a guess (often 0 —
                                // no ping has completed yet): let the session
                                // keep the lead tuned from server margin
                                // feedback instead of trusting it forever.
                                //
                                // not in a rollback session: there the fixed
                                // input delay is the lead, and an adaptive
                                // mechanism shifting stamps underneath it
                                // fights the thing it is meant to help. The
                                // margin stays as a measurement only (§0.5.1).
                                cs.set_auto_input_lead(!cs.is_rollback());
                                self.console.push(
                                    floptle_script::LogLevel::Debug,
                                    format!(
                                        "🌐 connected — input clock leads the server by {} \
                                         tick(s) (rtt {:.0} ms)",
                                        rtt_ticks + 3,
                                        cs.stats(floptle_net::SERVER).rtt_ms
                                    ),
                                    None,
                                );
                            }
                        }
                        // Deferred avatar bind: the Welcome told us who we are
                        // — claim the Predicted node in our slot (peer p owns
                        // scene Predicted node #p+1; #1 is the host's).
                        if let Some(p) = my_peer {
                            let bound = self.net_client_side_setup(Some(p), true);
                            if let Some(pe) = bound {
                                let name = self
                                    .world
                                    .get::<floptle_core::Name>(pe)
                                    .map(|n| n.0.clone())
                                    .unwrap_or_else(|| "?".into());
                                self.console.push(
                                    floptle_script::LogLevel::Debug,
                                    format!(
                                        "🎮 you are peer {p} — predicting \"{name}\" locally"
                                    ),
                                    None,
                                );
                            }
                        }
                    }
                    self.script_host.fire_net_event(&mut self.world, "connected", None, None)
                }
                NetEvent::Disconnected(reason) => self.script_host.fire_net_event(
                    &mut self.world,
                    "disconnected",
                    None,
                    Some(&reason),
                ),
                // A kick is a disconnect the player is owed an explanation for.
                // `net.on("kicked", …)` fires first, so a game can put the
                // words on screen before its own teardown runs.
                NetEvent::Kicked(reason) => {
                    self.console.push(
                        floptle_script::LogLevel::Warn,
                        format!("🌐 removed from the session by the server: {reason}"),
                        None,
                    );
                    self.script_host.fire_net_event(
                        &mut self.world,
                        "kicked",
                        None,
                        Some(&reason),
                    )
                }
                NetEvent::PeerJoined(p) => {
                    self.script_host.fire_net_event(&mut self.world, "playerJoined", Some(p), None)
                }
                NetEvent::PeerLeft(p, why) => {
                    self.script_host.fire_net_event(&mut self.world, "playerLeft", Some(p), why.as_deref())
                }
            }
        }
        if dispatching && let Some(sim) = self.sim.as_mut() {
            sim.world.colliders = self.script_host.take_colliders();
        }
        // The server put the session in a scene (a mid-session switch, or the
        // Welcome naming one we're not in): load it from our project, rebind
        // NetIds against it, and re-bind our avatar/prediction. Until the
        // rebind, the session drops scene-scoped traffic — nothing from the
        // new scene can land on the old world's entities.
        if let Some(scene) = scene_switch {
            if self.switch_scene_during_play(&scene).is_some() {
                Self::net_assign_scene_owners(&mut self.world, self.dedicated);
                // Stale prediction history must not survive into the new scene.
                self.net_predictor = None;
                // Neither may a stale driver. Its nodes belong to the world
                // that just went away: kept, it would drive freed entities and
                // hold their ids in both script filters, which are recomputed
                // just below and would otherwise inherit the ghosts. If the new
                // scene has fighters, a fresh `RollbackStart` is already on its
                // way — the host sends it right behind the scene message.
                self.net_rollback_stop();
                if let Some(cs) = self.net_play_client.as_mut() {
                    cs.rebind_scene(&mut self.world);
                }
                // What the server sent during the swap landed in the rebind —
                // the avatar it spawned for us, typically. Its body registers
                // now, ahead of the bind below: the next tick runs its scripts,
                // and a Predicted rig whose body is a tick behind reads
                // `node.vel` as nil on its owner's first tick.
                let (spawned, despawned) = self
                    .net_play_client
                    .as_mut()
                    .map(|cs| (cs.take_spawned(), cs.take_despawned()))
                    .unwrap_or_default();
                self.net_client_materialize(&spawned, &despawned);
                self.voice_rebind_scene();
                let owner = if self.net_hub.is_some() { Some(1) } else { my_peer };
                let was = self.net_predictor.as_ref().map(|(e, _)| *e);
                self.net_client_side_setup(owner, false);
                // The Welcome bound a slot by the hosted convention; what the
                // server sent during the swap (a dedicated server's slot
                // handout, an avatar spawned for us) can name another node.
                // Said out loud, or the earlier line stands as the answer.
                let now = self.net_predictor.as_ref().map(|(e, _)| *e);
                if now != was && let Some(pe) = now {
                    let name = self
                        .world
                        .get::<floptle_core::Name>(pe)
                        .map(|n| n.0.clone())
                        .unwrap_or_else(|| "?".into());
                    self.console.push(
                        floptle_script::LogLevel::Debug,
                        format!("🎮 the server's scene binds you to \"{name}\" — predicting it locally"),
                        None,
                    );
                }
            } else {
                // We can't load what the server is playing — leaving is the
                // only honest option (staying = a frozen desynced world).
                self.net_stop("the server switched to a scene this project doesn't have");
            }
        }
        // Additive layers the server loaded or unloaded: load the same scene
        // and number its Networked nodes the server's way, or take it away.
        self.net_client_apply_layers(my_peer);
        if let Some((me, peers, delay, seed)) = rollback_start {
            self.net_rollback_start(me, peers, delay, seed);
        }
        // Smooth the visual correction.
        if let Some((_, pred)) = self.net_predictor.as_mut() {
            pred.decay_error();
        }
        // Mirror client state into Lua.
        let (rtt, my_peer) = self
            .net_play_client
            .as_ref()
            .map(|c| (c.stats(floptle_net::SERVER).rtt_ms, c.my_peer()))
            .unwrap_or((0.0, None));
        // The half a lobby screen actually needs: joining does not block, so
        // role says Client from the frame net.join was called — whether or not
        // that code matched any lobby. This is what separates "not yet" from
        // "never", which elapsed time cannot.
        let (join_state, join_error) = match self.net_play_client.as_ref().map(|c| c.join_state()) {
            Some(floptle_net::JoinState::Joined) => ("joined", None),
            Some(floptle_net::JoinState::Refused(why)) => ("refused", Some(why.clone())),
            Some(floptle_net::JoinState::Connecting) => ("connecting", None),
            // The lobby is real and its box is waking. The detail is the
            // relay's words and a game can render it directly.
            Some(floptle_net::JoinState::Starting(d)) => ("starting", Some(d.clone())),
            None => ("offline", None),
        };
        self.script_host.set_net_state(NetState {
            role: NetRoleState::Client,
            // A client is somebody's machine, always.
            dedicated: false,
            // The relay's word to the host; a client is not one.
            notice: None,
            peers: Vec::new(),
            rtt_ms: rtt,
            my_peer,
            join_state,
            join_error,
            // A joiner already knows the code — they typed it. It is the host's
            // to publish, so this stays None rather than echoing it back.
            lobby_code: None,
            // Identity is the server's conclusion about a peer, so a client
            // holds none. `net.identity` answers `verified = false` here rather
            // than repeating whatever the client would like to be true.
            identities: HashMap::new(),
            receiving: self.net_play_client.as_ref().map(Self::mirror_receiving).unwrap_or_default(),
            // A joiner lists nothing; the session is the host's.
            ..NetState::default()
        });
        self.script_host.set_net_owners(Self::collect_net_owners(&self.world));
    }

    /// Static colliders for an arbitrary world (the hidden server's) — same
    /// logic as the play world's builder.
    pub(crate) fn add_static_colliders_for_world(
        &self,
        world: &World,
        sim: &mut floptle_physics::Sim,
    ) {
        use floptle_core::math::{Mat4, Vec3};
        use floptle_core::Matter;
        let mut ents: Vec<Entity> = world
            .query::<floptle_core::Collidable>()
            .map(|(e, _)| e)
            .filter(|e| world.get::<floptle_core::RigidBody>(*e).is_none())
            .collect();
        for (e, _) in world.query::<floptle_core::MeshCollider>() {
            if !ents.contains(&e) && world.get::<floptle_core::RigidBody>(e).is_none() {
                ents.push(e);
            }
        }
        for e in ents {
            let wt = floptle_core::world_transform(world, e);
            let anchor = wt.translation;
            let s = wt.scale;
            let layer = sim.tag_for(world, e);
            match world.get::<Matter>(e) {
                Some(Matter::Mesh { asset_path }) => {
                    let path = asset_path.clone();
                    // Project-resolved — see `Editor::add_static_colliders`.
                    let file = crate::project::resolve_asset_path(&self.project_root, &path);
                    let Ok(model) = floptle_assets::gltf_import::geometry(&file) else {
                        continue;
                    };
                    let m = Mat4::from_scale_rotation_translation(s, wt.rotation, Vec3::ZERO);
                    let mut verts: Vec<Vec3> = Vec::new();
                    let mut indices: Vec<u32> = Vec::new();
                    for part in &model.parts {
                        let base = verts.len() as u32;
                        verts.extend(
                            part.mesh.vertices.iter().map(|v| m.transform_point3(Vec3::from(v.pos))),
                        );
                        indices.extend(part.mesh.indices.iter().map(|i| i + base));
                    }
                    sim.add_static_mesh(anchor, &verts, &indices, layer);
                }
                // Map meshes collide as their exact kernel triangulation, same
                // as the local play sim (play.rs) — server truth matches visuals.
                Some(Matter::MapMesh { id }) => {
                    let Some(mesh) = self.maps.meshes.get(id) else { continue };
                    let m = Mat4::from_scale_rotation_translation(s, wt.rotation, Vec3::ZERO);
                    // Through the same builder the play sim uses, per-face
                    // material slots included — a hit's `material` has to mean
                    // the same thing on the server as it does offline.
                    let (verts, indices, tri_slot, slots) =
                        crate::map_edit::map_collision_geometry(mesh, m);
                    if indices.len() >= 3 {
                        sim.add_static_mesh_labelled(
                            anchor, &verts, &indices, &tri_slot, slots, layer,
                        );
                    }
                }
                // Tilemaps: the same merged boxes the play sim builds, through the
                // same function — server truth matches what the client walks on.
                Some(m @ Matter::Tilemap { .. }) => {
                    crate::tile_edit::add_tilemap_colliders(sim, &self.tiles, &wt, m, layer);
                }
                Some(Matter::Primitive { shape, .. }) => match shape {
                    floptle_core::Shape::Cube => {
                        sim.add_static_box(
                            anchor,
                            Vec3::new(0.7 * s.x, 0.7 * s.y, 0.7 * s.z),
                            wt.rotation,
                            layer,
                        );
                    }
                    floptle_core::Shape::Plane => {
                        // The plane quad is flat in Z: a thin box collider.
                        sim.add_static_box(
                            anchor,
                            Vec3::new(0.7 * s.x, 0.7 * s.y, 0.02 * s.z.max(1.0)),
                            wt.rotation,
                            layer,
                        );
                    }
                    floptle_core::Shape::Sphere => {
                        sim.add_static_sphere(anchor, 0.85 * s.max_element(), layer);
                    }
                    floptle_core::Shape::Capsule => {
                        let up = wt.rotation * Vec3::Y;
                        sim.add_static_capsule(anchor, up, 0.5 * s.y, 0.5 * s.x.max(s.z), layer);
                    }
                },
                _ => {}
            }
        }
    }

    /// Tear the in-editor session down (Stop, `net.leave()`, or the panel).
    pub(crate) fn net_stop(&mut self, why: &str) {
        // Before the early-out: a driver holds physics bodies away from the
        // whole-world step, and leaving one behind would freeze the fighters
        // with nothing left to advance them.
        self.net_rollback_stop();
        // Ahead of the early-out: a code with no session behind it is the one
        // state that must never survive a stop, and this path is reached with
        // no session precisely when something went wrong on the way up.
        self.net_lobby_code = None;
        self.net_listing_refused = None;
        self.net_ident = Default::default();
        // Also ahead of the early-out: the microphone must close when the
        // session does, whatever state the session got into. A live mic left
        // open after a failed host is the one bug in this feature nobody would
        // notice from inside the game.
        self.voice_shutdown();
        if self.net_server.is_none() && self.net_client.is_none() && self.net_play_client.is_none()
        {
            return;
        }
        self.net_server = None;
        self.net_client = None;
        self.net_play_client = None;
        self.net_hidden = None;
        self.net_predictor = None;
        self.net_remote_predicted.clear();
        self.net_lobby_code = None;
        self.net_history = floptle_net::LagHistory::new();
        self.net_hub = None;
        self.net_scene_doc = None;
        self.script_host.set_frame_filter(std::collections::HashSet::new());
        // No session, no driver: a stale entry here would keep skipping an
        // unrelated node's tick passes once the allocator reused its index.
        self.script_host.set_driver_filter(std::collections::HashSet::new());
        // Back to offline rules: extra player slots idle again (this also
        // clears the session's script filter for everything else).
        if self.playing {
            self.net_apply_offline_slots();
        } else {
            self.script_host.set_script_filter(std::collections::HashSet::new());
        }
        self.script_host.clear_net_state();
        self.script_host.set_net_state(NetState::default());
        self.script_host.set_net_owners(HashMap::new());
        self.console.push(
            floptle_script::LogLevel::Debug,
            format!("🌐 session ended ({why})"),
            None,
        );
    }

    /// `net.spawn(path, {...})`: load a scene asset, spawn its first node as a
    /// replicated runtime object (position/owner overrides applied).
    fn net_spawn_path(&mut self, path: &str, pos: Option<[f64; 3]>, owner: Option<u64>) {
        if self.net_server.is_none() {
            return;
        }
        let Some(nodes) = self.net_spawn_node_doc(path, pos) else { return };
        let mesh = nodes.iter().any(|n| matches!(n.matter, floptle_scene::MatterDoc::Mesh { .. }));
        let s = self.net_server.as_mut().unwrap();
        let ents = s.spawn_subtree(&mut self.world, &nodes, owner);
        // A spawned mesh needs its GPU import like any script-swapped model.
        if mesh {
            self.load_script_swapped_models();
        }
        // Runtime spawns simulate immediately: register live physics bodies —
        // for every node in the subtree, since a rig's collider is as likely to
        // be on a child as on the root.
        for &e in &ents {
            if let Some(sim) = self.sim.as_mut() {
                sim.add_body_for(e, &self.world);
            }
        }
        self.add_static_colliders_for(&ents);
        // A remote player's avatar (`net.spawn(..., { owner = peer })` +
        // Predicted): its scripts run with the owner's replayed input, not
        // the host's keyboard.
        let mut bound = false;
        for &e in &ents {
            if let Some(rep) = self.world.get::<floptle_core::Replicated>(e)
                && rep.mode == ReplicationMode::Predicted
                && let Some(p) = rep.owner
            {
                self.net_remote_predicted.push((e, p));
                bound = true;
            }
        }
        if bound {
            self.net_apply_host_filters();
        }
    }

    /// Resolve what `net.spawn(path)` names into the subtree that will be
    /// spawned, positioned. Shared by the real host and the local harness, so
    /// the two cannot drift about what a path means.
    ///
    /// Returns the subtree root-first, with parent links renumbered against the
    /// returned vector. A path naming several roots contributes the first root
    /// and everything under it: `net.spawn` spawns one thing, and which thing
    /// should not depend on how many others happen to sit beside it in the file.
    fn net_spawn_node_doc(
        &mut self,
        path: &str,
        pos: Option<[f64; 3]>,
    ) -> Option<Vec<floptle_scene::NodeDoc>> {
        // Accepts a scene file or a prefab — by name ("bullet") or path
        // ("prefabs/bullet.prefab.ron").
        let all = if path.ends_with(floptle_scene::PREFAB_EXT)
            || self.resolve_prefab_request(path).is_some()
        {
            let full = self
                .resolve_prefab_request(path)
                .unwrap_or_else(|| self.project_root.join(path));
            match crate::prefab::load_prefab_docs(&full) {
                Ok(docs) => docs,
                Err(e) => {
                    self.console.push(
                        floptle_script::LogLevel::Warn,
                        format!("net.spawn(\"{path}\"): {e}"),
                        None,
                    );
                    return None;
                }
            }
        } else {
            let full = self.project_root.join(path);
            match floptle_vfs::read_to_string(&full)
                .map_err(|e| e.to_string())
                .and_then(|s| floptle_scene::from_ron(&s).map_err(|e| e.to_string()))
            {
                Ok(d) => d.nodes,
                Err(e) => {
                    self.console.push(
                        floptle_script::LogLevel::Warn,
                        format!("net.spawn(\"{path}\"): {e}"),
                        None,
                    );
                    return None;
                }
            }
        };
        let by_id = floptle_scene::node_id_positions(&all);
        let Some(root) =
            (0..all.len()).find(|&i| floptle_scene::resolve_parent(&all[i], &by_id).is_none())
        else {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!("net.spawn(\"{path}\"): no nodes in it"),
                None,
            );
            return None;
        };
        let mut nodes = floptle_scene::subtree_from(&all, root);
        if let Some(p) = pos
            && let Some(first) = nodes.first_mut()
        {
            first.transform.translation = p;
        }
        Some(nodes)
    }

    /// Ghost gizmos: cyan = where a ghost client believes every replicated
    /// node is (2b hosting); orange = the hidden server's authoritative truth
    /// (2c play-as-client — the gap to your character is your prediction).
    pub(crate) fn net_ghost_gizmos(&mut self) {
        if !self.net_ghosts {
            return;
        }
        let ghost = |w: &World, color: [f32; 3], out: &mut Vec<floptle_script::GizmoCmd>| {
            for (e, _) in w.query::<floptle_core::Replicated>() {
                if let Some(tr) = w.get::<Transform>(e) {
                    out.push(floptle_script::GizmoCmd::Sphere {
                        center: [
                            tr.translation.x as f32,
                            tr.translation.y as f32,
                            tr.translation.z as f32,
                        ],
                        radius: 0.45,
                        color,
                    });
                }
            }
        };
        let mut out = Vec::new();
        if let Some((_, cw)) = &self.net_client {
            ghost(cw, [0.25, 0.9, 1.0], &mut out);
        }
        if let Some(hs) = &self.net_hidden {
            ghost(&hs.world, [1.0, 0.6, 0.15], &mut out);
        }
        self.script_gizmos.extend(out);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    /// **A refused second session says which one you are already in.**
    ///
    /// Refusing is correct — a second session must not tear down the first —
    /// and refusing in silence was the bug. Five call sites returned with no
    /// console entry, so a script that called `net.host` twice got a no-op it
    /// could not tell from success, because `net.role()` reads the same either
    /// way. `floptle run --join` is where it surfaced: it printed "the reason
    /// is in the log above" pointing at an empty log.
    ///
    /// The two cases are asserted to differ, because "you are already in a
    /// session" is the message that does not help — which of the two you are in
    /// is what tells you what to do about it.
    #[test]
    fn a_second_session_is_refused_with_which_one_you_are_already_in() {
        let hosting = second_session_reason(true, false).expect("hosting is a refusal");
        let client = second_session_reason(false, true).expect("a client is a refusal");
        assert!(hosting.contains("HOSTING"), "{hosting}");
        assert!(client.contains("CLIENT"), "{client}");
        assert_ne!(hosting, client, "which session you are in is the actionable half");
        // Both name the way out, or the message is a dead end.
        assert!(hosting.contains("net.leave()"), "{hosting}");
        assert!(client.contains("net.leave()"), "{client}");
        // …and a peer in no session is not refused at all.
        assert_eq!(second_session_reason(false, false), None);
        // Hosting wins the description when somehow both are set: it is the one
        // that owns the world.
        assert_eq!(second_session_reason(true, true), Some(hosting));
    }

    /// **`net.host{}` on a joined client is refused, and the session it has
    /// is kept.** The loopback hub had no door: the call stood the hub up
    /// beside the live client, and from then on the client predicted whichever
    /// avatar peer 1 owns — somebody else's — while its own never ran. A
    /// `mode = "host"` param left set on the joining machine's Game node was
    /// the whole bug, and nothing named it.
    #[test]
    fn hosting_while_joined_is_refused_and_the_session_is_kept() {
        let mut ed = crate::Editor { playing: true, ..Default::default() };
        let hub = floptle_net::MemoryHub::new();
        ed.net_play_client = Some(floptle_net::NetSession::client(
            Box::new(hub.connect()),
            ed.input_map_hash(),
        ));
        ed.net_start_hosting();
        assert!(ed.net_hub.is_none(), "a loopback hub was created beside the live session");
        assert!(ed.net_server.is_none());
        assert!(ed.net_play_client.is_some(), "the refusal tore down the session it was protecting");
        let said: Vec<&str> = ed.console.entries.iter().map(|e| e.msg.as_str()).collect();
        assert!(
            said.iter().any(|m| m.starts_with("net.host{}") && m.contains("CLIENT") && m.contains("net.leave()")),
            "the refusal did not say which session this is or the way out: {said:?}"
        );
        // The same door for the ghost-client button, which hosts first.
        ed.net_join_local();
        assert!(ed.net_hub.is_none() && ed.net_client.is_none());
    }

    /// **The joiner's spectating line is a warning only when there is
    /// something to fix.** A scene with no authored slot spawns its avatars,
    /// and one round trip of spectating is its normal state — as a warning it
    /// counted against every joiner in `floptle run`'s tally. A scene whose
    /// slots are all taken is the one-`Player` platformer with a friend in
    /// it, and nothing else will ever say the friend has nothing to control.
    #[test]
    fn spectating_is_a_warning_only_when_a_slot_is_missing() {
        let (level, line) = spectating_notice(true);
        assert_eq!(level, floptle_script::LogLevel::Warn);
        assert!(line.contains("net.spawn") && line.contains("slot"), "{line}");
        let (level, line) = spectating_notice(false);
        assert_eq!(level, floptle_script::LogLevel::Debug);
        assert!(line.contains("net.spawn"), "{line}");
    }

    /// **The 🌐 panel routes a Floptle Cloud code by its region letter.** It
    /// sent every code to the one host in its relay field, which worked only
    /// while that host and `us-east.relay.fopull.com` shared an address; the
    /// day a second region opens, every join to it through the panel fails
    /// with "no lobby". `cloud://` is the form the engine already routes; a
    /// `host:port` is somebody's own relay and keeps the old form.
    #[test]
    fn the_panel_joins_a_cloud_code_through_its_region() {
        assert_eq!(lobby_join_target("cloud", "UABCDE"), "cloud://UABCDE");
        assert_eq!(lobby_join_target("", " uabcde "), "cloud://uabcde");
        assert_eq!(lobby_join_target("cloud:us-east", "UABCDE"), "cloud://UABCDE");
        assert_eq!(lobby_join_target("10.0.0.5:7788", "ABCDE"), "relay://10.0.0.5:7788/ABCDE");
        assert_eq!(lobby_join_target(" relay.example:7788 ", "ABCDE"), "relay://relay.example:7788/ABCDE");
        // `cloud` typed as a hostname was `relay://cloud/CODE`, which the
        // engine rejects as a host called "cloud".
        assert!(!lobby_join_target("cloud", "UABCDE").starts_with("relay://"));
    }

    /// **`net.join` and `floptle run --join` spell an address the same way.**
    ///
    /// The help text and every error message here use `quic://host:port`, and
    /// `net.join` strips that scheme itself before calling in — so a person who
    /// copied the spelling out of the help got `quic://quic://127.0.0.1:30040`
    /// handed to the resolver, and a DNS failure naming a hostname they never
    /// typed. Both spellings have to work, and the bare one has to be left
    /// exactly alone.
    #[test]
    fn a_join_address_takes_both_spellings() {
        assert_eq!(quic_addr("quic://127.0.0.1:30040"), "127.0.0.1:30040");
        assert_eq!(quic_addr("127.0.0.1:30040"), "127.0.0.1:30040");
        assert_eq!(quic_addr("quic://us-east-1.fleet.fopull.com:30017"), "us-east-1.fleet.fopull.com:30017");
        // Only the leading scheme, and only once: a host that happens to
        // contain the text is not rewritten.
        assert_eq!(quic_addr("quic://quic://1.2.3.4:9"), "quic://1.2.3.4:9");
        assert_eq!(quic_addr("relay://code"), "relay://code", "another scheme is not ours");
        assert_eq!(quic_addr(""), "");
    }

    use floptle_core::{Replicated, ReplicationMode};

    use super::*;

    /// The seam both blocking join-path bugs lived in: a client's `Rollback`
    /// fighters were treated as ordinary snapshot-driven strangers, so their
    /// bodies were parked (`step_body` early-returns on an inactive body ⇒ the
    /// fighter never moves), and the filter was assigned rather than unioned,
    /// so whichever of this and the rollback start ran last erased the other.
    /// Neither is visible in a headless driver test, and both surface on the
    /// first real two-machine match.
    fn scene() -> (Vec<(Entity, Replicated)>, Vec<Entity>) {
        let mut w = World::default();
        let mk = |w: &mut World| w.spawn();
        // #0 an authority prop, #1/#2 the two fighters, #3 a var-only door,
        // #4 this client's predicted avatar.
        let es: Vec<Entity> = (0..5).map(|_| mk(&mut w)).collect();
        let reps = vec![
            (es[0], Replicated { mode: ReplicationMode::Authority, ..Default::default() }),
            (es[1], Replicated { mode: ReplicationMode::Rollback, ..Default::default() }),
            (es[2], Replicated { mode: ReplicationMode::Rollback, ..Default::default() }),
            (
                es[3],
                Replicated {
                    mode: ReplicationMode::Authority,
                    transform: false,
                    physics: false,
                    ..Default::default()
                },
            ),
            (
                es[4],
                Replicated {
                    mode: ReplicationMode::Predicted,
                    owner: Some(7),
                    ..Default::default()
                },
            ),
        ];
        (reps, es)
    }

    #[test]
    fn a_joined_client_keeps_its_rollback_fighters_awake() {
        let (reps, es) = scene();
        let roll: HashSet<u32> = [es[1].index(), es[2].index()].into_iter().collect();
        let plan = plan_client_side(&reps, Some(7), &roll);

        assert!(
            !plan.park.contains(&es[1].index()) && !plan.park.contains(&es[2].index()),
            "a rollback fighter's body must stay active on every peer — the driver steps it"
        );
        assert!(plan.park.contains(&es[0].index()), "the authority prop is still snapshot-driven");
        assert_eq!(plan.predicted, Some(es[4]), "our own avatar is still found");
        // Both halves of the filter, not just the half whoever ran last owned.
        assert!(plan.skip.contains(&es[0].index()), "the session's authority skip survived");
        assert!(
            plan.dskip.contains(&es[1].index()) && plan.dskip.contains(&es[2].index()),
            "the driver's fighters run their TICKS under it, not under the global pass"
        );
        // not in `skip`. That set gates every pass including
        // `lateUpdate`, which no driver replays — so a fighter that wrote its
        // model yaw there silently stopped, in net play only, with no error.
        assert!(
            !plan.skip.contains(&es[1].index()) && !plan.skip.contains(&es[2].index()),
            "a driver-owned node keeps its late pass — it is still locally simulated"
        );
        assert!(!plan.skip.contains(&es[3].index()), "a var-only node still runs everywhere");
        let fskip = plan.fskip.expect("a frame filter is owed");
        assert!(fskip.contains(&es[4].index()), "the avatar's update moves to the tick clock");
        assert!(
            !fskip.contains(&es[1].index()),
            "a fighter's frame pass is the driver set's business, not this one's"
        );
    }

    /// The mid-match re-run: a replicated spawn arrives, this runs again, and
    /// nothing about the fighters may change.
    #[test]
    fn a_replicated_spawn_mid_match_does_not_disturb_the_fighters() {
        let (reps, es) = scene();
        let roll: HashSet<u32> = [es[1].index(), es[2].index()].into_iter().collect();
        let first = plan_client_side(&reps, Some(7), &roll);
        let again = plan_client_side(&reps, Some(7), &roll);
        assert_eq!(first, again, "re-running the join setup must be idempotent");
    }

    /// Before `RollbackStart` lands there is no driver, and a fighter must park
    /// like anything else — otherwise it falls, walks, or gets hit under local
    /// input during the frames between joining and the match starting, and
    /// nothing ever puts it back.
    #[test]
    fn before_the_driver_engages_a_rollback_node_parks_like_any_other() {
        let (reps, es) = scene();
        let plan = plan_client_side(&reps, Some(7), &HashSet::new());
        assert!(
            plan.park.contains(&es[1].index()) && plan.park.contains(&es[2].index()),
            "with no driver running, a rollback node is just another synced node"
        );
    }

    /// A pure-`Authority` client — no avatar, no rollback — must come out of
    /// this exactly as it always did, frame filter untouched.
    #[test]
    fn a_plain_authority_client_is_unchanged() {
        let (reps, es) = scene();
        let plan = plan_client_side(&reps, None, &HashSet::new());
        assert_eq!(plan.predicted, None, "nothing here is ours");
        assert_eq!(plan.fskip, None, "no frame filter is owed, so none is written");
        assert!(plan.park.contains(&es[4].index()), "an unowned avatar is snapshot-driven");
    }
}

/// `wss://host:port/CODE` → the leg's URL and the lobby code.
fn split_ws_target(addr: &str) -> Option<(String, String)> {
    let (scheme, rest) = addr.split_once("://")?;
    let (host, code) = rest.trim_end_matches('/').rsplit_once('/')?;
    (!host.is_empty() && !code.is_empty()).then(|| (format!("{scheme}://{host}/"), code.to_string()))
}

impl Editor {
    /// Join a relay lobby over the relay's WebSocket leg — how a page joins,
    /// since it cannot speak QUIC. On the desktop only plain `ws://` is
    /// spoken, for testing a relay's browser leg; a desktop game joins over
    /// QUIC.
    pub(crate) fn net_join_ws(&mut self, url: &str, code: &str) {
        let what = format!("net.join(\"{url}{code}\")");
        if !self.playing {
            self.console.push(floptle_script::LogLevel::Warn, "net.join: enter Play mode first".into(), None);
            return;
        }
        if self.refuse_second_session(&what) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if url.starts_with("wss://") {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!("{what}: the desktop joins a relay over QUIC — relay://host:port/{code}"),
                None,
            );
            return;
        }
        match floptle_net::ws::WsClient::connect(url) {
            Ok(leg) => {
                let transport = floptle_net::RelayClient::join_over(Box::new(leg), code);
                self.net_join_with(Box::new(transport), &format!("{url}{code}"));
            }
            Err(e) => self.console.push(floptle_script::LogLevel::Warn, format!("{what}: {e}"), None),
        }
    }
}

/// **Networking in a browser: joining, not hosting.**
///
/// A page cannot open a UDP socket, so it speaks neither transport the
/// desktop hosts over. It joins a relay lobby over the relay's WebSocket leg
/// instead ([`Editor::net_join_ws`], and `cloud://CODE` through the region's
/// browser leg). It cannot host: hosting in a page would need the relay to
/// carry the host's leg too, and nobody should run a game server in a browser
/// tab. A desktop build or a dedicated server hosts; a page joins it.
///
/// Each refusal names the call it refused, because "net.host did nothing" is
/// the report this exists to prevent.
#[cfg(target_arch = "wasm32")]
impl Editor {
    fn net_page_cannot(&mut self, call: &str, instead: &str) {
        self.console.push(floptle_script::LogLevel::Warn, format!("{call}: {instead} — see docs/web-export.md"), None);
    }

    pub(crate) fn net_host_quic(&mut self, port: u16) {
        self.net_page_cannot(
            &format!("net.host{{port = {port}}}"),
            "a browser build cannot host; a desktop build or a dedicated server hosts, and the page joins it",
        );
    }

    pub(crate) fn net_host_relay(&mut self, relay_addr: &str) {
        self.net_page_cannot(
            &format!("net.host{{relay = \"{relay_addr}\"}}"),
            "a browser build cannot host; a desktop build or a dedicated server hosts, and the page joins it",
        );
    }

    pub(crate) fn net_join_quic(&mut self, addr: &str) {
        self.net_page_cannot(
            &format!("net.join(\"quic://{addr}\")"),
            "a page cannot speak QUIC, so it cannot join a server directly — join a relay lobby with \
             cloud://CODE or wss://relay:port/CODE",
        );
    }

    pub(crate) fn net_join_relay(&mut self, relay_addr: &str, code: &str) {
        self.net_page_cannot(
            &format!("net.join(\"relay://{relay_addr}/{code}\")"),
            "that is the relay's QUIC address, which a page cannot speak — join its browser leg with \
             wss://relay:port/CODE (the relay's --ws-port)",
        );
    }
}

impl Editor {
    /// Does this project carry a Floptle Cloud game key, and if not, why that
    /// matters and what to do.
    ///
    /// **Answered locally, on purpose.** A managed relay refuses a keyless host
    /// with a good sentence, but a developer only reads it if they can reach
    /// the relay — and "I have not connected my project yet" is a state the
    /// engine can see without asking anybody. Left to the network it surfaces
    /// as a connection failure on a plane, behind a firewall, or in a headless
    /// harness, about a project that was never connected in the first place.
    ///
    /// The URL is prefilled with the project's own name, because the register
    /// form takes it and typing it twice is a step nobody needs.
    pub(crate) fn cloud_key_or_reason(&self) -> Result<(), String> {
        if self.project.cloud.as_ref().is_some_and(|c| c.is_connected()) {
            return Ok(());
        }
        let name = self
            .project
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                self.project_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let url = if name.is_empty() {
            "https://fopull.com/cloud".to_string()
        } else {
            format!("https://fopull.com/cloud?game={name}")
        };
        Err(format!(
            "net.host{{ relay = \"cloud\" }}: this project has no Floptle Cloud game key, so \
             there is nothing to host it under. Register the game at {url}, then paste the key \
             into Project settings ⏵ Networked ⏵ Game key.\n  \
             Hosting on your own machine needs no key: net.host{{ port = 30040 }}, or \
             net.host{{ relay = \"<your relay>\" }}."
        ))
    }

    /// Resolve `net.host{ relay = "cloud" }` to a real managed relay address.
    ///
    /// Accepts `"cloud"` — the nearest region this build may host on — and
    /// `"cloud:<region-id>"`, which pins one. Pinning needs no new option key
    /// because a relay is already a string, and a developer testing how their
    /// game feels from Frankfurt should not have to wait for an API to grow a
    /// field.
    ///
    /// **A region that is not `up` is never chosen.** `planned` is the honest
    /// state of a region whose boxes exist but which nobody has joined across a
    /// real network, and a client caches this list for a day — so hosting on
    /// one would keep sending players at an unproven relay long after somebody
    /// noticed. Refusing here, with words, is the difference between "not yet"
    /// and a lobby nobody can join.
    fn cloud_relay_addr(&mut self, ask: &str) -> Result<String, String> {
        Self::pick_cloud_relay(&Self::cloud_regions(), ask)
    }

    /// [`Self::cloud_relay_addr`]'s decision, with the list handed in.
    ///
    /// Split from the fetch on purpose: the fetch touches the network and the
    /// disk, and the decision is the part with rules in it — which region is
    /// live, what a pin means, what to say when neither works. The guards drive
    /// this against a fixture, so they test the sentences a developer will
    /// actually read rather than testing whether fopull.com answered.
    fn pick_cloud_relay(
        regions: &floptle_account::Regions,
        ask: &str,
    ) -> Result<String, String> {
        let pinned = ask.trim().strip_prefix("cloud").and_then(|r| {
            let r = r.trim_start_matches(':').trim();
            (!r.is_empty()).then_some(r)
        });
        if let Some(id) = pinned {
            let Some(region) = regions.by_id(id) else {
                let known: Vec<&str> = regions.regions.iter().map(|r| r.id.as_str()).collect();
                return Err(format!(
                    "net.host{{ relay = \"cloud:{id}\" }}: no Floptle Cloud region called \
                     \"{id}\". This build knows: {}. Plain `relay = \"cloud\"` picks one for you.",
                    known.join(", ")
                ));
            };
            if !region.is_live() {
                return Err(format!(
                    "net.host{{ relay = \"cloud:{id}\" }}: {} is not open yet (it reads \
                     \"{}\"). Pick another region, or use `relay = \"cloud\"`.",
                    region.name, region.status
                ));
            }
            return Ok(region.relay.clone());
        }
        // **The nearest region, of which there is currently one.** When there
        // are two this is where an RTT probe belongs; building one now would be
        // an unexercised code path choosing between a list of length one, which
        // is how a latency probe ships broken. It picks the first live region
        // and says so plainly instead.
        match regions.live().next() {
            Some(r) => Ok(r.relay.clone()),
            None => Err(
                "net.host{ relay = \"cloud\" }: no Floptle Cloud region is open yet. Host \
                 directly (`net.host{ port = 7777 }`), run your own relay (floptle-relay), or \
                 see fopull.com/cloud."
                    .into(),
            ),
        }
    }

    /// The relay a `cloud://` lobby code belongs to, from its first letter.
    pub(crate) fn cloud_relay_for_code(code: &str) -> Result<String, String> {
        Self::relay_for_code(&Self::cloud_regions(), code)
    }

    /// [`Self::cloud_relay_for_code`]'s decision, with the list handed in.
    fn relay_for_code(
        regions: &floptle_account::Regions,
        code: &str,
    ) -> Result<String, String> {
        let Some(letter) = code.chars().next() else {
            return Err("net.join(\"cloud://…\"): that is not a lobby code — it is empty".into());
        };
        match regions.by_letter(letter) {
            Some(r) => Ok(r.relay.clone()),
            None => Err(format!(
                "net.join(\"cloud://{code}\"): no Floptle Cloud region uses codes starting \
                 \"{letter}\". Check the code — a managed code is six characters and the first \
                 one names the region."
            )),
        }
    }

    /// Where a page joins a Floptle Cloud lobby: the region's browser leg.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn browser_relay_for_code(
        regions: &floptle_account::Regions,
        code: &str,
    ) -> Result<String, String> {
        let Some(letter) = code.chars().next() else {
            return Err("net.join(\"cloud://…\"): that is not a lobby code — it is empty".into());
        };
        match regions.by_letter(letter) {
            Some(r) => r.relay_ws.clone().ok_or_else(|| {
                format!(
                    "net.join(\"cloud://{code}\"): the {} region does not take browser players \
                     yet — join from the desktop build",
                    r.name
                )
            }),
            None => Err(format!(
                "net.join(\"cloud://{code}\"): no Floptle Cloud region uses codes starting \
                 \"{letter}\". Check the code — a managed code is six characters and the first \
                 one names the region."
            )),
        }
    }

    /// The region list: a fresh-enough disk cache, else a fetch, else what this
    /// build shipped with. Never empty, and never a network call on the path a
    /// player waits behind when the cache is warm.
    fn cloud_regions() -> floptle_account::Regions {
        #[cfg(not(target_arch = "wasm32"))]
        {
            floptle_account::regions::resolve(
                floptle_account::DEFAULT_BASE,
                std::time::Duration::from_secs(3),
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            floptle_account::regions::prefetch(floptle_account::DEFAULT_BASE);
            floptle_account::regions::current()
        }
    }
}

/// Floptle Cloud, from the engine's side: a project that is connected presents
/// its game key when it hosts on a relay, and one that is not does not.
#[cfg(test)]
mod cloud_project_tests {
    use crate::Editor;
    use floptle_scene::CloudProjectSettings;

    use floptle_account::{Region, Regions};

    fn region(id: &str, letter: char, status: &str) -> Region {
        Region {
            id: id.into(),
            letter,
            name: format!("{id} name"),
            relay: format!("{id}.relay.fopull.com:7788"),
            relay_ws: None,
            status: status.into(),
        }
    }

    /// Two regions, one open and one not — the shape that makes "pick the
    /// nearest" and "refuse a planned one" distinguishable. A one-region
    /// fixture would pass under either rule and prove neither.
    fn two_regions() -> Regions {
        Regions {
            regions: vec![region("eu-central", 'E', "planned"), region("us-east", 'U', "up")],
        }
    }

    /// A page joins a cloud lobby through the region's browser leg, and is
    /// told plainly when the region has none.
    #[test]
    fn a_page_joins_a_cloud_code_over_the_regions_browser_leg() {
        let mut regions = two_regions();
        regions.regions[0].relay_ws = Some("wss://a.example:7789/".into());
        let first = regions.regions[0].letter;
        let second = regions.regions[1].letter;
        assert_eq!(
            Editor::browser_relay_for_code(&regions, &format!("{first}ABCDE")).unwrap(),
            "wss://a.example:7789/"
        );
        let why = Editor::browser_relay_for_code(&regions, &format!("{second}ABCDE")).unwrap_err();
        assert!(why.contains("does not take browser players"), "{why}");
        // The build's own list names where us-east's browser leg will be.
        assert!(floptle_account::regions::shipped().by_letter('U').unwrap().relay_ws.is_some());
    }

    #[test]
    fn a_websocket_join_address_splits_into_the_leg_and_the_code() {
        assert_eq!(
            super::split_ws_target("wss://relay.example:7789/UABCDE"),
            Some(("wss://relay.example:7789/".to_string(), "UABCDE".to_string()))
        );
        assert_eq!(
            super::split_ws_target("ws://127.0.0.1:9000/ABCDE/"),
            Some(("ws://127.0.0.1:9000/".to_string(), "ABCDE".to_string()))
        );
        assert_eq!(super::split_ws_target("wss://relay.example:7789"), None);
    }

    /// `relay = "cloud"` picks a region a game may actually host on — not
    /// simply the first one in the list. Here the planned region is first, so
    /// a rule that took `regions[0]` would send every player at a relay nobody
    /// has ever joined across a real network.
    #[test]
    fn hosting_on_cloud_never_picks_a_region_that_is_not_open() {
        let got = Editor::pick_cloud_relay(&two_regions(), "cloud").expect("us-east is open");
        assert_eq!(got, "us-east.relay.fopull.com:7788");
    }

    /// A developer can pin one — `relay = "cloud:eu-central"` — because testing
    /// how a game feels from another continent should not wait on an API field.
    #[test]
    fn a_pinned_region_is_used_when_it_is_open() {
        let mut r = two_regions();
        r.regions[0].status = "up".into();
        assert_eq!(
            Editor::pick_cloud_relay(&r, "cloud:eu-central").unwrap(),
            "eu-central.relay.fopull.com:7788"
        );
    }

    /// Pinning a region that is not open yet is refused **with the reason and
    /// the way out**, not silently redirected. Being quietly moved to another
    /// continent is worse than being told Frankfurt is not ready.
    #[test]
    fn pinning_a_planned_region_says_so_rather_than_substituting_one() {
        let e = Editor::pick_cloud_relay(&two_regions(), "cloud:eu-central").unwrap_err();
        assert!(e.contains("not open yet"), "{e}");
        assert!(e.contains("planned"), "the state it is actually in: {e}");
        assert!(e.contains("relay = \"cloud\""), "and the way out: {e}");
    }

    /// A typo names what this build does know, so the next attempt is informed.
    #[test]
    fn an_unknown_region_lists_the_ones_that_exist() {
        let e = Editor::pick_cloud_relay(&two_regions(), "cloud:us-west").unwrap_err();
        assert!(e.contains("us-west"), "{e}");
        assert!(e.contains("us-east") && e.contains("eu-central"), "names what it knows: {e}");
    }

    /// **No region open is a sentence, not a dead button.** The one thing this
    /// must never do is fail silently — a Host that does nothing is the failure
    /// this whole path is shaped to avoid.
    #[test]
    fn no_open_region_names_the_three_things_that_still_work() {
        let all_planned =
            Regions { regions: vec![region("us-east", 'U', "planned")] };
        let e = Editor::pick_cloud_relay(&all_planned, "cloud").unwrap_err();
        assert!(e.contains("port = 7777"), "hosting directly still works: {e}");
        assert!(e.contains("floptle-relay"), "so does a self-hosted relay: {e}");
    }

    /// `net.join("cloud://UABCDE")` is one character mapped to one address out
    /// of a list already on disk — no call to fopull.com, so a friend's code
    /// works during an outage.
    #[test]
    fn a_cloud_code_resolves_from_its_first_letter_alone() {
        assert_eq!(
            Editor::relay_for_code(&two_regions(), "UABCDE").unwrap(),
            "us-east.relay.fopull.com:7788"
        );
        // A planned region can still be joined — somebody is hosting there, and
        // refusing to reach them would be refusing to fix a region by testing
        // it. Only hosting is gated on `up`.
        assert_eq!(
            Editor::relay_for_code(&two_regions(), "EZZZZZ").unwrap(),
            "eu-central.relay.fopull.com:7788"
        );
    }

    /// A mistyped code gets told what a managed code looks like, rather than a
    /// connection attempt to nowhere.
    #[test]
    fn a_code_with_no_region_letter_explains_the_shape() {
        let e = Editor::relay_for_code(&two_regions(), "ZABCDE").unwrap_err();
        assert!(e.contains("six characters"), "{e}");
        let empty = Editor::relay_for_code(&two_regions(), "").unwrap_err();
        assert!(empty.contains("empty"), "{empty}");
    }

    fn connected(key: &str) -> Option<CloudProjectSettings> {
        Some(CloudProjectSettings { game: "forgery".into(), key: key.into() })
    }

    /// **A half-finished connection is not a key.** The Cloud tab writes the
    /// `cloud:` block when a project is linked, and there is a moment — a game
    /// picked, a key not yet fetched — where the block exists and the key is
    /// empty. Presenting that to a managed relay would be refused as an
    /// *unknown key*, which tells the developer their key is wrong when the
    /// truth is that they have not finished connecting. Two very different
    /// next actions.
    #[test]
    fn an_empty_key_is_not_a_connection() {
        assert!(!connected("").unwrap().is_connected());
        assert!(!connected("   ").unwrap().is_connected());
        assert!(connected("fk_live_REAL").unwrap().is_connected());
    }

    /// **A project with no game key is told so before a packet leaves**.
    ///
    /// A managed relay refuses a keyless host with a good sentence — and only
    /// if it can be reached. On a plane, behind a firewall, or in a headless
    /// harness, that arrived as a connection error about a project that was
    /// simply never connected. The engine can see this without asking anybody,
    /// so it does.
    ///
    /// The assertions are about what the sentence *contains*, because every one
    /// of them is a step the developer would otherwise have to be told by
    /// somebody: where to register, that the name is prefilled, and where the
    /// key goes once they have it.
    #[test]
    fn hosting_on_cloud_without_a_key_says_so_without_the_network() {
        let mut ed = Editor::default();
        ed.project.title = Some("Fofighter".into());

        let why = ed.cloud_key_or_reason().expect_err("no key is not a session");
        assert!(why.contains("no Floptle Cloud game key"), "{why}");
        assert!(
            why.contains("https://fopull.com/cloud?game=Fofighter"),
            "the register form takes the name, so it is prefilled: {why}"
        );
        // The path the website tells people to use. If this string and the
        // site's ever disagree, one of the two is sending developers to a menu
        // that is not there.
        assert!(
            why.contains("Project settings ⏵ Networked ⏵ Game key"),
            "names where the key goes: {why}"
        );
        // …and it must not read as "multiplayer needs a subscription", which is
        // the wrong lesson and not true.
        assert!(
            why.contains("net.host{ port = 30040 }"),
            "hosting without Cloud needs no key and the message has to say so: {why}"
        );

        // A key makes it a session.
        ed.project.cloud = Some(floptle_scene::CloudProjectSettings {
            game: "fofighter".into(),
            key: "fk_live_REAL".into(),
        });
        assert!(ed.cloud_key_or_reason().is_ok());

        // A `cloud:` block somebody started and did not finish is not a key.
        ed.project.cloud = Some(floptle_scene::CloudProjectSettings {
            game: "fofighter".into(),
            key: "   ".into(),
        });
        assert!(ed.cloud_key_or_reason().is_err(), "an empty key is not a connection");
    }

    /// The default is not connected, and stays that way. Everything about
    /// multiplayer works without Floptle Cloud — a direct connection, a
    /// self-hosted relay — and a project only opts in.
    #[test]
    fn a_project_is_not_connected_to_cloud_unless_it_says_so() {
        let ed = Editor::default();
        assert!(ed.project.cloud.is_none(), "no project.ron means no Cloud");
    }

    /// It round-trips through `project.ron`, which is what an exported build
    /// reads — the key ships inside the game, because that is the only way a
    /// player's copy can host on a managed relay at all.
    #[test]
    fn the_cloud_block_survives_project_ron() {
        let doc = floptle_scene::ProjectConfigDoc {
            cloud: connected("fk_live_REAL"),
            ..Default::default()
        };
        let text = ron::ser::to_string(&doc).expect("serialises");
        assert!(text.contains("fk_live_REAL"), "the key must ship: {text}");
        let back: floptle_scene::ProjectConfigDoc = ron::from_str(&text).expect("parses");
        assert_eq!(back.cloud, doc.cloud);
    }

    /// An older `project.ron` has no `cloud:` block at all and must still load.
    #[test]
    fn a_project_written_before_cloud_existed_still_opens() {
        let back: floptle_scene::ProjectConfigDoc =
            ron::from_str("(retro: true)").expect("an old project still parses");
        assert!(back.cloud.is_none());
    }

    /// **A rollback match starts at tick 0 now, not tick 0 plus a debt**.
    ///
    /// The fixed-step clock banks real time and spends it as ticks. A joiner
    /// arrives here at the end of a scene load — `Scene` and `RollbackStart`
    /// come back to back, and loading an arena takes 100–200 ms — with that
    /// whole load banked. Spent after the restart it is a burst that puts the
    /// joiner six to eight ticks ahead of the host, for the whole match,
    /// because nothing downstream ever compares the two clocks.
    ///
    /// Measured that way in the field: the joiner mispredicted 100 % of ticks
    /// on a loopback link with a two-tick delay, re-simulating ~3.7 ticks per
    /// tick, while the host mispredicted none. Every checksum agreed, so it
    /// presented as "rollback feels worse for my friend than for me".
    #[test]
    fn a_rollback_match_starts_at_tick_zero_and_not_in_debt() {
        // The control first: banked time really is spent as a burst of ticks,
        // and the bank's eight-tick ceiling is the size of the skew observed.
        let mut ed = Editor::default();
        ed.game_tick.accumulate(0.2);
        let mut burst = 0;
        while ed.game_tick.tick() {
            burst += 1;
        }
        assert!(burst >= 6, "a 200 ms load banks the ticks that put a joiner ahead: {burst}");

        // Starting a match discards it, so the first tick of the match is the
        // first tick after the match started.
        let mut ed = Editor::default();
        ed.game_tick.accumulate(0.2);
        ed.net_rollback_start(floptle_net::SERVER, vec![floptle_net::SERVER, 1], 2, 0);
        let mut owed = 0;
        while ed.game_tick.tick() {
            owed += 1;
        }
        assert_eq!(owed, 0, "the match began {owed} ticks in debt, and would spend them at once");
    }
}
