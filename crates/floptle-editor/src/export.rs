//! File ⏵ Export Game…: stamping a runnable build for any platform.
//!
//! An export ships the player, not the editor. `floptle-player` is a separate
//! binary over the same engine library with the authoring half compiled out
//! (`editor-ui` in this crate's manifest): no egui, no dock, no Inspector, no
//! asset browser, no OS file pickers. A build is that binary, the project's
//! assets, and a `floptle-game.ron` manifest naming the game.
//!
//! There is no compiler here. Nothing about a project is compiled in, so the
//! binary a build needs is fetched rather than produced: it is exactly the
//! bundle the release pipeline publishes for that platform, and the Hub
//! installs to run the editor. That is the export-template model, and it is
//! what lets a Hub install export for every platform, macOS included, with
//! no engine source and no cross-toolchain on the developer's machine.
//!
//! A template is pinned to the editor's own version. Mixing them would ship
//! a game whose netcode protocol disagrees with the editor that built it.
//!
//! The `cargo` path survives as [`ExportKind::Template::cross`]: a fallback
//! for a source checkout whose version has no published bundles yet, which
//! is engine development between a version bump and its release.

use std::path::{Path, PathBuf};

#[cfg(feature = "editor-ui")]
use crate::Editor;
#[cfg(feature = "editor-ui")]
use floptle_core::time::Instant;
#[cfg(feature = "editor-ui")]
use floptle_script::LogLevel;
#[cfg(feature = "editor-ui")]
use std::sync::mpsc::{Receiver, Sender};

/// The manifest File ⏵ Export Game… writes next to the binary. Its presence
/// turns the binary into a game player; `project` is the assets folder
/// relative to the manifest.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct GameManifest {
    pub(crate) title: String,
    pub(crate) project: String,
    /// Copied from `ProjectConfigDoc::steam` at export time — `project.ron`
    /// itself isn't part of the shipped bundle, so this is the only place a
    /// player's own binary can read its Steam App ID from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) steam: Option<floptle_scene::SteamProjectSettings>,
    /// Copied from `ProjectConfigDoc::data_id` / `studio`: the name of the
    /// per-user folder the build keeps a player's data in. Absent in a build
    /// exported before it existed, which falls back to the title — see
    /// [`crate::user_data`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) data_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) studio: Option<String>,
    /// This export's own name, new every time a build is made
    /// (`20261001-0231-3fa9c1`). A game hosting on Floptle Cloud presents it
    /// with its key, so one shipped build whose copy of the key is being
    /// abused can be switched off without rotating the key for every other
    /// build. Absent in a build exported before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) build: Option<String>,
}

/// A fresh build name: when it was exported, to the minute, and six hex
/// digits that differ between two exports in the same minute.
#[cfg(feature = "editor-ui")]
pub(crate) fn new_build_id(title: &str) -> String {
    use std::hash::{Hash, Hasher};
    let stamp = rfc3339_utc_now();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (nanos, title, std::process::id()).hash(&mut h);
    // `2026-10-01T02:31:07Z` → `20261001-0231`.
    let digits: String = stamp.chars().filter(|c| c.is_ascii_digit()).collect();
    format!("{}-{}-{:06x}", &digits[..8.min(digits.len())], &digits[8.min(digits.len())..12.min(digits.len())], h.finish() & 0xff_ffff)
}

/// A `floptle-game.ron` beside the running binary, if any → (manifest, its dir).
///
/// In a browser "beside the binary" is the root of the bundle the export
/// packed, which is where the export put it.
pub(crate) fn load_game_manifest() -> Option<(GameManifest, PathBuf)> {
    let dir = manifest_dir()?;
    let text = floptle_vfs::read_to_string(dir.join("floptle-game.ron")).ok()?;
    match ron::from_str::<GameManifest>(&text) {
        Ok(m) => Some((m, dir)),
        Err(e) => {
            floptle_say::say_err!("floptle-game.ron next to the binary is invalid ({e}); starting as editor");
            None
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn manifest_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

/// The bundle's root. The export packs `floptle-game.ron` at the top of the
/// bundle, exactly as it writes it beside a native binary.
#[cfg(target_arch = "wasm32")]
fn manifest_dir() -> Option<PathBuf> {
    Some(PathBuf::from("/"))
}

/// How an Export Game… target obtains its player binary.
#[cfg(feature = "editor-ui")]
pub(crate) enum ExportKind {
    /// The player binary beside the running editor — always this platform.
    SelfBinary,
    /// A published release bundle for `platform`, downloaded and cached.
    /// `cross` is the Rust triple used only as a source-checkout fallback when
    /// this engine version has no published bundle (macOS has none: it cannot
    /// be cross-compiled, which is exactly why templates exist).
    Template { platform: &'static str, cross: Option<&'static str> },
    /// The browser: a published web template (the wasm module, its JS glue
    /// and the page), resolved and cached exactly like a platform bundle
    /// under the `web` artifact key. The build is a folder to serve, not a
    /// binary to run — see [`export_web`]. The source-checkout fallback is
    /// `tools/web/build.sh`, not `cargo build`.
    Web,
}

#[cfg(feature = "editor-ui")]
pub(crate) struct ExportTarget {
    pub(crate) label: &'static str,
    pub(crate) kind: ExportKind,
    pub(crate) exe_suffix: &'static str,
    pub(crate) readme: Option<&'static str>,
}

/// Shipped beside a macOS build: an unsigned binary off the App Store is
/// quarantined, and the failure ("damaged and can't be opened") reads like a
/// broken download rather than a policy.
#[cfg(feature = "editor-ui")]
pub(crate) const MAC_README: &str = "\
Running this build on macOS
===========================

macOS quarantines apps downloaded from the internet that aren't signed by an
Apple-registered developer, and reports them as \"damaged\". The build is fine —
clear the quarantine flag once:

    xattr -dr com.apple.quarantine {exe}
    ./{exe}

Or: right-click the binary in Finder, choose Open, then confirm.
";

/// Shipped beside a web build: how to serve it, and what a browser needs.
pub(crate) const WEB_README: &str = "\
Running this build in a browser
===============================

This folder is a web page. Serve it over HTTP and open index.html — a browser
will not load a game from a file:// URL. Any static host works; for a quick
look on this machine:

    python3 -m http.server 8000      (then open http://localhost:8000/)

To publish on itch.io: zip the CONTENTS of this folder (index.html at the top
of the zip), upload it as an HTML project, and set the viewport size you want.
No special headers are required.

Players need a browser with WebGPU: current Chrome, Edge or Safari. Firefox is
still rolling it out. The page says so, by name, when it is missing.

Saves live in the browser's own storage for this page's address, so they stay
on the machine and the browser they were made in.
";

/// Every target Export Game… offers. "This machine" first (no download); the
/// rest are published bundles. All four platforms are symmetric — the host you
/// export from stopped mattering when the compiler left. The browser is last:
/// the same shape, one more artifact key.
#[cfg(feature = "editor-ui")]
pub(crate) const EXPORT_TARGETS: &[ExportTarget] = &[
    ExportTarget {
        label: "This machine",
        kind: ExportKind::SelfBinary,
        exe_suffix: std::env::consts::EXE_SUFFIX,
        readme: None,
    },
    ExportTarget {
        label: "Windows (x86_64)",
        kind: ExportKind::Template {
            platform: "windows-x86_64",
            cross: Some("x86_64-pc-windows-gnu"),
        },
        exe_suffix: ".exe",
        readme: None,
    },
    ExportTarget {
        label: "Linux (x86_64)",
        kind: ExportKind::Template {
            platform: "linux-x86_64",
            cross: Some("x86_64-unknown-linux-gnu"),
        },
        exe_suffix: "",
        readme: None,
    },
    ExportTarget {
        label: "macOS (Apple Silicon)",
        kind: ExportKind::Template { platform: "macos-aarch64", cross: None },
        exe_suffix: "",
        readme: Some(MAC_README),
    },
    ExportTarget {
        label: "macOS (Intel)",
        kind: ExportKind::Template { platform: "macos-x86_64", cross: None },
        exe_suffix: "",
        readme: Some(MAC_README),
    },
    ExportTarget { label: "Web (browser)", kind: ExportKind::Web, exe_suffix: "", readme: Some(WEB_README) },
];

#[cfg(feature = "editor-ui")]
impl ExportTarget {
    /// The release artifact key this target's template comes from, if it has one.
    fn template_key(&self) -> Option<&'static str> {
        match self.kind {
            ExportKind::SelfBinary => None,
            ExportKind::Template { platform, .. } => Some(platform),
            ExportKind::Web => Some(floptle_dist::WEB_PLATFORM),
        }
    }

    /// Stamp the build with a resolved artifact: the player binary for a
    /// native target, the template folder's marker file for the web (what
    /// [`resolve_template`] reports as `Ready` in each case).
    pub(crate) fn stamp(
        &self,
        project_root: &Path,
        out: &Path,
        title: &str,
        artifact: &Path,
    ) -> Result<(String, PathBuf), String> {
        match self.kind {
            ExportKind::Web => {
                // `<template>/pkg/floptle_web_bg.wasm` → `<template>`.
                let template = artifact
                    .parent()
                    .and_then(Path::parent)
                    .ok_or_else(|| format!("{} is not inside a web template", artifact.display()))?;
                export_web(project_root, out, title, template)
            }
            _ => export_game_with(project_root, out, title, artifact, self),
        }
    }
}

/// Progress from the worker that resolves an export template.
#[cfg(feature = "editor-ui")]
pub(crate) enum TemplateProgress {
    Downloading { done: u64, total: u64 },
    Verifying,
    Unpacking,
    Ready(PathBuf),
    /// This engine version has no published bundle for the target — distinct
    /// from [`Self::Failed`] because a source checkout can still build one.
    Unpublished(String),
    Failed(String),
}

/// An export waiting on a background job.
#[cfg(feature = "editor-ui")]
pub(crate) struct ExportJob {
    pub(crate) out_dir: String,
    pub(crate) title: String,
    pub(crate) target: usize,
    pub(crate) started: Instant,
    pub(crate) work: JobWork,
}

#[cfg(feature = "editor-ui")]
pub(crate) enum JobWork {
    /// Fetching a published template (or reading a cached one).
    Template(Receiver<TemplateProgress>),
    /// The source-checkout fallback: a background `cargo build`.
    Cargo { child: std::process::Child, log: PathBuf },
}

/// Resolve the export template for `(version, platform)` to a binary on disk,
/// reporting progress. Runs on a worker thread.
///
/// A cached template is used as-is: it was checksum-verified when it landed, and
/// it is keyed on the exact version, so it cannot go stale without the version
/// changing.
#[cfg(feature = "editor-ui")]
pub(crate) fn resolve_template(
    version: &str,
    platform: &str,
    manifest_url: &str,
    data_dir: &Path,
    tx: &Sender<TemplateProgress>,
) {
    #[cfg(not(target_arch = "wasm32"))]
    let msg = match run_resolve(version, platform, manifest_url, data_dir, tx) {
        Ok(bin) => TemplateProgress::Ready(bin),
        Err(e) => e,
    };
    #[cfg(target_arch = "wasm32")]
    let msg = {
        let _ = (version, platform, manifest_url, data_dir);
        TemplateProgress::Failed(
            "a browser build cannot download an engine bundle — exporting a game is something \
             you do from the desktop editor"
                .into(),
        )
    };
    let _ = tx.send(msg);
}

// Fetching and unpacking a release bundle is the Hub's job on a desktop. A
// browser build has neither the network shape for it nor anything to do with
// the result — `resolve_template` above still compiles, and reports it.
#[cfg(feature = "editor-ui")]
fn run_resolve(
    version: &str,
    platform: &str,
    manifest_url: &str,
    data_dir: &Path,
    tx: &Sender<TemplateProgress>,
) -> Result<PathBuf, TemplateProgress> {
    let cached = floptle_dist::template_marker(data_dir, version, platform);
    if cached.is_file() {
        return Ok(cached);
    }
    let manifest = floptle_dist::fetch_manifest(manifest_url, None)
        .map_err(|e| TemplateProgress::Failed(format!("release manifest: {e}")))?;
    let release = manifest.release(version).ok_or_else(|| {
        TemplateProgress::Unpublished(format!(
            "engine version {version} has no published bundles yet"
        ))
    })?;
    let artifact = release.artifact_for(platform).ok_or_else(|| {
        TemplateProgress::Unpublished(format!(
            "engine version {version} publishes no {platform} bundle"
        ))
    })?;

    let cache = data_dir.join("cache");
    let fname = artifact.url.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or("template");
    let archive = cache.join(format!("template-{platform}-{fname}"));
    floptle_dist::download(&artifact.url, None, &archive, artifact.size, &mut |done, total| {
        let _ = tx.send(TemplateProgress::Downloading { done, total });
    })
    .map_err(TemplateProgress::Failed)?;

    let _ = tx.send(TemplateProgress::Verifying);
    floptle_dist::verify_sha256(&archive, &artifact.sha256)
        .map_err(TemplateProgress::Failed)?;

    let _ = tx.send(TemplateProgress::Unpacking);
    // Unpack into staging and require the binary before committing, so an
    // interrupted fetch never leaves a half-populated template that reads as
    // cached — the same discipline the Hub uses for installs.
    let dest = floptle_dist::template_dir(data_dir, version, platform);
    let staging = dest.with_file_name(format!(".staging-{platform}"));
    let _ = std::fs::remove_dir_all(&staging);
    floptle_vfs::create_dir_all(&staging)
        .map_err(|e| TemplateProgress::Failed(format!("template dir: {e}")))?;
    // The player, not the editor: a bundle carries both, and an export ships
    // the one with no authoring half in it. A bundle from before the two were
    // split has only the editor, and saying so by name beats shipping it. For
    // the web the marker is the wasm module itself.
    let bin_name = if platform == floptle_dist::WEB_PLATFORM {
        floptle_dist::WEB_TEMPLATE_MARKER.to_string()
    } else {
        floptle_dist::player_bin_name_for(platform)
    };
    let staged = (|| {
        floptle_dist::unpack(&archive, &staging)?;
        if !staging.join(&bin_name).is_file() {
            return Err(format!(
                "the {platform} bundle for this engine version contains no {bin_name}, so \
                 there is no player to ship. It predates the editor/player split; publish \
                 a newer release for {platform}."
            ));
        }
        Ok(())
    })();
    if let Err(e) = staged {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(TemplateProgress::Failed(e));
    }
    if dest.exists() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    if let Some(parent) = dest.parent() {
        let _ = floptle_vfs::create_dir_all(parent);
    }
    std::fs::rename(&staging, &dest)
        .map_err(|e| TemplateProgress::Failed(format!("commit template: {e}")))?;
    let _ = floptle_vfs::remove_file(&archive);
    let bin = dest.join(&bin_name);
    floptle_dist::set_executable(&bin);
    Ok(bin)
}

/// The engine source checkout this editor was built from (compiled-in path — a
/// dev machine). `None` if it's gone, which is the normal case for a Hub install.
pub(crate) fn repo_root() -> Option<PathBuf> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.parent()?;
    floptle_vfs::is_file(repo.join("Cargo.toml")).then(|| repo.to_path_buf())
}

/// The player binary shipped beside this editor.
///
/// An export ships the **player**, and the two binaries travel together: a Hub
/// install unpacks both out of one bundle, and a source checkout builds both
/// into the same `release/`. So "the binary for this machine" is a sibling
/// lookup rather than `current_exe()` — which would ship the editor, which is
/// exactly what this stopped doing.
#[cfg(feature = "editor-ui")]
fn player_beside_editor() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("this binary has no parent directory")?;
    let bin = dir.join(floptle_dist::player_bin_name_for(&floptle_dist::platform_target()));
    if bin.is_file() {
        return Ok(bin);
    }
    Err(format!(
        "there is no player binary beside this editor ({}), so there is nothing to ship. \
         An exported build is the player, not the editor — reinstall this engine version \
         through the Hub, or in a source checkout run \
         `cargo build --release -p floptle-player`.",
        bin.display()
    ))
}

/// Where a cross-built fallback binary lands.
#[cfg(feature = "editor-ui")]
fn cross_binary_path(triple: Option<&str>, exe_suffix: &str) -> Option<PathBuf> {
    let target_dir =
        std::env::current_exe().ok().and_then(|e| Some(e.parent()?.parent()?.to_path_buf()))?;
    let name = format!("floptle-player{exe_suffix}");
    Some(match triple {
        Some(t) => target_dir.join(t).join("release").join(name),
        None => target_dir.join("release").join(name),
    })
}

/// Spawn the background release `cargo build` used as the source-checkout
/// fallback. Needs the engine source checkout and the rustup + C toolchains.
#[cfg(feature = "editor-ui")]
fn spawn_export_build(triple: Option<&str>, log: &Path) -> Result<std::process::Child, String> {
    let repo = repo_root()
        .ok_or_else(|| "a fallback build needs the engine source checkout".to_string())?;
    let logfile = std::fs::File::create(log).map_err(|e| format!("build log: {e}"))?;
    let mut cmd = std::process::Command::new("cargo");
    cmd.current_dir(repo)
        .args(["build", "--release", "-p", "floptle-player"])
        .stdout(logfile.try_clone().map_err(|e| e.to_string())?)
        .stderr(logfile)
        .stdin(std::process::Stdio::null());
    if let Some(tr) = triple {
        cmd.args(["--target", tr]);
    }
    // Build into the same target dir `cross_binary_path` reads (the running
    // editor's). Without this the child cargo used whatever CARGO_TARGET_DIR
    // the environment happened to have — launched differently, the build
    // succeeded in one place while the export looked in another and reported
    // failure over a perfectly good build.
    if let Some(td) = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.parent()?.to_path_buf()))
    {
        cmd.env("CARGO_TARGET_DIR", td);
    }
    if triple == Some("x86_64-pc-windows-gnu") {
        if let Some(bin) = windows_toolchain_bin()? {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![bin.clone()];
            paths.extend(std::env::split_paths(&path));
            cmd.env("PATH", std::env::join_paths(paths).map_err(|e| e.to_string())?);
            // llvm-mingw ships compiler-rt/libunwind, but rustc's windows-gnu
            // target links `-lgcc`/`-lgcc_eh` — alias them to libunwind once
            // and point the build at the shim. (A real mingw-w64-gcc on path
            // has libgcc and skips all of this.)
            let root = bin.parent().ok_or("llvm-mingw layout")?;
            let shim = root.join("rust-shim");
            let unwind = root.join("x86_64-w64-mingw32/lib/libunwind.a");
            if !shim.join("libgcc.a").is_file() {
                floptle_vfs::create_dir_all(&shim).map_err(|e| format!("shim dir: {e}"))?;
                std::fs::copy(&unwind, shim.join("libgcc.a"))
                    .and_then(|_| std::fs::copy(&unwind, shim.join("libgcc_eh.a")))
                    .map_err(|e| format!("libgcc shim: {e}"))?;
            }
            let mut rustflags = std::env::var("RUSTFLAGS").unwrap_or_default();
            rustflags.push_str(&format!(" -L {}", shim.display()));
            cmd.env("RUSTFLAGS", rustflags.trim());
        }
        cmd.env("CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER", "x86_64-w64-mingw32-gcc");
    }
    cmd.spawn().map_err(|e| format!("spawn cargo: {e}"))
}

