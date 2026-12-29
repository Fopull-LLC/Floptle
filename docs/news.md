## Just shipped

**v0.122.0 — "Open Studio"**. The Image tab edits vector drawings like
Scratch, and you can reach it from anywhere: Alt-click a sprite in the Scene
or the running game, open any asset from the Inspector, or pick a colour from
anywhere in the window. Big 2D worlds cost only what is near the players, a
2D game plays on an integrated laptop GPU, and SVG art stays sharp without
eating memory. A desktop window opens within seconds, a browser build works
on a phone, long music streams, and Windows builds start without the Visual
C++ runtime.

**v0.122.0-rc10 — "Open Studio"** (beta). Fixes from a review of rc9 before
0.122.0 goes stable. A desktop on OpenGL opens its window again instead of
closing a few seconds in. A streamed room's enemies have their bodies from
their first tick, text in a shipped game no longer turns to boxes once the
glyph atlas fills, and a sprite with its own shader sorts by its sorting
layer among blended sprites. In a browser, a phone keyboard's word
corrections land as chosen, and the script budget still stops a loop of slow
calls.

**v0.122.0-rc9 — "Open Studio"** (beta). A game is quick to open and smooth
to play. A desktop window opens and answers within seconds while the big
shaders build behind it, and frames no longer stall twice a second. In a
browser the GPU is no longer held at boot, touch lands where the finger is, a
page can go full screen, a phone can type, and an on-screen button keeps
working after the page loses focus.

**v0.122.0-rc8 — "Open Studio"** (beta). A 2D game plays on an
integrated laptop GPU. Sprites draw through a shader made for them, not the
full surface shader, whose fog and lighting made an Intel HD 620 spend 88 ms
a frame on 20 sprites. 2D lighting's Low quality no longer outlines sprites
and room seams, a game no longer runs frames ahead of a slow GPU, and every
instance of a script shares one copy of its code.

**v0.122.0-rc7 — "Open Studio"** (beta). A big world costs only what is
near the players. Mark rooms as stream regions and the engine switches off
everything in the far ones: no drawing, colliders, bodies or scripts. Far
rooms are off before the first frame, so a world of a thousand scripted
nodes starts in a fraction of a second, and a teleport always lands on a
floor. Each script is compiled once per file, not once per node.

**v0.122.0-rc6 — "Open Studio"** (beta). A game held to 20 or 30 frames a
second by its GPU plays at full speed: the catch-up budget now covers the
ticks a slow frame owes. `perf.device()` names the GPU, its API and how it
presents, and `app.copyText` and `app.showDataFolder` let a game hand a
player a report to send. 2D overlap queries skip colliders out of reach, and
floating or still sleeping bodies stay asleep.

**v0.122.0-rc5 — "Open Studio"** (beta). A big 2D world no longer stops
the game while it loads. With `texture_streaming` on, pictures stream in off
the frame, only for nodes that are switched on and near the camera, and are
let go of once nothing near wears them. `app.textureStreaming()` gives a
loading screen its progress. The window comes up sooner too, with the
renderer's pipelines compiled side by side.

**v0.122.0-rc4 — "Open Studio"** (beta). A settings menu can make a 2D game
light enough for an integrated GPU. `app.setLight2dQuality` peels fewer
lighting layers, SVG art follows the render scale, and
`app.setSvgCache{ detail = }` draws it at a share of its on-screen size.
`floptle shot --timing` splits the 2D lighting pass in two and reports what
the frame drew. The Hub opens a project with the engine bundled beside it.

**v0.122.0-rc3 — "Open Studio"** (beta). Alt-click anything in the Game
view while the game plays to open its picture, clip one sprite by another
sprite's shape with `node:setMask`, and SVG art is drawn at finer size steps
and up to 8192 pixels. A reloaded SVG frees the texture it replaces, and
kept SVG parts no longer grow on every save.

**v0.122.0-rc2 — "Open Studio"** (beta). SVG art lets go of the memory it
was drawn at once nothing draws it, so a game drawn all in SVG holds steady
from room to room. Particles, UI images and 9-slices are sharp from an
`.svg`, SVG edges lose their dark rim, Alt-click opens the picture under the
cursor in the Image tab, and the Image tab keeps what it cannot edit in an
SVG instead of dropping it.

**v0.122.0-rc1 — "Open Studio"** (beta). The Image tab edits vector
drawings like Scratch, every colour picker gains an eyedropper, asset
fields in the Inspector show their file in Assets or open it, long music
streams and fades, and Floptle Cloud games can list sessions to join
without a code.

**v0.121.0 — "Cloud Cover"**. Planets and flat worlds can wear real
clouds you can fly through. 2D games gain a ready-made platformer
character, camera sections with transitions between rooms, sharp SVG
sprites, sunlight through windows, and 2D sun shadows that cost about what
a lamp's do. Vector drawings in the Image tab stay sharp and save as SVG,
opening a project shows its progress, and the Linux build runs on Ubuntu
22.04 and newer again.

**v0.121.0-rc4 — "Cloud Cover"** (beta). A 2D sun's shadows cost about
what a lamp's do, soft edges lose their rims, sunlight falls through
windows in 2D, script shapes can wear a material, and a picture that will
not load says why.

**v0.121.0-rc3 — "Cloud Cover"** (beta). Vector drawings in the Image tab
stay sharp at any zoom and save as SVG, render targets can start
transparent, script quads and triangles can glow and tile, and headless
runs press keys for one frame, as a player does.

**v0.121.0-rc2 — "Cloud Cover"** (beta). The Linux build starts again on
Ubuntu 24.04, 22.04 and Debian 12, and an input context a script pushed ends
with the scene that pushed it.

**v0.121.0-rc1 — "Cloud Cover"** (beta). Planets and flat worlds can wear
real clouds you can fly through. 2D games gain a ready-made platformer
character, camera sections with transitions between rooms, sharp SVG
sprites at any zoom, and shadows that respect painted ground and
translucent things. Opening a project shows its progress.

**v0.120.1 — "Open Sky"**. Reflections look right on flat worlds as well as
round ones: open ground keeps its bright horizon, creases and the underside
of a truck stay dark, and bumpy surfaces stop showing sky from behind
themselves. Digging near a terrain chunk's edge redraws everything that
shows it, and a body a script sets down on a moon stays put.

**v0.120.0 — "Steady Light"**. Reflections stay on while a game takes
pictures, spring bones come back to where the animation holds them, ground
under cover can be lit from a cache, terrain shades for a third of the cost,
and F11 gives a playtest the whole window.

**v0.119.1 — "Open Water"**. Seas with swells that float boats on the
waves you see, lakes that fill, spill and settle, rivers laid down as a line
of points, and splashes scripts can hear. Spring bones swing hair, cables
and tails. Models with many pictures draw as one, and busy scenes cost far
less CPU a frame.

**v0.118.2 — "Full Speed"**. Forests, fog, shadows and upscaling cost a
fraction of what they did: cut-out leaves are shaded once per pixel, fog can
be built in a grid, and FSR 1 brings a lower render scale back up sharp.
Terrain slots carry their own Materials and maps, with borders that can be
soft, sharp, pixel-stepped or decided by height. Glass, wheels that grip,
and scroll views too.

**v0.117.0 — "Whole Worlds"**. Whole planets with rivers, mountain ranges and
weather that stream in without stalling, craft with hinges and wheels, water
to float on, volumetric fog with light shafts, and meshes, pictures and
compute shaders a script makes itself. Everything from the 0.117 betas.

**v0.117.0-rc38 — "Whole Worlds"** (beta). Compute shaders: `gpu.buffer`,
`gpu.texture` and `compute.run` put programs on the GPU that draw nothing, for
procedural textures, particle swarms and simulations. Moving worlds cost what
they did before rc37 again, and exported builds draw textures the way Play does.

**v0.117.0-rc37 — "Whole Worlds"** (beta). Solid ground that stays where it is
drawn on a world moving along its orbit, and `floptle check` reporting scripts
that don't compile.

**v0.117.0-rc36 — "Whole Worlds"** (beta). Fog shafts from the sun's shadow
map, many times cheaper, and a catch-up budget that new projects start with.

**v0.117.0-rc35 — "Whole Worlds"** (beta). Terrain collision that no longer
grows with every step the player takes, a cheaper second layer of shared fog,
and `perf.fogPaths` to see which pixels use it.

**v0.117.0-rc34 — "Whole Worlds"** (beta). Pictures a script draws with
`image.new`, node handles that compare equal, a runtime `alignUp`, and a vessel's
`tickPos` that is where its root is.

**v0.117.0-rc33 — "Whole Worlds"** (beta). Fog through plants shared like the rest
of the view, parked craft that sleep in the wind, and `perf.counts().wakes`.

**v0.117.0-rc32 — "Whole Worlds"** (beta). `terrain.stats()` and
`terrain.setBudget()`: what terrain holds in memory, and a budget it keeps to.
Generated worlds take about an eighth less memory.

**v0.117.0-rc31 — "Whole Worlds"** (beta). First-person arms and tools drawn by a
stacked camera are shaded by the terrain around them.

**v0.117.0-rc30 — "Whole Worlds"** (beta). Players can hand a running game their
own files: a picker the game opens, or files dropped on its window.

**v0.117.0-rc29 — "Whole Worlds"** (beta). Planets no longer draw in one flat
colour after a terrain is destroyed during play, and the floating origin
distance is a project setting.

**v0.117.0-rc28 — "Whole Worlds"** (beta). Volumetric fog worked out once for
every four pixels instead of for each one, and craft that sleep with wind or a
thruster on them.

**v0.117.0-rc27 — "Whole Worlds"** (beta). Parked vehicles and light props
that rocked in place fall asleep, and a plane lifting off over terrain costs a
tenth of what it did.

**v0.117.0-rc26 — "Whole Worlds"** (beta). Beta updates as one switch in
the Hub (Settings → Beta updates), and versions listed in the right order.

**v0.117.0-rc25 — "Whole Worlds"** (beta). Craft that come to rest on a
moving planet, cheaper physics near the ground, and a quiet Hub.

**v0.117.0-rc24 — "Whole Worlds"** (beta). Scattered props a game can
find and highlight one at a time, and beams that bow.

**v0.117.0-rc23 — "Whole Worlds"** (beta). A refresh rate that follows the
window, additive scenes that leave the running world alone, and new decals
that wait for their ground.

**v0.117.0-rc22 — "Whole Worlds"** (beta). No more decal stutter on a
streamed world, crafts and parked vehicles that come to rest, and a smoother
take-off roll.

**v0.117.0-rc20 — "Whole Worlds"** (beta). Worlds that arrive without
stalling the frame, planets a built game can generate, shaders that build
beside play, and fixes to scatter queries and JSON numbers.

**v0.117.0-rc19 — "Whole Worlds"** (beta). Saves that never stall a frame or
lose a player's data, a warm-up that prepares a level without crowding it,
and terrain answers that stay true once they say they are final.

**v0.117.0-rc16 — "Whole Worlds"** (beta). Big craft fall asleep where they lie, a profiler that names what a slow
frame did, terrain shadows that update without stalling, terrain answers a
game can trust, cheaper vectors, and spawns a game can spread over frames.

**v0.117.0-rc12 — "Whole Worlds"** (beta). Physics costs a fraction of what
it did for big craft and vehicles on the ground, shader materials draw
together, and `assets.warm` prepares a level before its first frame.

**v0.117.0-rc11 — "Whole Worlds"** (beta). Big batches of terrain edits land
many a frame and under a budget a game can raise, ground streams in wherever
the camera goes, and any node can be destroyed.

**v0.117.0-rc10 — "Whole Worlds"** (beta). Big digs and marks land without
stalling the frame, planets give back the memory they no longer need, wheels
roll freely, and a walker can no longer slip through a narrow post.

**v0.117.0-rc8 — "Whole Worlds"** (beta). Projects upgrade themselves to
keep their look, script suggestions fit what you are typing, every body size
follows its node, and rivers, rock belts and irregular rocks arrive.

**v0.117.0-rc7 — "Whole Worlds"** (beta). Models in any common format
convert themselves with every map in place, a mesh becomes a tumbling physics
object in one step, big planets hold only the ground near you, and scripts
keep running on a busy machine.

**v0.117.0-rc6 — "Whole Worlds"** (beta). Craft fly low without dragging the
frame down, grips and gravity hold on a moving planet, big worlds load and
land without stalling, and scattered plants sway like the plant.

**v0.117.0-rc3 — "Whole Worlds"** (beta). Water to float on and drift with,
shaders that read the scene behind them, wind that carries smoke and bends
plants, planets that save only what you dug, and craft that keep their place
and their hinges on a moving world.

**v0.117.0-rc2 — "Whole Worlds"** (beta). Planets several times the size
generate in seconds, with mountain ranges, rivers, lakes and climates, and
ground near you is drawn the way it collides. Wind and lightning for scripts,
scattered props that keep their model's look, craft that articulate with
hinges, pistons and gripping wheels, and meshes and textures a script builds
itself. Models keep their PBR maps and the filtering their files give their
textures, and the sky keeps its sun through the fog.

**v0.116.1 — "Clear Skies"**. A world with air has a real daytime sky that
thins into space as you climb, with no sky shader to write. Fog can follow a
round planet, post shaders get `sceneRay` and `cameraPosition`, a bone you
move reads back where you put it, pictures from `camera.capture` include
scatter, and the tile brush shows the tile before you click.

**v0.116.0 — "Lands On Its Feet"**. A complete 2D engine, out of beta. Pixel
Platformer and Pixel Village templates, Aseprite files as sprite sheets,
Tiled and LDtk levels, square, isometric and hexagonal tile maps with
collision from the art, bodies that collide, turn and join, and 2D lights
with clean shadows, suns and normal maps.

**v0.116.0-rc7 — "Lands On Its Feet"** (beta). Isometric blocks stand in
front of the cells behind them, and light correctly under 2D lights.

**v0.116.0-rc6 — "Lands On Its Feet"** (beta). Moving bodies collide with
each other and can turn, so crates stack, tip and roll. Joints: hinges, welds,
ropes, springs, sliders, wheels and target pulls. Tilesets can be isometric
or hexagonal, and Tiled maps of either import. Particles can bounce off the
level or die on contact. 2D shadows come only from solid tiles, with no
streaks, and 2D lights gain a shadow strength and a height. A 2D camera can
hold a pixel-perfect zoom for your art.

**v0.116.0-rc5 — "Lands On Its Feet"** (beta). 2D bodies can be polygons, and
a Rigidbody added to a sprite is traced from its art: it covers the character,
not the empty space in its frame, and flips when the sprite does. `.woff2`
fonts load anywhere a font goes.

**v0.116.0-rc4 — "Lands On Its Feet"** (beta). A **Pixel Village** template
where you walk up to people and talk: a dialogue box with portraits, choices
and a pixel font, written as a game script you can change. 2D lights shade
normal maps, a 2D light can be a sun, and spot lamps shine cones in 2D.
Sprites 9-slice, `boxcast` and `overlapBox` answer for 2D bodies, particles
keep their emitter's sorting layer, and `.woff` fonts load.

