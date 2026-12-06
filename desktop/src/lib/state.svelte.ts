// Central reactive app state (Svelte 5 runes) + refresh helpers. Components read
// `app.*`; the page drives a poll loop that calls the refresh functions.
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import * as api from "./api";
import type {
  CapStatus,
  ClientInfo,
  DeviceInfo,
  FloorCalStatus,
  FreezeRecovery,
  MonadeckConfig,
  PreflightReport,
  RuntimeStatus,
  ServiceStatus,
  SurviveCalStatus,
  UevrStatus,
  UsbHeadset,
} from "./types";

export const app = $state({
  version: "",
  config: null as MonadeckConfig | null,
  service: {
    backend: "monado",
    available: false,
    running: false,
    connected: false,
    external: false,
    wivrn: null,
    exit_code: null,
    freeze_recovery: null,
    recovering: false,
    deliberate_stop: false,
  } as ServiceStatus,
  runtime: { openxr: "none", openvr: "none" } as RuntimeStatus,
  caps: "no_binary" as CapStatus,
  // Runtime prerequisite report (udev rules, pkexec). Null until first checked;
  // rarely changes, so it's fetched on load rather than polled.
  preflight: null as PreflightReport | null,
  // SteamVR floor-calibration status (steamvr_lh driver only). Null until first
  // checked; drives the "floor not calibrated" nudge and the Settings action.
  floorCal: null as FloorCalStatus | null,
  calibratingFloor: false,
  floorCalResult: null as null | { ok: boolean; msg: string },
  // SteamVR's lighthouse driver is installed (Monado's steamvr_lh loads it).
  // Null until checked.
  steamvr: null as boolean | null,
  // The one-click udev rules install (Environment › System readiness).
  installingUdev: false,
  udevResult: null as null | { ok: boolean; msg: string },
  // Libsurvive calibration (for the `survive` driver). Null until first checked.
  surviveCal: null as SurviveCalStatus | null,
  calibratingSurvive: false,
  surviveCalResult: null as null | { ok: boolean; msg: string },
  // Proton 11 / SLR4 OpenXR import. True until first checked (so the nudge doesn't
  // flash). Drives the "import not set" popup + the Environment settings card.
  importOpenxr: true,
  applyingProton: false,
  protonResult: null as null | { ok: boolean; msg: string },
  devices: [] as DeviceInfo[],
  clients: [] as ClientInfo[],
  busy: false,
  // Which built-in runtime is currently downloading/installing ("" = none).
  installing: "" as "" | "monado" | "xrizer",
  // Last install outcome, tagged by runtime so the UI shows it in the right
  // section (a Monado result must not render under xrizer).
  installResult: null as null | {
    kind: "monado" | "xrizer";
    ok: boolean;
    msg: string;
  },
  // Newer releases of the built-in runtimes in use (deck only). Null until
  // checked, or when the check couldn't run (offline).
  updates: null as import("./types").RuntimeUpdates | null,
  error: "" as string,
  // Set when the service stops without us asking (crash) — drives the toast.
  crash: null as { code: number | null } | null,
  // Set when the kwin freeze watch recovered the desktop from a cold-start HMD
  // adoption — drives the toast. Sticky until dismissed or the next start.
  freeze: null as FreezeRecovery | null,
  // UEVR ("VR Mod") tooling status + the chihuahua install action's progress.
  uevr: { protontricks: false, chihuahua: null } as UevrStatus,
  installingChihuahua: false,
  chihuahuaResult: null as null | { ok: boolean; msg: string },
});

// Crash detection: a running→stopped transition we didn't initiate.
let wasRunning = false;
let intendedStop = false;
// The freeze notice this window dismissed (the backend keeps the report until
// the next manual start), and when a successful recovery was first seen (it
// needs no action, so it clears itself).
let dismissedFreezeSeq = 0;
let freezeOkSince: { seq: number; at: number } | null = null;
const FREEZE_OK_LINGER_MS = 20000;

export function dismissFreeze() {
  if (app.freeze) dismissedFreezeSeq = app.freeze.seq;
  app.freeze = null;
}

