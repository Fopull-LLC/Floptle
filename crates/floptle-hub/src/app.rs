//! The eframe application: a top tab bar over Projects / Installs / Settings, plus the
//! background jobs (manifest fetch + install) whose channels are polled each frame.

use crate::auth::{self, Provider, RefreshError, TokenStore};
use crate::config::{HubConfig, Paths};
use crate::registry::{self, Install, Project};
use crate::releases::{GithubReleases, LocalBuilds, Manifest, VersionSource};
use crate::{install, launch};
use eframe::egui;
use floptle_theme::look;
use floptle_theme::signal;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;

/// Fopull LLC identity + the open-source links surfaced in the About tab.
const COMPANY: &str = "Fopull LLC";
const WEBSITE_URL: &str = "https://fopull.com/";
const REPO_URL: &str = "https://github.com/Fopull-LLC/Floptle";
const RELEASES_URL: &str = "https://github.com/Fopull-LLC/Floptle-releases/releases";
const DOCS_URL: &str = "https://github.com/Fopull-LLC/Floptle/tree/main/docs";
const ISSUES_URL: &str = "https://github.com/Fopull-LLC/Floptle/issues";
/// What Floptle is for, as fopull.com/floptle puts it, word for word.
const MULTIPLAYER_LINE: &str = "Online multiplayer for indie games, without running servers or port forwarding.";
const MULTIPLAYER_GUIDE_URL: &str = "https://fopull.com/floptle/docs/multiplayer";

/// A fopull.com link from the Hub, tagged with where in it it was opened
/// (`floptle_brand::site_link`), so the site can count what each one brings.
fn site(medium: &str, url: &str) -> String {
    floptle_brand::site_link(url, "floptle-hub", medium)
}

/// How many days apart the support line may show at most, after an engine
/// installs: once a month, never more.
const SUPPORT_NOTE_DAYS: u64 = 30;

/// Whether the support line is due on day `today` (days since the epoch),
/// last shown on `last`.
fn support_note_due(last: Option<u64>, today: u64) -> bool {
    last.is_none_or(|d| today >= d + SUPPORT_NOTE_DAYS)
}

/// UI glyphs — every one is verified present in egui's bundled fonts (Ubuntu / NotoEmoji /
/// emoji-icon-font), so none render as a missing-glyph box. Anything added here must be
/// checked against that font union first: some obvious choices are not in the set and show
/// as tofu — fullwidth plus (U+FF0B), the light check (U+2713), the multiplication-x
/// (U+2715), and any emoji carrying a U+FE0F variation selector. Prefer U+2795 / U+2714 /
/// U+2716 instead.
///
/// `every_icon_is_drawable` asserts that against the real font stack, so this is a
/// checked claim rather than a warning to be careful — a warning lets a glyph ship
/// as a box.
mod ico {
    pub const NEW: &str = "➕";
    pub const OPEN: &str = "▶";
    pub const UPGRADE: &str = "⬆";
    pub const REMOVE: &str = "🗑";
    pub const REVEAL: &str = "🗁";
    pub const REFRESH: &str = "↻";
    pub const INSTALL: &str = "⬇";
    pub const OK: &str = "✔";
    pub const WARN: &str = "⚠";
    pub const CLOSE: &str = "✖";
    pub const STAR: &str = "⭐";
    pub const PROJECTS: &str = "📁";
    pub const INSTALLS: &str = "📦";
    pub const GLOBE: &str = "🌐";
    pub const BUG: &str = "🐛";
    pub const BOOK: &str = "📖";
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Projects,
    News,
    Installs,
    Settings,
    About,
}

/// Force `project.ron`'s `engine_version` to `version`. The HUB is the authority on which
/// engine it installed/selected, so it corrects whatever the editor subprocess stamped —
/// this keeps create/upgrade correct even against an older editor binary that ignores
/// `--engine-version` and writes its own compiled-in version (the exact reason a bundle
/// installed as "0.1.0" could otherwise pin projects to "0.0.0"). Best-effort and
/// idempotent: uses the same `save_project` the editor does, so the file stays byte-for-byte
/// what the editor would have written; a missing/unparseable config is left untouched.
fn pin_engine_version(project_dir: &std::path::Path, version: &str) {
    let cfg_path = project_dir.join("project.ron");
    if let Ok(Some(mut cfg)) = floptle_scene::try_load_project(&cfg_path)
        && cfg.engine_version.as_deref() != Some(version)
    {
        cfg.engine_version = Some(version.to_string());
        let _ = floptle_scene::save_project(&cfg, &cfg_path);
    }
}

enum ManifestState {
    Idle,
    Loading(Receiver<Result<Manifest, String>>),
    Loaded(Manifest),
    Error(String),
}

struct InstallJob {
    version: String,
    rx: Receiver<install::Progress>,
    line: String,
    frac: f32,
}

/// The files a migration says it rewrote: its `rewrote <path> (…)` lines.
fn rewritten_files(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|l| l.trim().strip_prefix("rewrote "))
        .map(|rest| rest.split(" (").next().unwrap_or(rest).to_string())
        .collect()
}

/// What an upgrade tells the user: which of their files it rewrote, so they
/// can review or revert them, or that it rewrote none.
fn upgrade_summary(rewrote: &[String]) -> String {
    const SHOWN: usize = 4;
    match rewrote.len() {
        0 => "project upgraded; no files rewritten".into(),
        n => {
            let mut names = rewrote.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
            if n > SHOWN {
                names.push_str(&format!(" and {} more", n - SHOWN));
            }
            format!("project upgraded; rewrote {n} file{}: {names}", if n == 1 { "" } else { "s" })
        }
    }
}

/// A create/upgrade running off the UI thread (it shells out to the editor's headless
/// --new / --migrate, which can be slow on a big project — so it must not block repaint).
enum ProcOutcome {
    Created(Project),
    /// The upgraded project's path — not its index, which an open during the
    /// upgrade moves — and the files the migration rewrote.
    Upgraded(PathBuf, Vec<String>),
    Failed(String),
}
struct ProcJob {
    rx: Receiver<ProcOutcome>,
    label: String,
}

/// Whether the running auth worker is an interactive sign-in (shows a device-code prompt +
/// Cancel + a toast) or a silent background token refresh (invisible unless it hard-fails).
#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthKind {
    SignIn,
    Refresh,
}

/// An account sign-in / token-refresh running off the UI thread — the device flow polls the
/// provider for up to several minutes, so it must never block repaint. (Sign-out is fire-and-
/// forget and is not tracked here, so it can't wedge the Account panel.)
enum AuthEvent {
    /// The provider issued a device code — show it and open the approval page.
    Prompt { user_code: String, approve_url: String },
    /// Signed in (or a refresh completed) — the worker already persisted it; just display it.
    Signed(Box<auth::Session>),
    /// A refresh hit `invalid_grant` — the session is unrecoverable, sign the user out.
    SessionExpired,
    /// A transient/interactive failure. For a silent refresh the session is kept; for an
    /// interactive sign-in it's surfaced as an error toast.
    Failed(String),
}
struct AuthJob {
    rx: Receiver<AuthEvent>,
    /// The device code + approval URL once the provider returns them (shown in the UI while
    /// polling).
    prompt: Option<(String, String)>,
    /// Set to cancel a pending sign-in (the worker's poll loop observes it).
    cancel: Arc<AtomicBool>,
    kind: AuthKind,
}

/// Current unix time in seconds (for token-expiry checks). 0 on the impossible pre-1970 error.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Now, as a project's `last_opened` stamp.
fn now_iso8601() -> String {
    registry::iso8601_utc(now_unix())
}

/// A pending "create project" form.
#[derive(Default)]
struct NewProjectForm {
    name: String,
    location: String,
    version: String,
    /// Which starter project to scaffold — a name the chosen engine reported,
    /// or empty for a blank one.
    template: String,
    /// Seed the engine's example scripts. Passed on only to an engine that
    /// offers the choice.
    examples: bool,
}

/// Whether an engine bundle's `new` can leave the example scripts out.
///
/// Asked of the binary for the same reason as [`probe_templates`]: an engine
/// that predates `--no-examples` would refuse the flag, and one that ignored
/// it would seed the scripts anyway on every open. Either way there is no
/// choice to offer, so the checkbox does not appear.
fn probe_no_examples(bin: &std::path::Path) -> bool {
    std::process::Command::new(bin)
        .args(["help", "--json", "new"])
        .output()
        .is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("\"--no-examples\"")
        })
}

/// The starter projects an engine bundle offers: `(name, one-line blurb)`.
///
/// Asked of the binary rather than assumed from its version number: an engine
/// old enough not to know `--template` reports nothing, the picker doesn't
/// appear, and creating a project there behaves exactly as it always did. No
/// version comparison to get wrong, and a future engine that adds a template
/// needs no change here.
///
/// Runs on the UI thread, but only when the form's engine choice changes, and
/// the subprocess prints four lines and exits — this is not the install job,
/// which is threaded because it downloads.
fn probe_templates(bin: &std::path::Path) -> Vec<(String, String)> {
    let Ok(out) = std::process::Command::new(bin).arg("--list-templates").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("  "))
        .filter_map(|l| l.trim().split_once("  "))
        .map(|(name, blurb)| (name.trim().to_string(), blurb.trim().to_string()))
        .collect()
}

pub struct HubApp {
    paths: Paths,
    config: HubConfig,
    installs: Vec<Install>,
    /// Engine bundles each tracked project carries (see
    /// [`registry::bundled_installs`]), by project path; refreshed with the projects.
    bundled: std::collections::HashMap<PathBuf, Vec<Install>>,
    /// The lockup for the About page, at the pixel size it was last drawn.
    logo: Option<BrandTexture>,
    /// The icon mark for the header, at the pixel size it was last drawn.
    mark: Option<BrandTexture>,
    tab: Tab,
    manifest: ManifestState,
    job: Option<InstallJob>,
    /// Session-only auth token for a private manifest/download (from `FLOPTLE_HUB_TOKEN` at
    /// start; not persisted — a keyring store is a later hardening step).
    token: String,
    new_project: Option<NewProjectForm>,
    /// `probe_templates` output for the version it was read from — re-probed
    /// when the form's engine choice changes, so the picker always describes
    /// the bundle that will actually do the scaffolding.
    templates: Vec<(String, String)>,
    templates_for: Option<String>,
    /// The engine in `templates_for` can leave the example scripts out.
    examples_optional: bool,
    add_path: String,
    proc: Option<ProcJob>,
    /// Editors launched from here whose project is still opening, by project
    /// folder: their Open button reads "Opening…" and does nothing until then.
    opening: Vec<(std::path::PathBuf, launch::Launched)>,
    toast: Option<(String, bool)>,
    /// Toast auto-expiry: the message shown last frame + the time it first appeared, so a
    /// new toast resets the timer without threading a clock through every set-site.
    toast_seen: Option<String>,
    toast_at: f64,
    /// The toast the support line rides under, when it is due (an engine
    /// just installed, a month or more since it last showed).
    support_note: Option<String>,
    /// When the manifest was last fetched — the Hub re-checks every few hours
    /// while it's open, so "a new version shipped" surfaces without a restart.
    manifest_fetched_at: std::time::Instant,
    /// Signed-in fopull.com account (persisted in the OS keyring) + the running sign-in/refresh
    /// worker. Workers build their own [`auth::KeyringStore`] so keyring I/O stays off the UI
    /// thread; only the one-time startup load runs inline.
    session: Option<auth::Session>,
    auth_job: Option<AuthJob>,
    /// Which version's release notes the Installs tab is showing. `None` until the list
    /// first has something in it, then the newest — the release somebody opening this tab
    /// is nearly always asking about.
    selected_version: Option<String>,
    /// A running self-update, and whether the banner is hidden.
    ///
    /// **Hidden for this session only, never persisted.** The engine banner remembers a
    /// dismissal per version, which is right for "there is a newer engine you may or may
    /// not want". It is wrong for "the app you are using is out of date": one idle click
    /// would silence that forever. This comes back next launch, and the chip in the tab
    /// bar never goes away at all.
    hub_update_job: Option<HubUpdateJob>,
    hub_update_hidden: bool,
    /// When the install ping's notice first showed this run, and whether this
    /// run already sent while it waits for an answer
    /// ([`crate::ping::notice_send_due`]).
    ping_notice_since: Option<std::time::Instant>,
    ping_sent_unanswered: bool,
    /// The theme, shared with the editor (`floptle-theme`): the same choice,
    /// the same files, the same look.
    themes: floptle_theme::host::Host,
    /// The theme fonts egui has now, by [`floptle_theme::host::Host::fonts_fingerprint`].
    fonts_set: Option<u64>,
    /// Draws a theme's moving backdrops; absent until the window's GPU is known.
    backdrop: Option<floptle_theme::BackdropRenderer>,
}

/// A running self-update. Same shape as [`InstallJob`] — the UI renders them alike.
struct HubUpdateJob {
    rx: Receiver<crate::selfupdate::Progress>,
    line: String,
    frac: f32,
}

/// One version in the Installs list — see [`HubApp::version_rows`].
struct VersionRow {
    version: String,
    date: String,
    title: String,
    notes_url: String,
    /// The bundle for this platform, if the release ships one.
    artifact: Option<crate::releases::Artifact>,
    installed: Option<Install>,
    is_default: bool,
    /// This release shipped a new Hub and the same engine as the one before it. Installable,
    /// and not a reason to move a project — so it is never labelled "new" in a list of
    /// engines. False for a release the manifest says nothing about, which is every release
    /// published before the Hub could tell the difference.
    hub_only: bool,
    /// A pre-release: on the manifest's beta channel, or, for an install the manifest
    /// does not list, a version with a pre-release tag. Marked so a beta listed beside
    /// the stables is never mistaken for one.
    beta: bool,
}

/// Filter `rows` (newest first, as [`HubApp::version_rows`] makes them) by
/// `show`, and put them in `order`. `installed_at` is when an install arrived,
/// for [`VersionOrder::RecentlyInstalled`]; one it cannot say sorts after
/// those it can.
fn shown_rows(
    rows: Vec<VersionRow>,
    show: crate::config::VersionShow,
    order: crate::config::VersionOrder,
    installed_at: impl Fn(&Install) -> Option<std::time::SystemTime>,
) -> Vec<VersionRow> {
    use crate::config::{VersionOrder, VersionShow};
    let mut rows: Vec<VersionRow> = rows
        .into_iter()
        .filter(|r| match show {
            VersionShow::All => true,
            VersionShow::Installed => r.installed.is_some(),
            VersionShow::NotInstalled => r.installed.is_none(),
            VersionShow::Stable => !r.beta,
            VersionShow::Beta => r.beta,
        })
        .collect();
    match order {
        VersionOrder::Newest => {}
        VersionOrder::Oldest => rows.reverse(),
        VersionOrder::RecentlyInstalled => {
            // Stable, so the versions that tie (everything not installed, and
            // installs of an unknown age) stay newest first.
            rows.sort_by_key(|r| {
                let at = r.installed.as_ref().map(&installed_at);
                match at {
                    Some(Some(t)) => (0, std::cmp::Reverse(Some(t))),
                    Some(None) => (1, std::cmp::Reverse(None)),
                    None => (2, std::cmp::Reverse(None)),
                }
            });
        }
    }
    rows
}

