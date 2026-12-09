//! Sparse chunked SDF — the authoring/physics/shadow substrate for Terrain 2.0
//! (`docs/subsystems/deformable-matter.md` §3.1).
//!
//! # Why this exists
//!
//! The dense [`crate::Terrain`] grid is O(n³) in the world's *volume*, but the surface —
//! the only part anyone sees or sculpts — is O(n²). Measured on a real project field:
//! 289×271×307 voxels = 24.4M = **192 MB**, with a hard 384-cell/axis cap that put a
//! ~576-unit ceiling on any map, and an undo step that snapshotted all 192 MB per
//! stroke. This module stores only the **narrow band** around the surface, in 32³
//! chunks, keyed sparsely — so the same map is single-digit MB and has no bounds at all.
//!
//! # The two invariants everything downstream leans on
//!
//! 1. **1-Lipschitz.** |∇d| ≤ 1: `d` never grows faster than distance itself can. Sphere
//!    tracing, gradient normals, SDF AO and sun shadows are all *wrong* without it — the
//!    dense field's `grow()` broke this by summing two distance terms (measured |∇d| up
//!    to 12) and the symptom was blotchy AO and speckle, not a crash. Every write path
//!    here is gated by [`ChunkField::assert_lipschitz`] in tests.
//! 2. **Border transparency.** Readers address *global voxel indices* and never know
//!    chunks exist ([`ChunkField::voxel_at`]). The mesher's aprons, gradients at chunk
//!    faces, and seam agreement all fall out of this for free (trap T3).
//!
//! # Band clamping
//!
//! Stored distances are clamped to ±`band` (= 4 voxels). Beyond the band the exact value
//! is irrelevant — nothing marches primary rays through this field any more — so regions
//! that are entirely air or entirely solid collapse to a [`Chunk::Uniform`] sentinel and
//! cost one enum. Clamping is monotone and cannot *increase* any gradient, so invariant
//! (1) survives it.

use std::collections::HashMap;

use floptle_core::math::Vec3;

use crate::chunk_data::ChunkData;
use crate::terrain::{Brush, BrushProfile};

/// Exact signed distance to an axis-aligned box: negative inside, positive outside,
/// |∇d| = 1 everywhere. The standard formulation.
fn box_sdf(p: Vec3, center: Vec3, half: Vec3) -> f32 {
    let q = (p - center).abs() - half;
    let outside = q.max(Vec3::ZERO).length();
    let inside = q.x.max(q.y).max(q.z).min(0.0);
    outside + inside
}

/// Voxels per chunk edge. 32³ ≈ 48 world units at the default 1.5-unit voxel: a good
/// brush-dirty granularity and a sub-millisecond remesh unit. 16³ doubles per-chunk
/// overhead; 64³ makes remesh and LOD rings too coarse.
pub const CHUNK: i32 = 32;
pub(crate) const CHUNK_U: usize = CHUNK as usize;
pub(crate) const CHUNK_VOXELS: usize = CHUNK_U * CHUNK_U * CHUNK_U;

/// Narrow-band half-width, in voxels. Distances are stored clamped to ±(band × voxel).
/// 4 gives the mesher and gradient stencils plenty of room either side of the surface.
pub const BAND_VOXELS: f32 = 4.0;

/// How many voxels past the band a flatten fades out over, along the plane's
/// normal. Nothing further from the plane than band + this is touched.
pub const FLATTEN_FALLOFF_VOXELS: f32 = 2.0;

/// What a [`ChunkField`] holds in memory, in bytes, by kind: see
/// [`ChunkField::memory`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FieldMemory {
    /// Chunks at full detail: their voxels, distance and colour.
    pub data: usize,
    /// Chunks put away as coarse stand-ins.
    pub stand_ins: usize,
    /// The maps of chunks, of chunks not yet made and of chunks edited.
    pub tables: usize,
    /// How many chunks are at full detail, and how many are stand-ins,
    /// whether or not their bytes were counted here.
    pub data_chunks: usize,
    pub stand_in_chunks: usize,
    /// Fine paint: the sub-voxel slot pages of the chunks at full detail
    /// that have any ([`ChunkField::set_fine_paint`]). Not in `data`.
    pub fine: usize,
}

impl FieldMemory {
    /// Everything counted.
    pub fn total(&self) -> usize {
        self.data + self.stand_ins + self.tables + self.fine
    }
}

/// A chunk's contents. Absent from the map == `Uniform(+band)` (open air).
#[derive(Clone, Debug)]
enum Chunk {
    /// Every voxel holds this exact value — the whole point of the sparse store. `+band`
    /// is sky, `-band` is deep interior; a hollow mountain costs two enums.
    Uniform(f32),
    /// Shared between copies of a field until one of them writes it: the play
    /// session's snapshot of a field and the physics sim's copy of it hold the
    /// same chunks as the field itself, not three of everything.
    Data(std::sync::Arc<ChunkData>),
    /// A chunk put away to save memory: the generator makes it again exactly
    /// when something comes near ([`ChunkField::evict`]), and until then this
    /// coarse lattice of it stands in for whoever reads it from afar.
    Lattice(std::sync::Arc<Lattice>),
}

/// Voxels between the points of a [`Lattice`].
const LATTICE_STRIDE: usize = 4;
/// Points along each edge of a [`Lattice`]: the chunk's corners included, its
/// far faces being its neighbours' first voxels.
const LATTICE_N: usize = CHUNK_U / LATTICE_STRIDE + 1;

/// An evicted chunk's stand-in: its distances and colours every
/// [`LATTICE_STRIDE`] voxels, read back trilinearly. About 6 KB against the
/// tens or hundreds of KB the chunk holds: what the coarsest meshes, a far
/// body's collision and a ray from orbit need of ground no one is near.
#[derive(Clone, Debug)]
pub(crate) struct Lattice {
    dist: Vec<f32>,
    color: Vec<[u8; 4]>,
    /// The least and most of `dist`: a stand-in all of whose points are open
    /// air is answered without a look at them.
    span: (f32, f32),
}

impl Lattice {
    fn new(dist: Vec<f32>, color: Vec<[u8; 4]>) -> Self {
        let span = dist.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &d| (lo.min(d), hi.max(d)));
        Lattice { dist, color, span }
    }

    #[inline]
    fn at(x: usize, y: usize, z: usize) -> usize {
        (z * LATTICE_N + y) * LATTICE_N + x
    }

    /// Whether every voxel from `lo` to `hi` (the chunk's own, inclusive)
    /// reads between `min` and `max`: the points their reads blend, and a
    /// blend of values in a range stays in it.
    fn fills_within(&self, lo: [usize; 3], hi: [usize; 3], min: f32, max: f32) -> bool {
        if self.span.0 >= min && self.span.1 <= max {
            return true;
        }
        let g = |v: usize| v / LATTICE_STRIDE;
        let top = |v: usize| (v / LATTICE_STRIDE + 1).min(LATTICE_N - 1);
        for z in g(lo[2])..=top(hi[2]) {
            for y in g(lo[1])..=top(hi[1]) {
                for x in g(lo[0])..=top(hi[0]) {
                    let d = self.dist[Self::at(x, y, z)];
                    if !(d >= min && d <= max) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// The distance at voxel `li` of the chunk, trilinear between the points.
    #[inline]
    fn dist(&self, li: usize) -> f32 {
        let (x, y, z) = (li % CHUNK_U, (li / CHUNK_U) % CHUNK_U, li / (CHUNK_U * CHUNK_U));
        let (gx, gy, gz) = (x / LATTICE_STRIDE, y / LATTICE_STRIDE, z / LATTICE_STRIDE);
        let s = LATTICE_STRIDE as f32;
        let (fx, fy, fz) = ((x % LATTICE_STRIDE) as f32 / s, (y % LATTICE_STRIDE) as f32 / s, (z % LATTICE_STRIDE) as f32 / s);
        let d = |dx: usize, dy: usize, dz: usize| self.dist[Self::at(gx + dx, gy + dy, gz + dz)];
        let l = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let x0 = l(l(d(0, 0, 0), d(1, 0, 0), fx), l(d(0, 1, 0), d(1, 1, 0), fx), fy);
        let x1 = l(l(d(0, 0, 1), d(1, 0, 1), fx), l(d(0, 1, 1), d(1, 1, 1), fx), fy);
        l(x0, x1, fz)
    }

    /// The colour at voxel `li`: that of the corner of its cell nearest the
    /// ground, above it before below. The points are [`LATTICE_STRIDE`]
    /// voxels apart, so the nearest one to a voxel on the surface can be
    /// metres down, in the subsoil or the strata: a world seen from orbit
    /// showed grey squares where its chunks were put away. A point in the air
    /// is painted as the surface it is over.
    #[inline]
    fn color(&self, li: usize) -> [u8; 4] {
        let (x, y, z) = (li % CHUNK_U, (li / CHUNK_U) % CHUNK_U, li / (CHUNK_U * CHUNK_U));
        let (gx, gy, gz) = (x / LATTICE_STRIDE, y / LATTICE_STRIDE, z / LATTICE_STRIDE);
        let mut best = (f32::MAX, [0u8; 4]);
        for k in 0..8 {
            let i = Self::at(gx + (k & 1), gy + ((k >> 1) & 1), gz + (k >> 2));
            let d = self.dist[i];
            let key = if d >= 0.0 { d } else { 1e6 - d };
            if key < best.0 {
                best = (key, self.color[i]);
            }
        }
        best.1
    }

    fn heap_bytes(&self) -> usize {
        self.dist.len() * 4 + self.color.len() * 4
    }
}


/// One chunk's record in a field file, found before any is decoded.
enum Record {
    Uniform(f32),
    /// The byte range of its runs.
    Data(usize, usize),
}

/// One data chunk's runs (`bytes`, as written: distance runs, then colour
/// runs) decoded. `None` when the runs do not fill the chunk exactly.
fn decode_data_chunk(bytes: &[u8], band: f32) -> Option<crate::chunk_data::ChunkData> {
    let u32_at = |s: &[u8]| u32::from_le_bytes(s.try_into().ok().unwrap_or([0; 4]));
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = bytes.get(at..at + n)?;
        at += n;
        Some(s)
    };
    let mut dist = Vec::with_capacity(CHUNK_VOXELS);
    let nruns = u32_at(take(4)?) as usize;
    for _ in 0..nruns {
        let r = take(3)?;
        let n = u16::from_le_bytes([r[0], r[1]]) as usize;
        let d = r[2] as i8 as f32 / 127.0 * band;
        if dist.len() + n > CHUNK_VOXELS {
            return None;
        }
        dist.resize(dist.len() + n, d);
    }
    if dist.len() != CHUNK_VOXELS {
        return None;
    }
    let mut color = Vec::with_capacity(CHUNK_VOXELS);
    let ncruns = u32_at(take(4)?) as usize;
    for _ in 0..ncruns {
        let r = take(6)?;
        let n = u16::from_le_bytes([r[0], r[1]]) as usize;
        let v: [u8; 4] = r[2..6].try_into().ok()?;
        if color.len() + n > CHUNK_VOXELS {
            return None;
        }
        color.resize(color.len() + n, v);
    }
    if color.len() != CHUNK_VOXELS {
        return None;
    }
    Some(crate::chunk_data::ChunkData::from_flat(&dist, &color))
}

/// Data chunks a thread decodes at the least: below this, one thread does them all.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
const DECODE_PER_THREAD: usize = 64;

/// Decode every data record of `records` from `data`, in order, `None` for the
/// uniform ones; `None` overall when any data record is malformed. Several
/// threads share the work where there are threads and enough of it.
/// One chunk's entry in the `FINE` section: its coordinate, how many of its
/// blocks have a page, and each such block's number and page, run-length
/// coded as (u16 run, u8 slot).
fn encode_fine(out: &mut Vec<u8>, c: [i32; 3], d: &ChunkData) {
    for k in c {
        out.extend_from_slice(&k.to_le_bytes());
    }
    let mask = d.fine_mask();
    out.push(mask.count_ones() as u8);
    for b in 0..64usize {
        let Some(page) = d.fine_page(b) else { continue };
        out.push(b as u8);
        let mut runs: Vec<(u16, u8)> = Vec::new();
        for &v in page {
            match runs.last_mut() {
                Some((n, lv)) if *lv == v && *n < u16::MAX => *n += 1,
                _ => runs.push((1, v)),
            }
        }
        out.extend_from_slice(&(runs.len() as u32).to_le_bytes());
        for (n, v) in runs {
            out.extend_from_slice(&n.to_le_bytes());
            out.push(v);
        }
    }
}

/// Read a `FINE` section (its tag already read) into `f`'s chunks. A section
/// of a version this does not know is passed over; one that does not parse
/// fails the whole read, as any other malformed record does. A page for a
/// chunk the file holds no voxels of is dropped: there is nothing to show it.
fn decode_fine(data: &[u8], at: &mut usize, f: &mut ChunkField) -> Option<()> {
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = data.get(*at..*at + n)?;
        *at += n;
        Some(s)
    };
    let version = u16::from_le_bytes(take(2)?.try_into().ok()?);
    if version != FINE_VERSION {
        return Some(());
    }
    let factor = take(2)?[0];
    if factor != 2 && factor != 4 {
        return None;
    }
    let count = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
    if count > 4_000_000 {
        return None;
    }
    let size = (8 * factor as usize).pow(3);
    for _ in 0..count {
        let mut c = [0i32; 3];
        for k in &mut c {
            *k = i32::from_le_bytes(take(4)?.try_into().ok()?);
        }
        let blocks = take(1)?[0];
        if blocks > 64 {
            return None;
        }
        for _ in 0..blocks {
            let b = take(1)?[0] as usize;
            if b >= 64 {
                return None;
            }
            let runs = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            if runs > size {
                return None;
            }
            let mut page = Vec::with_capacity(size);
            for _ in 0..runs {
                let r = take(3)?;
                let n = u16::from_le_bytes([r[0], r[1]]) as usize;
                if page.len() + n > size {
                    return None;
                }
                page.resize(page.len() + n, r[2]);
            }
            if page.len() != size {
                return None;
            }
            if let Some(Chunk::Data(d)) = f.chunks.get_mut(&c) {
                std::sync::Arc::make_mut(d).set_fine_page(factor, b, page.into_boxed_slice());
            }
        }
    }
    f.fine_factor = factor;
    Some(())
}

fn decode_records(data: &[u8], records: &[([i32; 3], Record)], band: f32) -> Option<Vec<Option<crate::chunk_data::ChunkData>>> {
    let one = |r: &Record| -> Option<Option<crate::chunk_data::ChunkData>> {
        match *r {
            Record::Uniform(_) => Some(None),
            Record::Data(a, b) => decode_data_chunk(&data[a..b], band).map(Some),
        }
    };
    let datas = records.iter().filter(|(_, r)| matches!(r, Record::Data(..))).count();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8).min(datas / DECODE_PER_THREAD).max(1);
        if threads > 1 {
            let per = records.len().div_ceil(threads);
            let parts: Vec<Option<Vec<Option<crate::chunk_data::ChunkData>>>> = std::thread::scope(|s| {
                let handles: Vec<_> = records
                    .chunks(per)
                    .map(|part| s.spawn(move || part.iter().map(|(_, r)| one(r)).collect::<Option<Vec<_>>>()))
                    .collect();
                handles.into_iter().map(|h| h.join().ok().flatten()).collect()
            });
            let mut out = Vec::with_capacity(records.len());
            for p in parts {
                out.extend(p?);
            }
            return Some(out);
        }
    }
    let _ = datas;
    records.iter().map(|(_, r)| one(r)).collect()
}

/// A box of a dense proxy's cells sampled from a field, to be written into the
/// proxy later: the costly half of a proxy refresh, which can run where the
/// field is, off the frame. See [`ChunkField::sample_dense_region`].
#[derive(Clone, Debug)]
pub struct DenseRegion {
    /// The inclusive index box.
    mn: [u32; 3],
    mx: [u32; 3],
    layers: Vec<Vec<(f32, [u8; 4])>>,
}

impl DenseRegion {
    /// Write the cells into `baked`, returning the index box as
    /// [`ChunkField::refresh_dense_region`] does (inclusive min, exclusive max).
    pub fn write_into(&self, baked: &mut crate::mesh2sdf::BakedSdf) -> ([u32; 3], [u32; 3]) {
        let [w, h, _] = baked.dims;
        let (mn, mx) = (self.mn, self.mx);
        for (k, layer) in self.layers.iter().enumerate() {
            let iz = mn[2] + k as u32;
            let mut cells = layer.iter();
            for iy in mn[1]..=mx[1] {
                for ix in mn[0]..=mx[0] {
                    let i = ((iz * h + iy) * w + ix) as usize;
                    if let Some((d, c)) = cells.next() {
                        baked.distance[i] = *d;
                        baked.color[i] = *c;
                    }
                }
            }
        }
        (mn, [mx[0] + 1, mx[1] + 1, mx[2] + 1])
    }
}

/// A voxel's own number in [0, 1), the same every time it is asked: what a
/// soft texture brush draws against its weight.
fn voxel_chance(v: [i32; 3]) -> f32 {
    let mut h = (v[0] as u32).wrapping_mul(0x8da6_b343) ^ (v[1] as u32).wrapping_mul(0xd816_3841) ^ (v[2] as u32).wrapping_mul(0xcb1a_b31f);
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    (h >> 8) as f32 / (1u32 << 24) as f32
}

/// Chunk coordinate → the chunk containing global voxel `i`.
#[inline]
fn chunk_of(i: [i32; 3]) -> [i32; 3] {
    [i[0].div_euclid(CHUNK), i[1].div_euclid(CHUNK), i[2].div_euclid(CHUNK)]
}

/// Global voxel `i`'s coordinates within its chunk.
#[inline]
fn local_of3(i: [i32; 3]) -> [u8; 3] {
    i.map(|v| v.rem_euclid(CHUNK) as u8)
}

/// Index within a chunk for global voxel `i`.
#[inline]
fn local_of(i: [i32; 3]) -> usize {
    let x = i[0].rem_euclid(CHUNK) as usize;
    let y = i[1].rem_euclid(CHUNK) as usize;
    let z = i[2].rem_euclid(CHUNK) as usize;
    (z * CHUNK_U + y) * CHUNK_U + x
}

/// A sparse, unbounded, narrow-band signed distance field on a cubic voxel lattice.
///
/// Voxel `i` sits at world position `i * voxel` (lattice points, not cell centres — so
/// trilinear sampling between voxels is exact and chunk borders line up by construction).
#[derive(Clone, Debug)]
pub struct ChunkField {
    chunks: HashMap<[i32; 3], Chunk>,
    voxel: f32,
    /// How far, in voxels, the mesher looks round each vertex for ground of
    /// another material ([`crate::mesher::ChunkMesh::edges`]); 0 bakes none.
    slot_edge_reach: u8,
    /// How many times a full-detail chunk's surface is subdivided onto the
    /// field ([`Self::set_mesh_refine`]); 0 meshes one vertex a cell.
    mesh_refine: u8,
    /// Water the coarse meshes keep submerged ground under
    /// ([`Self::set_water_levels`]); empty meshes as if there were none.
    water_levels: Vec<WaterLevel>,
    /// Sub-voxels per voxel per axis a texture brush paints at
    /// ([`Self::set_fine_paint`]); 0 paints voxels only.
    fine_paint: u8,
    /// Sub-voxels per voxel of the fine pages the chunks hold, which stay
    /// when the fine paint is turned off: set when it is turned on or a
    /// file's pages are read, 0 before either.
    fine_factor: u8,
    /// Per chunk, the blocks whose fine paint changed since
    /// [`Self::take_fine_dirty`] last asked, one bit a block.
    fine_dirty: HashMap<[i32; 3], u64>,
    /// Default colour for voxels in chunks that have never been painted.
    base_color: [u8; 4],
    /// The box of voxels written since [`Self::take_changed`] last asked.
    changed: Option<([i32; 3], [i32; 3])>,
    /// Chunks stored as deep solid that are really not generated yet: what
    /// they hold is buried rock and caves nothing can see until something
    /// comes near, and [`Self::realize`] makes them from `source`.
    pending: std::collections::HashSet<[i32; 3]>,
    source: Option<Source>,
    /// Was this field generated (from a planet's spec or any other source)?
    /// Only then do its unedited chunks mean anything: they are what the
    /// generator makes, and need not be kept or saved.
    generated: bool,
    /// The chunks written since the field was generated: by an edit, or by
    /// the projection an edit runs spilling into a neighbour. Everything else
    /// is what the generator made, voxel for voxel.
    edited: std::collections::HashSet<[i32; 3]>,
    /// Writes are the generator's own while this is set, and mark nothing.
    quiet: bool,
    /// Read from a file holding only the edited chunks: every other chunk is
    /// the generator's, and the field is not whole until it is laid over a
    /// fresh generation ([`Self::lay_over`]).
    delta: bool,
    /// What it was generated from, as its maker wrote it down: saved with the
    /// edits, so a save is laid back over the ground it was dug into even if
    /// the recipe has changed since.
    spec: Option<String>,
    /// Found its edits by [`Self::adopt_generation`]: what is on disk is the
    /// whole field, and the next save should replace it with the edits.
    converted: bool,
    /// Per chunk, where and when ([`write_clock`]) its voxels last changed
    /// after the field was made: by an edit, an undo, or ground generated in
    /// place of a stand-in, newest last, at most [`STAMPS_KEPT`]. What a mesh
    /// compares against the clock it was gathered at
    /// ([`Self::mesh_inputs_stamp`]) to tell whether it is older than the
    /// ground it draws. Where, so that a write deep inside one chunk does not
    /// date the meshes of its neighbours, which read only a few voxels into
    /// it. A chunk never written since has no entry.
    stamps: HashMap<[i32; 3], Vec<Written>>,
    /// The region being written now, not yet in `stamps`: a brush writes
    /// thousands of voxels of one chunk between two clock ticks, and they
    /// grow one box rather than looking the chunk up for each.
    open: Option<([i32; 3], Written)>,
    /// The write boxes since [`Self::take_fresh_writes`] last asked, for
    /// whoever keeps drawn meshes of this field: they re-mesh every chunk
    /// whose mesh reads one ([`Self::chunks_reading_writes`]). Kept apart
    /// from `changed`, which the physics' copy takes, and only once asked
    /// for ([`Self::track_writes`]); a copy of the field starts without.
    fresh: FreshWrites,
}

/// [`ChunkField::take_fresh_writes`]'s record. A clone starts off and
/// empty: a copy of the field (the physics', a frame's snapshot) is not
/// meshed for drawing, and would keep the record growing for nobody.
#[derive(Debug, Default)]
struct FreshWrites {
    on: bool,
    list: Vec<([i32; 3], Written)>,
}

impl Clone for FreshWrites {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// One box of a chunk's voxels, in its own voxel coordinates (inclusive),
/// written at one [`write_clock`].
#[derive(Clone, Copy, Debug, PartialEq)]
struct Written {
    at: u64,
    lo: [u8; 3],
    hi: [u8; 3],
}

impl Written {
    fn whole(at: u64) -> Self {
        Self { at, lo: [0; 3], hi: [CHUNK as u8 - 1; 3] }
    }

    /// How many voxels it covers.
    fn volume(&self) -> i64 {
        (0..3).map(|k| (self.hi[k] as i64 - self.lo[k] as i64 + 1).max(0)).product()
    }

    fn union(self, o: Written) -> Written {
        Written {
            at: self.at.max(o.at),
            lo: [self.lo[0].min(o.lo[0]), self.lo[1].min(o.lo[1]), self.lo[2].min(o.lo[2])],
            hi: [self.hi[0].max(o.hi[0]), self.hi[1].max(o.hi[1]), self.hi[2].max(o.hi[2])],
        }
    }

    /// Whether any of it lies in the global voxel box `lo..=hi`, for chunk `c`.
    fn meets(&self, c: [i32; 3], lo: [i32; 3], hi: [i32; 3]) -> bool {
        (0..3).all(|k| c[k] * CHUNK + self.lo[k] as i32 <= hi[k] && c[k] * CHUNK + self.hi[k] as i32 >= lo[k])
    }
}

/// Write boxes kept per chunk. Past this, two boxes written one after the
/// other merge into one box round both, dated by the newer. The two picked
/// are the pair that re-dates the fewest voxels: a run of bites down a shaft
/// merges along the shaft, not with an old write on the chunk's far side or
/// with the whole chunk made earlier. A merged box can only make a mesh read
/// older than it is, never newer, but one grown across the chunk dates
/// neighbours that never read a voxel either write changed.
const STAMPS_KEPT: usize = 32;

/// The clock chunk writes are stamped with ([`ChunkField::chunk_stamp`]).
/// Shared by every field in the process, so a chunk copied from one field
/// into another compares against a mesh gathered from either.
static WRITE_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The clock a write made now is stamped with.
pub fn write_clock() -> u64 {
    WRITE_CLOCK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Take the clock for a mesh being gathered now: every write after this
/// call is stamped later than the value returned, and every write before it
/// no later. A mesh made from the voxels as they are now is current while
/// no chunk it reads has a stamp above this.
pub fn mesh_clock() -> u64 {
    WRITE_CLOCK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A water surface over a field, in the field's own space: what a coarse mesh
/// keeps its submerged ground under ([`ChunkField::set_water_levels`]).
///
/// A coarse mesh simplifies the ground, and over a sea floor a few metres
/// down its vertices can come to rest above the water: dark triangles of
/// seabed standing out of the sea, seen from orbit. With a level declared, a
/// coarse cell whose full-resolution ground is all under the water keeps its
/// vertex under it too: dropped onto the ground straight below, or held
/// `margin` under the surface where there is none within reach. A cell
/// with any ground above the water is left alone, so a coast stays where the
/// full-detail mesh draws it, to within a coarse cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterLevel {
    pub surface: WaterSurface,
    /// Where this water is: within `.1` of the point `.0`. `None` is
    /// everywhere, a sea round a whole world; a lake names its own basin, so
    /// dry ground lower than the lake on the far side of the planet is not
    /// taken for its bed.
    pub within: Option<([f32; 3], f32)>,
    /// How far under the surface a vertex with no ground under it is held,
    /// and the least depth any vertex of a submerged cell is left at. Enough
    /// to stay out of the water's own waves and clear of depth fighting from
    /// a long way off.
    pub margin: f32,
    /// Draw every wholly submerged coarse cell flat, `margin` under the
    /// surface, whatever depth its ground lies at: a seabed with no relief
    /// from afar, for water drawn clear enough that the simplified floor
    /// shows through it.
    pub flatten: bool,
}

/// The shape of a [`WaterLevel`]'s surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WaterSurface {
    /// A sea or lake on a round world: `radius` from `centre`.
    Sphere { centre: [f32; 3], radius: f32 },
    /// Flat water: the plane `height` along the unit vector `up` from the
    /// field's origin.
    Plane { up: [f32; 3], height: f32 },
}

impl WaterLevel {
    /// A sea round the whole of a world centred on the field's origin.
    pub fn sea(radius: f32) -> Self {
        Self { surface: WaterSurface::Sphere { centre: [0.0; 3], radius }, within: None, margin: Self::MARGIN, flatten: false }
    }

    /// Flat water at `height` on the field's +Y.
    pub fn flat(height: f32) -> Self {
        Self { surface: WaterSurface::Plane { up: [0.0, 1.0, 0.0], height }, within: None, margin: Self::MARGIN, flatten: false }
    }

    /// The margin a level has when nothing sets one, in field units.
    pub const MARGIN: f32 = 0.25;

    /// How far `p` stands above the surface, negative under it.
    #[inline]
    pub fn above(&self, p: Vec3) -> f32 {
        match self.surface {
            WaterSurface::Sphere { centre, radius } => (p - Vec3::from(centre)).length() - radius,
            WaterSurface::Plane { up, height } => p.dot(Vec3::from(up)) - height,
        }
    }

    /// Straight up out of the water at `p`.
    #[inline]
    pub fn up(&self, p: Vec3) -> Vec3 {
        match self.surface {
            WaterSurface::Sphere { centre, .. } => (p - Vec3::from(centre)).try_normalize().unwrap_or(Vec3::Y),
            WaterSurface::Plane { up, .. } => Vec3::from(up),
        }
    }

    /// Is `p` where this water is?
    #[inline]
    pub fn covers(&self, p: Vec3) -> bool {
        self.within.is_none_or(|(at, reach)| (p - Vec3::from(at)).length_squared() <= reach * reach)
    }
}

/// What makes a field's pending chunks: see [`ChunkField::generate_deferring`].
pub trait PendingSource: Send + Sync {
    /// The chunk at `c`, as the generator that deferred it would have made it.
    fn generate(&self, c: [i32; 3]) -> Generated;
    /// What each relief layer adds to the ground's height in the direction
    /// of `p` (field-local), for a source that generates a planet.
    fn relief_layers(&self, p: Vec3) -> Option<crate::relief::ReliefLayers> {
        let _ = p;
        None
    }
}

/// One chunk [`ChunkField::evict`] put away: what it was and what stands in
/// for it, for the field's copies to follow ([`ChunkField::apply_evictions`]).
#[derive(Clone)]
pub struct Eviction {
    c: [i32; 3],
    old: Chunk,
    new: Chunk,
}

impl Eviction {
    /// The chunk put away.
    pub fn coord(&self) -> [i32; 3] {
        self.c
    }
}

/// A chunk a [`PendingSource`] made, ready for [`ChunkField::adopt_generated`].
pub struct Generated(Option<Chunk>);

/// A field's pending source, shareable with a worker thread.
#[derive(Clone)]
struct Source(std::sync::Arc<dyn PendingSource>);

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PendingSource")
    }
}

/// A [`VoxelSource`] that makes chunks on demand, with the frame of the fill
/// that deferred them.
struct Deferred<S> {
    src: std::sync::Arc<S>,
    ilo: [i32; 3],
    ihi: [i32; 3],
    voxel: f32,
    band: f32,
    base: [u8; 4],
    /// Did the fill leave the chunks `src` defers for later?
    defer: bool,
}

/// Voxels around a chunk its exact remaking samples: a voxel's value after
/// the fill's six sweeps depends on nothing further away than six.
const EXACT_APRON: i32 = 7;

impl<S: VoxelSource + Send + Sync + 'static> PendingSource for Deferred<S> {
    /// A chunk the fill deferred, made on its own (below). Any other chunk,
    /// made exactly as the fill made it ([`Self::exact`]): an evicted chunk
    /// comes back as it went.
    fn generate(&self, c: [i32; 3]) -> Generated {
        if self.deferred(c) {
            return self.alone(c);
        }
        self.exact(c)
    }

    fn relief_layers(&self, p: Vec3) -> Option<crate::relief::ReliefLayers> {
        self.src.relief_layers(p)
    }
}

