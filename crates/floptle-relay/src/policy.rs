//! Managed mode: the [`RelayPolicy`] Floptle Cloud runs.
//!
//! **Hosting never waits on a network call.** The relay pulls the region's key
//! snapshot every [`PULL_INTERVAL`] and answers `Host` from memory, so the
//! player-facing path has no round trip in it and a control-plane outage
//! degrades to *last known limits* rather than to an unbounded allow. That is
//! the same rule every other box in this system follows — pull, never wait —
//! and `authorize` was the one exception, sitting on the one path a player
//! waits behind.
//!
//! Five rules make it safe, and the first is the one that bites if it is
//! forgotten:
//!
//! 1. **Absent from the snapshot is not revoked.** A key minted ten seconds ago
//!    is not in it yet. Only an explicit removal or a non-active state refuses;
//!    anything unknown goes to the cold path. Read absence as refusal and every
//!    developer's first host of a new game fails intermittently for thirty
//!    seconds with a correct-looking key.
//! 2. **A relay with no snapshot at all knows nothing** and must not answer as
//!    though it does — rule 1 again, at boot.
//! 3. **A `full` page replaces rather than merges** ([`KeyTable::apply`]).
//! 4. **The cold path is bounded**: it runs on a worker so it cannot stop the
//!    relay, and on timeout the host is allowed at [`FREE_TIER_CCU`].
//! 5. **Snapshot age is observable.** "Revocation inside 30 s" is only true
//!    while the pull is succeeding; a relay enforcing six-hour-old limits is
//!    behaving correctly but somebody has to be able to see it.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use floptle_net::{HostAdmission, JoinAdmission, Listing, ListingStatus, RelayPolicy};

use crate::boxstats::{self, RelayBox};
use crate::control::{ControlError, ControlPlane, HostAddress, KeyRow, KeyState, KeyTable, ListingRow,
                     ListingsReply, UsageSample, FREE_TIER_CCU};

/// How often the key snapshot refreshes. Revocation propagates within this,
/// comfortably inside the contract's 60 s.
pub const PULL_INTERVAL: Duration = Duration::from_secs(30);
/// The first retry after a failed pull; doubles per failure, capped at
/// [`PULL_INTERVAL`] — an outage is pulled at the healthy cadence, not faster.
pub const RETRY_MIN: Duration = Duration::from_secs(1);
/// How often a continuing failure is written to the log after the first line.
pub const FAIL_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Usage is coalesced to at most one POST per this interval, per region.
///
/// The control plane's database also runs the live business, so a busy game
/// opening and closing lobbies must not become a write per second. The relay
/// keeps a running sample and flushes on this timer: **send the batch, not the
/// event.**
pub const USAGE_INTERVAL: Duration = Duration::from_secs(10);

/// The soonest a changed listing set is sent again after the last PUT. The
/// directory's contract: on change, at most every two seconds.
pub const LISTING_PUT_MIN: Duration = Duration::from_secs(2);
/// How often the set is sent even when nothing changed. The directory forgets
/// a box's listings 45 s after its last PUT, so this keeps them alive with two
/// misses to spare.
pub const LISTING_HEARTBEAT: Duration = Duration::from_secs(15);

/// A lobby in the directory, as this relay holds it.
struct Listed {
    listing: Listing,
    deployment: Option<String>,
}

/// A cold-path lookup that has not come back yet.
struct InFlight {
    started: Instant,
}

/// What an operator can see from outside the relay's loop.
///
/// **Rule 5 made visible.** "Revocation propagates within thirty seconds" holds
/// only while the pull is succeeding, so a relay that has been cut off for six
/// hours is enforcing six-hour-old limits — correct, and invisible unless it
/// says so. Somebody asking "why is a revoked key still working" needs an
/// answer that is not guesswork.
#[derive(Default)]
pub struct Status {
    /// Keys held locally right now.
    pub keys: usize,
    /// Seconds since the last successful pull, or `None` if there has never
    /// been one — which is emphatically not the same as "fresh".
    pub snapshot_age_s: Option<u64>,
    /// Lines for the journal, drained by the binary.
    pub log: Vec<String>,
}

/// A [`Status`] shared with whoever is running the relay.
pub type StatusHandle = Arc<Mutex<Status>>;

/// What a worker thread finished doing.
enum Done {
    Pulled(Result<crate::control::KeySnapshot, ControlError>),
    Authorized(String, Result<KeyRow, ControlError>),
    /// A listings PUT came back: the codes it carried, and the answer.
    Listed(Vec<String>, Result<ListingsReply, ControlError>),
}

/// Floptle Cloud's admission policy.
pub struct CloudPolicy {
    control: Arc<dyn ControlPlane>,
    region: String,
    /// The region's letter, prefixed onto every lobby code this relay hands out.
    letter: char,
    keys: KeyTable,
    cursor: Option<String>,
    last_pull_ok: Option<Instant>,
    pull_in_flight: bool,
    /// When a failed pull may be tried again. `None` when the last pull
    /// succeeded, and the healthy cadence applies. Without it a failure leaves
    /// `last_pull_ok` old and the loop re-pulling the instant the previous
    /// attempt returns — fifteen a second, each one logged, until the relay's
    /// own lines evict its journal.
    retry_at: Option<Instant>,
    /// The current retry interval: doubles per failure from
    /// [`RETRY_MIN`] up to [`PULL_INTERVAL`], resets on success.
    retry_after: Duration,
    /// Since when pulls have been failing, and how stale the served snapshot
    /// already was at that moment — for the one line written on recovery.
    failing_since: Option<(Instant, Option<u64>)>,
    /// When the failure was last written to the log, so it is said once at
    /// the start, then at most once per [`FAIL_LOG_INTERVAL`].
    last_fail_log: Option<Instant>,
    /// key → the cold-path lookup running for it.
    cold: HashMap<String, InFlight>,
    /// Keys the cold path could not settle in time; allowed at the free floor
    /// so a bounded worst case stays bounded.
    floored: HashSet<String>,
    /// code → key, and code → live peers. The relay does not know what a key
    /// means, so the meter lives here.
    of_lobby: HashMap<String, String>,
    live: HashMap<String, u32>,
    /// Lobbies whose host is a dedicated server rather than a player.
    /// Occupancy is clients **plus the host**, which is right
    /// for a listen host and an off-by-one for a box nobody is sitting at: an
    /// idle dedicated server read as one concurrent player on its developer's
    /// page and held one of the account's ceiling for as long as it ran.
    dedicated: std::collections::HashSet<String>,
    /// **Codes the control plane owns**, replaced whole on every full snapshot.
    /// Never merged — see [`crate::control::KeySnapshot`].
    reserved: HashMap<String, crate::control::Reservation>,
    /// Wakes already asked for, so a lobby full of friends all typing the same
    /// code at once produces one POST rather than one each. Cleared when the
    /// code turns up as a live lobby.
    waking: HashSet<String>,
    /// Payload received for a lobby that does not exist, per code, since the
    /// last usage flush.
    orphaned: HashMap<String, u64>,
    last_usage: Instant,
    /// **The forwarding loop's own period, sampled every tick**.
    /// `tick()` runs at the top of every `step()` and the
    /// binary steps in a tight loop, so the gap between consecutive ticks is
    /// the loop period — no plumbing through the relay required. It stretches
    /// under load before the kernel starts dropping datagrams, which makes it
    /// the earliest honest saturation signal this box has.
    last_tick: Option<Instant>,
    /// Loop periods in milliseconds since the last flush, for a p95. Bounded:
    /// at a millisecond a tick this fills fast, and an unbounded vector on a
    /// relay that cannot reach the control plane is a slow leak on a box with
    /// one gigabyte of RAM.
    steps: Vec<f32>,
    /// What the relay's own limits refused, cumulative — see
    /// `RelayBox::limit_drops`.
    limit_drops: u64,
    /// Payload carried since the last usage flush, for the box's own rate.
    /// Separate from `bytes_total`, which is since start and never resets.
    bytes_interval: (u64, u64),
    /// Payload carried per lobby since the last usage flush: `(in, out)`.
    ///
    /// Per lobby rather than per key, because a lobby is what the relay knows
    /// while it forwards — the key is looked up once at flush time, from the
    /// same `of_lobby` map the occupancy counts use, so the two halves of a
    /// sample can never disagree about which key a lobby belonged to.
    traffic: HashMap<String, (u64, u64)>,
    /// Joins turned away for the ceiling since the last flush, per key.
    ///
    /// Only the ceiling: a bad code, a ban and a revoked key are refusals too,
    /// and reporting them here would tell a developer they are outgrowing a
    /// plan when somebody mistyped six characters.
    refused: HashMap<String, u32>,
    /// **Where each live lobby's host is**, by code. Reported
    /// per key as `hosts`, which partitions the sample's `lobbies` by
    /// address — so "is my key being used by someone who is not me" has an
    /// answer, and "three lobbies from one address" is a number the control
    /// plane can alert on before anyone decides whether to refuse it.
    /// Updated when a host comes back from a different address.
    host_of: HashMap<String, std::net::IpAddr>,
    /// The key a lobby was opened with, kept from when it closes until the
    /// next usage flush.
    ///
    /// A game that filled up and emptied again inside one ten-second interval
    /// has carried real bytes under a key `of_lobby` no longer remembers.
    /// Without this its traffic folds under an empty key and is dropped, which
    /// is precisely the busiest lobby going unbilled.
    closed_keys: HashMap<String, String>,
    /// Payload forwarded since this relay started, for the periodic log line —
    /// an operator on the box can sanity-check the reported figure against the
    /// interface counters, which is the only independent check there is.
    bytes_total: (u64, u64),
    /// Keys currently at their ceiling, so the host is told once per episode
    /// rather than once per refused join. A busy game at cap
    /// refuses constantly, and a line per refusal is a flood that gets muted —
    /// taking the one message that matters with it.
    at_cap: HashSet<String>,
    /// At-cap messages waiting to be pushed to the lobby's host, drained by the
    /// relay each step. `say()` reaches the operator's journal on this box; the
    /// developer is somewhere else entirely, and this is how they hear.
    host_notices: Vec<(String, String)>,
    /// Deprecated keys already warned about, so a popular game on a rotated key
    /// does not write one journal line per player.
    warned: HashSet<String>,
    /// The control plane refused this relay's own box token. A configuration
    /// error, not an outage — and until a snapshot has ever landed it is the
    /// difference between a managed relay and an untracked one.
    denied: bool,
    /// **The session directory, as this box publishes it**: code → listing.
    /// Only lobbies whose host is here; a host that drops is taken out by the
    /// relay and put back when it returns.
    listings: HashMap<String, Listed>,
    /// When each lobby was first listed, unix seconds — the finder's `age`.
    /// Kept while its host is away and through changes; gone with the lobby.
    listed_since: HashMap<String, u64>,
    /// The relay's round trip to each listed lobby's host.
    host_rtt: HashMap<String, u32>,
    /// What each host was last told about its listing, so it is told again
    /// only when that changes.
    listing_told: HashMap<String, ListingStatus>,
    /// Outcomes waiting to be pushed to hosts.
    listing_out: Vec<(String, ListingStatus)>,
    /// The set has changed since the last PUT. True at start: a relay that
    /// restarted has no lobbies, and the directory should hear that now
    /// rather than 45 s from now, when it would have sent players to codes
    /// that are gone.
    listings_dirty: bool,
    last_listing_put: Option<Instant>,
    listing_put_in_flight: bool,
    /// The last PUT failed; said once, then again on recovery.
    listing_put_failing: bool,
    tx: Sender<Done>,
    rx: Receiver<Done>,
    /// What the operator sees, updated every tick.
    status: StatusHandle,
}

impl CloudPolicy {
    /// Does this lobby's host occupy a seat? One for a listen host, none for a
    /// dedicated server.
    ///
    /// **One definition on purpose.** The number is read twice — once for the
    /// ceiling a join is refused at, once for the occupancy a region reports —
    /// and the two disagreeing would mean a developer's page and the limit that
    /// turns their players away were counting different things.
    fn host_seat(&self, code: &str) -> u32 {
        u32::from(!self.dedicated.contains(code))
    }

