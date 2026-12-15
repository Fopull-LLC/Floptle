//! **The session directory, end to end, in one process.** A host lists its
//! lobby through a managed relay; the relay publishes it to a directory that
//! stands in for fopull.com; a finder searches that directory over HTTP with
//! the engine's own search code, gets the code, and joins the lobby through
//! the relay. Every hop is the real one except the website, which is a few
//! lines of filtering below.

use std::io::{Read as _, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use floptle_account::sessions::{find, Op, SessionQuery};
use floptle_net::{
    Channel, Incoming, Listing, ListingStatus, ListingValue, RelayClient, RelayHost, RelayServer, Transport,
    SERVER,
};

use crate::boxstats::RelayBox;
use crate::control::{ControlError, ControlPlane, KeyRow, KeySnapshot, KeyState, ListingRow, ListingsReply, UsageSample};
use crate::policy::CloudPolicy;

const KEY: &str = "fk_live_ATESTKEYTHATISNOTREAL0000000";
const GAME: &str = "invaders";

/// fopull.com as far as the relay can tell: one key, and a directory that
/// takes the box's whole set on every PUT.
struct Fopull {
    listings: Arc<Mutex<Vec<ListingRow>>>,
}

impl ControlPlane for Fopull {
    fn pull_keys(&self, _cursor: Option<&str>) -> Result<KeySnapshot, ControlError> {
        Ok(KeySnapshot {
            cursor: Some("c".into()),
            full: true,
            keys: vec![KeyRow {
                key: KEY.into(),
                game: GAME.into(),
                state: KeyState::Active,
                tier: "free".into(),
                ccu_limit: 20,
                regions: vec!["us-east".into()],
                account_over_limit: false,
                max_lobbies: None,
                blocked_builds: Vec::new(),
                bytes_per_window: None,
            }],
            removed: Vec::new(),
            reserved: Vec::new(),
        })
    }
    fn authorize(&self, _key: &str) -> Result<KeyRow, ControlError> {
        Err(ControlError::Unavailable("not in this test".into()))
    }
    fn put_listings(&self, _at: u64, rows: &[ListingRow]) -> Result<ListingsReply, ControlError> {
        *self.listings.lock().unwrap() = rows.to_vec();
        Ok(ListingsReply { accepted: rows.len() as u32, dropped: Vec::new() })
    }
    fn report_usage(&self, _b: &RelayBox, _s: &[UsageSample]) -> Result<(), ControlError> {
        Ok(())
    }
}

/// `%XX` back to bytes.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// Does `row` pass the contract's filter? Only the parts this test uses:
/// tags and numeric comparisons.
fn passes(row: &ListingRow, filter: &serde_json::Value) -> bool {
    let tags_ok = filter["tags"]
        .as_array()
        .is_none_or(|want| want.iter().all(|t| row.listing.tags.iter().any(|h| Some(h.as_str()) == t.as_str())));
    let compare_ok = filter["compare"].as_object().is_none_or(|c| {
        c.iter().all(|(k, tests)| {
            let n = row.listing.data.iter().find(|(dk, _)| dk == k).and_then(|(_, v)| match v {
                ListingValue::Number(n) => Some(*n),
                _ => None,
            });
            let Some(n) = n else { return false };
            tests.as_array().unwrap().iter().all(|t| {
                let (op, x) = (t[0].as_str().unwrap(), t[1].as_f64().unwrap());
                match op {
                    "==" => n == x,
                    "!=" => n != x,
                    ">" => n > x,
                    ">=" => n >= x,
                    "<" => n < x,
                    "<=" => n <= x,
                    _ => false,
                }
            })
        })
    });
    tags_ok && compare_ok
}

/// fopull.com as far as a finder can tell: `GET /games/{slug}/sessions`,
/// answering from whatever the relay last published.
fn directory(listings: Arc<Mutex<Vec<ListingRow>>>, stop: Arc<AtomicBool>) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut c, _)) = l.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            c.set_nonblocking(false).unwrap();
            let mut buf = [0u8; 8192];
            let n = c.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let target = req.split(' ').nth(1).unwrap_or("").to_string();
            assert!(
                target.starts_with(&format!("/api/floptle/v1/games/{GAME}/sessions")),
                "the finder asked for {target}"
            );
            assert!(req.to_ascii_lowercase().contains(&format!("x-floptle-game-key: {}", KEY.to_ascii_lowercase())));
            let filter = target
                .split_once('?')
                .map(|(_, q)| q)
                .unwrap_or("")
                .split('&')
                .find_map(|kv| kv.strip_prefix("filter="))
                .map(|f| serde_json::from_str(&unescape(f)).unwrap())
                .unwrap_or(serde_json::Value::Null);
            let rows: Vec<serde_json::Value> = listings
                .lock()
                .unwrap()
                .iter()
                .filter(|r| passes(r, &filter))
                .map(|r| {
                    let data: serde_json::Map<String, serde_json::Value> = r
                        .listing
                        .data
                        .iter()
                        .map(|(k, v)| (k.clone(), crate::control::listing_value(v)))
                        .collect();
                    serde_json::json!({
                        "code": r.code, "region": "us-east", "players": r.players, "max": r.max,
                        "dedicated": r.dedicated, "tags": r.listing.tags, "data": data,
                        "host_rtt_ms": r.host_rtt_ms, "age_s": 0,
                    })
                })
                .collect();
            let body = serde_json::json!({ "sessions": rows, "total": rows.len(), "as_of": 0 }).to_string();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = c.write_all(head.as_bytes());
            let _ = c.write_all(body.as_bytes());
        }
    });
    base
}

