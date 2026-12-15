//! The Lua `net.*` API + `synced` vars (`docs/multiplayer.md` §8) — the
//! script-facing face of `floptle-net`. Follows the host's queue-drain shape:
//! `net.host{}` / `net.rpc(...)` / `net.spawn(...)` queue [`NetCmd`]s the
//! editor drains each tick; session state (role/peers/ping) is mirrored in via
//! [`NetState`]; received RPCs/events dispatch back through
//! `ScriptHost::dispatch_rpc` / `fire_net_event`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use floptle_net::{NetValue, ValueError};
use mlua::{Lua, RegistryKey, Table, Value};

use crate::{LogLevel, ScriptLog};


/// Every key each `net.*` options table reads.
///
/// A misspelled networking option is the worst possible silent default: it takes
/// effect on the server, so the symptom is a session that behaves differently
/// from every local test — `interestBudget` typo'd is a lobby that stutters for
/// nobody who can reproduce it.
pub(crate) const HOST_KEYS: &[&str] =
    &[
        "maxPlayers",
        "port",
        "relay",
        "interest",
        "interestBudget",
        "interestOcclusion",
        "inputDelay",
        "requireIdentity",
        "requireVerified",
        "address",
        "allow",
        "deny",
        "listed",
    ];
/// Keys a listing table reads: `net.host{ listed = … }` and `net.setListing`.
pub(crate) const LISTED_KEYS: &[&str] = &["tags", "data"];
/// Keys `net.findSessions`' options table reads.
pub(crate) const FIND_KEYS: &[&str] =
    &["tags", "match", "compare", "openSlots", "region", "dedicated", "order", "maxResults"];
pub(crate) const RPC_KEYS: &[&str] = &["to", "withInput"];
/// Keys `net.send`'s options table reads.
pub(crate) const SEND_KEYS: &[&str] = &["to"];
pub(crate) const SPAWN_KEYS: &[&str] = &["x", "y", "z", "owner"];

/// A queued session command from Lua, drained by the editor each tick.
#[derive(Clone, Debug)]
pub enum NetCmd {
    /// `net.host{ maxPlayers = n, port = p, relay = "addr" }` — become the
    /// authoritative host. With a `relay`, host through a rendezvous relay
    /// (lobby code, no port-forwarding); with a `port`, a real session on UDP
    /// (quic) that other machines join with `net.join("quic://ip:port")`;
    /// with neither, the in-editor loopback harness.
    Host {
        max_players: u32,
        port: Option<u16>,
        relay: Option<String>,
        /// `interest = <metres>` — turn on interest management with that
        /// radius (`docs/multiplayer.md` §5.2). Absent = broadcast to
        /// everyone, which is the default and the right answer below a few
        /// dozen players.
        interest: Option<f64>,
        /// `interestBudget = <bytes per second>` — per-client snapshot budget.
        /// Only meaningful alongside `interest`.
        interest_budget: Option<u32>,
        /// `interestOcclusion = "Level"` — also require line of sight, tested
        /// against that collision layer. Only meaningful alongside `interest`.
        ///
        /// A radius bounds a leak; it does not remove one. This is the part a
        /// hidden-role or competitive game cannot write for itself, because
        /// anything a client has already been sent is something a modified
        /// client can look at.
        interest_occlusion: Option<String>,
        /// `requireIdentity = true` — refuse anyone who presents no account
        /// claim, with a reason their UI can show. Anonymous play is the
        /// default: a LAN or friends game with nobody signed in has to keep
        /// working exactly as it does.
        require_identity: bool,
        /// `requireVerified = true` — refuse anyone whose account a join
        /// token from fopull.com did not prove: the anonymous, and a claim
        /// that came without a valid token.
        require_verified: bool,
        /// `address = "host:port"` — where players reach a direct
        /// (`port = …`) host. A direct host cannot learn its own public
        /// address, and a join token names the address the player used, so
        /// without this a direct host cannot check one. A relay host needs
        /// nothing: its lobby code is its address.
        address: Option<String>,
        /// `allow = { ids }` — if non-empty, only these accounts may join.
        allow: Vec<String>,
        /// `deny = { ids }` — these accounts may never join. Consulted before
        /// the join is accepted, because kicking someone every time they
        /// reconnect is a chore, not a ban.
        deny: Vec<String>,
        /// `inputDelay = <ticks>` — the rollback session's fixed input delay,
        /// clamped to `MAX_DELAY`. Absent = derive it from the worst peer's
        /// measured RTT at match start.
        ///
        /// Fixed for the session and never auto-adjusted mid-match: adaptive
        /// delay hides a bad connection by changing how the game feels while
        /// you are playing it, which a fighting game cannot tolerate. The
        /// number is exposed and chosen instead.
        input_delay: Option<u8>,
        /// `listed = { tags = {…}, data = {…} }` — put the session in Floptle
        /// Cloud's directory as soon as it is up, so `net.findSessions` finds
        /// it. Relay sessions on Floptle Cloud only.
        listed: Option<floptle_net::Listing>,
    },
    /// `net.setListing(t)` / `net.setListing(nil)` — change the session's
    /// directory listing, or take it out. `max` is filled in by the host from
    /// the session's `maxPlayers`.
    SetListing { listing: Option<floptle_net::Listing> },
    /// `net.setInputDelay(n)` — change it between matches. The roster
    /// re-announce restarts the driver on a fresh origin, so there is a natural
    /// seam; a rematch after "that was rough, put it up to 5" should not need
    /// a new lobby.
    SetInputDelay { ticks: u8 },
    /// `net.join(addr)` — join a session (2b: `local://` only; real transports 2e).
    Join {
        addr: String,
        /// `net.join(addr, {timeout = seconds})` — how long to wait on a server
        /// that is **waking up** before calling the join refused.
        /// `None` uses the engine default of 90 s.
        ///
        /// It bounds only the wake: an ordinary join is answered in a relay
        /// round trip and never reaches it.
        timeout_s: Option<f32>,
    },
    /// `net.leave()` — tear the session down.
    Leave,
    /// `net.rpc(name, args, { to = peer, withInput = bool })` — a remote call
    /// (role decides direction). `with_input` stamps the sender's perceived
    /// tick for lag compensation (§7) — client → server intents only.
    Rpc { name: String, args: NetValue, to: Option<u64>, with_input: bool },
    /// `net.send(name, data, { to = peer })` — a bulk message: any bytes, cut
    /// into slices and put back together on arrival, in order with RPCs.
    Send { name: String, data: Vec<u8>, to: Option<u64> },
    /// `net.spawn(path, { x, y, z, owner })` — server-only replicated spawn.
    Spawn { path: String, pos: Option<[f64; 3]>, owner: Option<u64> },
    /// `net.despawn(node)` — server-only replicated despawn (entity index).
    Despawn { eid: u32 },
    /// `net.setOwner(node, peer)` — server-only ownership reassignment;
    /// `peer = nil` releases the node back to the server.
    SetOwner { eid: u32, owner: Option<u64> },
    /// `net.setRelevant(node, peer, bool)` — server-only per-client relevance
    /// pin; `nil` hands the decision back to the radius and the sight test.
    SetRelevant { eid: u32, peer: u64, relevant: Option<bool> },
    /// `net.kick(peer, reason)` — server-only removal, with words that reach
    /// the peer so its UI can say why rather than showing a generic drop.
    Kick { peer: u64, reason: String },
}

/// This endpoint's role, mirrored to Lua.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetRoleState {
    #[default]
    Offline,
    Server,
    Client,
}

/// Live rollback state fed by the driver each tick
/// (`docs/multiplayer.md` §7 P6), read by `net.rollbackDepth()` and
/// friends — and the per-tick seed behind `net.random()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RollbackInfo {
    /// Is a rollback session actually driving this scene?
    pub active: bool,
    /// The tick being simulated. Identical on every peer for a given tick, and
    /// identical on a replay of it — which is what makes it safe to seed from.
    pub tick: u64,
    /// The session's match seed, chosen once by the host and carried in
    /// `RollbackStart`.
    pub seed: u64,
    /// Ticks re-simulated by the most recent correction, and the worst so far.
    pub depth: u32,
    pub max_depth: u32,
    /// Mean ticks re-simulated per correction — the texture of the connection,
    /// where `max_depth` is only its worst moment.
    pub average_depth: f32,
    /// 0..1 — the fraction of simulated ticks that had to guess something.
    pub mispredict_rate: f32,
    /// The session's fixed input delay, ticks.
    pub input_delay: u8,
    /// Waiting for input rather than guessing past the depth cap.
    pub stalled: bool,
}

