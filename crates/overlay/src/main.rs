// monadeck-overlay — in-headset VR game-library launcher for Monado.
//
// An OpenXR overlay session (XR_EXTX_overlay) that renders one large
// SteamVR-dashboard-style egui panel as a composition-layer quad, with a
// controller laser pointer for selection and grip-to-move. Game discovery and
// cover art come from monadeck-core (shared with the desktop launcher).
//
// The OpenXR/Vulkan/egui/laser plumbing is adapted from monado-frame.

mod a11y;
mod audio;
mod bindings;
mod boundary;
mod desktop;
mod gamemode;
mod gamepad;
mod games;
mod gfx;
mod launch;
mod mathx;
mod media;
mod monado;
mod notifications;
mod osc;
mod photos;
mod preview;
mod scene;
mod shots;
mod sky;
mod toast;
mod ui;

use std::collections::{HashMap, HashSet};
use std::os::raw::c_char;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{bail, Result};
use ash::vk;
use ash::vk::Handle as _;
use openxr as xr;

use gfx::{
    cyl_layout, cylinder_layer, fill_laser, laser_quad, make_laser, make_panel, quad_layer,
    render_panel,
};
use mathx::{front_pose, level_within, locate_pose, offset_pose, pose_compose, pose_invert, posef, qf, quat_rotate, raycast, raycast_cylinder};
use monadeck_core::host;

static VK_ENTRY: OnceLock<ash::Entry> = OnceLock::new();

const GRAB_START: f32 = 0.40; // grip FORCE to start moving the panel
const GRAB_RELEASE: f32 = 0.15;
/// Curve radius for the cylinder panel (m). Equals the panel's anchor distance,
/// so the cylinder axis lands at the viewer — a SteamVR-style wrap.
const CURVE_RADIUS: f32 = 1.5;

#[derive(Clone, Copy, PartialEq)]
enum PanelId {
    Main,
    Rail,
    Bottom,
}

/// The closest panel the laser hit this frame (one active pointer at a time).
#[derive(Clone, Copy)]
struct Hit {
    panel: PanelId,
    u: f32,
    v: f32,
    t: f32,
    down: bool,
    aim: xr::Posef,
    path: xr::Path,
}

/// The SteamVR-style game-launch popup: its own composition layer (so it
/// survives the dashboard closing), placed in front of the head when the game is
/// launched. Lives until the game is detected running, or `deadline` passes. The
/// hero art is decoded on a background thread into `hero` (loaded into the popup
/// panel's own egui context — textures are per-context).
/// What the popup is telling you (driven by the launch tracker).
#[derive(Clone, Copy, PartialEq)]
enum PopupPhase {
    /// Asked Steam; nothing running yet.
    Starting,
    /// The game's process is up.
    Loading,
    /// It died while Proton was updating its prefix; launched once more.
    Retrying,
    /// It's up: a green check for a moment, then the popup closes.
    Done,
    /// It didn't make it: a red cross and "Failed to launch", then it closes.
    Failed,
}

/// How long the outcome stays on the popup before it closes.
const POPUP_DONE_SECS: f32 = 2.0;
const POPUP_FAILED_SECS: f32 = 3.0;

/// The popup gives up after this long whatever happens (so it can never
/// stick); normally the tracker dismisses it far sooner — the game is up, or
/// it crashed / was closed.
const POPUP_FALLBACK_SECS: u64 = 60;
/// Seconds the dim behind the dashboard takes to come in (or go) completely.
const DIM_FADE_SECS: f32 = 0.25;

struct LaunchPopup {
    name: String,
    phase: PopupPhase,
    /// VR-Mod (UEVR) launch — its status switches to the injection-wait message.
    uevr: bool,
    pose: xr::Posef,
    started: Instant,
    deadline: Instant,
    hero: games::ArtState,
    /// Pending background decode of the game's hero art (None once resolved).
    hero_rx: Option<std::sync::mpsc::Receiver<Option<egui::ColorImage>>>,
}

impl LaunchPopup {
    /// The status line under the title. A UEVR launch shows a brief "Starting…"
    /// then the injection-wait message (chihuahua waits before injecting).
    fn status(&self) -> &'static str {
        if self.phase == PopupPhase::Done {
            ""
        } else if self.phase == PopupPhase::Failed {
            "Failed to launch"
        } else if self.phase == PopupPhase::Retrying {
            "Proton updated this game's files · launching again…"
        } else if self.uevr && self.started.elapsed().as_secs_f32() > 1.5 {
            "Waiting for VR Mod injection…"
        } else if self.phase == PopupPhase::Loading {
            "Loading…"
        } else {
            "Starting…"
        }
    }

    fn glyph(&self) -> ui::LaunchGlyph {
        match self.phase {
            PopupPhase::Done => ui::LaunchGlyph::Done,
            PopupPhase::Failed => ui::LaunchGlyph::Failed,
            _ => ui::LaunchGlyph::Spinner,
        }
    }

    /// Show the outcome for a moment, then close (via the deadline).
    fn finish(&mut self, ok: bool) {
        self.phase = if ok { PopupPhase::Done } else { PopupPhase::Failed };
        let secs = if ok { POPUP_DONE_SECS } else { POPUP_FAILED_SECS };
        self.deadline = Instant::now() + std::time::Duration::from_secs_f32(secs);
    }

    fn finished(&self) -> bool {
        matches!(self.phase, PopupPhase::Done | PopupPhase::Failed)
    }

    /// A fresh popup in front of the head; the hero art decodes on a worker and
    /// is loaded into the popup panel's own egui context when it lands.
    fn open(name: String, cover_id: Option<String>, uevr: bool, extra_secs: u64, hmd: Option<&xr::Posef>) -> Self {
        let pose = match hmd {
            Some(h) => front_pose(h, 1.25, 0.0, 0.0, false),
            None => posef([0.0, 0.0, -1.25]),
        };
        let hero_rx = cover_id.map(|id| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(games::decode(&id, games::ArtKind::Hero));
            });
            rx
        });
        Self {
            name,
            phase: PopupPhase::Starting,
            uevr,
            pose,
            started: Instant::now(),
            deadline: Instant::now() + std::time::Duration::from_secs(POPUP_FALLBACK_SECS + extra_secs),
            hero: games::ArtState::Idle,
            hero_rx,
        }
    }
}

/// Stamp the per-user metadata (favorite flag · tracked playtime · collection
/// membership) onto a freshly scanned catalogue, keyed by each game's cover id.
fn apply_user_meta(
    games: &mut [games::LibGame],
    favorites: &HashSet<String>,
    uevr_games: &HashSet<String>,
    playtime: &HashMap<String, u64>,
    collections: &[monadeck_core::collections::Collection],
) {
    for g in games.iter_mut() {
        match g.cover_id.as_ref() {
            Some(id) => {
                g.is_favorite = favorites.contains(id);
                g.uevr = uevr_games.contains(id);
                g.tracked_minutes = playtime.get(id).map(|&s| (s / 60) as u32).filter(|&m| m > 0);
                g.collections = collections
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.members.iter().any(|m| m == id))
                    .map(|(ci, _)| ci)
                    .collect();
            }
            None => {
                g.is_favorite = false;
                g.uevr = false;
                g.tracked_minutes = None;
                g.collections.clear();
            }
        }
    }
}

unsafe extern "system" fn get_instance_proc_addr(
    instance: xr::sys::platform::VkInstance,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let entry = VK_ENTRY.get().expect("vk entry not initialised");
    let vk_instance = vk::Instance::from_raw(instance as _);
    (entry.static_fn().get_instance_proc_addr)(vk_instance, name)
}

