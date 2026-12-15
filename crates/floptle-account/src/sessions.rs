//! The session directory: finding a Floptle Cloud game to join without being
//! handed its code.
//!
//! A relay publishes the lobbies hosted on it; a game asks the directory for
//! the ones that match, with its own game key, and joins one by its code. This
//! module is the asking half: the filter as the directory reads it, and the
//! answer as a game reads it. It sends nothing on its own except through
//! [`find`], so the engine's script API can carry the same request over its
//! own HTTP path, in a browser as on a desktop.

use serde::Deserialize;

/// The most sessions one search returns.
pub const MAX_RESULTS: u32 = 50;
/// The largest filter the directory reads, as JSON.
pub const MAX_FILTER_BYTES: usize = 1024;

/// A comparison on one of a listing's numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Op {
    /// `"=="`, `"!="`, `">"`, `">="`, `"<"`, `"<="`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "==" => Op::Eq,
            "!=" => Op::Ne,
            ">" => Op::Gt,
            ">=" => Op::Ge,
            "<" => Op::Lt,
            "<=" => Op::Le,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Op::Eq => "==",
            Op::Ne => "!=",
            Op::Gt => ">",
            Op::Ge => ">=",
            Op::Lt => "<",
            Op::Le => "<=",
        }
    }
}

/// The order results come back in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Shuffled on every request: the default, so every finder does not pile
    /// into the same lobby.
    Random,
    /// Fullest first, then newest.
    Players,
    Newest,
}

impl Order {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "random" => Order::Random,
            "players" => Order::Players,
            "newest" => Order::Newest,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Order::Random => "random",
            Order::Players => "players",
            Order::Newest => "newest",
        }
    }
}

/// What to look for. Every field is optional; an empty query finds everything
/// listed for the game.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionQuery {
    /// Every one of these tags must be on the session.
    pub tags: Vec<String>,
    /// Exact equality on a data value, type included: `"12"` never matches `12`.
    pub matches: Vec<(String, serde_json::Value)>,
    /// Numeric tests on a data value; every pair must hold.
    pub compare: Vec<(String, Vec<(Op, f64)>)>,
    /// At least this many free places.
    pub open: Option<u32>,
    /// One region id; `None` searches them all.
    pub region: Option<String>,
    /// Only dedicated servers, only player-hosted games, or `None` for either.
    pub dedicated: Option<bool>,
    pub order: Option<Order>,
    /// How many to return, clamped to 1–[`MAX_RESULTS`]. `None` is the
    /// directory's default (20).
    pub limit: Option<u32>,
}

/// A number as JSON: a whole one without a fraction, as a listing writes it.
fn number(n: f64) -> serde_json::Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        (n as i64).into()
    } else {
        serde_json::Number::from_f64(n).map(serde_json::Value::Number).unwrap_or_default()
    }
}

/// `s` made safe for one URL query value or path segment.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl SessionQuery {
    /// The filter as the directory reads it, or `None` when there is nothing
    /// to filter on and the parameter is left off.
    pub fn filter_json(&self) -> Option<serde_json::Value> {
        let mut f = serde_json::Map::new();
        if !self.tags.is_empty() {
            f.insert("tags".into(), self.tags.clone().into());
        }
        if !self.matches.is_empty() {
            let m: serde_json::Map<String, serde_json::Value> = self.matches.iter().cloned().collect();
            f.insert("match".into(), m.into());
        }
        if !self.compare.is_empty() {
            let c: serde_json::Map<String, serde_json::Value> = self
                .compare
                .iter()
                .map(|(k, pairs)| {
                    let pairs: Vec<serde_json::Value> =
                        pairs.iter().map(|(op, n)| serde_json::json!([op.as_str(), number(*n)])).collect();
                    (k.clone(), pairs.into())
                })
                .collect();
            f.insert("compare".into(), c.into());
        }
        if let Some(n) = self.open {
            f.insert("open".into(), n.into());
        }
        if let Some(r) = &self.region {
            f.insert("region".into(), r.clone().into());
        }
        if let Some(d) = self.dedicated {
            f.insert("dedicated".into(), d.into());
        }
        (!f.is_empty()).then_some(serde_json::Value::Object(f))
    }

    /// The request path under the API, for game `slug`:
    /// `/games/{slug}/sessions?filter=…&limit=…&order=…`.
    pub fn path(&self, slug: &str) -> Result<String, String> {
        let mut q = Vec::new();
        if let Some(f) = self.filter_json() {
            let json = f.to_string();
            if json.len() > MAX_FILTER_BYTES {
                return Err(format!(
                    "the search is {} bytes as JSON; the directory reads at most {MAX_FILTER_BYTES}",
                    json.len()
                ));
            }
            q.push(format!("filter={}", encode(&json)));
        }
        if let Some(n) = self.limit {
            q.push(format!("limit={}", n.clamp(1, MAX_RESULTS)));
        }
        if let Some(o) = self.order {
            q.push(format!("order={}", o.as_str()));
        }
        let mut p = format!("/games/{}/sessions", encode(slug));
        if !q.is_empty() {
            p.push('?');
            p.push_str(&q.join("&"));
        }
        Ok(p)
    }
}