// Take the stored config whenever it changes, from another window or from
// the back end itself. Each window keeps its own copy and saves it back whole,
// so a copy that missed a change would show what was there before, and undo
// the change with its next save: the Settings window, loaded at launch, kept
// Monado after the welcome had picked WiVRn. Our own saves are skipped, the
// copy here is already the one stored.
let watchingConfig = false;
async function watchConfig() {
  if (watchingConfig) return;
  watchingConfig = true;
  const me = getCurrentWindow().label;
  await listen<string>("monadeck:config", (e) => {
    if (e.payload !== me) refreshConfig();
  });
}

export async function loadInitial() {
  // Listening first: a change between the read below and then isn't missed.
  await watchConfig().catch(() => {});
  app.version = await api.appVersion();
  app.config = await api.getConfig();
  // First-run convenience: autodetect the monado prefix and xrizer dir if unset.
  if (app.config) {
    let changed = false;
    if (!app.config.monado_prefix) {
      const guess = await api.autodetectPrefix();
      if (guess) {
        app.config.monado_prefix = guess;
        changed = true;
      }
    }
    if (!app.config.xrizer_path) {
      const xr = await api.autodetectXrizer();
      if (xr) {
        app.config.xrizer_path = xr;
        changed = true;
      }
    }
    // WiVRn is autodetected at start time too; pinning the found path here just
    // makes the Settings field show where it lives.
    if (!app.config.wivrn_path_or_id) {
      const w = await api.autodetectWivrn();
      if (w) {
        app.config.wivrn_path_or_id = w;
        changed = true;
      }
    }
    if (changed) await api.setConfig($state.snapshot(app.config));
  }
  await refreshStatus();
  await refreshPreflight();
  await refreshFloorCal();
  await refreshSteamvr();
  await refreshSurviveCal();
  await refreshImportOpenxr();
  await refreshUevr();
}

// Re-check libsurvive calibration availability (survive-cli + a SteamVR DB to
// import). Cheap; called on load and after running a calibration.
export async function refreshSurviveCal() {
  try {
    app.surviveCal = await api.surviveCalStatus();
  } catch (e) {
    app.error = String(e);
  }
}

// Import SteamVR's lighthouse calibration into libsurvive (~1 min). The backend
// refuses while the service is running; callers also disable the button then.
export async function runSurviveCalibration() {
  app.calibratingSurvive = true;
  app.surviveCalResult = null;
  try {
    await api.runSurviveCalibration();
    app.surviveCalResult = { ok: true, msg: "Calibration imported into libsurvive" };
  } catch (e) {
    app.surviveCalResult = { ok: false, msg: String(e) };
  } finally {
    app.calibratingSurvive = false;
    await refreshSurviveCal();
  }
}

// Re-check the Proton 11 / SLR4 OpenXR-import var (session env or our
// environment.d file). Cheap; called on load, in the deck poll loop, and after
// writing the config file.
export async function refreshImportOpenxr() {
  try {
    app.importOpenxr = await api.importOpenxrStatus();
  } catch (e) {
    app.error = String(e);
  }
}

// Write the environment.d file that sets the import var session-wide (Proton 11 /
// SLR4). Takes effect after a reboot / re-login.
export async function applyImportOpenxr() {
  app.applyingProton = true;
  app.protonResult = null;
  try {
    await api.writeImportOpenxr();
    app.protonResult = { ok: true, msg: "Config written — reboot or re-login to apply." };
  } catch (e) {
    app.protonResult = { ok: false, msg: String(e) };
  } finally {
    app.applyingProton = false;
    await refreshImportOpenxr();
  }
}

// Re-check the SteamVR floor-calibration status. Cheap fs probe; called on load,
// in the deck poll loop (so the nudge clears if calibrated elsewhere), and after
// running a calibration.
export async function refreshFloorCal() {
  try {
    app.floorCal = await api.floorCalStatus();
  } catch (e) {
    app.error = String(e);
  }
}

