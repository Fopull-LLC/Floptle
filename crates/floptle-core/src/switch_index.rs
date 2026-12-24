//! Which nodes are switched off, with their ancestors folded in, kept from the
//! world's change log.
//!
//! [`crate::is_disabled`] answers for one node by walking its ancestors. A
//! system that asks it of every node every frame pays for the whole world every
//! frame, however much of it is switched off — a streamed world with three
//! hundred rooms put away paid for all of them to learn that they were away.
//!
//! A `SwitchIndex` answers for every node at once and keeps the answer until
//! something that could change it happens: a [`crate::Disabled`] or a
//! [`crate::ChildrenOff`] attached or removed, a node reparented, spawned or
//! despawned. The world's change log says when; between those, [`refresh`] is a
//! look at the few entries logged since the last one. When one does happen the
//! index is worked out again for the whole world, once (a room switching is a
//! few times a second at the very most, and costs about what one frame of the
//! old walk did).
//!
//! [`on`] is every switched-on node that has a transform, in the order the world
//! stores them: what a per-frame system iterates instead of every node.
//!
//! [`refresh`]: SwitchIndex::refresh
//! [`on`]: SwitchIndex::on

use crate::ecs::{ChangeCursor, ChangeKind, Entity, World};
use crate::{ChildrenOff, Disabled, Parent, Transform};
use std::any::TypeId;

/// See the [module docs](self).
#[derive(Default)]
pub struct SwitchIndex {
    cursor: Option<ChangeCursor>,
    /// By entity index: 0 not worked out, 1 on, 2 off.
    state: Vec<u8>,
    /// The generation each `state` entry was worked out for.
    gens: Vec<u32>,
    on: Vec<Entity>,
    off_count: usize,
    revision: u64,
}

impl SwitchIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `change` could switch a node on or off.
    pub fn moves_switches(change: &crate::ecs::Change) -> bool {
        match change.kind {
            ChangeKind::Lifetime => true,
            ChangeKind::Component(t) => {
                t == TypeId::of::<Disabled>() || t == TypeId::of::<ChildrenOff>() || t == TypeId::of::<Parent>()
            }
        }
    }

    /// Bring the index up to date with `world`. True when it was worked out
    /// again (something may have switched), false when nothing that could
    /// switch a node happened since the last call.
    pub fn refresh(&mut self, world: &World) -> bool {
        let stale = match self.cursor {
            None => true,
            Some(c) => world.changes_since(c).is_none_or(|ch| ch.iter().any(Self::moves_switches)),
        };
        self.cursor = Some(world.change_cursor());
        if !stale {
            return false;
        }
        self.rebuild(world);
        true
    }

    /// Forget everything: the next [`Self::refresh`] works it all out again.
    pub fn invalidate(&mut self) {
        self.cursor = None;
    }

    fn rebuild(&mut self, world: &World) {
        self.state.clear();
        self.gens.clear();
        self.on.clear();
        self.off_count = 0;
        let mut climb: Vec<Entity> = Vec::new();
        for (e, _) in world.query::<Transform>() {
            let off = self.resolve(world, e, &mut climb);
            if off {
                self.off_count += 1;
            } else {
                self.on.push(e);
            }
        }
        self.revision += 1;
    }

    fn known(&self, e: Entity) -> Option<bool> {
        let i = e.index() as usize;
        (self.state.get(i).copied().unwrap_or(0) != 0 && self.gens.get(i).copied() == Some(e.generation()))
            .then(|| self.state[i] == 2)
    }

    fn set(&mut self, e: Entity, off: bool) {
        let i = e.index() as usize;
        if self.state.len() <= i {
            self.state.resize(i + 1, 0);
            self.gens.resize(i + 1, 0);
        }
        self.state[i] = if off { 2 } else { 1 };
        self.gens[i] = e.generation();
    }

    /// `e`'s answer, climbing to the first ancestor already known (or a root)
    /// and coming back down, remembering each level. 64 levels at most, as
    /// every parent walk in the engine.
    fn resolve(&mut self, world: &World, e: Entity, climb: &mut Vec<Entity>) -> bool {
        if let Some(k) = self.known(e) {
            return k;
        }
        climb.clear();
        climb.push(e);
        let mut cur = e;
        // What a child of the first known ancestor sees.
        let mut above = false;
        for _ in 1..64 {
            let Some(Parent(p)) = world.get::<Parent>(cur).copied() else { break };
            if let Some(k) = self.known(p) {
                above = k || world.get::<ChildrenOff>(p).is_some();
                break;
            }
            climb.push(p);
            cur = p;
        }
        for i in (0..climb.len()).rev() {
            let n = climb[i];
            let off = above || world.get::<Disabled>(n).is_some();
            self.set(n, off);
            above = off || world.get::<ChildrenOff>(n).is_some();
        }
        self.known(e).unwrap_or(false)
    }

    /// Is `e` switched off (itself, by an ancestor, or by an ancestor's
    /// `ChildrenOff`), as of the last [`Self::refresh`]? A node the index has
    /// not seen reads as on.
    pub fn is_off(&self, e: Entity) -> bool {
        self.known(e).unwrap_or(false)
    }

    /// Every switched-on node with a transform, in the world's order.
    pub fn on(&self) -> &[Entity] {
        &self.on
    }

    /// How many nodes with a transform are switched off.
    pub fn off_count(&self) -> usize {
        self.off_count
    }

    /// Moves every time the index is worked out again: a cache built from it
    /// holds the revision it was built at.
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(w: &mut World, parent: Option<Entity>) -> Entity {
        let e = w.spawn();
        w.insert(e, Transform::default());
        if let Some(p) = parent {
            w.insert(e, Parent(p));
        }
        e
    }

    #[test]
    fn it_answers_what_is_disabled_answers_and_keeps_it_until_a_switch_moves() {
        let mut w = World::default();
        let room = node(&mut w, None);
        let a = node(&mut w, Some(room));
        let b = node(&mut w, Some(a));
        let other = node(&mut w, None);
        let mut ix = SwitchIndex::new();
        assert!(ix.refresh(&w));
        assert_eq!(ix.on().len(), 4);
        // The room's children off, the room itself on.
        w.insert(room, ChildrenOff);
        assert!(ix.refresh(&w), "a ChildrenOff is a switch");
        for e in [room, a, b, other] {
            assert_eq!(ix.is_off(e), crate::is_disabled(&w, e), "node {e:?}");
        }
        assert!(!ix.is_off(room) && ix.is_off(a) && ix.is_off(b));
        assert_eq!(ix.on(), &[room, other]);
        // A write that switches nothing leaves the index alone.
        w.insert(a, crate::Name("x".into()));
        assert!(!ix.refresh(&w), "a name is not a switch");
        w.remove::<ChildrenOff>(room);
        w.insert(a, Disabled);
        assert!(ix.refresh(&w));
        assert!(!ix.is_off(room) && ix.is_off(a) && ix.is_off(b) && !ix.is_off(other));
        // Reparented out from under the switched-off node.
        w.insert(b, Parent(other));
        assert!(ix.refresh(&w));
        assert!(!ix.is_off(b));
        assert_eq!(ix.off_count(), 1);
    }
}