fn main() {
    // `monadeck-overlay --desktop-selftest`: exercise the desktop-viewer capture
    // path (portal → PipeWire → Vulkan import → PNG) with no headset/runtime.
    if std::env::args().any(|a| a == "--a11y-selftest") {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();
        let a = a11y::A11y::start();
        println!("a11y ok={} — click into text fields on the desktop for 25 s", a.ok);
        let t = Instant::now();
        while t.elapsed().as_secs() < 25 {
            for ev in a.drain() {
                println!("  focus: role={:?} editable={} app={:?}", ev.role, ev.editable, ev.app);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        return;
    }
    if std::env::args().any(|a| a == "--notify-selftest") {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        let n = notifications::Notifications::start(true, true);
        println!("dbus={} udp={} — listening 12 s; send `notify-send` / an XSO UDP packet", n.dbus_ok, n.udp_ok);
        let t = Instant::now();
        while t.elapsed().as_secs() < 12 {
            for i in n.drain() {
                println!("  [{:?}] app={:?} title={:?} body={:?} timeout={} icon={}", i.source, i.app, i.title, i.body, i.timeout, i.icon.is_some());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        return;
    }
    if let Some(i) = std::env::args().position(|a| a == "--scene-selftest") {
        let dir = std::env::args().nth(i + 1).unwrap_or_else(|| "scene-selftest".into());
        if let Err(e) = scene::selftest::run(std::path::Path::new(&dir)) {
            eprintln!("scene selftest FAILED: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(i) = std::env::args().position(|a| a == "--toast-preview") {
        // Render every toast kind (and the unfold animation) to PNGs, no VR needed.
        let dir = std::env::args().nth(i + 1).unwrap_or_else(|| "toast-preview".into());
        if let Err(e) = preview::run(std::path::Path::new(&dir)) {
            eprintln!("toast preview FAILED: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().any(|a| a == "--keyboard-selftest") {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        if let Err(e) = desktop::selftest::keyboard() {
            eprintln!("keyboard selftest FAILED: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().any(|a| a == "--launch-selftest") {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        if let Err(e) = launch::selftest() {
            eprintln!("launch selftest FAILED: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().any(|a| a == "--gamepad-selftest") {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        if let Err(e) = gamepad::selftest() {
            eprintln!("gamepad selftest FAILED: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().any(|a| a == "--desktop-selftest") {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        if let Err(e) = desktop::selftest::run() {
            eprintln!("desktop selftest FAILED: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if let Err(e) = run() {
        log::error!("overlay exited with error: {e:?}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // --- OpenXR instance (overlay) ------------------------------------------
    let entry = xr::Entry::linked();
    let available = entry.enumerate_extensions()?;
    if !available.khr_vulkan_enable2 {
        bail!("runtime is missing XR_KHR_vulkan_enable2");
    }
    if !available.extx_overlay {
        bail!("runtime is missing XR_EXTX_overlay");
    }
    // Curved (cylinder) panel when the runtime supports it — the SteamVR look.
    // MONADECK_OVERLAY_FLAT forces the flat quad (debugging / comparison).
    let curved = available.khr_composition_layer_cylinder && std::env::var("MONADECK_OVERLAY_FLAT").is_err();
    let mut exts = xr::ExtensionSet::default();
    exts.khr_vulkan_enable2 = true;
    // Per-layer opacity for mirrored desktop screens.
    let color_scale = available.khr_composition_layer_color_scale_bias;
    exts.khr_composition_layer_color_scale_bias = color_scale;
    // 360° background while no game runs.
    let equirect = available.khr_composition_layer_equirect2;
    exts.khr_composition_layer_equirect2 = equirect;
    exts.extx_overlay = true;
    exts.khr_composition_layer_cylinder = curved;
    // The 3D layer: glove hands, and a space per tracker (Monado's xdev spaces).
    let hand_tracking = available.ext_hand_tracking;
    exts.ext_hand_tracking = hand_tracking;
    // Hands from cameras and gloves only: an Index's finger tracking is a
    // controller, drawn as one.
    let hand_sources = hand_tracking && available.ext_hand_tracking_data_source;
    exts.ext_hand_tracking_data_source = hand_sources;
    // `other` holds NUL-terminated names.
    let xdev_name = [openxr_mndx_xdev_space::XR_MNDX_XDEV_SPACE_EXTENSION_NAME.as_bytes(), b"\0"].concat();
    let xdev_spaces = available.other.contains(&xdev_name);
    if xdev_spaces {
        exts.other.push(xdev_name);
    }
    let xr_instance = entry.create_instance(
        &xr::ApplicationInfo {
            api_version: xr::Version::new(1, 0, 32),
            application_name: "monadeck-overlay",
            application_version: 0,
            engine_name: "monadeck-overlay",
            engine_version: 0,
        },
        &exts,
        &[],
    )?;
    let props = xr_instance.properties()?;
    log::info!("OpenXR runtime: {} {}", props.runtime_name, props.runtime_version);
    let system = xr_instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)?;
    // The headset's name (WiVRn: "Meta Quest 3 on WiVRn"): picks controller models.
    let system_name = xr_instance.system_properties(system).map(|p| p.system_name).unwrap_or_default();
    log::info!("OpenXR system: {system_name}");
    let _reqs = xr_instance.graphics_requirements::<xr::Vulkan>(system)?;
    let modes = xr_instance.enumerate_environment_blend_modes(system, xr::ViewConfigurationType::PRIMARY_STEREO)?;
    let blend_mode = overlay_blend_mode(&modes);
    log::info!("Environment blend mode: {blend_mode:?}");

    // --- Vulkan via XR ------------------------------------------------------
    let vk_entry = unsafe { ash::Entry::load() }?;
    VK_ENTRY.set(vk_entry).ok();
    let app_info = vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 1, 0));
    let vk_instance_raw = unsafe {
        xr_instance
            .create_vulkan_instance(
                system,
                get_instance_proc_addr,
                std::ptr::from_ref(&vk::InstanceCreateInfo::default().application_info(&app_info)).cast(),
            )?
            .map_err(vk::Result::from_raw)?
    };
    let vk_instance = unsafe {
        ash::Instance::load(
            VK_ENTRY.get().unwrap().static_fn(),
            vk::Instance::from_raw(vk_instance_raw as _),
        )
    };
    let phys_raw = unsafe { xr_instance.vulkan_graphics_device(system, vk_instance_raw as _)? };
    let physical_device = vk::PhysicalDevice::from_raw(phys_raw as _);
    let queue_family_index = unsafe {
        vk_instance
            .get_physical_device_queue_family_properties(physical_device)
            .iter()
            .enumerate()
            .find(|(_, q)| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .map(|(i, _)| i as u32)
            .ok_or_else(|| anyhow::anyhow!("no graphics queue family"))?
    };
    let priorities = [1.0f32];
    let queue_infos =
        [vk::DeviceQueueCreateInfo::default().queue_family_index(queue_family_index).queue_priorities(&priorities)];
    // Desktop viewer: DMA-BUF import extensions (all-or-nothing; SHM fallback otherwise).
    let (dmabuf_exts, dmabuf_ok) = desktop::dmabuf::available_extensions(&vk_instance, physical_device);
    let device_create_info =
        vk::DeviceCreateInfo::default().queue_create_infos(&queue_infos).enabled_extension_names(&dmabuf_exts);
    let vk_device_raw = unsafe {
        xr_instance
            .create_vulkan_device(
                system,
                get_instance_proc_addr,
                phys_raw as _,
                std::ptr::from_ref(&device_create_info).cast(),
            )?
            .map_err(vk::Result::from_raw)?
    };
    let device = unsafe { ash::Device::load(vk_instance.fp_v1_0(), vk::Device::from_raw(vk_device_raw as _)) };
    let queue = unsafe { device.get_device_queue(queue_family_index, 0) };

    let cmd_pool = unsafe {
        device.create_command_pool(
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(queue_family_index)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )?
    };
    let cmd = unsafe {
        device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(cmd_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1),
        )?[0]
    };
    let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None)? };

    // --- Overlay session ----------------------------------------------------
    let (session, mut frame_waiter, mut frame_stream) = unsafe {
        let raw = create_overlay_session(
            &xr_instance,
            system,
            &xr::vulkan::SessionCreateInfo {
                instance: vk_instance_raw as _,
                physical_device: phys_raw as _,
                device: vk_device_raw as _,
                queue_family_index,
                queue_index: 0,
            },
        )
        .map_err(|e| anyhow::anyhow!("xrCreateSession (overlay) failed: {:?}", e))?;
        xr::Session::<xr::Vulkan>::from_raw(xr_instance.clone(), raw, Box::new(()))
    };
    let space = session.create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)?;
    // STAGE (floor, tracking origin) is stable across sessions; LOCAL is
    // re-anchored at the head each start. Desktop layouts are stored in STAGE.
    let stage_space = session.create_reference_space(xr::ReferenceSpaceType::STAGE, xr::Posef::IDENTITY).ok();
    if stage_space.is_none() {
        log::warn!("no STAGE reference space; desktop layouts will use LOCAL");
    }
    let view_space = session.create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)?;

    // --- Format + render pass + allocator -----------------------------------
    let formats = session.enumerate_swapchain_formats()?;
    let preferred = [
        vk::Format::B8G8R8A8_SRGB,
        vk::Format::R8G8B8A8_SRGB,
        vk::Format::B8G8R8A8_UNORM,
        vk::Format::R8G8B8A8_UNORM,
    ];
    let format = preferred
        .into_iter()
        .find(|w| formats.iter().any(|f| (*f as i64) == (w.as_raw() as i64)))
        .unwrap_or(vk::Format::B8G8R8A8_SRGB);
    let srgb = matches!(format, vk::Format::B8G8R8A8_SRGB | vk::Format::R8G8B8A8_SRGB);
    log::info!("swapchain format {:?} srgb={} curved={}", format, srgb, curved);

    let color_attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_ref = [vk::AttachmentReference::default().attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let subpass = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&color_ref)];
    let attachments = [color_attachment];
    let render_pass = unsafe {
        device.create_render_pass(
            &vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpass),
            None,
        )?
    };

    let allocator = Arc::new(Mutex::new(
        gpu_allocator::vulkan::Allocator::new(&gpu_allocator::vulkan::AllocatorCreateDesc {
            instance: vk_instance.clone(),
            device: device.clone(),
            physical_device,
            debug_settings: Default::default(),
            buffer_device_address: false,
            allocation_sizes: Default::default(),
        })
        .map_err(|e| anyhow::anyhow!("gpu-allocator init: {e}"))?,
    ));

    // The 3D layer: SteamVR's models of controllers, trackers and base
    // stations, glove hands and the floor grid (see `scene`).
    let recommended = xr_instance
        .enumerate_view_configuration_views(system, xr::ViewConfigurationType::PRIMARY_STEREO)?
        .first()
        .map(|v| (v.recommended_image_rect_width, v.recommended_image_rect_height))
        .unwrap_or((1440, 1600));
    let mut scene = match scene::Scene::new(&device, allocator.clone(), format, recommended) {
        Ok(s) => Some(s),
        Err(e) => {
            log::warn!("scene: no 3D layer ({e:#})");
            None
        }
    };
    let hand_trackers = if hand_tracking && xr_instance.supports_hand_tracking(system).unwrap_or(false) {
        let make = |hand| scene::hand_tracker(&session, &xr_instance, hand, hand_sources);
        match (make(xr::Hand::LEFT), make(xr::Hand::RIGHT)) {
            (Ok(l), Ok(r)) => Some([l, r]),
            _ => None,
        }
    } else {
        None
    };
    let xdev_list = if xdev_spaces {
        use openxr_mndx_xdev_space::SessionXDevExtensionMNDX as _;
        session.get_xdev_list().map_err(|e| log::warn!("scene: no device list ({e})")).ok()
    } else {
        None
    };
    // Trackers by model, re-listed when the device list changes.
    let mut trackers3d: Vec<(&'static str, String, xr::Space)> = Vec::new();
    let mut xdev_generation: Option<u64> = None;
    let mut xdev_checked: Option<Instant> = None;
    // Base stations from SteamVR's files (re-read now and then).
    let mut stations3d: Vec<monadeck_core::room_setup::BaseStation> = Vec::new();
    let mut stations_read: Option<Instant> = None;
    // The boundary (Settings › Boundary): the one kept (re-read now and then),
    // and one being drawn.
    let mut boundary_loops: Vec<Vec<boundary::P2>> = Vec::new();
    let mut boundary_read: Option<Instant> = None;
    // The roomiest rectangle in it (Settings › Boundary › Centre it): worked
    // out off the frame loop when the boundary changes.
    let mut boundary_roomiest_rx: Option<std::sync::mpsc::Receiver<Option<[f64; 2]>>> = None;
    let mut boundary_setup: Option<boundary::Setup> = None;

    // Panel sizes (metres). Heights are derived from the texture aspect so the
    // cylinder hit-test matches what's rendered. Tune these for feel.
    const MAIN_W: f32 = 1.30;
    const RAIL_W: f32 = 0.105; // thinner rail (height preserved via px aspect)
    const BOTTOM_W: f32 = 1.30; // full main width
    const MAIN_H: f32 = MAIN_W * 1250.0 / 2000.0;
    const RAIL_H: f32 = RAIL_W * 1140.0 / 162.0;
    const BOTTOM_H: f32 = BOTTOM_W * 151.0 / 1640.0; // slimmer bar (width preserved)
    const PANEL_FWD: f32 = 0.06; // float rail/bottom this far in front of main
    const GAP: f32 = 0.05;
    // The rail yaw / bottom drop / flat-fallback offsets are derived per-frame
    // from the live comfort knobs (distance · size · curve), down in the loop.

    // The layout anchor (flat centre, faces the viewer). The three panels are
    // cylinder segments sharing one axis (curved together), positioned from the
    // anchor — so grabbing/recentring moves the whole set.
    let mut anchor = posef([0.0, 0.0, -CURVE_RADIUS]);
    let mut main_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        (2000, 1250), (MAIN_W, MAIN_H), anchor,
    )?;
    let mut rail_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        (162, 1140), (RAIL_W, RAIL_H), anchor,
    )?;
    let mut bottom_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        (1640, 151), (BOTTOM_W, BOTTOM_H), anchor,
    )?;
    // The notification card (toasts: desktop/XSO notifications, alarms, feedback)
    // — shows independently of the dashboard, even over a running game.
    let mut toast_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        (960, 280), (0.56, 0.56 * 280.0 / 960.0), anchor,
    )?;
    // egui applies the pixel scale on its first pass (laid out on a default
    // 10000-point screen) and ships the font atlas with it: render one empty
    // frame now, so the first card's first frame isn't off-panel or textless.
    render_panel(&mut toast_panel, &device, render_pass, cmd, cmd_pool, queue, fence, true, None, (0.0, 0.0), 0.0, |_| {})?;
    // The game-launch popup ("now starting" card). Its own layer, so it persists
    // after the dashboard auto-closes on launch (SteamVR-style); shows hero art.
    const LAUNCH_W: f32 = 0.58;
    let mut launch_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        (840, 480), (LAUNCH_W, LAUNCH_W * 480.0 / 840.0), anchor,
    )?;
    let mut laser = make_laser(&session, format)?;
    // Wrist watch on the left controller (WayVR's offsets from the aim/tip pose).
    // ~WayVR's size (their watch is 0.115 m wide).
    const WATCH_W: f32 = 0.105;
    const WATCH_PX: (u32, u32) = (600, 404);
    let mut watch_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        WATCH_PX, (WATCH_W, WATCH_W * WATCH_PX.1 as f32 / WATCH_PX.0 as f32), anchor,
    )?;
    // The minimal watch: a clock-only pill that replaces the watch when asked,
    // tucked this much further toward the wrist (past the watch's left edge).
    const MINI_W: f32 = 0.058;
    const MINI_PX: (u32, u32) = (420, 160);
    const MINI_SHIFT: f32 = 0.03;
    /// A tap on the mini watch shows the full watch for this long (kept open
    /// while the hand stays on it).
    const WATCH_PEEK_SECS: f32 = 3.0;
    let mut mini_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        MINI_PX, (MINI_W, MINI_W * MINI_PX.1 as f32 / MINI_PX.0 as f32), anchor,
    )?;
    render_panel(&mut mini_panel, &device, render_pass, cmd, cmd_pool, queue, fence, true, None, (0.0, 0.0), 0.0, |_| {})?;
    let mut watch_peek: Option<Instant> = None;
    let mut mini_select_prev = false;
    // Default wrist spot = the user's tuned position (relative to the left aim pose).
    let watch_default = xr::Posef {
        position: xr::Vector3f { x: -0.041_881_38, y: -0.054_545_76, z: 0.110_306_92 },
        orientation: xr::Quaternionf { x: -0.703_661_44, y: -0.053_388_834, z: 0.691_710_65, w: -0.153_453_71 },
    };
    // (right-hand grab offset, last gripped pose) while the watch is being repositioned.
    let mut watch_grab: Option<(xr::Posef, xr::Posef)> = None;
    let mut watch_scale: f32;
    // Resize gesture (grip + trigger + push/pull): (hand→head distance, scale) at start.
    let mut watch_resize_ref: Option<(f32, f32)> = None;
    // A second laser for the other hand while it types.
    let mut laser2 = make_laser(&session, format)?;
    // Screenshots (monado-frame, folded in): watcher, wrist queue, photo windows, gallery.
    let mut ov_cfg = monadeck_core::overlay_config::OverlayConfig::load();
    if !ov_cfg.photos_settings_imported {
        // One-time import of monado-frame's settings.
        let mf = format!("{}/.config/monado-frame/config.json", std::env::var("HOME").unwrap_or_default());
        if let Ok(txt) = std::fs::read_to_string(&mf) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                ov_cfg.qr_detect = v["qr_detect"].as_bool().unwrap_or(ov_cfg.qr_detect);
                ov_cfg.qr_autodelete = v["qr_autodelete"].as_bool().unwrap_or(ov_cfg.qr_autodelete);
                ov_cfg.skip_wrist_photo = v["skip_wrist_photo"].as_bool().unwrap_or(ov_cfg.skip_wrist_photo);
                ov_cfg.skip_wrist_qr = v["skip_wrist_qr"].as_bool().unwrap_or(ov_cfg.skip_wrist_qr);
                ov_cfg.cleanup_days = v["cleanup_days"].as_i64().unwrap_or(ov_cfg.cleanup_days as i64) as i32;
                ov_cfg.crop_margin = v["crop_margin"].as_i64().unwrap_or(ov_cfg.crop_margin as i64) as i32;
                log::info!("photos: imported monado-frame settings from {mf}");
            }
        }
        ov_cfg.photos_settings_imported = true;
        ov_cfg.save();
    }
    let photo_cfg_of = |c: &monadeck_core::overlay_config::OverlayConfig| photos::PhotoCfg {
        qr_detect: c.qr_detect,
        qr_autodelete: c.qr_autodelete,
        skip_wrist_photo: c.skip_wrist_photo,
        skip_wrist_qr: c.skip_wrist_qr,
        cleanup_days: c.cleanup_days,
        crop_margin: c.crop_margin,
    };
    let mut photo_cfg = photo_cfg_of(&ov_cfg);
    let mut photos = photos::Photos::new(&session, &device, allocator.clone(), render_pass, format, srgb, &photo_cfg)?;
    let mut gestures = shots::gestures::load();
    let mut gestures_prev = gestures.clone();
    // Desktop + XSOverlay notifications → toasts (queued, one card at a time).
    let notifications = notifications::Notifications::start(ov_cfg.notifications_enabled, ov_cfg.notifications_xso);
    let mut toasts = toast::Toasts::new();
    let mut notif_history: std::collections::VecDeque<(String, String, Instant)> = std::collections::VecDeque::new();
    let media = media::Media::start();
    // Text-field focus (AT-SPI) for the keyboard pop-up; only started when wanted.
    let mut a11y: Option<a11y::A11y> = if ov_cfg.keyboard_auto { Some(a11y::A11y::start()) } else { None };
    let mut text_focus_last: Option<Instant> = None;
    // A second laser-coloured swapchain for the docking marker (filled once).
    let mut marker = make_laser(&session, format)?;
    // The dim behind the open dashboard: one black texture over the whole view.
    let mut dim_solid = make_laser(&session, format)?;
    let mut dim_filled = -1.0_f32;
    let mut dim_alpha = 0.0_f32;
    let mut dim_tick = Instant::now();

    // --- Actions ------------------------------------------------------------
    let action_set = xr_instance.create_action_set("monadeck", "monadeck overlay controls", 0)?;
    let left_path = xr_instance.string_to_path("/user/hand/left")?;
    let right_path = xr_instance.string_to_path("/user/hand/right")?;
    let aim_action = action_set.create_action::<xr::Posef>("aim", "Aim pose", &[left_path, right_path])?;
    let select_action = action_set.create_action::<f32>("select", "Select", &[left_path, right_path])?;
    let grab_action = action_set.create_action::<f32>("grab", "Grab", &[left_path, right_path])?;
    let scroll_action = action_set.create_action::<xr::Vector2f>("scroll", "Scroll", &[left_path, right_path])?;
    let system_action = action_set.create_action::<bool>("recenter", "Recenter panel", &[left_path, right_path])?;
    // Desktop viewer: A = right-click on a mirrored screen.
    let secondary_action = action_set.create_action::<bool>("secondary", "Secondary click", &[left_path, right_path])?;
    // B = a click that never drags (the cursor is frozen while held).
    let precise_action = action_set.create_action::<bool>("precise", "Precise click", &[left_path, right_path])?;
    let haptic_action = action_set.create_action::<xr::Haptic>("haptic", "Haptic tick", &[left_path, right_path])?;
    // Trackpad press: playspace drag (WayVR's binding). Gloves have none → A+B.
    let pad_action = action_set.create_action::<f32>("pad", "Trackpad press", &[left_path, right_path])?;
    // Gaming mode reads the rest of the controller: stick click, trackpad
    // position/touch, and the grip pose (a screen held between the hands).
    let stick_click_action = action_set.create_action::<bool>("stick_click", "Thumbstick click", &[left_path, right_path])?;
    let trackpad_action = action_set.create_action::<xr::Vector2f>("trackpad", "Trackpad position", &[left_path, right_path])?;
    let trackpad_touch_action = action_set.create_action::<bool>("trackpad_touch", "Trackpad touch", &[left_path, right_path])?;
    let grip_pose_action = action_set.create_action::<xr::Posef>("grip_pose", "Grip pose", &[left_path, right_path])?;
    // Settings › Controller test reads the rest: the touch sensors, the
    // trigger's click, and how far the grip is closed (Index: beside its force).
    let trigger_touch_action = action_set.create_action::<bool>("trigger_touch", "Trigger touch", &[left_path, right_path])?;
    let trigger_click_action = action_set.create_action::<bool>("trigger_click", "Trigger click", &[left_path, right_path])?;
    let squeeze_value_action = action_set.create_action::<f32>("squeeze_value", "Grip closed", &[left_path, right_path])?;
    let stick_touch_action = action_set.create_action::<bool>("stick_touch", "Thumbstick touch", &[left_path, right_path])?;
    let a_touch_action = action_set.create_action::<bool>("a_touch", "A touch", &[left_path, right_path])?;
    let b_touch_action = action_set.create_action::<bool>("b_touch", "B touch", &[left_path, right_path])?;
    let system_touch_action = action_set.create_action::<bool>("system_touch", "System touch", &[left_path, right_path])?;
    let thumbrest_action = action_set.create_action::<bool>("thumbrest", "Thumbrest touch", &[left_path, right_path])?;
    let index_profile = xr_instance.string_to_path("/interaction_profiles/valve/index_controller")?;
    let index_bindings = [
        xr::Binding::new(&aim_action, xr_instance.string_to_path("/user/hand/left/input/aim/pose")?),
        xr::Binding::new(&aim_action, xr_instance.string_to_path("/user/hand/right/input/aim/pose")?),
        xr::Binding::new(&select_action, xr_instance.string_to_path("/user/hand/left/input/trigger/value")?),
        xr::Binding::new(&select_action, xr_instance.string_to_path("/user/hand/right/input/trigger/value")?),
        xr::Binding::new(&grab_action, xr_instance.string_to_path("/user/hand/left/input/squeeze/force")?),
        xr::Binding::new(&grab_action, xr_instance.string_to_path("/user/hand/right/input/squeeze/force")?),
        xr::Binding::new(&scroll_action, xr_instance.string_to_path("/user/hand/left/input/thumbstick")?),
        xr::Binding::new(&scroll_action, xr_instance.string_to_path("/user/hand/right/input/thumbstick")?),
        // The system buttons: the left one opens the dashboard by default,
        // either can in Monadeck's own bindings.
        xr::Binding::new(&system_action, xr_instance.string_to_path("/user/hand/left/input/system/click")?),
        xr::Binding::new(&system_action, xr_instance.string_to_path("/user/hand/right/input/system/click")?),
        xr::Binding::new(&secondary_action, xr_instance.string_to_path("/user/hand/left/input/a/click")?),
        xr::Binding::new(&secondary_action, xr_instance.string_to_path("/user/hand/right/input/a/click")?),
        xr::Binding::new(&precise_action, xr_instance.string_to_path("/user/hand/left/input/b/click")?),
        xr::Binding::new(&precise_action, xr_instance.string_to_path("/user/hand/right/input/b/click")?),
        xr::Binding::new(&haptic_action, xr_instance.string_to_path("/user/hand/left/output/haptic")?),
        xr::Binding::new(&haptic_action, xr_instance.string_to_path("/user/hand/right/output/haptic")?),
        xr::Binding::new(&pad_action, xr_instance.string_to_path("/user/hand/left/input/trackpad/force")?),
        xr::Binding::new(&pad_action, xr_instance.string_to_path("/user/hand/right/input/trackpad/force")?),
        xr::Binding::new(&stick_click_action, xr_instance.string_to_path("/user/hand/left/input/thumbstick/click")?),
        xr::Binding::new(&stick_click_action, xr_instance.string_to_path("/user/hand/right/input/thumbstick/click")?),
        xr::Binding::new(&trackpad_action, xr_instance.string_to_path("/user/hand/left/input/trackpad")?),
        xr::Binding::new(&trackpad_action, xr_instance.string_to_path("/user/hand/right/input/trackpad")?),
        xr::Binding::new(&trackpad_touch_action, xr_instance.string_to_path("/user/hand/left/input/trackpad/touch")?),
        xr::Binding::new(&trackpad_touch_action, xr_instance.string_to_path("/user/hand/right/input/trackpad/touch")?),
        xr::Binding::new(&grip_pose_action, xr_instance.string_to_path("/user/hand/left/input/grip/pose")?),
        xr::Binding::new(&grip_pose_action, xr_instance.string_to_path("/user/hand/right/input/grip/pose")?),
    ];
    let index_test = (|| -> xr::Result<Vec<xr::Binding>> {
        let p = |s: &str| xr_instance.string_to_path(s);
        let mut v = Vec::new();
        for hand in ["left", "right"] {
            v.extend([
                xr::Binding::new(&trigger_touch_action, p(&format!("/user/hand/{hand}/input/trigger/touch"))?),
                xr::Binding::new(&trigger_click_action, p(&format!("/user/hand/{hand}/input/trigger/click"))?),
                xr::Binding::new(&squeeze_value_action, p(&format!("/user/hand/{hand}/input/squeeze/value"))?),
                xr::Binding::new(&stick_touch_action, p(&format!("/user/hand/{hand}/input/thumbstick/touch"))?),
                xr::Binding::new(&a_touch_action, p(&format!("/user/hand/{hand}/input/a/touch"))?),
                xr::Binding::new(&b_touch_action, p(&format!("/user/hand/{hand}/input/b/touch"))?),
                xr::Binding::new(&system_touch_action, p(&format!("/user/hand/{hand}/input/system/touch"))?),
            ]);
        }
        Ok(v)
    })()?;
    suggest_bindings(&xr_instance, index_profile, &index_bindings, &index_test, "Index")?;
    // Quest controllers (WiVRn). Through the Index bindings they had no squeeze
    // force (grab never fired) and no trackpad; Monado picks this profile for
    // them, as it's their device's own, and keeps Index for Index controllers.
    // No trackpad here: the playspace drag falls back to A + B (see below).
    let touch_profile = xr_instance.string_to_path("/interaction_profiles/oculus/touch_controller")?;
    let touch_bindings = (|| -> xr::Result<Vec<xr::Binding>> {
        let p = |s: &str| xr_instance.string_to_path(s);
        Ok(vec![
            xr::Binding::new(&aim_action, p("/user/hand/left/input/aim/pose")?),
            xr::Binding::new(&aim_action, p("/user/hand/right/input/aim/pose")?),
            xr::Binding::new(&select_action, p("/user/hand/left/input/trigger/value")?),
            xr::Binding::new(&select_action, p("/user/hand/right/input/trigger/value")?),
            xr::Binding::new(&grab_action, p("/user/hand/left/input/squeeze/value")?),
            xr::Binding::new(&grab_action, p("/user/hand/right/input/squeeze/value")?),
            xr::Binding::new(&scroll_action, p("/user/hand/left/input/thumbstick")?),
            xr::Binding::new(&scroll_action, p("/user/hand/right/input/thumbstick")?),
            // The left menu button, as WiVRn maps Index's left system click.
            xr::Binding::new(&system_action, p("/user/hand/left/input/menu/click")?),
            // Index A / B = Touch X / Y on the left, A / B on the right.
            xr::Binding::new(&secondary_action, p("/user/hand/left/input/x/click")?),
            xr::Binding::new(&secondary_action, p("/user/hand/right/input/a/click")?),
            xr::Binding::new(&precise_action, p("/user/hand/left/input/y/click")?),
            xr::Binding::new(&precise_action, p("/user/hand/right/input/b/click")?),
            xr::Binding::new(&haptic_action, p("/user/hand/left/output/haptic")?),
            xr::Binding::new(&haptic_action, p("/user/hand/right/output/haptic")?),
            xr::Binding::new(&stick_click_action, p("/user/hand/left/input/thumbstick/click")?),
            xr::Binding::new(&stick_click_action, p("/user/hand/right/input/thumbstick/click")?),
            xr::Binding::new(&grip_pose_action, p("/user/hand/left/input/grip/pose")?),
            xr::Binding::new(&grip_pose_action, p("/user/hand/right/input/grip/pose")?),
        ])
    })();
    let touch_test = (|| -> xr::Result<Vec<xr::Binding>> {
        let p = |s: &str| xr_instance.string_to_path(s);
        let mut v = Vec::new();
        for hand in ["left", "right"] {
            v.extend([
                xr::Binding::new(&trigger_touch_action, p(&format!("/user/hand/{hand}/input/trigger/touch"))?),
                xr::Binding::new(&squeeze_value_action, p(&format!("/user/hand/{hand}/input/squeeze/value"))?),
                xr::Binding::new(&stick_touch_action, p(&format!("/user/hand/{hand}/input/thumbstick/touch"))?),
                xr::Binding::new(&thumbrest_action, p(&format!("/user/hand/{hand}/input/thumbrest/touch"))?),
            ]);
        }
        // X / Y on the left, A / B on the right, as the face-button actions.
        v.extend([
            xr::Binding::new(&a_touch_action, p("/user/hand/left/input/x/touch")?),
            xr::Binding::new(&b_touch_action, p("/user/hand/left/input/y/touch")?),
            xr::Binding::new(&a_touch_action, p("/user/hand/right/input/a/touch")?),
            xr::Binding::new(&b_touch_action, p("/user/hand/right/input/b/touch")?),
        ]);
        Ok(v)
    })()
    .unwrap_or_default();
    if let Err(e) = touch_bindings.and_then(|b| suggest_bindings(&xr_instance, touch_profile, &b, &touch_test, "Touch")) {
        log::warn!("input: Touch controller bindings refused ({e}); Quest controllers go through the Index ones");
    }
    session.attach_action_sets(&[&action_set])?;
    let aim_left = aim_action.create_space(&session, left_path, xr::Posef::IDENTITY)?;
    let aim_right = aim_action.create_space(&session, right_path, xr::Posef::IDENTITY)?;
    let grip_left = grip_pose_action.create_space(&session, left_path, xr::Posef::IDENTITY)?;
    let grip_right = grip_pose_action.create_space(&session, right_path, xr::Posef::IDENTITY)?;

    // --- Game scan (background, metadata only) + lazy art decoder pool ------
    let scan_rx = games::spawn_scan();
    let art = games::ArtLoader::new();
    // libmonado link: running-game detection, recenter, input arbitration.
    let monado = monado::MonadoLink::new();
    // Desktop viewer (WayVR-style screen mirror): GPU caps + portal token.
    let desktop_caps = desktop::dmabuf::Caps::query(&vk_instance, physical_device, dmabuf_ok, format);
    let desktop_importer = desktop_caps
        .dmabuf
        .then(|| desktop::dmabuf::Importer::new(&vk_instance, &device, queue_family_index, format));
    let mut saved_shares = desktop::SavedShares {
        tokens: ov_cfg.saved_screencast_tokens(),
        screens: ov_cfg.screencast_screens.clone(),
    };
    let mut desktop = desktop::DesktopViewer::new(
        desktop_caps,
        desktop_importer,
        saved_shares.clone(),
        ov_cfg.screen_order.clone(),
    );
    // The VR keyboard's own panel (egui) — drawn on demand, docks under screens.
    let kb_px = desktop::keyboard::panel_px();
    let mut kb_panel = make_panel(
        &session, &device, allocator.clone(), render_pass, format, srgb,
        kb_px, desktop::keyboard::size_m(), anchor,
    )?;
    // Screen-swap islands: one small panel per approved screen, made on demand.
    let mut island_panels: Vec<Option<gfx::PanelGfx>> = Vec::new();
    let mk_island = || {
        make_panel(
            &session, &device, allocator.clone(), render_pass, format, srgb,
            desktop::island::PANEL_PX, desktop::island::size_m(), xr::Posef::IDENTITY,
        )
    };
    desktop.set_width(ov_cfg.screen_width_m);
    desktop.caps.curved = curved;
    desktop.caps.color_scale = color_scale;
    desktop.gaze_pause = ov_cfg.gaze_pause;
    desktop.set_capture_limits(ov_cfg.capture_max_fps, ov_cfg.capture_max_height);
    // Each wrist, with controllers and with gloves, remembers its own spot (a
    // glove's aim pose sits nowhere near a controller's). Untuned spots fall
    // back: gloves → that wrist's controller spot; right wrist → the left one
    // mirrored. So nothing moves until a combination is tuned.
    let mut watch_offsets = {
        let left = ov_cfg.watch_offset.map(arr_to_pose).unwrap_or(watch_default);
        let left_gloves = ov_cfg.watch_offset_gloves.map(arr_to_pose).unwrap_or(left);
        let right = ov_cfg.watch_offset_right.map(arr_to_pose).unwrap_or_else(|| mathx::pose_mirror_x(&left));
        let right_gloves = ov_cfg.watch_offset_right_gloves.map(arr_to_pose).unwrap_or_else(|| mathx::pose_mirror_x(&left_gloves));
        WatchOffsets { spots: [[left, left_gloves], [right, right_gloves]] }
    };
    watch_scale = ov_cfg.watch_scale.clamp(0.5, 2.0);
    // Watch time zones (bad names are skipped with a warning).
    let mut watch_zones = parse_zones(&ov_cfg.watch_timezones);
    desktop.keyboard.scale = ov_cfg.keyboard_scale.clamp(0.5, 2.0);
    log::info!("desktop: curved={curved} opacity={color_scale}");
    let mut sky = if equirect {
        Some(sky::Sky::load(sky::resolve_path(ov_cfg.skybox_path.clone())))
    } else {
        log::warn!("runtime lacks XR_KHR_composition_layer_equirect2; no 360° background");
        None
    };
    // Named screen arrangements; the last used one is re-applied when the
    // screens come up (if enabled) so nothing has to be re-placed by hand.
    let mut layouts = monadeck_core::desktop_layouts::load();
    // Saved approvals come back silently from the first frame (`poll`), so the
    // bar fills in without a click (and layouts can restore).
    desktop.scroll_speed = ov_cfg.scroll_speed.clamp(0.25, 4.0);
    desktop.drag_threshold_px = ov_cfg.drag_threshold_px.clamp(0.0, 60.0) as f64;
    if ov_cfg.restore_layout {
        if let Some(l) = layouts.last_used.clone().and_then(|n| layouts.find(&n).cloned()) {
            log::info!("desktop: will restore layout '{}'", l.name);
            if ov_cfg.restore_layout_hidden {
                desktop.apply_hidden(&l);
            } else {
                desktop.apply(&l);
            }
        }
    }
    let mut audio = audio::Audio::new(ov_cfg.audio_enabled, ov_cfg.audio_volume);
    // The settings as last applied/saved; `None` until the first frame takes a
    // snapshot (see "Settings changed" in the loop).
    let mut settings_prev: Option<monadeck_core::overlay_config::OverlayConfig> = None;
    let mut favorites: HashSet<String> = monadeck_core::favorites::load();
    // Games the user flagged to launch through UEVR ("VR Mod").
    let mut uevr_games: HashSet<String> = monadeck_core::uevr::load_enabled();
    // Re-place the dashboard in front of you when the distance knob changes.
    let mut panel_dist_prev = ov_cfg.panel_dist;
    // Playspace offset: apply the persisted GLOBAL offset now so it lands as soon
    // as the service connects. `applied_ps_prev` then tracks the *effective* offset
    // in the loop — per-game overrides (below) take over while a game is running.
    let mut applied_ps_prev =
        (ov_cfg.playspace_x, ov_cfg.playspace_y, ov_cfg.playspace_z, ov_cfg.playspace_yaw);
    if applied_ps_prev != (0.0, 0.0, 0.0, 0.0) {
        monado.set_origin(
            ov_cfg.playspace_x,
            ov_cfg.playspace_y,
            ov_cfg.playspace_z,
            ov_cfg.playspace_yaw.to_radians(),
        );
    }
    // Per-game playspace overrides (keyed by cover id) + which game is running.
    let mut ps_overrides: HashMap<String, [f32; 4]> = monadeck_core::playspace_overrides::load();
    let mut running_cover_prev: Option<String> = None;
    // Tracked playtime: total seconds per game key + the in-progress session.
    let mut playtime: HashMap<String, u64> = monadeck_core::playtime::load();
    let mut session_start: Option<Instant> = None;
    let mut session_key: Option<String> = None;
    // User collections (named groups of games).
    let mut collections = monadeck_core::collections::load();

    let mut st = ui::LibState::new();
    // Games with controller bindings: a Steam walk, off the render thread.
    st.binds.scan();
    st.audio_enabled = ov_cfg.audio_enabled;
    st.audio_volume = ov_cfg.audio_volume;
    st.summon_tilt = ov_cfg.summon_tilt;
    st.panel_level = ov_cfg.panel_level;
    st.panel_dist = ov_cfg.panel_dist;
    st.panel_scale = ov_cfg.panel_scale;
    st.panel_curve = ov_cfg.panel_curve;
    st.playspace_x = ov_cfg.playspace_x;
    st.playspace_y = ov_cfg.playspace_y;
    st.playspace_z = ov_cfg.playspace_z;
    st.playspace_yaw = ov_cfg.playspace_yaw;
    st.uevr_delay = ov_cfg.uevr_delay;
    st.freeze_delay_secs = ov_cfg.freeze_delay_secs;
    st.screen_width_m = ov_cfg.screen_width_m;
    st.screen_curve = ov_cfg.screen_curve.clamp(0.0, 1.0);
    st.screen_opacity = ov_cfg.screen_opacity.clamp(0.2, 1.0);
    st.screen_spawn_dist = ov_cfg.screen_spawn_dist.clamp(0.6, 3.0);
    st.screen_brightness = ov_cfg.screen_brightness.clamp(0.2, 1.0);
    st.screen_warmth = ov_cfg.screen_warmth.clamp(0.0, 1.0);
    st.desktop_color_scale = color_scale;
    st.hold_pose_pref = ov_cfg.hold_pose_when_off;
    // Kept by the link and applied whenever Monado comes up.
    monado.set_hold_pose(st.hold_pose_pref);
    st.estimation_pref = ov_cfg.estimate_hidden_trackers;
    monado.set_estimation(st.estimation_pref);
    st.level_room_pref = ov_cfg.level_room;
    monado.set_leveling(st.level_room_pref);
    desktop.set_defaults(st.screen_curve, st.screen_opacity);
    desktop.spawn_dist = st.screen_spawn_dist;
    desktop.tint = desktop::screen_tint(st.screen_brightness, st.screen_warmth);
    st.restore_layout = ov_cfg.restore_layout;
    st.restore_layout_hidden = ov_cfg.restore_layout_hidden;
    st.scroll_speed = ov_cfg.scroll_speed.clamp(0.25, 4.0);
    st.drag_threshold_px = ov_cfg.drag_threshold_px.clamp(0.0, 60.0);
    st.gaze_pause = ov_cfg.gaze_pause;
    st.recenter_on_toggle = ov_cfg.recenter_on_toggle;
    st.screen_restore_tilt = ov_cfg.screen_restore_tilt;
    desktop.restore_tilt = ov_cfg.screen_restore_tilt;
    st.screen_level = ov_cfg.screen_level;
    desktop.level = ov_cfg.screen_level;
    st.capture_max_fps = ov_cfg.capture_max_fps;
    st.capture_max_height = ov_cfg.capture_max_height;
    st.skybox_enabled = ov_cfg.skybox_enabled;
    st.dim_game = ov_cfg.dim_game;
    st.dim_strength = ov_cfg.dim_strength.clamp(0.1, 0.9);
    st.models_controllers = ov_cfg.models_controllers;
    st.models_trackers = ov_cfg.models_trackers;
    st.models_hands = ov_cfg.models_hands;
    st.models_base_stations = ov_cfg.models_base_stations;
    st.models_grid = ov_cfg.models_grid;
    st.boundary_walls = ov_cfg.boundary_walls;
    st.boundary_trackers = ov_cfg.boundary_trackers;
    st.boundary_floor = ov_cfg.boundary_floor;
    st.boundary_reach = ov_cfg.boundary_reach.clamp(0.2, 1.0);
    st.boundary_glow_head = ov_cfg.boundary_glow_head.clamp(boundary::GLOW_MIN, boundary::GLOW_MAX);
    st.boundary_glow_hands = ov_cfg.boundary_glow_hands.clamp(boundary::GLOW_MIN, boundary::GLOW_MAX);
    st.models_available = !scene::models::steamvr_roots().is_empty();
    // Base stations come from SteamVR's calibration, which only places them in
    // the frame devices are tracked in with SteamVR's own Lighthouse driver.
    let deck_cfg = monadeck_core::config::MonadeckConfig::load();
    st.models_stations_possible = deck_cfg.steamvr_lighthouse();
    // WiVRn's headsets keep their own guardian. With SteamVR's Lighthouse
    // driver the boundary is SteamVR's (its chaperone file), else Monadeck's.
    st.boundary_possible = deck_cfg.backend != monadeck_core::config::Backend::Wivrn;
    st.skybox_source = sky.as_ref().map(|s| s.source.clone()).unwrap_or_else(|| "unsupported by runtime".into());
    st.skybox_custom_hint = sky::custom_path_hint();
    st.watch_zone_ids = ov_cfg.watch_timezones.clone();
    st.gesture_enabled = gestures.enabled;
    st.gesture_hold_ms = gestures.hold_ms as f32;
    st.gesture_feedback = gestures.frame_feedback;
    st.photo_qr_detect = ov_cfg.qr_detect;
    st.photo_qr_autodelete = ov_cfg.qr_autodelete;
    st.photo_skip_wrist = ov_cfg.skip_wrist_photo;
    st.photo_skip_wrist_qr = ov_cfg.skip_wrist_qr;
    st.photo_cleanup_days = ov_cfg.cleanup_days as f32;
    st.photo_crop_margin = ov_cfg.crop_margin as f32;
    st.photo_translate_ok = photos.translate_ok;
    st.photo_share_ok = photos.share_ok;
    st.photo_dir = photos.dir.clone();
    st.notif_enabled = ov_cfg.notifications_enabled;
    st.notif_xso = ov_cfg.notifications_xso;
    st.notif_sound = ov_cfg.notifications_sound;
    st.notif_volume = ov_cfg.notifications_volume;
    st.watch_buttons = ov_cfg.watch_buttons.clone();
    st.keyboard_auto = ov_cfg.keyboard_auto;
    desktop.keyboard_auto = ov_cfg.keyboard_auto;
    // The drag's Hands / Button settings became Monadeck's own bindings (1.8):
    // carry a non-default choice over once, then drop it.
    {
        use monadeck_core::bindings::own;
        let (hands, button) = (ov_cfg.ps_drag_hands.clone(), ov_cfg.ps_drag_button.clone());
        if button != "auto" || matches!(hands.as_str(), "left" | "right") {
            if own::migrate_legacy(&hands, &button) {
                log::info!("bindings: playspace drag settings (hands {hands}, button {button}) moved into Monadeck's bindings");
            }
            ov_cfg.ps_drag_button = "auto".into();
            if hands != "off" {
                ov_cfg.ps_drag_hands = "both".into();
            }
            ov_cfg.save();
        }
        // B as a middle click on a screen (Desktop › Mouse before 1.8) is a
        // binding now; B does nothing there by default.
        if ov_cfg.mouse_b_middle {
            if own::migrate_b_middle() {
                log::info!("bindings: B's middle click on screens moved into Monadeck's bindings");
            }
            ov_cfg.mouse_b_middle = false;
            ov_cfg.save();
        }
    }
    st.ps_drag_hands = ov_cfg.ps_drag_hands.clone();
    st.ps_drag_button = ov_cfg.ps_drag_button.clone();
    st.ps_drag_vertical = ov_cfg.ps_drag_vertical;
    st.ps_drag_follow = ov_cfg.ps_drag_follow;
    st.watch_buttons.resize(4, "keyboard".into());
    st.notif_dbus_ok = notifications.dbus_ok;
    st.notif_udp_ok = notifications.udp_ok;
    let mut nav_prev = st.nav;
    st.watch_enabled = ov_cfg.watch_enabled;
    st.watch_24h = ov_cfg.watch_24h;
    st.watch_locked = ov_cfg.watch_locked;
    st.watch_mini = ov_cfg.watch_mini;
    st.watch_right_hand = ov_cfg.watch_right_hand;
    st.keyboard_haptics = ov_cfg.keyboard_haptics;
    st.osc_enabled = ov_cfg.osc_enabled;
    st.osc_port = ov_cfg.osc_port as f32;
    // Gaming mode: off at start; the pad only exists while it's on.
    let mut game = gamemode::GameMode::new(desktop::DockMode::parse(&ov_cfg.game_dock), ov_cfg.game_rumble, ov_cfg.game_profile.as_deref());
    desktop.handheld_width = ov_cfg.game_handheld_width.clamp(0.3, 1.2);
    st.game_rumble = ov_cfg.game_rumble;
    st.game_hide_pad = ov_cfg.game_hide_pad_from_vr;
    st.game_protonfixes_ok = monadeck_core::vr_games::protonfixes_available();
    let mut hide_pad_prev = st.game_hide_pad;
    st.game_handheld_width = desktop.handheld_width;
    st.game_dock = game.dock;
    st.game_profile = game.profile_name().to_string();
    st.game_profiles = game.profile_names();
    let mut handheld_width_prev = st.game_handheld_width;
    // Profiles edited on the desktop (or by hand) load themselves: poll the
    // folder's newest mtime every couple of seconds.
    let mut profiles_check_at = Instant::now();
    let mut profiles_mtime = monadeck_core::gamepad_profiles::dir_mtime();
    let mut rumble_pulse_at: Option<Instant> = None;
    let mut dock_tick_prev = Instant::now();
    // OSC control (VRChat avatar parameters and friends). Restarted a second
    // after its settings stop changing (the port stepper clicks through values).
    let mut osc: Option<osc::Osc> = st.osc_enabled.then(|| osc::Osc::start(st.osc_port as u16));
    st.osc_ok = osc.as_ref().is_some_and(|o| o.ok);
    let mut osc_dirty_since: Option<Instant> = None;
    st.keyboard_scale = ov_cfg.keyboard_scale;
    st.layout_active = layouts.last_used.clone();
    st.layouts = layouts.layouts.iter().map(|l| (l.name.clone(), l.screens.iter().filter(|s| s.shown).count())).collect();
            st.layout_follow = layouts.layouts.iter().map(|l| l.recenter_on_toggle).collect();
    // Hide the UEVR feature entirely if protontricks-launch isn't installed.
    st.uevr_available = monadeck_core::uevr::protontricks_available();
    // If protontricks is present, make sure the chihuahua injector is too —
    // download it on first run, in the background, so it's ready before the user
    // launches a VR-Mod game. (No-op when it's already present.)
    if st.uevr_available {
        std::thread::spawn(|| match monadeck_core::uevr::ensure_chihuahua() {
            Ok(p) => log::info!("UEVR injector ready: {}", p.display()),
            Err(e) => log::warn!("UEVR injector unavailable (download/locate failed): {e}"),
        });
    }
    st.collections = collections.iter().map(|c| c.name.clone()).collect();

    // --- Loop state ---------------------------------------------------------
    let mut events = xr::EventDataBuffer::new();
    let mut running = false;
    let mut focused = false;
    let mut recenter = true;
    let mut visible = false; // default off — summon with a left system click
    let mut sys_active_prev = false; // system action active-state edge
    let mut last_active_change: Option<Instant> = None; // when is_active last flipped
    let mut blocked_prev = false; // game-input arbitration edge state
    // (hand index, controller->panel offset) while grabbing.
    let mut grab: Option<(usize, xr::Posef)> = None;
    let mut grab_level = mathx::LevelSnap::default();
    let start = Instant::now(); // egui clock (animations)
    let mut summon_at: Option<Instant> = None; // summon fade-in
    // The active launch popup (own layer; persists after the dashboard closes).
    let mut launch_popup: Option<LaunchPopup> = None;
    // Following the last launch: is Steam's process for it up, did it die, was
    // that a Proton prefix upgrade (then: one automatic relaunch).
    let proc_watch = launch::ProcWatch::new();
    let mut launch_track: Option<launch::Tracked> = None;
    // Games seen running as XR clients (on top of what Steam's data says).
    let mut learned_vr: HashSet<String> = monadeck_core::vr_games::load_learned();
    let mut pad_fix_swept = false;
    // A freeze counting down before it applies: (client id, deadline).
    let mut pending_freeze: Option<(u32, Instant)> = None;
    let mut click_prev = false; // haptic click edge
    // Boot greeting: armed at the first head pose, fired once the head actually
    // moves (headset picked up / already worn), so it isn't wasted on a headset
    // sitting on the desk. Gives up quietly after a couple of minutes.
    let mut welcome_armed: Option<(xr::Posef, Instant)> = None;
    let mut welcomed = false;
    // Laser fade over mirrored screens: (screen index, when the ray entered it).
    let mut screen_laser_since: Option<(usize, Instant)> = None;
    // Double-tap B on the LEFT controller toggles all screens (+ keyboard).
    // Playspace drag (WayVR-style): hold the trackpad (A+B on a glove) and move
    // the hand; the world comes along. `drag_ps` is a session-only translation
    // on top of the configured offset; a double press snaps it back to zero.
    let mut drag_ps: [f32; 3] = [0.0; 3];
    let mut space_drag: Option<(usize, [f32; 3])> = None; // (hand, hand pos in STAGE at start)
    let mut pad_prev = [false; 2];
    let mut pad_last: [Option<Instant>; 2] = [None; 2];
    let mut pad_suppressed = [false; 2]; // held after a double press: no drag until release
    // Monadeck's own bindings (the playspace drag), per controller type, run
    // against the raw inputs; reloaded when the editor saves them.
    let mut own_docs: HashMap<&'static str, monadeck_core::bindings::BindingDoc> =
        monadeck_core::bindings::own::CONTROLLERS.iter().map(|c| (c.ty, monadeck_core::bindings::own::load(c.ty))).collect();
    let mut own_eval = monadeck_core::bindings::own::Evaluator::default();
    // Each hand's controller type, from its interaction profile (gloves override).
    let mut profile_ty: [&'static str; 2] = ["knuckles"; 2];
    let mut own_summary_for: Option<(&'static str, &'static str)> = None;
    // Monadeck's own bindings and the gamepad profiles reload as soon as their
    // folders change (a save from the desktop editor, a hand edit): the kernel
    // tells us. Without inotify (its per-user limit used up), look every 2 s.
    let config_watch = match monadeck_core::watch::DirWatch::new(vec![monadeck_core::bindings::own::dir(), monadeck_core::gamepad_profiles::dir()]) {
        Ok(w) => Some(w),
        Err(e) => {
            log::warn!("watch: no change notifications ({e}), checking the config folders every 2 s instead");
            None
        }
    };
    let mut own_mtime = monadeck_core::bindings::own::dir_mtime();
    let mut snap_prev = [false; 2];
    // What Monadeck's own bindings drove last frame (edges: the dashboard, screens).
    let mut dash_prev = false;
    let mut screens_prev = false;
    let mut own_act: monadeck_core::bindings::own::Active;
    // The system buttons as last read (with the settle guard below).
    let mut sys_raw = [false; 2];
    // Per hand: a system press that began while that hand's trigger was held
    // is the runtime's screenshot chord (hold the trigger, click the system
    // button), not a Monadeck input. Latched for the whole press, so letting
    // go of the trigger first can't turn its tail into a dashboard toggle.
    let mut sys_chord = [false; 2];
    let mut sys_raw_prev = [false; 2];
    let mut hover_prev: Option<usize> = None; // haptic hover edge
    let mut kb_hover_prev: [Option<usize>; 2] = [None, None]; // key under each hand (typing haptics)
    // Re-scan to refresh last-played ordering when a game starts/stops.
    let mut running_prev: (Option<String>, Option<String>) = (None, None);
    let mut refresh_rx: Option<std::sync::mpsc::Receiver<Vec<monadeck_core::steam::LibraryGame>>> = None;
    let mut manual_refresh = false; // a user-requested "Refresh library" is pending
    // Notifications + timer (run even while the dashboard is hidden).
    let mut timer_end: Option<Instant> = None;
    let mut timer_paused: Option<u32> = None;
    let mut battery_low_warned = false;
    // Lazy-art LRU: per-slot last-used frame, to evict the coldest past a cap.
    let mut frame: u64 = 0;
    let mut last_used: HashMap<(usize, games::ArtKind), u64> = HashMap::new();

    log::info!("monadeck-overlay ready. Point to interact, grip to move, trigger to select.");

    loop {
        while let Some(event) = xr_instance.poll_event(&mut events)? {
            use xr::Event::*;
            match event {
                SessionStateChanged(e) => {
                    log::info!("session state -> {:?}", e.state());
                    focused = e.state() == xr::SessionState::FOCUSED;
                    match e.state() {
                        xr::SessionState::READY => {
                            session.begin(xr::ViewConfigurationType::PRIMARY_STEREO)?;
                            running = true;
                        }
                        xr::SessionState::STOPPING => {
                            session.end()?;
                            running = false;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => return Ok(()),
                        _ => {}
                    }
                }
                InstanceLossPending(_) => return Ok(()),
                InteractionProfileChanged(_) => {
                    for (hi, path) in [left_path, right_path].into_iter().enumerate() {
                        let profile = session.current_interaction_profile(path).unwrap_or(xr::Path::NULL);
                        // The binding editor opens games on the controller in hand, and
                        // Monadeck's own bindings follow each hand's.
                        if profile == index_profile {
                            st.binds.holding = Some("knuckles");
                            profile_ty[hi] = "knuckles";
                        } else if profile == touch_profile {
                            st.binds.holding = Some("oculus_touch");
                            profile_ty[hi] = "oculus_touch";
                        }
                        let name = if profile == xr::Path::NULL { "none".into() } else { xr_instance.path_to_string(profile).unwrap_or_default() };
                        log::info!("input: hand {hi} uses {name}");
                    }
                }
                _ => {}
            }
        }
        if !running {
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }

        let frame_state = frame_waiter.wait()?;
        frame_stream.begin()?;
        if !frame_state.should_render {
            frame_stream.end(frame_state.predicted_display_time, blend_mode, &[])?;
            continue;
        }
        let time = frame_state.predicted_display_time;
        let hmd = locate_pose(&view_space, &space, time);

        // Drain the finished scan (metadata only; art loads lazily).
        if let Ok(rows) = scan_rx.try_recv() {
            st.games = games::to_games(rows);
                    pad_fix_swept = false;
            apply_user_meta(&mut st.games, &favorites, &uevr_games, &playtime, &collections);
            st.scanning = false;
            if st.selected.is_none() && !st.games.is_empty() {
                st.selected = Some(0);
            }
        }

        // Manual "Refresh library": apply the re-scan as soon as it lands, even
        // while the dashboard is visible (rebuild resets art to Idle, so covers
        // added at runtime get re-probed). Selection is preserved/clamped.
        if manual_refresh {
            if let Some(rx) = &refresh_rx {
                if let Ok(rows) = rx.try_recv() {
                    st.games = games::to_games(rows);
                    pad_fix_swept = false;
                    apply_user_meta(&mut st.games, &favorites, &uevr_games, &playtime, &collections);
                    if st.selected.map_or(false, |i| i >= st.games.len()) {
                        st.selected = (!st.games.is_empty()).then_some(0);
                    }
                    last_used.clear();
                    refresh_rx = None;
                    manual_refresh = false;
                    st.flash(format!("Library refreshed · {} games", st.games.len()));
                }
            }
        }

        // Games Monadeck has SEEN running in VR ignore gaming mode's pad — also
        // when started from Steam itself. Only those: a guess from Steam's data
        // is good enough to time the launch popup, not to write files for.
        // Cheap (a file check per learned game), once per scan / setting-on.
        if !pad_fix_swept && !st.games.is_empty() {
            pad_fix_swept = true;
            if st.game_hide_pad {
                let mut n = 0;
                for g in st.games.iter_mut() {
                    let Some(id) = g.cover_id.clone() else { continue };
                    let seen = learned_vr.contains(&id);
                    g.vr |= seen;
                    if seen && !g.pad_hidden_by_options && monadeck_core::vr_games::install_pad_fix(&id, &g.name) == monadeck_core::vr_games::PadFix::Installed {
                        n += 1;
                    }
                }
                if n > 0 {
                    log::info!("vr: pad fix installed for {n} VR games");
                }
            }
        }

        // A game started or stopped -> last-played changed -> refresh the order.
        let running = monado.running_app();
        let running_id = monado.running_steam_id();
        if (&running, &running_id) != (&running_prev.0, &running_prev.1) {
            if let Some(app) = &running {
                let launched = running_id.as_ref().map(|id| format!(" (Steam AppId {id})")).unwrap_or_default();
                match running_game(&st.games, Some(app), running_id.as_deref()) {
                    Some(i) => log::info!("xr: '{app}'{launched} is running: {}", st.games[i].name),
                    None => log::info!("xr: '{app}'{launched} is running, no library game matches it"),
                }
            }
            // Close the previous session into the store (ignore <30 s blips).
            if let (Some(s), Some(key)) = (session_start.take(), session_key.take()) {
                let secs = s.elapsed().as_secs();
                if secs >= 30 {
                    *playtime.entry(key).or_insert(0) += secs;
                    monadeck_core::playtime::save(&playtime);
                }
            }
            // An XR client that matches a library game IS a VR game: remember it,
            // and keep gaming mode's pad away from it from its next launch on.
            if let Some(app) = &running {
                if let Some(g) = running_game(&st.games, Some(app), running_id.as_deref()).and_then(|i| st.games.get_mut(i)) {
                    if let Some(id) = g.cover_id.clone() {
                        g.vr = true;
                        if learned_vr.insert(id.clone()) {
                            monadeck_core::vr_games::save_learned(&learned_vr);
                            log::info!("vr: learned that '{}' ({id}) is a VR game", g.name);
                        }
                        if st.game_hide_pad && !g.pad_hidden_by_options && monadeck_core::vr_games::install_pad_fix(&id, &g.name) == monadeck_core::vr_games::PadFix::Installed {
                            toasts.push(
                                toast::Toast::new(toast::Kind::Info, format!("{} · pad hidden from its next launch", g.name), "Gaming mode's gamepad stays out of this VR game once it restarts").secs(5.0),
                            );
                        }
                    }
                }
            }
            // Open a new session for the now-running game (if we can key it).
            if let Some(app) = &running {
                if let Some(key) = running_game(&st.games, Some(app), running_id.as_deref()).and_then(|i| st.games[i].cover_id.clone())
                {
                    session_start = Some(Instant::now());
                    session_key = Some(key);
                }
            }
            running_prev = (running.clone(), running_id.clone());
            if refresh_rx.is_none() {
                refresh_rx = Some(games::spawn_scan());
            }
        }
        // Live "this session" minutes for the splash.
        st.session_minutes = session_start.map(|s| (s.elapsed().as_secs() / 60) as u32);

        // --- Sync actions; the system buttons for Monadeck's own bindings ------
        let mut settled = true;
        if focused {
            session.sync_actions(&[(&action_set).into()])?;
            let sl = system_action.state(&session, left_path)?;
            let sys_active = sl.is_active;
            // Another overlay (e.g. WayVR) blocking/unblocking our input as your
            // cursor enters/leaves its window flips the action's `is_active`, which
            // can fake a system press — so ignore press edges for a moment around
            // any active-state flip (same fix monado-frame uses).
            if sys_active != sys_active_prev {
                sys_active_prev = sys_active;
                last_active_change = Some(Instant::now());
            }
            settled = last_active_change.map_or(true, |t| t.elapsed().as_millis() > 150);
            for (hi, path) in [left_path, right_path].into_iter().enumerate() {
                let st_ = system_action.state(&session, path)?;
                sys_raw[hi] = st_.is_active && st_.current_state;
            }
        } else {
            sys_raw = [false; 2];
        }

        // --- Timer, low-battery warning, toasts (run even while hidden) ------
        let now = Instant::now();
        st.batteries = monado.batteries();
        st.monado_clients = monado.clients();
        st.monado_freeze_supported = monado.freeze_supported();

        // Timer: start / pause / resume / reset, then count down + fire.
        if st.timer_toggle_request {
            st.timer_toggle_request = false;
            if let Some(end) = timer_end.take() {
                timer_paused = Some(end.saturating_duration_since(now).as_secs() as u32);
            } else if let Some(p) = timer_paused.take() {
                timer_end = Some(now + std::time::Duration::from_secs(p as u64));
            } else if st.timer_secs > 0 {
                timer_end = Some(now + std::time::Duration::from_secs(st.timer_secs as u64));
                st.timer_total = st.timer_secs;
            }
        }
        if st.timer_reset_request {
            st.timer_reset_request = false;
            timer_end = None;
            timer_paused = None;
        }
        if let Some(end) = timer_end {
            let rem = end.saturating_duration_since(now).as_secs() as u32;
            if rem == 0 {
                timer_end = None;
                toasts.push(toast::Toast::new(toast::Kind::Timer, "Timer finished", "The countdown is over"));
                audio.alarm();
                pulse(&session, &haptic_action, left_path, 0.7, 60);
                pulse(&session, &haptic_action, right_path, 0.7, 60);
                st.timer_remaining = 0;
                st.timer_running = false;
                st.timer_paused = false;
            } else {
                st.timer_remaining = rem;
                st.timer_running = true;
                st.timer_paused = false;
            }
        } else if let Some(p) = timer_paused {
            st.timer_remaining = p;
            st.timer_running = false;
            st.timer_paused = true;
        } else {
            st.timer_remaining = st.timer_secs;
            st.timer_running = false;
            st.timer_paused = false;
        }

        // Low-battery warning: once per low episode, reset (hysteresis) above 20%.
        // A switched-off device only has its last reading, so it never warns.
        if let Some(low) = st
            .batteries
            .iter()
            .filter(|b| !b.charging && b.state != monado::DevState::Off)
            .min_by(|a, b| a.charge.partial_cmp(&b.charge).unwrap_or(std::cmp::Ordering::Equal))
        {
            if low.charge < 0.15 && !battery_low_warned {
                battery_low_warned = true;
                toasts.push(toast::Toast::new(toast::Kind::Battery, "Low battery", format!("{} at {}%", low.label(), (low.charge * 100.0).round() as i32)));
                audio.alarm();
            }
        }
        if !st.batteries.iter().any(|b| !b.charging && b.state != monado::DevState::Off && b.charge < 0.20) {
            battery_low_warned = false;
        }

        // Incoming notifications → the toast queue (respecting the toggles).
        for n in notifications.drain() {
            let allowed = match n.source {
                notifications::Source::Desktop => st.notif_enabled,
                notifications::Source::XsOverlay => st.notif_xso,
            };
            if !allowed {
                continue;
            }
            let app = if n.app.is_empty() || n.app == n.title { String::new() } else { n.app.clone() };
            let history_title = if app.is_empty() { n.title.clone() } else { format!("{app} · {}", n.title) };
            notif_history.push_front((history_title, n.body.clone(), now));
            notif_history.truncate(3);
            st.notif_unseen = (st.notif_unseen + 1).min(3);
            let source = match n.source {
                notifications::Source::Desktop => toast::Source::Desktop,
                notifications::Source::XsOverlay => toast::Source::XsOverlay,
            };
            toasts.push(toast::Toast::new(toast::Kind::Notification, n.title, n.body).app(app).source(source).secs(n.timeout).icon(n.icon));
        }
        if st.notif_test_request {
            st.notif_test_request = false;
            toasts.push(
                toast::Toast::new(toast::Kind::Notification, "Sample notification", "This is how a desktop or XSOverlay notification looks. Apps bring their icon and colour along.")
                    .app("Monadeck")
                    .source(toast::Source::Desktop)
                    .secs(5.0),
            );
        }
        // OSC control: (re)bind when its settings settle, then apply commands.
        let osc_want = st.osc_enabled.then_some(st.osc_port as u16);
        if osc_want != osc.as_ref().map(|o| o.port) {
            let since = *osc_dirty_since.get_or_insert(now);
            if since.elapsed().as_secs_f32() > 1.0 {
                drop(osc.take()); // unbinds first (joins the listener)
                osc = osc_want.map(osc::Osc::start);
                st.osc_ok = osc.as_ref().is_some_and(|o| o.ok);
                osc_dirty_since = None;
            }
        } else {
            osc_dirty_since = None;
        }
        for cmd in osc.as_ref().map(|o| o.drain()).unwrap_or_default() {
            match cmd {
                osc::Cmd::Watch(v) => st.watch_enabled = v.unwrap_or(!st.watch_enabled),
                osc::Cmd::WatchMini(v) => st.watch_mini = v.unwrap_or(!st.watch_mini),
                osc::Cmd::Dashboard(v) => {
                    let want = v.unwrap_or(!visible);
                    if want != visible {
                        visible = want;
                        if visible {
                            recenter = true;
                            summon_at = Some(Instant::now());
                        }
                    }
                }
                osc::Cmd::Screens(v) => {
                    if v.is_none_or(|v| v != (desktop.shown_count() > 0)) {
                        st.screens_toggle_request = true;
                    }
                }
                osc::Cmd::Keyboard(v) => {
                    if v.is_none_or(|v| v != desktop.keyboard.visible) {
                        st.keyboard_toggle_request = true;
                    }
                }
                osc::Cmd::Gaming(v) => {
                    let want = v.unwrap_or(!st.game_mode);
                    if want != st.game_mode {
                        st.game_mode_request = Some(want);
                    }
                }
                osc::Cmd::LetGo(v) => {
                    let letting_go = st.hold_pose == Some(false);
                    let want = v.unwrap_or(!letting_go);
                    if st.hold_pose.is_some() && want != letting_go {
                        st.hold_pose_request = Some(!want);
                    }
                }
                osc::Cmd::Notify { title, body } => {
                    toasts.push(toast::Toast::new(toast::Kind::Notification, title, body).app("OSC").source(toast::Source::Osc));
                }
            }
        }
        if !welcomed {
            if let Some(h) = hmd {
                match welcome_armed {
                    None => welcome_armed = Some((h, Instant::now())),
                    Some((h0, t0)) => {
                        let d = [h.position.x - h0.position.x, h.position.y - h0.position.y, h.position.z - h0.position.z];
                        let moved = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() > 0.04;
                        let (a, b) = (qf(&h.orientation), qf(&h0.orientation));
                        let turned = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]).abs() < 0.9976; // ~8°
                        if moved || turned {
                            welcomed = true;
                            toasts.push(toast::Toast::new(toast::Kind::Welcome, "Monadeck is ready", "Left system button opens the dashboard · Settings › Controllers lists every gesture"));
                            audio.confirm();
                        } else if t0.elapsed().as_secs() > 150 {
                            welcomed = true;
                        }
                    }
                }
            }
        }
        // Advance the toast queue and render the showing card on its own layer
        // (it shows even over a game). Cards wait for a head pose to be placed.
        if let Some(kind) = toasts.tick(now, hmd.as_ref()) {
            if kind == toast::Kind::Notification && st.notif_sound {
                audio.notify(st.notif_volume);
            }
        }
        let toast_active = toasts.active();
        if let Some((pose, queued)) = toasts.update(&toast_panel.ctx, now, hmd.as_ref()) {
            toast_panel.pose = pose;
            render_panel(
                &mut toast_panel, &device, render_pass, cmd, cmd_pool, queue, fence,
                true, None, (0.0, 0.0), start.elapsed().as_secs_f64(),
                |ctx| toasts.draw(ctx, now, queued),
            )?;
        }

        // --- Launch popup (own layer; runs even while the dashboard is hidden) ---
        // Pump the background hero decode, then dismiss the popup when the game
        // shows up as a running client (it's up — its own frames take over) or the
        // deadline passes (gave up waiting / it never started). Render it onto its
        // dedicated panel so the quad below can be composited in either path.
        if let Some(p) = &mut launch_popup {
            if let Some(rx) = &p.hero_rx {
                if let Ok(img) = rx.try_recv() {
                    p.hero = match img {
                        Some(img) => games::ArtState::Ready(launch_panel.ctx.load_texture(
                            "launch-hero",
                            img,
                            egui::TextureOptions::LINEAR,
                        )),
                        None => games::ArtState::Missing,
                    };
                    p.hero_rx = None;
                }
            }
        }
        // The tracker decides: up (dismiss), died (dismiss + say so, or relaunch
        // once after a Proton prefix upgrade), or still coming.
        if let Some(t) = &mut launch_track {
            let appeared = running.as_ref().is_some_and(|app| running_id.as_ref() == Some(&t.id) || name_matches(&t.name, app));
            let id = t.id.clone();
            let outcome = t.poll(proc_watch.state(), appeared, now, || monadeck_core::steam::prefix_version(&id));
            let ours = |p: &Option<LaunchPopup>, name: &str| p.as_ref().is_some_and(|p| p.name == name);
            match &outcome {
                launch::Outcome::Launched => {
                    log::info!("launch: '{}' is up", t.name);
                    if ours(&launch_popup, &t.name) {
                        if let Some(p) = launch_popup.as_mut() {
                            p.finish(true);
                        }
                    }
                    proc_watch.watch(None);
                    launch_track = None;
                }
                launch::Outcome::Exited { upgraded, after } => {
                    if t.should_retry(&outcome) {
                        log::info!("launch: '{}' died {:.0} s in during a Proton prefix upgrade — launching it once more", t.name, after.as_secs_f32());
                        launch_game_id(&t.game_id, &t.name);
                        t.restart(monadeck_core::steam::prefix_version(&id));
                        let mut p = LaunchPopup::open(t.name.clone(), Some(id.clone()), false, 0, hmd.as_ref());
                        p.phase = PopupPhase::Retrying;
                        launch_popup = Some(p);
                    } else {
                        log::info!("launch: '{}' exited {:.0} s after launch (prefix upgraded: {upgraded})", t.name, after.as_secs_f32());
                        // Say so on the popup itself (brought back if its fallback
                        // already closed it): a red cross, then it closes.
                        if !ours(&launch_popup, &t.name) {
                            launch_popup = Some(LaunchPopup::open(t.name.clone(), Some(id.clone()), false, 0, hmd.as_ref()));
                        }
                        if let Some(p) = launch_popup.as_mut() {
                            p.finish(false);
                        }
                        proc_watch.watch(None);
                        launch_track = None;
                    }
                }
                launch::Outcome::Pending => {
                    if t.process_seen() {
                        if let Some(p) = launch_popup.as_mut().filter(|p| p.name == t.name && p.phase == PopupPhase::Starting) {
                            p.phase = PopupPhase::Loading;
                        }
                    }
                    if t.expired(now) {
                        proc_watch.watch(None);
                        launch_track = None;
                    }
                }
            }
        }
        // The deadline: an outcome has been shown long enough, or the 60 s
        // fallback hit (the popup must never stick). A fallback with no process
        // ever seen means Steam never started it: that's a failure to show too.
        if launch_popup.as_ref().is_some_and(|p| now >= p.deadline) {
            let never_started = launch_popup.as_ref().is_some_and(|p| !p.finished())
                && launch_track.as_ref().is_some_and(|t| launch_popup.as_ref().is_some_and(|p| p.name == t.name) && !t.process_seen());
            if never_started {
                log::info!("launch: Steam never started it (a dialog on the desktop?)");
                if let Some(p) = launch_popup.as_mut() {
                    p.finish(false);
                }
                proc_watch.watch(None);
                launch_track = None;
            } else {
                launch_popup = None;
            }
        }
        let popup_active = launch_popup.is_some();
        if let Some(p) = &launch_popup {
            launch_panel.pose = p.pose;
            let (name, status, hero, glyph) = (&p.name, p.status(), &p.hero, p.glyph());
            render_panel(
                &mut launch_panel, &device, render_pass, cmd, cmd_pool, queue, fence,
                true, None, (0.0, 0.0), start.elapsed().as_secs_f64(),
                |ctx| ui::build_launch_popup(ctx, name, status, hero, glyph),
            )?;
        }

        // --- Playspace: per-game override tracking + apply ------------------
        // Runs even while hidden, so a game's offset is active during play with the
        // dashboard dismissed. Track the running game by cover id; when it changes,
        // load its stored override into the editor's per-game buffer.
        let running_cover = running_game(&st.games, running.as_deref(), running_id.as_deref()).and_then(|i| st.games[i].cover_id.clone());
        if running_cover != running_cover_prev {
            running_cover_prev = running_cover.clone();
            match &running_cover {
                Some(cid) => {
                    st.ps_game_active = true;
                    st.ps_game_name = running_game(&st.games, running.as_deref(), running_id.as_deref())
                        .map(|i| st.games[i].name.clone())
                        .unwrap_or_default();
                    if let Some(o) = ps_overrides.get(cid) {
                        st.ps_game_override = true;
                        st.ps_target_game = true; // it already has one — edit it by default
                        (st.ps_game_x, st.ps_game_y, st.ps_game_z, st.ps_game_yaw) =
                            (o[0], o[1], o[2], o[3]);
                    } else {
                        st.ps_game_override = false;
                        (st.ps_game_x, st.ps_game_y, st.ps_game_z, st.ps_game_yaw) = (0.0, 0.0, 0.0, 0.0);
                    }
                }
                None => {
                    st.ps_game_active = false;
                    st.ps_target_game = false;
                    st.ps_game_override = false;
                }
            }
        }
        // Effective offset = the running game's override (if any) else the global.
        let base_ps = if st.ps_game_active && st.ps_game_override {
            (st.ps_game_x, st.ps_game_y, st.ps_game_z, st.ps_game_yaw)
        } else {
            (st.playspace_x, st.playspace_y, st.playspace_z, st.playspace_yaw)
        };
        let eff_ps = (base_ps.0 + drag_ps[0], base_ps.1 + drag_ps[1], base_ps.2 + drag_ps[2], base_ps.3);
        if eff_ps != applied_ps_prev {
            applied_ps_prev = eff_ps;
            monado.set_origin(eff_ps.0, eff_ps.1, eff_ps.2, eff_ps.3.to_radians());
        }

        // --- Controller freeze: countdown + apply (runs even while hidden) --
        // Handled before the visibility gate so a freeze armed from the Monado
        // page still fires after you close the overlay — otherwise the countdown
        // was stuck until you reopened it. The toggle request itself can only be
        // set while the dashboard is up, but the delayed apply must not be.
        if let Some(id) = st.freeze_toggle_request.take() {
            let frozen = st.monado_clients.iter().find(|c| c.id == id).map(|c| c.frozen).unwrap_or(false);
            let counting_down = matches!(pending_freeze, Some((p, _)) if p == id);
            if frozen {
                // Unfreeze is immediate.
                monado.set_freeze(id, false);
                pending_freeze = None;
            } else if counting_down {
                // Tapping again during the countdown cancels it.
                pending_freeze = None;
            } else if st.freeze_delay_secs > 0.0 {
                // Count down first so the user can settle into position.
                pending_freeze = Some((id, now + std::time::Duration::from_secs_f32(st.freeze_delay_secs)));
            } else {
                monado.set_freeze(id, true);
            }
        }
        // Switched-off controllers: freeze in place or let go (service-wide,
        // remembered: the link re-applies it whenever Monado comes up).
        if let Some(hold) = st.hold_pose_request.take() {
            st.hold_pose_pref = hold;
            monado.set_hold_pose(hold);
        }
        st.hold_pose = monado.hold_pose();
        if let Some(enabled) = st.estimation_request.take() {
            st.estimation_pref = enabled;
            monado.set_estimation(enabled);
        }
        if let Some(recording) = st.recording_request.take() {
            monado.set_recording(recording);
        }
        st.estimation = monado.estimation();
        if let Some(enabled) = st.level_room_request.take() {
            st.level_room_pref = enabled;
            monado.set_leveling(enabled);
        }
        st.room_level = monado.room_level();
        // Fire a pending freeze when its countdown elapses; expose the remaining
        // seconds for the button label meanwhile.
        match pending_freeze {
            Some((id, deadline)) if now >= deadline => {
                monado.set_freeze(id, true);
                pending_freeze = None;
                st.freeze_pending = None;
            }
            Some((id, deadline)) => st.freeze_pending = Some((id, (deadline - now).as_secs_f32())),
            None => st.freeze_pending = None,
        }

        // --- Desktop viewer (runs hidden or not): controller state, portal,
        // frame uploads, first placement. Screens persist while dismissed.
        let mut hands: Vec<desktop::HandInput> = Vec::new();
        if focused {
            for (aim, path) in [(&aim_left, left_path), (&aim_right, right_path)] {
                let located = locate_pose(aim, &space, time);
                let s = scroll_action.state(&session, path)?.current_state;
                hands.push(desktop::HandInput {
                    active: located.is_some(),
                    aim: located.unwrap_or(xr::Posef::IDENTITY),
                    path,
                    select: select_action.state(&session, path)?.current_state > 0.5,
                    precise: precise_action.state(&session, path)?.current_state,
                    grip: grab_action.state(&session, path)?.current_state,
                    scroll: deadzone(s.x, s.y),
                    // Filled from Monadeck's bindings below.
                    mouse: desktop::MouseInput::default(),
                });
            }
        }
        // Gaming mode sees the whole controller (the viewer's `hands` are the
        // laser's subset), plus the grip poses for the handheld dock.
        let mut raw = [gamemode::RawHand::default(); 2];
        let mut grips: [Option<xr::Posef>; 2] = [None, None];
        if focused {
            for (hi, (path, grip_space)) in [(left_path, &grip_left), (right_path, &grip_right)].into_iter().enumerate() {
                let h = &hands[hi];
                let tp = trackpad_action.state(&session, path)?.current_state;
                let stick = scroll_action.state(&session, path)?.current_state;
                raw[hi] = gamemode::RawHand {
                    active: h.active,
                    trigger: select_action.state(&session, path)?.current_state,
                    grip: h.grip,
                    stick: (stick.x, stick.y),
                    stick_click: stick_click_action.state(&session, path)?.current_state,
                    a: secondary_action.state(&session, path)?.current_state,
                    b: h.precise,
                    pad: (tp.x, tp.y),
                    pad_force: pad_action.state(&session, path)?.current_state,
                    pad_touch: trackpad_touch_action.state(&session, path)?.current_state,
                    thumbrest: thumbrest_action.state(&session, path)?.current_state,
                };
                grips[hi] = locate_pose(grip_space, &space, time);
            }
        }
        // Settings › Controller test: every input it shows, read while it's open.
        if visible && st.nav == ui::Nav::Settings && st.settings_tab == ui::SettingsTab::Test {
            for (hi, path) in [left_path, right_path].into_iter().enumerate() {
                if !focused {
                    st.test_hands[hi] = ui::TestHand::default();
                    continue;
                }
                let on = |a: &xr::Action<bool>| a.state(&session, path).map(|s| s.is_active && s.current_state);
                let r = &raw[hi];
                st.test_hands[hi] = ui::TestHand {
                    active: r.active,
                    trigger: r.trigger,
                    trigger_touch: on(&trigger_touch_action)?,
                    trigger_click: on(&trigger_click_action)?,
                    grip: squeeze_value_action.state(&session, path)?.current_state,
                    // The grab action: the squeeze force on Index.
                    grip_force: r.grip,
                    stick: r.stick,
                    stick_touch: on(&stick_touch_action)?,
                    stick_click: r.stick_click,
                    pad: r.pad,
                    pad_touch: r.pad_touch,
                    pad_force: r.pad_force,
                    a: r.a,
                    a_touch: on(&a_touch_action)?,
                    b: r.b,
                    b_touch: on(&b_touch_action)?,
                    system: sys_raw[hi],
                    system_touch: on(&system_touch_action)?,
                    thumbrest: on(&thumbrest_action)?,
                };
            }
        }
        let local_in_stage = stage_space.as_ref().and_then(|st| locate_pose(&space, st, time));
        desktop.set_local_in_stage(local_in_stage);

        // --- Playspace drag: hold its binding (trackpad; A+B on a glove), move the hand
        {
            use monadeck_core::bindings::{own, Hand as BHand};
            let gloves = monado.gloves();
            st.gloves = gloves;
            st.binds.gloves = gloves.0 || gloves.1;
            if st.binds.own_changed {
                st.binds.own_changed = false;
                own_docs = own::CONTROLLERS.iter().map(|c| (c.ty, own::load(c.ty))).collect();
                own_eval.reset();
                own_summary_for = None;
                log::info!("bindings: Monadeck's own bindings reloaded");
            }
            let glove = [gloves.0, gloves.1];
            let tys = [0, 1].map(|hi| if glove[hi] { own::GLOVES } else { profile_ty[hi] });
            st.test_types = tys;
            // What the Playspace page says drives it (for the controller the editor would open).
            let shown_ty = if gloves.0 || gloves.1 { own::GLOVES } else { tys[0] };
            if own_summary_for != Some((shown_ty, tys[1])) {
                own_summary_for = Some((shown_ty, tys[1]));
                if let (Some(doc), Some(ctrl)) = (own_docs.get(shown_ty), own::controller(shown_ty)) {
                    st.ps_drag_summary = own::summary(doc, ctrl, own::MOVE);
                    st.mouse_summary = own::mouse_summary(doc, ctrl);
                }
            }
            // The screenshot chord is the runtime's (same trigger threshold as
            // its detector); keep that system press away from Monadeck's own
            // bindings so the shot can't also open or close the dashboard. A
            // glove has no chord: its trigger is a curled finger.
            for hi in 0..2 {
                if !sys_raw[hi] {
                    sys_chord[hi] = false;
                } else if !sys_raw_prev[hi] && !glove[hi] && raw[hi].trigger >= 0.5 {
                    sys_chord[hi] = true;
                }
            }
            sys_raw_prev = sys_raw;
            let input = [0, 1].map(|hi| {
                let r = &raw[hi];
                own::HandInput {
                    active: r.active,
                    trigger: r.trigger,
                    grip: r.grip,
                    stick: r.stick,
                    stick_click: r.stick_click,
                    a: r.a,
                    b: r.b,
                    pad: r.pad,
                    pad_force: r.pad_force,
                    pad_touch: r.pad_touch,
                    system: sys_raw[hi] && !sys_chord[hi],
                    thumbrest: r.thumbrest,
                }
            });
            let docs = [&own_docs[tys[0]], &own_docs[tys[1]]];
            own_act = own_eval.eval(docs, input, desktop.mouse_context(), Instant::now());
            let act = &own_act;
            // Open / close the dashboard (its binding; the left system button by default).
            let dash = act.any(own::DASHBOARD);
            if dash && !dash_prev && settled {
                visible = !visible;
                if visible {
                    recenter = true; // reappear in front of the head
                    summon_at = Some(Instant::now());
                    // Auto-select the running game, if any (SteamVR-style).
                    if let Some(i) = running_game(&st.games, running.as_deref(), running_id.as_deref()) {
                        st.selected = Some(i);
                    }
                }
            }
            dash_prev = dash;
            // Off, or gaming (the trackpad is the d-pad / Start / Back there).
            let enabled = st.ps_drag_hands != "off" && !(game.enabled && !visible);
            let stage_pos = |p: &xr::Posef| {
                let q = local_in_stage.as_ref().map_or(*p, |l| pose_compose(l, p));
                [q.position.x, q.position.y, q.position.z]
            };
            let mut pressed = [false; 2];
            for (hi, h) in hands.iter().enumerate().take(2) {
                let bhand = if hi == 0 { BHand::Left } else { BHand::Right };
                pressed[hi] = h.active && enabled && act.has(bhand, own::MOVE);
                // "Snap it back", when something's bound to it.
                let snap = h.active && enabled && act.has(bhand, own::SNAP);
                if snap && !snap_prev[hi] {
                    st.ps_drag_reset_request = true;
                }
                snap_prev[hi] = snap;
                if pressed[hi] && !pad_prev[hi] {
                    let double = pad_last[hi].is_some_and(|t| t.elapsed().as_millis() < 450);
                    pad_last[hi] = Some(Instant::now());
                    if double {
                        pad_last[hi] = None;
                        pad_suppressed[hi] = true;
                        space_drag = None;
                        st.ps_drag_reset_request = true;
                    } else if space_drag.is_none() {
                        space_drag = Some((hi, stage_pos(&h.aim)));
                        pulse(&session, &haptic_action, h.path, 0.35, 25);
                        log::info!("playspace: drag start (hand {hi})");
                    }
                }
                if !pressed[hi] {
                    pad_suppressed[hi] = false;
                }
                pad_prev[hi] = pressed[hi];
            }
            if let Some((hi, start)) = space_drag {
                let still = pressed.get(hi).copied().unwrap_or(false) && !pad_suppressed[hi];
                if !still {
                    space_drag = None;
                    log::info!("playspace: drag end · session offset {:+.2} {:+.2} {:+.2}", drag_ps[0], drag_ps[1], drag_ps[2]);
                } else if let Some(h) = hands.get(hi).filter(|h| h.active) {
                    // Keep the hand where it was in the app: offset += (start − now).
                    let now = stage_pos(&h.aim);
                    let mut d = [start[0] - now[0], start[1] - now[1], start[2] - now[2]];
                    if !st.ps_drag_vertical {
                        d[1] = 0.0;
                    }
                    let len2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
                    if len2 > 1e-10 && len2 < 100.0 {
                        for k in 0..3 {
                            drag_ps[k] += d[k];
                        }
                        if st.ps_drag_follow {
                            // Same shift in LOCAL space so overlays stay with you.
                            let dl = match &local_in_stage {
                                Some(l) => {
                                    let q = qf(&l.orientation);
                                    quat_rotate([-q[0], -q[1], -q[2], q[3]], d)
                                }
                                None => d,
                            };
                            desktop.shift_world(dl);
                            photos.shift_world(dl);
                            anchor.position.x += dl[0];
                            anchor.position.y += dl[1];
                            anchor.position.z += dl[2];
                        }
                        let eff = (base_ps.0 + drag_ps[0], base_ps.1 + drag_ps[1], base_ps.2 + drag_ps[2], base_ps.3);
                        applied_ps_prev = eff;
                        monado.set_origin(eff.0, eff.1, eff.2, eff.3.to_radians());
                    }
                }
            }
            if st.ps_drag_reset_request {
                st.ps_drag_reset_request = false;
                space_drag = None;
                if drag_ps.iter().any(|v| v.abs() > 1e-6) {
                    if st.ps_drag_follow {
                        let d = [-drag_ps[0], -drag_ps[1], -drag_ps[2]];
                        let dl = match &local_in_stage {
                            Some(l) => {
                                let q = qf(&l.orientation);
                                quat_rotate([-q[0], -q[1], -q[2], q[3]], d)
                            }
                            None => d,
                        };
                        desktop.shift_world(dl);
                        photos.shift_world(dl);
                        anchor.position.x += dl[0];
                        anchor.position.y += dl[1];
                        anchor.position.z += dl[2];
                    }
                    drag_ps = [0.0; 3];
                    applied_ps_prev = base_ps;
                    monado.set_origin(base_ps.0, base_ps.1, base_ps.2, base_ps.3.to_radians());
                    st.flash("Playspace snapped back");
                    for h in hands.iter().take(2) {
                        pulse(&session, &haptic_action, h.path, 0.5, 40);
                    }
                    log::info!("playspace: drag offset reset");
                }
            }
            st.ps_drag_offset = drag_ps;
            // The mouse on a screen, as bound. B held in a chord (A+B
            // dragging) mustn't also undock a gripped screen.
            for (hi, h) in hands.iter_mut().enumerate().take(2) {
                let bh = if hi == 0 { BHand::Left } else { BHand::Right };
                h.mouse = desktop::MouseInput {
                    click: act.has(bh, own::CLICK),
                    right: act.has(bh, own::RIGHT_CLICK),
                    middle: act.has(bh, own::MIDDLE_CLICK),
                    still: act.has(bh, own::STILL_CLICK),
                    wheel: act.vector(bh, own::SCROLL),
                };
                if act.chorded[hi].iter().any(|i| matches!(i.as_str(), "b" | "y")) {
                    h.precise = false;
                }
            }
        }
        desktop.poll(&session, &device, &allocator, cmd, queue, fence, hmd.as_ref());
        if let Some(shares) = desktop.take_token_change() {
            saved_shares = shares;
            overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
        }
        st.keyboard_shown = desktop.keyboard_visible();
        st.desktop_bar = desktop.bar_items();

        // --- Screenshots: watch the folder, feed the wrist card ----------------
        photos.poll(&photo_cfg, hmd.as_ref());
        if photos.notify_pulse {
            pulse(&session, &haptic_action, left_path, 0.4, 25);
            audio.tab();
        }
        photos.wrist_textures(&watch_panel.ctx);
        st.wrist_shot = photos.pending.get(photos.pending_idx).map(|p| ui::WristShot {
            thumb: p.thumb.clone(),
            qr: p.qr.clone(),
            when: p.when.clone(),
            idx: photos.pending_idx,
            total: photos.pending.len(),
        });
        // Gallery follows the Photos page.
        if visible && st.nav == ui::Nav::Photos {
            photos.gallery_open();
            photos.gallery_textures(&main_panel.ctx);
            st.gallery_items = photos.gallery.items.clone();
            st.gallery_page = photos.gallery.page;
            st.gallery_pages = photos.gallery_pages();
            st.gallery_total = photos.gallery_total();
            st.gallery_loading = photos.gallery.loading;
        } else if nav_prev == ui::Nav::Photos || !visible {
            if photos.gallery_active() {
                photos.gallery_close();
                st.gallery_items.clear();
            }
        }
        nav_prev = st.nav;
        let gr = std::mem::take(&mut st.gallery_req);
        if gr.open.is_some() || gr.delete.is_some() || gr.prev || gr.next || gr.refresh {
            photos.gallery_apply(gr, hmd.as_ref());
        }
        // Gesture + photo settings → persist on change.
        gestures.enabled = st.gesture_enabled;
        gestures.hold_ms = st.gesture_hold_ms.round() as i32;
        gestures.frame_feedback = st.gesture_feedback;
        if gestures != gestures_prev {
            shots::gestures::save(&gestures);
            gestures_prev = gestures.clone();
        }
        let pc = photos::PhotoCfg {
            qr_detect: st.photo_qr_detect,
            qr_autodelete: st.photo_qr_autodelete,
            skip_wrist_photo: st.photo_skip_wrist,
            skip_wrist_qr: st.photo_skip_wrist_qr,
            cleanup_days: st.photo_cleanup_days.round() as i32,
            crop_margin: st.photo_crop_margin.round() as i32,
        };
        if pc != photo_cfg {
            photo_cfg = pc;
            overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
        }

        // --- 360° background: upload once, show only while no game runs ------
        if st.skybox_reload_request {
            st.skybox_reload_request = false;
            if equirect {
                let path = sky::resolve_path(ov_cfg.skybox_path.clone());
                let custom = path.is_some();
                sky = Some(sky::Sky::load(path));
                st.skybox_source = sky.as_ref().map(|s| s.source.clone()).unwrap_or_default();
                st.flash(if custom { "Panorama reloaded" } else { "No custom panorama found · using the built-in one" });
            }
        }
        if let Some(s) = &mut sky {
            if let Err(e) = s.poll(&session, &device, &allocator, format, cmd, queue, fence) {
                log::error!("sky: {e}");
                sky = None;
            }
        }
        let show_sky = st.skybox_enabled && running.is_none();
        let sky_layer = if show_sky { sky.as_ref().and_then(|s| s.layer(&space)) } else { None };
        // SteamVR's dim: the game darkens behind the open dashboard, fading in
        // and out. The texture is refilled only while the fade moves.
        let dim_target = if visible && running.is_some() && st.dim_game { st.dim_strength.clamp(0.1, 0.9) } else { 0.0 };
        let dim_step = dim_tick.elapsed().as_secs_f32().min(0.1) / DIM_FADE_SECS;
        dim_tick = Instant::now();
        dim_alpha += (dim_target - dim_alpha).clamp(-dim_step, dim_step);
        if dim_alpha > 0.005 && (dim_alpha - dim_filled).abs() > 0.004 {
            gfx::fill_solid(&mut dim_solid, &device, cmd, queue, fence, [0.0, 0.0, 0.0, dim_alpha])?;
            dim_filled = dim_alpha;
        }
        let dim_q = (dim_alpha > 0.005).then(|| gfx::view_quad(&dim_solid, &view_space));

        // --- The 3D layer: while the dashboard is open, and all the time while
        // no game runs (SteamVR's empty room): controllers, hands, trackers,
        // base stations; the floor grid only while no game runs.
        let home = running.is_none();
        let (mut world3d, mut hands3d) = (Vec::new(), Vec::new());
        let stage = stage_space.as_ref().and_then(|s| locate_pose(s, &space, time));
        // The room setup's frame (base stations, the boundary): STAGE through
        // the playspace offset.
        let room = stage.map(|s| pose_compose(&s, &monado.origin_offset().unwrap_or(xr::Posef::IDENTITY)));

        // --- The boundary: kept in a file, drawn from Settings › Boundary.
        let boundary_lh = st.models_stations_possible;
        if st.boundary_possible && boundary_read.is_none_or(|t| t.elapsed().as_secs() >= 5) {
            boundary_read = Some(Instant::now());
            st.boundary_ready = monadeck_core::boundary::ready(boundary_lh);
            let mut kept = monadeck_core::boundary::load_with_play_area(boundary_lh);
            // Drawn before games got a play area: it still has SteamVR's quick-calibration one.
            if boundary_lh && kept.as_ref().and_then(|(_, a)| *a).is_some_and(monadeck_core::boundary::is_quick_play_area) {
                match monadeck_core::boundary::refresh_play_area() {
                    Ok(()) => kept = monadeck_core::boundary::load_with_play_area(boundary_lh),
                    Err(e) => log::warn!("boundary: couldn't write the play area ({e})"),
                }
            }
            st.boundary_play = kept.as_ref().and_then(|(_, a)| *a).map(|a| a.map(|v| v as f32));
            let loops = kept.map(|(b, _)| boundary::from_store(&b)).unwrap_or_default();
            if loops != boundary_loops {
                boundary_loops = loops;
                st.boundary_info = (!boundary_loops.is_empty()).then(|| boundary::outline(&boundary_loops));
                st.boundary_roomiest = None;
                boundary_roomiest_rx = None;
                if boundary_lh && !boundary_loops.is_empty() {
                    let b = boundary::to_store(&boundary_loops);
                    let (tx, rx) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let _ = tx.send(monadeck_core::boundary::roomiest(&b).map(|(_, size)| size));
                    });
                    boundary_roomiest_rx = Some(rx);
                }
            }
        }
        if let Some(Ok(size)) = boundary_roomiest_rx.as_ref().map(|rx| rx.try_recv()) {
            st.boundary_roomiest = size.map(|a| a.map(|v| v as f32));
            boundary_roomiest_rx = None;
        }
        if let Some(cmd) = st.boundary_request.take() {
            use boundary::Cmd;
            match (cmd, boundary_setup.as_mut()) {
                (Cmd::Start, _) => boundary_setup = Some(boundary::Setup::default()),
                (Cmd::Undo, Some(s)) => s.undo(),
                (Cmd::Restart, Some(s)) => s.restart(),
                (Cmd::Cancel, _) => boundary_setup = None,
                (Cmd::Save, Some(s)) => match s.save(boundary_lh) {
                    Ok(()) => {
                        boundary_setup = None;
                        boundary_read = None;
                        st.flash("Boundary saved");
                    }
                    Err(e) => st.flash(e),
                },
                (Cmd::Centre, _) => match monadeck_core::boundary::centre_play_area() {
                    Ok([w, d]) => {
                        boundary_read = None;
                        st.flash(format!("Play area centred · {w:.1} × {d:.1} m for games"));
                    }
                    Err(e) => st.flash(e),
                },
                (Cmd::Clear, _) => match monadeck_core::boundary::clear(boundary_lh) {
                    Ok(()) => {
                        boundary_read = None;
                        st.flash("Boundary cleared");
                    }
                    Err(e) => st.flash(e),
                },
                _ => {}
            }
        }
        st.boundary_setup = boundary_setup.as_ref().map(|s| (s.outline(), s.result().err()));
        let boundary_drawing = boundary_setup.is_some() && st.nav == ui::Nav::Settings && st.settings_tab == ui::SettingsTab::Boundary;
        let boundary_walls = st.boundary_possible && st.boundary_walls && !boundary_loops.is_empty();

        // Trackers, re-listed as they come and go: for their models, and for
        // bringing the boundary's walls up.
        if (st.models_trackers && (visible || home)) || (boundary_walls && st.boundary_trackers) {
            if let Some(list) = &xdev_list {
                if xdev_checked.is_none_or(|t| t.elapsed().as_secs() >= 2) {
                    xdev_checked = Some(Instant::now());
                    let generation = list.get_generation().ok();
                    if generation != xdev_generation {
                        xdev_generation = generation;
                        trackers3d = list
                            .enumerate_xdevs()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|x| x.can_create_space())
                            .filter_map(|x| {
                                Some((scene::tracker_model(x.name())?, x.serial().to_string(), x.create_space(xr::Posef::IDENTITY).ok()?))
                            })
                            .collect();
                        log::info!("scene: {} tracker(s)", trackers3d.len());
                    }
                }
            }
        }
        if scene.is_some() && (visible || home) {
            let gloves = [st.gloves.0, st.gloves.1];
            for hi in 0..2 {
                // A held controller shows as itself; a hand without one as its
                // skeleton: a glove, or (when the runtime can leave controllers'
                // finger tracking out) a camera-tracked hand.
                let holding = !gloves[hi] && raw[hi].active;
                if !holding && (gloves[hi] || hand_sources) {
                    if let (true, Some(trackers)) = (st.models_hands, &hand_trackers) {
                        if let Ok(Some(joints)) = space.locate_hand_joints(&trackers[hi], time) {
                            hands3d.push(scene::Item::Hand(Box::new(joints)));
                        }
                    }
                } else if st.models_controllers && holding {
                    if let (Some(grip), Some(name)) = (grips[hi], scene::controller_model(st.test_types[hi], hi == 1, &system_name)) {
                        let r = &raw[hi];
                        let buttons = scene::Buttons {
                            trigger: r.trigger,
                            a: r.a,
                            b: r.b,
                            system: sys_raw[hi],
                            stick: r.stick,
                            stick_click: r.stick_click,
                        };
                        hands3d.push(scene::Item::Controller { name, grip, buttons });
                    }
                }
            }
            if st.models_trackers {
                for (model, serial, sp) in &trackers3d {
                    if let Some(pose) = locate_pose(sp, &space, time) {
                        let tint = st.estimation.as_ref().is_some_and(|e| e.stands_in_for(serial)).then_some(scene::ESTIMATED_TINT);
                        world3d.push(scene::Item::Model { name: model.to_string(), pose, buttons: None, alpha: 0.88, tint });
                    }
                }
            }
            if let (true, true, Some(in_space)) = (st.models_base_stations, st.models_stations_possible, room) {
                if stations_read.is_none_or(|t| t.elapsed().as_secs() >= 10) {
                    stations_read = Some(Instant::now());
                    stations3d = monadeck_core::room_setup::base_stations();
                }
                for b in &stations3d {
                    let local = scene::math::pose(b.position.map(|v| v as f32), b.orientation.map(|v| v as f32));
                    world3d.push(scene::Item::Model { name: scene::BASE_STATION_MODEL.into(), pose: pose_compose(&in_space, &local), buttons: None, alpha: 0.85, tint: None });
                }
            }
            if let (true, true, Some(stage)) = (st.models_grid, home, stage) {
                let at = hmd.map(|h| pose_compose(&pose_invert(&stage), &h)).map(|h| [h.position.x, h.position.z]).unwrap_or([0.0; 2]);
                world3d.insert(0, scene::Item::Grid { stage, at });
            }
        }
        // The boundary goes last in the world: it's see-through.
        if let (true, Some(room)) = (scene.is_some(), room) {
            let view = boundary::View {
                room,
                head: hmd,
                hands: [locate_pose(&aim_left, &space, time), locate_pose(&aim_right, &space, time)],
                trackers: if st.boundary_trackers && boundary_walls { trackers3d.iter().filter_map(|(_, _, sp)| locate_pose(sp, &space, time)).collect() } else { Vec::new() },
                reach: st.boundary_reach,
                glow_head: st.boundary_glow_head,
                glow_hands: st.boundary_glow_hands,
                floor: visible || home || st.boundary_floor,
            };
            // While one's being drawn, it stands in for the kept one (which
            // comes back as soon as the dashboard closes, drawn or not).
            match &boundary_setup {
                Some(s) if visible => world3d.extend(boundary::setup_items(s, &view)),
                _ if boundary_walls => world3d.extend(boundary::walls(&boundary_loops, &view)),
                _ => {}
            }
        }
        let mut scene_failed = false;
        if let Some(sc) = &mut scene {
            // Only eyes the runtime has a pose for: before the headset is
            // tracked (right as the service starts) it hands back a zero
            // rotation, and a layer with one gets the whole frame refused.
            let tracked = xr::ViewStateFlags::ORIENTATION_VALID | xr::ViewStateFlags::POSITION_VALID;
            let views = match session.locate_views(xr::ViewConfigurationType::PRIMARY_STEREO, time, &space) {
                Ok((flags, v)) if !(world3d.is_empty() && hands3d.is_empty()) && flags.contains(tracked) => v,
                _ => Vec::new(),
            };
            if let Err(e) = sc.render(&session, &device, cmd, queue, fence, &views, &world3d, &hands3d) {
                log::error!("scene: {e:#}; the 3D layer is off until the overlay restarts");
                scene_failed = true;
            }
        }
        if scene_failed {
            scene = None;
        }
        let world3d_views = scene.as_ref().and_then(|s| s.views(scene::Which::World));
        let hands3d_views = scene.as_ref().and_then(|s| s.views(scene::Which::Hands));
        let world3d_q = world3d_views.as_ref().map(|v| scene::projection_layer(&space, v));
        let hands3d_q = hands3d_views.as_ref().map(|v| scene::projection_layer(&space, v));

        // Text-field focus → keyboard pop-up (debounced; starts the listener on demand).
        if st.keyboard_auto && a11y.is_none() {
            a11y = Some(a11y::A11y::start());
        }
        if let Some(a) = &a11y {
            for ev in a.drain() {
                if ev.editable && st.keyboard_auto {
                    let recent = text_focus_last.is_some_and(|t| t.elapsed().as_millis() < 800);
                    text_focus_last = Some(Instant::now());
                    if !recent {
                        log::info!("a11y: text field focused ({} / {}) → keyboard", ev.role, ev.app);
                        desktop.keyboard_popup();
                    }
                }
            }
        }
        desktop.keyboard_auto = st.keyboard_auto;
        // History ages + media state for the watch.
        if st.notif_clear_request {
            st.notif_clear_request = false;
            notif_history.clear();
            st.notif_unseen = 0;
        }
        st.notif_history = notif_history
            .iter()
            .map(|(t, b, at)| {
                let s = at.elapsed().as_secs();
                let age = if s < 60 { "now".to_string() } else if s < 3600 { format!("{} min", s / 60) } else { format!("{} h", s / 3600) };
                (t.clone(), b.clone(), age)
            })
            .collect();
        st.media = media.state();
        if let Some(cmd) = st.media_request.take() {
            media.send(cmd);
        }
        if st.screenshot_request {
            st.screenshot_request = false;
            // The fork's compositor takes a screenshot on SIGUSR1.
            match host::command("pkill").args(["-USR1", "-x", "monado-service"]).status() {
                Ok(s) if s.success() => log::info!("screenshot requested (SIGUSR1)"),
                Ok(_) => {
                    log::warn!("screenshot: monado-service not found");
                    st.flash("No monado-service to take the screenshot");
                }
                Err(e) => log::warn!("screenshot: pkill: {e}"),
            }
        }
        if st.screens_toggle_request {
            st.screens_toggle_request = false;
            match desktop.toggle_all(hmd.as_ref(), st.recenter_on_toggle) {
                desktop::ToggleAll::Nothing => {
                    toasts.push(toast::Toast::new(toast::Kind::Info, "No screen selected", "Show screens from the watch or the bottom bar").secs(2.5));
                }
                _ => audio.tab(),
            }
        }
        if let Some(slot) = st.watch_button_cycle.take() {
            if let Some(cur) = st.watch_buttons.get_mut(slot) {
                let i = ui::WATCH_BUTTON_IDS.iter().position(|id| id == cur).unwrap_or(0);
                *cur = ui::WATCH_BUTTON_IDS[(i + 1) % ui::WATCH_BUTTON_IDS.len()].to_string();
                let label = ui::watch_button_info(cur).1;
                st.flash(format!("Button {} › {label}", slot + 1));
            }
            overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
        }
        if st.watch_photos_request {
            st.watch_photos_request = false;
            st.nav = ui::Nav::Photos;
            st.show_splash = false;
            if !visible {
                visible = true;
                recenter = true;
                summon_at = Some(Instant::now());
            }
        }

        // --- Wrist watch (left controller; runs hidden or not) ------------------
        let tfmt = if st.watch_24h { "%H:%M" } else { "%-I:%M %p" };
        st.clock = chrono::Local::now().format(tfmt).to_string();
        st.watch_date = chrono::Local::now().format("%a %d/%m/%y").to_string();
        let utc = chrono::Utc::now();
        let zfmt = if st.watch_24h { "%H:%M" } else { "%-I:%M %p" };
        st.watch_times = watch_zones.iter().map(|(l, tz)| (l.clone(), utc.with_timezone(tz).format(zfmt).to_string())).collect();
        // Time zone edits from Settings → Wrist watch.
        {
            let mut zones_dirty = false;
            if let Some((slot, dir)) = st.watch_zone_cycle.take() {
                if let Some(cur) = ov_cfg.watch_timezones.get_mut(slot) {
                    let n = ui::ZONE_PRESETS.len() as i32;
                    let i = ui::ZONE_PRESETS.iter().position(|z| z == cur).map(|i| i as i32).unwrap_or(if dir > 0 { -1 } else { 0 });
                    *cur = ui::ZONE_PRESETS[((i + dir).rem_euclid(n)) as usize].to_string();
                    zones_dirty = true;
                }
            }
            if let Some(slot) = st.watch_zone_remove.take() {
                if slot < ov_cfg.watch_timezones.len() {
                    let z = ov_cfg.watch_timezones.remove(slot);
                    st.flash(format!("{} removed from the watch", z.rsplit('/').next().unwrap_or(&z).replace('_', " ")));
                    zones_dirty = true;
                }
            }
            if st.watch_zone_add {
                st.watch_zone_add = false;
                if ov_cfg.watch_timezones.len() < 2 {
                    // First preset not already shown.
                    let pick = ui::ZONE_PRESETS.iter().find(|z| !ov_cfg.watch_timezones.iter().any(|c| c == *z)).unwrap_or(&"UTC");
                    ov_cfg.watch_timezones.push(pick.to_string());
                    zones_dirty = true;
                }
            }
            if zones_dirty {
                watch_zones = parse_zones(&ov_cfg.watch_timezones);
                st.watch_zone_ids = ov_cfg.watch_timezones.clone();
                st.sound_tab = true;
                overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
            }
        }
        if st.watch_reset_request {
            st.watch_reset_request = false;
            let (wh, glove) = watch_hand(&st);
            *watch_offsets.get_mut(wh, glove) = if wh == 1 { mathx::pose_mirror_x(&watch_default) } else { watch_default };
            st.flash(format!("Watch back at its default spot for {}", WatchOffsets::label(wh, glove)));
            overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
        }
        st.watch_freeze_client = running.as_ref().and_then(|app| {
            st.monado_clients.iter().find(|c| name_matches(&c.name, app)).map(|c| (c.id, c.frozen))
        });
        // The watch sits on one wrist (left by default); the other hand points
        // at it, grips it to move it, taps the mini watch.
        let (wh, watch_glove) = watch_hand(&st);
        let wrist_aim_pose = locate_pose(if wh == 1 { &aim_right } else { &aim_left }, &space, time);
        let pointer_path = if wh == 1 { left_path } else { right_path };
        let pointer_hand = hands.get(1 - wh).filter(|h| h.active);
        // Repositioning: while gripped by the pointer hand the watch follows it;
        // on release the new wrist-relative offset is remembered.
        let wrist_pose = if st.watch_enabled { wrist_aim_pose.map(|p| pose_compose(&p, watch_offsets.get(wh, watch_glove))) } else { None };
        // Minimal watch: the clock-only pill takes the wrist spot, shifted past
        // the watch's edge toward the wrist (left edge on the left hand, right
        // edge on the right). A tap on it peeks at the full watch for a few
        // seconds (re-armed while the hand points at it).
        let peeking = watch_peek.is_some_and(|t| t.elapsed().as_secs_f32() < WATCH_PEEK_SECS);
        if !peeking {
            watch_peek = None;
        }
        let mini_mode = st.watch_mini && !peeking && watch_grab.is_none();
        let mut watch_pose = if mini_mode { None } else { wrist_pose };
        let mini_pose = if mini_mode {
            let toward_wrist = if wh == 1 { 1.0 } else { -1.0 };
            wrist_pose.map(|wp| offset_pose(&wp, toward_wrist * ((WATCH_W - MINI_W) / 2.0 + MINI_SHIFT) * watch_scale, 0.0, 0.0))
        } else {
            None
        };
        watch_panel.size_m = (WATCH_W * watch_scale, WATCH_W * watch_scale * WATCH_PX.1 as f32 / WATCH_PX.0 as f32);
        mini_panel.size_m = (MINI_W * watch_scale, MINI_W * watch_scale * MINI_PX.1 as f32 / MINI_PX.0 as f32);
        if let Some((off, last)) = watch_grab {
            match pointer_hand {
                Some(h) if h.grip >= GRAB_RELEASE => {
                    if h.select {
                        // Trigger while gripping: push/pull resizes, position holds.
                        let d = hmd.map_or(0.0, |m| {
                            let dx = h.aim.position.x - m.position.x;
                            let dy = h.aim.position.y - m.position.y;
                            let dz = h.aim.position.z - m.position.z;
                            (dx * dx + dy * dy + dz * dz).sqrt()
                        });
                        match watch_resize_ref {
                            None => watch_resize_ref = Some((d, watch_scale)),
                            Some((d0, s0)) => watch_scale = (s0 * (1.0 + (d - d0) * 3.0)).clamp(0.5, 2.0),
                        }
                        watch_pose = Some(last);
                        // Re-anchor so the watch doesn't jump when the trigger lets go.
                        watch_grab = Some((pose_compose(&pose_invert(&h.aim), &last), last));
                    } else {
                        watch_resize_ref = None;
                        let wp = pose_compose(&h.aim, &off);
                        watch_pose = Some(wp);
                        watch_grab = Some((off, wp));
                    }
                }
                _ => {
                    // Released: remember where it ended up, relative to the wrist.
                    watch_grab = None;
                    watch_resize_ref = None;
                    if let Some(l) = wrist_aim_pose {
                        *watch_offsets.get_mut(wh, watch_glove) = pose_compose(&pose_invert(&l), &last);
                        watch_pose = Some(last);
                        overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
                        log::info!("watch: position/size saved for {}", WatchOffsets::label(wh, watch_glove));
                    }
                }
            }
        }
        // The pointer hand points at the watch; it wins over everything behind it.
        let watch_hit = match (&watch_pose, pointer_hand) {
            (Some(wp), Some(h)) => raycast(&h.aim, wp, watch_panel.size_m).map(|(u, v, t)| (u, v, t, h.select, h.aim)),
            _ => None,
        };
        if let (Some((_, _, _, _, _)), Some(h)) = (watch_hit, pointer_hand) {
            if !st.watch_locked && watch_grab.is_none() && h.grip > GRAB_START {
                if let Some(wp) = watch_pose {
                    watch_grab = Some((pose_compose(&pose_invert(&h.aim), &wp), wp));
                }
            }
        }
        let watch_hit = if watch_grab.is_some() { None } else { watch_hit };
        if watch_hit.is_some() && watch_peek.is_some() {
            watch_peek = Some(Instant::now());
        }
        // The pointer hand on the mini watch: (hit distance, trigger, aim); a
        // trigger press peeks at the full watch.
        let mini_hit = match (&mini_pose, pointer_hand) {
            (Some(mp), Some(h)) => raycast(&h.aim, mp, mini_panel.size_m).map(|(_, _, t)| (t, h.select, h.aim)),
            _ => None,
        };
        match mini_hit {
            Some((_, sel, _)) => {
                if sel && !mini_select_prev {
                    watch_peek = Some(Instant::now());
                    pulse(&session, &haptic_action, pointer_path, 0.3, 20);
                    audio.tab();
                }
                mini_select_prev = sel;
            }
            None => mini_select_prev = false,
        }
        let watch_busy = watch_hit.is_some() || watch_grab.is_some() || mini_hit.is_some();
        let watch_active = watch_pose.is_some();
        let mini_active = mini_pose.is_some();
        if let Some(mp) = mini_pose {
            mini_panel.pose = mp;
            render_panel(
                &mut mini_panel, &device, render_pass, cmd, cmd_pool, queue, fence,
                true, None, (0.0, 0.0), start.elapsed().as_secs_f64(),
                |ctx| ui::build_watch_mini(ctx, &st, mini_hit.is_some()),
            )?;
        }
        if let Some(wp) = watch_pose {
            watch_panel.pose = wp;
            let ptr = watch_hit.map(|(u, v, _, d, _)| (u, v, d));
            render_panel(
                &mut watch_panel, &device, render_pass, cmd, cmd_pool, queue, fence,
                true, ptr, (0.0, 0.0), start.elapsed().as_secs_f64(),
                |ctx| {
                    ui::build_watch(ctx, &mut st);
                    ui::interaction_pass(ctx, &mut st);
                },
            )?;
        }
        let wr = std::mem::take(&mut st.wrist_req);
        if wr.open || wr.dismiss || wr.older || wr.newer {
            photos.wrist_apply(wr, hmd.as_ref());
        }
        if st.watch_menu_request {
            st.watch_menu_request = false;
            visible = !visible;
            if visible {
                recenter = true;
                summon_at = Some(Instant::now());
            }
        }

        // --- Gaming mode: requests, routing, rumble, docking -----------------
        if let Some(on) = st.game_mode_request.take() {
            game.set_enabled(on);
            st.game_mode = game.enabled;
            if on {
                // A gamepad session has no use for the VR keyboard.
                if desktop.keyboard_visible() {
                    desktop.toggle_keyboard();
                }
                desktop.set_dock_mode(game.dock, hmd.as_ref());
                if game.pad_ok() {
                    st.flash(format!("Gaming mode · {} · pad plugged in", game.profile_name()));
                } else {
                    toasts.push(
                        toast::Toast::new(toast::Kind::Warning, "Gaming mode without a pad", game.error.clone().unwrap_or_default()).secs(6.0),
                    );
                }
                log::info!("gaming: on (profile '{}', dock {})", game.profile_name(), game.dock.as_str());
            } else {
                desktop.set_dock_mode(desktop::DockMode::World, hmd.as_ref());
                st.watch_game_menu = false;
                st.flash("Gaming mode off");
                log::info!("gaming: off");
            }
            audio.tab();
        }
        if let Some(m) = st.game_dock_request.take() {
            game.dock = m;
            st.game_dock = m;
            if game.enabled {
                desktop.set_dock_mode(m, hmd.as_ref());
            }
            st.flash(format!("Screens · {}", m.label()));
            overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
        }
        if st.game_pointer_request {
            st.game_pointer_request = false;
            game.toggle_pointer(1 - wh);
        }
        if st.game_guide_request {
            st.game_guide_request = false;
            game.guide_request = true;
        }
        if let Some(i) = st.game_profile_select.take() {
            game.select_profile(i);
            st.game_profile = game.profile_name().to_string();
            st.flash(format!("Profile · {}", st.game_profile));
            overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
        }
        if st.game_profiles_reload {
            st.game_profiles_reload = false;
            game.reload_profiles();
            st.game_profiles = game.profile_names();
            st.game_profile = game.profile_name().to_string();
            st.flash(format!("{} profiles loaded", st.game_profiles.len()));
        }
        let (own_changed, profiles_changed) = match &config_watch {
            Some(w) => (w.changed(0), w.changed(1)),
            None if profiles_check_at.elapsed().as_secs_f32() > 2.0 => {
                profiles_check_at = Instant::now();
                let (o, p) = (monadeck_core::bindings::own::dir_mtime(), monadeck_core::gamepad_profiles::dir_mtime());
                let changed = (o != own_mtime, p != profiles_mtime);
                (own_mtime, profiles_mtime) = (o, p);
                changed
            }
            None => (false, false),
        };
        if own_changed {
            st.binds.own_changed = true;
            st.binds.refresh_own();
        }
        if profiles_changed {
            game.reload_profiles();
            st.game_profiles = game.profile_names();
            st.game_profile = game.profile_name().to_string();
            log::info!("gaming: profiles changed on disk, {} loaded", st.game_profiles.len());
        }
        // The handheld size can change from the slider or from a resize gesture.
        if st.game_handheld_width != handheld_width_prev {
            desktop.handheld_width = st.game_handheld_width;
        } else {
            st.game_handheld_width = desktop.handheld_width;
        }
        handheld_width_prev = st.game_handheld_width;
        {
            // Roles: the watch hand (on the watch), pointers, and pad hands.
            let on_watch = {
                let mut w = [false; 2];
                w[1 - wh] = watch_busy;
                w
            };
            let on_screen = [0, 1].map(|i| hands.get(i).is_some_and(|h| h.active && desktop.aimed_at_screen(&h.aim)));
            let roles = game.route(&raw, on_screen, on_watch, visible, |code, down| desktop.key(code, down));
            for code in game.take_stale_keys() {
                desktop.key(code, false);
            }
            if game.enabled && !visible {
                for (i, h) in hands.iter_mut().enumerate().take(2) {
                    if roles[i] == gamemode::Role::Pad {
                        h.active = false;
                    }
                }
            }
            st.game_pointer = game.pointer;
            if st.game_profile != game.profile_name() {
                st.game_profile = game.profile_name().to_string();
            }
            st.game_pad_ok = game.pad_ok();
            st.game_pad_error = game.error.clone();
            // Rumble → haptics: re-armed every 25 ms while a motor is on.
            if game.enabled && game.rumble.is_on() && rumble_pulse_at.is_none_or(|t| t.elapsed().as_millis() >= 25) {
                rumble_pulse_at = Some(Instant::now());
                if game.rumble.strong > 0.01 {
                    pulse(&session, &haptic_action, left_path, game.rumble.strong.min(1.0), 30);
                }
                if game.rumble.weak > 0.01 {
                    pulse(&session, &haptic_action, right_path, game.rumble.weak.min(1.0), 30);
                }
            }
            let dt = dock_tick_prev.elapsed().as_secs_f32();
            dock_tick_prev = Instant::now();
            desktop.dock_tick(hmd.as_ref(), grips, dt);
        }
        if st.watch_timer_request {
            st.watch_timer_request = false;
            st.nav = ui::Nav::System;
            st.system_tab = ui::SystemTab::Timer;
            st.show_splash = false;
            if !visible {
                visible = true;
                recenter = true;
                summon_at = Some(Instant::now());
            }
        }
        // Hide every shown screen / bring the same set back: Monadeck's own
        // binding (double left B by default). Not for a hand turned into a
        // gamepad; on a screen, only if the mouse doesn't use its button (the
        // evaluator sees to that).
        let screens = [0, 1].into_iter().any(|hi| {
            let bhand = if hi == 0 { monadeck_core::bindings::Hand::Left } else { monadeck_core::bindings::Hand::Right };
            own_act.has(bhand, monadeck_core::bindings::own::SCREENS) && hands.get(hi).is_some_and(|h| h.active)
        });
        if screens && !screens_prev {
            match desktop.toggle_all(hmd.as_ref(), st.recenter_on_toggle) {
                desktop::ToggleAll::Hidden(n) => {
                    log::info!("desktop: screens binding hid {n} item(s)");
                    audio.tab();
                }
                desktop::ToggleAll::Shown(n) => {
                    log::info!("desktop: screens binding restored {n} item(s)");
                    audio.tab();
                }
                desktop::ToggleAll::Nothing => {
                    toasts.push(toast::Toast::new(toast::Kind::Info, "No screen selected", "Show screens from the watch or the bottom bar").secs(2.5));
                }
            }
        }
        screens_prev = screens;

        // Watch buttons must work with the dashboard dismissed, so these
        // requests drain here rather than in the visible-only path below.
        if st.keyboard_toggle_request {
            st.keyboard_toggle_request = false;
            desktop.toggle_keyboard();
        }
        if let Some(i) = st.desktop_bar_toggle.take() {
            desktop.toggle_bar(i);
        }
        if st.recenter_playspace_request {
            st.recenter_playspace_request = false;
            monado.recenter();
            st.flash("Playspace recentred");
        }
        drain_sounds(&mut st, &audio);
        // Desktop layouts: create / overwrite / apply / delete.
        let mut layouts_dirty = false;
        if let Some(name) = st.layout_create.take() {
            layouts.upsert(desktop.snapshot(name.clone(), hmd.as_ref()));
            st.flash(format!("Layout “{name}” saved"));
            layouts.last_used = Some(name);
            layouts_dirty = true;
        }
        if let Some(i) = st.layout_overwrite.take() {
            if let Some(name) = layouts.layouts.get(i).map(|l| l.name.clone()) {
                let follow = layouts.layouts[i].recenter_on_toggle;
                let mut snap = desktop.snapshot(name.clone(), hmd.as_ref());
                snap.recenter_on_toggle = follow;
                layouts.upsert(snap);
                st.flash(format!("Saved over “{name}”"));
                layouts.last_used = Some(name);
                layouts_dirty = true;
            }
        }
        if let Some(i) = st.layout_apply.take() {
            if let Some(l) = layouts.layouts.get(i).cloned() {
                st.flash(format!("Layout “{}” applied", l.name));
                desktop.apply(&l);
                layouts.last_used = Some(l.name);
                layouts_dirty = true;
            }
        }
        if let Some(i) = st.layout_delete.take() {
            if let Some(l) = layouts.layouts.get(i) {
                st.flash(format!("Layout “{}” deleted", l.name));
            }
            layouts.remove(i);
            layouts_dirty = true;
        }
        if let Some((i, name)) = st.layout_renamed.take() {
            st.flash(format!("Renamed to “{name}”"));
            layouts.rename(i, name);
            layouts_dirty = true;
        }
        if let Some((i, d)) = st.layout_move.take() {
            layouts_dirty |= layouts.move_by(i, d);
        }
        if let Some((i, f)) = st.layout_follow_toggle.take() {
            if let Some(l) = layouts.layouts.get_mut(i) {
                l.recenter_on_toggle = f;
                layouts_dirty = true;
                let msg = if f { format!("“{}” follows your head", l.name) } else { format!("“{}” keeps its place", l.name) };
                st.flash(msg);
            }
        }
        if st.layout_cycle_request {
            st.layout_cycle_request = false;
            if !layouts.layouts.is_empty() {
                let cur = layouts.last_used.as_ref().and_then(|n| layouts.layouts.iter().position(|l| &l.name == n));
                let next = cur.map_or(0, |c| (c + 1) % layouts.layouts.len());
                let l = layouts.layouts[next].clone();
                st.flash(format!("Layout “{}”", l.name));
                desktop.apply(&l);
                layouts.last_used = Some(l.name);
                monadeck_core::desktop_layouts::save(&layouts);
                st.layout_active = layouts.last_used.clone();
            }
        }

        // Hidden: apply any finished refresh (rebuild while out of sight, so the
        // order is fresh on the next summon), drop input block, render only toasts.
        if !visible {
            // A confirmation raised while the dashboard is away becomes a short toast.
            if let Some((msg, _)) = st.flash.take() {
                toasts.push(toast::Toast::new(toast::Kind::Confirm, msg, ""));
            }
            if let Some(rx) = &refresh_rx {
                if let Ok(rows) = rx.try_recv() {
                    st.games = games::to_games(rows);
                    pad_fix_swept = false;
                    apply_user_meta(&mut st.games, &favorites, &uevr_games, &playtime, &collections);
                    st.selected = (!st.games.is_empty()).then_some(0);
                    last_used.clear();
                    refresh_rx = None;
                    if manual_refresh {
                        manual_refresh = false;
                        st.flash(format!("Library refreshed · {} games", st.games.len()));
                    }
                }
            }
            // Mirrored screens stay interactive while the dashboard is away.
            let p_in = photos.update_input(&hands, watch_busy.then_some(0.0));
            let d_in = desktop.update_input(&hands, if watch_busy { Some(0.0) } else { p_in.hit_t }, hmd.as_ref());
            photos.render(&device, render_pass, cmd, cmd_pool, queue, fence, start.elapsed().as_secs_f64(), &p_in.ptr)?;
            let d_ray = d_in.ray.or(p_in.ray).or(watch_hit.map(|(_, _, t, _, aim)| (aim, t))).or(mini_hit.map(|(t, _, aim)| (aim, t)));
            if let Some(g) = d_in.gesture {
                toasts.readout(g.title, g.body, g.pose);
            }
            let want_block = desktop.pointing() || p_in.ray.is_some() || game.enabled;
            if want_block != blocked_prev {
                monado.set_block(want_block);
                blocked_prev = want_block;
            }
            let kb_q = render_keyboard(&mut desktop, &mut kb_panel, d_in.keyboard_ptr, &device, render_pass, cmd, cmd_pool, queue, fence, start.elapsed().as_secs_f64(), &space)?;
            // Typing feedback: the click sound, a tick on the hand that pressed, and a
            // lighter one as the pointer slides onto another key.
            let kb_hand = desktop.keyboard.click_hand.take().or(d_in.keyboard_hand);
            if desktop.keyboard.clicked {
                desktop.keyboard.clicked = false;
                audio.key();
                if st.keyboard_haptics {
                    if let Some(h) = hands.get(kb_hand.unwrap_or(1)) {
                        pulse(&session, &haptic_action, h.path, 0.32, 14);
                    }
                }
            }
            for (i, hover) in d_in.keyboard_hover.iter().enumerate() {
                if *hover != kb_hover_prev[i] {
                    if let (Some(_), true, Some(h)) = (hover, st.keyboard_haptics, hands.get(i)) {
                        pulse(&session, &haptic_action, h.path, 0.12, 7);
                    }
                    kb_hover_prev[i] = *hover;
                }
            }
            let (island_qs, island_swap) = render_islands(&mut desktop, &mut island_panels, d_in.island_ptr, &mk_island, &device, render_pass, cmd, cmd_pool, queue, fence, start.elapsed().as_secs_f64(), &space)?;
            if let Some((from, to)) = island_swap {
                desktop.swap_screen(from, to);
                audio.tab();
            }
            let laser_alpha = screen_laser_alpha(desktop.pointing_screen(), &mut screen_laser_since);
            let laser_q = match (d_ray, hmd) {
                (Some((aim, t)), Some(h)) if laser_alpha > 0.0 => {
                    fill_laser(&mut laser, &device, cmd, queue, fence, laser_alpha)?;
                    Some(laser_quad(&laser, &space, &aim, t, &h))
                }
                _ => None,
            };
            let laser2_q = match (d_in.secondary_ray, hmd) {
                (Some((aim, t)), Some(h)) => {
                    fill_laser(&mut laser2, &device, cmd, queue, fence, 0.8)?;
                    Some(laser_quad(&laser2, &space, &aim, t, &h))
                }
                _ => None,
            };
            if let Some((_, _, _, _, near)) = &d_in.dock_hint {
                fill_laser(&mut marker, &device, cmd, queue, fence, if *near { 0.95 } else { 0.35 })?;
            }
            let dock_q = d_in.dock_hint.as_ref().map(|(p, h, _, _, _)| gfx::bar_quad(&marker, &space, *p, *h));
            let (screen_quads, screen_cyls) = desktop.screen_layers(&space);
            let watch_q = watch_active.then(|| quad_layer(&watch_panel, &space, true));
            let mini_q = mini_active.then(|| quad_layer(&mini_panel, &space, true));
            let (toast_q, popup_q);
            let mut layers: Vec<&xr::CompositionLayerBase<xr::Vulkan>> = Vec::new();
            if let Some(q) = &dim_q {
                layers.push(q);
            }
            if let Some(s) = &sky_layer {
                layers.push(s);
            }
            if let Some(q) = &world3d_q {
                layers.push(q);
            }
            // The launch popup sits beneath everything of ours: screens, the
            // keyboard, photos and the watch all cover it.
            if popup_active {
                popup_q = quad_layer(&launch_panel, &space, true);
                layers.push(&popup_q);
            }
            for q in &screen_quads {
                layers.push(q);
            }
            for c in &screen_cyls {
                layers.push(c);
            }
            for q in &island_qs {
                layers.push(q);
            }
            if let Some(q) = &dock_q {
                layers.push(q);
            }
            if let Some(q) = &kb_q {
                layers.push(q);
            }
            let photo_qs = photos.layers(&space);
            for q in &photo_qs {
                layers.push(q);
            }
            if let Some(q) = &hands3d_q {
                layers.push(q);
            }
            if toast_active {
                toast_q = quad_layer(&toast_panel, &space, true);
                layers.push(&toast_q);
            }
            if let Some(q) = &watch_q {
                layers.push(q);
            }
            if let Some(q) = &mini_q {
                layers.push(q);
            }
            if let Some(q) = &laser_q {
                layers.push(q);
            }
            if let Some(q) = &laser2_q {
                layers.push(q);
            }
            frame_stream.end(time, blend_mode, &layers)?;
            continue;
        }

        // Reflect the running game into the UI each frame.
        st.running_index = running_game(&st.games, running.as_deref(), running_id.as_deref());
        st.running_name = running.clone();

        // Comfort knobs (live): distance, size, curvature. The dashboard is a
        // head-centred cylinder, so distance = anchor placement, the cylinder
        // radius `r = dist * curve` (bigger = flatter while the surface stays at
        // `dist`), and `scale` multiplies every panel's metric size + gaps.
        let dist = st.panel_dist.clamp(0.7, 3.0);
        let scale = st.panel_scale.clamp(0.6, 1.6);
        let r = dist * st.panel_curve.clamp(1.0, 4.0);
        let main_w = MAIN_W * scale;
        let main_h = MAIN_H * scale;
        let rail_w = RAIL_W * scale;
        let rail_h = RAIL_H * scale;
        let bottom_w = BOTTOM_W * scale;
        let bottom_h = BOTTOM_H * scale;
        let gap_m = GAP * scale;
        // The rail sits a fixed *linear* gap left of the main arc; dividing by the
        // radius turns it into the right yaw angle, so flattening (bigger r) no
        // longer flings it sideways (GAP·r blow-up). `GAP*CURVE_RADIUS` keeps the
        // default look identical to the old fixed-angle gap.
        let rail_gap = GAP * CURVE_RADIUS * scale;
        let rail_yaw = main_w / (2.0 * r) + rail_gap / r + rail_w / (2.0 * (r - PANEL_FWD));
        let bottom_yoff = -(main_h / 2.0 + gap_m + bottom_h / 2.0);
        let rail_dx = -(main_w / 2.0 + gap_m + rail_w / 2.0);

        // Place the layout in front of the head on first show / on recenter.
        if recenter {
            if let Some(h) = hmd {
                anchor = front_pose(&h, dist, 0.0, 0.0, st.summon_tilt);
                // Tilted with a straight-enough head: exactly level.
                if st.panel_level {
                    anchor = level_within(&anchor, mathx::LEVEL_SNAP).unwrap_or(anchor);
                }
                recenter = false;
            }
        }
        // Flat poses (used by the quad fallback + render).
        main_panel.pose = anchor;
        main_panel.size_m = (main_w, main_h);
        rail_panel.pose = offset_pose(&anchor, rail_dx, 0.0, PANEL_FWD);
        rail_panel.size_m = (rail_w, rail_h);
        bottom_panel.pose = offset_pose(&anchor, 0.0, bottom_yoff, PANEL_FWD);
        bottom_panel.size_m = (bottom_w, bottom_h);
        // Curved placements on the shared cylinder (hit-test + layers).
        let main_l = cyl_layout(&anchor, r, r, 0.0, 0.0, main_w, main_h);
        let rail_l = cyl_layout(&anchor, r, r - PANEL_FWD, rail_yaw, 0.0, rail_w, rail_h);
        let bottom_l = cyl_layout(&anchor, r, r - PANEL_FWD, 0.0, bottom_yoff, bottom_w, bottom_h);

        // Bottom-bar clock (batteries were refreshed before the visibility gate).
        st.clock = chrono::Local::now().format("%-I:%M %p").to_string();

        // Summon fade-in (1 -> 0 over ~0.22 s).
        st.fade_in = summon_at.map_or(0.0, |t| (1.0 - t.elapsed().as_secs_f32() / 0.22).clamp(0.0, 1.0));

        // --- Input: laser hit-test across the 3 panels + grip-to-move --------
        let mut best: Option<Hit> = None;
        let mut scroll = (0.0f32, 0.0f32);
        let mut dash_zone = false;
        // Per hand: its ray is on the dashboard (not free to draw a boundary).
        let mut on_dash = [false; 2];
        if focused {
            // Continue an in-progress grab — moves the whole layout anchor.
            if let Some((hand_i, offset)) = grab {
                let (path, aim) = if hand_i == 0 { (left_path, &aim_left) } else { (right_path, &aim_right) };
                let grip = grab_action.state(&session, path)?.current_state;
                if grip < GRAB_RELEASE {
                    grab = None;
                } else if let Some(p) = locate_pose(aim, &space, time) {
                    anchor = pose_compose(&p, &offset);
                    if st.panel_level {
                        let snapped;
                        (anchor, snapped) = grab_level.apply(anchor);
                        if snapped {
                            pulse(&session, &haptic_action, path, 0.2, 8);
                        }
                    }
                }
            }

            if grab.is_none() {
                for (idx, (aim, path)) in [(&aim_left, left_path), (&aim_right, right_path)].into_iter().enumerate() {
                    let Some(p) = locate_pose(aim, &space, time) else { continue };
                    let candidates = if curved {
                        [
                            (PanelId::Main, raycast_cylinder(&p, &main_l.pose, main_l.radius, main_l.central_angle, main_l.height)),
                            (PanelId::Rail, raycast_cylinder(&p, &rail_l.pose, rail_l.radius, rail_l.central_angle, rail_l.height)),
                            (PanelId::Bottom, raycast_cylinder(&p, &bottom_l.pose, bottom_l.radius, bottom_l.central_angle, bottom_l.height)),
                        ]
                    } else {
                        [
                            (PanelId::Main, raycast(&p, &main_panel.pose, main_panel.size_m)),
                            (PanelId::Rail, raycast(&p, &rail_panel.pose, rail_panel.size_m)),
                            (PanelId::Bottom, raycast(&p, &bottom_panel.pose, bottom_panel.size_m)),
                        ]
                    };
                    let pointing = candidates.iter().any(|(_, h)| h.is_some());
                    // The whole dashboard band (panels + the gaps between them) is
                    // dashboard territory: nothing behind it gets the ray.
                    let zone_w = main_w + 2.0 * (gap_m + rail_w);
                    let zone_h = main_h + 2.0 * (gap_m + bottom_h);
                    let in_zone = if curved {
                        raycast_cylinder(&p, &main_l.pose, main_l.radius, (zone_w / main_l.radius).min(std::f32::consts::PI * 0.95), zone_h).is_some()
                    } else {
                        raycast(&p, &main_panel.pose, (zone_w, zone_h)).is_some()
                    };
                    dash_zone |= in_zone;
                    on_dash[idx] = pointing || in_zone;
                    // Grip while pointing at any panel grabs the whole layout.
                    let grip = grab_action.state(&session, path)?.current_state;
                    if grip > GRAB_START && pointing {
                        grab = Some((idx, pose_compose(&pose_invert(&p), &anchor)));
                        grab_level.start(&anchor);
                        best = None;
                        break;
                    }
                    let down = select_action.state(&session, path)?.current_state > 0.5;
                    for (panel, hit) in candidates {
                        if let Some((u, v, t)) = hit {
                            if best.map_or(true, |b| t < b.t) {
                                best = Some(Hit { panel, u, v, t, down, aim: p, path });
                            }
                        }
                    }
                }
                // Thumbstick scrolls only when pointing at the main panel.
                if let Some(h) = best {
                    if h.panel == PanelId::Main {
                        let s = scroll_action.state(&session, h.path)?.current_state;
                        scroll = deadzone(s.x, s.y);
                    }
                }
            }
        }

        // Mirrored screens: one closer than the dashboard takes the pointer. Not
        // while a dashboard grab is in progress (the grip would grab both).
        // The dashboard is always composited over the screens, so when the ray
        // hits it, it wins outright (max_t = 0 hides everything behind it).
        if watch_busy {
            best = None;
            scroll = (0.0, 0.0);
        }
        let block = best.is_some() || dash_zone || watch_busy;
        let p_in = if grab.is_some() { photos.update_input(&[], None) } else { photos.update_input(&hands, block.then_some(0.0)) };
        let d_in = if grab.is_some() {
            desktop.update_input(&[], None, hmd.as_ref())
        } else {
            desktop.update_input(&hands, if block { Some(0.0) } else { p_in.hit_t }, hmd.as_ref())
        };
        photos.render(&device, render_pass, cmd, cmd_pool, queue, fence, start.elapsed().as_secs_f64(), &p_in.ptr)?;
        let d_ray = d_in.ray.or(p_in.ray).or(watch_hit.map(|(_, _, t, _, aim)| (aim, t))).or(mini_hit.map(|(t, _, aim)| (aim, t)));
        if let Some(g) = d_in.gesture {
            toasts.readout(g.title, g.body, g.pose);
        }
        if let Some(h) = d_in.level_snap.and_then(|i| hands.get(i)) {
            pulse(&session, &haptic_action, h.path, 0.2, 8);
        }
        if d_ray.is_some() {
            best = None;
            scroll = (0.0, 0.0);
        }
        // Drawing a boundary: the trigger, off the dashboard and the screens,
        // drops corners (a click) and traces (held down).
        if let (true, Some(setup), Some(room)) = (boundary_drawing && focused, boundary_setup.as_mut(), room) {
            let busy = grab.is_some() || desktop.pointing() || p_in.ray.is_some() || watch_busy;
            let mut closed = false;
            for (hi, (aim, path)) in [(&aim_left, left_path), (&aim_right, right_path)].into_iter().enumerate() {
                let down = select_action.state(&session, path)?.current_state > 0.5;
                let at = locate_pose(aim, &space, time).filter(|_| !busy && !on_dash[hi]).map(|p| {
                    let q = pose_compose(&pose_invert(&room), &p);
                    [q.position.x, q.position.z]
                });
                match setup.feed(hi, down, at) {
                    Some(boundary::Event::Pressed) => pulse(&session, &haptic_action, path, 0.3, 12),
                    Some(boundary::Event::Corner | boundary::Event::Traced) => audio.tab(),
                    Some(boundary::Event::Closed) => closed = true,
                    None => {}
                }
            }
            if closed {
                match setup.save(st.models_stations_possible) {
                    Ok(()) => {
                        boundary_setup = None;
                        boundary_read = None;
                        st.flash("Boundary saved");
                    }
                    Err(e) => st.flash(e),
                }
            }
        }
        let kb_q = render_keyboard(&mut desktop, &mut kb_panel, d_in.keyboard_ptr, &device, render_pass, cmd, cmd_pool, queue, fence, start.elapsed().as_secs_f64(), &space)?;
        // Typing feedback: the click sound, a tick on the hand that pressed, and a
        // lighter one as the pointer slides onto another key.
        let kb_hand = desktop.keyboard.click_hand.take().or(d_in.keyboard_hand);
        if desktop.keyboard.clicked {
            desktop.keyboard.clicked = false;
            audio.key();
            if st.keyboard_haptics {
                if let Some(h) = hands.get(kb_hand.unwrap_or(1)) {
                    pulse(&session, &haptic_action, h.path, 0.32, 14);
                }
            }
        }
        for (i, hover) in d_in.keyboard_hover.iter().enumerate() {
            if *hover != kb_hover_prev[i] {
                if let (Some(_), true, Some(h)) = (hover, st.keyboard_haptics, hands.get(i)) {
                    pulse(&session, &haptic_action, h.path, 0.12, 7);
                }
                kb_hover_prev[i] = *hover;
            }
        }
        let (island_qs, island_swap) = render_islands(&mut desktop, &mut island_panels, d_in.island_ptr, &mk_island, &device, render_pass, cmd, cmd_pool, queue, fence, start.elapsed().as_secs_f64(), &space)?;
        if let Some((from, to)) = island_swap {
            desktop.swap_screen(from, to);
            audio.tab();
        }
        // Feed the Desktop page.
        st.desktop_rows = desktop.rows();
        st.desktop_status = desktop.status();
        st.desktop_hid_error = desktop.hid_error.clone();
        st.desktop_dmabuf = desktop.caps.dmabuf;
        st.desktop_shown = desktop.shown_count();
        st.desktop_ready = desktop.portal_ready();
        st.desktop_pending = desktop.portal_pending();
        st.keyboard_layout = desktop.keyboard.labels.layout_name();

        let main_ptr = best.filter(|h| h.panel == PanelId::Main).map(|h| (h.u, h.v, h.down));
        let rail_ptr = best.filter(|h| h.panel == PanelId::Rail).map(|h| (h.u, h.v, h.down));
        let bottom_ptr = best.filter(|h| h.panel == PanelId::Bottom).map(|h| (h.u, h.v, h.down));
        let laser_ray = best.map(|h| (h.aim, h.t)).or(d_ray);

        // Block the game's controller input while pointing at the dashboard
        // (or drawing a boundary: the trigger is ours).
        let want_block = best.is_some() || desktop.pointing() || p_in.ray.is_some() || game.enabled || boundary_drawing;
        if want_block != blocked_prev {
            monado.set_block(want_block);
            blocked_prev = want_block;
        }

        // --- Render the three panels ----------------------------------------
        let elapsed = start.elapsed().as_secs_f64();
        render_panel(&mut main_panel, &device, render_pass, cmd, cmd_pool, queue, fence, false, main_ptr, scroll, elapsed, |ctx| {
            ui::build_main(ctx, &mut st);
            ui::interaction_pass(ctx, &mut st);
        })?;
        render_panel(&mut rail_panel, &device, render_pass, cmd, cmd_pool, queue, fence, true, rail_ptr, (0.0, 0.0), elapsed, |ctx| {
            ui::build_rail(ctx, &mut st);
            ui::interaction_pass(ctx, &mut st);
        })?;
        render_panel(&mut bottom_panel, &device, render_pass, cmd, cmd_pool, queue, fence, true, bottom_ptr, (0.0, 0.0), elapsed, |ctx| {
            ui::build_bottom(ctx, &mut st);
            ui::interaction_pass(ctx, &mut st);
        })?;

        // --- Lazy art: upload finished decodes, request on-screen/selected --
        while let Some(res) = art.try_recv() {
            if let Some(g) = st.games.get_mut(res.index) {
                let key = format!("art-{}-{:?}", res.index, res.kind);
                *g.art_mut(res.kind) = match res.image {
                    Some(img) => games::ArtState::Ready(main_panel.ctx.load_texture(
                        key,
                        img,
                        egui::TextureOptions::LINEAR,
                    )),
                    None => games::ArtState::Missing,
                };
            }
        }
        let mut wants: Vec<(usize, games::ArtKind)> =
            st.visible_now.iter().map(|&i| (i, games::ArtKind::Cover)).collect();
        if let Some(i) = st.selected {
            wants.push((i, games::ArtKind::Cover));
            wants.push((i, games::ArtKind::Hero));
            wants.push((i, games::ArtKind::Logo));
        }
        if st.show_splash {
            if let Some(i) = st.running_index {
                wants.push((i, games::ArtKind::Cover));
                wants.push((i, games::ArtKind::Hero));
            }
        }
        for (i, kind) in wants {
            want_art(&mut st.games, i, kind, &art);
        }

        // --- Lazy-art LRU: evict the coldest textures past a cap ------------
        frame += 1;
        let mut used: HashSet<(usize, games::ArtKind)> =
            st.visible_now.iter().map(|&i| (i, games::ArtKind::Cover)).collect();
        if let Some(i) = st.selected {
            for k in games::ART_KINDS {
                used.insert((i, k));
            }
        }
        for key in &used {
            last_used.insert(*key, frame);
        }
        const ART_CAP: usize = 160;
        let mut ready: Vec<(u64, usize, games::ArtKind)> = Vec::new();
        for (gi, g) in st.games.iter().enumerate() {
            for k in games::ART_KINDS {
                if matches!(g.art(k), games::ArtState::Ready(_)) {
                    ready.push((*last_used.get(&(gi, k)).unwrap_or(&0), gi, k));
                }
            }
        }
        if ready.len() > ART_CAP {
            ready.sort_by_key(|&(lu, _, _)| lu); // coldest first
            for &(_, gi, k) in ready.iter().take(ready.len() - ART_CAP) {
                if !used.contains(&(gi, k)) {
                    *st.games[gi].art_mut(k) = games::ArtState::Idle;
                    last_used.remove(&(gi, k));
                }
            }
        }

        // --- Haptics: firm tick on click, light tick on hovering a new game --
        if let Some(h) = best {
            if h.down && !click_prev {
                pulse(&session, &haptic_action, h.path, 0.5, 28);
            }
            click_prev = h.down;
            if st.hovered_index.is_some() && st.hovered_index != hover_prev {
                pulse(&session, &haptic_action, h.path, 0.16, 9);
            }
        } else {
            click_prev = false;
        }
        hover_prev = st.hovered_index;

        // Full laser on the dashboard; on a mirrored screen it fades out after entry.
        let laser_alpha = if best.is_some() {
            screen_laser_since = None;
            1.0
        } else {
            screen_laser_alpha(desktop.pointing_screen(), &mut screen_laser_since)
        };
        if laser_ray.is_some() && laser_alpha > 0.0 {
            fill_laser(&mut laser, &device, cmd, queue, fence, laser_alpha)?;
        }

        // All three panels as curved cylinder segments (rail + bottom alpha so
        // they float as rounded cards); quad fallback if no cylinder support.
        // Declared out here so each layer outlives the pointer vec.
        let (main_cyl, rail_cyl, bottom_cyl);
        let (main_quad, rail_quad, bottom_quad);
        let laser_q = match (laser_ray, hmd) {
            (Some((aim, t)), Some(h)) if laser_alpha > 0.0 => Some(laser_quad(&laser, &space, &aim, t, &h)),
            _ => None,
        };
        let laser2_q = match (d_in.secondary_ray, hmd) {
            (Some((aim, t)), Some(h)) => {
                fill_laser(&mut laser2, &device, cmd, queue, fence, 0.8)?;
                Some(laser_quad(&laser2, &space, &aim, t, &h))
            }
            _ => None,
        };
        if let Some((_, _, _, _, near)) = &d_in.dock_hint {
            fill_laser(&mut marker, &device, cmd, queue, fence, if *near { 0.95 } else { 0.35 })?;
        }
        let dock_q = d_in.dock_hint.as_ref().map(|(p, h, _, _, _)| gfx::bar_quad(&marker, &space, *p, *h));
        let (screen_quads, screen_cyls) = desktop.screen_layers(&space);
        let popup_q;
        let mut layers: Vec<&xr::CompositionLayerBase<xr::Vulkan>> = Vec::new();
        // Under everything of ours: only the game darkens.
        if let Some(q) = &dim_q {
            layers.push(q);
        }
        if let Some(s) = &sky_layer {
            layers.push(s);
        }
        // The world's models sit beneath every panel; the hands above them.
        if let Some(q) = &world3d_q {
            layers.push(q);
        }
        // Beneath the dashboard and the screens (see the hidden path).
        if popup_active {
            popup_q = quad_layer(&launch_panel, &space, true);
            layers.push(&popup_q);
        }
        // Screens first: they sit behind the dashboard in the composite.
        for q in &screen_quads {
            layers.push(q);
        }
        for c in &screen_cyls {
            layers.push(c);
        }
        for q in &island_qs {
            layers.push(q);
        }
        if let Some(q) = &dock_q {
            layers.push(q);
        }
        if let Some(q) = &kb_q {
            layers.push(q);
        }
        let photo_qs = photos.layers(&space);
        for q in &photo_qs {
            layers.push(q);
        }
        if curved {
            main_cyl = cylinder_layer(&main_panel, &space, &main_l, false);
            rail_cyl = cylinder_layer(&rail_panel, &space, &rail_l, true);
            bottom_cyl = cylinder_layer(&bottom_panel, &space, &bottom_l, true);
            layers.push(&main_cyl);
            layers.push(&rail_cyl);
            layers.push(&bottom_cyl);
        } else {
            main_quad = quad_layer(&main_panel, &space, false);
            rail_quad = quad_layer(&rail_panel, &space, true);
            bottom_quad = quad_layer(&bottom_panel, &space, true);
            layers.push(&main_quad);
            layers.push(&rail_quad);
            layers.push(&bottom_quad);
        }
        if let Some(q) = &hands3d_q {
            layers.push(q);
        }
        let toast_q;
        if toast_active {
            toast_q = quad_layer(&toast_panel, &space, true);
            layers.push(&toast_q);
        }
        let watch_q = watch_active.then(|| quad_layer(&watch_panel, &space, true));
        let mini_q = mini_active.then(|| quad_layer(&mini_panel, &space, true));
        if let Some(q) = &watch_q {
            layers.push(q);
        }
        if let Some(q) = &mini_q {
            layers.push(q);
        }
        if let Some(q) = &laser_q {
            layers.push(q);
        }
        if let Some(q) = &laser2_q {
            layers.push(q);
        }
        frame_stream.end(time, blend_mode, &layers)?;

        // --- Drain UI actions -----------------------------------------------
        if let Some(i) = st.launch_request.take() {
            let mut launched = false;
            if let Some(g) = st.games.get(i) {
                // UEVR injection needs a Proton prefix. A non-Steam shortcut only gets
                // one after it's been launched once through Steam (with Proton forced),
                // so without it protontricks silently no-ops. Detect + warn instead of
                // pretending to launch.
                let uevr_blocked = g.uevr && {
                    let appid = g.shortcut_id.as_deref().or(g.app_id.as_deref());
                    !appid.is_some_and(monadeck_core::steam::has_proton_prefix)
                };
                if uevr_blocked {
                    toasts.push(toast::Toast::new(
                        toast::Kind::Warning,
                        "Launch it in Steam first",
                        format!(
                            "{} has no Proton prefix yet. Force Proton in its Steam properties and run \
                             it once, then VR Mod will work.",
                            g.name
                        ),
                    ));
                    st.sound_tab = true;
                } else {
                    // A VR game must not read gaming mode's pad as a gamepad of its
                    // own: make sure its per-game fix is in place before it starts.
                    let seen_in_vr = g.cover_id.as_ref().is_some_and(|id| learned_vr.contains(id));
                    let is_vr = g.vr || seen_in_vr;
                    if seen_in_vr && st.game_hide_pad && !g.pad_hidden_by_options {
                        if let Some(id) = &g.cover_id {
                            let r = monadeck_core::vr_games::install_pad_fix(id, &g.name);
                            log::info!("vr: pad fix for '{}' ({id}): {r:?}", g.name);
                        }
                    }
                    let prefix_before = g.cover_id.as_deref().and_then(monadeck_core::steam::prefix_version);
                    if g.uevr {
                        launch_uevr(g, st.uevr_delay);
                    } else {
                        launch_game(g);
                    }
                    // Follow it: process up / died / died on a Proton prefix upgrade.
                    launch_track = match (&g.cover_id, steam_game_id(g)) {
                        (Some(id), Some(game_id)) => {
                            proc_watch.watch(Some(id.clone()));
                            Some(launch::Tracked::new(g.name.clone(), id.clone(), game_id, is_vr, g.uevr, prefix_before))
                        }
                        _ => {
                            proc_watch.watch(None);
                            None
                        }
                    };
                    // A remap profile made for this game takes over.
                    if let Some(p) = game.auto_select(&g.name) {
                        log::info!("gaming: profile '{p}' picked for '{}'", g.name);
                    }
                    audio.launch();
                    st.click_pulse = false; // the launch chime is the click
                    // Hand off to the standalone launch popup (SteamVR-style): close
                    // the dashboard and put a "now starting" card in front of the
                    // head. Assigning `launch_popup` replaces any popup already showing,
                    // so launching another game just takes its place (no stacking).
                    // The tracker dismisses it when the game is up or has died; the
                    // 60 s fallback (plus the injection wait for a UEVR game) only
                    // exists so it can never stick.
                    let extra = if g.uevr { st.uevr_delay as u64 } else { 0 };
                    launch_popup = Some(LaunchPopup::open(g.name.clone(), g.cover_id.clone(), g.uevr, extra, hmd.as_ref()));
                    visible = false;
                    launched = true;
                }
            }
            // Optimistically mark it "now" so it's at the top when you return
            // (a real re-scan confirms it when the game starts/stops). Only when we
            // actually launched — a blocked UEVR warning shouldn't reorder anything.
            if launched {
                if let Some(g) = st.games.get_mut(i) {
                    g.last_played = Some(now_unix());
                }
                resort_recency(&mut st);
                last_used.clear();
            }
        }
        drain_sounds(&mut st, &audio);
        // Settings changed on a page (or over OSC): apply live + persist. The
        // whole config is compared, so a new setting can't be left out of the
        // save; the watch's spot and size follow gestures and are saved when
        // they're let go, so they don't count here.
        let settings_now = {
            let mut c = overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale);
            (c.watch_offset, c.watch_offset_gloves, c.watch_offset_right, c.watch_offset_right_gloves) = (None, None, None, None);
            c.watch_scale = 1.0;
            c
        };
        if settings_prev.is_none() {
            settings_prev = Some(settings_now.clone());
        }
        if settings_prev.as_ref() != Some(&settings_now) {
            audio.set_enabled(st.audio_enabled);
            audio.set_volume(st.audio_volume);
            desktop.set_width(st.screen_width_m);
            desktop.gaze_pause = st.gaze_pause;
            desktop.restore_tilt = st.screen_restore_tilt;
            desktop.level = st.screen_level;
            desktop.set_capture_limits(st.capture_max_fps, st.capture_max_height);
            desktop.keyboard.scale = st.keyboard_scale.clamp(0.5, 2.0);
            desktop.scroll_speed = st.scroll_speed;
            desktop.drag_threshold_px = st.drag_threshold_px as f64;
            desktop.set_defaults(st.screen_curve, st.screen_opacity);
            desktop.spawn_dist = st.screen_spawn_dist;
            desktop.tint = desktop::screen_tint(st.screen_brightness, st.screen_warmth);
            game.rumble_enabled = st.game_rumble;
            if st.game_hide_pad != hide_pad_prev {
                hide_pad_prev = st.game_hide_pad;
                if st.game_hide_pad {
                    pad_fix_swept = false; // sweep the library again below
                } else {
                    let n = monadeck_core::vr_games::remove_all_pad_fixes();
                    st.flash(format!("Pad fix removed from {n} VR games"));
                }
            }
            settings_prev = Some(settings_now);
            overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
        }
        // Per-game playspace edits (from the Playspace tab) -> persist. The
        // effective offset is pushed to libmonado at the top of the loop (which
        // also runs while hidden), so global edits land there too.
        if st.ps_game_save_request {
            st.ps_game_save_request = false;
            if let Some(cid) = &running_cover {
                ps_overrides.insert(
                    cid.clone(),
                    [st.ps_game_x, st.ps_game_y, st.ps_game_z, st.ps_game_yaw],
                );
                monadeck_core::playspace_overrides::save(&ps_overrides);
                st.ps_game_override = true;
            }
        }
        if st.ps_game_clear_request {
            st.ps_game_clear_request = false;
            if let Some(cid) = &running_cover {
                ps_overrides.remove(cid);
                monadeck_core::playspace_overrides::save(&ps_overrides);
            }
            st.ps_game_override = false;
        }
        // Changing the distance re-places the dashboard in front of you.
        if st.panel_dist != panel_dist_prev {
            panel_dist_prev = st.panel_dist;
            recenter = true;
        }
        if std::mem::take(&mut st.stop_request) {
            if let Some(app) = monado.running_app() {
                stop_game(&app);
                st.flash(format!("Stopping {app}…"));
            }
        }
        if let Some(i) = st.favorite_toggle_request.take() {
            if let Some(g) = st.games.get_mut(i) {
                g.is_favorite = !g.is_favorite;
                let msg = if g.is_favorite { "Added to favorites" } else { "Removed from favorites" };
                st.flash(msg);
                let g = &mut st.games[i];
                if let Some(id) = &g.cover_id {
                    if g.is_favorite {
                        favorites.insert(id.clone());
                    } else {
                        favorites.remove(id);
                    }
                }
                monadeck_core::favorites::save(&favorites);
            }
        }
        if let Some(i) = st.uevr_toggle_request.take() {
            if let Some(g) = st.games.get_mut(i) {
                g.uevr = !g.uevr;
                let msg = if g.uevr { format!("VR Mod on for {}", g.name) } else { format!("VR Mod off for {}", g.name) };
                st.flash(msg);
                let g = &mut st.games[i];
                if let Some(id) = &g.cover_id {
                    if g.uevr {
                        uevr_games.insert(id.clone());
                    } else {
                        uevr_games.remove(id);
                    }
                }
                monadeck_core::uevr::save_enabled(&uevr_games);
            }
        }
        // Collections: create / toggle the selected game's membership / delete.
        let mut cols_dirty = false;
        if let Some(name) = st.collection_create.take() {
            st.flash(format!("Collection “{name}” created"));
            collections.push(monadeck_core::collections::Collection { name, members: Vec::new() });
            cols_dirty = true;
        }
        if let Some(ci) = st.collection_toggle.take() {
            if let Some(id) = st.selected.and_then(|i| st.games.get(i)).and_then(|g| g.cover_id.clone()) {
                let was_in = collections.get(ci).is_some_and(|c| c.members.contains(&id));
                monadeck_core::collections::toggle_member(&mut collections, ci, &id);
                if let Some(c) = collections.get(ci) {
                    let msg = if was_in { format!("Removed from “{}”", c.name) } else { format!("Added to “{}”", c.name) };
                    st.flash(msg);
                }
                cols_dirty = true;
            }
        }
        if let Some(ci) = st.collection_delete.take() {
            if ci < collections.len() {
                let c = collections.remove(ci);
                st.flash(format!("Collection “{}” deleted", c.name));
                cols_dirty = true;
            }
        }
        if cols_dirty {
            monadeck_core::collections::save(&collections);
            st.collections = collections.iter().map(|c| c.name.clone()).collect();
            apply_user_meta(&mut st.games, &favorites, &uevr_games, &playtime, &collections);
        }
        st.binds.poll();
        if st.refresh_request {
            st.refresh_request = false;
            st.binds.scan();
            if refresh_rx.is_none() {
                refresh_rx = Some(games::spawn_scan());
                manual_refresh = true;
                st.flash("Refreshing library…");
            }
        }
        if st.recenter_request {
            st.recenter_request = false;
            recenter = true;
        }
        // Desktop page + bottom bar actions.
        if st.desktop_setup_request {
            st.desktop_setup_request = false;
            desktop.setup_screens();
        }
        if st.desktop_reselect_request {
            st.desktop_reselect_request = false;
            desktop.reselect();
        }
        if st.desktop_add_request {
            st.desktop_add_request = false;
            desktop.add_screens();
        }
        if st.desktop_cancel_request {
            st.desktop_cancel_request = false;
            desktop.cancel_request();
        }
        if let Some((i, d)) = st.desktop_move_request.take() {
            if desktop.move_order(i, d) {
                overlay_config_from(&st, &saved_shares, &desktop.order(), &ov_cfg.watch_timezones, &watch_offsets, &ov_cfg.skybox_path, watch_scale).save();
            }
        }
        if let Some((i, o)) = st.desktop_opacity_request.take() {
            desktop.set_screen_opacity(i, o);
        }

        if layouts_dirty {
            monadeck_core::desktop_layouts::save(&layouts);
            st.layout_active = layouts.last_used.clone();
            st.layouts = layouts.layouts.iter().map(|l| (l.name.clone(), l.screens.iter().filter(|s| s.shown).count())).collect();
            st.layout_follow = layouts.layouts.iter().map(|l| l.recenter_on_toggle).collect();
        }
        if let Some(id) = st.set_active_request.take() {
            monado.set_primary(id);
            if let Some(c) = st.monado_clients.iter().find(|c| c.id == id) {
                st.flash(format!("Now showing {}", c.name));
            }
        }
        if let Some(name) = st.kill_request.take() {
            stop_game(&name);
        }
    }
}