**v0.116.0-rc3 — "Lands On Its Feet"** (beta). Put an `.aseprite` file in
the project and it becomes a sprite sheet with a clip per tag, rewritten every
time you save. Tiled and LDtk levels import with their layers, flips and
objects. Drop down through one-way platforms with `node.dropThrough`, and find
routes across a tile level with `tm:path`. The 2D camera looks ahead and keeps
to rooms. `scene.load` fades between scenes. The Image tab gains per-frame
holds, tags and a wider onion skin.

**v0.116.0-rc2 — "Lands On Its Feet"** (beta). A **Pixel Platformer**
template, and a tutorial in 🎓 Learn that builds it. One-way platform tiles
you jump up through and land on. Bitmap fonts (BMFont
`.fnt`) work anywhere a font goes. A 2D scene opens in a 2D Scene view, a 2D
camera's limits keep everything it shows inside the level, and screenshots of
a 2D level show its tiles.

**v0.116.0-rc1 — "Lands On Its Feet"** (beta). A 2D box dropped onto a
tile floor lands on it, and Add RigidBody on a Sprite gives it a 2D box its
own size. A spritesheet dropped on a tile layer comes in with collision worked
out from its art. Layers grow as you paint past the edge, and resizing one no
longer moves your level.

**v0.115.0 — "Paints True"** (stable). Drop a spritesheet on a tile
layer's **TILESET** section, or pick it from the list there, and the layer is
ready to paint: the tileset is cut on the grid you drew it against. The Image
tab's pixel pencil paints the pixel under the pointer, a click paints, and a
line keeps its first and last pixel. Ctrl+S saves from any tab.

**v0.114.0 — "Stays In Front"** (stable). A camera can stack other cameras
on top of its picture, so first-person arms on their own layer never clip
into walls. Scripts can build objects out of models at runtime with
`node.model` on a `createNode` Empty and `node:setParent`, `ui.make` rows wrap
into inventory grids, hiding a node hides everything under it, `lookAt`
works under a rotated parent, a `reach` from `lateUpdate` lands the same
frame, a material handle names its project material as `m.source`, and
`floptle shot` draws render targets.

**v0.114.0-rc1 — "Stays In Front"** (beta). A camera can stack other
cameras on top of its picture, each drawing only its own layers over an empty
depth buffer, so first-person arms on a layer of their own never clip into
walls. Set it under **stack** in a camera's Inspector, or with
`node:setCamera{ stack = { 'ArmsCam' } }`.

**v0.113.0 — "Comes Alive"** (stable). A `.flsl` material can move the
surface it is on with `output offset`, so flesh breathes and flags ripple with
no rig, and a rigged model wearing one is animated on the graphics card.
Every file the editor writes keeps its paths relative to the project, so a
project built in the editor opens on any machine. A prop resized every frame
no longer rebuilds its shadow each frame, and running out of video memory no
longer blanks the world.

**v0.112.0 — "Moves With You"** (stable). A game on an orbiting planet
plays as if the ground held still: smoke stays over its spot, marks stay on
the rock, and `spawnEffect` takes a frame to ride, a normal, a scale and a
tint. Smoke can be lit and darkens on the night side, flipbooks can blend
their frames, and heat haze bends the scene. Generated caves are rounded
rock, a pilot no longer flings their own craft, `physics.ignorePair` lets two
bodies pass through each other, and a finger scrolls a list full of buttons.

**v0.111.3 — "Asks First"** (stable). A web game no longer stops on an
iPhone when it takes the mouse or goes fullscreen. Safari on an iPhone has
neither, and the game now checks before it asks, so the same build plays on
a phone and on a desktop. Export your web build again to get it.

**v0.111.2 — "Sharp Mark"** (stable, Hub only). The Floptle mark at the
top of the Hub is drawn larger and shrunk smoothly to the size it is shown
at, so its fine lines no longer break up into dots. The engine is unchanged.

**v0.111.1 — "Says Why"** (stable). A web game that stops while it is
running now shows what stopped it, instead of leaving its last frame on
screen. What the browser's graphics refused reaches the page's log, and the
next visit offers what a run with errors said. A loading level puts half as
much on the graphics card in one frame, which phones have the least room for.

**v0.111.0 — "Make It Yours"** (stable). The editor and the Hub look like
Floptle: a new default theme in the brand's colours and type, and the Hub
matching fopull.com. Twelve themes come built in, from High Contrast to a
moving Galaxy, and you can make your own in Edit ▸ Preferences…, with
pictures and moving backdrops behind any panel. A theme is one
`.floptletheme` file you can share.

**v0.110.0 — "Travels Light"** (stable). A big web game fits on a phone:
its page holds about 0.95 GB where a 384 MB game used to need 2.2 GB, so a
game an iPhone closed while loading now plays. Models load a few at a time,
a shared picture goes to the graphics card once, and the game's files are
held once. A web game that stops says why, and the next visit says it
stopped. A player signed in on the web stays signed in to publish.

**v0.109.1 — "Solid Ground"** (stable). Distant terrain no longer shows caves
through thin rock or slivers of sky where detail levels meet, and its mesh no
longer folds into shards. Sunlight stays out of scaled buildings, a game lit
by stars uses the shadow map, and the map now includes casters off screen.
Shadows beside many colliders cost far less, and a web game starts in Safari
and on iPhone when its page is served apart from its files.

**v0.108.0 — "Knows Who You Are"** (stable). A game server can be sure who a
player is: a signed-in player arrives with a short-lived join token from
fopull.com that names that one server, and `net.identity(peer).verified` is
true. `net.host{ requireVerified = true }` admits only proven accounts. Your
sign-in itself never reaches the server. A closed lobby's code is no longer
handed to a new lobby for ten minutes.

**v0.107.0 — "Fits In Your Hand"** (stable). A browser game can be played on a
phone: `input.touches()` reads every finger, a tap works the game's UI with no
code, and `app.isTouch()` picks the touch layout. ⚙ Settings ▸ Input is rebuilt
so every binding and every setting, the standard controls included, can be
changed in place. A client's input delay no longer creeps up during online
play, and a player on an outdated build is told the join was refused.

**v0.106.0 — "Plays Your Levels"** (stable). `scene.load("user://…")` loads a
level the player downloaded from their own files, with its map beside it, so
community levels no longer go into the game's install folder. A browser game
keeps its mouse after it lets go of the pointer, `camera.capture` draws the
scene's real sky, and an exported game leaves out the editor tools that came
with its packages.

**v0.105.1 — "Keeps You Posted"** (stable). A browser build no longer shows a
black page after Play while the game starts. The loading screen stays up until
the game is running, names each step as it goes, and keeps moving while the
game loads. The engine and the game download on one bar, and a web build
learns about new Floptle Cloud regions without being exported again.

**v0.105.0 — "Plays Anywhere"** (stable). A browser build can play online: it
reaches the web and Floptle Cloud, and joins the same relay lobbies as desktop
players. `camera.capture` photographs the game's own world for a level cover or
a photo mode. An exported game keeps its players' saves, replays and files in a
folder of their own, so installing a new version no longer resets them, and
`user://` paths keep a player's files apart from the game's.

**v0.104.0 — "Ready For Steam"** (stable). An exported game can talk to
Steam: give the project a Steam App ID and the build ships with it. Friends
can invite each other and join from the Steam friend list, a game can see
which DLC the player owns and unlock one bought mid-game, and it can mark its
highlights on Steam's game recording. Vessels collide with each other and with
the people walking on them, `net.send` hands a whole player-made level to
someone who has just joined, `onDestroy` lets a script tidy up after itself,
and a static piece a script moves takes its collider with it.

**v0.103.0 — "Holds Steady"** (stable). A game can hold a steady frame rate:
`app.setFrameCap` holds it to a rate it can always make, and
`app.setDynamicResolution` lowers the render resolution whenever the graphics
card falls behind. Fast bodies stop at the walls they run into instead of
ending up behind them, and shape casts can start from a floor. A camera added
in a `createNode` callback can be read back again, and a bent arm or leg
reaches its target.

**v0.102.0 — "Leaves A Mark"** (stable). Sun shadows can come from a shadow
map: in a dense city it cuts the lighting cost by more than half, and
everything drawn casts, including geometry built with the map tools. Decals
wrap round corners, characters can reach, look and plant their feet, and a
server can load levels as layers every player follows. Voice chat gets reverb
sends, muffling and levelled microphones; terrain flattens are dozens of times
cheaper; and script lines can hide behind the scene.

**v0.102.0-rc1 — "Leaves A Mark"** (beta). Blood, scorch marks and bullet
holes wrap round edges and climb walls with `decals.add`, hundreds at a time
and none of them nodes. Characters can reach for things, look at things and
plant their feet, and controllers get blend states, additive layers, masks and
mirrored clips. A map view leaves the terrain alone, a lowered render scale
stays sharp, a host whose connection blips keeps its lobby, and spawning,
raycasts and terrain edits get cheaper.

**v0.101.0 — "Always Answers"** (stable). A dedicated server that had been up a
while could stop letting anyone in while looking healthy; now it keeps
answering, and if its connection ever fails it reconnects and keeps its lobby.
Re-export and redeploy Cloud server builds to pick it up. Fitted UI text is sized
the way it's drawn, `floptle shot` shows shader-drawn materials and UI,
`floptle check` compiles every shader and reads every model, and surface shaders
can light a normal of their own.

**v0.100.0 — "Keeps Up"** (stable). The beta, promoted. Big levels get
cheaper: changing a value every frame no longer costs the whole scene, characters
on levels built from models cost a fraction of what they did, far-away enemies
can sleep, and hidden characters stop animating. A game that can't keep up plays
in slow motion instead of stalling. `app.setRenderScale` rescues a weak GPU with
the UI kept sharp, every building casts its shadow, and scenes keep paths that
work on every machine. New since the beta: `cloud.get` downloads replays and
shared levels, and `floptle cloud collections` keeps a game's Cloud collections
in the project.

**v0.100.0-rc1 — "Keeps Up"** (beta). Big levels get cheaper. Changing a
camera's field of view or a light every frame no longer costs time for the
whole scene, characters walking on levels built from models cost a fraction of
what they did, far-away enemies can be put to sleep with `script.sleep` and
`node.asleep`, and hidden or off-screen characters stop animating. A game that
still can't keep up plays in slow motion instead of falling to a few frames a
second, and says why. `app.setRenderScale` gives a game a render-resolution
setting with a sharp UI, every collidable building casts its shadow, scripts
can ask where a bone is, and scenes stop saving paths that only work on your
machine.

**v0.99.1 — "Keeps Serving"** (stable). Server builds of any size deploy on
Floptle Cloud: a download gives up only when nothing arrives, and one that is
cut off carries on from where it stopped. A new build that cannot be
downloaded no longer takes the running server, and its players, down with it.

**v0.99.0 — "Ship It"** (stable). The beta, promoted. Signing in to Floptle
stays signed in across restarts, and the Hub and your games share it, while
`floptle run`, `shot` and `exec` play signed out so a test never writes to your
account. A new music track no longer freezes the game, and `audio.preload`
reads sounds ahead of time. A game can show pictures it downloads, a player's
profile picture included. `cloud.*` reads your game's settings and public
boards with no player signed in, and `floptle ship` exports a dedicated server
and uploads it to Floptle Cloud in one step. A restarted server keeps its code
and its players, and managed relays refuse a certificate that does not verify.

**v0.99.0-rc2 — "Ship It"** (beta). Signing in to Floptle now stays signed in
across restarts, and the Hub and your games share it. A new music track no
longer freezes the game: sounds are read in the background, `audio.preload` reads them ahead of
time, and decoded audio no longer piles up over a long playlist. A game can
show pictures it downloads, a player's profile picture included, with
`assets.textureFromUrl` and `cloud.avatar`. `cloud.*` reads your game's settings
and public boards with no player signed in, and `floptle ship` (or ⚙ Settings ▸
Networked ▸ Ship a server build) exports a dedicated server and uploads it in
one step. A restarted server keeps its code and its players, and managed relays
refuse a certificate that does not verify.

**v0.98.0 — "Stays Smooth"** (stable). Exported games with animated
characters run for as long as you play them; they used to slow down, stop
drawing parts of the level and close after a minute or two. Models given to
a node mid-game load in the background instead of freezing the game, and
`assets.preload` loads them ahead of time. A settings screen can turn off
chromatic aberration, lens distortion and film grain, and reset the colour
grade. Sliders fire `onChanged` as they are dragged, the signed-in player is
there from the first frame, and ambient occlusion no longer darkens faraway
ground or shows through fog.

**v0.97.1 — "Square On"** (stable). Rays that hit map meshes and models
report the face they struck, facing back at the ray, head-on or at an angle.
A ray straight down onto a map floor could come back with a sideways normal
before, so wall checks, ledge tops and ground checks on map geometry now read
the same as they do on primitives. Capsules also stand on their feet on map
floors instead of their rounded bottoms.

**v0.97.0 — "Put It There"** (stable). The beta, promoted, with two
fixes: holding **V** snaps in the Model tool too — whole shapes, or just the
selected vertices, onto any corner — and every page of the Docs tab has a
contents column, with guide pages reading top to bottom again instead of
running off the side of the panel. Clicks select what is drawn under the
cursor, the **place** tool sets things down on surfaces, faces extrude into
new objects, and project materials restyle everything that uses them.

**v0.97.0-rc1 — "Put It There"** (beta). Level building without the fuss:
clicks select what is drawn under the cursor, the new **place** tool (key 0)
drags things onto the surface under the cursor, holding **V** snaps a corner
of the selection onto another object's corner, Shift+drag on a face grows a
separate block, and the files under `materials/` are project materials any
map face or model can follow — edited, like every material now, in the
Inspector's own material view. The Assets tab gives every kind of asset its
own colour, with thumbnails for textures and swatches for materials.

**v0.96.1 — "Where You Left It"** (stable). The Hub lists your projects by
when you last opened them, newest first, and **New project** has an
**Include example scripts** checkbox: untick it and the project starts with
only the starter camera's script, and reopening it does not bring the rest
back. From a terminal, `floptle new <DIR> --no-examples`.

**v0.95.0 — "Room For A Friend"** (stable). The multiplayer tutorial ends
with a friend playing: a second slot, a camera that follows the player each
machine steers, the host call behind a key, and the join form the engine
accepts. The 🌐 panel and a build's F1 menu take a Floptle Cloud code as
typed. A rig spawned for a joiner has its body from its first tick;
`net.host` while already in a session is refused with words; the reference
says what a Predicted node's owner sees and that effects and sounds never
cross the wire. In the editor, a click into the viewport takes the keyboard
off the field you were typing in.

**v0.94.0 — "Leaves A Trail"** (stable). The two betas, promoted: particles
that squash and stretch and leave trails behind anything that moves — a
sword trail is one still particle whose trail follows the emitter, or a
`draw.quad` ribbon from a script; the Animating tab's curve view and easing
keys; a spawn that survives a client's scene change; `floptle run --join`
keeping real time, `floptle shot` telling its scripts the viewport, and
`floptle serve` passing every flag it takes.

**v0.94.0-rc2 — "Leaves A Trail"** (beta). A particle trail can **follow the
emitter**, so one still particle at a blade tip is a sword trail in one
effect asset, and scripts have `draw.quad` for a textured ribbon in the
world. A spawn sent while a client is still changing scenes now arrives when
it has; `floptle run --join` keeps real time; `floptle shot` tells its scripts
the picture is the viewport; `floptle serve` passes every flag it takes.