impl HubApp {
    pub fn new(paths: Paths) -> Self {
        let _ = paths.ensure();
        let mut config = HubConfig::load(&paths);
        // Seed the "new project" location once so the form isn't blank on first use.
        if config.settings.projects_dir.is_none() {
            config.settings.projects_dir = Some(crate::config::default_projects_dir());
        }
        let installs = registry::scan_installs(&paths.versions_dir());
        let token = std::env::var("FLOPTLE_HUB_TOKEN").unwrap_or_default();
        // Restore a previously signed-in account from the OS keyring (one-time, before the
        // window is interactive).
        //
        // A session from a different provider is dropped here rather than carried in. The
        // retired dev instance had its own database and its own signing key, so a session
        // it minted names an account that does not exist on production: every refresh
        // answers `invalid_grant` and every call answers `401`. Presenting it as signed in
        // would be a window that shows a name and then fails at everything, which is worse
        // than showing the sign-in button. Clearing the store too, so the *game* side —
        // which shares this keyring entry — doesn't find it either.
        let store = auth::KeyringStore::default();
        let session = store.load().filter(|s| {
            let ours = s.issued_by(&config.settings.auth_base_url);
            if !ours {
                let _ = store.clear();
            }
            ours
        });
        let mut app = Self {
            paths,
            config,
            installs,
            bundled: std::collections::HashMap::new(),
            logo: None,
            mark: None,
            tab: Tab::Projects,
            manifest: ManifestState::Idle,
            job: None,
            token,
            new_project: None,
            templates: Vec::new(),
            templates_for: None,
            examples_optional: false,
            add_path: String::new(),
            proc: None,
            opening: Vec::new(),
            toast: None,
            toast_seen: None,
            support_note: None,
            toast_at: 0.0,
            manifest_fetched_at: std::time::Instant::now(),
            session,
            auth_job: None,
            selected_version: None,
            hub_update_job: None,
            hub_update_hidden: false,
            ping_notice_since: None,
            ping_sent_unanswered: false,
            themes: floptle_theme::host::Host::load(floptle_theme::source::config_dir()),
            fonts_set: None,
            backdrop: None,
        };
        app.refresh_projects();
        // Fetch the available-versions list up front so the Installs tab is populated without
        // a manual click (best-effort — an offline start just shows an error there).
        app.start_manifest_fetch();
        // Today's install ping, in the background, if it is on and its notice
        // has been acknowledged.
        crate::ping::start(
            &app.paths,
            app.config.settings.install_ping,
            app.config.settings.ping_notice_seen,
            app.config.settings.channel().to_string(),
        );
        // Proactively refresh a restored session whose access token is near expiry.
        app.refresh_session_if_stale();
        app
    }

    /// `FLOPTLE_HUB_SCREENSHOT=<file.png>`: four seconds after start, save the
    /// window as drawn (backdrops included) and close. For checking a theme
    /// by looking at it, the same job the editor's `FLOPTLE_FRAME_DUMP` does.
    /// `FLOPTLE_HUB_TAB=projects|news|installs|settings|about` picks the view.
    fn screenshot_hook(&mut self, ctx: &egui::Context) {
        let Ok(path) = std::env::var("FLOPTLE_HUB_SCREENSHOT") else { return };
        if let Ok(tab) = std::env::var("FLOPTLE_HUB_TAB") {
            self.tab = match tab.as_str() {
                "news" => Tab::News,
                "installs" => Tab::Installs,
                "settings" => Tab::Settings,
                "about" => Tab::About,
                _ => Tab::Projects,
            };
        }
        let shot = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = shot {
            let [w, h] = img.size;
            let px: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
            if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, px) {
                let _ = buf.save(&path);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let asked = egui::Id::new("floptle-hub-screenshot-asked");
        if ctx.input(|i| i.time) > 4.0 && !ctx.data(|d| d.get_temp::<bool>(asked).unwrap_or(false)) {
            ctx.data_mut(|d| d.insert_temp(asked, true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        ctx.request_repaint();
    }

    /// Give the theme the window's GPU, for its moving backdrops.
    pub fn attach_gpu(&mut self, device: &eframe::wgpu::Device, queue: &eframe::wgpu::Queue) {
        self.backdrop = Some(floptle_theme::BackdropRenderer::new(device, queue));
    }

    /// The theme on `ctx`, its fonts when they changed, and a `.floptletheme`
    /// dropped on the window added. Every frame: it is a style write, and the
    /// fonts only when they changed.
    fn apply_theme(&mut self, ctx: &egui::Context) {
        self.themes.poll();
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect()
        });
        for p in dropped.iter().filter(|p| floptle_theme::host::Host::is_theme_file(p)) {
            self.themes.import_path(p);
            self.tab = Tab::Settings;
        }
        if self.fonts_set != Some(self.themes.fonts_fingerprint) {
            self.fonts_set = Some(self.themes.fonts_fingerprint);
            ctx.set_fonts(floptle_theme::fonts::definitions(&self.themes.theme));
        }
        floptle_theme::apply(ctx, self.themes.theme.clone(), &self.themes.prefs);
    }

    fn refresh_projects(&mut self) {
        self.bundled.clear();
        for p in &mut self.config.projects {
            if p.exists() {
                p.refresh();
                self.bundled.insert(p.path.clone(), registry::bundled_installs(&p.path));
            }
        }
    }

    /// The engine a project opens with: for a pinned project, its version from
    /// `versions/`, or the bundle of that version it carries when that is not installed
    /// (or is broken); for an unpinned one, the default install.
    fn install_for_project(&self, project: &Project) -> Option<Install> {
        match project.engine_version.as_deref() {
            Some(v) => {
                let bundled = self.bundled.get(&project.path).map(Vec::as_slice).unwrap_or(&[]);
                registry::resolve_pinned(&self.installs, bundled, v)
            }
            None => self.install_for(None).cloned(),
        }
    }

    fn rescan_installs(&mut self) {
        self.installs = registry::scan_installs(&self.paths.versions_dir());
    }

    fn save(&mut self) {
        if let Err(e) = self.config.save(&self.paths) {
            self.toast = Some((format!("could not save settings: {e}"), true));
        }
    }

    /// The install a project resolves to. For an explicit version, that exact install; for
    /// the fallback (no pin), the default if it's valid, else the newest valid install — a
    /// corrupt newest install shouldn't shadow an older working one.
    fn install_for(&self, version: Option<&str>) -> Option<&Install> {
        match version {
            Some(v) => self.installs.iter().find(|i| i.version == v),
            None => {
                let def = self.config.settings.default_version.as_deref();
                def.and_then(|v| self.installs.iter().find(|i| i.version == v && i.is_valid()))
                    .or_else(|| self.installs.iter().rfind(|i| i.is_valid()))
            }
        }
    }

    fn token_opt(&self) -> Option<&str> {
        (!self.token.trim().is_empty()).then_some(self.token.trim())
    }

    // ---- account (fopull.com sign-in) --------------------------------------

    /// Start the OAuth device flow on a worker thread: PKCE, `/oauth/device`, show the code and
    /// open the approval page, poll `/oauth/token` (cancellable, with the code's deadline),
    /// then fetch identity into a [`auth::Session`] and persist it — all off the UI thread.
    fn start_sign_in(&mut self) {
        if self.auth_job.is_some() {
            return;
        }
        let base = self.config.settings.auth_base_url.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let provider = auth::HttpProvider::new(&base);
            let pkce = auth::Pkce::generate();
            let dev = match provider.start_device(&pkce.challenge) {
                Ok(d) => d,
                Err(e) => {
                    let _ = tx.send(AuthEvent::Failed(e));
                    return;
                }
            };
            let _ = tx.send(AuthEvent::Prompt {
                user_code: dev.user_code.clone(),
                approve_url: dev.approve_url().to_string(),
            });
            // Sleep in 1s steps so a cancel is observed promptly, not only between polls.
            let tokens = match auth::poll_until(
                &provider,
                &dev.device_code,
                &pkce.verifier,
                dev.interval,
                dev.expires_in,
                &cancel_worker,
                |s| {
                    for _ in 0..s {
                        if cancel_worker.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                },
            ) {
                Ok(t) => t,
                Err(e) => {
                    let _ = tx.send(AuthEvent::Failed(e));
                    return;
                }
            };
            // Identity is required — never persist an empty-identity "signed in" state.
            let who = match provider.userinfo(&tokens.access_token) {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(AuthEvent::Failed(e));
                    return;
                }
            };
            // The plan is secondary: a failed fetch shows "unknown" (not a wrong "free") and is
            // reconciled on the next refresh. That is the rule everywhere, not
            // this one call site's good instinct.
            let ent = provider
                .entitlements(&tokens.access_token)
                .unwrap_or_else(|_| auth::Entitlements::unknown());
            let session = auth::Session::from_parts(tokens, who, ent);
            let _ = auth::KeyringStore::default().save(&session);
            let _ = tx.send(AuthEvent::Signed(Box::new(session)));
        });
        self.auth_job = Some(AuthJob { rx, prompt: None, cancel, kind: AuthKind::SignIn });
    }

    /// Cancel a pending sign-in: signal the worker to stop and free the panel immediately.
    fn cancel_sign_in(&mut self) {
        if let Some(job) = &self.auth_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.auth_job = None;
    }

    /// Sign out: forget the session locally now, and clear the keyring + revoke the refresh
    /// token server-side best-effort on a detached thread (not tracked as an auth_job, so it
    /// can't briefly show a spinner or block a re-sign-in).
    fn start_sign_out(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        self.toast = Some(("signed out".into(), false));
        let base = self.config.settings.auth_base_url.clone();
        std::thread::spawn(move || {
            let _ = auth::KeyringStore::default().clear();
            if let Some(rt) = session.refresh_token {
                let _ = auth::HttpProvider::new(&base).revoke(&rt);
            }
        });
    }