    pub fn new(control: Arc<dyn ControlPlane>, region: &str, letter: char) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            control,
            region: region.to_string(),
            letter,
            keys: KeyTable::default(),
            cursor: None,
            last_pull_ok: None,
            pull_in_flight: false,
            retry_at: None,
            retry_after: RETRY_MIN,
            failing_since: None,
            last_fail_log: None,
            cold: HashMap::new(),
            floored: HashSet::new(),
            of_lobby: HashMap::new(),
            live: HashMap::new(),
            dedicated: std::collections::HashSet::new(),
            reserved: HashMap::new(),
            waking: HashSet::new(),
            orphaned: HashMap::new(),
            last_usage: Instant::now(),
            last_tick: None,
            steps: Vec::new(),
            limit_drops: 0,
            bytes_interval: (0, 0),
            traffic: HashMap::new(),
            closed_keys: HashMap::new(),
            refused: HashMap::new(),
            host_of: HashMap::new(),
            bytes_total: (0, 0),
            at_cap: HashSet::new(),
            host_notices: Vec::new(),
            warned: HashSet::new(),
            denied: false,
            listings: HashMap::new(),
            listed_since: HashMap::new(),
            host_rtt: HashMap::new(),
            listing_told: HashMap::new(),
            listing_out: Vec::new(),
            listings_dirty: true,
            last_listing_put: None,
            listing_put_in_flight: false,
            listing_put_failing: false,
            tx,
            rx,
            status: Arc::new(Mutex::new(Status::default())),
        }
    }

    /// A handle onto what this policy knows, for the loop that owns it. Take it
    /// before handing the policy to the relay.
    pub fn status(&self) -> StatusHandle {
        self.status.clone()
    }

    fn say(&mut self, line: String) {
        if let Ok(mut s) = self.status.lock() {
            s.log.push(line);
        }
    }

    /// **A join arrived for a reserved code with no lobby behind it.**
    ///
    /// Three outcomes, and the difference between the first two is the product:
    /// a sleeping server is woken and the joiner is held; a stopped one is
    /// refused, because a stranger's join must never restart a server its owner
    /// turned off.
    ///
    /// ⚠ **The wake POST is synchronous here**, unlike the usage
    /// flush. This is a decision the joiner is waiting on — the alternative is
    /// answering before asking, which means either refusing a server we are
    /// about to wake or promising a wake that may be refused. It is one request
    /// on a relay that makes at most one every thirty seconds otherwise, and it
    /// happens once per code rather than once per joiner.
    fn wake_for_join(&mut self, res: &crate::control::Reservation) -> JoinAdmission {
        use crate::control::WakeOutcome;

        // ⚠ **One match, because two guards here were the same guard.** An
        // earlier version checked `refuses_join()` and then `!wakes_on_join()`,
        // which read as two decisions and was one: disabling the first changed
        // nothing, because the second refused `Stopped` as well. A branch that
        // cannot be reached is worse than no branch — it claims a distinction
        // the code does not make.
        //
        // The distinction between `Stopped` and `Live` is **intent, not
        // behaviour**: both refuse, and no test can tell them apart today. What
        // must never drift is that only `Sleeping` reaches the wake below.
        if !res.state.wakes_on_join() {
            return JoinAdmission::Refuse { reason: format!("no lobby {}", res.code) };
        }

        // One POST per code, however many friends type it at once.
        if self.waking.insert(res.code.clone()) {
            match self.control.wake(&res.code) {
                Ok(o) if o.refuses() => {
                    self.waking.remove(&res.code);
                    return JoinAdmission::Refuse { reason: format!("no lobby {}", res.code) };
                }
                Ok(WakeOutcome::Woken) => {
                    self.say(format!("waking the server behind {}", res.code));
                }
                Ok(_) => {}
                // ⚠ **An unreachable control plane holds the joiner rather than
                // refusing.** The same failing-open rule the rest of this file
                // follows: an outage and a deleted game must never look the same
                // to a player, and this one is recoverable by waiting.
                Err(e) => {
                    self.waking.remove(&res.code);
                    self.say(format!("could not ask to wake {}: {e:?}", res.code));
                }
            }
        }
        JoinAdmission::Starting { detail: WAKE_ESTIMATE.into() }
    }

    /// **What this relay says about itself**, alongside what it carried.
    ///
    /// Drains the interval counters, so it must be called exactly once per
    /// flush. Everything the box could not measure stays `None` and is left off
    /// the wire — see [`crate::boxstats`] for why memory is not the number to
    /// rank a relay on.
    fn box_report(&mut self, elapsed_s: f64) -> RelayBox {
        let mut b = boxstats::host_metrics();
        let (q, drops) = boxstats::socket_pressure();
        b.rx_queue_bytes = q;
        b.rx_drops = drops;
        b.limit_drops = Some(self.limit_drops);

        // Occupancy: lobbies the relay is holding, and the players in them
        // counted the one way `host_seat` defines — a
        // dedicated server is a box nobody is sitting at and is not a player.
        b.lobbies = self.of_lobby.len() as u32;
        b.peers = self
            .of_lobby
            .keys()
            .map(|c| self.live.get(c).copied().unwrap_or(0) + self.host_seat(c))
            .sum();

        // Rates over the window that just closed. A zero-length window would
        // divide by zero into infinity, which serializes as `null` and would
        // reach the control plane as a field that is present and meaningless.
        if elapsed_s > 0.0 {
            let (i, o) = std::mem::take(&mut self.bytes_interval);
            b.ingress_bytes_per_sec = Some((i as f64 / elapsed_s) as u64);
            b.egress_bytes_per_sec = Some((o as f64 / elapsed_s) as u64);
        } else {
            self.bytes_interval = (0, 0);
        }

        b.step_p95_ms = p95(&mut self.steps);
        self.steps.clear();
        b
    }

    /// How stale the key snapshot is, in seconds, or `None` if there has never
    /// been one. Reported with every usage batch and logged, because
    /// "revocation within 30 s" is a promise that holds only while the pull is
    /// succeeding — and "why is a revoked key still working" must have an
    /// answer that is not guesswork.
    pub fn snapshot_age_s(&self) -> Option<u64> {
        self.last_pull_ok.map(|t| t.elapsed().as_secs())
    }

    fn spawn_pull(&mut self) {
        if self.pull_in_flight {
            return;
        }
        self.pull_in_flight = true;
        let (c, tx, cursor) = (self.control.clone(), self.tx.clone(), self.cursor.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Done::Pulled(c.pull_keys(cursor.as_deref())));
        });
    }

    /// This box's listings as the directory wants them: one row per listed
    /// lobby whose key is known, with the players the relay counts.
    fn listing_rows(&self) -> Vec<ListingRow> {
        let mut rows: Vec<ListingRow> = self
            .listings
            .iter()
            .filter_map(|(code, l)| {
                let key = self.of_lobby.get(code)?;
                // Counted the one way `host_seat` defines, the same as the
                // usage report: a dedicated server is not a player.
                let players = (self.live.get(code).copied().unwrap_or(0) + self.host_seat(code))
                    .min(floptle_net::MAX_LISTED_PLAYERS);
                Some(ListingRow {
                    code: code.clone(),
                    key: key.clone(),
                    players,
                    // Never fewer than are in it: the directory drops a row
                    // whose players exceed its max, and a lobby the relay let
                    // one more into is still a real lobby.
                    max: l.listing.max.clamp(players.max(1), floptle_net::MAX_LISTED_PLAYERS),
                    dedicated: self.dedicated.contains(code),
                    deployment_id: l.deployment.clone(),
                    host_rtt_ms: self.host_rtt.get(code).copied(),
                    listed_at: self.listed_since.get(code).copied().unwrap_or_else(unix_now),
                    listing: l.listing.clone(),
                })
            })
            .collect();
        rows.sort_by(|a, b| a.code.cmp(&b.code));
        rows
    }

    /// Send the listings when they are due: soon after a change, and on the
    /// heartbeat while there are any.
    fn maybe_put_listings(&mut self) {
        if self.listing_put_in_flight {
            return;
        }
        let due = match self.last_listing_put.map(|t| t.elapsed()) {
            None => true,
            Some(e) => {
                (self.listings_dirty && e >= LISTING_PUT_MIN) || (!self.listings.is_empty() && e >= LISTING_HEARTBEAT)
            }
        };
        if !due {
            return;
        }
        let rows = self.listing_rows();
        let codes: Vec<String> = rows.iter().map(|r| r.code.clone()).collect();
        self.listings_dirty = false;
        self.last_listing_put = Some(Instant::now());
        self.listing_put_in_flight = true;
        let (c, tx) = (self.control.clone(), self.tx.clone());
        let at = unix_now();
        std::thread::spawn(move || {
            let r = c.put_listings(at, &rows);
            let _ = tx.send(Done::Listed(codes, r));
        });
    }

    /// Tell a host where its listing stands, when that changed.
    fn tell_listing(&mut self, code: &str, st: ListingStatus) {
        if self.listing_told.get(code) != Some(&st) {
            self.listing_told.insert(code.to_string(), st.clone());
            self.listing_out.push((code.to_string(), st));
        }
    }

    fn spawn_authorize(&mut self, key: &str) {
        if self.cold.contains_key(key) {
            return;
        }
        self.cold.insert(key.to_string(), InFlight { started: Instant::now() });
        let (c, tx, k) = (self.control.clone(), self.tx.clone(), key.to_string());
        std::thread::spawn(move || {
            let r = c.authorize(&k);
            let _ = tx.send(Done::Authorized(k, r));
        });
    }

    fn drain_workers(&mut self) {
        while let Ok(done) = self.rx.try_recv() {
            match done {
                Done::Pulled(Ok(snap)) => {
                    self.pull_in_flight = false;
                    self.denied = false;
                    if snap.full {
                        let n = snap.keys.len();
                        self.say(format!("key snapshot: full resync, {n} key(s)"));
                    }
                    // **The cursor only advances on success.** A 503 must not
                    // move it, or a deploy window silently costs us the deltas
                    // that happened during it.
                    if snap.cursor.is_some() {
                        self.cursor = snap.cursor.clone();
                    }
                    self.keys.apply(&snap);
                    // ⚠ **Replaced whole, never merged.** A reservation the
                    // control plane has released must stop being reserved here,
                    // or the code is locked out of circulation for as long as
                    // this process lives.
                    self.reserved =
                        snap.reserved.iter().map(|r| (r.code.clone(), r.clone())).collect();
                    // **One line on recovery, with the window in it**: how
                    // long the pulls failed and how stale what was served had
                    // got, so the whole outage reads off a single line later.
                    if let Some((since, stale_at_start)) = self.failing_since.take() {
                        let served = self.snapshot_age_s().unwrap_or(0);
                        let from = stale_at_start.map(|s| format!("{s}s")).unwrap_or("never".into());
                        self.say(format!(
                            "key snapshot: recovered after {}s of failed pulls — the served \
                             snapshot was {from} old when they started and {served}s old at the end",
                            since.elapsed().as_secs()
                        ));
                    }
                    self.last_pull_ok = Some(Instant::now());
                    self.retry_at = None;
                    self.retry_after = RETRY_MIN;
                    self.last_fail_log = None;
                    // A key we had to floor is now properly known.
                    self.floored.retain(|k| self.keys.get(k).is_none());
                }
                Done::Pulled(Err(e)) => {
                    self.pull_in_flight = false;
                    self.denied = matches!(e, ControlError::Denied(_));
                    // **Back off**: the next attempt waits,
                    // doubling up to the healthy cadence. Not failing closed —
                    // the served snapshot stands throughout — just not
                    // hammering an edge that is already answering 530.
                    self.retry_at = Some(Instant::now() + self.retry_after);
                    self.retry_after = (self.retry_after * 2).min(PULL_INTERVAL);
                    let age = self.snapshot_age_s();
                    let now = Instant::now();
                    let first = self.failing_since.is_none();
                    if first {
                        self.failing_since = Some((now, age));
                    }
                    // Said once when it starts, then at most once a minute.
                    // A token refusal is the one that does not clear up on
                    // its own — somebody has to re-mint — so it is said on
                    // the same schedule with its own sentence, rather than
                    // per attempt.
                    let say_now = first
                        || self.last_fail_log.is_none_or(|t| now.duration_since(t) >= FAIL_LOG_INTERVAL);
                    if !say_now {
                        continue;
                    }
                    self.last_fail_log = Some(now);
                    let age_s = age.map(|s| s.to_string()).unwrap_or("never".into());
                    if self.denied {
                        self.say(format!(
                            "⚠ CONTROL PLANE REFUSED THIS RELAY'S TOKEN ({e:?}). Re-mint it \
                             with `php artisan floptle:box-token mint --region=…` and restart."
                        ));
                    } else if first {
                        self.say(format!(
                            "key snapshot: {e:?} — serving the last one ({age_s}s old); retrying \
                             with backoff, and saying so again at most once a minute"
                        ));
                    } else {
                        self.say(format!(
                            "key snapshot: still failing ({e:?}) — serving the last one ({age_s}s old)"
                        ));
                    }
                }
                Done::Listed(codes, Ok(reply)) => {
                    self.listing_put_in_flight = false;
                    if self.listing_put_failing {
                        self.listing_put_failing = false;
                        self.say("session directory: listings are reaching fopull.com again".into());
                    }
                    let dropped: HashMap<String, String> =
                        reply.dropped.into_iter().map(|d| (d.code, d.reason)).collect();
                    for code in codes {
                        // Withdrawn while the PUT was out: nothing to say.
                        if !self.listings.contains_key(&code) {
                            continue;
                        }
                        let st = match dropped.get(&code) {
                            Some(reason) => {
                                if !matches!(self.listing_told.get(&code), Some(ListingStatus::Refused(_))) {
                                    self.say(format!("lobby {code}: the directory dropped its listing ({reason})"));
                                }
                                ListingStatus::Refused(crate::control::dropped_listing_sentence(reason))
                            }
                            None => ListingStatus::Listed,
                        };
                        self.tell_listing(&code, st);
                    }
                }
                Done::Listed(codes, Err(e)) => {
                    self.listing_put_in_flight = false;
                    // Sent again on the change cadence while there is
                    // anything to say. The hosts stay "pending": nothing has
                    // said they are findable. A clear that failed with nothing
                    // listed is not retried; the directory forgets a silent
                    // box on its own.
                    self.listings_dirty |= !codes.is_empty() || !self.listings.is_empty();
                    if !self.listing_put_failing {
                        self.listing_put_failing = true;
                        self.say(format!("session directory: could not publish listings ({e:?}); retrying"));
                    }
                }
                Done::Authorized(key, Ok(row)) => {
                    self.cold.remove(&key);
                    self.keys.adopt(row);
                }
                Done::Authorized(key, Err(e)) => {
                    self.cold.remove(&key);
                    // Could not ask. Not the developer's fault and not a
                    // verdict — floor them and let them play.
                    let k = short(&key);
                    self.say(format!("authorize({k}): {e:?} — allowing at the free limit"));
                    self.floored.insert(key);
                }
            }
        }
    }

    /// The limit in force for a key, and whether it may host at all.
    fn verdict(&mut self, key: &str, build: Option<&str>) -> HostAdmission {
        if let Some(row) = self.keys.get(key) {
            if !row.may_host() {
                return HostAdmission::Refuse {
                    reason: "That game key is not one Floptle Cloud recognises any more. \
                             Check project.ron, or connect the project at fopull.com/cloud."
                        .into(),
                };
            }
            if !row.regions.is_empty() && !row.regions.iter().any(|r| r == &self.region) {
                return HostAdmission::Refuse {
                    reason: format!(
                        "Floptle Cloud: this game's plan does not include the {} region. \
                         Upgrade at fopull.com/cloud, or host in a region it covers.",
                        self.region
                    ),
                };
            }
            if row.account_over_limit {
                // A host refused at host time is the same event as a join
                // refused at the ceiling, so it gets the same sentence rather
                // than a generic "refused". This one goes to
                // the developer, so it carries the number and the portal.
                return HostAdmission::Refuse {
                    reason: host_at_cap_notice(row.ccu_limit, &row.tier, &row.game),
                };
            }
            // **A build the control plane has marked**: one
            // shipped copy of the key being abused is revoked by its build id,
            // and every other build keeps hosting. Named as what it is — the
            // developer did this at the portal, and the sentence should send
            // them back there rather than to their project.ron.
            if let Some(b) = build
                && row.blocked_builds.iter().any(|x| x == b)
            {
                return HostAdmission::Refuse {
                    reason: format!(
                        "Floptle Cloud: hosting from build {b} has been switched off for this \
                         game at fopull.com/cloud. Ship a new build, or turn it back on there."
                    ),
                };
            }
            // **Lobbies per key.** The player cap counts people; this counts
            // lobbies, so a leaked key cannot hold a plan's players hostage
            // with a thousand empty rooms opened from three addresses.
            if let Some(max) = row.max_lobbies {
                let open = self.of_lobby.values().filter(|k| k.as_str() == key).count() as u32;
                if open >= max {
                    return HostAdmission::Refuse {
                        reason: format!(
                            "Floptle Cloud: this game already has {open} lobbies open, the most \
                             its plan allows at once. Close one, or raise the limit at \
                             fopull.com/cloud."
                        ),
                    };
                }
            }
            let deprecated = row.state == KeyState::Deprecated;
            if deprecated && self.warned.insert(key.to_string()) {
                let k = short(key);
                self.say(format!(
                    "key {k} is deprecated — builds in the wild are on borrowed time"
                ));
            }
            return HostAdmission::Allow { prefix: Some(self.letter) };
        }
        // **A refused box token means this relay can neither verify a key nor
        // meter it, so an unfamiliar one is refused rather than floored.**
        //
        // An outage is survivable: the snapshot carries real limits through it
        // and usage buffers until it clears. A rejected credential is not an
        // outage — nothing will clear until a person re-mints the token — so
        // flooring an unknown key to the free tier here would hand out exactly
        // the untracked hosting managed mode exists to close, while the relay
        // looked healthy. Keys the snapshot *does* carry keep hosting on the
        // real limits already in hand; only the ones we would have to ask about
        // stop.
        //
        // The sentence names the operator rather than the developer, because it
        // is not their key that is wrong.
        if self.denied {
            return HostAdmission::Refuse {
                reason: "This Floptle Cloud relay is not configured correctly and cannot \
                         check game keys. Tell whoever runs it; nothing is wrong with your \
                         project."
                    .into(),
            };
        }
        // The cold path already gave up on this one: allow, bounded.
        if self.floored.contains(key) {
            return HostAdmission::Allow { prefix: Some(self.letter) };
        }
        HostAdmission::Pending
    }
}