/// Laser opacity over a mirrored screen: full when the ray enters, gone after
/// `SCREEN_LASER_FADE` seconds, so it shows where you landed without covering
/// the desktop. Leaving (or switching screens) resets the fade.
const SCREEN_LASER_FADE: f32 = 2.0;
/// The blend mode an overlay submits its frames with: the see-through one when
/// the headset has it, whatever the order the runtime lists them in.
///
/// It says what is behind *everything*, and the runtime settles it across the
/// apps on screen. Monado goes by the app at the bottom, so ours counts only
/// while no game runs. WiVRn's goes opaque as soon as one visible app asks for
/// opaque, the overlay included, hidden dashboard or not: an AR app then loses
/// its passthrough to a black background. A VR game still gets its opaque,
/// since it asks for it itself.
fn overlay_blend_mode(modes: &[xr::EnvironmentBlendMode]) -> xr::EnvironmentBlendMode {
    modes
        .iter()
        .copied()
        .find(|m| *m == xr::EnvironmentBlendMode::ALPHA_BLEND)
        .or_else(|| modes.iter().copied().find(|m| *m == xr::EnvironmentBlendMode::ADDITIVE))
        .or_else(|| modes.first().copied())
        .unwrap_or(xr::EnvironmentBlendMode::OPAQUE)
}