    /// If a restored session's access token is at/near expiry, refresh it off-thread (silently)
    /// so Cloud calls don't start with a stale token. A permanent `invalid_grant` signs the
    /// user out; a transient failure keeps the session.
    fn refresh_session_if_stale(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        if !session.needs_refresh(now_unix()) {
            return;
        }
        let Some(rt) = session.refresh_token.clone() else {
            return;
        };
        let old = session.clone();
        let base = self.config.settings.auth_base_url.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let provider = auth::HttpProvider::new(&base);
            match provider.refresh(&rt) {
                Ok(new) => {
                    let mut s = old;
                    s.access_token = new.access_token;
                    if let Some(r) = new.refresh_token {
                        s.refresh_token = Some(r);
                    }
                    // Reconcile identity + plan on refresh (fixes a prior "unknown" tier);
                    // tolerate a failed sub-call by keeping the previous values.
                    if let Ok(who) = provider.userinfo(&s.access_token) {
                        s.sub = who.sub;
                        s.email = who.email;
                    }
                    if let Ok(ent) = provider.entitlements(&s.access_token)
                        && !ent.tier.is_empty()
                    {
                        s.tier = ent.tier;
                    }
                    let _ = auth::KeyringStore::default().save(&s);
                    let _ = tx.send(AuthEvent::Signed(Box::new(s)));
                }
                Err(RefreshError::Invalid) => {
                    let _ = tx.send(AuthEvent::SessionExpired);
                }
                Err(RefreshError::Transient(e)) => {
                    let _ = tx.send(AuthEvent::Failed(e));
                }
            }
        });
        self.auth_job = Some(AuthJob { rx, prompt: None, cancel: Arc::new(AtomicBool::new(false)), kind: AuthKind::Refresh });
    }

    /// Poll the sign-in/refresh worker and apply its result once. Interactive vs silent
    /// (refresh) determines whether success/failure surfaces a toast.
    fn poll_auth(&mut self, ctx: &egui::Context) {
        use std::sync::mpsc::TryRecvError;
        let (event, kind) = match &self.auth_job {
            Some(job) => match job.rx.try_recv() {
                Ok(e) => (e, job.kind),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => (AuthEvent::Failed("worker stopped unexpectedly".into()), job.kind),
            },
            None => return,
        };
        match event {
            AuthEvent::Prompt { user_code, approve_url } => {
                if let Some(job) = &mut self.auth_job {
                    job.prompt = Some((user_code, approve_url.clone()));
                }
                // Auto-open the approval page (it's also shown as a clickable link).
                ctx.output_mut(|o| {
                    o.commands.push(egui::OutputCommand::OpenUrl(egui::OpenUrl::new_tab(approve_url)))
                });
            }
            AuthEvent::Signed(session) => {
                // The worker already persisted to the keyring.
                let who = session.display_name().to_string();
                self.session = Some(*session);
                self.auth_job = None;
                if kind == AuthKind::SignIn {
                    self.toast = Some((format!("signed in as {who}"), false));
                }
            }
            AuthEvent::SessionExpired => {
                self.session = None;
                self.auth_job = None;
                std::thread::spawn(|| {
                    let _ = auth::KeyringStore::default().clear();
                });
                self.toast = Some(("your session expired — please sign in again".into(), true));
            }
            AuthEvent::Failed(e) => {
                self.auth_job = None;
                if kind == AuthKind::SignIn {
                    self.toast = Some((format!("sign-in failed: {e}"), true));
                } else {
                    // Silent refresh: a transient blip must not alarm the user or sign them out.
                    log::warn!("session refresh failed (session kept): {e}");
                }
            }
        }
    }

    /// The Account panel (shown atop Settings): the pending device-code prompt while an
    /// interactive sign-in runs (a silent background refresh stays invisible), else the
    /// signed-in identity + plan, else a Sign in button.
    fn account_section(&mut self, ui: &mut egui::Ui) {
        let mut sign_in = false;
        let mut sign_out = false;
        let mut cancel = false;
        // Only an interactive sign-in takes over the panel; a silent refresh does not.
        let signing_in = matches!(&self.auth_job, Some(j) if j.kind == AuthKind::SignIn);
        look::panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(look::label(ui, "Account"));
            if signing_in {
                match self.auth_job.as_ref().and_then(|j| j.prompt.as_ref()) {
                    Some((code, url)) => {
                        ui.label("Approve this code in your browser to finish signing in:");
                        ui.horizontal(|ui| {
                            // The code, the way the site shows one: big, mono, wide, in the accent.
                            ui.label(
                                egui::RichText::new(code)
                                    .monospace()
                                    .size(26.0)
                                    .extra_letter_spacing(4.0)
                                    .color(look::accent(ui)),
                            );
                            ui.hyperlink_to("open approval page", url);
                        });
                        ui.small("waiting for approval…");
                    }
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("starting sign-in…");
                        });
                    }
                }
                if ui.button(format!("{} Cancel", ico::CLOSE)).clicked() {
                    cancel = true;
                }
            } else if let Some(session) = &self.session {
                ui.label(format!("Signed in as {}", session.display_name()));
                // **A plan we could not read is not a plan we are on**.
                // Rendering the free tier as fact after a bad
                // minute on `/entitlements` is how an outage reaches support as
                // "my limits silently dropped" — and from a paying developer,
                // as a billing complaint. Nothing is blocked either way; the
                // difference is entirely in whether the number is stated or
                // hedged.
                if session.plan_known() {
                    ui.small(format!("plan: {}", session.tier));
                } else {
                    ui.small("Could not check your plan — showing the free tier.")
                        .on_hover_text(
                            "fopull.com did not answer when this session asked what you are entitled to, so the free tier's limits are what you will see until it does. This is not a change to your account. It re-checks on the next sign-in or refresh.",
                        );
                }
                // **Where a registered game is managed**.
                // A developer signs in here and then has nowhere to go: the
                // game key, the player numbers and the plan all live on the
                // website, and nothing in the tools said where. One link, in
                // the place a signed-in user is already looking.
                ui.hyperlink_to("Your games on fopull.com", site("account", "https://fopull.com/cloud"));
                if ui.button(format!("{} Sign out", ico::CLOSE)).clicked() {
                    sign_out = true;
                }
            } else {
                ui.small("Sign in to fopull.com to use Floptle Cloud (managed relay, matchmaking, hosting).");
                if ui.add(look::primary(ui, "Sign in")).clicked() {
                    sign_in = true;
                }
            }
        });
        if sign_in {
            self.start_sign_in();
        }
        if sign_out {
            self.start_sign_out();
        }
        if cancel {
            self.cancel_sign_in();
        }
    }

    /// The newest release on the user's channel that is strictly newer than
    /// everything installed, **actually changed the engine**, and ships a bundle for this
    /// platform — what the update banner offers. None while nothing is installed yet (the
    /// Installs tab is the front door there, not a nag).
    ///
    /// The engine check is why this isn't just "newest > installed". One tag builds the
    /// engine and the Hub together, so a Hub-only release raises the version number of an
    /// engine that did not change, and this banner would tell you to go and install it.
    fn update_available(&self) -> Option<crate::releases::ReleaseInfo> {
        let ManifestState::Loaded(m) = &self.manifest else { return None };
        let newest_installed = self
            .installs
            .iter()
            .map(|i| crate::releases::version_key(&i.version))
            .max()?;
        crate::releases::listed(m, &self.config.settings)
            .into_iter()
            .find(|r| {
                r.artifact_here().is_some()
                    && r.changes_engine()
                    && crate::releases::version_key(&r.version) > newest_installed
            })
            .cloned()
    }

    /// The newest release on the user's channel, whatever is installed.
    ///
    /// Not [`update_available`](Self::update_available): that one answers "should you be
    /// nagged", so it is None when you are current and None before your first install.
    /// The News tab wants the newest release unconditionally — "this is the latest and
    /// you have it" is a useful thing for a news page to say.
    fn newest_release(&self) -> Option<&crate::releases::ReleaseInfo> {
        let ManifestState::Loaded(m) = &self.manifest else { return None };
        crate::releases::listed(m, &self.config.settings).into_iter().next()
    }

    /// Which engine a release actually ships: the newest release below it that changed one.
    ///
    /// Only interesting for a Hub-only release, where the answer is not its own version —
    /// and where saying so out loud ("the same engine as 0.22.0") is the difference between
    /// a version number that looks wrong and one that explains itself.
    fn engine_behind(&self, version: &str) -> Option<String> {
        let ManifestState::Loaded(m) = &self.manifest else { return None };
        let k = crate::releases::version_key(version);
        crate::releases::listed(m, &self.config.settings)
            .into_iter()
            .find(|r| r.changes_engine() && crate::releases::version_key(&r.version) < k)
            .map(|r| r.version.clone())
    }

    /// This Hub's own version, or `None` for a dev build (`0.0.0`), which is never
    /// "out of date".
    fn hub_version() -> Option<&'static str> {
        let v = env!("CARGO_PKG_VERSION");
        (v != "0.0.0").then_some(v)
    }

    /// A newer **Hub** on the user's channel that **actually changed the Hub** and ships a
    /// Hub bundle for this platform.
    ///
    /// Separate from [`update_available`](Self::update_available), which is about the
    /// engine. They move together in practice — one tag builds both — but they are
    /// different questions: one is "there's a new engine to install", the other is "the
    /// window you are looking at is old", and only the second can go stale silently.
    ///
    /// The `changes_hub` check is the mirror of the one `update_available` has always had,
    /// and it was missing here for ~90 releases. One tag builds both binaries, so CI
    /// publishes a `hub_artifacts` entry on every release — which made "is there a hub
    /// bundle above my version" true every single time, and this banner offered a self-update
    /// on engine releases that had not touched a line of Hub code. Worse, the chip that draws
    /// it outranks the engine one, so an engine release announced itself as a Hub update and
    /// the engine banner never appeared at all.
    fn hub_update_available(&self) -> Option<crate::releases::ReleaseInfo> {
        let ManifestState::Loaded(m) = &self.manifest else { return None };
        let mine = crate::releases::version_key(Self::hub_version()?);
        crate::releases::listed(m, &self.config.settings)
            .into_iter()
            .find(|r| {
                r.hub_artifact_here().is_some()
                    && r.changes_hub()
                    && crate::releases::version_key(&r.version) > mine
            })
            .cloned()
    }

    fn start_hub_update(&mut self, artifact: crate::releases::Artifact) {
        if self.hub_update_job.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let paths = self.paths.clone();
        // The same session token the engine installs use — so a private-repo manifest can
        // be tested end to end rather than only up to the Hub's own bundle.
        let token = self.token_opt().map(str::to_string);
        std::thread::spawn(move || {
            crate::selfupdate::update(&artifact, &paths, token.as_deref(), &tx)
        });
        self.hub_update_job = Some(HubUpdateJob { rx, line: "starting…".into(), frac: 0.0 });
    }

    /// Drain the self-update worker. On success the Hub **relaunches and exits** — there
    /// is no in-place reload of a binary, and leaving the old one running beside a new
    /// one on disk is how a user ends up reporting a bug that was fixed.
    fn poll_hub_update(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.hub_update_job else { return };
        let mut done: Option<PathBuf> = None;
        let mut failed = None;
        while let Ok(p) = job.rx.try_recv() {
            match p {
                crate::selfupdate::Progress::Downloading { done: d, total } => {
                    job.frac = if total > 0 { d as f32 / total as f32 } else { 0.0 };
                    job.line = format!("downloading {:.0}%", job.frac * 100.0);
                }
                crate::selfupdate::Progress::Verifying => {
                    job.line = "verifying".into();
                }
                crate::selfupdate::Progress::Swapping => {
                    job.frac = 1.0;
                    job.line = "installing".into();
                }
                crate::selfupdate::Progress::Done(exe) => done = Some(exe),
                crate::selfupdate::Progress::Failed(e) => failed = Some(e),
            }
        }
        if let Some(e) = failed {
            self.hub_update_job = None;
            self.toast = Some((format!("could not update the Hub: {e}"), true));
            return;
        }
        if let Some(exe) = done {
            self.hub_update_job = None;
            match crate::selfupdate::relaunch(&exe) {
                Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => {
                    self.toast = Some((
                        format!("{e} — the new Hub is installed, start it again yourself"),
                        true,
                    ));
                }
            }
        }
    }

    /// One row of the Installs list: every version this Hub knows about, from either
    /// side, newest first.
    ///
    /// **Merged rather than two lists.** A version can be installed and absent from the
    /// manifest (a local build, or a release pulled after the fact), or listed and not
    /// installed, and the question the user has is "what about 0.21.0?" — one row per
    /// version answers it, where two lists made them check both and work out which of
    /// the two 0.21.0s they were looking at.
    fn version_rows(&self) -> Vec<VersionRow> {
        let mut rows: Vec<VersionRow> = Vec::new();
        let default = self.config.settings.default_version.as_deref();

        if let ManifestState::Loaded(m) = &self.manifest {
            for r in crate::releases::listed(m, &self.config.settings) {
                rows.push(VersionRow {
                    version: r.version.clone(),
                    date: r.date.clone(),
                    title: r.title.clone(),
                    notes_url: r.notes_url.clone(),
                    artifact: r.artifact_here().cloned(),
                    installed: None,
                    is_default: default == Some(r.version.as_str()),
                    hub_only: r.is_hub_only(),
                    beta: r.channel == "beta",
                });
            }
        }
        for i in &self.installs {
            match rows.iter_mut().find(|r| r.version == i.version) {
                Some(row) => row.installed = Some(i.clone()),
                None => rows.push(VersionRow {
                    version: i.version.clone(),
                    date: String::new(),
                    title: String::new(),
                    notes_url: String::new(),
                    artifact: None,
                    installed: Some(i.clone()),
                    is_default: default == Some(i.version.as_str()),
                    hub_only: false,
                    // A beta installed while the toggle was on stays listed after it is
                    // turned off — it is on the disk — and still says what it is.
                    beta: match &self.manifest {
                        ManifestState::Loaded(m) => m
                            .release(&i.version)
                            .map_or(i.version.contains('-'), |r| r.channel == "beta"),
                        _ => i.version.contains('-'),
                    },
                }),
            }
        }
        rows.sort_by_key(|r| std::cmp::Reverse(crate::releases::version_key(&r.version)));
        rows
    }

    /// [`Self::version_rows`] as the Installs list shows them: filtered and
    /// ordered by the list's two dropdowns.
    fn shown_version_rows(&self) -> Vec<VersionRow> {
        let s = &self.config.settings;
        shown_rows(self.version_rows(), s.version_show, s.version_order, |i| {
            std::fs::metadata(&i.path).and_then(|m| m.modified()).ok()
        })
    }

    // ---- background jobs ---------------------------------------------------

    fn start_manifest_fetch(&mut self) {
        self.manifest_fetched_at = std::time::Instant::now();
        let url = self.config.settings.manifest_url.clone();
        let token = self.token_opt().map(str::to_string);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // http(s) → the real GitHub pipeline; anything else is treated as a local file
            // path (a dev manifest produced by the packaging step).
            let result = if url.starts_with("http") {
                GithubReleases { manifest_url: url, token }.manifest()
            } else {
                LocalBuilds { manifest_path: PathBuf::from(url) }.manifest()
            };
            let _ = tx.send(result);
        });
        self.manifest = ManifestState::Loading(rx);
    }

    fn poll_manifest(&mut self) {
        use std::sync::mpsc::TryRecvError;
        if let ManifestState::Loading(rx) = &self.manifest {
            self.manifest = match rx.try_recv() {
                Ok(Ok(m)) => ManifestState::Loaded(m),
                Ok(Err(e)) => ManifestState::Error(e),
                // The worker died without sending (e.g. a panic) — don't leave the UI stuck
                // on "fetching…" forever.
                Err(TryRecvError::Disconnected) => {
                    ManifestState::Error("the version check stopped unexpectedly".into())
                }
                Err(TryRecvError::Empty) => return,
            };
        }
    }

    fn start_install(&mut self, version: String, artifact: crate::releases::Artifact) {
        let paths = self.paths.clone();
        let token = self.token_opt().map(str::to_string);
        let (tx, rx) = std::sync::mpsc::channel();
        let v = version.clone();
        std::thread::spawn(move || {
            install::install(&v, &artifact, &paths, token.as_deref(), &tx);
        });
        self.job = Some(InstallJob { version, rx, line: "starting…".into(), frac: 0.0 });
    }

    fn poll_install(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(job) = &mut self.job else { return };
        let mut finished = None;
        loop {
            match job.rx.try_recv() {
                Ok(install::Progress::Downloading { done, total }) => {
                    job.frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                    job.line = format!("downloading {:.0}%", job.frac * 100.0);
                }
                Ok(install::Progress::Verifying) => job.line = "verifying checksum…".into(),
                Ok(install::Progress::Unpacking) => job.line = "unpacking…".into(),
                Ok(install::Progress::Done(dir)) => {
                    log::info!("installed to {}", dir.display());
                    finished = Some(Ok(()));
                }
                Ok(install::Progress::Failed(e)) => finished = Some(Err(e)),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // Worker gone (e.g. a panic) without a terminal message — don't wedge.
                    if finished.is_none() {
                        finished = Some(Err("the install stopped unexpectedly".into()));
                    }
                    break;
                }
            }
        }
        if let Some(res) = finished {
            let v = job.version.clone();
            self.job = None;
            match res {
                Ok(()) => {
                    self.rescan_installs();
                    if self.config.settings.default_version.is_none() {
                        self.config.settings.default_version = Some(v.clone());
                        self.save();
                    }
                    let msg = format!("installed {v}");
                    let today = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86_400);
                    if support_note_due(self.config.settings.support_note_day, today) {
                        self.support_note = Some(msg.clone());
                        self.config.settings.support_note_day = Some(today);
                        self.save();
                    }
                    self.toast = Some((msg, false));
                }
                Err(e) => self.toast = Some((format!("install failed: {e}"), true)),
            }
        }
    }

    // ---- project operations ------------------------------------------------

    /// Poll the create/upgrade worker and apply its result once.
    fn poll_proc(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(job) = &self.proc else { return };
        let outcome = match job.rx.try_recv() {
            Ok(o) => o,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => ProcOutcome::Failed("the operation stopped unexpectedly".into()),
        };
        self.proc = None;
        match outcome {
            ProcOutcome::Created(p) => {
                self.toast = Some((format!("created {}", p.name), false));
                let path = p.path.clone();
                self.config.upsert_project(p);
                self.config.mark_opened(&path, now_iso8601());
                self.save();
            }
            ProcOutcome::Upgraded(path, rewrote) => {
                if let Some(p) = self.config.projects.iter_mut().find(|p| p.path == path) {
                    p.refresh();
                }
                self.save();
                self.toast = Some((upgrade_summary(&rewrote), false));
            }
            ProcOutcome::Failed(e) => self.toast = Some((e, true)),
        }
    }

    /// Validate + start a "create project" (editor `--new`) on a worker thread; returns
    /// true when a job was started (so the form can close), false on a validation error
    /// (the form stays open with a toast).
    fn start_create(&mut self, form: &NewProjectForm) -> bool {
        let name = form.name.trim().to_string();
        if name.is_empty() {
            self.toast = Some(("give the project a name".into(), true));
            return false;
        }
        if form.location.trim().is_empty() {
            self.toast = Some(("choose a location".into(), true));
            return false;
        }
        let install = match self.install_for(Some(&form.version)).or_else(|| self.install_for(None)) {
            Some(i) => i.clone(),
            None => {
                self.toast = Some(("install an engine version first (Installs tab)".into(), true));
                return false;
            }
        };
        let path = PathBuf::from(form.location.trim()).join(&name);
        if path.exists() {
            self.toast = Some((format!("{} already exists", path.display()), true));
            return false;
        }
        // Remember this parent folder so the next "New project" starts there.
        let loc = form.location.trim().to_string();
        if self.config.settings.projects_dir.as_deref() != Some(loc.as_str()) {
            self.config.settings.projects_dir = Some(loc);
            self.save();
        }
        let bin = install.editor_bin();
        // Pin the project to the version the user picked, not the binary's compiled-in one
        // (a bundle reports its own version.json label; passing it explicitly is the
        // authority so the new project's engine matches an installed one and can be opened).
        let pin = install.version.clone();
        let label = format!("creating {name}…");
        let template = form.template.trim().to_string();
        let no_examples = !form.examples && self.examples_optional;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new(&bin);
            cmd.arg("--new").arg(&path).arg("--engine-version").arg(&pin);
            // Only when the user picked one — an engine that never reported a
            // template list must not be handed a flag it doesn't know.
            if !template.is_empty() {
                cmd.arg("--template").arg(&template);
            }
            if no_examples {
                cmd.arg("--no-examples");
            }
            let out = match cmd.status() {
                Ok(s) if s.success() => {
                    // Authoritatively pin the picked version, correcting an older binary
                    // that stamped its own compiled-in version.
                    pin_engine_version(&path, &pin);
                    let mut p = Project { name, path, engine_version: None, last_opened: None };
                    p.refresh();
                    ProcOutcome::Created(p)
                }
                Ok(_) => ProcOutcome::Failed("the editor could not scaffold the project".into()),
                Err(e) => ProcOutcome::Failed(format!("run editor --new: {e}")),
            };
            let _ = tx.send(out);
        });
        self.proc = Some(ProcJob { rx, label });
        true
    }

    fn add_existing(&mut self, raw: &str) -> Result<Project, String> {
        let path = PathBuf::from(raw.trim());
        if !path.is_dir() {
            return Err(format!("{} is not a folder", path.display()));
        }
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".into());
        let mut project = Project { name, path, engine_version: None, last_opened: None };
        project.refresh();
        Ok(project)
    }

    /// The newest installed version strictly newer than the project's pinned one **whose
    /// engine is actually different** — the "Upgrade engine to X" target, if any.
    ///
    /// A bigger number is not by itself a reason to migrate a project. A Hub-only release
    /// carries the same engine as the version before it, so offering to move a project onto
    /// it is offering a migration with no result — and the version the project ends up
    /// pinned to then disagrees with the release notes, which say the engine didn't change.
    /// The manifest knows which releases touched the engine; when it hasn't loaded, fall
    /// back to comparing numbers, so an offline Hub behaves exactly as it used to.
    fn upgrade_target(&self, project: &Project) -> Option<Install> {
        let pinned = project.engine_version.as_deref()?;
        self.installs
            .iter()
            .filter(|i| match &self.manifest {
                ManifestState::Loaded(m) => m.engine_differs(pinned, &i.version),
                _ => crate::releases::version_key(&i.version) > crate::releases::version_key(pinned),
            })
            .max_by(|a, b| {
                crate::releases::version_key(&a.version).cmp(&crate::releases::version_key(&b.version))
            })
            .cloned()
    }

    /// Re-point a project to a newer installed engine on a worker thread: run that engine's
    /// headless `--migrate` (re-serializes assets + stamps engine_version), then refresh the
    /// cached version in poll_proc. The migration is the engine's job — the Hub drives it.
    fn start_upgrade(&mut self, idx: usize, target: &Install) {
        if !target.is_valid() {
            self.toast = Some((format!("engine {} is missing its binary", target.version), true));
            return;
        }
        let Some(project) = self.config.projects.get(idx).cloned() else { return };
        let bin = target.editor_bin();
        let path = project.path.clone();
        // Stamp the exact target version (the install dir the Hub chose), so the project's
        // pinned engine reliably re-points even if the binary's own version.json differs.
        let pin = target.version.clone();
        let label = format!("upgrading {} to {}…", project.name, target.version);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let out = match std::process::Command::new(&bin)
                .arg("--migrate")
                .arg(&path)
                .arg("--engine-version")
                .arg(&pin)
                .output()
            {
                Ok(o) if o.status.success() => {
                    // The Hub is the authority: re-point the pin even if the target binary
                    // is old and re-stamped its own version.
                    pin_engine_version(&path, &pin);
                    ProcOutcome::Upgraded(path, rewritten_files(&String::from_utf8_lossy(&o.stdout)))
                }
                Ok(_) => ProcOutcome::Failed("migration exited with an error".into()),
                Err(e) => ProcOutcome::Failed(format!("upgrade failed: {e}")),
            };
            let _ = tx.send(out);
        });
        self.proc = Some(ProcJob { rx, label });
    }

    /// The editors still opening: one that has opened stops greying its
    /// button, and one that closed first says why.
    fn poll_opening(&mut self) {
        let mut failed = None;
        self.opening.retain_mut(|(_, l)| match l.poll() {
            launch::OpenState::Opening => true,
            launch::OpenState::Opened => false,
            launch::OpenState::Failed(why) => {
                failed = Some(why);
                false
            }
        });
        if let Some(why) = failed {
            self.toast = Some((why, true));
        }
    }

    fn launch_project(&mut self, idx: usize) {
        let Some(project) = self.config.projects.get(idx).cloned() else { return };
        let install = self.install_for_project(&project);
        match install {
            Some(install) => match launch::launch(&install, &project, &self.paths.logs_dir()) {
                Ok(launched) => {
                    self.opening.push((project.path.clone(), launched));
                    self.config.mark_opened(&project.path, now_iso8601());
                    self.save();
                }
                Err(e) => self.toast = Some((e, true)),
            },
            None => {
                self.toast = Some((
                    match project.engine_version {
                        Some(v) => format!("engine {v} isn't installed — install it in the Installs tab"),
                        None => "no engine installed — install one in the Installs tab".into(),
                    },
                    true,
                ))
            }
        }
    }
}