/// The mingw cross toolchain for a Windows fallback build: system-wide (path) or
/// the user-space llvm-mingw install. Returns the bin dir to prepend to the
/// child's path (None = already on path).
#[cfg(feature = "editor-ui")]
fn windows_toolchain_bin() -> Result<Option<PathBuf>, String> {
    let cc = "x86_64-w64-mingw32-gcc";
    let on_path = std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p)
            .any(|d| d.join(cc).is_file() || d.join(format!("{cc}.exe")).is_file())
    });
    if on_path {
        return Ok(None);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let bin = PathBuf::from(home).join(".local/opt/llvm-mingw/bin");
        if bin.join(cc).is_file() {
            return Ok(Some(bin));
        }
    }
    Err(format!(
        "no Windows cross-toolchain: install llvm-mingw to ~/.local/opt/llvm-mingw \
         (portable, no root) or `{cc}` system-wide (e.g. pacman -S mingw-w64-gcc)"
    ))
}

// --- the bundle ---------------------------------------------------------------

/// Directories the engine writes into a project at runtime, which a shipped
/// build must not carry: `save/` is the player's own save slots
/// (`floptle_script::save`), `replays/` is recorded match logs
/// (`crate::shadow`). Shipping the developer's copies hands every player a
/// pre-populated save and changes what the game does on first launch.
pub(crate) const RUNTIME_DIRS: &[&str] = &["save", "replays"];

/// Whether a project entry should ship. Dot-entries are editor/IDE plumbing
/// (`.floptle` caches, `.luarc.json`); [`RUNTIME_DIRS`] are runtime state — but
/// only at the project root, since a nested folder named `save` is content.
/// Extensions a shipped build can never load, so it never carries them.
///
/// These are **authoring inputs**: the model formats `floptle-convert` turns
/// into a `.glb` at import time (a build loads the `.glb` that came out), the
/// project files of other engines and content tools, and a project's own
/// tooling scripts. None of them has a loader in the engine — a build that
/// ships them is shipping bytes nothing can open.
///
/// It is worth real money on the web, where every byte is a player's wait: a
/// finished first-person game measured **43 MB of these in a 324 MB build**,
/// most of it `.uasset` files that rode along inside bought asset packs.
///
/// Deliberately not here: `.meta` (the terrain streamer writes those, beside
/// its `.cfield`/`.tfield`), and anything texty — a script can read its own
/// data files through `assets.getContents`, and guessing which of those are
/// data is not this list's job.
#[cfg(feature = "editor-ui")]
pub(crate) const NEVER_SHIPS: &[&str] = &[
    // Model sources — imported to `.glb`, never loaded at runtime.
    "fbx", "obj", "mtl", "dae", "stl", "ply", "3ds", "max", "ma", "mb", "usd", "usda", "usdc", "usdz",
    // Digital-content-creation project files.
    "blend", "blend1", "blend2", "c4d", "psd", "xcf",
    // Other engines' artifacts, which routinely ride along in asset packs.
    "uasset", "umap", "upk",
    // A project's own tooling.
    "py", "pyc", "pyo",
];

/// **What a dedicated server never reads**, on top of [`NEVER_SHIPS`].
///
/// A server bundle is the same project with everything nobody can see or hear
/// taken out of it. There is no window, no GPU, no audio device and no player
/// on the box: `floptle serve` steps scripts, physics, animation and nav, and
/// touches a texture, a sound or a font at no point in any of that.
///
/// **What is not here is the interesting half.** Models stay, because a mesh
/// collider is a mesh and a skeleton is in the `.glb`; `.ron` of every kind
/// stays; scripts, prefabs, navmeshes, animation clips and controllers stay;
/// anything texty stays, because a script can read its own data files through
/// `assets.getContents` and this list does not get to guess which. The rule is
/// the same one `NEVER_SHIPS` follows: leave out only what there is provably no
/// loader for on this machine.
///
/// A `.glb`'s own embedded textures are not reached by an extension list, and
/// on a model-heavy project they are most of what is left. Re-encoding one to
/// drop its images is a real piece of work and it is not this; if a bundle ever
/// comes near the 256 MB ceiling, that is the next lever and not a bigger list.
#[cfg(feature = "editor-ui")]
pub(crate) const NEVER_SERVES: &[&str] = &[
    // Pictures. Every one of these is sampled by a GPU that is not here.
    "png", "jpg", "jpeg", "tga", "bmp", "gif", "webp", "dds", "ktx", "ktx2", "hdr", "exr", "svg",
    // Sound, and the projects that make it.
    "ogg", "wav", "mp3", "flac", "aiff", "aif", "m4a", "opus",
    // Type. Nothing measures a glyph with nobody looking at it.
    "ttf", "otf", "ttc", "woff", "woff2",
    // Video.
    "mp4", "webm", "mkv", "mov", "avi",
    // Shaders are compiled against a device this box does not have. A `.flsl`
    // is texty and a script can read one, but nothing on a server compiles it.
    "flsl",
];

/// Whether a file belongs in a **server** bundle.
#[cfg(feature = "editor-ui")]
fn serves_file(path: &Path) -> bool {
    ships_file(path)
        && !path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| NEVER_SERVES.contains(&e.to_ascii_lowercase().as_str()))
}

/// Files inside a dot-folder that are content, not plumbing, and ship with
/// every build. `.floptle/textures.ron` is how each texture is sampled (smooth
/// or crisp, mipmaps, wrap) and the grid a sprite sheet is cut into; left
/// behind, every texture in a build drew pixelated and every sheet came apart.
pub(crate) const SHIPPED_PLUMBING: &[&str] = &[".floptle/textures.ron"];

/// Whether a project entry should ship, by name (dot-entries, and the runtime
/// dirs at the project root).
#[cfg(feature = "editor-ui")]
fn ships(name: &str, at_root: bool) -> bool {
    !(name.starts_with('.') || (at_root && RUNTIME_DIRS.contains(&name)))
}

/// Whether a file should ship, on top of [`ships`]: an authoring input the
/// engine has no loader for does not.
#[cfg(feature = "editor-ui")]
fn ships_file(path: &Path) -> bool {
    !path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| NEVER_SHIPS.contains(&e.to_ascii_lowercase().as_str()))
}

/// What an export left out, so its message can say so rather
/// than a developer wondering where a folder went.
#[cfg(feature = "editor-ui")]
#[derive(Default)]
pub(crate) struct Skipped {
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    /// Left out by the project's `.floptleignore`.
    pub(crate) ignored_files: u64,
    pub(crate) ignored_bytes: u64,
}

/// The file a project names what its builds leave out, beside `project.ron`.
pub(crate) const IGNORE_FILE: &str = ".floptleignore";

/// A project's `.floptleignore`: one pattern per line, `#` comments, paths
/// relative to the project root with `/` separators, read the way `.gitignore`
/// reads them. `*` and `?` match within a name, `**` any number of folders. A
/// pattern with no `/` before its end matches a name at any depth (`*.wav`,
/// `tools/`); a leading or inner `/` anchors it at the root (`/AGENTS.md`,
/// `docs/**/*.psd`). A trailing `/` matches only a folder.
#[cfg(feature = "editor-ui")]
#[derive(Default, Debug)]
pub(crate) struct ExportIgnore {
    patterns: Vec<IgnorePattern>,
}

#[cfg(feature = "editor-ui")]
#[derive(Debug)]
struct IgnorePattern {
    segs: Vec<String>,
    dir_only: bool,
    anchored: bool,
}

#[cfg(feature = "editor-ui")]
impl ExportIgnore {
    pub(crate) fn load(proj: &Path) -> Self {
        floptle_vfs::read_to_string(proj.join(IGNORE_FILE)).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    pub(crate) fn parse(text: &str) -> Self {
        let patterns = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| {
                let l = l.replace('\\', "/");
                let dir_only = l.ends_with('/');
                let body = l.trim_matches('/');
                let anchored = l.starts_with('/') || body.contains('/');
                IgnorePattern { segs: body.split('/').map(str::to_string).collect(), dir_only, anchored }
            })
            .collect();
        Self { patterns }
    }

    /// Whether `rel` (project-relative, `/`-separated) is left out.
    pub(crate) fn ignores(&self, rel: &str, is_dir: bool) -> bool {
        let path: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        self.patterns.iter().any(|p| {
            if p.dir_only && !is_dir {
                return false;
            }
            if p.anchored {
                segs_match(&p.segs, &path)
            } else {
                path.last().is_some_and(|name| name_match(&p.segs[0], name))
            }
        })
    }
}

#[cfg(feature = "editor-ui")]
fn segs_match(pat: &[String], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if first == "**" => (0..=path.len()).any(|k| segs_match(rest, &path[k..])),
        Some((first, rest)) => {
            path.split_first().is_some_and(|(name, tail)| name_match(first, name) && segs_match(rest, tail))
        }
    }
}

#[cfg(feature = "editor-ui")]
fn name_match(pat: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some((b'*', rest)) => (0..=n.len()).any(|k| go(rest, &n[k..])),
            Some((b'?', rest)) => !n.is_empty() && go(rest, &n[1..]),
            Some((c, rest)) => n.first() == Some(c) && go(rest, &n[1..]),
        }
    }
    go(pat.as_bytes(), name.as_bytes())
}

#[cfg(feature = "editor-ui")]
fn tree_stats(p: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0, 0);
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = floptle_vfs::read_dir(&d) else { continue };
        for e in rd {
            if e.is_dir() {
                stack.push(e.path());
            } else {
                files += 1;
                bytes += floptle_vfs::size(e.path()).unwrap_or(0);
            }
        }
    }
    (files, bytes)
}

/// Recursive copy for the export. Returns the number of files copied, and
/// records what [`ships_file`] refused.
#[cfg(feature = "editor-ui")]
fn copy_tree(src: &Path, dst: &Path, ignore: &ExportIgnore, skipped: &mut Skipped) -> std::io::Result<u64> {
    copy_tree_with(src, dst, "", ignore, skipped, &ships_file)
}

/// [`copy_tree`], with the per-file rule handed in: a player build keeps
/// everything a runtime can load ([`ships_file`]) and a server bundle keeps the
/// subset a headless one can ([`serves_file`]). One walk, so the two cannot
/// drift in how they treat dot-entries, runtime dirs or nesting — only in the
/// one question they actually answer differently.
#[cfg(feature = "editor-ui")]
fn copy_tree_with(
    src: &Path,
    dst: &Path,
    rel: &str,
    ignore: &ExportIgnore,
    skipped: &mut Skipped,
    keep: &dyn Fn(&Path) -> bool,
) -> std::io::Result<u64> {
    floptle_vfs::create_dir_all(dst)?;
    let mut n = 0;
    for entry in floptle_vfs::read_dir(src)? {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if !ships(&name_s, rel.is_empty()) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let rel_here = if rel.is_empty() { name_s.to_string() } else { format!("{rel}/{name_s}") };
        if ignore.ignores(&rel_here, entry.is_dir()) {
            let (f, b) = if entry.is_dir() { tree_stats(&from) } else { (1, floptle_vfs::size(&from).unwrap_or(0)) };
            skipped.ignored_files += f;
            skipped.ignored_bytes += b;
            continue;
        }
        if entry.is_dir() {
            n += copy_tree_with(&from, &to, &rel_here, ignore, skipped, keep)?;
        } else {
            if !keep(&from) {
                skipped.files += 1;
                skipped.bytes += floptle_vfs::size(&from).unwrap_or(0);
                continue;
            }
            std::fs::copy(&from, &to)?;
            // **A build is for somebody else's machine, so its files are
            // readable by somebody else.** `std::fs::copy` carries the mode
            // bits, and a `0600` file — an accident of the developer's umask —
            // reached a fleet box as a server that ran without its input
            // bindings and four of its scripts, half-working, with nothing to
            // say so. The agent normalises on unpack too; this
            // is for the developer who tars the folder by hand.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&to)?.permissions().mode();
                let want = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(want))?;
            }
            n += 1;
        }
    }
    if rel.is_empty() {
        for want in SHIPPED_PLUMBING {
            let from = src.join(want);
            if !floptle_vfs::is_file(&from) || ignore.ignores(want, false) {
                continue;
            }
            let to = dst.join(want);
            if let Some(dir) = to.parent() {
                floptle_vfs::create_dir_all(dir)?;
            }
            std::fs::copy(&from, &to)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Text files that can carry an asset reference.
#[cfg(feature = "editor-ui")]
fn is_texty(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()),
        Some("ron" | "lua" | "flsl" | "json" | "toml")
    )
}

/// What a portability scan found.
#[derive(Default, Debug, PartialEq)]
#[cfg(feature = "editor-ui")]
pub(crate) struct Portability {
    /// Files rewritten from an absolute path into the project to a relative one.
    pub(crate) rewritten: usize,
    /// Absolute paths that point outside the project but whose tail names a
    /// file the build carries — a ref written where the project used to live —
    /// rewritten to that copy, as `(from, to)`.
    pub(crate) redirected: Vec<(String, String)>,
    /// Absolute paths that point outside the project — unfixable here, because
    /// the file they name isn't in the build at all.
    pub(crate) foreign: Vec<String>,
}

/// Make a copied project portable.
///
/// An absolute asset path is taken as written when it exists, so a build
/// carrying one is broken on every machine except the one that exported it —
/// silently, since a missing model just doesn't appear. Rewriting the project
/// root's own prefix is safe by construction: that string can only ever be a
/// path into the project.
///
/// A path outside the project whose tail is a file the build carries is a ref
/// written where the project used to live (a browser build staged
/// from a copy shipped 17 files of `/home/…/Forgery/models/…` refs, and every
/// door and NPC was missing in the tab). The player would rescue it the same
/// way (`project::rescue_stranded_root`), but a build should not lean on a
/// rescue for what it can say plainly, so it is rewritten here and reported.
/// A path with no such tail can't be repaired — the file isn't in the build —
/// so it's reported instead.
#[cfg(feature = "editor-ui")]
pub(crate) fn make_portable(shipped: &Path, project_root: &Path) -> Portability {
    let mut out = Portability::default();
    let Some(root) = project_root.to_str() else { return out };
    let prefix = format!("{}{}", root.trim_end_matches(std::path::MAIN_SEPARATOR), std::path::MAIN_SEPARATOR);
    let mut stack = vec![shipped.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = floptle_vfs::read_dir(&dir) else { continue };
        for entry in rd {
            let p = entry.path();
            if entry.is_dir() {
                stack.push(p);
                continue;
            }
            if !is_texty(&p) {
                continue;
            }
            let Ok(mut text) = floptle_vfs::read_to_string(&p) else { continue };
            let mut changed = false;
            if text.contains(&prefix) {
                text = text.replace(&prefix, "");
                changed = true;
                out.rewritten += 1;
            }
            let lua = p.extension().is_some_and(|x| x == "lua");
            for abs in absolute_refs(&text, lua) {
                match stranded_tail(shipped, &abs) {
                    Some(rel) => {
                        text = text.replace(&format!("\"{abs}\""), &format!("\"{rel}\""));
                        changed = true;
                        if !out.redirected.iter().any(|(from, _)| *from == abs) {
                            out.redirected.push((abs, rel));
                        }
                    }
                    None => {
                        // Where it was found, so a real miss can be told from a
                        // string that only looks like one.
                        let at = p.strip_prefix(shipped).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                        let named = format!("{abs} (in {at})");
                        if !out.foreign.contains(&named) {
                            out.foreign.push(named);
                        }
                    }
                }
            }
            if changed && floptle_vfs::write(&p, text).is_err() {
                // Counted as rewritten above; an unwritable staging copy is the
                // export's own failure, and the pack that follows reports it.
                out.rewritten = out.rewritten.saturating_sub(1);
            }
        }
    }
    out.redirected.sort();
    out.foreign.sort();
    out
}

/// The project-relative tail of an absolute ref that names a file the shipped
/// copy carries — `/old/place/Forgery/models/door.glb` → `models/door.glb` —
/// or `None`. Forward slashes, as a ref is written.
#[cfg(feature = "editor-ui")]
fn stranded_tail(shipped: &Path, abs: &str) -> Option<String> {
    let found = crate::project::rescue_stranded_root(shipped, abs)?;
    let rel = found.strip_prefix(shipped).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// Quoted absolute-looking paths in a text file (`"/x/y"`, `"C:\x"`).
/// Could this absolute string be a file the exporting machine resolved?
///
/// Either its last segment carries an extension of a file the engine loads
/// (`tree.glb`, `hit.wav`, `level.json`) or the path is really there. A route
/// like `/api/v1.2/session` has a dot in the middle and none at the end, and a
/// JSON field path in a request body (`/chat body.engine`) ends in a word no
/// loader reads; neither points at anything on disk.
#[cfg(feature = "editor-ui")]
fn looks_like_a_file(abs: &str) -> bool {
    let last = abs.rsplit(['/', '\\']).next().unwrap_or("");
    let has_ext = last
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()));
    let loadable = crate::assets::asset_kind(abs).label != "file" || is_texty(Path::new(abs));
    (has_ext && loadable) || Path::new(abs).exists()
}

#[cfg(feature = "editor-ui")]
fn absolute_refs(text: &str, lua: bool) -> Vec<String> {
    let mut out = Vec::new();
    let pieces: Vec<&str> = text.split('"').collect();
    for i in (1..pieces.len()).step_by(2) {
        let chunk = pieces[i];
        // In a script, a literal joined onto something with `..` is part of a
        // path built at runtime (`"replays/" .. mode .. "/run.json"`), not a
        // path of its own.
        if lua
            && (pieces[i - 1].trim_end().ends_with("..")
                || pieces.get(i + 1).is_some_and(|a| a.trim_start().starts_with("..")))
        {
            continue;
        }
        let is_abs = chunk.starts_with('/')
            || (chunk.len() > 2
                && chunk.as_bytes()[1] == b':'
                && matches!(chunk.as_bytes()[2], b'\\' | b'/'));
        // A bare "/" or a URL is not an asset reference. Nor is an HTTP
        // endpoint path — `"/api/login"` is shaped exactly like an absolute
        // Unix path, and a game with a login script must not export with a
        // foreign-asset warning. What separates a reference from a route:
        // an asset either names a file (has an extension on its last segment)
        // or exists on this machine, which a route never does.
        if is_abs
            && chunk.len() > 1
            && !chunk.contains("://")
            && looks_like_a_file(chunk)
            && !out.contains(&chunk.to_string())
        {
            out.push(chunk.to_string());
        }
    }
    out
}

