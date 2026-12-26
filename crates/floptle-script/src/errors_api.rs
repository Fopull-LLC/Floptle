//! `script.errors()` and `script.errorCount()`: what went wrong in the
//! scripts, readable by the scripts.
//!
//! In the editor every failure reaches the Console. A shipped game, a web
//! build on a phone above all, has no Console beside it: a script stopped for
//! overrunning its budget, or a heap past the memory limit, was silent there,
//! and a player could only say that "the enemies stopped". A game can show
//! these in its own debug surface instead (an admin panel, a corner notice).
//!
//! The digest is grouped by script and first line of the message, so a hook
//! that raises every frame is one entry with a count rather than a flood, and
//! it keeps at most [`MAX_ENTRIES`] of them, dropping the oldest.
//!
//! ```lua
//! if script.errorCount() ~= seen then
//!   seen = script.errorCount()
//!   for _, e in ipairs(script.errors()) do
//!     -- e.script, e.message, e.count, e.kind ("error" | "budget" | "memory"),
//!     -- e.stopped (the engine no longer calls it), e.first, e.last (seconds)
//!   end
//! end
//! ```

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Table};

/// Distinct (script, message) entries kept.
pub const MAX_ENTRIES: usize = 32;

/// One grouped failure.
#[derive(Clone, Debug)]
pub struct ErrorEntry {
    pub script: String,
    pub message: String,
    pub count: u32,
    pub kind: &'static str,
    pub stopped: bool,
    pub first: f64,
    pub last: f64,
}

/// Every script failure so far, grouped — see the module doc.
#[derive(Default, Debug)]
pub struct ErrorDigest {
    /// Oldest first.
    entries: Vec<ErrorEntry>,
    /// Failures noted, ever: a cheap number to poll for "anything new".
    total: u64,
}

pub type SharedErrorDigest = Rc<RefCell<ErrorDigest>>;

fn kind_of(msg: &str) -> &'static str {
    if msg.contains("not enough memory") {
        "memory"
    } else if crate::budget::Budget::is_timeout(msg) {
        "budget"
    } else {
        "error"
    }
}

impl ErrorDigest {
    /// Note one failure of `script`. `stopped`: the engine no longer calls it.
    pub fn note(&mut self, script: &str, msg: &str, stopped: bool, at: f64) {
        self.total += 1;
        let line = msg.lines().next().unwrap_or(msg);
        // The budget's sentence names the time it ran for, different each
        // time; the part before it is the same failure.
        let key = match line.find("ran for more than") {
            Some(i) => &line[..i],
            None => line,
        };
        let kind = kind_of(msg);
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.script == script && e.kind == kind && e.message.starts_with(key))
        {
            let mut e = self.entries.remove(i);
            e.count = e.count.saturating_add(1);
            e.last = at;
            e.stopped |= stopped;
            e.message = line.to_string();
            self.entries.push(e);
            return;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(ErrorEntry {
            script: script.to_string(),
            message: line.to_string(),
            count: 1,
            kind,
            stopped,
            first: at,
            last: at,
        });
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Newest first.
    pub fn entries(&self) -> impl Iterator<Item = &ErrorEntry> {
        self.entries.iter().rev()
    }
}

/// Add `errors` and `errorCount` to the `script` table.
pub fn install(lua: &Lua, digest: SharedErrorDigest) -> mlua::Result<()> {
    let t: Table = match lua.globals().get::<Option<Table>>("script")? {
        Some(t) => t,
        None => {
            let t = lua.create_table()?;
            lua.globals().set("script", t.clone())?;
            t
        }
    };
    let d = digest.clone();
    t.set(
        "errors",
        lua.create_function(move |lua, ()| {
            let d = d.borrow();
            let out = lua.create_table()?;
            for (i, e) in d.entries().enumerate() {
                let r = lua.create_table()?;
                r.set("script", e.script.as_str())?;
                r.set("message", e.message.as_str())?;
                r.set("count", e.count)?;
                r.set("kind", e.kind)?;
                r.set("stopped", e.stopped)?;
                r.set("first", e.first)?;
                r.set("last", e.last)?;
                out.raw_set(i + 1, r)?;
            }
            Ok(out)
        })?,
    )?;
    t.set("errorCount", lua.create_function(move |_, ()| Ok(digest.borrow().total() as f64))?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_every_frame_is_one_entry_with_a_count() {
        let mut d = ErrorDigest::default();
        for i in 0..100 {
            d.note("foe", "foe.lua:3: boom\nstack", false, i as f64);
        }
        d.note("foe", "foe: update ran for more than 2000 ms (2100 ms)", false, 100.0);
        d.note("foe", "foe: update ran for more than 2000 ms (2400 ms)", true, 101.0);
        let all: Vec<_> = d.entries().collect();
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!((all[0].kind, all[0].count, all[0].stopped), ("budget", 2, true));
        assert_eq!((all[1].kind, all[1].count, all[1].message.as_str()), ("error", 100, "foe.lua:3: boom"));
        assert_eq!(d.total(), 102);
    }

    #[test]
    fn it_keeps_the_newest_entries() {
        let mut d = ErrorDigest::default();
        for i in 0..(MAX_ENTRIES + 5) {
            d.note(&format!("s{i}"), "x", false, 0.0);
        }
        let all: Vec<_> = d.entries().collect();
        assert_eq!(all.len(), MAX_ENTRIES);
        assert_eq!(all[0].script, format!("s{}", MAX_ENTRIES + 4));
    }
}
