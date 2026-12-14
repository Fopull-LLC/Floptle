-- A ready-made 2D platformer character.
--
-- SETUP: give a Sprite (or any node) a RigidBody with 2D ticked, a Box or a
-- Capsule, and attach this script. That is the whole of it: on Play the node
-- runs, jumps, climbs ladders and drops through one-way platforms.
--
--   Move     the "Move" axis: A/D or the left stick runs, W/S climbs a ladder
--   Jump     the "Jump" action: hold it longer to jump higher
--   Drop     hold down and press Jump on a one-way platform to fall through it
--
-- What makes it feel tight, every number of it a tunable below:
--   coyote time    a jump still works a moment after running off a ledge
--   jump buffer    a jump pressed just before landing happens on landing
--   jump height    you set how high a jump goes, not a launch speed
--   jump cut       letting go of Jump early makes a shorter hop
--   rise and fall  separate gravity going up and coming down, and a top fall speed
--
-- The controller owns gravity: it switches the body's own gravity off and
-- pulls along the body's down itself, so a Gravity Volume still decides which
-- way is down. The ground check is a fan of rays under the feet, and running
-- follows the slope those rays find, so a box body runs down a slope instead
-- of skipping off it. It stands on tiles, blockout meshes and imported mesh
-- colliders alike.
--
-- FROM ANOTHER SCRIPT (`local pc = node:getScript("platformer2d")`):
--   pc.on("landed" | "jumped" | "leftGround", function(state, info) end)
--   pc.addAbility(name, { jump = fn, update = fn })  -- double jump, dash, ...
--   pc.removeAbility(name)
--   pc.jump(height)            -- jump now (an ability's jump calls this)
--   pc.lockInput(seconds)      -- ignore Move and Jump; nil locks until unlockInput()
--   pc.unlockInput()
--   pc.respawn()               -- back to the last safe ground
--   pc.setSafePoint(pos)
--   pc.setCheat("fly" | "noclip", on)
--   pc.cheat(name)
--   pc.drive({ x =, y =, jump = }) -- feed input from an AI, a replay or a test; nil hands back
--   pc.state                   -- vx, vy, grounded, facing, climbing, ... (see below)
--
-- docs/2d.md "A platformer character" walks through each of these.

--@about A 2D platformer character: run, jump, ladders, one-way platforms, respawn. Owns its body's gravity.
defaults = {
  --@header Running
  --@range 0 40 --@units m/s
  speed = 8.0,
  --@desc How fast you speed up on the ground, toward full speed.
  --@range 0 500 --@units m/s²
  groundAccel = 90.0,
  --@desc How fast you stop on the ground when you let go, or turn.
  --@range 0 500 --@units m/s²
  groundDecel = 110.0,
  --@desc How fast you speed up in the air. Lower than the ground's for a committed jump.
  --@range 0 500 --@units m/s²
  airAccel = 60.0,
  --@desc How fast you slow down in the air when you let go.
  --@range 0 500 --@units m/s²
  airDecel = 35.0,
  --@header Jumping
  --@desc How high a held jump goes, from the ground to the top of the arc.
  --@range 0 20 --@units m
  jumpHeight = 3.0,
  --@desc Gravity on the way up. With the jump height it sets the take-off speed.
  --@range 0.1 300 --@units m/s²
  riseGravity = 45.0,
  --@desc Gravity on the way down. Heavier than rising gives a snappy fall.
  --@range 0.1 300 --@units m/s²
  fallGravity = 75.0,
  --@desc Share of the upward speed kept when Jump is let go early. Lower makes a tap a smaller hop; 1 turns it off.
  --@slider 0 1 --@step 0.01
  jumpCut = 0.4,
  --@range 0 100 --@units m/s
  maxFallSpeed = 24.0,
  --@header Forgiveness
  --@desc A jump still works this long after running off a ledge.
  --@range 0 0.5 --@units s
  coyoteTime = 0.1,
  --@desc A jump pressed this long before landing happens on landing.
  --@range 0 0.5 --@units s
  jumpBuffer = 0.12,
  --@header Ground
  --@desc The steepest ground you can stand on and run up.
  --@slider 0 85 --@step 1 --@units degrees
  slopeLimit = 50,
  --@desc How far under the feet the ground check reaches. Ground that close is stood on, so you stay on a slope you run down.
  --@range 0 1 --@units m
  groundProbe = 0.2,
  --@desc How long a drop through a one-way platform lasts.
  --@range 0 1 --@units s
  dropTime = 0.25,
  --@header Ladders
  --@desc A trigger with this tag is a ladder. On a tilemap node with this tag, the squares whose tile carries the tag are.
  ladderTag = "ladder",
  --@range 0 20 --@units m/s
  climbSpeed = 5.0,
  --@header Safety
  --@desc A fall this far below the last safe ground counts as out of the world, and puts you back on it. 0 never does.
  --@range 0 500 --@units m
  fallLimit = 40.0,
  --@header Cheats
  --@range 0 60 --@units m/s
  flySpeed = 12.0,
}

-- Everything the controller knows, for other scripts and abilities to read.
-- vx and vy are speeds along the body's right and up; abilities may write them,
-- and the two per-tick knobs gravityScale and maxFall, which reset every tick.
state = {
  vx = 0, vy = 0,
  grounded = false,
  groundNormal = nil,  -- vec3, nil in the air
  wallNormal = nil,    -- vec3, nil when touching no wall
  sinceGround = 99,    -- seconds since last on the ground
  facing = 1,          -- 1 right, -1 left
  moveX = 0, moveY = 0,
  jumpHeld = false,
  jumping = false,     -- rising from a jump that can still be cut
  climbing = nil,      -- the ladder node while on one
  gravityScale = 1,
  maxFall = 0,
  up = vec3(0, 1, 0),
  right = vec3(1, 0, 0),
}

local listeners = { landed = {}, jumped = {}, leftGround = {} }
local abilities = {}  -- in the order they were added
local cheats = { fly = false, noclip = false }
local lockedUntil = 0
local driven = nil
local drivenWasJump = false
local drivenBuffer = 0
local dropUntil = 0
local safe = nil
local halfW, halfH = 0.5, 0.5
local ladderMaps = {}
local ladderScanAt = -1
local ladderTrigger, ladderTick = nil, -10
local ticks = 0
local me = nil

local function emit(event, info)
  for _, fn in ipairs(listeners[event]) do
    fn(state, info)
  end
end

-- Off the ground now, and why: "jump", "drop" or "fall".
local function leave(reason)
  if state.grounded then
    state.grounded = false
    state.groundNormal = nil
    emit("leftGround", { reason = reason })
  end
end

--- Call fn(state, info) each time `event` happens: "landed" (info.speed is the
--- speed you hit the ground at), "jumped" (info.kind is "ground", "coyote" or
--- the name of the ability that jumped) or "leftGround" (info.reason is "jump",
--- "drop", "climb" or "fall").
function on(event, fn)
  local list = listeners[event]
  if not list then
    error("platformer2d.on: no event \"" .. tostring(event) .. "\" (landed, jumped, leftGround)")
  end
  list[#list + 1] = fn
end

--- Add an ability under `name`, replacing one of that name. Both fields are
--- optional:
---   jump(state)        a Jump press the ground could not use (in the air,
---                      past coyote time); return true to spend it
---   update(state, dt)  every tick, before the controller moves; return true
---                      to take this tick over (state.vx / state.vy are applied)
function addAbility(name, ability)
  removeAbility(name)
  abilities[#abilities + 1] = { name = name, ability = ability }
end

function removeAbility(name)
  for i, a in ipairs(abilities) do
    if a.name == name then
      table.remove(abilities, i)
      return
    end
  end
end

--- Jump now, `height` metres high (default: the jumpHeight tunable), whatever
--- is underfoot. `kind` names it in the "jumped" event.
function jump(height, kind)
  local h = height or params.jumpHeight
  state.vy = math.sqrt(2 * params.riseGravity * math.max(h, 0))
  state.jumping = true
  state.sinceGround = 99 -- one coyote jump per ledge
  leave("jump")
  emit("jumped", { kind = kind or "ground" })
end

--- Ignore Move and Jump for `seconds` (the key that closed a menu must not
--- also jump). With no argument, until unlockInput().
function lockInput(seconds)
  lockedUntil = seconds and (time + seconds) or math.huge
end

function unlockInput()
  lockedUntil = 0
end

function inputLocked()
  return time < lockedUntil
end

function setSafePoint(pos)
  safe = vec3(pos.x, pos.y, pos.z)
end

--- Back to the last ground stood on safely, at rest.
function respawn()
  if not me or not safe then return end
  me.tickPos = safe
  me.vel = vec3(0, 0, 0)
  state.vx, state.vy = 0, 0
  state.jumping = false
  state.climbing = nil
end

--- "fly": move freely with Move, no gravity, still stopped by walls.
--- "noclip": fly through everything.
function setCheat(name, enabled)
  if cheats[name] == nil then
    error("platformer2d.setCheat: no cheat \"" .. tostring(name) .. "\" (fly, noclip)")
  end
  cheats[name] = enabled ~= false
  if me then
    local rb = me:getComponent("RigidBody")
    if rb then
      -- Both fields: a handle writes back what it read, and gravity may not
      -- have reached the component yet from start().
      rb.kinematic = cheats.noclip
      rb.gravity = false
    end
    me.vel = vec3(0, 0, 0)
  end
  state.vx, state.vy = 0, 0
end

function cheat(name)
  return cheats[name] == true
end

--- Drive the character from a script instead of the player: { x = -1..1,
--- y = -1..1, jump = held }. nil hands it back to the player's input.
function drive(t)
  driven = t
  if not t then drivenWasJump = false end
end

-- The right of a body whose up is `up`, in the XY plane, kept pointing to
-- screen right so the controls do not flip when gravity does.
local function rightOf(up)
  local r = vec3(up.y, -up.x, 0)
  if r.x < -1e-4 or (math.abs(r.x) <= 1e-4 and r.y < 0) then r = -r end
  return r
end

local function measure(node)
  local rb = node:getComponent("RigidBody")
  if rb then
    if rb.shape == 2 or rb.shape == 3 then return rb.worldHalfX, rb.worldHalfY end
    if rb.shape == 1 then return rb.worldRadius, rb.worldHeight * 0.5 end
    if rb.shape == 0 then return rb.worldRadius, rb.worldRadius end
  end
  local s = node.size
  return math.abs(s.x) * 0.5, math.abs(s.y) * 0.5
end

function start(node)
  me = node
  local rb = node:getComponent("RigidBody")
  if rb then rb.gravity = false end
  halfW, halfH = measure(node)
  state.maxFall = params.maxFallSpeed
end

-- Three rays down from the body's middle: the two edges and the centre. The
-- ground is the nearest walkable hit within reach of the feet; its normal is
-- what running follows. `full` says all three stand on something, which is
-- what a safe respawn point wants (not a heel hanging over a ledge).
local function probeGround(node, up, right)
  local c = node.tickPos
  local down = -up
  local edge = halfW * 0.9
  local reach = halfH + params.groundProbe
  local hits = raycastMany(
    { c - right * edge, c, c + right * edge },
    { down, down, down },
    reach
  )
  local steep = math.cos(math.rad(params.slopeLimit))
  local best, bestD, count = nil, math.huge, 0
  for i = 1, 3 do
    local h = hits[i]
    if h then
      local n = vec3(h.nx, h.ny, h.nz)
      -- A surface the feet are already inside (a one-way platform being
      -- passed through) is not ground.
      if n:dot(up) >= steep and h.distance >= halfH - 0.12 then
        count = count + 1
        if h.distance < bestD or (i == 2 and h.distance < bestD + 0.05) then
          best, bestD = n, h.distance
        end
      end
    end
  end
  if not best then return nil end
  return best, bestD - halfH, count == 3
end

-- A trigger tagged as a ladder that the body is inside, as the trigger
-- events report it: no query of our own for it.
function onTriggerStay(node, other, hit)
  if other:hasTag(params.ladderTag) then
    ladderTrigger, ladderTick = other, ticks
  end
end

-- The ladder the body is on, or nil: a ladder trigger it was inside this tick
-- or the last, or a ladder square of a tilemap tagged as one.
local function ladderAt(node)
  if ladderTrigger and ticks - ladderTick <= 1 then return ladderTrigger end
  if time >= ladderScanAt then
    ladderMaps = {}
    for _, l in ipairs(findTagged(params.ladderTag)) do
      if l:tilemap():tileset() then ladderMaps[#ladderMaps + 1] = l end
    end
    ladderScanAt = time + 1
  end
  local p = node.tickPos
  for _, l in ipairs(ladderMaps) do
    local tm = l:tilemap()
    local cx, cy = tm:cellAt(p)
    if cx and tm:hasTag(cx, cy, params.ladderTag) then return l end
  end
  return nil
end

-- One tick of input, from the player or from drive().
local function readInput(dt)
  local mx, my, pressed, held
  if driven then
    mx, my = driven.x or 0, driven.y or 0
    held = driven.jump == true
    if held and not drivenWasJump then drivenBuffer = params.jumpBuffer + dt end
    drivenWasJump = held
    drivenBuffer = math.max(drivenBuffer - dt, 0)
    pressed = drivenBuffer > 0
  else
    mx, my = input.axis2("Move")
    held = input.action("Jump")
    pressed = input.buffered("Jump", math.max(1, math.ceil(params.jumpBuffer / dt)))
  end
  if time < lockedUntil then
    return 0, 0, false, false
  end
  return mx, my, pressed, held
end

local function spendJump()
  if driven then drivenBuffer = 0 else input.consume("Jump") end
end

local function approach(v, target, rate, dt)
  local step = rate * dt
  if v < target then return math.min(v + step, target) end
  return math.max(v - step, target)
end

local function fly(node, mx, my, dt)
  local v = (state.right * mx + state.up * my) * params.flySpeed
  if cheats.noclip then
    node.tickPos = node.tickPos + v * dt
    node.vel = vec3(0, 0, 0)
  else
    node.vel = v
  end
  state.vx, state.vy = v:dot(state.right), v:dot(state.up)
end

function fixedUpdate(node, dt)
  ticks = ticks + 1
  local up = node.up
  if up:length() < 0.5 then up = vec3(0, 1, 0) end
  local right = rightOf(up)
  state.up, state.right = up, right
  state.gravityScale = 1
  state.maxFall = params.maxFallSpeed

  local mx, my, pressed, held = readInput(dt)
  state.moveX, state.moveY, state.jumpHeld = mx, my, held
  if mx > 0.1 then state.facing = 1 elseif mx < -0.1 then state.facing = -1 end

  if cheats.fly or cheats.noclip then
    fly(node, mx, my, dt)
    return
  end

  -- What the body is doing now, from the solver: our own velocity drifts from
  -- it whenever something pushed back (a wall, a ceiling, a landing).
  -- Standing, the vertical speed is ours to say: running up a slope moves the
  -- body up, and that is not leaving the ground.
  local vel = node.vel
  state.vx = vel:dot(right)
  state.vy = state.grounded and 0 or vel:dot(up)
  state.wallNormal = node.wallNormal

  -- Ladders: hold up or down on one to grab it; jump or leave it to let go.
  if state.climbing or math.abs(my) > 0.5 then
    local ladder = ladderAt(node)
    if not state.climbing and ladder and math.abs(my) > 0.5 then
      state.climbing = ladder
      state.jumping = false
    end
    if state.climbing then
      if not ladder then
        state.climbing = nil
      elseif pressed then
        spendJump()
        state.climbing = nil
        jump(nil, "ladder")
        node.vel = right * (mx * params.speed) + up * state.vy
        return
      else
        -- A ladder goes through the one-way platform at its top. And a body
        -- held still would fall asleep, and a sleeping body hears no trigger.
        node.dropThrough = 0.1
        node.asleep = false
        state.vx, state.vy = mx * params.climbSpeed * 0.5, my * params.climbSpeed
        node.vel = right * state.vx + up * state.vy
        leave("climb")
        return
      end
    end
  end

  -- The ground.
  local n, gap, full = nil, 0, false
  if state.vy <= 0.01 then
    -- Dropping through a one-way platform, the rays would find the platform
    -- being left; the solver's contact flag knows better, and still holds
    -- the body up on solid ground.
    if time >= dropUntil then n, gap, full = probeGround(node, up, right) end
    if not n and node.grounded then n, gap = node.groundNormal or up, 0 end
  end
  if n then
    local landing = not state.grounded
    state.grounded = true
    state.groundNormal = n
    state.sinceGround = 0
    state.jumping = false
    if full then safe = node.tickPos + up * 0.05 end
    if landing then emit("landed", { speed = math.max(-state.vy, 0) }) end
  else
    leave("fall")
    state.sinceGround = state.sinceGround + dt
  end

  -- Out of the world: back to safe ground.
  if params.fallLimit > 0 and safe and (safe - node.tickPos):dot(up) > params.fallLimit then
    respawn()
    return
  end

  -- Abilities get first say over the tick.
  for _, a in ipairs(abilities) do
    if a.ability.update and a.ability.update(state, dt) then
      node.vel = right * state.vx + up * state.vy
      return
    end
  end

  -- Running: ease toward the target speed at the tunable rates.
  local target = mx * params.speed
  local accel, decel
  if state.grounded then
    accel, decel = params.groundAccel, params.groundDecel
  else
    accel, decel = params.airAccel, params.airDecel
  end
  local rate
  if math.abs(target) < 1e-3 then
    rate = decel
  elseif state.vx * target < 0 then
    rate = math.max(accel, decel) -- turning round
  else
    rate = math.abs(target) > math.abs(state.vx) and accel or decel
  end
  state.vx = approach(state.vx, target, rate, dt)
  -- Do not keep pushing into a wall: the speed would build up behind it.
  local wall = state.wallNormal
  if wall and wall:dot(up) < 0.5 and state.vx * wall:dot(right) < 0 then
    state.vx = 0
  end

  -- Jumping.
  if pressed then
    if state.grounded and my < -0.5 then
      -- Down + Jump: through a one-way platform. Solid ground ignores it.
      spendJump()
      node.dropThrough = params.dropTime
      dropUntil = time + params.dropTime
      leave("drop")
    elseif state.grounded or (state.sinceGround <= params.coyoteTime and not state.jumping) then
      spendJump()
      jump(nil, state.grounded and "ground" or "coyote")
    else
      for _, a in ipairs(abilities) do
        if a.ability.jump and a.ability.jump(state) then
          spendJump()
          break
        end
      end
    end
  end
  -- Let go early and the rest of the rise is cut.
  if state.jumping and not held and state.vy > 0 then
    state.vy = state.vy * params.jumpCut
    state.jumping = false
  end

  -- Gravity, ours. On the ground, run along the slope instead.
  if state.grounded then
    local t = right - n * right:dot(n)
    t = t:length() > 1e-4 and t:normalized() or right
    -- Pull down onto ground just under the feet, so a run down a slope or
    -- over a crest stays on it. Straight down, not into the slope: a push
    -- into a slope a capsule's feet hold up straight would walk it uphill.
    -- Touching already, nothing: a box pushed down onto a slope slides.
    local stick = gap > 0.02 and math.min(gap / dt, params.speed) or 0
    node.vel = t * state.vx - up * stick
    state.vy = 0
    return
  end
  if state.vy <= 0 then state.jumping = false end
  local g = (state.vy > 0) and params.riseGravity or params.fallGravity
  state.vy = math.max(state.vy - g * state.gravityScale * dt, -state.maxFall)
  node.vel = right * state.vx + up * state.vy
end