/// Live session state fed by the editor each tick, read by `net.role()` /
/// `net.peers()` / `net.ping()` / `net.isMine()`.
#[derive(Clone, Debug)]
pub struct NetState {
    pub role: NetRoleState,
    /// **What the relay last told the host about this session**, or `None`.
    ///
    /// Today that is one message: the account is at its player ceiling, joins
    /// are being turned away, and nobody playing was disconnected. It is here
    /// so a game can put it in its own UI rather than leaving it in a console
    /// the players never see — a lobby screen saying "we are full, someone will
    /// be along" is a far better experience than friends silently failing to
    /// join.
    ///
    /// Set once per episode, not once per refused join.
    pub notice: Option<String>,
    pub peers: Vec<u64>,
    pub rtt_ms: f32,
    /// Server: who each connected peer is, for `net.identity(peer)`.
    /// Mirrored in like every other session fact rather than
    /// queried, because a script reads it inside a tick and the session is
    /// behind a borrow by then.
    ///
    /// `verified` is what matters: an unverified entry is what the client
    /// said, and a game that bans on it is banning a string.
    pub identities: std::collections::HashMap<u64, PeerIdentity>,
    /// Client: our peer id once welcomed (`net.isMine` needs it).
    pub my_peer: Option<u64>,
    /// Client: how the join attempt is going — `"connecting"`, `"joined"`, or
    /// `"refused"`, with `join_error` carrying the relay's own words.
    ///
    /// A relay host uses it too, for the one state it can be in that is not
    /// simply "hosting": `"reconnecting"` while its relay is unreachable, so a
    /// lobby screen can say the code is not usable rather than showing one that
    /// refuses everybody.
    ///
    /// Needed because joining does not block: `role` reads `Client` from the
    /// frame `net.join` was called, whether or not that lobby exists.
    pub join_state: &'static str,
    /// Why a join was refused, when it was.
    pub join_error: Option<String>,
    /// Host, relay sessions only: the lobby code friends type in to join.
    ///
    /// The relay hands this back when the lobby registers, which is a moment
    /// only the engine sees — so without mirroring it here a game could ask for
    /// a relay session and then have no way to tell its own players the code.
    /// The 🌐 panel had it and a lobby screen did not, which meant every game
    /// shipping its own front end had to send players to an engine debug panel.
    /// `None` offline, on a client, and on a direct/LAN host (there is no code
    /// to show — joiners use the address).
    pub lobby_code: Option<String>,
    /// Bulk messages still arriving: (sender, name, bytes so far, total), for
    /// `net.receiving()` — a joiner's loading bar.
    pub receiving: Vec<(u64, String, u32, u32)>,
    /// **Is this a server with nobody sitting at it?**
    ///
    /// `net.isServer()` is true for both shapes of host and that is usually the
    /// right question — the simulation does not care who started it. This is the
    /// one thing that differs, and a game cannot infer it: a dedicated server
    /// has no local player, so it must not take a seat, deal itself a
    /// character, count toward "enough players", or wait for itself to press
    /// Ready.
    ///
    /// Every one of those went wrong in Forgery for want of this: the lobby
    /// called `hello()` on any machine that was the server, so a deployed box
    /// entered its own roster as "Player", and `canBegin` — which requires every
    /// entry to be ready — could then never be true, because nobody was there to
    /// ready it. The match could not start, and nothing said why.
    pub dedicated: bool,
    /// Host: where the session's directory listing stands — `"none"`,
    /// `"pending"`, `"listed"` or `"refused"` — and why, when refused. Read by
    /// `net.listing()`.
    pub listing: &'static str,
    pub listing_error: Option<String>,
}

/// One peer's account identity, mirrored to Lua.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerIdentity {
    /// The account's stable subject id — `None` for an anonymous peer.
    pub id: Option<String>,
    pub name: String,
    pub tier: String,
    /// Checked with the provider? See [`crate::net_api::NetState::identities`].
    pub verified: bool,
}

impl Default for NetState {
    fn default() -> Self {
        Self {
            role: NetRoleState::Offline,
            notice: None,
            dedicated: false,
            peers: Vec::new(),
            rtt_ms: 0.0,
            my_peer: None,
            // Hand-written rather than derived: `&'static str` defaults to the
            // empty string, and a join state of "" is a third thing a game
            // would have to know about. With no session there is no join in
            // progress, and "offline" says exactly that.
            join_state: "offline",
            join_error: None,
            lobby_code: None,
            identities: std::collections::HashMap::new(),
            receiving: Vec::new(),
            listing: "none",
            listing_error: None,
        }
    }
}

/// One `net.on(event, fn)` registration; owned by an `(entity, script)`
/// instance and dropped when its environment rebuilds (hot reload) or dies.
pub(crate) struct NetHandler {
    pub eid: u32,
    pub kind: String,
    pub event: String,
    pub key: RegistryKey,
}

/// The lag-compensation context for the RPC currently being dispatched on the
/// server (`docs/multiplayer.md` §7): the world state at the tick the
/// Sender perceived, precomputed by the driver from its history ring. Staged
/// via `ScriptHost::set_rewind` around `dispatch_rpc`; `net.rewind(peer, fn)`
/// applies it for the duration of `fn`.
#[derive(Clone, Debug, Default)]
pub struct RewindScope {
    /// The peer whose perceived time this is (the RPC's sender).
    pub peer: u64,
    /// (entity index, world position) per networked body at the rewound tick.
    pub poses: Vec<(u32, [f64; 3])>,
    /// (entity index, script kind, vars) — `synced` values at the rewound tick,
    /// so combat flags (parrying!) are judged at the same instant as the poses.
    pub synced: RewoundVars,
}

/// Per-entity rewound `synced` values: (entity index, script kind, name→value).
pub type RewoundVars = Vec<(u32, String, Vec<(String, NetValue)>)>;

/// Interior-mutable net state shared between the host and the `net.*` closures.
#[derive(Clone)]
pub(crate) struct SharedNet {
    pub cmds: Rc<RefCell<Vec<NetCmd>>>,
    pub state: Rc<RefCell<NetState>>,
    pub handlers: Rc<RefCell<Vec<NetHandler>>>,
    /// The `(entity, script)` currently executing (set around top-level exec +
    /// lifecycle calls) — how `net.on` knows who is registering.
    pub current: Rc<RefCell<Option<(u32, String)>>>,
    /// Lag-comp context for the RPC being dispatched (see [`RewindScope`]).
    pub rewind: Rc<RefCell<Option<RewindScope>>>,
    /// Networked nodes' owners (entity index → `Replicated::owner`), fed by
    /// the driver each tick — what `net.isMine(node)` answers from. Nodes not
    /// in the map aren't networked (local everywhere → always "mine").
    pub owners: Rc<RefCell<std::collections::HashMap<u32, Option<u64>>>>,
    pub logs: Rc<RefCell<Vec<ScriptLog>>>,
    /// Rollback diagnostics + the `net.random()` seed, refreshed per tick.
    pub rollback: Rc<std::cell::Cell<RollbackInfo>>,
    /// How many times `net.random()` has been called during the tick currently
    /// being simulated. Reset by the driver at the top of every tick — live and
    /// replayed alike — so a replayed tick draws exactly the same numbers the
    /// live tick drew.
    pub random_draws: Rc<std::cell::Cell<u64>>,
}

impl SharedNet {
    pub fn new(logs: Rc<RefCell<Vec<ScriptLog>>>) -> Self {
        Self {
            cmds: Rc::new(RefCell::new(Vec::new())),
            state: Rc::new(RefCell::new(NetState::default())),
            handlers: Rc::new(RefCell::new(Vec::new())),
            current: Rc::new(RefCell::new(None)),
            rewind: Rc::new(RefCell::new(None)),
            owners: Rc::new(RefCell::new(std::collections::HashMap::new())),
            logs,
            rollback: Rc::new(std::cell::Cell::new(RollbackInfo::default())),
            random_draws: Rc::new(std::cell::Cell::new(0)),
        }
    }

    fn warn(&self, msg: String) {
        self.logs.borrow_mut().push(ScriptLog { level: LogLevel::Warn, msg, source: None });
    }
}

