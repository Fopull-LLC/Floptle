//! The data-oriented runtime under everything.
//!
//! The eventual representation is an **archetype ECS** (entities grouped by exact
//! component set, components stored in packed parallel arrays systems iterate
//! linearly). This module is the **public seam** for that — `Entity`, `World`,
//! `spawn`/`insert`/`get`/`query` — backed for now by a simple per-component store
//! so the rest of Phase 1 has a real, testable world to build on. The archetype
//! packing is an internal swap behind this API; callers won't change.
//!
//! The Node tree the editor shows is a facade over this.

use std::any::{Any, TypeId};
use std::collections::HashMap;

/// A handle to an entity: a slot index plus a generation that invalidates stale
/// handles after the slot is reused (so a dangling `Entity` can't alias a new one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Entity {
    index: u32,
    generation: u32,
}

impl Entity {
    pub fn index(self) -> u32 {
        self.index
    }
    pub fn generation(self) -> u32 {
        self.generation
    }
}

/// Type-erased per-component storage. The concrete `Column<T>` lives behind this
/// so `World` can hold a `HashMap<TypeId, Box<dyn AnyColumn>>`.
trait AnyColumn: Any {
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    /// Drop any row owned by `e` (called on despawn / component remove).
    fn remove_entity(&mut self, e: Entity);
}

/// Dense, unordered rows of `(owner, component)`, plus an index from entity to
/// row so a point lookup is a hash probe rather than a scan.
///
/// **Why the index earns its keep.** `get` looked its row up by walking the
/// column, which is fine for a handful of nodes and quietly quadratic for a
/// crowd: every per-node pass in the engine — the script scene mirror alone
/// asks ~15 components of every node, once a frame — turned into rows × nodes
/// comparisons. A 5,500-node scene spent 60 ms a frame doing nothing but
/// finding rows. Rows stay dense and unordered; only the way in changed.
struct Column<T> {
    rows: Vec<(Entity, T)>,
    /// How many times this column was handed out mutably — the per-type half
    /// of [`World::revision`]. See [`World::revision_of`].
    revision: u64,
    /// Entity index → row. Keyed by `index`; [`Self::position`] then checks
    /// the row's generation, so a stale handle to a reused slot finds nothing
    /// rather than the new occupant. Matching by index alone let a terrain
    /// destroyed in Play keep reading the Material of whatever node took its
    /// slot next, and paint every terrain with it.
    at: rustc_hash::FxHashMap<u32, usize>,
}

impl<T> Column<T> {
    fn new() -> Self {
        Self { rows: Vec::new(), at: Default::default(), revision: 0 }
    }
    fn position(&self, e: Entity) -> Option<usize> {
        self.at.get(&e.index).copied().filter(|&i| self.rows[i].0.generation == e.generation)
    }
    /// Add or replace this entity's row.
    fn set(&mut self, e: Entity, value: T) {
        match self.at.get(&e.index) {
            Some(&i) => self.rows[i] = (e, value),
            None => {
                self.at.insert(e.index, self.rows.len());
                self.rows.push((e, value));
            }
        }
    }
    /// Drop this entity's row, returning the component.
    ///
    /// `swap_remove` moves the last row into the hole, so the moved row's own
    /// index has to follow it — the one bookkeeping step that makes the map a
    /// liability if it is ever forgotten, which is why removal lives here and
    /// nowhere else.
    fn take(&mut self, e: Entity) -> Option<T> {
        let i = self.position(e)?;
        self.at.remove(&e.index);
        let row = self.rows.swap_remove(i);
        if let Some((moved, _)) = self.rows.get(i) {
            self.at.insert(moved.index, i);
        }
        Some(row.1)
    }
}

impl<T: 'static> AnyColumn for Column<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn remove_entity(&mut self, e: Entity) {
        self.take(e);
    }
}

/// What happened to one entity, as the [change log](World::changes_since)
/// records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// A component of this type was written, attached or detached.
    Component(TypeId),
    /// The entity was created or destroyed.
    Lifetime,
}

/// One entry of the change log: which entity, and what about it.
#[derive(Debug, Clone, Copy)]
pub struct Change {
    pub index: u32,
    pub kind: ChangeKind,
    /// The component's type name, for saying *why* a cache had to rebuild.
    /// `"spawn/despawn"` for a [`ChangeKind::Lifetime`] entry.
    pub what: &'static str,
}

