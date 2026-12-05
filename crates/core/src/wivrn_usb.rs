//! Connecting a headset to WiVRn through its USB cable.
//!
//! WiVRn has no USB transport of its own: a wired connection is the usual TCP
//! one, carried by `adb`. It takes two steps, the same ones WiVRn's dashboard
//! runs: forward a port on the headset to the server's (`adb reverse`), then
//! open the WiVRn app there on a `wivrn+tcp://127.0.0.1:…` address. The server
//! only ever sees a client connecting from localhost, so nothing changes on its
//! side and no setting of its own is involved.
//!
//! Everything takes the `adb` program as an argument, so the tests can put a
//! stand-in there.

use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// WiVRn's default port: the one the headset app is told to reach on its own
/// side of the cable, and the server's unless its configuration says otherwise.
pub const DEFAULT_PORT: u16 = 9757;

/// The WiVRn headset app's package: this exact name, or one of its flavours
/// (`org.meumeu.wivrn.github`, `.local`, …).
const APP_PACKAGE: &str = "org.meumeu.wivrn";

/// Listing devices also starts adb's daemon when it isn't running yet.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// One command to one device.
const DEVICE_TIMEOUT: Duration = Duration::from_secs(6);

/// What stands between a plugged-in device and a connection.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UsbState {
    /// The WiVRn app is there: one click connects it.
    Ready,
    /// adb reaches the device, but the WiVRn app isn't installed on it.
    NoApp,
    /// USB debugging hasn't been allowed for this computer on the device.
    Unauthorized,
    /// adb sees the device and can't talk to it (offline, no permissions…).
    Unavailable,
}

/// A device adb sees.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbHeadset {
    pub serial: String,
    /// "Oculus Quest 3"; the serial when the device can't be asked.
    pub name: String,
    pub state: UsbState,
}

/// Find `adb`: `$PATH` first, then where the Android SDK usually puts it.
pub fn find_adb() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("adb");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let mut dirs = vec![
        PathBuf::from("/usr/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/opt/android-sdk/platform-tools"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join("Android/Sdk/platform-tools"));
    }
    dirs.into_iter()
        .map(|d| d.join("adb"))
        .find(|p| p.is_file())
}

/// Run adb and return what it printed. An error carries adb's own message.
///
/// The output is read on the side and waited for only as long as the command
/// may take: should anything adb started keep the pipes open after it, this
/// still returns.
fn run(adb: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut child = crate::host::command(adb)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("adb could not be started: {e}"))?;

    fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = pipe {
                let mut bytes = Vec::new();
                let _ = pipe.read_to_end(&mut bytes);
                text = String::from_utf8_lossy(&bytes).into_owned();
            }
            let _ = tx.send(text);
        });
        rx
    }
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("adb did not answer in time".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(e) => return Err(format!("adb: {e}")),
        }
    };
    // It has exited: its output is complete, bar a pipe something else holds.
    let grace = Duration::from_millis(500);
    let out = out.recv_timeout(grace).unwrap_or_default();
    let err = err.recv_timeout(grace).unwrap_or_default();

    if status.success() {
        return Ok(out);
    }
    let said = [err.trim(), out.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .map(|s| s.lines().last().unwrap_or(s).trim().to_string());
    Err(match said {
        Some(said) => format!("adb: {}", said.trim_start_matches("adb: ")),
        None => "adb failed".into(),
    })
}

/// The devices in `adb devices` output, as (serial, state) pairs. The state is
/// adb's word: `device` when it can be talked to, else `unauthorized`,
/// `offline`, `no permissions (…)`…
fn parse_devices(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        // The header, and the daemon's own start-up lines ("* daemon started…").
        .filter(|l| !l.is_empty() && !l.starts_with('*') && !l.starts_with("List of devices"))
        .filter_map(|l| {
            let (serial, state) = l.split_once(char::is_whitespace)?;
            Some((serial.to_string(), state.trim().to_string()))
        })
        .collect()
}

