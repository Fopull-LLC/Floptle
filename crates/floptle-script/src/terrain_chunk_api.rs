//! One terrain chunk as the engine keeps it, and a way to mesh it again: a
//! debug read for ground that looks wrong.
//!
//! ```lua
//! terrain.chunkInfo(planet, player.pos, function(info, why)
//!   if info and info.stale then print("drawn older than its ground", info.chunk.x, info.chunk.y, info.chunk.z) end
//! end)
//! terrain.remeshChunk(planet, player.pos)  -- mesh it again, as an edit would
//! ```
//!
//! What a chunk draws and collides with is kept by the engine between frames,
//! so a call asks and the answer comes back once the frame's terrain meshing
//! has run: the callback runs in the next frame pass. Nothing is counted or
//! kept for a chunk nobody asks about.

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Table, Value};

/// Which terrain a call names: a node, by its entity index, or a terrain id
/// (`Matter::Terrain`), as `terrain.stats(id)` takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerrainRef {
    Node(u32),
    Id(u32),
}

/// One chunk of one terrain, as `terrain.chunkInfo` reports it. Versions are
/// readings of one clock the engine stamps a chunk's voxels with when they
/// change and a mesh with when its voxels are gathered: a mesh is older than
/// its ground when a voxel it reads was stamped after it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChunkInfo {
    /// The terrain's id (`Matter::Terrain`).
    pub terrain: u32,
    /// The chunk's key in its terrain's grid of chunks.
    pub chunk: [i32; 3],
    /// What the field holds there: `data`, `standIn` (put away, a coarse
    /// copy), `unmade` (not generated yet), `solid` or `air`.
    pub voxels: &'static str,
    /// Written since the field was generated (every chunk of a field that
    /// was not generated).
    pub edited: bool,
    /// The level the drawn mesh was made at (0 full detail, 3 the coarsest),
    /// `None` when nothing is drawn for it.
    pub lod: Option<u8>,
    /// Drawn merged with its neighbours at the coarsest level.
    pub far_group: bool,
    /// The clock the drawn mesh's voxels were gathered at.
    pub mesh_version: Option<u64>,
    /// The newest stamp among the voxels the drawn mesh reads (at its level;
    /// full detail when nothing is drawn).
    pub voxel_version: u64,
    /// Its last mesh came out empty: no surface crosses it.
    pub mesh_empty: bool,
    /// The level of the mesh a worker is making for it now.
    pub pending_lod: Option<u8>,
    /// Marked to be meshed again by an edit, not yet handed to a worker.
    pub queued: bool,
    /// Asked to be meshed again at its level (settings or water changed).
    pub refresh: bool,
    /// The whole terrain is drawn as one far ball.
    pub impostor: bool,
    /// The terrain node is hidden or switched off: nothing of it is drawn.
    pub hidden: bool,
    /// The physics has a collider for this terrain.
    pub collider: bool,
    /// The clock the cached collision mesh's voxels were gathered at, `None`
    /// when none is cached (one is made when something first comes near).
    pub collision_version: Option<u64>,
    /// The newest stamp among the voxels the collision mesh reads, in the
    /// physics' copy of the field.
    pub collision_voxel_version: Option<u64>,
    /// A collision mesh is being made again for it.
    pub collision_pending: bool,
}

impl ChunkInfo {
    /// Drawn from voxels some of which have changed since.
    pub fn stale(&self) -> bool {
        self.mesh_version.is_some_and(|m| m < self.voxel_version)
    }

    /// Collides with triangles made from voxels some of which have changed
    /// since.
    pub fn collision_stale(&self) -> bool {
        match (self.collision_version, self.collision_voxel_version) {
            (Some(m), Some(v)) => m < v,
            _ => false,
        }
    }
}

type Reply = Result<ChunkInfo, &'static str>;

/// A `terrain.chunkInfo` call waiting for the engine.
pub struct ChunkAsk {
    pub terrain: TerrainRef,
    /// The world point whose chunk is asked about.
    pub pos: [f64; 3],
    reply: std::sync::mpsc::Sender<Reply>,
}

impl ChunkAsk {
    /// Answer it: the chunk, or why there is none (`"no terrain"`).
    pub fn answer(self, info: Reply) {
        let _ = self.reply.send(info);
    }
}

/// The calls since the engine last took them, and the callbacks waiting.
#[derive(Default)]
pub(crate) struct ChunkCalls {
    asks: Vec<ChunkAsk>,
    remesh: Vec<(TerrainRef, [f64; 3])>,
    waiting: Vec<(std::sync::mpsc::Receiver<Reply>, mlua::RegistryKey)>,
}

impl ChunkCalls {
    pub(crate) fn take_asks(&mut self) -> Vec<ChunkAsk> {
        std::mem::take(&mut self.asks)
    }

