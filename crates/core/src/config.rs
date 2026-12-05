//! Persisted Monadeck settings and the paths derived from them.
//!
//! The whole configuration is intentionally tiny — it reflects the narrow
//! workflow Monadeck targets: point at a monado build prefix, optionally set
//! some env vars, register xrizer, and launch a few plugins by path.

use crate::audio_devices::AudioDevice;
use crate::basestations::{self, Power};
use crate::paths::monadeck_config_dir;
use crate::plugins::Plugin;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{create_dir_all, File};
use std::path::PathBuf;

/// The OpenVR compatibility layer to register. Monadeck targets xrizer; the enum
/// exists so the field is explicit and forward-compatible, not because we plan to
/// grow a build system around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OvrRuntime {
    #[default]
    Xrizer,
    /// Don't touch openvrpaths.vrpath at all (OpenXR-only usage).
    None,
}

/// Which XR runtime Monadeck orchestrates. Both are Monado-based, so the
/// device strip, app list and overlay work the same; what differs is how the
/// service is started/stopped and where its IPC socket lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// The user's Monado fork at `monado_prefix` (`monado-service`).
    #[default]
    Monado,
    /// WiVRn's streaming server (`wivrn-server`), for standalone headsets.
    /// Started as our child, controlled over the session bus. See `crate::wivrn`.
    Wivrn,
}

fn default_true() -> bool {
    true
}

fn default_setup_seen() -> bool {
    // Configs written before this field existed lack it — treat those users as
    // already onboarded. A genuine first run has NO config file, so `load()`
    // returns `Default` (below) which sets this false → the welcome shows once.
    true
}

fn default_render_scale() -> u32 {
    // Match Envision's Lighthouse default — a sharper image out of the box.
    140
}

fn default_lh_driver() -> String {
    // The Bigscreen Beyond (and other SteamVR-tracked HMDs that aren't Vive/Index)
    // need monado's steamvr_lh wrapper, enabled via STEAMVR_LH_ENABLE — the same
    // default as Envision's Lighthouse profile.
    "steamvr".to_string()
}

fn default_bsb_cams_port() -> u16 {
    8080
}