/// One session a search found.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct SessionRow {
    /// Join it with `cloud://` and this.
    pub code: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub players: u32,
    #[serde(default)]
    pub max: u32,
    #[serde(default)]
    pub dedicated: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub data: serde_json::Map<String, serde_json::Value>,
    /// The relay's round trip to the host, when it has measured one.
    #[serde(default)]
    pub host_rtt_ms: Option<u32>,
    /// Seconds since the session was listed.
    #[serde(default)]
    pub age_s: u64,
}

/// One page of results.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct SessionPage {
    #[serde(default)]
    pub sessions: Vec<SessionRow>,
    /// How many matched before the limit.
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub as_of: u64,
}

/// Read the directory's answer. Anything but a 200 is an error with the
/// directory's own sentence when it sent one: `invalid_filter` names the field
/// that was wrong, and a game should be able to show that.
pub fn parse_page(status: u16, body: &[u8]) -> Result<SessionPage, String> {
    if status != 200 {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let code = v.get("error").and_then(|e| e.as_str());
        let words = v.get("error_description").and_then(|e| e.as_str());
        return Err(match (code, words) {
            (Some(c), Some(w)) => format!("{w} ({c})"),
            (Some(c), None) => c.to_string(),
            _ => format!("the session directory answered HTTP {status}"),
        });
    }
    serde_json::from_slice(body).map_err(|e| format!("the session directory's answer did not read: {e}"))
}