    pub(crate) fn take_remesh(&mut self) -> Vec<(TerrainRef, [f64; 3])> {
        std::mem::take(&mut self.remesh)
    }

    /// Forget every call and callback: Play stopped, or the scene changed.
    pub(crate) fn cancel_all(&mut self) {
        self.asks.clear();
        self.remesh.clear();
        self.waiting.clear();
    }
}

/// The most calls of each kind kept between two frames: a script asking in
/// a loop gets its answers, not an unbounded queue.
const MAX_CALLS: usize = 256;

fn terrain_of(v: &Value, call: &str) -> mlua::Result<TerrainRef> {
    match v {
        Value::Table(t) if t.raw_get::<u32>("__id").is_ok() => Ok(TerrainRef::Node(t.raw_get("__id")?)),
        Value::Integer(n) if *n >= 0 => Ok(TerrainRef::Id(*n as u32)),
        Value::Number(n) if *n >= 0.0 && n.fract() == 0.0 => Ok(TerrainRef::Id(*n as u32)),
        other => Err(mlua::Error::runtime(format!(
            "{call} takes a terrain node or a terrain id first, not a {}",
            other.type_name()
        ))),
    }
}

fn pos_of(v: &Value, call: &str) -> mlua::Result<[f64; 3]> {
    let p = crate::math_api::vec3_of(v).ok_or_else(|| mlua::Error::runtime(format!("{call} takes a world point (a vec3) second")))?;
    Ok([p.x, p.y, p.z])
}

pub(crate) fn install(lua: &Lua, state: Rc<RefCell<ChunkCalls>>) -> mlua::Result<()> {
    let terrain: Table = lua.globals().get("terrain")?;
    let st = state.clone();
    terrain.set(
        "chunkInfo",
        lua.create_function(move |lua, (t, p, cb): (Value, Value, Option<mlua::Function>)| {
            const CALL: &str = "terrain.chunkInfo";
            let terrain = terrain_of(&t, CALL)?;
            let pos = pos_of(&p, CALL)?;
            let cb = cb.ok_or_else(|| mlua::Error::runtime(format!("{CALL} takes a callback third: the answer comes in the next frame")))?;
            let mut s = st.borrow_mut();
            if s.asks.len() >= MAX_CALLS {
                return Err(mlua::Error::runtime(format!("{CALL}: {MAX_CALLS} chunks asked about this frame already")));
            }
            let (reply, rx) = std::sync::mpsc::channel();
            s.asks.push(ChunkAsk { terrain, pos, reply });
            s.waiting.push((rx, lua.create_registry_value(cb)?));
            Ok(())
        })?,
    )?;
    terrain.set(
        "remeshChunk",
        lua.create_function(move |_, (t, p): (Value, Value)| {
            const CALL: &str = "terrain.remeshChunk";
            let terrain = terrain_of(&t, CALL)?;
            let pos = pos_of(&p, CALL)?;
            let mut s = state.borrow_mut();
            if s.remesh.len() < MAX_CALLS && !s.remesh.contains(&(terrain, pos)) {
                s.remesh.push((terrain, pos));
            }
            Ok(())
        })?,
    )?;
    Ok(())
}

/// The table a callback is handed.
fn info_table(lua: &Lua, i: &ChunkInfo) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    out.set("terrain", i.terrain)?;
    let c = lua.create_table()?;
    c.set("x", i.chunk[0])?;
    c.set("y", i.chunk[1])?;
    c.set("z", i.chunk[2])?;
    out.set("chunk", c)?;
    out.set("voxels", i.voxels)?;
    out.set("standIn", matches!(i.voxels, "standIn" | "unmade"))?;
    out.set("edited", i.edited)?;
    out.set("drawn", i.lod.is_some())?;
    out.set("lod", i.lod)?;
    out.set("farGroup", i.far_group)?;
    out.set("meshVersion", i.mesh_version)?;
    out.set("voxelVersion", i.voxel_version)?;
    out.set("stale", i.stale())?;
    out.set("meshEmpty", i.mesh_empty)?;
    out.set("remeshPending", i.pending_lod.is_some())?;
    out.set("pendingLod", i.pending_lod)?;
    out.set("queued", i.queued)?;
    out.set("refresh", i.refresh)?;
    out.set("impostor", i.impostor)?;
    out.set("hidden", i.hidden)?;
    out.set("collider", i.collider)?;
    out.set("collisionMeshed", i.collision_version.is_some())?;
    out.set("collisionVersion", i.collision_version)?;
    out.set("collisionVoxelVersion", i.collision_voxel_version)?;
    out.set("collisionStale", i.collision_stale())?;
    out.set("collisionPending", i.collision_pending)?;
    Ok(out)
}