impl<S: VoxelSource + Send + Sync + 'static> Deferred<S> {
    /// Did the fill defer chunk `c`?
    fn deferred(&self, c: [i32; 3]) -> bool {
        let at = |i: [i32; 3]| Vec3::new(i[0] as f32, i[1] as f32, i[2] as f32) * self.voxel;
        let (s, e) = ([c[0] * CHUNK, c[1] * CHUNK, c[2] * CHUNK], [c[0] * CHUNK + CHUNK - 1, c[1] * CHUNK + CHUNK - 1, c[2] * CHUNK + CHUNK - 1]);
        self.defer && self.src.defer(at(s), at(e), self.band)
    }

    /// Chunk `c` exactly as the fill made it, without making its neighbours.
    ///
    /// The fill samples every chunk, then evens the whole field out with six
    /// sweeps in which each voxel reads only the six beside it as they were
    /// before the sweep. After six, a voxel's value depends on nothing further
    /// than six voxels from it. So the chunk and a seven-voxel apron are
    /// sampled as the fill sampled them (deferred neighbours as the solid
    /// stand-in the fill held for them, nothing past the fill's box), the same
    /// six sweeps run over that, and the chunk's own voxels come out as the
    /// fill's, bit for bit. The apron's outer layers come out wrong, and are
    /// thrown away.
    fn exact(&self, c: [i32; 3]) -> Generated {
        let band = self.band;
        let h = self.voxel;
        let Some(chunk) = gen_chunk(c, self.ilo, self.ihi, self.voxel, band, self.base, &*self.src) else {
            return Generated(None);
        };
        let Chunk::Data(data) = chunk else { return Generated(Some(chunk)) };
        let a = EXACT_APRON;
        let dim = (CHUNK + 2 * a) as usize;
        let lo = [c[0] * CHUNK - a, c[1] * CHUNK - a, c[2] * CHUNK - a];
        let mut d = vec![band; dim * dim * dim];
        let idx = |x: usize, y: usize, z: usize| (z * dim + y) * dim + x;
        let at = |i: [i32; 3]| Vec3::new(i[0] as f32, i[1] as f32, i[2] as f32) * self.voxel;
        let mut scratch = S::Scratch::default();
        // The fill's raw samples over the box, a classified block at a time.
        for nz in -1..=1 {
            for ny in -1..=1 {
                for nx in -1..=1 {
                    let nc = [c[0] + nx, c[1] + ny, c[2] + nz];
                    // The part of the box in this neighbour, in global voxels.
                    let s = [0, 1, 2].map(|k| (nc[k] * CHUNK).max(lo[k]).max(self.ilo[k]));
                    let e = [0, 1, 2].map(|k| (nc[k] * CHUNK + CHUNK - 1).min(lo[k] + dim as i32 - 1).min(self.ihi[k]));
                    if (0..3).any(|k| s[k] > e[k]) {
                        continue;
                    }
                    if nc == c {
                        for z in s[2]..=e[2] {
                            for y in s[1]..=e[1] {
                                for x in s[0]..=e[0] {
                                    d[idx((x - lo[0]) as usize, (y - lo[1]) as usize, (z - lo[2]) as usize)] = data.dist(local_of([x, y, z]));
                                }
                            }
                        }
                        continue;
                    }
                    if self.deferred(nc) {
                        for z in s[2]..=e[2] {
                            for y in s[1]..=e[1] {
                                for x in s[0]..=e[0] {
                                    d[idx((x - lo[0]) as usize, (y - lo[1]) as usize, (z - lo[2]) as usize)] = -band;
                                }
                            }
                        }
                        continue;
                    }
                    // Classified in blocks, as the fill does: a block it can
                    // place is the value it places, and the rest is sampled.
                    let mut bz = s[2];
                    while bz <= e[2] {
                        let ez = (bz.div_euclid(BLOCK) * BLOCK + BLOCK - 1).min(e[2]);
                        let mut by = s[1];
                        while by <= e[1] {
                            let ey = (by.div_euclid(BLOCK) * BLOCK + BLOCK - 1).min(e[1]);
                            let mut bx = s[0];
                            while bx <= e[0] {
                                let ex = (bx.div_euclid(BLOCK) * BLOCK + BLOCK - 1).min(e[0]);
                                let class = self.src.classify(at([bx, by, bz]), at([ex, ey, ez]), band);
                                for z in bz..=ez {
                                    for y in by..=ey {
                                        for x in bx..=ex {
                                            let v = match class {
                                                BlockClass::Air => band,
                                                BlockClass::Solid => -band,
                                                BlockClass::Mixed => self
                                                    .src
                                                    .sample(at([x, y, z]), band, &mut scratch)
                                                    .map_or(band, |(v, _)| v.clamp(-band, band)),
                                            };
                                            d[idx((x - lo[0]) as usize, (y - lo[1]) as usize, (z - lo[2]) as usize)] = v;
                                        }
                                    }
                                }
                                bx = ex + 1;
                            }
                            by = ey + 1;
                        }
                        bz = ez + 1;
                    }
                }
            }
        }
        // The fill's six sweeps, as `renormalize` runs them.
        for _ in 0..6 {
            let mut writes: Vec<(usize, f32)> = Vec::new();
            for z in 0..dim {
                for y in 0..dim {
                    for x in 0..dim {
                        let i = idx(x, y, z);
                        let cur = d[i];
                        if cur.abs() >= band {
                            continue;
                        }
                        let (mut lo_b, mut hi_b) = (f32::NEG_INFINITY, f32::INFINITY);
                        let mut nb = |n: f32| {
                            if n.abs() < band {
                                lo_b = lo_b.max(n - h);
                                hi_b = hi_b.min(n + h);
                            }
                        };
                        if x > 0 {
                            nb(d[i - 1]);
                        }
                        if x + 1 < dim {
                            nb(d[i + 1]);
                        }
                        if y > 0 {
                            nb(d[i - dim]);
                        }
                        if y + 1 < dim {
                            nb(d[i + dim]);
                        }
                        if z > 0 {
                            nb(d[i - dim * dim]);
                        }
                        if z + 1 < dim {
                            nb(d[i + dim * dim]);
                        }
                        if !lo_b.is_finite() || !hi_b.is_finite() {
                            continue;
                        }
                        let next = if lo_b > hi_b { 0.5 * (lo_b + hi_b) } else { cur.clamp(lo_b, hi_b) };
                        if (next - cur).abs() > 1e-6 {
                            writes.push((i, next));
                        }
                    }
                }
            }
            if writes.is_empty() {
                break;
            }
            for (i, v) in writes {
                d[i] = v.clamp(-band, band);
            }
        }
        let mut out = (*data).clone();
        for z in 0..CHUNK {
            for y in 0..CHUNK {
                for x in 0..CHUNK {
                    let li = ((z * CHUNK + y) * CHUNK + x) as usize;
                    out.set_dist(li, d[idx((x + a) as usize, (y + a) as usize, (z + a) as usize)]);
                }
            }
        }
        // As `compact` leaves it.
        match out.uniform_dist() {
            Some(v) if v.abs() >= band - 1e-6 => Generated(Some(Chunk::Uniform(v))),
            _ => {
                out.shrink();
                Generated(Some(Chunk::Data(std::sync::Arc::new(out))))
            }
        }
    }

    /// The chunk, evened out on its own, as if nothing were around it: so what
    /// comes back depends on where it is and nothing else, and a chunk made
    /// before its neighbours is the same as one made after them. Two players
    /// whose games made a planet's caves in different orders have the same
    /// caves.
    fn alone(&self, c: [i32; 3]) -> Generated {
        let Some(chunk) = gen_chunk(c, self.ilo, self.ihi, self.voxel, self.band, self.base, &*self.src) else {
            return Generated(None);
        };
        let mut alone = ChunkField::new(self.voxel);
        alone.base_color = self.base;
        alone.chunks.insert(c, chunk);
        alone.renormalize(&[c]);
        alone.compact(&[c]);
        Generated(alone.chunks.remove(&c))
    }
}

impl Default for ChunkField {
    /// An empty unit-voxel field — a valid placeholder before a real field is derived.
    fn default() -> Self {
        Self::new(1.0)
    }
}

/// Version of the `.cfield` `FINE` section. A reader skips a section of a
/// version it does not know, and the field reads with its voxels' slots.
const FINE_VERSION: u16 = 1;

/// In-progress incremental `.cfield` serialization — see [`ChunkField::begin_save`].
/// Holds the chunk worklist and the growing blob; the field it came from does the
/// encoding ([`ChunkField::save_step`]), a budget of chunks per call.
pub struct FieldSaver {
    /// Writing only the edited chunks; one edited down to air is written too,
    /// or the generator's rock would come back on load.
    delta: bool,
    spec: Option<String>,
    coords: Vec<[i32; 3]>,
    at: usize,
    written: u32,
    count_pos: usize,
    buf: Vec<u8>,
    pending: Vec<[i32; 3]>,
    /// The fine paint's pages, at `fine_factor`, of the chunks written so
    /// far: the `FINE` section [`Self::finish`] puts after everything else.
    fine_factor: u8,
    fine: Vec<u8>,
    fine_chunks: u32,
}

impl FieldSaver {
    /// Chunks still waiting to encode.
    pub fn remaining(&self) -> usize {
        self.coords.len() - self.at
    }

    /// Total chunks in the worklist (progress display: `1 - remaining/total`).
    pub fn total(&self) -> usize {
        self.coords.len()
    }

    /// Take the finished blob (call once [`ChunkField::save_step`] returns `true`).
    pub fn finish(mut self) -> Vec<u8> {
        self.buf[self.count_pos..self.count_pos + 4]
            .copy_from_slice(&self.written.to_le_bytes());
        // The recipe a file of edits is laid back over. Only such a file has
        // one, and only a reader that knows version 2 reads such a file.
        if let Some(spec) = &self.spec {
            self.buf.extend_from_slice(b"SPEC");
            self.buf.extend_from_slice(&(spec.len() as u32).to_le_bytes());
            self.buf.extend_from_slice(spec.as_bytes());
        }
        // Which of the solid chunks are not generated yet, after the chunks: a
        // reader that does not know the section stops before it and reads them
        // as the rock they stand in for.
        if !self.pending.is_empty() {
            self.buf.extend_from_slice(b"PEND");
            self.buf.extend_from_slice(&(self.pending.len() as u32).to_le_bytes());
            for c in &self.pending {
                for k in c {
                    self.buf.extend_from_slice(&k.to_le_bytes());
                }
            }
        }
        // The fine paint, last of all, where a reader that does not know it
        // has stopped already and reads the voxels' slots alone.
        if self.fine_chunks > 0 {
            self.buf.extend_from_slice(b"FINE");
            self.buf.extend_from_slice(&FINE_VERSION.to_le_bytes());
            self.buf.push(self.fine_factor);
            self.buf.push(0);
            self.buf.extend_from_slice(&self.fine_chunks.to_le_bytes());
            self.buf.extend_from_slice(&self.fine);
        }
        self.buf
    }
}

impl ChunkField {
    /// An empty field of open air. `voxel` is the cubic voxel edge in world units — the
    /// one density knob (the dense grid's "detail" was a cell *count* that silently
    /// meant nothing as terrain grew; this is a real density).
    pub fn new(voxel: f32) -> Self {
        Self {
            chunks: HashMap::new(),
            voxel: voxel.max(1e-3),
            slot_edge_reach: 0,
            mesh_refine: 0,
            water_levels: Vec::new(),
            fine_paint: 0,
            fine_factor: 0,
            fine_dirty: HashMap::new(),
            base_color: [128, 128, 128, 255],
            changed: None,
            pending: std::collections::HashSet::new(),
            source: None,
            generated: false,
            edited: std::collections::HashSet::new(),
            quiet: false,
            delta: false,
            spec: None,
            converted: false,
            stamps: HashMap::new(),
            open: None,
            fresh: FreshWrites::default(),
        }
    }

    /// Note that voxel `i` changed now. Writes the generator makes
    /// (`quiet`) are the field as it was made, and note nothing.
    #[inline]
    fn stamp_voxel(&mut self, i: [i32; 3]) {
        if self.quiet {
            return;
        }
        let (c, l) = (chunk_of(i), local_of3(i));
        let now = write_clock();
        match &mut self.open {
            Some((oc, w)) if *oc == c && w.at == now => *w = w.union(Written { at: now, lo: l, hi: l }),
            _ => {
                self.flush_stamp();
                self.open = Some((c, Written { at: now, lo: l, hi: l }));
            }
        }
    }

    /// Put the region being written into `stamps`.
    fn flush_stamp(&mut self) {
        let Some((c, w)) = self.open.take() else { return };
        self.push_written(c, w);
    }

    /// Note the voxels of the global box `lo..=hi` changed now.
    fn stamp_box(&mut self, lo: [i32; 3], hi: [i32; 3]) {
        self.flush_stamp();
        let now = write_clock();
        let (c0, c1) = (chunk_of(lo), chunk_of(hi));
        for z in c0[2]..=c1[2] {
            for y in c0[1]..=c1[1] {
                for x in c0[0]..=c1[0] {
                    let c = [x, y, z];
                    let l = |k: usize, v: i32| (v - c[k] * CHUNK).clamp(0, CHUNK - 1) as u8;
                    let w = Written { at: now, lo: [l(0, lo[0]), l(1, lo[1]), l(2, lo[2])], hi: [l(0, hi[0]), l(1, hi[1]), l(2, hi[2])] };
                    self.push_written(c, w);
                }
            }
        }
    }

    fn push_written(&mut self, c: [i32; 3], w: Written) {
        let list = self.stamps.entry(c).or_default();
        // What the chunk now says was written at `w.at`: one box round
        // everything written at that time, which can reach further than the
        // writes did (the corners of a round bite's box).
        let kept = match list.last_mut() {
            Some(last) if last.at == w.at => {
                *last = last.union(w);
                *last
            }
            _ => {
                list.push(w);
                w
            }
        };
        let mut redated = None;
        if list.len() > STAMPS_KEPT {
            // The merged box takes the newer write's time, so every voxel of
            // it outside the newer box reads newer than it was written: the
            // pair that re-dates the fewest voxels merges.
            let k = (0..list.len() - 1).min_by_key(|&k| list[k].union(list[k + 1]).volume() - list[k + 1].volume()).unwrap_or(0);
            let merged = list[k].union(list[k + 1]);
            redated = (merged != list[k + 1]).then_some(merged);
            list.splice(k..k + 2, [merged]);
        }
        // The record holds every box the stamps date, so a mesh older than
        // its stamps is always one that was asked for again.
        self.note_fresh(c, kept);
        if let Some(m) = redated {
            self.note_fresh(c, m);
        }
    }

    /// Note that every voxel of chunk `c` changed now.
    fn stamp_chunk(&mut self, c: [i32; 3]) {
        self.flush_stamp();
        // Newer and wider than anything kept for it: nothing else says more.
        self.note_fresh(c, Written::whole(write_clock()));
        self.stamps.insert(c, vec![Written::whole(write_clock())]);
    }

    fn note_fresh(&mut self, c: [i32; 3], w: Written) {
        if !self.fresh.on {
            return;
        }
        match self.fresh.list.last_mut() {
            Some((lc, last)) if *lc == c => *last = last.union(w),
            _ => self.fresh.list.push((c, w)),
        }
    }

    /// Keep (or stop keeping) the record [`Self::take_fresh_writes`] hands
    /// over. Off on a new field and on every copy.
    pub fn track_writes(&mut self, on: bool) {
        self.fresh.on = on;
        if !on {
            self.fresh.list.clear();
        }
    }

    /// The boxes of voxels written since the last call, each as the chunk
    /// written and the box in global voxel indices (inclusive), and start a
    /// new record. Writes the generator makes are not in it, nor anything
    /// written while [`Self::track_writes`] was off.
    pub fn take_fresh_writes(&mut self) -> Vec<([i32; 3], [i32; 3], [i32; 3])> {
        self.flush_stamp();
        std::mem::take(&mut self.fresh.list)
            .into_iter()
            .map(|(c, w)| {
                let at = |k: usize, v: u8| c[k] * CHUNK + v as i32;
                (c, [at(0, w.lo[0]), at(1, w.lo[1]), at(2, w.lo[2])], [at(0, w.hi[0]), at(1, w.hi[1]), at(2, w.hi[2])])
            })
            .collect()
    }

