//! Desktop entry point: assembles the real adapters and starts the app.

use std::path::{Path, PathBuf};

use eframe::egui_wgpu::{self, wgpu};

use switchboard::SwitchboardApp;
use switchboard::adapters::agents::Agents;
use switchboard::adapters::control::OperationsLog;
use switchboard::adapters::controller::SerialController;
use switchboard::adapters::dispatch::DispatchSocket;
use switchboard::adapters::ghostty::MacOpener;
use switchboard::adapters::git::GitChanges;
use switchboard::adapters::hooks::{HookLog, WakeSocket, write_hook_settings};
use switchboard::adapters::items::ItemFiles;
use switchboard::adapters::owed::OwedFiles;
use switchboard::adapters::paired_hosts::PairedHostFiles;
use switchboard::adapters::project_config::FileConfigReader;
use switchboard::adapters::store::JsonStore;
use switchboard::adapters::tmux::TmuxHost;
use switchboard::adapters::transcript::AgentTranscripts;
use switchboard::app::Services;
use switchboard::core::window_fit;

/// Screen points are whole numbers far below what `f32` counts exactly.
#[allow(clippy::cast_precision_loss)]
fn points(v: i32) -> f32 {
    v as f32
}

/// The hook helper's socket; a hook event wakes the frame loop.
fn wake_socket(data_dir: &std::path::Path, ctx: &egui::Context) -> Option<WakeSocket> {
    let ctx = ctx.clone();
    match WakeSocket::bind_with(data_dir, move || ctx.request_repaint()) {
        Ok(w) => Some(w),
        Err(e) => {
            log::error!("wake socket: {e}");
            None
        }
    }
}

/// The control port's operations log. Without it nothing another
/// process asked for could be found again, so its failure is fatal.
fn operations_log(data_dir: &std::path::Path) -> OperationsLog {
    match OperationsLog::open(data_dir) {
        Ok(log) => log,
        Err(e) => {
            log::error!("operations log: {e}");
            std::process::exit(1);
        }
    }
}

/// The control port; a request wakes the frame loop. A read-only
/// instance is refused and says so in the log.
fn listen(app: &mut SwitchboardApp, ctx: &egui::Context) {
    let ctx = ctx.clone();
    match app.listen(move || ctx.request_repaint()) {
        Ok(path) => log::info!("control port at {}", path.display()),
        Err(e) => log::warn!("control port: {e}"),
    }
}

/// The remote port, loopback or the LAN as the identity says;
/// `SWITCHBOARD_REMOTE_PORT` overrides the port so two instances can
/// run on one machine. A read-only instance, or one whose key the
/// Keychain would not give, is refused and says so in the log.
fn listen_remote(app: &mut SwitchboardApp, ctx: &egui::Context) {
    let port = std::env::var("SWITCHBOARD_REMOTE_PORT")
        .ok()
        .and_then(|p| p.parse().ok());
    app.set_remote_port_override(port);
    let ctx = ctx.clone();
    match app.listen_remote(move || ctx.request_repaint()) {
        Ok(addr) => log::info!("remote port at {addr}"),
        Err(e) => log::warn!("remote port: {e}"),
    }
}

/// The nunchuk's port thread; a button press wakes the frame loop.
fn controller(ctx: &egui::Context) -> SerialController {
    let ctx = ctx.clone();
    SerialController::spawn(std::env::var("SWITCHBOARD_CONTROLLER").ok(), move || {
        ctx.request_repaint();
    })
}

/// The private tmux server, on `SWITCHBOARD_TMUX_SOCKET` (a socket name,
/// or a path when it contains `/`) or the default socket, with the app's
/// configuration written beside the data; and that socket name or path.
fn tmux_host(data_dir: &std::path::Path) -> (TmuxHost, String) {
    let tmux_conf = data_dir.join("tmux.conf");
    TmuxHost::write_default_config(&tmux_conf).expect("write tmux config");
    let socket = std::env::var("SWITCHBOARD_TMUX_SOCKET")
        .unwrap_or_else(|_| TmuxHost::default_socket().to_owned());
    let host = TmuxHost::new(&socket, Some(tmux_conf));
    if let Err(e) = host.apply_options() {
        log::warn!("tmux options: {e}");
    }
    (host, socket)
}