/// The WiVRn app's package in `pm list packages` output, if it is installed.
fn wivrn_package(text: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .find(|p| {
            let flavour = p.strip_prefix(APP_PACKAGE);
            let ours = flavour.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
            // It goes back to the device's shell: only what a package name holds.
            ours && p
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
        })
        .map(str::to_string)
}

/// The WiVRn app's package on one device.
fn installed_app(adb: &Path, serial: &str) -> Result<Option<String>, String> {
    let listed = run(
        adb,
        &["-s", serial, "shell", "pm", "list", "packages", APP_PACKAGE],
        DEVICE_TIMEOUT,
    )?;
    Ok(wivrn_package(&listed))
}

/// "Oculus Quest 3", from the device's own properties.
fn device_name(adb: &Path, serial: &str) -> Option<String> {
    let props = run(
        adb,
        &[
            "-s",
            serial,
            "shell",
            "getprop ro.product.manufacturer; getprop ro.product.model",
        ],
        DEVICE_TIMEOUT,
    )
    .ok()?;
    let name = props
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!name.is_empty()).then_some(name)
}

/// Every device adb sees, with what a connection would need from each.
pub fn headsets(adb: &Path) -> Result<Vec<UsbHeadset>, String> {
    // Started apart, with nothing to inherit: the daemon outlives this call.
    let _ = crate::host::command(adb)
        .arg("start-server")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let listed = run(adb, &["devices"], LIST_TIMEOUT)?;
    Ok(parse_devices(&listed)
        .into_iter()
        .map(|(serial, state)| {
            let state = match state.as_str() {
                "device" => match installed_app(adb, &serial) {
                    Ok(Some(_)) => UsbState::Ready,
                    Ok(None) => UsbState::NoApp,
                    Err(_) => UsbState::Unavailable,
                },
                "unauthorized" => UsbState::Unauthorized,
                _ => UsbState::Unavailable,
            };
            let name = match state {
                UsbState::Ready | UsbState::NoApp => device_name(adb, &serial),
                _ => None,
            }
            .unwrap_or_else(|| serial.clone());
            UsbHeadset {
                serial,
                name,
                state,
            }
        })
        .collect())
}

/// The address the headset app is opened on: this end of the forwarded port,
/// with the pairing PIN when the server is handing one out.
fn address(pin: &str) -> String {
    // The PIN is digits; anything else has no business in a shell command.
    let pin: String = pin.chars().filter(char::is_ascii_digit).collect();
    if pin.is_empty() {
        format!("wivrn+tcp://127.0.0.1:{DEFAULT_PORT}")
    } else {
        format!("wivrn+tcp://:{pin}@127.0.0.1:{DEFAULT_PORT}")
    }
}

/// Connect the headset `serial` to the server listening on `server_port`:
/// forward the port through the cable, then open the WiVRn app on it. `pin` is
/// the server's pairing PIN while pairing is open (else empty), so a headset
/// that isn't paired yet pairs without anything being typed.
///
/// Returns once the app has been asked to open; the connection itself shows up
/// on the server a moment later.
pub fn connect(adb: &Path, serial: &str, pin: &str, server_port: u16) -> Result<(), String> {
    let app = installed_app(adb, serial)?
        .ok_or_else(|| "The WiVRn app isn't installed on this headset.".to_string())?;

    let theirs = format!("tcp:{DEFAULT_PORT}");
    let ours = format!("tcp:{server_port}");
    run(
        adb,
        &["-s", serial, "reverse", &theirs, &ours],
        DEVICE_TIMEOUT,
    )?;

    let address = address(pin);
    let said = run(
        adb,
        &[
            "-s",
            serial,
            "shell",
            "am",
            "start",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            &address,
            &app,
        ],
        DEVICE_TIMEOUT,
    )?;
    // `am` reports its failures in words, with a zero exit code.
    if let Some(error) = said.lines().map(str::trim).find(|l| l.starts_with("Error")) {
        return Err(format!(
            "The WiVRn app could not be opened on the headset ({error})"
        ));
    }
    Ok(())
}

