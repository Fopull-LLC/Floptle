//! The command line, as data.
//!
//! One table, [`VERBS`], is the source of truth. The parser is generated from
//! it, `--help` is generated from it, and so is `floptle help --json`, which
//! publishes the whole surface to a caller that cannot read this file.
//!
//! The table carries what an automated caller needs to know before it runs
//! anything: whether a verb needs a GPU, whether it writes into the project,
//! what comes back, and what each exit code means. `clap`'s builder does the
//! parsing from the same table, so the parser, the help and the metadata
//! cannot drift.
//!
//! No verb is implemented here. Every arm calls the function the editor's own
//! menu item calls — `new_project`, `migrate_project`,
//! `export::headless_export`, `anim::extract_clips` — so a command line and
//! its panel cannot disagree.
//!
//! The flag form still works: `--export`, `--new`, `--migrate`, `--version` and
//! the rest are a shipped interface for the Hub, CI and anybody's scripts.
//! [`dispatch`] claims only a command line whose first argument is a verb;
//! everything else falls through to the loop in `main.rs`. A directory named
//! `check` is shadowed by the verb of that name; `floptle open check` names
//! the directory.

use std::path::{Path, PathBuf};

/// What one argument takes.
pub(crate) enum Value {
    /// Present or absent, no value.
    Flag,
    /// A filesystem path.
    Path,
    /// Free text.
    Text,
    /// One of a fixed set, which `--help` lists, the parser enforces and
    /// `help --json` publishes.
    ///
    /// A function rather than a slice because every set worth having is owned
    /// somewhere else — the export platforms are the distribution's list, the
    /// starter projects are the template table — and copying one here is how
    /// a `--help` comes to offer a value that no longer exists, or to omit one
    /// that does.
    Choice(fn() -> Vec<String>),
}

/// Everything `export` will stamp for.
fn export_platforms() -> Vec<String> {
    let mut v = vec!["host".to_string()];
    v.extend(floptle_dist::PLATFORMS.iter().map(|s| (*s).to_string()));
    v.push(floptle_dist::WEB_PLATFORM.to_string());
    // Not a platform in the sense the others are — a server bundle carries no
    // binary at all, because the fleet box runs its own engine against it.
    // It sits in this list because it is the same question a
    // developer is answering: what am I stamping this for.
    v.push(crate::export::SERVER_PLATFORM.to_string());
    v
}

/// Everything `new --template` accepts.
fn template_names() -> Vec<String> {
    crate::templates::names().iter().map(|s| (*s).to_string()).collect()
}

impl Value {
    /// The name `help --json` publishes for this type.
    fn type_name(&self) -> &'static str {
        match self {
            Value::Flag => "flag",
            Value::Path => "path",
            Value::Text => "text",
            Value::Choice(_) => "choice",
        }
    }

    /// The values this argument accepts, when there is a fixed set.
    fn choices(&self) -> Option<Vec<String>> {
        match self {
            Value::Choice(set) => Some(set()),
            _ => None,
        }
    }
}

/// One argument of one verb. Positionals are named in caps by convention and
/// carry no leading dashes; options carry their long spelling including them.
pub(crate) struct Arg {
    /// `PROJECT` for a positional, `--scene` for an option.
    pub(crate) name: &'static str,
    pub(crate) value: Value,
    pub(crate) required: bool,
    pub(crate) help: &'static str,
}

impl Arg {
    fn is_option(&self) -> bool {
        self.name.starts_with("--")
    }

    /// The id `clap` knows this argument by — the name without its dashes.
    fn id(&self) -> &'static str {
        self.name.trim_start_matches('-')
    }
}

/// One verb.
///
/// `name` may contain a space (`"bake gi"`), which builds a nested subcommand
/// while keeping this table flat — a flat table is what makes `help --json` a
/// list a caller can walk rather than a tree it has to recurse.
pub(crate) struct Verb {
    pub(crate) name: &'static str,
    /// One line, shown in the top-level help.
    pub(crate) summary: &'static str,
    /// Shown by `floptle help <verb>`. Empty when the summary says it all.
    pub(crate) detail: &'static str,
    pub(crate) args: &'static [Arg],
    /// **Does this need a GPU?** An automated caller reads this to know whether
    /// the verb can run where it is — in a container, over ssh, in CI.
    pub(crate) needs_gpu: bool,
    /// **Does this write into the project directory?** A caller reads this to
    /// know whether to expect its working tree to change.
    pub(crate) writes_project: bool,
    /// Exit codes beyond the two every verb shares (see [`COMMON_EXITS`]).
    pub(crate) exits: &'static [(i32, &'static str)],
    /// What comes back, for a caller that has to parse it.
    pub(crate) output: &'static str,
    /// The flag spellings this verb replaces. They keep working; this is how
    /// `help --json` says which new verb a script should move to.
    pub(crate) legacy: &'static [&'static str],
}

impl Verb {
    /// `("bake", Some("gi"))` for a nested verb, `("new", None)` for a flat one.
    fn split(&self) -> (&'static str, Option<&'static str>) {
        match self.name.split_once(' ') {
            Some((head, tail)) => (head, Some(tail)),
            None => (self.name, None),
        }
    }
}

/// The codes every verb uses the same way. A verb that needs more says so in
/// its own row, and both halves reach `help --json` together.
pub(crate) const COMMON_EXITS: &[(i32, &str)] = &[
    (0, "the operation succeeded"),
    // Including a project that is not one. Said here rather than in each row
    // because every verb taking a project answers it the same way, and "your
    // path is wrong" must not share a code with "your project is broken".
    (2, "the command line was wrong, including a PROJECT that is not a project directory"),
];

const TEMPLATE_HELP: &str = "which starter project to write (see `floptle templates`)";
const ENGINE_VERSION_HELP: &str =
    "the engine version to stamp into the project — the Hub passes the install it chose";