/// The scene a build boots into, resolved the way `scene.load` resolves names:
/// a path relative to the project (`scenes/menu.ron`), or a bare scene name
/// (`menu`). One rule for both, so a reasonable-looking `"menu"` boots the
/// menu rather than falling back to `scenes/first.ron`, and what you playtest
/// is what ships.
pub(crate) fn resolve_entry_scene(project_root: &Path, entry: &str) -> Option<PathBuf> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    let direct = project_root.join(entry);
    if floptle_vfs::is_file(&direct) {
        return Some(direct);
    }
    let scenes = project_root.join("scenes");
    [scenes.join(format!("{entry}.ron")), scenes.join(entry)].into_iter().find(|c| floptle_vfs::is_file(c))
}

/// Copy every linked package into the shipped project, under the same
/// `packages/<id>/` a copied one occupies. Returns how many were bundled.
///
/// A link is a development convenience — read it where it is being written —
/// and it is exactly the thing that would go missing from a build. Nothing is
/// reported as an error: a link pointing at a folder that has since moved is
/// worth a Console line, not a failed export.
#[cfg(feature = "editor-ui")]
fn ship_linked_packages(proj: &Path, ship_assets: &Path) -> Result<usize, String> {
    let Ok(reg) = floptle_package::Registry::load(proj) else { return Ok(0) };
    let mut n = 0;
    for entry in reg.packages.iter().filter(|e| e.enabled && e.source.is_linked()) {
        let from = entry.root_in(proj);
        if !from.is_dir() {
            continue;
        }
        let to = ship_assets.join(floptle_package::PACKAGES_DIR).join(&entry.id);
        floptle_package::install::copy_dir(&from, &to)
            .map_err(|e| format!("copy linked package `{}`: {e}", entry.id))?;
        n += 1;
    }
    // The build's own registry names no folder on the developer's disk: a
    // linked package that shipped is now an ordinary one in `packages/<id>/`,
    // and a switched-off link is not loaded, so it goes.
    let Ok(mut shipped) = floptle_package::Registry::load(ship_assets) else { return Ok(n) };
    if shipped.packages.iter().any(|e| e.source.is_linked()) {
        shipped.packages.retain(|e| e.enabled || !e.source.is_linked());
        for e in &mut shipped.packages {
            if e.source.is_linked() {
                e.source = floptle_package::Source::Authored;
            }
        }
        shipped.save(ship_assets).map_err(|e| format!("write the build's packages.ron: {e}"))?;
    }
    Ok(n)
}

/// Take the editor's half out of every package the build carries: each
/// package's `editor` folders, and a package with nothing else in it
/// altogether. Returns the ids of the packages left out whole.
///
/// A package's editor Lua is a panel for the person making the game. A
/// player has no host to run it in, so shipped it was dead weight; worse, it
/// was read by the reference scan (a tool's request bodies came out as
/// "points OUTSIDE the project"), and `floptle run` on the build ran it.
/// "Nothing else" is read off the manifest: no file under any of its
/// `scripts` or `assets` folders.
#[cfg(feature = "editor-ui")]
fn strip_editor_tools(ship_assets: &Path) -> Result<Vec<String>, String> {
    let Ok(mut reg) = floptle_package::Registry::load(ship_assets) else { return Ok(Vec::new()) };
    let has_a_file = |dir: &Path| {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => stack.push(e.path()),
                    Ok(_) => return true,
                    Err(_) => {}
                }
            }
        }
        false
    };
    let mut dropped = Vec::new();
    for entry in &reg.packages {
        let root = entry.root_in(ship_assets);
        let Ok(m) = floptle_package::Manifest::load(&root) else { continue };
        for dir in &m.editor {
            let d = root.join(dir);
            if d.is_dir() {
                std::fs::remove_dir_all(&d).map_err(|e| format!("leave out {}'s editor part: {e}", entry.id))?;
            }
        }
        if !m.scripts.iter().chain(&m.assets).any(|d| has_a_file(&root.join(d))) {
            std::fs::remove_dir_all(&root).map_err(|e| format!("leave out {}: {e}", entry.id))?;
            dropped.push(entry.id.clone());
        }
    }
    if !dropped.is_empty() {
        reg.packages.retain(|e| !dropped.contains(&e.id));
        reg.save(ship_assets).map_err(|e| format!("write the build's packages.ron: {e}"))?;
    }
    Ok(dropped)
}

/// Stamp out a runnable build: an engine binary + the project's assets + the
/// `floptle-game.ron` manifest that flips it into player mode.
/// What staging a project into a build folder produced.
#[cfg(feature = "editor-ui")]
struct Staged {
    files: u64,
    linked: usize,
    /// Packages that were only editor tools, left out.
    editor_only: Vec<String>,
    port: Portability,
    skipped: Skipped,
    unnamed: Vec<(String, u64)>,
    /// The data folder name this export gave a project that had none.
    new_data_id: Option<String>,
}

#[cfg(feature = "editor-ui")]
impl Staged {
    /// The status line's tail: what was bundled, rewritten, or left dangling.
    fn tail(&self) -> String {
        let mut msg = String::new();
        if let Some(id) = &self.new_data_id {
            msg.push_str(&format!(
                " — named the players' data folder \"{id}\" (data_id in project.ron); keep it, \
                 or every new build loses its players' saves"
            ));
        }
        if self.skipped.files > 0 {
            msg.push_str(&format!(
                " — left out {} authoring file(s), {:.1} MB the engine has no loader for",
                self.skipped.files,
                self.skipped.bytes as f64 / 1.0e6,
            ));
        }
        if self.skipped.ignored_files > 0 {
            msg.push_str(&format!(
                " — left out {} file(s), {:.1} MB, named in {IGNORE_FILE}",
                self.skipped.ignored_files,
                self.skipped.ignored_bytes as f64 / 1.0e6,
            ));
        }
        if !self.unnamed.is_empty() {
            msg.push_str(&format!(
                " — the biggest files no script, scene or data file names (leave them out with \
                 {IGNORE_FILE} if nothing loads them): {}",
                self.unnamed
                    .iter()
                    .map(|(p, s)| format!("{p} ({:.1} MB)", *s as f64 / 1.0e6))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if self.linked > 0 {
            msg.push_str(&format!(" — bundled {} linked package(s)", self.linked));
        }
        if !self.editor_only.is_empty() {
            msg.push_str(&format!(
                " — left out {} package(s) that only extend the editor: {}",
                self.editor_only.len(),
                self.editor_only.join(", ")
            ));
        }
        if self.port.rewritten > 0 {
            msg.push_str(&format!(
                " — made {} file(s) portable (absolute paths into the project)",
                self.port.rewritten
            ));
        }
        if !self.port.redirected.is_empty() {
            msg.push_str(&format!(
                " — redirected {} reference(s) written where the project used to live to the \
                 build's own copy: {}",
                self.port.redirected.len(),
                self.port.redirected.iter().map(|(a, b)| format!("{a} → {b}")).collect::<Vec<_>>().join(", ")
            ));
        }
        if !self.port.foreign.is_empty() {
            msg.push_str(&format!(
                " — ⚠ {} reference(s) point OUTSIDE the project and will be missing on other \
                 machines: {}",
                self.port.foreign.len(),
                self.port.foreign.join(", ")
            ));
        }
        msg
    }
}

/// Create and canonicalise the export folder, and refuse one inside the
/// project (it would copy itself). Returns `(project, out)`, both canonical.
#[cfg(feature = "editor-ui")]
fn prepare_out(project_root: &Path, out: &Path) -> Result<(PathBuf, PathBuf), String> {
    floptle_vfs::create_dir_all(out).map_err(|e| format!("create {}: {e}", out.display()))?;
    let proj = project_root.canonicalize().map_err(|e| format!("project dir: {e}"))?;
    let out_c = out.canonicalize().map_err(|e| format!("export dir: {e}"))?;
    if out_c.starts_with(&proj) {
        return Err("the export folder can't be inside the project (it would copy itself)".into());
    }
    Ok((proj, out_c))
}

/// The part of an export every target shares: check the project, clear the
/// previous copy, copy the project into `<out>/assets` through the ship list,
/// bundle linked packages, make references portable, and write the manifest
/// at `<out>/floptle-game.ron`. `out` exists and is canonical.
#[cfg(feature = "editor-ui")]
fn stage_game(proj: &Path, out_c: &Path, title: &str) -> Result<Staged, String> {
    // A build that can't find its chosen entry scene is dead on arrival — catch
    // it at export time, not on a player's machine.
    let cfg = floptle_scene::load_project(&proj.join("project.ron"));
    if let Some(entry) = cfg.entry_scene.as_deref()
        && !entry.trim().is_empty()
        && resolve_entry_scene(proj, entry).is_none()
    {
        return Err(format!(
            "the project's entry scene ({entry}) doesn't exist — pick one in \
             Edit ⏵ Project Settings"
        ));
    }
    // The build's `assets/` copy is wholly owned by the export: clear the
    // previous one so files deleted from the project don't linger in shipped
    // builds (and a stale file named `assets` — the old broken-export
    // artifact — doesn't block the copy).
    let ship_assets = out_c.join("assets");
    if floptle_vfs::is_dir(&ship_assets) {
        std::fs::remove_dir_all(&ship_assets).map_err(|e| format!("clear old assets copy: {e}"))?;
    } else if floptle_vfs::exists(&ship_assets) {
        floptle_vfs::remove_file(&ship_assets).map_err(|e| format!("clear old assets copy: {e}"))?;
    }
    let mut skipped = Skipped::default();
    let files = copy_tree(proj, &ship_assets, &ExportIgnore::load(proj), &mut skipped)
        .map_err(|e| format!("copy assets: {e}"))?;
    // A linked package is not inside the project, so the copy above missed it —
    // it lives wherever the person writing it keeps it. A build has to carry
    // what it needs, so linked packages are materialised into the shipped
    // `packages/<id>/` here, exactly where a copied one already sits. That is
    // also what makes `pkg://` resolve in a player with no package host: the
    // scheme falls back to `<project>/packages/<id>/`.
    let linked = ship_linked_packages(proj, &ship_assets)?;
    // Before the reference scan: an editor tool's files are not the game's.
    let editor_only = strip_editor_tools(&ship_assets)?;
    let port = make_portable(&ship_assets, proj);
    let unnamed = heaviest_unnamed(&ship_assets, 5);
    let (data_id, new_data_id) = project_data_id(proj, &cfg, title);
    let manifest = GameManifest {
        title: title.to_string(),
        project: "assets".into(),
        steam: cfg.steam,
        data_id: Some(data_id),
        studio: cfg.studio.clone().filter(|s| floptle_scene::valid_data_id(s)),
        build: Some(new_build_id(title)),
    };
    let text = ron::ser::to_string_pretty(&manifest, ron::ser::PrettyConfig::default())
        .map_err(|e| format!("manifest: {e}"))?;
    floptle_vfs::write(out_c.join("floptle-game.ron"), text).map_err(|e| format!("write manifest: {e}"))?;
    Ok(Staged { files, linked, editor_only, port, skipped, unnamed, new_data_id })
}

/// The project's data folder name, and whether this export just chose it.
///
/// The name has to outlive the build, so the first export writes the one it
/// derives back into `project.ron`: a later title change must not move every
/// player's saves. An invalid hand-written one is replaced the same way.
#[cfg(feature = "editor-ui")]
fn project_data_id(proj: &Path, cfg: &floptle_scene::ProjectConfigDoc, title: &str) -> (String, Option<String>) {
    if let Some(id) = cfg.data_id.as_deref().filter(|id| floptle_scene::valid_data_id(id)) {
        return (id.to_string(), None);
    }
    let id = floptle_scene::data_id_from_title(title);
    let path = proj.join("project.ron");
    if let Ok(Some(mut on_disk)) = floptle_scene::try_load_project(&path) {
        on_disk.data_id = Some(id.clone());
        let _ = floptle_scene::save_project(&on_disk, &path);
    }
    (id.clone(), Some(id))
}

/// Media files whose every use is a path written in a script, scene or data
/// file. Implicitly loaded kinds (terrain fields named after their scene,
/// `.meta`) are not here, so the report never calls one of those unused.
#[cfg(feature = "editor-ui")]
const NAMED_MEDIA: &[&str] = &[
    "wav", "ogg", "mp3", "flac", "aiff", "aif", "m4a", "opus", "png", "jpg", "jpeg", "tga", "bmp", "gif",
    "webp", "dds", "ktx2", "hdr", "exr", "svg", "glb", "gltf", "ttf", "otf", "mp4", "webm",
];

/// What an export report lists: the heaviest media files in the build whose
/// name appears in none of its text files (scripts, scenes, data), biggest
/// first, at 1 MB or more. A hint, not a verdict: a name a script assembles at
/// runtime (`name .. ".mp3"`) appears nowhere either.
#[cfg(feature = "editor-ui")]
fn heaviest_unnamed(shipped: &Path, n: usize) -> Vec<(String, u64)> {
    const MIN: u64 = 1 << 20;
    let mut text = String::new();
    let mut media = Vec::new();
    let mut stack = vec![shipped.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = floptle_vfs::read_dir(&d) else { continue };
        for e in rd {
            let p = e.path();
            if e.is_dir() {
                stack.push(p);
            } else if is_texty(&p) || p.extension().is_some_and(|x| x == "uistyle") {
                if let Ok(t) = floptle_vfs::read_to_string(&p) {
                    text.push_str(&t);
                    text.push('\n');
                }
            } else if p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| NAMED_MEDIA.contains(&x.to_ascii_lowercase().as_str()))
            {
                let size = floptle_vfs::size(&p).unwrap_or(0);
                if size >= MIN {
                    media.push((p, size));
                }
            }
        }
    }
    let mut out: Vec<(String, u64)> = media
        .into_iter()
        .filter(|(p, _)| {
            let name = p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            !text.contains(&name)
        })
        .map(|(p, s)| (p.strip_prefix(shipped).unwrap_or(&p).to_string_lossy().replace('\\', "/"), s))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.truncate(n);
    out
}

/// Stamp a native build: the staged project beside the player binary, renamed
/// to the game's title.
#[cfg(feature = "editor-ui")]
pub(crate) fn export_game_with(
    project_root: &Path,
    out: &Path,
    title: &str,
    binary: &Path,
    target: &ExportTarget,
) -> Result<(String, PathBuf), String> {
    // Decided before anything is written: a Steam project refused for want of
    // the Steam player leaves no folder behind.
    let (binary, steam_lib) = shipped_player(project_root, binary, target)?;
    let binary = binary.as_path();
    let (proj, out_c) = prepare_out(project_root, out)?;
    // Binary name from the title: filesystem-safe, the target's suffix.
    let stem: String = title
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let stem = stem.trim_matches('_');
    let stem = if stem.is_empty() { "game" } else { stem };
    let mut exe_name = format!("{stem}{}", target.exe_suffix);
    // The shipped project folder is literally named `assets` — an exe resolving
    // to that same name (a project rooted at `assets/`, exported for a
    // suffix-less target) would collide with it and corrupt the build.
    if exe_name == "assets" {
        exe_name = "game".into();
    }
    // Everything the game needs ships before the binary, and the binary ships
    // last — a failed export must never leave a runnable-looking exe that,
    // missing its floptle-game.ron, silently boots as the editor.
    let staged = stage_game(&proj, &out_c, title)?;
    if let Some(tpl) = target.readme {
        floptle_vfs::write(out_c.join("README.txt"), tpl.replace("{exe}", &exe_name))
            .map_err(|e| format!("write README: {e}"))?;
    }
    if let Some(lib) = &steam_lib {
        let name = lib.file_name().ok_or("the Steam library has no file name")?;
        std::fs::copy(lib, out_c.join(name)).map_err(|e| format!("copy the Steam library: {e}"))?;
    }
    let shipped = out_c.join(&exe_name);
    std::fs::copy(binary, &shipped).map_err(|e| format!("copy binary: {e}"))?;
    // A CI artifact may have lost its executable bit in transit — restore it
    // (only meaningful for unix-family targets; .exe doesn't care).
    floptle_dist::set_executable(&shipped);

    let mut msg = format!("exported {exe_name} + {} asset file(s) to {}", staged.files, out_c.display());
    if steam_lib.is_some() {
        msg.push_str(", with Steam");
    }
    msg.push_str(&staged.tail());
    Ok((msg, out_c))
}

/// The Steam player's name inside a bundle, for `platform`: the player with
/// Steam compiled in, which an export ships for a project with a Steam App ID.
#[cfg(feature = "editor-ui")]
fn steam_player_bin_name_for(platform: &str) -> String {
    format!("floptle-player-steam{}", floptle_dist::exe_suffix_for(platform))
}

/// Valve's runtime library the Steam player loads, by the file name it looks
/// for beside itself. `None` for a platform Steam does not run on.
#[cfg(feature = "editor-ui")]
fn steam_api_lib_for(platform: &str) -> Option<&'static str> {
    if platform.starts_with("windows") {
        Some("steam_api64.dll")
    } else if platform.starts_with("linux") {
        Some("libsteam_api.so")
    } else if platform.starts_with("macos") {
        Some("libsteam_api.dylib")
    } else {
        None
    }
}

/// The executable a native build ships, and Valve's runtime library to put
/// beside it when there is one.
///
/// A project with a Steam App ID ships the Steam player, which sits beside the
/// plain one (`binary`) wherever that came from: a Hub install, a downloaded
/// template, or a source checkout's target directory. It is refused by name
/// when missing, never swapped for the plain player: a Steam game that ships
/// without Steam starts, shows no overlay and unlocks no achievement, and
/// nothing says why.
#[cfg(feature = "editor-ui")]
fn shipped_player(
    project_root: &Path,
    binary: &Path,
    target: &ExportTarget,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let cfg = floptle_scene::load_project(&project_root.join("project.ron"));
    if cfg.steam.is_none() {
        return Ok((binary.to_path_buf(), None));
    }
    let platform = match target.kind {
        ExportKind::Template { platform, .. } => platform.to_string(),
        _ => floptle_dist::platform_target(),
    };
    let Some(lib_name) = steam_api_lib_for(&platform) else {
        return Err(format!("this project uses Steam, and Steam does not run on {platform}"));
    };
    let dir = binary.parent().ok_or("the player binary has no parent directory")?;
    let steam_bin = dir.join(steam_player_bin_name_for(&platform));
    // Beside the player in a bundle; under the target directory's build
    // outputs in a source checkout, where Cargo left it.
    let lib = std::iter::once(dir.join(lib_name))
        .chain(
            std::fs::read_dir(dir.join("build"))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("steamworks-sys-"))
                .map(|e| e.path().join("out").join(lib_name)),
        )
        .find(|p| p.is_file());
    match (steam_bin.is_file(), lib) {
        (true, Some(lib)) => Ok((steam_bin, Some(lib))),
        (has_bin, lib) => {
            let missing = match (has_bin, lib.is_some()) {
                (false, false) => format!("{} and {lib_name} are", steam_bin.display()),
                (false, true) => format!("{} is", steam_bin.display()),
                _ => format!("{lib_name} beside {} is", steam_bin.display()),
            };
            Err(format!(
                "this project has a Steam App ID (Project Settings ⏵ Game), so its build ships \
                 the Steam player, and {missing} missing. Engine bundles carry both for every \
                 desktop platform; a bundle without them predates Steam exports, so export from \
                 a newer engine version. In a source checkout, build it with \
                 `cargo build --release -p floptle-player --features steam --bin floptle-player-steam`."
            ))
        }
    }
}

