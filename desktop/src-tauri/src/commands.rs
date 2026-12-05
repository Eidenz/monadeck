//! Tauri command surface. Each command is a thin wrapper over `monadeck-core`;
//! the blocking ones (start/stop/setcap) run on `spawn_blocking` so the IPC
//! runtime stays free.

use crate::state::{AppState, FreezeReport, RestartState};
use monadeck_core::active_runtime::{self, ActiveRuntimeKind};
use monadeck_core::config::{Backend, MonadeckConfig, OvrRuntime};
use monadeck_core::desktop::{self, InstalledApp};
use monadeck_core::devices::{self, Snapshot};
use monadeck_core::floor_calibration;
use monadeck_core::gpu::{self, AmdGpu};
use monadeck_core::installer::{self, Installed};
use monadeck_core::launch_options;
use monadeck_core::openvr_paths::{self, OvrPathsKind};
use monadeck_core::plugins::ExecWhen;
use monadeck_core::preflight::{self, PreflightReport};
use monadeck_core::proton;
use monadeck_core::setcap::{self, CapStatus};
use monadeck_core::steamvr;
use monadeck_core::survive_calibration::{self, SurviveCalStatus};
use monadeck_core::uevr;
use monadeck_core::wivrn::{self, WivrnStatus};
use monadeck_core::wivrn_usb::{self, UsbHeadset};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::{Manager, State};

type CmdResult<T> = Result<T, String>;

#[derive(Serialize)]
pub struct ServiceStatus {
    /// Which runtime the deck is driving right now.
    backend: Backend,
    /// The selected backend's service binary was found.
    available: bool,
    /// Our child process is alive.
    running: bool,
    /// libmonado can reach the service (it's actually serving IPC). For WiVRn
    /// that additionally means a headset session is up.
    connected: bool,
    /// WiVRn only: a server we didn't start owns the bus name (e.g. the WiVRn
    /// dashboard's). We won't spawn a second one while it's there.
    external: bool,
    /// WiVRn only: the server's exported state, while reachable.
    wivrn: Option<WivrnStatus>,
    exit_code: Option<i32>,
    /// What the kwin freeze watch did, until the next manual start. The same
    /// for every window and every poll; the UI turns it into a notice.
    freeze_recovery: Option<crate::state::FreezeReport>,
    /// The freeze watch is stopping + restarting the service: show "Warming
    /// up…", not "Stopped".
    recovering: bool,
    /// The last stop was ours (Stop button / freeze recovery), not a crash.
    deliberate_stop: bool,
}

#[derive(Serialize)]
pub struct RuntimeStatus {
    openxr: ActiveRuntimeKind,
    openvr: OvrPathsKind,
}

#[derive(Serialize)]
pub struct LogChunk {
    cursor: u64,
    lines: Vec<String>,
}

#[tauri::command]
pub fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
pub fn get_config(state: State<AppState>) -> MonadeckConfig {
    state.config.lock().unwrap().clone()
}

#[tauri::command]
pub fn set_config(state: State<AppState>, mut config: MonadeckConfig) -> CmdResult<()> {
    let previous = state.config.lock().unwrap().backend;
    // The welcome shows once: a window still holding the config from before it
    // finished mustn't bring it back.
    config.setup_seen |= state.config.lock().unwrap().setup_seen;
    if config.backend != previous && state.runner.lock().unwrap().is_running() {
        return Err("stop the service before switching the runtime backend".into());
    }
    config.save().map_err(|e| e.to_string())?;
    devices::set_backend(config.backend);
    let audio_changed = {
        let old = state.config.lock().unwrap();
        old.vr_audio_targets() != config.vr_audio_targets()
    };
    *state.config.lock().unwrap() = config;
    // A device picked while VR runs takes over right away.
    if audio_changed && state.runner.lock().unwrap().is_running() {
        crate::vr_audio::start(&state);
    }
    Ok(())
}

/// The welcome is done (finished or skipped): it never shows again, and the
/// deck takes over from its window.
#[tauri::command]
pub fn finish_welcome(app: tauri::AppHandle, state: State<AppState>) -> CmdResult<()> {
    {
        let mut config = state.config.lock().unwrap();
        config.setup_seen = true;
        config.save().map_err(|e| e.to_string())?;
    }
    if let Some(deck) = app.get_webview_window("main") {
        let _ = deck.show();
        let _ = deck.set_focus();
    }
    // Out of sight now, gone once this call has answered the window asking.
    if let Some(welcome) = app.get_webview_window("welcome") {
        let _ = welcome.hide();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let _ = welcome.destroy();
        });
    }
    Ok(())
}

