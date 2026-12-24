//! Lua authoring support written into every project: the default scripts each
//! project ships with, and the language-server files (EmmyLua
//! annotations + `.luarc.json`) that give external IDEs hover docs and
//! completion for the engine scripting API.

use std::path::Path;

/// The default Lua scripts every project ships with: the engine's
/// built-in behaviors, now plain hot-reloadable Lua the user can read and edit.
pub(crate) const DEFAULT_SCRIPTS: &[(&str, &str)] = &[
    // The default new-scene camera's flycam (hold RMB to look, wasd to move) —
    // default_camera_node() attaches `freelook`, so this must ship or a fresh
    // project's camera references a script that doesn't exist.
    ("freelook.lua", include_str!("../builtin/scripts/freelook.lua")),
    ("rotate.lua", include_str!("../builtin/scripts/rotate.lua")),
    ("pulsate.lua", include_str!("../builtin/scripts/pulsate.lua")),
    ("float.lua", include_str!("../builtin/scripts/float.lua")),
    // Ready-made character setups: an FPS body-camera, and a third-person
    // pair (body controller + orbit camera with first-person zoom).
    ("first_person.lua", include_str!("../builtin/scripts/first_person.lua")),
    ("third_person.lua", include_str!("../builtin/scripts/third_person.lua")),
    (
        "third_person_camera.lua",
        include_str!("../builtin/scripts/third_person_camera.lua"),
    ),
    // A 2D platformer character: coyote time, a jump buffer, a jump you set
    // by its height, ladders, one-way platforms and respawn, with events and
    // ability hooks so a game adds a double jump without forking it.
    ("platformer2d.lua", include_str!("../builtin/scripts/platformer2d.lua")),
    // An arcade fighter on named actions: local versus off one script, with
    // input buffering and motion inputs. The worked example for the whole
    // action layer.
    ("fighter.lua", include_str!("../builtin/scripts/fighter.lua")),
    // A starting point for strategy games: an isometric camera you pan with
    // Wasd or the screen edge, commandable units, and the mouse layer that
    // selects and orders them.
    ("rts_camera.lua", include_str!("../builtin/scripts/rts_camera.lua")),
    ("rts_unit.lua", include_str!("../builtin/scripts/rts_unit.lua")),
    ("rts_commander.lua", include_str!("../builtin/scripts/rts_commander.lua")),
    // Talking to a website: the device-code sign-in flow, written against a
    // configurable `api` param so it points at your server. The worked example
    // for `http.*` and for the one rule that makes an account-backed game
    // possible at all — the server decides what the player owns.
    ("web_login.lua", include_str!("../builtin/scripts/web_login.lua")),
];

/// EmmyLua type annotations for the engine API, so an external Lua language server
/// (e.g. VSCode's Lua extension) gives hover docs + completion for `node`, `params`,
/// `time`, `dt`, the lifecycle hooks, etc. Written to `.floptle/library/`.
pub(crate) const LUA_ANNOTATIONS: &str = "\
---@meta
--- Floptle engine scripting API. Generated — do not edit.