/// **A dedicated-server bundle**: the project a fleet box runs,
/// and nothing else.
///
/// ## Why there is no binary in it
///
/// The obvious shape for "a server build" is a server executable, and it is the
/// wrong one. The boxes are aarch64 and almost no developer machine is, so a
/// binary means a cross-compile step — which is where "one command" dies, and
/// which is also the only place in this pipeline a malicious upload could live.
/// A **bundle the box's own `floptle serve` executes** keeps the trust boundary
/// exactly where it already is (the engine runs untrusted Lua by design) and
/// leaves the fleet agent one binary it can verify. So this writes a project and
/// a manifest naming the engine version to run it with, and the box supplies the
/// engine.
///
/// ## What it refuses
///
/// A project that cannot run headless is refused here, at the developer's
/// machine with the reason in front of them, rather than as a deployment that
/// goes `failed` on a box they cannot see. A `Rollback` scene is the big one and
/// it is not a gap: every peer simulates a rollback match, so it is hosted by a
/// player, and a dedicated server has nothing to drive.
#[cfg(feature = "editor-ui")]
pub(crate) fn export_server(
    project_root: &Path,
    out: &Path,
    title: &str,
    scene: Option<&str>,
    label: Option<&str>,
) -> Result<(String, PathBuf), String> {
    // **every refusal before anything is created.** `prepare_out` makes the
    // output directory, so validating after it leaves a bundle-shaped folder
    // behind for a project that was refused — the same trap the native path
    // learned about its binary ("a failed export must never leave a
    // runnable-looking exe"), one level up.
    let proj = project_root.canonicalize().map_err(|e| format!("project dir: {e}"))?;
    let cfg = floptle_scene::load_project(&proj.join("project.ron"));

    // which scene this server hosts. `--scene` wins; otherwise the project's
    // entry scene, which is the only other defensible answer. Named in the
    // manifest either way, because a bundle that does not say what it runs
    // makes the fleet agent guess.
    let want = scene.map(str::to_string).or_else(|| cfg.entry_scene.clone()).ok_or_else(|| {
        "this project has no entry scene, so there is nothing for a server to host — \
         pass the scene to serve, or set one in Edit ⏵ Project Settings"
            .to_string()
    })?;
    let scene_path = resolve_entry_scene(&proj, &want)
        .ok_or_else(|| format!("the scene to serve ({want}) doesn't exist in this project"))?;

    // **Refused at the developer's machine, not on the box.** The same rule
    // `floptle serve` applies when it opens a scene — shared so a bundle can
    // never pass here and be refused there.
    let doc = floptle_scene::from_ron(
        &floptle_vfs::read_to_string(&scene_path).map_err(|e| format!("read {want}: {e}"))?,
    )
    .map_err(|e| format!("read {want}: {e}"))?;
    crate::dedicated::check_servable(&doc, &scene_path)?;

    // which engine runs it — and whether a box could ever fetch that engine.
    let engine = cfg.engine_version.clone().unwrap_or_else(crate::distribution_version);
    check_server_engine(&engine)?;

    // **An archive if that is what was asked for**. A bundle
    // is uploaded, so a directory is never the finished article — every
    // developer then ran a `tar` line copied off the website, which is the step
    // that assumes a shell, gets `-C` wrong, and is why both bundles that exist
    // were hand-rolled. Asking for `…​.tar.gz` gets the archive itself, and the
    // staging directory is cleaned up afterwards.
    let archive = wants_archive(out).then(|| out.to_path_buf());
    let staging = match &archive {
        // Beside the archive rather than in a temp dir: a server bundle is tens
        // of megabytes and `/tmp` is not always the biggest disk on the machine
        // — and if anything goes wrong, what is left is next to where the
        // developer was already looking.
        Some(a) => a.with_file_name(format!(
            ".{}-staging",
            a.file_name().and_then(|n| n.to_str()).unwrap_or("bundle")
        )),
        None => out.to_path_buf(),
    };
    if archive.is_some() && floptle_vfs::is_dir(&staging) {
        std::fs::remove_dir_all(&staging).map_err(|e| format!("clear staging: {e}"))?;
    }

    // Only now does anything land on disk.
    let (_, out_c) = prepare_out(project_root, &staging)?;

    // **A bundle is uploaded, so anything left in this folder rides with it.**
    // Export a server bundle over a native export — the same "builds" folder,
    // which is what people use — and the native build's `floptle-game.ron` sat
    // there beside ours: a manifest the fleet box does not read, in an artifact
    // measured against a 256 MB ceiling. The web target learned the same lesson
    // in rc4; it is sharper here because this one is shipped somewhere.
    //
    // Only a manifest one of our exports wrote, and nothing else in the folder:
    // a bundle must not go deleting files it cannot account for.
    for manifest in ["floptle-game.ron", "floptle-server.ron"] {
        let p = out_c.join(manifest);
        if floptle_vfs::is_file(&p) {
            floptle_vfs::remove_file(&p)
                .map_err(|e| format!("clear the previous export's {manifest}: {e}"))?;
        }
    }

    // `assets/` is the bundle's own, exactly as it is for a native build: it is
    // written here, so a previous one is replaced rather than merged with — two
    // projects in one tree is a worse artifact than either. A stale file of
    // that name (the old broken-export shape) would otherwise stop the copy
    // with "File exists" instead of being replaced.
    let ship = out_c.join("assets");
    if floptle_vfs::is_dir(&ship) {
        std::fs::remove_dir_all(&ship).map_err(|e| format!("clear old bundle: {e}"))?;
    } else if floptle_vfs::exists(&ship) {
        floptle_vfs::remove_file(&ship).map_err(|e| format!("clear old bundle: {e}"))?;
    }
    let mut skipped = Skipped::default();
    let files = copy_tree_with(&proj, &ship, "", &ExportIgnore::load(&proj), &mut skipped, &serves_file)
        .map_err(|e| format!("copy project: {e}"))?;
    let linked = ship_linked_packages(&proj, &ship)?;
    let editor_only = strip_editor_tools(&ship)?;
    let port = make_portable(&ship, &proj);

    let rel = scene_path
        .strip_prefix(&proj)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| want.clone());
    // **When it was made, and what the developer called it**.
    // The control plane knows when the bytes arrived; it cannot know when the
    // build was exported, and a Tuesday bundle uploaded on Friday reads as
    // Friday's work — which is how somebody deploys a build they thought they
    // had replaced. The label is decoration beside the sha, never an
    // identifier, and W renders it escaped and capped.
    let label_line = label
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| format!("    label: {l:?},\n"))
        .unwrap_or_default();
    let manifest = format!(
        "(\n    \
         // A dedicated-server bundle. The box runs its own `floptle serve` of\n    \
         // `engine_version` against `project`, so nothing here is a binary.\n    \
         title: {title:?},\n    \
         project: \"assets\",\n    \
         scene: {rel:?},\n    \
         engine_version: {engine:?},\n    \
         game: {:?},\n    \
         exported_at: {:?},\n\
         {label_line}\
         )\n",
        cfg.cloud.as_ref().map(|c| c.game.clone()).unwrap_or_default(),
        rfc3339_utc_now(),
    );
    floptle_vfs::write(out_c.join("floptle-server.ron"), manifest)
        .map_err(|e| format!("write manifest: {e}"))?;

    // The archive, and the staging directory goes away with it: what the
    // developer asked for is one file, and leaving a second copy of a 26 MB
    // bundle beside it is a surprise rather than a convenience.
    let mut bytes = dir_bytes(&ship) + 1024;
    let mut wrote = out_c.clone();
    if let Some(a) = &archive {
        floptle_dist::pack_tar_gz(&out_c, a)
            .map_err(|e| format!("write the archive: {e}"))?;
        let _ = std::fs::remove_dir_all(&out_c);
        bytes = floptle_vfs::size(a).unwrap_or(bytes);
        wrote = a.clone();
    }
    let mut msg = format!(
        "bundled {files} file(s) ({}) to {} — serves {rel} on engine {engine}",
        human_bytes(bytes),
        wrote.display()
    );
    if archive.is_some() {
        msg.push_str("\n  ready to upload as it is — no tar step");
    }
    if skipped.files > 0 {
        msg.push_str(&format!(
            "\n  left out {} file(s) ({}) a headless server never reads",
            skipped.files,
            human_bytes(skipped.bytes)
        ));
    }
    if skipped.ignored_files > 0 {
        msg.push_str(&format!(
            "\n  left out {} file(s) ({}) named in {IGNORE_FILE}",
            skipped.ignored_files,
            human_bytes(skipped.ignored_bytes)
        ));
    }
    if !editor_only.is_empty() {
        msg.push_str(&format!("\n  left out {} editor-only package(s): {}", editor_only.len(), editor_only.join(", ")));
    }
    if linked > 0 {
        msg.push_str(&format!("\n  materialised {linked} linked package(s)"));
    }
    if port.rewritten > 0 {
        msg.push_str(&format!("\n  made {} file(s) portable", port.rewritten));
    }
    // The ceiling is the contract's (§4, 256 MB). Said as a warning rather than
    // a refusal: the file is still correct and an operator may well have raised
    // the cap by the time it is uploaded.
    if bytes > SERVER_BUNDLE_MAX {
        msg.push_str(&format!(
            "\n  WARNING: {} is over the {} upload ceiling — the models are usually what is \
             left; see NEVER_SERVES",
            human_bytes(bytes),
            human_bytes(SERVER_BUNDLE_MAX)
        ));
    }
    Ok((msg, out_c))
}

/// Did the caller ask for an archive rather than a folder?
///
/// The out path's own name decides it, which is the spelling a developer
/// reaches for without being told: `… server ~/builds/forgery.tar.gz` writes
/// the file, `… server ~/builds/forgery` writes the folder it always did.
#[cfg(feature = "editor-ui")]
fn wants_archive(out: &Path) -> bool {
    let name = out.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase();
    name.ends_with(".tar.gz") || name.ends_with(".tgz")
}

/// The contract's upload ceiling for one server bundle (§4).
#[cfg(feature = "editor-ui")]
pub(crate) const SERVER_BUNDLE_MAX: u64 = 256 * 1024 * 1024;

/// The first engine a fleet box can run a bundle with.
///
/// `floptle-server-<version>-linux-aarch64` first appears on this tag, and is
/// published on **stable** tags only.
#[cfg(feature = "editor-ui")]
const FIRST_SERVER_ENGINE: (u64, u64, u64) = (0, 85, 0);

/// Refuse to pin an engine version no box can fetch.
///
/// A bundle carries no binary: the box downloads `floptle-server-<version>-
/// linux-aarch64` for whatever version the manifest names. That artifact is
/// published for stable releases from 0.85.0 on, and for nothing else — so a
/// bundle exported from a beta build pins a file that exists nowhere, and the
/// only answer the box can give is a 404 forty seconds after Deploy.
/// The upload endpoint refuses such a bundle too; refusing
/// here, before anything is written, puts the sentence in front of the person
/// who can act on it.
#[cfg(feature = "editor-ui")]
fn check_server_engine(engine: &str) -> Result<(), String> {
    let v: floptle_package::Version =
        engine.parse().map_err(|e| format!("this project's engine version is not one: {e}"))?;
    let (ma, mi, pa) = FIRST_SERVER_ENGINE;
    let floor = floptle_package::Version::new(ma, mi, pa);
    let artifact = format!("floptle-server-{engine}-linux-aarch64");
    if v.is_pre() {
        return Err(format!(
            "this project pins engine {engine}, a pre-release, and Floptle Cloud publishes a \
             server ({artifact}) for stable releases only — a bundle pinning it could never \
             start on a box. Export it from the stable {}.{}.{} or later, which stamps a version \
             a box can fetch.",
            v.major, v.minor, v.patch
        ));
    }
    if v < floor {
        return Err(format!(
            "this project pins engine {engine}, and no server is published for it — \
             {artifact} does not exist, because dedicated hosting starts at {floor}. Open the \
             project in {floor} or later and export it from there."
        ));
    }
    Ok(())
}

#[cfg(feature = "editor-ui")]
fn dir_bytes(p: &Path) -> u64 {
    let Ok(rd) = floptle_vfs::read_dir(p) else { return 0 };
    rd.into_iter()
        .map(|e| {
            let path = e.path();
            if e.is_dir() { dir_bytes(&path) } else { floptle_vfs::size(&path).unwrap_or(0) }
        })
        .sum()
}

#[cfg(feature = "editor-ui")]
fn human_bytes(b: u64) -> String {
    if b >= 1024 * 1024 { format!("{:.1} MB", b as f64 / 1048576.0) } else { format!("{b} B") }
}

/// Stamp a browser build: the staged project packed into one bundle the page
/// fetches (`game.flpk`), beside the web template — the page with the game's
/// title in it, the JS glue, and the wasm module.
///
/// The folder is what you serve. Nothing in it is the project's own files by
/// name — everything a player's browser can download is inside the bundle —
/// which is also why the staging folder does not ship: it is packed and gone.
#[cfg(feature = "editor-ui")]
pub(crate) fn export_web(
    project_root: &Path,
    out: &Path,
    title: &str,
    template: &Path,
) -> Result<(String, PathBuf), String> {
    let (proj, out_c) = prepare_out(project_root, out)?;
    // The template first: a folder with no page is not a build.
    const GLUE: &str = "pkg/floptle_web.js";
    for f in ["index.html", GLUE, floptle_dist::WEB_TEMPLATE_MARKER] {
        if !floptle_vfs::is_file(template.join(f)) {
            return Err(format!(
                "the web template at {} has no {f} — rebuild it (tools/web/build.sh) or let the \
                 export download it again",
                template.display()
            ));
        }
    }
    // **Clear a previous native export out of this folder.**
    //
    // A web build's files all live inside `game.flpk`; a native build leaves a
    // loose `assets/` tree and a `floptle-game.ron` beside its binary. Export
    // web over the top of a native export — the same "builds" folder, which is
    // what people do — and those stayed. The folder is then served as a web
    // page with the whole previous game sitting next to it as browsable raw
    // files, downloadable by anyone who guesses a path.
    //
    // Only what a previous export of ours wrote, and only when its own
    // manifest is there to say so: `assets/` in a folder with no
    // `floptle-game.ron` is somebody else's and is left alone.
    if floptle_vfs::is_file(out_c.join("floptle-game.ron")) {
        let stale = out_c.join("assets");
        if floptle_vfs::is_dir(&stale) {
            std::fs::remove_dir_all(&stale)
                .map_err(|e| format!("clear the previous native export's assets: {e}"))?;
        }
        floptle_vfs::remove_file(out_c.join("floptle-game.ron"))
            .map_err(|e| format!("clear the previous native export's manifest: {e}"))?;
    }
    // Staged exactly as a native build is, into a folder that is packed and
    // then removed.
    let staging = out_c.join(".staging");
    let _ = std::fs::remove_dir_all(&staging);
    floptle_vfs::create_dir_all(&staging).map_err(|e| format!("staging dir: {e}"))?;
    let staged = stage_game(&proj, &staging, title)?;
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    collect_files(&staging, &staging, &mut entries)?;
    let packed = floptle_vfs::pack(entries.iter().map(|(p, b)| (p.as_str(), b.as_slice())));
    let bundle_bytes = packed.len();
    floptle_vfs::write(out_c.join("game.flpk"), packed).map_err(|e| format!("write game.flpk: {e}"))?;
    let _ = std::fs::remove_dir_all(&staging);
    // The page, titled; the glue; the module; how to serve it.
    let page = floptle_vfs::read_to_string(template.join("index.html"))
        .map_err(|e| format!("read the template's page: {e}"))?
        .replace("{{TITLE}}", &html_escape(title));
    floptle_vfs::write(out_c.join("index.html"), page).map_err(|e| format!("write index.html: {e}"))?;
    floptle_vfs::create_dir_all(out_c.join("pkg")).map_err(|e| format!("pkg dir: {e}"))?;
    for f in [GLUE, floptle_dist::WEB_TEMPLATE_MARKER] {
        floptle_vfs::copy(template.join(f), out_c.join(f)).map_err(|e| format!("copy {f}: {e}"))?;
    }
    floptle_vfs::write(out_c.join("README.txt"), WEB_README).map_err(|e| format!("write README: {e}"))?;
    let module_bytes = floptle_vfs::read(out_c.join(floptle_dist::WEB_TEMPLATE_MARKER)).map(|b| b.len()).unwrap_or(0);
    let mut msg = format!(
        "exported a web build to {}: game.flpk is {:.1} MB ({} asset file(s)), the engine module {:.1} MB",
        out_c.display(),
        bundle_bytes as f64 / 1.0e6,
        staged.files,
        module_bytes as f64 / 1.0e6,
    );
    // **What is heavy, by kind.** The bundle downloads before the game starts,
    // so its size is a player's wait — and "339 MB" on its own tells nobody
    // which folder to go and look at. Naming the three biggest kinds does.
    let heaviest = heaviest_kinds(&entries, 3);
    if !heaviest.is_empty() {
        msg.push_str(&format!(" — mostly {heaviest}"));
    }
    msg.push_str(&staged.tail());
    msg.push_str(" — serve the folder over HTTP (README.txt says how)");
    Ok((msg, out_c))
}

/// The `n` heaviest file kinds in a bundle, as `"ogg 174.7 MB, png 58.3 MB"`.
///
/// By extension rather than by folder: a project's folder names are its own
/// business, but "the audio is two thirds of this download" is the same
/// sentence in every project.
#[cfg(feature = "editor-ui")]
fn heaviest_kinds(entries: &[(String, Vec<u8>)], n: usize) -> String {
    let mut by_ext: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for (path, bytes) in entries {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_else(|| "no extension".into());
        *by_ext.entry(ext).or_default() += bytes.len() as u64;
    }
    let mut ranked: Vec<(String, u64)> = by_ext.into_iter().collect();
    // Size first; the name only to keep equal sizes in a stable order.
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .take(n)
        // Under a tenth of a MB the number rounds to 0.0 and says nothing.
        .filter(|(_, b)| *b >= 100_000)
        .map(|(ext, bytes)| format!("{ext} {:.1} MB", bytes as f64 / 1.0e6))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every file under `dir`, as (path relative to `root` with forward slashes,
/// bytes), for the bundle.
#[cfg(feature = "editor-ui")]
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    for entry in floptle_vfs::read_dir(dir).map_err(|e| format!("list {}: {e}", dir.display()))? {
        let p = entry.path();
        if entry.is_dir() {
            collect_files(root, &p, out)?;
        } else {
            let rel = p.strip_prefix(root).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
            let bytes = floptle_vfs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
            out.push((rel, bytes));
        }
    }
    Ok(())
}

/// A title into the page's html, with the five characters that would change
/// its meaning escaped.
#[cfg(feature = "editor-ui")]
fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A web template built from this source checkout by `tools/web/build.sh` —
/// `<target-dir>/web/` — as its marker file, if it is there.
#[cfg(feature = "editor-ui")]
fn web_template_from_checkout() -> Option<PathBuf> {
    repo_root()?;
    let target_dir = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.parent()?.to_path_buf()))?;
    let marker = target_dir.join("web").join(floptle_dist::WEB_TEMPLATE_MARKER);
    floptle_vfs::is_file(&marker).then_some(marker)
}