fn screen_laser_alpha(screen: Option<usize>, since: &mut Option<(usize, Instant)>) -> f32 {
    match screen {
        None => {
            *since = None;
            1.0
        }
        Some(s) => {
            let entered = match *since {
                Some((prev, t)) if prev == s => t,
                _ => {
                    let now = Instant::now();
                    *since = Some((s, now));
                    now
                }
            };
            (1.0 - entered.elapsed().as_secs_f32() / SCREEN_LASER_FADE).clamp(0.0, 1.0)
        }
    }
}

/// Suggest a profile's bindings together with the Controller test's `extra`
/// ones; if the runtime refuses them together, the base ones alone (the test
/// page then shows less, and nothing else changes).
fn suggest_bindings(instance: &xr::Instance, profile: xr::Path, base: &[xr::Binding], extra: &[xr::Binding], name: &str) -> xr::Result<()> {
    if !extra.is_empty() {
        let all: Vec<xr::Binding> = base.iter().chain(extra).copied().collect();
        match instance.suggest_interaction_profile_bindings(profile, &all) {
            Ok(()) => return Ok(()),
            Err(e) => log::warn!("input: {name} test bindings refused ({e}); the Controller test shows less"),
        }
    }
    instance.suggest_interaction_profile_bindings(profile, base)
}