/// **The command line.** Adding a verb is adding a row.
pub(crate) const VERBS: &[Verb] = &[
    Verb {
        name: "new",
        summary: "scaffold a project and exit",
        detail: "Writes the project directories, the default materials and scripts, an input \
                 map and a starter scene, then exits. Refuses to write over a directory that \
                 already holds a project.",
        args: &[
            Arg { name: "DIR", value: Value::Path, required: true, help: "where to write it" },
            Arg {
                name: "--template",
                value: Value::Choice(template_names),
                required: false,
                help: TEMPLATE_HELP,
            },
            Arg {
                name: "--engine-version",
                value: Value::Text,
                required: false,
                help: ENGINE_VERSION_HELP,
            },
            Arg {
                name: "--no-examples",
                value: Value::Flag,
                required: false,
                help: "leave out the example scripts; the project keeps only the scripts its \
                       starter scene runs",
            },
        ],
        needs_gpu: false,
        writes_project: true,
        exits: &[(1, "the directory already holds a project, or could not be written")],
        output: "a line per thing written, on stdout",
        legacy: &["--new"],
    },
    Verb {
        name: "templates",
        summary: "print the starter projects and exit",
        detail: "",
        args: &[],
        needs_gpu: false,
        writes_project: false,
        exits: &[],
        output: "one line per template: its name and what it is",
        legacy: &["--list-templates"],
    },
    Verb {
        name: "open",
        summary: "open a project in the editor",
        detail: "The default when no verb is given. Use this form when the project directory \
                 shares a name with a verb.",
        args: &[Arg {
            name: "PROJECT",
            value: Value::Path,
            required: false,
            help: "the project directory (default: assets/)",
        }],
        needs_gpu: true,
        writes_project: false,
        exits: &[],
        output: "none — it opens a window",
        legacy: &[],
    },
    Verb {
        name: "play",
        summary: "run a project as a game, with no editor UI",
        detail: "The same build, in player mode: no docks, no gizmos, and warnings and errors \
                 go to stderr because there is no Console to read them in.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--steam",
                value: Value::Flag,
                required: false,
                help: "initialize Steam even if the project has no App ID set (Spacewar 480) — \
                       the way to try the overlay, achievements and the rest before a \
                       partner account exists. Without it, Steam activates only for a \
                       project with a Steam App ID in ⚙ Settings ▸ Game",
            },
            Arg {
                name: "--script-budget-ms",
                value: Value::Text,
                required: false,
                help: "how many milliseconds of its own CPU time one pass of a script may \
                       run before it is stopped as a runaway loop (default: the project's \
                       `script_budget_ms`, else 2000)",
            },
        ],
        needs_gpu: true,
        writes_project: false,
        exits: &[],
        output: "the game's own output on stdout; warnings and errors on stderr",
        legacy: &["--play"],
    },
    Verb {
        name: "export",
        summary: "stamp a runnable build and exit",
        detail: "Runs the same code the File ▸ Export Game… dialog runs, so a scripted build \
                 gets exactly the editor's behaviour. No window and no GPU.\n\n\
                 PLATFORM `server` stamps a DEDICATED-SERVER BUNDLE instead of a game: the \
                 project with everything nobody on a server can see or hear left out, plus a \
                 manifest pinning the engine version and the scene to host. It carries no \
                 binary — a fleet box runs its own `floptle serve` against it — and it is \
                 refused, with the reason, for a project that cannot run headless.\n\n\
                 WHERE A PLAYER'S DATA LIVES. A build keeps saves, replays and `user://` \
                 files in a per-user folder named by `data_id` in project.ron, so a new \
                 version finds them: %APPDATA%\\<studio>\\<data_id> on Windows, \
                 ~/Library/Application Support/<data_id> on macOS, $XDG_DATA_HOME/<data_id> \
                 on Linux (FLOPTLE_DATA_DIR overrides it). The first export writes a \
                 data_id made from the title; keep it, or every new build starts its \
                 players over. `run`, `shot` and the editor keep all of it in the project's \
                 save/.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: true,
                help: "the project directory",
            },
            Arg {
                name: "OUT",
                value: Value::Path,
                required: true,
                help: "where to write it. For `server`, naming a *.tar.gz writes the uploadable \
                       archive itself instead of a folder",
            },
            Arg {
                name: "PLATFORM",
                value: Value::Choice(export_platforms),
                required: true,
                help: "which platform to stamp for",
            },
            Arg {
                name: "--title",
                value: Value::Text,
                required: false,
                help: "the game's title (default: the project directory's name)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "which scene a `server` bundle hosts (default: the project's entry scene)",
            },
            Arg {
                name: "--label",
                value: Value::Text,
                required: false,
                help: "what to call a `server` bundle on its game's page — beside its checksum, \
                       never instead of it",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[(1, "the build could not be stamped")],
        output: "progress on stdout; the build lands under OUT",
        legacy: &["--export"],
    },
    Verb {
        name: "ship",
        summary: "export a dedicated-server bundle and upload it to the game's page on Floptle Cloud",
        detail: "`export … server` and the upload on fopull.com in one step, as the developer \
                 signed in to the Hub. The project's `cloud:` block names the game. The upload \
                 goes in pieces, so a bundle of any size gets there, and it survives a dropped \
                 connection or an expired upload link on its own.\n\n\
                 Stopped part-way (a kill, a closed laptop), run it again: while the project is \
                 unchanged the same bundle carries on from where the site's copy ends. Once the \
                 build is on the page, deploying it is a click there.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: true,
                help: "the project directory",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "which scene the server hosts (default: the project's entry scene)",
            },
            Arg {
                name: "--label",
                value: Value::Text,
                required: false,
                help: "what to call the build on the game's page",
            },
            Arg {
                name: "--title",
                value: Value::Text,
                required: false,
                help: "the game's title in the bundle (default: the project directory's name)",
            },
            Arg {
                name: "--fresh",
                value: Value::Flag,
                required: false,
                help: "export a new bundle even if an unfinished upload of this one is waiting",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[
            (1, "the export or the upload failed; an unfinished upload is kept for the next run"),
            (3, "the project is not connected to Floptle Cloud, or nobody is signed in"),
        ],
        output: "progress on stdout and the build id when it is on the page; with --json one \
                 object with `ok`, `build`, `game`, `bytes`, `sha256` and `engine`",
        legacy: &[],
    },
    Verb {
        name: "cloud collections",
        summary: "compare the game's Cloud collections with cloud_collections.ron, or make them match",
        detail: "`cloud_collections.ron` beside `project.ron` lists what the game stores on \
                 fopull.com, one collection per line: \
                 `(name: \"time\", kind: rank, keep: min)`. Kinds are docs, blobs, rank and \
                 counter; each takes `access`, `authority` and `cap_kb`, a rank collection says \
                 what it keeps (max for points, min for times, latest), and a counter may say \
                 `mode: unique`.\n\n\
                 With no flag it reads the game's collections with the project's game key and \
                 prints what differs, writing nothing, so it runs anywhere, CI included. \
                 `--apply` declares what differs as the developer signed in to the Hub, who \
                 must own the game. A collection only on the server is left alone: deleting \
                 one deletes its data, and that stays a click on the game's page.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: true,
                help: "the project directory",
            },
            Arg {
                name: "--apply",
                value: Value::Flag,
                required: false,
                help: "declare what differs on fopull.com (default: only print it)",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[
            (1, "without --apply: the server differs from the file; with it: fopull.com refused a declaration"),
            (4, "cloud_collections.ron is missing or has a mistake, each one named"),
            (3, "the project is not connected to Floptle Cloud, or nobody is signed in"),
        ],
        output: "one line per collection (= same, + new, ~ changed, ? only on the server); with \
                 --json one object with `ok`, `game`, `applied`, `collections` and `server_only`",
        legacy: &[],
    },
    Verb {
        name: "migrate",
        summary: "bring a project up to this engine version and exit",
        detail: "",
        args: &[
            Arg {
                name: "DIR",
                value: Value::Path,
                required: true,
                help: "the project directory",
            },
            Arg {
                name: "--engine-version",
                value: Value::Text,
                required: false,
                help: ENGINE_VERSION_HELP,
            },
        ],
        needs_gpu: false,
        writes_project: true,
        exits: &[(1, "the project could not be migrated")],
        output: "a line per thing changed, on stdout",
        legacy: &["--migrate"],
    },
    Verb {
        name: "bake clips",
        summary: "re-bake a model's embedded animation clips and exit",
        detail: "For clips that went stale against a replaced model — extracted placeholders \
                 left animating a couple of bones while the real animation is full-body.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: true,
                help: "the project directory",
            },
            Arg {
                name: "MODEL",
                value: Value::Path,
                required: true,
                help: "the model whose clips to re-bake",
            },
        ],
        needs_gpu: false,
        writes_project: true,
        exits: &[(1, "the clips could not be extracted")],
        output: "one line per clip written, then a count",
        legacy: &["--extract-clips"],
    },
    Verb {
        name: "bake gi",
        summary: "bake a scene's light probes, and exit",
        detail: "Renders the scene's Light Probes node into baked global illumination and \
                 writes it beside the scene. No window: it runs the bake the editor runs, \
                 back to back instead of a slice per frame, so it belongs in a build \
                 pipeline.\n\n\
                 It needs a graphics adapter — the bake photographs the scene from every \
                 probe. A scene with no enabled Light Probes node has nothing to bake and \
                 says so.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "one scene, by path or by name",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: true,
        writes_project: true,
        exits: &[(
            1,
            "there is no Light Probes node to bake, the named scene is not there, or this \
             machine cannot render",
        )],
        output: "one line saying how many probes, how many bounces, how long and what it \
                 wrote; with --json an object with `ok`, `errors` and `log`",
        legacy: &["--bake-gi"],
    },
    Verb {
        name: "bake nav",
        summary: "bake a scene's navmesh, and exit",
        detail: "Works out where a character can walk and writes the `.fnav` beside the \
                 scene — the same bake the Bake button runs, with nobody watching.\n\n\
                 No graphics adapter needed: a bake is triangles and numbers, and the \
                 triangles are read straight off disk. That makes it the one to reach for \
                 on a build server, and the one to reach for when a level's geometry is \
                 generated rather than placed — a level built by a script needs its navmesh \
                 built by one too.\n\n\
                 A scene with no Nav Mesh node has nothing to bake and says so.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "one scene, by path or by name",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: false,
        writes_project: true,
        exits: &[(
            1,
            "there is no Nav Mesh node to bake, the named scene is not there, or nothing in \
             it was walkable",
        )],
        output: "the bake's own summary — polygons, square metres, triangles, seconds, and \
                 the drops and jumps it found; with --json an object with `ok`, `errors` \
                 and `log`",
        legacy: &[],
    },
    Verb {
        name: "exec",
        summary: "run a Lua script against a project, and exit",
        detail: "The editor's own extension API, headless: `scene.*` to read and write the \
                 node graph, `ed.*` to ask the editor about itself, plus `mesh.*`, `nav.*`, \
                 `json.*` and `http.*`. Everything a package can do, a script here can do — \
                 `docs/editor-scripting.md` is the reference, and a test holds it against the \
                 live bindings.\n\n\
                 Calls that need a window — a panel, a dialog, a camera move, the clipboard — \
                 are REFUSED with a line naming them, never dropped.\n\n\
                 A script you named on your own command line is your own code, so it is \
                 granted every permission a package would have to declare.",
        args: &[
            Arg {
                name: "SCRIPT",
                value: Value::Path,
                required: true,
                help: "the .lua file to run",
            },
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
            Arg {
                name: "--signed-in",
                value: Value::Flag,
                required: false,
                help: "play as the account you are signed in to (default: signed out, so a test never writes your Cloud data)",
            },
        ],
        needs_gpu: false,
        writes_project: true,
        exits: &[(1, "the script raised, or something it did reported an error")],
        output: "one line per log entry, then a summary; with --json an object with \
                 `ok`, `errors`, `warnings`, `raised` and `log`",
        legacy: &[],
    },
    Verb {
        name: "shot",
        summary: "render a scene to a PNG, and exit",
        detail: "Draws one frame through the editor's own offscreen path — the same one the \
                 docked Game view, camera previews and render targets come through — so what \
                 lands in the file is what the editor would show.\n\n\
                 It looks through the scene's ACTIVE camera, or one named with --camera. A \
                 scene with no camera has no view and says so rather than inventing an angle.\n\n\
                 **Which frame you get.** By default the scene is not played: nothing has \
                 moved and no `start` has run, which is the right frame for \"what did my \
                 edit do\". With --after it is played first, and you get the frame a player \
                 would be looking at — the only useful one for a game that BUILDS ITS WORLD \
                 at runtime, whose scene file is a generator and a camera and whose \
                 unplayed picture is therefore an empty room. `run` plays a project and \
                 reports numbers; it writes no picture.\n\n\
                 **The UI is in the picture.** Every enabled UI layer is drawn the way the \
                 Game view draws it: world canvases in the scene, screen-space layers over \
                 the finished frame in z order at the scale their scale mode gives --size. \
                 Elements a script makes with `ui.make` in `start` exist only once the \
                 project has played, so they need --after; hand-authored ones are drawn as \
                 authored. --no-ui gives the world alone.\n\n\
                 The project's post-processing is applied — bloom, vignette, ambient \
                 occlusion, posterise, colour grading, depth of field, its own `stage post` \
                 shaders, and the retro presentation at its own resolution. Motion blur needs \
                 a previous frame: a single picture is left sharp, and a --frames sequence \
                 carries it from its second frame on.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "which scene, by path or by name (default: the project's entry scene)",
            },
            Arg {
                name: "--camera",
                value: Value::Text,
                required: false,
                help: "look through this camera node instead of the active one",
            },
            Arg {
                name: "--size",
                value: Value::Text,
                required: false,
                help: "WxH in pixels, or one number for a square (default: 960x540)",
            },
            Arg {
                name: "--after",
                value: Value::Text,
                required: false,
                help: "play the project for this long before drawing — `30s`, `1.5s` or a \
                       bare number of seconds, or `900f` for frames. Time is fixed and off \
                       the wall clock, so two runs give the same picture; a game that \
                       switches its own active camera is photographed through the one the \
                       GAME chose",
            },
            Arg {
                name: "--fps",
                value: Value::Text,
                required: false,
                help: "step frames at this display rate (default 60) while fixed ticks keep \
                       their own: at 144, update, lateUpdate and the interpolated transforms \
                       run between ticks the way a fast monitor runs them, so a camera that \
                       jitters only there jitters here. --seconds counts frames at this rate",
            },
            Arg {
                name: "--frame-jitter",
                value: Value::Text,
                required: false,
                help: "vary each frame's time by up to this many milliseconds either way, \
                       deterministically under --seed: uneven pacing, reproducible",
            },
            Arg {
                name: "--seed",
                value: Value::Text,
                required: false,
                help: "pin the game's randomness, so a project that generates its world \
                       produces the same picture twice (only meaningful with --after)",
            },
            Arg {
                name: "--frames",
                value: Value::Text,
                required: false,
                help: "draw this many consecutive frames, one fixed step apart, as \
                       `<out>-0001.png` and on — the world keeps playing between them \
                       (with --after). A single picture cannot show a thing that flickers",
            },
            Arg {
                name: "--every",
                value: Value::Text,
                required: false,
                help: "with --frames: draw and write only every Nth frame of the sequence; \
                       the world still plays every frame between them. For a long walk \
                       through a game whose every picture is not wanted, at a fraction \
                       of the time",
            },
            Arg {
                name: "--turn",
                value: Value::Text,
                required: false,
                help: "with --frames: yaw the camera by this many degrees over the \
                       sequence, nodding between 10° below and 60° above its forward \
                       three times — looking around. Without it every frame is drawn \
                       from the scene's own camera",
            },
            Arg {
                name: "--out",
                value: Value::Path,
                required: false,
                help: "where to write the PNG (default: <PROJECT>/<scene>.png)",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
            Arg {
                name: "--signed-in",
                value: Value::Flag,
                required: false,
                help: "play as the account you are signed in to (default: signed out, so a test never writes your Cloud data)",
            },
            Arg {
                name: "--timing",
                value: Value::Flag,
                required: false,
                help: "also report what each render pass cost on the GPU, in milliseconds — \
                       the per-pass split the editor's ⏱ panel shows, without a window — and \
                       what the CPU spent building and submitting the same frames (`render`, \
                       `scatter`, and named parts such as `renderCull`, `renderInstancing` and \
                       `renderPasses`). Needs a device with timestamp queries, and says so \
                       when there is none",
            },
            Arg {
                name: "--no-ui",
                value: Value::Flag,
                required: false,
                help: "the world alone: draw no UI layer over the picture. By default every \
                       enabled layer is drawn as the Game view draws it — screen-space ones \
                       over the finished frame, world canvases in the scene — so a menu, a \
                       HUD or a dialogue box is in the picture. Leave it out for a lighting \
                       comparison or a GI preview",
            },
        ],
        needs_gpu: true,
        writes_project: true,
        exits: &[(1, "the scene has no camera, or the file could not be written")],
        output: "a PNG at --out; the path on stdout, then one line per GPU pass under \
                 --timing; with --json an object with `ok`, `path`, `width`, `height`, \
                 `camera` and, under --timing, `timing` (`gpu_ms`, `passes`, and `cpu` with \
                 `cpu_ms` and `parts`)",
        legacy: &[],
    },
    Verb {
        name: "vfx",
        summary: "render a particle effect to PNGs across its own timeline, and exit",
        detail: "An effect is a thing that happens over time, so one frame is the wrong \
                 question: a burst reads as a blank frame before it fires and as drifting \
                 smoke after it, and both are correct. This renders a spread of moments \
                 across the effect's own span — the timeline plus however long its last \
                 particles outlive it — and says what second each picture is at, so the next \
                 run can ask for a moment between two of them with --at.\n\n\
                 Every moment is an independent deterministic scrub from t = 0, so --at 0.5 \
                 on its own gives exactly the frame a spread would put at 0.5s. The middle of \
                 an effect can be looked at without watching the start of it first.\n\n\
                 THE CAMERA IS THE SAME IN EVERY FRAME. It is framed once, on every moment at \
                 once, then held — the frames exist to be compared against each other, and \
                 two pictures at different zooms cannot be. With more than one frame they are \
                 also tiled into one contact sheet, which is the picture to look at first.\n\n\
                 With no --scene the effect is rendered alone on a bare stage: lighting, a \
                 flat background, and deliberately no ground plane or reference cube — those \
                 are things the author did not put in their effect. Pass --scene to see it in \
                 a level instead, at the node that carries it and through that scene's camera.\n\n\
                 Which moments are worth photographing is decided by LOOKING: the effect is \
                 rendered at thumbnail size across its whole timeline first, and the frames are \
                 spread over the part where something actually lands in the picture. So a burst \
                 that is over in a tenth of a second gets five frames of that tenth, not four \
                 frames of the empty second after it.\n\n\
                 Each frame reports how much of the picture the effect covers — measured off \
                 the rendered pixels, so the number can never disagree with the image beside \
                 it.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--effect",
                value: Value::Text,
                required: true,
                help: "which effect, by key (vfx/Sparks) or by name (Sparks)",
            },
            Arg {
                name: "--at",
                value: Value::Text,
                required: false,
                help: "render exactly these moments, in seconds (say 0,0.25,0.5)",
            },
            Arg {
                name: "--frames",
                value: Value::Text,
                required: false,
                help: "how many moments to spread across the effect's span (default: 5)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "render it inside this scene, through that scene's camera",
            },
            Arg {
                name: "--camera",
                value: Value::Text,
                required: false,
                help: "with --scene, look through this camera node instead of the active one",
            },
            Arg {
                name: "--background",
                value: Value::Text,
                required: false,
                help: "hex colour behind the effect (default: 1c1c21, a neutral dark grey)",
            },
            Arg {
                name: "--size",
                value: Value::Text,
                required: false,
                help: "WxH per frame, or one number for a square (default: 480x480)",
            },
            Arg {
                name: "--out",
                value: Value::Path,
                required: false,
                help: "directory to write the frames into (default: PROJECT)",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: true,
        writes_project: true,
        exits: &[(
            1,
            "there is no such effect, it emits nothing at any moment asked for, the scene has \
             no camera, or a file could not be written",
        )],
        output: "one PNG per moment (plus a contact sheet when there is more than one); their \
                 paths, times and live particle counts on stdout, or an object with --json",
        legacy: &[],
    },
    Verb {
        name: "run",
        summary: "run a project headlessly for a bounded time, and report what happened",
        detail: "The editor's own play loop with no window and no GPU: the scene-transition \
                 queue, script hot-reload, the frame pass, the fixed-rate tick pass and \
                 physics, all of it. Reports every warning, error and `print`, with the file \
                 and line that raised it, and says whether each happened while opening the \
                 project or while playing.\n\n\
                 Time is FIXED, never read off the clock, so two runs of one project agree. \
                 Frames step at 60 a second unless --fps says otherwise, with ticks at their \
                 own fixed rate either way, so a bug that only appears at a particular frame \
                 rate is reproduced by asking for that rate (and --frame-jitter for uneven \
                 pacing).\n\n\
                 Nothing draws and nothing is pressed: models are not registered (physics is \
                 unaffected — a mesh collider reads its triangles from the file), and every \
                 key reads as up. \"No errors\" means nothing raised, not that the game is \
                 good.\n\n\
                 Scripts play **signed out**: `account.state()` answers \"signedOut\" and \
                 nothing is written to your Floptle account, whatever a script presses. \
                 `cloud.*` reads still work. --signed-in plays as your account, and then \
                 its uploads are real. `shot` and `exec` do the same.\n\n\
                 **This verb writes no picture.** For the frame a player would be looking \
                 at, `shot --after 30s` plays the project the same way and then draws it.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "run this scene instead of the project's entry scene",
            },
            Arg {
                name: "--frames",
                value: Value::Text,
                required: false,
                help: "how many steps to run (default: 120)",
            },
            Arg {
                name: "--script-budget-ms",
                value: Value::Text,
                required: false,
                help: "how many milliseconds of its own CPU time one pass of a script may \
                       run before it is stopped as a runaway loop (default: the project's \
                       `script_budget_ms`, else 2000)",
            },
            Arg {
                name: "--seconds",
                value: Value::Text,
                required: false,
                help: "how much simulated time to run, instead of --frames",
            },
            Arg {
                name: "--fps",
                value: Value::Text,
                required: false,
                help: "step frames at this display rate (default 60) while fixed ticks keep \
                       their own: at 144, update, lateUpdate and the interpolated transforms \
                       run between ticks the way a fast monitor runs them, so a camera that \
                       jitters only there jitters here. --seconds counts frames at this rate",
            },
            Arg {
                name: "--frame-jitter",
                value: Value::Text,
                required: false,
                help: "vary each frame's time by up to this many milliseconds either way, \
                       deterministically under --seed: uneven pacing, reproducible",
            },
            Arg {
                name: "--seed",
                value: Value::Text,
                required: false,
                help: "pin the game's randomness — math.random and the no-seed rng() form — \
                       to this whole number, so two runs are the same run. Without it a game \
                       that re-randomises its cast or loot moves its own --timing and --alloc \
                       figures more than most changes do, and an A/B between two engine \
                       settings is noise",
            },
            Arg {
                name: "--ghosts",
                value: Value::Text,
                required: false,
                help: "join this many headless CLIENTS to the session the project hosts, \
                       through the same in-process harness the 🌐 panel's \"Host + join a \
                       local client\" button uses. Each gets its own world and receives real \
                       snapshots, so the half of a multiplayer game that is only true across \
                       the wire — a client's mirror, targeted RPCs, late joiners, and above \
                       all interest management, whose promise is about what a client is NOT \
                       sent — can be checked without a person at a GUI or a second machine. \
                       The report says how many connected and how many replicated nodes each \
                       one can see. FLOPTLE_NET_IMPAIR degrades their links like any other",
            },
            Arg {
                name: "--join",
                value: Value::Text,
                required: false,
                help: "be a CLIENT of a server in another process — the address a `floptle \
                       serve` is listening on. The other half of --ghosts, and the shape a \
                       dedicated-server project actually ships in: this is the real QUIC \
                       transport rather than the loopback hub, so it is the only way to test \
                       the wire itself. The project's OWN scripts run as the client, so \
                       net.isServer() answers false and the game does its own asserting. \
                       A joined run keeps REAL time — each step waits for its tick, so the \
                       client stays in step with the server for the whole span instead of \
                       racing ahead and being dropped; --seconds is wall seconds here, and \
                       --timing still reports the step's own cost. \
                       Cannot be combined with --ghosts, which hosts",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
            Arg {
                name: "--signed-in",
                value: Value::Flag,
                required: false,
                help: "play as the account you are signed in to (default: signed out, so a test never writes your Cloud data)",
            },
            Arg {
                name: "--alloc",
                value: Value::Flag,
                required: false,
                help: "also report how much Lua heap a frame allocates, and which scripts \
                       allocate it. Measured across a window in the middle of the run with \
                       the collector STOPPED — which is the only way it can be measured, and \
                       means the heap grows unchecked across that window, so a --timing \
                       figure from the SAME run is not representative. Needs a span of at \
                       least 12 steps, and says so when it does not have one",
            },
            Arg {
                name: "--timing",
                value: Value::Flag,
                required: false,
                help: "also report what the steps really cost, as a distribution of \
                       milliseconds — p50, p95, p99 and the worst. The span itself stays \
                       fixed; this measures the machine, not the game clock",
            },
            Arg {
                name: "--steam",
                value: Value::Flag,
                required: false,
                help: "initialize Steam (the project's app id, or Spacewar 480 if unset) and \
                       pump it once per step — off by default, since most runs (CI included) \
                       have no Steam client to talk to",
            },
        ],
        needs_gpu: false,
        // It opens the project the way the editor does, and that tops up a
        // project's seeded files (the input map, the example shaders). Said
        // here because a caller reads this field to know whether to expect its
        // working tree to change.
        writes_project: true,
        exits: &[(1, "something raised while opening or playing")],
        output: "one line per log entry, then a summary; with --json an object with \
                 `ok`, `steps`, `errors`, `warnings` and `log`, plus `timing` under \
                 --timing, `alloc` (with a per-script `by_script` list) under --alloc, and \
                 `seed` under --seed",
        legacy: &[],
    },
    Verb {
        name: "api",
        summary: "search what a script can call, and exit",
        detail: "Reads the same table the editor's Docs tab, its autocomplete and its hover \
                 docs read, and that `docs/lua-api.md` is generated from — so the answer here \
                 is the answer the tool gives.\n\n\
                 With no query it prints every name there is, grouped. With one it prints the \
                 matches best-first: an exact name, then the part after the last dot or colon, \
                 then a prefix, then anything containing it, then a match in the description.",
        args: &[
            Arg {
                name: "QUERY",
                value: Value::Text,
                required: false,
                help: "a name, part of one, or a word from its description",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[(1, "nothing matched — the way `grep` answers")],
        output: "the matching entries; with --json an object with `matched` and `entries`",
        legacy: &[],
    },
    Verb {
        name: "inspect",
        summary: "print what is in a project, or in one scene, and exit",
        detail: "With no options it describes the project: what it is called, what version it \
                 was stamped with, and every scene with a node count. With --scene it prints \
                 that scene's nodes as a tree. With --select it prints the nodes that match, \
                 and under --json each one carries its whole document — which is what to read \
                 before patching a scene by hand.\n\n\
                 A --select query is a name by default (case-insensitive, any part of it), or \
                 one of `id:N`, `type:Sprite`, `script:player`.\n\n\
                 It reads the FILES, not a running world: the caller is usually about to edit \
                 them.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "one scene, by path or by name",
            },
            Arg {
                name: "--select",
                value: Value::Text,
                required: false,
                help: "only nodes matching this: a name, or id:N / type:T / script:K",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[(
            1,
            "the project or the named scene could not be read, or --select matched nothing \
             (the way `grep` answers)",
        )],
        output: "a description on stdout; with --json an object whose shape depends on \
                 whether --scene or --select was given",
        legacy: &[],
    },
    Verb {
        name: "check",
        summary: "report anything wrong with a project, and exit",
        detail: "Loads every scene, prefab, effect and material, compiles every shader and every \
                 script under scripts/ without running them, runs the engine's own wiring \
                 checks, and reports every reference that does not resolve to a file, and every \
                 absolute path, which resolves only on the machine that wrote it. No window \
                 and no GPU. A `.ron` file that parses is not a scene that works, and this is \
                 the difference.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
            Arg {
                name: "--fix",
                value: Value::Flag,
                required: false,
                help: "first rewrite every absolute path inside the project to a project-relative \
                       one, in every .ron file, then check",
            },
        ],
        needs_gpu: false,
        // Only with --fix.
        writes_project: true,
        exits: &[(1, "something in the project is wrong")],
        output: "one line per finding, then a count; with --json an object with \
                 `ok`, `examined`, `errors`, `warnings` and `findings`",
        legacy: &[],
    },
    Verb {
        name: "lint",
        summary: "report what a project would have to change to switch its vec3, and exit",
        detail: "Scans every script for the two things that differ between `script_vec3: Exact` \
                 and `Fast`: a vec3 component being assigned, which raises in `fast` \
                 because a native vector is immutable, and a `type()` asked about a vec3, which \
                 answers \"vector\" there instead of \"table\" and so silently takes the \
                 other branch. Everything else about the two is identical. This is a textual \
                 scan and not a type checker: it finds the common shapes and says so rather \
                 than implying it found them all.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--vec3",
                value: Value::Flag,
                required: false,
                help: "the vec3 migration checklist (currently the only lint, and the default)",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[(1, "the project has something to change before switching")],
        output: "one line per finding with the fix, then a count; with --json an object with \
                 `ok`, `scanned`, `findings` and `complete`",
        legacy: &[],
    },
    Verb {
        name: "serve",
        summary: "run a project as an authoritative dedicated server, until interrupted",
        detail: "The same server `floptle-runtime --server` runs — this is where to type it, \
                 so one command line covers the engine. No window, no GPU, and it does not \
                 return: it ticks the scene and replicates it until something stops it.\n\n\
                 Give it a PORT to listen directly, or a RELAY address to be reachable from \
                 behind a router — the relay prints a lobby code for players to join with. \
                 **They are alternatives, not a pair**: through a relay the server makes one \
                 outbound connection and listens on nothing, so a PORT passed alongside is \
                 not bound, and it says so at startup rather than leaving you to find out \
                 from an address that reaches nothing. With neither it refuses, because a \
                 server nobody can reach is not a server.\n\n\
                 The scene needs Networked nodes, or a session would replicate nothing, and \
                 it must not be a rollback scene: a rollback match is simulated by every \
                 peer and hosted by one of the players, so there is nothing here to drive \
                 it. Both are refused by name rather than served empty.",
        args: &[
            Arg {
                name: "PROJECT",
                value: Value::Path,
                required: false,
                help: "the project directory (default: assets/)",
            },
            Arg {
                name: "--scene",
                value: Value::Text,
                required: false,
                help: "which scene to serve (default: the project's entry scene)",
            },
            Arg {
                name: "--port",
                value: Value::Text,
                required: false,
                help: "listen on this port. Ignored when --relay is given — a relayed server \
                       binds nothing, and says so",
            },
            Arg {
                name: "--relay",
                value: Value::Text,
                required: false,
                help: "reach players through this relay instead, and print a lobby code",
            },
            Arg {
                name: "--tick",
                value: Value::Text,
                required: false,
                help: "simulation rate in Hz (default: 60)",
            },
            Arg {
                name: "--interest",
                value: Value::Text,
                required: false,
                help: "only replicate what is within this many units of a player",
            },
            Arg {
                name: "--budget",
                value: Value::Text,
                required: false,
                help: "replication bandwidth ceiling, in BYTES PER SECOND. Only meaningful \
                       alongside --interest",
            },
            Arg {
                name: "--max-players",
                value: Value::Text,
                required: false,
                help: "refuse joins past this many players. Unset means the scene's own limit \
                       applies",
            },
            Arg {
                name: "--lobby-code",
                value: Value::Text,
                required: false,
                help: "reclaim this lobby code instead of being given a new one. Only honoured \
                       when the relay has reserved that code for this game's key — otherwise a \
                       fresh code comes back as usual. Also read from FLOPTLE_LOBBY_CODE",
            },
            Arg {
                name: "--status-file",
                value: Value::Path,
                required: false,
                help: "write live status as JSON to this path, rewritten on a timer: peers, \
                       uptime, tick_p95_ms, the lobby code, and the port or relay the server \
                       is actually reachable on. Written temp-file-and-rename, so a reader \
                       never sees a torn one. This is how a supervisor learns the lobby code \
                       — the server is told it by the relay at registration and has no other \
                       way to report it",
            },
            Arg {
                name: "--script-budget-ms",
                value: Value::Text,
                required: false,
                help: "how long one tick's scripts may run before the pass is abandoned, in \
                       milliseconds; 3 overruns in a row stop the script. Default 500. The editor and a player build \
                       allow 2000; a server has nobody at the keyboard to press Stop",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[
            (
                1,
                "the scene could not be loaded, has no Networked nodes, or is a rollback \
                 scene no dedicated server can drive",
            ),
            (3, "there was nothing wrong with the request, but it could not listen — the \
                 port is taken, or the relay refused"),
        ],
        output: "a line naming what it is listening on (and the lobby code, with --relay), \
                 then a heartbeat while it runs",
        legacy: &["floptle-runtime --server"],
    },
    Verb {
        name: "doctor",
        summary: "report what this machine can run, and exit",
        detail: "`help --json` marks which commands need a display. This says whether the \
                 machine reading it has one — and it answers by BUILDING the renderer rather \
                 than by asking the adapter what it supports, because those are different \
                 questions. An OpenGL adapter exists, reports itself happily, and cannot \
                 build floptle's shaders.\n\n\
                 Exits non-zero when the machine cannot render, so a script can branch on it \
                 before reaching for `shot` or `bake gi`.",
        args: &[Arg {
            name: "--json",
            value: Value::Flag,
            required: false,
            help: "answer as JSON",
        }],
        needs_gpu: false,
        writes_project: false,
        exits: &[(1, "this machine cannot render — the commands marked `needsGpu` will not run")],
        output: "the engine version, the graphics adapter, and whether the renderer builds; \
                 with --json an object with `engine`, `adapter`, `canRender` and `whyNot`",
        legacy: &[],
    },
    Verb {
        name: "version",
        summary: "print the engine version and exit",
        detail: "",
        args: &[Arg {
            name: "--json",
            value: Value::Flag,
            required: false,
            help: "answer as JSON",
        }],
        needs_gpu: false,
        writes_project: false,
        exits: &[],
        output: "`{\"engine\":…,\"version\":…}` with --json, otherwise one line",
        legacy: &["--version", "-V"],
    },
    Verb {
        name: "help",
        summary: "describe the command line, or one verb of it",
        detail: "With --json it publishes the whole surface: every verb, every argument, every \
                 exit code, what each verb returns, whether it needs a GPU and whether it \
                 writes to your project. Read it once instead of scraping --help.",
        args: &[
            Arg {
                name: "VERB",
                value: Value::Text,
                required: false,
                help: "describe just this verb",
            },
            Arg {
                name: "--json",
                value: Value::Flag,
                required: false,
                help: "answer as JSON",
            },
        ],
        needs_gpu: false,
        writes_project: false,
        exits: &[(1, "no such verb")],
        output: "help text, or the whole table as JSON with --json",
        legacy: &["--help", "-h"],
    },
];

/// What the caller should do next.
pub(crate) enum Outcome {
    /// The command line held no verb — run the original argument loop.
    Legacy,
    /// A verb ran to completion. Exit with this code.
    Exit(i32),
    /// A verb that needs a window. The editor starts with these.
    Launch { project: Option<PathBuf>, player: bool, steam: bool, script_budget_ms: Option<u64> },
}

/// `floptle --help`, the flag form.
///
/// Prints the verb help, then the flags those verbs replaced — because the flags
/// still work and somebody's script is built on one. Generated from the same
/// table, so the old surface cannot be documented into existence after it stops
/// being true, and the long hand-written help string this replaced cannot drift
/// from what the binary accepts.
pub(crate) fn print_help_and_flags() {
    let _ = command().print_long_help();
    floptle_say::say!("\n\nThe flags this tool has always taken still work:\n");
    let width = VERBS.iter().map(|v| v.legacy.join(", ").len()).max().unwrap_or(0);
    for v in VERBS {
        if v.legacy.is_empty() {
            continue;
        }
        floptle_say::say!("  {:<width$}  now `floptle {}`", v.legacy.join(", "), v.name);
    }
    floptle_say::say!(
        "\nA `floptle-game.ron` manifest next to the binary implies `play` — that is how an\n\
         exported game runs."
    );
}

/// Is `arg` the name of a verb (or the head of a nested one)?
pub(crate) fn is_verb_head(arg: &str) -> bool {
    VERBS.iter().any(|v| v.split().0 == arg)
}

/// Read the command line.
///
/// Returns [`Outcome::Legacy`] unless `args[1]` is a verb, so a bare project
/// path still reaches the code that serves it.
pub(crate) fn dispatch(args: &[String]) -> Outcome {
    let Some(first) = args.get(1) else { return Outcome::Legacy };
    if !is_verb_head(first) {
        return Outcome::Legacy;
    }
    // **A closed pipe is not a crash.** Rust starts every process with SIGPIPE
    // ignored, so `floptle inspect … | head` makes `println!` return epipe,
    // which panics — and this binary files a crash report on panic, so using
    // `head` ends with a note asking the user to report a bug. Restoring the
    // default disposition makes the process die quietly the way every other
    // command-line tool does.
    //
    // Only on the verb path. The flags the Hub drives keep exactly
    // the behaviour they shipped with, and this binary is also a GUI: a window
    // whose stdout pipe closes should not take the editor down with it.
    sigpipe(SigPipe::Fatal);
    let m = match command().try_get_matches_from(args) {
        Ok(m) => m,
        Err(e) => {
            // clap writes its own message, including the did-you-mean that is
            // most of the reason this dependency is here. Usage errors are 2;
            // an explicit --help/--version is not an error.
            let _ = e.print();
            return Outcome::Exit(if e.use_stderr() { 2 } else { 0 });
        }
    };
    let out = run(&m);
    // **…and three verbs are not command-line tools at all.** `open`, `play` and
    // `bake gi` go on to run the whole editor, and the paragraph above says why
    // that must not die on a closed pipe — but the reset happened before the
    // parse, so it had been reaching them. `floptle play game | head -5` killed
    // the game the moment `head` left. Nothing has been printed yet on this
    // path, so putting it back here costs nothing.
    if matches!(out, Outcome::Launch { .. }) {
        sigpipe(SigPipe::Ignored);
    }
    out
}

/// What a write to a closed pipe does.
enum SigPipe {
    /// The default disposition, and what every other command-line tool has:
    /// the process dies quietly.
    Fatal,
    /// What Rust sets at startup, which turns the write into an error, which
    /// `println!` turns into a panic, which this binary turns into a crash
    /// report.
    Ignored,
}

fn sigpipe(#[allow(unused_variables)] how: SigPipe) {
    #[cfg(unix)]
    // Safety: setting a signal disposition on the main thread before any of the
    // editor's threads exist. `SIG_DFL` is what the process would have had if
    // Rust had not changed it at startup.
    unsafe {
        libc::signal(
            libc::SIGPIPE,
            match how {
                SigPipe::Fatal => libc::SIG_DFL,
                SigPipe::Ignored => libc::SIG_IGN,
            },
        );
    }
}

/// Build the parser from [`VERBS`].
fn command() -> clap::Command {
    use clap::{Arg as ClapArg, ArgAction, Command};

    fn arg_of(a: &'static Arg) -> ClapArg {
        let mut c = ClapArg::new(a.id()).help(a.help);
        if a.is_option() {
            c = c.long(a.id());
            match a.value {
                Value::Flag => c = c.action(ArgAction::SetTrue),
                _ => c = c.action(ArgAction::Set).value_name(a.id().to_uppercase()),
            }
        } else {
            c = c.value_name(a.name).action(ArgAction::Set);
        }
        if let Some(choices) = a.value.choices() {
            c = c.value_parser(clap::builder::PossibleValuesParser::new(choices));
        }
        c.required(a.required)
    }

    fn leaf(v: &'static Verb, name: &'static str) -> Command {
        let mut c = Command::new(name).about(v.summary);
        if !v.detail.is_empty() {
            c = c.long_about(format!("{}\n\n{}", v.summary, v.detail));
        }
        for a in v.args {
            c = c.arg(arg_of(a));
        }
        c
    }

    let mut root = Command::new("floptle")
        .about(concat!(
            "The Floptle engine.\n\n",
            "With no verb, a bare path opens that project in the editor, and the flags this \
             tool has always taken keep working. `floptle help --json` describes every verb, \
             its arguments, its exit codes and what it returns."
        ))
        .version(crate::distribution_version())
        .subcommand_required(false)
        .disable_help_subcommand(true)
        .disable_version_flag(true);

    // Flat rows, nested where a name carries a space.
    let mut nested: Vec<(&'static str, Vec<Command>)> = Vec::new();
    for v in VERBS {
        match v.split() {
            (head, None) => root = root.subcommand(leaf(v, head)),
            (head, Some(tail)) => {
                let child = leaf(v, tail);
                match nested.iter_mut().find(|(h, _)| *h == head) {
                    Some((_, kids)) => kids.push(child),
                    None => nested.push((head, vec![child])),
                }
            }
        }
    }
    for (head, kids) in nested {
        let mut group = clap::Command::new(head)
            .about(group_summary(head))
            .subcommand_required(true)
            .arg_required_else_help(true);
        for k in kids {
            group = group.subcommand(k);
        }
        root = root.subcommand(group);
    }
    root
}

/// The one-liner for a verb group, built from the children so it cannot go
/// stale when one is added.
fn group_summary(head: &str) -> String {
    let kids: Vec<&str> = VERBS
        .iter()
        .filter_map(|v| match v.split() {
            (h, Some(tail)) if h == head => Some(tail),
            _ => None,
        })
        .collect();
    let what = match head {
        "cloud" => "the game's setup on Floptle Cloud",
        _ => "the offline bakes",
    };
    format!("{what}: {}", kids.join(", "))
}

/// Run whichever verb matched.
fn run(m: &clap::ArgMatches) -> Outcome {
    let path = |m: &clap::ArgMatches, id: &str| m.get_one::<String>(id).map(PathBuf::from);
    let text = |m: &clap::ArgMatches, id: &str| m.get_one::<String>(id).cloned();

    match m.subcommand() {
        Some(("new", a)) => {
            let dir = path(a, "DIR").expect("required");
            let stamp = text(a, "engine-version").unwrap_or_else(crate::distribution_version);
            let template =
                text(a, "template").unwrap_or_else(|| crate::templates::EMPTY.to_string());
            if !crate::templates::known(&template) {
                floptle_say::say_err!(
                    "unknown template \"{template}\" — try one of: {}",
                    crate::templates::names().join(", ")
                );
                return Outcome::Exit(2);
            }
            Outcome::Exit(crate::new_project(&dir, &stamp, &template, !a.get_flag("no-examples")))
        }
        Some(("templates", _)) => {
            crate::print_templates();
            Outcome::Exit(0)
        }
        Some(("open", a)) => {
            Outcome::Launch { project: path(a, "PROJECT"), player: false, steam: false, script_budget_ms: None }
        }
        Some(("play", a)) => match script_budget_ms(a) {
            Ok(script_budget_ms) => Outcome::Launch {
                project: path(a, "PROJECT"),
                player: true,
                steam: a.get_flag("steam"),
                script_budget_ms,
            },
            Err(code) => Outcome::Exit(code),
        },
        Some(("export", a)) => {
            let project = path(a, "PROJECT").expect("required");
            let out = path(a, "OUT").expect("required");
            let platform = text(a, "PLATFORM").expect("required");
            let title = text(a, "title").unwrap_or_else(|| default_title(&project));
            let scene = text(a, "scene");
            let label = text(a, "label");
            Outcome::Exit(crate::export::headless_export(
                &project,
                &out,
                &platform,
                &title,
                scene.as_deref(),
                label.as_deref(),
            ))
        }
        Some(("ship", a)) => {
            let project = path(a, "PROJECT").expect("required");
            let title = text(a, "title").unwrap_or_else(|| default_title(&project));
            Outcome::Exit(crate::ship::run(
                &project,
                &title,
                text(a, "scene").as_deref(),
                text(a, "label").as_deref(),
                a.get_flag("fresh"),
                a.get_flag("json"),
            ))
        }
        Some(("cloud", a)) => match a.subcommand() {
            Some(("collections", b)) => Outcome::Exit(crate::cloud_collections::run(
                &path(b, "PROJECT").expect("required"),
                b.get_flag("apply"),
                b.get_flag("json"),
            )),
            _ => Outcome::Exit(2),
        },
        Some(("migrate", a)) => {
            let dir = path(a, "DIR").expect("required");
            let stamp = text(a, "engine-version").unwrap_or_else(crate::distribution_version);
            Outcome::Exit(crate::migrate_project(&dir, &stamp))
        }
        Some(("bake", a)) => match a.subcommand() {
            Some(("clips", b)) => {
                let project = path(b, "PROJECT").expect("required");
                let model = text(b, "MODEL").expect("required");
                Outcome::Exit(crate::extract_clips_cmd(&project, &model))
            }
            Some(("gi", b)) => Outcome::Exit(crate::bake::run(
                &path(b, "PROJECT").unwrap_or_else(|| PathBuf::from("assets")),
                text(b, "scene").as_deref(),
                b.get_flag("json"),
            )),
            Some(("nav", b)) => Outcome::Exit(crate::bake::run_nav(
                &path(b, "PROJECT").unwrap_or_else(|| PathBuf::from("assets")),
                text(b, "scene").as_deref(),
                b.get_flag("json"),
            )),
            _ => Outcome::Exit(2),
        },
        Some(("exec", a)) => {
            signed_in_or_not(a);
            let script = path(a, "SCRIPT").expect("required");
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            Outcome::Exit(crate::exec::run(&project, &script, a.get_flag("json")))
        }
        Some(("shot", a)) => {
            signed_in_or_not(a);
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            let scene = text(a, "scene");
            let size = match text(a, "size").as_deref().map(crate::shot::parse_size) {
                Some(Err(e)) => {
                    floptle_say::say_err!("{e}");
                    return Outcome::Exit(2);
                }
                Some(Ok(s)) => s,
                // 960x540: a sixteen-by-nine frame big enough to read a label
                // in and small enough to render and look at in a second.
                None => (960, 540),
            };
            let out = path(a, "out")
                .unwrap_or_else(|| crate::shot::default_out(&project, scene.as_deref()));
            // Parsed here rather than by clap, so a bad value reads as a usage
            // error naming the flag — the same reason `run` parses its own span.
            let after = match text(a, "after").as_deref().map(crate::shot::parse_after) {
                Some(Err(e)) => {
                    floptle_say::say_err!("{e}");
                    return Outcome::Exit(2);
                }
                Some(Ok(t)) => Some(t),
                None => None,
            };
            let seed = match text(a, "seed").as_deref().map(str::parse::<u32>) {
                Some(Err(_)) => {
                    floptle_say::say_err!("--seed wants a whole number");
                    return Outcome::Exit(2);
                }
                Some(Ok(n)) => Some(n),
                None => None,
            };
            if seed.is_some() && after.is_none() {
                floptle_say::say_err!(
                    "--seed pins the randomness of a session that is played, and this shot \
                     is of the unplayed scene — add --after, or drop --seed"
                );
                return Outcome::Exit(2);
            }
            let pace = match pace_of(a, seed) {
                Ok(p) => p,
                Err(e) => {
                    floptle_say::say_err!("{e}");
                    return Outcome::Exit(2);
                }
            };
            Outcome::Exit(crate::shot::run(crate::shot::Args {
                root: &project,
                scene: scene.as_deref(),
                camera: text(a, "camera").as_deref(),
                size,
                out: &out,
                json: a.get_flag("json"),
                timing: a.get_flag("timing"),
                after,
                seed,
                no_ui: a.get_flag("no-ui"),
                frames: text(a, "frames").and_then(|t| t.parse().ok()).unwrap_or(1),
                every: text(a, "every").and_then(|t| t.parse().ok()).unwrap_or(1).max(1),
                turn: text(a, "turn").and_then(|t| t.parse().ok()).unwrap_or(0.0),
                pace,
            }))
        }
        Some(("vfx", a)) => {
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            let effect = text(a, "effect").expect("required");
            let at = match text(a, "at").as_deref().map(crate::vfx_shot::parse_times) {
                Some(Err(e)) => {
                    floptle_say::say_err!("{e}");
                    return Outcome::Exit(2);
                }
                Some(Ok(t)) => Some(t),
                None => None,
            };
            let frames = match text(a, "frames").as_deref().map(str::parse::<usize>) {
                Some(Ok(0)) => {
                    floptle_say::say_err!("--frames 0 asks for no pictures");
                    return Outcome::Exit(2);
                }
                Some(Ok(n)) => n,
                Some(Err(_)) => {
                    floptle_say::say_err!("--frames wants a whole number of moments");
                    return Outcome::Exit(2);
                }
                // Five: enough to tell a start from a middle from an end with
                // two spare, and few enough to look at in one sheet.
                None => 5,
            };
            let size = match text(a, "size").as_deref().map(crate::shot::parse_size) {
                Some(Err(e)) => {
                    floptle_say::say_err!("{e}");
                    return Outcome::Exit(2);
                }
                Some(Ok(s)) => s,
                // Square, because an effect on the bare stage has no aspect of
                // its own — and small enough that five of them tile into a sheet
                // nothing has to shrink to show.
                None => (480, 480),
            };
            let background = match text(a, "background").as_deref().map(crate::vfx_shot::parse_color)
            {
                Some(Err(e)) => {
                    floptle_say::say_err!("{e}");
                    return Outcome::Exit(2);
                }
                Some(Ok(c)) => Some(c),
                None => None,
            };
            Outcome::Exit(crate::vfx_shot::run(crate::vfx_shot::Args {
                root: &project,
                effect: &effect,
                scene: text(a, "scene").as_deref(),
                camera: text(a, "camera").as_deref(),
                at,
                frames,
                size,
                background,
                out: path(a, "out"),
                json: a.get_flag("json"),
            }))
        }
        Some(("run", a)) => {
            signed_in_or_not(a);
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            // **Parsed here, and parsed as what it is.** Not by clap's value
            // parser, so a bad number reads as a usage error with the flag
            // named — and `--frames` as a whole number rather than a float,
            // because every float that is not one is a silent wrong answer:
            // `nan` passes any comparison you write and casts to 0, so the verb
            // ran nothing and exited 0; `inf` casts to `u32::MAX`, which is
            // eight hundred days of simulated time and reads as a hang; and
            // `2.7` quietly becomes 2. A frame count is an integer.
            let frames = match text(a, "frames") {
                None => None,
                Some(v) => match v.parse::<u32>() {
                    Ok(0) => {
                        floptle_say::say_err!("--frames wants at least one frame");
                        return Outcome::Exit(2);
                    }
                    Ok(n) => Some(n),
                    Err(_) => {
                        floptle_say::say_err!("--frames wants a whole number of frames, not {v:?}");
                        return Outcome::Exit(2);
                    }
                },
            };
            // Seconds really is a float — half a second is a fair thing to ask
            // for — so the check is that it names a length: finite, positive.
            let seconds = match text(a, "seconds") {
                None => None,
                Some(v) => match v.parse::<f32>() {
                    Ok(s) if s.is_finite() && s > 0.0 => Some(s),
                    Ok(_) => {
                        floptle_say::say_err!("--seconds wants a positive length of time, not {v:?}");
                        return Outcome::Exit(2);
                    }
                    Err(_) => {
                        floptle_say::say_err!("--seconds wants a number, not {v:?}");
                        return Outcome::Exit(2);
                    }
                },
            };
            if frames.is_some() && seconds.is_some() {
                floptle_say::say_err!("--frames and --seconds both say how long to run; pick one");
                return Outcome::Exit(2);
            }
            let span = match (frames, seconds) {
                (_, Some(s)) => crate::run::Span::Seconds(s),
                (Some(f), _) => crate::run::Span::Frames(f),
                // Two seconds of simulated time: long enough for a `start` to
                // run, a body to fall and a script to raise, short enough to
                // sit through after every edit.
                (None, None) => crate::run::Span::Frames(120),
            };
            let seed = match text(a, "seed") {
                None => None,
                Some(v) => match v.trim().parse::<u32>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        floptle_say::say_err!("--seed wants a whole number from 0 to 4294967295, not {v:?}");
                        return Outcome::Exit(2);
                    }
                },
            };
            if a.contains_id("ghosts")
                && text(a, "ghosts").is_some()
                && text(a, "join").is_some()
            {
                floptle_say::say_err!(
                    "--ghosts hosts a session and --join joins somebody else's; a run can do \
                     one or the other"
                );
                return Outcome::Exit(2);
            }
            let pace = match pace_of(a, seed) {
                Ok(p) => p,
                Err(e) => {
                    floptle_say::say_err!("{e}");
                    return Outcome::Exit(2);
                }
            };
            let ghosts = match text(a, "ghosts").as_deref().map(str::parse::<u32>) {
                Some(Ok(0)) => {
                    floptle_say::say_err!("--ghosts 0 asks for no clients, which is what run does anyway");
                    return Outcome::Exit(2);
                }
                Some(Ok(n)) => n,
                Some(Err(_)) => {
                    floptle_say::say_err!("--ghosts wants a whole number of clients");
                    return Outcome::Exit(2);
                }
                None => 0,
            };
            let script_budget_ms = match script_budget_ms(a) {
                Ok(b) => b,
                Err(code) => return Outcome::Exit(code),
            };
            Outcome::Exit(crate::run::run(
                &project,
                text(a, "scene").as_deref(),
                span,
                crate::run::Options {
                    script_budget_ms,
                    json: a.get_flag("json"),
                    steam: a.get_flag("steam"),
                    timing: a.get_flag("timing"),
                    alloc: a.get_flag("alloc"),
                    seed,
                    ghosts,
                    join: text(a, "join"),
                    pace,
                },
            ))
        }
        Some(("serve", a)) => {
            // **Built for the runtime's own parser, not parsed again here.**
            // `ServerArgs::parse` is the one hand-written parser in this repo
            // with tests, it validates every value (a tick rate of zero, a port
            // that is not a number) and it reports unknown flags rather than
            // ignoring them. Handing it the shape it expects means `serve` and
            // `--server` cannot disagree about what a flag means.
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            let argv = serve_argv(&project, |flag| text(a, flag));
            // **Somewhere to listen is a command-line question, so it is asked
            // here.** The server answers it with the same code it uses for "this
            // scene cannot be served", and those are 2 and 1 in this command
            // line — a caller has to be able to tell "you typed it wrong" from
            // "your project is wrong". Asking first is what makes every 2 the
            // server returns afterwards unambiguous.
            if text(a, "port").is_none() && text(a, "relay").is_none() {
                floptle_say::say_err!(
                    "a dedicated server needs somewhere to listen: --port <n> or --relay <addr>"
                );
                return Outcome::Exit(2);
            }
            match crate::dedicated::ServerArgs::parse(&argv) {
                Ok(args) => Outcome::Exit(match crate::dedicated::run(args) {
                    // The server's "cannot serve this scene" is this command
                    // line's 1: the project is wrong, not the invocation. Its 3
                    // (could not bind, relay refused) passes through as its own
                    // thing, because neither of those is either.
                    2 => 1,
                    other => other,
                }),
                Err(e) => {
                    floptle_say::say_err!("{e}");
                    Outcome::Exit(2)
                }
            }
        }
        Some(("doctor", a)) => Outcome::Exit(crate::doctor::run(a.get_flag("json"))),
        Some(("api", a)) => Outcome::Exit(crate::ide::cli_reference(
            text(a, "QUERY").as_deref(),
            a.get_flag("json"),
        )),
        Some(("inspect", a)) => {
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            Outcome::Exit(crate::inspect::run(
                &project,
                text(a, "scene").as_deref(),
                text(a, "select").as_deref(),
                a.get_flag("json"),
            ))
        }
        Some(("lint", a)) => {
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            // `--vec3` is accepted and is currently the only lint there is, so
            // its absence means the same thing rather than nothing. When a
            // second one arrives this becomes a choice; until then, refusing to
            // run without a flag whose only value is the default would be
            // ceremony.
            Outcome::Exit(crate::lint_vec3::run(&project, a.get_flag("json")))
        }
        Some(("check", a)) => {
            let project = path(a, "PROJECT").unwrap_or_else(|| PathBuf::from("assets"));
            Outcome::Exit(crate::check::run(&project, a.get_flag("json"), a.get_flag("fix")))
        }
        Some(("version", a)) => {
            if a.get_flag("json") {
                floptle_say::say!(
                    "{}",
                    serde_json::json!({
                        "engine": floptle_core::ENGINE_NAME,
                        "version": crate::distribution_version(),
                    })
                );
            } else {
                floptle_say::say!("{} {}", floptle_core::ENGINE_NAME, crate::distribution_version());
            }
            Outcome::Exit(0)
        }
        Some(("help", a)) => {
            let verb = text(a, "VERB");
            if a.get_flag("json") {
                return help_json(verb.as_deref());
            }
            help_text(verb.as_deref())
        }
        _ => Outcome::Legacy,
    }
}

/// The `--server` command line `serve` hands the runtime's own parser: the
/// project, then every value flag the verb table declares that was given.
/// Read off the table rather than a list written here, so a flag added to
/// `serve` cannot be accepted by this command line and dropped on the way —
/// which is how `--status-file` and `--max-players` were once taken and
/// ignored, exit 0.
fn serve_argv(project: &Path, given: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut argv: Vec<String> = vec!["--server".into(), project.to_string_lossy().into_owned()];
    let serve = VERBS.iter().find(|v| v.name == "serve").expect("the serve verb");
    for arg in serve.args {
        let Some(flag) = arg.name.strip_prefix("--") else { continue };
        if matches!(arg.value, Value::Flag) {
            continue;
        }
        if let Some(v) = given(flag) {
            argv.push(arg.name.into());
            argv.push(v);
        }
    }
    argv
}

/// The title an export takes when none was given: the project directory's name.
/// A headless verb plays signed out unless `--signed-in` asks otherwise: the
/// stored session is the developer's own, and a test that reaches an upload
/// path would write to their live Cloud data as them. Said on stderr, so
/// `--json` on stdout stays one object.
fn signed_in_or_not(a: &clap::ArgMatches) {
    if a.get_flag("signed-in") {
        floptle_say::say_err!("signed in as your Floptle account (--signed-in): uploads are real");
    } else {
        floptle_script::keep_account_signed_out();
        floptle_say::say_err!("signed out (a test never uses your account; --signed-in to)");
    }
}

/// `--script-budget-ms`, for `run` and `play`: a whole, non-zero number of
/// milliseconds, or the usage error that names the flag.
fn script_budget_ms(a: &clap::ArgMatches) -> Result<Option<u64>, i32> {
    match a.get_one::<String>("script-budget-ms") {
        None => Ok(None),
        Some(v) => match v.parse::<u64>() {
            Ok(0) | Err(_) => {
                floptle_say::say_err!("--script-budget-ms wants a whole number of milliseconds above 0, not {v:?}");
                Err(2)
            }
            Ok(ms) => Ok(Some(ms)),
        },
    }
}

fn default_title(project: &Path) -> String {
    project
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "game".into())
}