**v0.94.0-rc1 — "Squash And Stretch"** (beta). Particles gain a **squash**
property — width times, height over, animated over each particle's life —
plus stretch by speed for velocity-aligned sprites and a box emit shape; and
they fade where they meet a floor or a wall. The Animating tab has a curve
view, keys that ease, smooth or hold, rows that open into their lanes and pack
to any height. Underneath, the editor's largest functions are outlines now,
verified pixel-for-pixel against the previous build.

**v0.93.1 — "Clear Skies".** The sky-flicker bug: a straight-edged wedge
of the sky flashing a flat colour for one frame while you looked around. The
renderer built each pixel's ray out to a far plane hundreds of thousands of
units away, at the very edge of 32-bit precision, and for some camera poses
the rounding tipped over along a line across the screen and left the sky
shader without a direction. The ray now stops halfway down the depth range —
the same line, without the cliff. Also: `floptle shot` draws the Sky shader
it always skipped, and gains `--frames`/`--turn` for camera sweeps.

**v0.93.0 — "Feet On The Ground".** The hover that survived two terrain
patches was never the terrain: a physics body under a group node was written
back in world coordinates into a parent-relative position, so its model stood
the group's whole offset away from its own capsule while every collision
measurement read zero. Bodies are written back in their parent's frame now.
With it, everything from the betas: the collider wireframe draws the exact
surface physics uses and the Rigidbody outline the live body; a **collide
with** picker on the terrain node; capsules that stand on their feet and
collide along their whole length; and `floptle shot` draws terrain.

**v0.93.0-rc2 — "Feet On The Ground"** (beta). Terrain collision you can see
and choose. View ▸ Terrain collider wireframe now draws exactly the surface
physics uses, through the node's transform, instead of a coarse field proxy
nothing collided with; the Rigidbody outline draws the live body during Play.
The terrain node gets a **collide with** picker — the drawn surface (default)
or the field. And a capsule collides along its whole length, not just its two
end spheres, so legs no longer sink into a steep face.

**v0.93.0-rc1 — "Feet On The Ground"** (beta). The terrain collider matched
the picture after v0.92.1, and a character still hovered over a rough hillside
— because a capsule's round bottom touches a slope off to one side, bridges a
crease and coasts off a crest, leaving the feet you drew hanging in the air.
Capsule bodies now stand on the ground straight beneath their centre line:
pushed up out of it, held down onto it while standing, following crests and
stairs instead of hopping, with jumps, walls, cliffs and ledges untouched.
Nothing to set. Measured walking around a real project, the feet went from
floating more than five centimetres on one tick in five to within a few
millimetres on nearly all of them. And `floptle shot` draws the terrain now,
which it never had.

**v0.92.1 — "On Solid Ground".** A patch for the terrain collision v0.92.0
promised. It measured distance to the drawn triangles but still decided which
side of them you were on from the underlying field, so a character settled on
the field as before — over a metre off the drawn ground on a large, scaled
terrain. The side now comes from the drawn surface itself; measured on the
same terrain, the gap went from 1.15 units to 0.005. Raycasts land on the
drawn ground too.

**v0.92.0 — "What You See".** Terrain collides against the triangles you are
looking at rather than the field beneath them, so a hillside you can see solid
stops letting you into it and ground you can see under your feet stops dropping
you through. Fog reaches the sky now, weighted to the horizon — pick a colour
darker than the background and it reads as weather instead of as nothing. The
Console keeps explaining itself on the second and every later Play, and a
script the time budget stopped gets another run instead of staying silently
dead for the session. `node.scripts` lists every script on a node as handles.
A held selection lets you click that model's own bones, so locking works with
posing. Any keyframe can **⇥ Hold until next key** on its own. Terrain texture
slots get the editor's real picker and a per-slot repeat scale. Motion blur no
longer leaves a sharp band around the edge of a swinging frame. And the
scripting guide is eleven chapters, in the editor and on the site, instead of
one very long page.

**v0.91.1 — "Your Own Data".** A script reads and writes its own data files:
`assets.readJson(path)` hands a JSON file under `Assets/` to a script as a Lua
value and `assets.writeJson(path, value)` writes one back (`{ pretty = true }`
to indent it), with `assets.readText` / `writeText` for any other text
format. A rhythm chart or a dialogue tree is a file the Asset Browser shows and
the export ships, and a chart editor can be a scene in the game. A missing,
malformed or out-of-project file answers `nil, why` and one Console line.

**v0.91.0 — "In The Picture".** A relay asks the kernel for an 8 MiB socket
buffer and prints what it was given, naming the sysctl to raise when it was
clamped — the default-sized inbox was dropping packets at a hundred players on
a link under one percent used. The relay bench's host fans out to its lobby
like a game host does, prints no ceiling off a step that lost packets or
stalled its senders, and calls bytes bytes. `floptle shot` draws every UI layer
the way the Game view does, so a menu screen can be photographed from a
terminal (`--after` for one a script builds, `--no-ui` for the world alone),
and `node:uiRect()` under `floptle run` answers `nil` rather than four zeros.
`node:material("Head#2"):setShaderParam(...)` / `:setShaderTexture(...)` drive
one part's shader knobs from a script, and read back with `:shaderParam` /
`:shaderTexture`.

**v0.90.1 — "A Face".** The Floptle logo is the app icon: on the editor's, the
player's and the Hub's windows, on the Windows executables, in the Hub's title
bar and About page, and — on Linux — in your application menu, where the Hub
now writes launcher entries for itself and for the editor it installs. Update
the Hub and install this engine from it; the editor's icon comes with the
editor.

**v0.90.0 — "Say Who You Are".** A relay can be handed a real certificate and
picks up its renewal without ending a lobby: `floptle-relay --tls-cert
--tls-key`, the files watched, new connections on the new chain within ten
seconds and every live connection untouched; `floptle-relay-bench --verify`
checks it from outside. A dedicated server that restarts onto a new build keeps
its lobby code — the relay no longer ends the reclaimed lobby, in the same
second, for having sat empty. The fleet agent and the managed relay report the
version compiled into them, the agent forwards which key a running server was
started with, and the game key leaves the world-readable unit file for a
root-only one. `floptle export … server --label` names a bundle, and the
manifest says when it was exported rather than when it was uploaded. Nothing
changes how you write a game.

**v0.89.0 — "Stay In Your Lane".** A script's paths stay inside its project: an
absolute path or a `..` that would leave it resolves to nothing, and the Console
says which rule refused it. A loop without an exit stops the script rather than
the editor — two seconds a pass, half a second on a dedicated server, and the
script that overran is stopped with the budget named until you edit it. `http.*`
from a game reaches public addresses only (the editor's Play still allows
`localhost`, and says so), and `account.*` reaches only the player's endpoints.
A project that arrives with packages inside it asks before they get their
permissions. The editor no longer goes down with the terminal it was launched
from, and the Hub keeps its output in a log file. Every relay — self-hosted too
— refuses the shapes an abuser makes, a host checks what a client sends, a
managed relay is verified by name and backs off when it cannot refresh its keys,
and the last LuaJIT build is gone. Nothing changes how you write a game; it draws
lines a game could previously cross.

**v0.88.2** — **a server that could not keep its lobby code now says so.** When
`floptle serve --lobby-code` asks a relay for a code the relay will not hand back —
reserved for a different game, already in use, or a relay too old to understand
the request — the server was silently given a fresh code, and the players holding
the old one could not join. It now prints a line naming both codes and the relay
it asked, the moment it happens.

**v0.88.1** — **a rollback match was sending state nobody was reading.** Every
peer already simulates rollback nodes locally from the same inputs, and the
receiving side was correctly discarding the positions the server sent for them —
but the server kept sending them anyway, about 43 bytes per rollback node per
frame. Nothing desynced and nothing looked wrong; it just cost an order of
magnitude more bandwidth than it needed to. A real two-player match measured 234
kbps per player before this, and almost all of it was this. Nothing to change in
your game.

**v0.88.0 — "Hold The Line".** Two players fought over a relay for ten minutes,
and three times the host's connection blipped for a few seconds — each time the
lobby was destroyed and the other player was quietly cut off, watching everything
vanish except the sky and the HUD. A lobby now outlives its host's connection by
twenty seconds, the players stay in it, and a host that comes back lands straight
back in the match with the same people. A lobby code can survive a restart too:
`floptle serve --lobby-code` reclaims the six characters your players already
wrote down instead of taking new ones. Joining a server that is still starting up
now waits and tells the player how long, rather than failing. And `net.traffic()`
shows where your bandwidth actually goes, broken down by message kind — worth a
look on any fast multiplayer game, because a `Snapshot` row in a rollback match
means full state is going out where a few bytes of input would do.

**v0.87.0 — "Wide Awake".** A player joining a server that is still starting up
can now be told so, instead of being told the game does not exist.
`net.joinState()` has a new answer, `"starting"`, with words you can put on
screen ("about 20 seconds") rather than a status word you have to translate — and
games already published keep behaving exactly as they do today, no recompile
needed. Nothing sends it yet; sleeping a server and waking it on demand is still
being designed, and this is the half your lobby screen is written against,
shipped early so it is already right when the rest lands. Also: two `floptle
serve` flags that were always real and never written down (`--status-file` and
`--max-players`), and a correction — `--budget` is a bandwidth ceiling in bytes
per second, not a cap on entities per tick, so check the number if you set it
from the old description.

**v0.86.3** — **the fix before it, finished.** A dedicated server learned to
report where it is actually reachable in 0.86.2, because one hosted through a
relay listens on no port at all while the address published for it claimed
otherwise. The agent that runs your server on a region read that and dropped it,
so the correction reached an operator at the machine and never reached your
game's page. It carries it now, which is the difference between a published
address that means something and one that was guessed.

**v0.86.2** — **five fixes, four of them from running a real game on a real
server for a week.** The biggest is one nobody could have reported: the player
who *joined* a rollback match was quietly getting a worse game than the host,
with every one of the host's actions arriving as a correction, on a perfect
connection, because the two machines never started counting from the same
moment — the joiner banked its whole scene load and spent it at once, landing up
to eight steps ahead for the rest of the match. Both machines agreed about
everything throughout, so it only ever read as "rollback feels worse for my
friend than for me". On the Cloud side, a server whose relay restarts now comes
back by itself instead of silently handing out a lobby code that turns everybody
away, an empty dedicated server has stopped counting itself as a player (it was
spending one of your plan's slots and telling the twentieth player a
twenty-player game was full), and shipping a server is one command now — name
the output `.tar.gz` and you get the file you upload, with no tar step in
between.

**v0.86.1** — **a patch for two things a live server showed us within an hour of
0.86.0.** Changing a dedicated server's scene, player cap, tick rate or port now
actually reaches the server: the region would write the new configuration and
leave the old process running, with nothing to say it had been ignored, so the
change would appear to have worked and would take effect at some unrelated
restart days later. That gap is also why 0.86.0's status fix needed a server
restarted by hand before it did anything. And a dedicated server now reads its
Floptle Cloud game key from `FLOPTLE_GAME_KEY`, which is the only way a service
manager can pass one without putting it where every process on the machine can
read it.

**v0.86.0 "Room For One More"** — **the two moments where a
multiplayer game meets other people.** A dedicated server on Floptle Cloud now
reports who is playing it, how long it has been up, and the six-character code
people join with — it had nowhere it was allowed to write that down, so a server
could run all day while its page showed no players and no code to give anybody.
A bundle now arrives with all of its files: one that was readable only by you on
your own machine used to reach the server unreadable, and the server ran without
it, quietly missing its input bindings or a handful of scripts. That is fixed for
bundles already uploaded, not only for the next one. And a game that fills up
reads as the good news it is: the friend who cannot get in is told the game is
full and to try again in a minute, with no plan, number or price page in sight,
while you are told once — with the number, the fact that nobody playing was
disconnected, and where to raise it — in the editor console, in a server's
output, and through `net.notice()` for your own lobby screen. A Floptle Cloud
game key now goes in **Project settings ⏵ Networked ⏵ Game key** rather than into
a file by hand, hosting on the cloud without one says so before anything touches
the network, and exporting a server bundle from a beta engine is refused with the
reason instead of becoming a deployment that will not come up.

**v0.85.0-rc6 "Web World"** (beta channel) — **the things you could not
previously check.** `floptle run` could already host a real multiplayer session
with no window and no GPU, but nothing could join it, so everything only true
across the wire needed a second machine or a person clicking in the editor.
`--ghosts 2` now joins that many headless clients and reports how many
replicated nodes each one was *actually sent* — which is what finally makes
`net.setRelevant` checkable, since the cheat-resistance of a hidden-role game is
defined by what a client is not sent. `--join` puts your own scripts on the
client side of a real connection, and the bad-link simulator reaches all of it.
`floptle shot --after 30s` plays a project before photographing it, so a game
that builds its planet, terrain and buildings from scripts is no longer
screenshotted as an empty room — and it is photographed through the camera the
*game* chose. A single node with a Collider and its trigger switch on, over a thousand-triangle
mesh could stall a fifth of your frames by 57 ms while thirty identical props
beside it cost nothing; triggers reject by bounds now, so that flag is usable
again. Text can carry more than one colour: `setTextSpans` tints the bound key
inside the sentence telling you to press it without splitting the line into
hand-placed pieces, and `setGlyphOffsets` moves individual letters after layout
for wobble and per-glyph reveals. A crowd wandering around one place can hold a
`nav.sampler` instead of re-measuring the level on every draw. And the errors
that used to name Lua now name the cause: touching `synced` without a
`replicated` table, and the very tempting `local n = createNode("Stain")`, which
cannot return a node and now says so instead of failing as a nil a line later.
The managed relay also ships as a prebuilt Linux x86_64 binary with its checksum
beside it — it links only the C runtime, so it starts on a server with nothing
installed — and `floptle-relay --help` prints its flag table instead of refusing.
On the **beta** channel — switch in Hub ⏵ Settings ⏵ Channel.

**v0.85.0-rc5 "Web World"** (beta channel) — **a dedicated server, and two
multiplayer bugs that broke the path the documentation tells you to take.**
`net.on` written at the top of a script — the form every example uses — never
fired: the handler was registered and then deleted a few lines later by the
pass that clears the previous version's handlers, silently, so only `net.on`
inside `start` ever worked. And the *first* player to join was served by a host
that still believed it was not the server, so `net.spawn`, `net.kick`,
`net.setOwner` and `net.setRelevant` all quietly refused for them and worked
for everybody after — which reads exactly like a flaky connection and was
nothing of the kind. Alongside those, `floptle-server` is a new binary for
running a world on a machine nobody is sitting at: it is the same tick the
editor runs when you press Play, not a smaller copy of it, and it starts on a
minimal Linux server image with nothing installed. `--max-players` turns away
the next arrival without dropping anyone already playing, and `--status-file`
writes what the server is doing every five seconds. Stopping one is no longer
indistinguishable from a crash — every player is told the world is going away
before it goes. On the **beta** channel — switch in Hub ⏵ Settings ⏵ Channel.

