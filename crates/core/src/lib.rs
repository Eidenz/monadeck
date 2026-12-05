//! Monadeck core — the small, framework-agnostic orchestration layer.
//!
//! Everything Monadeck actually does reduces to a handful of jobs, each ported
//! from Envision's proven implementation and kept free of any UI dependency so
//! it can be unit-tested and driven from the Tauri layer (or a CLI, or tests):
//!
//! - [`cmd_runner`] — spawn `monado-service`, stream its stdout/stderr to logs.
//! - [`active_runtime`] — point the OpenXR loader at monado, with backup/restore.
//! - [`openvr_paths`] — register xrizer as the OpenVR runtime, with backup/restore.
//! - [`setcap`] — set/verify `CAP_SYS_NICE=eip` on the service binary.
//! - [`preflight`] — runtime prerequisite checks (udev rules, pkexec) for other boxes.
//! - [`room_setup`] — floor/centre/forward for steamvr_lh, written without SteamVR.
//! - [`boundary`] — the play area's walls, in SteamVR's chaperone file or our own.
//! - [`floor_calibration`] — the same through SteamVR's `vrcmd` (stock Monado fallback).
//! - [`pairing`] — pair controllers/trackers to their USB receivers.
//! - [`basestations`] — base station power + channel over Bluetooth.
//! - [`audio_devices`] — the headset's speakers and microphone while VR runs.
//! - [`survive_calibration`] — import SteamVR calibration into libsurvive (survive driver).
//! - [`devices`] — live device list via libmonado (`auto_connect`).
//! - [`wivrn`] — the WiVRn backend: detect the server, drive it over D-Bus.
//! - [`flatpak`] — find, run and stop an app installed as a Flatpak (WiVRn's).
//! - [`wivrn_usb`] — connect a headset to WiVRn through its USB cable (adb).
//! - [`bindings`] — games' controller bindings, as xrizer reads and overrides them.
//! - [`plugins`] — launch arbitrary apps by explicit path alongside the service.
//! - [`config`] / [`paths`] — persisted settings and well-known file locations.

pub mod active_runtime;
pub mod audio_devices;
pub mod basestations;
pub mod bindings;
pub mod boundary;
pub mod cmd_runner;
pub mod collections;
pub mod config;
pub mod desktop;
pub mod desktop_layouts;
pub mod devices;
pub mod favorites;
pub mod flatpak;
pub mod floor_calibration;
pub mod gamepad_profiles;
pub mod gpu;
pub mod host;
pub mod installer;
pub mod kwin_freeze;
pub mod launch_options;
pub mod monado_conn;
pub mod openvr_paths;
pub mod overlay_config;
pub mod pairing;
pub mod paths;
pub mod playspace_overrides;
pub mod playtime;
pub mod plugins;
pub mod preflight;
pub mod proton;
pub mod room_setup;
pub mod setcap;
pub mod steam;
pub mod steamvr;
pub mod survive_calibration;
pub mod uevr;
pub mod vr_games;
pub mod watch;
pub mod wivrn;
pub mod wivrn_usb;

pub use config::MonadeckConfig;