/// Entries the log holds before it drops its older half. A frame of ordinary
/// gameplay writes a few dozen; a level load writes one per component, and the
/// reader that follows a load rebuilds anyway.
const CHANGE_LOG_CAP: usize = 16_384;

/// Distinguishes worlds, so a cursor into one world's log is never mistaken
/// for a cursor into the next scene's.
static NEXT_WORLD_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The one source of truth: entities and their components.
pub struct World {
    generations: Vec<u32>,
    free: Vec<u32>,
    alive: Vec<bool>,
    columns: rustc_hash::FxHashMap<TypeId, Box<dyn AnyColumn>>,
    revision: u64,
    id: u64,
    /// Every non-transform write since `log_base`, entity by entity.
    log: Vec<Change>,
    /// Sequence number of `log[0]`. Everything older was dropped, and a cursor
    /// older than this reads as "unknown".
    log_base: u64,
    /// Why entries before `log_base` were last dropped, for a reader that has
    /// to say why it rebuilt.
    forgot: &'static str,
    /// While a recording is open ([`World::record_transform_writes`]): each
    /// node whose `Transform` was handed out for writing, with the pose and
    /// the parent it had the first time. `None` the rest of the time, which
    /// is what keeps a write outside a recording free.
    tf_record: Option<rustc_hash::FxHashMap<u32, TransformBefore>>,
}

/// A node's pose before the first write of a recording: see
/// [`World::record_transform_writes`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransformBefore {
    pub entity: Entity,
    pub transform: crate::Transform,
    pub parent: Option<Entity>,
}

impl Default for World {
    fn default() -> Self {
        World {
            generations: Vec::new(),
            free: Vec::new(),
            alive: Vec::new(),
            columns: Default::default(),
            // Revision 1, never 0: a cache holding a default-initialised `u64`
            // must not read as already up to date with a world nobody has
            // touched. `new` and `default` have to agree about this, so there is
            // one constructor and `new` calls it.
            revision: 1,
            id: NEXT_WORLD_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            log: Vec::new(),
            log_base: 0,
            forgot: "",
            tf_record: None,
        }
    }
}

/// A position in one world's change log. See [`World::changes_since`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChangeCursor {
    world: u64,
    seq: u64,
}

impl World {
    pub fn new() -> Self {
        Self::default()
    }

