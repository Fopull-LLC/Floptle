//! Running a few pieces of GPU setup side by side: pipeline compiles, which a
//! driver does on the calling thread, one at a time unless asked from several.
//!
//! In a browser there are no threads to ask from, and wgpu's objects there are
//! not shareable across them: everything runs in turn, as before.
//!
//! On OpenGL everything runs in turn too (`side_by_side` false): wgpu drives
//! GL through one context behind a lock it gives up on after a while, so
//! compiles asked from several threads only queue for it, and on a slow
//! (software) GL the queue outlasts the lock and wgpu aborts the process.

/// `a` and `b` side by side; their results in order.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn join2<A: Send, B: Send>(side_by_side: bool, a: impl FnOnce() -> A + Send, b: impl FnOnce() -> B + Send) -> (A, B) {
    if !side_by_side {
        return (a(), b());
    }
    std::thread::scope(|s| {
        let hb = s.spawn(b);
        let ra = a();
        (ra, un(hb.join()))
    })
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn join2<A, B>(_side_by_side: bool, a: impl FnOnce() -> A, b: impl FnOnce() -> B) -> (A, B) {
    (a(), b())
}

/// Five pieces of work side by side; their results in order.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn join5<A: Send, B: Send, C: Send, D: Send, E: Send>(
    side_by_side: bool,
    a: impl FnOnce() -> A + Send,
    b: impl FnOnce() -> B + Send,
    c: impl FnOnce() -> C + Send,
    d: impl FnOnce() -> D + Send,
    e: impl FnOnce() -> E + Send,
) -> (A, B, C, D, E) {
    if !side_by_side {
        return (a(), b(), c(), d(), e());
    }
    std::thread::scope(|s| {
        let (hb, hc, hd, he) = (s.spawn(b), s.spawn(c), s.spawn(d), s.spawn(e));
        let ra = a();
        (ra, un(hb.join()), un(hc.join()), un(hd.join()), un(he.join()))
    })
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn join5<A, B, C, D, E>(
    _side_by_side: bool,
    a: impl FnOnce() -> A,
    b: impl FnOnce() -> B,
    c: impl FnOnce() -> C,
    d: impl FnOnce() -> D,
    e: impl FnOnce() -> E,
) -> (A, B, C, D, E) {
    (a(), b(), c(), d(), e())
}

#[cfg(not(target_arch = "wasm32"))]
fn un<T>(r: std::thread::Result<T>) -> T {
    r.unwrap_or_else(|p| std::panic::resume_unwind(p))
}

#[cfg(test)]
mod tests {
    #[test]
    fn joins_keep_their_order() {
        for side_by_side in [true, false] {
            assert_eq!(super::join2(side_by_side, || 1, || "two"), (1, "two"));
            assert_eq!(super::join5(side_by_side, || 1, || 2, || 3, || 4, || 5), (1, 2, 3, 4, 5));
        }
    }
}