/// Now, as `2026-09-11T14:03:27Z` — RFC 3339, UTC, whole seconds. Hand-rolled
/// (Howard Hinnant's civil-from-days) because nothing in the workspace formats
/// a date and a calendar dependency for one line is not worth its build.
#[cfg(feature = "editor-ui")]
pub(crate) fn rfc3339_utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    rfc3339_utc(secs)
}

#[cfg(feature = "editor-ui")]
pub(crate) fn rfc3339_utc(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // days → civil date (proleptic Gregorian), valid for every date that has
    // a Unix timestamp.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// The platform that means "a dedicated-server bundle" rather than a build for
/// a machine — see [`export_server`], which is what it dispatches to.
#[cfg(feature = "editor-ui")]
pub(crate) const SERVER_PLATFORM: &str = "server";

/// Headless `--export <PROJECT> <OUT> <PLATFORM>`: stamp a build without a
/// window or a GPU. Same code the dialog drives — the template resolution just
/// blocks instead of being polled — so CI and scripts get exactly the editor's
/// behaviour, and this path is what makes the feature verifiable end to end.
///
/// `PLATFORM` is a release artifact key (`windows-x86_64`, `macos-aarch64`, …),
/// `host` for this machine, or [`SERVER_PLATFORM`] for a server bundle.
#[cfg(feature = "editor-ui")]
pub(crate) fn headless_export(
    project: &Path,
    out: &Path,
    platform: &str,
    title: &str,
    scene: Option<&str>,
    label: Option<&str>,
) -> i32 {
    // A server bundle is not a platform build and shares none of the machinery
    // below it: no template to resolve, no binary to copy, no cross toolchain.
    if platform == SERVER_PLATFORM {
        return match export_server(project, out, title, scene, label) {
            Ok((msg, _)) => {
                floptle_say::say!("{msg}");
                0
            }
            Err(e) => {
                floptle_say::say_err!("export failed: {e}");
                1
            }
        };
    }
    let version = crate::distribution_version();
    let target = if platform == "host" {
        &EXPORT_TARGETS[0]
    } else {
        match EXPORT_TARGETS.iter().find(|t| t.template_key() == Some(platform)) {
            Some(t) => t,
            None => {
                floptle_say::say_err!(
                    "unknown platform {platform:?} — expected `host`, {}, or one of: {}",
                    floptle_dist::WEB_PLATFORM,
                    floptle_dist::PLATFORMS.join(", ")
                );
                return 2;
            }
        }
    };
    let binary = match target.template_key() {
        None => match player_beside_editor() {
            Ok(e) => e,
            Err(e) => {
                floptle_say::say_err!("export failed: {e}");
                return 1;
            }
        },
        Some(_) if cfg!(debug_assertions) && matches!(target.kind, ExportKind::Web) && web_template_from_checkout().is_some() => {
            // See `begin_export`: a debug editor ships the checkout's own build.
            floptle_say::say!("using the web template tools/web/build.sh built in this checkout");
            web_template_from_checkout().expect("checked")
        }
        Some(platform) => {
            let Some(data) = floptle_dist::data_dir() else {
                floptle_say::say_err!("export failed: no data directory for the template cache");
                return 1;
            };
            floptle_say::say!("resolving the {} engine template for {version}…", target.label);
            let (tx, rx) = std::sync::mpsc::channel();
            resolve_template(&version, platform, floptle_dist::DEFAULT_MANIFEST_URL, &data, &tx);
            drop(tx);
            let mut bin = None;
            let mut last_pct = u64::MAX;
            for msg in rx {
                match msg {
                    TemplateProgress::Downloading { done, total } => {
                        let pct = (done * 100).checked_div(total).unwrap_or(0);
                        if pct != last_pct && pct % 10 == 0 {
                            floptle_say::say!("  downloading… {pct}%");
                            last_pct = pct;
                        }
                    }
                    TemplateProgress::Verifying => floptle_say::say!("  verifying checksum…"),
                    TemplateProgress::Unpacking => floptle_say::say!("  unpacking…"),
                    TemplateProgress::Ready(p) => bin = Some(p),
                    // An unpublished web template has a second source: this
                    // checkout's own build of it.
                    TemplateProgress::Unpublished(e)
                        if matches!(target.kind, ExportKind::Web) && web_template_from_checkout().is_some() =>
                    {
                        floptle_say::say!("  {e} — using the one tools/web/build.sh built in this checkout");
                        bin = web_template_from_checkout();
                    }
                    TemplateProgress::Unpublished(e) | TemplateProgress::Failed(e) => {
                        floptle_say::say_err!("export failed: {e}");
                        return 1;
                    }
                }
            }
            match bin {
                Some(b) => b,
                None => {
                    floptle_say::say_err!("export failed: the template produced no binary");
                    return 1;
                }
            }
        }
    };
    match target.stamp(project, out, title, &binary) {
        Ok((msg, _)) => {
            floptle_say::say!("{msg}");
            0
        }
        Err(e) => {
            floptle_say::say_err!("export failed: {e}");
            1
        }
    }
}

// --- driving it from the editor -----------------------------------------------

#[cfg(feature = "editor-ui")]
impl Editor {
    /// Export Game… clicked.
    pub(crate) fn begin_export(&mut self, dir: String, target: usize) {
        let dir = self.resolve_export_dir(&dir).display().to_string();
        let title = if self.export_title.trim().is_empty() {
            self.project_root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "game".into())
        } else {
            self.export_title.trim().to_string()
        };
        let target = target.min(EXPORT_TARGETS.len() - 1);
        if self.export_job.is_some() {
            self.export_status = Some("an export is already running…".into());
            return;
        }
        let t = &EXPORT_TARGETS[target];
        match t.kind {
            ExportKind::SelfBinary => {
                // A `cargo run` (debug) editor must not ship itself — a debug
                // binary is huge (~600 MB) and slow. With the source checkout
                // around, build the release binary in the background. A release
                // editor (a Hub install) is the shipping binary: export directly.
                if cfg!(debug_assertions) && repo_root().is_some() {
                    self.begin_cargo_fallback(None, dir, title, target);
                } else {
                    let result = player_beside_editor().and_then(|exe| {
                        export_game_with(&self.project_root, Path::new(&dir), &title, &exe, t)
                    });
                    self.finish_export(result);
                }
            }
            ExportKind::Template { platform, .. } => {
                self.begin_template_export(platform, dir, title, target)
            }
            ExportKind::Web => {
                // A `cargo run` (debug) editor uses the template this checkout
                // built (tools/web/build.sh) when there is one — the same rule
                // "This machine" follows: what a developer just built is what
                // they mean to ship. A release editor fetches the published one.
                if cfg!(debug_assertions)
                    && let Some(marker) = web_template_from_checkout()
                {
                    let result = t.stamp(&self.project_root, Path::new(&dir), &title, &marker);
                    self.finish_export(result);
                } else {
                    self.begin_template_export(floptle_dist::WEB_PLATFORM, dir, title, target)
                }
            }
        }
    }

    /// Kick off the template worker. A cached template still goes through the
    /// worker so there is exactly one code path (it just finishes immediately).
    fn begin_template_export(
        &mut self,
        platform: &'static str,
        out_dir: String,
        title: String,
        target: usize,
    ) {
        let Some(data) = floptle_dist::data_dir() else {
            self.finish_export(Err("no data directory for the template cache".into()));
            return;
        };
        let version = crate::distribution_version();
        let cached = floptle_vfs::is_file(floptle_dist::template_marker(&data, &version, platform));
        let url = floptle_dist::DEFAULT_MANIFEST_URL.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        let v = version.clone();
        std::thread::spawn(move || resolve_template(&v, platform, &url, &data, &tx));
        self.export_status = Some(if cached {
            format!("📦 stamping the {} build…", EXPORT_TARGETS[target].label)
        } else {
            format!(
                "⬇ fetching the {} engine template for {version} (once — it's cached after this)…",
                EXPORT_TARGETS[target].label
            )
        });
        self.export_job = Some(ExportJob {
            out_dir,
            title,
            target,
            started: Instant::now(),
            work: JobWork::Template(rx),
        });
    }

    /// The source-checkout fallback build (also used when a debug editor exports
    /// "This machine").
    fn begin_cargo_fallback(
        &mut self,
        triple: Option<&'static str>,
        out_dir: String,
        title: String,
        target: usize,
    ) {
        let log = std::env::temp_dir().join("floptle-export-build.log");
        match spawn_export_build(triple, &log) {
            Ok(child) => {
                self.export_status = Some(format!(
                    "🔨 no published template for this engine version — building the {} binary \
                     from source (first build takes minutes; log: {})",
                    EXPORT_TARGETS[target].label,
                    log.display()
                ));
                self.export_job = Some(ExportJob {
                    out_dir,
                    title,
                    target,
                    started: Instant::now(),
                    work: JobWork::Cargo { child, log },
                });
            }
            Err(e) => self.finish_export(Err(e)),
        }
    }

    pub(crate) fn finish_export(&mut self, result: Result<(String, PathBuf), String>) {
        let (level, line) = match result {
            Ok((msg, dir)) => {
                self.export_done = Some(dir);
                let level =
                    if msg.contains('⚠') { LogLevel::Warn } else { LogLevel::Debug };
                (level, format!("✅ {msg}"))
            }
            Err(e) => {
                self.export_done = None;
                (LogLevel::Error, format!("📦 export failed: {e}"))
            }
        };
        self.console.push(level, line.clone(), None);
        self.export_status = Some(line);
    }

    /// Where a typed export folder actually lands: absolute paths as-is;
    /// relative paths resolve against the project's parent folder (predictable
    /// and next to your work — never the process's working directory, which
    /// depends on how the editor was launched).
    pub(crate) fn resolve_export_dir(&self, dir: &str) -> PathBuf {
        let p = Path::new(dir.trim());
        if p.is_absolute() {
            return p.to_path_buf();
        }
        // A relative project root (the default `assets/`) would make the result
        // Cwd-relative after all — pin it to the CWD explicitly so the resolved
        // path we display is the path we actually write.
        let root = if self.project_root.is_absolute() {
            self.project_root.clone()
        } else {
            std::env::current_dir().unwrap_or_default().join(&self.project_root)
        };
        root.parent().map(Path::to_path_buf).unwrap_or(root).join(p)
    }

    /// Once per frame: advance a running export and complete it when its binary
    /// is ready.
    pub(crate) fn poll_export_build(&mut self) {
        let template = match self.export_job.as_ref() {
            None => return,
            Some(j) => matches!(j.work, JobWork::Template(_)),
        };
        let result = if template {
            match self.drain_template() {
                // Still fetching, or the job was replaced by a fallback build.
                None | Some(None) => return,
                Some(Some(r)) => r,
            }
        } else {
            let done = match self.export_job.as_mut().map(|j| &mut j.work) {
                Some(JobWork::Cargo { child, .. }) => !matches!(child.try_wait(), Ok(None)),
                _ => return,
            };
            if !done {
                return;
            }
            match self.reap_cargo() {
                Some(r) => r,
                None => return,
            }
        };
        self.export_job = None;
        self.finish_export(result);
    }

    /// Read everything the template worker has sent. `None` = still working;
    /// `Some(None)` = this job was replaced by a fallback build.
    ///
    /// The job is taken out of `self` for the duration so the receiver isn't
    /// borrowed from the same struct the status line writes into.
    #[allow(clippy::option_option)]
    fn drain_template(&mut self) -> Option<Option<Result<(String, PathBuf), String>>> {
        let job = self.export_job.take()?;
        let JobWork::Template(rx) = &job.work else {
            self.export_job = Some(job);
            return None;
        };
        let label = EXPORT_TARGETS[job.target].label;
        let mut status = None;
        let mut ready = None;
        let mut ended = None;
        let mut pending = false;
        loop {
            match rx.try_recv() {
                Ok(TemplateProgress::Downloading { done, total }) => {
                    let pct = (done * 100).checked_div(total).unwrap_or(0);
                    status = Some(format!(
                        "⬇ fetching the {label} engine template — {pct}% ({:.1}/{:.1} MB)",
                        done as f64 / 1.0e6,
                        total as f64 / 1.0e6,
                    ));
                }
                Ok(TemplateProgress::Verifying) => {
                    status = Some("🔒 verifying the template's checksum…".into());
                }
                Ok(TemplateProgress::Unpacking) => {
                    status = Some("📂 unpacking the template…".into());
                }
                Ok(TemplateProgress::Ready(bin)) => {
                    ready = Some(bin);
                    break;
                }
                Ok(TemplateProgress::Unpublished(why)) => {
                    ended = Some(why);
                    break;
                }
                Ok(TemplateProgress::Failed(e)) => {
                    ended = Some(e);
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    pending = true;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    ended = Some("the template worker stopped unexpectedly".into());
                    break;
                }
            }
        }
        if let Some(s) = status {
            self.export_status = Some(s);
        }
        if pending {
            self.export_job = Some(job);
            return None;
        }
        if let Some(bin) = ready {
            let t = &EXPORT_TARGETS[job.target];
            let r = t.stamp(&self.project_root, Path::new(&job.out_dir), &job.title, &bin).map(|(m, d)| {
                (format!("{m} (in {:.0} s)", job.started.elapsed().as_secs_f32()), d)
            });
            return Some(Some(r));
        }
        let why = ended.unwrap_or_else(|| "template resolution ended without a result".into());
        // Unpublished web template: a source checkout may have built one.
        if matches!(EXPORT_TARGETS[job.target].kind, ExportKind::Web) && why.contains("no published") {
            let t = &EXPORT_TARGETS[job.target];
            return Some(Some(match web_template_from_checkout() {
                Some(marker) => t.stamp(&self.project_root, Path::new(&job.out_dir), &job.title, &marker),
                None => Err(format!(
                    "{why} — in a source checkout, tools/web/build.sh builds one and the export \
                     uses it"
                )),
            }));
        }
        // Unpublished: a source checkout can still build this target itself.
        if let ExportKind::Template { cross: Some(triple), .. } = EXPORT_TARGETS[job.target].kind
            && repo_root().is_some()
            && why.contains("no published")
        {
            self.begin_cargo_fallback(Some(triple), job.out_dir, job.title, job.target);
            return Some(None);
        }
        Some(Some(Err(why)))
    }

    /// Reap a finished fallback build and stamp its binary.
    fn reap_cargo(&mut self) -> Option<Result<(String, PathBuf), String>> {
        let mut job = self.export_job.take()?;
        let JobWork::Cargo { child, log } = &mut job.work else { return None };
        let status = child.wait();
        let t = &EXPORT_TARGETS[job.target];
        let triple = match t.kind {
            ExportKind::Template { cross, .. } => cross,
            ExportKind::SelfBinary | ExportKind::Web => None,
        };
        let result = match status {
            Ok(s) if s.success() => match cross_binary_path(triple, t.exe_suffix) {
                Some(bin) if bin.is_file() => export_game_with(
                    &self.project_root,
                    Path::new(&job.out_dir),
                    &job.title,
                    &bin,
                    t,
                )
                .map(|(m, d)| {
                    (format!("{m} (built in {:.0} s)", job.started.elapsed().as_secs_f32()), d)
                }),
                Some(bin) => Err(format!(
                    "the build succeeded but its binary wasn't at {} — rebuild, or report this",
                    bin.display()
                )),
                None => Err("the build succeeded but its binary wasn't found".into()),
            },
            Ok(s) => Err(format!(
                "the {} build failed (exit {}) — full log: {}",
                t.label,
                s.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                log.display()
            )),
            Err(e) => Err(format!("build wait: {e}")),
        };
        Some(result)
    }
}

