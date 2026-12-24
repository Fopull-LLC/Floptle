# Physics & gameplay

How to make things move, fall, collide, and be walked on. This is the user-facing
guide; the design rationale lives in [subsystems/physics.md](./subsystems/physics.md)
and the ADRs.

## Contents
1. [The model in one paragraph](#1-the-model-in-one-paragraph)
2. [Rigidbodies](#2-rigidbodies)
3. [Gravity](#3-gravity)
4. [Colliders: terrain & meshes](#4-colliders-terrain--meshes)
5. [The character controller](#5-the-character-controller)
6. [Raycasting](#6-raycasting)
7. [The play loop (how it all runs)](#7-the-play-loop-how-it-all-runs)

---

## 1. The model in one paragraph

Physics runs only while **playing** (F1). On Play, the engine builds a sim from the
scene: every node with a **Rigidbody** becomes a dynamic body; the terrain and any
**mesh-collider** nodes become the static world you collide with; **Gravity Volume**
nodes define the gravity field. Each fixed timestep the sim integrates gravity, moves
the bodies, resolves penetration against the colliders, and writes the results back to
the nodes' transforms. Scripts run each frame and can read/modify a body's velocity.

## 2. Rigidbodies

Inspector ▸ **◆ Rigidbody** turns a node into a dynamic body.

**It starts the shape of the node.** Added to a node that draws geometry, a
Rigidbody is fitted to it: a cube becomes a Box its drawn size, a sphere a
Sphere, a capsule a Capsule, and a blockout mesh or an imported model a **Mesh**
body, its own geometry. It starts Dynamic, turning, and as heavy as its volume
would be at half water's density. **Fit to mesh** in the Inspector puts the
shape back after you edit the mesh or rescale the node; the Inspector says
whether the body still matches. A selected node's body is outlined in the
Scene view, so a mismatch shows.

**One step:** right-click a mesh in the Hierarchy, or Add Component ▸
**Physics object**, and the node becomes something that falls, bounces,
tumbles and lands on its faces. Its body replaces its static Collider.

| Property | Meaning |
|---|---|
| **shape** | Sphere, **Capsule** (capsules stand upright; best for characters), Box, **Polygon** (2D, below), or **Mesh**. A capsule collides along its whole length, and stands on its **feet**: the ground straight beneath its centre line, so a character's feet meet a slope, a crease or a bump where they are drawn. |
| **Mesh** | The node's own geometry, read every Play, so an edit to the mesh is an edit to its collision. A Dynamic or Kinematic Mesh body collides as the mesh's **convex hull** (up to 20 corners; a box hulls to itself), which tumbles and rests on its faces. A Static one collides as the mesh's exact triangles. Scales and turns with the node. |
| **radius / height** | Collision size, in the node's own space like a Box's half-extents: scaling the node scales the body. A sphere under an uneven scale takes its largest axis; a capsule takes the larger of X and Z for its radius and Y for its height, so it covers what is drawn. The Inspector shows the size it collides at when the node is scaled; Lua reads it as `rb.worldRadius` / `rb.worldHeight`. **Fit to mesh** fits a sphere or capsule scaled unevenly as a Mesh instead. |
| **mass / density** | How heavy it is, in kg, and the same thing per cubic metre: the mass is the density times the body's volume as it collides, and editing either sets the other. A fitted physics object starts at 500 kg/m³ (it floats half sunk; water is 1000), a fresh capsule, which is a character, at 70 kg. Mass decides who moves whom when two bodies meet, how hard a body is to spin, and whether it floats. |
| **bounce** | Restitution (0 = no bounce) |
| **friction** | 0 = ice, 1 = no sliding: how this body grips, times the surface friction of what it touches |
| **affected by gravity** | Off = floats (still collides; a script can still move it) |
| **2D** | Keep the body in the XY plane — see below |
| **freeze pos x/y/z** | Lock world-axis translation (e.g. freeze Z for 2.5D) |
| **freeze rot x/y/z** | Keep the body from tipping on an axis |

Drive a body from a script via its velocity (`node.vx/vy/vz`) rather than setting its
position — setting position fights the solver. See [scripting.md](./scripting.md#4-node--the-physics-body).

**Fast bodies.** A sphere or capsule moving more than half its radius in one
physics step (about 21 m/s for a 0.35 m capsule) sweeps its move: it stops where
it first touches a wall, loses only its speed into that wall, and keeps going
along it. So a launch, a fling or a long fall never ends up on the far side of a
mesh wall it ran into. Slower bodies move exactly as they always have. A fast
box, polygon or mesh body, turning or not, marches its move instead, never
further in one stride than the nearest surface ahead, and a turning one cuts
its turn finer than the rounding on its corners, so a crate fired at a
blockout wall at 20 m/s, or dropped 20 m onto a blockout floor, stays out of
it. A box's and a mesh body's corners are rounded by up to 2 cm: that is
what lets them touch a triangle mesh, whose surface has no inside to push
out of.

### 2D bodies

Tick **2D** and the body stays in the XY plane: it keeps the depth you gave it,
can never be pushed out of the layer, and still spins the one way a flat object
spins. That is the whole of what "this is a 2D object" means to a solver, and it
is one switch instead of working out that it means *freeze pos z, freeze rot x,
freeze rot y*.

Everything else is unchanged, and that is the point — **a 2D body collides with
the same world a 3D one does.** A tilemap's colliders, a slope you drew on a
tile, a Collidable cube, terrain: all of it works, because there is no separate
2D physics engine to be missing features. Gravity, raycasts, touch events and
layers all behave exactly as they do in 3D.

It **adds** to the freeze boxes below rather than replacing them, so ticking it
can only ever lock more, and unticking it cannot silently release an axis you
locked by hand. The axes it holds show as ticked and disabled.

A 2D box collides in its own plane: its corners and edges are tested where
it is, not half its depth in front of and behind it.

### Bodies that turn

Tick **rotates** and the physics turns the body. A contact away from its centre
spins it, so a crate pushed off a ledge tips over the edge, a ball rolls down a
slope, and a plank see-saws on a rock. The node's rotation follows. A crate
placed tilted in the editor lands tilted, and comes to rest on a face: a body
balanced on an edge or a corner is not counted as at rest until it has fallen
onto one.

Turning or not, a box, polygon or mesh body starts at its node's full
rotation, scale and pivot, so it collides exactly where it is drawn. One that
does not turn keeps that angle.

In water, **rotates** has no say in whether a box or a mesh body floats. It
displaces the same water turning or not, so a crate of a given size and mass
sits at one draft either way.

### Sizes that do not scale with the node

Every body, collider, joint and gravity-volume size is in its node's space
and scales with it. Three numbers are deliberately not, because they describe
a physical or an agent's size rather than the node's geometry:

- A **Celestial Body**'s `body_radius` and `soi` are the planet's real size
  and reach, in world units, whatever the node that carries them is scaled to.
- A **NavMesh**'s `agent_radius` is the size of the characters that walk it,
  in world units, not a size of the navmesh node.
- Lua `node.height` (a crouch or a stand height) is the live body's height in
  world units, as the physics has it, not the authored `rb.height`.

### Netcode (rollback)

The Inspector's collapsed **Netcode (rollback)** section holds **script owns
contacts** (`pushboxOnly` in Lua, `pushbox_only` in scene files). It **turns off gravity,
floors and walls for this body**: the body moves by its velocity and nothing
else, and passes through everything unless its script stops it. It is the
profile rollback netcode needs ([multiplayer.md](./multiplayer.md)), never what
an ordinary falling object wants, and the Inspector warns when it is on for a
Dynamic body.

Leave it off for a character. A body that doesn't rotate keeps its orientation
however it is hit, which is what keeps a player standing up. The **freeze rot**
boxes and **2D** still hold the axes they name, so a 2D body only ever spins in
its plane.

A body added to a sprite starts with **rotates** on. A body added to anything
else, or built by a script, starts with it off.

Moving bodies collide with each other whether they rotate or not: crates stack,
and a character pushes a crate along. A layer pair the collision matrix keeps
apart, or `physics.ignorePair`, passes through.

### Joints

**Add Component ▸ Physics ▸ Joint** holds a node's body to another node, or to
the place it starts. Put the joint on the part that moves, and name what it
hangs from in **to**: a door names its frame, each wheel names the car, each
link of a chain names the link above. Leave **to** empty and it is held where
it is when play starts: a sign's hook, a pendulum's pivot.

| Kind | What it holds |
|---|---|
| **hinge** | A pin. The two turn about the anchor freely, or between **min** and **max** degrees with **limit** on. A **motor** turns it. |
| **fixed** | A weld: the two move as one. |
| **distance** | A rod: the anchors stay **length** apart. |
| **rope** | No further apart than **length**, and slack when closer. |
| **spring** | Pulled toward **length**, by **stiffness** and **damping**. |
| **slider** | Slides along the other's **axis** without turning, between **min** and **max** with **limit** on. A **motor** drives it along. |
| **wheel** | A wheel on the other: free to turn, held at its mount along **axis** by a suspension. A **motor** drives it round. |
| **target** | Pulled toward a point a script sets, for picking things up and carrying them. |

- **anchor** is where on this node, in its own space: it moves, turns and
  scales with the node. **other anchor** is where on the other, the same way,
  and **axis** is in the other node's space, so it turns with that node. Leave it at zero and the joint takes the point under this
  anchor when play starts, so a hinge or weld joins the two exactly where you
  placed them.
- **stiffness** is in cycles a second: 1 is soft, 5 firm, 20 nearly rigid.
  **damping** 0 bounces for ever and 1 settles without overshooting. A heavy
  body on a spring feels the same as a light one on the same spring.
- **motor** speed is degrees a second for a hinge or wheel (anticlockwise is
  positive) and units a second for a slider. **max force** caps it; 0 is no
  cap.
- **breaks at** lets go for good past that force. In play the Inspector shows
  the force the joint is carrying, and **broken** once it has.
- Two joined bodies don't collide with each other unless **collides with the
  other** is on, so a hinged arm can sit inside the shoulder it hangs from.
- The bodies need **rotates** on to swing. A body that doesn't turn is held
  in place by a hinge but never turns about it.

A car is a body with two wheel nodes, each with a **wheel** joint naming the
body, an **axis** of `0, 1, 0` for suspension that works up and down, and a
motor. The axis can lean: a raked fork or an angled swing arm works along its
own line. A tyre grips by how hard the ground presses on it, measured at the
contact along the ground's normal, so a slanted axis grips the same driving
forwards as backwards.

**Surface friction** is how slippery a surface is: what touches it grips by
its own friction times this. It is on a static body, a collidable mesh and a
terrain, in the Inspector beside **casts shadows**: 1 (the default) is
ordinary ground, 0.1 is ice, 0.5 wet rock, above 1 grippier. A tyre or a
crate on a 0.1 surface slides ten times as far. A script changes it with
`node:setSurfaceFriction(f)` (nil puts it back), so a lake can freeze or a road
can be salted mid-game. Characters walking on their own controller do not
slide on it yet.

**Wheel friction** (Project Settings → Game). With **once**, the default for
new projects, a wheel grips by its friction times how hard the ground presses on
it: tyres of friction 0.6 drive a craft at up to 0.6 g, and a parked craft holds
a slope up to 31°. **Classic** is how wheels gripped before the setting, about
twice as hard, because the wheel's contact with the ground spent its friction
too. A project made before the setting keeps classic until you change it; when
you do, raise your tyres' friction or lower your motors' torque to get the
same handling back. A chain is a row of small bodies, each hinged to the one before.

From a script:

```lua
-- A grappling hook: a rope to wherever it caught.
player:setJoint{ kind = "rope", to = hookNode, length = 5 }
-- …and letting go.
player:removeJoint()

-- Carry a crate under the mouse (in a 2D scene, the ray from the mouse
-- starts at the world point under it).
crate:setJoint{ kind = "target", stiffness = 6, maxForce = 400 }
local mx, my = input.mouse()
local ox, oy = camera.screenToRay(mx, my)
crate:setJointTarget(vec2(ox, oy))

-- Tune it while it runs.
local j = door:getcomponent("Joint")
j.motorSpeed = -90
if j.broken == 1 then print("the door came off") end
```

`node.spin` reads and sets how fast a turning body spins, in degrees a second.

### Polygon bodies

Pick **Polygon** as the shape and the body is an outline of up to eight corners
in its plane: a character's own silhouette, a crate with sloped sides, a round
boulder. It stands on its outline, so a character drawn from its feet up rests
with its feet on the floor, and a diamond balances on its point. Like a box, it
keeps its orientation rather than tumbling.

- **trace from art** outlines the opaque pixels of the frame the sprite is
  showing.
- Each corner has an **x** and **y** you can type. **+ corner** splits the
  longest edge, **−** removes a corner, and **box** resets to the rectangle of
  the half-extents.
- **depth** is half its thickness either side of the plane.

The outline is always kept convex. A corner dragged inward past its
neighbours drops out rather than making a dent. When the sprite flips, its
polygon body flips with it, and it scales with the node.

A **Static** polygon body is a solid wall, floor or ramp in that shape that
never moves, and it turns with the node.

From a script: `node:setBodyOutline{ vec2(-0.4, 0), vec2(0.4, 0), vec2(0, 1) }`,
for a body that changes shape with what the character is doing.

**Add Component ▸ Physics ▸ Rigidbody** on a Sprite gives it a body traced from its art: a polygon
round the opaque pixels of the frame it shows, not a box round the whole frame.
A sprite whose frame is opaque edge to edge and centred on its node gets a box
the size it is drawn, which is already exact. Either way, a falling crate needs
no further setup.

From a script: `node:getcomponent("RigidBody").two_d = 1`.

> If your 2D player falls through the level, check the **tilemap** node has
> **Collidable** on. Making a tile solid in the ◫ Tiles tab turns it on for you,
> and pressing Play warns in the console, by name, for any tilemap that has
> solid tiles and cannot collide.

## 3. Gravity

Gravity comes from **Gravity Volume** nodes (New ▸ ⬇ Gravity Volume). **A scene with no
gravity volume is zero-g** — bodies float until you add one.

| Mode | Effect |
|---|---|
| **Down** | Uniform gravity everywhere — a normal game world. `strength` = m/s². |
| **Radial** | Pulls toward the node's center within `radius` (in the node's space: it reaches `radius` times the node's largest scale axis) — a spherical planet. The character re-orients its "up" to the surface and can run all the way around it. |

Stack volumes for mixed worlds (a planet inside a region of down-gravity, etc.).
Per-body, **affected by gravity** opts a single body out.

### Water and its swell

A **Water Volume** node, or water a script declares (`water.addVolume`), floats
bodies by how much of each shape is under its surface and drags them against
the water's own motion; the scripting reference (World, §22a) has the whole of
it. When the water carries a **swell** (a list of Gerstner waves, in the
Inspector or `water.setSwell`), that surface is the moving one: each shape is
floated on the waves over it at the tick's own simulation time, a splash is
reported where the wave was, and drag is against the circle the water turns
as a wave passes, so a crate rises, falls and surges with the sea. A float's
own bobbing is damped towards the surface's rise and fall (by the volume's
`drag`), so waves near its bobbing rate do not set it ringing clear of the
water. The surface is a pure function of the waves and the tick's time, with nothing
carried from step to step, so a replayed tick floats a body exactly as the
first run did. A shader draws the same waves with `waterSwell` (shader
reference, §4.7).

## 4. Colliders: terrain & meshes

The world you collide with is built from:

- **Terrain** — collides against the **triangles you see**: the drawn surface, at any
  voxel size or node scale, so ground you can see under your feet is under your feet.
  Sculpt it and the collision updates. Toggle **View ▸ Terrain collider wireframe** to
  draw exactly the surface physics uses over the picture — it lies on the terrain, or
  something is wrong. The terrain node's **collide with** picker in the Inspector can
  switch a terrain to the underlying **field** instead: smoother than the picture and
  up to a fraction of a voxel away from it, but cheaper and never meshed — for a
  server that draws nothing, or a project tuned against it.
- **Mesh colliders** — check **▦ Mesh collider (walkable)** on an imported `Matter::Mesh`
  node. Its triangles (in world space) become static collision so you can walk on a map
  model. Toggle **View ▸ Mesh collider wireframes** to see them; the selected node's
  wireframe always shows. Degenerate triangles in imported meshes are filtered
  automatically.
  A model is centred on its bounds when imported. If the collision mesh was made
  in the same coordinates as separate art (a generated collider, a level exported
  in pieces), set both models' **origin** to *as authored* in the Inspector so they
  line up; see [Importing models](importing-models.md#where-a-models-origin-sits).

Both coexist — a character walks across terrain and onto a mesh seamlessly.

## 5. The character controller

`scripts/first_person.lua` is a ready-made first-person controller. Attach it to a **Camera
node** that has a **Capsule Rigidbody** and mark the camera active. On Play you control
that capsule (look / move / jump / run / crouch), and the camera rides it. It reads the
body's velocity, grounded state, and up vector each frame, so it works on flat worlds and
around planets without changes. Tunables (`speed`, `jump`, etc.) are editable per-node in
the Inspector. Full setup: [getting-started.md](./getting-started.md#3-add-a-player-you-control).

For a 2D game, `scripts/platformer2d.lua` is the same kind of ready-made controller:
attach it to a node with a 2D Box or Capsule Rigidbody for running, a jump set by its
height, coyote time, a jump buffer, ladders, one-way platforms and respawn, with events
and ability hooks for the rest. It owns its body's gravity. See
[2d.md](./2d.md#a-platformer-character).

**Ground checks:** the built-in `node.grounded` uses a contact test (robust for the
capsule on SDF + mesh). For custom checks (step detection, edge detection, gameplay) use
`raycast` (below).

## 6. Raycasting

`raycast(ox,oy,oz, dx,dy,dz, max)` (Lua) casts a ray against the terrain + mesh colliders
and returns `{x,y,z, nx,ny,nz, distance}` or `nil`. Uses: ground checks, line-of-sight,
shooting, placing objects on a surface. It's a step-capped sphere-trace, so it's safe
against both the SDF terrain and triangle meshes; practical range is up to ~512 units.

`spherecast` and `capsulecast` sweep a shape the same way. A shape that starts
against a surface, such as a character standing on a floor and casting along it,
reports distance 0 at once; pass `{ ignoreStart = true }` and only a surface the
shape moves into counts:

```lua
local hit = capsulecast(node.pos, move, 0.35, 0.9, move:length(), { ignoreStart = true })
```

In Rust the same is `PhysicsWorld::raycast` / `Sim::raycast`.

## 7. The play loop (how it all runs)

Each frame while playing, in order:

1. Feed each scripted body its current state (velocity, grounded, up, height).
2. Feed this frame's input; lend the colliders to scripts (so `raycast` works).
3. Run every node's `update(node, dt)`.
4. Apply the velocities + heights scripts wrote back to the bodies.
5. Step the sim on a fixed timestep (gravity → move → resolve collisions).
6. Write resolved transforms back to the nodes — **interpolated** between the last
   two fixed steps by the leftover accumulator fraction, so motion renders smooth
   at any frame rate (no whole-step aliasing); render.

The sim also runs **origin-relative** (ADR-0015): bodies and colliders use small
coordinates near a `f64` origin that follows the active camera (recentering past
4 km), while nodes and scripts always see stable world coordinates. Every static
collider — including each **terrain volume**, which gets its own collider at the
field's native resolution — is anchored on its node's `f64` translation. Content
placed millions of units out simulates as precisely as content at the origin.

Stop (F1) drops the sim and restores the scene to its pre-Play state.

### When the ticks get expensive

A frame runs every fixed tick its time has banked. While a tick is cheap that is
one or two. While it is expensive, every long frame banks more ticks for the next
one, and two settings in **Project Settings → Game** decide what happens:

- **Tick overload** (`tick_overload` in `project.ron`) covers a tick that costs
  *more* than the time it simulates. `SlowMotion`, the default, runs one tick a
  frame until the cost comes down; `CatchUp` runs every banked tick and lets the
  frame rate fall as far as it has to.
- **Catch-up budget** (`tick_budget_ms`) covers a tick that costs a little *less*
  than its slice and still compounds. Two 14 ms ticks make a 30 ms frame, which
  banks two more, and the game settles at a few frames a second without ever
  being overloaded. With a budget, a frame runs another tick only while the
  ticks so far plus one more fit inside it (the first always runs), and drops the
  time that does not fit.

  Since 0.122.0-rc6 the budget is never less than **the part of the last frame
  that was not ticks**: the GPU, the display, the frame cap, the rendering.
  A frame that took 40 ms because the GPU is slow, while its ticks took 8 ms,
  owes two or three ticks, and it runs them, so a game held to 20 or 30 frames
  a second by its GPU still plays in real time. Before, a 12 ms budget ran one
  tick there and the whole game played at a third to two thirds of its speed.
  The budget still bounds the spiral it exists for: a frame made long by its
  own ticks does not raise it (capped at 250 ms).

What a budget costs: while the ticks are expensive the game runs **slower than
real time**, the way slow motion does, and the dropped time is not made up
afterwards. Physics and `fixedUpdate` see fewer ticks per second of wall time.
Off (`0`, or absent) runs every banked tick, which is what every project made
before the setting did.

**Which clock your timers read.** Dropping ticks splits two clocks apart:
`time` follows the frame, and `simTime` follows the physics (the ticks that
actually ran, times the step). A timer kept in the frame's clock, such as a
flight's timeout, a cooldown on a physical action or a controller's integral,
runs fast against the simulation it is timing. **Script clock** (`script_clock`
in `project.ron`) picks which one scripts read as `time` and `dt`:

- `Frame` keeps real time. `time` on the tick still keeps pace with `update`'s,
  so a deadline set in one and checked in the other arrives. Every project
  made before the setting stays on it.
- `Simulation` makes `time` and `dt` follow the physics in every pass, so
  timers stay true and run slow against the wall clock instead. New projects
  start on it.

`simTime` and `simDt` read the simulation's clock under either setting. In
`fixedUpdate` it is whole ticks: `simDt` is the step. In `update` and
`lateUpdate` it is smooth: the ticks run plus the time banked towards the next
one, the same fraction the renderer blends tick states by. So above the tick
rate (144 fps over 60 Hz ticks) `dt` is a steady 1/144 s every frame, never 0
on the frames that ran no tick, and an eased camera or a UI animation driven
from it is as smooth as on the frame clock. The two clocks only part when
ticks are dropped.

`drawDt` is the time the drawn world moved between the last two frames drawn:
what a body's on-screen pose advanced by. A script that works out a speed or
an acceleration by differencing positions it reads each frame divides by
`drawDt`, not `dt`. The two agree until ticks are dropped. Then a frame's `dt`
can be several milliseconds longer than the motion it shows, and every such
frame reads as a jolt. Spring bones measure their node's motion the same way.

### What `fixedUpdate` moves is drawn between ticks

A dynamic body is drawn partway between where the last two ticks left it, so
it moves smoothly at any frame rate. Anything a script moves in `fixedUpdate`
gets the same treatment: a kinematic walker, a door, each link of a robot arm.
A node whose transform the fixed step wrote is drawn between its pose at the
start of the last tick and its pose at the end of it, by the same fraction the
bodies use. The blend is in the node's parent's frame, so a chain blends link
by link and stays connected. Nodes the fixed step does not touch cost nothing.

Only the drawing changes. `update` and `fixedUpdate` read the tick's own pose,
so a script that builds on `node.position` never loses ground to the blend,
and a kinematic body's collider stands at that pose. `lateUpdate`, the
renderer, particles and attachments see the drawn pose, as they do for a
dynamic body, so a camera following a walker moves with what is drawn. A node
moved again from `update` or `lateUpdate` is drawn where that code put it.

A teleport would glide too, so call `node:snap()` after one and the node is
drawn where it now stands. A dynamic body's position write already snaps.
`tickAlpha` is the fraction the frame is drawn at, and `tickTime` the `time`
the last tick ran at: blend your own tick-rate values by `tickAlpha` and they
draw as smoothly.

A networked session ignores both and always catches up, because its clock is
shared with the other machines and running slow would desync it.

A new project starts with a **12 ms** budget: enough that an ordinary hitch
still catches up in a frame or two, and it stops expensive ticks from
compounding. A project made before 0.117 has none and runs every banked tick,
as it always did; set it in **Project Settings** to opt in, or to 0 to turn it
off. Each frame in `perf.frames()` counts the ticks it dropped as
`ticksDropped`, and the Console says so the first time it happens in a Play.

`perf.parts()` names the stages of a physics tick (`physicsBroadphase`,
`physicsStatic`, `physicsSweeps`, `physicsJoints`, `physicsPairs`), and
`perf.bodies(n)` the assemblies and bodies that cost the most, so a game can see
*why* its ticks are expensive.

### What it costs as a scene grows

Depenetration used to test **every body against every collider**, twice per tick.
That is fine for a room and quadratic for a level: 400 bodies over 1,681 colliders
cost 4.5 s for 120 steps.

There is now a spatial index over the colliders, rebuilt once per tick, and each
body asks it which colliders can possibly reach it:

| colliders × bodies | before | after |
|---|---:|---:|
| 169 × 50 | 61.6 ms | 50.5 ms |
| 625 × 200 | 859 ms | 248 ms |
| 1,681 × 400 | 4.50 s | 556 ms |

The ratio **growing** with scene size is the point — that is a quadratic being
removed rather than a constant being shaved.

It cannot change what your game does. The index answers with *candidates* and the
same exact test runs on each, in the same order, so a scene simulates identically
— there is a test that runs the same fall against an indexed world and an
unindexed one and requires the resting position to match exactly. A collider whose
shape has no cheap bound (an infinite plane, a terrain field, a triangle mesh) is
offered to every query, exactly as before.

Nothing to configure, and nothing to opt into.

### A number that is not a number

A force, impulse, torque, velocity, spin or position that is not a finite
number (NaN, or an infinity, which a script gets from a division by zero or a
value that kept doubling) is **refused**: the body keeps what it had, and the
Console names the node and the value. It never reaches the step.

A body or an assembly can still run away on finite numbers: an uncapped drag
torque that doubles a spin every tick passes through every finite value on its
way to overflowing. Each step checks every body and assembly before it moves
them and again after, and one whose state is past what an `f32` simulation can
work from is **stopped where it last was finite**, at rest and asleep, and the
Console says so. The bounds are far past anything a game does:

| | bound | for scale |
|---|---|---|
| speed | 1e9 m/s (3× light) | low orbit 7.8 km/s; the fastest probe flown, under 200 km/s |
| spin | 1e6 rad/s | a car wheel about 200 rad/s; a turbine a few thousand |
| distance from the floating origin | 1e15 m | Neptune from the Earth, 4.5e12 m |

A body with no finite pose to go back to is switched off at the origin. The
same state is stopped on the same tick every time, so rollback and replays
agree; a body inside the bounds is never touched, and plays to the bit as it
did before the checks.

Both are said a few times and then seldom (one line in 1,024), so a script
writing NaN every tick does not flood the Console. Fix the script: a stopped
body stays where it was put until something wakes it, and a force that keeps
running away is stopped again.