    /// A number that changes whenever anything in the world might have.
    ///
    /// **For skipping work, not for describing the world.** Anything derived
    /// from the world — a hash of the level, a spatial index, a cached bounds —
    /// can hold the revision it was computed at and know, for the cost of one
    /// comparison, that recomputing it would produce the same answer.
    ///
    /// Deliberately **conservative**: [`Self::get_mut`] and [`Self::query_mut`]
    /// bump it whether or not the caller went on to write anything, because the
    /// world cannot tell. So an unchanged revision proves nothing changed, and a
    /// changed one proves only that something might have. That is the direction
    /// that is safe to be wrong in — the cache recomputes and gets the right
    /// answer — and the reverse would let a stale value survive a real edit.
    ///
    /// It is not a replacement for a content hash. It cannot tell you that an
    /// undo, a reload, or a nudge that ended where it started left the world
    /// looking exactly as it did. Use it to decide whether to bother asking that
    /// question, not to answer it.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The part of [`revision`](Self::revision) attributable to mutable access
    /// to `T` alone — `get_mut` and `query_mut` of that type. Zero for a type
    /// that has never been stored.
    ///
    /// Exists so a cache can tell "only transforms moved" from "something else
    /// might have": `revision() - revision_of::<Transform>()` is unchanged
    /// across a physics tick and changes on any spawn, despawn, attach, detach
    /// or mutable access to any other type. Structural operations (`insert`,
    /// `remove`, `spawn`, `despawn`) count against the global
    /// number only, so they always read as "something else" — the direction
    /// that is safe to be wrong in.
    pub fn revision_of<T: 'static>(&self) -> u64 {
        self.column::<T>().map_or(0, |c| c.revision)
    }

    /// Where the change log stands now. Hold it, and a later
    /// [`changes_since`](Self::changes_since) says what happened after it.
    pub fn change_cursor(&self) -> ChangeCursor {
        ChangeCursor { world: self.id, seq: self.log_base + self.log.len() as u64 }
    }

    /// Every entity-level change since `cursor`, in order: which entity, and
    /// which component type (or its creation or destruction).
    ///
    /// **Transforms are not logged.** They are the one thing that changes on
    /// most entities every tick, and every reader copies them wholesale anyway.
    /// So an empty answer means "only transforms moved".
    ///
    /// `None` means the log cannot answer: the cursor belongs to another world,
    /// the entries it needs were dropped, or something mutated a whole column
    /// at once ([`query_mut`](Self::query_mut) of a non-transform type). The
    /// reader must then treat everything as changed. Like
    /// [`revision`](Self::revision), this is conservative: a `get_mut` that
    /// wrote nothing is still logged, so an entry means "might have changed".
    pub fn changes_since(&self, cursor: ChangeCursor) -> Option<&[Change]> {
        if cursor.world != self.id || cursor.seq < self.log_base {
            return None;
        }
        let start = usize::try_from(cursor.seq - self.log_base).ok()?;
        self.log.get(start..)
    }

    fn log_change<T: 'static>(&mut self, index: u32) {
        if TypeId::of::<T>() == TypeId::of::<crate::Transform>() {
            return;
        }
        self.push_change(Change {
            index,
            kind: ChangeKind::Component(TypeId::of::<T>()),
            what: short_type_name::<T>(),
        });
    }

    /// Why [`changes_since`](Self::changes_since) cannot answer for `cursor`,
    /// in words a profiler can show: which column was rewritten, or that the
    /// log moved past it. Empty when it can answer.
    pub fn why_changes_unknown(&self, cursor: ChangeCursor) -> String {
        if cursor.world != self.id {
            "the scene was replaced".to_string()
        } else if cursor.seq < self.log_base {
            self.forgot.to_string()
        } else {
            String::new()
        }
    }

    fn push_change(&mut self, change: Change) {
        if self.log.len() >= CHANGE_LOG_CAP {
            // Only the older half goes. A reader that drains the log every
            // frame is never that far behind, so it keeps its place; clearing
            // the whole log here turned a steady few dozen writes a frame into
            // a full rebuild of every reader every few seconds.
            let drop = CHANGE_LOG_CAP / 2;
            self.log.drain(..drop);
            self.log_base += drop as u64;
            self.forgot = "more than 8,192 changes happened between two reads of the change log";
        }
        self.log.push(change);
    }

    /// Drop the whole log, so every outstanding cursor reads as "unknown".
    fn forget_changes(&mut self, why: &'static str) {
        // One past the end: a cursor taken before this is now older than the
        // base, and one taken after starts from an empty log.
        self.log_base += self.log.len() as u64 + 1;
        self.log.clear();
        self.forgot = why;
    }

    /// Number of live entities.
    pub fn len(&self) -> usize {
        self.alive.iter().filter(|a| **a).count()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Create a new entity (no components yet).
    pub fn spawn(&mut self) -> Entity {
        self.revision += 1;
        let e = if let Some(index) = self.free.pop() {
            self.alive[index as usize] = true;
            Entity { index, generation: self.generations[index as usize] }
        } else {
            let index = self.generations.len() as u32;
            self.generations.push(0);
            self.alive.push(true);
            Entity { index, generation: 0 }
        };
        self.push_change(Change { index: e.index, kind: ChangeKind::Lifetime, what: "spawn/despawn" });
        e
    }

    /// The live entity occupying a slot, or `None` if that slot is empty.
    ///
    /// **The way back from a bare index to a handle.** A [`Entity`] is a slot
    /// plus a generation, and everything outside the engine carries only the
    /// slot: a Lua node id, an id in a save file, an id on the wire. Rebuilding
    /// the handle is this lookup — one bounds check and one array read.
    ///
    /// It exists because the alternative was being written instead, in more than
    /// one place: `world.query::<Matter>().find(|e| e.index() == id)`, which is
    /// a walk of every entity in the scene to answer a question the slot table
    /// already knows. That is invisible in a hand-built level and quadratic in a
    /// script-built one, which is what a streamer, a procedural dungeon or a
    /// destructible building all are.
    ///
    /// The generation comes from the slot, so the handle is the *current*
    /// occupant. An index that was destroyed and whose slot was reused answers
    /// with the new node rather than with the old one — which is why an id that
    /// has to survive a destroy needs more than an index to begin with.
    pub fn entity_at(&self, index: u32) -> Option<Entity> {
        let i = index as usize;
        (i < self.alive.len() && self.alive[i])
            .then(|| Entity { index, generation: self.generations[i] })
    }

    /// The live entity in this slot, if it carries a `T`.
    ///
    /// The form nearly every caller wants, because the scan it replaces was
    /// nearly always written as `world.query::<Transform>().find(…)` — "the node
    /// with this id, and it must be a real node". Two O(1) lookups instead of a
    /// walk of the scene.
    pub fn entity_with<T: 'static>(&self, index: u32) -> Option<Entity> {
        self.entity_at(index).filter(|&e| self.get::<T>(e).is_some())
    }

    /// True if the handle still refers to a live entity.
    pub fn is_alive(&self, e: Entity) -> bool {
        let i = e.index as usize;
        i < self.alive.len() && self.alive[i] && self.generations[i] == e.generation
    }

    /// Destroy an entity and all of its components. Stale handles to it become invalid.
    pub fn despawn(&mut self, e: Entity) {
        if !self.is_alive(e) {
            return;
        }
        self.revision += 1;
        self.push_change(Change { index: e.index, kind: ChangeKind::Lifetime, what: "spawn/despawn" });
        for col in self.columns.values_mut() {
            col.remove_entity(e);
        }
        let i = e.index as usize;
        self.alive[i] = false;
        self.generations[i] = self.generations[i].wrapping_add(1);
        self.free.push(e.index);
    }

    /// Where `e`'s `T` sits in that component's rows — the order
    /// [`Self::query`] visits them in. `None` without one.
    pub fn row_of<T: 'static>(&self, e: Entity) -> Option<usize> {
        self.column::<T>()?.position(e)
    }
    fn column<T: 'static>(&self) -> Option<&Column<T>> {
        self.columns.get(&TypeId::of::<T>()).and_then(|c| c.as_any().downcast_ref::<Column<T>>())
    }
    fn column_mut<T: 'static>(&mut self) -> &mut Column<T> {
        self.columns
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(Column::<T>::new()))
            .as_any_mut()
            .downcast_mut::<Column<T>>()
            .expect("column type matches TypeId key")
    }

    /// Start noting which nodes have their `Transform` written, and where
    /// each stood before: from now until [`Self::take_transform_writes`],
    /// the first [`Self::get_mut`] or [`Self::insert`] of a node's transform
    /// keeps its pose and parent as they were. A second call while one is
    /// open keeps what the first noted.
    ///
    /// For a caller that has to know what a stretch of code moved, without
    /// looking at every node: the fixed step's scripts, whose moves are drawn
    /// blended between ticks. Like the rest of the world's bookkeeping it is
    /// conservative: a `get_mut` that wrote nothing is still noted, so the
    /// reader compares the pose it keeps against the pose there now.
    pub fn record_transform_writes(&mut self) {
        if self.tf_record.is_none() {
            self.tf_record = Some(Default::default());
        }
    }

    /// [`Self::query_mut`] of the transform column is not noted: which rows
    /// it writes is unknowable from here.
    ///
    /// Close the recording [`Self::record_transform_writes`] opened and hand
    /// over what it noted, keyed by entity index. Empty if none was open.
    pub fn take_transform_writes(&mut self) -> rustc_hash::FxHashMap<u32, TransformBefore> {
        self.tf_record.take().unwrap_or_default()
    }

    /// Whether a recording is open.
    pub fn recording_transform_writes(&self) -> bool {
        self.tf_record.is_some()
    }

    /// Note `e`'s pose before a write, if a recording is open and `T` is the
    /// transform. One branch otherwise.
    fn note_transform_write<T: 'static>(&mut self, e: Entity) {
        if self.tf_record.is_none() || TypeId::of::<T>() != TypeId::of::<crate::Transform>() {
            return;
        }
        if self.tf_record.as_ref().is_some_and(|r| r.contains_key(&e.index)) {
            return;
        }
        let Some(transform) = self.get::<crate::Transform>(e).copied() else { return };
        let parent = self.get::<crate::Parent>(e).map(|p| p.0);
        if let Some(r) = self.tf_record.as_mut() {
            r.insert(e.index, TransformBefore { entity: e, transform, parent });
        }
    }

    /// Attach (or replace) a component on a live entity.
    pub fn insert<T: 'static>(&mut self, e: Entity, value: T) {
        if !self.is_alive(e) {
            return;
        }
        self.note_transform_write::<T>(e);
        self.revision += 1;
        self.log_change::<T>(e.index);
        self.column_mut::<T>().set(e, value);
    }

    /// Remove a component, returning it if present.
    pub fn remove<T: 'static>(&mut self, e: Entity) -> Option<T> {
        self.revision += 1;
        let taken = self.column_mut::<T>().take(e);
        // Removing what was never there changed nothing, and logging it would
        // send a reader looking for a change that did not happen.
        if taken.is_some() {
            self.log_change::<T>(e.index);
        }
        taken
    }

    pub fn get<T: 'static>(&self, e: Entity) -> Option<&T> {
        let col = self.column::<T>()?;
        col.position(e).map(|i| &col.rows[i].1)
    }
    pub fn get_mut<T: 'static>(&mut self, e: Entity) -> Option<&mut T> {
        self.revision += 1;
        self.note_transform_write::<T>(e);
        let at = self.column_mut::<T>().position(e);
        if at.is_some() {
            self.log_change::<T>(e.index);
        }
        let col = self.column_mut::<T>();
        col.revision += 1;
        at.map(|i| &mut col.rows[i].1)
    }

    /// Iterate every `(entity, &T)`. The archetype rewrite makes this a linear
    /// scan over packed arrays; the signature stays.
    pub fn query<T: 'static>(&self) -> impl Iterator<Item = (Entity, &T)> {
        self.column::<T>().into_iter().flat_map(|c| c.rows.iter().map(|(e, v)| (*e, v)))
    }
    /// Mutable iteration over a single component type.
    pub fn query_mut<T: 'static>(&mut self) -> impl Iterator<Item = (Entity, &mut T)> {
        self.revision += 1;
        // Which rows the caller writes is unknowable from here, so a reader of
        // the log has to assume all of them.
        if TypeId::of::<T>() != TypeId::of::<crate::Transform>() {
            self.forget_changes(query_mut_reason::<T>());
        }
        let col = self.column_mut::<T>();
        col.revision += 1;
        col.rows.iter_mut().map(|(e, v)| (*e, v))
    }
}