/// Render the VR keyboard onto its panel (when visible) and build its layer.
#[allow(clippy::too_many_arguments)]
fn render_keyboard<'a>(
    desktop: &mut desktop::DesktopViewer,
    panel: &'a mut gfx::PanelGfx,
    pointer: Option<(f32, f32, bool)>,
    device: &ash::Device,
    render_pass: vk::RenderPass,
    cmd: vk::CommandBuffer,
    cmd_pool: vk::CommandPool,
    queue: vk::Queue,
    fence: vk::Fence,
    elapsed: f64,
    space: &'a xr::Space,
) -> Result<Option<xr::CompositionLayerQuad<'a, xr::Vulkan>>> {
    if !desktop.keyboard.visible || !desktop.keyboard.placed {
        desktop.keyboard.clicked = false;
        // Shown again later: drawn afresh.
        desktop.keyboard.drawn = None;
        return Ok(None);
    }
    panel.pose = desktop.keyboard.pose;
    panel.size_m = desktop::keyboard::size_m_scaled(desktop.keyboard.scale);
    // Drawn only when the picture can change: the laser on it (or just off
    // it), a key state or label changing, egui animating. Otherwise the last
    // image stays up, and the frame doesn't wait on the GPU for it.
    let look = desktop.keyboard.look();
    let still = pointer.is_none() && panel.pointer_away() && !desktop.keyboard.repaint;
    if !still || desktop.keyboard.drawn != Some(look) {
        let kb = &mut desktop.keyboard;
        let again = render_panel(panel, device, render_pass, cmd, cmd_pool, queue, fence, true, pointer, (0.0, 0.0), elapsed, |ctx| {
            desktop::keyboard::build(ctx, kb)
        })?;
        desktop.keyboard.repaint = again;
        desktop.keyboard.drawn = Some(look);
    }
    desktop.flush_keyboard();
    if !desktop.keyboard.visible {
        return Ok(None);
    }
    Ok(Some(quad_layer(panel, space, true)))
}