/// `floptle help [VERB]`.
fn help_text(verb: Option<&str>) -> Outcome {
    let mut cmd = command();
    let Some(name) = verb else {
        let _ = cmd.print_long_help();
        floptle_say::say!();
        return Outcome::Exit(0);
    };
    // A nested verb can be asked for either way: `help bake` or `help "bake gi"`.
    let mut parts = name.split_whitespace();
    // `floptle help " "` is a verb name made only of spaces; a help command
    // must never exit saying nothing at all.
    let Some(head) = parts.next() else {
        floptle_say::say_err!("`{name}` is not a verb name — try `floptle help`");
        return Outcome::Exit(1);
    };
    let Some(mut sub) = cmd.find_subcommand_mut(head).cloned() else {
        floptle_say::say_err!("no such verb: {name} — try `floptle help`");
        return Outcome::Exit(1);
    };
    for p in parts {
        let Some(next) = sub.find_subcommand_mut(p).cloned() else {
            floptle_say::say_err!("no such verb: {name} — try `floptle help`");
            return Outcome::Exit(1);
        };
        sub = next;
    }
    let _ = sub.print_long_help();
    floptle_say::say!();
    Outcome::Exit(0)
}

/// One verb, as the JSON `help --json` publishes.
fn verb_json(v: &Verb) -> serde_json::Value {
    let args: Vec<serde_json::Value> = v
        .args
        .iter()
        .map(|a| {
            let mut o = serde_json::json!({
                "name": a.name,
                "kind": if a.is_option() { "option" } else { "positional" },
                "type": a.value.type_name(),
                "required": a.required,
                "help": a.help,
            });
            if let Some(c) = a.value.choices() {
                o["choices"] = serde_json::json!(c);
            }
            o
        })
        .collect();
    let mut exits = serde_json::Map::new();
    for (code, why) in COMMON_EXITS.iter().chain(v.exits.iter()) {
        exits.insert(code.to_string(), serde_json::json!(why));
    }
    serde_json::json!({
        "name": v.name,
        "summary": v.summary,
        "detail": v.detail,
        "needsGpu": v.needs_gpu,
        "writesProject": v.writes_project,
        "args": args,
        "exitCodes": exits,
        "output": v.output,
        "replaces": v.legacy,
    })
}