/// Hand every answered `terrain.chunkInfo` to its callback, in the frame
/// pass like every other reply a script waits for.
pub(crate) fn drain(lua: &Lua, state: &Rc<RefCell<ChunkCalls>>, logs: &Rc<RefCell<Vec<crate::ScriptLog>>>) {
    let ready: Vec<(Reply, mlua::RegistryKey)> = {
        let Ok(mut s) = state.try_borrow_mut() else { return };
        if s.waiting.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        let mut still = Vec::new();
        for (rx, key) in std::mem::take(&mut s.waiting) {
            match rx.try_recv() {
                Ok(answer) => ready.push((answer, key)),
                Err(std::sync::mpsc::TryRecvError::Empty) => still.push((rx, key)),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
        }
        s.waiting = still;
        ready
    };
    for (answer, key) in ready {
        let Ok(cb) = lua.registry_value::<mlua::Function>(&key) else { continue };
        let _ = lua.remove_registry_value(key);
        let called = match answer {
            Ok(info) => info_table(lua, &info).and_then(|t| cb.call::<()>(t)),
            Err(why) => cb.call::<()>((Value::Nil, why)),
        };
        if let Err(e) = called {
            logs.borrow_mut().push(crate::ScriptLog { level: crate::LogLevel::Error, msg: format!("terrain.chunkInfo callback: {e}"), source: None });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lua_with(state: Rc<RefCell<ChunkCalls>>) -> Lua {
        let lua = Lua::new();
        lua.globals().set("terrain", lua.create_table().unwrap()).unwrap();
        crate::math_api::install(&lua).unwrap();
        install(&lua, state).unwrap();
        lua
    }

    /// **A chunk's answer reaches the callback by its names.** The call is
    /// taken by the engine with the terrain and the point it named, and the
    /// answer arrives in a later pass, with `stale` worked out from the two
    /// versions; a terrain that is not there answers nil and why.
    #[test]
    fn a_chunk_answer_reaches_its_callback() {
        let state: Rc<RefCell<ChunkCalls>> = Rc::default();
        let lua = lua_with(state.clone());
        let logs: Rc<RefCell<Vec<crate::ScriptLog>>> = Rc::default();
        lua.load(
            r#"
            terrain.chunkInfo(7, vec3(1, 2, 3), function(i) got = i end)
            terrain.chunkInfo({ __id = 12 }, vec3(4, 5, 6), function(i, why) missing = why end)
            terrain.remeshChunk(7, vec3(1, 2, 3))
            terrain.remeshChunk(7, vec3(1, 2, 3))
            "#,
        )
        .exec()
        .unwrap();
        let mut asks = state.borrow_mut().take_asks();
        assert_eq!(asks.iter().map(|a| (a.terrain, a.pos)).collect::<Vec<_>>(), vec![(TerrainRef::Id(7), [1.0, 2.0, 3.0]), (TerrainRef::Node(12), [4.0, 5.0, 6.0])]);
        assert_eq!(state.borrow_mut().take_remesh(), vec![(TerrainRef::Id(7), [1.0, 2.0, 3.0])], "one remesh a chunk a frame");
        let second = asks.pop().unwrap();
        asks.pop().unwrap().answer(Ok(ChunkInfo {
            terrain: 7,
            chunk: [0, -1, 2],
            voxels: "data",
            lod: Some(0),
            mesh_version: Some(10),
            voxel_version: 12,
            collision_version: Some(12),
            collision_voxel_version: Some(12),
            ..Default::default()
        }));
        second.answer(Err("no terrain"));
        drain(&lua, &state, &logs);
        assert!(logs.borrow().is_empty(), "{:?}", logs.borrow().iter().map(|l| &l.msg).collect::<Vec<_>>());
        let read = |code: &str| lua.load(code).eval::<String>().unwrap();
        assert_eq!(
            read("return string.format('%d %d %d %s %s %d %s %s', got.chunk.x, got.chunk.y, got.chunk.z, got.voxels, tostring(got.drawn), got.lod, tostring(got.stale), tostring(got.collisionStale))"),
            "0 -1 2 data true 0 true false"
        );
        assert_eq!(read("return missing"), "no terrain");
    }

    /// **A call that names nothing usable says so.**
    #[test]
    fn a_bad_call_is_refused() {
        let lua = lua_with(Rc::default());
        for code in ["terrain.chunkInfo('x', vec3(0,0,0), print)", "terrain.chunkInfo(1, 5, print)", "terrain.chunkInfo(1, vec3(0,0,0))", "terrain.remeshChunk(nil, vec3(0,0,0))"] {
            assert!(lua.load(code).exec().is_err(), "{code} was taken");
        }
    }
}