/// Search the directory of game `slug` at `base`, as the game, and wait for
/// the answer. Desktop only; a game's script searches through its own HTTP
/// path instead, which a browser has too.
#[cfg(not(target_arch = "wasm32"))]
pub fn find(
    base: &str,
    slug: &str,
    key: &str,
    query: &SessionQuery,
    timeout: std::time::Duration,
) -> Result<SessionPage, String> {
    let url = format!("{}{}{}", base.trim_end_matches('/'), crate::cloud::API_PREFIX, query.path(slug)?);
    let agent = ureq::AgentBuilder::new().timeout(timeout).build();
    let res = agent
        .get(&url)
        .set("X-Floptle-Game-Key", key)
        .set("X-Floptle-Cloud", "1")
        .set("Accept", "application/json")
        .call();
    let (status, r) = match res {
        Ok(r) => (r.status(), r),
        Err(ureq::Error::Status(s, r)) => (s, r),
        Err(e) => return Err(format!("could not reach the session directory: {e}")),
    };
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(r.into_reader(), 1 << 20), &mut body)
        .map_err(|e| format!("the session directory's answer was cut off: {e}"))?;
    parse_page(status, &body)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    /// The contract's own query (`contracts/cloud-sessions.md` §2).
    fn contract_query() -> SessionQuery {
        SessionQuery {
            tags: vec!["invaders".into()],
            matches: vec![("area".into(), "Sorrowful Fields".into())],
            compare: vec![("level".into(), vec![(Op::Ge, 8.0), (Op::Le, 16.0)])],
            open: Some(1),
            region: Some("us-east".into()),
            dedicated: None,
            order: Some(Order::Random),
            limit: Some(20),
        }
    }

    /// **The filter is the contract's example.** The directory refuses an
    /// unknown field rather than ignoring it, so a name spelt differently here
    /// is a search that fails every time.
    #[test]
    fn the_filter_is_the_contracts_example() {
        let golden: serde_json::Value = serde_json::from_str(
            r#"{"tags":["invaders"],"match":{"area":"Sorrowful Fields"},
                "compare":{"level":[[">=",8],["<=",16]]},"open":1,"region":"us-east"}"#,
        )
        .unwrap();
        assert_eq!(contract_query().filter_json(), Some(golden));
        let p = contract_query().path("invasion game").unwrap();
        assert!(p.starts_with("/games/invasion%20game/sessions?filter=%7B"), "{p}");
        assert!(p.ends_with("&limit=20&order=random"), "{p}");
        // Nothing asked for, nothing sent: the directory's defaults apply.
        assert_eq!(SessionQuery::default().path("g").unwrap(), "/games/g/sessions");
        // A limit outside 1–50 is clamped, not refused.
        let p = SessionQuery { limit: Some(500), ..Default::default() }.path("g").unwrap();
        assert!(p.ends_with("limit=50"), "{p}");
        let p = SessionQuery { limit: Some(0), ..Default::default() }.path("g").unwrap();
        assert!(p.ends_with("limit=1"), "{p}");
        // A filter over the directory's size is refused here, with the size.
        let big = SessionQuery { tags: vec!["x".repeat(2000)], ..Default::default() };
        assert!(big.path("g").unwrap_err().contains("at most 1024"));
    }

    /// The answer, from the contract, and an error in the contract's envelope.
    #[test]
    fn the_answer_reads_as_the_contract_writes_it() {
        let body = br#"{"sessions":[{"code":"UABCDE","region":"us-east","players":2,"max":4,"dedicated":false,
            "tags":["invaders"],"data":{"area":"Sorrowful Fields","level":12},
            "host_rtt_ms":38,"age_s":1003}],"total":137,"as_of":1765700003}"#;
        let page = parse_page(200, body).unwrap();
        assert_eq!(page.total, 137);
        assert_eq!(page.as_of, 1765700003);
        let r = &page.sessions[0];
        assert_eq!((r.code.as_str(), r.region.as_str(), r.players, r.max, r.dedicated), ("UABCDE", "us-east", 2, 4, false));
        assert_eq!(r.data["level"], 12);
        assert_eq!(r.host_rtt_ms, Some(38));
        assert_eq!(r.age_s, 1003);

        let e = parse_page(
            400,
            br#"{"error":"invalid_filter","error_description":"compare.level: ops are == != > >= < <="}"#,
        )
        .unwrap_err();
        assert_eq!(e, "compare.level: ops are == != > >= < <= (invalid_filter)");
        assert_eq!(parse_page(502, b"<html>").unwrap_err(), "the session directory answered HTTP 502");
    }

    /// **A search against a local directory**: the request carries the game
    /// key and the filter, and the answer comes back as rows.
    #[test]
    fn a_search_reaches_the_directory_with_the_game_key_and_reads_the_answer() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        let seen = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = c.read(&mut buf).unwrap_or(0);
            let body = br#"{"sessions":[{"code":"UABCDE","region":"us-east","players":1,"max":4,"dedicated":true,"tags":[],"data":{},"host_rtt_ms":null,"age_s":5}],"total":1,"as_of":1}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = c.write_all(head.as_bytes());
            let _ = c.write_all(body);
            String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase()
        });
        let page = find(&base, "invaders", "fk_live_K", &contract_query(), std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(page.sessions[0].code, "UABCDE");
        assert!(page.sessions[0].dedicated);
        assert_eq!(page.sessions[0].host_rtt_ms, None);
        let req = seen.join().unwrap();
        assert!(req.starts_with("get /api/floptle/v1/games/invaders/sessions?filter="), "{req}");
        assert!(req.contains("x-floptle-game-key: fk_live_k"), "{req}");
        assert!(req.contains("x-floptle-cloud: 1"), "{req}");
    }
}