/// The port in the server's configuration (its JSON text), or WiVRn's default.
pub fn server_port(json_configuration: &str) -> u16 {
    serde_json::from_str::<serde_json::Value>(json_configuration)
        .ok()
        .and_then(|v| v.get("port")?.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn lists_the_devices_adb_prints() {
        let text = "* daemon not running; starting now at tcp:5037\n\
                    * daemon started successfully\n\
                    List of devices attached\n\
                    2G0YC1ZF8B07WD\tdevice\n\
                    1WMHH000X00000\tunauthorized\n\
                    ????????????\tno permissions (user in plugdev group; are your udev rules wrong?)\n\
                    192.168.1.20:5555\toffline\n\n";
        assert_eq!(
            parse_devices(text),
            vec![
                ("2G0YC1ZF8B07WD".to_string(), "device".to_string()),
                ("1WMHH000X00000".to_string(), "unauthorized".to_string()),
                (
                    "????????????".to_string(),
                    "no permissions (user in plugdev group; are your udev rules wrong?)"
                        .to_string()
                ),
                ("192.168.1.20:5555".to_string(), "offline".to_string()),
            ]
        );
        assert!(parse_devices("List of devices attached\n\n").is_empty());
    }

    #[test]
    fn finds_the_wivrn_app_and_only_it() {
        assert_eq!(
            wivrn_package("package:org.meumeu.wivrn\n").as_deref(),
            Some("org.meumeu.wivrn")
        );
        assert_eq!(
            wivrn_package("package:com.oculus.vrshell\npackage:org.meumeu.wivrn.github\n")
                .as_deref(),
            Some("org.meumeu.wivrn.github")
        );
        // A name that merely starts the same isn't it.
        assert_eq!(wivrn_package("package:org.meumeu.wivrnother\n"), None);
        assert_eq!(wivrn_package("package:com.oculus.vrshell\n"), None);
        // Nothing a shell would act on is passed back to the device.
        assert_eq!(wivrn_package("package:org.meumeu.wivrn.x;reboot\n"), None);
        assert_eq!(wivrn_package(""), None);
    }

    #[test]
    fn the_address_carries_the_pin_only_while_pairing() {
        assert_eq!(address(""), "wivrn+tcp://127.0.0.1:9757");
        assert_eq!(address("123456"), "wivrn+tcp://:123456@127.0.0.1:9757");
        assert_eq!(address("12;rm"), "wivrn+tcp://:12@127.0.0.1:9757");
    }

    #[test]
    fn the_server_port_comes_from_its_configuration() {
        assert_eq!(server_port("{}"), 9757);
        assert_eq!(server_port(r#"{"port": 9000}"#), 9000);
        assert_eq!(server_port(r#"{"port": "9000"}"#), 9757);
        assert_eq!(server_port(r#"{"port": 70000}"#), 9757);
        assert_eq!(server_port("not json"), 9757);
    }

    /// A stand-in `adb`: a shell script that logs each call and answers from
    /// the case table it is given.
    struct FakeAdb {
        dir: PathBuf,
    }

    impl FakeAdb {
        fn new(tag: &str, cases: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "monadeck_adb_{tag}_{}_{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> \"{log}\"\ncase \"$*\" in\n{cases}\n*) echo \"adb: unexpected call: $*\" >&2; exit 1;;\nesac\n",
                log = dir.join("calls").display(),
            );
            let path = dir.join("adb");
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Another test forking while the script was being written holds it
            // open for a moment ("Text file busy"): wait until it can be run.
            for _ in 0..200 {
                match std::process::Command::new(&path)
                    .arg("--probe")
                    .stderr(Stdio::null())
                    .status()
                {
                    Ok(_) => break,
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            let _ = std::fs::remove_file(dir.join("calls"));
            FakeAdb { dir }
        }
        fn path(&self) -> PathBuf {
            self.dir.join("adb")
        }
        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for FakeAdb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn tells_a_ready_headset_from_the_rest() {
        let adb = FakeAdb::new(
            "list",
            r#"start-server) ;;
devices) printf 'List of devices attached\nQUEST\tdevice\nPHONE\tdevice\nNEW\tunauthorized\nGONE\toffline\n';;
"-s QUEST shell pm list packages org.meumeu.wivrn") echo "package:org.meumeu.wivrn.github";;
"-s PHONE shell pm list packages org.meumeu.wivrn") ;;
"-s QUEST shell getprop"*) printf 'Oculus\nQuest 3\n';;
"-s PHONE shell getprop"*) printf 'Google\nPixel 8\n';;"#,
        );
        let found = headsets(&adb.path()).unwrap();
        let brief: Vec<(&str, &str, UsbState)> = found
            .iter()
            .map(|h| (h.serial.as_str(), h.name.as_str(), h.state))
            .collect();
        assert_eq!(
            brief,
            vec![
                ("QUEST", "Oculus Quest 3", UsbState::Ready),
                ("PHONE", "Google Pixel 8", UsbState::NoApp),
                ("NEW", "NEW", UsbState::Unauthorized),
                ("GONE", "GONE", UsbState::Unavailable),
            ]
        );
    }

    #[test]
    fn connecting_forwards_the_port_then_opens_the_app() {
        let adb = FakeAdb::new(
            "connect",
            r#""-s QUEST shell pm list packages org.meumeu.wivrn") echo "package:org.meumeu.wivrn";;
"-s QUEST reverse tcp:9757 tcp:9100") echo 9757;;
"-s QUEST shell am start"*) echo "Starting: Intent { act=android.intent.action.VIEW }";;"#,
        );
        connect(&adb.path(), "QUEST", "654321", 9100).unwrap();
        assert_eq!(
            adb.calls(),
            vec![
                "-s QUEST shell pm list packages org.meumeu.wivrn",
                "-s QUEST reverse tcp:9757 tcp:9100",
                "-s QUEST shell am start -a android.intent.action.VIEW -d wivrn+tcp://:654321@127.0.0.1:9757 org.meumeu.wivrn",
            ]
        );
    }

    #[test]
    fn connecting_reports_what_went_wrong() {
        // No WiVRn app: nothing is forwarded.
        let adb = FakeAdb::new(
            "noapp",
            r#""-s PHONE shell pm list packages org.meumeu.wivrn") ;;"#,
        );
        let err = connect(&adb.path(), "PHONE", "", 9757).unwrap_err();
        assert!(err.contains("isn't installed"), "{err}");
        assert_eq!(adb.calls().len(), 1);

        // adb's own words come through when it refuses.
        let adb = FakeAdb::new(
            "refused",
            r#""-s QUEST shell pm list packages org.meumeu.wivrn") echo "package:org.meumeu.wivrn";;
"-s QUEST reverse"*) echo "adb: error: device 'QUEST' not found" >&2; exit 1;;"#,
        );
        let err = connect(&adb.path(), "QUEST", "", 9757).unwrap_err();
        assert_eq!(err, "adb: error: device 'QUEST' not found");

        // `am` fails with a zero exit code and an "Error:" line.
        let adb = FakeAdb::new(
            "amerror",
            r#""-s QUEST shell pm list packages org.meumeu.wivrn") echo "package:org.meumeu.wivrn";;
"-s QUEST reverse"*) echo 9757;;
"-s QUEST shell am start"*) printf 'Starting: Intent\nError: Activity not started, unable to resolve Intent\n';;"#,
        );
        let err = connect(&adb.path(), "QUEST", "", 9757).unwrap_err();
        assert!(err.contains("could not be opened"), "{err}");
    }

    /// Against the real `adb` (skipped unless installed; run with `cargo test -p
    /// monadeck-core -- --ignored`): listing works whatever is plugged in, and
    /// asks a device nothing beyond what it is.
    #[test]
    #[ignore]
    fn live_listing() {
        let Some(adb) = find_adb() else {
            eprintln!("adb not installed; skipping");
            return;
        };
        let found = headsets(&adb).expect("adb devices");
        eprintln!("{} -> {found:#?}", adb.display());
    }

    #[test]
    fn a_silent_adb_is_given_up_on() {
        let adb = FakeAdb::new("hang", r#"devices) sleep 5;;"#);
        let started = Instant::now();
        let err = run(&adb.path(), &["devices"], Duration::from_millis(200)).unwrap_err();
        assert_eq!(err, "adb did not answer in time");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