fn level(n: f64) -> Listing {
    Listing {
        tags: vec!["invaders".into()],
        data: vec![
            ("area".into(), ListingValue::Text("Sorrowful Fields".into())),
            ("level".into(), ListingValue::Number(n)),
        ],
        max: 4,
    }
}

fn between(lo: f64, hi: f64) -> SessionQuery {
    SessionQuery {
        tags: vec!["invaders".into()],
        compare: vec![("level".into(), vec![(Op::Ge, lo), (Op::Le, hi)])],
        ..Default::default()
    }
}

/// **A host lists level 12; a finder looking for levels 8 to 16 gets its code
/// and joins.** A finder looking for 13 to 16 does not see it, so the search
/// is really a search and not a list of everything.
#[test]
fn a_finder_searching_for_its_level_gets_the_hosts_code_and_joins() {
    let listings: Arc<Mutex<Vec<ListingRow>>> = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let base = directory(listings.clone(), stop.clone());

    let mut relay = RelayServer::bind(0).expect("relay bind");
    relay.set_policy(Box::new(CloudPolicy::new(Arc::new(Fopull { listings: listings.clone() }), "us-east", 'U')));
    let addr = format!("127.0.0.1:{}", relay.port());
    let s = stop.clone();
    let relay_thread = std::thread::spawn(move || {
        while !s.load(Ordering::Relaxed) {
            relay.step();
            std::thread::sleep(Duration::from_millis(1));
        }
    });

    let (mut host, code) = RelayHost::host_keyed(&addr, KEY, None).expect("hosts");
    host.set_listing(Some(level(12.0)));
    let mut st = ListingStatus::None;
    for _ in 0..1000 {
        let _ = host.poll();
        st = Transport::listing_status(&host);
        if st == ListingStatus::Listed {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(st, ListingStatus::Listed, "the host was never told it is findable");

    let page = find(&base, GAME, KEY, &between(8.0, 16.0), Duration::from_secs(5)).expect("the search answers");
    let found: Vec<&str> = page.sessions.iter().map(|s| s.code.as_str()).collect();
    assert_eq!(found, [code.as_str()], "the finder did not get the host's code");
    assert_eq!(page.sessions[0].data["level"], 12);
    assert_eq!(page.sessions[0].players, 1, "a listen host is a player");

    let miss = find(&base, GAME, KEY, &between(13.0, 16.0), Duration::from_secs(5)).expect("the search answers");
    assert!(miss.sessions.is_empty(), "level 12 matched a search for 13 to 16: {:?}", miss.sessions);

    // The finder joins with what it found, as `net.join("cloud://" .. code)` does.
    let mut client = RelayClient::join(&addr, &page.sessions[0].code).expect("joins");
    let (mut client_in, mut host_saw) = (false, false);
    for _ in 0..600 {
        client_in |= client.poll().iter().any(|i| matches!(i, Incoming::Connected(SERVER)));
        host_saw |= host.poll().iter().any(|i| matches!(i, Incoming::Connected(_)));
        if client_in && host_saw {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(client_in && host_saw, "the finder never got into the lobby it found");
    client.send(SERVER, Channel::Reliable, b"hello");

    stop.store(true, Ordering::Relaxed);
    let _ = relay_thread.join();
}