#[cfg(all(test, feature = "editor-ui"))]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .join(format!("floptle-export-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        floptle_vfs::create_dir_all(&d).unwrap();
        d
    }

    fn target(label: &str) -> &'static ExportTarget {
        EXPORT_TARGETS.iter().find(|t| t.label == label).expect("target exists")
    }

    /// **A server bundle must not upload a previous export.**
    ///
    /// A bundle goes to a fleet box against a 256 MB ceiling, so a native
    /// export left in the same folder — the same "builds" folder, which is what
    /// people use — rides along as a renamed engine binary plus a second whole
    /// copy of the project, counted by nobody. The web target learned this in
    /// rc4; the reason is sharper here because this one is uploaded.
    ///
    /// The other half is the one to be careful about: a bundle must not go
    /// deleting files it cannot account for. `assets/` is its own name and is
    /// replaced; anything else in the folder survives.
    #[test]
    fn a_server_bundle_clears_a_previous_export_but_not_a_strangers_folder() {
        let proj = temp("srv-over-proj");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), SERVABLE_PROJECT).unwrap();
        floptle_vfs::write(
            proj.join("scenes/first.ron"),
            "(nodes: [(name: \"Player\", net: Some((predicted: true)))])",
        )
        .unwrap();

        // A native export already lives in the output folder.
        let out = temp("srv-over-out");
        floptle_vfs::create_dir_all(out.join("assets/scenes")).unwrap();
        floptle_vfs::write(out.join("assets/scenes/stale.ron"), "(nodes: [])").unwrap();
        floptle_vfs::write(out.join("floptle-game.ron"), "(title: \"Old\", project: \"assets\")")
            .unwrap();

        export_server(&proj, &out, "Arena", None, None).expect("bundles");
        assert!(
            !floptle_vfs::exists(out.join("floptle-game.ron")),
            "the previous export's manifest would be uploaded to a server that ignores it"
        );
        assert!(
            !floptle_vfs::exists(out.join("assets/scenes/stale.ron")),
            "and its whole project tree with it"
        );
        assert!(floptle_vfs::is_file(out.join("floptle-server.ron")), "the bundle is written");
        assert!(floptle_vfs::is_file(out.join("assets/scenes/first.ron")), "with the project");

        // A folder that is not one of our exports keeps everything we cannot
        // account for. `assets/` is the bundle's own name and is replaced —
        // two projects in one tree is a worse artifact than either — but
        // nothing else in the folder is ours to touch.
        let out2 = temp("srv-over-strangers");
        floptle_vfs::create_dir_all(out2.join("notes")).unwrap();
        floptle_vfs::write(out2.join("notes/deploy.txt"), "not ours").unwrap();
        floptle_vfs::write(out2.join("README.md"), "not ours either").unwrap();
        export_server(&proj, &out2, "Arena", None, None).expect("bundles");
        assert!(floptle_vfs::is_file(out2.join("notes/deploy.txt")), "a stranger's folder");
        assert!(floptle_vfs::is_file(out2.join("README.md")), "a stranger's file");
    }

    /// **The manifest says when the bundle was made and what it is called**.
    /// The control plane knows when the bytes arrived and
    /// cannot know when the build was exported — a Tuesday bundle uploaded on
    /// Friday reads as Friday's work, which is how somebody deploys a build
    /// they thought they had replaced. The label is optional and absent when
    /// not given or blank, so a reader with the old shape is untouched.
    #[test]
    fn the_manifest_carries_when_it_was_exported_and_what_it_is_called() {
        let proj = temp("srv-label");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), SERVABLE_PROJECT).unwrap();
        floptle_vfs::write(
            proj.join("scenes/first.ron"),
            "(nodes: [(name: \"Player\", net: Some((predicted: true)))])",
        )
        .unwrap();
        let out = temp("srv-label-out");
        export_server(&proj, &out, "Arena", None, Some("  lobby v3  ")).expect("bundles");
        let m = floptle_vfs::read_to_string(out.join("floptle-server.ron")).unwrap();
        assert!(m.contains("label: \"lobby v3\","), "trimmed and quoted:\n{m}");
        let at = m
            .lines()
            .find_map(|l| l.trim().strip_prefix("exported_at: "))
            .unwrap_or_else(|| panic!("no exported_at:\n{m}"));
        // `"2026-09-11T14:03:27Z",` — RFC 3339, UTC, whole seconds.
        let at = at.trim_end_matches(',').trim_matches('"');
        assert_eq!(at.len(), 20, "{at}");
        assert!(at.ends_with('Z') && at.as_bytes()[10] == b'T', "{at}");
        assert!(at.starts_with("20"), "a date in this century: {at}");
        // The manifest still parses as RON with the new fields in it.
        let v: ron::Value = ron::from_str(&m).expect("valid RON");
        let _ = v;

        let out2 = temp("srv-nolabel-out");
        export_server(&proj, &out2, "Arena", None, Some("   ")).expect("bundles");
        let m = floptle_vfs::read_to_string(out2.join("floptle-server.ron")).unwrap();
        assert!(!m.contains("label:"), "a blank label is no label:\n{m}");
        assert!(m.contains("exported_at:"));
    }

    /// The date formatter, against known instants — the epoch, a leap day, and
    /// the end of a century year that is not a leap year.
    #[test]
    fn rfc3339_is_right_on_the_dates_that_trip_a_calendar() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(4_102_444_799), "2099-12-31T23:59:59Z");
        assert_eq!(rfc3339_utc(1_788_995_007), "2026-09-09T23:03:27Z");
    }

    /// A project a server can host, pinned to an engine a box can fetch.
    ///
    /// Pinned explicitly rather than left to `distribution_version()`, because
    /// that is the workspace version — and the day it is bumped to a `-rc`
    /// for a beta tag, every server-export test would be refused for pinning
    /// a pre-release, which is the refusal working, not the bundle breaking.
    const SERVABLE_PROJECT: &str = "(entry_scene: Some(\"first\"), engine_version: Some(\"0.85.0\"))";

    /// **A bundle pinning an engine no box can fetch is refused, before
    /// anything is written.**
    ///
    /// The bundle carries no binary; the box downloads
    /// `floptle-server-<version>-linux-aarch64` for the version the manifest
    /// names, and that is published for stable releases from 0.85.0 only. So
    /// a bundle exported from a beta pins a file that exists nowhere, and the
    /// only answer the box could give was a 404 forty seconds after Deploy.
    /// The sentence names the artifact, so the developer
    /// can see for themselves that it is not there.
    #[test]
    fn a_bundle_pinning_an_engine_no_box_can_fetch_is_refused_before_anything_is_written() {
        for (pinned, why) in [("0.85.0-rc6", "a pre-release"), ("0.84.2", "before dedicated hosting")] {
            let proj = temp(&format!("srv-pin-{pinned}"));
            floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
            floptle_vfs::write(
                proj.join("project.ron"),
                format!("(entry_scene: Some(\"first\"), engine_version: Some({pinned:?}))"),
            )
            .unwrap();
            floptle_vfs::write(
                proj.join("scenes/first.ron"),
                "(nodes: [(name: \"Player\", net: Some((predicted: true)))])",
            )
            .unwrap();
            let out = temp(&format!("srv-pin-out-{pinned}"));
            let e = export_server(&proj, &out, "Arena", None, None).expect_err(why);
            assert!(e.contains(pinned), "{why}: names the version: {e}");
            assert!(
                e.contains(&format!("floptle-server-{pinned}-linux-aarch64")),
                "{why}: names the artifact that does not exist: {e}"
            );
            assert!(!e.contains("   "), "the message has a hole in it: {e:?}");
            assert!(
                !floptle_vfs::exists(out.join("floptle-server.ron")) && !floptle_vfs::exists(out.join("assets")),
                "{why}: a refused export must leave nothing bundle-shaped behind"
            );
        }
        // …and the stable version at the floor is what every other test here
        // exports with, so it is exercised by all of them.
        assert!(check_server_engine("0.85.0").is_ok());
        assert!(check_server_engine("0.86.1").is_ok());
    }

    /// **A file only the developer could read ships readable.**
    ///
    /// `std::fs::copy` carries the mode bits, so a `0600` scene — an
    /// accident of the developer's umask — reached a fleet box as a file the
    /// server's user could not open. The server did not fail; it ran without
    /// that file, and nothing said so (live on `us-east-1`).
    #[cfg(unix)]
    #[test]
    fn a_file_the_developer_alone_could_read_ships_readable() {
        use std::os::unix::fs::PermissionsExt;
        let proj = temp("srv-modes");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::create_dir_all(proj.join("scripts")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), SERVABLE_PROJECT).unwrap();
        floptle_vfs::write(
            proj.join("scenes/first.ron"),
            "(nodes: [(name: \"Player\", net: Some((predicted: true)))])",
        )
        .unwrap();
        floptle_vfs::write(proj.join("scripts/gun.lua"), "return 1").unwrap();
        floptle_vfs::write(proj.join("scripts/tool.sh"), "#!/bin/sh").unwrap();
        for (f, mode) in [("scenes/first.ron", 0o600), ("scripts/gun.lua", 0o600), ("scripts/tool.sh", 0o700)] {
            std::fs::set_permissions(proj.join(f), std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let out = temp("srv-modes-out");
        export_server(&proj, &out, "Arena", None, None).expect("bundles");
        let mode = |rel: &str| std::fs::metadata(out.join("assets").join(rel)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("scenes/first.ron"), 0o644, "a user that is not the developer can read the scene");
        assert_eq!(mode("scripts/gun.lua"), 0o644, "and the script");
        assert_eq!(mode("scripts/tool.sh"), 0o755, "an exec bit that was set is kept");
    }

    /// **Asking for an archive gets an archive**.
    ///
    /// A server bundle is uploaded, so a folder is never the finished article.
    /// Every developer therefore ran a `tar` line copied off the website — the
    /// step that assumes a shell, gets `-C` wrong, and is why both bundles that
    /// existed were hand-rolled. The direction was that shipping a game should not
    /// be a hassle; this is the whole of the remaining hassle.
    ///
    /// The staging directory must not survive: what was asked for is one file,
    /// and a second 26 MB copy of it sitting alongside is a surprise.
    #[test]
    fn a_server_bundle_can_be_written_as_the_archive_that_gets_uploaded() {
        let proj = temp("srv-tgz-proj");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), SERVABLE_PROJECT).unwrap();
        floptle_vfs::write(
            proj.join("scenes/first.ron"),
            "(nodes: [(name: \"Player\", net: Some((predicted: true)))])",
        )
        .unwrap();

        let out = temp("srv-tgz-out").join("forgery-server.tar.gz");
        let (msg, _) = export_server(&proj, &out, "Arena", None, None).expect("bundles");
        assert!(floptle_vfs::is_file(&out), "the archive itself, not a folder: {msg}");
        assert!(
            !floptle_vfs::exists(out.with_file_name(".forgery-server.tar.gz-staging")),
            "the staging directory was left behind beside the archive"
        );

        // …and it is a real tar.gz whose top level is what a fleet box expects:
        // the manifest and the project directory it names, with no wrapper.
        let back = temp("srv-tgz-back");
        floptle_dist::unpack(&out, &back).expect("a bundle the agent could unpack");
        assert!(
            floptle_vfs::is_file(back.join("floptle-server.ron")),
            "the manifest has to be at the TOP level, not inside a folder named after staging"
        );
        assert!(floptle_vfs::is_file(back.join("assets/scenes/first.ron")), "and the project");

        // A folder is still a folder — the old spelling keeps working.
        let dir_out = temp("srv-tgz-dir");
        export_server(&proj, &dir_out, "Arena", None, None).expect("bundles");
        assert!(floptle_vfs::is_file(dir_out.join("floptle-server.ron")));
    }

    /// A project with no entry scene is refused with a sentence, and the
    /// sentence is not full of holes.
    ///
    /// The run of spaces is worth asserting on: this message was written with a
    /// line continuation that got collapsed, so it reached the developer as
    /// "…nothing for a server to host —          pass the scene to serve".
    #[test]
    fn a_project_with_no_entry_scene_is_refused_readably() {
        let proj = temp("srv-no-entry");
        floptle_vfs::create_dir_all(&proj).unwrap();
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        let out = temp("srv-no-entry-out");
        let e = export_server(&proj, &out, "Arena", None, None).expect_err("nothing to host");
        assert!(e.contains("entry scene"), "{e}");
        assert!(!e.contains("   "), "the message has a hole in it: {e:?}");
        assert!(
            !floptle_vfs::exists(out.join("floptle-server.ron")),
            "a refused export must leave nothing bundle-shaped behind"
        );
    }

    /// **A server bundle keeps what a headless run reads and drops what it
    /// cannot.**
    ///
    /// The interesting assertions are the keeps. Dropping a `.png` is the easy
    /// half and the obvious list; the way this goes wrong is somebody widening
    /// the list until a server stops having the mesh its colliders are made of,
    /// the clips it steps, or the data file a script reads — none of which
    /// looks like a rendering asset and all of which a server needs.
    #[test]
    fn a_server_bundle_drops_only_what_a_headless_run_cannot_read() {
        // Dropped: nothing on a box can see, hear or render any of these.
        for gone in [
            "textures/skin.png", "ui/font.ttf", "audio/music/battle.ogg",
            "sky.hdr", "shaders/water.flsl", "cutscene.mp4",
        ] {
            assert!(!serves_file(Path::new(gone)), "{gone} should not be in a server bundle");
        }
        // Kept, and each for its own reason:
        for keep in [
            // a mesh collider is a mesh, and a skeleton lives in the .glb
            "models/Sae.glb",
            // scenes, prefabs, controllers, navmeshes — all `.ron`
            "scenes/mp.ron", "prefabs/Crate.prefab.ron", "animation_controllers/Sae.actl.ron",
            // the simulation itself
            "scripts/game/matchDirector.lua",
            // a script can read its own data through `assets.getContents`, and
            // this list does not get to guess which texty file that is
            "data/levels.json", "movelist.lua", "notes.txt",
        ] {
            assert!(serves_file(Path::new(keep)), "{keep} MUST be in a server bundle");
        }
        // …and `NEVER_SHIPS` still applies on top: an authoring input is no
        // more loadable on a server than it was in a game.
        assert!(!serves_file(Path::new("models/Sae.blend")));
    }

    /// The extension test is case-insensitive, because a `.PNG` off a Windows
    /// asset pack is the same 4 MB nobody on a server will look at.
    #[test]
    fn the_server_strip_does_not_care_about_case() {
        assert!(!serves_file(Path::new("art/Sky.PNG")));
        assert!(!serves_file(Path::new("audio/Theme.OGG")));
    }

    /// `server` is offered as a platform, and it is not one of the binary
    /// targets — nothing in `EXPORT_TARGETS` answers to it, because a bundle
    /// carries no binary at all.
    #[test]
    fn server_is_a_platform_but_not_a_binary_target() {
        assert!(
            EXPORT_TARGETS.iter().all(|t| t.template_key() != Some(SERVER_PLATFORM)),
            "a server bundle has no engine template to resolve"
        );
        assert_ne!(SERVER_PLATFORM, floptle_dist::WEB_PLATFORM);
        assert!(!floptle_dist::PLATFORMS.contains(&SERVER_PLATFORM));
    }

    /// A typed export folder resolves predictably: absolute stays put, relative
    /// lands next to the project (its parent) — never the process CWD, which
    /// depends on how the editor was launched.
    #[test]
    fn export_dir_resolves_against_the_project_parent() {
        let mut ed = Editor { project_root: PathBuf::from("/repo/assets"), ..Default::default() };
        assert_eq!(ed.resolve_export_dir("builds"), PathBuf::from("/repo/builds"));
        assert_eq!(ed.resolve_export_dir("/abs/dist"), PathBuf::from("/abs/dist"));
        ed.project_root = PathBuf::from("/");
        assert_eq!(ed.resolve_export_dir("b"), PathBuf::from("/b"));
    }

    /// **A build ships nothing it cannot open.** The model sources an import
    /// consumed, another engine's asset files, a project's own tooling — all
    /// of it is weight, and on the web it is a player's wait. The `.glb` that
    /// came out of the import ships; the `.fbx` that went in does not.
    #[test]
    fn authoring_inputs_do_not_ship_but_what_they_produced_does() {
        let proj = temp("strip-proj");
        floptle_vfs::create_dir_all(proj.join("models/pack")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        // What a build loads.
        floptle_vfs::write(proj.join("models/tree.glb"), vec![b'g'; 400]).unwrap();
        // What it does not: the import's input, a bought pack's leftovers, tooling.
        floptle_vfs::write(proj.join("models/tree.fbx"), vec![b'f'; 5000]).unwrap();
        floptle_vfs::write(proj.join("models/tree.obj"), vec![b'o'; 100]).unwrap();
        floptle_vfs::write(proj.join("models/tree.mtl"), vec![b'm'; 100]).unwrap();
        floptle_vfs::write(proj.join("models/pack/Rock.uasset"), vec![b'u'; 3000]).unwrap();
        floptle_vfs::write(proj.join("models/pack/scene.blend"), vec![b'b'; 900]).unwrap();
        floptle_vfs::write(proj.join("models/pack/build.py"), b"# tool").unwrap();
        // Extensions that look like tooling but are the engine's own, or a
        // game's data — these must survive.
        floptle_vfs::write(proj.join("models/chunk.meta"), b"terrain").unwrap();
        floptle_vfs::write(proj.join("models/notes.txt"), b"read by a script").unwrap();
        let out = temp("strip-out");

        let me = std::env::current_exe().unwrap();
        let (msg, _) = export_game_with(&proj, &out, "Strip", &me, &EXPORT_TARGETS[0]).expect("export");
        let ship = out.join("assets");
        assert!(floptle_vfs::is_file(ship.join("models/tree.glb")), "the imported model must ship");
        assert!(floptle_vfs::is_file(ship.join("models/chunk.meta")), ".meta is the terrain streamer's");
        assert!(floptle_vfs::is_file(ship.join("models/notes.txt")), "text may be a game's own data");
        for gone in ["models/tree.fbx", "models/tree.obj", "models/tree.mtl", "models/pack/Rock.uasset", "models/pack/scene.blend", "models/pack/build.py"] {
            assert!(!floptle_vfs::exists(ship.join(gone)), "{gone} must not ship");
        }
        // And it says so, with the weight — silence would read as a lost folder.
        assert!(msg.contains("left out 6 authoring file(s)"), "{msg}");
        assert!(msg.contains("0.0 MB") || msg.contains("MB the engine has no loader for"), "{msg}");
        for d in [proj, out] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A web export is a page, a bundle and the module — and the bundle holds
    /// the same staged project a native build ships as a folder, dot-entries
    /// skipped, manifest at its root, so the player in a tab boots the way the
    /// player on a desktop does.
    #[test]
    fn a_web_export_is_a_page_a_bundle_and_the_module() {
        let proj = temp("web-proj");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        floptle_vfs::write(proj.join("scenes/first.ron"), "(nodes: [])").unwrap();
        floptle_vfs::create_dir_all(proj.join(".floptle")).unwrap();
        floptle_vfs::write(proj.join(".floptle/cache.bin"), "x").unwrap();
        // A template, as tools/web/build.sh lays one out.
        let tpl = temp("web-tpl");
        floptle_vfs::create_dir_all(tpl.join("pkg")).unwrap();
        floptle_vfs::write(tpl.join("index.html"), "<title>{{TITLE}}</title><h1>{{TITLE}}</h1>").unwrap();
        floptle_vfs::write(tpl.join("pkg/floptle_web.js"), "// glue").unwrap();
        floptle_vfs::write(tpl.join(floptle_dist::WEB_TEMPLATE_MARKER), [0u8, 0x61, 0x73, 0x6d]).unwrap();
        let out = temp("web-out");

        let web = target("Web (browser)");
        let marker = tpl.join(floptle_dist::WEB_TEMPLATE_MARKER);
        let (msg, done) = web.stamp(&proj, &out, "Tom & Jerry's <Game>", &marker).expect("web export succeeds");
        assert_eq!(done, out.canonicalize().unwrap());
        assert!(msg.contains("2 asset file(s)"), "dot-entries must be skipped: {msg}");
        // The page carries the title, escaped, and nothing of the staging folder is left.
        let page = floptle_vfs::read_to_string(out.join("index.html")).unwrap();
        assert!(page.contains("Tom &amp; Jerry&#39;s &lt;Game&gt;"), "{page}");
        assert!(!page.contains("{{TITLE}}"));
        assert!(!floptle_vfs::exists(out.join(".staging")), "the staging folder is packed and gone");
        assert!(!floptle_vfs::exists(out.join("assets")), "a web build ships no loose project folder");
        assert!(floptle_vfs::is_file(out.join("pkg/floptle_web.js")));
        assert!(floptle_vfs::is_file(out.join(floptle_dist::WEB_TEMPLATE_MARKER)));
        assert!(floptle_vfs::is_file(out.join("README.txt")));
        // The bundle is the staged project: the manifest at its root, the
        // project under `assets/`, the editor's cache not in it.
        let bundle = floptle_vfs::Bundle::parse(floptle_vfs::read(out.join("game.flpk")).unwrap()).unwrap();
        let paths: Vec<&str> = bundle.paths().collect();
        assert_eq!(paths, vec!["assets/project.ron", "assets/scenes/first.ron", "floptle-game.ron"], "{paths:?}");
        let manifest: GameManifest =
            ron::from_str(std::str::from_utf8(&bundle.get("floptle-game.ron").unwrap()).unwrap()).unwrap();
        assert_eq!(manifest.title, "Tom & Jerry's <Game>");
        assert_eq!(manifest.project, "assets");
        assert_eq!(bundle.get("assets/scenes/first.ron").as_deref(), Some(&b"(nodes: [])"[..]));

        // A template with no module is refused by name, before anything is written.
        let broken = temp("web-tpl-broken");
        floptle_vfs::write(broken.join("index.html"), "x").unwrap();
        let out2 = temp("web-out2");
        let err = web.stamp(&proj, &out2, "x", &broken.join(floptle_dist::WEB_TEMPLATE_MARKER)).unwrap_err();
        assert!(err.contains("pkg/floptle_web.js") || err.contains("has no"), "{err}");
        assert!(!floptle_vfs::exists(out2.join("game.flpk")));
        for d in [proj, tpl, out, broken, out2] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// **A web export into the folder a native export used clears it out.**
    ///
    /// Everything a web build serves is inside `game.flpk`. A native export
    /// into the same folder — one "builds" folder, both targets, which is what
    /// people do — leaves a loose `assets/` tree and its manifest, and they
    /// were still sitting there after the web export wrote its page. Upload
    /// that folder and the previous game is browsable as raw files beside it.
    ///
    /// Only a previous export's leftovers, and only when its own manifest is
    /// present to identify them.
    #[test]
    fn a_web_export_clears_a_native_export_out_of_the_same_folder() {
        let proj = temp("web-over-proj");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        floptle_vfs::write(proj.join("scenes/first.ron"), "(nodes: [])").unwrap();
        let tpl = temp("web-over-tpl");
        floptle_vfs::create_dir_all(tpl.join("pkg")).unwrap();
        floptle_vfs::write(tpl.join("index.html"), "<title>{{TITLE}}</title>").unwrap();
        floptle_vfs::write(tpl.join("pkg/floptle_web.js"), "// glue").unwrap();
        floptle_vfs::write(tpl.join(floptle_dist::WEB_TEMPLATE_MARKER), [0u8, 0x61, 0x73, 0x6d]).unwrap();

        // A native export already lives here.
        let out = temp("web-over-out");
        floptle_vfs::create_dir_all(out.join("assets/scenes")).unwrap();
        floptle_vfs::write(out.join("assets/scenes/secret.ron"), "(nodes: [])").unwrap();
        floptle_vfs::write(out.join("floptle-game.ron"), "(title: \"Old\", project: \"assets\")").unwrap();

        let web = target("Web (browser)");
        web.stamp(&proj, &out, "New", &tpl.join(floptle_dist::WEB_TEMPLATE_MARKER)).unwrap();
        assert!(
            !floptle_vfs::exists(out.join("assets")),
            "the previous native export's asset tree is still being served"
        );
        assert!(
            !floptle_vfs::exists(out.join("floptle-game.ron")),
            "and so is its manifest, which a web build does not use"
        );
        assert!(floptle_vfs::is_file(out.join("game.flpk")), "the web build itself is there");

        // A folder holding an `assets/` that is not ours is left alone: no
        // manifest, no claim on it.
        let other = temp("web-over-other");
        floptle_vfs::create_dir_all(other.join("assets")).unwrap();
        floptle_vfs::write(other.join("assets/theirs.txt"), "mine").unwrap();
        web.stamp(&proj, &other, "New", &tpl.join(floptle_dist::WEB_TEMPLATE_MARKER)).unwrap();
        assert!(
            floptle_vfs::is_file(other.join("assets/theirs.txt")),
            "an export must not delete a folder it did not write"
        );

        for d in [proj, tpl, out, other] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// **A build samples each texture the way the project does.** How a
    /// texture is filtered and the grid a sheet is cut into live in
    /// `.floptle/textures.ron`, and a build left the whole of `.floptle/`
    /// behind: every texture in it drew pixelated while Play drew it smooth.
    /// That one file ships; the rest of the folder still does not.
    #[test]
    fn a_build_keeps_how_each_texture_is_sampled() {
        let proj = temp("texsettings");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        floptle_vfs::write(proj.join("scenes/first.ron"), "()").unwrap();
        floptle_vfs::create_dir_all(proj.join(".floptle")).unwrap();
        floptle_vfs::write(
            proj.join(".floptle/textures.ron"),
            "{ \"textures/bark.png\": (filter: SmoothMipmaps, wrap: Repeat, sheet_cols: 4, sheet_rows: 2) }",
        )
        .unwrap();
        floptle_vfs::write(proj.join(".floptle/cache.bin"), "x").unwrap();
        let out = temp("texsettings-out");
        let me = std::env::current_exe().unwrap();
        export_game_with(&proj, &out, "Bark", &me, &EXPORT_TARGETS[0]).expect("export succeeds");

        let mut player = crate::Editor { project_root: out.join("assets"), ..Default::default() };
        player.load_texture_settings();
        let got = player.texture_settings.get("textures/bark.png").copied();
        let cache_shipped = out.join("assets/.floptle/cache.bin").exists();
        for d in [&proj, &out] {
            let _ = std::fs::remove_dir_all(d);
        }
        let got = got.expect("the build has the texture's settings");
        assert!(matches!(got.filter, crate::assets::FilterMode::SmoothMipmaps), "the build samples it crisp");
        assert_eq!((got.sheet_cols, got.sheet_rows), (4, 2), "the sheet's grid ships too");
        assert!(!cache_shipped, "the rest of .floptle/ is still plumbing");
    }

    /// Export = binary + assets (dot-entries skipped) + a manifest that parses
    /// back and points at the copied project.
    #[test]
    fn export_stamps_a_runnable_build() {
        let proj = temp("proj");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        floptle_vfs::write(proj.join("scenes/first.ron"), "()").unwrap();
        floptle_vfs::create_dir_all(proj.join(".floptle")).unwrap();
        floptle_vfs::write(proj.join(".floptle/cache.bin"), "x").unwrap();
        floptle_vfs::write(proj.join(".luarc.json"), "{}").unwrap();
        let out = temp("out");

        let me = std::env::current_exe().unwrap();
        let (msg, done_dir) =
            export_game_with(&proj, &out, "My Cool Game!", &me, &EXPORT_TARGETS[0])
                .expect("export succeeds");
        assert!(msg.contains("2 asset file(s)"), "dot-entries must be skipped: {msg}");
        assert!(done_dir.is_dir(), "the success result carries the build folder");
        assert!(out.join("assets/project.ron").is_file());
        assert!(out.join("assets/scenes/first.ron").is_file());
        assert!(!out.join("assets/.floptle").exists(), "editor cache must not ship");
        let exe = format!("My_Cool_Game{}", std::env::consts::EXE_SUFFIX);
        assert!(out.join(&exe).is_file(), "missing {exe}");
        let manifest: GameManifest =
            ron::from_str(&floptle_vfs::read_to_string(out.join("floptle-game.ron")).unwrap())
                .expect("manifest parses");
        assert_eq!(manifest.title, "My Cool Game!");
        assert_eq!(manifest.project, "assets");

        // Exporting into the project is refused (it would copy itself).
        let inside = proj.join("build");
        assert!(export_game_with(&proj, &inside, "x", &me, &EXPORT_TARGETS[0]).is_err());

        // A macOS-target export ships the Gatekeeper readme, {exe} filled in.
        let out2 = temp("out-mac");
        export_game_with(&proj, &out2, "Sea Game", &me, target("macOS (Apple Silicon)"))
            .expect("mac export");
        let readme = floptle_vfs::read_to_string(out2.join("README.txt")).unwrap();
        assert!(readme.contains("./Sea_Game"), "README names the actual binary: {readme}");
        assert!(readme.contains("com.apple.quarantine"));

        for d in [&proj, &out, &out2] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A fake bundle directory: a plain player, and optionally the Steam
    /// player and Valve's library beside it, each file holding its own name
    /// so a test can tell which one shipped.
    fn fake_bundle(tag: &str, platform: &str, steam_player: bool, lib: bool) -> (PathBuf, PathBuf) {
        let dir = temp(tag);
        let plain = dir.join(floptle_dist::player_bin_name_for(platform));
        floptle_vfs::write(&plain, "plain player").unwrap();
        if steam_player {
            floptle_vfs::write(dir.join(steam_player_bin_name_for(platform)), "steam player").unwrap();
        }
        if lib {
            let name = steam_api_lib_for(platform).unwrap();
            floptle_vfs::write(dir.join(name), "valve library").unwrap();
        }
        (dir, plain)
    }

    /// A project with a Steam App ID ships the Steam player with Valve's
    /// library beside it, and carries the App ID in its manifest: the player
    /// has no other way to learn it, since `project.ron` is not shipped.
    #[test]
    fn a_steam_project_ships_the_steam_player_and_its_library() {
        let host = floptle_dist::platform_target();
        let proj = temp("proj-steam");
        floptle_vfs::write(proj.join("project.ron"), "(steam: Some((app_id: 480)))").unwrap();
        let (bundle, plain) = fake_bundle("bundle-steam", &host, true, true);
        let out = temp("out-steam");

        let (msg, _) = export_game_with(&proj, &out, "Steam Game", &plain, &EXPORT_TARGETS[0])
            .expect("export succeeds");
        let manifest: GameManifest =
            ron::from_str(&floptle_vfs::read_to_string(out.join("floptle-game.ron")).unwrap())
                .expect("manifest parses");
        assert_eq!(manifest.steam.map(|s| s.app_id), Some(480));
        let exe = format!("Steam_Game{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(floptle_vfs::read_to_string(out.join(&exe)).unwrap(), "steam player");
        let lib = steam_api_lib_for(&host).unwrap();
        assert_eq!(floptle_vfs::read_to_string(out.join(lib)).unwrap(), "valve library");
        assert!(msg.contains("with Steam"), "the result should say Steam shipped: {msg}");

        for d in [&proj, &out, &bundle] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Without the Steam player the export is refused by name, and refused
    /// before anything is written. Shipping the plain player instead would be
    /// a Steam game with no Steam in it and nothing saying so.
    #[test]
    fn a_steam_project_without_the_steam_player_is_refused_before_anything_is_written() {
        let host = floptle_dist::platform_target();
        let proj = temp("proj-steam-missing");
        floptle_vfs::write(proj.join("project.ron"), "(steam: Some((app_id: 480)))").unwrap();
        for (tag, steam_player, lib, names) in [
            ("no-player", false, true, "floptle-player-steam"),
            ("no-lib", true, false, steam_api_lib_for(&host).unwrap()),
        ] {
            let (bundle, plain) = fake_bundle(&format!("bundle-{tag}"), &host, steam_player, lib);
            let out = temp(&format!("out-{tag}")).join("build");
            let err = export_game_with(&proj, &out, "Steam Game", &plain, &EXPORT_TARGETS[0])
                .expect_err("a Steam project must not ship without the Steam player");
            assert!(err.contains(names), "the refusal should name {names}: {err}");
            assert!(!out.exists(), "a refused export left {} behind", out.display());
            let _ = std::fs::remove_dir_all(&bundle);
        }
        let _ = std::fs::remove_dir_all(&proj);
    }

    /// In a source checkout the library is where Cargo left it, under the
    /// target directory's build outputs, not beside the player.
    #[test]
    fn a_source_checkout_finds_the_steam_library_in_its_build_outputs() {
        let host = floptle_dist::platform_target();
        let proj = temp("proj-steam-checkout");
        floptle_vfs::write(proj.join("project.ron"), "(steam: Some((app_id: 480)))").unwrap();
        let (bundle, plain) = fake_bundle("bundle-checkout", &host, true, false);
        let lib = steam_api_lib_for(&host).unwrap();
        let built = bundle.join("build/steamworks-sys-0123abcd/out");
        floptle_vfs::create_dir_all(&built).unwrap();
        floptle_vfs::write(built.join(lib), "cargo's copy").unwrap();
        let out = temp("out-checkout");

        export_game_with(&proj, &out, "Steam Game", &plain, &EXPORT_TARGETS[0]).expect("export succeeds");
        assert_eq!(floptle_vfs::read_to_string(out.join(lib)).unwrap(), "cargo's copy");

        for d in [&proj, &out, &bundle] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A game that is not on Steam ships the plain player and no Valve
    /// library, even when both sit right beside it.
    #[test]
    fn a_project_without_steam_ships_the_plain_player_and_no_valve_library() {
        let host = floptle_dist::platform_target();
        let proj = temp("proj-no-steam");
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        let (bundle, plain) = fake_bundle("bundle-no-steam", &host, true, true);
        let out = temp("out-no-steam");

        let (msg, _) = export_game_with(&proj, &out, "Plain", &plain, &EXPORT_TARGETS[0]).expect("export succeeds");
        let exe = format!("Plain{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(floptle_vfs::read_to_string(out.join(&exe)).unwrap(), "plain player");
        let lib = steam_api_lib_for(&host).unwrap();
        assert!(!out.join(lib).exists(), "a game not on Steam shipped Valve's library");
        assert!(!msg.contains("Steam"), "{msg}");

        for d in [&proj, &out, &bundle] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// The library is picked by the export's target, not the machine it runs
    /// on: a Windows build from Linux ships `steam_api64.dll`.
    #[test]
    fn a_windows_steam_export_ships_the_windows_library() {
        let proj = temp("proj-steam-win");
        floptle_vfs::write(proj.join("project.ron"), "(steam: Some((app_id: 480)))").unwrap();
        let (bundle, plain) = fake_bundle("bundle-win", "windows-x86_64", true, true);
        let out = temp("out-steam-win");

        export_game_with(&proj, &out, "Steam Game", &plain, target("Windows (x86_64)")).expect("export succeeds");
        assert_eq!(floptle_vfs::read_to_string(out.join("Steam_Game.exe")).unwrap(), "steam player");
        assert!(out.join("steam_api64.dll").is_file());

        for d in [&proj, &out, &bundle] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// The trap behind "the build opens the editor": a project rooted at
    /// `assets/` exported with the default title on a suffix-less target named
    /// the exe `assets` — colliding with the shipped assets folder. The exe must
    /// dodge the reserved name, and the binary must ship last so a failed export
    /// never leaves anything runnable.
    #[test]
    fn export_never_collides_the_exe_with_the_assets_folder() {
        let proj = temp("proj-collide");
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        let out = temp("out-collide");
        floptle_vfs::write(out.join("assets"), "old broken binary").unwrap();

        let me = std::env::current_exe().unwrap();
        let bare = ExportTarget {
            label: "test",
            kind: ExportKind::SelfBinary,
            exe_suffix: "", // suffix-less target = the collision case
            readme: None,
        };
        export_game_with(&proj, &out, "assets", &me, &bare).expect("collision export succeeds");
        assert!(out.join("assets").is_dir(), "assets must be the project folder, not the exe");
        assert!(out.join("game").is_file(), "the exe dodges the reserved name");
        assert!(out.join("floptle-game.ron").is_file(), "the build is a GAME (manifest present)");

        let out2 = temp("out-nobin");
        let err = export_game_with(&proj, &out2, "Cool", &me.join("nope"), &bare)
            .expect_err("bogus binary must fail");
        assert!(err.contains("copy binary"), "fails at the binary step: {err}");
        assert!(!out2.join("Cool").exists(), "no runnable exe after a failed export");

        for d in [&proj, &out, &out2] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Every platform the release pipeline publishes is offerable, and each
    /// carries the suffix of the target rather than of the host.
    #[test]
    fn every_published_platform_is_an_export_target() {
        for p in floptle_dist::PLATFORMS {
            let t = EXPORT_TARGETS
                .iter()
                .find(|t| matches!(t.kind, ExportKind::Template { platform, .. } if platform == *p))
                .unwrap_or_else(|| panic!("no export target for {p}"));
            assert_eq!(t.exe_suffix, floptle_dist::exe_suffix_for(p), "{p} suffix");
        }
        // macOS has no cross fallback on purpose: it cannot be cross-compiled,
        // which is precisely why templates exist.
        for t in EXPORT_TARGETS {
            if let ExportKind::Template { platform, cross } = t.kind
                && platform.starts_with("macos")
            {
                assert!(cross.is_none(), "{platform} must not claim a cross triple");
            }
        }
    }

    /// A package's editor tools stay out of a build: a package that is only a
    /// tool is left out whole, and one that also gives the game scripts ships
    /// those without its editor Lua — whose request bodies the reference scan
    /// used to report as paths outside the project.
    #[test]
    fn a_build_carries_no_package_editor_tools() {
        let proj = temp("proj-edtools");
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        let mut reg = floptle_package::Registry::default();
        for (id, game) in [("com.example.tool", false), ("com.example.both", true)] {
            let root = proj.join("packages").join(id);
            floptle_vfs::create_dir_all(root.join("editor")).unwrap();
            floptle_vfs::write(
                root.join("package.ron"),
                format!(r#"( id: "{id}", name: "{id}", version: "1.0.0" )"#),
            )
            .unwrap();
            floptle_vfs::write(root.join("editor/main.lua"), "http.post(\"/chat body.engine\")\n").unwrap();
            if game {
                floptle_vfs::create_dir_all(root.join("scripts")).unwrap();
                floptle_vfs::write(root.join("scripts/helper.lua"), "").unwrap();
            }
            reg.upsert(floptle_package::Entry {
                id: id.into(),
                version: "1.0.0".parse().unwrap(),
                source: floptle_package::Source::Authored,
                enabled: true,
            });
        }
        reg.save(&proj).unwrap();
        let out = temp("out-edtools");

        let me = std::env::current_exe().unwrap();
        let (msg, _) = export_game_with(&proj, &out, "G", &me, &EXPORT_TARGETS[0]).expect("export");
        let shipped = out.join("assets/packages");
        assert!(!shipped.join("com.example.tool").exists(), "a tool-only package ships: {msg}");
        assert!(shipped.join("com.example.both/scripts/helper.lua").is_file(), "the game's half must ship");
        assert!(!shipped.join("com.example.both/editor").exists(), "the editor half must not");
        let reg = floptle_package::Registry::load(&out.join("assets")).unwrap();
        assert!(reg.find("com.example.tool").is_none(), "the build's packages.ron still lists it");
        assert!(reg.find("com.example.both").is_some());
        assert!(msg.contains("only extend the editor: com.example.tool"), "{msg}");
        assert!(!msg.contains("OUTSIDE the project"), "{msg}");

        for d in [&proj, &out] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Every export names itself, freshly, so a hosting build can be told
    /// apart from every other build of the same game on the same key.
    #[test]
    fn every_export_is_given_its_own_build_name() {
        let proj = temp("proj-build");
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        let me = std::env::current_exe().unwrap();
        let read = |out: &std::path::Path| -> GameManifest {
            ron::from_str(&floptle_vfs::read_to_string(out.join("floptle-game.ron")).unwrap()).unwrap()
        };
        let (a, b) = (temp("out-build-a"), temp("out-build-b"));
        export_game_with(&proj, &a, "G", &me, &EXPORT_TARGETS[0]).expect("export");
        export_game_with(&proj, &b, "G", &me, &EXPORT_TARGETS[0]).expect("export");
        let (ba, bb) = (read(&a).build.expect("a build name"), read(&b).build.expect("a build name"));
        assert_ne!(ba, bb, "two exports share a build name");
        let parts: Vec<&str> = ba.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 6], "{ba}");
        for d in [&proj, &a, &b] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// The engine writes `save/` and `replays/` into a project at runtime.
    /// Shipping the developer's copies hands every player a pre-populated save —
    /// in the field this made a build boot straight into a match instead of its
    /// menu. Only at the root: a nested `save/` folder is content.
    #[test]
    fn runtime_state_does_not_ship_but_nested_folders_do() {
        let proj = temp("proj-runtime");
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        floptle_vfs::create_dir_all(proj.join("save")).unwrap();
        floptle_vfs::write(proj.join("save/main.ron"), "{}").unwrap();
        floptle_vfs::create_dir_all(proj.join("replays")).unwrap();
        floptle_vfs::write(proj.join("replays/r1.log"), "x").unwrap();
        floptle_vfs::create_dir_all(proj.join("scenes/save")).unwrap();
        floptle_vfs::write(proj.join("scenes/save/level.ron"), "()").unwrap();
        let out = temp("out-runtime");

        let me = std::env::current_exe().unwrap();
        export_game_with(&proj, &out, "G", &me, &EXPORT_TARGETS[0]).expect("export");
        assert!(!out.join("assets/save").exists(), "the developer's saves must not ship");
        assert!(!out.join("assets/replays").exists(), "recorded replays must not ship");
        assert!(out.join("assets/scenes/save/level.ron").is_file(), "nested `save` is content");

        for d in [&proj, &out] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn an_ignore_pattern_matches_names_anywhere_and_paths_from_the_root() {
        let ig = ExportIgnore::parse("# dev files\ntools/\n*.wav\ndocs/**/*.md\n/AGENTS.md\nscratch?.txt\n");
        assert!(ig.ignores("tools", true), "a folder pattern takes the folder");
        assert!(!ig.ignores("tools", false), "…but not a file of that name");
        assert!(ig.ignores("scripts/tools", true), "a bare folder name matches at any depth, as in .gitignore");
        let anchored = ExportIgnore::parse("/tools/\n");
        assert!(anchored.ignores("tools", true) && !anchored.ignores("scripts/tools", true), "a leading / anchors it");
        assert!(ig.ignores("audio/music/theme.wav", false), "a bare name matches at any depth");
        assert!(!ig.ignores("audio/music/theme.mp3", false));
        assert!(ig.ignores("docs/a/b/notes.md", false) && ig.ignores("docs/notes.md", false), "** is any depth, zero included");
        assert!(!ig.ignores("scenes/notes.md", false));
        assert!(ig.ignores("AGENTS.md", false) && !ig.ignores("scripts/AGENTS.md", false));
        assert!(ig.ignores("scratch1.txt", false) && !ig.ignores("scratch12.txt", false));
        assert!(!ExportIgnore::parse("").ignores("anything", false));
    }

    /// **What a jam build shipped that it should not have.** A
    /// `.floptleignore` leaves out what the developer names; the report lists
    /// the heaviest media nothing names; and neither a path a script assembles
    /// with `..` nor a switched-off linked package is reported as a reference
    /// outside the project.
    #[test]
    fn an_export_leaves_out_what_the_project_ignores_and_names_what_nothing_uses() {
        let proj = temp("proj-ignore");
        let pkg = temp("linked-pkg");
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        floptle_vfs::write(proj.join(IGNORE_FILE), "tools/\n*.wav\n").unwrap();
        for (p, bytes) in [
            ("tools/make.sh", 10usize),
            ("audio/theme.wav", 3 << 20),
            ("audio/theme.mp3", 2 << 20),
            ("audio/unused.mp3", 2 << 20),
            ("textures/big.png", 1 << 21),
        ] {
            let at = proj.join(p);
            floptle_vfs::create_dir_all(at.parent().unwrap()).unwrap();
            floptle_vfs::write(&at, vec![0u8; bytes]).unwrap();
        }
        floptle_vfs::create_dir_all(proj.join("scripts")).unwrap();
        floptle_vfs::write(
            proj.join("scripts/music.lua"),
            "audio.play(\"audio/theme.mp3\")\nlocal t = \"textures/big.png\"\n\
             local p = \"replays/best/\" .. mode .. \"/run.json\"\n",
        )
        .unwrap();
        floptle_vfs::write(
            proj.join("packages.ron"),
            format!(
                "(packages: [(id: \"some.tool\", version: \"1.0.0\", source: Linked(\"{}\"), enabled: false)])",
                pkg.display()
            ),
        )
        .unwrap();
        let out = temp("out-ignore");
        let me = std::env::current_exe().unwrap();
        let (msg, _) = export_game_with(&proj, &out, "G", &me, &EXPORT_TARGETS[0]).expect("export");

        assert!(!out.join("assets/tools").exists(), "an ignored folder does not ship");
        assert!(!out.join("assets/audio/theme.wav").exists(), "an ignored pattern does not ship");
        assert!(out.join("assets/audio/theme.mp3").is_file());
        assert!(!out.join("assets").join(IGNORE_FILE).exists(), "the ignore file is the developer's");
        assert!(msg.contains("named in .floptleignore"), "the report says what it left out: {msg}");

        let (_, unnamed) = msg.split_once("no script, scene or data file names").expect("the unnamed list");
        assert!(unnamed.contains("audio/unused.mp3"), "{msg}");
        assert!(!unnamed.contains("theme.mp3") && !unnamed.contains("big.png"), "named files are used: {msg}");

        assert!(!msg.contains("OUTSIDE the project"), "no false foreign refs: {msg}");
        let reg = floptle_vfs::read_to_string(out.join("assets/packages.ron")).unwrap_or_default();
        assert!(!reg.contains(&pkg.display().to_string()), "the build names no folder on this disk: {reg}");

        for d in [&proj, &out, &pkg] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// An absolute asset path resolves as-is with no rescue, so a build carrying
    /// one is broken on every machine but the one that exported it — silently,
    /// because a missing model simply doesn't appear. Paths into the project are
    /// rewritten; paths outside it can't be (the file isn't in the build) and are
    /// reported instead.
    #[test]
    fn absolute_asset_paths_are_made_relative_and_foreign_ones_are_reported() {
        let proj = temp("proj-abs");
        floptle_vfs::create_dir_all(proj.join("models")).unwrap();
        floptle_vfs::write(proj.join("models/hero.glb"), "glb").unwrap();
        floptle_vfs::write(proj.join("project.ron"), "()").unwrap();
        let root = proj.canonicalize().unwrap();
        floptle_vfs::write(
            proj.join("hero.anim.ron"),
            format!("(source: \"{}/models/hero.glb\", clip: \"idle\")", root.display()),
        )
        .unwrap();
        floptle_vfs::write(
            proj.join("stage.ron"),
            "(mesh: \"/elsewhere/on/disk/tree.glb\", url: \"https://example.com/x\", \
             endpoint: \"/api/login\", version: \"/api/v1.2/session\", \
             field: \"/chat body.engine\")",
        )
        .unwrap();
        // A ref written where the project used to live (a copy on another disk,
        // a Windows machine): outside this root, but its tail is in the build.
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(
            proj.join("scenes/hall.ron"),
            "(a: \"/old/disk/proj-abs/models/hero.glb\", b: \"C:\\\\Users\\\\ty\\\\proj-abs\\\\models\\\\hero.glb\")",
        )
        .unwrap();
        let out = temp("out-abs");

        let me = std::env::current_exe().unwrap();
        let (msg, _) = export_game_with(&proj, &out, "G", &me, &EXPORT_TARGETS[0]).expect("export");

        let anim = floptle_vfs::read_to_string(out.join("assets/hero.anim.ron")).unwrap();
        assert!(anim.contains("\"models/hero.glb\""), "rewritten to project-relative: {anim}");
        assert!(!anim.contains(&root.display().to_string()), "no absolute path survives: {anim}");
        assert!(msg.contains("portable"), "the report mentions the rewrite: {msg}");

        assert!(msg.contains("OUTSIDE the project"), "foreign refs are reported: {msg}");
        assert!(msg.contains("/elsewhere/on/disk/tree.glb (in stage.ron)"), "and named, with where: {msg}");
        // A JSON field path in a request body ends in a word, not a file type.
        assert!(!msg.contains("body.engine"), "a field path is not an asset path: {msg}");
        let hall = floptle_vfs::read_to_string(out.join("assets/scenes/hall.ron")).unwrap();
        assert_eq!(
            hall, "(a: \"models/hero.glb\", b: \"models/hero.glb\")",
            "a stranded-root ref is redirected to the build's copy, Windows spelling included"
        );
        assert!(msg.contains("redirected 2 reference(s)"), "and the report says so: {msg}");
        let (_, outside) = msg.split_once("OUTSIDE the project").expect("the foreign list");
        assert!(!outside.contains("proj-abs"), "a redirected ref is not ALSO foreign: {msg}");
        assert!(!msg.contains("https://example.com"), "a URL is not an asset path: {msg}");
        // An HTTP endpoint path looks like an absolute Unix path and is not one:
        // nothing on this machine is at `/api/login`, and it names no file.
        // A real game's `web_login.lua` was reported as four foreign refs on
        // every export because of exactly this.
        assert!(!msg.contains("/api/login"), "an endpoint path is not an asset path: {msg}");
        assert!(!msg.contains("/api/v1.2/session"), "nor is one with a dot mid-path: {msg}");

        for d in [&proj, &out] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// `entry_scene` and `scene.load` used to disagree — a path vs a bare name —
    /// so `"menu"` silently fell back to `scenes/first.ron` and shipped the wrong
    /// scene. Both spellings must resolve, and an unresolvable one must fail the
    /// export rather than ship a build that boots somewhere else.
    #[test]
    fn an_entry_scene_resolves_as_a_path_or_a_bare_name_and_fails_loudly_otherwise() {
        let proj = temp("proj-entry");
        floptle_vfs::create_dir_all(proj.join("scenes")).unwrap();
        floptle_vfs::write(proj.join("scenes/menu.ron"), "()").unwrap();
        floptle_vfs::write(proj.join("scenes/first.ron"), "()").unwrap();

        let by_path = resolve_entry_scene(&proj, "scenes/menu.ron").expect("path form");
        let by_name = resolve_entry_scene(&proj, "menu").expect("bare-name form, like scene.load");
        assert_eq!(by_path, by_name, "both spellings name the SAME scene");
        assert!(by_name.ends_with("menu.ron"), "and it is the menu, not the fallback");
        assert!(resolve_entry_scene(&proj, "nope").is_none());
        assert!(resolve_entry_scene(&proj, "  ").is_none());

        // Written through the real serializer: `load_project` falls back to
        // defaults on any parse error, so a hand-rolled fixture would silently
        // test nothing at all.
        let write_entry = |entry: &str| {
            let cfg = floptle_scene::ProjectConfigDoc {
                entry_scene: Some(entry.to_string()),
                ..Default::default()
            };
            floptle_scene::save_project(&cfg, &proj.join("project.ron")).unwrap();
            let back = floptle_scene::load_project(&proj.join("project.ron"));
            assert_eq!(back.entry_scene.as_deref(), Some(entry), "fixture must round-trip");
        };

        let me = std::env::current_exe().unwrap();
        let out = temp("out-entry");
        write_entry("menu");
        export_game_with(&proj, &out, "G", &me, &EXPORT_TARGETS[0]).expect("bare name exports");

        write_entry("ghost");
        let err = export_game_with(&proj, &out, "G", &me, &EXPORT_TARGETS[0])
            .expect_err("a missing entry scene must fail the export");
        assert!(err.contains("entry scene"), "{err}");

        for d in [&proj, &out] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// **A bundle with no player cannot stamp a build, and says so.**
    ///
    /// The failure this guards is not a crash: before the editor and the player
    /// were split, an export copied the editor and every shipped game carried an
    /// authoring application it could never open. A bundle published before the
    /// split still contains exactly that binary, and the tempting thing for the
    /// resolver to do is take it. Refusing by name is the whole point.
    #[test]
    fn a_bundle_without_a_player_is_refused_by_name() {
        use sha2::{Digest, Sha256};
        let data = temp("tpl-no-player");
        let archive = data.join("floptle-9.9.9-linux-x86_64.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(
                std::fs::File::create(&archive).unwrap(),
                flate2::Compression::default(),
            );
            let mut tar = tar::Builder::new(gz);
            // The editor only — a pre-split bundle.
            let payload = b"#!/bin/sh\necho editor\n";
            let mut h = tar::Header::new_gnu();
            h.set_size(payload.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            tar.append_data(&mut h, "floptle", &payload[..]).unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        let sha: String = {
            let mut h = Sha256::new();
            h.update(floptle_vfs::read(&archive).unwrap());
            h.finalize().iter().map(|b| format!("{b:02x}")).collect()
        };
        let manifest = data.join("releases.json");
        floptle_vfs::write(
            &manifest,
            format!(
                r#"{{ "versions": [ {{ "version": "9.9.9", "channel": "stable", "artifacts": {{
                     "linux-x86_64": {{ "url": "{}", "sha256": "{sha}", "size": 0 }} }} }} ] }}"#,
                archive.display()
            ),
        )
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        resolve_template("9.9.9", "linux-x86_64", manifest.to_str().unwrap(), &data, &tx);
        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            !events.iter().any(|e| matches!(e, TemplateProgress::Ready(_))),
            "a bundle with no player must not resolve — it would ship the editor"
        );
        let why = events
            .iter()
            .find_map(|e| match e {
                TemplateProgress::Failed(m) => Some(m.clone()),
                _ => None,
            })
            .expect("it fails rather than going quiet");
        assert!(
            why.contains("floptle-player"),
            "the failure has to name what is missing, got: {why}"
        );
    }

    /// A cached template is used as-is and never re-downloaded — the whole point
    /// of paying for the fetch once. With no cache and an unreachable manifest,
    /// the failure names the version rather than dying obscurely.
    #[test]
    fn a_cached_template_is_used_without_touching_the_network() {
        let data = temp("tpl-data");
        // The player is what "cached" means for an export: it is the binary a
        // build ships, so its presence is what lets the fetch be skipped.
        let bin = floptle_dist::template_player_binary(&data, "9.9.9", "windows-x86_64");
        floptle_vfs::create_dir_all(bin.parent().unwrap()).unwrap();
        floptle_vfs::write(&bin, "engine").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        // A manifest URL that would fail loudly if it were ever consulted.
        resolve_template("9.9.9", "windows-x86_64", "/nonexistent/releases.json", &data, &tx);
        match rx.try_recv() {
            Ok(TemplateProgress::Ready(p)) => assert_eq!(p, bin),
            _ => panic!("a cached template must resolve immediately"),
        }

        let (tx, rx) = std::sync::mpsc::channel();
        resolve_template("0.0.1", "linux-x86_64", "/nonexistent/releases.json", &data, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(TemplateProgress::Failed(e)) if e.contains("manifest")),
            "an unreadable manifest is a clear failure"
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    /// An engine version with no published bundle is `Unpublished`, not `Failed` —
    /// that distinction is what lets a source checkout fall back to building one,
    /// which is the only way to export during engine development.
    #[test]
    fn an_unpublished_version_is_distinguishable_from_a_failure() {
        let data = temp("tpl-unpub");
        let manifest = data.join("releases.json");
        floptle_vfs::write(
            &manifest,
            r#"{ "versions": [ { "version": "1.0.0", "channel": "stable",
                 "artifacts": { "linux-x86_64": { "url": "u", "sha256": "a", "size": 1 } } } ] }"#,
        )
        .unwrap();
        let url = manifest.to_str().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        resolve_template("0.11.0", "linux-x86_64", url, &data, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(TemplateProgress::Unpublished(e)) if e.contains("0.11.0")),
            "an absent VERSION is unpublished"
        );

        let (tx, rx) = std::sync::mpsc::channel();
        resolve_template("1.0.0", "macos-aarch64", url, &data, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(TemplateProgress::Unpublished(e)) if e.contains("macos")),
            "a published version missing THIS platform is also unpublished"
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    /// The full template path with no network: a local-file artifact is
    /// downloaded (copied), checksum-verified, unpacked, and cached — and the
    /// second call serves the cache.
    #[test]
    fn a_template_is_fetched_verified_unpacked_and_then_cached() {
        use sha2::{Digest, Sha256};
        let data = temp("tpl-e2e");
        let archive = data.join("floptle-1.2.3-linux-x86_64.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(
                std::fs::File::create(&archive).unwrap(),
                flate2::Compression::default(),
            );
            let mut tar = tar::Builder::new(gz);
            // A real bundle carries both: the editor the Hub runs, and the
            // player an export ships.
            for name in ["floptle", "floptle-player"] {
                let payload = b"#!/bin/sh\necho engine\n";
                let mut h = tar::Header::new_gnu();
                h.set_size(payload.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                tar.append_data(&mut h, name, &payload[..]).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }
        let sha: String = {
            let mut h = Sha256::new();
            h.update(floptle_vfs::read(&archive).unwrap());
            h.finalize().iter().map(|b| format!("{b:02x}")).collect()
        };
        let manifest = data.join("releases.json");
        floptle_vfs::write(
            &manifest,
            format!(
                r#"{{ "versions": [ {{ "version": "1.2.3", "channel": "stable", "artifacts": {{
                     "linux-x86_64": {{ "url": "{}", "sha256": "{sha}", "size": 0 }} }} }} ] }}"#,
                archive.display()
            ),
        )
        .unwrap();
        let url = manifest.to_str().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        resolve_template("1.2.3", "linux-x86_64", url, &data, &tx);
        let events: Vec<_> = rx.try_iter().collect();
        let bin = events
            .iter()
            .find_map(|e| match e {
                TemplateProgress::Ready(p) => Some(p.clone()),
                _ => None,
            })
            .expect("template resolves");
        assert_eq!(
            bin,
            floptle_dist::template_player_binary(&data, "1.2.3", "linux-x86_64"),
            "a template resolves to the PLAYER — that is the binary a build ships"
        );
        assert!(bin.is_file(), "the player binary is cached on disk");
        assert!(
            events.iter().any(|e| matches!(e, TemplateProgress::Verifying)),
            "the checksum is verified, not assumed"
        );

        // A corrupt manifest entry for the same archive must be rejected.
        floptle_vfs::write(
            &manifest,
            format!(
                r#"{{ "versions": [ {{ "version": "9.0.0", "channel": "stable", "artifacts": {{
                     "linux-x86_64": {{ "url": "{}", "sha256": "dead", "size": 0 }} }} }} ] }}"#,
                archive.display()
            ),
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        resolve_template("9.0.0", "linux-x86_64", url, &data, &tx);
        assert!(
            rx.try_iter().any(|e| matches!(e, TemplateProgress::Failed(m) if m.contains("checksum"))),
            "a bad checksum must not produce a template"
        );
        assert!(
            !floptle_dist::template_binary(&data, "9.0.0", "linux-x86_64").exists(),
            "and nothing is left cached"
        );
        let _ = std::fs::remove_dir_all(&data);
    }
}