/// Where the window was last seen, if that display is attached, fitted
/// to it and to the GPU's surface limit, which a frame saved on a larger
/// setup would otherwise exceed before any error handler exists.
///
/// With nothing saved, the primary display's visible frame as an
/// explicit size. Native points: zoom is applied from the first frame on.
fn main_viewport(store: &JsonStore, data_dir: &Path) -> egui::ViewportBuilder {
    let viewport = egui::ViewportBuilder::default().with_min_inner_size([600.0, 400.0]);
    let loaded = store.load_settings().main_window;
    let displays = switchboard::adapters::displays::displays();
    let screens: Vec<&str> = displays.iter().map(|d| d.name.as_str()).collect();
    let saved = loaded
        .clone()
        .filter(|f| switchboard::ui::zoom::monitor_attached(&f.monitor))
        .map(|f| window_fit::fit(&f, &displays));
    let opening = saved
        .clone()
        .or_else(|| window_fit::first_launch(&displays));
    let decision = format!(
        "main window: saved {loaded:?}; displays {screens:?}; restoring {saved:?}; opening {opening:?}"
    );
    log::info!("{decision}");
    // A Dock launch has no stderr, so the decision is also left in the
    // data directory for the last launch.
    if let Err(e) = std::fs::write(data_dir.join("launch.log"), format!("{decision}\n")) {
        log::warn!("could not write launch.log: {e}");
    }
    match opening {
        Some(f) => viewport
            .with_position([points(f.x), points(f.y)])
            .with_inner_size([points(f.w), points(f.h)]),
        None => viewport.with_inner_size([1100.0, 720.0]),
    }
}

/// The GPU device's limits. egui asks for a surface of at most 8192
/// pixels a side, enough for a 4K display, but a display macOS reports
/// at an odd scale (a Sidecar screen counted at 5120 points and doubled
/// again) asks for more, and a surface over the limit aborts the
/// process inside the launch callback before any window shows. The
/// GPU's own limit is asked for instead; every Mac's exceeds 8192.
fn device_descriptor(adapter: &wgpu::Adapter) -> wgpu::DeviceDescriptor<'static> {
    wgpu::DeviceDescriptor {
        label: Some("switchboard wgpu device"),
        required_limits: wgpu::Limits {
            max_texture_dimension_2d: adapter.limits().max_texture_dimension_2d,
            ..wgpu::Limits::default()
        },
        ..Default::default()
    }
}