// Set the floor, centre and forward direction. Without SteamVR when the runtime
// can report the headset's pose (needs VR running); otherwise SteamVR's vrcmd
// (needs the service stopped). Callers gate the button on the right state.
export async function runFloorCalibration() {
  app.calibratingFloor = true;
  app.floorCalResult = null;
  try {
    if (app.floorCal?.native) {
      const r = await api.runRoomSetup();
      app.floorCalResult = { ok: true, msg: roomSetupMessage(r) };
    } else {
      await api.runFloorCalibration();
      app.floorCalResult = { ok: true, msg: "Floor calibrated" };
    }
  } catch (e) {
    app.floorCalResult = { ok: false, msg: String(e) };
  } finally {
    app.calibratingFloor = false;
    await refreshFloorCal();
  }
}

function roomSetupMessage(r: import("./types").RoomResult): string {
  let msg = "Floor and center set.";
  if (r.previous_height !== null && r.moved !== null) {
    msg += ` The headset was ${(r.previous_height * 100).toFixed(1)} cm above the old floor, ${(r.moved * 100).toFixed(0)} cm from the old center.`;
  }
  if (!r.applied) msg += " Restart VR to apply it.";
  return msg;
}

export async function refreshSteamvr() {
  try {
    app.steamvr = await api.steamvrInstalled();
  } catch (e) {
    app.error = String(e);
  }
}

// Install our copy of the xr-hardware udev rules (pkexec prompt), then re-check.
export async function installUdevRules() {
  app.installingUdev = true;
  app.udevResult = null;
  try {
    await api.installUdevRules();
    app.udevResult = { ok: true, msg: "Udev rules installed." };
  } catch (e) {
    app.udevResult = { ok: false, msg: String(e) };
  } finally {
    app.installingUdev = false;
    await refreshPreflight();
  }
}

// Re-check UEVR tooling (protontricks + chihuahua). Cheap; called on load and
// after installing the injector.
export async function refreshUevr() {
  try {
    app.uevr = await api.uevrStatus();
  } catch (e) {
    app.error = String(e);
  }
}

// Download the chihuahua injector ahead of time (or re-download with `force`).
export async function installChihuahua(force = false) {
  app.installingChihuahua = true;
  app.chihuahuaResult = null;
  try {
    const path = await api.installChihuahua(force);
    app.chihuahuaResult = { ok: true, msg: `Ready: ${path}` };
    await refreshUevr();
  } catch (e) {
    app.chihuahuaResult = { ok: false, msg: String(e) };
  } finally {
    app.installingChihuahua = false;
  }
}

// Re-run the runtime prerequisite checks (udev rules, pkexec). Cheap; called on
// load and after the user may have installed something.
export async function refreshPreflight() {
  try {
    app.preflight = await api.preflightCheck();
  } catch (e) {
    app.error = String(e);
  }
}

// Re-pull config from the backend so changes made in the settings window (e.g.
// always-on-top, prefix) reach the deck window, which has its own state.
export async function refreshConfig() {
  app.config = await api.getConfig();
}

export async function refreshStatus() {
  try {
    app.service = await api.serviceStatus();
    app.runtime = await api.runtimeStatus();
    app.caps = await api.capabilitiesStatus();
    // The backend holds the freeze report for every window and every poll, so
    // the notice follows it live (pending → ok / failed) unless dismissed here.
    const f = app.service.freeze_recovery;
    if (f && f.seq !== dismissedFreezeSeq) {
      if (f.restart === "ok") {
        if (freezeOkSince?.seq !== f.seq) freezeOkSince = { seq: f.seq, at: Date.now() };
        if (Date.now() - freezeOkSince.at > FREEZE_OK_LINGER_MS) dismissedFreezeSeq = f.seq;
      }
      app.freeze = f.seq !== dismissedFreezeSeq ? f : null;
    } else {
      app.freeze = null;
    }
    // A freeze recovery that brought Monado back is not a crash: drop a crash
    // notice raised before the report reached this window.
    if (app.crash && (app.service.recovering || f?.restart === "ok")) app.crash = null;
    if (!wasRunning && app.service.running) intendedStop = false;
    // The service went from running to stopped — if nobody asked for it (the
    // Stop button here or in another window, or the freeze recovery), it
    // crashed or failed to bring up a system; surface a notice.
    if (wasRunning && !app.service.running) {
      const ours = intendedStop || app.service.deliberate_stop || app.service.recovering;
      if (!ours) app.crash = { code: app.service.exit_code };
      intendedStop = false;
    }
    wasRunning = app.service.running;
  } catch (e) {
    app.error = String(e);
  }
}