/// Enough of a key to identify it in a log line, and not enough to be a leak.
fn short(key: &str) -> String {
    key.chars().take(16).collect::<String>() + "…"
}

impl RelayPolicy for CloudPolicy {
    fn admit_host(&mut self, key: Option<&str>, build: Option<&str>) -> HostAdmission {
        let Some(key) = key.filter(|k| !k.is_empty()) else {
            return HostAdmission::Refuse {
                reason: "This relay is Floptle Cloud. Connect your project to a game at \
                         fopull.com/cloud, or self-host floptle-relay."
                    .into(),
            };
        };
        // **Rule 1.** A key the snapshot does not carry has not been revoked;
        // it may simply have been minted since the last pull. Ask.
        //
        // **Rule 2 falls out of this one rather than needing its own branch**,
        // and that is worth saying because the first version of this had one. A
        // relay that has never pulled holds no keys, so *every* key is absent,
        // so every key is asked about — which is exactly the required
        // behaviour. The separate `if !primed` arm answered identically and
        // re-authorized keys the cold path had already settled; it was watched
        // failing to fail, which is how it was found.
        if self.keys.get(key).is_none() && !self.floored.contains(key) {
            self.spawn_authorize(key);
        }
        self.verdict(key, build)
    }

    fn claim_code(&mut self, key: Option<&str>, code: &str) -> bool {
        // The key is the proof of ownership, and it has already been validated
        // at registration. A host with no key never reclaims: a keyless host on
        // a managed relay is refused outright anyway.
        let Some(key) = key else { return false };
        self.reserved.get(code).is_some_and(|r| r.key == key)
    }

    fn code_is_reserved(&self, code: &str) -> bool {
        self.reserved.contains_key(code)
    }

    fn may_mint(&self) -> bool {
        // ⚠ Not "have we ever pulled" but "do we hold a snapshot" — the same
        // `primed` flag that decides whether this relay knows anything about
        // keys. Before it, every code minted is one that might already be
        // promised to a sleeping deployment.
        self.keys.primed
    }

    fn bytes_per_window(&self, code: &str) -> Option<u64> {
        let key = self.of_lobby.get(code)?;
        self.keys.get(key)?.bytes_per_window
    }

    fn admit_join(&mut self, code: &str) -> JoinAdmission {
        // **A code with no lobby may still be somebody's**.
        // This runs before the relay's own "no lobby" refusal, which is the
        // whole point: that refusal means "never", and a sleeping server is
        // "not yet".
        if !self.of_lobby.contains_key(code)
            && let Some(res) = self.reserved.get(code).cloned()
        {
            return self.wake_for_join(&res);
        }
        let Some(key) = self.of_lobby.get(code).cloned() else { return JoinAdmission::Allow };
        let row = self.keys.get(&key);
        let limit = row.map(|r| r.ccu_limit).filter(|l| *l > 0).unwrap_or(FREE_TIER_CCU);
        // The host counts against the ceiling alongside its clients — unless
        // nobody is sitting at it.
        let here = self.live.get(code).copied().unwrap_or(0) + self.host_seat(code);
        if here >= limit {
            *self.refused.entry(key.clone()).or_insert(0) += 1;

            // **The host is told once per episode, not once per refusal**.
            // A busy game at its ceiling refuses constantly,
            // and a line per refusal is a flood that gets muted — taking the
            // one message that matters with it.
            if self.at_cap.insert(key.clone()) {
                let (game, tier) = row
                    .map(|r| (r.game.clone(), r.tier.clone()))
                    .unwrap_or_else(|| (String::new(), "free".into()));
                let notice = host_at_cap_notice(limit, &tier, &game);
                // The operator's journal, so a person on the box can see a
                // region filling up…
                self.say(notice.clone());
                // …and the developer's own process, which is the one that can
                // do anything about it.
                self.host_notices.push((code.to_string(), notice));
            }

            // **What the joiner sees names nothing they can act on.** They are
            // a friend of the developer holding a lobby code: they are not the
            // customer, they cannot upgrade anything, and a sentence about
            // plans and prices is noise to them and embarrassing for the
            // developer. The number, the plan and the portal go to the host,
            // above, where somebody can do something with them.
            return JoinAdmission::Refuse { reason: FULL_RIGHT_NOW.into() };
        }
        // There is room again, so the next time this key fills up it is a new
        // episode and the host hears about it afresh.
        self.at_cap.remove(&key);
        JoinAdmission::Allow
    }