fn default_base_stations_off() -> Power {
    // What SteamVR does: everything off but Bluetooth.
    Power::Sleep
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonadeckConfig {
    /// Install/build prefix of the monado fork, e.g. `~/monado/build/install`.
    /// `monado-service`, the libs, and the runtime manifest are all derived from
    /// this — an explicit anchor is the only reliable way to find a custom fork.
    pub monado_prefix: PathBuf,

    /// Which runtime to run. Switching is only allowed while stopped.
    #[serde(default)]
    pub backend: Backend,

    /// Which WiVRn to run: the path of `wivrn-server` (or of the prefix it is
    /// installed under), or the app id of its Flatpak. `None` = autodetect
    /// (see [`crate::wivrn::detect`]). Only used when `backend` is
    /// [`Backend::Wivrn`]. Was `wivrn_server_path`, a path only, up to 2.2.2.
    #[serde(default)]
    #[serde(alias = "wivrn_server_path")]
    pub wivrn_path_or_id: Option<String>,

    /// Directory that contains the xrizer OpenVR runtime (the path written into
    /// `openvrpaths.vrpath`'s `runtime` list). `None` until the user sets it.
    pub xrizer_path: Option<PathBuf>,

    /// Which OpenVR compat layer to register on start.
    #[serde(default)]
    pub ovr_runtime: OvrRuntime,

    /// Hide the deck to the tray on close instead of quitting the app.
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,

    /// Start monado-service automatically when Monadeck launches.
    #[serde(default)]
    pub auto_start: bool,

    /// Stop a running SteamVR before starting monado. They fight over the HMD's
    /// display + tracking, so with SteamVR up monado usually fails to grab the
    /// headset or crashes — and turning on controllers/trackers can silently
    /// auto-launch SteamVR. On by default; the one case SteamVR is needed (floor
    /// calibration) doesn't run monado. See `steamvr::kill_steamvr`.
    #[serde(default = "default_true")]
    pub kill_steamvr_on_start: bool,

    /// Whether the first-run welcome / setup checklist has been dismissed (skipped
    /// or completed). False only on a fresh install (no config file) → the deck
    /// shows the welcome screen once instead of stacking individual notices.
    #[serde(default = "default_setup_seen")]
    pub setup_seen: bool,

    /// Compositor render scale, percent (`XRT_COMPOSITOR_SCALE_PERCENTAGE`).
    /// 100 = native; >100 supersamples for a sharper image (Envision uses 140).
    #[serde(default = "default_render_scale")]
    pub render_scale: u32,

    /// `U_PACING_APP_USE_MIN_FRAME_PERIOD` — unlock the compositor refresh from a
    /// power-of-two of the HMD rate; usually a sizeable perf boost.
    #[serde(default = "default_true")]
    pub min_frame_period: bool,

    /// `XRT_COMPOSITOR_COMPUTE` — use the GPU compute compositor.
    #[serde(default = "default_true")]
    pub compute_compositor: bool,

    /// `XRT_DEBUG_GUI` (+ `XRT_CURATED_GUI`) — monado's debug/preview window.
    #[serde(default)]
    pub debug_gui: bool,

    /// Apply monado's NVIDIA compositor mitigations when an NVIDIA GPU is present
    /// (`U_PACING_COMP_TIME_FRACTION_PERCENT=95`, `XRT_COMPOSITOR_USE_PRESENT_WAIT=1`).
    /// No-op on non-NVIDIA hardware, so it's safe to leave on by default.
    #[serde(default = "default_true")]
    pub nvidia_mitigation: bool,

    /// Lighthouse tracking driver. `steamvr` uses monado's steamvr_lh wrapper
    /// (enabled via `STEAMVR_LH_ENABLE=true`) and is needed for the Bigscreen
    /// Beyond; `vive`/`survive` use the FLOSS drivers (set via `LH_DRIVER`). An
    /// explicit `LH_DRIVER` in the env overrides this. See start_service.
    #[serde(default = "default_lh_driver")]
    pub lighthouse_driver: String,

    /// Run monado with a simulated headset (`SIMULATED_ENABLE`) — lets the
    /// in-headset overlay be tested on a flat screen (pair with the debug
    /// window) without any VR hardware.
    #[serde(default)]
    pub simulated_hmd: bool,

    /// Launch the built-in in-headset library overlay after the service comes
    /// up. It's a permanent, non-removable entry in the auto-launch list (ships
    /// inside the bundle); on by default, the user can disable it in Plugins.
    #[serde(default = "default_true")]
    pub overlay_enabled: bool,

    /// Environment variables injected into `monado-service` (your custom vars).
    #[serde(default)]
    pub environment: BTreeMap<String, String>,

    /// Apps to launch by explicit path alongside the service.
    #[serde(default)]
    pub plugins: Vec<Plugin>,

    /// Path to the `go-bsb-cams` binary for Bigscreen Beyond eye tracking. The
    /// one-click download fills this in; the user can also point at their own.
    #[serde(default)]
    pub bsb_cams_path: Option<PathBuf>,

    /// Port go-bsb-cams serves the eye-camera MJPEG stream on (Babble/VRCFT read it).
    #[serde(default = "default_bsb_cams_port")]
    pub bsb_cams_port: u16,

    /// Lighthouse base stations Monadeck switches over Bluetooth (added from a scan).
    #[serde(default)]
    pub base_stations: Vec<basestations::Saved>,

    /// Switch them on when VR starts and off when it stops.
    #[serde(default)]
    pub base_stations_auto: bool,

    /// What "off" means for 2.0 stations: sleep (default) or standby.
    #[serde(default = "default_base_stations_off")]
    pub base_stations_off: Power,

    /// Switch Lighthouse controllers and trackers off when VR stops, like
    /// SteamVR does (`LH_STANDBY_ON_EXIT`; the SteamVR driver only).
    #[serde(default = "default_true")]
    pub controllers_off_on_stop: bool,

    /// The default output and microphone while VR runs (None leaves the
    /// desktop's alone); the previous ones come back when it stops.
    #[serde(default)]
    pub vr_audio_output: Option<AudioDevice>,
    #[serde(default)]
    pub vr_audio_input: Option<AudioDevice>,
    /// WiVRn: make the headset's own output and microphone (which WiVRn adds
    /// while it's connected) the defaults; the picks above are for Monado.
    #[serde(default = "default_true")]
    pub vr_audio_auto: bool,

    /// Runtime updates the user put off, as `monado:<tag>` / `xrizer:<tag>`:
    /// that release isn't offered again (a newer one is).
    #[serde(default)]
    pub dismissed_updates: Vec<String>,
}

impl Default for MonadeckConfig {
    fn default() -> Self {
        Self {
            // A sensible guess; the UI lets the user correct it. Empty would be
            // more honest but this makes first-run autodetect cheaper to attempt.
            monado_prefix: PathBuf::new(),
            backend: Backend::default(),
            wivrn_path_or_id: None,
            xrizer_path: None,
            ovr_runtime: OvrRuntime::default(),
            minimize_to_tray: true,
            auto_start: false,
            kill_steamvr_on_start: true,
            setup_seen: false,
            render_scale: default_render_scale(),
            min_frame_period: true,
            compute_compositor: true,
            debug_gui: false,
            nvidia_mitigation: true,
            lighthouse_driver: default_lh_driver(),
            simulated_hmd: false,
            overlay_enabled: true,
            environment: BTreeMap::new(),
            plugins: Vec::new(),
            bsb_cams_path: None,
            bsb_cams_port: default_bsb_cams_port(),
            base_stations: Vec::new(),
            base_stations_auto: false,
            base_stations_off: default_base_stations_off(),
            controllers_off_on_stop: true,
            vr_audio_output: None,
            vr_audio_input: None,
            vr_audio_auto: true,
            dismissed_updates: Vec::new(),
        }
    }
}

impl MonadeckConfig {
    fn config_file() -> PathBuf {
        monadeck_config_dir().join("config.json")
    }

    /// Load config, returning defaults if the file doesn't exist yet.
    pub fn load() -> Self {
        let path = Self::config_file();
        match File::open(&path) {
            Ok(f) => match serde_json::from_reader(f) {
                Ok(cfg) => cfg,
                Err(e) => {
                    log::warn!("config at {} is invalid ({e}); using defaults", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_file();
        if let Some(parent) = path.parent() {
            create_dir_all(parent)
                .with_context(|| format!("creating config dir {}", parent.display()))?;
        }
        let f = File::create(&path).with_context(|| format!("writing {}", path.display()))?;
        serde_json::to_writer_pretty(f, self)?;
        Ok(())
    }

    // --- Paths derived from the monado prefix -------------------------------

    /// `<prefix>/bin/monado-service` — the binary we spawn and setcap.
    pub fn monado_service_bin(&self) -> PathBuf {
        self.monado_prefix.join("bin").join("monado-service")
    }

    /// First existing `<prefix>/<lib|lib64>/<name>`, preferring `lib`. Falls back
    /// to the `lib` path even when neither exists so callers get a usable value.
    fn lib_file(&self, name: &str) -> PathBuf {
        for libdir in ["lib", "lib64"] {
            let p = self.monado_prefix.join(libdir).join(name);
            if p.exists() {
                return p;
            }
        }
        self.monado_prefix.join("lib").join(name)
    }

    /// The OpenXR runtime shared object monado provides.
    pub fn libopenxr_monado_so(&self) -> PathBuf {
        self.lib_file("libopenxr_monado.so")
    }

    /// The libmonado shared object — what `MND_libmonado_path` points at and what
    /// libmonado-rs `dlopen`s to talk to the running service.
    pub fn libmonado_so(&self) -> PathBuf {
        self.lib_file("libmonado.so")
    }

    /// Monado's prebuilt OpenXR manifest, symlinked as the active runtime when
    /// present (preferred over synthesizing the JSON ourselves).
    pub fn openxr_monado_json(&self) -> PathBuf {
        self.monado_prefix
            .join("share")
            .join("openxr")
            .join("1")
            .join("openxr_monado.json")
    }

    /// Quick sanity check that the prefix actually points at a monado build.
    pub fn prefix_looks_valid(&self) -> bool {
        self.monado_service_bin().is_file()
    }

    // --- WiVRn ------------------------------------------------------------

    /// The WiVRn to run: the one the setting names when it is there, else
    /// autodetected, so a setting left empty or gone stale still finds one.
    /// `None` when WiVRn isn't installed.
    pub fn wivrn_install(&self) -> Option<crate::wivrn::Install> {
        self.wivrn_path_or_id
            .as_deref()
            .and_then(crate::wivrn::Install::from_setting)
            .or_else(crate::wivrn::detect)
    }

    /// Lighthouse devices are tracked by SteamVR's own driver (Monado's
    /// `steamvr_lh`): what reads and applies SteamVR's room setup and
    /// calibration. Not with WiVRn, the FLOSS drivers, or an `LH_DRIVER` override.
    pub fn steamvr_lighthouse(&self) -> bool {
        self.backend == Backend::Monado
            && !self.environment.contains_key("LH_DRIVER")
            && self.lighthouse_driver.eq_ignore_ascii_case("steamvr")
    }

    /// The output and microphone VR takes over (node names): WiVRn's own with
    /// `vr_audio_auto`, else the ones picked.
    pub fn vr_audio_targets(&self) -> (Option<String>, Option<String>) {
        use crate::audio_devices::{WIVRN_INPUT, WIVRN_OUTPUT};
        match self.backend {
            Backend::Wivrn if self.vr_audio_auto => (Some(WIVRN_OUTPUT.into()), Some(WIVRN_INPUT.into())),
            Backend::Wivrn => (None, None),
            Backend::Monado => (
                self.vr_audio_output.as_ref().map(|d| d.name.clone()),
                self.vr_audio_input.as_ref().map(|d| d.name.clone()),
            ),
        }
    }

    /// Whether the selected backend's service binary exists.
    pub fn backend_available(&self) -> bool {
        match self.backend {
            Backend::Monado => self.prefix_looks_valid(),
            Backend::Wivrn => self.wivrn_install().is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The setting was `wivrn_server_path` up to 2.2.2: a config written then
    /// keeps its WiVRn, and is saved back under the one name.
    #[test]
    fn the_old_wivrn_setting_is_still_read() {
        let mut json = serde_json::to_value(MonadeckConfig::default()).unwrap();
        let map = json.as_object_mut().unwrap();
        map.remove("wivrn_path_or_id");
        map.insert("wivrn_server_path".into(), "/opt/wivrn/bin/wivrn-server".into());
        let cfg: MonadeckConfig = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.wivrn_path_or_id.as_deref(), Some("/opt/wivrn/bin/wivrn-server"));

        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(saved["wivrn_path_or_id"], "/opt/wivrn/bin/wivrn-server");
        assert!(saved.get("wivrn_server_path").is_none());
    }

    /// A setting that leads nowhere falls back on what can be found, the same
    /// answer for "is it there" and for the start.
    #[test]
    fn a_stale_wivrn_setting_falls_back_on_detection() {
        let mut cfg = MonadeckConfig::default();
        cfg.backend = Backend::Wivrn;
        let found = crate::wivrn::detect();
        for stale in [None, Some(""), Some("/nonexistent/bin/wivrn-server"), Some("org.example.Gone")] {
            cfg.wivrn_path_or_id = stale.map(str::to_string);
            assert_eq!(cfg.wivrn_install(), found, "setting {stale:?}");
            assert_eq!(cfg.backend_available(), found.is_some(), "setting {stale:?}");
        }
    }
}