/// The window's options: egui's wgpu setup with the device limits
/// above, and transparency. eframe picks every viewport's surface alpha
/// mode once from the root's flag, and the caption and preview overlays
/// of the embedded Prompt Box need a transparent surface, so the flag
/// stays on. The main window itself is made opaque again on its first
/// frame (`ViewportCommand::Transparent(false)` in `ui::draw_frame`),
/// since newer macOS draws a clear window's title bar see-through.
fn native_options(viewport: egui::ViewportBuilder) -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: viewport.with_transparent(true),
        wgpu_options: egui_wgpu::WgpuConfiguration {
            wgpu_setup: egui_wgpu::WgpuSetup::CreateNew(egui_wgpu::WgpuSetupCreateNew {
                device_descriptor: std::sync::Arc::new(device_descriptor),
                ..egui_wgpu::WgpuSetupCreateNew::without_display_handle()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The commands agent sessions run, as found at startup.
struct Helpers {
    /// The directory of them for an agent's `PATH`; `None` when it could
    /// not be written.
    dir: Option<PathBuf>,
    /// `switchboard-item`'s path, only when it is there: a standing agent
    /// is never told of, or allowed, one that does not exist.
    item: Option<PathBuf>,
    /// The directory has `switchboard-item`, so its name is allowed too.
    item_by_name: bool,
    /// `switchboard-item` as a standing agent is taught to type it: its
    /// name when that works, else its path.
    item_typed: Option<PathBuf>,
}

impl Helpers {
    /// The helpers beside `hook_bin`, with their directory written.
    fn beside(data_dir: &Path, hook_bin: &Path) -> Self {
        let exe_dir = hook_bin.parent().unwrap_or(hook_bin);
        let dir = switchboard::adapters::helpers::write_helper_dir(data_dir, exe_dir)
            .inspect_err(|e| log::error!("could not write the helper directory: {e}"))
            .ok();
        let name = PathBuf::from("switchboard-item");
        let item = Some(exe_dir.join(&name)).filter(|p| p.is_file());
        let item_by_name = dir.as_ref().is_some_and(|d| d.join(&name).is_file());
        Self {
            item_typed: if item_by_name {
                Some(name)
            } else {
                item.clone()
            },
            dir,
            item,
            item_by_name,
        }
    }
}

fn main() -> eframe::Result {
    // stderr as before, and the same lines in a file, since a Finder or
    // Dock launch has stderr on /dev/null.
    let log_file = switchboard::adapters::logfile::install();
    // A GUI app starts with a soft limit of 256 open files on macOS;
    // embedded terminals, tmux clients, and log pipes each take a few,
    // so the limit is raised to what the system allows.
    match rlimit::increase_nofile_limit(8192) {
        Ok(limit) => log::info!("open file limit {limit}"),
        Err(e) => log::warn!("could not raise the open file limit: {e}"),
    }

    // `SWITCHBOARD_DATA_DIR` overrides the data directory for testing.
    let data_dir = std::env::var_os("SWITCHBOARD_DATA_DIR").map_or_else(
        || JsonStore::default_dir().expect("data directory"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&data_dir).expect("create data directory");

    let (host, socket) = tmux_host(&data_dir);

    // The hook helper lives next to this binary.
    let hook_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("switchboard-hook")))
        .expect("hook helper path");
    if let Err(e) = write_hook_settings(&data_dir, &hook_bin) {
        log::error!("could not write hook settings: {e}");
    }
    let helpers = Helpers::beside(&data_dir, &hook_bin);

    // The running process sets its own Dock icon; without this macOS shows
    // a generic one while the app is open. Raw RGBA from scripts/icon.sh.
    let icon = egui::IconData {
        rgba: include_bytes!("../assets/icon-256.rgba").to_vec(),
        width: 256,
        height: 256,
    };
    let store = JsonStore::new(data_dir.clone());
    let options = native_options(main_viewport(&store, &data_dir).with_icon(icon));

    eframe::run_native(
        "Switchboard",
        options,
        Box::new(move |cc| {
            // An over-limit resize of a live window is a device error;
            // unhandled, wgpu panics inside an AppKit callback, which
            // aborts. One device serves every viewport. The launch
            // surface is configured before this runs, so the fit above
            // is what protects the first frame.
            if let Some(render) = &cc.wgpu_render_state {
                render
                    .device
                    .on_uncaptured_error(std::sync::Arc::new(|e: wgpu::Error| {
                        log::error!("wgpu: {e}");
                    }));
            }
            // Image previews decode through egui's loaders.
            egui_extras::install_image_loaders(&cc.egui_ctx);
            // Fonts and styles apply from the next frame on, so they go
            // in before the first one is drawn.
            switchboard::ui::theme::install(&cc.egui_ctx);
            let wake = wake_socket(&data_dir, &cc.egui_ctx);
            let controller = controller(&cc.egui_ctx);
            let operations = operations_log(&data_dir);
            let secrets = secret_store();
            let services = Services {
                store: Box::new(store),
                host: std::sync::Arc::new(host),
                events: Box::new(HookLog::new(data_dir.clone())),
                agents: Box::new(
                    Agents::detect(data_dir.clone())
                        .with_item_helper(helpers.item)
                        .with_item_by_name(helpers.item_by_name),
                ),
                opener: Box::new(MacOpener::detect()),
                transcripts: std::sync::Arc::new(AgentTranscripts),
                secrets: secrets.clone(),
                host_link: Box::new(host_link(secrets, &cc.egui_ctx)),
                evidence: Box::new(evidence(&cc.egui_ctx)),
                project_config: Box::new(FileConfigReader::new()),
                standing: Box::new(
                    switchboard::adapters::standing::StandingDirs::new(data_dir.clone())
                        .with_item_helper(helpers.item_typed.clone()),
                ),
                items: Box::new(ItemFiles::new(data_dir.clone())),
                owed: Box::new(OwedFiles::new(data_dir.clone())),
                round_files: Box::new(switchboard::adapters::round_files::DiskRoundFiles),
                changes: std::sync::Arc::new(GitChanges),
                working: std::sync::Arc::new(GitChanges),
                artifacts: Box::new(switchboard::adapters::artifacts::DiskArtifacts),
                controller: Box::new(controller),
                operations: Box::new(operations),
                remote: Box::new(switchboard::adapters::remote::RemoteFiles::new(
                    data_dir.clone(),
                )),
                advertiser: Box::new(switchboard::adapters::bonjour::Bonjour::default()),
                updates: std::sync::Arc::new(switchboard::adapters::updates::GitHubReleases::new(
                    "msull/switchboard",
                )),
                dispatch: Some(Box::new(DispatchSocket::detect())),
                wake,
                paired_hosts: Box::new(PairedHostFiles::new(data_dir.clone())),
            };
            let mut app = SwitchboardApp::with_services(services);
            app.ui_state.item_helper = helpers.item_typed;
            app.helper_dir = helpers.dir;
            app.ui_state.log_file = log_file;
            // Local Network privacy is macOS's; `cfg!` keeps the call
            // compiled everywhere, so the Linux job still checks it.
            if cfg!(target_os = "macos") {
                app.watch_local_network(&socket);
            }
            app.start();
            listen(&mut app, &cc.egui_ctx);
            listen_remote(&mut app, &cc.egui_ctx);
            run_script(&mut app);
            Ok(Box::new(app))
        }),
    )
}

/// Dev aid: a script of actions to run at startup.
fn run_script(app: &mut SwitchboardApp) {
    let Some(path) = std::env::var_os("SWITCHBOARD_SCRIPT") else {
        return;
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => switchboard::script::run(app, &text),
        Err(e) => log::error!("script {}: {e}", path.to_string_lossy()),
    }
}

/// The paired hosts' link: its pairings' tokens in `secrets`, and a
/// repaint for each thing it reports.
fn host_link(
    secrets: std::sync::Arc<dyn switchboard::ports::secrets::SecretStore>,
    ctx: &egui::Context,
) -> switchboard::adapters::paired_hosts::HostThreads {
    let ctx = ctx.clone();
    switchboard::adapters::paired_hosts::HostThreads::new(
        secrets,
        std::sync::Arc::new(move || ctx.request_repaint()),
    )
}

/// The tickets pane's picture reader, with a repaint for each picture.
fn evidence(ctx: &egui::Context) -> switchboard::adapters::evidence::DiskEvidence {
    let ctx = ctx.clone();
    switchboard::adapters::evidence::DiskEvidence::new(std::sync::Arc::new(move || {
        ctx.request_repaint();
    }))
}

/// The Keychain on macOS. Elsewhere the app only has to build (CI runs
/// on Linux), so secrets live in memory for the process.
fn secret_store() -> std::sync::Arc<dyn switchboard::ports::secrets::SecretStore> {
    #[cfg(target_os = "macos")]
    {
        std::sync::Arc::new(switchboard::adapters::keychain::KeychainStore::login())
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::sync::Arc::new(switchboard::adapters::fakes::FakeSecrets::default())
    }
}