/// Draw every visible screen-swap island (one panel per screen, created on
/// first use) and return their quads plus a requested swap (from, to).
#[allow(clippy::too_many_arguments)]
fn render_islands<'a>(
    desktop: &mut desktop::DesktopViewer,
    panels: &'a mut Vec<Option<gfx::PanelGfx>>,
    ptr: Option<(usize, f32, f32, bool)>,
    mk: &dyn Fn() -> Result<gfx::PanelGfx>,
    device: &ash::Device,
    render_pass: vk::RenderPass,
    cmd: vk::CommandBuffer,
    cmd_pool: vk::CommandPool,
    queue: vk::Queue,
    fence: vk::Fence,
    elapsed: f64,
    space: &'a xr::Space,
) -> Result<(Vec<xr::CompositionLayerQuad<'a, xr::Vulkan>>, Option<(usize, usize)>)> {
    let n = desktop.screen_count();
    if panels.len() < n {
        panels.resize_with(n, || None);
    }
    let items = desktop.island_items();
    let mut active = Vec::new();
    let mut swap = None;
    for si in 0..n {
        let alpha = desktop.island_alpha(si);
        if alpha <= 0.0 {
            continue;
        }
        if panels[si].is_none() {
            panels[si] = Some(mk()?);
        }
        let p = panels[si].as_mut().expect("island panel");
        let (pose, size) = desktop.island_pose(si);
        p.pose = pose;
        p.size_m = size;
        let pointer = ptr.filter(|(s, _, _, _)| *s == si).map(|(_, u, v, d)| (u, v, d));
        let mut picked = None;
        render_panel(p, device, render_pass, cmd, cmd_pool, queue, fence, true, pointer, (0.0, 0.0), elapsed, |ctx| {
            picked = desktop::island::build(ctx, &items, si, alpha);
        })?;
        if let Some(t) = picked {
            swap = Some((si, t));
        }
        active.push(si);
    }
    let panels: &'a Vec<Option<gfx::PanelGfx>> = panels;
    let quads = active.iter().map(|&si| quad_layer(panels[si].as_ref().expect("island panel"), space, true)).collect();
    Ok((quads, swap))
}