/// Best-effort guess at the `wivrn-server` binary.
#[tauri::command]
pub fn autodetect_wivrn(state: State<AppState>) -> Option<String> {
    if wivrn::flatpak_installed("io.github.wivrn.wivrn") {
        {
            let mut cfg = state.config.lock().unwrap();
            cfg.wivrn_path_or_id = Some("io.github.wivrn.wivrn".to_string());
            let _ = cfg.save();
        }
        return Some("io.github.wivrn.wivrn".to_string());
    }
    if let Some(p) = wivrn::detect_server() {
        let s = p.to_string_lossy().to_string();
        {
            let mut cfg = state.config.lock().unwrap();
            cfg.wivrn_path_or_id = Some(s.clone());
            let _ = cfg.save();
        }
        return Some(s);
    }
    None
}

/// Search `$PATH` for an executable.
fn which(name: &str) -> Option<PathBuf> {
    std::env::var("PATH").ok()?.split(':').find_map(|dir| {
        let p = PathBuf::from(dir).join(name);
        p.is_file().then_some(p)
    })
}

/// Best-effort guess at the monado build prefix: prefer `monado-service` on
/// `$PATH`, fall back to deriving it from the current active runtime.
/// Best-effort guess at the xrizer runtime directory.
#[tauri::command]
pub fn autodetect_xrizer() -> Option<String> {
    launch_options::detect_xrizer_path().map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
pub fn autodetect_prefix() -> Option<String> {
    if let Some(bin) = which("monado-service") {
        if let Some(prefix) = bin.parent().and_then(|b| b.parent()) {
            return Some(prefix.to_string_lossy().to_string());
        }
    }
    if let Some(ar) = active_runtime::current() {
        let lib = ar.runtime.library_path;
        if lib.to_string_lossy().to_lowercase().contains("monado") {
            if let Some(prefix) = lib.parent().and_then(|l| l.parent()) {
                return Some(prefix.to_string_lossy().to_string());
            }
        }
    }
    None
}

// These run on a blocking task (not the main thread): they lock the runner mutex
// — which stop_service holds for up to ~2s while terminating — or touch the
// filesystem. A sync command would block the UI thread and freeze the window.
#[tauri::command]
pub async fn service_status(state: State<'_, AppState>) -> CmdResult<ServiceStatus> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cfg = st.config.lock().unwrap().clone();
        let (running, exit_code) = {
            let mut runner = st.runner.lock().unwrap();
            let running = runner.is_running();
            let exit_code = match runner.status() {
                monadeck_core::cmd_runner::RunnerStatus::Stopped(c) => c,
                _ => None,
            };
            (running, exit_code)
        };
        let (external, wivrn_status) = match cfg.backend {
            Backend::Monado => (false, None),
            Backend::Wivrn => {
                let status = wivrn::status();
                (status.is_some() && !running, status)
            }
        };
        ServiceStatus {
            backend: cfg.backend,
            available: cfg.backend_available(),
            running,
            connected: devices::service_connected(),
            external,
            wivrn: wivrn_status,
            exit_code,
            freeze_recovery: {
                merge_freeze(&st);
                st.freeze_report.lock().unwrap().clone()
            },
            recovering: st.recovering.load(Ordering::SeqCst),
            deliberate_stop: st.deliberate_stop.load(Ordering::SeqCst),
        }
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn runtime_status() -> CmdResult<RuntimeStatus> {
    tauri::async_runtime::spawn_blocking(|| RuntimeStatus {
        openxr: active_runtime::kind(),
        openvr: openvr_paths::kind(),
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn capabilities_status(state: State<'_, AppState>) -> CmdResult<String> {
    let cfg = state.config.lock().unwrap().clone();
    tauri::async_runtime::spawn_blocking(move || {
        // WiVRn runs fine without CAP_SYS_NICE (its own systemd unit is the only
        // thing that grants it), and its binary is a distro-owned file we
        // shouldn't setcap. Report "not needed" so the nudges stay quiet; the
        // one status the deck still cares about is whether it's installed.
        if cfg.backend == Backend::Wivrn {
            return if cfg.wivrn_server_bin().is_some() {
                "not_needed".to_string()
            } else {
                "no_binary".to_string()
            };
        }
        let bin = cfg.monado_service_bin();
        match setcap::status(&bin) {
            CapStatus::Set => "set",
            CapStatus::NeedsSetcap => "needs_setcap",
            CapStatus::NoBinary => "no_binary",
            CapStatus::NoTooling => "no_tooling",
        }
        .to_string()
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn apply_capabilities(state: State<'_, AppState>) -> CmdResult<()> {
    let bin = state.config.lock().unwrap().monado_service_bin();
    tauri::async_runtime::spawn_blocking(move || setcap::apply(&bin).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_snapshot(state: State<'_, AppState>) -> CmdResult<Snapshot> {
    // Routed through the persistent connection worker: one long-lived libmonado
    // client (no connect/disconnect churn in monado's log), off the UI thread.
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || st.monado.snapshot())
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_logs(state: State<'_, AppState>, since: u64) -> CmdResult<LogChunk> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (cursor, lines) = st.runner.lock().unwrap().lines_since(since);
        LogChunk { cursor, lines }
    })
    .await
    .map_err(|e| e.to_string())
}

fn env_map(cfg: &MonadeckConfig) -> HashMap<String, String> {
    cfg.environment
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Stop and reap every plugin/overlay child we launched on service start.
pub(crate) fn kill_plugins(st: &AppState) {
    let mut children = st.plugin_children.lock().unwrap();
    for mut child in children.drain(..) {
        monadeck_core::plugins::terminate(&mut child);
    }
}

/// Launch the after-start plugins and the built-in overlay, replacing anything
/// still tracked from a previous run so we never end up with two of the same.
/// Monado: right after the service accepts IPC. WiVRn: at each headset session
/// start (see `wivrn_watch`).
pub(crate) fn launch_session_plugins(st: &AppState) {
    let cfg = st.config.lock().unwrap().clone();
    let env = service_env(&cfg);
    kill_plugins(st);
    let mut children = st.plugin_children.lock().unwrap();
    for p in cfg
        .plugins
        .iter()
        .filter(|p| p.enabled && p.when == ExecWhen::AfterStart)
    {
        match p.launch(&env) {
            Ok(child) => children.push(child),
            Err(e) => log::warn!("plugin '{}' failed to launch: {e}", p.name),
        }
    }
    // Built-in in-headset overlay — the permanent auto-launch entry.
    if cfg.overlay_enabled {
        match crate::overlay::launch(&env) {
            Ok(child) => children.push(child),
            Err(e) => log::warn!("built-in overlay failed to launch: {e}"),
        }
    }
}

/// The environment the service and everything launched beside it get: the
/// user's custom vars plus the backend marker children use to find the right
/// IPC socket (see `devices::BACKEND_ENV`).
fn service_env(cfg: &MonadeckConfig) -> HashMap<String, String> {
    let mut env = env_map(cfg);
    env.insert(
        devices::BACKEND_ENV.to_string(),
        match cfg.backend {
            Backend::Monado => "monado",
            Backend::Wivrn => "wivrn",
        }
        .to_string(),
    );
    env
}

/// SteamVR fights monado for the HMD's display + tracking; with it up, monado
/// usually fails to grab the headset or crashes. Now that we know we're actually
/// going to start, run a one-shot check (not a continuous scan) and stop SteamVR
/// first — killing vrserver brings the rest of it down too. On by default; the
/// user can disable it. Powering on controllers/trackers can silently auto-launch
/// SteamVR, so this often fires without the user realising it was up. For WiVRn
/// the headset isn't shared, but a live SteamVR would still sit on the OpenVR
/// runtime registration we're about to swap. See core::steamvr.
fn stop_steamvr_first(cfg: &MonadeckConfig) {
    if cfg.kill_steamvr_on_start {
        let n = steamvr::kill_steamvr();
        if n > 0 {
            log::info!("stopped SteamVR ({n} vrserver process(es)) before starting");
            // Let the SteamVR compositor release the HMD display / DRM master
            // before monado tries to claim it.
            std::thread::sleep(Duration::from_millis(400));
        }
    }
}

/// Register xrizer as the OpenVR runtime when configured (backs up the original).
fn register_openvr(cfg: &MonadeckConfig) -> CmdResult<()> {
    if cfg.ovr_runtime == OvrRuntime::Xrizer {
        if let Some(xr) = cfg.xrizer_path.as_ref() {
            openvr_paths::set_to_xrizer(xr).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn start_service(state: State<'_, AppState>) -> CmdResult<()> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> CmdResult<()> {
        // A start by hand renews the freeze watch's one automatic retry, and
        // closes the book on the previous freeze.
        st.freeze_auto_restarted.store(false, Ordering::SeqCst);
        st.recovery_cancelled.store(false, Ordering::SeqCst);
        *st.freeze_report.lock().unwrap() = None;
        let cfg = st.config.lock().unwrap().clone();
        let started = match cfg.backend {
            Backend::Monado => start_monado(&st, cfg),
            Backend::Wivrn => start_wivrn(&st, cfg),
        };
        if started.is_ok() {
            crate::lighthouse::switch_base_stations(&st, true);
        }
        started
    })
    .await
    .map_err(|e| e.to_string())?
}

fn start_monado(st: &AppState, cfg: MonadeckConfig) -> CmdResult<()> {
    if !cfg.prefix_looks_valid() {
        return Err(format!(
            "monado-service not found at {}",
            cfg.monado_service_bin().display()
        ));
    }

    // A previous unclean exit (freeze/crash/SIGKILL) can leave monado's IPC
    // socket behind with nothing listening; the next bind() then fails with
    // "Address already in use" and the service refuses to boot. If a live
    // service is still listening, don't spawn a colliding second instance —
    // report it. Otherwise clear any stale leftover before we spawn.
    if devices::service_connected() {
        return Err("monado is already running — stop it before starting again.".into());
    }
    devices::reclaim_stale_socket();

    stop_steamvr_first(&cfg);

    // Wire up runtimes (each backs up what it replaces).
    active_runtime::set_to_monado(&cfg).map_err(|e| e.to_string())?;
    st.monado.resume();
    register_openvr(&cfg)?;
    crate::runtime_watch::start(st);

    let mut env = service_env(&cfg);
    // Emit structured (JSON) logs so the Logs view can show levels + filter.
    // A user who sets XRT_JSON_LOG explicitly (e.g. =0 for raw) wins.
    env.entry("XRT_JSON_LOG".to_string())
        .or_insert_with(|| "1".to_string());
    // Pick the lighthouse driver exactly like Envision: the SteamVR wrapper
    // (for the Beyond / SteamVR-tracked HMDs) is enabled via STEAMVR_LH_ENABLE
    // and must NOT set LH_DRIVER (LH_DRIVER=steamvr actively errors); vive and
    // survive go through LH_DRIVER. An explicit user LH_DRIVER wins.
    if !env.contains_key("LH_DRIVER") {
        if cfg.lighthouse_driver.eq_ignore_ascii_case("steamvr") {
            env.entry("STEAMVR_LH_ENABLE".to_string())
                .or_insert_with(|| "true".to_string());
        } else {
            env.insert(
                "LH_DRIVER".to_string(),
                cfg.lighthouse_driver.to_lowercase(),
            );
        }
    }
    // Controllers and trackers off when VR stops, like SteamVR: the steamvr_lh
    // driver puts every device in standby as the service shuts down.
    if cfg.controllers_off_on_stop && cfg.steamvr_lighthouse() {
        env.entry("LH_STANDBY_ON_EXIT".to_string())
            .or_insert_with(|| "1".to_string());
    }
    // Compositor settings, injected like Envision's profile defaults. An
    // explicit user env var always wins (or_insert).
    if cfg.render_scale != 100 {
        env.entry("XRT_COMPOSITOR_SCALE_PERCENTAGE".to_string())
            .or_insert_with(|| cfg.render_scale.to_string());
    }
    if cfg.min_frame_period {
        env.entry("U_PACING_APP_USE_MIN_FRAME_PERIOD".to_string())
            .or_insert_with(|| "1".to_string());
    }
    if cfg.compute_compositor {
        env.entry("XRT_COMPOSITOR_COMPUTE".to_string())
            .or_insert_with(|| "1".to_string());
    }
    if cfg.debug_gui {
        env.entry("XRT_DEBUG_GUI".to_string())
            .or_insert_with(|| "1".to_string());
        env.entry("XRT_CURATED_GUI".to_string())
            .or_insert_with(|| "1".to_string());
    }
    // Simulated headset for testing the overlay without hardware. The
    // simulated builder is off unless SIMULATED_ENABLE is set; add simple
    // controllers too so there's something to point the laser with.
    if cfg.simulated_hmd {
        env.entry("SIMULATED_ENABLE".to_string())
            .or_insert_with(|| "1".to_string());
        env.entry("SIMULATED_LEFT".to_string())
            .or_insert_with(|| "simple".to_string());
        env.entry("SIMULATED_RIGHT".to_string())
            .or_insert_with(|| "simple".to_string());
    }
    // NVIDIA compositor mitigations — only when an NVIDIA GPU is actually
    // present (so it's a no-op for AMD users / portable to nvidia friends).
    if cfg.nvidia_mitigation && gpu::has_nvidia_gpu() {
        env.entry("U_PACING_COMP_TIME_FRACTION_PERCENT".to_string())
            .or_insert_with(|| "95".to_string());
        env.entry("XRT_COMPOSITOR_USE_PRESENT_WAIT".to_string())
            .or_insert_with(|| "1".to_string());
    }
    // Arm the kwin freeze watch before the service can power the headset
    // display: a cold-started HMD can serve corrupt EDID, which makes kwin
    // adopt it as a desktop monitor and freeze every output retrying a
    // failing modeset. The watch spots the spam and drops the output so
    // the desktop survives without unplugging; if the desktop is still
    // stuck a second later, it stops the service instead. See core::kwin_freeze.
    arm_freeze_watch(st);

    let bin = cfg.monado_service_bin();
    st.runner
        .lock()
        .unwrap()
        .start(&bin.to_string_lossy(), &[], &env)
        .map_err(|e| format!("failed to start monado-service: {e}"))?;
    // From here a stop we didn't ask for is a crash again.
    st.deliberate_stop.store(false, Ordering::SeqCst);

    // Wait briefly for the service to accept IPC before launching plugins.
    for _ in 0..25 {
        if devices::service_connected() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    launch_session_plugins(st);
    crate::vr_audio::start(st);
    Ok(())
}

/// How long a stop waits for the service before killing it: switching the
/// controllers off happens on the way out, so give that a moment.
pub(crate) fn stop_grace(cfg: &MonadeckConfig) -> Duration {
    if cfg.controllers_off_on_stop && cfg.steamvr_lighthouse() {
        Duration::from_secs(10)
    } else {
        Duration::from_secs(2)
    }
}

/// Start WiVRn's server. It idles until a headset connects; the session watch
/// then launches the plugins/overlay per headset session (see `wivrn_watch`).
fn start_wivrn(st: &AppState, cfg: MonadeckConfig) -> CmdResult<()> {
    // Resolve wivrn_path_or_id -> system binary or flatpak app id.
    let raw = cfg.wivrn_path_or_id.as_deref().unwrap_or("");
    let is_abs_path = Path::new(raw).is_absolute() && Path::new(raw).exists();

    let (is_flatpak, app_id, server_bin, manifest) = if is_abs_path {
        // System binary or prefix path supplied by the user.
        let p = PathBuf::from(raw);
        let bin = if p.is_file() {
            p
        } else {
            p.join("bin/wivrn-server")
        };
        let man = wivrn::manifest_for(&bin).ok_or_else(|| {
            format!(
                "WiVRn's OpenXR manifest (openxr_wivrn.json) not found next to {}",
                bin.display()
            )
        })?;
        (false, None, bin, man)
    } else {
        // Treat as Flatpak app id. Prefer explicit id, otherwise try the known one.
        let id = if !raw.is_empty() {
            raw.to_string()
        } else {
            "io.github.wivrn.wivrn".to_string()
        };
        if !wivrn::flatpak_installed(&id) {
            return Err(format!("Flatpak WiVRn app '{id}' is not installed"));
        }
        let man = wivrn::manifest_for_flatpak(&id).ok_or_else(|| {
            format!("WiVRn's OpenXR manifest not found for Flatpak app '{id}'")
        })?;
        (true, Some(id), PathBuf::new(), man)
    };

    // Never spawn a second server: it would unlink the running one's IPC socket
    // path and then die. A server we didn't start (the WiVRn dashboard's, a
    // systemd unit) shows up as `external` in the status.
    if wivrn::dbus_name_owned() {
        return Err(
            "WiVRn is already running outside Monadeck (the WiVRn dashboard or its systemd service) — stop it first."
                .into(),
        );
    }
    if st.runner.lock().unwrap().is_running() {
        return Err("the service is already running — stop it before starting again.".into());
    }

    stop_steamvr_first(&cfg);

    // Wire up runtimes ourselves (each backs up what it replaces); the server is
    // told not to touch them.
    active_runtime::set_to_wivrn(&manifest).map_err(|e| e.to_string())?;
    st.monado.resume();
    register_openvr(&cfg)?;
    crate::runtime_watch::start(st);

    let env = service_env(&cfg);
    if is_flatpak {
        let id = app_id.unwrap();
        let mut cmd_args = vec![
            "run".to_string(),
            "--command=wivrn-server".to_string(),
            id,
        ];
        cmd_args.extend(wivrn::server_args());
        st.runner
            .lock()
            .unwrap()
            .start("flatpak", &cmd_args, &env)
            .map_err(|e| format!("failed to start wivrn-server via flatpak: {e}"))?;
    } else {
        let args = wivrn::server_args();
        st.runner
            .lock()
            .unwrap()
            .start(&server_bin.to_string_lossy(), &args, &env)
            .map_err(|e| format!("failed to start wivrn-server: {e}"))?;
    }

    st.deliberate_stop.store(false, Ordering::SeqCst);
    // The bus name appears ~1–2 s after spawn; give it a moment so the deck
    // shows live status right away, but don't fail the start if it's slow.
    for _ in 0..30 {
        if wivrn::dbus_name_owned() {
            break;
        }
        if !st.runner.lock().unwrap().is_running() {
            crate::runtime_watch::hand_back(st);
            return Err("wivrn-server exited right after starting — see Logs.".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    st.wivrn_watch.lock().unwrap().spawn(st.clone());
    crate::vr_audio::start(st);
    Ok(())
}

/// Arm the kwin freeze watch with the stuck hook: when the compositor is
/// still retrying a failing commit a second after the output step, stop the
/// service (the only thing that clears the second variant of the freeze: it
/// releases the headset's DRM lease) and start it once more — the observed
/// pattern is that the retry comes up fine. The hook only decides and hands
/// the work to a thread: the stop path tears the watch (and its reader thread,
/// which is the caller) down. Never fires on a healthy launch: that logs no
/// commit failures at all.
fn arm_freeze_watch(st: &AppState) {
    let hook_st = st.clone();
    let hook: monadeck_core::kwin_freeze::StuckHook = Box::new(move || {
        let restart = !hook_st.freeze_auto_restarted.swap(true, Ordering::SeqCst);
        // Raised before the stop so no poll can catch "stopped" in between:
        // the deck stays on "Warming up…" through the whole recovery.
        hook_st.recovering.store(restart, Ordering::SeqCst);
        hook_st.recovery_cancelled.store(false, Ordering::SeqCst);
        std::thread::spawn(move || {
            log::warn!(
                "freeze recovery: stopping monado-service{}",
                if restart { ", then starting it again" } else { " (already retried once; not again)" }
            );
            stop_blocking(&hook_st);
            // The stop joined the watch's reader, so its final result is in.
            merge_freeze(&hook_st);
            if restart {
                std::thread::sleep(Duration::from_secs(2));
                let outcome = if hook_st.recovery_cancelled.load(Ordering::SeqCst) {
                    log::info!("freeze recovery: Stop was pressed meanwhile; not starting again");
                    (RestartState::None, None)
                } else {
                    let cfg = hook_st.config.lock().unwrap().clone();
                    match start_monado(&hook_st, cfg) {
                        Ok(()) => (RestartState::Ok, None),
                        Err(e) => {
                            log::warn!("freeze recovery: restart failed: {e}");
                            (RestartState::Failed, Some(e))
                        }
                    }
                };
                if let Some(r) = hook_st.freeze_report.lock().unwrap().as_mut() {
                    r.restart = outcome.0;
                    r.restart_error = outcome.1;
                }
            }
            hook_st.recovering.store(false, Ordering::SeqCst);
        });
        restart
    });
    st.freeze_watch.lock().unwrap().spawn(Some(hook));
}

#[tauri::command]
pub async fn stop_service(state: State<'_, AppState>) -> CmdResult<()> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> CmdResult<()> {
        // Stop during a freeze recovery means "stay stopped".
        if st.recovering.load(Ordering::SeqCst) {
            st.recovery_cancelled.store(true, Ordering::SeqCst);
        }
        let was_running = st.runner.lock().unwrap().is_running();
        stop_blocking(&st);
        if was_running {
            crate::lighthouse::switch_base_stations(&st, false);
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Fold the freeze watch's take-once result into the report every window
/// reads. The watch reports twice per event (output step, then — if still
/// stuck — the stop), so a fresh result updates the open report.
fn merge_freeze(st: &AppState) {
    let Some(r) = st.freeze_watch.lock().unwrap().take_result() else { return };
    let mut slot = st.freeze_report.lock().unwrap();
    let same_event = slot.as_ref().is_some_and(|e| !e.service_stopped && e.created.elapsed() < Duration::from_secs(15));
    let seq = if same_event {
        slot.as_ref().map_or(0, |e| e.seq)
    } else {
        st.freeze_seq.fetch_add(1, Ordering::SeqCst) + 1
    };
    let created = if same_event { slot.as_ref().map_or_else(std::time::Instant::now, |e| e.created) } else { std::time::Instant::now() };
    *slot = Some(FreezeReport {
        seq,
        disabled_outputs: r.disabled_outputs,
        service_stopped: r.service_stopped,
        restarting: r.restarting,
        restart: if r.restarting { RestartState::Pending } else { RestartState::None },
        restart_error: None,
        created,
    });
}

/// The stop itself (shared by the Stop button and the freeze recovery).
fn stop_blocking(st: &AppState) {
    // Ours, not a crash — flagged before the process goes away.
    st.deliberate_stop.store(true, Ordering::SeqCst);
    let cfg = st.config.lock().unwrap().clone();
    st.freeze_watch.lock().unwrap().stop_watch();
    st.wivrn_watch.lock().unwrap().stop_watch();
    // Stop the plugins/overlay we launched (WayVR, etc.) so they don't
    // outlive the service and collide with the next start.
    kill_plugins(&st);
    // Our own libmonado client too: the service waits for its clients to
    // leave before it shuts down.
    st.monado.release();

    if cfg.backend == Backend::Wivrn && st.runner.lock().unwrap().is_running() {
        // Ask nicely over the bus first: Quit tears down a live headset
        // session and any app WiVRn launched before exiting. The runner's
        // terminate() below then reaps it (or SIGTERMs it if Quit failed).
        if let Err(e) = wivrn::quit() {
            log::warn!("WiVRn Quit over D-Bus failed ({e}); falling back to SIGTERM");
        } else {
            for _ in 0..30 {
                if !st.runner.lock().unwrap().is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    st.runner.lock().unwrap().terminate_within(stop_grace(&cfg));
    crate::vr_audio::restore(st);

    let env = service_env(&cfg);
    for p in cfg
        .plugins
        .iter()
        .filter(|p| p.enabled && p.when == ExecWhen::AfterStop)
    {
        if let Err(e) = p.launch(&env) {
            log::warn!("after-stop plugin '{}' failed: {e}", p.name);
        }
    }

    // Hand the runtimes back so SteamVR keeps working when we're off.
    crate::runtime_watch::hand_back(st);
}

// --- WiVRn -------------------------------------------------------------------

fn wivrn_err(e: impl std::fmt::Display) -> String {
    format!("WiVRn: {e}")
}

/// Allow a new headset to pair; returns the PIN to enter on it. `timeout_secs`
/// -1 keeps pairing open until disabled.
#[tauri::command]
pub async fn wivrn_enable_pairing(timeout_secs: i32) -> CmdResult<String> {
    tauri::async_runtime::spawn_blocking(move || {
        wivrn::enable_pairing(timeout_secs).map_err(wivrn_err)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn wivrn_disable_pairing() -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(|| wivrn::disable_pairing().map_err(wivrn_err))
        .await
        .map_err(|e| e.to_string())?
}

/// Drop the current headset connection (the server keeps listening).
#[tauri::command]
pub async fn wivrn_disconnect() -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(|| wivrn::disconnect().map_err(wivrn_err))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn wivrn_revoke_key(public_key: String) -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(move || wivrn::revoke_key(&public_key).map_err(wivrn_err))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn wivrn_rename_key(public_key: String, name: String) -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(move || {
        wivrn::rename_key(&public_key, &name).map_err(wivrn_err)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The server's configuration JSON (encoder, codec, application, …).
#[tauri::command]
pub async fn wivrn_get_config() -> CmdResult<String> {
    tauri::async_runtime::spawn_blocking(|| wivrn::json_configuration().map_err(wivrn_err))
        .await
        .map_err(|e| e.to_string())?
}

/// Replace the server's configuration. Validated as JSON here because the
/// server writes whatever it's given straight to its config file.
#[tauri::command]
pub async fn wivrn_set_config(json: String) -> CmdResult<()> {
    let value: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| format!("invalid JSON: {e}"))?;
    if !value.is_object() {
        return Err("WiVRn configuration must be a JSON object".into());
    }
    // Normalise so the file on disk is tidy regardless of how it was typed.
    let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        wivrn::set_json_configuration(&text).map_err(wivrn_err)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn find_adb() -> CmdResult<std::path::PathBuf> {
    wivrn_usb::find_adb().ok_or_else(|| {
        "adb was not found. Connecting by USB needs the Android platform tools.".to_string()
    })
}

/// The devices adb sees, with what stands between each and a USB connection.
#[tauri::command]
pub async fn wivrn_usb_headsets() -> CmdResult<Vec<UsbHeadset>> {
    tauri::async_runtime::spawn_blocking(|| wivrn_usb::headsets(&find_adb()?))
        .await
        .map_err(|e| e.to_string())?
}

/// Connect a plugged-in headset to the running server through its cable. While
/// pairing is open its PIN goes along, so a new headset pairs on the way.
#[tauri::command]
pub async fn wivrn_usb_connect(serial: String) -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let adb = find_adb()?;
        let status = wivrn::status().ok_or("WiVRn isn't running: start it first.")?;
        if status.headset_connected {
            return Err("A headset is already connected.".to_string());
        }
        let pin = if status.pairing_enabled {
            status.pin.as_str()
        } else {
            ""
        };
        let port = wivrn::json_configuration()
            .map(|json| wivrn_usb::server_port(&json))
            .unwrap_or(wivrn_usb::DEFAULT_PORT);
        wivrn_usb::connect(&adb, &serial, pin, port)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Detected AMD GPU + its current power profile (None if not an AMD card).
#[tauri::command]
pub async fn amd_gpu() -> Option<AmdGpu> {
    tauri::async_runtime::spawn_blocking(gpu::find_amd_gpu)
        .await
        .ok()
        .flatten()
}

/// Whether an NVIDIA GPU is present (drives the mitigations toggle visibility).
#[tauri::command]
pub fn has_nvidia() -> bool {
    gpu::has_nvidia_gpu()
}

/// Set the AMD VR power profile (prompts for a password via pkexec).
#[tauri::command]
pub async fn set_amd_vr_profile() -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(|| gpu::set_vr_profile().map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// Whether `PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES` is set session-wide.
#[tauri::command]
pub fn import_openxr_status() -> bool {
    proton::is_set()
}

/// Write the `environment.d` config that sets it (needs a reboot/relogin).
#[tauri::command]
pub fn write_import_openxr() -> CmdResult<()> {
    proton::write_env_file().map_err(|e| e.to_string())
}

/// Runtime prerequisite checks (xr-hardware udev rules, pkexec). All-ok on a
/// properly set-up box; surfaces what's missing when run on another machine.
#[tauri::command]
pub async fn preflight_check() -> CmdResult<PreflightReport> {
    tauri::async_runtime::spawn_blocking(preflight::run)
        .await
        .map_err(|e| e.to_string())
}

/// Run a quick SteamVR floor calibration (writes `chaperone_info.vrchap`).
/// Refuses while monado is running — vrcmd needs exclusive access to the headset.
/// Blocking (spawns vrserver, waits for the reset to finish).
#[tauri::command]
pub async fn run_floor_calibration() -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(|| -> CmdResult<()> {
        if devices::service_connected() {
            return Err(
                "Stop the Monado service first — floor calibration needs exclusive \
                 access to the headset."
                    .into(),
            );
        }
        floor_calibration::run()
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Libsurvive calibration status (for the `survive` driver): whether `survive-cli`
/// is available and whether a SteamVR lighthouse DB exists to import from.
#[tauri::command]
pub async fn survive_cal_status(state: State<'_, AppState>) -> CmdResult<SurviveCalStatus> {
    let prefix = state.config.lock().unwrap().monado_prefix.clone();
    tauri::async_runtime::spawn_blocking(move || survive_calibration::status(&prefix))
        .await
        .map_err(|e| e.to_string())
}

/// Import SteamVR's lighthouse calibration into libsurvive. Refuses while monado
/// is running (survive-cli needs the headset). Blocking (~1 minute).
#[tauri::command]
pub async fn run_survive_calibration(state: State<'_, AppState>) -> CmdResult<()> {
    let prefix = state.config.lock().unwrap().monado_prefix.clone();
    tauri::async_runtime::spawn_blocking(move || -> CmdResult<()> {
        if devices::service_connected() {
            return Err(
                "Stop the Monado service first — libsurvive calibration needs exclusive \
                 access to the headset."
                    .into(),
            );
        }
        survive_calibration::run(&prefix)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Download + install the latest portable Monado fork build from GitHub Releases,
/// then point the config's prefix at it. Blocking (network + extract).
#[tauri::command]
pub async fn install_builtin_monado(state: State<'_, AppState>) -> CmdResult<Installed> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> CmdResult<Installed> {
        let installed = installer::install_monado().map_err(|e| e.to_string())?;
        let mut cfg = st.config.lock().unwrap();
        cfg.monado_prefix = PathBuf::from(&installed.path);
        cfg.save().map_err(|e| e.to_string())?;
        Ok(installed)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Newer releases of the built-in Monado (when it's the runtime in use) and
/// xrizer, from GitHub. Runs off the UI thread and gives up within seconds
/// offline (then: nothing to report).
#[tauri::command]
pub async fn runtime_updates(state: State<'_, AppState>) -> CmdResult<installer::Updates> {
    let cfg = state.config.lock().unwrap().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let monado = (cfg.backend == Backend::Monado).then_some(cfg.monado_prefix.as_path());
        installer::check_updates(monado, cfg.xrizer_path.as_deref(), env!("CARGO_PKG_VERSION"))
    })
    .await
    .map_err(|e| e.to_string())
}

/// Open a web link in the user's browser, through the system's xdg-open (so the
/// browser doesn't inherit the AppImage's environment: see core::host).
#[tauri::command]
pub fn open_url(url: String) -> CmdResult<()> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(format!("Not a web link: {url}"));
    }
    let mut child = monadeck_core::host::command("xdg-open")
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Couldn't open {url}: {e}"))?;
    // Reap it when it's done handing the link over.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Download + install the latest xrizer release and register it as the OpenVR
/// runtime in config (path + ovr_runtime). Blocking (network + extract).
#[tauri::command]
pub async fn install_builtin_xrizer(state: State<'_, AppState>) -> CmdResult<Installed> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> CmdResult<Installed> {
        let installed = installer::install_xrizer().map_err(|e| e.to_string())?;
        let mut cfg = st.config.lock().unwrap();
        cfg.xrizer_path = Some(PathBuf::from(&installed.path));
        cfg.ovr_runtime = OvrRuntime::Xrizer;
        cfg.save().map_err(|e| e.to_string())?;
        Ok(installed)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// UEVR ("VR Mod") tooling status for the desktop settings card: whether
/// `protontricks-launch` is on PATH, and where the chihuahua injector is (if any).
#[derive(Serialize)]
pub struct UevrStatus {
    pub protontricks: bool,
    pub chihuahua: Option<String>,
}

#[tauri::command]
pub async fn uevr_status() -> UevrStatus {
    tauri::async_runtime::spawn_blocking(|| UevrStatus {
        protontricks: uevr::protontricks_available(),
        chihuahua: uevr::detect_chihuahua().map(|p| p.to_string_lossy().into_owned()),
    })
    .await
    .unwrap_or(UevrStatus {
        protontricks: false,
        chihuahua: None,
    })
}

/// Download the chihuahua injector ahead of time. `force` re-downloads the latest
/// even if a copy already exists; otherwise it's a no-op when one is present.
/// Returns the resolved path. Blocking (network + unzip).
#[tauri::command]
pub async fn install_chihuahua(force: bool) -> CmdResult<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let r = if force {
            uevr::reinstall_chihuahua()
        } else {
            uevr::ensure_chihuahua()
        };
        r.map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Installed `.desktop` applications, for the "add installed app" plugin picker.
#[tauri::command]
pub async fn list_installed_apps() -> CmdResult<Vec<InstalledApp>> {
    tauri::async_runtime::spawn_blocking(desktop::list_installed_apps)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn launch_plugin(state: State<AppState>, index: usize) -> CmdResult<u32> {
    let cfg = state.config.lock().unwrap().clone();
    let plugin = cfg
        .plugins
        .get(index)
        .ok_or_else(|| "no such plugin".to_string())?;
    let child = plugin.launch(&env_map(&cfg)).map_err(|e| e.to_string())?;
    let pid = child.id();
    state.plugin_children.lock().unwrap().push(child);
    Ok(pid)
}