    fn take_host_notices(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.host_notices)
    }

    fn forwarded(&mut self, code: &str, bytes_in: u64, bytes_out: u64) {
        let e = self.traffic.entry(code.to_string()).or_insert((0, 0));
        e.0 = e.0.saturating_add(bytes_in);
        e.1 = e.1.saturating_add(bytes_out);
        self.bytes_total.0 = self.bytes_total.0.saturating_add(bytes_in);
        self.bytes_total.1 = self.bytes_total.1.saturating_add(bytes_out);
        // The same bytes again over the reporting window, for the box's rate.
        // `bytes_total` is since start and cannot answer "how fast, now".
        self.bytes_interval.0 = self.bytes_interval.0.saturating_add(bytes_in);
        self.bytes_interval.1 = self.bytes_interval.1.saturating_add(bytes_out);
    }

    fn lobby_host_lost(&mut self, code: &str) {
        // Named, with the code: a bare lobby count cannot say which lobby
        // died or what killed it, and a host dropping three times inside one
        // match is then found by differencing two byte counters rather than
        // by reading the journal.
        self.say(format!("lobby {code}: host connection lost — holding the lobby for its return"));
    }

    fn lobby_host_returned(&mut self, code: &str, from: Option<std::net::IpAddr>) {
        self.say(format!("lobby {code}: host is back, players kept"));
        if let Some(a) = from {
            self.host_of.insert(code.to_string(), a);
        }
    }

    fn lobby_ended(&mut self, code: &str, why: floptle_net::LobbyEnd) {
        self.say(format!("lobby {code} ended: {}", why.as_str()));
    }

    fn dropped_by_limit(&mut self) {
        self.limit_drops += 1;
    }

    fn orphaned(&mut self, code: &str, bytes: u64) {
        // Counted per interval and reported, rather than left to show up as
        // `bytes_in` exceeding `bytes_out`.
        *self.orphaned.entry(code.to_string()).or_insert(0) += bytes;
    }

    fn lobby_opened(&mut self, code: &str, key: Option<&str>, from: Option<std::net::IpAddr>) {
        self.say(format!("lobby {code}: open"));
        // It woke up. The next joiner asks the relay, not the control plane.
        self.waking.remove(code);
        self.live.insert(code.to_string(), 0);
        if let Some(k) = key {
            self.of_lobby.insert(code.to_string(), k.to_string());
        }
        match from {
            Some(a) => {
                self.host_of.insert(code.to_string(), a);
            }
            None => {
                self.host_of.remove(code);
            }
        }
    }

    fn host_is_dedicated(&mut self, code: &str) {
        self.dedicated.insert(code.to_string());
    }

    fn lobby_listed(&mut self, code: &str, listing: &Listing, deployment: Option<&str>) -> ListingStatus {
        // The directory files a listing under its game key; a lobby with none
        // could not be filed anywhere. A managed relay refuses a keyless host
        // before it gets this far, so this is belt and braces.
        if !self.of_lobby.contains_key(code) {
            return ListingStatus::Refused("only a lobby hosted with a game key can be listed".into());
        }
        self.listings.insert(
            code.to_string(),
            Listed { listing: listing.clone(), deployment: deployment.map(str::to_string) },
        );
        self.listed_since.entry(code.to_string()).or_insert_with(unix_now);
        self.listings_dirty = true;
        // Not "listed" until the directory has taken it; until then the host
        // hears "pending". Forgetting what it was told makes the next answer
        // reach it even if it is the same one it had before.
        self.listing_told.insert(code.to_string(), ListingStatus::Pending);
        ListingStatus::Pending
    }

    fn lobby_unlisted(&mut self, code: &str) {
        if self.listings.remove(code).is_some() {
            self.listings_dirty = true;
        }
        self.listing_told.remove(code);
    }

    fn host_rtt(&mut self, code: &str, rtt_ms: u32) {
        self.host_rtt.insert(code.to_string(), rtt_ms);
    }

    fn take_listing_states(&mut self) -> Vec<(String, ListingStatus)> {
        std::mem::take(&mut self.listing_out)
    }

    fn lobby_closed(&mut self, code: &str) {
        if self.listings.remove(code).is_some() {
            self.listings_dirty = true;
        }
        self.listed_since.remove(code);
        self.host_rtt.remove(code);
        self.listing_told.remove(code);
        self.live.remove(code);
        self.dedicated.remove(code);
        self.host_of.remove(code);
        // Remembered until the next flush so this lobby's bytes still find
        // their key — see `closed_keys`.
        if let Some(key) = self.of_lobby.remove(code) {
            self.closed_keys.insert(code.to_string(), key);
        }
    }

    fn peer_joined(&mut self, code: &str) {
        *self.live.entry(code.to_string()).or_insert(0) += 1;
    }

    fn peer_left(&mut self, code: &str) {
        if let Some(n) = self.live.get_mut(code) {
            *n = n.saturating_sub(1);
        }
    }

    fn tick(&mut self) {
        // **The loop period, measured where the loop actually is.** Capped so a
        // relay that has been unable to flush for hours cannot grow this
        // without bound on a 1 GB box; 8192 samples at ~1 ms covers the whole
        // ten-second window several times over.
        let now = Instant::now();
        if let Some(prev) = self.last_tick.replace(now)
            && self.steps.len() < 8192
        {
            self.steps.push(prev.elapsed().as_secs_f32() * 1000.0);
        }

        self.drain_workers();
        if let Ok(mut s) = self.status.lock() {
            s.keys = self.keys.len();
            s.snapshot_age_s = self.last_pull_ok.map(|t| t.elapsed().as_secs());
        }
        // Rule 4: a cold lookup that has outlived the host waiting on it stops
        // being worth waiting for.
        let stale: Vec<String> = self
            .cold
            .iter()
            .filter(|(_, f)| f.started.elapsed() >= floptle_net::HOST_DECISION_DEADLINE)
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            self.cold.remove(&k);
            self.floored.insert(k);
        }
        // The healthy cadence, or — after a failure — the backed-off retry.
        let due = match self.retry_at {
            Some(at) => Instant::now() >= at,
            None => self.last_pull_ok.map(|t| t.elapsed() >= PULL_INTERVAL).unwrap_or(true),
        };
        if due {
            self.spawn_pull();
        }
        self.maybe_put_listings();
        if self.last_usage.elapsed() >= USAGE_INTERVAL {
            // How long this window actually was, before the clock is reset —
            // the rates below are per second and a hardcoded USAGE_INTERVAL
            // would be wrong on any cycle the relay ran long.
            let elapsed = self.last_usage.elapsed().as_secs_f64();
            self.last_usage = Instant::now();
            // One POST for the whole region, built from the running counts —
            // never one per lobby event.
            let mut by_key: HashMap<String, (u32, u32)> = HashMap::new();
            // The same live lobbies, by the address their host is at — so
            // `hosts` always sums to `lobbies` and the two cannot disagree.
            let mut hosts_by_key: HashMap<String, HashMap<std::net::IpAddr, u32>> = HashMap::new();
            for (code, key) in &self.of_lobby {
                if let Some(a) = self.host_of.get(code) {
                    *hosts_by_key.entry(key.clone()).or_default().entry(*a).or_insert(0) += 1;
                }
                let e = by_key.entry(key.clone()).or_insert((0, 0));
                // **Clients, plus the host only when the host is a person.**
                // A listen host is playing and counts; a dedicated server is a
                // box nobody is sitting at, and counting it showed "1 in this
                // game right now" on an empty server and spent one of the
                // account's ceiling for as long as it ran.
                e.0 += self.live.get(code).copied().unwrap_or(0) + self.host_seat(code);
                e.1 += 1;
            }
            // Traffic folds onto the same `of_lobby` mapping the occupancy
            // used, so a sample's bytes and its lobby count can never disagree
            // about which key a lobby belonged to. A lobby that closed inside
            // this interval has carried real bytes and no longer appears in
            // `of_lobby`; its traffic is drained anyway, under the key it was
            // opened with, so nothing a region carried goes unbilled.
            let mut bytes: HashMap<String, (u64, u64)> = HashMap::new();
            for (code, (i, o)) in self.traffic.drain() {
                let key = self
                    .of_lobby
                    .get(&code)
                    .cloned()
                    .or_else(|| self.closed_keys.remove(&code))
                    .unwrap_or_default();
                let e = bytes.entry(key).or_insert((0, 0));
                e.0 += i;
                e.1 += o;
            }
            let mut refused = std::mem::take(&mut self.refused);
            let mut orphaned = std::mem::take(&mut self.orphaned);
            // **Posted even when it is empty** — this is the relay's heartbeat
            // as well as its meter. A region's health is
            // derived from how long ago its box token was last seen, and a
            // relay that only reported when it had lobbies went silent exactly
            // when it was idle: a quiet region and a dead one looked identical,
            // and the quiet one would have been marked degraded. An empty
            // report every interval costs one small POST every ten seconds and
            // makes "last seen" mean what it says.
            //
            // A key with traffic or refusals but no live lobby still gets a row
            // — a game that filled up and emptied again inside one interval is
            // exactly the game whose numbers matter most.
            // ⚠ Orphan bytes belong to a lobby that has gone, so `of_lobby` no
            // longer maps it — the same reason `closed_keys` exists. Fold it
            // there, or the one signal that says "somebody is shouting into a
            // dead lobby" is dropped exactly when it fires.
            let mut orphan_by_key: HashMap<String, u64> = HashMap::new();
            for (code, n) in orphaned.drain() {
                let key = self
                    .of_lobby
                    .get(&code)
                    .cloned()
                    .or_else(|| self.closed_keys.get(&code).cloned())
                    .unwrap_or_default();
                *orphan_by_key.entry(key).or_insert(0) += n;
            }
            for k in bytes.keys().chain(refused.keys()).chain(orphan_by_key.keys()) {
                if !k.is_empty() {
                    by_key.entry(k.clone()).or_insert((0, 0));
                }
            }
            let samples: Vec<UsageSample> = by_key
                .into_iter()
                .map(|(key, (ccu, lobbies))| {
                    let (bytes_in, bytes_out) = bytes.get(&key).copied().unwrap_or((0, 0));
                    let refused_joins = refused.remove(&key).unwrap_or(0);
                    let orphan_bytes = orphan_by_key.remove(&key).unwrap_or(0);
                    let mut hosts: Vec<HostAddress> = hosts_by_key
                        .remove(&key)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(address, lobbies)| HostAddress { address, lobbies })
                        .collect();
                    // Busiest first, then by address: a stable order for a
                    // page and for a test.
                    hosts.sort_by(|a, b| b.lobbies.cmp(&a.lobbies).then(a.address.cmp(&b.address)));
                    UsageSample {
                        key,
                        ccu,
                        lobbies,
                        bytes_in,
                        bytes_out,
                        refused_joins,
                        orphan_bytes,
                        hosts,
                    }
                })
                .collect();
            // **The operator's own check on the number**.
            // Everything above is reported to a control plane nobody on this
            // box can see; this line is the figure a person standing at the
            // machine can hold against `ip -s link` and decide whether to
            // believe. Once per interval, and only when something moved — an
            // idle region is already saying it is alive through the empty POST.
            if self.bytes_total.0 > 0 || self.bytes_total.1 > 0 {
                let (i, o) = self.bytes_total;
                self.say(format!(
                    "forwarded {} in / {} out since start",
                    human_bytes(i),
                    human_bytes(o)
                ));
            }
            let box_ = self.box_report(elapsed);
            let c = self.control.clone();
            std::thread::spawn(move || {
                let _ = c.report_usage(&box_, &samples);
            });
        }
    }
}

/// **What the joiner sees when a game is at its ceiling**.
///
/// The person reading this is a friend of the developer holding a lobby code.
/// They are not the customer, they cannot upgrade anything, and a sentence
/// naming a plan, a player count or a price is noise to them and embarrassing
/// for the developer. So it names none of those, and it says the one true
/// actionable thing: someone will leave.
pub const FULL_RIGHT_NOW: &str = "This game is full right now. Try again in a minute.";

/// **What the host is told, once per at-cap episode**.
///
/// The developer's mental model of a refused friend is "my netcode is broken".
/// Left alone that is a churn event; named, it is the best news they have had
/// all week — somebody's game filled up. So this says the number, says plainly
/// that nobody playing was affected, and gives the one link where the ceiling
/// can be raised.
///
/// **The word "limit" is absent**, and a guard enforces it. Nobody
/// is charged for reaching the ceiling, no game is throttled and nobody playing
/// is disconnected — so "limit" is the less accurate word as well as the more
/// discouraging one. The website's copy makes the same choice, and the two
/// describing one event in two different vocabularies is its own confusion.
pub fn host_at_cap_notice(ceiling: u32, tier: &str, game: &str) -> String {
    let mut s = format!(
        "Floptle Cloud: {ceiling} players are in your games right now, the most the {tier} \
         plan allows. New joins are being turned away until someone leaves; nobody playing \
         was disconnected."
    );
    // The portal URL only where there is a game to point at. `<slug>` is the
    // `game` from the authorize response, and this one template is the whole of
    // what the engine knows about the site's URL structure.
    //
    // **At the top of the plans there is nothing to sell.** A Studio account
    // (or anything that is not one of the two tiers below it) is not offered
    // an upgrade it cannot buy; the website gives that developer a person to
    // talk to on the same page, so the line says that instead.
    if !game.is_empty() {
        if matches!(tier, "free" | "indie") {
            s.push_str(&format!("\n  Raise the ceiling: {PORTAL_BASE}/{game}"));
        } else {
            s.push_str(&format!("\n  Need more? Talk to us: {PORTAL_BASE}/{game}"));
        }
    }
    s
}

/// Seconds since 1970, for the directory's `at` and `listed_at`.
fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Bytes as an operator reads them.
/// The 95th percentile of `v`, or `None` when there is nothing to take one of.
///
/// ⚠ **An empty sample is `None`, not `0.0`.** A relay whose loop never ticked
/// reporting `step_p95_ms: 0` would read as the fastest box in the fleet.
///
/// Sorts in place — the caller is about to clear the vector anyway.
fn p95(v: &mut [f32]) -> Option<f32> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f32::total_cmp);
    // Nearest-rank: the smallest value at least 95% of the samples are under.
    // `len - 1` at the top so a full window cannot index off the end.
    let i = (((v.len() as f64) * 0.95).ceil() as usize).saturating_sub(1).min(v.len() - 1);
    Some(v[i])
}

/// **What a joiner is told while a server wakes**.
///
/// A sentence a game can print, not a status noun — a noun makes every
/// developer invent the wording and most will not. W measures each deployment's
/// real wake time and targets under thirty seconds, so this is the honest
/// region default until a per-deployment figure travels with the reservation.
pub const WAKE_ESTIMATE: &str = "about 30 seconds";

fn human_bytes(b: u64) -> String {
    const K: u64 = 1024;
    match b {
        n if n >= K * K * K => format!("{:.1} GB", n as f64 / (K * K * K) as f64),
        n if n >= K * K => format!("{:.1} MB", n as f64 / (K * K) as f64),
        n if n >= K => format!("{:.1} KB", n as f64 / K as f64),
        n => format!("{n} B"),
    }
}

/// Where a game is managed on the website. The engine knows this one template
/// and nothing else about the site's shape.
pub const PORTAL_BASE: &str = "https://fopull.com/cloud/games";