/// The persisted overlay preferences, from live UI state.
fn pose_to_arr(p: &xr::Posef) -> [f32; 7] {
    [p.position.x, p.position.y, p.position.z, p.orientation.x, p.orientation.y, p.orientation.z, p.orientation.w]
}

fn arr_to_pose(a: [f32; 7]) -> xr::Posef {
    xr::Posef {
        position: xr::Vector3f { x: a[0], y: a[1], z: a[2] },
        orientation: xr::Quaternionf { x: a[3], y: a[4], z: a[5], w: a[6] },
    }
}

/// The watch's wrist spot (relative to that hand's aim pose), one per wrist
/// and kind of device on it — `spots[hand][glove]`, hand 0 = left. Moving the
/// watch in one combination leaves the other three alone.
struct WatchOffsets {
    spots: [[xr::Posef; 2]; 2],
}

impl WatchOffsets {
    fn get(&self, hand: usize, glove: bool) -> &xr::Posef {
        &self.spots[hand][glove as usize]
    }

    fn get_mut(&mut self, hand: usize, glove: bool) -> &mut xr::Posef {
        &mut self.spots[hand][glove as usize]
    }

    fn label(hand: usize, glove: bool) -> String {
        format!("the {} {}", if hand == 1 { "right" } else { "left" }, if glove { "glove" } else { "controller" })
    }
}