// Back off device polling while the service is up but returning nothing (e.g.
// no HMD): otherwise we'd call auto_connect() every poll and libmonado spams its
// connection-retry errors to stderr.
let deviceEmptyStreak = 0;
let deviceSkip = 0;

export async function refreshSnapshot() {
  if (!app.service.connected) {
    app.devices = [];
    app.clients = [];
    deviceEmptyStreak = 0;
    deviceSkip = 0;
    return;
  }
  if (deviceSkip > 0) {
    deviceSkip--;
    return;
  }
  try {
    const s = await api.getSnapshot();
    app.devices = s.devices;
    app.clients = s.clients;
    deviceEmptyStreak = s.devices.length === 0 ? deviceEmptyStreak + 1 : 0;
  } catch {
    app.devices = [];
    app.clients = [];
    deviceEmptyStreak++;
  }
  // After two empty/failed polls, drop to ~1 attempt every 4 cycles (~6s).
  if (deviceEmptyStreak >= 2) deviceSkip = 3;
}

export async function saveConfig() {
  if (!app.config) return;
  try {
    await api.setConfig($state.snapshot(app.config));
  } catch (e) {
    // e.g. switching backend while running is refused — re-pull the persisted
    // config so the UI reflects what actually stuck.
    app.error = String(e);
    await refreshConfig();
  }
}

// --- WiVRn -------------------------------------------------------------------

// Convenience: is the deck driving WiVRn right now?
export const isWivrn = () => app.config?.backend === "wivrn";

// Open pairing for a couple of minutes; the PIN then shows on the deck (it's
// also mirrored in `app.service.wivrn.pin` on the next poll).
export async function wivrnEnablePairing(minutes = 2) {
  app.error = "";
  try {
    const pin = await api.wivrnEnablePairing(minutes < 0 ? -1 : minutes * 60);
    if (!pin) app.error = "Pairing can't be enabled while a headset session is active.";
  } catch (e) {
    app.error = String(e);
  } finally {
    await refreshStatus();
  }
}

export async function wivrnDisablePairing() {
  try {
    await api.wivrnDisablePairing();
  } catch (e) {
    app.error = String(e);
  } finally {
    await refreshStatus();
  }
}

export async function wivrnDisconnect() {
  try {
    await api.wivrnDisconnect();
  } catch (e) {
    app.error = String(e);
  } finally {
    await refreshStatus();
  }
}

// What "Connect by USB" came to: the WiVRn app was asked to open on a headset,
// several are plugged in and one has to be picked, or it could not be done.
export type UsbConnect =
  | { kind: "opening"; headset: UsbHeadset }
  | { kind: "choose"; headsets: UsbHeadset[] }
  | { kind: "failed"; message: string };

// Why nothing that is plugged in can be connected, most useful reason first.
function usbProblem(found: UsbHeadset[]): string {
  if (found.some((h) => h.state === "unauthorized"))
    return "Allow USB debugging on the headset, then try again.";
  const bare = found.find((h) => h.state === "no_app");
  if (bare) return `The WiVRn app isn't installed on ${bare.name}.`;
  if (found.length > 0) return "A device is plugged in, but adb can't reach it.";
  return "No headset found on USB. The headset needs USB debugging turned on.";
}

// Connect a plugged-in headset through its cable: the one given, else the only
// one that is ready. The connection itself shows in the status a moment later.
export async function wivrnUsbConnect(serial?: string): Promise<UsbConnect> {
  try {
    const found = await api.wivrnUsbHeadsets();
    const ready = found.filter((h) => h.state === "ready");
    const target = serial
      ? ready.find((h) => h.serial === serial)
      : ready.length === 1
        ? ready[0]
        : undefined;
    if (!target) {
      if (!serial && ready.length > 1) return { kind: "choose", headsets: ready };
      return { kind: "failed", message: usbProblem(found) };
    }
    await api.wivrnUsbConnect(target.serial);
    return { kind: "opening", headset: target };
  } catch (e) {
    return { kind: "failed", message: String(e) };
  } finally {
    await refreshStatus();
  }
}