    /// The chunks to mesh again after `writes` ([`Self::take_fresh_writes`]):
    /// every chunk meshed at a stride (`stride_of`, `None` for one not
    /// meshed) whose mesh at that stride reads a voxel written
    /// ([`crate::mesh_depends`] past its faces, so a coarse chunk reaches
    /// further), and every chunk written that holds ground to mesh. A write
    /// deep inside one chunk reaches none of its neighbours.
    pub fn chunks_reading_writes(&self, writes: &[([i32; 3], [i32; 3], [i32; 3])], stride_of: impl Fn([i32; 3]) -> Option<i32>) -> Vec<[i32; 3]> {
        // Every stride's reach is within one chunk of its faces, so the
        // ring round the chunk written holds every chunk that can read it.
        debug_assert!(crate::mesh_depends(8) < CHUNK);
        let mut out = Vec::new();
        for &(c, lo, hi) in writes {
            for d in 0..27 {
                let n = [c[0] + d % 3 - 1, c[1] + d / 3 % 3 - 1, c[2] + d / 9 - 1];
                let reads = match stride_of(n) {
                    Some(stride) => {
                        let m = crate::mesh_depends(stride);
                        (0..3).all(|k| lo[k] - m < n[k] * CHUNK + CHUNK && hi[k] + m >= n[k] * CHUNK)
                    }
                    None => n == c && self.has_data(n),
                };
                if reads {
                    out.push(n);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Every write box kept for chunk `c`, the one being written included.
    fn stamps_of(&self, c: [i32; 3]) -> impl Iterator<Item = Written> + '_ {
        let open = self.open.filter(|(oc, _)| *oc == c).map(|(_, w)| w);
        self.stamps.get(&c).into_iter().flatten().copied().chain(open)
    }

    /// The [`write_clock`] when a voxel of chunk `c` last changed, 0 when
    /// none has since the field was made or read.
    pub fn chunk_stamp(&self, c: [i32; 3]) -> u64 {
        self.stamps_of(c).map(|w| w.at).max().unwrap_or(0)
    }

    /// When a voxel that can change a mesh of chunk `c` at `stride` last
    /// changed: the newest write among the voxels [`crate::mesh_depends`]
    /// past its faces.
    /// A mesh gathered at a [`mesh_clock`] below this is older than the
    /// ground it draws. Costs a lookup per chunk it reads into (27 at full
    /// detail).
    pub fn mesh_inputs_stamp(&self, c: [i32; 3], stride: i32) -> u64 {
        if self.stamps.is_empty() && self.open.is_none() {
            return 0;
        }
        let m = crate::mesh_depends(stride);
        let lo = [c[0] * CHUNK - m, c[1] * CHUNK - m, c[2] * CHUNK - m];
        let hi = [c[0] * CHUNK + CHUNK - 1 + m, c[1] * CHUNK + CHUNK - 1 + m, c[2] * CHUNK + CHUNK - 1 + m];
        let (clo, chi) = (chunk_of(lo), chunk_of(hi));
        let mut newest = 0;
        for z in clo[2]..=chi[2] {
            for y in clo[1]..=chi[1] {
                for x in clo[0]..=chi[0] {
                    let n = [x, y, z];
                    for w in self.stamps_of(n) {
                        if w.meets(n, lo, hi) {
                            newest = newest.max(w.at);
                        }
                    }
                }
            }
        }
        newest
    }

    pub fn voxel(&self) -> f32 {
        self.voxel
    }

    /// How far, in voxels (at most 3), each mesh vertex looks for ground of
    /// another material, so a renderer can blend the two over a width in
    /// metres rather than one triangle. 0, the default, bakes nothing and the
    /// meshes are what they always were. Changing it does not re-mesh: the
    /// caller does, when it changes.
    ///
    /// Three is as far as stays inside what a chunk gathers and what an edit
    /// re-meshes ([`crate::mesher::mesh_depends`]): a vertex sits up to a
    /// voxel past its chunk and weighs each voxel it finds with that voxel's
    /// neighbours, so a fourth would read voxels the chunk next door does
    /// not, and the two would bake the border's edge differently.
    pub fn set_slot_edge_reach(&mut self, voxels: u8) {
        self.slot_edge_reach = voxels.min(3);
    }

    /// How many times (at most 4) curved ground in a chunk meshed at full
    /// detail is subdivided, each new vertex settled onto the field's
    /// surface, where it was edited (see [`crate::mesher`]'s
    /// `refine_surface`): 0, the default, meshes one vertex a cell, and a hole
    /// dug a few voxels across is a polygon of straight segments a voxel long.
    /// Each level halves the pieces where the ground still curves; flat
    /// ground is never split. Changing it does not re-mesh: the caller does,
    /// when it changes.
    pub fn set_mesh_refine(&mut self, levels: u8) {
        self.mesh_refine = levels.min(4);
    }

    pub fn mesh_refine(&self) -> u8 {
        self.mesh_refine
    }

    /// The water this ground lies under, for the meshes drawn from afar
    /// (stride 2 and coarser): see [`WaterLevel`]. Empty, the default, meshes
    /// exactly as before. Full-detail meshes never read it. Changing it does
    /// not re-mesh: the caller does, when it changes.
    pub fn set_water_levels(&mut self, levels: Vec<WaterLevel>) {
        self.water_levels = levels;
    }

    pub fn water_levels(&self) -> &[WaterLevel] {
        &self.water_levels
    }

    /// Paint texture slots finer than a voxel: `factor` sub-voxels a voxel
    /// per axis, 2 or 4 (anything else from 1 up is the nearer of them), or
    /// 0, the default, for voxels only, as ever.
    ///
    /// On, a texture brush ([`Self::paint_texture`]) also paints the
    /// sub-voxels of its ball, into pages kept only for the 8³ blocks it
    /// painted finer than their voxels can say, and [`Self::slot_at`] reads
    /// them. A dab smaller than half a voxel then paints the pages alone.
    /// Off again, the pages are kept (and saved) but not read, and a brush
    /// keeps the ones there are in step with what it paints. A new factor
    /// resamples every page to it, nearest: going coarser loses what was
    /// finer, and going back does not bring it back.
    pub fn set_fine_paint(&mut self, factor: u8) {
        let factor = match factor {
            0 => 0,
            1..=2 => 2,
            _ => 4,
        };
        self.fine_paint = factor;
        if factor == 0 || factor == self.fine_factor {
            return;
        }
        if self.fine_factor != 0 {
            let mut dirty = Vec::new();
            for (c, ch) in self.chunks.iter_mut() {
                if let Chunk::Data(d) = ch
                    && d.fine_factor() != 0
                {
                    let d = std::sync::Arc::make_mut(d);
                    d.resample_fine(factor);
                    dirty.push((*c, d.fine_mask()));
                }
            }
            for (c, m) in dirty {
                self.note_fine(c, m);
            }
        }
        self.fine_factor = factor;
    }

    /// Sub-voxels per voxel a texture brush paints at; 0 when off.
    pub fn fine_paint(&self) -> u8 {
        self.fine_paint
    }

    /// Sub-voxels per voxel of the fine pages the field holds, whether or
    /// not the fine paint is on; 0 when it has never had any.
    pub fn fine_factor(&self) -> u8 {
        self.fine_factor
    }

    /// Every block whose fine paint changed since the last call, as
    /// (chunk, block within it, 0..64, x fastest in 4×4×4), and start again.
    /// A block listed may have lost its page.
    pub fn take_fine_dirty(&mut self) -> Vec<([i32; 3], u8)> {
        let mut out: Vec<([i32; 3], u8)> = self
            .fine_dirty
            .drain()
            .flat_map(|(c, m)| (0..64u8).filter(move |b| m >> b & 1 == 1).map(move |b| (c, b)))
            .collect();
        out.sort_unstable();
        out
    }

    /// Every block that holds a fine page, as (chunk, block), in order: what
    /// a renderer sends when it takes the field whole.
    pub fn fine_blocks(&self) -> Vec<([i32; 3], u8)> {
        let mut out: Vec<([i32; 3], u8)> = self
            .chunks
            .iter()
            .filter_map(|(c, ch)| match ch {
                Chunk::Data(d) => Some((*c, d.fine_mask())),
                _ => None,
            })
            .flat_map(|(c, m)| (0..64u8).filter(move |b| m >> b & 1 == 1).map(move |b| (c, b)))
            .collect();
        out.sort_unstable();
        out
    }

    /// Block `block` of chunk `c`'s fine page as a renderer draws it over
    /// the voxels: each sub-voxel's slot where it differs from its voxel's
    /// (the one its page was filled from), and 255 where it does not, so
    /// the voxels' own blending draws it. 255 is never a slot.
    ///
    /// Drawn whole, a page blended in the slots of the voxels a sub-voxel
    /// above or below the ground (air, or the subsoil just under it) where
    /// the voxels draw only the ground's own.
    pub fn fine_overlay(&self, c: [i32; 3], block: u8) -> Option<Vec<u8>> {
        let Some(Chunk::Data(d)) = self.chunks.get(&c) else { return None };
        let page = d.fine_page(block as usize)?;
        let f = self.fine_factor;
        let n = 8 * f as usize;
        let b = block as usize;
        let origin = [(b % 4) * n, (b / 4 % 4) * n, (b / 16) * n];
        let mut out = page.to_vec();
        for z in 0..n {
            for y in 0..n {
                for x in 0..n {
                    let sub = [origin[0] + x, origin[1] + y, origin[2] + z];
                    let i = (z * n + y) * n + x;
                    if d.color(crate::chunk_data::ChunkData::fine_nearest_li(sub, f))[3] == out[i] {
                        out[i] = 255;
                    }
                }
            }
        }
        Some(out)
    }

    /// The fine page of block `block` of chunk `c` at full detail, if it has
    /// one: `(8·factor)³` slots, x fastest. Factor as [`Self::fine_factor`].
    pub fn fine_page(&self, c: [i32; 3], block: u8) -> Option<&[u8]> {
        match self.chunks.get(&c) {
            Some(Chunk::Data(d)) => d.fine_page(block as usize),
            _ => None,
        }
    }

    #[inline]
    fn note_fine(&mut self, c: [i32; 3], mask: u64) {
        if mask != 0 {
            *self.fine_dirty.entry(c).or_insert(0) |= mask;
        }
    }

    /// A chunk changed hands whole (undo, a copy): every block holding a
    /// page on either side changed, unless the two are the same chunk.
    fn note_fine_swap(&mut self, c: [i32; 3], old: Option<&Chunk>, new: Option<&Chunk>) {
        let mask = |ch: Option<&Chunk>| match ch {
            Some(Chunk::Data(d)) => d.fine_mask(),
            _ => 0,
        };
        if let (Some(Chunk::Data(a)), Some(Chunk::Data(b))) = (old, new)
            && std::sync::Arc::ptr_eq(a, b)
        {
            return;
        }
        let m = mask(old) | mask(new);
        self.note_fine(c, m);
    }

    /// The fine slot sub-voxel `sub` (chunk-local) of chunk `c` reads.
    fn fine_read(&self, c: [i32; 3], sub: [usize; 3], factor: u8) -> u8 {
        match self.chunks.get(&c) {
            Some(Chunk::Data(d)) => d.fine_read(sub, factor),
            Some(Chunk::Lattice(l)) => l.color(ChunkData::fine_nearest_li(sub, factor))[3],
            _ => self.base_color[3],
        }
    }

    pub fn slot_edge_reach(&self) -> u8 {
        self.slot_edge_reach
    }

    /// The narrow-band half-width in world units. Stored distances saturate here.
    pub fn band(&self) -> f32 {
        BAND_VOXELS * self.voxel
    }

    pub fn set_base_color(&mut self, c: [f32; 3]) {
        self.base_color = [
            (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            255,
        ];
    }

    /// Number of chunks holding real voxel data (Uniform sentinels are free).
    pub fn data_chunks(&self) -> usize {
        self.chunks.values().filter(|c| matches!(c, Chunk::Data(_) | Chunk::Lattice(_))).count()
    }

    /// Resident bytes of voxel data — what the 192 MB dense field is measured against.
    /// Bytes the fine paint's pages hold ([`Self::set_fine_paint`]), as
    /// cheap as [`Self::memory_bytes`]: one pass over the chunks.
    pub fn fine_bytes(&self) -> usize {
        self.chunks
            .values()
            .map(|c| match c {
                Chunk::Data(d) => d.fine_bytes(),
                _ => 0,
            })
            .sum()
    }

    pub fn memory_bytes(&self) -> usize {
        self.chunks
            .values()
            .map(|c| match c {
                Chunk::Data(d) => d.heap_bytes(),
                Chunk::Lattice(l) => l.heap_bytes(),
                Chunk::Uniform(_) => 0,
            })
            .sum()
    }

    /// What this field holds in memory, by kind (see [`FieldMemory`]). Chunks
    /// already in `seen` (by where their data lives) are not counted again,
    /// and those counted here are added to it: the play snapshot of a field
    /// and the physics sim's copy share their chunks with it until one of
    /// them writes, so counting each copy alone counts the same voxels three
    /// times.
    pub fn memory(&self, seen: &mut std::collections::HashSet<usize>) -> FieldMemory {
        let mut m = FieldMemory::default();
        for c in self.chunks.values() {
            match c {
                Chunk::Data(d) => {
                    m.data_chunks += 1;
                    if seen.insert(std::sync::Arc::as_ptr(d) as usize) {
                        let fine = d.fine_bytes();
                        m.data += d.heap_bytes() - fine;
                        m.fine += fine;
                    }
                }
                Chunk::Lattice(l) => {
                    m.stand_in_chunks += 1;
                    if seen.insert(std::sync::Arc::as_ptr(l) as usize) {
                        m.stand_ins += l.heap_bytes();
                    }
                }
                Chunk::Uniform(_) => {}
            }
        }
        // The tables themselves: a slot per entry each, plus a control byte.
        let key = std::mem::size_of::<[i32; 3]>();
        m.tables = self.chunks.capacity() * (key + std::mem::size_of::<Chunk>() + 1)
            + (self.pending.capacity() + self.edited.capacity()) * (key + 1)
            + self.fine_dirty.capacity() * (key + 8 + 1)
            + self.stamps.capacity() * (key + std::mem::size_of::<Vec<Written>>() + 1)
            + self.stamps.values().map(|v| v.capacity() * std::mem::size_of::<Written>()).sum::<usize>();
        m
    }

    /// Was this field generated, so that its unedited chunks are the generator's?
    pub fn is_generated(&self) -> bool {
        self.generated
    }

    /// Has chunk `c` been written since the field was generated? Always true
    /// of every chunk of a field that was not.
    pub fn is_edited(&self, c: [i32; 3]) -> bool {
        !self.generated || self.edited.contains(&c)
    }

    /// How many chunks have been written since the field was generated.
    pub fn edited_count(&self) -> usize {
        self.edited.len()
    }

    /// Record what this field was generated from. A generated field with a
    /// recipe saves only its edits and the recipe ([`Self::begin_save`]).
    pub fn set_spec(&mut self, spec: String) {
        self.spec = Some(spec);
    }

    /// Did this field find its edits in a whole-field save
    /// ([`Self::adopt_generation`])? Its file is then worth writing again
    /// even with nothing new dug: the edits alone replace the whole field.
    pub fn was_converted(&self) -> bool {
        self.converted
    }

    /// Forget the recipe: the field saves whole again.
    pub fn clear_spec(&mut self) {
        self.spec = None;
    }

    /// What this field was generated from, if its maker said.
    pub fn spec(&self) -> Option<&str> {
        self.spec.as_deref()
    }

    /// Was this read from a file holding only the edits? Such a field is laid
    /// over a fresh generation from its [`Self::spec`] with [`Self::lay_over`]
    /// before it is used.
    pub fn is_delta(&self) -> bool {
        self.delta
    }

    /// Lay these edits over `base`, the field generated from their spec: the
    /// edited chunks replace the generator's, and every other chunk stays the
    /// generator's. The result saves as edits again.
    pub fn lay_over(self, mut base: ChunkField) -> ChunkField {
        let band = base.band();
        for (c, ch) in self.chunks {
            base.pending.remove(&c);
            match ch {
                Chunk::Uniform(v) if v >= band - 1e-6 => {
                    base.chunks.remove(&c);
                }
                ch => {
                    base.chunks.insert(c, ch);
                }
            }
        }
        base.edited = self.edited;
        base.generated = true;
        base.spec = self.spec;
        base.changed = None;
        if self.fine_factor != 0 {
            base.fine_factor = self.fine_factor;
        }
        base
    }

    /// Find which chunks of this field, read from a whole-field save, differ
    /// from `base`, the field its spec generates, and take the generator's
    /// chunk for every one that does not: it is the same ground, held exactly
    /// rather than as the file rounded it. From then on the field saves only
    /// its edits. A save from before edits were tracked holds no record of
    /// them, so this is how one becomes small.
    pub fn adopt_generation(&mut self, base: &ChunkField) {
        let band = self.band();
        let q = |v: f32| ((v / band) * 127.0).round().clamp(-127.0, 127.0) as i8;
        let dist = |ch: Option<&Chunk>, li: usize| match ch {
            None => band,
            Some(Chunk::Uniform(v)) => *v,
            Some(Chunk::Data(d)) => d.dist(li),
            Some(Chunk::Lattice(l)) => l.dist(li),
        };
        let color = |ch: Option<&Chunk>, li: usize, base_color: [u8; 4]| match ch {
            Some(Chunk::Data(d)) => d.color(li),
            Some(Chunk::Lattice(l)) => l.color(li),
            _ => base_color,
        };
        let mut coords: Vec<[i32; 3]> = self.chunks.keys().chain(base.chunks.keys()).copied().collect();
        coords.sort_unstable();
        coords.dedup();
        let source = base.pending_source();
        // On every core: a big planet is thousands of chunks of 32,768 voxels.
        let differs = par_map(coords.len(), |k| {
            let c = coords[k];
            // Never made in this field: the generator's, whatever it is.
            if self.pending.contains(&c) {
                return false;
            }
            // Made since by a dig or a visit: compare with what the generator
            // makes of it now.
            let made;
            let theirs = if base.pending.contains(&c) {
                match &source {
                    Some(src) => {
                        made = src.generate(c).0;
                        made.as_ref()
                    }
                    None => return true,
                }
            } else {
                base.chunks.get(&c)
            };
            let ours = self.chunks.get(&c);
            // Fine paint is no generator's.
            if matches!(ours, Some(Chunk::Data(d)) if d.fine_mask() != 0) {
                return true;
            }
            !(0..CHUNK_VOXELS).all(|li| {
                q(dist(ours, li)) == q(dist(theirs, li))
                    && (dist(ours, li) >= band - 1e-6 || color(ours, li, self.base_color) == color(theirs, li, base.base_color))
            })
        });
        let edited: std::collections::HashSet<[i32; 3]> =
            coords.iter().zip(differs).filter(|(_, d)| *d).map(|(c, _)| *c).collect();
        // The generator's field, with this one's differing chunks laid over it.
        let mut out = base.clone();
        for &c in &edited {
            out.pending.remove(&c);
            match self.chunks.get(&c) {
                Some(ch) => {
                    out.chunks.insert(c, ch.clone());
                }
                None => {
                    out.chunks.remove(&c);
                }
            }
        }
        out.edited = edited;
        out.generated = true;
        out.spec = self.spec.take().or_else(|| base.spec.clone());
        out.converted = true;
        out.fine_paint = self.fine_paint;
        if self.fine_factor != 0 {
            out.fine_factor = self.fine_factor;
        }
        *self = out;
    }

    /// Every stored chunk coordinate — data and uniform sentinels. The undo-snapshot
    /// set for whole-field ops (Fill), where any stored chunk may change.
    pub fn all_chunk_coords(&self) -> Vec<[i32; 3]> {
        self.chunks.keys().copied().collect()
    }

    /// Every chunk coordinate overlapping a world-space AABB (present or absent) —
    /// the undo-snapshot set for ops that may create chunks inside a known box.
    pub fn chunks_in_world_box(&self, min: Vec3, max: Vec3) -> Vec<[i32; 3]> {
        let (c0, c1) = (
            chunk_of([
                (min.x / self.voxel).floor() as i32,
                (min.y / self.voxel).floor() as i32,
                (min.z / self.voxel).floor() as i32,
            ]),
            chunk_of([
                (max.x / self.voxel).ceil() as i32,
                (max.y / self.voxel).ceil() as i32,
                (max.z / self.voxel).ceil() as i32,
            ]),
        );
        let mut out = Vec::new();
        for cz in c0[2]..=c1[2] {
            for cy in c0[1]..=c1[1] {
                for cx in c0[0]..=c1[0] {
                    out.push([cx, cy, cz]);
                }
            }
        }
        out
    }

    /// Every chunk coordinate holding data, for meshing/persistence.
    pub fn chunk_coords(&self) -> Vec<[i32; 3]> {
        self.chunks
            .iter()
            .filter(|(_, c)| matches!(c, Chunk::Data(_) | Chunk::Lattice(_)))
            .map(|(k, _)| *k)
            .collect()
    }

    /// What chunk `c` holds, by name: `"data"` (voxels at full detail),
    /// `"standIn"` (put away, a coarse copy, [`Self::evict`]), `"unmade"`
    /// (not generated yet, held as deep rock), `"solid"` or `"air"` (every
    /// voxel the same, inside or outside the ground).
    pub fn chunk_kind(&self, c: [i32; 3]) -> &'static str {
        match self.chunks.get(&c) {
            Some(Chunk::Lattice(_)) => "standIn",
            _ if self.pending.contains(&c) => "unmade",
            Some(Chunk::Data(_)) => "data",
            Some(Chunk::Uniform(v)) if *v < 0.0 => "solid",
            _ => "air",
        }
    }

    /// Whether a chunk holds data — the chunks `chunk_coords` lists and a mesher meshes.
    pub fn has_data(&self, c: [i32; 3]) -> bool {
        matches!(self.chunks.get(&c), Some(Chunk::Data(_) | Chunk::Lattice(_)))
    }

    /// World position of a chunk's `(0,0,0)` voxel — the origin its mesh is relative to.
    pub fn chunk_origin(&self, c: [i32; 3]) -> Vec3 {
        Vec3::new(
            c[0] as f32 * CHUNK as f32 * self.voxel,
            c[1] as f32 * CHUNK as f32 * self.voxel,
            c[2] as f32 * CHUNK as f32 * self.voxel,
        )
    }

    // ---- sampling: border-transparent, chunks are invisible to readers -------

    /// The texture-palette slot at a world position — the material the
    /// generator wrote when it laid down strata, ore pockets and cave seams.
    ///
    /// `None` for untextured voxels (slot 0, and the legacy 255 sentinel), so a
    /// caller can tell "plain rock" from "slot 255". The read half of what
    /// `paint_texture` writes, so a mining game can ask what it has just dug.
    ///
    /// With the fine paint on ([`Self::set_fine_paint`]), the slot of the
    /// nearest sub-voxel where its block was painted finer than a voxel.
    pub fn slot_at(&self, p: Vec3) -> Option<u8> {
        let f = self.fine_paint;
        if f != 0 && f == self.fine_factor {
            let g = p / self.voxel * f as f32;
            let s = [g.x.round() as i32, g.y.round() as i32, g.z.round() as i32];
            let n = CHUNK * f as i32;
            let c = [s[0].div_euclid(n), s[1].div_euclid(n), s[2].div_euclid(n)];
            let sub = [s[0].rem_euclid(n) as usize, s[1].rem_euclid(n) as usize, s[2].rem_euclid(n) as usize];
            if let Some(Chunk::Data(d)) = self.chunks.get(&c)
                && let Some(slot) = d.fine_slot(sub, f)
            {
                return match slot {
                    0 | 255 => None,
                    s => Some(s),
                };
            }
        }
        match self.color(p)[3] {
            0 | 255 => None,
            s => Some(s),
        }
    }

    /// The stored distance at a global voxel index. Absent chunks read as open air.
    /// This is the only voxel accessor; aprons and cross-chunk gradients come free (T3).
    #[inline]
    pub fn voxel_at(&self, i: [i32; 3]) -> f32 {
        match self.chunks.get(&chunk_of(i)) {
            None => self.band(),
            Some(Chunk::Uniform(v)) => *v,
            Some(Chunk::Data(d)) => d.dist(local_of(i)),
            Some(Chunk::Lattice(l)) => l.dist(local_of(i)),
        }
    }

    #[inline]
    fn color_at(&self, i: [i32; 3]) -> [u8; 4] {
        match self.chunks.get(&chunk_of(i)) {
            Some(Chunk::Data(d)) => d.color(local_of(i)),
            Some(Chunk::Lattice(l)) => l.color(local_of(i)),
            _ => self.base_color,
        }
    }

    /// Whether [`Self::d`] reads at least the band at every point of the box
    /// `min ..= max`: every voxel a read anywhere in it can touch holds a
    /// distance from the band to twice the band, which only open air does.
    ///
    /// Judged from what the chunks store: an absent chunk is open air, a
    /// uniform one is its value, and a stored one answers by its blocks, one
    /// holding a single value by that value and one holding varied values by
    /// the voxels the box covers. A coarse stand-in for an evicted chunk is
    /// open air when every one of its points is. So `false` means "cannot
    /// tell", never "solid", and a box wider than a few chunks is not asked
    /// about.
    ///
    /// Why the values must be at most twice the band: `d` blends neighbours,
    /// and a blend of two values that close is never rounded below the
    /// smaller of them, so every read lands at or above the band.
    pub fn open_air_in_box(&self, min: Vec3, max: Vec3) -> bool {
        if !(min.is_finite() && max.is_finite()) {
            return false;
        }
        let band = self.band();
        let (lo, hi) = (min / self.voxel, max / self.voxel);
        let lo = [lo.x.floor() as i32, lo.y.floor() as i32, lo.z.floor() as i32];
        // A read uses the voxel at the floor and the one past it. Saturating:
        // a box at the far end of what an `i32` holds (a body that ran away)
        // has no voxel past it, and the plain add overflowed.
        let hi = [hi.x, hi.y, hi.z].map(|v| (v.floor() as i32).saturating_add(1));
        let (c0, c1) = (chunk_of(lo), chunk_of(hi));
        if (0..3).any(|k| c1[k] - c0[k] > 3) {
            return false;
        }
        for cz in c0[2]..=c1[2] {
            for cy in c0[1]..=c1[1] {
                for cx in c0[0]..=c1[0] {
                    let ok = match self.chunks.get(&[cx, cy, cz]) {
                        None => true,
                        Some(Chunk::Uniform(v)) => *v >= band && *v <= 2.0 * band,
                        // A stand-in reads blends of its points, so one whose
                        // points all lie in the range reads only open air.
                        // Ground no one is near is put away like this, and a
                        // craft falling over it was told nothing about it.
                        Some(Chunk::Lattice(l)) => {
                            let at = [cx, cy, cz];
                            let span = |k: usize| {
                                let base = at[k] * CHUNK;
                                ((lo[k].max(base) - base) as usize, (hi[k].min(base + CHUNK - 1) - base) as usize)
                            };
                            let (x, y, z) = (span(0), span(1), span(2));
                            l.fills_within([x.0, y.0, z.0], [x.1, y.1, z.1], band, 2.0 * band)
                        }
                        Some(Chunk::Data(d)) => {
                            let at = [cx, cy, cz];
                            let span = |k: usize| {
                                let base = at[k] * CHUNK;
                                ((lo[k].max(base) - base) as usize, (hi[k].min(base + CHUNK - 1) - base) as usize)
                            };
                            let (x, y, z) = (span(0), span(1), span(2));
                            d.fills_within([x.0, y.0, z.0], [x.1, y.1, z.1], band, 2.0 * band)
                        }
                    };
                    if !ok {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Trilinearly-sampled distance at a world position.
    pub fn d(&self, p: Vec3) -> f32 {
        let g = p / self.voxel;
        let b = [g.x.floor() as i32, g.y.floor() as i32, g.z.floor() as i32];
        let f = Vec3::new(g.x - b[0] as f32, g.y - b[1] as f32, g.z - b[2] as f32);
        // All eight corners in one chunk, which is all but the last voxel of
        // each row: that chunk is found once rather than once a corner. The
        // same voxels are read, so the same value comes back.
        let one_chunk = b.iter().all(|&k| k.rem_euclid(CHUNK) < CHUNK - 1);
        let chunk = if one_chunk { Some(self.chunks.get(&chunk_of(b))) } else { None };
        let c = |dx: i32, dy: i32, dz: i32| {
            // Wrapping, as a release build always did: a point past what an
            // `i32` voxel index holds (a body that ran away) reads open air
            // either way, and a debug build no longer panics on it.
            let i = [b[0].wrapping_add(dx), b[1].wrapping_add(dy), b[2].wrapping_add(dz)];
            match chunk {
                Some(None) => self.band(),
                Some(Some(Chunk::Uniform(v))) => *v,
                Some(Some(Chunk::Data(d))) => d.dist(local_of(i)),
                Some(Some(Chunk::Lattice(l))) => l.dist(local_of(i)),
                None => self.voxel_at(i),
            }
        };
        let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let x00 = lerp(c(0, 0, 0), c(1, 0, 0), f.x);
        let x10 = lerp(c(0, 1, 0), c(1, 1, 0), f.x);
        let x01 = lerp(c(0, 0, 1), c(1, 0, 1), f.x);
        let x11 = lerp(c(0, 1, 1), c(1, 1, 1), f.x);
        lerp(lerp(x00, x10, f.y), lerp(x01, x11, f.y), f.z)
    }

    /// Trilinearly-sampled colour at a world position.
    pub fn color(&self, p: Vec3) -> [u8; 4] {
        let g = p / self.voxel;
        let b = [g.x.round() as i32, g.y.round() as i32, g.z.round() as i32];
        self.color_at(b)
    }

    /// Field gradient (the surface normal direction) at a world position, by central
    /// differences one voxel wide.
    ///
    /// This is the reason terrain stops looking faceted: on the GPU the normal was
    /// re-derived per pixel from a trilinearly-filtered f16 texture, and trilinear
    /// interpolation is only C⁰ — its gradient jumps at every cell face, so the lattice
    /// showed through the shading no matter how cubic the voxels were. Here the gradient
    /// is computed once per vertex in f32 and then interpolated across the triangle by
    /// the rasterizer, exactly like an imported mesh's normals.
    pub fn grad(&self, p: Vec3) -> Vec3 {
        let h = self.voxel;
        let g = Vec3::new(
            self.d(p + Vec3::X * h) - self.d(p - Vec3::X * h),
            self.d(p + Vec3::Y * h) - self.d(p - Vec3::Y * h),
            self.d(p + Vec3::Z * h) - self.d(p - Vec3::Z * h),
        );
        g.normalize_or_zero()
    }

    // ---- writes -------------------------------------------------------------

    /// Global voxel index range (inclusive) touched by a brush at `center`/`radius`.
    fn voxel_range(&self, center: Vec3, radius: f32) -> ([i32; 3], [i32; 3]) {
        // One voxel of slop so the band around the brush is written too.
        let r = radius + self.voxel * (BAND_VOXELS + 1.0);
        let lo = (center - Vec3::splat(r)) / self.voxel;
        let hi = (center + Vec3::splat(r)) / self.voxel;
        (
            [lo.x.floor() as i32, lo.y.floor() as i32, lo.z.floor() as i32],
            [hi.x.ceil() as i32, hi.y.ceil() as i32, hi.z.ceil() as i32],
        )
    }

    /// Make a chunk writable, materializing a `Uniform` sentinel into real voxels.
    fn data_mut(&mut self, c: [i32; 3]) -> &mut ChunkData {
        // A write into a chunk not generated yet generates it first, or the
        // write would land on stand-in rock and the chunk be made over it later.
        if self.pending.contains(&c) {
            self.realize_now(&[c]);
        }
        if !self.quiet {
            self.edited.insert(c);
        }
        let band = BAND_VOXELS * self.voxel;
        let base = self.base_color;
        let entry = self.chunks.entry(c).or_insert(Chunk::Uniform(band));
        match entry {
            Chunk::Uniform(v) => *entry = Chunk::Data(std::sync::Arc::new(ChunkData::new(*v, base))),
            // A stand-in with nothing to make it again from: what it says is
            // all there is of the chunk now.
            Chunk::Lattice(l) => {
                let mut d = ChunkData::new(0.0, base);
                for li in 0..CHUNK_VOXELS {
                    d.set_dist(li, l.dist(li));
                    d.set_color(li, l.color(li));
                }
                *entry = Chunk::Data(std::sync::Arc::new(d));
            }
            Chunk::Data(_) => {}
        }
        match entry {
            Chunk::Data(d) => std::sync::Arc::make_mut(d),
            _ => unreachable!("just materialized"),
        }
    }

    /// Widen the changed box to take in voxel `i`.
    #[inline]
    fn note_changed(&mut self, i: [i32; 3]) {
        self.stamp_voxel(i);
        self.changed = Some(match self.changed {
            None => (i, i),
            Some((lo, hi)) => (
                [lo[0].min(i[0]), lo[1].min(i[1]), lo[2].min(i[2])],
                [hi[0].max(i[0]), hi[1].max(i[1]), hi[2].max(i[2])],
            ),
        });
    }

    /// The box, in voxel indices, of every voxel written since the last call,
    /// and start a new one. `None` when nothing was.
    ///
    /// Finer than the chunks an edit reports: a dig touches a chunk or two but
    /// writes a few voxels in them, and whatever keeps meshes of the field (a
    /// collider's triangles) needs only re-mesh the chunks whose meshes read
    /// this box, rather than every neighbour of every chunk touched.
    pub fn take_changed(&mut self) -> Option<([i32; 3], [i32; 3])> {
        self.changed.take()
    }

    /// Every chunk whose unskirted mesh at `stride` can change with a voxel of
    /// the box `lo..=hi` (see [`crate::mesh_depends`]).
    pub fn chunks_reading(&self, lo: [i32; 3], hi: [i32; 3], stride: i32) -> Vec<[i32; 3]> {
        let m = crate::mesh_depends(stride);
        let (c0, c1) = (chunk_of([lo[0] - m, lo[1] - m, lo[2] - m]), chunk_of([hi[0] + m, hi[1] + m, hi[2] + m]));
        let mut out = Vec::new();
        for z in c0[2]..=c1[2] {
            for y in c0[1]..=c1[1] {
                for x in c0[0]..=c1[0] {
                    out.push([x, y, z]);
                }
            }
        }
        out
    }

    /// Every chunk holding a voxel of the box `lo..=hi`.
    pub fn chunks_holding(&self, lo: [i32; 3], hi: [i32; 3]) -> Vec<[i32; 3]> {
        let (c0, c1) = (chunk_of(lo), chunk_of(hi));
        let mut out = Vec::new();
        for z in c0[2]..=c1[2] {
            for y in c0[1]..=c1[1] {
                for x in c0[0]..=c1[0] {
                    out.push([x, y, z]);
                }
            }
        }
        out
    }

    #[inline]
    fn set_voxel(&mut self, i: [i32; 3], d: f32, color: Option<[u8; 4]>) {
        self.note_changed(i);
        let band = BAND_VOXELS * self.voxel;
        let (li, c) = (local_of(i), chunk_of(i));
        let data = self.data_mut(c);
        data.set_dist(li, d.clamp(-band, band));
        if let Some(col) = color {
            data.set_color(li, col);
            // The colour wrote through to the block's fine page, if it has one.
            let b = ChunkData::block_of(li);
            if data.fine_factor() != 0 && data.fine_page(b).is_some() {
                self.note_fine(c, 1 << b);
            }
        }
    }

    /// [`Self::renormalize`] for a brush that knows which voxels it wrote: the
    /// same projection, visiting only what the write could have disturbed.
    ///
    /// The first sweep looks at the written voxels and their six neighbours; each
    /// later sweep only at the neighbours of what the previous one changed. A voxel
    /// the edit could not reach keeps the value a whole-chunk sweep would have left
    /// it, so the result is the same, and the cost follows the size of the edit
    /// rather than the chunks around it: a flatten on a planet swept every chunk it
    /// grazed and a ring of their neighbours, six times, at seven hash lookups a
    /// voxel, which was most of a second per building pad.
    ///
    /// Only voxels `may_write` accepts are changed; the rest are read but kept. A
    /// brush that must not reach past its own extent says so here, because the
    /// projection otherwise carries an edit on, sweep by sweep, into rock the
    /// brush itself left alone.
    ///
    /// Returns the chunks it changed, which can spill one voxel past the write.
    fn renormalize_from(
        &mut self,
        mut active: Vec<[i32; 3]>,
        may_write: impl Fn([i32; 3]) -> bool,
    ) -> Vec<[i32; 3]> {
        const NEIGHBOURS: [(i32, i32, i32); 6] =
            [(-1, 0, 0), (1, 0, 0), (0, -1, 0), (0, 1, 0), (0, 0, -1), (0, 0, 1)];
        let h = self.voxel;
        let band = self.band();
        let mut changed: Vec<[i32; 3]> = Vec::new();
        let grow = |set: &mut Vec<[i32; 3]>| {
            let n = set.len();
            for k in 0..n {
                let i = set[k];
                for (dx, dy, dz) in NEIGHBOURS {
                    set.push([i[0] + dx, i[1] + dy, i[2] + dz]);
                }
            }
            // Chunk-major order, so the reader's one-chunk cache hits.
            set.sort_unstable_by_key(|i| (chunk_of(*i), *i));
            set.dedup();
        };
        grow(&mut active);
        for _ in 0..6 {
            let mut writes: Vec<([i32; 3], f32)> = Vec::new();
            {
                let mut read = VoxelReader::new(self);
                for &i in &active {
                    if !may_write(i) {
                        continue;
                    }
                    let cur = read.at(i);
                    if cur.abs() >= band {
                        continue; // saturated plateau: zero gradient by design
                    }
                    let (mut lo, mut hi) = (f32::NEG_INFINITY, f32::INFINITY);
                    for (dx, dy, dz) in NEIGHBOURS {
                        let n = read.at([i[0] + dx, i[1] + dy, i[2] + dz]);
                        if n.abs() >= band {
                            continue;
                        }
                        lo = lo.max(n - h);
                        hi = hi.min(n + h);
                    }
                    if !lo.is_finite() || !hi.is_finite() {
                        continue;
                    }
                    let next = if lo > hi { 0.5 * (lo + hi) } else { cur.clamp(lo, hi) };
                    if (next - cur).abs() > 1e-6 {
                        writes.push((i, next));
                    }
                }
            }
            if writes.is_empty() {
                break;
            }
            // Jacobi, as in `renormalize`: every read above saw the same field.
            active.clear();
            for (i, v) in writes {
                let li = local_of(i);
                let c = chunk_of(i);
                self.note_changed(i);
                let data = self.data_mut(c);
                data.set_dist(li, v.clamp(-band, band));
                changed.push(c);
                active.push(i);
            }
            grow(&mut active);
        }
        changed.sort_unstable();
        changed.dedup();
        changed
    }

    /// Project the field back onto the 1-Lipschitz constraint over the given chunks.
    ///
    /// **Why this is not optional.** A brush moves each voxel by its own weight, so a
    /// falloff (or a hard edge) leaves neighbouring voxels differing by more than one
    /// voxel of distance — |∇d| climbs above 1 and the field stops being a distance
    /// field. Measured on the first cut of these brushes: 5.4% of band voxels bad, worst
    /// 4.36. That is the same failure the dense `grow()` shipped (11.1% / 12.00), whose
    /// symptom was blotchy AO and speckle rather than an obvious crash.
    ///
    /// The projection is the standard one: a distance field obeys
    /// `|d(a)| ≤ |d(b)| + h` for neighbours `a`,`b` one voxel `h` apart. Clamping each
    /// magnitude down to its neighbours' minimum + h, a few sweeps, converges to a
    /// 1-Lipschitz field. It only ever reduces |d| and never changes a sign, so the zero
    /// crossing — the surface the mesher extracts — stays put.
    fn renormalize(&mut self, coords: &[[i32; 3]]) {
        let h = self.voxel;
        let band = self.band();
        // Include one ring of neighbours: a dab at a chunk's edge constrains the voxels
        // just across the border too.
        let mut region: Vec<[i32; 3]> = Vec::new();
        for c in coords {
            for dz in -1..=1 {
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        region.push([c[0] + dx, c[1] + dy, c[2] + dz]);
                    }
                }
            }
        }
        region.sort_unstable();
        region.dedup();
        region.retain(|c| matches!(self.chunks.get(c), Some(Chunk::Data(_))));

        // The constraint is on the signed field: adjacent voxels one `h` apart can
        // differ by at most `h`, which is exactly |∇d| ≤ 1. (Constraining |d| instead
        // is a weaker, different condition and barely moved the needle: 5.4% → 4.9%.)
        // Clamping each voxel into the interval its neighbours allow is the standard
        // alternating projection; a few sweeps converge, and a dab only perturbs the
        // field a voxel or two from where it wrote.
        //
        // Each chunk's sweep reads only its own voxels and the one-voxel apron
        // around them, gathered into a flat block so the stencil is array
        // indexing rather than seven hash lookups a voxel, and the chunks are
        // independent within a sweep, so they share out across threads.
        const DIM: usize = CHUNK_U + 2;
        for _ in 0..6 {
            let sweep = par_map(region.len(), |k| {
                let c = region[k];
                let lo = [c[0] * CHUNK - 1, c[1] * CHUNK - 1, c[2] * CHUNK - 1];
                let (mut dist, mut color) = (Vec::new(), Vec::new());
                self.gather(lo, DIM, &mut dist, &mut color);
                let at = |x: usize, y: usize, z: usize| dist[(z * DIM + y) * DIM + x];
                let mut writes: Vec<(usize, f32)> = Vec::new();
                for lz in 0..CHUNK_U {
                    for ly in 0..CHUNK_U {
                        for lx in 0..CHUNK_U {
                            let (x, y, z) = (lx + 1, ly + 1, lz + 1);
                            let cur = at(x, y, z);
                            if cur.abs() >= band {
                                continue; // saturated plateau: zero gradient by design
                            }
                            let (mut lo, mut hi) = (f32::NEG_INFINITY, f32::INFINITY);
                            for n in [
                                at(x - 1, y, z),
                                at(x + 1, y, z),
                                at(x, y - 1, z),
                                at(x, y + 1, z),
                                at(x, y, z - 1),
                                at(x, y, z + 1),
                            ] {
                                // A saturated neighbour is a bound we don't trust — it
                                // says "at least band away", not "exactly band away".
                                if n.abs() >= band {
                                    continue;
                                }
                                lo = lo.max(n - h);
                                hi = hi.min(n + h);
                            }
                            if !lo.is_finite() || !hi.is_finite() {
                                continue;
                            }
                            let next = if lo > hi {
                                // Neighbours disagree by more than 2h between themselves;
                                // the midpoint is the least-wrong value and the next
                                // sweep tightens it.
                                0.5 * (lo + hi)
                            } else {
                                cur.clamp(lo, hi)
                            };
                            if (next - cur).abs() > 1e-6 {
                                writes.push(((lz * CHUNK_U + ly) * CHUNK_U + lx, next));
                            }
                        }
                    }
                }
                writes
            });
            if sweep.iter().all(Vec::is_empty) {
                break; // already 1-Lipschitz — the common case after a gentle dab
            }
            // Jacobi, not Gauss-Seidel: updating in place would make the result depend
            // on iteration order (and bias the surface along +x).
            for (c, writes) in region.iter().zip(sweep) {
                if writes.is_empty() {
                    continue;
                }
                for &(li, _) in &writes {
                    let (x, y, z) = (li % CHUNK_U, (li / CHUNK_U) % CHUNK_U, li / (CHUNK_U * CHUNK_U));
                    self.note_changed([c[0] * CHUNK + x as i32, c[1] * CHUNK + y as i32, c[2] * CHUNK + z as i32]);
                }
                let data = self.data_mut(*c);
                for (li, v) in writes {
                    data.set_dist(li, v.clamp(-band, band));
                }
            }
        }
    }

    /// Collapse chunks whose voxels are all one value back to a sentinel — this is what
    /// keeps a large map's memory proportional to its surface rather than its volume.
    ///
    /// A chunk collapsed takes its fine paint with it: it has no ground left
    /// to show it on.
    fn compact(&mut self, coords: &[[i32; 3]]) {
        let band = BAND_VOXELS * self.voxel;
        for c in coords {
            let before = match self.chunks.get(c) {
                Some(Chunk::Data(d)) => d.fine_mask(),
                _ => 0,
            };
            let uniform = match self.chunks.get_mut(c) {
                Some(Chunk::Data(d)) => {
                    // Only collapse fully-saturated chunks: an interior value would lose
                    // real information, a band-saturated one carries none.
                    match d.uniform_dist() {
                        Some(v) if v.abs() >= band - 1e-6 => Some(v),
                        _ => {
                            // What stays data is packed down to what it says.
                            // A chunk another copy still shares was packed when
                            // it was written.
                            if let Some(d) = std::sync::Arc::get_mut(d) {
                                d.shrink();
                            }
                            None
                        }
                    }
                }
                _ => None,
            };
            if let Some(v) = uniform {
                self.chunks.insert(*c, Chunk::Uniform(v));
            }
            if before != 0 {
                let after = match self.chunks.get(c) {
                    Some(Chunk::Data(d)) => d.fine_mask(),
                    _ => 0,
                };
                self.note_fine(*c, before & !after);
            }
        }
    }

    /// Overwrite the given chunks with `src`'s (cloning present ones, removing
    /// absent ones) — the mirror primitive: after an edit lands on an authority
    /// field, copying the touched chunks into a collider's working copy makes the
    /// two agree *byte-for-byte* by construction, instead of trusting a re-run of
    /// the same op to converge (any drift there is a player standing on air).
    pub fn copy_chunks_from(&mut self, src: &ChunkField, coords: &[[i32; 3]]) {
        if self.source.is_none() {
            self.source = src.source.clone();
        }
        for c in coords {
            if src.pending.contains(c) {
                self.pending.insert(*c);
            } else {
                self.pending.remove(c);
            }
            let old = match src.chunks.get(c) {
                Some(chunk) => self.chunks.insert(*c, chunk.clone()),
                None => self.chunks.remove(c),
            };
            // When and where its voxels changed is the copy's: a copy that
            // agrees with its source dates its meshes the same way. Writes of
            // this field's own that the copy overwrote are a change too.
            self.flush_stamp();
            let kept: Vec<Written> = self.stamps_of(*c).collect();
            let ours = self.chunk_stamp(*c);
            let mut theirs: Vec<Written> = src.stamps_of(*c).collect();
            if ours > theirs.iter().map(|w| w.at).max().unwrap_or(0) {
                theirs = vec![Written::whole(write_clock())];
            }
            // Only what this field did not have already is new here: a copy
            // of this field hands back the writes it was copied with too,
            // and the oldest of those folded together when it kept a new one.
            for w in theirs.iter().filter(|w| w.at >= ours && !kept.contains(w)) {
                self.note_fresh(*c, *w);
            }
            if theirs.is_empty() {
                self.stamps.remove(c);
            } else {
                self.stamps.insert(*c, theirs);
            }
            self.note_fine_swap(*c, old.as_ref(), src.chunks.get(c));
        }
        if src.fine_factor != 0 {
            self.fine_factor = src.fine_factor;
        }
    }

    /// Take an edit made on a copy of this field: the chunks at `coords` as
    /// the copy has them, marked edited as the copy marks them, and the box of
    /// voxels the edit `changed` (what the copy's [`Self::take_changed`]
    /// gave). An edit too big for one frame is made on a copy off the frame
    /// and taken here whole, so nothing ever reads it half made.
    pub fn adopt_edit(&mut self, src: &ChunkField, coords: &[[i32; 3]], changed: Option<([i32; 3], [i32; 3])>) {
        self.copy_chunks_from(src, coords);
        for c in coords {
            if src.edited.contains(c) {
                self.edited.insert(*c);
            }
        }
        if let Some((lo, hi)) = changed {
            self.note_changed(lo);
            self.note_changed(hi);
            // Made on the copy earlier, and changed here only now: a mesh
            // gathered from this field in between is older than the edit.
            self.stamp_box(lo, hi);
        }
    }
}

/// How much material a sculpt moved, and what it was made of.
///
/// Volumes are in the field's own (local) cubic units; a caller that has scaled
/// its terrain node converts by the scale cubed. Additive across dabs: summing
/// `removed` over a shaft gives the volume that left the field.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SculptYield {
    /// Solid volume that left the field.
    pub removed: f64,
    /// Solid volume that arrived (a `Raise` dab).
    pub added: f64,
    /// `removed`, split by texture-palette slot.
    pub slots: std::collections::BTreeMap<u8, f64>,
    /// The part of `removed` that carried no palette slot — plain rock. Kept
    /// separate rather than folded into a slot so `removed` always equals
    /// `untextured + sum(slots)` and a caller can check its own arithmetic.
    pub untextured: f64,
}

/// The fraction of a voxel that is solid, from its signed distance: the linear
/// surface approximation the mesher already implies. Clamped, so voxels well
/// inside or well outside contribute a whole unit or nothing and the sum over a
/// region is the region's volume.
#[inline]
fn occupancy(d: f32, voxel: f32) -> f32 {
    (0.5 - d / voxel).clamp(0.0, 1.0)
}

/// What a generator can say about a block of voxels without evaluating them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockClass {
    /// Every voxel is at least a band out in open air.
    Air,
    /// Every voxel is at least a band deep in solid.
    Solid,
    /// Neither is certain: evaluate each voxel.
    Mixed,
}

/// A shape [`ChunkField::generate`] can build a field from.
///
/// `classify` must never be wrong in the direction of certainty: `Air` or
/// `Solid` for a block where any voxel is nearer the surface than the band
/// writes a wall the shape does not have. `Mixed` is always a safe answer.
pub trait VoxelSource: Sync {
    /// Working memory one thread keeps across the voxels it samples.
    type Scratch: Default;
    /// What is in the world-space box `[lo, hi]`, given the band half-width.
    fn classify(&self, lo: Vec3, hi: Vec3, band: f32) -> BlockClass;
    /// The distance at `p`, with its colour, or `None` when it is a band or
    /// more out in open air (where no colour is needed).
    fn sample(&self, p: Vec3, band: f32, scratch: &mut Self::Scratch) -> Option<(f32, [u8; 4])>;
    /// The colour at `p`, which `classify` placed in deep solid.
    fn solid_color(&self, p: Vec3, scratch: &mut Self::Scratch) -> [u8; 4];
    /// May the chunk in the box `[lo, hi]` be left for later: is it something
    /// nothing can see from outside until it comes near? Read only by
    /// [`ChunkField::generate_deferring`]. No, by default.
    fn defer(&self, lo: Vec3, hi: Vec3, band: f32) -> bool {
        let _ = (lo, hi, band);
        false
    }
    /// What each relief layer adds to the ground's height in the direction
    /// of `p`, for a source that generates a planet
    /// ([`ChunkField::relief_layers`]). None, by default.
    fn relief_layers(&self, p: Vec3) -> Option<crate::relief::ReliefLayers> {
        let _ = p;
        None
    }
}

/// Voxels per edge of the blocks [`ChunkField::generate`] classifies.
const BLOCK: i32 = 4;

/// One chunk of [`ChunkField::generate`]: `None` when it is all open air.
fn gen_chunk<S: VoxelSource>(
    c: [i32; 3],
    ilo: [i32; 3],
    ihi: [i32; 3],
    voxel: f32,
    band: f32,
    base: [u8; 4],
    src: &S,
) -> Option<Chunk> {
    let mut data: Option<ChunkData> = None;
    let fresh = || ChunkData::new(band, base);
    let at = |i: [i32; 3]| Vec3::new(i[0] as f32, i[1] as f32, i[2] as f32) * voxel;
    // The whole chunk first: most of a planet's cube is sky or buried rock.
    let b = [c[0] * CHUNK, c[1] * CHUNK, c[2] * CHUNK];
    let s = [b[0].max(ilo[0]), b[1].max(ilo[1]), b[2].max(ilo[2])];
    let e = [(b[0] + CHUNK - 1).min(ihi[0]), (b[1] + CHUNK - 1).min(ihi[1]), (b[2] + CHUNK - 1).min(ihi[2])];
    match src.classify(at(s), at(e), band) {
        BlockClass::Air => return None,
        // Deep solid is the sentinel `compact` would make of it anyway. (A
        // chunk cut by the edge of the fill keeps unwritten air in it.)
        BlockClass::Solid if s == b && e == [b[0] + CHUNK - 1, b[1] + CHUNK - 1, b[2] + CHUNK - 1] => {
            return Some(Chunk::Uniform(-band));
        }
        _ => {}
    }
    let (mut solid, mut wrote) = (0usize, 0usize);
    let mut scratch = S::Scratch::default();
    let blocks = CHUNK / BLOCK;
    for bz in 0..blocks {
        for by in 0..blocks {
            for bx in 0..blocks {
                let b = [c[0] * CHUNK + bx * BLOCK, c[1] * CHUNK + by * BLOCK, c[2] * CHUNK + bz * BLOCK];
                let s = [b[0].max(ilo[0]), b[1].max(ilo[1]), b[2].max(ilo[2])];
                let e = [
                    (b[0] + BLOCK - 1).min(ihi[0]),
                    (b[1] + BLOCK - 1).min(ihi[1]),
                    (b[2] + BLOCK - 1).min(ihi[2]),
                ];
                if s[0] > e[0] || s[1] > e[1] || s[2] > e[2] {
                    continue;
                }
                let class = src.classify(at(s), at(e), band);
                if class == BlockClass::Air {
                    continue;
                }
                let d = data.get_or_insert_with(fresh);
                for z in s[2]..=e[2] {
                    for y in s[1]..=e[1] {
                        for x in s[0]..=e[0] {
                            let li = local_of([x, y, z]);
                            let p = at([x, y, z]);
                            if class == BlockClass::Solid {
                                d.set_dist(li, -band);
                                d.set_color(li, src.solid_color(p, &mut scratch));
                                solid += 1;
                                wrote += 1;
                            } else if let Some((v, col)) = src.sample(p, band, &mut scratch) {
                                let v = v.clamp(-band, band);
                                d.set_dist(li, v);
                                d.set_color(li, col);
                                solid += usize::from(v == -band);
                                wrote += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    // Wholly deep solid is the sentinel `compact` would make of it anyway.
    if solid == CHUNK_VOXELS {
        return Some(Chunk::Uniform(-band));
    }
    // A block that might have held ground but did not leaves no chunk, as an
    // unwritten one never existed.
    data.filter(|_| wrote > 0).map(|d| Chunk::Data(std::sync::Arc::new(d)))
}

/// How many threads a bulk field job shares out across: every core but one,
/// so the frame keeps a core while a planet generates behind it.
#[cfg(not(target_arch = "wasm32"))]
fn workers() -> usize {
    std::thread::available_parallelism().map(|n| n.get().saturating_sub(1)).unwrap_or(1).max(1)
}

/// `(0..n).map(f)`, shared out across [`workers`]; results in index order.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn par_map<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = workers().min(n);
    if threads <= 1 {
        return (0..n).map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut out: Vec<Option<T>> = (0..n).map(|_| None).collect();
    std::thread::scope(|s| {
        let job = || {
            let mut got = Vec::new();
            loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= n {
                    break got;
                }
                got.push((i, f(i)));
            }
        };
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(job)).collect();
        for h in handles {
            for (i, v) in h.join().expect("a field worker panicked") {
                out[i] = Some(v);
            }
        }
    });
    out.into_iter().map(|v| v.expect("every index ran")).collect()
}

/// The web has no threads to share out across: in order, on this one.
#[cfg(target_arch = "wasm32")]
pub(crate) fn par_map<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    (0..n).map(f).collect()
}

/// Reads voxels with the last chunk it looked up kept to hand: neighbouring
/// voxels are nearly always in the same chunk, so most reads skip the hash.
struct VoxelReader<'a> {
    field: &'a ChunkField,
    last: Option<([i32; 3], Option<&'a Chunk>)>,
}

impl<'a> VoxelReader<'a> {
    fn new(field: &'a ChunkField) -> Self {
        Self { field, last: None }
    }

    #[inline]
    fn at(&mut self, i: [i32; 3]) -> f32 {
        let c = chunk_of(i);
        let chunk = match self.last {
            Some((lc, ch)) if lc == c => ch,
            _ => {
                let ch = self.field.chunks.get(&c);
                self.last = Some((c, ch));
                ch
            }
        };
        match chunk {
            None => self.field.band(),
            Some(Chunk::Uniform(v)) => *v,
            Some(Chunk::Data(d)) => d.dist(local_of(i)),
            Some(Chunk::Lattice(l)) => l.dist(local_of(i)),
        }
    }
}

impl ChunkField {
    /// Apply a sculpt brush; returns the chunk coords whose voxels changed (the remesh
    /// set). Mirrors the dense [`crate::Terrain::sculpt`] semantics, including
    /// [`BrushProfile`], so sculpting feels identical.
    pub fn sculpt(
        &mut self,
        brush: Brush,
        center: Vec3,
        radius: f32,
        strength: f32,
        profile: BrushProfile,
    ) -> Vec<[i32; 3]> {
        self.sculpt_measured(brush, center, radius, strength, profile).0
    }

    /// [`Self::sculpt`], plus **how much material moved and what it was made of**.
    ///
    /// A dig that says nothing about what it removed leaves a mining game
    /// guessing: the palette slot each voxel carries is what the generator wrote
    /// when it laid down strata, ore pockets and cave seams, and it was
    /// write-only from script.
    ///
    /// Volume comes from each voxel's **occupancy** — the fraction of it that is
    /// solid, `clamp(0.5 - d/voxel, 0, 1)` — differenced across the write. That
    /// makes it additive by construction: sum the reports over a shaft and you
    /// get the volume that actually left the field, because every voxel is
    /// counted once and monotonically. Slots are read before the write, so the
    /// material reported is the material that was there.
    pub fn sculpt_measured(
        &mut self,
        brush: Brush,
        center: Vec3,
        radius: f32,
        strength: f32,
        profile: BrushProfile,
    ) -> (Vec<[i32; 3]>, SculptYield) {
        match brush {
            Brush::Paint => return (Vec::new(), SculptYield::default()),
            Brush::Smooth => {
                return (self.smooth(center, radius, strength, profile), SculptYield::default());
            }
            Brush::Flatten => {
                return (self.flatten(center, radius, strength, profile, Vec3::Y), SculptYield::default());
            }
            _ => {}
        }
        // CSG, not accumulation. The obvious brush — nudge every voxel toward
        // solid/air by its own weight — is what the dense field did, and it is not a
        // distance-field operation: after N dabs an inside voxel has moved N × strength
        // × voxel while its neighbour just outside the radius has moved 0, so |∇d|
        // explodes (measured 5.4% of band voxels bad, worst 4.36, and no amount of
        // post-hoc projection repairs a field the write path keeps breaking).
        //
        // Union/subtract an analytic ball instead. min/max — and smin/smax — of two
        // 1-Lipschitz fields is 1-Lipschitz, so the invariant holds by construction
        // rather than by repair. This is also how SDF sculpting is normally done, and it
        // makes a dab idempotent: holding the brush still does not dig to infinity.
        //
        //   strength  -> how much of the ball this dab deposits (its radius)
        //   hardness  -> the smin blend k: hard = a crisp ball, soft = a gentle swell
        let s = strength.clamp(0.02, 1.0);
        let r_eff = radius * s;
        let k = (1.0 - profile.hardness.clamp(0.0, 1.0)) * radius * 0.5;
        let (lo, hi) = self.voxel_range(center, radius);
        self.realize_voxels(lo, hi);
        let mut touched = Vec::new();
        let mut yielded = SculptYield::default();
        let vox_vol = f64::from(self.voxel).powi(3);
        for iz in lo[2]..=hi[2] {
            for iy in lo[1]..=hi[1] {
                for ix in lo[0]..=hi[0] {
                    let p = Vec3::new(ix as f32, iy as f32, iz as f32) * self.voxel;
                    // The ball's own SDF — exact, |∇d| = 1 everywhere.
                    let ball = (p - center).length() - r_eff;
                    let cur = self.voxel_at([ix, iy, iz]);
                    let next = match brush {
                        Brush::Raise => crate::smin(cur, ball, k),
                        // Subtract: intersect with the ball's complement (whose SDF is
                        // -ball): max(cur, -ball) = -min(-cur, ball). Getting the ball's
                        // sign wrong here computes max(cur, ball) instead — which keeps
                        // the ball and carves away everything else in the write box, a
                        // giant square crater per dab (the shipped bug the regression
                        // test below pins down).
                        Brush::Lower => -crate::smin(-cur, ball, k),
                        _ => cur,
                    };
                    if (next - cur).abs() < 1e-6 {
                        continue;
                    }
                    // Read the slot before the write; the material reported has
                    // to be the material that was standing there.
                    let d_occ = occupancy(cur, self.voxel) - occupancy(next, self.voxel);
                    let moved = f64::from(d_occ) * vox_vol;
                    if moved > 0.0 {
                        yielded.removed += moved;
                        let slot = self.color_at([ix, iy, iz])[3];
                        // 255 is the legacy "untextured" sentinel, not slot 255.
                        if slot != 0 && slot != 255 {
                            *yielded.slots.entry(slot).or_default() += moved;
                        } else {
                            yielded.untextured += moved;
                        }
                    } else {
                        yielded.added -= moved;
                    }
                    self.set_voxel([ix, iy, iz], next, None);
                    touched.push(chunk_of([ix, iy, iz]));
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        self.compact(&touched);
        (touched, yielded)
    }

    /// Paint surface colour without touching the shape.
    pub fn paint(
        &mut self,
        center: Vec3,
        radius: f32,
        strength: f32,
        color: [f32; 3],
        profile: BrushProfile,
    ) -> Vec<[i32; 3]> {
        let rgb = [color[0] * 255.0, color[1] * 255.0, color[2] * 255.0];
        let s = strength.clamp(0.0, 1.0);
        let (lo, hi) = self.voxel_range(center, radius);
        self.realize_voxels(lo, hi);
        let band = self.band();
        let mut touched = Vec::new();
        for iz in lo[2]..=hi[2] {
            for iy in lo[1]..=hi[1] {
                for ix in lo[0]..=hi[0] {
                    let p = Vec3::new(ix as f32, iy as f32, iz as f32) * self.voxel;
                    let dc = (p - center).length();
                    if dc > radius {
                        continue;
                    }
                    // Only near the surface — painting deep interior tints nothing you
                    // could ever see, and would materialize solid chunks for no reason.
                    if self.voxel_at([ix, iy, iz]).abs() > band {
                        continue;
                    }
                    let w = s * profile.weight(dc, radius);
                    if w <= 0.0 {
                        continue;
                    }
                    let cur = self.color_at([ix, iy, iz]);
                    let mut out = cur;
                    for k in 0..3 {
                        out[k] = (cur[k] as f32 + (rgb[k] - cur[k] as f32) * w)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                    let d = self.voxel_at([ix, iy, iz]);
                    self.set_voxel([ix, iy, iz], d, Some(out));
                    touched.push(chunk_of([ix, iy, iz]));
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        touched
    }

    fn smooth(&mut self, center: Vec3, radius: f32, strength: f32, profile: BrushProfile) -> Vec<[i32; 3]> {
        let s = strength.clamp(0.0, 1.0);
        let (lo, hi) = self.voxel_range(center, radius);
        self.realize_voxels(lo, hi);
        // Read the pre-dab field for every sample: averaging against partially-updated
        // neighbours would let iteration order bias the result.
        let mut writes = Vec::new();
        for iz in lo[2]..=hi[2] {
            for iy in lo[1]..=hi[1] {
                for ix in lo[0]..=hi[0] {
                    let p = Vec3::new(ix as f32, iy as f32, iz as f32) * self.voxel;
                    let dc = (p - center).length();
                    if dc > radius {
                        continue;
                    }
                    let w = s * profile.weight(dc, radius);
                    if w <= 0.0 {
                        continue;
                    }
                    let mut acc = 0.0;
                    for (dx, dy, dz) in
                        [(-1, 0, 0), (1, 0, 0), (0, -1, 0), (0, 1, 0), (0, 0, -1), (0, 0, 1)]
                    {
                        acc += self.voxel_at([ix + dx, iy + dy, iz + dz]);
                    }
                    let avg = acc / 6.0;
                    let cur = self.voxel_at([ix, iy, iz]);
                    writes.push(([ix, iy, iz], cur + (avg - cur) * w));
                }
            }
        }
        let mut touched = Vec::new();
        let mut seeds = Vec::with_capacity(writes.len());
        for (i, v) in writes {
            if (v - self.voxel_at(i)).abs() < 1e-6 {
                continue;
            }
            self.set_voxel(i, v, None);
            touched.push(chunk_of(i));
            seeds.push(i);
        }
        touched.extend(self.renormalize_from(seeds, |_| true));
        touched.sort_unstable();
        touched.dedup();
        self.compact(&touched);
        touched
    }

    /// [`Brush::Flatten`] toward the plane through `center` facing `normal`: the
    /// footprint is a disc in that plane (distance measured perpendicular to the
    /// normal) and every voxel in it is pulled toward the plane's distance. The
    /// plain brush uses `+Y`; a planet passes its radial up at `center`, or the
    /// "flat" pad is tilted by the latitude.
    pub fn flatten_to_plane(
        &mut self,
        center: Vec3,
        normal: Vec3,
        radius: f32,
        strength: f32,
        profile: BrushProfile,
    ) -> Vec<[i32; 3]> {
        self.flatten(center, radius, strength, profile, normal)
    }

    fn flatten(
        &mut self,
        center: Vec3,
        radius: f32,
        strength: f32,
        profile: BrushProfile,
        normal: Vec3,
    ) -> Vec<[i32; 3]> {
        let n = normal.try_normalize().unwrap_or(Vec3::Y);
        let s = strength.clamp(0.0, 1.0);
        let band = self.band();
        let (lo, hi) = self.voxel_range(center, radius);
        self.realize_voxels(lo, hi);
        // Read everything first, then write: the reads share one chunk cache, and
        // a voxel whose value would not change is never written at all. Deep rock
        // under the pad and open sky above it are already as far from the plane as
        // the field can say, so writing them only turned compact chunks into dense
        // ones for the projection below to sweep.
        let mut writes: Vec<([i32; 3], f32)> = Vec::new();
        {
            let mut read = VoxelReader::new(self);
            for iz in lo[2]..=hi[2] {
                for iy in lo[1]..=hi[1] {
                    for ix in lo[0]..=hi[0] {
                        let p = Vec3::new(ix as f32, iy as f32, iz as f32) * self.voxel;
                        let rel = p - center;
                        let along = rel.dot(n);
                        let across = (rel - n * along).length();
                        if across > radius {
                            continue;
                        }
                        // Only near the plane. Rock or a cave further from it
                        // than the band is left as it was: the plane's own SDF
                        // is clamped to the band there, so pulling toward it
                        // filled a cave under a pad solid down to the edge of
                        // the brush's box, and left a flat wall where that edge
                        // cut the cave.
                        let reach = (along.abs() - band) / (FLATTEN_FALLOFF_VOXELS * self.voxel);
                        if reach >= 1.0 {
                            continue;
                        }
                        let w = s * profile.weight(across, radius) * (1.0 - reach.clamp(0.0, 1.0));
                        if w <= 0.0 {
                            continue;
                        }
                        // The plane's SDF through the hit point.
                        let cur = read.at([ix, iy, iz]);
                        let next = (cur + (along - cur) * w).clamp(-band, band);
                        if (next - cur).abs() < 1e-6 {
                            continue;
                        }
                        writes.push(([ix, iy, iz], next));
                    }
                }
            }
        }
        let mut touched = Vec::with_capacity(writes.len());
        let mut seeds = Vec::with_capacity(writes.len());
        for (i, v) in writes {
            self.set_voxel(i, v, None);
            touched.push(chunk_of(i));
            seeds.push(i);
        }
        // The projection keeps to the band and falloff the pad wrote within, plus
        // half a voxel. Left free it walked the edit down into a cave under the
        // pad, a voxel a sweep, and filled its roof with rock.
        let (voxel, limit) = (self.voxel, band + FLATTEN_FALLOFF_VOXELS * self.voxel + 0.5 * self.voxel);
        touched.extend(self.renormalize_from(seeds, |i| {
            let p = Vec3::new(i[0] as f32, i[1] as f32, i[2] as f32) * voxel;
            (p - center).dot(n).abs() <= limit
        }));
        touched.sort_unstable();
        touched.dedup();
        self.compact(&touched);
        touched
    }

    /// Lay a flat slab of solid ground: every voxel below `top_y` inside the X/Z box gets
    /// the plane distance, unioned with what's there. The starting point for a new
    /// terrain — no bounds needed, so "how big is my terrain" stops being a question you
    /// have to answer up front (and get wrong).
    pub fn fill_slab(&mut self, min: Vec3, max: Vec3, top_y: f32, color: [f32; 3]) {
        self.set_base_color(color);
        let c = [
            (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            255,
        ];
        // Write the slab's BOX SDF, not a plane clipped to a region.
        //
        // The obvious version — `d = p.y - top_y` inside the box, air outside — makes
        // the field jump from -band (solid) to +band (air) across one voxel at the
        // slab's rim, because nothing ever wrote the ramp between them. Measured: worst
        // |∇d| = 4.36 on a bare slab, before any brush touched it. That is the same
        // mistake the dense `grow()` made (a cliff in the field rather than in the
        // geometry), and it is why sculpting looked broken near terrain edges.
        //
        // A box SDF is exact and 1-Lipschitz everywhere, including outside, so the rim
        // gets a proper distance ramp and the invariant holds from the first write.
        let top = Vec3::new(max.x, top_y, max.z);
        let bmin = Vec3::new(min.x, min.y, min.z);
        let bcenter = (bmin + top) * 0.5;
        let bhalf = (top - bmin) * 0.5;
        let band = self.band();
        // Extend past the box by the band so the outside ramp is actually stored.
        let lo = (bmin - Vec3::splat(band + self.voxel)) / self.voxel;
        let hi = (top + Vec3::splat(band + self.voxel)) / self.voxel;
        let mut touched = Vec::new();
        for iz in lo.z.floor() as i32..=hi.z.ceil() as i32 {
            for iy in lo.y.floor() as i32..=hi.y.ceil() as i32 {
                for ix in lo.x.floor() as i32..=hi.x.ceil() as i32 {
                    let p = Vec3::new(ix as f32, iy as f32, iz as f32) * self.voxel;
                    let d = box_sdf(p, bcenter, bhalf);
                    // Skip far AIR only — never far solid. Skipping deep solid leaves the
                    // interior at the chunk's materialization default (+band = air): a
                    // hollow shell with a phantom inner surface, exactly the bug
                    // `resample_dense` documents. Deep-solid writes are free after
                    // `compact` collapses saturated chunks to `Uniform(-band)` sentinels.
                    if d >= band {
                        continue; // outside, far: the air sentinel already says this
                    }
                    let cur = self.voxel_at([ix, iy, iz]);
                    self.set_voxel([ix, iy, iz], d.min(cur), Some(c));
                    touched.push(chunk_of([ix, iy, iz]));
                }
            }
        }
        // Deep interior is solid, not sky: mark those chunks so the volume is closed.
        let ilo = chunk_of([
            (bmin.x / self.voxel).floor() as i32,
            (bmin.y / self.voxel).floor() as i32,
            (bmin.z / self.voxel).floor() as i32,
        ]);
        let ihi = chunk_of([
            (top.x / self.voxel).ceil() as i32,
            (top.y / self.voxel).ceil() as i32,
            (top.z / self.voxel).ceil() as i32,
        ]);
        for cz in ilo[2]..=ihi[2] {
            for cy in ilo[1]..=ihi[1] {
                for cx in ilo[0]..=ihi[0] {
                    if self.chunks.contains_key(&[cx, cy, cz]) {
                        continue;
                    }
                    // A chunk wholly inside the slab and untouched by the band is solid.
                    let o = self.chunk_origin([cx, cy, cz]);
                    let mid = o + Vec3::splat(CHUNK as f32 * self.voxel * 0.5);
                    if box_sdf(mid, bcenter, bhalf) < -band {
                        self.chunks.insert([cx, cy, cz], Chunk::Uniform(-band));
                        self.stamp_chunk([cx, cy, cz]);
                    }
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        self.compact(&touched);
    }

    /// Write one voxel's distance directly, band-clamped. For building analytic
    /// reference fields (tests, tools, importers) — brushes go through [`Self::sculpt`].
    pub fn write_voxel(&mut self, i: [i32; 3], d: f32) {
        self.set_voxel(i, d, None);
    }

    /// Fill a region from an **analytic SDF** — the procedural-generation primitive
    /// (planetoids, cave systems, any shape math can describe). `sdf` is sampled at
    /// every voxel of `[min, max]` (padded by the band); values are unioned with
    /// what's there (`min`), colours come from `color` where the sdf wrote. Deep
    /// solid collapses to interior sentinels via `compact`, so a filled planet costs
    /// its surface, not its volume. The SDF should be ≈1-Lipschitz like every field
    /// write (bounded noise displacement on a distance is fine — the sphere-trace
    /// steps half-distances for exactly this reason).
    pub fn fill_with(
        &mut self,
        min: Vec3,
        max: Vec3,
        sdf: impl Fn(Vec3) -> f32,
        color: impl Fn(Vec3) -> [f32; 3],
    ) {
        // Alpha 255 is the legacy "no slot" sentinel (untextured), not slot 255 —
        // generators that want textured voxels use `fill_with_rgba` and author the
        // palette slot in the alpha byte themselves.
        self.fill_with_rgba(min, max, sdf, |p| {
            let c = color(p);
            [
                (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                255,
            ]
        });
    }

    /// [`Self::fill_with`] with full control of the voxel color: RGB tint bytes plus
    /// the alpha byte, which is the 1-based terrain palette slot (0 and 255 both mean
    /// untextured). This is how procedural generators author *materials* — strata,
    /// biomes, glowing cave veins — not just tints.
    pub fn fill_with_rgba(
        &mut self,
        min: Vec3,
        max: Vec3,
        sdf: impl Fn(Vec3) -> f32,
        color: impl Fn(Vec3) -> [u8; 4],
    ) {
        let band = self.band();
        let lo = (min - Vec3::splat(band + self.voxel)) / self.voxel;
        let hi = (max + Vec3::splat(band + self.voxel)) / self.voxel;
        self.realize_voxels(
            [lo.x.floor() as i32, lo.y.floor() as i32, lo.z.floor() as i32],
            [hi.x.ceil() as i32, hi.y.ceil() as i32, hi.z.ceil() as i32],
        );
        let mut touched = Vec::new();
        for iz in lo.z.floor() as i32..=hi.z.ceil() as i32 {
            for iy in lo.y.floor() as i32..=hi.y.ceil() as i32 {
                for ix in lo.x.floor() as i32..=hi.x.ceil() as i32 {
                    let p = Vec3::new(ix as f32, iy as f32, iz as f32) * self.voxel;
                    let d = sdf(p);
                    if d >= band {
                        continue; // far air: the sentinel already says this
                    }
                    let cur = self.voxel_at([ix, iy, iz]);
                    if d.min(cur) >= cur - 1e-6 && d > -band {
                        continue; // no-op write near the surface: skip the materialize
                    }
                    self.set_voxel([ix, iy, iz], d.min(cur), Some(color(p)));
                    touched.push(chunk_of([ix, iy, iz]));
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        // Generators routinely bend distances (noise-displaced spheres are not true
        // SDFs) — project back onto the 1-Lipschitz constraint like the Smooth brush
        // does, so raycasts and shadow marches stay honest.
        self.renormalize(&touched);
        self.compact(&touched);
    }

    /// Generate a fresh field over `[min, max]` from `src`, chunk by chunk on
    /// every core but one.
    ///
    /// The result is the field [`Self::fill_with_rgba`] would write into an empty
    /// field from the same distances and colours, voxel for voxel. What is
    /// different is what it costs: [`VoxelSource::classify`] answers for whole
    /// blocks of voxels first, and a block it can place wholly in open air or
    /// wholly in deep solid is never evaluated voxel by voxel. A planet's fill
    /// then costs the shell its surface and caves live in, not the cube around
    /// it, and that shell is shared out across threads.
    pub fn generate(voxel: f32, min: Vec3, max: Vec3, src: &impl VoxelSource) -> Self {
        Self::generate_with(voxel, min, max, src, false).0
    }

    /// [`Self::generate`], leaving for later every chunk `src` says nothing can
    /// see until it comes near ([`VoxelSource::defer`]): it is stored as the
    /// solid rock it is buried in, costs nothing, and is made the same as it
    /// would have been when [`Self::realize`] or [`Self::adopt_generated`] asks,
    /// or when anything writes into it. A planet's caves are most of its
    /// chunks, and a player sees the few they reach.
    pub fn generate_deferring<S: VoxelSource + Send + Sync + 'static>(
        voxel: f32,
        min: Vec3,
        max: Vec3,
        src: std::sync::Arc<S>,
    ) -> Self {
        Self::generate_sourced(voxel, min, max, src, true)
    }

    /// [`Self::generate`], deferring as [`Self::generate_deferring`] does when
    /// `defer` is set, and keeping `src` either way: what makes the deferred
    /// chunks, and what makes any chunk [`Self::evict`] put away again exactly
    /// as the fill made it.
    pub fn generate_sourced<S: VoxelSource + Send + Sync + 'static>(
        voxel: f32,
        min: Vec3,
        max: Vec3,
        src: std::sync::Arc<S>,
        defer: bool,
    ) -> Self {
        let (mut field, frame) = Self::generate_with(voxel, min, max, &*src, defer);
        let (ilo, ihi) = frame;
        let (voxel, band, base) = (field.voxel, field.band(), field.base_color);
        field.source = Some(Source(std::sync::Arc::new(Deferred { src, ilo, ihi, voxel, band, base, defer })));
        field
    }

    /// [`Self::generate_sourced`], making only the chunks `near` asks for: the
    /// rest of the surface stands in as coarse lattices sampled straight from
    /// `src`, pending, and is made exactly as the whole fill would have made it
    /// when something comes near ([`Self::realize`], or a worker through
    /// [`Self::pending_source`]). A planet kilometres across is ready in the
    /// time its stand-ins take, a fiftieth of a voxel each, and the ground
    /// around the player.
    pub fn generate_near<S: VoxelSource + Send + Sync + 'static>(
        voxel: f32,
        min: Vec3,
        max: Vec3,
        src: std::sync::Arc<S>,
        defer: bool,
        near: impl Fn([i32; 3]) -> bool + Sync,
    ) -> Self {
        let mut field = Self::new(voxel.clamp(0.25, 16.0));
        let (voxel, band, base) = (field.voxel, field.band(), field.base_color);
        let lo = (min - Vec3::splat(band + voxel)) / voxel;
        let hi = (max + Vec3::splat(band + voxel)) / voxel;
        let ilo = [lo.x.floor() as i32, lo.y.floor() as i32, lo.z.floor() as i32];
        let ihi = [hi.x.ceil() as i32, hi.y.ceil() as i32, hi.z.ceil() as i32];
        let maker = Deferred { src: src.clone(), ilo, ihi, voxel, band, base, defer };
        let (c0, c1) = (chunk_of(ilo), chunk_of(ihi));
        let mut coords = Vec::new();
        for cz in c0[2]..=c1[2] {
            for cy in c0[1]..=c1[1] {
                for cx in c0[0]..=c1[0] {
                    coords.push([cx, cy, cz]);
                }
            }
        }
        let at = |i: [i32; 3]| Vec3::new(i[0] as f32, i[1] as f32, i[2] as f32) * voxel;
        enum Made {
            Absent,
            Pending(Chunk),
            Ready(Option<Chunk>),
        }
        let made = par_map(coords.len(), |k| {
            let c = coords[k];
            let b = [c[0] * CHUNK, c[1] * CHUNK, c[2] * CHUNK];
            let e = [b[0] + CHUNK - 1, b[1] + CHUNK - 1, b[2] + CHUNK - 1];
            if maker.deferred(c) {
                return Made::Pending(Chunk::Uniform(-band));
            }
            let s = [0, 1, 2].map(|k| b[k].max(ilo[k]));
            let ec = [0, 1, 2].map(|k| e[k].min(ihi[k]));
            match src.classify(at(s), at(ec), band) {
                BlockClass::Air => return Made::Absent,
                BlockClass::Solid if s == b && ec == e => return Made::Ready(Some(Chunk::Uniform(-band))),
                _ => {}
            }
            if near(c) {
                return Made::Ready(maker.exact(c).0);
            }
            // The stand-in, from the generator's own samples.
            let n = LATTICE_N;
            let (mut dist, mut color) = (Vec::with_capacity(n * n * n), Vec::with_capacity(n * n * n));
            let mut scratch = S::Scratch::default();
            for z in 0..n {
                for y in 0..n {
                    for x in 0..n {
                        let st = LATTICE_STRIDE as i32;
                        let i = [b[0] + x as i32 * st, b[1] + y as i32 * st, b[2] + z as i32 * st];
                        let inside = (0..3).all(|k| i[k] >= ilo[k] && i[k] <= ihi[k]);
                        let (d, col) = match inside.then(|| src.sample(at(i), band, &mut scratch)).flatten() {
                            Some((d, col)) => (d.clamp(-band, band), col),
                            None => (band, base),
                        };
                        dist.push(d);
                        color.push(col);
                    }
                }
            }
            Made::Pending(Chunk::Lattice(std::sync::Arc::new(Lattice::new(dist, color))))
        });
        for (c, m) in coords.into_iter().zip(made) {
            match m {
                Made::Absent | Made::Ready(None) => {}
                Made::Ready(Some(ch)) => {
                    field.chunks.insert(c, ch);
                }
                Made::Pending(ch) => {
                    field.chunks.insert(c, ch);
                    field.pending.insert(c);
                }
            }
        }
        field.generated = true;
        field.source = Some(Source(std::sync::Arc::new(maker)));
        field
    }

    /// The source [`Self::generate_deferring`] would give a field filled over
    /// `[min, max]` from `src`, for one whose pending chunks came from a file.
    pub fn generate_source<S: VoxelSource + Send + Sync + 'static>(
        voxel: f32,
        min: Vec3,
        max: Vec3,
        src: std::sync::Arc<S>,
    ) -> std::sync::Arc<dyn PendingSource> {
        Self::generate_source_for(voxel, min, max, src, true)
    }

    /// The source [`Self::generate_sourced`] gives a field filled over
    /// `[min, max]` from `src`, deferring or not.
    pub fn generate_source_for<S: VoxelSource + Send + Sync + 'static>(
        voxel: f32,
        min: Vec3,
        max: Vec3,
        src: std::sync::Arc<S>,
        defer: bool,
    ) -> std::sync::Arc<dyn PendingSource> {
        let field = Self::new(voxel.clamp(0.25, 16.0));
        let (voxel, band, base) = (field.voxel, field.band(), field.base_color);
        let lo = (min - Vec3::splat(band + voxel)) / voxel;
        let hi = (max + Vec3::splat(band + voxel)) / voxel;
        let ilo = [lo.x.floor() as i32, lo.y.floor() as i32, lo.z.floor() as i32];
        let ihi = [hi.x.ceil() as i32, hi.y.ceil() as i32, hi.z.ceil() as i32];
        std::sync::Arc::new(Deferred { src, ilo, ihi, voxel, band, base, defer })
    }

    fn generate_with(
        voxel: f32,
        min: Vec3,
        max: Vec3,
        src: &impl VoxelSource,
        defer: bool,
    ) -> (Self, ([i32; 3], [i32; 3])) {
        let mut field = Self::new(voxel.clamp(0.25, 16.0));
        let (voxel, band) = (field.voxel, field.band());
        let lo = (min - Vec3::splat(band + voxel)) / voxel;
        let hi = (max + Vec3::splat(band + voxel)) / voxel;
        let ilo = [lo.x.floor() as i32, lo.y.floor() as i32, lo.z.floor() as i32];
        let ihi = [hi.x.ceil() as i32, hi.y.ceil() as i32, hi.z.ceil() as i32];
        let (c0, c1) = (chunk_of(ilo), chunk_of(ihi));
        let mut coords = Vec::new();
        for cz in c0[2]..=c1[2] {
            for cy in c0[1]..=c1[1] {
                for cx in c0[0]..=c1[0] {
                    coords.push([cx, cy, cz]);
                }
            }
        }
        let base = field.base_color;
        let at = |i: [i32; 3]| Vec3::new(i[0] as f32, i[1] as f32, i[2] as f32) * voxel;
        let chunks = par_map(coords.len(), |k| {
            let c = coords[k];
            let (s, e) = ([c[0] * CHUNK, c[1] * CHUNK, c[2] * CHUNK], [c[0] * CHUNK + CHUNK - 1, c[1] * CHUNK + CHUNK - 1, c[2] * CHUNK + CHUNK - 1]);
            if defer && src.defer(at(s), at(e), band) {
                return Err(());
            }
            Ok(gen_chunk(c, ilo, ihi, voxel, band, base, src))
        });
        let mut touched = Vec::new();
        for (c, chunk) in coords.into_iter().zip(chunks) {
            let Ok(chunk) = chunk else {
                field.chunks.insert(c, Chunk::Uniform(-band));
                field.pending.insert(c);
                continue;
            };
            if let Some(chunk) = chunk {
                if matches!(chunk, Chunk::Data(_)) {
                    touched.push(c);
                }
                field.chunks.insert(c, chunk);
            }
        }
        // As `fill_with_rgba`: project back onto 1-Lipschitz, then collapse what
        // came out uniform. The generator's own writes, not edits.
        field.quiet = true;
        field.renormalize(&touched);
        field.compact(&touched);
        field.quiet = false;
        field.generated = true;
        (field, (ilo, ihi))
    }

    /// How many chunks are not generated yet.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// The chunks not generated yet within the world box `lo..hi`.
    pub fn pending_in_box(&self, lo: Vec3, hi: Vec3) -> Vec<[i32; 3]> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        self.chunks_in_world_box(lo, hi).into_iter().filter(|c| self.pending.contains(c)).collect()
    }

    /// How far along a ray from `ro` (along unit `rd`) it first comes within
    /// `margin` of a chunk not generated yet, if it does within `max_t`.
    ///
    /// A ray read off this field reads only the voxels along it, so where
    /// this is `None` what [`Self::raycast`] answers over that stretch is
    /// final. Where it is `Some`, the ray crossed stand-in ground, and the
    /// ground made there later can stand where the stand-in had air.
    pub fn pending_along(&self, ro: Vec3, rd: Vec3, max_t: f32, margin: f32) -> Option<f32> {
        if self.pending.is_empty() || max_t.is_nan() || max_t < 0.0 {
            return None;
        }
        let rd = rd.normalize_or_zero();
        // A box round each stretch of the ray, a quarter of a chunk long,
        // holds that stretch and everything within `margin` of it.
        let step = CHUNK as f32 * self.voxel * 0.25;
        let half = Vec3::splat(step * 0.5 + margin.max(0.0));
        let mut t = 0.0f32;
        loop {
            let mid = (t + step * 0.5).min(max_t);
            let p = ro + rd * mid;
            if self.chunks_in_world_box(p - half, p + half).iter().any(|c| self.pending.contains(c)) {
                return Some(t);
            }
            t += step;
            if t > max_t {
                return None;
            }
        }
    }

    /// What makes this field's pending chunks, for running it off this thread:
    /// hand its answers to [`Self::adopt_generated`].
    pub fn pending_source(&self) -> Option<std::sync::Arc<dyn PendingSource>> {
        self.source.as_ref().map(|s| s.0.clone())
    }

    /// What each relief layer of the generator that made this field adds to
    /// the ground's height in the direction of `p` (field-local): the
    /// generated ground, before any edit. None for a field no planet
    /// generator made, or one loaded without the recipe to make it again.
    pub fn relief_layers(&self, p: Vec3) -> Option<crate::relief::ReliefLayers> {
        self.source.as_ref()?.0.relief_layers(p)
    }

    /// Give this field the source of its pending chunks: one loaded from a file
    /// knows which chunks are pending but not how to make them.
    pub fn set_pending_source(&mut self, source: std::sync::Arc<dyn PendingSource>) {
        self.source = Some(Source(source));
    }

    /// May chunk `c` be put away ([`Self::evict`])? A generated field's chunk
    /// that no edit has touched, holding data, with a source to make it again
    /// and a recipe its saves carry (a save of the whole field could not say
    /// what an evicted chunk was).
    pub fn evictable(&self, c: [i32; 3]) -> bool {
        self.generated
            && self.source.is_some()
            && self.spec.is_some()
            && !self.edited.contains(&c)
            && !self.pending.contains(&c)
            && matches!(self.chunks.get(&c), Some(Chunk::Data(_)))
    }

    /// Put these chunks away, where [`Self::evictable`]: each is replaced by a
    /// coarse stand-in of it, a few KB, and listed as pending, so that a write,
    /// [`Self::realize`] or a worker making it ([`Self::pending_source`],
    /// [`Self::adopt_generated`]) brings it back exactly as it was. A planet
    /// kilometres across keeps the ground near the player and stand-ins for
    /// the rest. Returns what changed, for [`Self::apply_evictions`] on the
    /// field's copies.
    pub fn evict(&mut self, coords: &[[i32; 3]]) -> Vec<Eviction> {
        let mut out = Vec::new();
        for &c in coords {
            if !self.evictable(c) {
                continue;
            }
            let b = [c[0] * CHUNK, c[1] * CHUNK, c[2] * CHUNK];
            let n = LATTICE_N;
            let (mut dist, mut color) = (Vec::with_capacity(n * n * n), Vec::with_capacity(n * n * n));
            for z in 0..n {
                for y in 0..n {
                    for x in 0..n {
                        let s = LATTICE_STRIDE as i32;
                        let i = [b[0] + x as i32 * s, b[1] + y as i32 * s, b[2] + z as i32 * s];
                        dist.push(self.voxel_at(i));
                        color.push(self.color_at(i));
                    }
                }
            }
            let new = Chunk::Lattice(std::sync::Arc::new(Lattice::new(dist, color)));
            if let Some(old) = self.chunks.insert(c, new.clone()) {
                self.pending.insert(c);
                out.push(Eviction { c, old, new });
            }
        }
        out
    }

    /// Put away in this copy the chunks another copy of the field put away,
    /// where this one still holds what that one did: the play session's
    /// snapshot and the physics sim's copy share the field's chunks, so a
    /// chunk is freed only once every copy lets go of it. A chunk this copy has
    /// written since is its own, and stays.
    pub fn apply_evictions(&mut self, evictions: &[Eviction]) {
        for ev in evictions {
            let same = match (self.chunks.get(&ev.c), &ev.old) {
                (Some(Chunk::Data(a)), Chunk::Data(b)) => std::sync::Arc::ptr_eq(a, b),
                _ => false,
            };
            if same {
                self.chunks.insert(ev.c, ev.new.clone());
                self.pending.insert(ev.c);
            }
        }
    }

    /// How many chunks hold their voxels at full detail, and how many are put
    /// away and stand in as coarse lattices: one pass over the table, for a
    /// count a game reads (`perf.counts().fieldChunks` / `fieldStandIns`).
    /// Solid and empty chunks that store one value are neither.
    pub fn residency(&self) -> (usize, usize) {
        self.chunks.values().fold((0, 0), |(data, standins), c| match c {
            Chunk::Data(_) => (data + 1, standins),
            Chunk::Lattice(_) => (data, standins + 1),
            Chunk::Uniform(_) => (data, standins),
        })
    }

    /// How many chunks are put away, standing in as lattices.
    pub fn evicted_count(&self) -> usize {
        self.chunks.values().filter(|c| matches!(c, Chunk::Lattice(_))).count()
    }

    /// Is chunk `c` put away ([`Self::evict`])?
    pub fn is_evicted(&self, c: [i32; 3]) -> bool {
        matches!(self.chunks.get(&c), Some(Chunk::Lattice(_)))
    }

    /// Generate these pending chunks now, on this thread's workers. Returns the
    /// chunks that changed, for a remesh and a collider copy.
    pub fn realize(&mut self, coords: &[[i32; 3]]) -> Vec<[i32; 3]> {
        let want: Vec<[i32; 3]> = coords.iter().copied().filter(|c| self.pending.contains(c)).collect();
        let Some(src) = self.pending_source() else { return Vec::new() };
        let made = par_map(want.len(), |k| src.generate(want[k]));
        self.adopt_generated(want.into_iter().zip(made).collect())
    }

    /// Take chunks a [`PendingSource`] made, wherever it ran. One that is no
    /// longer pending (an edit made it in the meantime) is dropped, since the
    /// edit is newer. Returns the chunks that changed.
    pub fn adopt_generated(&mut self, made: Vec<([i32; 3], Generated)>) -> Vec<[i32; 3]> {
        let mut touched = Vec::new();
        for (c, g) in made {
            if !self.pending.remove(&c) {
                continue;
            }
            match g.0 {
                Some(chunk) => {
                    self.chunks.insert(c, chunk);
                }
                None => {
                    self.chunks.remove(&c);
                }
            }
            self.note_changed([c[0] * CHUNK, c[1] * CHUNK, c[2] * CHUNK]);
            self.note_changed([c[0] * CHUNK + CHUNK - 1, c[1] * CHUNK + CHUNK - 1, c[2] * CHUNK + CHUNK - 1]);
            self.stamp_chunk(c);
            touched.push(c);
        }
        // A neighbour's mesh reads a layer into a made chunk, so it changes too.
        let mut region = touched.clone();
        for c in &touched {
            for d in 0..27 {
                region.push([c[0] + d % 3 - 1, c[1] + d / 3 % 3 - 1, c[2] + d / 9 - 1]);
            }
        }
        region.sort_unstable();
        region.dedup();
        region.retain(|c| self.chunks.contains_key(c));
        region
    }

    /// Generate, on this thread, the pending chunks a write over voxels
    /// `lo..=hi` reads or writes, with the voxels its projection can reach.
    fn realize_voxels(&mut self, lo: [i32; 3], hi: [i32; 3]) {
        if self.pending.is_empty() {
            return;
        }
        let m = 8;
        let (c0, c1) = (chunk_of([lo[0] - m, lo[1] - m, lo[2] - m]), chunk_of([hi[0] + m, hi[1] + m, hi[2] + m]));
        let mut want = Vec::new();
        for z in c0[2]..=c1[2] {
            for y in c0[1]..=c1[1] {
                for x in c0[0]..=c1[0] {
                    if self.pending.contains(&[x, y, z]) {
                        want.push([x, y, z]);
                    }
                }
            }
        }
        if !want.is_empty() {
            self.realize(&want);
        }
    }

    /// [`Self::realize`] from inside a write, with no projection: the write in
    /// progress runs its own.
    fn realize_now(&mut self, coords: &[[i32; 3]]) {
        let Some(src) = self.pending_source() else {
            for c in coords {
                self.pending.remove(c);
            }
            return;
        };
        for &c in coords {
            if self.pending.remove(&c) {
                self.stamp_chunk(c);
                match src.generate(c).0 {
                    Some(chunk) => {
                        self.chunks.insert(c, chunk);
                    }
                    None => {
                        self.chunks.remove(&c);
                    }
                }
            }
        }
    }

    /// Collapse fully-saturated chunks to sentinels. Called automatically by the brushes;
    /// exposed for bulk writers that use [`Self::write_voxel`] directly.
    pub fn compact_all(&mut self) {
        let coords: Vec<[i32; 3]> = self.chunks.keys().copied().collect();
        self.compact(&coords);
    }

    /// Bulk-copy a voxel box into flat scratch buffers, `dim³`, x-fastest, from `lo`.
    ///
    /// This exists for one reason: **speed**. Sampling through [`Self::voxel_at`] costs a
    /// HashMap lookup per voxel, and the mesher needs ~48 per vertex for the gradient
    /// alone — measured at 11 ms/chunk, 11× over budget. Here the ≤27 overlapping chunks
    /// are visited once each and their rows copied, so the mesher's inner loops become
    /// array indexing. Same values, same global-voxel addressing, no lookups.
    pub fn gather(&self, lo: [i32; 3], dim: usize, dist: &mut Vec<f32>, color: &mut Vec<[u8; 4]>) {
        let band = self.band();
        dist.clear();
        dist.resize(dim * dim * dim, band);
        color.clear();
        color.resize(dim * dim * dim, self.base_color);
        let hi = [lo[0] + dim as i32 - 1, lo[1] + dim as i32 - 1, lo[2] + dim as i32 - 1];
        let (c0, c1) = (chunk_of(lo), chunk_of(hi));
        for cz in c0[2]..=c1[2] {
            for cy in c0[1]..=c1[1] {
                for cx in c0[0]..=c1[0] {
                    let cc = [cx, cy, cz];
                    let (bx, by, bz) = (cx * CHUNK, cy * CHUNK, cz * CHUNK);
                    let sx = lo[0].max(bx);
                    let sy = lo[1].max(by);
                    let sz = lo[2].max(bz);
                    let ex = hi[0].min(bx + CHUNK - 1);
                    let ey = hi[1].min(by + CHUNK - 1);
                    let ez = hi[2].min(bz + CHUNK - 1);
                    if sx > ex || sy > ey || sz > ez {
                        continue;
                    }
                    match self.chunks.get(&cc) {
                        // Absent regions already hold the right constant from `resize`:
                        // the sparse store paying off in the hot loop, not just in RAM.
                        None => {}
                        Some(Chunk::Uniform(v)) => {
                            for z in sz..=ez {
                                for y in sy..=ey {
                                    let di = ((z - lo[2]) as usize * dim + (y - lo[1]) as usize) * dim;
                                    let a = di + (sx - lo[0]) as usize;
                                    let b = di + (ex - lo[0]) as usize;
                                    dist[a..=b].fill(*v);
                                }
                            }
                        }
                        Some(Chunk::Lattice(l)) => {
                            for z in sz..=ez {
                                for y in sy..=ey {
                                    for x in sx..=ex {
                                        let di = ((z - lo[2]) as usize * dim + (y - lo[1]) as usize) * dim + (x - lo[0]) as usize;
                                        let li = local_of([x, y, z]);
                                        dist[di] = l.dist(li);
                                        color[di] = l.color(li);
                                    }
                                }
                            }
                        }
                        Some(Chunk::Data(d)) => {
                            let at = ((sz - lo[2]) as usize * dim + (sy - lo[1]) as usize) * dim + (sx - lo[0]) as usize;
                            d.copy_box(
                                [(sx - bx) as usize, (sy - by) as usize, (sz - bz) as usize],
                                [(ex - bx) as usize, (ey - by) as usize, (ez - bz) as usize],
                                dim,
                                at,
                                dist,
                                color,
                                band,
                                self.base_color,
                            );
                        }
                    }
                }
            }
        }
    }

    // ---- raycast ------------------------------------------------------------

    /// First surface hit along a ray, or `None`. Used by the sculpt brush (replacing the
    /// dense grid's raycast) and available to physics.
    ///
    /// Sphere-traces the trilinear field at half-steps (the field is not perfectly
    /// 1-Lipschitz — see `renormalize`). The band clamp caps each step at `band`, which
    /// costs a few extra steps through open air and buys the sparse store — a trade the
    /// dense field could not make.
    pub fn raycast(&self, ro: Vec3, rd: Vec3, max_t: f32) -> Option<Vec3> {
        let rd = rd.normalize_or_zero();
        if rd == Vec3::ZERO {
            return None;
        }
        let eps = self.voxel * 0.05;
        let mut t = 0.0f32;
        // If we start inside solid there is no "first surface" ahead to speak of.
        if self.d(ro) < 0.0 {
            return None;
        }
        for _ in 0..2048 {
            if t > max_t {
                return None;
            }
            let p = ro + rd * t;
            let d = self.d(p);
            if d < eps {
                // Bracket the crossing, then bisect onto it. A step that overshot
                // into solid has its bracket behind it. One that stopped just short,
                // within `eps` but still outside, has not crossed yet: bisecting a
                // bracket whose far end was outside never moved that end, and the
                // hit came back up to `eps` short of the surface. That is 2.5 cm at
                // half-metre voxels, so flattened ground read 2-4 cm proud of where
                // it lay, pass after pass. So the crossing is first found ahead, in
                // small steps; a ray that grazes the surface without crossing it
                // marches on.
                let (mut a, mut b) = (t - self.voxel.max(d.abs()), t);
                if d >= 0.0 {
                    let step = self.voxel * 0.05;
                    let mut ahead = t;
                    let mut crossed = false;
                    for _ in 0..40 {
                        a = ahead;
                        ahead += step;
                        if self.d(ro + rd * ahead) < 0.0 {
                            crossed = true;
                            break;
                        }
                    }
                    if !crossed {
                        t = ahead;
                        continue;
                    }
                    b = ahead;
                }
                for _ in 0..24 {
                    let m = 0.5 * (a + b);
                    if self.d(ro + rd * m) < 0.0 {
                        b = m;
                    } else {
                        a = m;
                    }
                }
                return Some(ro + rd * b);
            }
            // Step a fraction of the reported distance. Sphere tracing assumes
            // |∇d| ≤ 1; `fill_slab` and the CSG Raise/Lower hold that exactly, but the
            // Smooth/Flatten blends can still leave ~2-5 locally (see
            // `brush_writes_keep_the_field_1_lipschitz`), and a full-length step there
            // would sail through the surface. Halving costs a few iterations and makes
            // the march robust to the field it actually has rather than the one it
            // wishes it had.
            t += (d * 0.5).max(self.voxel * 0.25);
        }
        None
    }

    /// How far along a ray it first comes within `margin` of the surface, or
    /// `None` when it never does within `max_t`. `Some(0.0)` when it starts
    /// that close.
    ///
    /// What a collider asks before an exact test against geometry drawn from
    /// this field: a mesh built from it sits within about half a voxel of the
    /// surface, so a ray that never comes within a voxel of the surface cannot
    /// touch the mesh either, and one that does is worth testing from there.
    /// The plain [`raycast`](Self::raycast) answers the surface itself, and a ray
    /// grazing a bump passed over the field's surface while clipping the mesh.
    pub fn raycast_within(&self, ro: Vec3, rd: Vec3, max_t: f32, margin: f32) -> Option<f32> {
        let rd = rd.normalize_or_zero();
        if rd == Vec3::ZERO {
            return None;
        }
        let mut t = 0.0f32;
        for _ in 0..2048 {
            if t > max_t {
                return None;
            }
            let d = self.d(ro + rd * t) - margin;
            if d < 0.0 {
                return Some(t);
            }
            // Half steps, for the same reason `raycast` takes them.
            t += (d * 0.5).max(self.voxel * 0.25);
        }
        None
    }

    // ---- migration ----------------------------------------------------------

    /// Import a dense [`crate::mesh2sdf::BakedSdf`] (a legacy `.tfield`) into the sparse
    /// store, resampling onto this field's voxel lattice.
    ///
    /// Existing projects must just open. The dense grid's values are trilinearly
    /// resampled and band-clamped; uniform regions collapse. a 192 MB field imports to
    /// single-digit MB precisely because everything outside the band was never worth
    /// storing.
    pub fn from_dense(baked: &crate::mesh2sdf::BakedSdf, voxel: f32) -> Self {
        let mut f = Self::new(voxel);
        let half = Vec3::from(baked.half_extent);
        let center = Vec3::from(baked.center);
        let lo = center - half;
        let ilo = [
            (lo.x / voxel).floor() as i32,
            (lo.y / voxel).floor() as i32,
            (lo.z / voxel).floor() as i32,
        ];
        let ihi = [
            ((lo.x + 2.0 * half.x) / voxel).ceil() as i32,
            ((lo.y + 2.0 * half.y) / voxel).ceil() as i32,
            ((lo.z + 2.0 * half.z) / voxel).ceil() as i32,
        ];
        // Full import skips air (a fresh chunk is already `Uniform(+band)` air) so the
        // field stays sparse — only the surface band is materialized.
        f.resample_dense(baked, ilo, ihi, false);
        f
    }

    /// Re-sample the dense field over a world-space AABB, rewriting only the voxels inside
    /// it — the regional counterpart of [`from_dense`], for live editing. A brush dab moves
    /// a small box of the dense authority (which stays the source of truth for physics/atlas
    /// /save); this re-derives only the chunks overlapping that box so the render mesh keeps
    /// up without paying a full-field resample per dab. Returns the touched chunk coords
    /// (the remesh set). `min`/`max` are world coordinates in the dense field's frame.
    pub fn refresh_from_dense_region(
        &mut self,
        baked: &crate::mesh2sdf::BakedSdf,
        min: Vec3,
        max: Vec3,
    ) -> Vec<[i32; 3]> {
        // Pad by a voxel so the box's own rim + the mesher's apron are re-derived too.
        let v = self.voxel;
        let ilo = [
            (min.x / v).floor() as i32 - 1,
            (min.y / v).floor() as i32 - 1,
            (min.z / v).floor() as i32 - 1,
        ];
        let ihi = [
            (max.x / v).ceil() as i32 + 1,
            (max.y / v).ceil() as i32 + 1,
            (max.z / v).ceil() as i32 + 1,
        ];
        // Regional refresh writes air (a dig turned solid into air — the voxels that were
        // rock must be erased, or the old surface lingers) but only over already-touched
        // chunks; empty ones compact away.
        self.resample_dense(baked, ilo, ihi, true)
    }

    /// Shared core of [`from_dense`] / [`refresh_from_dense_region`]: trilinearly resample
    /// the dense field over the inclusive voxel-index box `[ilo, ihi]`, write each voxel,
    /// and compact. `write_air` distinguishes the two callers (see their comments). Returns
    /// the touched chunk coords.
    fn resample_dense(
        &mut self,
        baked: &crate::mesh2sdf::BakedSdf,
        ilo: [i32; 3],
        ihi: [i32; 3],
        write_air: bool,
    ) -> Vec<[i32; 3]> {
        let voxel = self.voxel;
        let band = self.band();
        let [w, h, d] = baked.dims;
        let lo = Vec3::from(baked.center) - Vec3::from(baked.half_extent);
        let vs = Vec3::new(
            2.0 * baked.half_extent[0] / (w.max(2) - 1) as f32,
            2.0 * baked.half_extent[1] / (h.max(2) - 1) as f32,
            2.0 * baked.half_extent[2] / (d.max(2) - 1) as f32,
        );
        let sample = |p: Vec3| -> (f32, [u8; 4]) {
            let g = (p - lo) / vs;
            let b = [
                (g.x.floor() as i32).clamp(0, w as i32 - 1),
                (g.y.floor() as i32).clamp(0, h as i32 - 1),
                (g.z.floor() as i32).clamp(0, d as i32 - 1),
            ];
            let fr = Vec3::new(g.x - b[0] as f32, g.y - b[1] as f32, g.z - b[2] as f32)
                .clamp(Vec3::ZERO, Vec3::ONE);
            let at = |dx: i32, dy: i32, dz: i32| {
                let x = (b[0] + dx).clamp(0, w as i32 - 1) as u32;
                let y = (b[1] + dy).clamp(0, h as i32 - 1) as u32;
                let z = (b[2] + dz).clamp(0, d as i32 - 1) as u32;
                ((z * h + y) * w + x) as usize
            };
            let l = |a: f32, b: f32, t: f32| a + (b - a) * t;
            let c = |dx, dy, dz| baked.distance[at(dx, dy, dz)];
            let x00 = l(c(0, 0, 0), c(1, 0, 0), fr.x);
            let x10 = l(c(0, 1, 0), c(1, 1, 0), fr.x);
            let x01 = l(c(0, 0, 1), c(1, 0, 1), fr.x);
            let x11 = l(c(0, 1, 1), c(1, 1, 1), fr.x);
            (l(l(x00, x10, fr.y), l(x01, x11, fr.y), fr.z), baked.color[at(0, 0, 0)])
        };
        let mut touched = Vec::new();
        for iz in ilo[2]..=ihi[2] {
            for iy in ilo[1]..=ihi[1] {
                for ix in ilo[0]..=ihi[0] {
                    let p = Vec3::new(ix as f32, iy as f32, iz as f32) * voxel;
                    let (dv, col) = sample(p);
                    // Skip far-from-surface AIR only — never far-from-surface solid. A fresh
                    // chunk starts as `Uniform(+band)` air, so skipping air writes what's
                    // already there; skipping deep solid (`dv <= -band`) left rock reading as
                    // air and the import became a hollow shell (a spurious inner surface a
                    // band below the real one — meshed vertices sat -0.935 units inside the
                    // dense field). Deep-solid voxels cost nothing: `compact` collapses a
                    // saturated chunk to a `Uniform(-band)` sentinel. (Clamping against the
                    // source box SDF was tried and made it worse: 4.8% -> 18.5%.)
                    if dv >= band {
                        // Regional refresh: overwrite air so a DIG (solid→air) actually
                        // erases the old surface. Full import: skip — the chunk is already
                        // air and writing would materialize it and defeat sparsity.
                        if write_air {
                            self.set_voxel([ix, iy, iz], band, Some(col));
                            touched.push(chunk_of([ix, iy, iz]));
                        }
                        continue;
                    }
                    self.set_voxel([ix, iy, iz], dv, Some(col));
                    touched.push(chunk_of([ix, iy, iz]));
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        self.compact(&touched);
        touched
    }

    // ---- whole-field ops (the Fill tools) -------------------------------------

    /// Recolor every stored voxel (and the base colour) — "fill terrain with this
    /// color". Leaves shape and painted texture slots (alpha) alone.
    pub fn fill_color(&mut self, color: [f32; 3]) {
        let rgb = [
            (color[0] * 255.0).round().clamp(0.0, 255.0) as u8,
            (color[1] * 255.0).round().clamp(0.0, 255.0) as u8,
            (color[2] * 255.0).round().clamp(0.0, 255.0) as u8,
        ];
        self.base_color = [rgb[0], rgb[1], rgb[2], self.base_color[3]];
        self.edited.extend(self.chunks.keys().copied());
        for (c, ch) in self.chunks.iter_mut() {
            if let Chunk::Data(d) = ch {
                let before = d.fine_mask();
                std::sync::Arc::make_mut(d).map_colors(|v| [rgb[0], rgb[1], rgb[2], v[3]]);
                if before != 0 {
                    *self.fine_dirty.entry(*c).or_insert(0) |= before;
                }
            }
        }
    }

    /// Fill the whole terrain with a texture palette `slot` (1-based; 0 = untextured).
    /// The slot rides the colour alpha channel — same convention as the dense field
    /// and the splat shader. Leaves shape + RGB tint.
    pub fn fill_texture(&mut self, slot: u8) {
        self.base_color[3] = slot;
        self.edited.extend(self.chunks.keys().copied());
        // Every sub-voxel takes the slot too, so every page folds away.
        for (c, ch) in self.chunks.iter_mut() {
            if let Chunk::Data(d) = ch {
                let before = d.fine_mask();
                std::sync::Arc::make_mut(d).map_colors(|v| [v[0], v[1], v[2], slot]);
                if before != 0 {
                    *self.fine_dirty.entry(*c).or_insert(0) |= before;
                }
            }
        }
    }

    /// Paint a texture palette `slot` (alpha channel) over near-surface voxels inside
    /// the brush ball. Mirrors the dense [`crate::Terrain::paint_texture`].
    pub fn paint_texture(&mut self, center: Vec3, radius: f32, slot: u8) -> Vec<[i32; 3]> {
        self.paint_slot(center, radius, slot, None)
    }

    /// [`paint_texture`](Self::paint_texture) through a brush profile. A voxel
    /// holds one slot, so a soft rim cannot hold a share of one: past the hard
    /// core each voxel takes the slot with the profile's weight as its chance,
    /// drawn from its own position, so the edge is ragged at the voxel scale
    /// rather than a staircase, the palette's edge blend smooths what is left,
    /// and the same dab twice paints the same voxels.
    pub fn paint_texture_with(&mut self, center: Vec3, radius: f32, slot: u8, profile: crate::BrushProfile) -> Vec<[i32; 3]> {
        self.paint_slot(center, radius, slot, Some(profile))
    }

    /// The one write path of both texture brushes. With the fine paint on
    /// ([`Self::set_fine_paint`]) it paints the voxels as ever, so meshes,
    /// edges and every coarse reader agree with it, unless the dab is under
    /// half a voxel across, and then the sub-voxels of the ball
    /// ([`Self::paint_fine`]). The chunks returned are those whose voxels
    /// it wrote: a dab that painted only sub-voxels re-meshes nothing, and
    /// says what it did through [`Self::take_fine_dirty`].
    fn paint_slot(&mut self, center: Vec3, radius: f32, slot: u8, profile: Option<crate::BrushProfile>) -> Vec<[i32; 3]> {
        let (lo, hi) = self.voxel_range(center, radius);
        self.realize_voxels(lo, hi);
        let band = self.band();
        let mut touched = Vec::new();
        let voxels = self.fine_paint == 0 || radius >= 0.5 * self.voxel;
        let fine = self.fine_paint != 0 || self.fine_factor != 0;
        // What the sub-voxels the brush leaves alone read now: each voxel it
        // paints writes through to its whole cube of them, and those outside
        // the dab's own shape are given this back.
        let kept = if fine && voxels { self.fine_misses(center, radius, profile) } else { Vec::new() };
        for iz in lo[2]..=hi[2] {
            if !voxels {
                break;
            }
            for iy in lo[1]..=hi[1] {
                for ix in lo[0]..=hi[0] {
                    let p = Vec3::new(ix as f32, iy as f32, iz as f32) * self.voxel;
                    let dist = (p - center).length();
                    if dist > radius {
                        continue;
                    }
                    if let Some(profile) = profile
                        && voxel_chance([ix, iy, iz]) >= profile.weight(dist, radius)
                    {
                        continue;
                    }
                    // Only near the surface — the band is all anyone can ever see.
                    let d = self.voxel_at([ix, iy, iz]);
                    if d.abs() > band {
                        continue;
                    }
                    let mut c = self.color_at([ix, iy, iz]);
                    if c[3] == slot {
                        continue;
                    }
                    c[3] = slot;
                    self.set_voxel([ix, iy, iz], d, Some(c));
                    touched.push(chunk_of([ix, iy, iz]));
                }
            }
        }
        if fine {
            self.paint_fine(center, radius, slot, profile, &kept);
        }
        touched.sort_unstable();
        touched.dedup();
        touched
    }

    /// The sub-voxels a fine dab weighs, and how: within `radius` plus a
    /// voxel of `center` and in the band, each is `Some(true)` where the dab
    /// paints it (inside the radius and, past the profile's hard core, by the
    /// same chance a voxel takes, drawn from the sub-voxel's own position)
    /// and `Some(false)` where it does not; `None` is not the dab's at all.
    #[inline]
    fn fine_hit(&self, j: [i32; 3], step: f32, center: Vec3, radius: f32, profile: Option<crate::BrushProfile>) -> Option<bool> {
        let p = Vec3::new(j[0] as f32, j[1] as f32, j[2] as f32) * step;
        let dist = (p - center).length();
        if dist > radius + self.voxel || self.d(p).abs() > self.band() {
            return None;
        }
        Some(dist <= radius && profile.is_none_or(|profile| voxel_chance(j) < profile.weight(dist, radius)))
    }

    /// The box of sub-voxels at `step` a fine dab weighs.
    fn fine_box(&self, center: Vec3, radius: f32, step: f32) -> ([i32; 3], [i32; 3]) {
        let r = radius + self.voxel;
        let (lo, hi) = ((center - Vec3::splat(r)) / step, (center + Vec3::splat(r)) / step);
        (
            [lo.x.floor() as i32, lo.y.floor() as i32, lo.z.floor() as i32],
            [hi.x.ceil() as i32, hi.y.ceil() as i32, hi.z.ceil() as i32],
        )
    }

    /// The factor a fine dab paints at: the field's, on; its pages', off.
    fn fine_dab_factor(&self) -> u8 {
        if self.fine_paint != 0 { self.fine_paint } else { self.fine_factor }
    }

    /// Every sub-voxel a dab weighs and leaves alone, with what it reads
    /// before the dab: what [`Self::paint_fine`] gives back to any the
    /// dab's voxels spill onto.
    fn fine_misses(&self, center: Vec3, radius: f32, profile: Option<crate::BrushProfile>) -> Vec<([i32; 3], u8)> {
        let f = self.fine_dab_factor();
        let step = self.voxel / f as f32;
        let n = CHUNK * f as i32;
        let (lo, hi) = self.fine_box(center, radius, step);
        let mut out = Vec::new();
        for jz in lo[2]..=hi[2] {
            for jy in lo[1]..=hi[1] {
                for jx in lo[0]..=hi[0] {
                    let j = [jx, jy, jz];
                    if self.fine_hit(j, step, center, radius, profile) == Some(false) {
                        let c = [jx.div_euclid(n), jy.div_euclid(n), jz.div_euclid(n)];
                        let sub = [jx.rem_euclid(n) as usize, jy.rem_euclid(n) as usize, jz.rem_euclid(n) as usize];
                        out.push((j, self.fine_read(c, sub, f)));
                    }
                }
            }
        }
        out
    }

    /// The fine half of a texture dab. Every sub-voxel the dab paints
    /// ([`Self::fine_hit`]) takes the slot, and every one it weighs and
    /// leaves alone reads what it did before the dab (`kept`, from
    /// [`Self::fine_misses`]), so the painted shape is the sub-voxels' and
    /// not the cubes of the voxels painted beside it. The same dab twice
    /// paints the same sub-voxels. A block gets a page only where one of its
    /// sub-voxels has to differ from what its voxels say; with the fine
    /// paint off, only the pages there already are kept in step.
    fn paint_fine(&mut self, center: Vec3, radius: f32, slot: u8, profile: Option<crate::BrushProfile>, kept: &[([i32; 3], u8)]) {
        let make = self.fine_paint != 0;
        let f = self.fine_dab_factor();
        let step = self.voxel / f as f32;
        let n = CHUNK * f as i32;
        let (lo, hi) = self.fine_box(center, radius, step);
        let set = |field: &mut Self, j: [i32; 3], want: u8| {
            let c = [j[0].div_euclid(n), j[1].div_euclid(n), j[2].div_euclid(n)];
            let sub = [j[0].rem_euclid(n) as usize, j[1].rem_euclid(n) as usize, j[2].rem_euclid(n) as usize];
            if field.fine_read(c, sub, f) == want {
                return;
            }
            if !make && !matches!(field.chunks.get(&c), Some(Chunk::Data(d)) if d.fine_slot(sub, f).is_some()) {
                return;
            }
            if field.data_mut(c).set_fine_slot(f, sub, want) {
                field.note_fine(c, 1 << crate::chunk_data::fine_block(sub, f));
            }
        };
        for jz in lo[2]..=hi[2] {
            for jy in lo[1]..=hi[1] {
                for jx in lo[0]..=hi[0] {
                    let j = [jx, jy, jz];
                    if self.fine_hit(j, step, center, radius, profile) == Some(true) {
                        set(self, j, slot);
                    }
                }
            }
        }
        for &(j, was) in kept {
            set(self, j, was);
        }
    }

    /// Lay flat ground across the field's current bounds ("fill bounds"): a solid slab
    /// from `floor_y` up to `top_y`, inset from the X/Z rim, unioned with what's there.
    pub fn fill_bounds(&mut self, top_y: f32, floor_y: f32, inset: f32, color: [f32; 3]) {
        let Some((lo, hi)) = self.bounds() else { return };
        let min = Vec3::new(lo.x + inset, floor_y.min(top_y), lo.z + inset);
        let max = Vec3::new(hi.x - inset, top_y, hi.z - inset);
        if min.x >= max.x || min.z >= max.z {
            return;
        }
        self.fill_slab(min, max, top_y.max(floor_y), color);
    }

    /// World-space AABB of everything stored (data chunks and solid interior
    /// sentinels), or `None` for an empty field. This is the box the shadow proxy,
    /// the collider wireframe, and camera framing use — an unbounded field still has
    /// bounded *content*.
    pub fn bounds(&self) -> Option<(Vec3, Vec3)> {
        let mut lo = [i32::MAX; 3];
        let mut hi = [i32::MIN; 3];
        for (c, ch) in &self.chunks {
            let solid = match ch {
                Chunk::Data(_) | Chunk::Lattice(_) => true,
                Chunk::Uniform(v) => *v < 0.0,
            };
            if !solid {
                continue;
            }
            for k in 0..3 {
                lo[k] = lo[k].min(c[k]);
                hi[k] = hi[k].max(c[k]);
            }
        }
        if lo[0] > hi[0] {
            return None;
        }
        let s = CHUNK as f32 * self.voxel;
        Some((
            Vec3::new(lo[0] as f32, lo[1] as f32, lo[2] as f32) * s,
            Vec3::new((hi[0] + 1) as f32, (hi[1] + 1) as f32, (hi[2] + 1) as f32) * s,
        ))
    }

    // ---- undo: per-stroke chunk snapshots -------------------------------------

    /// Every chunk coordinate a brush of `radius` at `center` could touch (its voxel
    /// range, chunk-rounded, plus the one-chunk ring `renormalize` may write into) —
    /// the pre-dab snapshot set. Includes absent coords: undo must also remember that
    /// a chunk did not exist.
    pub fn chunks_in_box(&self, center: Vec3, radius: f32) -> Vec<[i32; 3]> {
        let (lo, hi) = self.voxel_range(center, radius);
        let (mut c0, mut c1) = (chunk_of(lo), chunk_of(hi));
        for k in 0..3 {
            c0[k] -= 1; // renormalize's neighbour ring (Smooth/Flatten)
            c1[k] += 1;
        }
        let mut out = Vec::new();
        for cz in c0[2]..=c1[2] {
            for cy in c0[1]..=c1[1] {
                for cx in c0[0]..=c1[0] {
                    out.push([cx, cy, cz]);
                }
            }
        }
        out
    }

    /// Clone the current contents of `coords` into an undo record. A typical stroke
    /// touches 1–8 chunks ≈ 0.3–2.5 MB — versus the 192 MB the dense field's
    /// whole-field snapshot cost per stroke.
    pub fn snapshot_chunks(&self, coords: &[[i32; 3]]) -> ChunkUndo {
        ChunkUndo {
            entries: coords.iter().map(|c| (*c, self.chunks.get(c).cloned())).collect(),
        }
    }

    /// Restore the chunks recorded in `undo`, returning the inverse record (what was
    /// there instead) — so undo/redo is a value swap, exactly like the scene history.
    pub fn apply_undo(&mut self, undo: &ChunkUndo) -> ChunkUndo {
        let inverse = ChunkUndo {
            entries: undo
                .entries
                .iter()
                .map(|(c, _)| (*c, self.chunks.get(c).cloned()))
                .collect(),
        };
        for (c, ch) in &undo.entries {
            // Whole chunks change hands, so the whole chunk changed.
            self.note_changed([c[0] * CHUNK, c[1] * CHUNK, c[2] * CHUNK]);
            self.note_changed([c[0] * CHUNK + CHUNK - 1, c[1] * CHUNK + CHUNK - 1, c[2] * CHUNK + CHUNK - 1]);
            self.edited.insert(*c);
            self.stamp_chunk(*c);
            let old = match ch {
                Some(ch) => {
                    if matches!(ch, Chunk::Lattice(_)) {
                        self.pending.insert(*c);
                    } else {
                        self.pending.remove(c);
                    }
                    self.chunks.insert(*c, ch.clone())
                }
                None => self.chunks.remove(c),
            };
            // Fine pages come back with their chunk; whoever draws them
            // hears which blocks did.
            self.note_fine_swap(*c, old.as_ref(), ch.as_ref());
        }
        inverse
    }

    // ---- persistence -----------------------------------------------------------

    /// Serialize to a compact `.cfield` blob. Distances quantize to i8 in band units
    /// (≤ voxel/32 error — far under the mesher's 0.3-voxel acceptance) and both
    /// channels RLE-encode, so the band's saturated plateaus cost almost nothing.
    /// Air-uniform chunks are implicit (absent == air) and never written.
    ///
    /// This walks every stored voxel — a dug-up planet takes hundreds of ms.
    /// Anything that runs per-frame must use [`Self::begin_save`] /
    /// [`Self::save_step`] instead and spread the walk across frames.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut s = self.begin_save();
        self.save_step(&mut s, usize::MAX);
        s.finish()
    }

    /// Start an incremental save: captures the chunk list + header. Encode with
    /// [`Self::save_step`] a budget at a time, then [`FieldSaver::finish`].
    ///
    /// The field may mutate between steps: each chunk encodes atomically from
    /// its state at its step (a chunk dug to air since `begin_save` is simply
    /// skipped), so the finished blob is always a valid field — at worst a
    /// torn snapshot mixing edit generations. Callers detect that (edit stamp)
    /// and keep such a field dirty for the next checkpoint.
    pub fn begin_save(&self) -> FieldSaver {
        // A generated field whose recipe is known saves what was done to it and
        // the recipe: the rest is made again on load. A dug 800 m planet wrote
        // its whole 400 MB field on every save.
        let delta = self.generated && self.spec.is_some();
        let mut buf = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(b"FCF1");
        buf.extend_from_slice(&(if delta { 2u32 } else { 1u32 }).to_le_bytes());
        buf.extend_from_slice(&self.voxel.to_le_bytes());
        buf.extend_from_slice(&self.base_color);
        let band = self.band();
        // Stored chunks: data + non-air uniforms (solid interior). Air is implicit.
        let mut coords: Vec<[i32; 3]> = if delta {
            self.edited.iter().copied().collect()
        } else {
            self.chunks
                .iter()
                .filter(|(_, ch)| match ch {
                    Chunk::Data(_) => true,
                    Chunk::Uniform(v) => *v < band - 1e-6,
                    // Put away, so made again from the source: listed as pending.
                    Chunk::Lattice(_) => false,
                })
                .map(|(c, _)| *c)
                .collect()
        };
        coords.sort_unstable(); // deterministic output (byte-identical saves)
        let count_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes()); // patched by finish()
        // A delta's pending chunks are the generator's, made again with it.
        let mut pending: Vec<[i32; 3]> = if delta { Vec::new() } else { self.pending.iter().copied().collect() };
        pending.sort_unstable();
        let spec = if delta { self.spec.clone() } else { None };
        FieldSaver {
            delta,
            spec,
            coords,
            at: 0,
            written: 0,
            count_pos,
            buf,
            pending,
            fine_factor: self.fine_factor,
            fine: Vec::new(),
            fine_chunks: 0,
        }
    }

    /// Encode up to `max_chunks` more chunks into `s`. Returns `true` once the
    /// blob is complete (call [`FieldSaver::finish`] to take the bytes).
    pub fn save_step(&self, s: &mut FieldSaver, max_chunks: usize) -> bool {
        let band = self.band();
        let end = s.at.saturating_add(max_chunks).min(s.coords.len());
        while s.at < end {
            let c = s.coords[s.at];
            s.at += 1;
            // Edited away since begin_save (dug to implicit air): drop out —
            // unless only edits are written, where air has to say so.
            let air = Chunk::Uniform(band);
            let ch = match self.chunks.get(&c) {
                Some(Chunk::Uniform(v)) if *v >= band - 1e-6 && !s.delta => continue,
                // Put away since `begin_save`: made again from the source, so
                // nothing of it is the save's to keep.
                Some(Chunk::Lattice(_)) => continue,
                Some(ch) => ch,
                None if s.delta => &air,
                None => continue,
            };
            for k in c {
                s.buf.extend_from_slice(&k.to_le_bytes());
            }
            match ch {
                Chunk::Lattice(_) => {}
                Chunk::Uniform(v) => {
                    s.buf.push(0);
                    s.buf.extend_from_slice(&v.to_le_bytes());
                }
                Chunk::Data(d) => {
                    s.buf.push(1);
                    // Distance: i8 in band units, RLE (u16 run, i8 value).
                    let q = |v: f32| ((v / band) * 127.0).round().clamp(-127.0, 127.0) as i8;
                    let mut runs: Vec<(u16, i8)> = Vec::new();
                    for v in &(0..CHUNK_VOXELS).map(|li| d.dist(li)).collect::<Vec<_>>() {
                        let qv = q(*v);
                        match runs.last_mut() {
                            Some((n, lv)) if *lv == qv && *n < u16::MAX => *n += 1,
                            _ => runs.push((1, qv)),
                        }
                    }
                    s.buf.extend_from_slice(&(runs.len() as u32).to_le_bytes());
                    for (n, v) in runs {
                        s.buf.extend_from_slice(&n.to_le_bytes());
                        s.buf.push(v as u8);
                    }
                    // Colour: RLE (u16 run, RGBA8).
                    let mut cruns: Vec<(u16, [u8; 4])> = Vec::new();
                    for v in &(0..CHUNK_VOXELS).map(|li| d.color(li)).collect::<Vec<_>>() {
                        match cruns.last_mut() {
                            Some((n, lv)) if lv == v && *n < u16::MAX => *n += 1,
                            _ => cruns.push((1, *v)),
                        }
                    }
                    s.buf.extend_from_slice(&(cruns.len() as u32).to_le_bytes());
                    for (n, v) in cruns {
                        s.buf.extend_from_slice(&n.to_le_bytes());
                        s.buf.extend_from_slice(&v);
                    }
                    if d.fine_mask() != 0 && s.fine_factor != 0 {
                        // Resampled since the save began: written at the
                        // factor the section says.
                        let resampled;
                        let d: &ChunkData = if d.fine_factor() == s.fine_factor {
                            d
                        } else {
                            let mut r = (**d).clone();
                            r.resample_fine(s.fine_factor);
                            resampled = r;
                            &resampled
                        };
                        encode_fine(&mut s.fine, c, d);
                        s.fine_chunks += 1;
                    }
                }
            }
            s.written += 1;
        }
        s.at == s.coords.len()
    }

    /// Parse a `.cfield` blob written by [`Self::to_bytes`]. `None` on any malformed
    /// input — the caller falls back exactly as it does for a garbled `.tfield`.
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        let mut at = 0usize;
        let take = |at: &mut usize, n: usize| -> Option<&[u8]> {
            let s = data.get(*at..*at + n)?;
            *at += n;
            Some(s)
        };
        if take(&mut at, 4)? != b"FCF1" {
            return None;
        }
        let u32_at = |s: &[u8]| u32::from_le_bytes(s.try_into().ok().unwrap_or([0; 4]));
        let version = u32_at(take(&mut at, 4)?);
        if version != 1 && version != 2 {
            return None;
        }
        let voxel = f32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?);
        if !(voxel.is_finite() && voxel > 1e-3) {
            return None;
        }
        let mut f = Self::new(voxel);
        f.delta = version == 2;
        f.base_color = take(&mut at, 4)?.try_into().ok()?;
        let band = f.band();
        let count = u32_at(take(&mut at, 4)?) as usize;
        if count > 4_000_000 {
            return None; // corrupt count guard: nobody has 4M chunks
        }
        // Every record is found first, then the data chunks are decoded, on
        // several threads where there are any: a 15 MB field read on the frame
        // because something stood on its ground was half a second of decoding
        // (debug), one chunk after another.
        let mut records: Vec<([i32; 3], Record)> = Vec::with_capacity(count);
        for _ in 0..count {
            let mut c = [0i32; 3];
            for k in &mut c {
                *k = i32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?);
            }
            match take(&mut at, 1)?[0] {
                0 => {
                    let v = f32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?);
                    if !v.is_finite() {
                        return None;
                    }
                    records.push((c, Record::Uniform(v.clamp(-band, band))));
                }
                1 => {
                    let begin = at;
                    let nruns = u32_at(take(&mut at, 4)?) as usize;
                    take(&mut at, nruns.checked_mul(3)?)?;
                    let ncruns = u32_at(take(&mut at, 4)?) as usize;
                    take(&mut at, ncruns.checked_mul(6)?)?;
                    records.push((c, Record::Data(begin, at)));
                }
                _ => return None,
            }
        }
        let decoded = decode_records(data, &records, band)?;
        for ((c, r), d) in records.into_iter().zip(decoded) {
            let chunk = match (r, d) {
                (Record::Uniform(v), _) => Chunk::Uniform(v),
                (Record::Data(..), Some(d)) => Chunk::Data(std::sync::Arc::new(d)),
                (Record::Data(..), None) => return None,
            };
            f.chunks.insert(c, chunk);
            if f.delta {
                f.edited.insert(c);
            }
        }
        if data.get(at..at + 4) == Some(b"SPEC".as_slice()) {
            at += 4;
            let n = u32_at(take(&mut at, 4)?) as usize;
            f.spec = Some(String::from_utf8(take(&mut at, n)?.to_vec()).ok()?);
        }
        if f.delta && f.spec.is_none() {
            return None; // edits with nothing to lay them over
        }
        if data.get(at..at + 4) == Some(b"PEND".as_slice()) {
            at += 4;
            let n = u32_at(take(&mut at, 4)?) as usize;
            if n > 4_000_000 {
                return None;
            }
            for _ in 0..n {
                let mut c = [0i32; 3];
                for k in &mut c {
                    *k = i32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?);
                }
                f.pending.insert(c);
            }
        }
        if data.get(at..at + 4) == Some(b"FINE".as_slice()) {
            at += 4;
            decode_fine(data, &mut at, &mut f)?;
        }
        Some(f)
    }

    // ---- shadow proxy (dense downsample for the SDF atlas) ----------------------

    /// Downsample the sparse field into a dense [`crate::mesh2sdf::BakedSdf`] for the
    /// GPU shadow/AO atlas — the interim stand-in until the P5 shadow clipmap. Longest
    /// axis capped at `max_dim` cells, so the proxy's cost is bounded no matter how
    /// large the map grows (soft sun shadows are visually forgiving of a coarse field;
    /// primary visibility — the unforgiving part — is the chunk meshes, not this).
    ///
    /// Stored distances saturate at ±band, which would cap every shadow-march step at
    /// a few units and starve the march's iteration budget across a big map — so after
    /// sampling, a two-pass chamfer sweep re-expands the AIR side into true-ish
    /// distance. (The solid side stays clamped; nothing marches through rock.)
    pub fn to_dense(&self, max_dim: u32) -> Option<crate::mesh2sdf::BakedSdf> {
        let (lo, hi) = self.bounds()?;
        let pad = self.band() * 1.5;
        let (lo, hi) = (lo - Vec3::splat(pad), hi + Vec3::splat(pad));
        let ext = hi - lo;
        let vp = (ext.max_element() / max_dim.max(2) as f32).max(self.voxel);
        // Voxel centers at (i+0.5)/n across the box — the convention `Terrain::sample`,
        // the atlas upload, and the GPU field shader all share.
        let dims = [
            ((ext.x / vp).ceil() as u32).max(2),
            ((ext.y / vp).ceil() as u32).max(2),
            ((ext.z / vp).ceil() as u32).max(2),
        ];
        let n = dims[0] as usize * dims[1] as usize * dims[2] as usize;
        let mut baked = crate::mesh2sdf::BakedSdf {
            dims,
            center: ((lo + hi) * 0.5).to_array(),
            half_extent: (ext * 0.5).to_array(),
            distance: vec![0.0; n],
            color: vec![self.base_color; n],
        };
        self.sample_into_dense(&mut baked, [0, 0, 0], [dims[0] - 1, dims[1] - 1, dims[2] - 1]);
        chamfer_expand_air(&mut baked, self.band());
        Some(baked)
    }

    /// Re-sample a world-space box of this field into an existing proxy, returning the
    /// proxy voxel index box it rewrote (inclusive min, exclusive max — the exact
    /// arguments the atlas's `set_volume_region` wants). The dab fast path.
    pub fn refresh_dense_region(
        &self,
        baked: &mut crate::mesh2sdf::BakedSdf,
        wmin: Vec3,
        wmax: Vec3,
    ) -> ([u32; 3], [u32; 3]) {
        self.sample_dense_region(baked.dims, baked.center, baked.half_extent, wmin, wmax).write_into(baked)
    }

    /// [`Self::refresh_dense_region`]'s samples, for a proxy with this grid,
    /// without the proxy: taken where the field is (a worker's copy of it) and
    /// written into the proxy later by [`DenseRegion::write_into`].
    pub fn sample_dense_region(&self, dims: [u32; 3], center: [f32; 3], half_extent: [f32; 3], wmin: Vec3, wmax: Vec3) -> DenseRegion {
        let [w, h, d] = dims;
        let lo = Vec3::from(center) - Vec3::from(half_extent);
        let vs = Vec3::new(
            2.0 * half_extent[0] / w.max(1) as f32,
            2.0 * half_extent[1] / h.max(1) as f32,
            2.0 * half_extent[2] / d.max(1) as f32,
        );
        let idx = |p: Vec3| {
            let g = (p - lo) / vs - Vec3::splat(0.5);
            [g.x, g.y, g.z]
        };
        let a = idx(wmin);
        let b = idx(wmax);
        let mn = [
            (a[0].floor() as i64 - 1).clamp(0, w as i64 - 1) as u32,
            (a[1].floor() as i64 - 1).clamp(0, h as i64 - 1) as u32,
            (a[2].floor() as i64 - 1).clamp(0, d as i64 - 1) as u32,
        ];
        let mx = [
            (b[0].ceil() as i64 + 1).clamp(0, w as i64 - 1) as u32,
            (b[1].ceil() as i64 + 1).clamp(0, h as i64 - 1) as u32,
            (b[2].ceil() as i64 + 1).clamp(0, d as i64 - 1) as u32,
        ];
        DenseRegion { mn, mx, layers: self.sample_dense_cells(dims, center, half_extent, mn, mx) }
    }

    /// Sample this field (trilinear distance, nearest colour) into the proxy's grid
    /// over the inclusive index box `[mn, mx]`. Voxel centers at `(i+0.5)/n` — the
    /// same convention `Terrain::sample` and the GPU field shader read with.
    fn sample_into_dense(
        &self,
        baked: &mut crate::mesh2sdf::BakedSdf,
        mn: [u32; 3],
        mx: [u32; 3],
    ) {
        let layers = self.sample_dense_cells(baked.dims, baked.center, baked.half_extent, mn, mx);
        DenseRegion { mn, mx, layers }.write_into(baked);
    }

    /// The proxy cells over the inclusive index box `[mn, mx]`, a z layer to a
    /// list, x fastest.
    fn sample_dense_cells(&self, dims: [u32; 3], center: [f32; 3], half_extent: [f32; 3], mn: [u32; 3], mx: [u32; 3]) -> Vec<Vec<(f32, [u8; 4])>> {
        let lo = Vec3::from(center) - Vec3::from(half_extent);
        let vs = Vec3::new(
            2.0 * half_extent[0] / dims[0].max(1) as f32,
            2.0 * half_extent[1] / dims[1].max(1) as f32,
            2.0 * half_extent[2] / dims[2].max(1) as f32,
        );
        // A cell and a half: every cell whose colour can blend into a pixel on
        // the surface.
        let near = 1.5 * vs.max_element();
        // A layer of cells to a job, on every core: a whole 1 km planet's proxy
        // is six million cells at eight voxel reads each, and on one thread it
        // was 25 s of the frame a generated world landed in.
        // A dab's few thousand cells stay on this thread: starting the
        // workers costs more than they would save.
        let cells = (mx[0] + 1 - mn[0]) as usize * (mx[1] + 1 - mn[1]) as usize * (mx[2] + 1 - mn[2]) as usize;
        let layer = |k: usize| {
            let iz = mn[2] + k as u32;
            let mut out = Vec::with_capacity(((mx[1] + 1 - mn[1]) * (mx[0] + 1 - mn[0])) as usize);
            for iy in mn[1]..=mx[1] {
                for ix in mn[0]..=mx[0] {
                    let p = lo + Vec3::new(ix as f32 + 0.5, iy as f32 + 0.5, iz as f32 + 0.5) * vs;
                    let d = self.d(p);
                    out.push((d, self.surface_color(p, d, near)));
                }
            }
            out
        };
        let n = (mx[2] + 1).saturating_sub(mn[2]) as usize;
        if cells > 1 << 16 { par_map(n, layer) } else { (0..n).map(layer).collect() }
    }

    /// The colour a proxy cell at `p` (field distance `d`) carries: within
    /// `near` of the surface, the colour of the ground there — the voxel the
    /// surface lies in, where the cell's gradient points; deeper, its own.
    ///
    /// A cell is several voxels across, and the terrain's texture is blended
    /// from the cells around each pixel, so a cell whose centre fell a voxel or
    /// two under the ground carried the subsoil, and the subsoil showed through
    /// undug ground in blobs the shape of the cells. Taken from the surface, a
    /// cell reads what the ground is made of where it is, and a dug face, which
    /// is surface too, reads what the dig laid bare.
    fn surface_color(&self, p: Vec3, d: f32, near: f32) -> [u8; 4] {
        if d.abs() > near {
            return self.color(p);
        }
        let n = self.grad(p).normalize_or_zero();
        if n == Vec3::ZERO {
            return self.color(p);
        }
        // A quarter voxel inside: half a voxel lands on the boundary to the next
        // voxel down, and rounding takes the one under the surface layer.
        self.color(p - n * (d + 0.25 * self.voxel))
    }

    /// Worst |∇d| over the near-surface band, and the fraction of samples violating the
    /// 1-Lipschitz bound. The dense field's growth path shipped 11.1% / 12.00 here; this
    /// is the measurement that caught it, kept as a permanent gate on write paths.
    pub fn lipschitz_audit(&self) -> (f32, f32) {
        let mut worst: f32 = 0.0;
        let (mut bad, mut n) = (0u64, 0u64);
        for c in self.chunk_coords() {
            for lz in 0..CHUNK {
                for ly in 0..CHUNK {
                    for lx in 0..CHUNK {
                        let i = [c[0] * CHUNK + lx, c[1] * CHUNK + ly, c[2] * CHUNK + lz];
                        let v = self.voxel_at(i);
                        // Only the band matters, and only where the clamp isn't active:
                        // a saturated plateau has zero gradient by design, not by error.
                        if v.abs() > self.band() * 0.6 {
                            continue;
                        }
                        let g = Vec3::new(
                            self.voxel_at([i[0] + 1, i[1], i[2]]) - self.voxel_at([i[0] - 1, i[1], i[2]]),
                            self.voxel_at([i[0], i[1] + 1, i[2]]) - self.voxel_at([i[0], i[1] - 1, i[2]]),
                            self.voxel_at([i[0], i[1], i[2] + 1]) - self.voxel_at([i[0], i[1], i[2] - 1]),
                        ) / (2.0 * self.voxel);
                        let m = g.length();
                        worst = worst.max(m);
                        n += 1;
                        if m > 1.35 {
                            bad += 1;
                        }
                    }
                }
            }
        }
        (worst, if n == 0 { 0.0 } else { bad as f32 / n as f32 })
    }
}

/// A per-stroke terrain undo record: the pre-stroke contents of every chunk the stroke
/// could touch. Opaque outside this module (chunks are an implementation detail);
/// undo/redo swaps it against the live field via [`ChunkField::apply_undo`].
#[derive(Clone, Debug, Default)]
pub struct ChunkUndo {
    entries: Vec<([i32; 3], Option<Chunk>)>,
}

impl ChunkUndo {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The chunk coords this record covers — the remesh set after a swap.
    pub fn coords(&self) -> Vec<[i32; 3]> {
        self.entries.iter().map(|(c, _)| *c).collect()
    }

    /// Fold another snapshot in, keeping the first-seen entry per coord — later dabs
    /// of the same stroke must not overwrite the pre-stroke state already captured.
    pub fn merge(&mut self, other: ChunkUndo) {
        for (c, ch) in other.entries {
            if !self.entries.iter().any(|(ec, _)| *ec == c) {
                self.entries.push((c, ch));
            }
        }
    }

    /// Approximate heap size — lets the editor's history cap account honestly.
    pub fn memory_bytes(&self) -> usize {
        self.entries
            .iter()
            .map(|(_, ch)| match ch {
                Some(Chunk::Data(d)) => d.heap_bytes(),
                _ => 16,
            })
            .sum()
    }
}

/// Two-pass 26-neighbour chamfer sweep expanding the AIR (positive) side of a
/// band-clamped proxy toward true distance: `d[i] ≤ d[n] + |i-n|`. Saturated air
/// cells (≥ band, where the clamp erased the real value) reseed to +∞ so distance
/// propagates outward from the genuine near-surface values; the standard
/// forward/backward pass pair then lands within a few percent of exact Euclidean
/// distance — plenty for a shadow march's step sizing.
fn chamfer_expand_air(baked: &mut crate::mesh2sdf::BakedSdf, band: f32) {
    // Reseed the clamped plateau: those cells only know "at least band away".
    let far = baked.half_extent.iter().fold(0.0f32, |a, h| a + 2.0 * h * h).sqrt().max(band);
    for v in &mut baked.distance {
        if *v >= band * 0.999 {
            *v = far;
        }
    }
    let [w, h, d] = baked.dims.map(|v| v as i64);
    let vs = [
        2.0 * baked.half_extent[0] / baked.dims[0].max(1) as f32,
        2.0 * baked.half_extent[1] / baked.dims[1].max(1) as f32,
        2.0 * baked.half_extent[2] / baked.dims[2].max(1) as f32,
    ];
    let idx = |x: i64, y: i64, z: i64| ((z * h + y) * w + x) as usize;
    // The 13 "already visited" neighbour offsets of a forward raster scan (the
    // backward pass mirrors them by negation).
    let mut offs: Vec<([i64; 3], f32)> = Vec::with_capacity(13);
    for dz in -1i64..=0 {
        for dy in -1i64..=1 {
            for dx in -1i64..=1 {
                if (dz, dy, dx) >= (0, 0, 0) {
                    continue; // strictly-before in scan order only
                }
                let step = Vec3::new(dx as f32 * vs[0], dy as f32 * vs[1], dz as f32 * vs[2])
                    .length();
                offs.push(([dx, dy, dz], step));
            }
        }
    }
    let pass = |forward: bool, dist: &mut [f32]| {
        // Iterate in scan order (forward) or reverse; offsets negate for the
        // backward pass so they always point at already-relaxed cells.
        for zi in 0..d {
            let z = if forward { zi } else { d - 1 - zi };
            for yi in 0..h {
                let y = if forward { yi } else { h - 1 - yi };
                for xi in 0..w {
                    let x = if forward { xi } else { w - 1 - xi };
                    let i = idx(x, y, z);
                    if dist[i] <= 0.0 {
                        continue; // solid side stays clamped
                    }
                    let mut best = dist[i];
                    for ([dx, dy, dz], step) in &offs {
                        let (nx, ny, nz) = if forward {
                            (x + dx, y + dy, z + dz)
                        } else {
                            (x - dx, y - dy, z - dz)
                        };
                        if nx < 0 || ny < 0 || nz < 0 || nx >= w || ny >= h || nz >= d {
                            continue;
                        }
                        let nv = dist[idx(nx, ny, nz)];
                        // A solid neighbour bounds us at its (negative) value + step.
                        let cand = nv.max(0.0) + step;
                        if cand < best {
                            best = cand;
                        }
                    }
                    dist[i] = best;
                }
            }
        }
    };
    pass(true, &mut baked.distance);
    pass(false, &mut baked.distance);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain::Terrain;

    /// **A dig re-meshes the chunks whose meshes read it, at their own
    /// reach.** Near a chunk's face the neighbour drawn at full detail reads
    /// the dug voxels and is meshed again; a dig deep inside the chunk is
    /// meshed again alone; a coarse neighbour reads further and is meshed
    /// again for the deep dig too. Nothing the generator writes, nothing
    /// written before the record was asked for, and nothing a copy taken
    /// back already had, is in it.
    #[test]
    fn a_dig_remeshes_the_chunks_that_read_it_at_their_reach() {
        let mut f = ChunkField::new(1.0);
        f.fill_slab(Vec3::new(0.0, 0.0, 0.0), Vec3::new(63.0, 30.0, 31.0), 20.0, [0.5; 3]);
        assert!(f.take_fresh_writes().is_empty(), "written before the record was asked for");
        f.track_writes(true);
        // The slab is meshed before anyone digs it; a dig at the clock the
        // slab was stamped at would be dated as one box with it.
        mesh_clock();
        let (c, next) = ([0, 0, 0], [1, 0, 0]);
        let full = |n: [i32; 3]| (n[1] == 0 && (0..=1).contains(&n[0]) && n[2] == 0).then_some(1);
        f.sculpt(Brush::Lower, Vec3::new(16.0, 20.0, 16.0), 1.5, 1.0, BrushProfile::default());
        let w = f.take_fresh_writes();
        assert_eq!(f.chunks_reading_writes(&w, full), vec![c], "a dig 16 voxels from the face re-meshed a neighbour");
        let coarse = |n: [i32; 3]| full(n).map(|_| if n == next { 8 } else { 1 });
        assert_eq!(f.chunks_reading_writes(&w, coarse), vec![c, next], "a coarse neighbour reads 16 voxels in");
        f.sculpt(Brush::Lower, Vec3::new(27.0, 20.0, 16.0), 1.5, 1.0, BrushProfile::default());
        let w = f.take_fresh_writes();
        assert_eq!(f.chunks_reading_writes(&w, full), vec![c, next], "a dig near the face left the neighbour drawn as it was");
        assert!(f.take_fresh_writes().is_empty(), "the record was not started again");
        assert!(f.clone().take_fresh_writes().is_empty() && !f.clone().fresh.on, "a copy keeps the record too");
        // An edit made on a copy off the frame lands with its own write, not
        // the near-face one the copy was taken with. A mesh gathered in
        // between moves the clock on; two writes at one clock are kept as one
        // box round both, and that box is new.
        mesh_clock();
        let mut copy = f.clone();
        copy.sculpt(Brush::Lower, Vec3::new(16.0, 18.0, 16.0), 1.5, 1.0, BrushProfile::default());
        f.copy_chunks_from(&copy, &[c, next]);
        let w = f.take_fresh_writes();
        assert_eq!(f.chunks_reading_writes(&w, full), vec![c], "taking the copy back re-meshed for writes the field already had");
    }

    /// **A mesh is dated by the voxels it reads, not by its whole
    /// neighbourhood.** A chunk's mesh reads a few voxels into each
    /// neighbour: a dig deep inside one chunk leaves the next chunk's mesh
    /// current, and one at their shared face does not. A copy of the field
    /// that takes the chunk dates its meshes the same way.
    #[test]
    fn a_mesh_is_dated_by_the_voxels_it_reads() {
        let mut f = ChunkField::new(1.0);
        f.fill_slab(Vec3::new(0.0, 0.0, 0.0), Vec3::new(63.0, 30.0, 31.0), 20.0, [0.5; 3]);
        let (c, next) = ([0, 0, 0], [1, 0, 0]);
        let t = mesh_clock();
        assert!(f.mesh_inputs_stamp(c, 1) <= t && f.mesh_inputs_stamp(next, 1) <= t, "nothing written yet");
        // Deep inside chunk 0: 16 voxels from its face with chunk 1.
        f.sculpt(Brush::Lower, Vec3::new(16.0, 20.0, 16.0), 1.5, 1.0, BrushProfile::default());
        assert!(f.mesh_inputs_stamp(c, 1) > t, "the dug chunk's mesh still reads current");
        assert!(f.mesh_inputs_stamp(next, 1) <= t, "a dig 16 voxels away dated the neighbour's mesh");
        let mut copy = ChunkField::new(1.0);
        copy.copy_chunks_from(&f, &[c]);
        // Only older than the dig: the slab's own chunks are stamped with
        // whatever the shared clock read while it was filled.
        assert!(copy.mesh_inputs_stamp(next, 1) <= t, "the copy dates the neighbour by a dig it does not read");
        assert_eq!(copy.mesh_inputs_stamp(c, 1), f.mesh_inputs_stamp(c, 1), "the copy dates the chunk otherwise");
        // Near the face, in chunk 0 alone: voxels chunk 1's mesh reads.
        let touched = f.sculpt(Brush::Lower, Vec3::new(27.0, 20.0, 16.0), 1.5, 1.0, BrushProfile::default());
        assert_eq!(touched, vec![c], "the fixture: the dig near the face wrote chunk 0 alone");
        assert!(f.mesh_inputs_stamp(next, 1) > t, "a dig at the shared face left the neighbour's mesh current");
        let t2 = mesh_clock();
        assert!(f.mesh_inputs_stamp(next, 1) <= t2 && f.mesh_inputs_stamp(c, 1) <= t2, "a mesh gathered after the digs reads stale");
    }

    /// A copy of a field shares its chunks until it writes one, and counting
    /// the two together counts each shared chunk once: the play snapshot and
    /// the physics sim's copy are not three of everything. The bytes are the
    /// chunks' own, as `memory_bytes` reports them.
    #[test]
    fn a_copy_of_a_field_counts_its_shared_chunks_once() {
        let mut f = ChunkField::new(1.0);
        f.fill_slab(Vec3::new(-40.0, -8.0, -40.0), Vec3::new(40.0, 0.0, 40.0), 0.0, [0.5; 3]);
        let mut seen = std::collections::HashSet::new();
        let own = f.memory(&mut seen);
        assert_eq!(own.data + own.stand_ins, f.memory_bytes());
        assert!(own.data_chunks > 4, "fixture: only {} chunks", own.data_chunks);
        let mut copy = f.clone();
        let shared = copy.memory(&mut seen);
        assert_eq!(shared.data, 0, "the copy's chunks are the field's, counted again");
        assert_eq!(shared.data_chunks, own.data_chunks);
        copy.sculpt(Brush::Raise, Vec3::new(0.0, 0.0, 0.0), 3.0, 1.0, BrushProfile::default());
        let written = copy.memory(&mut seen);
        assert!(written.data > 0, "a chunk the copy wrote is its own and counts");
        assert!(written.data < own.data, "only what the copy wrote counts: {} of {}", written.data, own.data);
    }

    fn rolling_terrain() -> ChunkField {
        let mut f = ChunkField::new(1.5);
        f.fill_slab(Vec3::new(-60.0, -20.0, -60.0), Vec3::new(60.0, 20.0, 60.0), 0.0, [0.4, 0.6, 0.3]);
        for i in 0..24 {
            let a = i as f32 * 2.399;
            f.sculpt(
                Brush::Raise,
                Vec3::new(a.cos() * 30.0, 2.0, a.sin() * 30.0),
                9.0,
                0.9,
                BrushProfile::default(),
            );
        }
        f
    }

    /// **A copy of a field costs nothing until it is written.** Play keeps a
    /// copy of every field to put back on Stop, and the physics sim keeps its
    /// own to collide with: three of a 3.8 GB planet. Copies share their
    /// chunks, and a write gives the one chunk it lands in to the field that
    /// wrote it; the other copies keep the chunk as it was.
    #[test]
    fn a_copy_of_a_field_shares_its_chunks_until_one_is_written() {
        let f = rolling_terrain();
        let mut copy = f.clone();
        let shared = |a: &ChunkField, b: &ChunkField| {
            a.chunks
                .iter()
                .filter(|(c, ch)| matches!((ch, b.chunks.get(*c)), (Chunk::Data(x), Some(Chunk::Data(y))) if std::sync::Arc::ptr_eq(x, y)))
                .count()
        };
        let data = f.data_chunks();
        assert!(data > 4);
        assert_eq!(shared(&f, &copy), data, "a copy holds chunks of its own");
        let before = f.d(Vec3::new(0.0, 0.0, 0.0));
        let touched = copy.sculpt(Brush::Lower, Vec3::new(0.0, 0.0, 0.0), 3.0, 1.0, BrushProfile::default());
        assert_eq!(f.d(Vec3::ZERO), before, "writing the copy changed the field it was copied from");
        assert!(copy.d(Vec3::ZERO) > before, "the copy did not take the dig");
        assert!(shared(&f, &copy) >= data - touched.len() - 8, "a dig unshared {} chunks", data - shared(&f, &copy));
    }

    /// The incremental saver is `to_bytes`, just spread across calls: tiny
    /// per-step budgets must produce the byte-identical blob (autosaves stream
    /// through it every few frames — any drift silently corrupts save slots).
    /// And a field edited mid-save must still finish into a parseable blob:
    /// that's the whole contract that lets checkpoints run under live digging.
    #[test]
    fn incremental_save_matches_to_bytes_and_survives_midsave_edits() {
        let f = rolling_terrain();
        let whole = f.to_bytes();
        let mut s = f.begin_save();
        while !f.save_step(&mut s, 3) {}
        assert_eq!(whole, s.finish(), "chunk-budgeted save drifted from to_bytes");

        // Mid-save edit: dig while a save is in flight, then let it finish.
        let mut f = rolling_terrain();
        let mut s = f.begin_save();
        assert!(!f.save_step(&mut s, 2), "test field too small to interrupt");
        f.sculpt(Brush::Lower, Vec3::new(0.0, 2.0, 0.0), 12.0, 1.0, BrushProfile::default());
        while !f.save_step(&mut s, 2) {}
        let torn = s.finish();
        let back = ChunkField::from_bytes(&torn).expect("torn snapshot must stay parseable");
        assert!(back.data_chunks() > 0);
    }

    /// **A flatten on a planet levels to the ground's own up.** At 45° latitude
    /// a `+Y` flatten tilts the pad by 45° and cuts a slice rather than a disc;
    /// flattening to the radial normal leaves the tangent plane at the centre on
    /// the surface across the footprint.
    #[test]
    fn a_flatten_to_the_radial_normal_levels_a_pad_on_a_sphere() {
        let mut f = ChunkField::new(1.0);
        f.sculpt(Brush::Raise, Vec3::ZERO, 40.0, 1.0, BrushProfile::default());
        let up = Vec3::new(0.0, 1.0, 1.0).normalize();
        let r = (300..500).map(|k| k as f32 * 0.1).find(|r| f.d(up * *r) > 0.0).expect("a surface along up");
        let c = up * r;
        for _ in 0..4 {
            f.flatten_to_plane(c, up, 8.0, 1.0, BrushProfile::default());
        }
        let u = up.cross(Vec3::X).normalize();
        let v = up.cross(u);
        let mut worst = 0.0f32;
        for i in -4..=4 {
            for j in -4..=4 {
                let p = c + u * (i as f32) + v * (j as f32);
                if (p - c).length() <= 4.0 {
                    worst = worst.max(f.d(p).abs());
                }
            }
        }
        assert!(worst < 1.0, "the pad is not level with the ground's up: worst |d| on the tangent plane {worst}");
    }

    /// **A flatten writes the ground it moves, not the cube around it.** Deep
    /// rock under the pad and sky above it are already as far from the plane as
    /// the field can say; writing them anyway turned compact chunks into dense
    /// ones for the projection to sweep, most of a second per building pad on a
    /// planet. A pad on a big solid sphere now adds no dense chunk beyond the
    /// surface band, and leaves the field a distance field.
    #[test]
    fn a_flatten_leaves_deep_rock_and_open_sky_compact() {
        let mut f = ChunkField::new(0.5);
        f.fill_with(Vec3::splat(-64.0), Vec3::splat(64.0), |p| p.length() - 60.0, |_| [0.5, 0.5, 0.5]);
        let up = Vec3::new(0.3, 1.0, 0.2).normalize();
        let before = f.data_chunks();
        let touched = f.flatten_to_plane(up * 60.5, up, 12.0, 1.0, BrushProfile::default());
        let after = f.data_chunks();
        assert!(after <= before + 2, "the pad made {} chunks dense ({before} -> {after})", after - before);
        assert!(touched.len() <= 12, "a 12 m pad touched {} chunks", touched.len());
        let (worst, bad) = f.lipschitz_audit();
        assert!(bad < 0.01, "the pad left {:.2}% of band voxels steeper than a distance field (worst {worst:.2})", bad * 100.0);
    }

    /// **A pad over a cave leaves the cave alone.** A flatten used to pull every
    /// voxel of its box toward the plane however far below it was, so a cave
    /// under a pad filled solid down to the box's bottom face and was cut there
    /// by a flat wall: a cliff in the field, which a planet shows as an
    /// axis-aligned plug. Five pads at radius 15 over a cave 9 to 15 m down now
    /// touch nothing more than the band plus two voxels from the plane, and leave
    /// no cliff across a sign change.
    #[test]
    fn a_flatten_over_a_cave_changes_nothing_far_from_its_plane() {
        // Roofs just past the brush's reach, where the projection that follows a
        // write used to carry it on down and fill the cave's top, and one 15 m down,
        // which the old brush's box (radius + 5 voxels deep) cut through its middle.
        for roof in [9.0f32, 10.5, 12.0, 15.0] {
            flatten_over_a_cave(roof);
        }
    }

    fn flatten_over_a_cave(roof: f32) {
        let voxel = 1.5;
        let mut f = ChunkField::new(voxel);
        let cave = Vec3::new(0.0, -(roof + 10.0), 0.0);
        f.fill_with(
            Vec3::new(-40.0, -45.0, -40.0),
            Vec3::new(40.0, 6.0, 40.0),
            |p| p.y.max(-((p - cave).length() - 10.0)),
            |_| [0.5, 0.5, 0.5],
        );
        let plane = Vec3::new(0.0, 0.5, 0.0);
        let (lo, hi) = ([-26, -28, -26], [26, 4, 26]);
        let snapshot = |f: &ChunkField| {
            let mut v = Vec::new();
            for z in lo[2]..=hi[2] {
                for y in lo[1]..=hi[1] {
                    for x in lo[0]..=hi[0] {
                        v.push(([x, y, z], f.voxel_at([x, y, z])));
                    }
                }
            }
            v
        };
        let before = snapshot(&f);
        for _ in 0..5 {
            f.flatten_to_plane(plane, Vec3::Y, 15.0, 1.0, BrushProfile::default());
        }
        let after = snapshot(&f);
        let reach = f.band() + FLATTEN_FALLOFF_VOXELS * voxel;
        let mut far_changed = 0;
        for ((i, b), (_, a)) in before.iter().zip(&after) {
            let along = i[1] as f32 * voxel - plane.y;
            if along.abs() > reach + voxel && (a - b).abs() > 1e-4 {
                far_changed += 1;
            }
        }
        assert_eq!(far_changed, 0, "roof {roof} m: {far_changed} voxels further than the band + 2 voxels from the plane changed");
        let mut cliffs = 0;
        for &([x, y, z], d) in &after {
            for n in [[x + 1, y, z], [x, y + 1, z], [x, y, z + 1]] {
                let e = f.voxel_at(n);
                if (d < 0.0) != (e < 0.0) && (d - e).abs() > 1.6 * voxel {
                    cliffs += 1;
                }
            }
        }
        assert_eq!(cliffs, 0, "roof {roof} m: the pads left {cliffs} field cliffs across the surface");
        // And the pad itself is level.
        for x in [-6.0f32, 0.0, 6.0] {
            let d = f.d(Vec3::new(x, plane.y, 4.0));
            assert!(d.abs() < 0.6 * voxel, "the pad is not on its plane at x = {x}: d {d}");
        }
    }

    /// The share of the terrain texture at `p` that slot `slot` gets, blended
    /// from the proxy's cells exactly as the shader blends them: the eight cell
    /// centres around the point, trilinear weights, voxel centres at `i + 0.5`.
    fn splat_share(b: &crate::mesh2sdf::BakedSdf, p: Vec3, slot: u8) -> f32 {
        let dims = Vec3::new(b.dims[0] as f32, b.dims[1] as f32, b.dims[2] as f32);
        let lo = Vec3::from(b.center) - Vec3::from(b.half_extent);
        let frac = ((p - lo) / (2.0 * Vec3::from(b.half_extent))).clamp(Vec3::ZERO, Vec3::ONE);
        let c = (frac * dims - 0.5).clamp(Vec3::ZERO, dims - 1.0);
        let (i0, fw) = (c.floor(), c - c.floor());
        let (mut share, mut total) = (0.0, 0.0);
        for k in 0..8 {
            let o = Vec3::new((k & 1) as f32, ((k >> 1) & 1) as f32, ((k >> 2) & 1) as f32);
            let wv = Vec3::ONE - fw + (fw * 2.0 - Vec3::ONE) * o;
            let w = wv.x * wv.y * wv.z;
            let q = (i0 + o).min(dims - 1.0);
            let i = ((q.z as u32 * b.dims[1] + q.y as u32) * b.dims[0] + q.x as u32) as usize;
            total += w;
            if b.color[i][3] == slot {
                share += w;
            }
        }
        share / total.max(1e-6)
    }

    /// **The ground's texture is the ground's, not what lies under it.** The
    /// terrain texture blends slots from the proxy's cells, several voxels
    /// across, and a cell whose centre sat under the ground carried the
    /// subsoil: a subsoil one voxel down showed through undug ground in
    /// blobs. Undug, the subsoil gets none of the texture; dug down to, it is
    /// most of it.
    #[test]
    fn undug_ground_shows_none_of_the_subsoil_under_it() {
        let mut f = ChunkField::new(1.0);
        f.fill_with_rgba(
            Vec3::new(-30.0, -20.0, -30.0),
            Vec3::new(30.0, 0.0, 30.0),
            |p| p.y,
            |p| if -p.y < 1.0 { [200, 180, 140, 1] } else { [120, 100, 80, 2] },
        );
        let mut proxy = f.to_dense(24).expect("the slab has bounds");
        let cell = 2.0 * proxy.half_extent[0] / proxy.dims[0] as f32;
        assert!(cell > 2.0, "the fixture's proxy cells are {cell} voxels, finer than the bleed needs");
        let mut worst = 0.0f32;
        for x in -20..=20 {
            for z in -20..=20 {
                let ro = Vec3::new(x as f32 + 0.3, 5.0, z as f32 + 0.7);
                let hit = f.raycast(ro, Vec3::NEG_Y, 20.0).expect("the slab is under every ray");
                worst = worst.max(splat_share(&proxy, hit, 2));
            }
        }
        assert!(worst < 1e-3, "the subsoil gets {:.0}% of the texture on undug ground", worst * 100.0);
        // A pit dug through the top layer shows the subsoil at its floor.
        let hard = BrushProfile { hardness: 1.0, ..Default::default() };
        for _ in 0..6 {
            f.sculpt(Brush::Lower, Vec3::new(0.0, 0.0, 0.0), 6.0, 1.0, hard);
        }
        f.refresh_dense_region(&mut proxy, Vec3::splat(-12.0), Vec3::splat(12.0));
        let floor = f.raycast(Vec3::new(0.3, 5.0, 0.4), Vec3::NEG_Y, 30.0).expect("the pit has a floor");
        assert!(floor.y < -2.0, "the fixture's pit is only {:.1} deep", -floor.y);
        let dug = splat_share(&proxy, floor, 2);
        assert!(dug > 0.5, "the pit's floor shows only {:.0}% subsoil", dug * 100.0);
    }

    /// Per-write-path |∇d| report.    /// Per-write-path |∇d| report. This is the diagnostic that found the real culprit:
    /// `fill_slab` was writing a plane clipped to a box, so the slab's rim jumped from
    /// -band to +band across one voxel (worst 4.36, 4.9% bad) — before any brush ran. A
    /// real box SDF took that to 1.04 / 0.0%. Keep it: it tells you which path regressed.
    /// **Flattened ground reads flat.** Flatten strokes along a strip, the
    /// plane tilted against the grid the way a planet's up is and up to
    /// 1.6 m under the natural ground, leave the surface on the plane, and a
    /// raycast reads it there. The raycast used to stop within 5% of a voxel
    /// short of the surface and report that point: 2.5 cm proud at
    /// half-metre voxels, so Solar's levelled strip read 2-4 cm off at the
    /// same points pass after pass, however many more strokes went in.
    #[test]
    fn flattened_ground_reads_flat() {
        let voxel = 0.5f32;
        let mut f = ChunkField::new(voxel);
        f.fill_slab(Vec3::new(-10.0, -30.0, -10.0), Vec3::new(60.0, 10.0, 10.0), 0.0, [0.4, 0.6, 0.3]);
        let n = Vec3::new(0.08, 1.0, 0.012).normalize();
        let p0 = Vec3::new(0.0, -0.2, 0.0);
        let on = |x: f32, z: f32| {
            let q = Vec3::new(x, 0.0, z);
            q - n * (q - p0).dot(n)
        };
        for row in [-1.4f32, 0.0, 1.4] {
            let mut x = 0.0;
            while x <= 20.0 {
                f.flatten_to_plane(on(x, row), n, 1.9, 1.0, BrushProfile::default());
                x += 0.9;
            }
        }
        let worst = (0..40)
            .map(|i| {
                let q = on(i as f32 * 0.45, 0.0);
                let hit = f.raycast(q + n * 5.0, -n, 20.0).expect("the strip has ground");
                (hit - p0).dot(n).abs()
            })
            .fold(0.0f32, f32::max);
        assert!(worst < 0.01, "flattened ground reads {:.1} cm off its plane", worst * 100.0);
    }

    #[test]
    fn lipschitz_by_write_path() {
        let mut f = ChunkField::new(1.5);
        f.fill_slab(Vec3::new(-60.0, -20.0, -60.0), Vec3::new(60.0, 20.0, 60.0), 0.0, [0.4, 0.6, 0.3]);
        let (w, b) = f.lipschitz_audit();
        println!("after fill_slab      : worst {w:.2}  bad {:.1}%", b * 100.0);
        f.sculpt(Brush::Raise, Vec3::new(0.0, 2.0, 0.0), 9.0, 0.9, BrushProfile::default());
        let (w, b) = f.lipschitz_audit();
        println!("after Raise          : worst {w:.2}  bad {:.1}%", b * 100.0);
        f.sculpt(Brush::Lower, Vec3::new(10.0, 0.0, 10.0), 8.0, 0.8, BrushProfile::default());
        let (w, b) = f.lipschitz_audit();
        println!("after Lower          : worst {w:.2}  bad {:.1}%", b * 100.0);
        f.sculpt(Brush::Smooth, Vec3::new(-10.0, 0.0, 5.0), 8.0, 0.7, BrushProfile::default());
        let (w, b) = f.lipschitz_audit();
        println!("after Smooth         : worst {w:.2}  bad {:.1}%", b * 100.0);
        f.sculpt(Brush::Flatten, Vec3::new(0.0, 1.0, -12.0), 8.0, 0.6, BrushProfile::default());
        let (w, b) = f.lipschitz_audit();
        println!("after Flatten        : worst {w:.2}  bad {:.1}%", b * 100.0);
    }

    /// the invariant. |∇d| ≤ 1 is what sphere tracing, gradient normals, SDF AO and sun
    /// shadows all assume. The dense field's `grow()` broke it by summing two distance
    /// terms and shipped 11.1% of near-surface voxels bad, worst |∇d| = 12.00 — the
    /// symptom was blotchy AO, not a crash. Every write path here must hold the line.
    #[test]
    fn brush_writes_keep_the_field_1_lipschitz() {
        let mut f = rolling_terrain();
        // Pile on the other brushes too — each is a separate write path.
        f.sculpt(Brush::Lower, Vec3::new(10.0, 0.0, 10.0), 8.0, 0.8, BrushProfile::default());
        f.sculpt(Brush::Smooth, Vec3::new(-10.0, 0.0, 5.0), 8.0, 0.7, BrushProfile::default());
        f.sculpt(Brush::Flatten, Vec3::new(0.0, 1.0, -12.0), 8.0, 0.6, BrushProfile::default());
        f.sculpt(Brush::Raise, Vec3::ZERO, 6.0, 1.0, BrushProfile::hard());

        let (worst, bad) = f.lipschitz_audit();
        println!("all brushes: worst |∇d| {worst:.2}, {:.1}% of band voxels bad", bad * 100.0);
        // Where we actually are, and why this bound and not 1.0:
        //
        //   fill_slab (box SDF)  1.04 / 0.0%   exact
        //   Raise/Lower (CSG)    ~3.3 / 0.1%   smin/smax of true SDFs, near-exact
        //   Smooth, Flatten      ~4.9 / 1.8%   spatially-weighted blends — not SDF ops
        //
        // Smooth averages its neighbours, so where those are saturated at ±band it can
        // land near 0 beside a ±band neighbour: a configuration a true SDF cannot hold
        // (−band→+band needs ~8 voxels, not 2). No projection repairs that — only a real
        // redistance (fast-marching) pass reseeded from the zero crossing would, and that
        // is not in P1.
        //
        // It is tolerable for now because of who reads the field: the mesher normalizes
        // the gradient (magnitude irrelevant) and trusts the zero crossing (unmoved), and
        // `raycast` half-steps. It must be fixed before P5 puts this field under GPU AO
        // and sun shadows — that is exactly what |∇d| = 12 did to the dense grow().
        assert!(
            bad < 0.04 && worst < 6.0,
            "{:.1}% of band voxels violate |∇d| ≤ 1 (worst {worst:.2}) — worse than the \
             known blend drift (~3.1% / 4.9 with every brush incl. a hard-edged one). \
             The dense grow() shipped 11.1% / 12.00.",
            bad * 100.0
        );
    }

    /// Lower must carve the ball and nothing else. The shipped bug computed
    /// `max(cur, ball)` instead of `max(cur, -ball)` — keep-the-ball-carve-the-box —
    /// so every dig blasted a write-box-sized square crater ("massive squares",
    /// a Solar playtest). The dab: radius 1.3, strength 0.6 — the dig_tool defaults.
    #[test]
    fn lower_carves_a_ball_not_the_write_box() {
        let mut f = ChunkField::new(0.75);
        f.fill_slab(Vec3::new(-30.0, -12.0, -30.0), Vec3::new(30.0, 0.0, 30.0), 0.0, [0.5; 3]);
        let (radius, strength) = (1.3f32, 0.6f32);
        let r_eff = radius * strength;
        let center = Vec3::new(0.0, 0.0, 0.0); // on the surface
        f.sculpt(Brush::Lower, center, radius, strength, BrushProfile::default());

        // Inside the ball: air now (was surface).
        assert!(f.d(center) > 0.0, "dig center still solid: {}", f.d(center));
        assert!(
            f.d(center - Vec3::Y * (r_eff * 0.5)) > 0.0,
            "just below the dig center should be carved"
        );
        // Well outside the ball but inside the brush's write box (radius + band + 1
        // voxel ≈ 5 units): the surface must be untouched. This is the assertion the
        // inverted CSG fails — it read +band (open air) everywhere here.
        for x in [-4.0f32, 4.0] {
            for z in [-4.0f32, 4.0] {
                let p = Vec3::new(x, -1.0, z); // a unit under the old surface
                assert!(
                    f.d(p) < 0.0,
                    "ground at {p:?} was carved away — Lower ate the write box, \
                     not the ball (d = {})",
                    f.d(p)
                );
            }
        }
        // And the crater must not out-reach the smoothed ball by more than the blend.
        let k = (1.0 - BrushProfile::default().hardness) * radius * 0.5;
        let deep = center - Vec3::Y * (r_eff + k + 0.8);
        assert!(f.d(deep) < 0.0, "crater reaches deeper than ball + blend: d = {}", f.d(deep));
    }

    /// The collider-mirror primitive: after sculpting an authority field, copying
    /// the touched chunks + one renormalize ring into a stale clone makes the two
    /// agree byte-for-byte (renormalize spills constraint writes one chunk out —
    /// copying only `touched` leaves ring chunks stale, which is a divergence).
    #[test]
    fn copy_chunks_from_syncs_a_stale_mirror_exactly() {
        let mut authority = rolling_terrain();
        let mut mirror = authority.clone();
        let touched = authority.sculpt(
            Brush::Lower,
            Vec3::new(5.0, 0.0, -3.0),
            6.0,
            0.9,
            BrushProfile::default(),
        );
        assert!(!touched.is_empty());
        let mut region: Vec<[i32; 3]> = Vec::new();
        for c in &touched {
            for dz in -1..=1 {
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        region.push([c[0] + dx, c[1] + dy, c[2] + dz]);
                    }
                }
            }
        }
        region.sort_unstable();
        region.dedup();
        mirror.copy_chunks_from(&authority, &region);
        assert_eq!(
            authority.to_bytes(),
            mirror.to_bytes(),
            "mirror must be byte-identical to the authority after the copy"
        );
    }

    /// Sparsity is the whole point: memory must track the surface, not the volume.
    #[test]
    fn a_big_field_stores_only_its_surface() {
        let f = rolling_terrain();
        let mb = f.memory_bytes() as f32 / 1.0e6;
        // The slab spans 120×40×120 units at 1.5 → a dense grid would be ~80×27×80
        // ≈ 173k voxels; the point is that this scales with area, not volume, so assert
        // a real ceiling rather than a tautology.
        println!("rolling terrain: {} data chunks, {mb:.1} MB", f.data_chunks());
        assert!(mb < 12.0, "{mb:.1} MB for a 120-unit terrain — sparsity isn't working");
        assert!(f.data_chunks() > 0);
    }

    /// Air stays free. This is what makes an unbounded map affordable: sky costs nothing,
    /// and there is no `ensure_contains`/`MAX_DIM` ceiling to hit.
    #[test]
    fn empty_space_and_growth_are_free() {
        let mut f = ChunkField::new(1.5);
        assert_eq!(f.memory_bytes(), 0, "an empty field must allocate nothing");
        f.sculpt(Brush::Raise, Vec3::ZERO, 5.0, 1.0, BrushProfile::default());
        let near = f.memory_bytes();
        // Sculpt 3 km away — no bounds, no realloc of the world, no cap.
        f.sculpt(Brush::Raise, Vec3::new(3000.0, 0.0, 3000.0), 5.0, 1.0, BrushProfile::default());
        let far = f.memory_bytes();
        assert!(far > near, "a distant edit must allocate its own chunks");
        assert!(
            far < near * 3,
            "a distant edit cost {far} vs {near} — it should cost the same handful of \
             chunks, not fill the space between"
        );
        assert!(f.d(Vec3::new(3000.0, -1.0, 3000.0)) < f.band(), "the far edit must exist");
    }

    #[test]
    fn raycast_finds_the_ground_and_misses_the_sky() {
        let f = rolling_terrain();
        let hit = f
            .raycast(Vec3::new(0.0, 40.0, 0.0), Vec3::NEG_Y, 200.0)
            .expect("a ray straight down must hit the ground");
        assert!(f.d(hit).abs() < f.voxel() * 0.5, "hit isn't on the surface: d = {}", f.d(hit));
        assert!(hit.y > -5.0 && hit.y < 20.0, "hit at a silly height: {hit:?}");
        assert!(
            f.raycast(Vec3::new(0.0, 40.0, 0.0), Vec3::Y, 200.0).is_none(),
            "a ray into the sky must miss"
        );
    }

    /// Existing projects must just open — a 192 MB field included.
    #[test]
    fn dense_tfield_migrates_into_chunks() {
        let mut t = Terrain::flat([64, 40, 64], [0.0; 3], [24.0, 12.0, 24.0], 0.0, [0.4, 0.6, 0.3]);
        for i in 0..6 {
            let a = i as f32 * 1.9;
            t.sculpt(
                Brush::Raise,
                [a.cos() * 12.0, 1.0, a.sin() * 12.0],
                6.0,
                0.9,
                BrushProfile::default(),
            );
        }
        let dense_bytes = t.baked.distance.len() * 8;
        let f = ChunkField::from_dense(&t.baked, 0.75);

        // Same surface, sampled through a completely different representation.
        let mut worst = 0.0f32;
        let mut checked = 0;
        for i in 0..40 {
            let a = i as f32 * 0.31;
            let p = Vec3::new(a.cos() * 10.0, 0.0, a.sin() * 10.0);
            if let Some(hit) = f.raycast(p + Vec3::Y * 30.0, Vec3::NEG_Y, 100.0) {
                // The dense field's own value at the sparse field's hit should be ~0.
                let dd = t.baked_distance_at([hit.x, hit.y, hit.z]);
                worst = worst.max(dd.abs());
                checked += 1;
            }
        }
        assert!(checked > 25, "migration test only landed {checked} rays");
        assert!(worst < 1.5, "migrated surface drifts from the original by {worst:.2} units");

        // ...and the ground must be solid all the way down, not a shell.
        //
        // The raycast above cannot see this: it comes from above and stops at the first
        // surface, which was always the right one. Underneath it, the import was leaving
        // every voxel deeper than the band as the air a fresh chunk starts out as — so the
        // field held a hollow crust with a spurious inner surface a band below the real
        // one, and the mesher faithfully triangulated both. Invisible to a top-down probe;
        // obvious the moment terrain was rasterized. Assert the inside directly.
        for i in 0..20 {
            let a = i as f32 * 0.31;
            let p = Vec3::new(a.cos() * 8.0, -6.0, a.sin() * 8.0);
            let d = f.d(p);
            assert!(d < 0.0, "the field is AIR at {p:?} (d = {d:+.2}), 6 units underground");
        }

        let sparse = f.memory_bytes();
        println!(
            "dense {:.1} MB -> sparse {:.1} MB ({} chunks)",
            dense_bytes as f32 / 1.0e6,
            sparse as f32 / 1.0e6,
            f.data_chunks()
        );
        // not asserting "sparse < dense" here, because on a TOY field it isn't true and
        // saying so would be a lie: a 32³ chunk is 256 KB, so a 48-unit test terrain
        // rounds up to a few chunks and can cost more than the dense grid it came from.
        // Sparsity is a scale property — it wins when the volume grows and the surface
        // doesn't (a 433×406×460-unit field is 192 MB dense; only its band is worth
        // storing). What must hold at every scale is an absolute ceiling.
        assert!(
            sparse < 8_000_000,
            "migrated field is {:.1} MB — far more than its band can justify",
            sparse as f32 / 1.0e6
        );
        // The source field is itself not a distance field: the dense brushes never
        // enforced |∇d| ≤ 1 either (they nudge voxels by weight, the same mistake this
        // module's first cut made). A faithful import cannot be cleaner than its input,
        // so this asserts "no worse than the source", not "correct" — the redistance pass
        // that would actually fix it is out of P1.
        let (worst_g, bad) = f.lipschitz_audit();
        println!("migrated field: worst |∇d| {worst_g:.2}, {:.1}% bad (source is itself non-SDF)", bad * 100.0);
        assert!(
            bad < 0.10,
            "migrated field violates |∇d| ≤ 1 at {:.1}% (worst {worst_g:.2}) — worse than \
             the ~4.8% the dense source itself carries",
            bad * 100.0
        );
    }

    /// The sculpt fast-path: after the dense authority changes under a dab, a regional
    /// refresh must move the ChunkField's surface to match — without a full re-import.
    /// This is what makes editing a big terrain in the editor stay smooth (P2d).
    #[test]
    fn regional_refresh_tracks_a_dense_edit() {
        // Flat ground migrated to a chunk field: surface at y = 0.
        let mut t = Terrain::flat([64, 40, 64], [0.0; 3], [24.0, 12.0, 24.0], 0.0, [0.4, 0.6, 0.3]);
        let mut f = ChunkField::from_dense(&t.baked, 0.75);
        let probe = Vec3::new(0.0, 0.0, 0.0);
        let before = f
            .raycast(probe + Vec3::Y * 20.0, Vec3::NEG_Y, 100.0)
            .expect("flat ground is hit");
        assert!(before.y.abs() < 1.0, "flat surface should be near y=0, got {:.2}", before.y);

        // Raise a bump in the dense authority (the editor's real sculpt), like a stroke.
        for _ in 0..8 {
            t.sculpt(Brush::Raise, [0.0, 0.5, 0.0], 5.0, 1.0, BrushProfile::default());
        }

        // Refresh only the box the dab touched — the whole field must not be re-imported.
        let touched = f.refresh_from_dense_region(
            &t.baked,
            Vec3::new(-6.0, -2.0, -6.0),
            Vec3::new(6.0, 6.0, 6.0),
        );
        assert!(!touched.is_empty(), "a dab must dirty at least one chunk");

        // The chunk field's surface now follows the raised dense field.
        let after = f
            .raycast(probe + Vec3::Y * 20.0, Vec3::NEG_Y, 100.0)
            .expect("raised ground is hit");
        assert!(
            after.y > before.y + 1.0,
            "regional refresh should have RAISED the surface: {:.2} -> {:.2}",
            before.y,
            after.y
        );
        // ...and it matches the dense authority there (the refresh is faithful, not approx).
        let dd = t.baked_distance_at([after.x, after.y, after.z]);
        assert!(dd.abs() < 1.5, "refreshed surface drifts {dd:.2} from the dense field");

        // Ground outside the refreshed box is untouched — the refresh was regional, not a
        // silent full rebuild (which would defeat the whole point on a large terrain).
        let far = f
            .raycast(Vec3::new(18.0, 20.0, 18.0), Vec3::NEG_Y, 100.0)
            .expect("far ground still hit");
        assert!(far.y.abs() < 1.0, "far ground should stay flat at y=0, got {:.2}", far.y);
    }

    /// **A big field reads back the same on several threads as it was saved.**
    /// Its data chunks are decoded in parts on several threads (a 15 MB field
    /// read on the frame was half a second of decoding, one chunk after
    /// another): read back and saved again, it is the same bytes, so every
    /// chunk came back where it was and as it was; and a file torn part way
    /// through one is still refused.
    #[test]
    fn a_big_field_decodes_on_several_threads_to_what_it_saved() {
        let f = crate::procgen::generate_planet(&crate::procgen::PlanetFill {
            seed: 5,
            radius: 120.0,
            voxel: 1.5,
            relief: 8.0,
            cave_depth: 20.0,
            ..Default::default()
        });
        assert!(f.data_chunks() >= 2 * DECODE_PER_THREAD, "{} data chunks: one thread would do them all", f.data_chunks());
        let bytes = f.to_bytes();
        let back = ChunkField::from_bytes(&bytes).expect("the field reads back");
        assert_eq!(back.data_chunks(), f.data_chunks());
        assert!(back.to_bytes() == bytes, "the field read back is not the field saved");
        assert!(ChunkField::from_bytes(&bytes[..bytes.len() / 2]).is_none(), "a torn file was read");
    }

    /// Save/load round-trip: distances within one i8 quantization step, colours exact,
    /// uniform solid interior preserved (a hollow save would shadow/collide wrong),
    /// and the encoding deterministic (byte-identical re-save — the autosave/backup
    /// machinery diffs on bytes).
    #[test]
    fn cfield_round_trips_within_quantization() {
        let f = rolling_terrain();
        let bytes = f.to_bytes();
        let g = ChunkField::from_bytes(&bytes).expect("parse back");
        assert_eq!(g.voxel(), f.voxel());
        let step = f.band() / 127.0;
        // Compare over every stored voxel of the original.
        for c in f.chunk_coords() {
            for lz in 0..CHUNK {
                for ly in 0..CHUNK {
                    for lx in 0..CHUNK {
                        let i = [c[0] * CHUNK + lx, c[1] * CHUNK + ly, c[2] * CHUNK + lz];
                        let (a, b) = (f.voxel_at(i), g.voxel_at(i));
                        assert!(
                            (a - b).abs() <= step * 0.51,
                            "voxel {i:?}: {a} vs {b} (step {step})"
                        );
                    }
                }
            }
        }
        // Solid interior sentinels survive (deep chunks must stay rock). The slab is
        // solid from y=-20 to 0; y=-10 is deep interior.
        let deep = Vec3::new(0.0, -10.0, 0.0);
        assert!(f.d(deep) < 0.0, "test precondition: the slab interior is solid");
        assert!(g.d(deep) < 0.0, "deep interior read as air after round-trip");
        // Determinism + quantization idempotence: re-saving the parsed field is
        // byte-identical (values already sit on the quantization lattice).
        assert_eq!(bytes, g.to_bytes());
        // Colour exactness on a surface point.
        let p = f.raycast(Vec3::new(0.0, 40.0, 0.0), Vec3::NEG_Y, 100.0).unwrap();
        assert_eq!(f.color(p), g.color(p));
    }

    /// Undo swap: snapshot → sculpt → apply_undo restores exactly; the returned
    /// inverse redoes exactly. This is the 2.5 MB replacement for 192 MB strokes.
    #[test]
    fn chunk_undo_swaps_exactly() {
        let mut f = rolling_terrain();
        let center = Vec3::new(10.0, 2.0, -5.0);
        let cand = f.chunks_in_box(center, 12.0);
        let undo = f.snapshot_chunks(&cand);
        let before = f.to_bytes();
        let touched = f.sculpt(Brush::Raise, center, 8.0, 1.0, BrushProfile::default());
        assert!(!touched.is_empty());
        // Every touched chunk was inside the candidate (snapshot) set.
        for t in &touched {
            assert!(cand.contains(t), "brush touched {t:?} outside its candidate box");
        }
        let after = f.to_bytes();
        assert_ne!(before, after, "the dab must change the field");
        let redo = f.apply_undo(&undo);
        assert_eq!(f.to_bytes(), before, "undo must restore the exact pre-stroke field");
        f.apply_undo(&redo);
        assert_eq!(f.to_bytes(), after, "redo must restore the exact post-stroke field");
        // And it's small — the whole point.
        assert!(undo.memory_bytes() < 40 * 1024 * 1024);
    }

    /// The shadow proxy: correct sign + near-surface values where it matters, and the
    /// chamfer sweep re-expands clamped far-air so a shadow march can take real steps.
    #[test]
    fn shadow_proxy_matches_field_and_expands_air() {
        let f = rolling_terrain();
        let baked = f.to_dense(128).expect("non-empty field has a proxy");
        // Near-surface agreement: sample the proxy where the field has a surface.
        let hit = f.raycast(Vec3::new(0.0, 40.0, 0.0), Vec3::NEG_Y, 100.0).unwrap();
        let t = Terrain { baked: baked.clone() };
        let pd = t.sample([hit.x, hit.y, hit.z]);
        assert!(
            pd.abs() < f.voxel() * 3.0,
            "proxy reads {pd:.2} at the field surface (proxy voxel {:.2})",
            2.0 * baked.half_extent[0] / (baked.dims[0] - 1) as f32
        );
        // Sign agreement well inside / well outside.
        assert!(t.sample([hit.x, hit.y - 6.0, hit.z]) < 0.0, "under the surface must be solid");
        // Far air must exceed the band clamp after the chamfer sweep — otherwise the
        // proxy would cap every shadow step at ~band and starve the march.
        let up = t.sample([hit.x, hit.y + 30.0, hit.z]);
        assert!(
            up > f.band() * 2.0,
            "chamfer failed: 30 units above the surface reads {up:.2} (band {:.2})",
            f.band()
        );
    }

    /// Texture ops ride the colour alpha channel (the splat slot), exactly like the
    /// dense field: fill_texture floods it, paint_texture writes near-surface only.
    #[test]
    fn texture_slots_ride_alpha() {
        let mut f = rolling_terrain();
        f.fill_texture(3);
        let hit = f.raycast(Vec3::new(5.0, 40.0, 5.0), Vec3::NEG_Y, 100.0).unwrap();
        assert_eq!(f.color(hit)[3], 3);
        let touched = f.paint_texture(hit, 6.0, 7);
        assert!(!touched.is_empty());
        assert_eq!(f.color(hit)[3], 7, "painted slot lands at the brush centre");
        let far = f.raycast(Vec3::new(-40.0, 40.0, -40.0), Vec3::NEG_Y, 100.0).unwrap();
        assert_eq!(f.color(far)[3], 3, "far voxels keep the filled slot");
    }

    /// `fill_with_rgba` authors the palette slot per voxel (alpha byte) and it
    /// survives serialization; the plain `fill_with` stays untextured (sentinel 255).
    #[test]
    fn fill_with_rgba_authors_slots() {
        let mut f = ChunkField::new(1.0);
        let sphere = |p: Vec3| p.length() - 8.0;
        f.fill_with_rgba(Vec3::splat(-9.0), Vec3::splat(9.0), sphere, |p| {
            let slot = if p.y > 0.0 { 2 } else { 5 };
            [200, 180, 160, slot]
        });
        let top = f.raycast(Vec3::new(0.0, 20.0, 0.0), Vec3::NEG_Y, 40.0).unwrap();
        let bot = f.raycast(Vec3::new(0.0, -20.0, 0.0), Vec3::Y, 40.0).unwrap();
        assert_eq!(f.color(top)[3], 2, "north hemisphere carries slot 2");
        assert_eq!(f.color(bot)[3], 5, "south hemisphere carries slot 5");
        let back = ChunkField::from_bytes(&f.to_bytes()).unwrap();
        assert_eq!(back.color(top)[3], 2, "slot survives the cfield round-trip");

        let mut plain = ChunkField::new(1.0);
        plain.fill_with(Vec3::splat(-9.0), Vec3::splat(9.0), sphere, |_| [0.5, 0.5, 0.5]);
        let hit = plain.raycast(Vec3::new(0.0, 20.0, 0.0), Vec3::NEG_Y, 40.0).unwrap();
        assert_eq!(plain.color(hit)[3], 255, "fill_with keeps the untextured sentinel");
    }

    /// `bounds` covers data and solid interior, and grows when sculpting outward —
    /// the proxy/framing box for an unbounded field.
    #[test]
    fn bounds_track_content() {
        let mut f = ChunkField::new(1.0);
        f.fill_slab(Vec3::new(-10.0, -4.0, -10.0), Vec3::new(10.0, 4.0, 10.0), 0.0, [0.5; 3]);
        let (lo, hi) = f.bounds().unwrap();
        assert!(lo.x <= -10.0 && hi.x >= 10.0 && lo.y <= -4.0);
        f.sculpt(Brush::Raise, Vec3::new(60.0, 0.0, 0.0), 6.0, 1.0, BrushProfile::default());
        let (_, hi2) = f.bounds().unwrap();
        assert!(hi2.x >= 60.0, "sculpting outward must grow the bounds ({} < 60)", hi2.x);
    }
}

#[cfg(test)]
mod yield_tests {
    use super::*;

    /// The measurement has to be additive: sum the reports over a shaft and you
    /// get the volume that actually left the field. A mining game that pays out
    /// per dab needs a careful shaft and a sloppy cavern to differ by the truth,
    /// not by the dab count.
    #[test]
    fn summed_yield_equals_the_volume_that_left_the_field() {
        let mut f = ChunkField::new(0.5);
        // A solid block to cut into.
        f.fill_with(
            Vec3::splat(-40.0),
            Vec3::splat(40.0),
            |p: Vec3| p.y - 20.0,
            |_| [0.5, 0.5, 0.5],
        );

        let solid = |f: &ChunkField| -> f64 {
            // Ground truth: total occupancy over the region we touch.
            let mut v = 0.0;
            let n = 60;
            for iz in -n..=n {
                for iy in -n..=n {
                    for ix in -n..=n {
                        v += f64::from(occupancy(f.voxel_at([ix, iy, iz]), f.voxel));
                    }
                }
            }
            v * f64::from(f.voxel).powi(3)
        };

        let before = solid(&f);
        let mut reported = 0.0;
        // A shaft: eight overlapping dabs straight down.
        for i in 0..8 {
            let c = Vec3::new(0.0, 18.0 - i as f32 * 1.2, 0.0);
            let (_, y) = f.sculpt_measured(Brush::Lower, c, 3.0, 1.0, BrushProfile::default());
            reported += y.removed - y.added;
        }
        let actual = before - solid(&f);
        assert!(actual > 0.0, "the shaft removed something");
        let err = (reported - actual).abs() / actual;
        assert!(
            err < 0.02,
            "summed yield {reported:.3} must match the volume removed {actual:.3} (err {:.2}%)",
            err * 100.0
        );
    }

    /// Removal is attributed to the palette slot that was standing there, and
    /// the parts add up — `removed == untextured + sum(slots)` is what lets a
    /// caller check its own arithmetic.
    #[test]
    fn yield_is_split_by_the_palette_slot_that_was_there() {
        let mut f = ChunkField::new(0.5);
        f.fill_with(
            Vec3::splat(-40.0),
            Vec3::splat(40.0),
            |p: Vec3| p.y - 20.0,
            |_| [0.5, 0.5, 0.5],
        );
        f.fill_texture(4);
        // A seam of a different material, narrower than the dig that follows,
        // so the report has to distinguish the two materials rather than just
        // naming whichever one it met first.
        f.paint_texture(Vec3::new(0.0, 19.0, 0.0), 1.0, 9);

        let (_, y) = f.sculpt_measured(
            Brush::Lower,
            Vec3::new(0.0, 19.0, 0.0),
            3.0,
            1.0,
            BrushProfile::default(),
        );
        assert!(y.removed > 0.0, "it dug something");
        let parts: f64 = y.untextured + y.slots.values().sum::<f64>();
        assert!(
            (parts - y.removed).abs() < 1e-9,
            "removed {} must equal untextured {} + slots {}",
            y.removed,
            y.untextured,
            y.slots.values().sum::<f64>()
        );
        assert!(y.slots.contains_key(&9), "the painted seam is reported: {:?}", y.slots);
        assert!(y.slots.contains_key(&4), "so is the rock around it: {:?}", y.slots);
    }

    /// A dab that changes nothing reports zero, not nothing — "I dug air" has to
    /// be distinguishable from "the report has not arrived".
    #[test]
    fn a_dab_that_moves_nothing_reports_zero() {
        let mut f = ChunkField::new(0.5);
        f.fill_with(
            Vec3::splat(-40.0),
            Vec3::splat(40.0),
            |p: Vec3| p.y - 20.0,
            |_| [0.5, 0.5, 0.5],
        );
        // Far above the surface, in open air.
        let (_, y) =
            f.sculpt_measured(Brush::Lower, Vec3::new(0.0, 80.0, 0.0), 2.0, 1.0, BrushProfile::default());
        assert_eq!(y.removed, 0.0);
        assert_eq!(y.added, 0.0);
        assert!(y.slots.is_empty());
    }

    /// The palette read is the point query the card asks for: `None` where the
    /// field is untextured, so "plain rock" and "slot 255" stay distinct.
    #[test]
    fn slot_at_reads_what_paint_texture_wrote() {
        let mut f = ChunkField::new(0.5);
        f.fill_with(
            Vec3::splat(-40.0),
            Vec3::splat(40.0),
            |p: Vec3| p.y - 20.0,
            |_| [0.5, 0.5, 0.5],
        );
        let hit = Vec3::new(0.0, 19.5, 0.0);
        assert_eq!(f.slot_at(hit), None, "an untextured field answers None");
        f.fill_texture(3);
        assert_eq!(f.slot_at(hit), Some(3));
        f.paint_texture(hit, 6.0, 7);
        assert_eq!(f.slot_at(hit), Some(7));
    }

    /// **A soft texture brush has a ragged rim, not a stepped one.** A voxel
    /// holds one slot, so past the hard core each takes it by chance, its
    /// chance the brush's weight there: the whole core and about the weight's
    /// share of the rim are painted, nothing past the radius, and the same
    /// dab twice paints the same voxels. No brush is the full ball, as ever.
    #[test]
    fn a_soft_texture_brush_paints_its_rim_by_weight() {
        let ground = || {
            let mut f = ChunkField::new(0.25);
            f.fill_with(Vec3::splat(-20.0), Vec3::splat(20.0), |p: Vec3| p.y, |_| [0.5, 0.5, 0.5]);
            f
        };
        let (centre, radius) = (Vec3::ZERO, 6.0);
        let profile = crate::BrushProfile { hardness: 0.4, falloff: crate::Falloff::Linear };
        // Painted surface voxels by ring: (painted, expected) per band of t.
        let survey = |f: &ChunkField| {
            let (lo, hi) = f.voxel_range(centre, radius + 1.0);
            let (band, mut core, mut core_n, mut rim, mut rim_want, mut outside) = (f.band(), 0, 0, 0, 0.0f32, 0);
            for iz in lo[2]..=hi[2] {
                for iy in lo[1]..=hi[1] {
                    for ix in lo[0]..=hi[0] {
                        if f.voxel_at([ix, iy, iz]).abs() > band {
                            continue;
                        }
                        let dist = (Vec3::new(ix as f32, iy as f32, iz as f32) * f.voxel() - centre).length();
                        let painted = f.color_at([ix, iy, iz])[3] == 7;
                        if dist > radius {
                            outside += usize::from(painted);
                        } else if dist / radius <= profile.hardness {
                            core_n += 1;
                            core += usize::from(painted);
                        } else {
                            rim += usize::from(painted);
                            rim_want += profile.weight(dist, radius);
                        }
                    }
                }
            }
            (core, core_n, rim, rim_want, outside)
        };
        let mut soft = ground();
        soft.paint_texture_with(centre, radius, 7, profile);
        let (core, core_n, rim, rim_want, outside) = survey(&soft);
        assert!(core_n > 100, "the fixture: a core of surface voxels: {core_n}");
        assert_eq!(core, core_n, "every voxel in the hard core takes the slot");
        assert_eq!(outside, 0, "nothing past the radius");
        let share = rim as f32 / rim_want;
        assert!((0.85..1.15).contains(&share), "the rim is painted by weight: {rim} voxels where {rim_want:.0} are due");
        let mut again = ground();
        again.paint_texture_with(centre, radius, 7, profile);
        again.paint_texture_with(centre, radius, 7, profile);
        assert_eq!(survey(&again), survey(&soft), "the same dab paints the same voxels");
        let mut hard = ground();
        hard.paint_texture(centre, radius, 7);
        let (hcore, _, hrim, _, houtside) = survey(&hard);
        assert_eq!(houtside, 0);
        assert!(hcore == core_n && hrim as f32 > rim_want * 1.5, "no brush paints the whole ball: {hrim} rim voxels");
    }
}

#[cfg(test)]
mod fine_paint_tests {
    use super::*;

    /// Flat ground with its top at y = 0.3, between two voxel layers, every
    /// voxel of it slot 1.
    fn ground() -> ChunkField {
        let mut f = ChunkField::new(1.0);
        f.fill_with(Vec3::splat(-24.0), Vec3::splat(24.0), |p: Vec3| p.y - 0.3, |_| [0.5, 0.5, 0.5]);
        f.fill_texture(1);
        f.take_changed();
        f.take_fine_dirty();
        f
    }

    fn mem(f: &ChunkField) -> FieldMemory {
        f.memory(&mut std::collections::HashSet::new())
    }

    /// The slot `slot_at` reads at global sub-voxel `j` of a field at `factor`.
    fn sub_slot(f: &ChunkField, j: [i32; 3], factor: u8) -> Option<u8> {
        f.slot_at(Vec3::new(j[0] as f32, j[1] as f32, j[2] as f32) * (f.voxel() / factor as f32))
    }

    /// Every sub-voxel of the two layers the surface lies between, within
    /// `reach` of `centre`, painted exactly where it is within `radius`.
    fn assert_ball(f: &ChunkField, factor: u8, centre: Vec3, radius: f32, slot: u8, reach: f32) {
        let step = f.voxel() / factor as f32;
        let n = (reach / step).ceil() as i32 + 1;
        let (cx, cz) = ((centre.x / step).round() as i32, (centre.z / step).round() as i32);
        let (mut inside, mut outside) = (0, 0);
        for jy in [0, 1] {
            for jz in cz - n..=cz + n {
                for jx in cx - n..=cx + n {
                    let j = [jx, jy, jz];
                    let p = Vec3::new(jx as f32, jy as f32, jz as f32) * step;
                    let dist = (p - centre).length();
                    if dist > reach {
                        continue;
                    }
                    let got = sub_slot(f, j, factor);
                    if dist <= radius {
                        inside += 1;
                        assert_eq!(got, Some(slot), "sub-voxel {j:?}, {dist:.3} from the centre of a dab {radius} across, is not painted");
                    } else {
                        outside += 1;
                        assert_eq!(got, Some(1), "sub-voxel {j:?}, {dist:.3} from the centre of a dab {radius} across, is painted");
                    }
                }
            }
        }
        assert!(inside > 0 && outside > 0, "the fixture: {inside} inside, {outside} outside");
    }

    /// **A fine dab paints a shape finer than a voxel.** Under half a voxel
    /// across it paints sub-voxels alone, so nothing re-meshes; across many
    /// voxels it paints the voxels too, but the shape `slot_at` reads is the
    /// ball of sub-voxels, not the cubes of the voxels painted beside it.
    #[test]
    fn a_fine_stroke_paints_a_shape_narrower_than_a_voxel() {
        for factor in [2u8, 4] {
            let mut f = ground();
            f.set_fine_paint(factor);
            let centre = Vec3::new(4.13, 0.3, 4.07);
            let touched = f.paint_texture(centre, 0.4, 5);
            assert!(touched.is_empty(), "{factor}×: a dab under half a voxel wrote voxels of {touched:?}");
            assert_eq!(f.take_changed(), None, "{factor}×: and changed no voxel");
            assert!(!f.take_fine_dirty().is_empty(), "{factor}×: it says which blocks it painted");
            assert_ball(&f, factor, centre, 0.4, 5, 2.0);
            // A voxel away, the voxels' slot as ever.
            assert_eq!(f.slot_at(centre + Vec3::X), Some(1));

            let mut f = ground();
            f.set_fine_paint(factor);
            let centre = Vec3::new(-3.11, 0.3, 2.93);
            assert!(!f.paint_texture(centre, 2.3, 5).is_empty(), "a dab of voxels writes them");
            assert_ball(&f, factor, centre, 2.3, 5, 4.5);
            // The voxels took it as ever, for the meshes and every coarse reader.
            f.set_fine_paint(0);
            assert_eq!(f.slot_at(centre), Some(5));
        }
    }

    /// **Off, nothing changes.** The voxels paint as they always did and no
    /// page is made: the same dabs give the same field, byte for byte.
    #[test]
    fn fine_paint_off_paints_as_ever() {
        let (mut a, mut b) = (ground(), ground());
        b.set_fine_paint(2);
        b.set_fine_paint(0);
        for (c, r) in [(Vec3::new(1.2, 0.3, -2.0), 2.7), (Vec3::new(-5.0, 0.3, 3.3), 0.4)] {
            assert_eq!(a.paint_texture(c, r, 6), b.paint_texture(c, r, 6));
        }
        assert_eq!(mem(&b).fine, 0);
        assert!(b.take_fine_dirty().is_empty());
        assert_eq!(a.to_bytes(), b.to_bytes());
    }

    /// **A page costs its block and no more.** On with nothing painted
    /// fine costs nothing; a dab inside one block makes one page of
    /// (8·factor)³ bytes there and leaves the voxels' bytes as they were; a
    /// dab across a block's edge makes two.
    #[test]
    fn a_fine_page_costs_its_block_and_no_more() {
        for (factor, page) in [(2u8, 16usize * 16 * 16), (4, 32 * 32 * 32)] {
            let mut f = ground();
            let before = mem(&f);
            assert_eq!(before.fine, 0);
            f.set_fine_paint(factor);
            assert_eq!(mem(&f), before, "{factor}×: turned on, with nothing painted fine");
            f.paint_texture(Vec3::new(4.1, 0.3, 4.1), 0.3, 5);
            let m = mem(&f);
            assert_eq!(m.data, before.data, "{factor}×: the voxels cost what they did");
            // Its page, and the chunk's table of them (128 B of block entries).
            assert!((page..page + 256).contains(&m.fine), "{factor}×: one block's page is {page} bytes; the fine paint holds {}", m.fine);
            assert_eq!((m.stand_ins, m.total() - m.tables), (before.stand_ins, before.total() - before.tables + m.fine));
            assert_eq!(f.take_fine_dirty(), vec![([0, 0, 0], 0)]);
            // Across the edge between blocks 0 and 1 of the chunk.
            let mut f = ground();
            f.set_fine_paint(factor);
            f.paint_texture(Vec3::new(7.9, 0.3, 4.1), 0.49, 5);
            let m = mem(&f);
            assert!((2 * page..2 * page + 256).contains(&m.fine), "{factor}×: two pages, {}", m.fine);
            assert_eq!(f.take_fine_dirty(), vec![([0, 0, 0], 0), ([0, 0, 0], 1)]);
        }
    }

    /// **Fine paint is saved, and an older engine reads the coarse paint.**
    /// The pages go in a section after every other, so the bytes before it
    /// are exactly the save of the same voxels with no fine paint, which is
    /// all a reader that does not know the section reads.
    #[test]
    fn fine_paint_round_trips_and_an_older_reader_ignores_it() {
        let plain = ground();
        let mut f = ground();
        f.set_fine_paint(4);
        let centre = Vec3::new(-6.2, 0.3, 1.1);
        f.paint_texture(centre, 0.45, 5);
        f.paint_texture(Vec3::new(30.0, 0.3, 0.2), 0.45, 9);
        let bytes = f.to_bytes();
        let coarse = plain.to_bytes();
        assert!(bytes.len() > coarse.len() && bytes.starts_with(&coarse), "the fine paint is a section after the rest");
        assert_eq!(&bytes[coarse.len()..coarse.len() + 4], b"FINE");

        let mut back = ChunkField::from_bytes(&bytes).expect("reads");
        assert_eq!(back.fine_factor(), 4);
        assert_eq!(back.slot_at(centre), Some(1), "read, the fine paint is off until its terrain turns it on");
        back.set_fine_paint(4);
        assert_eq!(mem(&back).fine, mem(&f).fine);
        assert_ball(&back, 4, centre, 0.45, 5, 1.5);
        assert_eq!(back.slot_at(Vec3::new(30.0, 0.3, 0.2)), Some(9));
        assert_eq!(back.to_bytes(), bytes, "and saves the same again");

        // What an older engine reads: the voxels' paint, whole.
        let old = ChunkField::from_bytes(&coarse).expect("the prefix is a whole field");
        assert_eq!(old.to_bytes(), coarse);

        // A section of a version this does not know is passed over.
        let mut future = bytes.clone();
        future[coarse.len() + 4] = 9;
        let read = ChunkField::from_bytes(&future).expect("a newer section is passed over");
        assert_eq!((read.fine_factor(), mem(&read).fine), (0, 0));
        // One that does not parse fails the read, as any malformed record does.
        assert!(ChunkField::from_bytes(&bytes[..bytes.len() - 1]).is_none());
    }

    /// **A chunk painted only finer than a voxel is an edit.** A generated
    /// field saves its edits alone; a dab that changed no voxel still put
    /// its chunk among them, and laid back over the generator's ground it
    /// reads as painted.
    #[test]
    fn an_edited_fine_chunk_is_in_a_delta_save() {
        let mut f = ground();
        f.generated = true;
        f.edited.clear();
        f.set_spec("test".into());
        let base = f.clone();
        f.set_fine_paint(2);
        let centre = Vec3::new(40.3, 0.3, -12.6);
        assert!(f.paint_texture(centre, 0.4, 5).is_empty());
        assert_eq!(f.edited_count(), 1);
        assert!(f.is_edited(chunk_of([40, 0, -13])));
        let edits = ChunkField::from_bytes(&f.to_bytes()).expect("reads");
        assert!(edits.is_delta());
        let mut back = edits.lay_over(base);
        back.set_fine_paint(2);
        assert_ball(&back, 2, centre, 0.4, 5, 1.5);
    }

    /// **Undo takes the fine paint back, and redo brings it again**, and
    /// each time says which blocks changed, for whatever draws them.
    #[test]
    fn an_undo_restores_fine_paint() {
        let mut f = ground();
        f.set_fine_paint(2);
        let centre = Vec3::new(2.2, 0.3, 2.2);
        let coords = f.chunks_in_box(centre, 1.7);
        let undo = f.snapshot_chunks(&coords);
        f.paint_texture(centre, 1.7, 5);
        f.paint_texture(centre + Vec3::X * 0.6, 0.45, 7);
        let painted = f.take_fine_dirty();
        assert!(!painted.is_empty());
        let after = f.to_bytes();
        let redo = f.apply_undo(&undo);
        assert_eq!(f.slot_at(centre), Some(1));
        assert_eq!(f.take_fine_dirty(), painted, "undo names the blocks it took the pages from");
        assert_eq!(f.to_bytes(), ground().to_bytes(), "and leaves the field as it was");
        f.apply_undo(&redo);
        assert_eq!(f.take_fine_dirty(), painted);
        assert_eq!(f.to_bytes(), after);
        assert_eq!(f.slot_at(centre + Vec3::X * 0.6), Some(7));
    }

    /// **Off, a brush keeps the pages there are in step.** Pages stay when
    /// the fine paint is turned off, unread; ground painted over meanwhile
    /// shows what was painted when it is turned on again, not the page.
    #[test]
    fn pages_kept_while_off_follow_what_is_painted() {
        let mut f = ground();
        f.set_fine_paint(2);
        let centre = Vec3::new(-1.3, 0.3, -1.3);
        f.paint_texture(centre, 0.4, 5);
        f.set_fine_paint(0);
        assert_eq!(f.slot_at(centre), Some(1), "off, the voxels are read");
        f.paint_texture(centre, 3.0, 7);
        f.set_fine_paint(2);
        // Where the page is: off, no page was made, so past it the
        // voxels' shape is what was painted.
        for j in [[-3, 0, -3], [-2, 0, -3], [-3, 1, -2], [-2, 1, -2]] {
            assert_eq!(sub_slot(&f, j, 2), Some(7), "sub-voxel {j:?} shows the page from before");
        }
        // A whole-field retexture leaves no page.
        f.fill_texture(3);
        assert_eq!(mem(&f).fine, 0);
        assert_eq!(f.slot_at(centre), Some(3));
        assert!(!f.take_fine_dirty().is_empty());
    }

    /// **A new factor resamples the pages**: from 2× to 4× every painted
    /// sub-voxel keeps its slot.
    #[test]
    fn a_new_factor_resamples_the_pages() {
        let mut f = ground();
        f.set_fine_paint(2);
        let centre = Vec3::new(5.4, 0.3, -7.7);
        f.paint_texture(centre, 0.9, 5);
        let at2: Vec<Option<u8>> = (-4..=4).flat_map(|z| (-4..=4).map(move |x| [11 + x, 0, -15 + z])).map(|j| sub_slot(&f, j, 2)).collect();
        assert!(at2.contains(&Some(5)) && at2.contains(&Some(1)));
        f.set_fine_paint(4);
        assert_eq!(f.fine_factor(), 4);
        let at4: Vec<Option<u8>> =
            (-4..=4).flat_map(|z| (-4..=4).map(move |x| [2 * (11 + x), 0, 2 * (-15 + z)])).map(|j| sub_slot(&f, j, 4)).collect();
        assert_eq!(at2, at4);
        assert_eq!(ChunkField::from_bytes(&f.to_bytes()).unwrap().fine_factor(), 4);
    }
}