/// A banner: the accent's wash under a hairline. One quiet strip, with the
/// one filled button in it.
fn banner_frame(ui: &egui::Ui) -> egui::Frame {
    let t = floptle_theme::theme(ui.ctx());
    let k = &t.tokens;
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(18, 8))
        .fill(k.accent_wash.over(k.solid(k.ground)).to_egui())
        .stroke(egui::Stroke::new(t.shape.stroke, k.accent_edge.to_egui()))
}

/// A PNG compiled into the binary, as an egui image.
/// A brand image uploaded at the exact pixel size it is drawn at.
///
/// The mark is thin line art several hundred pixels across. Drawn into a
/// header-sized rect straight from the full-size texture, the GPU's linear
/// filter reads only the few source pixels nearest each screen pixel — egui
/// makes no mipmaps — and the strokes fall apart into scattered dots. So the
/// image is shrunk once on the CPU with a proper filter, and again only when
/// the size on screen changes (a new scale factor, a different layout).
struct BrandTexture {
    px: [usize; 2],
    handle: egui::TextureHandle,
}

impl BrandTexture {
    /// The texture for `bytes` at `size` points, reusing `slot` when it is
    /// already that size.
    fn at(slot: &mut Option<Self>, ctx: &egui::Context, name: &str, bytes: &[u8], size: egui::Vec2) -> egui::TextureId {
        let ppp = ctx.pixels_per_point();
        let px = [(size.x * ppp).round().max(1.0) as usize, (size.y * ppp).round().max(1.0) as usize];
        if slot.as_ref().is_none_or(|t| t.px != px) {
            let img = resample_png(bytes, px);
            *slot = Some(Self { px, handle: ctx.load_texture(name, img, egui::TextureOptions::LINEAR) });
        }
        slot.as_ref().expect("filled above").handle.id()
    }
}

/// Decode a committed brand PNG and shrink it to `px` with Lanczos.
/// Premultiplied first: resampling straight alpha drags the colour of fully
/// transparent pixels into the edge of every stroke.
fn resample_png(bytes: &[u8], px: [usize; 2]) -> egui::ColorImage {
    let mut i = image::load_from_memory(bytes).expect("a committed brand image decodes").to_rgba8();
    for p in i.pixels_mut() {
        let a = u16::from(p[3]);
        for c in &mut p.0[..3] {
            *c = ((u16::from(*c) * a + 127) / 255) as u8;
        }
    }
    let i = image::imageops::resize(&i, px[0] as u32, px[1] as u32, image::imageops::FilterType::Lanczos3);
    egui::ColorImage::from_rgba_premultiplied(px, i.as_raw())
}

impl eframe::App for HubApp {
    // Pre-paint state update (egui 0.35 splits logic from ui). Poll the background jobs
    // and keep repainting while one runs so its progress animates.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.screenshot_hook(ctx);
        self.poll_manifest();
        self.poll_install();
        self.poll_hub_update(ctx);
        self.poll_proc();
        self.poll_auth(ctx);
        // Long-running Hubs re-check for new releases every few hours, so the
        // update banner appears without a restart (a failed check just keeps
        // the last manifest; the next interval retries).
        if !matches!(self.manifest, ManifestState::Loading(_))
            && self.job.is_none()
            && self.manifest_fetched_at.elapsed() > std::time::Duration::from_secs(4 * 60 * 60)
        {
            self.start_manifest_fetch();
        }
        // Auto-expire a toast ~6s after it appears (detect a new message by its text, so
        // the ~10 set-sites don't each need a clock).
        let now = ctx.input(|i| i.time);
        let cur = self.toast.as_ref().map(|(m, _)| m.clone());
        if cur != self.toast_seen {
            self.toast_seen = cur;
            self.toast_at = now;
        }
        // A toast carrying the support line stays long enough to read a link.
        let with_note = self.toast.as_ref().is_some_and(|(m, _)| self.support_note.as_ref() == Some(m));
        if self.toast.is_some() && now - self.toast_at > if with_note { 15.0 } else { 6.0 } {
            self.toast = None;
            self.toast_seen = None;
            self.support_note = None;
        }
        self.poll_opening();
        // Work in the background is polled on a tick, never at full rate: an
        // unthrottled repaint spins a core, and a Hub that had launched an
        // editor, or was still waiting on the version list, sat at 80-100% of
        // one for hours with nothing on screen moving. A download's progress
        // bar reads smoothly at 20 a second; the rest needs far less.
        if self.job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        } else if self.proc.is_some()
            || !self.opening.is_empty()
            || matches!(self.manifest, ManifestState::Loading(_))
            || self.auth_job.is_some()
            || self.toast.is_some()
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        // A moving theme keeps the window ticking at its backdrop rate, and only
        // while the window has focus: a Hub left open behind other windows
        // costs nothing. A theme that draws still never asks.
        if ctx.input(|i| i.focused)
            && let Some(d) = floptle_theme::repaint_after(ctx, &self.themes.prefs)
        {
            ctx.request_repaint_after(d);
        }
        // The other program changing the shared theme choice is seen within a second.
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }

    // egui 0.35 hands the root `Ui`; panels are shown into it (top/bottom first, then the
    // central content).
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.apply_theme(ui.ctx());
        let header_margin = egui::Margin::symmetric(18, 8);
        egui::Panel::top("tabs").frame(egui::Frame::NONE.inner_margin(header_margin)).show(ui, |ui| {
            let full = ui.max_rect() + header_margin;
            floptle_theme::paint_region(ui, "hub.header", full);
            ui.painter().hline(full.x_range(), full.bottom() - 0.5, look::hairline(ui));
            ui.horizontal(|ui| {
                // The mark on the ground with its soft teal glow, never on a
                // tile (contract floptle-brand §5), then the name. 46 points
                // tall: the strokes are hairlines, and below about 40 they
                // thin to a pixel and the mark stops reading as a drawing.
                let size = egui::vec2(49.0, 46.0); // the mark's own 504 × 471
                let mark = BrandTexture::at(&mut self.mark, ui.ctx(), "floptle-mark", floptle_brand::MARK_PNG, size);
                let (r, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                look::glow(ui, r.shrink(4.0), 1.0);
                let ink = look::token(ui, |t| t.text);
                ui.painter().image(mark, r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), ink);
                ui.add_space(8.0);
                // The name with the HUB'S own version under it, always in view.
                // Three different things share one version number here — the
                // Hub, the engine, and the engine a project is pinned to — and
                // this is the one that says which it is.
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(look::title(ui, "Floptle"));
                    let v = Self::hub_version().map_or_else(|| "Hub".to_string(), |v| format!("Hub {v}"));
                    ui.label(look::data(ui, v).color(look::token(ui, |t| t.dim))).on_hover_text(
                        "the version of the Hub itself — the engine versions in Installs are numbered separately",
                    );
                });
                ui.add_space(28.0);
                ui.spacing_mut().item_spacing.x = 18.0;
                for (t, name) in [
                    (Tab::Projects, "Projects"),
                    (Tab::News, "News"),
                    (Tab::Installs, "Installs"),
                    (Tab::Settings, "Settings"),
                    (Tab::About, "About"),
                ] {
                    if look::tab(ui, self.tab == t, name).clicked() {
                        self.tab = t;
                    }
                }

                // the chip that never goes away. Both banners below can be put away — one
                // for the session, one for a version — and this cannot be put away at
                // all. It stays until the update is actually installed.
                //
                // The Hub outranks the engine when both are stale, because an old Hub is
                // what would stop you fixing the other one.
                let hub_new = self.hub_update_available();
                let engine_new = hub_new.is_none().then(|| self.update_available()).flatten();
                let chip = hub_new
                    .as_ref()
                    .map(|r| (format!("Hub {} ready", r.version), "a newer Floptle Hub is available — click for what's in it", Tab::About))
                    .or_else(|| {
                        engine_new.as_ref().map(|r| {
                            // "Engine", not "Floptle": beside "Floptle Hub <version>",
                            // "Floptle 0.22.1" is the whole confusion in one line.
                            (format!("Engine {}", r.version), "a newer engine is available — click to see what's in it", Tab::Installs)
                        })
                    });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Always here, never more than a link: Floptle is free,
                    // and this is where someone it has helped can say so.
                    ui.hyperlink_to("Support Floptle", site("sidebar", floptle_brand::SUPPORT_URL))
                        .on_hover_text("Floptle is free and open source. Pay what you like on fopull.com, if it has earned something");
                    if let Some((label, hint, tab)) = chip
                        && look::chip(ui, format!("{} {label}", ico::UPGRADE), look::Chip::On)
                            .interact(egui::Sense::click())
                            .on_hover_text(hint)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        self.tab = tab;
                        self.hub_update_hidden = false;
                        if tab == Tab::Installs
                            && let Some(r) = &engine_new
                        {
                            self.selected_version = Some(r.version.clone());
                        }
                    }
                });
            });
        });

        // The install ping's notice, until it is answered: nothing is sent
        // before someone has been told what it is and how to turn it off.
        if !self.config.settings.ping_notice_seen
            && self.config.settings.install_ping
            && !crate::ping::env_says_off(std::env::var("FOPULL_NO_PING").ok().as_deref())
        {
            // Counted on the first open (the contract's §4): the notice stays
            // where it is until it is answered, and once it has been up for
            // the grace the day's ping goes, unless it was turned off first.
            let since = *self.ping_notice_since.get_or_insert_with(std::time::Instant::now);
            if crate::ping::notice_send_due(since.elapsed(), self.config.settings.install_ping, self.ping_sent_unanswered) {
                self.ping_sent_unanswered = true;
                crate::ping::start(&self.paths, true, true, self.config.settings.channel().to_string());
            }
            // One wake at the end of the grace, so an idle Hub still sends;
            // after it, nothing keeps the Hub repainting.
            if let Some(left) = crate::ping::NOTICE_GRACE.checked_sub(since.elapsed()) {
                ui.ctx().request_repaint_after(left);
            }
            let (mut ok, mut off) = (false, false);
            egui::Panel::top("ping-notice").frame(banner_frame(ui)).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(crate::ping::NOTICE);
                    ui.hyperlink_to("What is sent", site("ping-notice", crate::ping::PRIVACY_URL));
                    ok = ui.button("OK").clicked();
                    off = ui.button("Turn it off").clicked();
                });
            });
            if ok || off {
                self.config.settings.ping_notice_seen = true;
                self.config.settings.install_ping = ok;
                if off {
                    crate::ping::forget(&self.paths);
                }
                self.save();
                if ok && !self.ping_sent_unanswered {
                    crate::ping::start(&self.paths, true, true, self.config.settings.channel().to_string());
                }
            }
        }

        // the HUB itself is out of date. Above the engine banner, because an old Hub is
        // the thing that would stop the rest of this working — and it is the one update a
        // user cannot perform any other way without leaving the app.
        if let Some(r) = self.hub_update_available()
            && !self.hub_update_hidden
        {
            let mut go: Option<crate::releases::Artifact> = None;
            let blocked = crate::selfupdate::can_self_update().err();
            egui::Panel::top("hub-update-banner").frame(banner_frame(ui)).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(look::section(ui, format!("Floptle Hub {} is available", r.version)));
                    if !r.title.is_empty() {
                        ui.small(format!("“{}”", r.title));
                    }
                    match (&blocked, &self.hub_update_job) {
                        (_, Some(job)) => {
                            ui.small(&job.line);
                            ui.add(egui::ProgressBar::new(job.frac).desired_width(120.0).desired_height(8.0));
                        }
                        (None, None) => {
                            if ui
                                .button(format!("{} Update and restart", ico::INSTALL))
                                .on_hover_text("downloads it, checks it, and reopens the Hub")
                                .clicked()
                                && let Some(a) = r.hub_artifact_here().cloned()
                            {
                                go = Some(a);
                            }
                            if ui.small_button("What's new").clicked() {
                                self.tab = Tab::About;
                            }
                            if ui.small_button("Later").on_hover_text("until you next open the Hub").clicked() {
                                self.hub_update_hidden = true;
                            }
                        }
                        // Can't self-update here — say why, and point at the download
                        // rather than showing a button that would fail.
                        (Some(b), None) => {
                            ui.small(b.message());
                            ui.hyperlink_to("download", RELEASES_URL);
                            if ui.small_button("Later").clicked() {
                                self.hub_update_hidden = true;
                            }
                        }
                    }
                });
            });
            if let Some(a) = go {
                self.start_hub_update(a);
            }
        }

        // Update banner: a new engine version on the user's channel, newer than
        // anything installed, with a bundle for this platform. One click
        // installs; ✖ mutes the banner for that version (anything newer brings
        // it back). This is how users get notified of releases.
        if let Some(r) = self.update_available()
            && self.config.settings.dismissed_update.as_deref() != Some(r.version.as_str())
        {
            let mut act: Option<(bool, String)> = None; // (install?, version)
            egui::Panel::top("update-banner").frame(banner_frame(ui)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(look::section(ui, format!("Floptle engine {} is available", r.version)));
                    if !r.date.is_empty() {
                        ui.label(look::data(ui, &r.date));
                    }
                    // An ordinary button: the view below the banner has its own
                    // one filled action, and two would be none.
                    if self.job.is_none() && ui.button(format!("{} Install now", ico::INSTALL)).clicked() {
                        act = Some((true, r.version.clone()));
                    }
                    if !r.notes_url.is_empty() {
                        ui.hyperlink_to("notes", &r.notes_url);
                    }
                    if ui
                        .small_button(ico::CLOSE)
                        .on_hover_text("hide until the next version")
                        .clicked()
                    {
                        act = Some((false, r.version.clone()));
                    }
                });
            });
            match act {
                Some((true, v)) => {
                    if let Some(art) = r.artifact_here().cloned() {
                        self.start_install(v, art);
                    }
                }
                Some((false, v)) => {
                    self.config.settings.dismissed_update = Some(v);
                    self.save();
                }
                None => {}
            }
        }

        if let Some((msg, is_err)) = self.toast.clone() {
            let mut dismiss = false;
            egui::Panel::bottom("toast").frame(banner_frame(ui)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.small_button(ico::CLOSE).clicked() {
                        dismiss = true;
                    }
                    let (color, mark) = if is_err {
                        (signal::BAD, ico::WARN)
                    } else {
                        (signal::GOOD, ico::OK)
                    };
                    ui.colored_label(color, format!("{mark} {msg}"));
                });
                // Under an install's note, once a month: one line, closed
                // with the note, never in the editor.
                if self.support_note.as_ref() == Some(&msg) {
                    ui.horizontal_wrapped(|ui| {
                        ui.small("Floptle is free and open source. If it has earned something,");
                        ui.hyperlink_to("fopull.com/support", site("install-note", floptle_brand::SUPPORT_URL));
                    });
                }
            });
            if dismiss {
                self.toast = None;
                self.toast_seen = None;
                self.support_note = None;
            }
        }

        let body_margin = egui::Margin::symmetric(18, 12);
        egui::CentralPanel::default().frame(egui::Frame::NONE.inner_margin(body_margin)).show(ui, |ui| {
            floptle_theme::paint_region(ui, "hub.content", ui.max_rect() + body_margin);
            match self.tab {
                Tab::Projects => self.projects_tab(ui),
                Tab::News => self.news_tab(ui),
                Tab::Installs => self.installs_tab(ui),
                Tab::Settings => self.settings_tab(ui),
                Tab::About => self.about_tab(ui),
            }
        });

        // The theme's backdrops, into the textures the panels above just asked
        // for, before eframe draws the frame.
        if let (Some(bd), Some(rs)) = (self.backdrop.as_mut(), frame.wgpu_render_state()) {
            let ctx = ui.ctx().clone();
            let ppp = ctx.pixels_per_point();
            let size = ctx.content_rect().size() * ppp;
            let mut renderer = rs.renderer.write();
            bd.render(&rs.device, &rs.queue, &mut renderer, &ctx, [size.x.round() as u32, size.y.round() as u32], &self.themes.prefs, false);
        }
    }
}

