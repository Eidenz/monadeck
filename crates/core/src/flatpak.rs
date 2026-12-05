//! What Monadeck needs from Flatpak, to run an app that is installed as one.
//!
//! Finding an app is a look at the disk, as it is asked on every status poll.
//! Stopping one needs Flatpak itself: the process `flatpak run` leaves us with
//! is the sandbox's launcher, and a signal sent to it kills the launcher alone.
//! The app carries on inside its sandbox, still holding the pipes we read its
//! output from.

use std::path::{Path, PathBuf};
use std::process::Stdio;

/// Whether `s` reads as an app id (`io.github.wivrn.wivrn`), and can be handed
/// to `flatpak` as one: reverse-DNS, nothing a command line would take for an
/// option or a path.
pub fn is_app_id(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() >= 2
        && s.len() <= 255
        && parts.iter().all(|part| {
            !part.is_empty()
                && !part.starts_with('-')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

/// Where Flatpak keeps what it installs: for this user, then for everyone.
fn install_roots() -> Vec<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let user = var("FLATPAK_USER_DIR").map(PathBuf::from).or_else(|| {
        var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|h| Path::new(&h).join(".local/share")))
            .map(|data| data.join("flatpak"))
    });
    let system = var("FLATPAK_SYSTEM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/flatpak"));
    user.into_iter().chain([system]).collect()
}

/// The app's files (what it sees as `/app`) under one of `roots`, by the link
/// Flatpak keeps on the version in use, so the path survives the app's updates.
fn app_files_in(roots: &[PathBuf], id: &str) -> Option<PathBuf> {
    roots
        .iter()
        .map(|root| root.join("app").join(id).join("current/active/files"))
        .find(|files| files.is_dir())
}

/// The app's files in the usual places, without asking Flatpak: cheap enough
/// to look for an app nobody said was there.
pub fn app_files_nearby(id: &str) -> Option<PathBuf> {
    if !is_app_id(id) {
        return None;
    }
    app_files_in(&install_roots(), id)
}

/// The app's files, wherever it is installed: the usual places first, then
/// Flatpak's own answer, which knows about the installations a system adds.
pub fn app_files(id: &str) -> Option<PathBuf> {
    if !is_app_id(id) {
        return None;
    }
    app_files_nearby(id).or_else(|| {
        let out = crate::host::command("flatpak")
            .args(["info", "--show-location", id])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let location = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let files = Path::new(&location).join("files");
        (out.status.success() && !location.is_empty() && files.is_dir()).then_some(files)
    })
}

/// The command line that runs `command` from the app `id`, in its sandbox.
pub fn run_command(id: &str, command: &str, args: &[String]) -> (String, Vec<String>) {
    let mut all = vec![
        "run".to_string(),
        format!("--command={command}"),
        id.to_string(),
    ];
    all.extend(args.iter().cloned());
    ("flatpak".to_string(), all)
}

/// The running instance that `launcher_pid` started, in `flatpak ps
/// --columns=instance,pid` output.
fn instance_of(listed: &str, launcher_pid: u32) -> Option<String> {
    listed.lines().find_map(|line| {
        let mut columns = line.split_whitespace();
        let instance = columns.next()?;
        let pid: u32 = columns.next()?.parse().ok()?;
        (pid == launcher_pid && instance.chars().all(|c| c.is_ascii_digit()))
            .then(|| instance.to_string())
    })
}

/// Stop the sandbox that the process `launcher_pid` (a `flatpak run` of ours)
/// started, and nothing else of that app: its other windows stay. `false` when
/// that process runs no sandbox, or Flatpak can't be asked.
pub fn kill_instance_of(launcher_pid: u32) -> bool {
    let Ok(out) = crate::host::command("flatpak")
        .args(["ps", "--columns=instance,pid"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    let Some(instance) = instance_of(&String::from_utf8_lossy(&out.stdout), launcher_pid) else {
        return false;
    };
    crate::host::command("flatpak")
        .args(["kill", &instance])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_an_app_id_from_a_path_or_an_option() {
        assert!(is_app_id("io.github.wivrn.wivrn"));
        assert!(is_app_id("org.example.My-App_2"));
        assert!(!is_app_id(""));
        assert!(!is_app_id("wivrn"));
        assert!(!is_app_id("/usr/bin/wivrn-server"));
        assert!(!is_app_id("bin/wivrn-server"));
        assert!(!is_app_id("--command=sh"));
        assert!(!is_app_id("io.github.-x"));
        assert!(!is_app_id("io..wivrn"));
        assert!(!is_app_id("io.github.wivrn wivrn"));
    }

    #[test]
    fn finds_an_app_where_flatpak_installs_them() {
        let base = std::env::temp_dir().join(format!("monadeck_flatpak_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let user = base.join("user");
        let system = base.join("system");
        let id = "io.github.wivrn.wivrn";
        // Installed for everyone: the version in use sits behind two links.
        let deployed = system.join("app").join(id).join("x86_64/stable/abc123");
        std::fs::create_dir_all(deployed.join("files/bin")).unwrap();
        std::os::unix::fs::symlink("x86_64/stable", system.join("app").join(id).join("current"))
            .unwrap();
        std::os::unix::fs::symlink("abc123", deployed.parent().unwrap().join("active")).unwrap();
        std::fs::create_dir_all(&user).unwrap();

        let roots = [user.clone(), system.clone()];
        let found = app_files_in(&roots, id).unwrap();
        assert_eq!(
            found,
            system.join("app").join(id).join("current/active/files")
        );
        assert!(found.join("bin").is_dir());
        assert_eq!(app_files_in(&roots, "org.example.Other"), None);
        assert_eq!(app_files_in(&[user], id), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn runs_a_command_of_the_app_with_its_arguments() {
        let (program, args) = run_command(
            "io.github.wivrn.wivrn",
            "wivrn-server",
            &["--no-manage-active-runtime".to_string()],
        );
        assert_eq!(program, "flatpak");
        assert_eq!(
            args,
            [
                "run",
                "--command=wivrn-server",
                "io.github.wivrn.wivrn",
                "--no-manage-active-runtime"
            ]
        );
    }

    #[test]
    fn picks_the_instance_a_launcher_started() {
        let listed = "1451255112\t935143\n77001\t4242\n";
        assert_eq!(instance_of(listed, 935143).as_deref(), Some("1451255112"));
        assert_eq!(instance_of(listed, 4242).as_deref(), Some("77001"));
        assert_eq!(instance_of(listed, 1), None);
        // A header, should a Flatpak print one, is not an instance.
        assert_eq!(instance_of("Instance PID\n", 0), None);
        assert_eq!(instance_of("", 935143), None);
    }
}