/// The five rules that make a pulled snapshot safe to authorize from, plus the
/// outage behaviour underneath them.
///
/// Every one of these is about a case where the obvious implementation is
/// wrong in a way that only shows up in production: a key that is absent
/// because it is new, a relay that has never pulled, an outage that must not
/// become free hosting, a cold lookup that never comes back.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::KeySnapshot;
    use std::sync::Mutex;

    const KEY: &str = "fk_live_KNOWNKEYFORTHETESTS000000000";
    const NEW: &str = "fk_live_MINTEDTENSECONDSAGO000000000";

    /// A control plane that answers from fields a test sets, and counts what it
    /// was asked. No network, no timing games.
    #[derive(Default)]
    struct Fake {
        snapshot: Mutex<Option<KeySnapshot>>,
        /// What `pull_keys` should fail with, if anything.
        pull_err: Mutex<Option<ControlError>>,
        /// What `authorize` answers, by key. Absent = it never answers at all,
        /// which is the "control plane is hanging" case.
        cold: Mutex<HashMap<String, Result<KeyRow, ControlError>>>,
        cursors_seen: Mutex<Vec<Option<String>>>,
        usage_posts: Mutex<Vec<Vec<UsageSample>>>,
        /// The `box` object that rode along with each usage POST.
        boxes: Mutex<Vec<RelayBox>>,
        /// Codes the relay asked the control plane to wake.
        wakes: Mutex<Vec<String>>,
        /// Make `wake` answer as an unreachable control plane.
        wake_fails: Mutex<bool>,
        /// Every listings PUT: its `at`, and its rows.
        listing_puts: Mutex<Vec<(u64, Vec<ListingRow>)>>,
        /// Codes the directory drops, with the reason it gives.
        drops: Mutex<HashMap<String, String>>,
    }

    fn row(key: &str, limit: u32) -> KeyRow {
        KeyRow {
            key: key.into(),
            game: "forgery".into(),
            state: KeyState::Active,
            tier: "free".into(),
            ccu_limit: limit,
            regions: vec!["us-east".into()],
            account_over_limit: false,
            max_lobbies: None,
            blocked_builds: Vec::new(),
            bytes_per_window: None,
        }
    }

    impl ControlPlane for Fake {
        fn pull_keys(&self, cursor: Option<&str>) -> Result<KeySnapshot, ControlError> {
            self.cursors_seen.lock().unwrap().push(cursor.map(str::to_string));
            if let Some(e) = self.pull_err.lock().unwrap().clone() {
                return Err(e);
            }
            match self.snapshot.lock().unwrap().clone() {
                Some(s) => Ok(s),
                None => Ok(KeySnapshot {
                    cursor: Some("c0".into()),
                    full: true,
                    keys: vec![],
                    removed: vec![],
            reserved: vec![],
                }),
            }
        }
        fn authorize(&self, key: &str) -> Result<KeyRow, ControlError> {
            match self.cold.lock().unwrap().get(key).cloned() {
                Some(r) => r,
                // Nothing configured: hang, the way a wedged control plane does.
                None => {
                    std::thread::sleep(Duration::from_secs(30));
                    Err(ControlError::Unavailable("never answered".into()))
                }
            }
        }
        fn wake(&self, code: &str) -> Result<crate::control::WakeOutcome, ControlError> {
            if *self.wake_fails.lock().unwrap() {
                return Err(ControlError::Unavailable("no route".into()));
            }
            self.wakes.lock().unwrap().push(code.to_string());
            Ok(crate::control::WakeOutcome::Woken)
        }

        fn put_listings(&self, at: u64, rows: &[ListingRow]) -> Result<ListingsReply, ControlError> {
            self.listing_puts.lock().unwrap().push((at, rows.to_vec()));
            let drops = self.drops.lock().unwrap();
            let dropped: Vec<crate::control::DroppedListing> = rows
                .iter()
                .filter_map(|r| {
                    drops.get(&r.code).map(|why| crate::control::DroppedListing { code: r.code.clone(), reason: why.clone() })
                })
                .collect();
            Ok(ListingsReply { accepted: (rows.len() - dropped.len()) as u32, dropped })
        }

        fn report_usage(
            &self,
            box_: &RelayBox,
            samples: &[UsageSample],
        ) -> Result<(), ControlError> {
            self.boxes.lock().unwrap().push(box_.clone());
            self.usage_posts.lock().unwrap().push(samples.to_vec());
            Ok(())
        }
    }

    /// Tick until `f` is satisfied, or give up. Real threads are doing the
    /// work, so the loop is how the answers arrive.
    fn settle(p: &mut CloudPolicy, f: impl Fn(&mut CloudPolicy) -> bool) -> bool {
        for _ in 0..200 {
            p.tick();
            if f(p) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn policy(fake: Arc<Fake>) -> CloudPolicy {
        CloudPolicy::new(fake, "us-east", 'U')
    }

    /// Make the next `tick` pull. A settled policy waits `PULL_INTERVAL`, and a
    /// test that changed what the control plane says would otherwise be
    /// asserting against a snapshot half a minute in the future.
    fn due_now(p: &mut CloudPolicy) {
        p.last_pull_ok = Some(Instant::now() - PULL_INTERVAL - Duration::from_secs(1));
    }

    /// Seat a lobby on `key` with `limit` and fill it to `already` clients, the
    /// way the relay does: `lobby_opened`, then one `peer_joined` per arrival.
    fn lobby_with(fake: &Arc<Fake>, limit: u32, already: u32) -> CloudPolicy {
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, limit)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.get(KEY).is_some()), "the snapshot never landed");
        assert_eq!(p.admit_host(Some(KEY), None), HostAdmission::Allow { prefix: Some('U') });
        p.lobby_opened("UABCDE", Some(KEY), Some("203.0.113.5".parse().unwrap()));
        for _ in 0..already {
            assert_eq!(p.admit_join("UABCDE"), JoinAdmission::Allow);
            p.peer_joined("UABCDE");
        }
        p
    }

    /// **A key's lobbies are counted, and a marked build is refused**.
    /// One shipped build being abused is revoked by its id
    /// and every other build keeps hosting; a key at its lobby ceiling is
    /// refused the next lobby with the number named, and a closed lobby makes
    /// room again.
    #[test]
    fn a_key_at_its_lobby_ceiling_and_a_blocked_build_are_refused_by_name() {
        let fake = Arc::new(Fake::default());
        let mut r = row(KEY, 20);
        r.max_lobbies = Some(2);
        r.blocked_builds = vec!["b_leaked".into()];
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![r],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.get(KEY).is_some()), "the snapshot never landed");
        // The marked build, and not the others.
        match p.admit_host(Some(KEY), Some("b_leaked")) {
            HostAdmission::Refuse { reason } => assert!(reason.contains("b_leaked") && reason.contains("fopull.com/cloud"), "{reason}"),
            other => panic!("a blocked build hosted: {other:?}"),
        }
        assert_eq!(p.admit_host(Some(KEY), Some("b_good")), HostAdmission::Allow { prefix: Some('U') });
        // Two lobbies open; the third is refused with the count.
        p.lobby_opened("UAAAAA", Some(KEY), None);
        assert_eq!(p.admit_host(Some(KEY), None), HostAdmission::Allow { prefix: Some('U') });
        p.lobby_opened("UBBBBB", Some(KEY), None);
        match p.admit_host(Some(KEY), None) {
            HostAdmission::Refuse { reason } => assert!(reason.contains("2 lobbies open"), "{reason}"),
            other => panic!("a third lobby was allowed past the ceiling: {other:?}"),
        }
        // Closing one makes room.
        p.lobby_closed("UAAAAA");
        assert_eq!(p.admit_host(Some(KEY), None), HostAdmission::Allow { prefix: Some('U') });
    }

    /// **The Phase 2 gate, in one test: 20 players get in and the 21st is told
    /// why.**
    ///
    /// The host counts against its own cap — it is a concurrent user like any
    /// other — so a 20-CCU key seats the host plus nineteen clients. The
    /// off-by-one here is the whole feature: refuse one early and a paying
    /// developer's lobby is short a player with no explanation; refuse one late
    /// and the limit does not mean what the pricing page says.
    /// Force a usage flush and hand back the batch that was posted.
    ///
    /// The POST happens on its own thread, so this waits for it rather than
    /// assuming — a bare `tick()` and an immediate read is a race that passes
    /// on a quiet machine and fails on a loaded one.
    fn flush_usage(p: &mut CloudPolicy, fake: &Arc<Fake>) -> Vec<UsageSample> {
        fake.usage_posts.lock().unwrap().clear();
        p.last_usage = Instant::now() - USAGE_INTERVAL - Duration::from_millis(1);
        p.tick();
        for _ in 0..200 {
            if !fake.usage_posts.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let posts = fake.usage_posts.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "one batch for the whole region, got {posts:?}");
        posts[0].clone()
    }

    fn listing(level: f64) -> Listing {
        Listing {
            tags: vec!["invaders".into()],
            data: vec![
                ("area".into(), floptle_net::ListingValue::Text("Sorrowful Fields".into())),
                ("level".into(), floptle_net::ListingValue::Number(level)),
            ],
            max: 4,
        }
    }

    /// Make the listings due now and return the PUT that goes out.
    fn put_now(p: &mut CloudPolicy, fake: &Arc<Fake>) -> (u64, Vec<ListingRow>) {
        // Whatever an earlier tick sent has to have come back first.
        assert!(settle(p, |p| !p.listing_put_in_flight), "a listings PUT never came back");
        fake.listing_puts.lock().unwrap().clear();
        p.last_listing_put = Some(Instant::now() - LISTING_HEARTBEAT - Duration::from_millis(1));
        p.listings_dirty = true;
        assert!(settle(p, |_| !fake.listing_puts.lock().unwrap().is_empty()), "no listings PUT went out");
        assert!(settle(p, |p| !p.listing_put_in_flight), "the PUT never came back");
        let puts = fake.listing_puts.lock().unwrap().clone();
        assert_eq!(puts.len(), 1, "one PUT for the whole box: {puts:?}");
        puts[0].clone()
    }

    /// **The PUT is the contract's example, built from what the relay holds.**
    /// The host said the tags, the data and the most players; the relay
    /// supplied the code, the key, the players actually in it and the round
    /// trip, and the body is the contract's golden JSON with only the key and
    /// the timestamps changed. The host hears "pending" at once and "listed"
    /// once the directory took it.
    #[test]
    fn a_listed_lobby_goes_out_as_the_contracts_row_and_its_host_hears_listed() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 1);
        assert_eq!(p.lobby_listed("UABCDE", &listing(12.0), None), ListingStatus::Pending);
        p.host_rtt("UABCDE", 38);
        let (at, rows) = put_now(&mut p, &fake);
        let golden: serde_json::Value = serde_json::from_str(&format!(
            r#"{{"at":{at},"listings":[
              {{"code":"UABCDE","key":"{KEY}","players":2,"max":4,"dedicated":false,
               "deployment_id":null,"host_rtt_ms":38,"listed_at":{},
               "tags":["invaders"],"data":{{"area":"Sorrowful Fields","level":12}}}}]}}"#,
            rows[0].listed_at
        ))
        .unwrap();
        assert_eq!(crate::control::listings_body(at, &rows), golden);
        assert!(rows[0].listed_at <= at && at - rows[0].listed_at < 60, "listed_at is when it was listed");
        assert_eq!(p.take_listing_states(), [("UABCDE".to_string(), ListingStatus::Listed)]);

        // Counted: a second player is in the next PUT, and the host is not
        // told "listed" again for it.
        p.peer_joined("UABCDE");
        let (_, rows) = put_now(&mut p, &fake);
        assert_eq!(rows[0].players, 3);
        assert!(p.take_listing_states().is_empty(), "the host was told the same thing twice");

        // Unlisted: the next PUT is the empty set, which clears the box.
        p.lobby_unlisted("UABCDE");
        let (_, rows) = put_now(&mut p, &fake);
        assert!(rows.is_empty(), "a withdrawn listing was sent again: {rows:?}");
    }

    /// **A row the directory dropped reaches the host as "refused", with the
    /// reason** — the one place a developer can learn their key is not one
    /// the directory knows.
    #[test]
    fn a_dropped_row_is_refused_to_its_host_with_the_reason() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 0);
        fake.drops.lock().unwrap().insert("UABCDE".into(), "unknown_key".into());
        p.lobby_listed("UABCDE", &listing(12.0), None);
        let _ = put_now(&mut p, &fake);
        let said = p.take_listing_states();
        match said.as_slice() {
            [(code, ListingStatus::Refused(why))] => {
                assert_eq!(code, "UABCDE");
                assert!(why.contains("does not know this game's key") && why.contains("unknown_key"), "{why}");
            }
            other => panic!("the host was not told its listing was refused: {other:?}"),
        }
    }

    /// **Sent on change, and on the heartbeat while anything is listed**, and
    /// never faster than every two seconds — the directory's contract. A
    /// relay with nothing listed sends nothing on the heartbeat.
    #[test]
    fn listings_go_out_on_change_and_on_the_heartbeat_and_no_faster() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 0);
        assert!(settle(&mut p, |p| !p.listing_put_in_flight && p.last_listing_put.is_some()));
        // The first PUT clears whatever a previous process left behind.
        assert!(fake.listing_puts.lock().unwrap().iter().any(|(_, r)| r.is_empty()), "a restarted relay did not clear its set");
        fake.listing_puts.lock().unwrap().clear();
        // Nothing listed: the heartbeat interval passes and nothing is sent.
        p.last_listing_put = Some(Instant::now() - LISTING_HEARTBEAT - Duration::from_millis(1));
        for _ in 0..20 {
            p.tick();
        }
        // A PUT runs on a worker; let anything that was sent come back before
        // asserting nothing was.
        assert!(settle(&mut p, |p| !p.listing_put_in_flight));
        assert!(fake.listing_puts.lock().unwrap().is_empty(), "an empty set went out on the heartbeat");
        // A change inside two seconds of the last PUT waits.
        p.last_listing_put = Some(Instant::now());
        p.lobby_listed("UABCDE", &listing(12.0), None);
        for _ in 0..20 {
            p.tick();
        }
        assert!(settle(&mut p, |p| !p.listing_put_in_flight));
        assert!(fake.listing_puts.lock().unwrap().is_empty(), "a change went out inside two seconds");
        p.last_listing_put = Some(Instant::now() - LISTING_PUT_MIN);
        assert!(settle(&mut p, |_| !fake.listing_puts.lock().unwrap().is_empty()), "the change never went out");
        assert!(settle(&mut p, |p| !p.listing_put_in_flight));
        // Unchanged, it goes again on the heartbeat, so the directory does not
        // forget it.
        fake.listing_puts.lock().unwrap().clear();
        p.last_listing_put = Some(Instant::now() - LISTING_HEARTBEAT);
        assert!(settle(&mut p, |_| !fake.listing_puts.lock().unwrap().is_empty()), "no heartbeat");
    }

    /// A dedicated server lists with nobody in it counted as a player.
    #[test]
    fn a_dedicated_server_lists_as_dedicated_with_no_seat_for_itself() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 0);
        p.host_is_dedicated("UABCDE");
        p.lobby_listed("UABCDE", &listing(12.0), Some("dep_1"));
        let (_, rows) = put_now(&mut p, &fake);
        assert_eq!((rows[0].players, rows[0].dedicated), (0, true));
        assert_eq!(rows[0].deployment_id.as_deref(), Some("dep_1"));
    }

    /// Force a flush and hand back the `box` object that rode with it.
    fn flush_box(p: &mut CloudPolicy, fake: &Arc<Fake>) -> RelayBox {
        fake.boxes.lock().unwrap().clear();
        flush_usage(p, fake);
        let boxes = fake.boxes.lock().unwrap().clone();
        assert_eq!(boxes.len(), 1, "one box object per usage POST");
        boxes[0].clone()
    }

    fn reservation(code: &str, key: &str, state: &str) -> crate::control::Reservation {
        serde_json::from_value(serde_json::json!({"code":code,"key":key,"state":state}))
            .expect("a reservation")
    }

    /// Seat a policy holding one reservation, primed.
    fn with_reservation(state: &str) -> (CloudPolicy, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![reservation("U5FEFJ", KEY, state)],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.get(KEY).is_some()), "the snapshot never landed");
        (p, fake)
    }

    /// ⚠ **A join for a sleeping server is held, never refused**.
    ///
    /// `Refuse` means *this will never succeed* — that is its whole purpose.
    /// A player holding six characters their friend wrote down would be told
    /// the game does not exist, which is the failure a surviving code exists to
    /// prevent. A code that survives a sleep and is then refused on use is the
    /// same broken experience with better bookkeeping.
    #[test]
    fn a_join_for_a_sleeping_server_wakes_it_rather_than_refusing() {
        let (mut p, fake) = with_reservation("sleeping");
        match p.admit_join("U5FEFJ") {
            JoinAdmission::Starting { detail } => {
                assert!(!detail.is_empty(), "a game needs something to print");
            }
            other => panic!("a sleeping server was not held: {other:?}"),
        }
        assert_eq!(fake.wakes.lock().unwrap().as_slice(), ["U5FEFJ"], "nothing was woken");
    }

    /// ⚠ **A server the developer stopped is refused, and that is honest.**
    ///
    /// `stopped` and `sleeping` are opposite facts. Sleeping is the platform
    /// saving money on a server its owner still expects to work; stopped is a
    /// decision somebody made — and a stranger's join must never restart a
    /// server its owner turned off.
    #[test]
    fn a_join_for_a_server_its_owner_stopped_is_refused_and_wakes_nothing() {
        let (mut p, fake) = with_reservation("stopped");
        assert!(
            matches!(p.admit_join("U5FEFJ"), JoinAdmission::Refuse { .. }),
            "a stopped server was treated as sleeping"
        );
        assert!(
            fake.wakes.lock().unwrap().is_empty(),
            "a stranger's join restarted a server its owner had stopped"
        );
    }

    /// **One wake per code, however many friends type it at once.**
    #[test]
    fn a_lobby_full_of_friends_asks_the_control_plane_once() {
        let (mut p, fake) = with_reservation("sleeping");
        for _ in 0..5 {
            let _ = p.admit_join("U5FEFJ");
        }
        assert_eq!(fake.wakes.lock().unwrap().len(), 1, "one POST per code, not per joiner");
    }

    /// ⚠ **Only the key that owns a code may reclaim it.**
    ///
    /// The code is the product's promise and the key is the only proof of
    /// ownership. If any host could name any code, a stranger could take over
    /// somebody's lobby address by asking for it.
    #[test]
    fn a_code_is_reclaimed_only_by_the_key_that_owns_it() {
        let (mut p, _f) = with_reservation("live");
        assert!(p.claim_code(Some(KEY), "U5FEFJ"), "the owner could not reclaim its own code");
        assert!(
            !p.claim_code(Some("fk_live_SOMEBODY_ELSE"), "U5FEFJ"),
            "a stranger reclaimed a code they do not own"
        );
        assert!(!p.claim_code(None, "U5FEFJ"), "a keyless host reclaimed a reserved code");
        assert!(!p.claim_code(Some(KEY), "UZZZZZ"), "an unreserved code was 'reclaimed'");
    }

    /// ⚠ **A reserved code is never minted for somebody else**, and a relay
    /// that has not pulled a snapshot yet does not mint at all.
    ///
    /// The second half is the one that bites: a freshly restarted relay knows
    /// no reservations, so every code it invents is one that might already be
    /// promised to a sleeping deployment — and handing those six characters to
    /// a stranger is exactly what this mechanism exists to prevent.
    #[test]
    fn a_relay_that_knows_no_reservations_does_not_invent_codes() {
        let fake = Arc::new(Fake::default());
        let p = policy(fake.clone());
        assert!(!p.may_mint(), "a relay with no snapshot minted a code it could not vet");

        let (p, _f) = with_reservation("sleeping");
        assert!(p.may_mint(), "a primed relay must mint as usual");
        assert!(p.code_is_reserved("U5FEFJ"), "a reserved code was mintable");
        assert!(!p.code_is_reserved("UZZZZZ"), "an ordinary code was treated as reserved");
    }

    /// **A reservation the control plane released stops being reserved here.**
    ///
    /// The snapshot is replaced whole rather than merged. Merging would lock a
    /// released code out of circulation for as long as this process lives.
    #[test]
    fn a_released_reservation_is_forgotten_rather_than_merged() {
        let (mut p, fake) = with_reservation("sleeping");
        assert!(p.code_is_reserved("U5FEFJ"));
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c2".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        due_now(&mut p);
        assert!(
            settle(&mut p, |p| !p.code_is_reserved("U5FEFJ")),
            "a released code is still reserved — the snapshot was merged, not replaced"
        );
    }

    /// ⚠ **A control plane this relay cannot reach holds the joiner** rather
    /// than refusing.
    ///
    /// The same failing-open rule the rest of this file follows: an outage and
    /// a deleted game must never look the same to a player, and this one is
    /// recoverable by waiting.
    #[test]
    fn an_unreachable_control_plane_holds_the_joiner_rather_than_refusing() {
        let (mut p, fake) = with_reservation("sleeping");
        *fake.wake_fails.lock().unwrap() = true;
        assert!(
            matches!(p.admit_join("U5FEFJ"), JoinAdmission::Starting { .. }),
            "an outage was reported to the player as a game that does not exist"
        );
    }

    /// ⚠ **The relay reports its own load, and the numbers are real**.
    ///
    /// This box is where a signup surge lands first — every free-tier player in
    /// a region goes through it, long before anyone rents a dedicated server —
    /// and until now it said nothing about itself at all, so the way we would
    /// have learned it was overloaded is complaints.
    #[test]
    fn the_relay_reports_its_own_saturation_alongside_the_usage() {
        let fake = Arc::new(Fake::default());
        let mut p = policy(fake.clone());
        p.lobby_opened("UABCDE", Some(KEY), None);
        p.peer_joined("UABCDE");
        p.peer_joined("UABCDE");
        // 1 MB out, 100 KB in — a relay multiplies traffic, so egress is the
        // larger half and it is the half that is metered and capped.
        p.forwarded("UABCDE", 100_000, 1_000_000);

        let b = flush_box(&mut p, &fake);
        assert!(!b.host.is_empty(), "the row has to name its box");
        assert_eq!(b.lobbies, 1);
        // Two joiners plus the listen host, the one definition `host_seat` gives.
        assert_eq!(b.peers, 3, "occupancy counts the way the ceiling counts");

        // ⚠ The ceiling this box actually reaches. 0.48 Gbps is 60 MB/s, so
        // this number is what says how close the link is — not free memory.
        let egress = b.egress_bytes_per_sec.expect("egress is the relay's real ceiling");
        let ingress = b.ingress_bytes_per_sec.expect("ingress");
        assert!(egress > ingress, "a relay forwards more than it receives: {egress} vs {ingress}");
        assert!(egress > 0, "a megabyte moved and the rate came out zero");

        // `load1` is meaningless without knowing it is out of one OCPU.
        assert!(b.cores.is_some_and(|c| c > 0), "load1 cannot be read without cores");
    }

    /// **A second window does not re-report the first window's bytes.**
    ///
    /// The rate is drained per flush. If it accumulated instead, a relay that
    /// carried one busy minute would report that minute's traffic forever and
    /// read as permanently saturated — and the control plane would price a
    /// machine against it.
    #[test]
    fn a_quiet_window_after_a_busy_one_reports_quiet() {
        let fake = Arc::new(Fake::default());
        let mut p = policy(fake.clone());
        p.lobby_opened("UABCDE", Some(KEY), None);
        p.forwarded("UABCDE", 100_000, 1_000_000);
        let busy = flush_box(&mut p, &fake).egress_bytes_per_sec.expect("egress");
        assert!(busy > 0);

        let quiet = flush_box(&mut p, &fake).egress_bytes_per_sec.expect("egress");
        assert_eq!(quiet, 0, "the busy window was reported twice");
    }

    /// ⚠ **An empty sample is `None`, not a fast relay.**
    ///
    /// `step_p95_ms: 0` would make a relay whose loop never ran read as the
    /// quickest box in the fleet. This is the silent-failure shape this
    /// codebase keeps paying for: the broken case and the healthy case
    /// producing the same number.
    #[test]
    fn a_loop_that_never_ticked_reports_nothing_rather_than_zero() {
        assert_eq!(p95(&mut []), None, "no samples is not 0.0 ms");
        assert_eq!(p95(&mut [4.0]), Some(4.0));
        // Nearest-rank over a known set: 95% of 20 samples is the 19th.
        let mut v: Vec<f32> = (1..=20).map(|i| i as f32).collect();
        assert_eq!(p95(&mut v), Some(19.0));
        // The top sample must be reachable and must not index off the end.
        assert_eq!(p95(&mut [1.0, 2.0]), Some(2.0));
    }

    /// **An idle dedicated server is not a player**.
    ///
    /// Occupancy is clients plus the host, which is right for a listen host —
    /// that person is playing — and an off-by-one for a box nobody is sitting
    /// at. Measured on the live region: a Forgery server whose own status file
    /// said `"peers": 0` was reported as `ccu=1`, so the developer's page said
    /// "1 in this game right now" about an empty server.
    ///
    /// Both halves are asserted, because the failure that matters is the two
    /// drifting apart: the same rule decides the number a page shows and the
    /// number a ceiling is measured against.
    #[test]
    fn an_idle_dedicated_server_is_not_counted_as_a_player() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 0);

        // A listen host is somebody playing, and still counts.
        assert_eq!(flush_usage(&mut p, &fake)[0].ccu, 1, "a listen host is a player");

        p.host_is_dedicated("UABCDE");
        assert_eq!(
            flush_usage(&mut p, &fake)[0].ccu,
            0,
            "an empty dedicated server has nobody on it"
        );

        // …and it counts its actual players, rather than becoming uncountable.
        p.peer_joined("UABCDE");
        p.peer_joined("UABCDE");
        assert_eq!(flush_usage(&mut p, &fake)[0].ccu, 2, "two players are two players");
    }

    /// **A dedicated server does not spend one of the account's seats**.
    ///
    /// The same off-by-one, on the side that a player actually feels: at a
    /// ceiling of N, a dedicated server was seating N−1 people and turning the
    /// Nth away — the exact moment the seat-limit message is trying to turn
    /// into good news, spoiled by arriving one player early.
    #[test]
    fn a_dedicated_server_does_not_spend_a_seat_at_the_ceiling() {
        // A listen host with four players is full at five, because the host is
        // the fifth person in the game.
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 5, 4);
        assert!(
            matches!(p.admit_join("UABCDE"), JoinAdmission::Refuse { .. }),
            "host + 4 players IS five people"
        );

        // The same lobby hosted by a box seats five players.
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 5, 4);
        p.host_is_dedicated("UABCDE");
        assert_eq!(
            p.admit_join("UABCDE"),
            JoinAdmission::Allow,
            "the fifth player was turned away so a server could hold their seat"
        );
        p.peer_joined("UABCDE");
        assert!(
            matches!(p.admit_join("UABCDE"), JoinAdmission::Refuse { .. }),
            "and the ceiling still bites at five"
        );
    }

    /// **A region cannot be priced from players and lobbies alone**.
    ///
    /// Egress is what a region is billed for, and until now a usage sample
    /// carried occupancy and nothing about traffic — so the one number that
    /// costs money was the one nobody had. The two byte figures are kept apart
    /// rather than assumed equal because they diverge exactly when something is
    /// wrong: a datagram for a peer who has just left is received and never
    /// forwarded.
    #[test]
    fn a_usage_sample_carries_the_bytes_and_the_refusals() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 0);

        // Traffic both ways, and one datagram that arrives for nobody.
        p.forwarded("UABCDE", 1000, 1000);
        p.forwarded("UABCDE", 500, 500);
        p.forwarded("UABCDE", 300, 0); // the peer had already left

        // …and a ceiling episode, which is a different fact from a bad code.
        let mut full = lobby_with(&fake, 1, 0); // the host alone fills a 1-seat plan
        let _ = full.admit_join("UABCDE");
        let _ = full.admit_join("UABCDE");
        assert_eq!(full.refused.get(KEY).copied(), Some(2), "both refusals counted");

        let s = flush_usage(&mut p, &fake);
        let row = s.iter().find(|s| s.key == KEY).expect("a row for the key");
        assert_eq!(row.bytes_in, 1800, "everything that arrived");
        assert_eq!(row.bytes_out, 1500, "…and only what left");
        assert_ne!(row.bytes_in, row.bytes_out, "the two are not the same number");
        assert_eq!(row.ccu, 1, "the occupancy is still there");
    }

    /// A sample says which addresses a key's lobbies are hosted from, and the
    /// breakdown sums to the lobby count. Counting and showing, refusing
    /// nothing, starts here. A host that comes back from a different address after
    /// a blip is counted where it is now.
    #[test]
    fn a_usage_sample_partitions_a_keys_lobbies_by_host_address() {
        let fake = Arc::new(Fake::default());
        let a: std::net::IpAddr = "203.0.113.5".parse().unwrap();
        let b: std::net::IpAddr = "198.51.100.9".parse().unwrap();
        let mut p = lobby_with(&fake, 20, 0); // UABCDE from 203.0.113.5
        assert_eq!(p.admit_host(Some(KEY), None), HostAdmission::Allow { prefix: Some('U') });
        p.lobby_opened("UBBBBB", Some(KEY), Some(a));
        assert_eq!(p.admit_host(Some(KEY), None), HostAdmission::Allow { prefix: Some('U') });
        p.lobby_opened("UCCCCC", Some(KEY), Some(b));

        let s = flush_usage(&mut p, &fake);
        let row = s.iter().find(|s| s.key == KEY).expect("a row for the key");
        assert_eq!(row.lobbies, 3);
        assert_eq!(
            row.hosts,
            vec![HostAddress { address: a, lobbies: 2 }, HostAddress { address: b, lobbies: 1 }],
            "two from one address, one from another, busiest first"
        );

        // The host of uccccc blips and comes back from somewhere else; one
        // lobby closes. The next sample says where things are now.
        p.lobby_host_lost("UCCCCC");
        p.lobby_host_returned("UCCCCC", Some(a));
        p.lobby_closed("UBBBBB");
        let s = flush_usage(&mut p, &fake);
        let row = s.iter().find(|s| s.key == KEY).expect("a row for the key");
        assert_eq!(row.lobbies, 2);
        assert_eq!(row.hosts, vec![HostAddress { address: a, lobbies: 2 }]);
        let total: u32 = row.hosts.iter().map(|h| h.lobbies).sum();
        assert_eq!(total, row.lobbies, "hosts must partition lobbies");
        // A closed lobby's address is forgotten — a relay that runs for a
        // month opens a great many lobbies, and a map that only grows is a
        // leak with a six-character key.
        assert_eq!(p.host_of.len(), 2, "a closed lobby's address is still held: {:?}", p.host_of);
    }

    /// A lobby that filled up and emptied again inside one interval is the
    /// busiest lobby there was, and its bytes must still find their key.
    ///
    /// `of_lobby` forgets a closed lobby, so without `closed_keys` its traffic
    /// folds under an empty key and is dropped — precisely the traffic that
    /// mattered most going unbilled.
    #[test]
    fn a_lobby_that_closed_inside_the_interval_is_still_billed() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 0);
        p.forwarded("UABCDE", 4096, 4096);
        p.lobby_closed("UABCDE");

        let s = flush_usage(&mut p, &fake);
        let row = s.iter().find(|s| s.key == KEY).expect("a closed lobby still reports its bytes");
        assert_eq!(row.bytes_in, 4096);
        assert_eq!(row.bytes_out, 4096);
        assert_eq!(row.lobbies, 0, "it is gone, and it still carried the traffic");
    }

    /// The counters are per interval, not cumulative: a control plane summing
    /// them must not double-count.
    #[test]
    fn the_counters_reset_each_interval() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 0);
        p.forwarded("UABCDE", 100, 100);
        let first = flush_usage(&mut p, &fake);
        assert_eq!(first.iter().find(|s| s.key == KEY).unwrap().bytes_in, 100);

        let second = flush_usage(&mut p, &fake);
        let row = second.iter().find(|s| s.key == KEY).expect("still occupied, so still reported");
        assert_eq!(row.bytes_in, 0, "the interval's bytes were reported once");
        assert_eq!(row.refused_joins, 0);
    }

    /// Everything the policy has said to the operator's journal so far.
    fn fake_log(p: &CloudPolicy) -> String {
        p.status.lock().map(|s| s.log.join("\n")).unwrap_or_default()
    }

    #[test]
    fn the_twenty_first_player_is_refused_and_the_twentieth_is_not() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 18);

        // Nineteen clients + the host = twenty people. Still room for nobody
        // else, but this one gets in.
        assert_eq!(p.admit_join("UABCDE"), JoinAdmission::Allow, "the 20th player belongs inside");
        p.peer_joined("UABCDE");

        let JoinAdmission::Refuse { reason } = p.admit_join("UABCDE") else {
            panic!("the 21st player must be refused");
        };

        // The negative is the point. Naming the game, the number, the plan
        // and the price page is wrong here: The person reading it is a friend of the developer
        // holding a lobby code: they are not the customer, they cannot upgrade
        // anything, and every one of those four is noise to them and
        // embarrassing for the developer.
        assert_eq!(reason, FULL_RIGHT_NOW);
        for leak in ["forgery", "20", "free", "plan", "fopull.com", "limit", "upgrade"] {
            assert!(
                !reason.to_lowercase().contains(leak),
                "the joiner must not be told {leak:?}: {reason}"
            );
        }

        // …and the developer, who can act on it, gets all of it — once.
        let said = fake_log(&p);
        assert!(said.contains("20 players are in your games"), "names the number: {said}");
        assert!(said.contains("free plan"), "names the plan: {said}");
        assert!(
            said.contains("nobody playing was disconnected"),
            "the reassurance is the half that stops it reading as a fault: {said}"
        );
        assert!(
            said.contains("https://fopull.com/cloud/games/forgery"),
            "and where to raise it, for THIS game: {said}"
        );
        // "limit" is banned from this copy on both sides of the product — the
        // website enforces it too, and one event described in two vocabularies
        // is its own confusion.
        assert!(!said.to_lowercase().contains("limit"), "the word is `ceiling`: {said}");

        // **Once per episode, not once per refusal.** A busy game at its
        // ceiling refuses constantly; a line per refusal is a flood that gets
        // muted, taking the one message that matters with it.
        for _ in 0..5 {
            let _ = p.admit_join("UABCDE");
        }
        let again = fake_log(&p);
        assert_eq!(
            again.matches("players are in your games").count(),
            1,
            "the host was told once per refused join: {again}"
        );

        // Six refusals were still counted, which is what the control plane
        // meters.
        assert_eq!(p.refused.get(KEY).copied(), Some(6));
    }

    /// **A developer already on the top plan is not offered an upgrade.**
    ///
    /// The website's ceiling copy gives a Studio account a person to talk to
    /// rather than an upgrade button, because there is nothing above it to
    /// sell — and the console line describing the same event should not say
    /// "raise the ceiling" to somebody who cannot (W's note).
    #[test]
    fn a_studio_host_is_offered_a_conversation_and_not_an_upgrade() {
        let free = host_at_cap_notice(20, "free", "forgery");
        assert!(free.contains("Raise the ceiling: https://fopull.com/cloud/games/forgery"), "{free}");
        let studio = host_at_cap_notice(500, "studio", "forgery");
        assert!(!studio.to_lowercase().contains("raise"), "nothing to raise it to: {studio}");
        assert!(studio.contains("https://fopull.com/cloud/games/forgery"), "still says where: {studio}");
        assert!(studio.contains("500 players"), "and still says the number: {studio}");
        assert!(!studio.to_lowercase().contains("limit"), "the word is `ceiling`: {studio}");
    }

    /// **A live session is never broken for a cap.** Reaching the limit refuses
    /// the next arrival and touches nobody who is already playing — which is
    /// why the check lives on the join path and nowhere else. A cap that could
    /// drop a player mid-match would make hitting your own limit a crash.
    #[test]
    fn a_session_at_its_cap_keeps_running() {
        let fake = Arc::new(Fake::default());
        let mut p = lobby_with(&fake, 20, 19);
        assert!(matches!(p.admit_join("UABCDE"), JoinAdmission::Refuse { .. }), "full");

        // Nobody already inside is dropped, swept or re-counted by being
        // refused — the nineteen clients and their host are exactly where they
        // were, and stay there.
        assert_eq!(p.live.get("UABCDE").copied(), Some(19), "nobody was dropped");
        assert!(
            matches!(p.admit_join("UABCDE"), JoinAdmission::Refuse { .. }),
            "and the refusal is stable rather than alternating"
        );
        assert_eq!(p.live.get("UABCDE").copied(), Some(19), "a refusal changes no occupancy");
    }

    /// **A cap that pooled across the account bites even when this lobby is
    /// small.** `account_over_limit` rides the snapshot — it is the control
    /// plane's sum across every region — so a developer running two games at
    /// once is refused the *host*, with a sentence about the account rather
    /// than about this lobby, which is a different problem to explain.
    #[test]
    fn an_account_over_its_pooled_limit_cannot_open_a_new_lobby() {
        let fake = Arc::new(Fake::default());
        let mut over = row(KEY, 20);
        over.account_over_limit = true;
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![over],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.get(KEY).is_some()), "the snapshot never landed");

        let HostAdmission::Refuse { reason } = p.admit_host(Some(KEY), None) else {
            panic!("an account over its pooled limit must not open another lobby");
        };
        // A host refused at host time is the same event as a join refused at
        // the ceiling, so it says the same thing rather than a generic
        // "refused" — and this one is the developer, so it
        // carries the number, the reassurance and the portal.
        assert!(reason.contains("20 players are in your games"), "names the number: {reason}");
        assert!(reason.contains("nobody playing was disconnected"), "{reason}");
        assert!(reason.contains("https://fopull.com/cloud/games/forgery"), "{reason}");
        assert!(!reason.to_lowercase().contains("limit"), "the word is `ceiling`: {reason}");
    }

    /// **Rule 1, and the one that bites.** A key minted since the last pull is
    /// not in the snapshot — and a relay that read "not in my map" as "refuse"
    /// would fail every developer's first host of a new game, intermittently,
    /// for thirty seconds, with a key that is perfectly good.
    #[test]
    fn a_key_the_snapshot_has_never_carried_is_asked_about_not_refused() {
        let fake = Arc::new(Fake::default());
        fake.cold.lock().unwrap().insert(NEW.into(), Ok(row(NEW, 20)));
        let mut p = policy(fake);
        // Prime it, so this is genuinely "absent from a snapshot we have".
        assert!(settle(&mut p, |p| p.snapshot_age_s().is_some()), "never pulled");

        let first = p.admit_host(Some(NEW), None);
        assert_eq!(first, HostAdmission::Pending, "an unknown key must be asked about, not judged");
        assert!(
            settle(&mut p, |p| p.admit_host(Some(NEW), None)
                == HostAdmission::Allow { prefix: Some('U') }),
            "the cold path never resolved the new key"
        );
    }

    /// **Rule 2.** A relay that has never reached the control plane knows
    /// nothing at all, and must not answer as though it knows a key is bad.
    ///
    /// It has no branch of its own — with no snapshot every key is absent, so
    /// rule 1 carries it — but it is asserted separately because it is a
    /// different failure in production (a whole region refusing every host on
    /// boot, rather than one new key being turned away) and because the day
    /// somebody makes absence mean refusal, this is the test that says a cold
    /// start is when it hurts most.
    #[test]
    fn a_relay_with_no_snapshot_yet_asks_rather_than_refusing() {
        let fake = Arc::new(Fake::default());
        *fake.pull_err.lock().unwrap() = Some(ControlError::Unavailable("boot".into()));
        fake.cold.lock().unwrap().insert(KEY.into(), Ok(row(KEY, 20)));
        let mut p = policy(fake);
        assert_eq!(p.snapshot_age_s(), None, "nothing has landed");
        assert_eq!(
            p.admit_host(Some(KEY), None),
            HostAdmission::Pending,
            "with no snapshot, every key is a question"
        );
    }

    /// **A failing pull backs off and is logged on a schedule, and recovery
    /// says how long it was**. The live relay retried about
    /// fifteen times a second through a nine-hour edge outage and logged every
    /// one, until its own lines evicted its journal — the primary evidence for
    /// every incident on that box. Serving the stale snapshot was right; the
    /// rate was the defect.
    #[test]
    fn a_failing_pull_backs_off_logs_once_a_minute_and_reports_the_window_on_recovery() {
        let fake = Arc::new(Fake::default());
        // A good snapshot first, so there is something to serve.
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.get(KEY).is_some()), "the snapshot never landed");
        let pulls_before = fake.cursors_seen.lock().unwrap().len();

        // The edge starts answering 530. Tick as the binary does — every
        // millisecond — for a third of a second.
        *fake.pull_err.lock().unwrap() = Some(ControlError::Unavailable("HTTP 530".into()));
        due_now(&mut p);
        for _ in 0..300 {
            p.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
        let pulls = fake.cursors_seen.lock().unwrap().len() - pulls_before;
        assert_eq!(pulls, 1, "a failing pull was retried {pulls} times in 300 ms — the storm");
        assert!(p.retry_after >= Duration::from_secs(2), "the retry interval did not grow: {:?}", p.retry_after);
        // Lines about the failure — the "full resync" line is not one.
        let failure_lines = |p: &CloudPolicy| -> usize {
            fake_log(p).lines().filter(|l| l.contains("530") || l.contains("recovered after")).count()
        };
        let log = fake_log(&p);
        assert_eq!(failure_lines(&p), 1, "one line per failure, not per attempt:\n{log}");
        assert!(log.contains("serving the last one") && log.contains("backoff"), "{log}");
        // Still serving, still hosting: failing open is the design.
        assert_eq!(p.admit_host(Some(KEY), None), HostAdmission::Allow { prefix: Some('U') });

        // Two more failures, retried at once: still no new line — the next one
        // is due a minute after the first.
        for _ in 0..2 {
            p.retry_at = Some(Instant::now());
            assert!(settle(&mut p, |p| !p.pull_in_flight && p.retry_at.is_some_and(|t| t > Instant::now())));
        }
        assert_eq!(failure_lines(&p), 1, "{}", fake_log(&p));
        assert!(p.retry_after <= PULL_INTERVAL, "the backoff grew past the healthy cadence");

        // The minute passes: one more line, and it says "still".
        p.last_fail_log = Some(Instant::now() - FAIL_LOG_INTERVAL);
        p.retry_at = Some(Instant::now());
        assert!(settle(&mut p, |p| failure_lines(p) == 2));
        assert!(fake_log(&p).contains("still failing"), "{}", fake_log(&p));

        // The edge recovers: one line with the window in it, and the cadence
        // is back to normal.
        *fake.pull_err.lock().unwrap() = None;
        p.retry_at = Some(Instant::now());
        assert!(settle(&mut p, |p| p.retry_at.is_none()));
        let log = fake_log(&p);
        assert!(log.contains("recovered after") && log.contains("failed pulls") && log.contains("old at the end"), "{log}");
        assert_eq!(p.retry_after, RETRY_MIN);
        assert_eq!(failure_lines(&p), 3, "{log}");
    }

    /// **Rule 3.** A `full` page replaces. A relay that merged one would keep
    /// serving keys the control plane has forgotten — which, since a full page
    /// is what an unrecognised cursor gets answered with, is exactly when it
    /// matters.
    #[test]
    fn a_full_snapshot_replaces_rather_than_merging() {
        let fake = Arc::new(Fake::default());
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.len() == 1), "the first page never landed");

        // A full page that no longer carries KEY.
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c2".into()),
            full: true,
            keys: vec![row(NEW, 20)],
            removed: vec![],
            reserved: vec![],
        });
        due_now(&mut p);
        assert!(
            settle(&mut p, |p| p.keys.len() == 1 && p.keys.get(KEY).is_none()),
            "the replaced page still holds the old key: {} key(s)",
            p.keys.len()
        );
    }

    /// **An explicit removal is a revocation** — the other half of rule 1, and
    /// the reason rule 1 is safe. Absence is a question; `removed` is an
    /// answer.
    #[test]
    fn an_explicitly_removed_key_stops_hosting() {
        let fake = Arc::new(Fake::default());
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.len() == 1));
        assert_eq!(p.admit_host(Some(KEY), None), HostAdmission::Allow { prefix: Some('U') });

        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c2".into()),
            full: false,
            keys: vec![],
            removed: vec![KEY.into()],
            reserved: vec![],
        });
        due_now(&mut p);
        // It hangs on the cold path rather than refusing outright, which is
        // rule 1 doing its job — but it does not host.
        assert!(
            settle(&mut p, |p| p.keys.get(KEY).is_none()),
            "the removal never applied"
        );
        assert_ne!(
            p.admit_host(Some(KEY), None),
            HostAdmission::Allow { prefix: Some('U') },
            "a removed key must not keep hosting"
        );
    }

    /// **Rule 4.** A cold lookup that never comes back must not leave a host
    /// waiting forever: it is floored to the free tier, which is generous to a
    /// real developer and worthless to anyone trying to get free hosting out of
    /// an outage.
    #[test]
    fn a_cold_lookup_that_never_answers_is_floored_rather_than_left_hanging() {
        let fake = Arc::new(Fake::default());
        // `cold` has no entry for new, so `authorize` hangs.
        let mut p = policy(fake);
        assert!(settle(&mut p, |p| p.snapshot_age_s().is_some()));
        assert_eq!(p.admit_host(Some(NEW), None), HostAdmission::Pending);
        // Pretend the deadline passed rather than waiting it out.
        p.cold.get_mut(NEW).unwrap().started =
            Instant::now() - floptle_net::HOST_DECISION_DEADLINE - Duration::from_millis(1);
        p.tick();
        assert_eq!(
            p.admit_host(Some(NEW), None),
            HostAdmission::Allow { prefix: Some('U') },
            "a host must not wait on a control plane that is not answering"
        );
    }

    /// **Rule 5.** How stale the snapshot is has to be visible — "revocation
    /// within 30 s" is a promise that holds only while the pull succeeds, and
    /// "why is a revoked key still working" needs an answer that is not
    /// guesswork.
    #[test]
    fn snapshot_age_is_observable_and_starts_unknown() {
        let fake = Arc::new(Fake::default());
        let mut p = policy(fake);
        assert_eq!(p.snapshot_age_s(), None, "never pulled is not the same as fresh");
        assert!(settle(&mut p, |p| p.snapshot_age_s().is_some()), "never pulled");
    }

    /// **An outage is not a bad credential, and it must not move the cursor.**
    /// A 503 while the control plane's tables are missing is a deploy window;
    /// advancing the cursor through one would silently lose the deltas that
    /// happened during it.
    #[test]
    fn an_outage_serves_the_last_snapshot_and_does_not_advance_the_cursor() {
        let fake = Arc::new(Fake::default());
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.len() == 1));

        *fake.pull_err.lock().unwrap() =
            Some(ControlError::Unavailable("cloud_hosting_unavailable".into()));
        p.last_pull_ok = Some(Instant::now() - PULL_INTERVAL - Duration::from_secs(1));
        for _ in 0..5 {
            p.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
        // Still serving real limits, from the snapshot it holds.
        assert_eq!(
            p.admit_host(Some(KEY), None),
            HostAdmission::Allow { prefix: Some('U') },
            "an outage must degrade to last-known limits, not to a refusal"
        );
        let seen = fake.cursors_seen.lock().unwrap().clone();
        assert!(
            seen.iter().skip(1).all(|c| c.as_deref() == Some("c1")),
            "the cursor moved through an outage: {seen:?}"
        );
    }

    /// **A refused box token is a configuration error, not an outage, and it
    /// must not become free untracked hosting.**
    ///
    /// An outage is survivable because the snapshot carries real limits through
    /// it. A rejected credential means there is no snapshot and never will be —
    /// so a relay that floored every key to the free tier here would be handing
    /// out precisely the untracked hosting managed mode exists to close, while
    /// looking healthy. It refuses instead, and the sentence names the operator
    /// rather than the developer, because it is not their key that is wrong.
    #[test]
    fn a_refused_box_token_refuses_hosts_rather_than_giving_away_free_hosting() {
        let fake = Arc::new(Fake::default());
        *fake.pull_err.lock().unwrap() = Some(ControlError::Denied("HTTP 401".into()));
        let mut p = policy(fake);
        for _ in 0..20 {
            p.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        match p.admit_host(Some(KEY), None) {
            HostAdmission::Refuse { reason } => {
                assert!(reason.contains("not configured"), "{reason}");
                assert!(
                    reason.contains("nothing is wrong with your project"),
                    "blame the operator, not the developer: {reason}"
                );
            }
            other => panic!("a misconfigured relay must not host: {other:?}"),
        }
    }

    /// …but a key the snapshot already carries keeps hosting through it. The
    /// limits in hand are real and the usage buffers, so the games already
    /// running do not stop because somebody has to re-mint a token — only the
    /// keys this relay would have to *ask* about do.
    #[test]
    fn a_token_refused_after_a_good_snapshot_keeps_serving_that_snapshot() {
        let fake = Arc::new(Fake::default());
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.len() == 1));

        *fake.pull_err.lock().unwrap() = Some(ControlError::Denied("HTTP 401".into()));
        due_now(&mut p);
        for _ in 0..20 {
            p.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            p.admit_host(Some(KEY), None),
            HostAdmission::Allow { prefix: Some('U') },
            "a key we hold real limits for must keep hosting while the token is fixed"
        );
        // …and a key we would have to ask about does not, because we cannot
        // ask and cannot meter it.
        assert!(
            matches!(p.admit_host(Some(NEW), None), HostAdmission::Refuse { .. }),
            "an unverifiable key must not be floored into free untracked hosting"
        );
    }

    /// The rule at this layer: no key, no managed relay — and the sentence
    /// names both ways out.
    #[test]
    fn a_keyless_host_is_refused_with_somewhere_to_go() {
        let mut p = policy(Arc::new(Fake::default()));
        let r = p.admit_host(None, None);
        match r {
            HostAdmission::Refuse { reason } => {
                assert!(reason.contains("fopull.com/cloud"), "{reason}");
                assert!(reason.contains("self-host floptle-relay"), "{reason}");
            }
            other => panic!("a keyless host must be refused, got {other:?}"),
        }
        // An empty string is not a key either.
        assert!(matches!(p.admit_host(Some(""), None), HostAdmission::Refuse { .. }));
    }

    /// **Usage is a batch on a timer, never an event per lobby.** The control
    /// plane's database also runs the live business, and a busy game opening
    /// and closing lobbies would otherwise become a write per second.
    #[test]
    fn usage_is_one_post_per_interval_however_busy_the_relay_is() {
        let fake = Arc::new(Fake::default());
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.len() == 1));
        p.lobby_opened("UABCDE", Some(KEY), None);

        // A hundred lobby events, and the clock has not moved on.
        for _ in 0..100 {
            p.peer_joined("UABCDE");
            p.peer_left("UABCDE");
            p.tick();
        }
        assert!(
            fake.usage_posts.lock().unwrap().is_empty(),
            "lobby churn must not post; only the timer posts"
        );

        p.last_usage = Instant::now() - USAGE_INTERVAL - Duration::from_millis(1);
        p.tick();
        for _ in 0..40 {
            if !fake.usage_posts.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let posts = fake.usage_posts.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "one batch for the whole region, got {posts:?}");
        assert_eq!(posts[0].len(), 1, "one row per key");
        assert_eq!(posts[0][0].key, KEY);
        assert_eq!(posts[0][0].lobbies, 1);
    }

    /// **An idle relay still checks in**.
    ///
    /// A region's health is derived from how long ago its box token was last
    /// seen. The usage post used to be skipped when there was nothing to
    /// report, so a relay went silent exactly when it was idle — and a quiet
    /// region became indistinguishable from a dead one. The empty report is the
    /// heartbeat: one small POST every interval, and "last seen" means what it
    /// says.
    #[test]
    fn a_relay_with_no_lobbies_still_reports_so_a_quiet_region_is_not_a_dead_one() {
        let fake = Arc::new(Fake::default());
        *fake.snapshot.lock().unwrap() = Some(KeySnapshot {
            cursor: Some("c1".into()),
            full: true,
            keys: vec![row(KEY, 20)],
            removed: vec![],
            reserved: vec![],
        });
        let mut p = policy(fake.clone());
        assert!(settle(&mut p, |p| p.keys.len() == 1));
        // No lobby has ever been opened on this relay.
        p.last_usage = Instant::now() - USAGE_INTERVAL - Duration::from_millis(1);
        p.tick();
        for _ in 0..40 {
            if !fake.usage_posts.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let posts = fake.usage_posts.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "an idle relay must still check in, got {posts:?}");
        assert!(posts[0].is_empty(), "…and it has nothing to meter: {posts:?}");
    }
}