/// `floptle help --json` — the whole surface, for a caller that cannot read
/// help text.
fn help_json(verb: Option<&str>) -> Outcome {
    if let Some(name) = verb {
        let Some(v) = VERBS.iter().find(|v| v.name == name) else {
            floptle_say::say_err!("no such verb: {name} — try `floptle help --json`");
            return Outcome::Exit(1);
        };
        floptle_say::say!("{}", serde_json::to_string_pretty(&verb_json(v)).unwrap_or_default());
        return Outcome::Exit(0);
    }
    let doc = serde_json::json!({
        "engine": floptle_core::ENGINE_NAME,
        "version": crate::distribution_version(),
        "verbs": VERBS.iter().map(verb_json).collect::<Vec<_>>(),
    });
    floptle_say::say!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
    Outcome::Exit(0)
}

/// `--fps` and `--frame-jitter`, checked: a rate from 1 to 1000 frames a
/// second, and a jitter below a frame's own length.
fn pace_of(a: &clap::ArgMatches, seed: Option<u32>) -> Result<crate::run::Pace, String> {
    let mut pace = crate::run::Pace { seed: seed.unwrap_or(0), ..Default::default() };
    if let Some(v) = a.try_get_one::<String>("fps").ok().flatten() {
        match v.trim().parse::<f32>() {
            Ok(f) if (1.0..=1000.0).contains(&f) => pace.fps = f,
            _ => return Err(format!("--fps wants a frame rate from 1 to 1000, not {v:?}")),
        }
    }
    if let Some(v) = a.try_get_one::<String>("frame-jitter").ok().flatten() {
        match v.trim().trim_end_matches("ms").parse::<f32>() {
            Ok(j) if j >= 0.0 && j < 1000.0 / pace.fps => pace.jitter_ms = j,
            _ => {
                return Err(format!(
                    "--frame-jitter wants milliseconds below one frame ({:.1} ms at {} fps), not {v:?}",
                    1000.0 / pace.fps,
                    pace.fps
                ))
            }
        }
    }
    Ok(pace)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(rest: &[&str]) -> Vec<String> {
        std::iter::once("floptle".to_string()).chain(rest.iter().map(|s| s.to_string())).collect()
    }

    /// **Every flag `serve` takes reaches the server.** The verb table is what
    /// `floptle help serve` and the CLI feed publish, and the runtime's parser
    /// is what acts; a flag on the first and not on the way to the second is
    /// accepted and dropped, exit 0 — `--status-file` and `--max-players` were.
    /// Every value flag on the table, given, must land in `ServerArgs`.
    #[test]
    fn serve_hands_the_runtime_every_flag_its_table_declares() {
        let serve = VERBS.iter().find(|v| v.name == "serve").expect("the serve verb");
        let flags: Vec<&str> = serve
            .args
            .iter()
            .filter(|a| !matches!(a.value, Value::Flag))
            .filter_map(|a| a.name.strip_prefix("--"))
            .collect();
        assert!(flags.len() >= 8, "the scrape found only {flags:?}");
        // A value each flag parses: a number for the numeric ones, a path or
        // word otherwise.
        let value = |flag: &str| -> String {
            match flag {
                "port" | "tick" | "max-players" | "script-budget-ms" | "budget" => "7".into(),
                "interest" => "40".into(),
                other => format!("v-{other}"),
            }
        };
        let argv = serve_argv(Path::new("/proj"), |f| flags.contains(&f).then(|| value(f)));
        let parsed = crate::dedicated::ServerArgs::parse(&argv).unwrap_or_else(|e| {
            panic!("the runtime refused the command line serve built ({e}): {argv:?}")
        });
        // Each flag's own field, read back — a flag missing from `serve_argv`
        // leaves its default here.
        assert_eq!(parsed.status_file, Some(PathBuf::from("v-status-file")));
        assert_eq!(parsed.max_players, Some(7));
        assert_eq!(parsed.lobby_code.as_deref(), Some("V-LOBBY-CODE"));
        assert_eq!(parsed.tick_hz, 7.0);
        assert_eq!(parsed.port, Some(7));
        assert_eq!(parsed.relay.as_deref(), Some("v-relay"));
        assert_eq!(parsed.scene.as_deref(), Some("v-scene"));
        // …and every flag the table declares is on the command line at all.
        for f in &flags {
            assert!(argv.iter().any(|a| a == &format!("--{f}")), "--{f} never reached the server: {argv:?}");
        }
    }

    /// **The parser the table builds has to be a valid one.** `clap` panics on
    /// a malformed command at build time rather than at parse time, so a row
    /// with a duplicate id or an impossible argument would otherwise surface as
    /// a crash on somebody's first `--help`.
    #[test]
    fn the_table_builds_a_parser() {
        command().debug_assert();
    }

    /// Every verb has to say what it returns and what its own failures mean.
    /// An empty `output` or a verb that can fail without documenting code 1 is
    /// a row somebody stopped writing halfway, and `help --json` would publish
    /// the gap as though it were an answer.
    #[test]
    fn every_row_is_complete() {
        for v in VERBS {
            assert!(!v.summary.is_empty(), "{} has no summary", v.name);
            assert!(!v.output.is_empty(), "{} does not say what it returns", v.name);
            for (code, why) in v.exits {
                assert!(!why.is_empty(), "{} documents exit {code} with nothing", v.name);
                assert!(
                    !COMMON_EXITS.iter().any(|(c, _)| c == code),
                    "{} redefines the shared exit code {code}",
                    v.name
                );
            }
            for a in v.args {
                assert!(!a.help.is_empty(), "{} ▸ {} has no help", v.name, a.name);
                assert!(
                    a.is_option() || a.name.chars().all(|c| c.is_ascii_uppercase() || c == '_'),
                    "{} ▸ {} is a positional, so it is named in caps",
                    v.name,
                    a.name
                );
            }
        }
    }

    /// **Every old flag names the verb that replaced it.** The flags are a
    /// shipped interface and they keep working; what this guards is that a
    /// caller reading `help --json` can find out where each one went, which is
    /// the whole deprecation story and is worth nothing if a flag is missing
    /// from the table.
    #[test]
    fn every_shipped_flag_is_accounted_for() {
        const SHIPPED: &[&str] = &[
            "--new",
            "--template",
            "--list-templates",
            "--play",
            "--export",
            "--migrate",
            "--extract-clips",
            "--bake-gi",
            "--engine-version",
            "--version",
            "-V",
            "--help",
            "-h",
        ];
        for flag in SHIPPED {
            let named = VERBS.iter().any(|v| v.legacy.contains(flag))
                || VERBS.iter().any(|v| v.args.iter().any(|a| a.name == *flag));
            assert!(named, "{flag} still ships and no verb says what replaced it");
        }
    }

    /// **A command line the new parser does not own falls through untouched.**
    /// This is the whole compatibility promise: the Hub, CI and anybody's
    /// scripts reach the loop that has always served them.
    #[test]
    fn anything_that_is_not_a_verb_is_left_alone() {
        for line in [
            vec![],
            vec!["--version"],
            vec!["--new", "somewhere"],
            vec!["--export", "proj", "out", "host"],
            vec!["assets"],
            vec!["--play", "assets"],
            vec!["--template", "flappy", "--new", "x"],
        ] {
            assert!(
                matches!(dispatch(&argv(&line)), Outcome::Legacy),
                "{line:?} was claimed by the new parser and must not be"
            );
        }
    }

    /// …and a verb is claimed, including a nested one.
    #[test]
    fn a_verb_is_claimed() {
        for line in [vec!["version"], vec!["help"], vec!["bake"], vec!["open"]] {
            assert!(
                !matches!(dispatch(&argv(&line)), Outcome::Legacy),
                "{line:?} is a verb and was not claimed"
            );
        }
    }

    /// The window verbs report what they want the editor started as, rather
    /// than starting it themselves — there is one launch path and this is not
    /// a second one.
    #[test]
    fn the_window_verbs_ask_for_a_launch() {
        assert!(matches!(dispatch(&argv(&["open", "assets"])), Outcome::Launch { player: false, .. }));
        assert!(matches!(
            dispatch(&argv(&["play"])),
            Outcome::Launch { project: None, player: true, steam: false, script_budget_ms: None }
        ));
        // `--steam` is how a dev tries Steam on a project with no App ID yet;
        // it must reach the launch, or `floptle play --steam` silently plays
        // without Steam — which is exactly what it was typed to prevent.
        assert!(matches!(
            dispatch(&argv(&["play", "--steam"])),
            Outcome::Launch { project: None, player: true, steam: true, script_budget_ms: None }
        ));
        // The watchdog's budget reaches the launch too, and a bad one is a
        // usage error that names the flag.
        assert!(matches!(
            dispatch(&argv(&["play", "--script-budget-ms", "8000"])),
            Outcome::Launch { script_budget_ms: Some(8000), .. }
        ));
        assert!(matches!(dispatch(&argv(&["play", "--script-budget-ms", "0"])), Outcome::Exit(2)));
        // …and `bake gi` is not one of them any more. It renders offscreen and
        // exits, which is what its help always claimed.
        assert!(!matches!(dispatch(&argv(&["bake", "gi", "no-such-project"])), Outcome::Launch { .. }));
    }

    /// A usage mistake exits 2, which is the code CI depends on and the one
    /// nothing wrote down before.
    #[test]
    fn a_usage_mistake_exits_two() {
        assert!(matches!(dispatch(&argv(&["export", "only-one-argument"])), Outcome::Exit(2)));
        assert!(matches!(dispatch(&argv(&["bake"])), Outcome::Exit(2)));
        assert!(matches!(dispatch(&argv(&["new"])), Outcome::Exit(2)));
    }

    /// **`help --json` is an interface**, so the shape callers read is held
    /// here rather than left to whatever the last edit produced.
    #[test]
    fn the_published_surface_has_the_shape_callers_read() {
        let v = VERBS.iter().find(|v| v.name == "export").expect("export");
        let j = verb_json(v);
        assert_eq!(j["name"], "export");
        assert_eq!(j["needsGpu"], false, "export runs with no window and no GPU");
        assert_eq!(j["exitCodes"]["0"], "the operation succeeded");
        assert_eq!(
            j["exitCodes"]["2"],
            "the command line was wrong, including a PROJECT that is not a project directory"
        );
        assert!(j["exitCodes"]["1"].is_string(), "export can fail and must say so");
        assert_eq!(j["replaces"][0], "--export");
        let plat = j["args"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "PLATFORM")
            .expect("PLATFORM");
        let choices = plat["choices"].as_array().expect("the platforms are a fixed set");
        assert!(choices.iter().any(|c| c == "host"));
        // …and they come from the distribution's own list, so a new platform
        // cannot be published by the exporter and missing from the help.
        for p in floptle_dist::PLATFORMS {
            assert!(choices.iter().any(|c| c == p), "{p} exports and is not offered");
        }
        assert!(choices.iter().any(|c| c == floptle_dist::WEB_PLATFORM), "the browser exports and is not offered");
    }

    /// **A verb that exists is a verb the design page lists.**
    ///
    /// `docs/export-builds.md` is what somebody picking this up reads, and its
    /// verb block marks with `[x]` what is built. A verb added to the table and
    /// not to that list is a surface nobody is told about; a tick against a verb
    /// that does not exist is worse, because it is a promise. Same class as the
    /// package-binding docs test — the docs and the live surface are diffed
    /// rather than trusted to move together.
    #[test]
    fn every_verb_is_listed_on_the_design_page() {
        let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/export-builds.md");
        let text = std::fs::read_to_string(&page)
            .unwrap_or_else(|e| panic!("read {}: {e}", page.display()));
        // The block that lists the verb set, ticked for what is built.
        let ticked: Vec<String> = text
            .lines()
            .filter_map(|l| l.strip_prefix("[x] floptle "))
            .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
            .collect();
        for v in VERBS {
            // A nested verb is listed once as `bake gi | clips`, so match on the
            // group; a flat one matches on its own name.
            let head = v.split().0;
            assert!(
                ticked.iter().any(|t| t == v.name || t.starts_with(head)),
                "`floptle {}` is built and docs/export-builds.md does not tick it",
                v.name
            );
        }
        for t in &ticked {
            let head = t.split(' ').next().unwrap_or(t);
            assert!(
                VERBS.iter().any(|v| v.name == *t || v.split().0 == head),
                "docs/export-builds.md ticks `floptle {t}` and no such verb exists"
            );
        }
    }

    /// Every verb reaches `help <verb>`, including the nested ones under their
    /// full name.
    #[test]
    fn every_verb_can_be_asked_about() {
        for v in VERBS {
            assert!(
                matches!(help_text(Some(v.name)), Outcome::Exit(0)),
                "`floptle help {}` did not find it",
                v.name
            );
            assert!(matches!(help_json(Some(v.name)), Outcome::Exit(0)));
        }
        assert!(matches!(help_text(Some("nonsense")), Outcome::Exit(1)));
        assert!(matches!(help_json(Some("nonsense")), Outcome::Exit(1)));
    }
}

