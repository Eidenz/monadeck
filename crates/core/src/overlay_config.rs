//! Persisted in-headset overlay preferences (separate from the desktop config).
use crate::paths::monadeck_config_dir;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub audio_enabled: bool,
    pub audio_volume: f32,
    /// Summon the dashboard tilted to match the headset's pitch (vs. always
    /// upright facing you).
    pub summon_tilt: bool,
    /// Snap the dashboard exactly level when it's carried (or tilt-summoned)
    /// within a few degrees of it.
    pub panel_level: bool,
    /// Distance the dashboard sits in front of you, metres.
    pub panel_dist: f32,
    /// Overall panel size multiplier (1.0 = default).
    pub panel_scale: f32,
    /// Cylinder curvature multiplier (1.0 = wraps around you; larger = flatter).
    pub panel_curve: f32,
    /// Playspace tracking-origin offset (OVRAS-style): metres + yaw in degrees.
    pub playspace_x: f32,
    pub playspace_y: f32,
    pub playspace_z: f32,
    pub playspace_yaw: f32,
    /// Seconds chihuahua waits after launching a UEVR game before injecting.
    pub uevr_delay: u32,
    /// Seconds to count down before a "Freeze controllers" actually applies, so
    /// you can settle into position first.
    pub freeze_delay_secs: f32,
    /// xdg-desktop-portal ScreenCast restore token (desktop viewer): lets the
    /// next launch re-use the approved monitors without the share dialog.
    /// Superseded by `screencast_tokens`; still written (the first one) so an
    /// older Monadeck keeps its first screen.
    pub screencast_token: Option<String>,
    /// One restore token per ScreenCast session, restored in order. Portals
    /// whose dialog shares a single monitor (Hyprland, Sway…) get a session
    /// per screen. See [`OverlayConfig::saved_screencast_tokens`].
    pub screencast_tokens: Vec<String>,
    /// The monitors (connector names) each of those sessions shares: one whose
    /// monitor isn't connected waits for it, instead of the portal opening its
    /// share dialog on the desktop.
    pub screencast_screens: BTreeMap<String, Vec<String>>,
    /// Physical width of mirrored screens, metres.
    pub screen_width_m: f32,
    /// Curve new screens start with (0 = flat, 1 = the widest wrap).
    pub screen_curve: f32,
    /// Opacity new screens start with (0.2..=1).
    pub screen_opacity: f32,
    /// How far in front of you a freshly shown screen appears, metres.
    pub screen_spawn_dist: f32,
    /// Every screen's brightness (0.2..=1) and warm tint (0 = off ..= 1).
    pub screen_brightness: f32,
    pub screen_warmth: f32,
    /// Before 1.8: B on a screen sent a middle click. It's a binding now
    /// (`bindings::own::MOUSE_SET`): carried over once at start, then cleared.
    pub mouse_b_middle: bool,
    /// Bottom-bar order of the mirrored screens (output names, first = leftmost).
    pub screen_order: Vec<String>,
    /// Re-apply the last used desktop layout when the screens become available.
    pub restore_layout: bool,
    /// Restore it out of sight: loaded, but hidden until a double-B brings it up.
    pub restore_layout_hidden: bool,
    /// Thumbstick scroll speed multiplier (1 = default).
    pub scroll_speed: f32,
    /// Trigger-held cursor motion below this many desktop px stays a click
    /// (doesn't turn into a drag).
    pub drag_threshold_px: f32,
    /// Show the wrist watch (left controller).
    pub watch_enabled: bool,
    /// Extra time zones on the watch (IANA names, e.g. "Asia/Tokyo").
    pub watch_timezones: Vec<String>,
    /// 24-hour clock on the watch and bottom bar.
    pub watch_24h: bool,
    /// Watch position locked (unlock from the watch to grip-move it).
    pub watch_locked: bool,
    /// Wear the watch on the right wrist (the left hand then points at it).
    pub watch_right_hand: bool,
    /// Watch pose relative to the left controller's aim pose `[x,y,z,qx,qy,qz,qw]`
    /// (None = built-in default).
    pub watch_offset: Option<[f32; 7]>,
    /// Same, for UdCap gloves: they sit on the hand very differently from a
    /// controller, so they keep their own spot (None = `watch_offset`, so
    /// nothing moves until the glove spot is tuned).
    pub watch_offset_gloves: Option<[f32; 7]>,
    /// The right-wrist spots (None = the left one mirrored).
    pub watch_offset_right: Option<[f32; 7]>,
    pub watch_offset_right_gloves: Option<[f32; 7]>,
    /// Watch size multiplier (grip + trigger + push/pull, like screens).
    pub watch_scale: f32,
    /// Minimal watch: a clock-only pill tucked toward the wrist (tap to peek at
    /// the full watch). Also togglable over OSC.
    pub watch_mini: bool,
    /// Controller ticks while typing on the VR keyboard.
    pub keyboard_haptics: bool,
    /// OSC control listener (VRChat avatar parameters, VRCOSC…) on udp/`osc_port`.
    pub osc_enabled: bool,
    pub osc_port: u16,
    /// Pause a screen's capture after a couple of seconds out of view.
    pub gaze_pause: bool,
    /// Double-B restore: bring screens back centred in view (one screen / one
    /// docked group) or head-relative (several undocked), unless it's an
    /// untouched loaded layout.
    pub recenter_on_toggle: bool,
    /// Restored screens tilt to match the headset's pitch (else upright).
    pub screen_restore_tilt: bool,
    /// Snap screens exactly level when they're carried (or restored) within a
    /// few degrees of it.
    pub screen_level: bool,
    /// VR keyboard size multiplier.
    pub keyboard_scale: f32,
    /// Cap the compositor's screencast frame rate (0 = unlimited). Frames above
    /// the headset rate are never seen, so this only saves compositor work.
    pub capture_max_fps: u32,
    /// Downscale mirrored screens to this height in VR (0 = native).
    pub capture_max_height: u32,
    /// 360° background while no game runs.
    pub skybox_enabled: bool,
    /// Custom equirectangular JPEG/PNG for the background (None = built-in).
    pub skybox_path: Option<String>,
    /// Dim the game behind the open dashboard, like SteamVR.
    pub dim_game: bool,
    /// How dark it gets (0.1..=0.9 of black over the game).
    pub dim_strength: f32,
    /// SteamVR's 3D models, shown while the dashboard is open or no game runs.
    pub models_controllers: bool,
    pub models_trackers: bool,
    /// Hand skeletons: hand tracking, UdCap gloves.
    pub models_hands: bool,
    pub models_base_stations: bool,
    /// The floor grid, while no game runs.
    pub models_grid: bool,
    /// The boundary's walls fade in as you near them (when one is drawn).
    pub boundary_walls: bool,
    /// Trackers (feet, waist) bring the walls up too, not only the headset and hands.
    pub boundary_trackers: bool,
    /// The boundary's outline stays on the floor in games.
    pub boundary_floor: bool,
    /// How close (metres) to a wall before it shows.
    pub boundary_reach: f32,
    /// How far a wall's glow spreads around the headset, and around the hands
    /// and trackers (1 = the usual size).
    pub boundary_glow_head: f32,
    pub boundary_glow_hands: f32,
    // Screenshots (from monado-frame).
    pub qr_detect: bool,
    pub qr_autodelete: bool,
    pub skip_wrist_photo: bool,
    pub skip_wrist_qr: bool,
    /// Delete screenshots older than this on launch (0 = keep forever).
    pub cleanup_days: i32,
    /// % trimmed off each edge of new framed shots (0 = off).
    pub crop_margin: i32,
    /// monado-frame's config.json was imported once.
    pub photos_settings_imported: bool,
    /// Mirror desktop (D-Bus) notifications as toasts.
    pub notifications_enabled: bool,
    /// Listen for XSOverlay-protocol notifications (udp/42069).
    pub notifications_xso: bool,
    pub notifications_sound: bool,
    /// Notification sound level, 0 (mute) ..= 1, on top of the UI volume.
    pub notifications_volume: f32,
    /// The watch's four quick buttons (ids: keyboard, recenter, layouts, freeze,
    /// letgo, timer, screenshot, screens, mute, photos, gaming).
    pub watch_buttons: Vec<String>,
    /// Keyboard follows its docked screen's visibility, and pops up when a text
    /// field gets focus on the desktop (accessibility bus). Off by default.
    pub keyboard_auto: bool,
    /// Playspace drag (hold the trackpad — A+B on gloves — and move the hand):
    /// which hands may drag: "both" | "left" | "right" | "off".
    pub ps_drag_hands: String,
    /// Drag button: "auto" (trackpad, A+B when that hand is a UdCap glove) |
    /// "pad" | "ab".
    pub ps_drag_button: String,
    /// Dragging may also move you up/down (else horizontal only).
    pub ps_drag_vertical: bool,
    /// Screens, keyboard, photos and the dashboard move with you while dragging.
    pub ps_drag_follow: bool,
    // --- Gaming mode -------------------------------------------------------
    /// Game rumble becomes controller haptics.
    pub game_rumble: bool,
    /// What the screens hang from while gaming: "world" | "head" | "handheld".
    pub game_dock: String,
    /// Screen width while held between the hands, metres.
    pub game_handheld_width: f32,
    /// Remap profile last picked (by name; None = the stock Xbox layout).
    pub game_profile: Option<String>,
    /// Keep gaming mode's virtual pad away from VR games (they would read it
    /// as a gamepad behind your flat game): a per-game Proton local fix.
    pub game_hide_pad_from_vr: bool,
    /// When a controller switches off, in-game hands freeze in place (true, the
    /// Monado fork's default) or it's reported off so apps can take over.
    /// Applied to the service whenever it comes up (fork libmonado 1.9).
    pub hold_pose_when_off: bool,
    /// Body trackers no base station can see are estimated instead of freezing
    /// in place (true, unless switched off). Applied like the above (fork
    /// libmonado 1.12), so it's about wired headsets: WiVRn has no such thing.
    pub estimate_hidden_trackers: bool,
    /// The room is levelled by motion sensors instead of by what the base
    /// stations say is up. Applied like the above (fork libmonado 1.12).
    pub level_room: bool,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            audio_enabled: true,
            audio_volume: 0.55,
            summon_tilt: false,
            panel_level: true,
            panel_dist: 1.5,
            panel_scale: 1.0,
            panel_curve: 1.0,
            playspace_x: 0.0,
            playspace_y: 0.0,
            playspace_z: 0.0,
            playspace_yaw: 0.0,
            uevr_delay: 30,
            freeze_delay_secs: 3.0,
            screencast_token: None,
            screencast_tokens: Vec::new(),
            screencast_screens: BTreeMap::new(),
            screen_width_m: 1.35,
            screen_curve: 0.0,
            screen_opacity: 1.0,
            screen_spawn_dist: 1.6,
            screen_brightness: 1.0,
            screen_warmth: 0.0,
            mouse_b_middle: false,
            screen_order: Vec::new(),
            restore_layout: true,
            restore_layout_hidden: true,
            scroll_speed: 1.0,
            drag_threshold_px: 14.0,
            watch_enabled: true,
            watch_timezones: vec!["America/New_York".into(), "Asia/Tokyo".into()],
            watch_24h: false,
            watch_locked: true,
            watch_right_hand: false,
            watch_offset: None,
            watch_offset_gloves: None,
            watch_offset_right: None,
            watch_offset_right_gloves: None,
            watch_scale: 1.0,
            gaze_pause: true,
            recenter_on_toggle: true,
            screen_restore_tilt: false,
            screen_level: true,
            keyboard_scale: 1.0,
            capture_max_fps: 90,
            capture_max_height: 0,
            skybox_enabled: true,
            skybox_path: None,
            dim_game: true,
            dim_strength: 0.5,
            models_controllers: true,
            models_trackers: true,
            models_hands: true,
            models_base_stations: true,
            models_grid: true,
            boundary_walls: true,
            boundary_trackers: true,
            boundary_floor: false,
            boundary_reach: 0.4,
            boundary_glow_head: 1.0,
            boundary_glow_hands: 1.0,
            qr_detect: false,
            qr_autodelete: false,
            skip_wrist_photo: false,
            skip_wrist_qr: false,
            cleanup_days: 0,
            crop_margin: 0,
            photos_settings_imported: false,
            notifications_enabled: true,
            notifications_xso: true,
            notifications_sound: true,
            notifications_volume: 0.7,
            watch_buttons: vec!["keyboard".into(), "recenter".into(), "layouts".into(), "freeze".into()],
            keyboard_auto: false,
            ps_drag_hands: "both".into(),
            ps_drag_button: "auto".into(),
            ps_drag_vertical: true,
            ps_drag_follow: true,
            game_rumble: true,
            game_dock: "world".into(),
            game_handheld_width: 0.6,
            game_profile: None,
            game_hide_pad_from_vr: true,
            watch_mini: false,
            keyboard_haptics: true,
            osc_enabled: false,
            osc_port: 9001,
            hold_pose_when_off: true,
            estimate_hidden_trackers: true,
            level_room: false,
        }
    }
}