/// A number in `[0, 1)` from (match seed, tick, draw index), by SplitMix64.
///
/// Every input is state every peer already agrees on, so every peer draws the
/// same value — and a re-simulation of the same tick, drawing in the same order,
/// draws it again. That last property is what a hand-rolled `rng(matchSeed +
/// tick)` usually misses: it re-seeds per tick but not per *draw*, so two calls
/// in one tick return the same number.
fn deterministic_unit(seed: u64, tick: u64, draw: u64) -> f64 {
    let mut z = seed
        .wrapping_add(tick.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(draw.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // 53 bits — the whole f64 mantissa, and no rounding to exactly 1.0.
    (z >> 11) as f64 / (1u64 << 53) as f64
}

/// A resolved tick of actions into the wire form — what a predicted node's
/// owner ships to the server.
///
/// The wire carries actions, not keys: a pad player and a keyboard player who
/// both press "Jump" produce byte-identical commands, so the one controller
/// script replays the same everywhere. `aim` rides along because a
/// camera-relative controller's view angle is genuinely part of the input.
pub fn input_to_net(
    state: &floptle_input::ActionState,
    aim: Option<[f32; 2]>,
) -> floptle_net::NetInput {
    floptle_net::NetInput {
        actions: state.held,
        just_pressed: state.just_pressed,
        just_released: state.just_released,
        axes1: state.axes1.clone(),
        axes2: state.axes2.clone(),
        aim,
    }
}

/// The wire form back into a resolved action state — what the server (and the
/// client's replay) feed `fixedUpdate` so the same controller runs on both
/// sides (`docs/multiplayer.md` §6, the one-script model).
///
/// `held_secs` is not transmitted: it's derivable and would cost 4 bytes per
/// action every tick. It is reconstructed by the receiver advancing its own
/// timer, which is exact as long as the tick stream is (and if it isn't, the
/// hold time is the least of the problems).
pub fn net_to_input(n: &floptle_net::NetInput, action_count: usize) -> floptle_input::ActionState {
    floptle_input::ActionState {
        held: n.actions,
        just_pressed: n.just_pressed,
        just_released: n.just_released,
        held_secs: vec![0.0; action_count],
        axes1: n.axes1.clone(),
        axes2: n.axes2.clone(),
    }
}

/// The `aim` a wire input carried, for feeding the legacy raw snapshot.
pub fn net_aim(n: &floptle_net::NetInput) -> Option<[f32; 2]> {
    n.aim
}

/// Convert a Lua value to a [`NetValue`], enforcing the §13.2 guardrails at
/// the boundary: functions/userdata/threads never replicate, depth ≤ 4, and
/// the caller validates encoded size. Errors carry a script-friendly message.
pub(crate) fn lua_to_netvalue(v: &Value, depth: usize) -> Result<NetValue, String> {
    lua_to_netvalue_max(v, depth, floptle_net::MAX_VALUE_DEPTH)
}

/// The same conversion with an explicit depth ceiling. Rollback state stays in
/// this process, so it isn't held to the wire's depth-4 rule — a controller's
/// state table is legitimately deeper than anything you'd replicate — but it
/// still needs A limit, or a cyclic table recurses until the stack goes.
pub(crate) fn lua_to_netvalue_max(
    v: &Value,
    depth: usize,
    max_depth: usize,
) -> Result<NetValue, String> {
    if depth > max_depth {
        return Err(if max_depth == floptle_net::MAX_VALUE_DEPTH {
            ValueError::TooDeep.to_string()
        } else {
            format!("value nests deeper than {max_depth} levels (or is cyclic)")
        });
    }
    // A vector in either backing — `exact`'s userdata, `fast`'s native vector
    // — is refused by the name the author wrote, with the fix. The fall-through
    // arms below would say "userdata" and "vector", and neither is the word
    // `vec3`, nor says what to send instead. Tables are excluded from the check
    // because `vec3_of` reads `{x=, y=, z=}` tables too, and that table is
    // exactly the wire shape being recommended.
    // An `exact` vec3 is a table, but it is still a vec3 and still refused.
    let exact_vec3 = matches!(v, Value::Table(t) if crate::math_api::exact_components(t).is_some());
    if exact_vec3 || (!matches!(v, Value::Table(_)) && crate::math_api::vec3_of(v).is_some()) {
        return Err("a vec3 can't replicate as a value — send its x, y, z (or a `{x=, y=, z=}` \
                    table)"
            .into());
    }
    match v {
        Value::Nil => Ok(NetValue::Nil),
        Value::Boolean(b) => Ok(NetValue::Bool(*b)),
        Value::Integer(n) => Ok(NetValue::Num(*n as f64)),
        Value::Number(n) => Ok(NetValue::Num(*n)),
        Value::String(s) => Ok(NetValue::Str(s.to_string_lossy())),
        Value::Table(t) => {
            // `for_each` walks the table in place; `pairs` builds an iterator
            // that re-locks and re-checks the stack for every entry, and a
            // 1,000-part save is fifty thousand entries.
            let mut pairs = Vec::new();
            let mut refused: Option<String> = None;
            let walked = t.for_each::<Value, Value>(|k, val| {
                let converted = lua_to_netvalue_max(&k, depth + 1, max_depth)
                    .and_then(|k| Ok((k, lua_to_netvalue_max(&val, depth + 1, max_depth)?)));
                match converted {
                    Ok(pair) => {
                        pairs.push(pair);
                        Ok(())
                    }
                    // Stop the walk; the reason is the converter's, not Lua's.
                    Err(e) => {
                        refused = Some(e);
                        Err(mlua::Error::runtime(""))
                    }
                }
            });
            if let Some(e) = refused {
                return Err(e);
            }
            walked.map_err(|e| e.to_string())?;
            Ok(NetValue::Table(pairs))
        }
        Value::Function(_) => Err("functions can't replicate".into()),
        Value::UserData(_) | Value::LightUserData(_) => Err("userdata can't replicate".into()),
        Value::Thread(_) => Err("coroutines can't replicate".into()),
        other => Err(format!("{} can't replicate", other.type_name())),
    }
}

/// Convert a received [`NetValue`] back into a Lua value.
pub(crate) fn netvalue_to_lua(lua: &Lua, v: &NetValue) -> mlua::Result<Value> {
    Ok(match v {
        NetValue::Nil => Value::Nil,
        NetValue::Bool(b) => Value::Boolean(*b),
        NetValue::Num(n) => Value::Number(*n),
        NetValue::Str(s) => Value::String(lua.create_string(s)?),
        NetValue::Table(pairs) => {
            let t = lua.create_table()?;
            for (k, val) in pairs {
                t.set(netvalue_to_lua(lua, k)?, netvalue_to_lua(lua, val)?)?;
            }
            Value::Table(t)
        }
    })
}

/// A Lua value converted + size/depth-validated, or a queued Console warning.
fn checked_netvalue(net: &SharedNet, ctx: &str, v: &Value) -> Option<NetValue> {
    match lua_to_netvalue(v, 0).and_then(|nv| {
        nv.validate().map_err(|e| e.to_string())?;
        Ok(nv)
    }) {
        Ok(nv) => Some(nv),
        Err(e) => {
            net.warn(format!("{ctx}: {e} — dropped"));
            None
        }
    }
}

/// Install the `net` global table. `hulls`/`sim_origin`/`synced_stores` are
/// the host's shared frame state — `net.rewind` re-poses the hulls and swaps
/// historical `synced` values in around a lag-compensated handler.
/// `net.host{ allow = … }` / `deny` — a list of account ids, and nothing else.
///
/// These were read with `.ok().flatten().unwrap_or_default()`, so a string, or
/// a table written with named keys, produced an **empty list** and no message
/// at all. An empty `allow` means "everyone may join" and an empty `deny`
/// means "nobody is barred": one typo in the two options whose entire job is
/// to keep people out turned both of them off, and the server came up looking
/// exactly as it should. That is not a shape a security filter may have, so a
/// value that is not a list is refused out loud.
fn id_list(o: &Table, key: &str) -> mlua::Result<Vec<String>> {
    let bad = || {
        mlua::Error::RuntimeError(format!(
            "net.host: `{key}` must be a list of account ids — {key} = {{ \"abc123\", \"def456\" \
             }}. It was something else, and an empty {key} would let the server start with the \
             filter doing nothing."
        ))
    };
    match o.get::<Option<Value>>(key)? {
        None | Some(Value::Nil) => Ok(Vec::new()),
        Some(Value::Table(t)) => {
            let mut out = Vec::new();
            for v in t.clone().sequence_values::<String>() {
                out.push(v.map_err(|_| bad())?);
            }
            // A table with named keys has no sequence part, so it reads as
            // empty — the same silent failure wearing a list's brackets.
            if out.is_empty() && t.pairs::<Value, Value>().next().is_some() {
                return Err(bad());
            }
            Ok(out)
        }
        Some(_) => Err(bad()),
    }
}

/// A list of strings under `key`, or an error naming the call. Absent is
/// empty; anything that is not a list of strings is refused out loud.
fn string_list(o: &Table, key: &str, call: &str) -> mlua::Result<Vec<String>> {
    let bad = || mlua::Error::runtime(format!("{call}: `{key}` is a list of strings — {key} = {{ \"a\", \"b\" }}"));
    match o.get::<Value>(key)? {
        Value::Nil => Ok(Vec::new()),
        Value::Table(t) => {
            let n = t.raw_len();
            if t.clone().pairs::<Value, Value>().count() != n {
                return Err(bad());
            }
            (1..=n).map(|i| match t.raw_get::<Value>(i)? {
                Value::String(s) => Ok(s.to_str()?.to_string()),
                _ => Err(bad()),
            }).collect()
        }
        _ => Err(bad()),
    }
}

/// A Lua value that may go in a listing or a `match`: text, a number or a
/// yes/no, and nothing else.
fn scalar(v: &Value, what: &str) -> mlua::Result<floptle_net::ListingValue> {
    use floptle_net::ListingValue as V;
    Ok(match v {
        Value::String(s) => V::Text(s.to_str()?.to_string()),
        Value::Integer(n) => V::Number(*n as f64),
        Value::Number(n) => V::Number(*n),
        Value::Boolean(b) => V::Flag(*b),
        other => {
            return Err(mlua::Error::runtime(format!(
                "{what} is a {}; a listing's values are text, numbers and true/false",
                other.type_name()
            )));
        }
    })
}

/// `{ tags = {…}, data = {…} }` → a listing, checked against the directory's
/// limits here so a mistake raises at the call rather than surfacing later as
/// `net.listing()` = "refused". `max` is the host's to fill in.
pub(crate) fn read_listing(t: &Table, call: &str) -> mlua::Result<floptle_net::Listing> {
    crate::opts::check_keys(t, LISTED_KEYS, call)?;
    let tags = string_list(t, "tags", call)?;
    let mut data = Vec::new();
    match t.get::<Value>("data")? {
        Value::Nil => {}
        Value::Table(d) => {
            for pair in d.pairs::<Value, Value>() {
                let (k, v) = pair?;
                let Value::String(k) = k else {
                    return Err(mlua::Error::runtime(format!(
                        "{call}: `data` is a table of named values — data = {{ level = 12 }}"
                    )));
                };
                let k = k.to_str()?.to_string();
                let v = scalar(&v, &format!("{call}: data.{k}"))?;
                data.push((k, v));
            }
        }
        _ => return Err(mlua::Error::runtime(format!("{call}: `data` is a table — data = {{ level = 12 }}"))),
    }
    // Lua hands a table's pairs over in no fixed order; sorted, the same
    // listing is the same bytes every time it is sent.
    data.sort_by(|a, b| a.0.cmp(&b.0));
    let listing = floptle_net::Listing { tags, data, max: 1 };
    listing.check().map_err(|e| mlua::Error::runtime(format!("{call}: {e}")))?;
    Ok(listing)
}

/// `net.findSessions`' options → the directory's query. Every option is read
/// by name, and a wrong type or an unknown name is an error that says so: a
/// search that quietly widened would send players into the wrong games.
pub(crate) fn read_query(o: Option<&Table>) -> mlua::Result<floptle_account::sessions::SessionQuery> {
    use floptle_account::sessions::{Op, Order, SessionQuery};
    const CALL: &str = "net.findSessions";
    let mut q = SessionQuery::default();
    let Some(o) = o else { return Ok(q) };
    crate::opts::check_keys(o, FIND_KEYS, CALL)?;
    let err = |m: String| mlua::Error::runtime(format!("{CALL}: {m}"));
    q.tags = string_list(o, "tags", CALL)?;
    match o.get::<Value>("match")? {
        Value::Nil => {}
        Value::Table(m) => {
            for pair in m.pairs::<Value, Value>() {
                let (k, v) = pair?;
                let Value::String(k) = k else {
                    return Err(err("`match` is a table of named values — match = { area = \"Fields\" }".into()));
                };
                let k = k.to_str()?.to_string();
                let v = match scalar(&v, &format!("{CALL}: match.{k}"))? {
                    floptle_net::ListingValue::Text(s) => serde_json::Value::from(s),
                    floptle_net::ListingValue::Flag(b) => serde_json::Value::from(b),
                    floptle_net::ListingValue::Number(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => (n as i64).into(),
                    floptle_net::ListingValue::Number(n) => serde_json::Number::from_f64(n)
                        .map(serde_json::Value::Number)
                        .ok_or_else(|| err(format!("match.{k} is not a finite number")))?,
                };
                q.matches.push((k, v));
            }
            q.matches.sort_by(|a, b| a.0.cmp(&b.0));
        }
        _ => return Err(err("`match` is a table — match = { area = \"Fields\" }".into())),
    }
    let compare_shape = "`compare` names a value and lists its tests — compare = { level = { { \">=\", 8 }, { \"<=\", 16 } } }";
    match o.get::<Value>("compare")? {
        Value::Nil => {}
        Value::Table(c) => {
            for pair in c.pairs::<Value, Value>() {
                let (k, v) = pair?;
                let (Value::String(k), Value::Table(tests)) = (k, v) else { return Err(err(compare_shape.into())) };
                let k = k.to_str()?.to_string();
                let mut pairs = Vec::new();
                for test in tests.sequence_values::<Value>() {
                    let Value::Table(test) = test? else { return Err(err(compare_shape.into())) };
                    let op: Option<String> = test.raw_get(1)?;
                    let n: Option<f64> = test.raw_get(2)?;
                    let (Some(op), Some(n), 2) = (op, n, test.raw_len()) else {
                        return Err(err(compare_shape.into()));
                    };
                    let op = Op::parse(&op)
                        .ok_or_else(|| err(format!("compare.{k}: \"{op}\" is not a test; the tests are == != > >= < <=")))?;
                    if !n.is_finite() {
                        return Err(err(format!("compare.{k}: {n} is not a finite number")));
                    }
                    pairs.push((op, n));
                }
                if pairs.is_empty() {
                    return Err(err(compare_shape.into()));
                }
                q.compare.push((k, pairs));
            }
            q.compare.sort_by(|a, b| a.0.cmp(&b.0));
        }
        _ => return Err(err(compare_shape.into())),
    }
    q.open = match o.get::<Value>("openSlots")? {
        Value::Nil => None,
        Value::Integer(n) if n >= 0 => Some((n as f64).min(u32::MAX as f64) as u32),
        Value::Number(n) if n >= 0.0 && n.fract() == 0.0 => Some(n.min(u32::MAX as f64) as u32),
        _ => return Err(err("`openSlots` is a whole number, 0 or more".into())),
    };
    q.region = match o.get::<Value>("region")? {
        Value::Nil => None,
        Value::String(s) => Some(s.to_str()?.to_string()),
        _ => return Err(err("`region` is a region id — region = \"us-east\"".into())),
    };
    q.dedicated = match o.get::<Value>("dedicated")? {
        Value::Nil => None,
        Value::Boolean(b) => Some(b),
        _ => return Err(err("`dedicated` is true or false".into())),
    };
    q.order = match o.get::<Value>("order")? {
        Value::Nil => None,
        Value::String(s) => Some(Order::parse(&s.to_str()?).ok_or_else(|| {
            err("`order` is \"random\", \"players\" or \"newest\"".into())
        })?),
        _ => return Err(err("`order` is \"random\", \"players\" or \"newest\"".into())),
    };
    // Clamped rather than refused: asking for 100 and getting the 50 the
    // directory allows is what anybody asking for 100 wants.
    q.limit = match o.get::<Value>("maxResults")? {
        Value::Nil => None,
        Value::Integer(n) => Some((n as f64).clamp(1.0, floptle_account::sessions::MAX_RESULTS as f64) as u32),
        Value::Number(n) if n.is_finite() => Some(n.clamp(1.0, floptle_account::sessions::MAX_RESULTS as f64) as u32),
        _ => return Err(err("`maxResults` is a number, 1 to 50".into())),
    };
    Ok(q)
}

/// One found session as the script sees it.
fn session_row(lua: &Lua, r: &floptle_account::sessions::SessionRow) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("code", r.code.as_str())?;
    t.set("players", r.players)?;
    t.set("max", r.max)?;
    t.set("region", r.region.as_str())?;
    t.set("dedicated", r.dedicated)?;
    t.set("age", r.age_s)?;
    t.set("hostPing", r.host_rtt_ms)?;
    let tags = lua.create_table()?;
    for (i, tag) in r.tags.iter().enumerate() {
        tags.set(i + 1, tag.as_str())?;
    }
    t.set("tags", tags)?;
    let data = lua.create_table()?;
    for (k, v) in &r.data {
        let v = match v.as_i64() {
            Some(n) if v.is_i64() => Value::Integer(n as _),
            _ => crate::http_api::json_to_lua(lua, v)?,
        };
        data.set(k.as_str(), v)?;
    }
    t.set("data", data)?;
    // `ping` is this machine's own round trip to the session, which nothing
    // has measured yet: nil, so a game can test for it rather than read a
    // made-up zero.
    Ok(t)
}

/// `net.setListing`, `net.listing` and `net.findSessions` — the session
/// directory. Split out so it can be tested without a scene.
pub(crate) fn install_sessions(
    lua: &Lua,
    t: &Table,
    net: &SharedNet,
    cloud: crate::cloud_api::CloudState,
    fetcher: crate::texture_api::Fetcher,
) -> mlua::Result<()> {
    {
        let n = net.clone();
        t.set(
            "setListing",
            lua.create_function(move |_, v: Value| {
                let listing = match v {
                    Value::Nil => None,
                    Value::Table(t) => Some(read_listing(&t, "net.setListing")?),
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "net.setListing takes a listing table or nil, not a {}",
                            other.type_name()
                        )));
                    }
                };
                n.cmds.borrow_mut().push(NetCmd::SetListing { listing });
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "listing",
            lua.create_function(move |_, ()| {
                let st = n.state.borrow();
                Ok((st.listing, st.listing_error.clone()))
            })?,
        )?;
    }
    t.set(
        "findSessions",
        lua.create_function(move |lua, (opts, cb): (Value, Value)| {
            let (opts, cb) = match (opts, cb) {
                (Value::Function(cb), Value::Nil) => (None, cb),
                (Value::Table(o), Value::Function(cb)) => (Some(o), cb),
                (Value::Nil, Value::Function(cb)) => (None, cb),
                _ => {
                    return Err(mlua::Error::runtime(
                        "net.findSessions(options, function(sessions, err) ... end)",
                    ));
                }
            };
            let q = read_query(opts.as_ref())?;
            let game = cloud.borrow().clone().ok_or_else(|| {
                mlua::Error::runtime(
                    "net.findSessions: this project is not connected to Floptle Cloud, so it has no \
                     directory to search. Connect it in ⚙ Settings ▸ Networked",
                )
            })?;
            let path = q.path(&game.game).map_err(|e| mlua::Error::runtime(format!("net.findSessions: {e}")))?;
            let url = crate::cloud_api::url_for(&game, &path).map_err(mlua::Error::runtime)?;
            let headers = vec![
                (crate::cloud_api::GAME_KEY_HEADER.to_string(), game.key.clone()),
                ("X-Floptle-Cloud".to_string(), "1".to_string()),
            ];
            // The rows are read here, in Rust, so every game gets the same
            // shape whatever the directory adds to its answer later.
            let reply = lua.create_function(move |lua, res: Table| {
                let failed: Option<String> = res.get("error")?;
                let page = match failed {
                    Some(e) => Err(e),
                    None => {
                        let status: u16 = res.get::<Option<u16>>("status")?.unwrap_or(0);
                        let body: Option<mlua::String> = res.get("body")?;
                        let body = body.map(|b| b.as_bytes().to_vec()).unwrap_or_default();
                        floptle_account::sessions::parse_page(status, &body)
                    }
                };
                match page {
                    Ok(page) => {
                        let list = lua.create_table()?;
                        for (i, r) in page.sessions.iter().enumerate() {
                            list.set(i + 1, session_row(lua, r)?)?;
                        }
                        cb.call::<()>((list, Value::Nil))
                    }
                    Err(e) => cb.call::<()>((Value::Nil, e)),
                }
            })?;
            crate::http_api::send(
                &fetcher.http,
                &fetcher.logs,
                &fetcher.in_fixed,
                "GET",
                url,
                None,
                headers,
                crate::http_api::DEFAULT_TIMEOUT,
                false,
                reply,
            )
        })?,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn install_net_api(
    lua: &Lua,
    net: &SharedNet,
    hulls: &Rc<RefCell<Vec<floptle_physics::BodyHull>>>,
    sim_origin: &Rc<RefCell<glam::DVec3>>,
    synced_stores: &Rc<RefCell<std::collections::HashMap<(u32, String), Table>>>,
    replaying: &Rc<std::cell::Cell<bool>>,
    cloud: crate::cloud_api::CloudState,
    fetcher: crate::texture_api::Fetcher,
) -> mlua::Result<()> {
    let t = lua.create_table()?;
    install_sessions(lua, &t, net, cloud, fetcher)?;

    // --- rollback --------------------------------------------------------
    {
        // `net.replaying()` — true while the rollback driver is re-simulating
        // ticks it already ran (`docs/multiplayer.md` §4). The
        // engine already discards the side-effect queues a replay re-fires;
        // this is for the cosmetics it cannot see, like a script poking a
        // material or a UI label. Simulation code must not branch on it: a
        // replayed tick that computes something different from the live tick
        // is the definition of a desync.
        let r = replaying.clone();
        t.set("replaying", lua.create_function(move |_, ()| Ok(r.get()))?)?;
    }
    // The connection-quality readouts a fighting game actually cares about. A
    // fighter's netplay quality is rollback depth and how often the sim had to
    // guess — not ping, which says nothing about how the match feels.
    for (name, pick) in [
        ("rollbackDepth", 0u8),
        ("rollbackMax", 1),
        ("rollbackAverage", 2),
        ("mispredictRate", 3),
        ("inputDelay", 4),
    ] {
        let rb = net.rollback.clone();
        t.set(
            name,
            lua.create_function(move |_, ()| {
                let i = rb.get();
                Ok(match pick {
                    0 => i.depth as f64,
                    1 => i.max_depth as f64,
                    2 => i.average_depth as f64,
                    3 => i.mispredict_rate as f64,
                    _ => i.input_delay as f64,
                })
            })?,
        )?;
    }
    {
        // `net.stalled()` — the sim is waiting for input rather than guessing
        // past the depth cap. A game can show its own "connection trouble"
        // banner off this instead of leaving the player to wonder why the
        // match feels slow.
        let rb = net.rollback.clone();
        t.set("stalled", lua.create_function(move |_, ()| Ok(rb.get().stalled))?)?;
    }
    {
        // `net.random()` — the deterministic RNG (§3).
        //
        // `rng()` with no seed rolls from the clock, which is poison in a
        // rollback sim: two peers draw different numbers and the match forks.
        // This is seeded from (match seed, tick, draw index), so every peer
        // draws the same sequence for a tick, and a replay of that tick draws
        // it again — which is the part a hand-rolled seed usually gets wrong.
        //
        // Shapes match Lua's own `math.random`: `net.random()` → [0,1),
        // `net.random(n)` → 1..n, `net.random(a, b)` → a..b (integers).
        let rb = net.rollback.clone();
        let draws = net.random_draws.clone();
        let logs = net.logs.clone();
        // Said once per session, not once per call: a fighter that rolls a
        // number in `fixedUpdate` calls this 60 times a second, and a note
        // repeated 60 times a second is not a note, it is a broken console.
        let warned = Rc::new(Cell::new(false));
        t.set(
            "random",
            lua.create_function(move |_, (a, b): (Option<f64>, Option<f64>)| {
                let info = rb.get();
                if !info.active && !warned.replace(true) {
                    // Offline it still works — a single-player run has nothing
                    // to agree with — but it is worth saying once that the
                    // determinism guarantee is not in force.
                    logs.borrow_mut().push(ScriptLog {
                        level: LogLevel::Debug,
                        msg: "net.random() outside a rollback session — deterministic per \
                              tick, but there is no peer to agree with"
                            .into(),
                        source: None,
                    });
                }
                let n = draws.get();
                draws.set(n + 1);
                let unit = deterministic_unit(info.seed, info.tick, n);
                Ok(match (a, b) {
                    (None, _) => unit,
                    (Some(hi), None) => (1.0 + unit * hi.max(1.0)).floor().min(hi.max(1.0)),
                    (Some(lo), Some(hi)) => {
                        let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                        (lo + unit * (hi - lo + 1.0)).floor().min(hi)
                    }
                })
            })?,
        )?;
    }

    // --- session control -------------------------------------------------
    {
        let n = net.clone();
        t.set(
            "host",
            lua.create_function(move |_, opts: Option<Table>| {
                let (mut max_players, mut port, mut relay) = (16, None, None);
                let (mut interest, mut interest_budget) = (None, None);
                let mut interest_occlusion = None;
                let (mut require_identity, mut allow, mut deny) = (false, Vec::new(), Vec::new());
                let (mut require_verified, mut address) = (false, None);
                let mut input_delay = None;
                let mut listed = None;
                if let Some(o) = opts {
                    crate::opts::check_keys(&o, HOST_KEYS, "net.host")?;
                    listed = match o.get::<Value>("listed")? {
                        Value::Nil => None,
                        Value::Table(l) => Some(read_listing(&l, "net.host{ listed }")?),
                        other => {
                            return Err(mlua::Error::runtime(format!(
                                "net.host: `listed` is a listing table — listed = {{ tags = {{…}}, data = {{…}} }} — not a {}",
                                other.type_name()
                            )));
                        }
                    };
                    max_players =
                        o.get::<Option<u32>>("maxPlayers").ok().flatten().unwrap_or(16);
                    port = o.get::<Option<u16>>("port").ok().flatten();
                    relay = o.get::<Option<String>>("relay").ok().flatten();
                    interest = o.get::<Option<f64>>("interest").ok().flatten();
                    interest_budget = o.get::<Option<u32>>("interestBudget").ok().flatten();
                    interest_occlusion =
                        o.get::<Option<String>>("interestOcclusion").ok().flatten();
                    require_identity =
                        o.get::<Option<bool>>("requireIdentity").ok().flatten().unwrap_or(false);
                    require_verified =
                        o.get::<Option<bool>>("requireVerified").ok().flatten().unwrap_or(false);
                    address = o.get::<Option<String>>("address").ok().flatten();
                    allow = id_list(&o, "allow")?;
                    deny = id_list(&o, "deny")?;
                    input_delay = o
                        .get::<Option<u32>>("inputDelay")
                        .ok()
                        .flatten()
                        .map(|v| v.min(u32::from(u8::MAX)) as u8);
                }
                n.cmds.borrow_mut().push(NetCmd::Host {
                    max_players,
                    port,
                    relay,
                    interest,
                    interest_budget,
                    interest_occlusion,
                    input_delay,
                    require_identity,
                    require_verified,
                    address,
                    allow,
                    deny,
                    listed,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "setInputDelay",
            lua.create_function(move |_, ticks: u32| {
                n.cmds
                    .borrow_mut()
                    .push(NetCmd::SetInputDelay { ticks: ticks.min(u32::from(u8::MAX)) as u8 });
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "join",
            lua.create_function(
                move |_, (addr, opts): (String, Option<mlua::Table>)| {
                    // Read by name and strictly: a present-but-wrong `timeout`
                    // raises here rather than silently becoming the default,
                    // because a lobby screen that waits ninety seconds when the
                    // developer asked for ten looks like the engine ignoring
                    // them — which it would be.
                    let timeout_s = match opts {
                        Some(t) => match t.get::<Option<f32>>("timeout")? {
                            Some(v) if v > 0.0 => Some(v),
                            Some(v) => {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "net.join: timeout must be a positive number of seconds, got {v}"
                                )));
                            }
                            None => None,
                        },
                        None => None,
                    };
                    n.cmds.borrow_mut().push(NetCmd::Join { addr, timeout_s });
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "leave",
            lua.create_function(move |_, ()| {
                n.cmds.borrow_mut().push(NetCmd::Leave);
                Ok(())
            })?,
        )?;
    }

    // --- state -----------------------------------------------------------
    {
        let n = net.clone();
        t.set(
            "role",
            lua.create_function(move |_, ()| {
                Ok(match n.state.borrow().role {
                    NetRoleState::Offline => "offline",
                    NetRoleState::Server => "server",
                    NetRoleState::Client => "client",
                })
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "isServer",
            lua.create_function(move |_, ()| Ok(n.state.borrow().role == NetRoleState::Server))?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "isClient",
            lua.create_function(move |_, ()| Ok(n.state.borrow().role == NetRoleState::Client))?,
        )?;
    }
    // net.isDedicated() — a server with nobody sitting at it. See
    // `NetState::dedicated` for why a game cannot work this out for itself.
    {
        let n = net.clone();
        t.set(
            "isDedicated",
            lua.create_function(move |_, ()| Ok(n.state.borrow().dedicated))?,
        )?;
    }
    // net.joinState() — "offline" | "connecting" | "joined" | "refused" |
    // "reconnecting" | "starting".
    // "starting" means the lobby is real and its dedicated server is waking
    // up; the second return carries words to show. It is not "refused", which
    // means the attempt will never succeed, and it is kept apart from
    // "connecting" because that one resolves in a relay round trip while a cold
    // start can take tens of seconds.
    // A lobby screen should wait on this rather than on net.role(): joining
    // does not block, so role says "client" from the frame you called join,
    // whether or not the code was real. Second return is the reason on
    // "refused" — the relay's own words, e.g. "no lobby QK7RM".
    {
        let n = net.clone();
        t.set(
            "joinState",
            lua.create_function(move |_, ()| {
                let st = n.state.borrow();
                Ok((st.join_state.to_string(), st.join_error.clone()))
            })?,
        )?;
    }
    // net.traffic() — what this peer has sent, broken down by message kind.
    //
    // ⚠ A real match measured 487 bytes per frame per player. A rollback
    // fighter should be sending inputs — a handful of bytes — so either state
    // is going out where inputs should, or history is being resent far more
    // than it needs to be. This is the one number that says which.
    //
    // Returns a list of {kind, count, bytes}, biggest first, and resets, so
    // successive calls measure the interval between them rather than all of
    // history. Call it once a second and print the top row.
    {
        t.set(
            "traffic",
            lua.create_function(move |lua, ()| {
                let rows = lua.create_table()?;
                for (i, (kind, count, bytes)) in
                    floptle_net::traffic_since_last_read(true).into_iter().enumerate()
                {
                    let r = lua.create_table()?;
                    r.set("kind", kind)?;
                    r.set("count", count)?;
                    r.set("bytes", bytes)?;
                    rows.set(i + 1, r)?;
                }
                Ok(rows)
            })?,
        )?;
    }
    // net.notice() — what the relay last told this host about the session, or
    // nil. Today: the account is at its player ceiling and joins are being
    // turned away, said once per episode. A lobby screen that shows it turns
    // "my friends cannot join and I do not know why" into a sentence.
    {
        let n = net.clone();
        t.set(
            "notice",
            lua.create_function(move |_, ()| Ok(n.state.borrow().notice.clone()))?,
        )?;
    }
    // net.lobbyCode() — the code friends type in, on a relay host. nil until
    // the relay answers (a lobby screen should poll rather than read once), and
    // nil for good on a client or a direct/LAN host, where there is no code.
    {
        let n = net.clone();
        t.set(
            "lobbyCode",
            lua.create_function(move |_, ()| Ok(n.state.borrow().lobby_code.clone()))?,
        )?;
    }
    // net.isMine(node): is this node under MY control on this machine?
    // Offline / non-networked → true. On the server: true unless a remote
    // peer owns it. On a client: true only for my own predicted node(s).
    // the way for shared scripts (cameras, HUDs) to pick the local player
    // out of many identical avatars.
    {
        let n = net.clone();
        t.set(
            "isMine",
            lua.create_function(move |_, node: Table| {
                let Ok(eid) = node.raw_get::<u32>("__id") else { return Ok(false) };
                let owner = n.owners.borrow().get(&eid).copied();
                Ok(match (n.state.borrow().role, owner) {
                    (_, None) => true, // not networked: local everywhere
                    (NetRoleState::Offline, _) => true,
                    (NetRoleState::Server, Some(o)) => o.is_none_or(|p| p == 0),
                    (NetRoleState::Client, Some(o)) => {
                        o.is_some() && o == n.state.borrow().my_peer
                    }
                })
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "peers",
            lua.create_function(move |lua, ()| {
                let arr = lua.create_table()?;
                for (i, p) in n.state.borrow().peers.iter().enumerate() {
                    arr.set(i + 1, *p)?;
                }
                Ok(arr)
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "ping",
            lua.create_function(move |_, _peer: Option<u64>| Ok(n.state.borrow().rtt_ms))?,
        )?;
    }

    // --- rpc ---------------------------------------------------------------
    {
        let n = net.clone();
        t.set(
            "rpc",
            lua.create_function(move |_, (name, args, opts): (String, Option<Value>, Option<Table>)| {
                let Some(nv) =
                    checked_netvalue(&n, &format!("net.rpc(\"{name}\")"), &args.unwrap_or(Value::Nil))
                else {
                    return Ok(());
                };
                let (mut to, mut with_input) = (None, false);
                if let Some(o) = opts {
                    crate::opts::check_keys(&o, RPC_KEYS, "net.rpc")?;
                    to = o.get::<Option<u64>>("to").ok().flatten();
                    with_input =
                        o.get::<Option<bool>>("withInput").ok().flatten().unwrap_or(false);
                }
                n.cmds.borrow_mut().push(NetCmd::Rpc { name, args: nv, to, with_input });
                Ok(())
            })?,
        )?;
    }

    // --- send (bulk) -------------------------------------------------------
    {
        let n = net.clone();
        t.set(
            "send",
            lua.create_function(move |_, (name, data, opts): (String, mlua::String, Option<Table>)| {
                let mut to = None;
                if let Some(o) = opts {
                    crate::opts::check_keys(&o, SEND_KEYS, "net.send")?;
                    to = o.get::<Option<u64>>("to").ok().flatten();
                }
                n.cmds.borrow_mut().push(NetCmd::Send { name, data: data.as_bytes().to_vec(), to });
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "receiving",
            lua.create_function(move |lua, ()| {
                let list = lua.create_table()?;
                for (i, (from, name, got, total)) in n.state.borrow().receiving.iter().enumerate() {
                    let row = lua.create_table()?;
                    row.set("from", *from)?;
                    row.set("name", name.as_str())?;
                    row.set("got", *got)?;
                    row.set("total", *total)?;
                    list.set(i + 1, row)?;
                }
                Ok(list)
            })?,
        )?;
    }

    // --- lag-compensated queries (§7) --------------------------------------
    // net.rewind(peer, fn): inside `fn`, raycasts see the networked bodies
    // where `peer` perceived them (their interp-delayed view at the tick their
    // rpc was stamped with), and other scripts' `synced` vars read the values
    // from that same tick. Only meaningful on the server, inside an `onRpc`
    // handler for an rpc sent `{withInput = true}` — anywhere else it warns
    // and runs `fn` at server time (the honest fallback).
    {
        let n = net.clone();
        let hulls = hulls.clone();
        let so = sim_origin.clone();
        let stores = synced_stores.clone();
        t.set(
            "rewind",
            lua.create_function(move |lua, (peer, f): (u64, mlua::Function)| {
                let scope = n.rewind.borrow().clone();
                let scope = match scope {
                    Some(s) if s.peer == peer => s,
                    Some(s) => {
                        n.warn(format!(
                            "net.rewind({peer}): the current rpc was sent by peer {} — \
                             rewinding to ITS view; queries run at server time instead",
                            s.peer
                        ));
                        return f.call::<mlua::MultiValue>(());
                    }
                    None => {
                        n.warn(
                            "net.rewind: no lag-comp context — call it on the SERVER inside an \
                             onRpc handler for an rpc sent {withInput = true}; queries run at \
                             server time instead"
                                .into(),
                        );
                        return f.call::<mlua::MultiValue>(());
                    }
                };
                // Re-pose the hulls to the rewound tick (world → sim frame).
                let origin = *so.borrow();
                let mut saved_poses = Vec::new();
                {
                    let mut hs = hulls.borrow_mut();
                    for (eid, wpos) in &scope.poses {
                        for h in hs.iter_mut().filter(|h| h.eid == *eid) {
                            saved_poses.push((*eid, h.pos));
                            h.pos = (glam::DVec3::from_array(*wpos) - origin).as_vec3();
                        }
                    }
                }
                // Swap the rewound synced values in (saving the live ones).
                let mut saved_vars: Vec<(Table, String, Value)> = Vec::new();
                {
                    let stores = stores.borrow();
                    for (eid, kind, vars) in &scope.synced {
                        let Some(store) = stores.get(&(*eid, kind.clone())) else { continue };
                        for (k, v) in vars {
                            let Ok(hist) = netvalue_to_lua(lua, v) else { continue };
                            let cur = store.raw_get::<Value>(k.as_str()).unwrap_or(Value::Nil);
                            saved_vars.push((store.clone(), k.clone(), cur));
                            let _ = store.raw_set(k.as_str(), hist);
                        }
                    }
                }
                let result = f.call::<mlua::MultiValue>(());
                // Restore the present — even when the handler errored.
                for (store, k, v) in saved_vars {
                    let _ = store.raw_set(k.as_str(), v);
                }
                {
                    let mut hs = hulls.borrow_mut();
                    for (eid, pos) in saved_poses {
                        if let Some(h) = hs.iter_mut().find(|h| h.eid == eid) {
                            h.pos = pos;
                        }
                    }
                }
                result
            })?,
        )?;
    }

    // --- events --------------------------------------------------------------
    {
        let n = net.clone();
        t.set(
            "on",
            lua.create_function(move |lua, (event, f): (String, mlua::Function)| {
                let Some((eid, kind)) = n.current.borrow().clone() else {
                    n.warn(format!("net.on(\"{event}\") outside a script — ignored"));
                    return Ok(());
                };
                let key = lua.create_registry_value(f)?;
                n.handlers.borrow_mut().push(NetHandler { eid, kind, event, key });
                Ok(())
            })?,
        )?;
    }

    // --- spawn / despawn -------------------------------------------------
    {
        let n = net.clone();
        t.set(
            "spawn",
            lua.create_function(move |_, (path, opts): (String, Option<Table>)| {
                // Keys first, role second: a client calling this is a no-op by
                // design, and an options table misspelled the whole time must
                // not hide behind that.
                if let Some(o) = &opts {
                    crate::opts::check_keys(o, SPAWN_KEYS, "net.spawn")?;
                }
                if n.state.borrow().role != NetRoleState::Server {
                    n.warn(format!("net.spawn(\"{path}\"): only the server spawns — ignored"));
                    return Ok(());
                }
                let (mut pos, mut owner) = (None, None);
                if let Some(o) = opts {
                    let x = o.get::<Option<f64>>("x").ok().flatten();
                    let y = o.get::<Option<f64>>("y").ok().flatten();
                    let z = o.get::<Option<f64>>("z").ok().flatten();
                    if let (Some(x), Some(y), Some(z)) = (x, y, z) {
                        pos = Some([x, y, z]);
                    }
                    owner = o.get::<Option<u64>>("owner").ok().flatten();
                }
                n.cmds.borrow_mut().push(NetCmd::Spawn { path, pos, owner });
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "kick",
            lua.create_function(move |_, (peer, reason): (u64, Option<String>)| {
                if n.state.borrow().role != NetRoleState::Server {
                    n.warn("net.kick: only the server removes players — ignored".into());
                    return Ok(());
                }
                let reason = reason.unwrap_or_else(|| "removed by the server".into());
                n.cmds.borrow_mut().push(NetCmd::Kick { peer, reason });
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "identity",
            lua.create_function(move |lua, peer: u64| {
                let t = lua.create_table()?;
                match n.state.borrow().identities.get(&peer) {
                    Some(who) => {
                        if let Some(id) = &who.id {
                            t.set("id", id.clone())?;
                        }
                        t.set("name", who.name.clone())?;
                        t.set("tier", who.tier.clone())?;
                        t.set("verified", who.verified)?;
                    }
                    // A peer we hold no answer for, and one we know to be
                    // anonymous, both read as unverified with no id — which is
                    // the same thing to act on, and neither is an error.
                    None => {
                        t.set("verified", false)?;
                    }
                }
                Ok(t)
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "setRelevant",
            lua.create_function(move |_, (node, peer, relevant): (Table, u64, Value)| {
                if n.state.borrow().role != NetRoleState::Server {
                    n.warn(
                        "net.setRelevant: only the server decides who is told about what \
                         — ignored. A client hiding something it was already sent is a \
                         setting a modified client turns off"
                            .into(),
                    );
                    return Ok(());
                }
                let relevant = match relevant {
                    Value::Nil => None,
                    other => Some(other.as_boolean().unwrap_or(true)),
                };
                if let Ok(eid) = node.raw_get::<u32>("__id") {
                    n.cmds.borrow_mut().push(NetCmd::SetRelevant { eid, peer, relevant });
                }
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "setOwner",
            lua.create_function(move |_, (node, peer): (Table, Option<u64>)| {
                if n.state.borrow().role != NetRoleState::Server {
                    n.warn("net.setOwner: only the server assigns owners — ignored".into());
                    return Ok(());
                }
                if let Ok(eid) = node.raw_get::<u32>("__id") {
                    n.cmds.borrow_mut().push(NetCmd::SetOwner { eid, owner: peer });
                }
                Ok(())
            })?,
        )?;
    }
    {
        let n = net.clone();
        t.set(
            "despawn",
            lua.create_function(move |_, node: Table| {
                if n.state.borrow().role != NetRoleState::Server {
                    n.warn("net.despawn: only the server despawns — ignored".into());
                    return Ok(());
                }
                if let Ok(eid) = node.raw_get::<u32>("__id") {
                    n.cmds.borrow_mut().push(NetCmd::Despawn { eid });
                }
                Ok(())
            })?,
        )?;
    }

    lua.globals().set("net", t)
}

/// Build the per-instance `synced` proxy from a script's top-level
/// `replicated = { ... }` declaration: reads/writes land in a hidden store
/// table (returned, for host collection); on a client, writes warn — the
/// server owns these values and will overwrite them.
pub(crate) fn build_synced_proxy(
    lua: &Lua,
    net: &SharedNet,
    declared: &Table,
    kind: &str,
) -> mlua::Result<(Table, Table)> {
    let store = lua.create_table()?;
    for pair in declared.clone().pairs::<Value, Value>() {
        let (k, v) = pair?;
        store.set(k, v)?;
    }
    let proxy = lua.create_table()?;
    let mt = lua.create_table()?;
    mt.set("__index", store.clone())?;
    {
        let n = net.clone();
        let store = store.clone();
        let kind = kind.to_string();
        mt.set(
            "__newindex",
            lua.create_function(move |_, (_, k, v): (Table, Value, Value)| {
                if n.state.borrow().role == NetRoleState::Client {
                    let key = match &k {
                        Value::String(s) => s.to_string_lossy().to_string(),
                        other => format!("{other:?}"),
                    };
                    n.warn(format!(
                        "{kind}: synced.{key} written on a CLIENT — the server owns synced vars; this write will be overwritten"
                    ));
                }
                store.raw_set(k, v)
            })?,
        )?;
    }
    proxy.set_metatable(Some(mt));
    Ok((proxy, store))
}

/// The `synced` a script gets when it declares no `replicated` table.
///
/// Not declaring one is common (a `Networked` node that replicates only its
/// transform has no synced vars), so it is not a load-time warning. A nil
/// `synced` would fail on first touch in Lua's words alone:
///
/// ```text
/// forgery/barrel: runtime error: [string "forgery/barrel"]:830:
///     attempt to index nil with 'hx'
/// ```
///
/// Nothing in that names the cause, and every other signal says replication is
/// on, so the error sends you into the netcode. Instead the value is a table
/// that raises the engine's message on the first read or write, naming the
/// script and the var that was touched. Read and write say the same thing: a
/// read that came back nil would be the quieter half, a client mirror reading
/// `synced.state` that simply never updates.
pub(crate) fn build_undeclared_synced_proxy(lua: &Lua, kind: &str) -> mlua::Result<Table> {
    let proxy = lua.create_table()?;
    let mt = lua.create_table()?;
    fn explain(kind: &str, k: &Value) -> String {
        let name = match k {
            Value::String(s) => s.to_string_lossy().to_string(),
            other => format!("{other:?}"),
        };
        format!(
            "{kind}: synced.{name} — this script declares no `replicated` table, so it has \
             no synced vars. Add `replicated = {{ {name} = <initial value> }}` at the top of \
             {kind} (scripting.md §16). A Networked node replicates its transform without \
             one; synced vars are the other half."
        )
    }
    {
        let kind = kind.to_string();
        mt.set(
            "__index",
            lua.create_function(move |_, (_, k): (Table, Value)| -> mlua::Result<Value> {
                Err(mlua::Error::runtime(explain(&kind, &k)))
            })?,
        )?;
    }
    {
        let kind = kind.to_string();
        mt.set(
            "__newindex",
            lua.create_function(move |_, (_, k, _v): (Table, Value, Value)| -> mlua::Result<()> {
                Err(mlua::Error::runtime(explain(&kind, &k)))
            })?,
        )?;
    }
    proxy.set_metatable(Some(mt));
    Ok(proxy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tbl(lua: &Lua, src: &str) -> Table {
        lua.load(src).eval().expect("the fixture is valid Lua")
    }

    /// The shape a security filter may not have: quietly empty.
    ///
    /// `allow` and `deny` were read leniently, so every one of these produced
    /// an empty list and started a server with the filter switched off and
    /// nothing said. An empty `allow` admits everyone.
    #[test]
    fn a_join_filter_that_is_not_a_list_is_refused_rather_than_emptied() {
        let lua = Lua::new();
        for src in [
            r#"{ allow = "abc123" }"#,                     // one id, unbracketed
            r#"{ allow = { abc123 = true } }"#,            // named keys, not a list
            r#"{ allow = 7 }"#,
            r#"{ allow = true }"#,
        ] {
            let o = tbl(&lua, src);
            let err = id_list(&o, "allow").expect_err(&format!("{src} must be refused"));
            assert!(
                err.to_string().contains("must be a list of account ids"),
                "and say what a list looks like: {err}"
            );
        }
        // `deny` is read by the same rule — the two are one option twice.
        let o = tbl(&lua, r#"{ deny = "abc123" }"#);
        assert!(id_list(&o, "deny").is_err());
    }

    /// …and the shapes that are fine stay fine, including absent.
    #[test]
    fn an_ordinary_allow_list_is_read_as_written() {
        let lua = Lua::new();
        let o = tbl(&lua, r#"{ allow = { "abc123", "def456" } }"#);
        assert_eq!(id_list(&o, "allow").unwrap(), vec!["abc123", "def456"]);
        assert_eq!(id_list(&o, "deny").unwrap(), Vec::<String>::new(), "absent is an empty list");
        let empty = tbl(&lua, r#"{ allow = {} }"#);
        assert_eq!(
            id_list(&empty, "allow").unwrap(),
            Vec::<String>::new(),
            "an explicitly empty list is a choice, not a typo"
        );
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod session_tests {
    use super::*;
    use crate::cloud_api::{CloudGame, CloudState};
    use crate::http_api::HttpState;
    use crate::http_policy::HttpPolicy;
    use crate::texture_api::{Fetcher, TextureLoads};
    use std::io::{Read as _, Write as _};
    use std::sync::{Arc, Mutex};

    struct Harness {
        lua: Lua,
        net: SharedNet,
        http: Rc<RefCell<HttpState>>,
        logs: Rc<RefCell<Vec<ScriptLog>>>,
        cloud: CloudState,
    }

    fn harness(base: Option<&str>) -> Harness {
        let lua = Lua::new();
        let http = Rc::new(RefCell::new(HttpState::new()));
        http.borrow_mut().set_policy(HttpPolicy { allow_local: true });
        http.borrow_mut().set_playing(true);
        let logs: Rc<RefCell<Vec<ScriptLog>>> = Rc::default();
        let in_fixed = Rc::new(Cell::new(false));
        let book: Rc<RefCell<TextureLoads>> = Rc::default();
        let cloud: CloudState = Rc::default();
        if let Some(b) = base {
            *cloud.borrow_mut() = Some(CloudGame { game: "invaders".into(), key: "fk_live_TEST".into(), base: b.into() });
        }
        let fetcher = Fetcher { book, http: http.clone(), logs: logs.clone(), in_fixed };
        let net = SharedNet::new(logs.clone());
        let t = lua.create_table().unwrap();
        install_sessions(&lua, &t, &net, cloud.clone(), fetcher).unwrap();
        lua.globals().set("net", t).unwrap();
        Harness { lua, net, http, logs, cloud }
    }

    impl Harness {
        fn err(&self, src: &str) -> String {
            self.lua.load(src).exec().expect_err(&format!("{src} must raise")).to_string()
        }
        fn until(&self, done: impl Fn(&Self) -> bool) {
            for _ in 0..400 {
                crate::http_api::drain(&self.lua, &self.http, &self.logs);
                if done(self) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("no answer");
        }
    }

    /// A loopback directory answering every request with one reply, keeping
    /// each request line for the test.
    fn directory(status: &'static str, body: &'static [u8]) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 8192];
                let n = c.read(&mut buf).unwrap_or(0);
                s.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = c.write_all(head.as_bytes());
                let _ = c.write_all(body);
            }
        });
        (base, seen)
    }

    /// **A listing is read by name, and a wrong one raises at the call** with
    /// what is wrong — not later as a "refused" nobody looks at.
    #[test]
    fn a_listing_is_read_by_name_and_a_wrong_one_raises() {
        let h = harness(None);
        h.lua.load("net.setListing{ tags = { 'invaders' }, data = { level = 12, area = 'Fields', pvp = true } }").exec().unwrap();
        h.lua.load("net.setListing(nil)").exec().unwrap();
        let cmds = std::mem::take(&mut *h.net.cmds.borrow_mut());
        match cmds.as_slice() {
            [NetCmd::SetListing { listing: Some(l) }, NetCmd::SetListing { listing: None }] => {
                assert_eq!(l.tags, ["invaders"]);
                // Sorted by name, whatever order Lua's pairs gave.
                let names: Vec<&str> = l.data.iter().map(|(k, _)| k.as_str()).collect();
                assert_eq!(names, ["area", "level", "pvp"]);
                assert_eq!(l.data[1].1, floptle_net::ListingValue::Number(12.0));
            }
            other => panic!("{other:?}"),
        }
        for (src, says) in [
            ("net.setListing{ tag = { 'x' } }", "no option called `tag`"),
            ("net.setListing{ tags = 'invaders' }", "list of strings"),
            ("net.setListing{ tags = { 'Invaders' } }", "is not one a listing can carry"),
            ("net.setListing{ data = { level = { 1 } } }", "data.level is a table"),
            ("net.setListing{ data = { 12 } }", "table of named values"),
            ("net.setListing{ tags = { 'a','b','c','d','e','f','g','h','i' } }", "at most 8 tags"),
            ("net.setListing(12)", "a listing table or nil"),
        ] {
            let e = h.err(src);
            assert!(e.contains(says), "{src}: {e}");
        }
        assert!(h.net.cmds.borrow().is_empty(), "a refused listing was queued");
        // `net.host{ listed }` reads the same table by the same rules.
        assert!(HOST_KEYS.contains(&"listed"));
        let t: Table = h.lua.load("return { tags = { 'pvp' } }").eval().unwrap();
        assert_eq!(read_listing(&t, "net.host{ listed }").unwrap().tags, ["pvp"]);
    }

    /// `net.listing()` answers from the mirrored state: the word, and the
    /// reason when refused.
    #[test]
    fn net_listing_reports_the_state_and_the_reason() {
        let h = harness(None);
        let (st, why): (String, Option<String>) = h.lua.load("return net.listing()").eval().unwrap();
        assert_eq!((st.as_str(), why), ("none", None));
        h.net.state.borrow_mut().listing = "refused";
        h.net.state.borrow_mut().listing_error = Some("unknown key".into());
        let (st, why): (String, Option<String>) = h.lua.load("return net.listing()").eval().unwrap();
        assert_eq!((st.as_str(), why.as_deref()), ("refused", Some("unknown key")));
    }

    /// **Every search option is read by name, and a wrong one raises.** A
    /// search that quietly widened would send players into the wrong games.
    #[test]
    fn a_wrong_search_option_raises_and_says_which() {
        let h = harness(Some("http://127.0.0.1:1"));
        for (src, says) in [
            ("net.findSessions({ maxResult = 5 }, function() end)", "no option called `maxResult`"),
            ("net.findSessions({ compare = { level = { '>=', 8 } } }, function() end)", "compare = { level = { {"),
            ("net.findSessions({ compare = { level = { { '=>', 8 } } } }, function() end)", "\"=>\" is not a test"),
            ("net.findSessions({ order = 'oldest' }, function() end)", "\"random\", \"players\" or \"newest\""),
            ("net.findSessions({ openSlots = -1 }, function() end)", "whole number"),
            ("net.findSessions({ dedicated = 'yes' }, function() end)", "true or false"),
            ("net.findSessions({ match = { level = {} } }, function() end)", "match.level is a table"),
            ("net.findSessions({ tags = 'pvp' }, function() end)", "list of strings"),
            ("net.findSessions({})", "net.findSessions(options, function(sessions, err)"),
        ] {
            let e = h.err(src);
            assert!(e.contains(says), "{src}: {e}");
        }
        *h.cloud.borrow_mut() = None;
        assert!(h.err("net.findSessions(function() end)").contains("not connected to Floptle Cloud"));
    }

    /// **Found sessions arrive in the documented shape**, from the request the
    /// contract describes: the game's own path, its key, the filter with the
    /// engine's names mapped to the directory's, and `maxResults` clamped.
    #[test]
    fn found_sessions_arrive_in_the_documented_shape() {
        let (base, seen) = directory(
            "200 OK",
            br#"{"sessions":[{"code":"UABCDE","region":"us-east","players":2,"max":4,"dedicated":false,
                "tags":["invaders"],"data":{"area":"Sorrowful Fields","level":12},
                "host_rtt_ms":38,"age_s":1003}],"total":137,"as_of":1765700003}"#,
        );
        let h = harness(Some(&base));
        h.lua
            .load(
                "net.findSessions({ tags = { 'invaders' }, compare = { level = { { '>=', 8 }, { '<=', 16 } } },
                                    openSlots = 1, maxResults = 100, order = 'players' },
                  function(s, e) found = s; err = e; done = true end)",
            )
            .exec()
            .unwrap();
        h.until(|h| h.lua.globals().get::<Option<bool>>("done").unwrap().is_some());
        let shape: String = h
            .lua
            .load(
                "local r = found[1]
                 return table.concat({ #found, r.code, r.players, r.max, r.tags[1], r.data.area,
                   r.data.level, r.region, tostring(r.dedicated), r.age,
                   r.hostPing, tostring(r.ping), tostring(err) }, '|')",
            )
            .eval()
            .unwrap();
        assert_eq!(shape, "1|UABCDE|2|4|invaders|Sorrowful Fields|12|us-east|false|1003|38|nil|nil");
        let req = seen.lock().unwrap()[0].clone();
        let line = req.lines().next().unwrap();
        assert!(line.starts_with("GET /api/floptle/v1/games/invaders/sessions?filter="), "{line}");
        assert!(line.contains("&limit=50&order=players "), "maxResults is clamped to 50: {line}");
        // The filter, decoded: openSlots went out as `open`.
        assert!(line.contains("%22open%22%3A1"), "{line}");
        assert!(line.contains("%22compare%22%3A%7B%22level%22%3A%5B%5B%22%3E%3D%22%2C8%5D%2C%5B%22%3C%3D%22%2C16%5D%5D%7D"), "{line}");
        let lower = req.to_ascii_lowercase();
        assert!(lower.contains("x-floptle-game-key: fk_live_test"), "{req}");
    }

    /// A refusal reaches the callback as `(nil, err)`, in the directory's
    /// own words.
    #[test]
    fn a_refused_search_calls_back_with_the_reason() {
        let (base, _) = directory(
            "400 Bad Request",
            br#"{"error":"invalid_filter","error_description":"region: no region 'mars'"}"#,
        );
        let h = harness(Some(&base));
        h.lua.load("net.findSessions({ region = 'mars' }, function(s, e) got = s; err = e end)").exec().unwrap();
        h.until(|h| h.lua.globals().get::<Option<String>>("err").unwrap().is_some());
        assert!(h.lua.globals().get::<Value>("got").unwrap().is_nil());
        assert_eq!(h.lua.globals().get::<String>("err").unwrap(), "region: no region 'mars' (invalid_filter)");
    }
}