/// Which hand wears the watch (0 = left, 1 = right) and whether that hand is
/// a glove right now.
fn watch_hand(st: &ui::LibState) -> (usize, bool) {
    if st.watch_right_hand { (1, st.gloves.1) } else { (0, st.gloves.0) }
}

fn overlay_config_from(
    st: &ui::LibState,
    shares: &desktop::SavedShares,
    screen_order: &[String],
    watch_timezones: &[String],
    watch: &WatchOffsets,
    skybox_path: &Option<String>,
    watch_scale: f32,
) -> monadeck_core::overlay_config::OverlayConfig {
    monadeck_core::overlay_config::OverlayConfig {
        audio_enabled: st.audio_enabled,
        audio_volume: st.audio_volume,
        summon_tilt: st.summon_tilt,
        panel_level: st.panel_level,
        panel_dist: st.panel_dist,
        panel_scale: st.panel_scale,
        panel_curve: st.panel_curve,
        playspace_x: st.playspace_x,
        playspace_y: st.playspace_y,
        playspace_z: st.playspace_z,
        playspace_yaw: st.playspace_yaw,
        uevr_delay: st.uevr_delay,
        freeze_delay_secs: st.freeze_delay_secs,
        screencast_token: shares.tokens.first().cloned(),
        screencast_tokens: shares.tokens.clone(),
        screencast_screens: shares.screens.clone(),
        screen_width_m: st.screen_width_m,
        screen_curve: st.screen_curve,
        screen_opacity: st.screen_opacity,
        screen_spawn_dist: st.screen_spawn_dist,
        screen_brightness: st.screen_brightness,
        screen_warmth: st.screen_warmth,
        mouse_b_middle: false,
        screen_order: screen_order.to_vec(),
        restore_layout: st.restore_layout,
        restore_layout_hidden: st.restore_layout_hidden,
        scroll_speed: st.scroll_speed,
        drag_threshold_px: st.drag_threshold_px,
        watch_enabled: st.watch_enabled,
        watch_timezones: watch_timezones.to_vec(),
        watch_24h: st.watch_24h,
        watch_locked: st.watch_locked,
        watch_right_hand: st.watch_right_hand,
        watch_offset: Some(pose_to_arr(watch.get(0, false))),
        watch_offset_gloves: Some(pose_to_arr(watch.get(0, true))),
        watch_offset_right: Some(pose_to_arr(watch.get(1, false))),
        watch_offset_right_gloves: Some(pose_to_arr(watch.get(1, true))),
        watch_scale,
        gaze_pause: st.gaze_pause,
        recenter_on_toggle: st.recenter_on_toggle,
        screen_restore_tilt: st.screen_restore_tilt,
        screen_level: st.screen_level,
        keyboard_scale: st.keyboard_scale,
        capture_max_fps: st.capture_max_fps,
        capture_max_height: st.capture_max_height,
        skybox_enabled: st.skybox_enabled,
        dim_game: st.dim_game,
        dim_strength: st.dim_strength,
        models_controllers: st.models_controllers,
        models_trackers: st.models_trackers,
        models_hands: st.models_hands,
        models_base_stations: st.models_base_stations,
        models_grid: st.models_grid,
        boundary_walls: st.boundary_walls,
        boundary_trackers: st.boundary_trackers,
        boundary_floor: st.boundary_floor,
        boundary_reach: st.boundary_reach,
        boundary_glow_head: st.boundary_glow_head,
        boundary_glow_hands: st.boundary_glow_hands,
        skybox_path: skybox_path.clone(),
        qr_detect: st.photo_qr_detect,
        qr_autodelete: st.photo_qr_autodelete,
        skip_wrist_photo: st.photo_skip_wrist,
        skip_wrist_qr: st.photo_skip_wrist_qr,
        cleanup_days: st.photo_cleanup_days.round() as i32,
        crop_margin: st.photo_crop_margin.round() as i32,
        photos_settings_imported: true,
        notifications_enabled: st.notif_enabled,
        notifications_xso: st.notif_xso,
        notifications_sound: st.notif_sound,
        notifications_volume: st.notif_volume,
        watch_buttons: st.watch_buttons.clone(),
        keyboard_auto: st.keyboard_auto,
        ps_drag_hands: st.ps_drag_hands.clone(),
        ps_drag_button: st.ps_drag_button.clone(),
        ps_drag_vertical: st.ps_drag_vertical,
        ps_drag_follow: st.ps_drag_follow,
        watch_mini: st.watch_mini,
        keyboard_haptics: st.keyboard_haptics,
        game_rumble: st.game_rumble,
        game_hide_pad_from_vr: st.game_hide_pad,
        game_dock: st.game_dock.as_str().to_string(),
        game_handheld_width: st.game_handheld_width,
        game_profile: Some(st.game_profile.clone()),
        osc_enabled: st.osc_enabled,
        osc_port: st.osc_port as u16,
        hold_pose_when_off: st.hold_pose_pref,
        estimate_hidden_trackers: st.estimation_pref,
        level_room: st.level_room_pref,
    }
}

/// Parse the watch's extra time zones (IANA ids) into (short label, zone);
/// bad names are skipped with a warning.
fn parse_zones(names: &[String]) -> Vec<(String, chrono_tz::Tz)> {
    names
        .iter()
        .filter_map(|n| match n.parse::<chrono_tz::Tz>() {
            Ok(tz) => Some((n.rsplit('/').next().unwrap_or(n).replace('_', " "), tz)),
            Err(_) => {
                log::warn!("watch: unknown time zone '{n}'");
                None
            }
        })
        .collect()
}

/// Play the sounds the UI asked for this frame. A confirmation chime or a
/// specific sound wins; otherwise any widget click gets the generic click, so
/// no button is ever silent.
fn drain_sounds(st: &mut ui::LibState, audio: &audio::Audio) {
    let mut played = false;
    if st.flash_sound {
        st.flash_sound = false;
        audio.confirm();
        played = true;
    }
    if st.sound_select {
        st.sound_select = false;
        audio.select();
        played = true;
    }
    if st.sound_tab {
        st.sound_tab = false;
        if !played {
            audio.tab();
        }
        played = true;
    }
    if st.click_pulse {
        st.click_pulse = false;
        if !played {
            audio.tab();
        }
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Re-sort the catalogue most-recently-played first (art moves with each entry,
/// so nothing reloads), keeping the same game selected by identity.
fn resort_recency(st: &mut ui::LibState) {
    let sel_id = st.selected.and_then(|i| st.games.get(i)).and_then(|g| g.cover_id.clone());
    st.games.sort_by(|a, b| {
        b.last_played
            .unwrap_or(0)
            .cmp(&a.last_played.unwrap_or(0))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    st.selected = sel_id.and_then(|id| st.games.iter().position(|g| g.cover_id.as_deref() == Some(id.as_str())));
}

/// Fire a haptic tick on a controller (`amplitude` 0..1, `millis` duration).
fn pulse(
    session: &xr::Session<xr::Vulkan>,
    haptic: &xr::Action<xr::Haptic>,
    hand: xr::Path,
    amplitude: f32,
    millis: u64,
) {
    let v = xr::HapticVibration::new()
        .amplitude(amplitude)
        .frequency(0.0)
        .duration(xr::Duration::from_nanos((millis * 1_000_000) as i64));
    let _ = haptic.apply_feedback(session, hand, &v);
}

/// Whether a catalogue game name and a libmonado client (OpenXR app) name refer
/// to the same game — loose, since the two don't always match exactly: case,
/// spaces and punctuation don't count ("BeatSaber" is "Beat Saber"), and one
/// may hold the other, as long as that's more than a few letters.
fn name_matches(game: &str, app: &str) -> bool {
    let (g, a) = (launch::fold(game), launch::fold(app));
    !g.is_empty() && !a.is_empty() && (g == a || (a.len() >= 4 && g.contains(&a)) || (g.len() >= 4 && a.contains(&g)))
}

/// The library game an XR client is: the one Steam launched it as (its
/// process says), else the one named like it.
fn running_game(games: &[games::LibGame], app: Option<&str>, steam_id: Option<&str>) -> Option<usize> {
    let app = app?;
    steam_id
        .and_then(|id| games.iter().position(|g| g.cover_id.as_deref() == Some(id)))
        .or_else(|| games.iter().position(|g| name_matches(&g.name, app)))
}

/// Best-effort "stop the running game". libmonado has no kill API, so we SIGTERM
/// processes whose command line matches the app's (sanitised) name. Imperfect —
/// a clean version needs the client PID exposed by libmonado.
fn stop_game(app: &str) {
    let name: String = app
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
        .collect();
    let name = name.trim();
    if name.len() < 3 {
        log::warn!("stop: app name '{app}' too short to match safely");
        return;
    }
    log::info!("stop: SIGTERM processes matching '{name}'");
    let _ = host::command("pkill")
        .arg("-TERM")
        .arg("-f")
        .arg(name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Request art for one slot if it hasn't been requested yet (Idle -> Pending),
/// or mark it Missing when the game has no art id.
fn want_art(games: &mut [games::LibGame], i: usize, kind: games::ArtKind, loader: &games::ArtLoader) {
    if !games[i].art(kind).is_idle() {
        return;
    }
    let cover_id = games[i].cover_id.clone();
    let slot = games[i].art_mut(kind);
    match cover_id {
        Some(id) => {
            *slot = games::ArtState::Pending;
            loader.request(i, kind, id);
        }
        None => *slot = games::ArtState::Missing,
    }
}

/// Apply a radial deadzone + rescale to a thumbstick reading, so a resting stick
/// reads zero and the live range stays full-throw.
fn deadzone(x: f32, y: f32) -> (f32, f32) {
    const DZ: f32 = 0.2;
    let mag = (x * x + y * y).sqrt();
    if mag < DZ {
        return (0.0, 0.0);
    }
    let scale = ((mag - DZ) / (1.0 - DZ)) / mag;
    (x * scale, y * scale)
}

/// The `steam://rungameid/` value for a game. Steam apps: id == appid.
/// Non-Steam shortcuts: the 64-bit game id `(appid << 32) | 0x02000000`.
fn steam_game_id(g: &games::LibGame) -> Option<String> {
    if let Some(id) = &g.app_id {
        Some(id.clone())
    } else {
        g.shortcut_id.as_ref().and_then(|s| s.parse::<u64>().ok()).map(|sid| ((sid << 32) | 0x0200_0000).to_string())
    }
}

/// Launch a game via `steam://rungameid/<id>` so the user's per-game launch
/// options (the VR wrapper) are honoured.
fn launch_game(g: &games::LibGame) {
    match steam_game_id(g) {
        Some(game_id) => launch_game_id(&game_id, &g.name),
        None => log::warn!("'{}' has no launch id — can't launch it", g.name),
    }
}

fn launch_game_id(game_id: &str, name: &str) {
    let uri = format!("steam://rungameid/{game_id}");
    log::info!("launching '{name}' via {uri}");
    let spawn = |bin: &str| {
        host::command(bin).arg(&uri).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    };
    if spawn("steam").is_err() {
        if let Err(e) = spawn("xdg-open") {
            log::warn!("failed to launch '{name}': {e}");
        }
    }
}

/// Launch a game through UEVR ("VR Mod") via the chihuahua injector under Proton.
/// Works for non-Steam shortcuts (exe + working dir from `shortcuts.vdf`) and
/// Proton Steam games (install dir probed for the shipping binary). Falls back to
/// a plain launch if the data is missing or the injector can't be spawned.
/// chihuahua is located by core (downloaded on first run; see `ensure_chihuahua`).
fn launch_uevr(g: &games::LibGame, delay: u32) {
    // protontricks `--appid`: the Steam appid for Steam games, or the non-Steam
    // shortcut's unsigned appid (which names its compatdata prefix) otherwise.
    let appid = g.shortcut_id.as_deref().or(g.app_id.as_deref());
    match (appid, g.start_dir.as_deref()) {
        (Some(appid), Some(start_dir)) => {
            // Steam games have no explicit exe here — the shipping binary is found
            // by probing `start_dir`; non-Steam shortcuts pass their launch exe.
            let exe = g.exe.as_deref().unwrap_or("");
            let opts = monadeck_core::uevr::LaunchOpts { delay, ..Default::default() };
            if let Err(e) = monadeck_core::uevr::launch(appid, exe, start_dir, &opts) {
                log::warn!("UEVR launch failed for '{}': {e} — falling back to a normal launch", g.name);
                launch_game(g);
            }
        }
        _ => {
            log::warn!("'{}' is flagged for UEVR but has no injectable launch path; launching normally", g.name);
            launch_game(g);
        }
    }
}

/// Create an overlay-flavoured `XrSession` by hand (the safe `openxr` wrapper
/// doesn't expose `XrSessionCreateInfoOverlayEXTX`).
unsafe fn create_overlay_session(
    instance: &xr::Instance,
    system: xr::SystemId,
    info: &xr::vulkan::SessionCreateInfo,
) -> std::result::Result<xr::sys::Session, xr::sys::Result> {
    use xr::sys::Handle;
    let overlay = xr::sys::SessionCreateInfoOverlayEXTX {
        ty: xr::sys::SessionCreateInfoOverlayEXTX::TYPE,
        next: std::ptr::null(),
        create_flags: xr::OverlaySessionCreateFlagsEXTX::EMPTY,
        // The compositor stacks overlay sessions by increasing placement. WayVR
        // (and monado-frame/nemurixr) use 5; sit above WayVR's background image so
        // the dashboard isn't hidden underneath it.
        session_layers_placement: 12,
    };
    let binding = xr::sys::GraphicsBindingVulkanKHR {
        ty: xr::sys::GraphicsBindingVulkanKHR::TYPE,
        next: (&raw const overlay).cast(),
        instance: info.instance,
        physical_device: info.physical_device,
        device: info.device,
        queue_family_index: info.queue_family_index,
        queue_index: info.queue_index,
    };
    let create_info = xr::sys::SessionCreateInfo {
        ty: xr::sys::SessionCreateInfo::TYPE,
        next: (&raw const binding).cast(),
        create_flags: xr::SessionCreateFlags::default(),
        system_id: system,
    };
    let mut out = xr::sys::Session::NULL;
    let r = (instance.fp().create_session)(instance.as_raw(), &raw const create_info, &raw mut out);
    if r.into_raw() >= 0 {
        Ok(out)
    } else {
        Err(r)
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use xr::EnvironmentBlendMode as Mode;

    #[test]
    fn the_overlay_asks_for_see_through_where_the_headset_has_it() {
        // WiVRn with passthrough lists opaque first.
        assert_eq!(overlay_blend_mode(&[Mode::OPAQUE, Mode::ALPHA_BLEND]), Mode::ALPHA_BLEND);
        assert_eq!(overlay_blend_mode(&[Mode::ALPHA_BLEND, Mode::OPAQUE]), Mode::ALPHA_BLEND);
        // See-through glasses.
        assert_eq!(overlay_blend_mode(&[Mode::ADDITIVE]), Mode::ADDITIVE);
        // A wired headset: nothing changes.
        assert_eq!(overlay_blend_mode(&[Mode::OPAQUE]), Mode::OPAQUE);
        assert_eq!(overlay_blend_mode(&[]), Mode::OPAQUE);
    }
}
