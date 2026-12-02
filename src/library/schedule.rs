//! Opt-in macOS scheduling. A launchd tick uses the same sync as the CLI.

use std::path::Path;

pub fn configure(enable: bool, config: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    return macos::configure(enable, config);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (enable, config);
        anyhow::bail!("library scheduling requires macOS launchd");
    }
}

pub fn skip_reason(daemon_socket: &Path) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    return background_skip(macos::on_ac_power(), daemon_socket);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = daemon_socket;
        Some("library scheduling requires macOS launchd")
    }
}

/// The dashboard may already own the library. Only lower the priority of its
/// scheduled sync thread, leaving interactive requests at their usual priority.
pub fn lower_thread_priority() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use anyhow::Context;
        // On macOS, who = 0 selects the current thread for PRIO_DARWIN_THREAD.
        if unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("cannot lower scheduled sync priority");
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn background_skip(on_ac: bool, daemon_socket: &Path) -> Option<&'static str> {
    if !on_ac {
        return Some("AC power is unavailable");
    }
    match super::embed::daemon_phase(daemon_socket) {
        Ok(None) => None,
        Ok(Some(phase)) => match phase.as_str() {
            "idle" => None,
            "recording" | "paused" | "processing" => Some("Bolo is dictating"),
            _ => Some("could not confirm Bolo is idle"),
        },
        Err(_) => Some("could not confirm Bolo is idle"),
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::Path;
    use anyhow::{ensure, Context};
    use std::env;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::{Command, Output};

    const LABEL: &str = "com.bolo.library-sync";
    const INTERVAL_SECS: u64 = 30 * 60;

    pub(super) fn on_ac_power() -> bool {
        Command::new("/usr/bin/pmset")
            .env("LC_ALL", "C")
            .args(["-g", "batt"])
            .output()
            .is_ok_and(|out| out.status.success() && reports_ac(&out.stdout))
    }

    fn reports_ac(output: &[u8]) -> bool {
        String::from_utf8_lossy(output).lines().next() == Some("Now drawing from 'AC Power'")
    }

    pub(super) fn configure(enable: bool, config: &Path) -> anyhow::Result<()> {
        let uid = unsafe { libc::geteuid() };
        ensure!(uid != 0, "run this as the logged-in Mac user");
        let home = env::var_os("HOME").context("HOME is required to locate LaunchAgents")?;
        let home = Path::new(&home);
        ensure!(home.is_absolute(), "HOME must be an absolute path");
        let domain = format!("gui/{uid}");
        let service = format!("{domain}/{LABEL}");
        let dir = home.join("Library/LaunchAgents");
        let path = dir.join(format!("{LABEL}.plist"));

        if enable {
            let cfg = crate::config::Config::load(config)?;
            super::super::cli::require_enabled(&cfg)?;
            let cwd = env::current_dir()?;
            let config = std::path::absolute(config)?;
            let content = plist(&env::current_exe()?, &config, home, &cwd)?;
            fs::create_dir_all(&dir)?;
            bootout(&service)?;
            write_plist(&path, &content)?;
            let result = launchctl("bootstrap", &domain, Some(&path))?;
            if !result.status.success() {
                fs::remove_file(&path).context("could not remove the unregistered LaunchAgent")?;
                launch_error("bootstrap", &result)?;
            }
            println!("[library] scheduled every 30 minutes on AC power");
        } else {
            bootout(&service)?;
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot remove {}", path.display()))
                }
            }
            println!("[library] schedule disabled");
        }
        Ok(())
    }

    fn launchctl(action: &str, target: &str, path: Option<&Path>) -> anyhow::Result<Output> {
        Ok(Command::new("/bin/launchctl")
            .args([action, target])
            .args(path)
            .output()?)
    }

    fn launch_error(action: &str, output: &Output) -> anyhow::Result<()> {
        ensure!(
            output.status.success(),
            "launchctl {action} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }

    fn bootout(service: &str) -> anyhow::Result<()> {
        let out = launchctl("bootout", service, None)?;
        if out.status.code() != Some(libc::ESRCH) {
            launch_error("bootout", &out)?;
        }
        Ok(())
    }

    fn write_plist(path: &Path, content: &str) -> anyhow::Result<()> {
        let staged = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        let result = out
            .write_all(content.as_bytes())
            .and_then(|()| fs::rename(&staged, path));
        if result.is_err() {
            let _ = fs::remove_file(staged);
        }
        result.with_context(|| format!("cannot install {}", path.display()))
    }

    fn xml_path(path: &Path) -> anyhow::Result<String> {
        let text = path.to_str().context("launchd paths must be UTF-8")?;
        ensure!(
            text.chars().all(|c| matches!(c, '\t' | '\n' | '\r' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')),
            "launchd paths must be representable in XML"
        );
        Ok(text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\r', "&#13;"))
    }

    fn plist(exe: &Path, config: &Path, home: &Path, cwd: &Path) -> anyhow::Result<String> {
        let exe = xml_path(exe)?;
        let config = xml_path(config)?;
        let home = xml_path(home)?;
        let cwd = xml_path(cwd)?;
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>library</string>
    <string>sync</string>
    <string>--scheduled</string>
    <string>--config</string>
    <string>{config}</string>
  </array>
  <key>StartInterval</key>
  <integer>{INTERVAL_SECS}</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>LowPriorityIO</key>
  <true/>
  <key>WorkingDirectory</key>
  <string>{cwd}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key>
    <string>{home}</string>
  </dict>
</dict>
</plist>
"#
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn the_power_check_requires_an_ac_power_report() {
            assert!(reports_ac(
                b"Now drawing from 'AC Power'\n -InternalBattery-0 (charging)\n"
            ));
            assert!(!reports_ac(b"Now drawing from 'Battery Power'\n"));
            assert!(!reports_ac(b""));
        }

        #[test]
        fn launchagent_plist_has_a_half_hour_interval_and_preserves_paths() {
            let root = crate::library::api::tests::scratch("schedule");
            let exe = root.join("work & tools/bolo");
            let config = root.join("my <config>.toml");
            let path = root.join(format!("{LABEL}.plist"));
            let content = plist(&exe, &config, &root, &root).unwrap();
            write_plist(&path, &content).unwrap();
            let output = Command::new("/usr/bin/plutil")
                .args(["-convert", "json", "-o", "-", "--"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let v: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(v["Label"], LABEL);
            assert_eq!(v["StartInterval"], 1800);
            assert_eq!(v["ProcessType"], "Background");
            assert_eq!(v["LowPriorityIO"], true);
            assert_eq!(
                v["ProgramArguments"],
                serde_json::json!([
                    exe.to_str().unwrap(),
                    "library",
                    "sync",
                    "--scheduled",
                    "--config",
                    config.to_str().unwrap()
                ])
            );
            assert_eq!(v["WorkingDirectory"], root.to_str().unwrap());
            assert_eq!(v["EnvironmentVariables"]["HOME"], root.to_str().unwrap());
            assert!(v.get("RunAtLoad").is_none());
            assert!(v.get("KeepAlive").is_none());
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::background_skip;
    use crate::library::api::tests::scratch;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn battery_or_non_idle_daemon_defers_a_background_tick() {
        let root = scratch("sync-gate");
        let socket = root.join("bolo.sock");
        assert_eq!(background_skip(true, &socket), None);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            background_skip(false, &socket),
            Some("AC power is unavailable")
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        listener.set_nonblocking(false).unwrap();
        let daemon = std::thread::spawn(move || {
            for phase in ["recording", "paused", "processing", "unexpected", "idle"] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&conn).read_line(&mut request).unwrap();
                assert_eq!(request, "status\n");
                writeln!(conn, "{phase}").unwrap();
            }
        });
        for reason in [
            Some("Bolo is dictating"),
            Some("Bolo is dictating"),
            Some("Bolo is dictating"),
            Some("could not confirm Bolo is idle"),
            None,
        ] {
            assert_eq!(background_skip(true, &socket), reason);
        }
        daemon.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