**v0.85.0-rc4 "Web World"** (beta channel) — **the second beta: everything in
rc3, plus nine fixes found by going back over the release before promoting
it.** Four of them were real problems. A package's scripts did not load in an
exported build, so a node with a package script on it did nothing and nothing
was logged — export again and it works. A player who missed a run of speech
(muted, out of a proximity list, or stalled for a second) never heard that
speaker again for the rest of the session. `net.setRelevant` — the hook a
hidden-role game uses to keep one player's position from another — withheld
nothing at all unless interest management was also on, while reporting that it
had worked; it holds either way now. And a browser that could not run your game
showed a black page instead of the message explaining why. Alongside those:
`Esc` releases a captured cursor in a build and a click gives it back (in a
browser too), the package catalogue no longer refuses every package on a beta
engine, a mistyped `allow` list is refused instead of being read as an empty
one that admits everybody, and an account with no display name no longer
reports its owner's **email address** as their player name. Some Hierarchy and
Inspector work that shipped earlier in this series is written up at last:
drag-to-edge scrolling, folders that spring open under a drag, whole-row drop
targets that colour green or red before you let go, and a lock on the
Inspector's name row that holds your selection while you click around. On the
**beta** channel — switch in Hub ⏵ Settings ⏵ Channel.

**v0.85.0-rc3 "Web World"** (beta channel) — **your game runs in a browser
now, and players can talk to each other.** File ⏵ Export Game… has a Web (browser) target: it stamps
a folder you serve, with a loading bar, a Play button and your project packed
into one file the page downloads. Same scenes, same scripts, same renderer —
saves go to the browser's storage, sound starts on the click browsers require,
and WebGPU is the requirement (a browser without it says so rather than showing
a black canvas). Voice chat arrived alongside it, and a speaking player is an
ordinary voice in your mixer, so proximity, falloff, buses and effects all work
on it for free — `voice.source(peer):setTrack("Voice Monster")` is the whole of
turning the killer into a monster. Replication learned to send a whole rig
rather than a lone node, a server can now decide who is told what
(`net.setRelevant`, line-of-sight occlusion) and who may join at all
(`net.kick`, `net.identity`). Underneath all of it, an exported build is finally
a player rather than the editor in disguise: **51.2 MB down to 29.9**, and
builds stopped shipping the 45 MB of `.fbx`, `.blend` and `.uasset` files
nothing could ever open. Large projects should read the note on download size
before planning a web release. The first playtest already paid for itself:
models referenced by their full authoring path drew on the machine that made
them and nowhere else, and both the export and the player now put such a
reference back on the project's own copy; and every scripted `spawn()` in a
browser build silently did nothing, because a bundled file has no modification
time and the prefab cache read that as no file. Browser audio fluttered, and
once it started it never recovered, because the queue of sound waiting to be
heard could fall behind the clock and never catch up; the browser build
schedules its own audio now and a stall costs one gap rather than every gap
after it. This one is on the **beta** channel
while the browser half gets played properly — switch to it in Hub ⏵ Settings ⏵
Channel.

**v0.84.2** — **a performance patch, and a large one.** Every scripted node was
costing the engine about 4.5 KB of memory a frame before your script did
anything at all: the `node` table each hook is handed was being read back the
slow way, ten fields at a time, three passes a frame. It now costs 375 bytes, so
`floptle run --alloc` finally reports your scripts rather than the engine's — on
the first-person game these numbers come from, 478 KB a frame became 48. Asking
a mesh collider how far a point is from its surface used to search a fixed block
of 125 cells however close the answer was; it now stops as soon as it can prove
nothing else is nearer, for the same answers and about a fifth of the work.
Together those took that game's frame from 6.4-7.6 ms to 3.5-3.7. The **⏱**
panel and `perf.ms("scripts")` were timing only the hooks and none of the work
to reach them, which is how the first of those hid for a release — `scripts` is
the whole pass now, `perf.ms("mirror")` is the scene sync inside it, and the
buckets account for 99% of a scripted step where they accounted for 34%. Nothing
to do on upgrade.

**v0.84.1** — **the clean-up behind the new Lua.** `floptle run --alloc` now
lists which scripts a frame's allocation comes from, largest first, with what
falls outside any hook as its own line — because a shipped game that switched
its vector to `fast` moved its allocation by 2%, and nothing could say where the
rest was. `floptle run --seed N` pins `math.random` and `rng()` so two runs of a
game that re-randomises itself are the same run and can be compared. A script
with only `fixedUpdate` is warned about a stale param again, `net.*` refuses a
`vec3` by name and says what to send instead, **Script vec3** has moved into a
new **Scripting** section of ⚙ Project Settings, and `floptle lint --vec3` no
longer skips a binding that shares its line with a comparison or flags a node
field named like a local. Nothing to do on upgrade.

**v0.84.0 "Half The Time"** — **the performance release.** A game reported at
10–15 fps on a 2017 laptop was not waiting on its graphics card: the picture
cost under two milliseconds, and the rest of the frame was the engine getting
ready to run scripts. A script now pays only for the hooks it defines, `params`
is built when it changes rather than on every call, the scene mirror your
handles read from is refreshed rather than rebuilt when only positions moved,
and mesh colliders have a size so they stop being offered to every body every
tick — a level of sixty scripted nodes went from 12.5 ms of CPU a frame to
6.4. **F11** and **Alt+Enter** toggle fullscreen in every exported build with no
code on your part, and `app.setFullscreen` / `app.fullscreen()` give a Video
tab the real state. Underneath, scripts run on **Luau** now instead of LuaJIT:
the 60-upvalue ceiling is gone, a runtime error names the typo and quotes the
line, and `goto` no longer compiles. With it comes a choice of vector — **Script
vec3** in ⚙ Project Settings: `exact` (64-bit, mutable, every project that
exists today) or `fast` (32-bit, immutable, no allocation, new projects), with
`floptle lint --vec3` listing what a switch would take. And three flags answer
"where does the frame go" without a window: `floptle run --timing`, `floptle
run --alloc` and `floptle shot --timing`.

**v0.83.0 "Ship It Whole"** — **an exported game now contains everything it
renders.** A script that swaps a model at runtime — `node.model = "…"`, the
ordinary way to make one pickup node serve every item in a game — worked in the
editor and quietly drew nothing in a build; so did mesh colliders, mesh shadow
occluders and the navmesh bake, giving walls you could walk through and shadows
that never fell. Project-relative paths are read against your project now,
wherever the game was launched from, so re-exporting is the whole fix. Three
pieces of editor furniture have stopped shipping with games too: the red PLAY
banner, the "Esc — free the mouse" hint, and the no-active-camera warning.
Games can also open Steam's Shift+Tab overlay themselves and hear when the
player opens or closes it — `steam.openOverlay`, `steam.openInviteDialog`,
`steam.onOverlayChanged` — enough to pause a single-player game while somebody
reads their messages. And there is a new follow-along project that takes the
platformer onto two machines.

**v0.82.0 "Way Out"** — **your main menu's Quit button works.** There was no
way for a script to close the game, so that button was drawn dead or not drawn
at all; `app.quit()` ends it — an exported build closes with your `save.*` data
flushed first, while the editor stops Play instead so a game under test cannot
take your unsaved work with it. A Video tab is possible too: `app.setVsync`
("On"/"Adaptive"/"Off"), `app.setRetroHeight` — which in a pixel-art game is the
resolution a player means — plus `app.title()` and `app.version()` for the top
of a menu. A setting changed this way lasts the session and Stop puts it back,
so persist the player's choice with `save.*`. A `project.ron` that will not
parse now names the line rather than silently opening the project with default
settings, and `perf.scripts()` has stopped attributing whole-frame stalls to
scripts that have no `update` in them.

**v0.81.0 "Still There"** — **your bake is there when you open the project.**
Bake a Nav Mesh, save, reopen, and it was gone — never loaded, though the file
had been beside the scene the whole time, and nothing said so. Light Probes had
it too. Launching the editor on a project now loads both, as does a scene a
script switches to mid-game. And a query hit says what it is made of:
`hit.material` is the material slot a `raycast`, `spherecast`, `capsulecast` or
`overlapSphere` actually landed on, so a footstep can tell one building's
floorboards from its grass — `raycast` names the node it hit for level geometry
now too, which it never did. `floptle vfx --effect Sparks` renders a particle
effect to PNGs across its own timeline with no window, tiled into one contact
sheet through a camera that does not move between frames.

**v0.80.0 "Mind The Gap"** — **characters stop treating every ledge as a
wall.** The navmesh works out for itself where they can drop down and jump
across, from the shape of your level: two new numbers on the Nav Mesh node —
**drop height** and **jump distance** — and a real 23,000 m² level came back
with 651 drops and 55 jumps where it had none. A character that does not leave
the floor refuses a whole kind of crossing with
`filter = { canJump = false }`, and `agent.linkKind` says whether it is on a
fall, a vault or a ladder. The overlay is coloured by what a character can
actually reach rather than by how the bake grouped the floor, links are drawn
as arcs whose shape is the crossing, and agents follow the same curve. Scraps
of walkable ground too small to stand on are thrown away — that level went
from 494 separate pieces to 156. Turning gizmos off no longer leaves the
navmesh frozen on screen, big levels draw far less of it, and
`floptle bake nav` bakes one with no window and no graphics card.

**v0.79.0 "Out Loud"** — **when a script asks for something that isn't
there, the engine says so.** A script filed in a folder now answers to its
own short name, so `node:getscript("playermovement")` finds
`scripts/forgery/playermovement.lua` instead of quietly returning nothing.
`node:getChild`, `getParent`, `getScript`, `getComponent` and `getSorting`
are spelled like the rest of the API (the old lowercase spellings still
work), and mistyping any other node call now names the one you meant.
`findTagged("enemy")[0]` explains that lists start at 1 rather than failing
a line later. Lookups that find nothing name what IS there, a script that's
attached but switched off says so, `log` and `print` no longer print twice,
and a dedicated server prints them at all. Items attached to a bone stay put
wherever you file them in the Hierarchy, and selecting a part of a model
opens that part's material and closes the rest.