export async function wivrnRevokeKey(publicKey: string) {
  try {
    await api.wivrnRevokeKey(publicKey);
  } catch (e) {
    app.error = String(e);
  } finally {
    await refreshStatus();
  }
}

export async function wivrnRenameKey(publicKey: string, name: string) {
  try {
    await api.wivrnRenameKey(publicKey, name);
  } catch (e) {
    app.error = String(e);
  } finally {
    await refreshStatus();
  }
}

export async function start() {
  app.busy = true;
  app.error = "";
  app.crash = null;
  app.freeze = null;
  freezeOkSince = null;
  try {
    await api.startService();
  } catch (e) {
    app.error = String(e);
  } finally {
    app.busy = false;
    await refreshStatus();
  }
}

export async function stop() {
  intendedStop = true; // a clean stop, not a crash
  app.busy = true;
  try {
    await api.stopService();
  } catch (e) {
    app.error = String(e);
  } finally {
    app.busy = false;
    await refreshStatus();
  }
}

// Download + install a built-in runtime, then pull the updated config/status so
// the new prefix takes effect (Start enables, the no-runtime banner clears).
export async function installMonado() {
  app.installing = "monado";
  app.installResult = null;
  try {
    const r = await api.installBuiltinMonado();
    app.installResult = { kind: "monado", ok: true, msg: `Installed Monado ${r.tag}` };
    await refreshConfig();
    await refreshStatus();
  } catch (e) {
    app.installResult = { kind: "monado", ok: false, msg: String(e) };
  } finally {
    app.installing = "";
  }
}

export async function installXrizer() {
  app.installing = "xrizer";
  app.installResult = null;
  try {
    const r = await api.installBuiltinXrizer();
    app.installResult = { kind: "xrizer", ok: true, msg: `Installed xrizer ${r.tag}` };
    await refreshConfig();
  } catch (e) {
    app.installResult = { kind: "xrizer", ok: false, msg: String(e) };
  } finally {
    app.installing = "";
  }
}

// Ask GitHub for newer built-in runtimes. Never awaited at startup: offline it
// just comes back empty after a few seconds, and nothing waits on it.
export async function refreshUpdates() {
  try {
    app.updates = await api.runtimeUpdates();
  } catch {
    app.updates = null;
  }
}

export type UpdateKind = "monadeck" | "monado" | "xrizer";

// The updates on offer: newer than what's installed, and not put off.
export function pendingUpdates(): ({ kind: UpdateKind } & import("./types").RuntimeUpdate)[] {
  const out: ({ kind: UpdateKind } & import("./types").RuntimeUpdate)[] = [];
  const skip = app.config?.dismissed_updates ?? [];
  for (const kind of ["monadeck", "monado", "xrizer"] as const) {
    const u = app.updates?.[kind];
    if (u && !skip.includes(`${kind}:${u.latest}`)) out.push({ kind, ...u });
  }
  return out;
}

// Monadeck's own new release: its page (where the packages are), and it isn't
// offered again.
export async function downloadMonadeck() {
  const u = pendingUpdates().find((u) => u.kind === "monadeck");
  if (!u || !app.config) return;
  await api.openUrl(u.url ?? "https://github.com/Eidenz/monadeck/releases/latest").catch(() => {});
  app.config.dismissed_updates = [...app.config.dismissed_updates, `monadeck:${u.latest}`];
  await saveConfig();
}

// Put the offered releases off: they aren't offered again, a newer one is.
export async function dismissUpdates() {
  if (!app.config) return;
  const tags = pendingUpdates().map((u) => `${u.kind}:${u.latest}`);
  app.config.dismissed_updates = [...app.config.dismissed_updates, ...tags];
  await saveConfig();
}

// Install every offered runtime update (the same installer as Settings ›
// General). Monadeck's own is a download: see downloadMonadeck.
export async function applyUpdates() {
  for (const u of pendingUpdates()) {
    if (u.kind === "monadeck") continue;
    if (u.kind === "monado") await installMonado();
    else await installXrizer();
    if (!app.installResult?.ok) break;
  }
  await refreshUpdates();
}

export async function applyCaps() {
  app.busy = true;
  try {
    await api.applyCapabilities();
  } catch (e) {
    app.error = String(e);
  } finally {
    app.busy = false;
    await refreshStatus();
  }
}