impl OverlayConfig {
    fn file() -> PathBuf {
        monadeck_config_dir().join("overlay.json")
    }

    /// The saved ScreenCast sessions: `screencast_tokens`, or the single token
    /// an older version saved.
    pub fn saved_screencast_tokens(&self) -> Vec<String> {
        if self.screencast_tokens.is_empty() {
            self.screencast_token.iter().cloned().collect()
        } else {
            self.screencast_tokens.clone()
        }
    }

    pub fn load() -> Self {
        fs::read_to_string(Self::file())
            .ok()
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::file();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_trackers_are_estimated_unless_switched_off() {
        // Also for whoever comes from a version that didn't have it.
        let old: OverlayConfig = serde_json::from_str(r#"{"hold_pose_when_off":false}"#).unwrap();
        assert!(old.estimate_hidden_trackers);
        assert!(!old.level_room);
        let off: OverlayConfig = serde_json::from_str(r#"{"estimate_hidden_trackers":false}"#).unwrap();
        assert!(!off.estimate_hidden_trackers);
    }

    #[test]
    fn screencast_tokens_migrate_from_the_single_token() {
        // An older config: one token, no list.
        let old: OverlayConfig = serde_json::from_str(r#"{"screencast_token":"abc"}"#).unwrap();
        assert_eq!(old.saved_screencast_tokens(), vec!["abc".to_string()]);
        // The list wins once there is one.
        let new: OverlayConfig = serde_json::from_str(r#"{"screencast_token":"abc","screencast_tokens":["abc","def"]}"#).unwrap();
        assert_eq!(new.saved_screencast_tokens(), vec!["abc".to_string(), "def".to_string()]);
        assert!(OverlayConfig::default().saved_screencast_tokens().is_empty());
    }
}