impl HubApp {
    fn projects_tab(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        // A running create/upgrade (off-thread).
        if let Some(job) = &self.proc {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(&job.label);
            });
        }
        let busy = self.proc.is_some();
        // New / add controls.
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, look::primary(ui, "New project")).clicked() {
                let version = self
                    .config
                    .settings
                    .default_version
                    .clone()
                    .or_else(|| self.installs.last().map(|i| i.version.clone()))
                    .unwrap_or_default();
                // Prefill the location with the remembered/default projects folder.
                let location = self.config.settings.projects_dir.clone().unwrap_or_default();
                self.new_project =
                    Some(NewProjectForm { version, location, examples: true, ..Default::default() });
            }
            ui.separator();
            ui.label(look::fine(ui, "or add an existing folder"));
            ui.text_edit_singleline(&mut self.add_path);
            if ui.button(format!("{} Add", ico::NEW)).clicked() {
                match self.add_existing(&self.add_path.clone()) {
                    Ok(p) => {
                        let path = p.path.clone();
                        self.config.upsert_project(p);
                        self.config.mark_opened(&path, now_iso8601());
                        self.save();
                        self.add_path.clear();
                        self.refresh_projects();
                    }
                    Err(e) => self.toast = Some((e, true)),
                }
            }
        });

        if let Some(mut form) = self.new_project.take() {
            let mut keep = true;
            let mut reveal_loc = false;
            ui.add_space(8.0);
            look::panel(ui).show(ui, |ui| {
                ui.label(look::section(ui, "New project"));
                egui::Grid::new("new-proj-form").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut form.name);
                    ui.end_row();

                    ui.label("Location");
                    ui.horizontal(|ui| {
                        ui.text_edit_singleline(&mut form.location);
                        if ui.button(ico::REVEAL).on_hover_text("open this folder in your file manager").clicked() {
                            reveal_loc = true;
                        }
                    });
                    ui.end_row();

                    ui.label("Engine");
                    egui::ComboBox::from_id_salt("new-proj-version")
                        .selected_text(if form.version.is_empty() { "(none installed)".into() } else { form.version.clone() })
                        .show_ui(ui, |ui| {
                            for i in &self.installs {
                                ui.selectable_value(&mut form.version, i.version.clone(), &i.version);
                            }
                        });
                    ui.end_row();

                    // Ask the chosen bundle what it can scaffold, and re-ask
                    // whenever that choice changes.
                    if self.templates_for.as_deref() != Some(form.version.as_str()) {
                        let bin = self.install_for(Some(&form.version)).map(|i| i.editor_bin());
                        self.templates = bin.as_deref().map(probe_templates).unwrap_or_default();
                        self.examples_optional = bin.as_deref().is_some_and(probe_no_examples);
                        self.templates_for = Some(form.version.clone());
                        // Always hold a name that is actually in the list, so
                        // what the box says and what gets scaffolded can never
                        // be two different things. The engine lists the blank
                        // project first and calls it `empty`.
                        if !self.templates.iter().any(|(n, _)| *n == form.template) {
                            form.template =
                                self.templates.first().map(|(n, _)| n.clone()).unwrap_or_default();
                        }
                    }
                    // Absent on an engine too old to know about templates —
                    // there is nothing to choose from, so there is no row.
                    if !self.templates.is_empty() {
                        ui.label("Start from");
                        egui::ComboBox::from_id_salt("new-proj-template")
                            .width(280.0)
                            .selected_text(form.template.clone())
                            .show_ui(ui, |ui| {
                                for (name, blurb) in &self.templates {
                                    ui.selectable_value(&mut form.template, name.clone(), name)
                                        .on_hover_text(blurb);
                                }
                            });
                        ui.end_row();
                    }
                    if self.examples_optional {
                        ui.label("Scripts");
                        ui.checkbox(&mut form.examples, "Include example scripts").on_hover_text(
                            "ready-made Lua to read and reuse: character controllers, cameras, an \
                             RTS kit, a fighter. The starter camera's script is always included",
                        );
                        ui.end_row();
                    }
                });
                // The blurb under the picker rather than only in a tooltip: it
                // is the one sentence that says what you are about to get.
                if let Some((_, blurb)) =
                    self.templates.iter().find(|(n, _)| *n == form.template)
                {
                    ui.small(blurb.clone());
                }
                // Show exactly where it lands, so there are no surprises.
                if !form.name.trim().is_empty() && !form.location.trim().is_empty() {
                    let dest = PathBuf::from(form.location.trim()).join(form.name.trim());
                    ui.small(format!("will create {}", dest.display()));
                }
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy, look::primary(ui, "Create")).clicked()
                        && self.start_create(&form)
                    {
                        keep = false;
                    }
                    if ui.button(format!("{} Cancel", ico::CLOSE)).clicked() {
                        keep = false;
                    }
                });
            });
            if reveal_loc {
                // A "show in file manager" affordance must never write to disk. Open the
                // folder if it exists, else its parent (so the user can see where it'll
                // land); the folder itself is created only on Create. Don't climb past the
                // parent — silently opening a far-off ancestor (or `/`) for a typo'd path is
                // more confusing than a toast.
                let trimmed = form.location.trim();
                let loc = PathBuf::from(trimmed);
                let target = if trimmed.is_empty() {
                    None
                } else if loc.is_dir() {
                    Some(loc.clone())
                } else {
                    loc.parent().filter(|p| p.is_dir()).map(|p| p.to_path_buf())
                };
                match target {
                    Some(dir) => {
                        if let Err(e) = launch::reveal(&dir) {
                            self.toast = Some((e, true));
                        }
                    }
                    None => {
                        self.toast = Some((
                            format!("{} doesn't exist yet — it'll be created when you click Create", loc.display()),
                            true,
                        ));
                    }
                }
            }
            if keep {
                self.new_project = Some(form);
            }
        }

        ui.separator();
        if self.config.projects.is_empty() {
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new(ico::PROJECTS).size(28.0).weak());
                ui.label("No projects yet.");
                ui.small("Create one above, or add an existing project folder.");
                ui.add_space(10.0);
                ui.label(MULTIPLAYER_LINE);
                ui.hyperlink_to("How: the multiplayer guide", site("projects", MULTIPLAYER_GUIDE_URL));
            });
            return;
        }

        // Precompute per-project upgrade targets so the loop only reads immutably.
        let upgrades: Vec<Option<Install>> =
            self.config.projects.iter().map(|p| self.upgrade_target(p)).collect();
        let mut launch_idx = None;
        let mut remove = None;
        let mut reveal_idx = None;
        let mut upgrade: Option<(usize, Install)> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, p) in self.config.projects.iter().enumerate() {
                look::panel(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(look::section(ui, &p.name));
                            ui.label(look::data(ui, p.path.display().to_string()));
                            let ver = p.engine_version.clone().unwrap_or_else(|| "unpinned".into());
                            let installed = p
                                .engine_version
                                .as_deref()
                                .map(|v| self.installs.iter().any(|i| i.version == v))
                                .unwrap_or(!self.installs.is_empty());
                            // Not installed, but the project carries its own engine.
                            let carried = !installed
                                && p.engine_version.is_some()
                                && self.install_for_project(p).is_some_and(|i| i.is_valid());
                            let (mark, kind) = if !p.exists() {
                                ("folder missing", look::Chip::Bad)
                            } else if installed {
                                ("installed", look::Chip::Good)
                            } else if carried {
                                ("engine bundled with project", look::Chip::Good)
                            } else {
                                ("engine not installed", look::Chip::Warn)
                            };
                            ui.horizontal(|ui| {
                                look::chip(ui, format!("engine {ver}"), look::Chip::Neutral);
                                look::chip(ui, mark, kind);
                            });
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(ico::REMOVE).on_hover_text("remove from Hub (doesn't delete files)").clicked() {
                                remove = Some(idx);
                            }
                            if ui.add_enabled(p.exists(), egui::Button::new(ico::REVEAL))
                                .on_hover_text("show the project folder in your file manager")
                                .clicked()
                            {
                                reveal_idx = Some(idx);
                            }
                            // Greyed, and saying so, from the click until the editor
                            // has the project open: a launch takes seconds, and a
                            // button that looks unpressed gets pressed again.
                            let opening = self.opening.iter().any(|(path, _)| *path == p.path);
                            let label = if opening { format!("{} Opening…", ico::OPEN) } else { format!("{} Open", ico::OPEN) };
                            let open = ui.add_enabled(p.exists() && !opening, egui::Button::new(label).min_size(egui::vec2(84.0, 0.0)));
                            let open = if opening { open.on_disabled_hover_text("the editor is opening this project") } else { open };
                            if open.clicked() {
                                launch_idx = Some(idx);
                            }
                            if let Some(target) = &upgrades[idx]
                                && p.exists()
                                // "⬆ 0.22.1" was a bare number on a screen with three
                                // different things numbered the same way. Name the one it
                                // means.
                                && ui
                                    .add_enabled(!busy, egui::Button::new(format!("{} Engine {}", ico::UPGRADE, target.version)))
                                    .on_hover_text("migrate this project to the newer installed engine")
                                    .clicked()
                            {
                                upgrade = Some((idx, target.clone()));
                            }
                        });
                    });
                });
                ui.add_space(6.0);
            }
        });
        if let Some(idx) = launch_idx {
            self.launch_project(idx);
        }
        if let Some(idx) = reveal_idx
            && let Some(p) = self.config.projects.get(idx)
            && let Err(e) = launch::reveal(&p.path)
        {
            self.toast = Some((e, true));
        }
        if let Some((idx, target)) = upgrade {
            self.start_upgrade(idx, &target);
        }
        if let Some(idx) = remove {
            let path = self.config.projects[idx].path.clone();
            self.config.remove_project(&path);
            self.save();
        }
    }

    /// Versions, and what each one was. A list on the left, the selected release's
    /// notes on the right.
    ///
    /// The notes are the point. A version as a number, a date and an Install button
    /// tells somebody deciding whether to upgrade precisely nothing. They ship in the
    /// manifest (`docs/releases/vX.Y.Z.md`, embedded at publish time), so every release
    /// explains itself here, including the ones already installed.
    fn installs_tab(&mut self, ui: &mut egui::Ui) {
        let all_count = self.version_rows().len();
        let rows = self.shown_version_rows();

        // Default the selection to the newest version there is. Somebody opening this
        // tab is nearly always asking about the newest release, and an empty right-hand
        // pane on arrival would make the notes look like something you have to hunt for.
        if self.selected_version.as_ref().is_none_or(|v| !rows.iter().any(|r| &r.version == v)) {
            self.selected_version = rows.first().map(|r| r.version.clone());
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(look::section(ui, "Engine versions"));
            let loading = matches!(self.manifest, ManifestState::Loading(_));
            if ui
                .add_enabled(!loading, egui::Button::new(format!("{} Check for versions", ico::REFRESH)))
                .clicked()
            {
                self.start_manifest_fetch();
            }
            if loading {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(6.0);
                // What this list holds, which the Settings toggle decides.
                let shows = if self.config.settings.beta_updates { "stable + beta" } else { "stable only" };
                look::chip(ui, shows, look::Chip::Neutral);
            });
        });
        // say which versions these are. "Engine versions" alone left the reader to work out
        // that the Hub is not in this list and does not update from it — and the Hub's own
        // updates arrive as a banner, from the same release, wearing the same number.
        ui.small(egui::RichText::new(
            "The engine your projects run. The Hub updates itself, separately from this list.",
        ).weak());

        // A running install job, above the split so it stays put while you browse.
        if let Some(job) = &self.job {
            ui.add_space(2.0);
            ui.small(format!("installing {} — {}", job.version, job.line));
            ui.add(egui::ProgressBar::new(job.frac).desired_height(6.0));
        }
        if let ManifestState::Error(e) = &self.manifest {
            ui.colored_label(signal::BAD, format!("{} could not load versions: {e}", ico::WARN));
        }
        ui.add_space(6.0);

        if all_count > 0 {
            let (mut show, mut order) = (self.config.settings.version_show, self.config.settings.version_order);
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("version-show")
                    .selected_text(show.label())
                    .show_ui(ui, |ui| {
                        for v in crate::config::VersionShow::ALL {
                            ui.selectable_value(&mut show, v, v.label());
                        }
                    });
                egui::ComboBox::from_id_salt("version-order")
                    .selected_text(order.label())
                    .show_ui(ui, |ui| {
                        for v in crate::config::VersionOrder::ALL {
                            ui.selectable_value(&mut order, v, v.label());
                        }
                    });
                if rows.len() != all_count {
                    ui.weak(egui::RichText::new(format!("{} of {all_count}", rows.len())).small());
                }
            });
            if (show, order) != (self.config.settings.version_show, self.config.settings.version_order) {
                self.config.settings.version_show = show;
                self.config.settings.version_order = order;
                self.save();
            }
            ui.add_space(4.0);
            if rows.is_empty() {
                ui.label("No versions match. Choose “All versions” to see every one.");
                return;
            }
        }

        if rows.is_empty() {
            ui.label(match self.manifest {
                ManifestState::Loading(_) => "fetching the version list…",
                _ => "No versions yet — check for versions to see what there is to install.",
            });
            return;
        }

        // Actions are collected and applied after the panes: every one of them mutates
        // `self`, and the panes are holding a borrow of the row list built from it.
        let mut to_install: Option<(String, crate::releases::Artifact)> = None;
        let mut set_default: Option<String> = None;
        let mut uninstall: Option<Install> = None;
        let mut reveal: Option<PathBuf> = None;
        let mut select: Option<String> = None;

        let newest_installed =
            self.installs.iter().map(|i| crate::releases::version_key(&i.version)).max();
        let selected = self.selected_version.clone().unwrap_or_default();
        let busy = self.job.is_some();

        // Two columns, hand-allocated rather than an egui SidePanel: a panel wants to be
        // a child of a window or another panel, and this is already inside the tab body.
        //
        // The list takes a quarter of the tab rather than a fixed 196 px. At 196 the
        // column was narrower than the thing it lists on a wide window — a stripe of
        // version numbers pinned to the edge with the notes sprawling beside it — and on
        // a narrow one the state word wrapped under the date. A share of the width reads
        // as a column at any size. The bounds stop it becoming a stripe on an ultrawide
        // or eating the notes on a small window.
        let split_height = ui.available_height();
        let list_w = (ui.available_width() * 0.26).clamp(220.0, 320.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(list_w, split_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                egui::ScrollArea::vertical().id_salt("version-list").show(ui, |ui| {
                    for r in &rows {
                        // "new" means a new engine. A Hub-only release is newer than
                        // everything installed and still has nothing in it for this list.
                        let is_new = !r.hub_only
                            && newest_installed
                                .as_ref()
                                .is_some_and(|n| crate::releases::version_key(&r.version) > *n);

                        // One row, one hit target: the whole card takes the click —
                        // full column width, both lines, and the padding — rather than
                        // a `selectable_label` the width of the text "0.21.0" with dead
                        // space around it that looks clickable and isn't.
                        let row_h = if r.title.is_empty() { 42.0 } else { 46.0 };
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), row_h),
                            egui::Sense::click(),
                        );
                        let active = r.version == selected;
                        if active || resp.hovered() {
                            let v = ui.visuals();
                            ui.painter().rect_filled(
                                rect,
                                4.0,
                                if active { v.selection.bg_fill } else { v.widgets.hovered.bg_fill },
                            );
                        }
                        let inner_rect = rect.shrink2(egui::vec2(8.0, 5.0));
                        let mut inner = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(inner_rect)
                                .layout(egui::Layout::top_down(egui::Align::Min)),
                        );
                        // Nothing in a row draws outside it: a dev build's long
                        // version once pushed its chips across the notes beside
                        // the list.
                        inner.set_clip_rect(inner_rect.intersect(ui.clip_rect()));
                        // The chips first, from the right edge, and the version in
                        // what is left, cut short with "…" (and whole on hover)
                        // when that is not enough.
                        inner.allocate_ui_with_layout(
                            egui::vec2(inner_rect.width(), 20.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if r.beta {
                                look::chip(ui, "beta", look::Chip::Warn);
                            }
                            // words, not glyphs. The Hub ships egui's default fonts, which
                            // have no ● and no ✔ — both draw as an empty box, and a list of
                            // empty boxes is worse than no marker at all. "installed" also
                            // needs no legend.
                            if r.is_default {
                                look::chip(ui, "default", look::Chip::On);
                            } else if r.installed.is_some() {
                                look::chip(ui, "installed", look::Chip::Neutral);
                            } else if is_new {
                                look::chip(ui, "new", look::Chip::Good);
                            } else if r.hub_only {
                                ui.label(look::fine(ui, "Hub only"));
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        look::data(ui, &r.version)
                                            .size(ui.style().text_styles[&egui::TextStyle::Body].size),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            });
                            },
                        );
                        // The release name, which the column had no room for before — it is
                        // what somebody actually remembers a version by.
                        inner.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if !r.title.is_empty() {
                                ui.weak(egui::RichText::new(format!("“{}”", r.title)).small());
                            }
                            if !r.date.is_empty() {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.weak(egui::RichText::new(&r.date).small());
                                    },
                                );
                            }
                        });
                        if resp.clicked() {
                            select = Some(r.version.clone());
                        }
                        ui.add_space(2.0);
                    }
                });
                },
            );
            ui.separator();
            ui.vertical(|ui| {
            let Some(r) = rows.iter().find(|r| r.version == selected) else { return };
            // A right margin, so a heading or a wrapped line never runs into the edge
            // of the window.
            ui.set_max_width((ui.available_width() - 8.0).max(120.0));

            ui.horizontal(|ui| {
                ui.label(look::title(ui, &r.version));
                if !r.title.is_empty() {
                    ui.label(look::title(ui, format!("“{}”", r.title)).color(look::token(ui, |t| t.dim)));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(6.0);
                    if !r.date.is_empty() {
                        ui.label(look::data(ui, &r.date));
                    }
                });
            });

            // say it before the install button, not in the notes below it. v0.22.1's notes
            // did say the engine was unchanged — in an "Upgrading" section under several
            // screens of Hub changes, directly contradicted by the Install button at the
            // top of the same pane. One line, where the decision is actually made.
            if r.hub_only {
                ui.add_space(4.0);
                ui.small(egui::RichText::new(match self.engine_behind(&r.version) {
                    Some(v) => format!(
                        "A Hub release — the engine in it is the same one as {v}, so installing it changes nothing about how your projects run."
                    ),
                    None => "A Hub release — it changed the Hub, not the engine.".to_string(),
                }).weak());
            }

            // Buttons you can HIT. These were egui's defaults — text plus a few pixels of
            // padding, so "Install" was a ~60×20 target for the primary action of the
            // whole tab. A minimum size makes every one of them a deliberate object
            // rather than a word with a box round it, and the row gets breathing space
            // above and below so it stops reading as part of the heading.
            // A broken install is a sentence, not a chip wedged between two buttons. On
            // its own line it reads; inline it looked like a third control.
            if let Some(inst) = &r.installed
                && !inst.is_valid()
            {
                ui.add_space(6.0);
                ui.colored_label(
                    signal::BAD,
                    format!("{} this install is incomplete — uninstall it and install it again", ico::WARN),
                );
            }

            ui.add_space(8.0);
            let btn = |ui: &mut egui::Ui, label: String| {
                ui.add_sized([132.0, 30.0], egui::Button::new(label))
            };
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                match (&r.installed, &r.artifact) {
                    (Some(inst), _) => {
                        if !r.is_default && btn(ui, format!("{} Set default", ico::STAR)).clicked() {
                            set_default = Some(r.version.clone());
                        }
                        if btn(ui, format!("{} Show files", ico::REVEAL))
                            .on_hover_text("show this install in your file manager")
                            .clicked()
                        {
                            reveal = Some(inst.path.clone());
                        }
                        if btn(ui, format!("{} Uninstall", ico::REMOVE)).clicked() {
                            uninstall = Some(inst.clone());
                        }
                    }
                    (None, Some(art)) => {
                        if ui
                            .add_enabled_ui(!busy, |ui| {
                                ui.add_sized([132.0, 30.0], look::primary(ui, format!("{} Install", ico::INSTALL)))
                            })
                            .inner
                            .clicked()
                        {
                            to_install = Some((r.version.clone(), art.clone()));
                        }
                        ui.weak(format!("{:.0} MB download", art.size as f64 / 1_048_576.0));
                    }
                    (None, None) => {
                        ui.small(format!(
                            "{} no build for {} in this release",
                            ico::WARN,
                            crate::releases::platform_target()
                        ));
                    }
                }
            });
            ui.add_space(4.0);

            ui.add_space(6.0);
            ui.separator();

            // Looked up now rather than carried on every row: the rows are rebuilt every
            // frame and the notes are a few KB each, so copying all of them to draw one
            // was ~240 KB per frame of pure waste.
            let notes = match &self.manifest {
                ManifestState::Loaded(m) => m.release(&r.version).map(|x| x.notes.as_str()),
                _ => None,
            }
            .unwrap_or("");
            egui::ScrollArea::vertical().id_salt(("notes", &r.version)).show(ui, |ui| {
                if notes.trim().is_empty() {
                    ui.add_space(10.0);
                    // Honest about why rather than silent: the six earliest releases
                    // predate release notes entirely, and a blank pane reads as a Hub
                    // that failed to load something.
                    ui.weak("No release notes for this version.");
                    if !r.notes_url.is_empty() {
                        ui.add_space(4.0);
                        ui.hyperlink_to(
                            format!("{} the release page", ico::GLOBE),
                            r.notes_url.clone(),
                        );
                    }
                } else {
                    crate::notes::render(ui, notes);
                    if !r.notes_url.is_empty() {
                        ui.add_space(10.0);
                        ui.hyperlink_to(
                            format!("{} this release on the web", ico::GLOBE),
                            r.notes_url.clone(),
                        );
                    }
                    ui.add_space(12.0);
                }
            });
            });
        });

        if let Some(v) = select {
            self.selected_version = Some(v);
        }
        if let Some(v) = set_default {
            self.config.settings.default_version = Some(v);
            self.save();
        }
        if let Some(p) = reveal
            && let Err(e) = launch::reveal(&p)
        {
            self.toast = Some((e, true));
        }
        if let Some(i) = uninstall {
            let _ = std::fs::remove_dir_all(&i.path);
            if self.config.settings.default_version.as_deref() == Some(i.version.as_str()) {
                self.config.settings.default_version = None;
            }
            self.rescan_installs();
            self.save();
            self.toast = Some((format!("uninstalled {}", i.version), false));
        }
        if let Some((v, art)) = to_install {
            self.start_install(v, art);
        }
    }

    /// What the engine is working on, working towards, and just shipped.
    ///
    /// Release notes answer "what changed in 0.22.0". They cannot answer "is this thing
    /// alive and where is it going", which is what somebody deciding whether to build on
    /// an engine wants to know, and which they would otherwise go looking for on a
    /// website. It rides `releases.json`, so it costs no extra request and reads from
    /// cache with the network off.
    fn news_tab(&mut self, ui: &mut egui::Ui) {
        let news = match &self.manifest {
            ManifestState::Loaded(m) => m.news.clone(),
            _ => String::new(),
        };
        let latest = self.newest_release().map(|r| {
            (r.version.clone(), r.title.clone(), r.hub_artifact_here().is_some())
        });
        let installed_latest = latest.as_ref().is_some_and(|(v, _, _)| {
            self.installs.iter().any(|i| &i.version == v)
        });
        let mut go_installs = false;

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(look::section(ui, "What's happening"));
            let loading = matches!(self.manifest, ManifestState::Loading(_));
            if ui
                .add_enabled(!loading, egui::Button::new(format!("{} Refresh", ico::REFRESH)))
                .clicked()
            {
                self.start_manifest_fetch();
            }
            if loading {
                ui.spinner();
            }
        });
        ui.add_space(8.0);

        egui::ScrollArea::vertical().id_salt("news").show(ui, |ui| {
            ui.set_max_width((ui.available_width() - 8.0).max(200.0));

            // The latest release as a card at the top, with the one action that follows
            // from reading about it. News that tells you a version exists and then makes
            // you find the Installs tab yourself is news that wasted your time.
            if let Some((version, title, _)) = &latest {
                look::panel(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width() - 16.0);
                    ui.label(look::label(ui, "Latest release"));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(look::title(ui, format!("Floptle {version}")));
                        if !title.is_empty() {
                            ui.label(look::title(ui, format!("“{title}”")).color(look::token(ui, |t| t.dim)));
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                        if installed_latest {
                            ui.weak("This is the newest release, and you have it.");
                        } else if ui
                            .add_sized([176.0, 32.0], look::primary(ui, format!("{} Get {version}", ico::INSTALL)))
                            .clicked()
                        {
                            go_installs = true;
                        }
                        if ui.add_sized([148.0, 32.0], egui::Button::new("Read the notes")).clicked()
                        {
                            go_installs = true;
                        }
                    });
                });
                ui.add_space(12.0);
            }

            if news.trim().is_empty() {
                // Honest about which of the two it is. A Hub that has never reached the
                // network and one whose manifest predates this field look identical from
                // here, and only the first is worth acting on.
                ui.weak(match self.manifest {
                    ManifestState::Loaded(_) => {
                        "No news in this version list yet — it arrives with the next release."
                    }
                    ManifestState::Loading(_) => "fetching…",
                    _ => "Couldn't reach the version list, so there's no news to show.",
                });
                ui.add_space(8.0);
                ui.hyperlink_to(format!("{} releases on the web", ico::GLOBE), RELEASES_URL);
            } else {
                crate::notes::render(ui, &news);
            }

            ui.add_space(16.0);
            ui.separator();
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                ui.hyperlink_to(format!("{} All releases", ico::GLOBE), RELEASES_URL);
                ui.hyperlink_to(format!("{} Documentation", ico::BOOK), DOCS_URL);
                ui.hyperlink_to(format!("{} Report a problem", ico::BUG), ISSUES_URL);
                ui.hyperlink_to("Support Floptle", site("news", floptle_brand::SUPPORT_URL));
            });
            ui.add_space(12.0);
        });

        if go_installs {
            if let Some((v, _, _)) = latest {
                self.selected_version = Some(v);
            }
            self.tab = Tab::Installs;
        }
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().id_salt("settings").auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width((ui.available_width() - 8.0).max(200.0));
            self.settings_body(ui);
        });
    }

    /// The theme picker, shared with the editor: choosing here changes an open
    /// editor too, within a second.
    fn appearance_section(&mut self, ui: &mut egui::Ui) {
        use floptle_theme::host::Request;
        look::panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for r in self.themes.settings_ui(ui, false) {
                match r {
                    // The Hub has no file pickers: a theme arrives by being dropped
                    // on the window, or put in the folder.
                    Request::Import => {
                        self.themes.settings.notice = Some((
                            "Drop a .floptletheme file on this window to add it, or put it in the themes folder.".into(),
                            false,
                        ));
                    }
                    Request::Export(id) => {
                        let dir = directories::UserDirs::new()
                            .and_then(|u| u.download_dir().map(|d| d.to_path_buf()))
                            .unwrap_or_else(|| self.paths.data.clone());
                        let dest = dir.join(format!("{id}.{}", floptle_theme::source::EXTENSION));
                        self.themes.export_to(&id, &dest);
                    }
                    Request::PickImage(_) => {
                        self.themes.settings.notice = Some((
                            "Pictures are added in the editor's theme editor (Edit ⏵ Preferences).".into(),
                            false,
                        ));
                    }
                    Request::OpenFolder(d) => {
                        if let Err(e) = launch::reveal(&d) {
                            self.toast = Some((e, true));
                        }
                    }
                }
            }
        });
    }

    fn settings_body(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        self.account_section(ui);
        ui.add_space(12.0);
        self.appearance_section(ui);
        ui.add_space(12.0);
        ui.label(look::label(ui, "Engine and downloads"));
        let mut changed = false;
        let mut reveal_data = false;
        egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
            ui.label("Beta updates");
            changed |= ui
                .checkbox(&mut self.config.settings.beta_updates, "Enable beta updates")
                .on_hover_text("List beta releases beside the stable ones, and offer a newer beta as an update — for the engine and for the Hub")
                .changed();
            ui.end_row();

            ui.label("Manifest URL");
            changed |= ui.text_edit_singleline(&mut self.config.settings.manifest_url).changed();
            ui.end_row();

            ui.label("Install ping");
            ui.vertical(|ui| {
                let r = ui.checkbox(&mut self.config.settings.install_ping, "Send an anonymous daily install ping");
                if r.changed() {
                    changed = true;
                    // Off means no request, and no id left on this machine.
                    if !self.config.settings.install_ping {
                        crate::ping::forget(&self.paths);
                    }
                }
                ui.small(crate::ping::NOTICE);
                ui.hyperlink_to("What is sent", site("settings", crate::ping::PRIVACY_URL));
            });
            ui.end_row();

            ui.label("Account (auth) URL");
            let r = ui.text_edit_singleline(&mut self.config.settings.auth_base_url);
            changed |= r.changed();
            r.on_hover_text("fopull.com in production; point at a dev instance to test sign-in");
            ui.end_row();

            ui.label("Default engine");
            let cur = self.config.settings.default_version.clone().unwrap_or_default();
            egui::ComboBox::from_id_salt("default-version")
                .selected_text(if cur.is_empty() { "(none)".into() } else { cur })
                .show_ui(ui, |ui| {
                    for i in &self.installs {
                        if ui
                            .selectable_label(self.config.settings.default_version.as_deref() == Some(i.version.as_str()), &i.version)
                            .clicked()
                        {
                            self.config.settings.default_version = Some(i.version.clone());
                            changed = true;
                        }
                    }
                });
            ui.end_row();

            ui.label("New-project folder");
            let mut dir = self.config.settings.projects_dir.clone().unwrap_or_default();
            if ui.text_edit_singleline(&mut dir).changed() {
                self.config.settings.projects_dir = Some(dir);
                changed = true;
            }
            ui.end_row();

            ui.label("Auth token (session)");
            ui.add(egui::TextEdit::singleline(&mut self.token).password(true).hint_text("for a private repo — not saved"));
            ui.end_row();

            ui.label("Data folder");
            ui.horizontal(|ui| {
                ui.small(self.paths.data.display().to_string());
                if ui.small_button(ico::REVEAL).on_hover_text("open the Hub data folder").clicked() {
                    reveal_data = true;
                }
            });
            ui.end_row();
        });
        if changed {
            self.save();
        }
        if reveal_data && let Err(e) = launch::reveal(&self.paths.data) {
            self.toast = Some((e, true));
        }
        ui.separator();
        ui.small("Token is used only this session (a keyring store is a later hardening step). Point the manifest URL at a local releases.json to test against a locally-packaged bundle.");
    }

    fn about_tab(&mut self, ui: &mut egui::Ui) {
        ui.add_space(10.0);
        ui.vertical_centered(|ui| {
            // The logo — white line art, so it wants the dark ground the Hub has.
            // The lockup, on the ground with its glow (contract §5).
            let size = egui::vec2(150.0, 180.0);
            let id = BrandTexture::at(&mut self.logo, ui.ctx(), "floptle-lockup", floptle_brand::LOCKUP_PNG, size);
            let (r, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            look::glow(ui, r, 0.9);
            ui.painter().image(id, r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), look::token(ui, |t| t.text));
            ui.add_space(6.0);
            ui.label(look::title(ui, "Floptle Hub"));
            let v = env!("CARGO_PKG_VERSION");
            ui.label(look::data(ui, if v == "0.0.0" { "dev build".to_string() } else { format!("version {v}") }));
            ui.label(look::data(ui, format!("platform {}", crate::releases::platform_target())).color(look::token(ui, |t| t.dim)));
        });
        ui.add_space(8.0);

        // whether this HUB is current, answered plainly. "version 0.21.1" alone is a fact
        // nobody can act on — it only means something next to the version that exists.
        let update = self.hub_update_available();
        let mut go: Option<crate::releases::Artifact> = None;
        look::panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            match (&update, Self::hub_version()) {
                (None, Some(_)) => match self.manifest {
                    ManifestState::Loaded(_) => {
                        ui.horizontal(|ui| {
                            ui.colored_label(signal::GOOD, ico::OK);
                            ui.label("This is the newest Hub.");
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(4.0);
                                if ui.small_button(format!("{} Check again", ico::REFRESH)).clicked() {
                                    self.start_manifest_fetch();
                                }
                            });
                        });
                    }
                    _ => {
                        ui.horizontal(|ui| {
                            ui.small("haven't been able to check for a newer Hub yet");
                            if ui.small_button(format!("{} Check now", ico::REFRESH)).clicked() {
                                self.start_manifest_fetch();
                            }
                        });
                    }
                },
                (None, None) => {
                    ui.small("A dev build never updates itself — cargo owns this binary.");
                }
                (Some(r), _) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(look::section(ui, format!("Hub {} is available", r.version)));
                        if !r.title.is_empty() {
                            ui.label(egui::RichText::new(format!("“{}”", r.title)).weak());
                        }
                        match (crate::selfupdate::can_self_update(), &self.hub_update_job) {
                            (_, Some(job)) => {
                                ui.small(&job.line);
                                ui.add(egui::ProgressBar::new(job.frac).desired_width(140.0).desired_height(8.0));
                            }
                            (Ok(_), None) => {
                                if ui.add(look::primary(ui, "Update and restart")).clicked()
                                    && let Some(a) = r.hub_artifact_here().cloned()
                                {
                                    go = Some(a);
                                }
                            }
                            (Err(b), None) => {
                                ui.small(b.message());
                                ui.hyperlink_to("download it", RELEASES_URL);
                            }
                        }
                    });
                    if !r.notes.trim().is_empty() {
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical().max_height(220.0).id_salt("hub-update-notes").show(
                            ui,
                            |ui| crate::notes::render(ui, &r.notes),
                        );
                    }
                }
            }
        });
        if let Some(a) = go {
            self.start_hub_update(a);
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);

        egui::Grid::new("about-links").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
            ui.label(format!("{} Website", ico::GLOBE));
            ui.hyperlink_to(WEBSITE_URL, site("about", WEBSITE_URL));
            ui.end_row();

            ui.label(format!("{} Support Floptle", ico::STAR));
            ui.hyperlink_to("fopull.com/support", site("about", floptle_brand::SUPPORT_URL));
            ui.end_row();

            ui.label(format!("{} Source code", ico::BOOK));
            ui.hyperlink_to(REPO_URL, REPO_URL);
            ui.end_row();

            ui.label(format!("{} Downloads", ico::INSTALLS));
            ui.hyperlink_to(RELEASES_URL, RELEASES_URL);
            ui.end_row();

            ui.label(format!("{} Report an issue", ico::BUG));
            ui.hyperlink_to(ISSUES_URL, ISSUES_URL);
            ui.end_row();
        });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        ui.vertical_centered(|ui| {
            ui.label(MULTIPLAYER_LINE);
            ui.hyperlink_to("The multiplayer guide", site("about", MULTIPLAYER_GUIDE_URL));
            ui.add_space(4.0);
            ui.small("Floptle is open source. Contributions, bug reports, and ideas are welcome.");
            ui.small("Built with Rust, wgpu, and egui.");
            ui.add_space(4.0);
            ui.small(format!("© 2026 {COMPANY}. All rights reserved."));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::pin_engine_version;
    use super::{rewritten_files, support_note_due, upgrade_summary};

    /// **The support line shows once a month at most.** Never shown, it is
    /// due; shown 29 days ago, not; 30, again.
    #[test]
    fn the_support_line_shows_once_a_month_at_most() {
        assert!(support_note_due(None, 20_000));
        assert!(!support_note_due(Some(20_000), 20_000));
        assert!(!support_note_due(Some(20_000), 20_029));
        assert!(support_note_due(Some(20_000), 20_030));
    }

    /// **An upgrade names the files it rewrote.** A migration that rewrote
    /// every effect in a project said only "project upgraded", and the files
    /// turned up changed in version control with nothing to say why.
    #[test]
    fn an_upgrade_names_the_files_it_rewrote() {
        let out = "pinned script_vec3 to exact\nrewrote vfx/Old.vfx.ron (its format changed)\n\
                   migrated 1 effect(s) in /p; 38 already current, left as they were\n";
        assert_eq!(rewritten_files(out), vec!["vfx/Old.vfx.ron".to_string()]);
        assert_eq!(upgrade_summary(&[]), "project upgraded; no files rewritten");
        assert_eq!(upgrade_summary(&rewritten_files(out)), "project upgraded; rewrote 1 file: vfx/Old.vfx.ron");
        let many: Vec<String> = (0..6).map(|i| format!("vfx/{i}.vfx.ron")).collect();
        assert!(upgrade_summary(&many).ends_with("vfx/3.vfx.ron and 2 more"), "{}", upgrade_summary(&many));
    }

    /// **The Installs list shows what its two dropdowns say, in their order.**
    #[test]
    fn the_installs_filter_shows_and_orders_what_it_says() {
        use super::*;
        use crate::config::{VersionOrder, VersionShow};
        let row = |v: &str, installed: bool, beta: bool| VersionRow {
            version: v.into(),
            date: String::new(),
            title: String::new(),
            notes_url: String::new(),
            artifact: None,
            installed: installed.then(|| Install { version: v.into(), path: format!("/v/{v}").into() }),
            is_default: false,
            hub_only: false,
            beta,
        };
        // Newest first, as version_rows makes them.
        let rows = || {
            vec![
                row("0.3.0-rc1", false, true),
                row("0.2.0", true, false),
                row("0.1.1", false, false),
                row("0.1.0", true, false),
            ]
        };
        let names = |r: Vec<VersionRow>| r.into_iter().map(|r| r.version).collect::<Vec<_>>();
        // 0.1.0 arrived after 0.2.0.
        let at = |i: &Install| {
            let secs = if i.version == "0.1.0" { 200 } else { 100 };
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        };
        let shown = |show, order| names(shown_rows(rows(), show, order, at));
        assert_eq!(shown(VersionShow::All, VersionOrder::Newest), ["0.3.0-rc1", "0.2.0", "0.1.1", "0.1.0"]);
        assert_eq!(shown(VersionShow::All, VersionOrder::Oldest), ["0.1.0", "0.1.1", "0.2.0", "0.3.0-rc1"]);
        assert_eq!(shown(VersionShow::Installed, VersionOrder::Newest), ["0.2.0", "0.1.0"]);
        assert_eq!(shown(VersionShow::NotInstalled, VersionOrder::Newest), ["0.3.0-rc1", "0.1.1"]);
        assert_eq!(shown(VersionShow::Stable, VersionOrder::Oldest), ["0.1.0", "0.1.1", "0.2.0"]);
        assert_eq!(shown(VersionShow::Beta, VersionOrder::Newest), ["0.3.0-rc1"]);
        assert_eq!(
            shown(VersionShow::All, VersionOrder::RecentlyInstalled),
            ["0.1.0", "0.2.0", "0.3.0-rc1", "0.1.1"],
            "installed first, most recent at the top; the rest newest first"
        );
    }

    /// **A filter name from a later Hub does not cost the user their settings.**
    #[test]
    fn an_unknown_installs_filter_reads_as_the_default() {
        let s: crate::config::Settings =
            serde_json::from_str(r#"{ "version_show": "pinned", "version_order": "by_size", "beta_updates": true }"#).unwrap();
        assert_eq!(s.version_show, crate::config::VersionShow::All);
        assert_eq!(s.version_order, crate::config::VersionOrder::Newest);
        assert!(s.beta_updates);
    }

    /// Render the Installs tab to a PNG so a layout change can be looked at.
    ///
    /// Ignored: it needs a GPU, and CI has none. Run it —
    /// `cargo test -p floptle-hub -- --ignored --nocapture` — and open the path it
    /// prints. The same rule as the render crate's `*_probe` examples: a visual change
    /// that was only reasoned about is a visual change that was not checked.
    #[test]
    #[ignore = "renders a PNG for eyeballing; needs a GPU"]
    fn snapshot_the_installs_tab() {
        use super::*;

        // A manifest with the real v0.21.0 notes, so the snapshot shows what a release
        // actually looks like rather than filler that happens to fit.
        let notes = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/releases/v0.21.0.md"),
        )
        .unwrap();
        let body = notes.split_once('\n').map(|(_, b)| b.trim_start()).unwrap_or("").to_string();

        let build = |selected: &str| {
            let tmp = tempfile::tempdir().unwrap();
            let mut app = HubApp::new(Paths::at(tmp.path()));
            let mut m = Manifest { schema: 1, ..Default::default() };
            // 0.21.1 is HUB-only on purpose: the "Hub only" chip and the line that tells you
            // which engine is really in it are the whole point of this snapshot.
            // 0.22.0-rc12 is a beta, listed because the toggle is on below: its chip sits
            // beside "new" on the longest version string a release candidate carries.
            for (v, date, title) in [
                ("0.22.0-rc12", "2026-08-04", "Next Up"),
                ("0.21.1", "2026-08-03", "Front Page"),
                ("0.21.0", "2026-08-03", "Who's Playing"),
                ("0.20.0", "2026-08-02", "Say It Simply"),
                ("0.19.2", "2026-07-31", "Stay Put"),
                ("0.19.1", "2026-07-31", "Say Which"),
            ] {
                m.versions.push(crate::releases::ReleaseInfo {
                    version: v.into(),
                    channel: if v.contains('-') { "beta" } else { "stable" }.into(),
                    date: date.into(),
                    notes_url: format!("https://example.invalid/v{v}"),
                    title: title.into(),
                    changed: if v == "0.21.1" {
                        vec!["hub".into()]
                    } else {
                        vec!["engine".into(), "hub".into()]
                    },
                    notes: if v == "0.21.0" { body.clone() } else { String::new() },
                    artifacts: [(
                        crate::releases::platform_target(),
                        crate::releases::Artifact {
                            url: "u".into(),
                            sha256: "s".into(),
                            size: 13_400_000,
                        },
                    )]
                    .into_iter()
                    .collect(),
                    hub_artifacts: Default::default(),
                });
            }
            app.manifest = ManifestState::Loaded(m);
            app.installs =
                vec![Install { version: "0.20.0".into(), path: tmp.path().join("versions/0.20.0") }];
            app.config.settings.default_version = Some("0.20.0".into());
            app.config.settings.beta_updates = true;
            app.selected_version = Some(selected.to_string());
            // The temp dir has to outlive the render — the paths are read while drawing.
            (app, tmp)
        };

        // Both halves of the tab: a release you could install, one you already have (whose
        // buttons and empty-notes state are a different screen entirely), and a Hub-only
        // one, which has to explain itself before you reach the Install button.
        for (which, selected) in [("new", "0.21.0"), ("installed", "0.20.0"), ("hub-only", "0.21.1")]
        {
            let (mut app, _tmp) = build(selected);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(960.0, 620.0))
                .build_ui(move |ui| app.installs_tab(ui));
            harness.run();
            let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../target/installs-tab-{which}.png"));
            std::fs::create_dir_all(out.parent().unwrap()).unwrap();
            harness.render().expect("no GPU?").save(&out).unwrap();
            println!("wrote {}", out.display());
        }

        // Local dev builds have the longest versions there are, in a window as narrow
        // as the list column gets: their chips once ran across the notes beside the
        // list. Shown through the filter, installed only, so the filter row is in the
        // picture too.
        {
            let (mut app, tmp) = build("0.21.0");
            for v in ["0.118.3-dev.1643.abc7ce3", "0.118.3-dev.1642.5267fe2", "0.118.3-dev.1635.402b2da"] {
                app.installs.push(Install { version: v.into(), path: tmp.path().join("versions").join(v) });
            }
            app.config.settings.version_show = crate::config::VersionShow::Installed;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(880.0, 520.0))
                .build_ui(move |ui| app.installs_tab(ui));
            harness.run();
            let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/installs-tab-dev-builds.png");
            harness.render().expect("no GPU?").save(&out).unwrap();
            println!("wrote {}", out.display());
        }

        // The News tab, with the real docs/news.md — so the snapshot shows the page
        // somebody will actually read, and the 📰 in the tab strip gets looked at. The
        // Hub's fonts have holes in them and a tofu box passes every non-visual test
        // there is: right layout, right string, rectangular pixels.
        {
            let (mut app, _tmp) = build("0.21.0");
            let news = std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/news.md"),
            )
            .unwrap_or_default();
            if let ManifestState::Loaded(m) = &mut app.manifest {
                m.news = news;
            }
            app.tab = Tab::News;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(960.0, 720.0))
                .build_ui(move |ui| {
                    // The whole chrome, not just the body: the tab strip is where the new
                    // glyph lives.
                    use eframe::App as _;
                    let mut frame = eframe::Frame::_new_kittest();
                    app.ui(ui, &mut frame);
                });
            harness.run();
            let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/news-tab.png");
            std::fs::create_dir_all(out.parent().unwrap()).unwrap();
            harness.render().expect("no GPU?").save(&out).unwrap();
            println!("wrote {}", out.display());
        }

        // And the About tab, which is where "is this Hub current" gets answered. Needs a
        // release newer than this build carrying a HUB artifact, or the honest answer is
        // "up to date" and the card under test never draws.
        let (mut app, _tmp) = build("0.21.0");
        if let ManifestState::Loaded(m) = &mut app.manifest {
            let mut newer = m.versions[0].clone();
            newer.version = "99.0.0".into();
            newer.title = "Later Than This".into();
            newer.date = "2026-09-01".into();
            newer.hub_artifacts.insert(
                crate::releases::platform_target(),
                crate::releases::Artifact { url: "u".into(), sha256: "s".into(), size: 6_200_000 },
            );
            m.versions.insert(0, newer);
        }
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(960.0, 620.0))
            .build_ui(move |ui| app.about_tab(ui));
        harness.run();
        let out =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/about-update.png");
        harness.render().expect("no GPU?").save(&out).unwrap();
        println!("wrote {}", out.display());
    }

    /// Every view of the Hub, whole window, in a few themes, as PNGs to look at.
    /// `FLOPTLE_HUB_SNAP_THEMES=a,b` picks the themes (default: the brand pair).
    ///
    /// Ignored for the same reason as the snapshot above: it needs a GPU.
    #[test]
    #[ignore = "renders PNGs for eyeballing; needs a GPU"]
    fn snapshot_every_view() {
        use super::*;
        let themes = std::env::var("FLOPTLE_HUB_SNAP_THEMES").unwrap_or_else(|_| "floptle-dark,floptle-light".into());
        for theme in themes.split(',') {
            for (tab, name) in [
                (Tab::Projects, "projects"),
                (Tab::News, "news"),
                (Tab::Installs, "installs"),
                (Tab::Settings, "settings"),
                (Tab::About, "about"),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let cfg = tmp.path().join("cfg");
                std::fs::create_dir_all(&cfg).unwrap();
                floptle_theme::source::save_prefs(&cfg, &floptle_theme::Prefs { theme: theme.into(), ..Default::default() });
                let mut app = HubApp::new(Paths::at(tmp.path()));
                app.themes = floptle_theme::host::Host::load(Some(cfg));
                // Signed out, whatever this machine's keyring holds: a picture
                // for review must not carry somebody's account.
                app.session = None;
                let mut m = Manifest { schema: 1, ..Default::default() };
                for (v, date, title) in [("0.111.0", "2026-10-02", "Make It Yours"), ("0.110.0", "2026-10-01", "Travels Light")] {
                    m.versions.push(crate::releases::ReleaseInfo {
                        version: v.into(),
                        channel: "stable".into(),
                        date: date.into(),
                        notes_url: format!("https://example.invalid/v{v}"),
                        title: title.into(),
                        changed: vec!["engine".into(), "hub".into()],
                        notes: "Themes are files now.\n\n- Pick one in Settings.\n- Share it as a `.floptletheme`.".into(),
                        artifacts: [(
                            crate::releases::platform_target(),
                            crate::releases::Artifact { url: "u".into(), sha256: "s".into(), size: 13_400_000 },
                        )]
                        .into_iter()
                        .collect(),
                        hub_artifacts: Default::default(),
                    });
                }
                m.news = "## Working on\n\nThemes you can share.".into();
                app.manifest = ManifestState::Loaded(m);
                app.installs = vec![Install { version: "0.110.0".into(), path: tmp.path().join("versions/0.110.0") }];
                app.config.settings.default_version = Some("0.110.0".into());
                app.config.projects = vec![
                    Project {
                        name: "Freeflier".into(),
                        path: tmp.path().to_path_buf(),
                        engine_version: Some("0.110.0".into()),
                        last_opened: None,
                    },
                    Project {
                        name: "Solar".into(),
                        path: tmp.path().join("missing"),
                        engine_version: Some("0.109.1".into()),
                        last_opened: None,
                    },
                ];
                app.tab = tab;
                let mut harness = egui_kittest::Harness::builder()
                    .with_size(egui::vec2(980.0, 640.0))
                    .build_ui(move |ui| {
                        use eframe::App as _;
                        let mut frame = eframe::Frame::_new_kittest();
                        app.ui(ui, &mut frame);
                    });
                harness.run();
                let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("../../target/hub-{theme}-{name}.png"));
                std::fs::create_dir_all(out.parent().unwrap()).unwrap();
                harness.render().expect("no GPU?").save(&out).unwrap();
                println!("wrote {}", out.display());
            }
        }
    }

    /// The report, exactly: 0.22.1 changed only the Hub, and the Projects tab offered to
    /// migrate every project onto it as if it were a new engine. The offer has to survive
    /// where it's real (0.21.2 skipped 0.22.0, which was an engine release) and disappear
    /// where it isn't (already on the engine 0.22.1 carries).
    #[test]
    fn a_hub_only_release_is_not_offered_as_a_project_upgrade() {
        use super::*;

        let tmp = tempfile::tempdir().unwrap();
        let mut app = HubApp::new(Paths::at(tmp.path()));
        let mut m = Manifest { schema: 1, ..Default::default() };
        for (v, changed) in [
            ("0.21.2", vec!["engine", "hub"]),
            ("0.22.0", vec!["engine", "hub"]),
            ("0.22.1", vec!["hub"]),
        ] {
            m.versions.push(crate::releases::ReleaseInfo {
                version: v.into(),
                channel: "stable".into(),
                changed: changed.into_iter().map(String::from).collect(),
                date: String::new(),
                notes_url: String::new(),
                title: String::new(),
                notes: String::new(),
                artifacts: Default::default(),
                hub_artifacts: Default::default(),
            });
        }
        app.manifest = ManifestState::Loaded(m);
        app.installs = ["0.21.2", "0.22.1"]
            .into_iter()
            .map(|v| Install { version: v.into(), path: tmp.path().join("versions").join(v) })
            .collect();

        let project = |v: &str| Project {
            name: "p".into(),
            path: tmp.path().to_path_buf(),
            engine_version: Some(v.into()),
            last_opened: None,
        };

        // Behind by a real engine release — 0.22.0 is inside the range, so the jump to
        // 0.22.1 genuinely changes the engine and the offer stands.
        assert_eq!(
            app.upgrade_target(&project("0.21.2")).map(|i| i.version),
            Some("0.22.1".into())
        );
        // Already on the engine 0.22.1 ships. Nothing to do, and the button that said
        // otherwise is what made the version numbers look wrong.
        assert!(app.upgrade_target(&project("0.22.0")).is_none());
        assert!(app.upgrade_target(&project("0.22.1")).is_none());
        // An unpinned project is never migrated by this button.
        assert!(app.upgrade_target(&project_unpinned(tmp.path())).is_none());

        // …and with no manifest (offline, or a first run) it falls back to comparing
        // numbers, exactly as it did before any of this existed.
        app.manifest = ManifestState::Idle;
        assert_eq!(
            app.upgrade_target(&project("0.22.0")).map(|i| i.version),
            Some("0.22.1".into())
        );
    }

    /// **The Installs list, as it was reported.** Ten 0.117.0 release candidates read
    /// rc8, rc7, rc6, rc3, rc22, rc20, rc2, rc19, rc16, rc12 — sorted as text. Newest
    /// first by version, with the stables placed against them; and the beta toggle
    /// decides whether a newer beta is listed and offered at all.
    #[test]
    fn the_installs_list_is_newest_first_and_betas_follow_the_toggle() {
        use super::*;

        let screenshot = [
            "0.117.0-rc8", "0.117.0-rc7", "0.117.0-rc6", "0.117.0-rc3", "0.117.0-rc22",
            "0.117.0-rc20", "0.117.0-rc2", "0.117.0-rc19", "0.117.0-rc16", "0.117.0-rc12",
        ];
        let tmp = tempfile::tempdir().unwrap();
        let mut app = HubApp::new(Paths::at(tmp.path()));
        let mut m = Manifest { schema: 1, ..Default::default() };
        for (v, channel) in [("0.116.1", "stable"), ("0.117.0-rc25", "beta")]
            .into_iter()
            .chain(screenshot.iter().map(|v| (*v, "beta")))
        {
            m.versions.push(crate::releases::ReleaseInfo {
                version: v.into(),
                channel: channel.into(),
                changed: vec!["engine".into(), "hub".into()],
                date: String::new(),
                notes_url: String::new(),
                title: String::new(),
                notes: String::new(),
                artifacts: [(
                    crate::releases::platform_target(),
                    crate::releases::Artifact { url: "u".into(), sha256: "s".into(), size: 1 },
                )]
                .into_iter()
                .collect(),
                hub_artifacts: Default::default(),
            });
        }
        app.manifest = ManifestState::Loaded(m);
        // Installed in the screenshot's order, and sorted the way the disk scan sorts.
        app.installs = screenshot
            .iter()
            .map(|v| Install { version: (*v).into(), path: tmp.path().join("versions").join(v) })
            .collect();
        app.installs.sort_by_key(|i| crate::releases::version_key(&i.version));
        let newest_first = [
            "0.117.0-rc22", "0.117.0-rc20", "0.117.0-rc19", "0.117.0-rc16", "0.117.0-rc12",
            "0.117.0-rc8", "0.117.0-rc7", "0.117.0-rc6", "0.117.0-rc3", "0.117.0-rc2",
        ];
        let rows = |app: &HubApp| app.version_rows().into_iter().map(|r| (r.version, r.beta)).collect::<Vec<_>>();

        // Off: the installed betas stay listed — they are on the disk — and still say
        // they are betas, but rc25, which is not installed, is neither listed nor offered.
        app.config.settings.beta_updates = false;
        let mut want: Vec<(String, bool)> = newest_first.iter().map(|v| (v.to_string(), true)).collect();
        want.push(("0.116.1".into(), false));
        assert_eq!(rows(&app), want);
        assert_eq!(app.update_available().map(|r| r.version), None);
        assert_eq!(app.installs.last().map(|i| i.version.as_str()), Some("0.117.0-rc22"), "the default pick");

        // On: rc25 joins the list at the top and is the update on offer.
        app.config.settings.beta_updates = true;
        want.insert(0, ("0.117.0-rc25".into(), true));
        assert_eq!(rows(&app), want);
        assert_eq!(app.update_available().map(|r| r.version), Some("0.117.0-rc25".into()));
    }

    fn project_unpinned(path: &std::path::Path) -> super::Project {
        super::Project {
            name: "p".into(),
            path: path.to_path_buf(),
            engine_version: None,
            last_opened: None,
        }
    }

    /// The other half of the same bug, and the one that survived it. 0.22.1 taught the
    /// project side not to treat a Hub-only release as a new engine; nothing taught the HUB
    /// side not to treat an engine-only release as a new Hub. One tag builds both binaries,
    /// so `hub_artifacts` is populated on every release, and "is there a bundle above my
    /// version" was the whole test — true on all ~90 releases that scope.json marks
    /// `["engine"]`. Nine of the ten releases before this fix changed zero files under
    /// `crates/floptle-hub`, and every one of them offered a self-update.
    ///
    /// Versions are 99.x: the check compares against the Hub's own compiled-in
    /// version, so anything near the real one stops testing anything the day it is bumped.
    #[test]
    fn an_engine_only_release_is_not_offered_as_a_hub_update() {
        use super::*;

        let bundle = || {
            [(
                crate::releases::platform_target(),
                crate::releases::Artifact { url: "u".into(), sha256: "s".into(), size: 1 },
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
        };
        let app_with = |rels: &[(&str, Vec<&str>)]| {
            let tmp = tempfile::tempdir().unwrap();
            let mut app = HubApp::new(Paths::at(tmp.path()));
            let mut m = Manifest { schema: 1, ..Default::default() };
            for (v, changed) in rels {
                m.versions.push(crate::releases::ReleaseInfo {
                    version: (*v).into(),
                    channel: "stable".into(),
                    changed: changed.iter().map(|c| String::from(*c)).collect(),
                    date: String::new(),
                    notes_url: String::new(),
                    title: String::new(),
                    notes: String::new(),
                    artifacts: bundle(),
                    // The point of the whole test: CI ships one of these on every release.
                    hub_artifacts: bundle(),
                });
            }
            app.manifest = ManifestState::Loaded(m);
            (app, tmp)
        };

        // An engine release, alone. It ships a Hub bundle and it is newer than us, and it
        // is still not an update to the window you are looking at.
        let (app, _t) = app_with(&[("99.1.0", vec!["engine"])]);
        assert_eq!(app.hub_update_available().map(|r| r.version), None);

        // Newest-first, so the engine-only one is hit first: the search has to step past it
        // rather than stop there, or a real Hub fix underneath never gets offered.
        let (app, _t) =
            app_with(&[("99.1.0", vec!["engine"]), ("99.0.0", vec!["engine", "hub"])]);
        assert_eq!(app.hub_update_available().map(|r| r.version), Some("99.0.0".into()));

        // Empty `changed` is the back catalogue — every release published before the field
        // existed. Unknown means both, and reading it as "nothing changed" would quietly
        // strand anyone running one of them.
        let (app, _t) = app_with(&[("99.0.0", vec![])]);
        assert_eq!(app.hub_update_available().map(|r| r.version), Some("99.0.0".into()));

        // A Hub release with no bundle for this platform is still not installable here.
        let (mut app, _t) = app_with(&[("99.0.0", vec!["hub"])]);
        if let ManifestState::Loaded(m) = &mut app.manifest {
            m.versions[0].hub_artifacts.clear();
        }
        assert_eq!(app.hub_update_available().map(|r| r.version), None);
    }

    #[test]
    fn pin_corrects_a_stale_engine_version() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("project.ron");
        // Simulate what an old editor binary wrote: pinned to the workspace 0.0.0.
        let stale = floptle_scene::ProjectConfigDoc {
            engine_version: Some("0.0.0".into()),
            ..floptle_scene::ProjectConfigDoc::default()
        };
        floptle_scene::save_project(&stale, &cfg_path).unwrap();

        // The Hub corrects it to the version it actually installed.
        pin_engine_version(tmp.path(), "0.1.0");
        assert_eq!(
            floptle_scene::load_project(&cfg_path).engine_version.as_deref(),
            Some("0.1.0")
        );
    }

    #[test]
    fn pin_is_a_noop_without_a_config() {
        let tmp = tempfile::tempdir().unwrap();
        // No project.ron — nothing to correct, and nothing is fabricated.
        pin_engine_version(tmp.path(), "0.1.0");
        assert!(!tmp.path().join("project.ron").exists());
    }
}