**v0.78.0 "In Good Company"** — **a script can see who's on Steam with them,
and let them know what you're up to.** `steam.friends()` returns the local
user's friend list — each entry's name, online state (`"online"`, `"away"`,
`"busy"`, `"snooze"`, `"looking to trade"`, `"looking to play"`,
`"invisible"`, or `"offline"`), and whether they're currently playing this
same game. `steam.setRichPresence(key, value)` sets a status line friends
see on your name in their own friend list, `steam.clearRichPresence()`
clears it, and `steam.friendRichPresence` reads a value a friend's own game
has set for them. Not in this release: group/clan membership (Valve's own
current toolkit for this engine doesn't support it) and actually inviting a
friend or reacting to one — this release is about seeing and being seen,
not joining yet.

**v0.77.0 "Well Earned"** — **achievements, stats and Cloud saves reach
Lua.** `steam.unlockAchievement`/`clearAchievement`/`achievementUnlocked`
cover unlock/clear/query, `steam.achievementGlobalPercent` is the share of
players worldwide who've earned one, and `steam.achievementName`/
`achievementDescription` read Steam's own localized text for it.
`steam.statInt`/`setStatInt` and `statFloat`/`setStatFloat` cover int/float
stats — every write queues locally and reaches Steam on an automatic batch
(or `steam.flushStats()` right now), and a failed send is never silently
lost, just retried on the next batch. Every write answers `ok, err`, and
`err` names the actual problem — a mistyped achievement ID says so.
**Cloud saves**: `steam.cloudWrite`/`cloudRead`/`cloudDelete` for the
basics, `cloudFiles()` to list what's stored, `cloudFileExists`/
`cloudFileTimestamp` to check before you read, `cloudForget` to stop syncing
one save without losing it, and `cloudEnabled`/`setCloudEnabled` for the
per-game toggle (the account-wide one stays the player's, same as anywhere
else). No built-in save-conflict resolution — `cloudFileTimestamp` is there
so a game can compare it against its own local save and decide what
"newer" means for itself. **`steam.uiLanguage()`, `steam.isSteamDeck()`
and `steam.isBigPictureMode()`** cover the basics of knowing where you're
running. Not in this release: average-rate stats, achievement-progress
notifications, achievement icons, and Cloud storage-quota numbers — real
gaps in what Valve's current toolkit for this engine supports, not
oversights.

**v0.76.0 "Who You Are"** — **the first slice of Steam support: a script can
check whether the game is actually running through Steam, and who's signed
in.** Set a Steam App ID in ⚙ Settings ▸ Game and `steam.available()` turns
`true` for `floptle run --steam`, `floptle play`, or an exported/served
build — everywhere else (the editor's own Play-mode preview, no Steam client
running, no App ID set) it's `false`, never an error. From there,
`steam.personaName()`, `steam.localUserId()`, `steam.onPersonaChanged()`,
`steam.buildId()`, `steam.installDir()`, `steam.betaName()`,
`steam.isFamilyShared()` and `steam.isCybercafe()` cover who's playing and
what build they're on. No App ID yet? `floptle run --steam` still works,
falling back to Valve's public test app so trying it out needs no partner
account. This is the foundation, not the whole of Steam — achievements, the
overlay, cloud saves and the rest are still ahead. **Posing a bone no longer
buries the model in lines** — the fix in the last release only covered
selecting the Armature row itself; selecting an ordinary bone under it,
which is what posing a character actually means doing, still drew the full
fan. Every bone now draws and clicks cleanly on its own, whatever's selected.

**v0.75.1 "On Purpose"** — **a freshly placed Shader Graph "combine" node can
be wired right away.** It used to show a single locked-looking value with no
way to reach its individual lanes, so building a `vec4` from separate values
meant hand-typing the shader as text; each lane is its own wireable input
from the moment the node appears. **Selecting a rig's Armature no longer
buries the model in bone lines** — clicking that row used to draw every bone
as a solid, clickable fan reaching out from one point, making it hard to
select the bone you actually meant to pose; it now draws faint and dashed
for context only, and the Armature is reselected by clicking its own handle.
**The Gizmos menu got an "All off" button** next to "All on".

**v0.75.0 "Own Look"** — **a part of a model can finally wear its own
shader.** Giving one part its own material and picking a custom shader for
it never actually took effect — the part kept its plain look regardless, and
the shader panel got stuck reading "compiling…" forever; it now compiles and
draws correctly, independent of whatever the rest of the model wears. **Two
Inspector panels stay fully on screen**: a slider's caption — bounce,
friction, radius, and dozens more, most visible in the Rigidbody component's
stack of sliders — could run past the edge of a narrow panel instead of
shrinking to fit; it now elides the same way every other label already did.
**New shader math**: `lerp`, `inverseLerp` and `remap` for turning one range
of values into another, `rotate2D` for spinning a UV without hand-building a
matrix, and `refract` alongside the existing `reflect`.

**v0.74.1 "Second Look"** — **four tools that check what's actually happening
told the truth a little less often than they should have.** `floptle shot`,
the command-line screenshot tool, skipped a level's map-tool geometry
entirely — walls, floors and ceilings vanished, leaving props and characters
floating over an empty room; screenshots now match what you'd see playing
the level. **The editor tells you when a scene has too many lights**: only
sixteen point lights can shade at once, always true and now said out loud,
with a warning naming the count instead of quietly picking sixteen and
staying silent about the rest. **`perf` counts you can trust** — the
scripting API for checking your own frame cost could answer `0` for draw
calls and lights even while the game ran normally, because part of the count
wasn't kept for every view; those numbers reflect what's on screen now, in
the editor and from the command line alike. **The editor knows when your
display is the slow part**: on some machines a scene costing almost nothing
can still show a low, flat frame rate because of how frames are being
presented, not because anything in your project is slow — the performance
panel and the console can now tell the two apart and name the setting to try.

**v0.74.0 "Rest Easy"** — **a settled room stops costing what a falling one
does.** Two hundred ordinary props sitting completely still could cost the
whole frame budget several times over, because nothing ever stopped paying
for them — a prop that hadn't moved since the level loaded cost exactly what
one mid-flight did. A body that's been slow enough for long enough now goes
to sleep and stays cheap until something actually touches it: a moving
platform, a script writing its velocity, or its ground vanishing out from
under it. **A streamed level finishes its first navmesh bake**: automatic
rebaking used to wait for the level to hold still and then sometimes never
notice that it had, so dragging a wall and waiting didn't reliably produce a
fresh navmesh — it does now. **Water reacts the moment it's there** — a pool
spawned, moved, or resized mid-session used to take a frame or more to reach
the physics solver; it's rebuilt every frame now, and a `WaterVolume` can
carry its own Material for a specular look of its own, exempt from retro
dithering if you want. For package authors: **`tilemap.of(id)`** hands back a
read-only look at a level's tilemap — grid size, tile size, tileset, and
per-cell lookups — and the **Browse tab now shows a package's declared
permissions** before you install it, not only after. Also: `find("Lighting")`
used to always come back empty; it doesn't any more.

**v0.73.0 "Straight Answer"** — **the editor stops under-reporting and
under-doing.** **Your bakes are still baked when you come back**: a navmesh you
baked was gone next time you opened the project, so baking a level felt like
something you had to redo every session. The file was on disk beside the scene
the whole time — opening a *scene* loaded it, opening a *project* did not ask
for it, and the same was true of baked lighting. Both load with the project now;
open your project and the bakes you already made come back. **The frame counter
tells the truth**: a scene that plays like a slideshow could report hundreds of
frames a second — a real capture of 21 fps read as 481 — because the counter
averaged the *rate* instead of how long frames take, which drags the number
toward the fast frames and flatters exactly the stuttering it should expose. The
title bar now carries a **1% low** beside the average, which is the number that
matches what a stutter feels like. The **⏱ Frame cost** panel gained a *frames
arriving* line that says what your display is really doing, and says so when the
engine's frame-timing smoothing cannot apply — it used to switch itself off for
a whole session in silence. **Mouse look is smooth above 240 fps**: the camera
was jittery at exactly the frame rates where it should have been smoothest,
because a mouse axis stopped cancelling frame time exactly past 240 fps and the
unevenness went straight into your view. Also: **setting a collision layer
applies to everything you selected** rather than to one node, as one undo step,
with a **— mixed —** reading when the selection disagrees — and changing the
layer on a node with children now asks whether the children come too, because a
collider usually hangs under the node you just changed.

**v0.72.1 "Wear It Well"** — **materials on models, sorted out.** A Material you
put on a model now **replaces** what the model came with — every part, textures
included — instead of leaving it wearing its old picture while the colour and
the emissive quietly took effect. That is what the component is for: *this whole
thing is made of THIS*, and a model that already looks right needs no Material
at all. To change one part, there is now a script route:
`node:materials()` says what a model's parts are called and
`node:material("Clothing").texture = "art/shirt.png"` dresses them — the whole
basis of a clothing system, and a material's fields read back now instead of
answering nil. **A model's own textures can be taken out of it**: ⬇ Extract
textures writes each material's image beside the model as a PNG you can paint
over, point anything at, or draw a costume on top of — a `.glb` keeps its images
inside itself, where nothing else could reach them. **A tint** is the other half:
`node:setTint(color(1, 0.3, 0.3))` multiplies over everything a node draws and
keeps its textures, which is what a hit flash, a team colour or a ghosted
placement preview actually wants. Also: **flipping a sprite is one line**
(`node:sprite().flipX = mx > 0`), an options table written as a list is refused
instead of doing nothing at all, `floptle shot` stopped photographing models in
the textures they were imported with and planets before their ground arrived,
and `floptle run` reports the time it actually simulated. On upgrade, check any
model with a Material on the node — it now wears it.

**v0.71.0 "Nothing Left Open"** — **the command line's loose ends, closed.**
`floptle bake gi` no longer opens a window: it said "and exit" and did the
opposite, so on a build machine with no display it did not bake at all; it now
runs the same bake the editor runs, back to back, and writes the result beside
the scene (`--bake-gi` is unchanged and still opens the editor). **`floptle
serve`** runs the dedicated server, the same one `floptle-runtime --server`
runs, refusing a scene with no Networked nodes rather than serving it empty.
**`floptle doctor`** says whether a machine will run the commands that need a
screen — and it answers by *building* the renderer rather than by asking the
adapter what it supports, because those are different questions. Also:
**animating a sprite's frame works** — recording keyed the material's frame
number while a ▫ Sprite draws its own, so every key was right and the picture
never changed; clips you already recorded start working. **The renderer builds
on OpenGL now**, where two shaders sampled one texture with two samplers and the
renderer could not be created at all — worth another try if Floptle would not
start on your hardware. **`floptle check`** notices a spritesheet grid that
disagrees with its texture's import settings, and **`floptle shot`** stopped
leaving baked global illumination out of the picture. Nothing to do on upgrade.

**v0.70.1 "From The Terminal"** — **Floptle has a command line.** You can find
out whether a project loads, whether it runs, what it looks like and what is
inside it — and change it correctly — without opening the editor, which means
your CI can do those things and so can an AI assistant working in your project
folder. `floptle check` loads every scene, prefab, effect and material and
reports every reference that does not resolve; `floptle run --frames 120` plays
the project with no window and reports every warning, error and `print` with its
file and line; `floptle shot` renders one frame to a PNG through the editor's own
path, post-processing and all; `floptle inspect` reads a project or one node;
`floptle exec` runs a Lua file against a project through the editor's own
scripting API; and `floptle api` searches every name a script can call.
`floptle help --json` publishes the whole surface — arguments, exit codes, and
whether a command needs a display or writes to your project — generated from the
same table the parser is, so it cannot go stale. Every flag that worked before
still works. New projects are scaffolded with an `AGENTS.md` telling an assistant
what exists. Also in this one: **a lit sprite draws one frame, not the whole
sheet** — with 2D lighting in the scene, a ▫ Sprite on a spritesheet drew its
correct frame *and* a squashed copy of the entire sheet on top of it, and the
same reading decided which pixels of a sprite block light, so its shadow was cast
by the sheet rather than by the frame you can see. That is the other half of the
spritesheet fix in v0.69.1. Nothing to do on upgrade.

**v0.69.1 "One Whole Pixel"** — **spritesheets now reach the sprites wearing
them.** Slicing a texture in the Assets panel only ever reached the one material
whose Inspector was open, so every other sprite drew the entire sheet stretched
across it and came out sized from the whole image; and on a ▫ Sprite the
Material's cell picker was writing a number the node's draw does not read, so
clicking a frame changed nothing. Both fixed. A **2D camera can snap to whole
pixels** (`pixelSnap`, or the Inspector checkbox), which is what stops pixel art
shimmering when the camera stops between two — and `camera.pixelsPerUnit()`
finally answers correctly under an orthographic camera, where it had been scaled
by a distance that has nothing to do with it. Pinning a **retro width** now
decides the framing rather than leaving the picture squashed inside its
letterbox. **A sprite's own numbers can be keyframed:**
⏱ Animating ▸ ✚ Property ▸ **Sprite ▸ Node** keys `ppu` and `size` for squash and
stretch, the pivot for a crouch, and the flips for a turn — so a whole
turn-and-swing is one clip and none of it needs a script. **Add Component ▸ Type**
finally offers ▫ Sprite, ▩ Tilemap and ▧ Sprite Batch, so you can make a node you
already have into one instead of building a new one and moving the work across.
**Every form panel fits a narrow dock**: ⚙ Settings ▸ Input wraps its bindings
rather than pushing the delete button off the edge, the collision matrix scrolls
sideways, and the ▦ Model tab's per-slot material fits with every section open.
Icons mean one thing each — Tilemap is ▩, Sprite Batch is ▧, Reflection Probe is
◍ — and the **VSCode** stub library knows the whole 2D API, which it did not, so
every `node:setSprite` was flagged as an error while working perfectly. Fixes: a
sprite frame with `hold: 0` never appeared, a capitalised clip filename resolved
to nothing, a texture path saved on Windows found its import settings nowhere
else, an Aseprite sheet whose tags overran it imported quietly short, Y-sorted
nodes at the same height could restack after a reload, and a camera following a
name two nodes shared jumped between them.

**v0.69.0 "Flat Out"** — **a release about making 2D games.** `▫ Sprite` is a
node now: it measures its size in **pixels** against one cell of its sheet, it
flips without mirroring its children, and it has a **pivot** — with a *feet*
button, because a Y-sorted character sorted from its waist walks behind things it
is plainly standing in front of. **Lower on the screen draws in front**: set a
node's sorting mode to *by Y* and the order becomes sorting layer, then order,
then Y — so a drop shadow stays under a crowd and a held lantern stays in front
of whoever is carrying it. **Parallax** is a per-axis scroll factor, which works
under an orthographic camera where moving a layer back in Z does not.
**Sprite animation, from any sheet**: a frame names its own art, so one clip can
use frames from different sheets and from plain PNGs that were never on a sheet.
Right-click a sliced texture for a clip with one frame per cell, right-click an
**Aseprite** `.json` to import its tags as clips with their timing kept, or key a
sprite lane in the timeline beside position and rotation. **Record picks up what
you actually changed** — changing a material's texture with ● Record on used to
write nothing, and materials gained the rest of their surface, so fading one out
is a lane rather than a script. **A 2D camera** follows a node with a dead zone,
smoothing that is the same at 30 fps and 144, world limits and a shake that
composes with all three. Menus are grouped so adding a node is a glance, and
every form panel now shrinks, then wraps, then stacks — drag one as thin as you
like and nothing goes past the edge. For package authors: **`json.array`**, so an
empty list can be sent at all, and **`ed.copy`**, so a panel can have a copy
button.

**v0.68.0 "It Has To Be Clickable"** — **`gui.hasGlyph(text)` tells a package
whether an icon will actually draw.** A glyph the editor's fonts do not have
renders as an empty box, and nothing warns you: the character sits in your source
looking perfectly fine and the button looks broken to whoever opens the editor.
Two that look interchangeable and are not — `✕` and `✓` do not draw, `✖` and `✔`
do. **A painted control can be hit-tested where it is about to be drawn.**
`gui.mouse().inside` used to mean "inside the part of the panel already drawn",
which is the wrong question by construction — a package asks before it draws, so
the pointer was over a region that did not exist yet and the answer was always
no. The effect was a painted button that could not be clicked, most often at the
right-hand end of a row. **`scene.docs(ids, done)` reads any node's full
document**, however many, without touching your selection — renaming across a
level or collecting every user-facing string should not require selecting things
first. And **panels stopped widening themselves**: a row using
`gui.flexibleSpace()` grew a little every frame until it filled the screen, and
never came back. `gui.rightAligned(fn)` is the exact version for a row whose
trailing content changes width. [Full notes](releases/v0.68.0.md)


**v0.67.0 "How Wide Is That"** — **`gui.measure(text [, size])` tells a package
how wide a string will be**, in the same font `gui.textAt` would draw it in.
Painting has never had this: a package laying out a chart axis, a legend, or a
line of prose with one word emphasised places each piece at an `x` it works out
itself, and with no way to ask, the only option was characters × an assumed
width. That is wrong for every proportional face by a little and for an `i`
beside a `W` by a lot, and the error accumulates along the line — so emphasis
lands past the word it belongs to and the right edge goes ragged, which reads as
a layout bug rather than a missing measurement. **And painted text now follows
`gui.font`.** That scope has always set the face for widgets; `textAt` ignored
it and drew in the editor's own type, so a package shipping a typeface could set
it everywhere and still watch its hand-painted labels come out in something
else. Both `textAt` and `measure` follow it now — a measurement taken in a
different face than the drawing is worse than none, because it looks right until
somebody changes the type.

**v0.66.0 "Bring The Model You Have"** — **the Assets browser converts models
the engine cannot open.** Right-click an `.fbx` and pick **⇄ Convert to .glb**,
or just double-click it; `.obj` (with its `.mtl`), `.stl` and `.ply` too. Asset
packs are FBX, scans are PLY, anything out of CAD is STL, and "export it as
glTF first" is fine advice if you own the source file and useless if you bought
the model. The result lands beside the original as one self-contained `.glb`
with its textures inside it — nothing overwritten, nothing else touched. It
**normalises rather than re-encodes**: FBX is Z-up out of 3ds Max and Y-up out
of Maya where glTF is always Y-up; FBX records its own units and most exporters
write centimetres where glTF is metres; correcting handedness (or any mirrored
node) inverts triangle winding, which makes a model invisible from outside and
solid from within; and FBX and OBJ have quads where glTF has triangles. All four
are settled on the way through. A loose `.gltf` is **packed** rather than
converted — it is JSON pointing at three to thirty other files that have to
travel together, and half of them go missing in a zip. The Console gets the
counts and everything that did not come across: animation and skinning are
dropped and *named*, and a file with no meshes at all fails with "there is no
geometry in that file" rather than writing an empty model that opens fine and
shows nothing. Conversion runs off the main thread, so a large character does
not freeze the editor. The engine still loads glTF and only glTF at runtime —
this is the authoring step that gets you there.

**v0.65.3 "What You Picked"** — **a package can read a file's bytes, and a file
the user picked is one it can open.** `ed.read` is text, so a PNG came back as
`nil` — the same answer as for a file that is not there, which is the most
confusing available way to be unreachable; `ed.readBytes` returns the raw bytes
as a Lua string, so `#bytes` is the length and `string.byte` indexes it. And
`ed.pickFile` returns paths from anywhere on the machine while `ed.read` scopes
to the package and the project, so the picker could only ever tell a package the
name of a file it had no way to open. `ed.readBytes` now also accepts anything
the picker handed that package this session: the OS dialog is the permission,
since the user chose that exact file for this purpose. The grant lands before
your callback runs, so reading the file inside it — the obvious thing to write —
is the thing that works, and it is matched on the resolved path so a `..` cannot
walk out of it. Paths you make up are unchanged, and `ed.read` is untouched.

**v0.65.2 "Fill It In"** — **a panel can fill a shape, and a field can be
cleared rather than only set.** `gui.poly` fills a convex polygon in panel
coordinates, which the scene side has had all along as `handles.poly`: without it
a hand-drawn chart filled an area by stacking one-pixel rectangles under it, a
draw call per column, and could not fill a shape that is not a function of x at
all — which a radar chart never is. Fewer than three points draw nothing and an
odd number of coordinates raises, because a flat list is easy to build one short
and a polygon missing its last vertex reads as bad data rather than a bad call.
`json.null` encodes to JSON `null`: setting a field to Lua nil *removes the key*
rather than nulling it, so any API that reads an absent field as "leave this
alone" and a null as "clear it" could be set from a package and never unset.
Decoding stays asymmetric on purpose — a JSON null still arrives as nil, so every
existing `if body.field then` keeps meaning what it did. Both additive.

**v0.65.1 "The Other Corner"** — **a Scene overlay can sit at the bottom of the
viewport, and it can take the full height.** `corner` now takes `"bottomLeft"`
and `"bottomRight"`; the bottom stacks grow upward and are independent of the top
ones, so a package can use both corners on one side without either moving the
other. A row of buttons wants the bottom edge — pinned to the top it sat over the
level every time the readout above it changed height. `fill = true` gives an
overlay the whole column instead, which is what a panel needs to size itself
against the screen rather than against what it has drawn so far: without it,
`gui.available()` reports the content, and a list written into one came out two
rows tall. Both options are additive; an overlay that asks for neither draws
exactly where it always did.

**v0.65.0 "Make Yourself At Home"** — **an editor tool can now look like part of
the editor.** A package gets its own **dock tabs** (`ed.tab`), dragged and split
beside the viewport and remembered where you left them, instead of only floating
windows. Scene **overlays choose their corner, their width, and whether the
editor frames them at all** — `bare` hands the whole look to the package, which
matters because a grey panel slab over the level hides the thing the overlay
exists to annotate. `gui.cursor()` says where the next widget would go, which is
what makes a *list* of painted rows possible: painting used to be anchored to the
panel's top-left, so a second card landed on top of the first no matter how much
space you reserved. `gui.keys()` and a second return from `gui.textField` let a
package tell Enter from Shift+Enter, so a text box can send on one and break a
line on the other. And `ed.pickFile` opens the system file picker, narrowed to
the extensions you name, for packages holding the **Files** permission. Two fixes
land with it: **a project opened from the command line loads its packages** — the
way the Hub starts the editor, where they had simply been missing with no error —
and **a package's saved settings are written when they change** rather than only
on a clean exit, so a crash no longer signs you out. Nothing to do on upgrade;
every existing package keeps working.

**v0.64.3** — **adding a package from a folder works on Linux.** Window ⏵ 📦
Packages ⏵ Add ⏵ 📂 Choose folder… and 🔗 Link folder… closed the editor the
instant you clicked either one: no picker, no message, no crash report, just a
window that vanished — which reads like a broken button rather than like
something going wrong. The system file dialog was being asked for from the thread
that draws the editor, which on a Linux desktop has no way to wait for the
answer. Nothing was left half-done, because the editor stopped before it read a
single file: no stray entry, no partial install. Windows and macOS were never
affected. The editor also keeps drawing now while a picker is open, and the
buttons grey out until you have answered it.

**v0.64.2 "Point It At Something"** — **spot lights**. Add ⏵ ◤ Spot Light and
rotate the node to aim it; the beam runs down the node's forward, the same axis a
camera looks down. Two numbers: the **cone**, as the full angle a real fixture is
sold by, and the **edge**, how much of that cone is falloff — and the edge is a
fraction of the cone, so widening a beam keeps the softness you gave it. A spot
is not a new kind of node, it is a point light you aimed, so everything you know
about lights still applies: the same emitter shapes, the same range, the same
local shadows, the same budget. `spotAngle = 180` turns the cone off again, and
from a script it is the same handle you already use. Nothing in your projects
changes — a scene file is byte-for-byte what it was unless you actually aim
something. **Pressing `F` on a node inside another node** now goes to that node.
It was framing on the position relative to the parent, so selecting a door inside
a building parked away from the origin flew the camera to empty space; anything
unparented always worked, which is why it lasted. And **editor packages** got a
lot bigger: a package can read and write a whole node (`scene.doc`, `scene.set`,
`scene.add`, `scene.setParent`) instead of only reading a summary, read a mesh's
actual **triangles** off a node, a map or a file with `mesh.read` instead of
settling for a bounding box, **ship and use its own typeface**, follow a long
server job live with `http.stream` so a progress bar moves rather than steps, and
take you somewhere with `ed.lookAt(point)` rather than selecting a node in order
to move a camera. `scene.info(id).ui` also says what a UI node actually is —
button, slider, text — so a tool can stop guessing from names.

**v0.63.0 "As Much As You Like"** — if your game builds its own world, it stops
getting heavier the more world there is. Spawning a node used to do work
proportional to how much scene already existed, in four places at once, so a
level that ran fine at the size you tested it stuttered at the size you shipped
it. The same thousand-node chunk now costs **47 ms into a 1,000-node scene and
54 ms into an 8,000-node one** — it was 1.2 s and 8.6 s. A chunk is the same
chunk whatever it lands in, and now it costs the same too. If you built the usual
workarounds — one parent per chunk, rotations baked into prefabs to avoid a
callback, a spawn budget per frame — they all still work and you can start taking
them out. Editor packages also get **`nav`**: the shape of the walkable surface,
what each piece of ground is called, and every query a running script has, so a
tool can read your level rather than guess at it. Re-measuring a navmesh stopped re-reading every
model off disk and decoding all of its textures to answer a question about vertex
positions — one model went from **6.8 ms to 0.02 ms** on a second bake — and a
prop with a static box body now bakes as the box your characters actually collide
with, rather than as its detailed silhouette. And when your level changes shape,
**`nav.rebake(centre, size)`** re-measures one box of it and splices the answer
in, in the same frame — a 32 m chunk costs about the same whether the level
around it is four chunks or sixteen, where a full rebake costs more every time
you widen your streaming radius. Plus two things every package
was writing by hand — **`ed.after`/`ed.every`** for waiting, and
**`ed.randomBytes`** for the randomness a sign-in needs and `math.random` was
never going to be.

**v0.62.1** — sun shadows over a plain floor. Turn them on in a scene made of
meshes — a plane, a character standing on it — and the ground came out crawling
with dark bands: not the shadow of anything, just stripes ruled across open
floor, with no clean edge where the real shadow ended. The shadow ray could not
tell *nothing is in the way* from *I ran out of road*, and both were read as
blocked. It only happened in a scene with **no terrain and no baked level
geometry**, so putting a hill in made it vanish — which is the worst kind of
clue. Fixed; open your project and your floor is even. Nothing to change on your
side, and if you turned shadows down to disguise it, you can put them back.

**v0.62.0 "Out Of The Way"** — drop a crate in a corridor and your characters
walk round it. `nav.obstacle(position, size)` cuts the ground out from under a
box right now, every route through that space is worked out again in the same
frame, and `crate:remove()` gives the ground back exactly as it was. It is for
the job a rebake was never going to be good at: on a 256 m level a full rebake
takes about 460 ms and a crate takes about **0.6 ms**. Both are still here and
they are for different things — put a building down, rebake; put a barrel down,
carve. Nothing is written to your project, so pressing Stop gives your level
back, and **View ▸ Navmesh** draws the holes while your game runs, so a unit that
went the long way round is explained by the picture. In the Scene view, the
little gizmo strip that used to sit in the corner of the *window* — on top of
your Inspector, or your tab strip, or whatever else lived there — is inside the
viewport where it belongs, and **both floating strips can now be dragged
anywhere, docked to any corner, or folded away to a small tab** when they are
covering the thing you are editing. Where you put them is remembered, and neither
ever moves on its own. And 📦 **Packages ▸ 🌐 Browse** has had a pass over its
structure: four sizes of text instead of four unrelated ones, one hairline-ruled
card, monospace for the ids and versions you copy, colour for the four things
that mean something — and **Install is the loudest button on a package again**,
instead of the button for editing a review you had already written.

**v0.61.0 "Once Is Enough"** — bake a navmesh once and it stays baked. It was
always saved beside the scene, but v0.60 changed what that file holds, so every
bake made before it stopped being readable — and the editor reported that as *no
bake yet*, which is what a scene nobody has baked looks like. Now a bake file
says which version wrote it, the Nav Mesh node names the file the bake in hand
came from, and **a bake the engine cannot read is simply made again, in the
background**, because a bake is a function of the level and the level is right
there. Alongside it, a switch for **bake again when the level changes** — off by
default, since a finished level's bake never needs doing twice, and on it watches
what it would bake, waits for it to stop moving, and bakes on another thread, so
a building placed *during* play turns up in the navmesh without a hitch in the
frame rate. A bake made while your game runs never touches your project: press
Stop and your level's own navmesh is back. There is one more silent failure gone
with them — **a Nav Mesh box smaller than your level** bakes perfectly and gives
you a navmesh of one corner of the map, so the bake now says *the volume covers
24 × 32 m of a level that spans 846 × 538 m*, and `agent.offMesh` tells a script
the difference between "it cannot get there" and "there is no navmesh there".
**View ▸ Navmesh** draws your Nav Links where the bake resolved them — cyan for
working, grey for shut, **red for one whose end missed the floor** — and paints
your areas in their own colour. The RTS example scripts pathfind now, and still
work in a scene with no navmesh at all.

**v0.60.0 "Find Your Way"** — your units walk the level themselves now, in three
lines: `nav.agent(node, { speed = 6 })`, then `unit:moveTo(point)`. It finds its
own route, walks it smoothly rather than corner to corner, goes around the units
beside it, slows down at the end, and says what it is doing — and there is no
step function to call, because the whole crowd is advanced for you each frame.
Sixty units through one two-metre doorway all get through. The **✚ Add** menu
has three new nodes: a **Nav Mesh** that bakes what a character would collide
with (tick auto bounds and it measures the level for you), **Nav Links** for
ladders, jumps, doors and lifts — `nav.link("front door", false)` shuts one and
everybody walking to it finds another way, nothing rebaked — and **Nav Areas**
that paint ground as `mud`, `water` or `road` so one bake serves a guard who
takes the road and a zombie who wades the river. A
building placed *during* play still needs a rebake; that is the next piece.
Alongside it: **undo hands you back the node you were editing** instead of
deselecting it, and selecting is now an undo step of its own, so Ctrl+Z retraces
your steps rather than jumping over them (picking never marks a scene unsaved
and never eats your redo). There is a **save indicator at the right of the menu
bar on every tab** — quiet when saved, amber when not, click to save — and it
now reports the *whole* save, so a terrain or paint file that failed to write
keeps the scene honestly marked unsaved. And the blockout in your `maps/` folder
is a real asset at last: select one for a top-down floor plan of the level,
double-click to open the scene that owns it, or **drag it into another scene** to
bring that geometry across as fresh, independent, fully materialled nodes in one
undoable step.

**v0.59.0 "Show And Tell"** — there is a gap between installing an engine and
having anything on screen, and it is usually filled by a grey capsule. The
**Fofighter Sample Kit** is the other thing you could put there: four stylised
characters and a prop, four music tracks, a display face, and a procedural sky
driven entirely by one number — drag `burn` from 0 to 1 and go from a cold void
to a skyline burning. All lifted out of a real game and released **public
domain**, no attribution, commercial use fine. It is in **📦 Packages ▸ 🌐
Browse**, and it contains no code of any kind. Alongside it, the package browser
learned to show a package properly: gallery images are kept at full detail
instead of being shrunk to thumbnail size, **clicking one opens it as large as
your window allows**, an installed package draws its pictures from your own disk
(so a gallery works offline — and you can see your own before you publish it),
and what a package holds is now **counted** — *5 models · 4 audio · 1 shaders ·
1 fonts*, worked out from the files rather than from what it claims. Also fixed:
a package linked from a relative path resolved against wherever the editor was
started from rather than against your project, so the same link worked from a
terminal and silently found nothing otherwise.

**v0.58.1 "Solid Ground"** — a wall you built is a wall the navmesh knows about.
Baking a level made of rooms used to lose walls: some sections blocked, some
blocked in patches, and some were walked straight through, with no pattern you
could act on. A wall has no height — seen from above it is a line — and the bake
worked by asking geometry how high it was over each square of ground, which is
the right question for a floor and a meaningless one for a wall. It now reads
what a piece of geometry **occupies** rather than what it is over, so a wall
records the solid it fills, foot to top, in every square it touches. Walls block
along their whole length at any thickness, including thinner than the cell size;
where they sit against the grid stops mattering; a doorway is a doorway; and the
middle of a thick wall or pillar is filled in rather than left as a patch of
floor stranded inside it. The same for the **Model** tool, imported meshes,
primitives and terrain alike. Ground *thinner* than a cell — a catwalk, a kerb, a
narrow ledge — used to fall between the squares and vanish, and is baked now too.
**Re-bake to pick it up.** Also: the viewport toolbar says **model** rather than
`map`, to agree with the ▦ Model tab.

**v0.58.0 "Plain To See"** — the navmesh now looks like the ground your
characters walk on. It used to draw every rectangle the bake had cut the floor
into, so one continuous room came out as dozens of floating outlines and the
question you were actually asking — *are these two pieces of ground joined?* —
was the one it could not answer. It draws the walkable **surface** now, outlined
only where the ground really ends, with the joins between elevations drawn where
a character can actually take them. Drag **max slope** below a ramp's angle and
you watch the mezzanine come away from the floor it was part of. `nav.*` grew the
rest of the questions: `nav.raycast` (can I just walk straight at it — the
walker's answer, not the collider's), `nav.reachable`, `nav.distance` for how far
it is to *walk*, `nav.onMesh`, `nav.regionOf` and `nav.random`. Packages became a
catalogue that can hold art: a package declares its **categories**, a
**thumbnail** and a gallery, and 🌐 Browse is a filterable grid you can narrow by
what a package holds — has models, has audio, has editor tools — worked out from
the files it ships rather than from anything it claims. 📦 Packages is a dock tab
now rather than a floating window, and the editor remembers your panel layout and
window place between sessions, with **Window ▸ Reset layout** when you want the
default back.

**v0.57.1** — a navmesh could quietly miss the floor: with *fit the box to what
it finds* off, a bake kept geometry only when one of its CORNERS was inside the
volume, so a floor made of two large triangles was thrown away for being too big
while everything standing on it was kept. Re-bake if yours came out patchy. Also,
a reflection probe, a light probe volume and a navmesh all decide
where they apply from a box you could not see, so the only way to size one was to
type a number and reload to find out whether it reached. They draw now, under
**Areas of effect** in the gizmo menu — and a reflection probe draws its fade as a
second box inside the first, because the gap between them is the crossover.
**Sound range** draws too: an inner ring for full volume, an outer one for
silence, and the gap between them is the fade.

**v0.57.0 "Find The Way"** — characters can be told to walk somewhere and they
work out how to get there. Add a **Nav Mesh** node, press **Bake**, and
`nav.path(from, to)` hands back the corners to walk — a straight line across an
open room, one turn around a corner, hugging the inside of the bend the way a
person would. It bakes whatever your character would collide with, so a wall you
build today blocks a path today; narrow it by **layer**, or drop one object with
**Navmesh Exclude**. The bounds size themselves to what they find, so you never
measure a volume by hand. It draws in the Scene view with **a colour per
connected area**, which answers "why won't it walk over there" on sight: two
colours meeting at a doorway means that gap is too narrow for the character it
was baked for. Reviewing a package is now a **button** that opens its page with
the package already picked, and **fopull.com/packages** is a proper catalogue you
can search and sort.

**v0.56.0 "Word Of Mouth"** — anybody can publish a package and nobody vetted it,
so **🌐 Browse now says so** — packages are made and managed by their authors, not
by Fopull — and shows you what people who actually ran one thought. Every row
carries a score and a review count, or **no reviews yet**, which is drawn as its
own thing because a package nobody has got to is not one everybody disliked. Open
**reviews** on a row to read them; each says which **version** it was written
against, because a glowing review of 1.0.0 tells you little about the 3.0.0 you
are installing. **You can review a package once you have it installed and
enabled** — that is the whole gate, and it is the point. The editor now knows your
Floptle account too, because it is **the same account as the Hub**: one keyring
entry shared by the Hub, the editor and every game, so signing in anywhere signs
you in everywhere.

**v0.55.3** — **installing a package is no longer the same as running it.** A
package from the catalogue or a Git URL that asks for anything — the network, your
project's files, your browser — now arrives installed but switched **off**, with
what it asked for on its row, and runs when you tick the box. One that asks for
nothing is enabled on arrival, as before. Listing on the catalogue is automatic, so
that tick is the last point at which anybody looks.

**v0.55.2** — **renaming a scene now takes its terrain with it.** Terrain, the
blockout map, vertex paint and autosaves are all filed under the scene's name, so
renaming the scene used to leave them behind and the scene reopened with an empty
terrain — which looks exactly like a terrain you never made. A rename now moves
all of it, refuses outright if anything would be overwritten, and a terrain whose
data is missing says so in the Console instead of quietly handing you a flat slab.
If this already happened to you, your work is very likely still on disk under the
old name; the release notes say how to get it back.

**v0.55.1** — six additions to the editor API packages use, all found by writing
a real package against it: `gui.helpBox`, `gui.flexibleSpace`, `gui.height`, a
text field that can take the keyboard the frame it appears, a node's **oriented**
extents on `scene.info` (so a tool can tell which way a thing is facing, and
`scene.bounds` is tight rather than a sphere's box), and LuaJIT's `bit` library
for packages that need to hash something.

**v0.55.0 "Bring Your Own"** — Floptle has **packages**. A package is a folder of
tools, scripts and art that anybody can write and share; install one from a
folder, from a repository URL, or from the catalogue in **Window ⏵ 📦 Packages**,
and switch it off again with one checkbox. Every package says up front what it may
reach for — the network, your files, your browser — and you see that before you
install it. Packages can also **add their own tools to the editor**: menus,
panels, overlays pinned in the Scene view, and shapes drawn in the world, with the
scene readable and editable and Ctrl+Z undoing what a tool did. **✚ New Package**
scaffolds one that already runs, and **🔗 Link folder** reads it where you are
writing it so an edit reaches every project at once.

**v0.54.0 "Where The Time Goes"** — a polished surface can finally be a mirror.
Roughness 0 was sharp and everything above it fell off a cliff, so the only crisp
reflection available was the one at exactly zero; the blur now follows the
highlight the surface actually has, and a reflection of something close stays
sharper than one of something far. **Project Settings ⏵ Rendering ⏵ Reflection
detail** gives a probe four times the detail it used to capture, and two mirrors
facing each other settle instead of climbing into a white blob
(**Lighting ⏵ brightness cap**). New **Window ⏵ ⏱ Frame timing** says which part
of a frame is slow rather than only that it is — pointed at a Backrooms-style
interior it found volumetric fog asking every lamp for a full surface-lighting
calculation and using two numbers out of it, and that scene now renders **2.6×
faster**. Children parented to anything that is not a folder no longer disappear
from the Hierarchy when a project is reopened.

**v0.53.1** — the Scene view and the Game view agree again: reflections, contact
shadows, shoreline foam and lamp shadows could be missing from one while working
in the other, and could start working on their own after a resize. And if a small
scene has been running at a stubbornly round frame rate, that is the display
accepting one frame in three rather than the engine struggling — **Project
Settings ⏵ Rendering ⏵ Frame pacing** lets you escape it, and the window title
now shows what a frame actually costs beside the rate, so the two are never
confused again.

**v0.53.0 "Inside The Room"** — three things the renderer could only do for what
was on screen, now done for what is not. Drop a **◐ Reflection Probe** into a
room, size its box to the walls, and every reflective surface inside it shows
that room instead of the sky — a mirror indoors used to reflect daylight through
a sealed ceiling, and there was no setting that changed it. A casting lamp is now
blocked by a wall whether you are facing the wall or facing away from it, with
soft edges that come from how big the lamp is rather than from a knob. And
**Lighting ⏵ glass layers** lets you see through more than one pane at a time, so
a window can have a bottle standing behind it and a fish tank can be six panes
rather than one box.

**v0.52.0 "What You See"** — a polished floor shows the room standing on it, and
a crystal ball shows the room *through* it, upside down. Turn **reflections** on
in the Lighting node and every reflective surface picks up the scene rather than
only the sky; turn **see-through** up on a material and light passes through it,
bent by the index of refraction, frosted by the roughness and tinted by the
material's own colour. Lamps can cast shadows now, per light — a torch in a
doorway used to light the room behind the door exactly as brightly, and there was
no setting that changed it. And the docked Game panel finally shows the same game
the window does: contact shadows, shoreline foam, reflections and lamp shadows
were all simply missing from it, so the small panel you work in disagreed with
the window you test in. The border of editor-view bleed around it is gone too.
Copying a rotation keyframe no longer teleports the object to the world origin,
bones are octahedra you can click anywhere along, and the Model tool grew loop
cut, bevel, ring select, Ctrl+A and Blender-style Ctrl+click path selection.

**v0.51.0 "Ask Once"** — the PS1-era look is a **project setting** now instead of
four checkboxes on every material you own. Project Settings ⏵ Rendering ⏵ Era
artefacts turns vertex jitter, affine textures, vertex lighting and screen-door
transparency on for everything that draws — models, primitives, tilemaps, map
geometry, terrain, characters, including the surfaces that never named a
material at all, which is most of a level. Jitter is offered as named strengths
— **off / pixels / chunky / heavy** — measured against your own pixel
resolution, so "pixels" means the same thing whether you render at 240 rows or
480 and you never have to work out which number suits your target. One thing
worth knowing if you have been staring at a paused scene wondering whether it is
on: jitter is a **snap, not a shimmer**. A still camera on a still object lands
in the same grid cell every frame and holds perfectly still, exactly as the
hardware did — move something to see it. Any material can take **none** of it
(*project artefacts ⏵ opt out*), which is how a first-person weapon or a sky
shell holds steady in a world that wobbles. And every material gained a **fog**
switch: turn it off and that surface draws at its own colour however far away it
is, for the things that are not really in the world at that distance — a
viewmodel a metre from your eye, a backdrop card, a marker that has to stay
readable through the weather. Nothing to do on upgrade; every new setting starts
at the value that changes nothing.

**v0.50.1** — opening a scene whose UI uses a `stage ui` shader killed the
editor before it drew a frame; if you have a custom meter, gauge or instrument
built that way, take this one. It had been broken since the release that made
the scene render in real light — the shader's world-space pipeline was still
built for the window's 8-bit format while the scene it draws into is now HDR —
and you would only meet it once 0.50.0 fixed the textured-menu crash that used
to happen first. Behind it, a change so the next one is not a crash at all:
when the graphics driver refuses a draw, the editor now names it in the Console
and keeps rendering instead of ending the session, and a crash report keeps the
**first** failure rather than the last thing to fall over on the way down.

**v0.50.0 "Show Your Work"** — if you have a project that worked on 0.41.1 and
died on 0.49.0, this is the one to take: a UI element drawing an image from your
project crashed the game on the frame that element first appeared, so any menu
with a logo, a custom button face or an item icon was gone on its first frame.
Open the project and it draws. The rest is the shader graph, which now shows you
what your shader is doing. A **texture slot carries its own image**, picked right
on the node — before this a slot was a name and nothing else, so the slot's
thumbnail, the `sample()` reading it and the final colour all came back as a grey
checkerboard, and the one node whose whole job is to bring a picture in was the
one node you could not look at. That image binds wherever a material leaves the
slot empty, so a texture shader looks right the moment you assign it. A new **▣
focus panel** shows the selected node large with its type, what the op does,
where each input comes from, and how its preview is being drawn — a float is
grey, a vec2 is red and green, an sdf is a distance read-out — which is the
difference between a wall of thumbnails and a picture you can read. **Let a wire
go over empty canvas** and the palette opens there and connects what you pick;
**Ctrl+C / Ctrl+V** carries a chunk of one shader into another, knobs and texture
slots included. Baked lighting finally has a way in: **Add → ☀ Light Probes**,
which shipped in 0.49.0 with no menu entry to create it. And the Shaders tab
stops redrawing every node's preview every frame when nothing has changed.

**v0.49.0 "All At Once"** — everything since 0.41.1, in one release. Materials
have a **Physical** shading model with roughness, metallic and four surface maps,
so metal behaves like metal. The scene is rendered in real light all the way
through and only turned into a picture at the end, which brings a **tonemap**, a
full **colour grade**, **depth of field** with a node to follow and polygonal
bokeh, a **lens** (aberration, distortion, sharpen, denoise, grain), and
**screen shaders** — your own full-screen passes, in order, each one getting the
finished frame plus its depth and normals. Drop a **Light Probes** volume and
press Bake and light coming off a red wall lands red on the floor beside it.
**Fog is lit by the scene**: the sun behind a bank lights it, a lamp carried into
it glows, and a shadow crossing it stays a shadow — which is where beams through
a window come from. A light can be a **shape** — point, sphere, rect, disk or
tube — so a four-metre window lights a wall evenly instead of leaving a hot spot
at its centre. **Contact shadows** put the small dark line back under a foot, in
a seam, behind a bolt, from what is actually on screen rather than from a
capsule. And new in this one: **motion blur** on the camera, **multi-select
editing** (change roughness once for twelve crates and only roughness travels),
**clickable bones** in the Scene view, and **friction that works** — a ramp now
holds a body while `tan(its angle) ≤ friction` and lets go above it, instead of
everything creeping downhill forever. Two things change on their own: physics
friction, and volumetric fog arriving lit. Everything else is off until you turn
it on.

**v0.41.1 "Draw The Ramp"** — tile collision you draw by hand, including
**slopes**. Pick **shape** under TILE and draw the collider onto the tile: click
an edge to add a point, drag to move, right-click to remove, four 45° ramps on a
button. Points snap to the art's own pixel grid, which is what makes a slope
built from several tiles actually meet instead of catching a character on every
boundary — and it collides as the shape you drew, not the box around it, concave
outlines included. Everything under TILE now applies to **every selected tile**:
drag a box, or ctrl-click tiles that are not next to each other, and set the
collision once. The autotile picker got two fixes — its 3×3 neighbourhood diagram
was **upside down**, so a tile answering "more of this group above me" was drawn
and described as *below*, and every shape is now **named** (*"waiting for: the
top-left corner"*). Switching between placing a tile and painting an autotile is
a **brush** row at the top of the palette rather than a side effect of which tile
you clicked. And a rigidbody has a **2D** switch: it keeps its depth, never
drifts out of the layer, still spins the one way a flat object spins — and
collides with the same world a 3D body does, because there is no separate 2D
physics engine to be missing features.

**v0.40.5 "Shine On"** — 2D light is smooth now, whatever else your scene is set
to. Posterize quantizes your **palette**: the set of values your art is allowed
to be. A light is not one of those values — it is a multiplier on whatever value
your art is — and while the quantize was the last thing to touch the frame, the
two were the same setting. That left no configuration that was right: hard
concentric rings, or a stipple that reads as a dither pattern, or no palette at
all. The quantize now runs over your art, before any light reaches it, so your
tiles land on their bands and your lights ride on top. A torch is a soft pool
again and a dark room gets darker smoothly. Nothing to switch on. The same rule
fixes the **vignette**, which is a smooth radial darkening and was arriving as
rings in the corners for exactly the reason a light was — everything
light-shaped, including bloom and ambient occlusion, is downstream of the
quantize now. And **dither the bands** is finally just what it sounds like: a way
to hold a gradient your palette can't. It does nothing to lighting. If you turned
it on to smooth your lights, or squashed a light's falloff into one band to stop
it ringing, you can undo both.

**v0.40.4 "Something In The Way"** — 2D light stops at walls. A light used to
reach the floor, the counter, the shelf and the floor behind the shelf all by
the same distance from the lamp, so what landed on screen was a disc of
brightness with the room drawn on top of it. **blocks light** does what the
Inspector has always said it would: under `auto` a tilemap casts exactly where
it is solid, from the colliders its tileset already declares, so a level's
collision *is* its light occlusion and the cover that stops a bullet is the
cover that stops the light. Nothing is rebuilt when a light moves, and a scene
with no casters pays what it always did. A light also has a shape now — **full
out to** holds it at full brightness before the ramp starts, and **falloff** is
that ramp's exponent — which is how a posterized game lands a whole light inside
one band instead of drawing concentric rings. And the rings that were **the
wrong colour** are fixed: posterize quantized each channel separately, so a mild
warm white at `{1.0, 0.86, 0.62}` — a torch, a lamp, a fire, a muzzle flash —
banded into olive and maroon rings nobody chose and produced no clean brightness
step anywhere in its radius. **PostProcess ▸ step brightness, keep colour**
steps once and carries the hue along; a grey pixel is identical either way.

**v0.40.1 "Give It Back"** — Escape gives you your cursor back during Play, and
this time it stays given. A first-person game takes the pointer, which is the
point of one; getting it back was the problem, because Escape released it for a
single frame and the game's next `update` took it straight back. Reaching the
Inspector mid-play meant tabbing out of the whole application, and clicking back
in handed the cursor straight over again. Now **Escape takes the pointer, a
click on the Game view hands it over**, leaving the window takes it too, and the
Game view says along its bottom edge which of you has it — a grabbed cursor is
invisible, so the thing that tells you how to get it back can't be the cursor.
While the editor holds it your game reads a **neutral mouse**, so tuning a value
in mid-flight doesn't spin the view across to the Inspector or fire a weapon
with every click on a slider. Its keyboard and gamepad are untouched; it's still
playing.

**v0.40.0 "As You Set It"** — the number you typed is the number that reaches the
screen. A tilemap or sprite at **alpha 0.72 was drawing at 0.92** in every 2D
project since v0.38, with no light placed and nothing switched on, because the 2D
lighting pass composited your flat surfaces a second time; opacity is yours again
at every value. **Your own font**, at last: `draw.text` takes one, and
**Project Settings ▸ UI font** sets it for every string that names none — a game
whose UI is a pixel font could not draw a single immediate-mode string in it
before, and the symptom read as bad letter spacing rather than as the wrong
typeface. **UI Layer ▸ text snap** keeps a pixel font on its own cell grid at
window sizes where the layer scale is fractional, which is most of them. A script
can now read and write the **2D base light**, so a brightness setting, a quality
governor and a blackout are all possible — and the rest of the Lighting node came
with it, for day cycles and weather. Three things that were right in the Scene
view and missing everywhere else are fixed: **water draws in the game**, a
**vertex-painted shape is painted in every view**, and **switching a node off now
switches its light off**. And 2D lighting costs nothing until a light of yours can
actually reach something — `perf.counts().flat2d` says how much it is costing.

**v0.39.1 "Only Ever Brighter"** — placing your first 2D light no longer darkens
the scene. The base brightness a flat surface got dropped from full to the 3D
ambient the moment any 2D light existed, so one light took a level to about 12%
and a tileset read as having vanished. The base is now its own **2D base light**
on the Lighting node, defaulting to white — turn it down when you want a dark
room, and a light can otherwise only add. Also: lit tilemaps no longer blink in
and out as the camera moves, and the docs now say plainly that there is no 2D
*directional* light.

**v0.39.0 "Ask The Sky"** — a procedural sky can finally answer to your game.
`setShaderParam` reaches a Skybox's uniforms, so a sky that catches fire during a
cutscene runs on your story beat instead of on a timer; the post chain opened up
the same way, so a cutscene can push a vignette without a second scene. Shaders
got **`atan2`** and the rest of the inverse trig, which is what a radial wipe, a
cooldown dial, a swirl or a skyline around the horizon all need and none of them
could do. Two invisible ceilings became visible: **sixteen lights** reach the
screen and the survivors are now chosen by what they contribute at the camera
rather than by luck, so a torch stops going out for no reason — and **one-shot
effects have a limit**, which matters because a per-frame spawn budget used to
cost twice as much on a 144 Hz monitor. `perf.counts()` reports what each cap
cut. Profiling can see particles and audio at all for the first time. And editing
during Play now tells you it will be discarded, with a copy/paste that survives
Stop so you can keep what you found.

**v0.38.0 "Turn The Lights On"** — 2D lights. Put a PointLight in a scene whose
camera is orthographic and it lights your tiles and sprites with a real falloff,
leaving meshes alone; a surface with no light near it sits at ambient, so a dark
room is dark and a torch carves a warm circle out of it. Each light lists the
**sorting layers** it reaches, so a torch can pass over a background without
lighting it — the one thing every 2D game wants. Every node carries a three-way
**2D light** setting (`auto`, `2d`, `3d`); only `auto` is decided for you, and it
shows you what it decided and why. Normal maps, shadows and height are not in
this one.

Also: an autotile **shape can hold as many tiles as you like** — variants, picked
by where the square is, so a field of grass varies and varies the same way every
time you open it — and **one tile can draw as many shapes as you like**. Assigning
a tile to a second shape used to silently move it off the first. A shape with
alternates is marked ×N, and *Assign preset* reads a whole multiple of its length
as pass after pass.

**v0.37.1 "Where You Left It"** — a scene in a folder now saves back to the file
it was opened from. It didn't: the editor kept only the file's NAME and rebuilt
the path from that, so `scenes/cutscenes/Opening.ron` was loaded and
`scenes/Opening.ron` was written — a different file, at the top of the scenes
folder. Reopen the project and the original came back, so every edit looked
undone. Nothing warned, because nothing failed: the save refuses to run during
Play, logs real failures loudly, and only clears the unsaved marker when the
write succeeds — and the write did succeed, to a file the game never reads.
Scenes sitting directly in `scenes/` were never affected; anything in a subfolder
always was. **No work was lost** — it is all in the stray file, and opening a
project now names any scene that has one, without moving anything, because two
files both plausibly wanted is exactly the choice an editor should not make
quietly.

**v0.37.0 "The View That Is The Game"** — a 2D level draws in the Game view. The
editor works out what to draw twice — once for the Scene view, once for every
other view — and the second one had never learned about tilemaps or sprite
batches, so a 2D game was invisible in the one view that IS the game while the
Scene view insisted the level was fine. It has been that way since the 2D layer
arrived. A tileset now carries its own art instead of describing a sheet it did
not draw: point it at an image and it draws, drop images onto the sheets list to
add more, and the grid is worked out from the filename or the pixel size rather
than counted by hand. Nothing had ever uploaded a tileset's sheet to the graphics
card at all — only Material textures — so the extra sheets added last release
have never worked on their own. Setting up an autotile is now clicking a shape
and then the tile that draws it, one rule at a time, each visible as art; it used
to mean selecting every tile in the preset's own order and pressing one button,
with nothing showing what went where. And painting with an autotile no longer
depends on a checkbox elsewhere in the panel, which when unticked silently placed
one fixed corner piece everywhere. Finally: sorting layers. What draws in front
is a named layer with an order inside it, referenced by name so reordering the
list cannot re-sort a scene, and offsetting what is drawn rather than moving
anything.

**v0.36.0 "In Plain Sight"** — animated characters stop flickering. v0.35.0 moved
skinning onto the graphics card and left the depth pass posing the skeleton from
one frame ago, so it decided the shape of a character standing where they had
just been and the pass that draws them put them where they now are; triangles lost
that argument one at a time, differently every frame. Standing still hid it
perfectly. It reached past the characters too — that depth is what the raymarched
scene uses to know when to stop marching, so the floor and walls behind a moving
fighter flashed as well. Also: a flat 2D scene built the obvious way now draws in
the Game view. An orthographic camera sitting in the plane of its own art was
clipping everything at its own depth, so the map showed in the Scene view and the
Game view was empty with nothing said; both views take that depth from the same
place now and cannot disagree again. A tile layer can be cut from more than one
image, so a level made of a ground sheet, a props sheet and a decoration sheet is
ONE layer that still autotiles, merges collision and fills across the joins
instead of three that stop at them — and adding art to one sheet never renumbers a
square you placed from another. Per-tile collision and autotiling were built all
along and simply invisible: the panels that need a tileset returned before drawing
their own headings, so a layer without one showed no collision section and no
autotile section at all. Both are always there now, and say what they are waiting
for. In the image editor the brush outlines the texels it is about to change
rather than a circle it is not — a one-pixel pencil finally shows one pixel — a
tileset's cell grid can be drawn over the canvas and is saved with the image, so
laying out a sheet stops being a job of counting texels, and the checker, pixel
grid and cell grid are all yours to colour from a new View menu. Dragging inside a
selection moves it, Ctrl+J duplicates it without touching the clipboard, and a
transform in flight takes typed numbers. Particle curves say where zero is BEFORE
you cross it, mark the value that means no change, label their extents and stop
rescaling themselves after every edit; the tab reports what an effect actually
costs and draws its particle count along the timeline; and a track asked for more
particles than it can hold now says so instead of quietly making fewer. Curves get
ease in, ease out and hold in one click, and a curve's shape can be reused on
another property at that property's own scale.

**v0.35.0 "A Crowd Of Them"** — animated characters got a lot cheaper. Reshaping a
skinned model used to happen on the processor, one vertex at a time, every frame:
a character of average detail cost about a third of a millisecond, so fifty of
them ate a third of a 60 fps frame before anything drew. That work moved to the
graphics card, and the processor's share of it is now about a thousandth of what
it was. Identical characters also share their geometry again — they could not
before, because two copies of one model would overwrite each other's pose — so
twenty guards of the same model are one draw instead of twenty. Prefabs can now be
opened and edited on their own: double-click one in the Assets panel and its nodes
become the whole viewport — Hierarchy, Inspector, gizmos, undo and Play — with
Save writing back to that prefab file in place, instead of the old route of
dropping it into a scene, editing the copy and using Save as Prefab, which never
overwrote and left a second file beside the one you meant to change. Nothing about
using characters changed: bone attachments, animation events, painted skinned
meshes and pose-hugging selection outlines all behave exactly as they did. And
when a Lua script grows past Lua's 60-variable-per-function ceiling and stops
loading, the engine now names the file, the limit and the fix — it used to print
a line you never edited and leave every script that depended on it silently
empty. A script within ten of the ceiling gets told before it crosses.

**v0.34.0 "Square By Square"** — there is a tile editor now. Press 9 and paint a
level in the Scene view with a brush, a rectangle, a line and a bucket; drag a
block of tiles in the palette and paint the whole block; turn and mirror any tile
or any selection. Tell a tile ONCE that it is solid and every one of them
collides, in every scene, including the ones you already placed — and the
colliders are merged, so a solid floor is one box rather than ten thousand and a
character stops catching on the seams between them. Autotile groups pick their own
corners and edges, with each tile's neighbourhood drawn on the palette so a preset
that guessed your sheet's order wrong is something you can see and fix in a click
rather than something that reads as bad art. Tiles can carry gameplay tags your
game reads off the map, and tiles can animate. There is an orthographic camera at
last — in your game, in render targets and in the editor's own Scene view — so
parallax layers stop changing size as well as speed.

**v0.33.0 "Say So"** — the engine tells you things it used to swallow. Every
options table now refuses a key it does not recognise, naming the property, the
value it got and what it accepts: a typo'd `perchunk` used to take the default
forever, and a typo'd `addative` in `scene.load` **destroyed** the running scene
instead of layering onto it. Four more of that shape are fixed with it. A camera
can be a texture, at a size and refresh rate you pick — minimaps, mirrors,
monitors, scopes and split-screen. There are four accessibility settings a game
can offer (text scale that reflows, a colour-vision filter that corrects rather
than simulates, reduced motion, captions the engine draws). Collision stops
testing every body against every collider, which at 400 bodies over 1,681
colliders is eight times faster. Tab reaches your game at last, a script can
finally export a function called `name`, `-1` clears a tile, nothing behind you is
drawn, and `perf.*` tells your game where its own frame went.

**v0.32.0 "Under Your Feet"** — the ground you are standing on now loads before
a planet twelve thousand units away. Terrain loaded nearest-first, but "nearest"
was counted in each world's own chunks, so on a solar system the ground under
your feet queued behind worlds you could barely see — and while it waited you
could see straight through the planet into space. Both fixed. Scattered props
also stay on the planet they grow on: a field can now ride a node with `parent`,
so a world that orbits carries its rocks instead of sliding out from under them,
and every rock keeps its identity — anything you harvested stays harvested.

**v0.31.0 "Say So Sooner"** before it — a field of scattered props now tells you what it
costs at the moment you ask for it, rather than the moment your game stops. The
outermost view distance was quietly the budget — cost grows with its square —
and `scatter.cost` hands back the numbers, while a field big enough to matter
says so in the Console as you declare it. A big field also degrades instead of
stopping: ground arrives nearest-first over a few frames. Separately, `ui.make`
stops answering typos — a `pin` it doesn't recognise raises and says what it
takes, instead of quietly meaning "top left", and `topCenter`/`bottomCenter` now
work because they are what people write.

**v0.30.0 "Draw It Anywhere"** under those — sprites you draw in `update` now reach the
screen. A sprite batch used to be emptied after every script pass, and a frame
runs three, so anything drawn in `update` was wiped twice before it rendered —
silently, and all of it at once. The frame is the unit now, so draw wherever you
like. A batch's `size` is also the sprite's true width at last (it was drawing
40% too big). Landing on a small planet, terrain that has just arrived dissolves
in instead of popping. And a scene of thousands of scripted nodes no longer
crashes the editor with your unsaved work in it.

**v0.29.0 "Ask The Index"** — one script finding another stopped costing the
size of your scene: a 5,000-node game spent 25 ms a frame searching for things
and now spends 0.2. Worlds can have biomes, because scattered props take a
density rule; a prop your own script assembled can be scattered, because a
prefab works where only a mesh file used to; and landing on a small planet stops
hitching, because detail rings now scale with the world instead of covering it
whole. Plus three silences broken — a scatter option that did nothing, a scene
value your script no longer reads, and a scene value quietly pinning the number
you just edited.

**v0.28.0 "One Missing Section"** — a screen built with `ui.make` no longer
disappears because one part of it isn't showing. A section written as `nil` —
which is how anybody writes a HUD where parts come and go — used to take the
whole screen down, or silently drop everything after it. Clicking also stopped
doing the wrong thing's job: re-describing a screen now removes the handlers it
no longer asks for, so a row that used to be a Buy button and is now a label
stops answering the old one. And a script can make a sprite batch
(`node:setSpriteBatch`) instead of authoring one node per style into the scene.

**v0.27.0 "Same Everywhere"** — a pixel-art game can look the same in every
window size. Two settings, both off by default: upscale the picture by a whole
number and letterbox the rest, so every pixel is the same size instead of some
being two screen pixels and some three; and pin the internal width, so a wide
window stops showing 12% more of your level than a 16:9 one. UI layers get the
same rule, which is what stops a pixel font being resampled off its own grid.
Plus a fix for work a script queued on a session's last frame arriving in the
next one.

**v0.26.0 "Give It Back"** — a busy scene got much faster. Finding what a node
has on it was a search through every node, so a scene's cost grew with the
square of its size; it is now a direct lookup, and a 5,500-node scene went from
60 ms a frame of pure lookups to 4. Nothing in your project changes. Alongside
it: a game can get the mouse cursor back for its own menus — a shop that opens
mid-play used to be unclickable for the rest of the session — and sprites in a
batch can squash and stretch, which is what a 2D game telegraphs an attack with.
The 2D guide now says plainly, with numbers, when a batch stops being optional.

**v0.25.0 "Follow Along"** — Floptle can teach you how to use it. A new
**🎓 Learn** tab holds five follow-along tutorials that build a real game from an
empty project, and because the editor can see what you've made, each step ticks
itself off when you've actually done it — so you never get three steps past a
mistake without noticing. Build a 3D platformer, a top-down RPG, or Flappy; or
start from the finished version of any of them in one click from the New project
screen. There's a fifteen-minute first tutorial for people who have never
programmed, and a twenty-minute orientation for people who have.

The same release adds a **2D layer**: a tilemap that draws a whole level as one
mesh — so the hairline gaps that open between tiles as the camera moves cannot
happen — and sprite batches where every sprite carries its own colour, which is
the difference between flashing an enemy red and blinking it off.

**v0.24.1 "Plain Sight"**: two dozen buttons that had been drawing as
empty boxes got their icons back, and the 188 scripting calls that had no
description anywhere got one — plus a complete reference page and a search that
finds what you typed.

Under those, **v0.24.0 "Say So"** — water you can float on and
freeze, scattered props that cost nothing, and scenes you can layer on top of
each other rather than only swap between.

## Being worked on

**Flying a ship you built.** Compound vessels assemble, dock and come apart
already. What's missing is a flight controller that handles a machine whose
shape you invented — centre-of-mass and centre-of-thrust readouts while you
build, and atmosphere that pushes back on the way up and the way down.

**The arcade fighter.** Fofighter is a real game being built on the engine, and
it's where the netcode gets its hardest test. Nearly every rollback fix in the
v0.10.x releases came from it — which is the point of building a game in your own
engine.

## Working towards

- **Terrain that's really geometry.** Today's terrain is a distance field, which
  is why it has a size cap and why it goes faceted up close. Meshing it removes
  both.
- **Painting straight onto shader graphs**, so a procedural material and a hand-
  painted one stop being separate workflows.
- **Particles on the GPU**, for effects that cost what they look like they should.
- **Collision against shader-defined shapes**, so a surface you wrote in a shader
  is a surface you can stand on.

## Recently

- **v0.22.1 "Front Page"** — a News page in the Hub, a version list you can
  actually click, and every release note ever written rewritten to be about what
  it does for you rather than how it was built.
- **v0.21.2** — the Hub updates itself. One button, and being out of date is
  unmissable.
- **v0.21.1** — function keys reach scripts for the first time, and the Hub shows
  you what a release actually was.
- **v0.21.0 "Who's Playing"** — a game can ask who's sitting in front of it.
  Foverse accounts, cloud saves, leaderboards and missions from Lua.
- **v0.20.0 "Say It Simply"** — the direction and vector helpers that were
  missing, an API browser in the editor, and HTTP from scripts.
- **v0.19.x** — the map knife, blockout painting, undo that takes the paint back,
  and an RTS starter kit.