---@class Node The node's transform, synced to/from the engine each frame.
---@field x number World X position.
---@field y number World Y position.
---@field z number World Z position.
---@field scale number Uniform scale (shortcut; sets all axes).
---@field scale_x number Scale along X.
---@field scale_y number Scale along Y.
---@field scale_z number Scale along Z.
---@field yaw number Heading about Y, in radians. One-field writes re-read the other two angles in canonical form; node:setAngles sets all three, node:setUp stands the node on a normal.
---@field pitch number Pitch about X, in radians (reads back within ±pi/2).
---@field roll number Roll about Z, in radians.
---@field grounded boolean Physics (rigidbody nodes): resting on a surface this frame.
---@field dropThrough number|boolean Physics: fall through one-way platforms for this many seconds (true = 0.25). Write-only.
---@field snapDelta number Physics (capsules): how far the feet moved the body along its up last tick, metres (read-only). Negative pulled down onto the ground, positive lifted out.
---@field snapStep boolean Physics (capsules): last tick's snapDelta was a step (a riser, a kerb), not ground being followed (read-only).
---@field skipGroundSnap boolean Physics (capsules): write true and the feet do not pull the body down onto the ground for its next tick. Write-only.
---@field spin number Physics: how fast a turning body spins about Z, degrees a second, anticlockwise positive. Write to set it.
---@field asleep boolean Physics: the solver is skipping this body. Set true to put it to sleep now, false to wake it.
---@field vx number Physics: body velocity X (read/write — set it to drive the body).
---@field vy number Physics: body velocity Y (read/write).
---@field vz number Physics: body velocity Z (read/write).
---@field up_x number Physics: body up (−gravity) X — radial on a planet.
---@field up_y number Physics: body up (−gravity) Y.
---@field up_z number Physics: body up (−gravity) Z.
---@field visible boolean Show / hide this node's geometry and everything under it (Inspector eye toggle). Reads back the node's own flag.
---@field castShadow boolean Whether this node casts sun shadows (default true).
---@field childrenEnabled boolean Everything under this node switched on (read/write); false switches the children off at once, the node itself staying on. The region streaming writes it on a stream region it puts away.
---@field persistent boolean Carry this node — and everything under it — across a `scene.load` swap. Its scripts keep RUNNING (`start` does not re-fire), because the node never stopped existing.
---@field pos Vec3 The node's position as a vec3 (read/write: `node.pos = node.pos + dir * dt`). Accepts any {x=,y=,z=} value.
---@field vel Vec3 The body's velocity as a vec3 (read/write) — one write instead of vx/vy/vz: `node.vel = node.vel + node.up * jump`.
---@field up Vec3 The body's up as a vec3 (−gravity): Y on flat ground, RADIAL on a planet. The direction to jump in wherever you're standing.
---@field groundNormal Vec3|nil The floor the body stands on (read-only) — nil while airborne. `groundNormal:dot(node.up)` is the cosine of the slope.
---@field wallNormal Vec3|nil The steepest surface the body is pressed against (read-only), or nil when there's only floor. Stop pushing into it and a walk into a cliff stops launching you into the sky.
---@field forward Vec3 The node's facing from its OWN rotation (−Z forward, like the camera), in its PARENT's space — like `pos`. For the world direction use `node:worldForward()`.
---@field right Vec3 The node's +X axis from its OWN rotation, in its PARENT's space — like `pos`. For the world direction use `node:worldRight()`.
---@field size Vec3 The whole scale as a vec3 (read/write). `node.scale` stays the uniform shortcut and also accepts a vec3.
---@field tickX number Physics: the BODY's world X at the start of this tick. Not node.x — that's the INTERPOLATED render pose between ticks, so reading it in fixedUpdate is frame-rate dependent and no rollback replay can reproduce it. Writing this teleports the body without touching the transform.
---@field tickY number Physics: the body's world Y at the start of this tick (read/write).
---@field tickZ number Physics: the body's world Z at the start of this tick (read/write).
---@field tickPos Vec3 Physics: the body's tick pose as a vec3 (read/write). Build hurtboxes from THIS, and move a fighter with `node.tickPos = node.tickPos + vec3(d, 0, 0)` — `node.x = node.x + d` inside fixedUpdate teleports the body onto its VISUAL position, so the model slides and the hitbox doesn't.
---@field layer string Collision/query layer, by project-defined NAME (\"Default\" when unset). Assigning a name the project doesn't define is an ERROR — add layers in Project Settings.
---@field name string The node's name. Assign a string to rename it; the handle reads the new name at once and find() answers to it from the next pass.
---@field tags string[] The node's tags (a fresh array each read). Assign a whole array to replace; use addTag/removeTag for single edits.
---@field hasTag fun(self: Node, tag: string): boolean Whether the node carries this exact tag.
---@field destroy fun(self: Node) Remove this node and its whole subtree (queued; applied after the pass). Same as `destroy(node)`.
---@field addTag fun(self: Node, tag: string) Add a tag (duplicates are ignored).
---@field removeTag fun(self: Node, tag: string) Remove a tag (no-op when absent).
---@field height number Physics (capsule bodies): standing height - write a smaller value to crouch.
---@field text string|nil UI elements: the label's text (write to change it — numbers coerce, so `hp.text = 42` works).
---@field getcomponent fun(self: Node, name: string): RigidBodyHandle|PointLightHandle|LightHandle|CameraHandle|UiElementHandle|UiSliderHandle|UiLayerHandle|MaterialHandle|nil Live component handle (RigidBody / PointLight / Light / Camera / ParticleSystem / AudioSource / UiElement / UiSlider / UiLayer / Material), nil if the node lacks it.
---@field getComponent fun(self: Node, name: string): RigidBodyHandle|PointLightHandle|LightHandle|CameraHandle|UiElementHandle|UiSliderHandle|UiLayerHandle|MaterialHandle|nil Live component handle (RigidBody / PointLight / Light / Camera / ParticleSystem / AudioSource / UiElement / UiSlider / UiLayer / Material), nil if the node lacks it.
---@field particles fun(self: Node): ParticleSystemHandle The particle handle for this node's Particle System: play / stop / restart the effect and read its live state.
---@field setShaderParam fun(self: Node, name: string, x: number|table, y?: number, z?: number, w?: number) Drive a `.flsl` uniform on this node every tick (a GPU uniform write, never a recompile): the node's Material shader, or its UI element's `stage ui` shader (instruments like the navball). Unset lanes are 0. A list fills a uniform array of the node's surface shader, or on the Post Processing node a screen shader's: `{ {x, y, z, w}, ... }`, or a list of numbers for a `float[n]`.
---@field setCelestial fun(self: Node, t: table) Construction API: set (and create if absent) the node's CelestialBody. Fields (camelCase): mu, bodyRadius, soi, parent (name string), a, e, i, lan, argPe, m0, atmoColor {r,g,b}, atmoHeight, atmoDensity, clouds, cloudColor {r,g,b}, cloudDarkness (0..1, 1 = storm), cloudHeight (share of atmoHeight), aureole, aureoleSize (the star's glow: strength, spread; 1 = natural), luminosity, starColor, occluderRadius (occlusion culling: radius of the solid core geometry never pierces — chunks fully behind it skip their draws; keep it BELOW the deepest cave/dig; 0 = off), reach (with soi 0, the least the SOI reaches, in its own radii; 4 by default).
---@field setCloudLayer fun(self: Node, t: table) Give the node a volumetric cloud layer, or change the one it has (a shell round a CelestialBody, else a slab over a flat world). Keys (camelCase): geometry (\"sphere\"|\"plane\"), body, radius, bottom, top, units (\"metres\"|\"atmosphere\"), size {x,z}, edgeFade, map, mapOrigin {x,z}, mapSize {x,z}, mapTile, coverageChannel (\"r\"|\"g\"|\"b\"|\"a\"), coverageRemap/typeRemap/densityRemap {lo,hi}, coverage, typeBias, weatherScale, wind {x,y,z}, evolution, offset {x,y,z}, phase, autoAdvance, shapeScale, shapeOctaves, detailScale, detailStrength, curl, density, edgeSharpness, bottomFlatness, forwardG, backG, lobeMix, silverLining, silverSpread, absorption, scattering, powder, multiScatter, ambientTop/ambientBottom {r,g,b}, tint {r,g,b}, darkness, lightSteps, lightDistance, maxDistance.
---@field removeCloudLayer fun(self: Node) Take the node's cloud layer off.
---@field setShaderTexture fun(self: Node, slot: string, ref: string) Point one of this node's `.flsl` shader texture SLOTS somewhere else, at runtime. `slot` is the name the shader declares (`texture ramp` gives \"ramp\"); `ref` is a project-relative image path, an `rt:<name>` render target (what another camera sees, live), or \"\" to clear the slot. A shader can declare up to 8 slots. On the Post Processing node it reaches a screen shader's slots: `\"caustics.pattern\"`, or bare for every pass.
---@field setMaterial fun(self: Node, t: table) Construction API — SETUP-TIME, not per-frame: set (and create if absent) the node's Material. It inserts the component and queues a deferred write, so call it on transitions and use `setShaderParam` for values that change every tick. Fields: color/emissive/specular/rim (a colour takes {r,g,b}, {x,y,z}, {1,0.5,0.2} or vec3), emissiveStrength, shininess, specularStrength, rimStrength, unlit (bool), ambient, alpha, texture (path or \"rt:<name>\"), sheetCols/sheetRows/cell (spritesheet grid + which cell draws — `cell` is also a live mirror field, see MaterialHandle).
---@field setTerrain fun(self: Node, id: number) Construction API: make this node a Terrain volume with the given id (generate its field with `terrain.generatePlanet`).
---@field setTerrainFinePaint fun(self: Node, factor: integer|nil) Paint finer than the voxels on this Terrain node: 2 or 4 cells to a voxel side, so a stroke narrower than a voxel keeps its shape. 0 or nil paints whole voxels.
---@field terrainFinePaint fun(self: Node): integer How finely this Terrain node paints: 0, 2 or 4.
---@field setTerrainGen fun(self: Node, opts: table|nil) Construction API: attach an ON-DEMAND generation spec (same opts table as `terrain.generatePlanet`) — the body's field generates in the background when first approached, so no field file is needed at all (galaxy streaming). Player edits saved under `terrain.saveDir` take priority over regeneration. nil clears the spec.
---@field setPrimitive fun(self: Node, shape: string, color?: table) Construction API: make this node a primitive (\"Cube\"/\"Sphere\"/\"Capsule\"/\"Plane\") with an optional {r,g,b} color.
---@field setTextSpans fun(self: Node, spans: table) Colour stretches of this UI element's text instead of the whole string: `n:setTextSpans{ {len=10}, {len=3, color={1,0.3,0.3}} }`. `len` is CHARACTERS of the authored string, spans run end to end from the start, and a span with no `color` is how you spell a gap. Spans style but never lay out — a two-colour run wraps exactly where the same string in one colour does — which is why a span cannot change size or font. `{}` clears.
---@field setGlyphOffsets fun(self: Node, offsets: table) Displace individual characters at draw time, in design units, one vec2 per character of the authored string: `n:setGlyphOffsets{ vec2(0,0), vec2(0,-3) }`. Shorter is fine (the rest stay still) and `{}` clears. Applied AFTER layout, so a moved glyph never re-wraps its line or shifts its neighbours — wobble, shake and per-glyph reveal are yours to write.
---@field setBodyOutline fun(self: Node, corners: table) Make this node's Rigidbody a 2D polygon of these corners, x and y from the node: `n:setBodyOutline{ vec2(-0.4, 0), vec2(0.4, 0), vec2(0, 1) }`. Kept convex, at most 8 corners; at least three, not all in a line.
---@field setJoint fun(self: Node, opts: table) Hold this node's body to another node, or to where it is: `n:setJoint{ kind = \"rope\", to = hook, length = 4 }`. Kinds: hinge, fixed, distance, rope, spring, slider, wheel, target, ball. Replaces any joint the node had.
---@field removeJoint fun(self: Node) Take this node's joint off: it lets go.
---@field setJointTarget fun(self: Node, point: any) Where this node's target joint pulls, in world space; nil lets go.
---@field setSurfaceFriction fun(self: Node, f: number?) How slippery this node's surface is: what touches it grips by its own friction times f (1 ordinary, 0.1 ice); nil puts it back.
---@field setCamera fun(self: Node, t: table) Construction API: aim a camera and point it at a RENDER TARGET. Fields: fovY (RADIANS, 0.05–3), active (bool — true clears every other camera's authority), target (a bare name; the picture is the texture \"rt:<name>\", usable on any material or UI image), width/height (the target's pixels, 8–4096), hz (redraws per second, 0 = every frame), cullMask (layer bitmask), stack (a list of camera names drawn over this one's picture, bottom first — first-person arms on their own layer that never clip into walls; replaces the list, {} clears it). A node that is not a camera becomes one. Minimaps, mirrors, security monitors, scopes, split-screen.
---@field sound fun(self: Node): AudioSourceHandle The sound handle for this node's Audio Source: play / stop / pause / swap clips and read playback state.
---@field parent Node|nil The parent node handle, or nil at the root.
---@field getparent fun(self: Node): Node|nil The parent node handle, or nil (same as node.parent).
---@field getParent fun(self: Node): Node|nil The parent node handle, or nil (same as node.parent).
---@field children fun(self: Node): Node[] An array of this node's child handles, built fresh each call.
---@field childrenGeneration fun(self: Node): integer Changes whenever this node's child list does, and only then: keep `children()` and rebuild it when this moves.
---@field child fun(self: Node, nameOrId: string|integer): Node|nil The first CHILD with that name, or the direct child with that node id; nil if none.
---@field getchild fun(self: Node, nameOrId: string|integer): Node|nil The first CHILD with that name, or the direct child with that node id; nil if none.
---@field getChild fun(self: Node, nameOrId: string|integer): Node|nil The first CHILD with that name, or the direct child with that node id; nil if none.
---@field bonePos fun(self: Node, bone: string): Vec3|nil An animated model's bone, in world space this frame; nil with no posed skeleton.
---@field boneRot fun(self: Node, bone: string): number|nil, number|nil, number|nil The bone's world yaw, pitch, roll this frame.
---@field bones fun(self: Node): string[]|nil The animated model's skeleton node names.
---@field child fun(self: Node, name: string): Node|nil Short alias of getchild.
---@field find fun(self: Node, name: string): Node|nil The first DESCENDANT at any depth with that name, or nil. getchild only looks one level down.
---@field getscript fun(self: Node, name: string): table|nil A script handle for that script on this node, or nil: read/write its state, call its methods, reach .node / .params.
---@field getScript fun(self: Node, name: string): table|nil A script handle for that script on this node, or nil: read/write its state, call its methods, reach .node / .params.
---@field script fun(self: Node, name: string): table|nil Short alias of getscript.
---@field scripts table[] Every script on this node as handles, in attach order \u{2014} possibly empty, never nil. The plural of getScript, for when you do not yet know the name: `for _, s in ipairs(n.scripts) do print(s.kind) end` tells you what a node actually carries, which is the question a getScript that answered nil leaves you with.
---@field component fun(self: Node, name: string): RigidBodyHandle|PointLightHandle|LightHandle|CameraHandle|UiElementHandle|UiSliderHandle|UiLayerHandle|MaterialHandle|nil Short alias of getcomponent.
---@field animator fun(self: Node): table The animation handle for this node's Animation Controller (or a rigged model's embedded clips): :play / :restart / :crossfade / :stop / :setSpeed / :setLayerWeight / :seek / :setParam, per-frame bone writes :setBoneRot / :addBoneRot / :setBonePos / :addBonePos / :reach / :lookAt (a bone by name or by its :boneIndex number), many at once with :setBones, kept with :holdPose, spring bones with :setSpringEnabled / :resetSprings / :setSpringGravity / :setSpringBones, and :state / :time / :finished / :isPlaying / :boneWorld / :boneDrawn.
---@field toWorld fun(self: Node, v: Vec3): Vec3 A point in this node's own frame converted to world space \u{2014} position, rotation AND scale, composed up the whole parent chain. \"Where is the muzzle?\" is gun:toWorld(vec3(0, 0, -1.2)).
---@field toLocal fun(self: Node, v: Vec3): Vec3 The inverse of toWorld: a world point expressed in this node's frame.
---@field setWorldPos fun(self: Node, v: Vec3) Put this node at a WORLD point, whatever it is parented to, without deriving the parent inverse by hand.
---@field worldForward fun(self: Node): Vec3 The node's forward AFTER the parent chain. node.forward is the LOCAL one, so a barrel parented to a swinging arm points where the ARM says.
---@field worldRight fun(self: Node): Vec3 The node's +X axis after the parent chain.
---@field worldUp fun(self: Node): Vec3 The node's +Y axis after the parent chain (not node.up, which is the body's -gravity up).
---@field distanceTo fun(self: Node, other: Node|Vec3): number Distance to a node or a world point, measured in WORLD space. distance(a, b) compares LOCAL positions, which stops being the same answer the moment one of the two is parented.
---@field distanceFlat fun(self: Node, other: Node|Vec3, up?: Vec3): number Distance ignoring the up axis (default +Y): the \"have I arrived?\" test for anything walking on ground it does not control the height of. Pass an up for a planet.
---@field setParent fun(self: Node, parent: Node|nil, opts?: table) Move under another node (nil = top level). Keeps the world pose unless { keepWorld = false }, which keeps the local numbers.
---@field snap fun(self: Node) Draw the node where it stands now, not blended in from its last tick pose: call after a teleport, respawn or cut made in fixedUpdate.
---@field lookAt fun(self: Node, target: Node|Vec3, up?: Vec3) Point this node at another node or a world point. Sets yaw + pitch and leaves roll alone; pass an up and it sets roll too.
---@field setUp fun(self: Node, up: Vec3, forward?: Vec3) Turn so +Y lies along a world direction (a surface normal), any hemisphere; with a forward, -Z faces it as nearly as the up allows.
---@field setAngles fun(self: Node, yaw: number, pitch: number, roll: number) Set all three angles at once, composed exactly as given, canonical or not.
---@field turnTowards fun(self: Node, target: Node|Vec3, maxRadians: number) Turn toward something by at most that much, the SHORT way round. Pass rate * dt for a frame-rate-independent turn.
---@field moveTowards fun(self: Node, target: Node|Vec3, maxDelta: number) The method spelling of moveTowards(node, ...). World-space and placed through the parent inverse, so a node under a container arrives where you pointed.
---@field setTint fun(self: Node, color?: Color|table, alpha?: number) A colour MULTIPLIED over everything this node draws — its own textures and each part's own colour are kept. The easy \"same model, but red\": a hit flash, a team colour, a ghosted preview. The table form `node:setTint{ color =, alpha =, rim =, rimStrength =, ambient = }` adds the two knobs a multiply cannot do — an ADDITIVE rim and an ambient lift — and fields you leave out keep their value. `node:setTint()` with nothing clears it. Different from a Material, which REPLACES the model's own materials.
---@field scrollTo fun(self: Node, row: Node, align?: string) On a scroll view: bring `row` (any element under it) into view once both are laid out. align \"nearest\" (default) scrolls as little as shows it whole; \"start\" or \"center\" put its top or middle at the view's.
---@field material fun(self: Node, name?: string): MaterialHandle Read and change a material with code. With no name: this node's own Material, which on a MODEL covers every part of it. With a name from `node:materials()` — an object like `Torso#2` or a material like `Clothing` — just that part of the model, creating the override on first write.
---@field materials fun(self: Node): ModelSlot[] What this model's parts are CALLED, so a script can address one: `{object=, material=, textured=, overridden=}` per slot. Empty on a node that is not an imported model.
---@field sprite fun(self: Node): SpriteHandle Read and change how this ONE sprite draws: `node:sprite().flipX = true`. Fields: flipX, flipY, cell, ppu, size, pivotX, pivotY — each readable and assignable. Raises on a node that is not a Sprite (a batch node wants node:sprites(), plural).
---@field setSprite fun(self: Node, t: table) Construction API: make this node one SPRITE, or retune one. Keys (all optional, each keeping what the node had): ppu, size, cell, flipX, flipY, pivotX, pivotY. ppu is pixels per unit measured against ONE CELL of the Material's sheet; ppu=0 falls back to size, a world edge length. pivotY=0 puts the origin at the sprite's feet, which is what a Y-sorted character wants.
---@field setSpriteBatch fun(self: Node, t?: table) Construction API: make this node a SPRITE BATCH, so node:sprites() can draw into it. Key: size (the world edge length one sprite gets before its own scale).
---@field sprites fun(self: Node): table A handle to this node's SpriteBatch (make it one with setSpriteBatch first): b:draw(...) queues one sprite for this frame, each with its own position, rotation, scale, cell and tint.
---@field setTilemap fun(self: Node, t: table) Construction API: make this node a TILEMAP \u{2014} a grid of spritesheet cells drawn as one mesh. Keys: cols, rows, tile, data, tileset.
---@field tilemap fun(self: Node): TilemapHandle A handle to this node's tilemap grid: tm:set / tm:get / tm:at / tm:fill / tm:fillRect / tm:size / tm:resize, and tm:cellAt / tm:worldAt / tm:tileSize in world space.
---@field setSorting fun(self: Node, t: table) Where this 2D node draws in the stack. Keys (both optional): layer, one of the project's sorting layers by NAME, and order, higher being nearer the camera.
---@field sorting fun(self: Node): table Where this node sits in the 2D stack: { layer =, order =, mode = }. A node that has never said anything about sorting answers with the DEFAULT rather than nil, because that IS where it draws.
---@field getsorting fun(self: Node): table Short alias of sorting.
---@field getSorting fun(self: Node): table Short alias of sorting.
---@field setMask fun(self: Node, other: Node?, t: table?) Clip this sprite by another sprite's picture: drawn only where it is opaque, or with { cut = true } only where it is clear. nil takes the mask off.
---@field setParallax fun(self: Node, t: table) How much of the camera's movement this layer KEEPS, per axis: x and y. 1 moves with the world (the default), 0 pins it to the camera as if infinitely far away.
---@field setCamera2D fun(self: Node, t: table) How this ORTHOGRAPHIC camera follows. Keys (all optional, each per axis): follow, smoothing, deadZoneX, deadZoneY, limits, minX, minY, maxX, maxY, pixelSnap, lookAheadX, lookAheadY, roomTag, off. pixelSnap is pixels per world unit and lands the DRAWN camera on a whole pixel of that grid (0 = off), which is what stops pixel art shimmering when the camera stops between two. Dead zone, then smoothing, then limits. Does nothing on anything that is not an orthographic camera. `artPixels` (the art's pixels per unit) holds the zoom pixel-perfect. Sections: `autoZoom` zooms in when the view is too big for the part of a section the target is in; `transition` (\"glide\"|\"cut\"|\"cover\"|\"move\"|\"reveal\"), `transitionTime` (seconds) and `transitionColor` ({r, g, b[, a]}) say how the camera crosses between sections; `transitionRules` is a list of { a =, b =, style =, seconds = } for particular pairs (either way round, `*` for any).
---@field setCameraRoom fun(self: Node, t: table) Make this node a room for 2D cameras: a rectangle the view stays inside. Keys (all optional): width, height (the node's units, centred on it and scaled with it; 0 x 0 takes the node's tile layers), section (rooms with the same section are one camera space, and the view never shows outside their union), off. A camera with no roomTag keeps to every such room; one with a roomTag keeps to those carrying it.
---@field shake fun(self: Node, amount: number, seconds?: number) Shake a 2D camera: amount is a distance in world units, seconds defaults to 0.3, and it fades out. Added to what is DRAWN and never fed back into the follow. Calling it again takes the LOUDER amplitude and the LONGER time, each independently.
---@field setLighting2D fun(self: Node, t: table) 2D lighting, from a script. Keys: mode (auto/2d/3d), layers (the sorting layers a light reaches), blocks (auto/on/off, whether a receiver occludes), inner, falloff, shadows, shadowStrength (0 to 1, how much a caster stops), height (above the plane, for normal maps), sun (light from one direction, everywhere), followSun (sky light through a window: the 2D sun's colour and direction, a shaft through the light's shape).
---@field setPointLight fun(self: Node, t: table) Construction API: make this node a light, or retune one. Keys (all optional, each keeping what the node had, INCLUDING its emitter shape): color, intensity, range.
---@field setScreenShader fun(self: Node, name: string, on: boolean) Switch one of the Post Processing node's screen shaders on or off. The name is the file without its extension, the one the Inspector lists.
---@field uiRect fun(self: Node): number|nil, number|nil, number|nil, number|nil Where this UI element was actually laid out on screen this frame \u{2014} x, y, w, h in pixels \u{2014} or nil if it is not a UI element or has not been drawn yet (always nil under `floptle run`, which has no surface).

---A Rigidbody's live tunables (every Inspector field). Assign to change while playing;
---booleans may be written true/false and read back as 1/0.
---@class RigidBodyHandle
---@field friction number Grip, as a coefficient: a ramp holds while tan(its angle) <= friction. 0 is ice, 1 holds exactly 45 degrees, above 1 is grippier still.
---@field slopeLimit number Steepest standable surface, in degrees (default 60). Past it nothing grounds the body and no grip holds it.
---@field groundSnap number A capsule's feet pull it down onto the ground it walks over (1/0; assign true/false, default on). Off, it steps off stairs and crests and falls on its own.
---@field restitution number Bounciness 0..1 (0 = no bounce).
---@field gravity number Gravity pull on this body (1/0; assign true/false).
---@field kinematic number Transform-driven mode (1/0; assign true/false, live): never falls or gets pushed, but PUSHES dynamic bodies — platforms, elevators, grabbed objects. (Static mode is the Inspector dropdown — a baked collider, nothing to toggle here.)
---@field shape number Body shape: 0 = sphere, 1 = capsule, 2 = box.
---@field radius number Sphere/capsule radius.
---@field height number Capsule total height.
---@field half_x number Box half-extent X.
---@field half_y number Box half-extent Y.
---@field half_z number Box half-extent Z.
---@field mass number Mass (live). On an assembly part, its share of the vessel: mass, centre of mass and inertia follow next tick.
---@field worldHalfX number Read-only: half_x times the node's world scale, the box the physics builds.
---@field worldHalfY number Read-only: half_y times the node's world scale.
---@field worldHalfZ number Read-only: half_z times the node's world scale.
---@field lock_x number Freeze world X translation (1/0).
---@field lock_y number Freeze world Y translation (1/0).
---@field lock_z number Freeze world Z translation (1/0).
---@field lock_rot_x number Freeze rotation about X (1/0).
---@field lock_rot_y number Freeze rotation about Y (1/0).
---@field lock_rot_z number Freeze rotation about Z (1/0).
---@field two_d number 2D: keep the body in the XY plane (1/0).

---A Point Light's live tunables.
---@class PointLightHandle
---@field intensity number Brightness multiplier.
---@field range number Reach in world units.
---@field r number Color red 0..1.
---@field g number Color green 0..1.
---@field b number Color blue 0..1.
---@field shape number The surface it emits from: 0 point, 1 sphere, 2 rect, 3 disk, 4 tube. Assigning keeps the size it had.
---@field width number Rect only: its width in world units (0 on other shapes).
---@field height number Rect only: its height in world units.
---@field radius number Sphere / disk only: its radius in world units.
---@field length number Tube only: how long the bar is.
---@field thickness number Tube only: how thick the bar is.
---@field twoSided number Rect / disk only (1/0): lights out of the back as well as the front.

---The scene's LIGHTING NODE (`find(\"Lighting\"):getcomponent(\"Light\")`) — the one
---environment a world has: the key light, the ambients, the shadows and the fog.
---Conventionally bound to `env`, because `light` is the Point Light handle.
---`ambient2dR/G/B` is where a 2D scene's brightness lives.
---@class LightHandle
---@field ambient2dR number The 2D BASE LIGHT, red 0..1 — the whole light a flat scene has before any 2D light is placed. White by default; turn it down for a dark room a torch can carve a circle out of, and read it back first so you can put it where it was.
---@field ambient2dG number The 2D base light, green 0..1. See ambient2dR.
---@field ambient2dB number The 2D base light, blue 0..1. See ambient2dR.
---@field shadows2d boolean Whether 2D lights cast shadows at all. Off, none does, whatever each light's own shadows says; on, each light decides. The switch for a game's 2D shadows setting.
---@field shadowStep2d number Screen pixels between 2D shadow samples, 1..8. 1 is exact; 2 and 4 cost about a half and a quarter, and a caster thinner than the step can let light through.
---@field intensity number Brightness multiplier on the key (directional) light.
---@field colorR number Key light colour red.
---@field colorG number Key light colour green.
---@field colorB number Key light colour blue.
---@field directionX number Key light direction X — lerp the three for a day cycle.
---@field directionY number Key light direction Y.
---@field directionZ number Key light direction Z.
---@field stars number Stars mode (1/0; assign true/false): luminous celestial bodies ARE the key lights.
---@field keyOverride number Stars mode (1/0; assign true/false): hold the sun. The brightest star lights from directionX/Y/Z instead of from where it is (shadows, sky and particles follow), at its own distance, colour and strength; the other stars are untouched. Turn it off to hand the light back.
---@field keyOverrideColor number With keyOverride (1/0; assign true/false): the held star shines with colorR/G/B × intensity instead of its own colour (strength caps at 4, as a star's does).
---@field ambientR number 3D ambient fill red 0..1 — the fill under the key light, deliberately a different value from ambient2dR.
---@field ambientG number 3D ambient fill green 0..1.
---@field ambientB number 3D ambient fill blue 0..1.
---@field shadows number Sun shadows on (1/0; assign true/false). Every shadow field below only applies when this is on.
---@field shadowSoftness number 0 = razor-hard edge … 1 = dreamy-soft penumbra.
---@field shadowStrength number How dark full shadow gets, 0..1 (ambient still fills, so never pitch black).
---@field shadowTintR number Shadows darken toward this colour instead of black — red.
---@field shadowTintG number Shadow tint green.
---@field shadowTintB number Shadow tint blue.
---@field shadowQuantize number 0 = smooth penumbra; 2..8 = posterize it into that many bands (toon/retro).
---@field shadowDither number Bayer-dither the penumbra (1/0) — the classic PS1 dithered shadow edge.
---@field shadowDistance number Max world distance a shadow ray marches before giving up; far geometry stops casting past it.
---@field shadowSteps number Most steps a sun-shadow ray takes (8..64, default 64). The cheapest quality lever for shadows: fewer steps cost less and thin out shadows behind long casters.
---@field shadowMap boolean Sun shadows from a shadow map instead of the field march (default false).
---@field shadowMapSize number The shadow map's edge in texels: 512, 1024, 2048 (default) or 4096. Bigger is crisper, smaller is cheaper; the map covers the same ground at any size.
---@field shadowNearDistance number The shadow map's near cascade, in world units (default 40, 0 = one map): a second map of the same size over this much ground around the camera, so a character near it keeps its detail at a long shadowDistance. Drawn only past a shadowDistance of 160 m unless shadowNearAlways.
---@field shadowNearAlways number Draw the near cascade at any shadowDistance, not only past 160 m (1/0; assign true/false).
---@field shadowNormalOffset number How far a lit point moves along its normal before it looks the shadow map up, in texels (0..16, default 1.5). More stops striped self-shadow; too much lifts shadows off their casters.
---@field shadowDepthBias number How much nearer the sun a point's depth is taken before the shadow map compares it, in texels (0..16, default 2).
---@field shadowSunStep number How far the sun turns, in degrees, before the shadow map follows it (default 0 = follows every frame, 0..5). Stops shadow edges stepping and jittering under a turning sun; the lighting still follows the sun every frame.
---@field fog number Depth fog on (1/0; assign true/false).
---@field contactShadows number Contact shadows (1/0): the small dark line where things touch, traced from the depth buffer so a mesh casts its real silhouette. Only what is ON SCREEN casts one.
---@field contactLength number How far a contact shadow traces, in world units.
---@field contactSteps number Samples along the contact trace (2..32).
---@field contactStrength number How dark a contact shadow gets, 0..1.
---@field fogColorR number Fog colour red — match it to the horizon or a seam shows.
---@field fogColorG number Fog colour green.
---@field fogColorB number Fog colour blue.
---@field fogStart number World distance where fog begins (fully clear nearer than this).
---@field fogEnd number World distance where fog is full.
---@field fogDither number Dither the fog gradient to hide 8-bit banding on long ramps (1/0).
---@field fogDitherStrength number Dither amplitude 0..1.
---@field fogVolumetric number Volumetric mode (1/0): march real fog media instead of a distance ramp, so hills poke out of ground mist. fogStart/fogEnd do not apply.
---@field fogDensity number Volumetric: media density per world unit.
---@field fogHeight number Volumetric: world height (y) of the fog layer's top.
---@field fogFalloff number Volumetric: softness of the layer's top edge, world units.
---@field fogNoise number Volumetric: how much drifting noise breaks up the media, 0..1.
---@field fogNoiseScale number Volumetric: noise feature size, world units per repeat.
---@field fogLight number Volumetric: how much of the scene's light scatters in the fog (0 = a flat colour, 1 = lit by the sun/points/bounce, past 1 exaggerates).
---@field fogAnisotropy number Volumetric: which way the media throws light (-0.9..0.9, positive blooms toward the sun).
---@field fogSun number Volumetric: how strongly the sun/stars scatter in the fog, on top of fogLight (1 = as before).
---@field fogLamps number Volumetric: how strongly the placeable lamps scatter in the fog, on top of fogLight (1 = as before).
---@field fogAmbient number Volumetric: how much of the ambient and baked bounce lights the fog (1 = as before).
---@field fogNormalize boolean Volumetric: the fog colour is its look, not its albedo (scattered light divided by the sun+ambient strength, never by less than 1).
---@field fogClamp number Volumetric: ceiling on the fog's scattered light, brightest channel, in multiples of the fog colour (0 = none).
---@field fogSteps number Volumetric: samples along each pixel's fog ray (2..64).
---@field fogShafts number Volumetric (1/0): march the sun shadow per fog step — the beams, and the cost.
---@field fogShaftsMap boolean Shafts from the sun shadow map instead of a march per step: many times cheaper.
---@field fogSky number How much of the fog the sky takes at the horizon, 0..1. Fade it to fade the sky's fog: the sky is infinitely far away, so a thinner fog alone never makes it fainter.
---@field fogFollowsBody number Fog on a round world (1/0): heights become altitudes over the nearest celestial body, the volumetric layer a shell around it, and the sky blend follows its horizon.
---@field skyCacheReach number Keep skyOcclusion's answer at this reach (world units) in a grid round the camera instead of marching every pixel: cheaper where a scene is crowded with collider proxies. Calls at any other reach march; one view keeps it; Field Shapes scenes are not cached. 0 = off (default).

---A Camera's live properties (`node:getcomponent(\"Camera\")`).
---@class CameraHandle
---@field fovY number Vertical field of view, radians.
---@field near number The nearest the camera draws, metres (0.05 unless set).
---@field far number How far the camera draws, metres (300 km unless set): a view distance.
---@field active number The play-mode view camera (1/0) — assign true to switch to it.

---A UI element's live properties (`node:getcomponent(\"UiElement\")`) — drive a HUD
---from scripts. Position/size numbers follow whatever mode the Inspector set
---(px, %, grow); `text` content is `node.text`.
---@class UiElementHandle
---@field visible number Shown (1/0; assign true/false).
---@field opacity number Multiplies every color the element draws, 0..1.
---@field posX number Free position X / Pin offset X (design units).
---@field posY number Free position Y / Pin offset Y (design units).
---@field width number Width in the axis's sizing mode (px value, % fraction, or grow weight). Absent (nil) on a fit axis; writing one makes it fixed px.
---@field height number Height (same rules as width).
---@field radius number Shape corner radius (design units).
---@field border number Shape border thickness (design units).
---@field fillR number Shape fill red 0..1.
---@field fillG number Shape fill green 0..1.
---@field fillB number Shape fill blue 0..1.
---@field fillA number Shape fill alpha 0..1.
---@field textSize number Text glyph size (design units; ignored while fit is on).
---@field textR number Text color red 0..1.
---@field textG number Text color green 0..1.
---@field textB number Text color blue 0..1.
---@field textA number Text color alpha 0..1.
---@field tintR number Image tint red 0..1.
---@field tintG number Image tint green 0..1.
---@field tintB number Image tint blue 0..1.
---@field tintA number Image tint alpha 0..1.
---@field cell number Spritesheet cell index the image shows (set per frame for sprite animation).
---@field scrollY number Scroll-view position, design units (0 = top; the wheel drives it too, clamped to the content). Present only on elements with the scroll-view option.
---@field scrollX number Scroll-view position across, design units (0 = left edge). Present only on scroll views.
---@field scrollFade number How wide, in design units, the content fades out at an edge where more of it lies past the view; 0 is a hard edge. Present only on scroll views.
---@field scrollMaxX number Read only: how far the view can scroll across, as last laid out (0 when the content fits). Present only on scroll views.
---@field scrollMaxY number Read only: how far the view can scroll down, as last laid out (0 when the content fits). Present only on scroll views.

---A UI slider's live value (`node:getcomponent(\"UiSlider\")`) — the health-bar hook:
---`bar:getcomponent(\"UiSlider\").value = hp` and the Fill/Handle parts follow.
---@class UiSliderHandle
---@field value number Current value (clamped to min..max at draw time).
---@field min number Range start.
---@field max number Range end.

---A UI layer's live properties (`node:getcomponent(\"UiLayer\")`).
---@class UiLayerHandle
---@field enabled number Master switch (1/0; assign true/false) — an off layer draws nothing.
---@field z number Draw order: lowest z first.
---@field designHeight number Design units that span the window height.
---@field worldSpace number 1 = a panel inside the 3D world at this node's transform; 0 = a screen overlay.
---@field textSnap number Round every rasterized text size to a whole multiple of this many SCREEN PIXELS; 0 = off. For a pixel font whose art is a grid — a cell only looks like a pixel when it lands on a whole one.

---A Material's live SPRITESHEET frame (`node:getcomponent(\"Material\")`) — the
---mesh-side twin of a UI image's cell. Slice the texture into a grid in its
---asset settings, then step the frame every tick:
---`face:getcomponent(\"Material\").cell = math.floor(t * 8) % 16`.
---Everything else about a material goes through `node:setMaterial{...}`.
---@class MaterialHandle
---@field cell number Which cell of the sheet draws (row-major from the top-left; clamped into the grid).
---@field sheetCols number Sheet columns (0 = not a sheet — the whole texture).
---@field sheetRows number Sheet rows.

---A node's tilemap grid, from `node:tilemap()`. Read and write single squares
---to re-dress a room without rebuilding the node.
---
---`cell` is an index into the node's Material spritesheet. To clear a square,
---pass `-1` (any negative works, as in Tiled, Godot and LDtk), `nil`, or the
---`EMPTY_TILE` global — the three are the same value.
---@class TilemapHandle
---@field EMPTY number The cell value meaning \"no tile here\". Same as the EMPTY_TILE global; -1 and nil mean it too.
---@field set fun(self: TilemapHandle, x: number, y: number, cell: number|nil, xform: table|nil) Set one square, 0-based from the TOP-LEFT. Outside the grid is a no-op, not a wrap. A negative or nil cell empties the square. The optional 4th argument turns it: { rot = 0|90|180|270, flipX = bool, flipY = bool }.
---@field get fun(self: TilemapHandle, x: number, y: number): number|nil The cell at (x, y), orientation stripped — nil outside the grid and on an empty square.
---@field at fun(self: TilemapHandle, x: number, y: number): number|nil, number|nil, boolean|nil cell, rot (degrees clockwise), flipX. The whole answer, for art that faces a direction.
---@field fill fun(self: TilemapHandle, cell: number|nil, xform: table|nil) Set every square, including the empty ones. No argument (or -1) clears the whole grid.
---@field fillRect fun(self: TilemapHandle, x0: number, y0: number, x1: number, y1: number, cell: number|nil, xform: table|nil) Fill a rectangle; corners in either order, clipped to the grid.
---@field size fun(self: TilemapHandle): number, number cols, rows.
---@field tileSize fun(self: TilemapHandle): number The world edge length of one square.
---@field resize fun(self: TilemapHandle, opts: table) tm:resize{ cols =, rows =, offsetX =, offsetY = } — keeps whatever overlaps. offsetX/Y is where the old top-left lands, so offsetY = 1 grows a row on top.
---@field cellAt fun(self: TilemapHandle, p: any): number|nil, number|nil Which square a WORLD position (vec3, {x=,y=,z=} or a node) falls in — through the map's own transform, so a moved, turned or scaled map still answers. nil off the map.
---@field worldAt fun(self: TilemapHandle, x: number, y: number): any|nil The world position of that square's CENTRE, or nil off the grid.
---@field tileset fun(self: TilemapHandle): string|nil The project-relative .tileset.ron this map is cut from, or nil.
---@field solid fun(self: TilemapHandle, x: number, y: number): boolean Whether the tileset says that square collides. False with no tileset.
---@field oneWay fun(self: TilemapHandle, x: number, y: number): boolean Whether that square is a one-way platform: solid from above only. False on an empty square or with no tileset.
---@field tags fun(self: TilemapHandle, x: number, y: number): table The tileset's tags for that square, as a list. Empty with no tileset.
---@field hasTag fun(self: TilemapHandle, x: number, y: number, tag: string): boolean The common case of tags(), without allocating a table per square.
---@field path fun(self: TilemapHandle, from: Vec3|Node, to: Vec3|Node, opts?: { diagonal?: boolean, avoid?: string[], cost?: table<string, number> }): Vec3[]|nil, boolean Square centres from one point to another round the solid tiles, and whether it reaches.
---@field autotile fun(self: TilemapHandle, x0: number, y0: number, x1: number, y1: number) Recompute the region's autotiled squares (and the one-square ring around it, which is where the stale edges are). Does nothing without a tileset.

---A node's Particle System, controlled from a script via `node:particles()`.
---Start/stop the effect at runtime and read whether it's playing.
---@class ParticleSystemHandle
---@field play fun(self: ParticleSystemHandle) Start emitting if idle (spawns a fresh instance).
---@field stop fun(self: ParticleSystemHandle) Stop + despawn — the live particles vanish.
---@field restart fun(self: ParticleSystemHandle) Re-spawn from t=0 (re-fire a one-shot burst).
---@field isPlaying fun(self: ParticleSystemHandle): boolean Is an instance emitting/ageing right now?
---@field alive fun(self: ParticleSystemHandle): number Live particle count across the effect's tracks.
---@field asset fun(self: ParticleSystemHandle): string|nil The effect asset key this node references.
---@field setIntensity fun(self: ParticleSystemHandle, i: number) Live emission scale 0..4 (1 = authored): multiplies rates/burst counts and shades particle size — drive an engine plume with the throttle.
---@field setTint fun(self: ParticleSystemHandle, r: number|Color, g?: number, b?: number, a?: number) Multiply every particle by a colour (or pass one color()); kept across restarts. One dust effect matching each world's ground.
---@field setBeamEnd fun(self: ParticleSystemHandle, x: number, y: number, z: number) Aim every Beam track's end at a WORLD point.
---@field setBeamControl fun(self: ParticleSystemHandle, x?: number|Vec3, y?: number, z?: number) Bow every Beam track through a WORLD control point (a rope's sag); no point = the authored one, or straight.
---@field setVolume fun(self: ParticleSystemHandle, v: number) Fill v times the authored emission shape; particle size, count and brightness stay as authored. Kept across restarts.

---A node's Audio Source, controlled from a script via `node:sound()`.
---@class AudioSourceHandle
---@field play fun(self: AudioSourceHandle) Play the source's clip from the start (restarts if already playing).
---@field stop fun(self: AudioSourceHandle) Fade the sound out (a few ms — no click).
---@field pause fun(self: AudioSourceHandle) Freeze playback (resume continues from here).
---@field resume fun(self: AudioSourceHandle) Continue a paused sound.
---@field setClip fun(self: AudioSourceHandle, clip: string) Swap the clip (project-relative path like \"audio/steps.ogg\"); restarts playback if playing.
---@field seek fun(self: AudioSourceHandle, secs: number) Jump the playhead to a time in seconds.
---@field isPlaying fun(self: AudioSourceHandle): boolean Is the source audible right now?
---@field isLoading fun(self: AudioSourceHandle): boolean True from play until its clip has been read in the background; it reads as playing, from 0 seconds, meanwhile.
---@field position fun(self: AudioSourceHandle): number Playhead in seconds.
---@field audible fun(self: AudioSourceHandle): number The gain the listener gets from it (volume × distance falloff), 0 while loading, paused or stopped.

---Something that walks the navmesh, returned by `nav.agent(node)`. Order it with
---`moveTo` and read `state` as it goes — the engine steps the whole crowd once a
---frame, so there is no update to call.
---@class NavAgentHandle
---@field state string 'idle' | 'moving' | 'arrived' | 'blocked' | 'crossing', and 'gone' once destroyed.
---@field arrived boolean True once it got there — the flag to hang \"and then attack\" off.
---@field moving boolean True while it still has somewhere to be.
---@field blocked boolean True when it cannot get there right now: unreachable, or no progress for giveUpAfter seconds. A crowd pin clears itself; a cut-off goal does not.
---@field offMesh boolean True when the order named a place the navmesh does not cover, rather than one it cannot reach.
---@field complete boolean Whether the route it is walking actually reaches the order.
---@field remaining number How far there is left to walk, ALONG THE ROUTE rather than through the walls.
---@field velocity Vec3 How fast it is going. With drive = 'none' this is the whole output.
---@field speed number Ground speed in units per second — what a walk/run blend reads.
---@field pos Vec3 Where it is, in world space.
---@field target Vec3|nil Where it was told to go, or nil with no order.
---@field link string|nil The Nav Link being crossed right now, by name. The hook for a climb animation.
---@field linkProgress number|nil How far across that link, 0 to 1.
---@field alive boolean False once the agent (or its node) has gone.
---@field moveTo fun(self: NavAgentHandle, point: any) Send it to a world point. Idempotent, so calling it every frame to chase a moving target is fine.
---@field stop fun(self: NavAgentHandle) Cancel the order. Anything mid-crossing finishes crossing first.
---@field teleport fun(self: NavAgentHandle, point: any) Put it somewhere without walking there.
---@field set fun(self: NavAgentHandle, opts: table) Change how it walks mid-game; anything left out is left alone.
---@field corners fun(self: NavAgentHandle): table The corners still to walk, as a list of vec3.
---@field destroy fun(self: NavAgentHandle) Take it out of the crowd.

---A hole cut in the navmesh at runtime by `nav.obstacle(centre, size)` — the
---crate in the corridor. Keep the handle; `remove()` gives the ground back.
---@class NavObstacleHandle
---@field id number Its id in the mesh. Opaque; compare it, do not compute with it.
---@field active boolean Still cut out? False once removed, or after the scene reloaded.
---@field position Vec3|nil The middle of the hole ACTUALLY cut, in world space, or nil once removed.
---@field size Vec3|nil How big the hole actually is — the box you asked for, grown outward to whole navmesh cells. Draw this rather than what you passed in.
---@field remove fun(self: NavObstacleHandle): boolean Give the ground back. False if it was already gone — calling it twice is not an error.

---A playing sound returned by `audio.play(...)`. Handles stay valid until the
---sound finishes; calls on a finished sound are ignored.
---@class SoundHandle
---@field stop fun(self: SoundHandle, opts?: SoundStopOpts) End the sound: a few-millisecond fade, or `{ fade = seconds }` to fade out over that long first.
---@field pause fun(self: SoundHandle) Freeze playback.
---@field resume fun(self: SoundHandle) Continue a paused sound.
---@field setVolume fun(self: SoundHandle, volume: number) Linear volume (1 = as authored).
---@field setPitch fun(self: SoundHandle, pitch: number) Playback-rate pitch (0.5 = octave down, 2 = octave up).
---@field setPan fun(self: SoundHandle, pan: number) Stereo pan −1..1 (non-spatial sounds).
---@field setTrack fun(self: SoundHandle, track: string) Re-route through a mixer track (\"Master\" or a track name).
---@field setSend fun(self: SoundHandle, track: string, level: number) Tap into another mixer track at that level; 0 removes the tap.
---@field setLowpass fun(self: SoundHandle, hz: number) Muffle above that many Hz; 0 = off.
---@field setPosition fun(self: SoundHandle, x: number, y: number, z: number) Move the emitter (stops following a node).
---@field seek fun(self: SoundHandle, secs: number) Jump the playhead to a time in seconds.
---@field isPlaying fun(self: SoundHandle): boolean Still audible (false once finished)?
---@field isLoading fun(self: SoundHandle): boolean True from audio.play until its clip has been read in the background; it reads as playing meanwhile, and what you do to it (seek, pause, volume, stop) applies when it starts.
---@field position fun(self: SoundHandle): number Playhead in seconds.
---@field audible fun(self: SoundHandle): number The gain the listener gets from it (volume × distance falloff, 0..1 at volume 1), 0 while loading, paused or ended.

---Options for `sound:stop`.
---@class SoundStopOpts
---@field fade number? Fade out over this many seconds, on the mix's own clock, then end.
---@field curve string? \"equalPower\" (default) | \"linear\".

---A mixer track handle from `audio.track(name)` — live control of the
---project mixer. Changes hold for the whole play session, across
---`scene.load`, and revert to the saved mixer when Play stops.
---@class AudioTrackHandle
---@field setVolume fun(self: AudioTrackHandle, db: number) Fader gain in dB (0 = unity, −60 = silent).
---@field setPan fun(self: AudioTrackHandle, pan: number) Stereo pan −1..1.
---@field setMuted fun(self: AudioTrackHandle, muted: boolean) Mute / unmute the track.
---@field setSoloed fun(self: AudioTrackHandle, soloed: boolean) Solo the track (mutes everything else).
---@field setLowpass fun(self: AudioTrackHandle, hz: number) Muffle the whole bus above that many Hz (underwater); 0 = off.
---@field setBypass fun(self: AudioTrackHandle, slot: integer, on: boolean) Bypass effect `slot` (from 1, as the Mixer tab lists the chain).
---@field info fun(self: AudioTrackHandle): AudioTrackInfo? The track as it stands, or nil.

---One mixer track as `audio.tracks()` lists it.
---@class AudioTrackInfo
---@field name string
---@field gainDb number Fader gain in dB, script changes included.
---@field pan number
---@field muted boolean
---@field soloed boolean
---@field output string? The track it feeds (\"Master\" for a top-level track; nil for Master itself).
---@field lowpass number The bus low-pass in Hz, 0 when off.
---@field effects integer How many effects its chain holds.

---Options for `audio.play`. All fields optional.
---@class AudioPlayOpts
---@field volume number? Linear volume (default 1).
---@field pitch number? Playback rate (default 1; also shifts pitch).
---@field pan number? Stereo pan −1..1 (non-spatial sounds).
---@field mode string? \"Spatial\" (default) | \"Distance\" (no panning) | \"Flat\" (2D).
---@field falloff string? \"Inverse\" (default) | \"Linear\" | \"Exponential\".
---@field minDistance number? Full volume inside this range (default 2).
---@field maxDistance number? Silent past this range (default 50).
---@field track string? Mixer track to route through (default Master).
---@field endBehavior string? \"Stop\" (default) | \"Destroy\" (despawn the followed node) | \"Loop\".
---@field loop boolean? Shorthand for endBehavior = \"Loop\".
---@field sends table<string, number>? Taps into other mixer tracks beside its own, track = level (a reverb bus heard partly).
---@field lowpass number? Muffle this sound alone above that many Hz (behind a wall); 0 = off.
---@field group string? The voice group it counts against (see `audio.limit`).
---@field priority integer? Which sound gives way when its group is full: the lowest goes first (default 0).
---@field airAbsorption number? How fast distance dulls it: past minDistance its cutoff falls as 20 kHz / (1 + k × metres); 0 = off.
---@field lowpassFalloff {near: number, far: number}? A low-pass that closes with distance: `near` Hz at minDistance to `far` Hz at maxDistance.
---@field listenerSpace boolean? Heard inside the listener's own space (helmet, cockpit): `audio.setWorldLowpass` passes it by.
---@field stream boolean? Decode as it plays (true) or whole up front (false); by default a clip over a minute streams.
---@field fadeIn number? Rise from silence over this many seconds, on the mix's own clock.
---@field fadeCurve string? The shape of its fades: \"equalPower\" (default) | \"linear\".

---The sound system: fire-and-forget playback + mixer control. Positions and
---following make it spatial; pass no position for flat 2D (UI, music).
---@class audio
---@field play fun(clip: string, a?: Node|number, b?: number|AudioPlayOpts, c?: number, opts?: AudioPlayOpts): SoundHandle Play a clip: `audio.play(\"audio/ding.ogg\")` (flat) · `audio.play(\"audio/hit.ogg\", x, y, z, opts)` (at a point) · `audio.play(\"audio/engine.ogg\", carNode, {loop=true})` (follows the node).
---@field stopAll fun() Stop every playing sound (sources and one-shots).
---@field crossfade fun(from: SoundHandle?, clip: string, seconds: number, opts?: AudioPlayOpts): SoundHandle Play `clip` flat, fading in over `seconds` while `from` fades out over the same time and stops; both start the moment the new clip can play.
---@field limit fun(group: string, maxVoices: integer?) Cap how many sounds a voice group plays at once; nil lifts the cap. At the cap a new sound replaces the lowest-priority voice, then the quietest at the listener, or is dropped if it ranks below them all.
---@field groupCount fun(group: string): integer How many voices a voice group is playing, as the mixer last counted them.
---@field duration fun(clip: string): number? The clip's length in seconds, or nil until it has been read (asking starts the read).
---@field setWorldLowpass fun(hz: number?) Muffle every sound out in the world above `hz` (under water, in a vacuum suit), sparing `listenerSpace` and flat ones; nil or 0 clears it.
---@field track fun(name: string): AudioTrackHandle? A mixer track handle (\"Master\" or a track name from the Mixer tab); nil when the mixer has no such track.
---@field tracks fun(): AudioTrackInfo[] Every mixer track, Master first, as this play session has it.
audio = {}

---This instance's tunables, seeded from the script's `defaults` table.
---@type table<string, number>
params = {}

---Seconds since play started.
---@type number
time = 0.0

---Seconds since the last frame (also passed to update).
---@type number
dt = 0.0

---Seconds the simulation has actually advanced: whole ticks in fixedUpdate;
---in update and lateUpdate, plus the time banked towards the next tick, so it
---moves smoothly every frame. Equals `time` until the catch-up budget or slow
---motion drops ticks; then `time` keeps the frame and `simTime` the physics.
---@type number
simTime = 0.0

---Simulation seconds since this pass last ran: the step in fixedUpdate; in
---update and lateUpdate the smooth clock's advance, never 0 while it runs.
---@type number
simDt = 0.0

---Seconds the drawn world moved between the last two frames drawn: what a
---body's on-screen pose advanced by. Divide by it when differencing positions
---read frame to frame; `dt` is wrong for that once ticks drop. Set at the late
---pass, so update reads the step its positions were drawn over.
---@type number
drawDt = 0.0

---Wall seconds of input the pass's input covers: in update and lateUpdate the
---measured time between the last two frames' starts (not snapped like dt), so
---mouse motion divided by it is a steady rate; in fixedUpdate the frames' worth
---of input the tick reads first, 0 for a later tick in the same frame.
---@type number
inputDt = 0.0

---How far the drawn frame stands into the tick after the last one, 0 to 1:
---the fraction bodies and nodes fixedUpdate moved are drawn at between their
---last two tick poses. Set after the frame's ticks, so lateUpdate reads this
---frame's; 0 inside fixedUpdate. Blend tick-rate state by it to draw it smooth.
---@type number
tickAlpha = 0.0

---The `time` the last gameplay tick ran at; in fixedUpdate, this tick's.
---@type number
tickTime = 0.0

---The tunables this script declares (shown in the Inspector).
---@type table<string, number>
defaults = {}

---Print a message to the engine console.
---@param msg string
function log(msg) end

---Spawn a one-shot particle effect at a world point — no node required. It plays
---once and despawns itself. Great for hits, pickups, footstep poofs.
---e.g. `spawnEffect(\"vfx/Explosion\", hit.x, hit.y, hit.z)`
---@param key string Effect asset key (project-relative, no `.vfx.ron`).
---@param x number
---@param y number
---@param z number
function spawnEffect(key, x, y, z) end

---The runtime 3D line layer. Immediate mode: a segment lives ONE frame — call
---it every `lateUpdate` (preferred: it runs in the camera pass, so lines land
---the same frame as the camera that framed them) or `update`/`fixedUpdate`
---while you want the line on screen. Drawn OVER the scene (never occluded —
---KSP-style orbit lines read through planets). This is what the map draws its
---conics with.
draw = {}

---Queue one world-space line segment for this frame.
---e.g. `draw.line(a.x, a.y, a.z, b.x, b.y, b.z, 0.3, 0.85, 1.0)`
---@param x1 number @param y1 number @param z1 number
---@param x2 number @param y2 number @param z2 number
---@param r number 0..1 @param g number 0..1 @param b number 0..1
---@param a? number alpha, default 1
function draw.line(x1, y1, z1, x2, y2, z2, r, g, b, a) end

---A connected line through every point, in one call. `points` is a flat
---`{x1,y1,z1, x2,y2,z2, ...}` array or an array of vec3s.
---e.g. `draw.polyline(orbitPoints, 0.3, 0.85, 1.0, 1, true)`
---@param points number[]|vec3[]
---@param r number 0..1 @param g number 0..1 @param b number 0..1
---@param a? number alpha, default 1
---@param closed? boolean join the last point back to the first
function draw.polyline(points, r, g, b, a, closed) end

---Draw script lines over the finished picture at the window's own resolution
---(after post effects and any render-scale upscale), in exactly their colour,
---instead of into the 3D scene. Persistent. Returns the setting.
---@param on? boolean
---@return boolean
function draw.nativeLines(on) end
---Put the 3D shapes this script queues after it in `node`'s own space, placed
---where the node is drawn this frame; nil is world space again. Holds for this
---script until changed. Returns the frame it replaced.
---@param node Node|nil
---@return Node|nil
function draw.setFrame(node) end

---A Kepler orbit around the focus `center`, in the plane of `e1` (toward
---periapsis) and `e2`: r(θ) = p / (1 + ecc·cos θ). Closed for ecc < 1; an
---open arc cut where r reaches `maxR` (default 10·p) otherwise.
---@param center vec3 @param e1 vec3 @param e2 vec3
---@param p number semi-latus rectum, above 0
---@param ecc number eccentricity
---@param segs integer segments
---@param r number 0..1 @param g number 0..1 @param b number 0..1
---@param a? number alpha, default 1
---@param maxR? number where an open orbit stops
function draw.conic(center, e1, e2, p, ecc, segs, r, g, b, a, maxR) end

---One textured quad IN the world for this frame: depth-tested, alpha-blended,
---both sides. Corners run around the quad; corner 0 is at (u0,v0), corner 2 at
---(u1,v1); the UV rectangle defaults to the whole image. A ribbon is one quad
---per segment with u walking along it. `{ material = \"Lava\" }` draws it with
---that project material instead (its textures, lighting and .flsl shader;
---pass \"\" for the texture).
---e.g. `draw.quad(\"textures/streak.png\", a.x,a.y,a.z, b.x,b.y,b.z, c.x,c.y,c.z, d.x,d.y,d.z, 1,1,1, 0.8, 0, 0, 0.5, 1)`
---@param texture string Project-relative image path.
---@param x0 number @param y0 number @param z0 number
---@param x1 number @param y1 number @param z1 number
---@param x2 number @param y2 number @param z2 number
---@param x3 number @param y3 number @param z3 number
---@param r number 0..1 @param g number 0..1 @param b number 0..1
---@param a? number alpha, default 1
---@param u0? number @param v0? number @param u1? number @param v1? number UV rectangle, default 0,0,1,1
---@param opts? { blend?: \"alpha\"|\"add\", wrap?: boolean, material?: string } blend \"add\" adds it to what is behind; wrap repeats the image outside 0..1; material draws it with a project material
function draw.quad(texture, x0, y0, z0, x1, y1, z1, x2, y2, z2, x3, y3, z3, r, g, b, a, u0, v0, u1, v1, opts) end

---Spawn a PREFAB instance (make one by dragging a node into the Assets panel).
---`\"bullet\"` finds `prefabs/bullet.prefab.ron`; subfolder names and full
---paths work too. `pos` places the first root (a vec3/table/node); `fn(root)`
---runs with the new node's handle the same frame:
---`spawn(\"bullet\", node.pos + dir, function(b) b.vx = dir.x * 40 end)`
---Local-only in multiplayer — the server uses `net.spawn` for replicated objects.
---@param prefab string Prefab name or path.
---@param pos? Vec3 World position for the first root.
---@param fn? fun(root: Node) Configure the freshly spawned root.
---@param opts? Node|{parent?: Node, body?: boolean} A parent node, or options: `body = false` leaves the prefab's bodies and colliders out (a display copy).
---@return Node root The new root, usable at once (it lands after the pass).
function spawn(prefab, pos, fn, opts) end
---The milliseconds of each frame spent making spawned prefabs; past it the
---rest wait, in order, for the frames after (at least one a frame). nil, the
---default, makes every spawn at once; `spawnBudget(nil)` clears a budget, and
---no argument only reads it. Returns the budget it replaced.
---@param ms? number|nil
---@return number|nil
function spawnBudget(ms) end
---How many spawns asked for have not been made yet.
---@return integer
function spawnPending() end
---Call `fn` once every spawn asked for so far has been made.
---@param fn fun()
function spawnDone(fn) end

---Remove a node AND its whole subtree (physics body included). Queued —
---applied after the pass, so the handle stays readable through this call.
---Method form: `node:destroy()`. On a client, replicated nodes refuse
---(server authority — use `net.despawn` on the server).
---@param target Node The node (or node handle) to remove.
function destroy(target) end

---Create a PLAIN node (Empty matter, identity transform) — the construction
---hook for script-built content (procgen, editor actions). The callback gets
---the new node's handle: combine with setTerrain / setCelestial /
---setPrimitive / setMaterial + transform writes to build anything.
---`createNode(\"Oria\", function(n) n:setTerrain(2); n.x = 500 end)`
---@param name string
---@param parent? Node Parent node (nested creates inside callbacks are fine).
---@param fn? fun(n: Node) Configure the freshly created node.
---@return Node node The new node, usable at once (it lands after the pass).
function createNode(name, parent, fn) end

---Runs once when play begins (optional).
---@param node Node
function start(node) end

---Runs every frame while playing.
---@param node Node
---@param dt number Seconds since the last frame.
function update(node, dt) end

---Runs every GAMEPLAY TICK (60 Hz, constant dt) — put movement, gameplay, and
---physics writes here; keep cameras/cosmetics in `update`. This is the fixed,
---deterministic cadence physics steps at (and the one multiplayer prediction
---will replay), so tick code behaves the same at any frame rate.
---@param node Node
---@param dt number The constant tick delta (1/60 s by default).
function fixedUpdate(node, dt) end

---Runs once per frame AFTER physics and the interpolated transform writeback —
---the CAMERA pass. Anything that follows something else (orbit cameras, name
---tags, listeners) belongs here so it samples this frame's FINAL poses;
---following from `update` reads last frame's pose (a velocity × dt lag that
---turns frame-time noise into visible jitter).
---@param node Node
---@param dt number Seconds since the last frame.
function lateUpdate(node, dt) end

---Mark a `defaults` entry as a NODE REFERENCE: `defaults = { hpBar = noderef() }`
---shows a node picker in the Inspector (or drag a node from the Hierarchy onto
---the slot), and the script reads `params.hpBar` as a node handle (or nil while
---unwired) — no `find()` needed.
---@return any
function noderef() end

---Mark a `defaults` entry as a SCRIPT REFERENCE: `defaults = { hp = scriptref(\"health\") }`
---binds to that script ON the wired node — `params.hp` is a script handle directly
---(call its functions, read its state). The Inspector lists only nodes carrying it.
---@param kind string The script name (its .lua file stem).
---@return any
function scriptref(kind) end

---Mark a `defaults` entry as a COMPONENT REFERENCE: `defaults = { body = componentref(\"RigidBody\") }`
---binds to that component ON the wired node — `params.body.friction = 0.05` directly.
---Components: RigidBody, PointLight, Camera, ParticleSystem, UiElement, UiSlider, UiLayer.
---@param name string The component name.
---@return any
function componentref(name) end

---UI button hook: fires when this node's UI element (with `button` on) is clicked
---(pressed AND released on it). Also available: `pressed`, `released`,
---`hoverStart`, `hoverEnd` — same signature. Style the states here (no imposed look).
---@param node Node
function clicked(node) end

---UI button hook: the pointer entered this node's element. Pair with `hoverEnd`.
---@param node Node
function hoverStart(node) end

---UI hook: keyboard/gamepad focus arrived here. What focus LOOKS like is your
---style's `focus` block; this is for the rest — a sound, a preview, a
---description panel. Pair with `focusExit`.
---@param node Node
function focusEnter(node) end

---UI hook: the `UiCancel` action (Escape / B) while this element has focus.
---@param node Node
function cancelled(node) end

---UI text-field hook: Enter in a focused field. Read the value with `node.text`.
---A field fires this INSTEAD of `clicked`, so a field inside a button doesn't
---also run the button.
---@param node Node
function submitted(node) end

---UI text-field hook: the value changed (typing, paste, backspace). Once per
---frame however many keystrokes landed.
---@param node Node
function changed(node) end

---UI hook: a `draggable` element was picked up. The engine does NOT move it and
---draws no ghost — a card that tilts and an item that snaps to a grid are both
---drags, so the look is yours. Also: `dragMove`, `dragCancel`, `dropped`, and on
---the target `dragEnter` / `dragOver` / `dragLeave` / `dropped`.
---@param node Node
function dragStart(node) end

---UI hook: a completed drag. Fires on BOTH ends — the target that now has it and
---the source that gave it away. `ui.dragging()` / `ui.dropTarget()` name the pair.
---@param node Node
function dropped(node) end

---The game-UI runtime: focus and drags. Everything else about an element is a
---component (`node:getcomponent`); these two are engine state, because a focus
---ring that survived into a saved scene would be a bug.
---@class Ui
ui = {}
---Move the keyboard/gamepad focus. `ui.focus(nil)` drops it. Focusing a text
---field starts editing it.
---@param node Node|nil
function ui.focus(node) end
---The focused element, or nil — or, given an element, whether it is the focused
---one. Also readable per-node as `node.focused`.
---@param element Node|nil
---@return Node|boolean|nil
function ui.focused(element) end
---Listen to an element from a script that does NOT live on it.
---
---A `clicked` function answers for the node its script is on, so a menu of eight
---buttons wants eight script files — each three lines long, each really saying
---\"tell the menu\". This puts all eight in the menu's own script, where the
---state they change already lives.
---
---The handler is called `fn(element, hook)`, so one function can serve a whole
---row of buttons. Registering again for the same element and hook REPLACES,
---which makes calling it from `update` harmless. A listener dies with its
---element or with the script that registered it, and a hot reload re-registers.
---@param element Node
---@param hook string clicked|pressed|released|hoverStart|hoverEnd|changed|submitted|cancelled|focusEnter|focusExit|dragStart|dragMove|dragEnter|dragOver|dragLeave|dragCancel|dropped
---@param fn fun(element: Node, hook: string)
function ui.on(element, hook, fn) end
---Stop listening: every hook this script has on the element, or just one.
---Only this script's own — two managers on one button must not be able to
---unregister each other.
---@param element Node
---@param hook string|nil
function ui.off(element, hook) end
---Did this element fire `clicked` this frame? The polling half of `ui.on`, for
---a manager that already has an `update`. Both read the same event list, so a
---poll and a hook can never disagree about what happened.
---@param element Node
---@return boolean
function ui.clicked(element) end
---Did LMB go down on this element this frame?
---@param element Node
---@return boolean
function ui.pressed(element) end
---Did LMB come back up this frame (on or off the element)?
---@param element Node
---@return boolean
function ui.released(element) end
---Did this text field's value change this frame?
---@param element Node
---@return boolean
function ui.changed(element) end
---Was Enter pressed in this focused text field this frame?
---@param element Node
---@return boolean
function ui.submitted(element) end
---Did this element fire that hook this frame? Any hook by name.
---@param element Node
---@param hook string
---@return boolean
function ui.event(element, hook) end
---Everything that happened on the UI this frame, as `{ node = , event = }`
---rows, optionally filtered to one hook. Lets one manager handle a whole screen
---without naming a single element.
---@param hook string|nil
---@return table[]
function ui.events(hook) end
---The element under the pointer, or nil — or, given an element, whether the
---pointer is over it. A STATE, not an event: true for as long as it is true
---(`hoverStart` / `hoverEnd` are the edges).
---@param element Node|nil
---@return Node|boolean|nil
function ui.hovered(element) end
---True while the pointer is over screen UI that covers the world: anything
---clickable, or any element that draws a surface (fill, border, frame,
---picture, scroll view). Ask it before treating a click or the wheel as the
---world's.
---@return boolean
function ui.wantsPointer() end
---The element the pointer is holding down, or nil — or, given an element,
---whether it is being held. Hold-to-charge, press-and-hold repeat, a dip while
---pressed.
---@param element Node|nil
---@return Node|boolean|nil
function ui.held(element) end
---The element being dragged, or nil — live for the whole drag and for the frame
---the `dropped` hooks run on. There is no separate payload channel: a node
---already carries params, a name and tags, so ask it what it is.
---@return Node|nil
function ui.dragging() end
---The drop target the drag is currently over, or nil.
---@return Node|nil
function ui.dropTarget() end
---Say a relationship once instead of writing an `update` that keeps it true:
---the engine calls `fn` once a frame, after every update, and writes what it
---returns. A string or number goes to `text`; a `color(...)` to a colour field;
---a number or boolean to whichever component actually has that field (so
---`\"value\"` finds the slider). Re-binding the same property replaces it.
---@param node Node
---@param property string
---@param fn fun(): any
function ui.bind(node, property, fn) end
---Drop every binding on a node, or just one property's.
---@param node Node
---@param property string|nil
function ui.unbind(node, property) end
---Build a UI subtree from data and reconcile it with the one already there.
---
---An element is `{ \"kind\", prop = value, ..., children }`, where kind is one of
---box / row / col / text / image / button / field / slider / scroll. Give a
---container `items = {...}` and a function child to get one child per item —
---the function receives `(item, i)` and may return nil to skip. `key = \"id\"`
---is how a row keeps its entity through a re-sort, and `onClicked = function(node) end`
---(any UI hook, `on` + its name) carries behaviour inline.
---
---Call it again when the data changes: only the difference is spawned and
---destroyed, so the rows that stay keep their hover, their scroll, their
---transitions and what was typed into them. A property the table stops
---mentioning goes back to default. Play only; a mistyped property raises.
---@param container Node
---@param tree table
function ui.make(container, tree) end

---The engine's Controls or Accessibility page, built into `container` with
---ui.make and styled by the slots you name (`page`, `row`, `label`, `value`,
---`button`): a style name, or a table of ui.make properties such as `w`. Call
---`panel:update()` every frame while it is open so a rebind is committed;
---`onChanged(key, value)` fires after each change so you can save it. With a nil
---container, place `panel:tree()` in a screen you describe yourself.
---@param container Node|nil
---@param page string controls or accessibility
---@param opts? { styles?: table, onChanged?: fun(key: string, value: any), filter?: string }
---@return table panel
function ui.engineSettings(container, page, opts) end

---A colour: `color(r, g, b [, a])`, `color(gray [, a])`, or `color(other, a)`
---to copy with a new alpha. Channels are 0..1 and alpha defaults to 1, so
---`color(1, 0, 0)` is opaque red. It is a plain `{r, g, b, a}` table (also
---indexable `[1]`..`[4]`), so it prints, saves and compares — and any
---`{1, 0, 0}` your project already had is already a colour.
---
---Assign one whole: `el.fill = color(1, 0.85, 0.35)`. Also `textColor`,
---`borderColor`, `tint`, `groupTint`, `caretColor`, `selectionColor`,
---`placeholderColor`.
---@overload fun(gray: number, a: number|nil): table
---@overload fun(other: table, a: number|nil): table
---@param r number
---@param g number
---@param b number
---@param a number|nil
---@return table
function color(r, g, b, a) end
---`color.hex(\"#ff8800\")` — 6 or 8 hex digits. A 3-digit shorthand is refused
---rather than guessed at.
---@param s string
---@return table
function color.hex(s) end
---Blend two colours per channel; `t` is clamped to 0..1.
---@param a table
---@param b table
---@param t number
---@return table
function color.lerp(a, b, t) end

---Multiplayer (docs/multiplayer.md). Mark nodes with the Networked component,
---declare synced vars with a top-level `replicated = { hp = 100 }` table (read/
---write them as `synced.hp` — the server owns them), handle remote calls with
---`onRpc = {}` + `function onRpc.name(args, sender) end`.
---@class Net
net = {}
---Become the authoritative host. `relay = \"addr\"` hosts through a
---rendezvous relay: you get a LOBBY CODE, friends join with it, nobody
---port-forwards. `port = n` hosts directly on UDP (QUIC) for LAN/self-host.
---Neither: the in-editor loopback harness.
---`listed = { tags = {...}, data = {...} }` also puts a Floptle Cloud session
---in the session directory as soon as it is up (see `net.setListing`).
---@param opts { maxPlayers: integer, port: integer, relay: string, interest: number, interestBudget: integer, inputDelay: integer, listed: { tags: string[], data: table } }|nil
function net.host(opts) end
---Set the rollback input delay in TICKS (clamped to 6), for the NEXT match.
---
---Rollback holds your own input a few ticks so the opponent's has time to
---arrive. Too low and theirs lands after the tick that needed it, on every
---tick, so the driver guesses and re-simulates — correct, and five times the
---work. Omit it and the host derives one from the worst peer's measured RTT
---(2 on a LAN, 5 across a country).
---
---Fixed for a session on purpose: adaptive delay hides a bad connection by
---changing how the game feels while you are playing it. Call this between
---matches — the roster re-announce restarts the driver on a fresh origin.
---@param ticks integer
function net.setInputDelay(ticks) end
---Join a session: `\"relay://relayaddr/CODE\"` = a lobby code through a
---relay (no port-forwarding), `\"quic://host:port\"` = a server directly,
---`\"local://\"` = the in-editor test harness.
---@param addr string
function net.join(addr) end
---Leave / end the session.
function net.leave() end
---This endpoint's role.
---@return \"offline\"|\"server\"|\"client\"
function net.role() end
---@return boolean
function net.isServer() end
---@return boolean
function net.isClient() end
---What the relay last told this HOST about the session, or nil: today, that the
---account is at its player ceiling and joins are being turned away. Nobody
---playing was disconnected. Said once per episode. Worth showing on your own
---lobby screen — the people it concerns are looking at your game, not your
---console.
---@return string|nil
function net.notice() end
---True on a server with nobody sitting at it (`floptle serve`), as opposed to a
---player hosting the game they are in. Both answer `net.isServer()` the same.
---A dedicated server must not take a seat in its own lobby or be waited on to
---press Ready.
---@return boolean
function net.isDedicated() end
---Connected client peer ids (server).
---@return integer[]
function net.peers() end
---Round-trip time in milliseconds.
---@param peer integer|nil
---@return number
function net.ping(peer) end
---How a join attempt is going: \"offline\", \"connecting\", \"joined\" or
---\"refused\". Second return is WHY, on \"refused\" — the relay's own words,
---e.g. \"no lobby QK7RM\".
---
---Wait on this, not on net.role(): joining does not block, so role reads
---\"client\" from the frame you called net.join, whether or not that code
---matched any lobby.
---@return string state
---@return string|nil reason
function net.joinState() end
---The lobby code friends type in to join, on a host that used
---`net.host{ relay = ... }`. Put it on your own lobby screen.
---
---nil until the relay answers (poll it, don't read it once), and nil for good
---on a client or a direct/LAN host — there is no code there, joiners use the
---address.
---@return string|nil
function net.lobbyCode() end
---Put this Floptle Cloud session in the session directory, or change what it
---says; `net.setListing(nil)` takes it out. Host only, on
---`net.host{ relay = \"cloud\" }`. Up to 8 tags (a-z 0-9 _ . : -) and 16 named
---values (text up to 128 bytes, numbers, true/false). A listing over a limit
---raises here. The relay adds the code, the players and the session's
---maxPlayers. Watch `net.listing()` for the outcome.
---@param listing { tags: string[]|nil, data: table|nil }|nil
function net.setListing(listing) end
---Where this session's listing stands: \"none\", \"pending\", \"listed\" or
---\"refused\". Second return is why, when refused.
---@return string state
---@return string|nil reason
function net.listing() end
---Search Floptle Cloud's session directory for this game. Options, all
---optional: `tags`, `match = { name = value }`, `compare = { name = { { \">=\", 8 }, { \"<=\", 16 } } }`,
---`openSlots`, `region`, `dedicated`, `order` (\"random\" | \"players\" | \"newest\"),
---`maxResults` (1-50). An unknown option raises. Each session is
---`{ code, players, max, tags, data, region, dedicated, age, hostPing, ping }`;
---join one with `net.join(\"cloud://\" .. s.code)`. On failure `sessions` is nil
---and `err` says why.
---@param opts { tags: string[], match: table, compare: table, openSlots: integer, region: string, dedicated: boolean, order: string, maxResults: integer }|nil
---@param callback fun(sessions: { code: string, players: integer, max: integer, tags: string[], data: table, region: string, dedicated: boolean, age: integer, hostPing: integer|nil, ping: number|nil }[]|nil, err: string|nil)
function net.findSessions(opts, callback) end
---Send a named remote call. On the server it goes to clients (all, or `to`);
---on a client it goes to the server. Args: scalars + tables (≤4 deep, ≤1KB).
---Handle with `function onRpc.name(args, sender) end`.
---`withInput = true` (client → server) stamps the call with the tick you were
---SEEING when you fired — the server can then judge it with `net.rewind`.
---@param name string
---@param args any|nil
---@param opts { to: integer, withInput: boolean }|nil
function net.rpc(name, args, opts) end
---Send a bulk message: any bytes (a Lua string) up to 16 MB, such as a whole
---player-built level. It arrives whole, reliably, and in order with RPCs.
---Same directions as `net.rpc`. Handle with
---`onData = {}` + `function onData.name(data, sender) end`.
---@param name string
---@param data string
---@param opts { to: integer }|nil
function net.send(name, data, opts) end
---Bulk messages still arriving, bytes so far and in all: a loading bar.
---@return { from: integer, name: string, got: integer, total: integer }[]
function net.receiving() end
---SERVER ONLY, inside an `onRpc` handler for an rpc sent `{withInput = true}`:
---run `fn` against the world as `peer` PERCEIVED it — raycasts see every
---networked body where that player saw it (their interp-delayed view), and
---other scripts' `synced` vars read the values from that same tick. A parry
---that was up on the attacker's screen counts. Restores the present after
---`fn`; returns whatever `fn` returns. Rewind depth is clamped to ~250 ms.
---@param peer integer The rpc's sender.
---@param fn function
---@return any ...
function net.rewind(peer, fn) end
---Listen for session events: \"playerJoined\"|\"playerLeft\" (fn gets the peer id),
---\"connected\", \"disconnected\" (fn gets a reason string).
---@param event string
---@param fn function
function net.on(event, fn) end
---SERVER ONLY: spawn a scene or prefab's first root, AND everything under it,
---as a replicated runtime object. It appears on every client (and late
---joiners). Only the root replicates; its children are local nodes that follow
---it, unless a child carries its own Networked component. Available next tick.
---@param path string Scene or prefab asset, project-relative (e.g. \"scenes/arrow.ron\").
---@param opts { x: number, y: number, z: number, owner: integer }|nil
function net.spawn(path, opts) end
---SERVER ONLY: despawn a replicated runtime object, and the subtree it spawned
---with, everywhere.
---@param node Node
function net.despawn(node) end
---@class VoiceSource
---@field peer integer
---@field live boolean Does this stream exist at all?
local VoiceSource = {}
---Route this speaker through a mixer track — how a voice becomes a monster.
---@param track string
function VoiceSource:setTrack(track) end
---@param volume number
function VoiceSource:setVolume(volume) end
---Follow a node; the voice comes out of it and moves with it.
---@param node Node
function VoiceSource:setPosition(node) end
---@param mode string Spatial | Distance | Flat
function VoiceSource:setMode(mode) end
---@param falloff string Inverse | Linear | Exponential
function VoiceSource:setFalloff(falloff) end
---@param d number
function VoiceSource:setMinDistance(d) end
---@param d number
function VoiceSource:setMaxDistance(d) end
---Put this speaker partly in another mixer track (a reverb bus); 0 removes it.
---@param track string
---@param level number
function VoiceSource:setSend(track, level) end
---Muffle this speaker above that many Hz (through a wall); 0 = off.
---@param hz number
function VoiceSource:setLowpass(hz) end

---Proximity voice chat. A remote player's voice is an ORDINARY spatial sound:
---it is spatialised, attenuated and routed through a mixer track like anything
---else, so effects you already have apply to it.
voice = {}
---Input device names. Empty on a machine with no microphone — a normal state.
---@return string[]
function voice.devices() end
---The input device currently open.
---@return string|nil
function voice.device() end
---Open an input device; nil opens the system default.
---@param name string|nil
function voice.setDevice(name) end
---Open or close the microphone. Push-to-talk is your decision; this is where
---it takes effect.
---@param on boolean
function voice.setTransmit(on) end
---@return boolean
function voice.transmitting() end
---The local microphone level, 0..1 — live whether or not transmit is on, so a
---settings screen can prove the mic works without joining a lobby.
---@return number
function voice.level() end
---Hear your own microphone. Off by default.
---@param on boolean
function voice.sidetone(on) end
---Level this machine's microphone toward a steady speaking level before it
---is sent. On by default.
---@param on boolean
function voice.setAutoGain(on) end
---A fixed gain on this machine's microphone, in dB, before the leveller.
---@param db number
function voice.setInputGain(db) end
---A remote player's voice comes out of `node` and follows it.
---@param peer integer
---@param node Node
---@param opts { mode: string, falloff: string, minDistance: number, maxDistance: number, volume: number, track: string, sends: table<string, number>, lowpass: number }|nil
function voice.attach(peer, node, opts) end
---Stop following a node. The stream keeps running.
---@param peer integer
function voice.detach(peer) end
---A handle shaped like the one `audio.play` returns.
---@param peer integer
---@return VoiceSource
function voice.source(peer) end
---Are that peer's frames arriving? For a HUD indicator.
---@param peer integer
---@return boolean
function voice.speaking(peer) end
---A LOCAL mute — one player's choice not to listen. Never leaves this machine.
---@param peer integer
---@param on boolean|nil
function voice.mute(peer, on) end
---@param peer integer
---@return boolean
function voice.muted(peer) end
---SERVER ONLY: who may hear that speaker; nil for everyone. THIS is where
---proximity voice is enforced — a peer not on the list is never sent the audio.
---@param peer integer
---@param peers integer[]|nil
function voice.setForward(peer, peers) end
---SERVER ONLY: remove a player, telling them why. The reason reaches them
---before the link closes, so their UI can say what happened rather than
---showing a generic drop; `playerLeft` carries it, and on their machine
---`net.on(\"kicked\", fn)` fires with it. Kicking is not banning — without a
---verified id it lasts until they reconnect.
---@param peer integer
---@param reason string|nil
function net.kick(peer, reason) end
---Who a connected peer is: `{ id, name, tier, verified }`. An anonymous peer
---has no `id`, which is a normal state. **Check `verified` before acting on
---`id`**: true means fopull.com proved the account with a join token; false
---means the fields are whatever the client said.
---@param peer integer
---@return { id: string|nil, name: string, tier: string, verified: boolean }
function net.identity(peer) end
---SERVER ONLY: decide whether `peer` may be told about `node` at all, on top
---of the interest radius. `false` withholds it, `true` pins it regardless of
---distance or line of sight, `nil` hands the decision back to the two tests.
---The hidden-role hook: hiding something a client was already sent is a
---setting a modified client turns back off, so this happens on the server.
---Holds whether or not interest management is on.
---@param node Node
---@param peer integer
---@param relevant boolean|nil
function net.setRelevant(node, peer, relevant) end
---SERVER ONLY: hand a replicated node to `peer` after it already exists, or
---pass nil to release it back to the server. What gives a reconnecting player
---their own slot back instead of a fresh one.
---@param node Node
---@param peer integer|nil
function net.setOwner(node, peer) end
---Deterministic RNG for a rollback session: drawn from (match seed, tick, draw
---index), so every peer rolls the same numbers AND a re-simulated tick rolls
---them again. Use this instead of `rng()` in anything a rollback node reads —
---an unseeded roll comes from the clock, and two peers drawing differently is
---a match that quietly forks in two.
---@param a number|nil Omitted → [0,1). One arg → an integer 1..a. Two → a..b.
---@param b number|nil
---@return number
function net.random(a, b) end
---True while the engine is RE-SIMULATING ticks it already ran after a rollback
---correction. For cosmetics the engine can't gate for you (a material poke, a
---UI label). NEVER branch simulation on it: a replayed tick that computes
---something different from the live tick is the definition of a desync.
---@return boolean
function net.replaying() end
---Ticks re-simulated by the most recent rollback correction.
---@return number
function net.rollbackDepth() end
---The deepest rollback this session has had to perform.
---@return number
function net.rollbackMax() end
---Mean ticks re-simulated per correction — the texture of the connection,
---where rollbackMax is only its worst moment.
---@return number
function net.rollbackAverage() end
---0..1 — the fraction of simulated ticks that had to guess a peer's input.
---@return number
function net.mispredictRate() end
---The session's FIXED input delay, in ticks. Never changes mid-match.
---@return number
function net.inputDelay() end
---True while the sim is waiting for input rather than guessing past the depth
---cap — the game runs slightly slow instead of teleporting the opponent. Show
---your own \"connection trouble\" banner off this.
---@return boolean
function net.stalled() end

---Is this node under MY control on this machine? Offline / non-networked →
---true. Server → true unless a remote peer owns it. Client → true only for
---your own predicted node(s). THE way for shared scripts (cameras, HUDs) to
---pick the local player out of many identical avatars:
---`for _, s in ipairs(findScripts(\"third_person\")) do if net.isMine(s.node) then ... end end`
---@param node Node
---@return boolean
function net.isMine(node) end

---Per-script synced variables: declare `replicated = { hp = 100 }` at the top
---level, then read/write `synced.hp`. The SERVER's writes replicate to every
---client; client writes warn (the server will overwrite them).
---@type table<string, any>
synced = {}

---Player input (play mode) — poll the keyboard + mouse to make games interactive.
---@class Input
input = {}
---True while `name` is held. Names: a-z, 0-9, space, enter, shift, ctrl, alt, left/right/up/down, escape, tab.
---@param name string
---@return boolean
function input.key(name) end
---True only on the frame `name` goes down (a key-press edge).
---@param name string
---@return boolean
function input.pressed(name) end
---The CHARACTERS entered this frame, as a string, resolved by the OS keyboard
---layout — with a paste (Ctrl/Cmd-V) folded in.
---
---A different question from `input.pressed`, which is PHYSICAL: `\"q\"` is the key
---where Q sits on a QWERTY board and types `a` on AZERTY. Building a string by
---polling keys gets the alphabet wrong for anyone whose keyboard isn't yours.
---Never contains control characters — Enter and Backspace stay actions. Empty
---while a UI text field has focus, because the field consumed them.
---@return string
function input.typed() end
---The ACTIVE camera's world yaw (radians), captured with the input snapshot.
---THE way to do camera-relative movement in multiplayer: the aim rides the
---input command, so the server and prediction replay use exactly the angle
---the player saw. nil when the scene has no active camera.
---@return number|nil
function input.aimYaw() end
---The active camera's world pitch (radians), captured with the input snapshot.
---@return number|nil
function input.aimPitch() end
---A -1/0/1 axis from a negative/positive key pair, e.g. input.axis(\"a\", \"d\").
---@param neg string
---@param pos string
---@return number
function input.axis(neg, pos) end
---The cursor position in pixels: `local x, y = input.mouse()`.
---@return number, number
function input.mouse() end
---Mouse movement since last frame: `local dx, dy = input.mouse_delta()`.
---@return number, number
function input.mouse_delta() end
---Mouse wheel delta this frame.
---@return number
function input.scroll() end
---True while a mouse button is held (0 left, 1 right, 2 middle).
---@param i integer
---@return boolean
function input.button(i) end
---True only on the frame a mouse button goes down.
---@param i integer
---@return boolean
function input.clicked(i) end
---A testing aid: input as if the player gave it, from the next frame, for
---every script and for the game's UI. `key` is an input.key name, `button` is
---numbered as input.button numbers it, and `action` presses the key or mouse
---button the project bound that action to (with its modifiers), so a bot can
---press `\"Fire\"` without knowing it is the left button. `down = false`
---releases; a press holds until then. In one call the pointer moves first,
---then the wheel, the text, the key, the button and the action.
---  input.simulate{ action = \"Fire\" }  input.simulate{ action = \"Fire\", down = false }
---@param opts { key?: string, button?: integer, action?: string, down?: boolean, mouse?: number[]|Vec2|Vec3, scroll?: number, text?: string }
function input.simulate(opts) end

--- ACTIONS ---------------------------------------------------------------
--- Named actions from Project Settings → Input. Prefer these over the raw
--- polls above: they work on a gamepad, the player can rebind them, and they
--- are what multiplayer replicates (raw polls read NEUTRAL on a Predicted
--- node, because the wire carries actions).

---True while the named action is held — any of its bindings (a key, a mouse
---button, a pad button, a trigger past its threshold).
---@param name string
---@return boolean
function input.action(name) end
---True only on the frame/tick the action goes down.
---@param name string
---@return boolean
function input.justPressed(name) end
---True only on the frame/tick the action goes up.
---@param name string
---@return boolean
function input.justReleased(name) end
---How long the action has been continuously held, in seconds. 0 when up.
---Use it for hold-to-charge without tracking your own timer.
---@param name string
---@return number
function input.heldSecs(name) end
---A named 1D axis in -1..1 (triggers, the wheel, a key pair).
---@param name string
---@return number
function input.axis1(name) end
---A named 2D axis, clamped to the unit disk: `local x, y = input.axis2(\"Move\")`.
---Reads identically whether the player is on WASD or a stick.
---@param name string
---@return number, number
function input.axis2(name) end

--- FIGHTER LAYER (fixedUpdate only) --------------------------------------
--- These read the input HISTORY, which advances once per gameplay tick. Call
--- them from `fixedUpdate`; from `update` they answer about the last tick.

---The current numpad direction from the \"Move\" axis, written from the
---character's point of view (see input.setFacing):
---  7 8 9      up-back    up     up-forward
---  4 5 6  =   back     neutral    forward
---  1 2 3      dn-back   down   dn-forward
---@return integer
function input.dir() end
---How many consecutive ticks a numpad direction has been held — build your own
---charge or leniency rules on top of it.
---@param dir integer
---@return integer
function input.dirHeldTicks(dir) end
---Was the action pressed within the last `ticks` ticks and not yet consumed?
---This is the input buffer: a player who hits Punch two frames before their
---recovery ends still gets the punch. `ticks` defaults to 3.
---@param name string
---@param ticks integer|nil
---@return boolean
function input.buffered(name, ticks) end
---Spend a buffered press so it fires exactly once. Without this a 4-tick
---buffer fires your attack on all four ticks.
---@param name string
---@param ticks integer|nil
---@return boolean
function input.consume(name, ticks) end
---Has the named motion been completed recently? Motions are defined in
---input.ron; the standard set ships seeded: qcf, qcb, dp, rdp, hcf, hcb, dd,
---ff, bb, chargeF, chargeU. `window` overrides the map's tick window.
---@param name string
---@param window integer|nil
---@return boolean
function input.motion(name, window) end
---Which way this player faces: +1 normal, -1 mirrored. Directions are flipped
---before they reach the history, so `motion(\"qcf\")` keeps meaning \"toward the
---opponent\" after a cross-up. The engine has no opinion about who faces where.
---@param facing number
function input.setFacing(facing) end
---@return number
function input.facing() end

--- LOCAL MULTIPLAYER ------------------------------------------------------

---The same input API bound to another local player (1-based). Two characters
---can run the SAME script: pass the slot in as a script param —
---  local me = input.player(params.player)
---  if me.justPressed(\"Punch\") then ... end
---@param n integer
---@return Input
function input.player(n) end

--- CONTEXTS + REBINDING (settings menus) ----------------------------------

---Push a named input layer. A `consume` layer swallows every action it doesn't
---list, so a menu can eat movement without the player controller knowing:
---  input.pushContext(\"menu\", { priority = 100, consume = true, enabled = { \"Pause\" } })
---@param name string
---@param opts table|nil
function input.pushContext(name, opts) end
---Pop a layer by name. Returns whether one was removed.
---@param name string
---@return boolean
function input.popContext(name) end
---Every action name in the map — for drawing a settings screen.
---@return string[]
function input.actions() end
---An action's bindings as printable chips (e.g. \"⌨ Space\", \"🎮 South\").
---@param name string
---@return string[]
function input.bindingsOf(name) end
---Arm press-to-bind for an action. `filter` is \"keyboard\", \"pad\", \"axis\", or
---nil for any button. Escape always cancels rather than binding.
---@param name string
---@param filter string|nil
function input.startRebind(name, filter) end
---The captured binding's chip once something was pressed, \"\" while waiting,
---or nil when nothing is armed.
---@return string|nil
function input.pendingRebind() end
---Apply the captured binding. It replaces the action's bindings on the same
---kind of device; \"add\" keeps them. Returns false if nothing was captured, or
---if nothing changed.
---@param how? string replace or add
---@return boolean
function input.commitRebind(how) end
---Every action's bindings as text, for save.set.
---@return string
function input.saveBindings() end
---Put back bindings input.saveBindings() wrote.
---@param text string
---@return boolean ok
---@return string|nil err
function input.loadBindings(text) end
---Back to input.ron's bindings, for one action or all of them.
---@param action? string
---@return boolean
function input.resetBindings(action) end
function input.cancelRebind() end

---The active game camera's projection — turn a world point into a screen pixel
---(and back). The pixels are in the SAME space `input.mouse()` reports, so you
---can hover/click 3D things you drew: sample a line into points, project each,
---and keep the nearest to the cursor (that's how the map's click-on-orbit works).
---@class Camera
camera = {}
---True once the editor is feeding a live game camera (false in the Scene view).
---@return boolean
function camera.exists() end
---The game viewport size in pixels: `local w, h = camera.screenSize()`.
---@return number, number
function camera.screenSize() end
---The game viewport rect in the SAME space as `input.mouse()`: `x, y, w, h`.
---`screenSize` alone cannot answer \"is the cursor over the game view?\" — in the
---editor the view is a dock panel, so the cursor's x carries whatever is to its
---left.
---@return number, number, number, number
function camera.screenRect() end
---How many screen pixels one world unit covers.
---
---Under an ORTHOGRAPHIC camera the answer is the same everywhere and `distance`
---is ignored — that is what an orthographic projection means, and it is the case
---a flat game is in. Under a perspective one it is measured at `distance`,
---defaulting to the camera's distance from the origin.
---
---The number to size a pixel-art world by. A 2D camera can do the snapping for
---you: `node:setCamera2D{ pixelSnap = camera.pixelsPerUnit() }`.
---@param distance? number
---@return number
function camera.pixelsPerUnit(distance) end
---Project a world point to the game view: `sx, sy, depth, onscreen`. `onscreen`
---is false for points behind the camera or outside the frustum — skip those.
---Uses the camera node as it stands when called (this frame's motion so far),
---so a label placed in `lateUpdate` sits on its object this frame.
---@param x number
---@param y number
---@param z number
---@return number, number, number, boolean
function camera.worldToScreen(x, y, z) end
---A world-space ray from a screen pixel: `ox,oy,oz, dx,dy,dz` (origin on the near
---plane, unit direction into the scene). The inverse of `worldToScreen`.
---@param sx number
---@param sy number
---@return number, number, number, number, number, number
function camera.screenToRay(sx, sy) end
---Play a camera transition on the active 2D camera — what a door calls.
---`style` is \"glide\", \"cut\", \"cover\", \"move\" or \"reveal\". `fn` runs
---when the screen allows: under a full cover for \"cover\", at once for the
---rest. Move the player inside it and the camera follows them over in that
---style. `opts`: `seconds`, `color` ({r, g, b[, a]}, for cover and reveal).
---@param style string
---@param fn? fun()
---@param opts? table
function camera.transition(style, fn, opts) end
---True while the active 2D camera is playing a transition — hold the player
---still while it is.
---@return boolean
function camera.transitioning() end
---Photograph the world through a camera (the active one when `cam` is left out)
---into an encoded PNG or JPEG, answered on a later frame: `fn(bytes, err)`.
---`opts`: `w`, `h` (1–4096), `format` (\"png\"|\"jpeg\"), `quality` (1–100, JPEG),
---`ui` (include the screen UI), `draws` (include draw.line/draw.tri shapes).
---@param cam any a camera node, a camera's name, or nil
---@param opts table
---@param fn fun(bytes: string?, err: string?)
function camera.capture(cam, opts, fn) end
---`camera.capture` answered as a texture name (`\"img:<n>\"`) instead of bytes.
---@param cam any a camera node, a camera's name, or nil
---@param opts table
---@param fn fun(tex: string?, err: string?)
function camera.captureTexture(cam, opts, fn) end

---Bytes made small, and bytes carried as text.
data = {}
---Compress a string. `opts`: `level` (0–9), `format` (\"zlib\"|\"raw\"|\"gzip\").
---@param bytes string
---@param opts? table
---@return string
function data.deflate(bytes, opts) end
---Undo `data.deflate`: the bytes, or nil and why. `opts`: `format`, `maxSize`.
---@param bytes string
---@param opts? table
---@return string?, string?
function data.inflate(bytes, opts) end
---Bytes as base64 text. `opts.url` picks the URL-safe alphabet.
---@param bytes string
---@param opts? table
---@return string
function data.base64Encode(bytes, opts) end
---Base64 text back to bytes, or nil and why.
---@param text string
---@return string?, string?
function data.base64Decode(text) end

---Cast a ray against the world's colliders (terrain + meshes + primitives)
---AND every physics body (players, crates). Returns a hit table
---{x,y,z, nx,ny,nz, distance, node} or nil — `node` is the hit body's node
---handle (nil for static geometry), so `hit.node:getscript(\"combat\")` works.
---Your OWN node's body is excluded (a ray from your center never hits you);
---pass another node as `ignore` to skip its body too (e.g. an orbit camera
---ignoring the character it follows). The last arg can instead be an OPTIONS
---table: `raycast(x,y,z, dx,dy,dz, max, { ignore = target, layers = {\"Ground\"} })`
---— `layers` (a name or an array of names, Project Settings → Layers) filters
---BOTH static geometry and bodies; a misspelled layer name is an error.
---@param ox number
---@param oy number
---@param oz number
---@param dx number
---@param dy number
---@param dz number
---@param max number
---@param ignore Node|{ ignore: Node|nil, layers: string|string[]|nil }|nil A node whose body the ray passes through, or an options table.
---@return { x: number, y: number, z: number, nx: number, ny: number, nz: number, distance: number, node: Node|nil }|nil
function raycast(ox, oy, oz, dx, dy, dz, max, ignore) end

---Many rays in one call. One origin and one dir per ray (vec3s, or flat
---{x1,y1,z1, ...} arrays); `maxes` is one distance or one per ray; `opts` as
---raycast's. One entry per ray, in order: a hit table, or false for a miss.
---@param origins vec3[]|number[]
---@param dirs vec3[]|number[]
---@param maxes number|number[]
---@param opts? {ignore?: table, layers?: string|string[]}
---@return (table|false)[]
function raycastMany(origins, dirs, maxes, opts) end

---The first node in the scene with that name, or nil.
---@param name string
---@return Node|nil
function find(name) end
---Every node with that name.
---@param name string
---@return Node[]
function findAll(name) end
---A script handle for the first node anywhere running script `kind` (the
---manager pattern), or nil: call its functions, read its state, `.node` is
---its node and `.params` its tunables.
---@param kind string
---@return table|nil
function findScript(kind) end
---Alias of findScript(kind).
---@param kind string
---@return table|nil
function findScriptInScene(kind) end

---EVERY node carrying script `kind`, as script handles in scene order — for
---picking among several instances (a camera finding the one third_person
---that is `net.isMine`, out of many player avatars).
---@param kind string
---@return table[]
function findScripts(kind) end

---The player's accessibility settings. A game's options menu
---drives these; the engine honours the parts it owns (UI text sizes reflow, the
---colour filter is a post stage, UI transitions snap). Persist them with `save.*`.
---@class Access
---@field textScale fun(): number The UI text multiplier (1.0 = normal).
---@field setTextScale fun(scale: number) Set the UI text multiplier, 0.5–3.0. Applied BEFORE layout, so text scaling reflows rather than clipping. Out of range raises.
---@field colorFilter fun(): string The active colour-vision filter: \"none\" / \"protanopia\" / \"deuteranopia\" / \"tritanopia\".
---@field setColorFilter fun(name: string, strength?: number) Correct the picture for a colour vision deficiency (a post-chain stage, so it applies to everything the player sees). An unrecognised name raises.
---@field colorFilterStrength fun(): number How strongly the filter applies, 0–1.
---@field filters fun(): { name: string, label: string }[] Every filter in menu order, for a settings dropdown.
---@field reducedMotion fun(): boolean The player asked for less movement — read this for YOUR camera shake and screen effects.
---@field setReducedMotion fun(on: boolean) Ask for less movement. The engine snaps its own UI transitions.
---@field captions fun(): boolean Is the player showing captions?
---@field setCaptions fun(on: boolean) Turn captions on.
access = {}

---Say a caption line, if the player asked for captions — drawn by the engine
---bottom-centre at the player's text scale. A no-op returning false while
---`access.captions()` is off, so you write this beside the sound with no `if`.
---@param text string
---@param seconds? number How long it stays up; without one, the length of the line decides.
---@return boolean shown
function caption(text, seconds) end

---EVERY node carrying tag `tag` (Inspector \"tags\" chips / node:addTag), as
---node handles in scene order — an empty table when none.
---`findTagged(\"enemy\")[1]` grabs the first.
---@param tag string
---@return Node[]
function findTagged(tag) end

---A 3-component vector value with real operators: `a + b`, `a - b`, `v * 2`,
---`v / 2`, `-v`, `a == b`. Anything that ACCEPTS a vector also accepts a plain
---{x=, y=, z=} table or a node handle.
---@class Vec3
---@field x number
---@field y number
---@field z number
---@field length fun(self: Vec3): number
---@field magnitude fun(self: Vec3): number The same call as length, under the name most engines use.
---@field lengthSquared fun(self: Vec3): number
---@field normalized fun(self: Vec3): Vec3 Unit-length copy (zero stays zero).
---@field dot fun(self: Vec3, other: Vec3): number
---@field cross fun(self: Vec3, other: Vec3): Vec3
---@field lerp fun(self: Vec3, other: Vec3, t: number): Vec3
---@field distance fun(self: Vec3, other: Vec3): number

---One material slot of a model, as `node:materials()` reports it.
---@class ModelSlot
---@field object string The sub-object this part belongs to — the key that addresses this part and no other. Import renames repeats, so a model with two `Torso` nodes has a `Torso#2`.
---@field material string The glTF material name — the key that addresses every part wearing it (a character's `Clothing` is usually its torso and both arms).
---@field textured boolean Did the model arrive with a texture on this material?
---@field overridden boolean Has this node already given the part its own material?

---A material you can read and assign, from `node:material(...)`.
---
---Every field of the Material component: `texture` and the surface maps by path
---(`\"\"` clears one), `color`/`emissive`/`specular`/`rim` as colours, and the
---numbers — `alpha`, `roughness`, `metallic`, `emissiveStrength`, `unlit`,
---`fog`, `cell`, and the rest. Writes land after the frame; reads answer with
---what you last wrote.
---@class MaterialHandle
---@field texture string The base-colour image, project-relative. `\"\"` clears it.
---@field normalMap string
---@field roughnessMap string
---@field metallicMap string
---@field occlusionMap string
---@field emissiveMap string Where it glows and in what colour (× emissive). `\"\"` clears it.
---@field shader string The `.flsl` surface shader it draws with, project-relative. `\"\"` when it has none, or to clear it.
---@field color Color The tint, multiplied into the texture.
---@field emissive Color Light this surface gives off (scaled by emissiveStrength).
---@field specular Color
---@field rim Color
---@field alpha number Opacity, 0..1.
---@field roughness number
---@field metallic number
---@field emissiveStrength number
---@field unlit boolean Draw at full brightness, ignoring the scene's lights.
---@field fog boolean Does the scene's fog reach this surface?
---@field cell number Which cell of the spritesheet draws.
---@field setShaderParam fun(self: MaterialHandle, name: string, x: number|table, y?: number, z?: number, w?: number) Drive a `.flsl` uniform on THIS material — one part's, when the handle came from `node:material(\"Head#2\")`; a list fills a uniform array. Lands only on an override that wears a shader; never creates one.
---@field setShaderTexture fun(self: MaterialHandle, slot: string, ref: string) Point one of this material's shader texture slots at an image, an `rt:` target, or `\"\"` to clear it.
---@field shaderParam fun(self: MaterialHandle, name: string): number|nil, number|nil, number|nil, number|nil Read a uniform back — this frame's write, else what the material carries; nil for a knob nothing has set.
---@field shaderTexture fun(self: MaterialHandle, slot: string): string|nil Which image a slot points at; `\"\"` once cleared, nil if nothing named it.

---One sprite node's drawing numbers, as `node:sprite()` hands them over.
---
---Assigning a field takes effect this frame and reads back straight away, so
---`sp.flipX = mx > 0` and `if sp.flipX then` in the same update agree.
---@class SpriteHandle
---@field flipX boolean Mirrored left-to-right — the face-the-way-you-are-walking flag.
---@field flipY boolean Mirrored top-to-bottom.
---@field cell integer Which cell of the Material's spritesheet draws, 0-based.
---@field ppu number Pixels per unit, measured against ONE CELL of the sheet. 0 falls back to `size`, a world edge length.
---@field size number World edge length, used when ppu is 0.
---@field pivotX number The origin across the sprite, 0..1 (0.5 = centred).
---@field pivotY number The origin up the sprite. 0 puts it at the feet, which is what a Y-sorted character wants.

---A 2-component vector (UI/screen math) — same operators as Vec3.
---@class Vec2
---@field x number
---@field y number
---@field length fun(self: Vec2): number
---@field magnitude fun(self: Vec2): number The same call as length, under the name most engines use.
---@field lengthSquared fun(self: Vec2): number
---@field normalized fun(self: Vec2): Vec2
---@field dot fun(self: Vec2, other: Vec2): number
---@field lerp fun(self: Vec2, other: Vec2, t: number): Vec2
---@field distance fun(self: Vec2, other: Vec2): number

---Make a vec3: `vec3()` = zero, `vec3(s)` = splat, `vec3(x, y, z)`, or
---`vec3(other)` = copy (also from a {x=,y=,z=} table or node).
---@param x number|Vec3|Node|nil
---@param y number|nil
---@param z number|nil
---@return Vec3
function vec3(x, y, z) end

---Make a vec2: `vec2()` = zero, `vec2(s)` = splat, `vec2(x, y)`.
---@param x number|Vec2|nil
---@param y number|nil
---@return Vec2
function vec2(x, y) end

---Distance between two points: vectors, {x=,y=,z=} tables, or NODE handles —
---`distance(node, target)` just works. Also `distance(x1,y1,z1, x2,y2,z2)`.
---@param a Vec3|Vec2|Node|number
---@param b Vec3|Vec2|Node|number|nil
---@return number
function distance(a, b, ...) end

---The contact info passed to collision/trigger hooks: world point + normal.
---@class Hit
---@field x number Contact point X (world).
---@field y number Contact point Y (world).
---@field z number Contact point Z (world).
---@field nx number Contact normal X (unit, out of the hit surface).
---@field ny number Contact normal Y.
---@field nz number Contact normal Z.

---Fires the tick two nodes START touching (this node's body vs a solid
---collider, or vs another body). `other` is the other node's handle.
---@param node Node
---@param other Node
---@param hit Hit
function onCollisionEnter(node, other, hit) end

---Fires every tick while the touch lasts (resting on the ground reports its
---floor node every tick — gate on `other:hasTag(...)` etc.).
---@param node Node
---@param other Node
---@param hit Hit
function onCollisionStay(node, other, hit) end

---Fires the tick the pair separates (hit = the last known contact).
---@param node Node
---@param other Node
---@param hit Hit
function onCollisionExit(node, other, hit) end

---Fires the tick a body ENTERS a trigger (a Collider with the \"trigger\"
---switch on: no blocking, events only — portals, pickup zones, checkpoints).
---@param node Node
---@param other Node
---@param hit Hit
function onTriggerEnter(node, other, hit) end

---Fires every tick a body stays inside the trigger.
---@param node Node
---@param other Node
---@param hit Hit
function onTriggerStay(node, other, hit) end

---Fires the tick a body LEAVES the trigger.
---@param node Node
---@param other Node
---@param hit Hit
function onTriggerExit(node, other, hit) end

---Runs once when this script's node goes: destroy(), a layer unloading, a
---scene switch. The node is still there: tidy up what you made elsewhere.
---@param node Node
function onDestroy(node) end

---Immediate-mode debug drawing (play mode): shapes show for ONE frame in the
---viewport, Scene AND Game views. Call every frame you want a shape visible.
---Colors are optional 0-1 floats (default green).
---@class Gizmo
gizmo = {}
---A world-space debug line.
---@param x1 number
---@param y1 number
---@param z1 number
---@param x2 number
---@param y2 number
---@param z2 number
---@param r? number
---@param g? number
---@param b? number
function gizmo.line(x1, y1, z1, x2, y2, z2, r, g, b) end
---A debug ray: origin + direction. With len the direction is normalized and
---the ray is that long (mirrors raycast) — great for visualizing ground checks.
---@param ox number
---@param oy number
---@param oz number
---@param dx number
---@param dy number
---@param dz number
---@param len? number
---@param r? number
---@param g? number
---@param b? number
function gizmo.ray(ox, oy, oz, dx, dy, dz, len, r, g, b) end
---A wire debug sphere (three rings): trigger zones, blast radii, ranges.
---@param x number
---@param y number
---@param z number
---@param radius? number
---@param r? number
---@param g? number
---@param b? number
function gizmo.sphere(x, y, z, radius, r, g, b) end
---A small 3-axis cross marking a spot: hit points, waypoints, spawns.
---@param x number
---@param y number
---@param z number
---@param size? number
---@param r? number
---@param g? number
---@param b? number
function gizmo.point(x, y, z, size, r, g, b) end

---Scene management: the running scene and transitions between scenes.
---In multiplayer only the SERVER may switch — every client follows
---automatically (a joined client's `scene.load` is refused; send the server
---an RPC and let its script decide).
---@class Scene
scene = {}
---Queue a transition to another scene, performed at the next frame boundary:
---the world swaps to the new scene, physics/animators/particles/audio rebuild
---against it, and every script's `start` re-fires — exactly like the scene
---booting fresh. Accepts a name (\"arena\"), a scenes-relative path
---(\"arenas/desert\"), or a project-relative path (\"scenes/arena.ron\").
---
---With `{ additive = true }` the scene is LAYERED on top of the running one
---instead of replacing it: nothing is torn down, no script restarts, and the
---new nodes join the live physics sim. An additive scene brings nodes only —
---no second lighting, skybox or post-processing node.
---@param name string
---@param opts? { additive?: boolean }
function scene.load(name, opts) end
---Remove an additively-loaded scene (and anything parented under it). The
---base scene — the one you opened — is never a candidate.
---@param name string
function scene.unload(name) end
---Be told when a scene has finished loading — AFTER the world is whole, which
---is when a loading screen's job is done. The callback receives the scene's
---name and whether it arrived additively.
---
---The subscription dies with the script that made it, so a node covering a
---full swap must set `node.persistent = true` to be around for the answer.
---@param fn fun(name: string, additive: boolean)
function scene.onLoaded(fn) end
---The running scene's name (its file stem, e.g. \"first\").
---@return string
function scene.current() end
---Every scene in the project, as names `scene.load` accepts (sorted;
---subfolders kept, e.g. \"arenas/desert\").
---@return string[]
function scene.list() end

---Thousands of props from a seed, GPU-instanced and never scene nodes. Your
---generator keeps deciding WHAT grows where; the engine places and draws it.
---@class Scatter
scatter = {}
---Declare a scatter source; returns its id. `asset` (a mesh path) or a `lod`
---list is required; everything else defaults. An option this doesn't list is an
---ERROR, not a shrug — scattered props have no collision, and the `collide`
---option that suggested otherwise was never read by anything.
---
---Give `center` + `radius` for a planet's surface, or `center` + `halfX`/`halfZ`
---for a flat region.
---
---`asset` is a mesh file **or** a `.prefab.ron`. A prefab is baked ONCE into one
---instanced draw per Mesh node it contains, each at its authored place within
---the prop — so a plant your own generator assembled (a trunk and three fronds)
---can be scattered without a scene node per frond. Nodes that are not Meshes are
---skipped; a prototype that yields nothing says so in the Console.
---
---`density` gives a world biomes: a function(x, y, z) returning 0..1, sampled
---ONCE when the source is declared into a `densityRows` grid. It is not called
---per instance and never while chunks build — placement has to stay a pure
---function of the seed, or walking away and back would regrow a different
---world. Density 0 generates no instance at all.
---@param opts { tint?: number[], emissive?: number[], emissiveStrength?: number, bend?: number, asset?: string, lod?: { asset: string, distance: number }[], seed?: number, center?: Vec3, radius?: number, halfX?: number, halfZ?: number, perChunk?: number, chunk?: number, align?: string, scaleMin?: number, scaleMax?: number, range?: number, fade?: number, density?: fun(x: number, y: number, z: number): number | number[], densityRows?: number, settleOn?: string }
---@return integer
function scatter.create(opts) end
---Instances within `radius` of a point, nearest first. What a harvest verb aims
---with — a proximity query, not a ray.
---@param id integer
---@param point Vec3
---@param radius? number
---@return { id: number, distance: number, pos: Vec3, scale: number, param: number, up: Vec3, yaw: number }[]
function scatter.near(id, point, radius) end
---One instance by the id `near` answered with: where it stands now (on the
---ground it settled on), and how. nil once it is removed, or for an id this
---source has never answered with and that no camera has been near.
---@param id integer
---@param instanceId number
---@return { id: number, pos: Vec3, up: Vec3, yaw: number, scale: number, param: number, settled: boolean }?
function scatter.instance(id, instanceId) end
---Draw one instance in a look of its own over its source's: `tint` multiplies
---its colour, `emissive` and `rim` (with strengths, 1 when only the colour is
---named) make it glow. nil clears it. Cheap to change every frame.
---@param id integer
---@param instanceId number
---@param look? { tint?: number[], emissive?: number[], emissiveStrength?: number, rim?: number[], rimStrength?: number }
---@return boolean
function scatter.setTint(id, instanceId, look) end
---Clear every instance's own look on a source; returns how many there were.
---@param id integer
---@return integer
function scatter.clearTints(id) end
---Remove one instance, permanently. By ID, so it survives the chunk streaming
---out and back in.
---@param id integer
---@param instanceId integer
---@return boolean
function scatter.remove(id, instanceId) end
---Put one instance back, or all of them — what regrowth is made of.
---@param id integer
---@param instanceId? integer
---@return integer restored
function scatter.restore(id, instanceId) end
---Drop instances onto the ground again where they stand, keeping their ids:
---one by id, or every one within `radius` of `point`. For ground that changed
---under them (a crate carried off), without remove and restore.
---@param id integer
---@param instanceOrPoint number|Vec3
---@param radius? number
---@return boolean queued
function scatter.resettle(id, instanceOrPoint, radius) end
---The instance ids this source has lost. Save THIS (a handful of numbers), not
---every prop you ever saw.
---@param id integer
---@return integer[]
function scatter.removed(id) end
---Drop a whole source.
---@param id integer
---@return boolean
function scatter.destroy(id) end
---This script's points that bend props away: each prop within `radius` of a
---point, across the ground, leans away from it. Replaces this script's last
---list; `{}` clears it. Up to 32 points.
---@param points { pos: Vec3, radius?: number, strength?: number }[]
function scatter.setInteractors(points) end

---Wind: one field that particles and props are moved by. Declared by the game,
---read back with `weather.windAt`. A wind blows in the frame of the body it
---rides; one with a `radius` is a local cell that adds to the winds under it.
---@class Weather
weather = {}
---Declare a wind; returns its id. `velocity` in metres a second; `gust` swings
---the speed by that fraction every `gustPeriod` seconds, travelling downwind;
---`turbulence` adds eddies `scale` metres across. `parent` names the node it
---blows in the frame of; `center` + `radius` makes a local cell.
---@param opts { velocity?: Vec3, gust?: number, gustPeriod?: number, turbulence?: number, scale?: number, parent?: string, center?: Vec3, radius?: number, seed?: number }
---@return integer
function weather.addWind(opts) end
---Change the options it names and keep the rest. False when there is no such wind.
---@param id integer
---@param opts { velocity?: Vec3, gust?: number, gustPeriod?: number, turbulence?: number, scale?: number, parent?: string, center?: Vec3, radius?: number, seed?: number }
---@return boolean
function weather.setWind(id, opts) end
---The wind stops. True if there was one.
---@param id integer
---@return boolean
function weather.removeWind(id) end
---The wind at a point, in world space: every wind there added up.
---@param point Vec3
---@return Vec3
function weather.windAt(point) end
---How finely every cloud layer is marched: `scale` the share of the view's
---size (0.125..1, default 0.5), `steps` along each ray (4..512, default 64).
---@param opts {scale?: number, steps?: integer}
function weather.setCloudQuality(opts) end
---What the cloud layers are marched at now.
---@return {scale: number, steps: integer}
function weather.cloudQuality() end
---Where a planet-frame direction falls on a sphere cloud layer's cube3x2
---weather map: face 0..5 (+X -X +Y -Y +Z -Z), u and v -1..1 across it.
---@param dir Vec3
---@return integer face
---@return number u
---@return number v
function weather.cubeFace(dir) end

---The planet-frame unit direction a point on a cube3x2 weather map stands for.
---@param face integer
---@param u number
---@param v number
---@return Vec3
function weather.cubeDir(face, u, v) end

---A lightning bolt's strands to draw, the main channel from `from` to `to`
---first; forks name it as `parent`. The same seed is the same bolt everywhere.
---@param from Vec3
---@param to Vec3
---@param opts? { seed?: number, branches?: number, jag?: number }
---@return { points: number[], width: number, parent?: integer }[]
function weather.bolt(from, to, opts) end

---The scene's bodies of water. The engine floats things and drags them; what
---being WET means — swimming, drowning, a flooded engine, a gauge going red —
---is the game's, and all of it comes from one number: the depth.
---@class Water
water = {}
---Metres below the nearest water surface; 0 in air. Takes (x, y, z), a vec3,
---or a node. The same rule the solver uses, so a swim state can never disagree
---with the physics floating you.
---@param x number|Vec3|Node
---@param y? number
---@param z? number
---@return number
function water.depthAt(x, y, z) end
---nil in air, else `{depth, density, frozen, node, up, flow, normal, wave,
---volume}` — `up` being the direction OUT of the water (radial on a sea; NOT
---−gravity in a tilted tank) and `flow` its current. `node` is the Water Volume
---node; water a script declared has `volume`, its id, instead. On water with a
---swell, `depth` is under the moving surface at `simTime`, `normal` is that
---surface's own normal over the point (`up` on still water), `wave` how far it
---stands above its still level, and `flow` includes the water's motion as the
---waves pass.
---@param x number|Vec3|Node
---@param y? number
---@param z? number
---@return { depth: number, density: number, frozen: boolean, node?: Node, up: Vec3, flow: Vec3, normal: Vec3, wave: number, volume?: integer }|nil
function water.at(x, y, z) end
---The yes/no, when that is all you wanted.
---@param x number|Vec3|Node
---@param y? number
---@param z? number
---@return boolean
function water.isUnderwater(x, y, z) end
---Freeze or thaw a water volume. Frozen water applies no buoyancy, no drag and
---no underwater look — pair it with a Collidable surface and a sea becomes
---walkable ground.
---@param node Node
---@param frozen boolean
function water.setFrozen(node, frozen) end
---Every water volume in the scene, as nodes.
---@return Node[]
function water.volumes() end
---The water's velocity at a point, m/s in world space: a river's current, zero
---in still water and in air. The same current the physics carries bodies in.
---@param x number|Vec3|Node
---@param y? number
---@param z? number
---@return Vec3
function water.flowAt(x, y, z) end
---Declare water no node carries, in the frame of the node it lies on: a lake
---fitted to its basin on a round world (`shape = \"lake\"`, `center` a point on
---its surface and `reach` how far its farthest shore is, as
---`terrain.planetLakes` gives them), or a grid of surface heights
---(`shape = \"heightfield\"`, `origin`, `cell`, `columns`, `rows`, `levels`, one
---per point with `false` for dry ground, and an optional `flow` of x, z per
---point), or water the engine moves (`shape = \"sim\"`: the same grid keys and
---`level`, the height it is filled to over the ground found under it; it then
---flows, drains into holes dug beside it and settles; `springs`, `roughness`
---and `holdEdges` make it a river; with `center` instead of `origin` it lies on
---a round world, each point's up its own radial, `level` a radius or `false`
---to start dry, ground read from the terrain's field, `size` metres across,
---stored in tiles only where water is), or a river (`shape = \"ribbon\"`:
---`points`, a list of `{ pos, halfWidth, depth, current }` down the channel on
---the water's surface; between them the centreline is a smooth curve and the
---height, width, depth and current are eased from one point's to the next;
---`halfWidth`, `depth` and a number `current` on the volume are what a point
---that gives none takes; `current` runs along the channel, m/s; `bed = \"u\"`,
---the default, shallows to the banks and `\"flat\"` does not;
---`curve = \"straight\"` joins the points with straight lines; it lies flat
---in its parent's frame, or round its parent when that is a celestial body,
---and `flat = true` or `false` says which). It floats things, slows
---them and carries them on its `current`, and
---`water.at` answers for it. `depth` is how far below the surface its bed lies,
---so a cave under a lake is dry. From inside it looks like a Water Volume node
---(`tint`, `visibility` to change that, `underwater = false` for none). Returns
---an id. `waves` gives it a swell, as `water.setSwell` does (a ribbon carries
---none).
---@param opts { waves?: { amplitude?: number, wavelength?: number, direction?: number[]|Vec3, steepness?: number, speed?: number, phase?: number }[], shape?: \"lake\"|\"heightfield\"|\"sim\"|\"ribbon\", points?: { pos: Vec3, halfWidth?: number, depth?: number, current?: number }[], halfWidth?: number, bed?: \"u\"|\"flat\", curve?: \"smooth\"|\"straight\", level?: number|false, size?: number, depths?: number[], held?: { pos?: Vec3, cell?: integer[], level?: number, group?: integer }[], solver?: \"swe\"|\"pipes\", budget?: number, flat?: boolean, state?: { columns: integer, rows: integer, cells: number[] }, minDepth?: number, soak?: number, soakBelow?: number, stillDepth?: number, fillTime?: number, parent?: string, center?: Vec3, radius?: number, reach?: number, origin?: Vec3, cell?: number, columns?: integer, rows?: integer, levels?: (number|boolean)[], flow?: number[], density?: number, drag?: number, angularDrag?: number, current?: Vec3|number, depth?: number, tint?: number[], visibility?: number, underwater?: boolean, roughness?: number, springs?: { pos: Vec3, rate: number }[], holdEdges?: boolean }
---@return integer
function water.addVolume(opts) end
---Every place simulated water pours off a drop of more than 1.5 m, in the
---world: where to put a waterfall. All volumes, or only `id`'s.
---@param id? integer
---@return { pos: Vec3, dir: Vec3, width: number, discharge: number, drop: number, volume: integer }[]
function water.falls(id) end
---The surface of water `water.addVolume` declared, as the arrays `mesh.build`
---takes, in the parent's frame: `mesh.build(water.surface(id))` on a node at the
---parent's origin draws exactly the surface `water.at` answers for. A lake is a
---grid of `cells` across (default 48) laid on its sphere, kept to its basin:
---what its centre reaches without crossing the ground, out to a ring under the
---shore. `uvs` are metres across the surface. nil for no such water.
---`colors = true` adds per-vertex colours for a water shader's `vertexColor`:
---r = depth over the bed (m / 16), g and b = flow along x and z (m/s / 4,
---about 0.5), a = foam. `fixed = true` keeps every grid point as a vertex and
---marks the answer `dynamic`, so it goes to `mesh.build` once and then to
---`mesh.update`. `buffers = true` returns buffers instead of lists.
---A ribbon is a strip down its channel, `cells` (4) columns from bank to
---bank, always the same vertices; its `uvs` are metres down the channel (u)
---and across it from the middle (v).
---@param id integer
---A sim laid with a `center` is its wet points only; `tile` (a key from
---`water.tiles`) is one tile of it.
---@param opts? { cells?: integer, colors?: boolean, fixed?: boolean, buffers?: boolean, tile?: integer }
---@return { positions: number[]|buffer, normals: number[]|buffer, uvs: number[]|buffer, indices: integer[]|buffer, colors?: number[]|buffer, dynamic?: boolean, indexCapacity?: integer }|nil
function water.surface(id, opts) end
---Has this water's surface changed since `water.surface(id)` was last called?
---True before the first call; false over water that stands still.
---@param id integer
---@return boolean
function water.surfaceChanged(id) end
---Hold points of a sim laid with a `center` at `level` (a radius on a round
---world): the sea at a coast, a lake at its live level. What they give or take
---is counted in `group` (1 by default) for `water.exchanged`. `cells` is a list
---of points in the parent's frame, or `{i, j}` columns and rows from the
---patch's corner counted from 0, or one point.
---@param id integer
---@param cells Vec3|Vec3[]|integer[][]
---@param level number
---@param group? integer
---@return boolean
function water.hold(id, cells, level, group) end
---Let held points of a sim go: the water there flows again.
---@param id integer
---@param cells Vec3|Vec3[]|integer[][]
---@return boolean
function water.release(id, cells) end
---What each group of held points gave the water since the last ask, m³
---(negative: what it took), apart from what `water.filled` counts.
---@param id integer
---@return table<integer, number>
function water.exchanged(id) end
---What each group of held points gave to fill the ground under newly held
---points since the last ask, m³: counted from when a free point is first held
---until its fill ends (its basin stands at its level, `fillTime`, or
---`water.endFill`), and kept out of `water.exchanged`.
---@param id integer
---@return table<integer, number>
function water.filled(id) end
---End the fill of a group's held points (every group's when none is given)
---now: from here on what they give reads in `water.exchanged`.
---@param id integer
---@param group? integer
---@return boolean
function water.endFill(id, group) end
---What a simulated volume's step cost last frame (`ms`) and what it holds;
---`awakeBy` counts its awake tiles by why. nil before its first step.
---@param id integer
---@return { ms: number, tiles: integer, awakeTiles: integer, awakePoints: integer, solved: integer, wetPoints: integer, volume: number, filling: integer, awakeBy: { surface: integer, flow: integer, soak: integer, spring: integer, woken: integer, settling: integer } }|nil
function water.stats(id) end
---The tiles of a sim laid with a `center` that hold water, 32 × 32 points
---each; a tile's `serial` moves only when its surface has moved by more than
---`stillDepth`.
---@param id integer
---@return { key: integer, serial: integer, i: integer, j: integer }[]|nil
function water.tiles(id) end
---Every wet point of a sim laid with a `center`, for a save:
---`water.addVolume{ ..., state = s }` starts the same sim from it.
---@param id integer
---@return { columns: integer, rows: integer, cells: number[] }|nil
function water.state(id) end
---Add `m3` cubic metres of water to a sim laid with a `center` at a point (or
---an `{i, j}` point), or take it if negative: seepage, rain, a pump.
---@param id integer
---@param at Vec3|integer[]
---@param m3 number
---@return boolean
function water.addWater(id, at, m3) end
---A spring at a point of a sim laid with a `center`, giving `rate` m³/s; 0 takes
---it away.
---@param id integer
---@param at Vec3|integer[]
---@param rate number
---@return boolean
function water.setSpring(id, at, rate) end
---Everything that entered or left water since the last call, oldest first (the
---last 64 kept). Each body or assembly part counts once per crossing; slower
---than 0.5 m/s is bobbing and is not reported. `speed` is + going in.
---@return { node: Node, volume?: integer, water?: Node, pos: Vec3, normal: Vec3, speed: number, mass: number, area: number, displaced: number, entering: boolean }[]
function water.splashes() end
---What something entering this water fast meets: an impulse `k·ρ·v²·area·dt`
---against its motion while it goes under, never more than stops it. `volume`
---is an addVolume id or a Water Volume node; 0 (the default) is none.
---@param volume integer|Node
---@param k number
function water.setSlam(volume, k) end
---Seconds since `node` was last in water: 0 while it is, nil if it never was.
---@param node Node
---@return number|nil
function water.wet(node) end
---The swell on a body of water: Gerstner waves, replacing any it had (nil or
---`{}` for a still surface). `water` is a Water Volume node or an addVolume
---id. Each wave is `{ amplitude, wavelength, direction, steepness, speed,
---phase }`: metres to the crest, metres crest to crest, `{x, z}` along the
---water (or a vec3), 0 (a sine) to 1 (a true deep-water wave), m/s (omit for
---deep-water speed) and radians. At most 16. Bodies float on the moving
---surface, `water.at` and splashes answer at it, and a shader on the surface
---reads the same waves with `waterSwell(objectPos)`. The waves run on
---`simTime`. true if there was such water.
---@param water integer|Node
---@param waves? { amplitude?: number, wavelength?: number, direction?: number[]|Vec3, steepness?: number, speed?: number, phase?: number }[]
---@return boolean
function water.setSwell(water, waves) end
---The waves on a body of water as `water.setSwell` takes them, each with the
---`speed` it travels at; nil for a still surface.
---@param water integer|Node
---@return { amplitude: number, wavelength: number, direction: number[], steepness: number, speed: number, phase: number }[]|nil
function water.swell(water) end
---Where the swell has moved the point of the still surface under `pos`, and
---the surface's normal there, both in the world: what a shader's
---`waterSwell` gives the vertex at that point. nil, nil without a swell.
---@param water integer|Node
---@param pos Vec3
---@return Vec3|nil offset
---@return Vec3|nil normal
function water.swellAt(water, pos) end
---Name the water whose swell a shader on `node` reads (`waterSwell`). Without
---it a node reads the Water Volume it is or is under, or the declared water on
---its parent whose surface it is nearest; nil for `water` goes back to that.
---@param node Node
---@param water? integer|Node
function water.bindSwell(node, water) end
---Move the surface of water `water.addVolume` declared, in place: its id,
---look, density, drag, current and depth stay, and the physics floats things on
---the new level from the next tick. A lake's `level` is its surface's radius
---from its parent's centre; a heightfield's wet points all go to `level`; a
---sim's held points go to `level`; a ribbon's every point rises or falls by
---what brings its first point's height to `level`. Cheap enough to call every frame. true if
---there was such water.
---@param id integer
---@param level number
---@return boolean
function water.setLevel(id, level) end
---A heightfield's surface heights, one per point as `water.addVolume` took
---them (`false` for dry ground), the same count. true if there was such water.
---@param id integer
---@param levels (number|boolean)[]
---@return boolean
function water.setLevels(id, levels) end
---The level of water `water.addVolume` declared: a lake's radius, the mean of
---a heightfield's wet points, a sim's mean surface where it is wet, a
---ribbon's first point's height. nil when
---there is none, or none of it is wet.
---@param id integer
---@return number|nil
function water.levelOf(id) end
---Take away water `water.addVolume` declared. true if there was some.
---@param id integer
---@return boolean
function water.removeVolume(id) end

---Pictures laid on the world's static surfaces: blood, scorch marks, bullet
---holes, paint. Not nodes. A decal folds over edges and into corners and is lit
---like the surface under it; every decal sharing a picture is one draw.
---@class Decals
decals = {}
---Lay a picture on the static surfaces under a box standing at `pos`, facing
---`normal`. nil when nothing under it can take a mark.
---@param opts {texture: string, pos: vec3, normal: vec3, size: number, height?: number, depth?: number, up?: vec3, rotation?: number, color?: number[], alpha?: number, sheetCols?: number, sheetRows?: number, cell?: number, layers?: string|string[], maxAngle?: number}
---@return number|nil id
function decals.add(opts) end
---Change a decal's alpha or tint; false if it has already gone.
---@param id number
---@param opts {alpha?: number, color?: number[]}
---@return boolean
function decals.set(id, opts) end
---Take one decal off; false if it had already gone.
---@param id number
---@return boolean
function decals.remove(id) end
---Take every decal off the world.
function decals.clear() end
---How many decals are in the world.
---@return number
function decals.count() end
---true once the mark is laid, false while it is still being laid (a big mark
---is laid a piece at a time over a few frames), nil when there is no such mark.
---@param id integer
---@return boolean|nil
function decals.landed(id) end
---The budget: past `n` decals the oldest goes (1024 until set, at most 65536).
---@param n number
function decals.setMax(n) end
---The budget `decals.setMax` set.
---@return number
function decals.max() end

---Runtime terrain editing + queries (Terrain 2.0). Edits queue and land the
---same tick (collision updates with the surface). World coordinates.
---In multiplayer, run edits on the SERVER and mirror them with an RPC that
---repeats the same call — the ops are deterministic.
---@class Terrain
terrain = {}
---Sculpt the nearest terrain at (x,y,z): mode \"raise\" (default), \"lower\"/\"dig\",
---\"smooth\", or \"flatten\". strength 0..1 (default 1). No-op when no terrain
---surface is near the point. \"flatten\" levels to the terrain's up, or on a
---planet the radial up at the point; `opts.normal` names another plane.
---@param x number
---@param y number
---@param z number
---@param radius number
---@param strength? number
---@param mode? string
---@param opts? {normal?: vec3, hardness?: number, falloff?: \"smooth\"|\"linear\"|\"sharp\"|\"soft\"}
---@return number id an id for the yield report this edit will produce
function terrain.sculpt(x, y, z, radius, strength, mode, opts) end
---Dig a hole — sugar for `terrain.sculpt(x, y, z, radius, strength, \"lower\")`.
---@param x number
---@param y number
---@param z number
---@param radius number
---@param strength? number
---@param brush? {hardness?: number, falloff?: \"smooth\"|\"linear\"|\"sharp\"|\"soft\"}
---@return number id an id for the yield report this edit will produce
function terrain.dig(x, y, z, radius, strength, brush) end
---Recolor the terrain surface inside the brush ball (r/g/b are 0..1).
---@param x number
---@param y number
---@param z number
---@param radius number
---@param r number
---@param g number
---@param b number
---@param strength? number
---@param brush? {hardness?: number, falloff?: \"smooth\"|\"linear\"|\"sharp\"|\"soft\"}
---@return integer receipt The edit's id, or 0 when the queue was full and it was refused.
function terrain.paint(x, y, z, radius, r, g, b, strength, brush) end
---Paint a terrain-palette texture slot (1-based, the Terrain tab's palette;
---0 clears back to the flat color).
---@param x number
---@param y number
---@param z number
---@param radius number
---@param slot number
---@return integer receipt The edit's id, or 0 when the queue was full and it was refused.
function terrain.paintTexture(x, y, z, radius, slot) end

---REPLACE terrain volume `id`'s whole field with a generated planet — the
---engine's generic heavy procgen primitive (sphere ± noise relief, caves with
---galleries + chambers, solid molten core, impact craters, layered materials).
---Runs on an editor background thread (seconds per body; Console shows
---progress). Every knob optional; layer paints are {slot=…, color={r,g,b}}:
---radius, voxel, relief, bumpFreq, caveDepth, coreR, corePaint, craters,
---craterMin, craterMax, craterDust, surfaceA, surfaceB, patchBias, patchThr,
---subsoil, subsoilDepth, strata, strataDepth, deep,
---pockets {slot,color,threshold,minDepth}, seam {slot,color,minDepth,center,width},
---iceCaps {lat,slot,color}, seed. Relief layers, each a table of optional
---keys: mountains {height,scale,sharpness,coverage,octaves}, warp
---{strength,scale}, plateau {height,smooth}, terrace {step,sharpness} (these
---four also take latitude={min,max} and latitudeEdge, to keep them to a band),
---overhangs {depth,scale,strength}, ravines {count,depth,width,length,meander},
---rivers {count,depth,width,seaLevel,meander}; biomes, a list of
---{slot,color,latitude,altitude,slope,moisture,nearRiver} rules (ranges are
---{min,max}; the first match paints the surface); moistureScale;
---deferCaves (leave the buried cave zone ungenerated until a dig reaches it);
---generator (which version of the generator's rules; the project's by default);
---smallBody {shape = 'potato'|'binary'|'rubble', elongation, lumpiness, neck,
---lumps} (an irregular rock of `radius` instead of a ball).
---@param id number The terrain id (a node with that Terrain id shows the result).
---@param opts? table
function terrain.generatePlanet(id, opts) end
---What each relief layer adds to the ground's height in the direction of
---`pos` (world) on the generated planet nearest it, in metres. `base` +
---`mountains` + `plateau` + `terraces` + `channels` + `craters` = `height`,
---the generated ground above the radius before any digging; `overhangs` is
---the overhang layer's push on the surface there, `warp` how far the warp
---moved the noise, `cell` the relief grid's spacing. `channel` is the nearest
---river or ravine (`index` its place in `terrain.planetRivers`). nil off every
---generated body. A debug read: it walks every channel's whole line.
---@param pos Vec3
---@return { height: number, base: number, mountains: number, plateau: number, terraces: number, channels: number, craters: number, overhangs: number, warp: number, cell: number, channel: { index: integer, kind: string, width: number, depth: number, distance: number, profile: number, carve: number }? }?
function terrain.layersAt(pos) end
---The rivers and ravines `terrain.generatePlanet` carves with these opts,
---without generating: { {river=, depth=, points={x1,y1,z1, ...}, widths={...}}, ... }.
---Points are planet-local, on the sphere of the planet's radius. Given a
---callback, the call returns nothing, the work runs off the script thread,
---and the callback gets the channels in a later frame.
---@param opts table The same opts table `terrain.generatePlanet` takes.
---@param callback? fun(channels: table[])
---@return table[]?
function terrain.planetRivers(opts, callback) end
---The lakes the planet's basins hold, without generating: every basin filled to
---the height it spills at. { {level=, center=, reach=, area=, depth=}, ... },
---largest first; `center` is planet-local, on the lake's surface. Ground below
---`seaLevel` is sea, not a lake. A large world's lakes take seconds to find:
---given a callback, the call returns nothing, the work runs off the script
---thread, and the callback gets the lakes in a later frame.
---@param opts table The same opts table `terrain.generatePlanet` takes.
---@param query? { cell?: number, minDepth?: number, seaLevel?: number }
---@param callback? fun(lakes: { level: number, center: Vec3, reach: number, area: number, depth: number }[])
---@return { level: number, center: Vec3, reach: number, area: number, depth: number }[]?
function terrain.planetLakes(opts, query, callback) end
---Set (or read, with no argument) the game's SAVE-SLOT directory for
---player-edited terrain, relative to the project root (e.g.
---\"saves/slot1/terrain\"). While set, streaming loads a body's field from here
---FIRST — before the project file or its genspec — and writes edited fields
---back here when bodies stream out, so a player's digs persist per save slot
---without touching authored project data. Pass \"\" to clear; cleared
---automatically when Play stops, and kept across scene.load (a menu may set
---it before loading the world).
---@param path? string
---@return string|nil
function terrain.saveDir(path) end
---Keep the named body's terrain RESIDENT this frame regardless of where the
---ship/player physically is: it streams in if cold and never streams out.
---Immediate mode — call it every frame while you care (the map calls it for
---its focused planet). Streaming is otherwise anchored to the PHYSICAL
---positions of dynamic bodies and to the camera (or `terrain.lodAnchor`,
---while one is set): a body loads as any of them nears it, and is put away
---only once all have left it far behind.
---@param bodyName string The body's node name (as in `space.bodies()`).
function terrain.warm(bodyName) end
---What terrain detail, the far-planet impostor switch and far-craft freezing
---follow during Play, in place of the render camera (a map view anchors on
---the ship). nil hands it back to the camera. Returns the anchor it replaced.
---@param anchor? table|vec3 A node, a point, or nil.
---@return table|vec3|nil
function terrain.lodAnchor(anchor) end
---Is the background terrain worker already occupied? True while any field is
---generating or streaming in.
---
---Whole-body fills and residency streaming share ONE background budget, so a
---game that builds its world as the player travels should ask before queueing
---the next one — otherwise the new world goes in behind the ground somebody is
---standing on. The pattern: build one thing, wait for this to go quiet, build
---the next.
---@return boolean
function terrain.busy() end
---How many of the game's terrain edits (dig, sculpt, flatten, paint,
---paintTexture) have not landed yet. Edits are applied a few milliseconds'
---worth a frame, in the order they were made, so a batch of a thousand
---flattens spreads over frames instead of stopping one. An edit four voxels
---across its radius or more, or one over ground not made yet, is made off the
---frame and lands a frame or more later, the rest waiting behind it. Each lands whole, so a query reads the ground after some number of whole edits; 0 means every
---edit made so far is in the ground.
---@return integer
function terrain.pending() end
---How many more terrain edits the queue takes right now before it refuses
---them (it holds 4,096 waiting). Send at most this many a frame and the rest on
---the frames after, and no edit is ever refused. A refused edit answers 0 and
---is counted in `perf.counts().terrainDropped`.
---@return integer
function terrain.capacity() end
---A counter that goes up by one each time a terrain edit lands in the ground,
---whoever made it (this game, a mod, a multiplayer peer). Remember it, and
---`terrain.editsSince` says what landed after. 0 before the first edit.
---@return integer
function terrain.editSerial() end
---The serial of the last terrain edit whose ground every query reads
---(`terrain.query`, `terrain.surfaceBelow`, `terrain.raycast`). An edit
---`terrain.editsSince` lists at or under it is never read as the ground from
---before it. Never ahead of `terrain.editSerial`. To wait for your own edit,
---look for the record whose `id` is what `terrain.dig` answered.
---@return integer
function terrain.landedSerial() end
---@class TerrainEditRecord
---@field serial integer
---@field id integer What the `terrain.dig` (sculpt, paint, ...) call that asked for it answered; 0 for an edit no script call made.
---@field body string The terrain node's name.
---@field x number Centre in the terrain node's own frame, metres (stays true as a planet moves).
---@field y number
---@field z number
---@field r number How far from the centre it can have reached, metres.
---@field kind \"dig\"|\"raise\"|\"smooth\"|\"flatten\"|\"paint\"
---@field wx number? Where the centre is in the world now.
---@field wy number?
---@field wz number?
---The terrain edits that landed after `serial`, oldest first. `body` keeps one
---terrain's; `near` with `radius` keeps those that can have reached that sphere,
---measured on the body as it stands now. The last 1,024 are kept: further
---behind, it answers nil, \"too old\", and you look again at everything.
---@param serial integer
---@param opts? { body?: string, near?: vec3, radius?: number }
---@return TerrainEditRecord[]|nil edits
---@return string? why
function terrain.editsSince(serial, opts) end
---Is the ground within `r` of the point made, exactly and for good? False where
---a terrain body that reaches it is generating, streaming in or put away (a
---query reads open air there), and where the ground is a stand-in (a streamed
---world's far ground, deep rock not generated yet) that `terrain.prepare` or
---coming near makes exactly. Answers read where this is true are final.
---@param x number
---@param y number
---@param z number
---@param r? number
---@return boolean
function terrain.ready(x, y, z, r) end
---Make the stand-in ground within `r` (at most 256) of the point exactly, on
---background workers; `terrain.ready` turns true there once it lands. An ask
---over a world still streaming in waits for it.
---@param x number
---@param y number
---@param z number
---@param r number
function terrain.prepare(x, y, z, r) end
---How much of the ground of the terrain with id `id` that the camera can see is
---drawn at the detail it will stay at, from 0 to 1: a planet the camera was just
---put near streams in over seconds. 1 for a body drawn as its far ball; nil when
---no terrain with that id is in the world.
---@param id integer
---@return number?
function terrain.viewReady(id) end
---@class TerrainChunkInfo
---@field terrain integer The terrain's id.
---@field chunk { x: integer, y: integer, z: integer } The chunk's key in its terrain's grid of chunks.
---@field voxels \"data\"|\"standIn\"|\"unmade\"|\"solid\"|\"air\" What the field holds there.
---@field standIn boolean A coarse copy (put away) or not generated yet.
---@field edited boolean Written since the field was generated.
---@field drawn boolean A mesh is drawn for it.
---@field lod integer? The level the drawn mesh was made at, 0 full detail to 3.
---@field farGroup boolean Drawn merged with its neighbours at the coarsest level.
---@field meshVersion integer? When the drawn mesh's voxels were read.
---@field voxelVersion integer When a voxel the drawn mesh reads last changed.
---@field stale boolean Drawn from voxels that have changed since (meshVersion < voxelVersion).
---@field meshEmpty boolean Its last mesh came out empty.
---@field remeshPending boolean A worker is making a mesh for it now.
---@field pendingLod integer? The level of that mesh.
---@field queued boolean Marked by an edit, not yet handed to a worker.
---@field refresh boolean Asked to be meshed again at its level.
---@field impostor boolean The whole terrain is drawn as its far ball.
---@field hidden boolean The terrain node is hidden or switched off.
---@field collider boolean The physics has a collider for this terrain.
---@field collisionMeshed boolean A collision mesh is kept for it.
---@field collisionVersion integer? When the collision mesh's voxels were read.
---@field collisionVoxelVersion integer? When a voxel it reads last changed, in the physics' copy.
---@field collisionStale boolean Collides with triangles older than its voxels.
---@field collisionPending boolean A collision mesh is being made again for it.
---What the engine keeps for the chunk of a terrain holding a world point: how
---it is drawn, whether the drawn mesh is older than the ground, and its
---collision. A debug read for ground that looks wrong. callback(info) runs in
---the next frame pass; callback(nil, \"no terrain\") when the terrain is not loaded.
---@param terrain table|integer A terrain node, or a terrain id.
---@param pos vec3 A world point in the chunk.
---@param callback fun(info: TerrainChunkInfo?, why: string?)
function terrain.chunkInfo(terrain, pos, callback) end
---Mesh the chunk of a terrain holding a world point again, drawn and collision,
---as an edit there would. Takes effect in the frame's terrain meshing.
---@param terrain table|integer A terrain node, or a terrain id.
---@param pos vec3 A world point in the chunk.
function terrain.remeshChunk(terrain, pos) end
---The first terrain surface along a ray, from the ground's own field. A miss
---answers nil and \"air\" (reached maxDist, default 1000, through open space) or
---nil, \"unknown\" and the distance at which it reached ground not made yet
---(stand-in ground included). `exact` is false when the ray passed stand-in
---ground on its way to the hit.
---@param origin vec3
---@param dir vec3
---@param maxDist? number
---@return { pos: vec3, normal: vec3, distance: number, exact: boolean }|nil hit
---@return string|nil why \"air\" or \"unknown\"
---@return number|nil at How far along the ray the unmade ground starts.
function terrain.raycast(origin, dir, maxDist) end
---How far along a direction the ground's surface is, for many points in one
---call, off the field. `points`: a buffer of f32 x, y, z triples or a list of
---vec3s. `dirs`: one vec3, one per point (buffer or list), or `{ toward = vec3 }`
---for each point's way to a centre. Positive below the point, negative inside
---the ground, NaN for none within maxDist (default 1000) or ground not made.
---Buffer points answer as a buffer of f32s (into `opts.out` when big enough);
---list points as a list. `opts.flags`: a second answer, 0 made, 1 stand-in,
---2 not made.
---@param points buffer|vec3[]
---@param dirs vec3|buffer|vec3[]|{ toward: vec3 }
---@param maxDist? number
---@param opts? { out?: buffer, flags?: boolean }
---@return buffer|number[] dists
---@return buffer|integer[]|nil flags
function terrain.surfaceBelow(points, dirs, maxDist, opts) end
---The milliseconds of each frame the engine spends landing the game's terrain
---edits (4 by default); the rest wait, in order, for the frames after. Raise
---it while a loading screen covers the view, and set it back (or pass nil)
---when the view is shown. Clamped to 0.5..1000. Returns the budget it
---replaced; with no argument it only reads it.
---@param ms? number
---@return number
function terrain.editBudget(ms) end
---The water the far ground of the terrain with id `id` is kept under. Ground
---drawn from afar is simplified, and over a shallow sea floor the simplified
---ground can stand out of the water. With a level, far ground whose own
---surface is all under the water is drawn under it; a shore stays where the
---ground puts it, and the ground near the camera is never changed.
---
---`level` is a number in the terrain's own frame: a radius from its centre
---on a planet, a height on flat ground. `nil` follows the water declared on
---the terrain (a Water Volume sea centred on it or a child of it, a child
---pool, a `water.addVolume` lake), which is the default; `false` is none.
---A change is meshed again over the following frames. Rules last until Play
---stops.
---@param id integer
---@param level? number|boolean
---@param opts? { margin: number?, flatten: boolean?, flat: boolean? } `margin`: the least depth such ground is held at, metres (0.25). `flatten`: draw all of it flat at that depth. `flat`: the level is a height (true) or a radius (false).
function terrain.setWaterLevel(id, level, opts) end
---When the planet with terrain id `id` stops drawing its ground and draws as
---one shaded ball: past `radii` of its own radii from the camera, or once its
---disc is smaller than `pixels` across on screen. No rule is the default,
---sixty radii. Rules last until Play stops.
---@param id integer
---@param rule? { radii: number?, pixels: number? }
function terrain.impostorAt(id, rule) end
---Checkpoint every EDITED resident terrain field to the save slot
---(`terrain.saveDir` must be set). Runs IN THE BACKGROUND — a few chunks of
---encoding per frame plus a threaded write, deferred while a field is being
---actively dug — so autosaves never stutter the game. Exit paths (Stop,
---scene.load out of the slot) finish the writes synchronously, so a
---checkpoint is never lost. Streaming also flushes when bodies stream out.
function terrain.flush() end
---Delete a save slot's persisted terrain directory from disk (pair with
---`save.deleteSlot` in a \"delete this save\" UI). Narrow by design: the path
---must be relative with no \"..\", and only terrain files (.cfield/.tfield/.meta)
---in that one directory are removed — the emptied directory (and an emptied
---parent) is then tidied away. The ACTIVE `terrain.saveDir` is refused while
---terrain in the scene still uses it (release it with `terrain.saveDir(\"\")`);
---from a scene with no terrain (a menu after scene.load) it is deleted and
---released. Returns the number of files removed.
---@param path string e.g. \"saves/slot2/terrain\"
---@return number
function terrain.deleteSaveDir(path) end
---Copy one save slot's terrain into another (a checkpoint of the ground as
---dug, \"duplicate this save\", the restore that copies a checkpoint back).
---Relative paths with no \"..\", terrain files only, and every terrain file
---`to` held is replaced, so ground dug after a checkpoint does not survive a
---restore. `to` may not be the ACTIVE `terrain.saveDir` while terrain streams
---from it. Copying FROM the active saveDir with terrain in the world writes
---every edited field back first, in the background, and finishes a few frames
---later; any other copy is done before it returns.
---@param from string e.g. \"saves/slot1/terrain\"
---@param to string e.g. \"saves/checkpoint/terrain\"
---@return { done: fun(): boolean, files: fun(): number|nil }
function terrain.copySaveDir(from, to) end
---Signed distance from (x,y,z) to the nearest terrain surface (negative =
---inside rock), or nil when the scene has no terrain.
---@param x number
---@param y number
---@param z number
---@return number|nil
function terrain.query(x, y, z) end
---The texture-palette slot at a world point — what the rock there is made of —
---or nil where the field carries no slot.
---@param x number
---@param y number
---@param z number
---@return number|nil
function terrain.slotAt(x, y, z) end
---How many slots the terrain texture palette has (numbered from 1).
---@return number
function terrain.slotCount() end
---A palette slot's own Material, as a table of node:setMaterial's keys, or nil
---when the slot draws with its terrain's Material.
---@param slot number
---@return table|nil
function terrain.slotMaterial(slot) end
---Give a palette slot a Material of its own (node:setMaterial's keys, laid over
---the one it has), or nil to give it back to its terrain's. A run's sets are
---undone on Stop.
---@param slot number
---@param opts table|nil
function terrain.setSlotMaterial(slot, opts) end
---Everything inside a sphere: a list of hits, deepest overlap first. Hits carry
---the same fields a raycast hit does; `distance` is the PENETRATION DEPTH.
---Sees sensors (a hitbox wants to know it swept a trigger) and, inside
---`net.rewind`, sees the rewound world.
---@param center Vec3
---@param radius number
---@param opts? table { ignore = node, layers = \"Ground\" or a list of names }
---@return table[]
function overlapSphere(center, radius, opts) end
---Sweep a sphere along a ray; the first thing it touches, or nil. Catches what a
---bare ray squeaks past.
---@param origin Vec3
---@param dir Vec3
---@param radius number
---@param max number
---@param opts? table
---@return table|nil
function spherecast(origin, dir, radius, max, opts) end
---Many sphere sweeps in one call, as raycastMany is for rays. `radii` and
---`maxes` are one number or one per sweep; `opts` as spherecast's. One entry
---per sweep, in order: a hit table, or false for a miss.
---@param origins vec3[]|number[]
---@param dirs vec3[]|number[]
---@param radii number|number[]
---@param maxes number|number[]
---@param opts? table
---@return (table|false)[]
function spherecastMany(origins, dirs, radii, maxes, opts) end
---Sweep an upright capsule — the shape a character actually is — along a ray.
---Or, with a vec3 fourth argument, the capsule from point `a` to point `b`,
---lying any way: `capsulecast(a, b, radius, dir, max [, opts])`.
---@overload fun(a: Vec3, b: Vec3, radius: number, dir: Vec3, max: number, opts?: table): table|nil
---@param origin Vec3
---@param dir Vec3
---@param radius number
---@param halfHeight number
---@param max number
---@param opts? table
---@return table|nil
function capsulecast(origin, dir, radius, halfHeight, max, opts) end
---Sweep a box held in the XY plane — a 2D body — along a direction. Or a 3D
---box: `boxcast(origin, dir, half, rot, max [, opts])`, half a vec3, rot nil,
---a node or { up = vec3, forward = vec3 }.
---@overload fun(origin: Vec3, dir: Vec3, half: Vec3, rot: Node|{up?: Vec3, forward?: Vec3}|nil, max: number, opts?: table): table|nil
---@param origin Vec3
---@param dir Vec3
---@param halfX number
---@param halfY number
---@param max number
---@param opts? table
---@return table|nil
function boxcast(origin, dir, halfX, halfY, max, opts) end
---Everything a box in the XY plane overlaps, deepest first. Or a 3D box:
---`overlapBox(center, half, rot [, opts])`, half a vec3, rot as boxcast's.
---@overload fun(center: Vec3, half: Vec3, rot: Node|{up?: Vec3, forward?: Vec3}|nil, opts?: table): table
---@param center Vec3
---@param halfX number
---@param halfY number
---@param opts? table
---@return table
function overlapBox(center, halfX, halfY, opts) end
---Everything the capsule from `a` to `b` overlaps, deepest first. Sensors count.
---@param a Vec3
---@param b Vec3
---@param radius number
---@param opts? table
---@return table[]
function overlapCapsule(a, b, radius, opts) end
---Reports for terrain edits that have LANDED since the last call (drained).
---Each entry is { id, removed, added, untextured, slots = { [slot] = volume } }
---in world cubic units; `removed` equals `untextured` plus the slot volumes.
---An edit is queued and applied after the script pass, so a report arrives on a
---later frame than the `terrain.dig` that asked for it — match them by `id`.
---@return table[]
function terrain.yields() end
---World Y of the highest terrain surface under (x,z), or nil when no terrain
---is hit there.
---@param x number
---@param z number
---@return number|nil
function terrain.height(x, z) end

---Seeded value noise, one octave, ≈ -1..1. Deterministic on every machine —
---the SAME numbers the engine's Rust generators produce. Scale the inputs to
---@class mathlib
---@field clamp fun(x: number, lo: number, hi: number): number Hold x inside lo..hi (reversed bounds tolerated).
---@field saturate fun(x: number): number Clamp to 0..1.
---@field sign fun(x: number): number -1, 0 or 1 (exactly 0 for 0).
---@field round fun(x: number, step?: number): number Nearest whole number, or nearest multiple of `step` (`round(x, 0.25)` snaps to quarters).
---@field lerp fun(a: number, b: number, t: number): number Linear blend, UNCLAMPED (extrapolates).
---@field mix fun(a: number, b: number, t: number): number lerp with t clamped to 0..1.
---@field inverseLerp fun(a: number, b: number, x: number): number Where x sits in a..b, 0..1 (0 when a == b, never NaN).
---@field remap fun(x: number, a: number, b: number, c: number, d: number): number Range a..b onto c..d.
---@field smoothstep fun(a: number, b: number, x: number): number 0..1 with eased ends.
---@field approach fun(current: number, target: number, maxDelta: number): number Move toward target without overshooting — pass `rate * dt`.
---@field wrapAngle fun(a: number): number An angle folded into (−pi, pi].
---@field deltaAngle fun(a: number, b: number): number The SHORTEST signed turn from a to b, correct across the ±pi seam.
---@field approachAngle fun(current: number, target: number, maxDelta: number): number approach() for headings — turns the short way, never overshoots.
---@field pingPong fun(t: number, len: number): number 0 → len → 0, forever.
math = math

---@class tablelib
---@field map fun(list: table, fn: fun(v: any, i: number): any): table A new list of fn(value, i).
---@field filter fun(list: table, fn: fun(v: any, i: number): boolean): table A new list of the items fn accepts.
---@field find fun(list: table, fn: fun(v: any, i: number): boolean): any, number|nil The first item satisfying the predicate, and its index.
---@field indexOf fun(list: table, value: any): number|nil The index of a value by equality.
---@field count fun(t: table, fn?: fun(v: any, i: number): boolean): number Entries (keyed tables too), or how many match.
---@field sum fun(list: table, fn?: fun(v: any, i: number): number): number Add the numbers, or add fn over them.
---@field keys fun(t: table): table The keys as a SORTED list (pairs order isn't reproducible).
---@field copy fun(t: table): table A shallow copy.
---@field extend fun(dst: table, src: table): table Append src's items onto dst in place; returns dst.
---@field reverse fun(list: table): table A new list, back to front.
table = table

---pick a frequency (lattice cell = 1 unit).
---@param x number
---@param y number
---@param z number
---@param seed? number
---@return number
function math.noise(x, y, z, seed) end

---Seeded fractal noise (fbm): `octaves` layers (default 4), rotated so features
---never align to the axes. ≈ -1..1, deterministic everywhere.
---@param x number
---@param y number
---@param z number
---@param octaves? number
---@param seed? number
---@return number
function math.fbm(x, y, z, octaves, seed) end

---A deterministic random stream: the same seed gives the same sequence on
---every machine. Use for gameplay that must reproduce (loot, procgen scatter,
---anything a server might replay); `math.random` stays for throwaway rolls.
---@class Rng
---@field next fun(self: Rng): number Uniform in [0, 1).
---@field range fun(self: Rng, a: number, b: number): number Uniform in [a, b).
---@field int fun(self: Rng, a: number, b: number): integer Uniform integer in [a, b] inclusive.
---@field pick fun(self: Rng, list: any[]): any A uniform element of `list` (nil if empty).

---Make a deterministic random stream. NO seed = seeded from the clock (a
---fresh roll every call) — read `r.seed` to reproduce it later.
---@param seed? number
---@return Rng
function rng(seed) end

---Meshes a script builds at runtime. A built mesh is a name like `mesh:3`,
---usable anywhere a model path is (node.model, scatter.create{ asset = }).
---@class MeshApi
mesh = {}
---Build a mesh from flat number lists: positions (x, y, z per vertex),
---indices (three per triangle, vertices numbered from 1), and optionally
---normals, uvs (u, v) and colors (r, g, b, a, 0..1). Answers its name at once;
---it draws from the next frame. Kept until mesh.free or Stop, or until the
---owner node is gone (owner) or the next scene load (scene = true).
---Any array may be a buffer instead (f32s; indices u32s numbered from 0),
---read in one copy: much faster for a big mesh.
---`dynamic = true` builds a mesh `mesh.update` can rewrite in place; it may
---start with no triangles, and `indexCapacity` is how many indices a later
---update may give it.
---@param spec { positions: number[]|buffer, indices: integer[]|buffer, normals?: number[]|buffer, uvs?: number[]|buffer, colors?: number[]|buffer, owner?: Node, scene?: boolean, dynamic?: boolean, indexCapacity?: integer }
---@return string name
function mesh.build(spec) end
---Write new values into a mesh built with `dynamic = true`, in place: any of
---positions, normals, uvs, colors and indices, as `mesh.build` takes them.
---The vertex count stays as built; what is left out is kept (normals the
---engine worked out are worked out again). `indices` may be any length up to
---the mesh's `indexCapacity`, or empty. Nothing is allocated, and the new
---values draw in the frame after the script runs.
---@param name string
---@param spec { positions?: number[]|buffer, normals?: number[]|buffer, uvs?: number[]|buffer, colors?: number[]|buffer, indices?: integer[]|buffer }
function mesh.update(name, spec) end
---Give a built mesh back. True if it was one.
---@param name string
---@return boolean
function mesh.free(name) end

---Persistent game data: a per-slot key→value store that survives Play
---sessions, editor restarts, and ships with exported builds. Values are plain
---data (numbers/strings/bools/tables nested up to 16 deep), within the slot cap
---(10 000 keys, 4 MB). Large player data goes in a `user://` file instead
---(`assets.writeJson`). Flushes on Stop + every few seconds during Play; `save.flush()` forces it.
---Multiplayer: LOCAL storage — for server-authoritative progress call save.*
---on the server and hand results to clients via synced/RPC.
---@class Save
save = {}
---Store a value under `key` (guardrails apply; violations are script errors).
---@param key string
---@param value any
function save.set(key, value) end
---The stored value, else `default`, else nil. A table is a fresh copy every
---call; `save.peek` or `save.version` read one often without that copy.
---@param key string
---@param default? any
---@return any
function save.get(key, default) end
---The stored value as a read-only table shared between calls: no copy after
---the first call until the key changes. Writing to it is an error; take
---`save.get`'s copy to change one.
---@param key string
---@param default? any
---@return any
function save.peek(key, default) end
---A number that moves every time what `save.get(key)` returns may have
---changed (a set or delete from any script, a slot load, a copy onto the
---active slot). Keep your own copy and read again only when it moved. Never
---0; compare only with a number from the same Play session.
---@param key string
---@return integer
function save.version(key) end
---Remove a key. Returns true if something was removed.
---@param key string
---@return boolean
function save.delete(key) end
---Switch the active save slot (flushing the old one), or read the current
---slot's name when called with no argument. Names: letters/digits/-/_ only.
---@param name? string
---@return string
function save.slot(name) end
---Delete a slot's store file from disk (\"delete this save\" UIs). Deleting
---the ACTIVE slot also empties the in-memory store, so the slot is instantly
---reusable as a fresh save. Per-slot terrain is a separate directory — pair
---with `terrain.deleteSaveDir`. Returns true if a file was removed.
---@param name string
---@return boolean
function save.deleteSlot(name) end
---Copy one slot over another, whole (checkpoints, \"duplicate this save\",
---autosave rotation). The active slot is flushed first, so its unsaved keys
---are in the copy, and a copy onto the active slot is what the next
---`save.get` reads. False when `from` was never saved (`to` is left alone).
---Per-slot terrain is a separate directory: pair with `terrain.copySaveDir`.
---@param from string
---@param to string
---@return boolean
function save.copySlot(from, to) end
---The names of the slots saved on disk, sorted (\"load game\" lists,
---autosave rotation).
---@return string[]
function save.slots() end
---Hand the store to the writer now (checkpoints) and return; the write
---finishes on its own thread. `{ wait = true }` returns only once it is on
---disk. False when a write failed (also surfaced in the Console).
---@param opts? { wait?: boolean }
---@return boolean
function save.flush(opts) end

---A scheduled timer. `cancel()` aborts it (safe to call after it fired).
---@class TimerHandle
---@field cancel fun(self: TimerHandle)

---Run `fn` once after `seconds` of GAME TIME (tick-driven and deterministic;
---paused when the game is paused). The callback gets no arguments — capture
---what you need as locals. Errors log to the Console and kill only that timer.
---@param seconds number
---@param fn fun()
---@return TimerHandle
function after(seconds, fn) end

---Run `fn` repeatedly, first after `seconds`, then every `seconds` (anchored:
---long sessions don't drift). Cancel via the returned handle.
---@param seconds number
---@param fn fun()
---@return TimerHandle
function every(seconds, fn) end

---Animate: call `fn(alpha)` every tick for `seconds`, alpha easing 0→1, final
---call guaranteed exactly at 1.0. `ease` is \"linear\" (default), \"smooth\",
---\"in\", or \"out\". e.g. `tween(0.5, function(a) node.y = a * 3 end, \"smooth\")`
---@param seconds number
---@param fn fun(alpha: number)
---@param ease? \"linear\"|\"smooth\"|\"in\"|\"out\"
---@return TimerHandle
function tween(seconds, fn, ease) end

---One celestial body from this tick's on-rails snapshot (world coords).
---@class SpaceBody
---@field name string
---@field x number
---@field y number
---@field z number
---@field vx number
---@field vy number
---@field vz number
---@field mu number Gravitational parameter µ = GM.
---@field radius number Physical surface radius.
---@field soi number Sphere-of-influence radius (-1 = infinite, the root).

---Orbital mechanics readouts (scenes with Celestial Body components): planets
---Sim-wide physics controls.
---@class Physics
physics = {}
---Pause / resume the whole physics step (scripts, rails and streaming keep
---running) — loading screens, cutscenes, pause menus. Queued thrust is
---dropped, never banked, while paused.
---@param on boolean
function physics.pause(on) end
---Whether the physics step is currently paused.
---@return boolean
function physics.isPaused() end
---Frame-step: freeze the whole gameplay tick and release exactly `n` ticks (default 1),
---each advancing scripts, physics and animation one frame. The scriptable half of the
---editor's ⏭ Step button, for a training mode's own frame stepper. Call it from
---`update` — the frame pass still runs while the tick is frozen, `fixedUpdate` does not.
---@param n integer|nil
function physics.step(n) end

---ride exact Kepler rails; one dominant body pulls µ/r² (patched conics).
---@class Space
space = {}
---Space time in seconds (advances with warp; 0 at Play start).
---@return number
function space.time() end
---Read the warp multiplier, or request one (1 .. 100000). Rails fast-forward;
---local physics keeps ticking at 1×.
---@param mult? number
---@return number
function space.warp(mult) end
---Every celestial body this tick.
---@return SpaceBody[]
function space.bodies() end
---One body by node name, or nil.
---@param name string
---@return SpaceBody|nil
function space.body(name) end
---The dominant body's name at a world position (deepest SOI), or nil.
---@return string|nil
function space.dominant(x, y, z) end
---Gravitational acceleration (µ/r² toward the dominant body) at a position.
---@return number, number, number
function space.gravity(x, y, z) end
---The orbit (conic) a craft at position+velocity is on around its dominant
---body: { body, a, e, periapsis, apoapsis?, period? } — apoapsis/period absent
---on an escape trajectory. Distances from the body CENTER. Pass `node.vx/vy/vz`
---straight through: a body's velocity is ALREADY measured in its dominant
---celestial's frame (do NOT subtract the body's world velocity).
---@return table|nil
function space.elements(x, y, z, vx, vy, vz) end
---Propagate a state vector along its two-body conic about a point mass `mu`:
---returns the position AND velocity `px,py,pz, vx,vy,vz` exactly `dt` seconds
---later (elliptic OR hyperbolic — no integration drift). The primitive maneuver
---nodes and patched-conic encounter-finding are built from: the state is in
---whatever frame you pass, so compose parent frames yourself (add the
---attractor's own motion for a moon-of-a-planet). Degenerate input passes
---through unchanged.
---@param px number @param py number @param pz number
---@param vx number @param vy number @param vz number
---@param mu number @param dt number
---@return number, number, number, number, number, number
function space.propagate(px, py, pz, vx, vy, vz, mu, dt) end
---Orbits for a belt of small bodies, from its seed alone: each row is
---{ a, e, i, lan, argPe, m0, bodyRadius }, ready for node:setCelestial (add
---the parent). Angles in radians. The same seed gives the same belt.
---@param opts { count: integer, seed?: integer, aMin: number, aMax: number, eMax?: number, iMax?: number, radiusMin?: number, radiusMax?: number }
---@return table[]
function space.beltOrbits(opts) end
---A belt of small bodies on space.beltOrbits rows: runtime nodes named
---name .. ' ' .. i (or prefab instances), each a celestial on its row's orbit
---about parent. Returns how many it asked for. With shape ('potato',
---'binary', 'rubble', 'mixed', a smallBody table or a function(i, row)
---returning one) each rock is also ground: terrain id terrainId + i - 1 (10000
---by default), made from the seed when something comes near, at voxel (its
---radius / 24 by default).
---@param opts { parent: string, count: integer, seed?: integer, aMin: number, aMax: number, eMax?: number, iMax?: number, radiusMin?: number, radiusMax?: number, mu?: number, reach?: number, name?: string, prefab?: string, made?: fun(rock: Node, i: integer, row: table), shape?: string|table|fun(i: integer, row: table): table, terrainId?: integer, voxel?: number }
---@return integer
function space.belt(opts) end
";

/// `.luarc.json` pointing the Lua language server at the annotation library and
/// declaring the engine globals (so they aren't flagged undefined).
pub(crate) const LUARC_JSON: &str = "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"camera\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"terrain\", \"rng\", \"save\", \"after\", \"every\", \"tween\", \"space\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\", \"onData\", \"onDestroy\", \"snapshot\", \"restore\"]\n}\n";

/// Byte-exact previous engine-generated `.luarc.json` versions: a project file
/// matching one of these was never hand-edited, so it's safe to migrate to the
/// current `LUARC_JSON` (a customized file is always left alone).
const LUARC_JSON_OLD: &[&str] = &[
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"camera\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"terrain\", \"rng\", \"save\", \"after\", \"every\", \"tween\", \"space\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\", \"snapshot\", \"restore\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"terrain\", \"rng\", \"save\", \"after\", \"every\", \"tween\", \"space\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"terrain\", \"rng\", \"save\", \"after\", \"every\", \"tween\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"terrain\", \"rng\", \"save\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"terrain\", \"rng\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"terrain\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"audio\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findScripts\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\"]\n}\n",
    "{\n  \"runtime.version\": \"Lua 5.1\",\n  \"workspace.library\": [\".floptle/library\"],\n  \"diagnostics.globals\": [\"node\", \"params\", \"time\", \"dt\", \"defaults\", \"start\", \"update\", \"fixedUpdate\", \"lateUpdate\", \"log\", \"input\", \"raycast\", \"gizmo\", \"find\", \"findAll\", \"findScript\", \"findScriptInScene\", \"findTagged\", \"access\", \"caption\", \"vec2\", \"vec3\", \"distance\", \"onCollisionEnter\", \"onCollisionStay\", \"onCollisionExit\", \"onTriggerEnter\", \"onTriggerStay\", \"onTriggerExit\", \"assets\", \"spawn\", \"createNode\", \"destroy\", \"spawnEffect\", \"draw\", \"scene\", \"net\", \"synced\", \"replicated\", \"onRpc\"]\n}\n",
];

/// Write the Lua language-server support files into a project (annotations always
/// refreshed; `.luarc.json` only if absent or still an unmodified engine-generated
/// version — a user's own config is preserved).
pub(crate) fn write_lua_support(project_root: &Path) {
    let lib = project_root.join(".floptle").join("library");
    let _ = floptle_vfs::create_dir_all(&lib);
    let _ = floptle_vfs::write(lib.join("floptle.lua"), LUA_ANNOTATIONS);
    let luarc = project_root.join(".luarc.json");
    let migrate = match floptle_vfs::read_to_string(&luarc) {
        Ok(cur) => LUARC_JSON_OLD.contains(&cur.as_str()),
        Err(_) => true, // absent
    };
    if migrate {
        let _ = floptle_vfs::write(luarc, LUARC_JSON);
    }
}

/// The default scripts a new scene runs, so a project without the examples
/// still has them: the starter camera's flycam.
pub(crate) const REQUIRED_SCRIPTS: &[&str] = &["freelook.lua"];

/// Write the default scripts into `scripts_dir` (each only if absent). Without
/// `examples`, only [`REQUIRED_SCRIPTS`] are written.
pub(crate) fn seed_default_scripts(scripts_dir: &Path, examples: bool) {
    let _ = floptle_vfs::create_dir_all(scripts_dir);
    for (name, body) in DEFAULT_SCRIPTS {
        if !examples && !REQUIRED_SCRIPTS.contains(name) {
            continue;
        }
        let p = scripts_dir.join(name);
        if !floptle_vfs::exists(&p) {
            let _ = floptle_vfs::write(&p, body);
        }
    }
}

#[cfg(test)]
mod stub_tests {
    /// **The projects in this repo carry the annotations the engine ships.**
    ///
    /// `.floptle/library/floptle.lua` is generated — the editor rewrites it when
    /// it opens a project — but the one in this repository is also committed,
    /// and a generated file that is committed goes stale the moment the thing it
    /// is generated from moves. Both had drifted, differently from each other:
    /// neither knew about `node:material`, and the demo project's copy was
    /// missing `node:sprite`, `vec3:magnitude` and `terrain.busy` as well.
    ///
    /// A stale stub is quietly expensive. It is what an external editor reads,
    /// so every call to a binding it has not heard of is underlined as an error
    /// in a file that runs perfectly — which teaches people to stop believing
    /// the underlines.
    ///
    /// `UPDATE_STUBS=1 cargo test -p floptle-editor stubs_are_current` rewrites
    /// them, the same convention the docs use.
    #[test]
    fn the_committed_stubs_are_current() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let update = std::env::var("UPDATE_STUBS").is_ok();
        let mut stale = Vec::new();
        // The engine's own sample project only. A game's copy is written by
        // the editor from the engine that opens it, and is the game's to
        // ignore (`floptle new` and the upgrade pass put it in .gitignore);
        // the engine repository has no business writing into a game's.
        for project in ["assets"] {
            let p = repo.join(project).join(".floptle/library/floptle.lua");
            if !p.exists() {
                continue;
            }
            if floptle_vfs::read_to_string(&p).unwrap_or_default() == super::LUA_ANNOTATIONS {
                continue;
            }
            if update {
                floptle_vfs::write(&p, super::LUA_ANNOTATIONS).expect("write stub");
            } else {
                stale.push(project);
            }
        }
        assert!(
            stale.is_empty(),
            "{stale:?}: .floptle/library/floptle.lua no longer matches the engine's own \
             annotations, so an external editor flags real calls as errors. Run \
             `UPDATE_STUBS=1 cargo test -p floptle-editor stubs_are_current`."
        );
    }
}