/// "every `Material` was rewritten at once": one string per type, made once,
/// because the log keeps a `&'static str`.
fn query_mut_reason<T: 'static>() -> &'static str {
    use std::sync::{Mutex, OnceLock};
    static REASONS: OnceLock<Mutex<HashMap<TypeId, &'static str>>> = OnceLock::new();
    let mut map = REASONS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    map.entry(TypeId::of::<T>()).or_insert_with(|| {
        Box::leak(format!("every {} was rewritten at once (query_mut)", short_type_name::<T>()).into_boxed_str())
    })
}

/// `floptle_core::Visible` → `Visible`: the name a developer wrote, for messages.
fn short_type_name<T: 'static>() -> &'static str {
    let full = std::any::type_name::<T>();
    let head = full.split('<').next().unwrap_or(full);
    head.rsplit("::").next().unwrap_or(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handle to a destroyed node finds nothing once another node takes its
    /// slot: not the new node's components, and it cannot remove them. A
    /// terrain destroyed in Play kept reading the Material of the next node in
    /// its slot and painted every terrain with it.
    #[test]
    fn a_stale_handle_finds_nothing_in_a_reused_slot() {
        let mut w = World::default();
        let old = w.spawn();
        w.insert(old, 1u32);
        w.despawn(old);
        let new = w.spawn();
        assert_eq!(new.index(), old.index(), "fixture: the slot should be reused");
        w.insert(new, 2u32);
        assert_eq!(w.get::<u32>(old), None, "the stale handle read the new node's component");
        assert_eq!(w.remove::<u32>(old), None, "the stale handle removed the new node's component");
        assert_eq!(w.get::<u32>(new), Some(&2), "the new node lost its component");
    }

    /// **`revision() - revision_of::<T>()` moves for everything except mutable
    /// access to `T`.** That difference is what lets the script mirror skip a
    /// full rebuild between passes when only transforms moved, so both halves
    /// are pinned: a transform write leaves it alone, and a rename, an attach,
    /// a spawn and a despawn each move it.
    #[test]
    fn the_non_type_revision_ignores_that_type_and_nothing_else() {
        struct Pos(f32);
        struct Label;
        let mut w = World::new();
        let e = w.spawn();
        w.insert(e, Pos(0.0));
        w.insert(e, Label);
        let other = |w: &World| w.revision() - w.revision_of::<Pos>();

        let base = other(&w);
        if let Some(p) = w.get_mut::<Pos>(e) {
            p.0 = 1.0;
        }
        for (_, p) in w.query_mut::<Pos>() {
            p.0 += 1.0;
        }
        assert_eq!(other(&w), base, "mutable access to the type itself must not move it");

        let _ = w.get_mut::<Label>(e);
        assert_ne!(other(&w), base, "mutable access to another type must");
        let base = other(&w);
        w.insert(e, Pos(5.0));
        assert_ne!(other(&w), base, "an attach — even of the type — is structural");
        let base = other(&w);
        let e2 = w.spawn();
        assert_ne!(other(&w), base, "a spawn is structural");
        let base = other(&w);
        w.despawn(e2);
        assert_ne!(other(&w), base, "a despawn is structural");
        let base = other(&w);
        w.remove::<Label>(e);
        assert_ne!(other(&w), base, "a detach is structural");
    }

    /// The change log names the entity and the type, skips transforms, and
    /// reads as "unknown" once it cannot answer.
    #[test]
    fn the_change_log_names_each_entity_and_type_but_never_a_transform() {
        struct Lamp(f32);
        let mut w = World::new();
        let a = w.spawn();
        let b = w.spawn();
        w.insert(a, crate::Transform::IDENTITY);
        w.insert(b, Lamp(1.0));
        let cur = w.change_cursor();
        assert_eq!(w.changes_since(cur).map(<[_]>::len), Some(0));

        w.get_mut::<crate::Transform>(a).unwrap().translation.x = 3.0;
        for (_, t) in w.query_mut::<crate::Transform>() {
            t.translation.y = 1.0;
        }
        assert_eq!(w.changes_since(cur).map(<[_]>::len), Some(0), "transforms are never logged");

        w.get_mut::<Lamp>(b).unwrap().0 = 2.0;
        let got = w.changes_since(cur).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].index, b.index());
        assert_eq!(got[0].kind, ChangeKind::Component(TypeId::of::<Lamp>()));
        assert_eq!(got[0].what, "Lamp");

        // A get_mut of something the entity lacks wrote nothing.
        let _ = w.get_mut::<Lamp>(a);
        assert_eq!(w.changes_since(cur).unwrap().len(), 1);

        let c = w.spawn();
        w.despawn(c);
        let got = w.changes_since(cur).unwrap();
        assert!(got[1..].iter().all(|ch| ch.kind == ChangeKind::Lifetime && ch.index == c.index()));

        // A whole-column write cannot say which rows it touched.
        for _ in w.query_mut::<Lamp>() {}
        assert!(w.changes_since(cur).is_none(), "query_mut must read as unknown");
        let cur = w.change_cursor();
        assert_eq!(w.changes_since(cur).map(<[_]>::len), Some(0));

        // Another world's cursor never answers for this one.
        assert!(World::new().changes_since(cur).is_none());

        // Past the cap the log forgets, and says so.
        for _ in 0..=CHANGE_LOG_CAP {
            let _ = w.get_mut::<Lamp>(b);
        }
        assert!(w.changes_since(cur).is_none(), "an overflowed log must read as unknown");
        assert!(w.why_changes_unknown(cur).contains("8,192"), "{}", w.why_changes_unknown(cur));
    }

    /// **A reader that keeps up never loses its place, however long the game
    /// runs.** A full log used to clear itself, so a steady 50 writes a frame
    /// sent every reader into a full rebuild every 330 frames — the scripts'
    /// mirror rebuilt the whole scene about every five seconds of play.
    #[test]
    fn a_reader_that_keeps_up_survives_the_log_filling() {
        struct Lamp(f32);
        let mut w = World::new();
        let e = w.spawn();
        w.insert(e, Lamp(0.0));
        let mut cur = w.change_cursor();
        for frame in 0..(CHANGE_LOG_CAP * 3 / 50) {
            for _ in 0..50 {
                w.get_mut::<Lamp>(e).unwrap().0 += 1.0;
            }
            let seen = w.changes_since(cur).map(<[_]>::len);
            assert_eq!(seen, Some(50), "frame {frame}: {}", w.why_changes_unknown(cur));
            cur = w.change_cursor();
        }
        // …and a whole-column write still names the column.
        for _ in w.query_mut::<Lamp>() {}
        assert!(w.changes_since(cur).is_none());
        assert_eq!(w.why_changes_unknown(cur), "every Lamp was rewritten at once (query_mut)");
        assert!(World::new().why_changes_unknown(cur).contains("replaced"));
    }

    #[derive(Debug, PartialEq)]
    struct Name(&'static str);
    #[derive(Debug, PartialEq)]
    struct Hp(i32);

    #[test]
    fn spawn_insert_get() {
        let mut w = World::new();
        let e = w.spawn();
        w.insert(e, Name("player"));
        w.insert(e, Hp(100));
        assert_eq!(w.get::<Name>(e), Some(&Name("player")));
        assert_eq!(w.get::<Hp>(e), Some(&Hp(100)));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn a_recording_notes_each_written_transform_once_with_its_pose_before() {
        use crate::Transform;
        let mut w = World::new();
        let a = w.spawn();
        let b = w.spawn();
        w.insert(a, Transform::IDENTITY);
        w.insert(b, Transform::IDENTITY);
        // Outside a recording nothing is noted.
        w.get_mut::<Transform>(a).unwrap().translation.x = 1.0;
        assert!(w.take_transform_writes().is_empty());
        w.record_transform_writes();
        w.get_mut::<Transform>(a).unwrap().translation.x = 2.0;
        w.get_mut::<Transform>(a).unwrap().translation.x = 3.0;
        // Another component is not a transform.
        w.insert(b, 7u32);
        let got = w.take_transform_writes();
        assert_eq!(got.len(), 1, "only the transform written is noted");
        let before = got[&a.index()];
        assert_eq!(before.entity, a);
        assert_eq!(before.transform.translation.x, 1.0, "the pose before the FIRST write of the recording");
        assert!(!w.recording_transform_writes(), "taking closes the recording");
    }

    #[test]
    fn despawn_invalidates_and_recycles() {
        let mut w = World::new();
        let e = w.spawn();
        w.insert(e, Hp(1));
        w.despawn(e);
        assert!(!w.is_alive(e));
        assert_eq!(w.get::<Hp>(e), None);
        // slot recycles with a bumped generation -> old handle stays invalid
        let e2 = w.spawn();
        assert_eq!(e2.index(), e.index());
        assert_ne!(e2.generation(), e.generation());
        assert!(!w.is_alive(e));
        assert!(w.is_alive(e2));
    }

    /// Removing a row `swap_remove`s the last one into the hole. Whichever
    /// entity that was has moved, and its way back in has to move with it —
    /// forget that and every lookup after the first despawn reads a stranger's
    /// component. The scan this replaced could not get this wrong.
    #[test]
    fn removing_a_row_carries_the_moved_rows_index_with_it() {
        let mut w = World::new();
        let es: Vec<Entity> = (0..5)
            .map(|i| {
                let e = w.spawn();
                w.insert(e, Hp(i));
                e
            })
            .collect();
        // Take one out of the middle, so the last row really does move.
        assert_eq!(w.remove::<Hp>(es[1]), Some(Hp(1)));
        assert_eq!(w.get::<Hp>(es[1]), None);
        for (i, e) in es.iter().enumerate() {
            if i == 1 {
                continue;
            }
            assert_eq!(w.get::<Hp>(*e), Some(&Hp(i as i32)), "entity {i} still owns its own row");
        }
        // Despawn takes the same path through every column at once.
        w.despawn(es[4]);
        assert_eq!(w.get::<Hp>(es[4]), None);
        assert_eq!(w.get::<Hp>(es[0]), Some(&Hp(0)));
        assert_eq!(w.get::<Hp>(es[3]), Some(&Hp(3)));
        // …and a recycled slot lands on the right row, not the ghost of the old one.
        let reused = w.spawn();
        assert_eq!(reused.index(), es[4].index());
        assert_eq!(w.get::<Hp>(reused), None);
        w.insert(reused, Hp(99));
        assert_eq!(w.get::<Hp>(reused), Some(&Hp(99)));
        assert_eq!(w.query::<Hp>().count(), 4);
    }

    #[test]
    fn query_iterates_and_mutates() {
        let mut w = World::new();
        for i in 0..3 {
            let e = w.spawn();
            w.insert(e, Hp(i));
        }
        let total: i32 = w.query::<Hp>().map(|(_, h)| h.0).sum();
        assert_eq!(total, 1 + 2);
        for (_, h) in w.query_mut::<Hp>() {
            h.0 += 10;
        }
        let total: i32 = w.query::<Hp>().map(|(_, h)| h.0).sum();
        assert_eq!(total, 33);
    }
}
