//! Registers `damasmus server` with the user's own supervisor so it starts at login and
//! restarts when it exits: a launchd LaunchAgent on macOS, a `systemd --user` unit on Linux.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const LABEL: &str = "com.damasmus.server";
const UNIT: &str = "damasmus.service";

/// The variables a supervised server takes from the environment `install` ran in.
const PASSED_ENV: &[&str] = &["DAMASMUS_STATE_DIR", "DAMASMUS_STORE", "DAMASMUS_CONFIG", "DAMASMUS_LOG_CONFIG"];

fn passed_env() -> Vec<(String, String)> {
  PASSED_ENV
    .iter()
    .filter_map(|name| std::env::var(name).ok().map(|v| (name.to_string(), v)))
    .collect()
}

fn escape_xml(text: &str) -> String {
  text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The LaunchAgent definition that runs `exe server --idle-secs 0`.
pub fn launch_agent(exe: &Path, log: &Path, env: &[(String, String)]) -> String {
  let exe = escape_xml(&exe.to_string_lossy());
  let log = escape_xml(&log.to_string_lossy());
  let env_xml = if env.is_empty() {
    String::new()
  } else {
    let rows: String = env
      .iter()
      .map(|(k, v)| format!("      <key>{}</key><string>{}</string>\n", escape_xml(k), escape_xml(v)))
      .collect();
    format!("    <key>EnvironmentVariables</key>\n    <dict>\n{rows}    </dict>\n")
  };
  format!(
    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
  <dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
      <string>{exe}</string>
      <string>server</string>
      <string>--idle-secs</string>
      <string>0</string>
    </array>
{env_xml}    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
  </dict>
</plist>
"#
  )
}

/// Text for a double-quoted value in a systemd unit, where a backslash escapes, a quote ends
/// the value and `%` starts a specifier.
fn escape_systemd(text: &str) -> String {
  text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%")
}

/// The `systemd --user` unit that runs `exe server --idle-secs 0`.
pub fn systemd_unit(exe: &Path, log: &Path, env: &[(String, String)]) -> String {
  let rows: String = env
    .iter()
    .map(|(k, v)| format!("Environment=\"{}\"\n", escape_systemd(&format!("{k}={v}"))))
    .collect();
  // A command line also expands `$NAME`.
  let exe = escape_systemd(&exe.to_string_lossy()).replace('$', "$$");
  let log = log.to_string_lossy().replace('%', "%%");
  format!(
    "[Unit]\nDescription=damasmus rustc cache server\n\n[Service]\nType=simple\nExecStart=\"{exe}\" server --idle-secs 0\n{rows}Restart=always\nRestartSec=1\nStandardOutput=append:{log}\nStandardError=append:{log}\n\n[Install]\nWantedBy=default.target\n"
  )
}

/// Where the supervised server's stdout and stderr go.
pub fn log_path() -> PathBuf {
  if cfg!(target_os = "macos") {
    crate::config::expand("~/Library/Logs/damasmus.log")
  } else {
    std::env::var_os("XDG_STATE_HOME")
      .map(PathBuf::from)
      .unwrap_or_else(|| crate::config::expand("~/.local/state"))
      .join("damasmus/damasmus.log")
  }
}

fn plist_path() -> PathBuf {
  crate::config::expand(&format!("~/Library/LaunchAgents/{LABEL}.plist"))
}

fn unit_path() -> PathBuf {
  std::env::var_os("XDG_CONFIG_HOME")
    .map(PathBuf::from)
    .unwrap_or_else(|| crate::config::expand("~/.config"))
    .join("systemd/user")
    .join(UNIT)
}

/// The service definition file for this platform.
pub fn definition_path() -> Option<PathBuf> {
  if cfg!(target_os = "macos") {
    Some(plist_path())
  } else if cfg!(target_os = "linux") {
    Some(unit_path())
  } else {
    None
  }
}

fn gui_domain() -> String {
  // SAFETY: getuid has no preconditions.
  format!("gui/{}", unsafe { libc::getuid() })
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
  let out = Command::new(program)
    .args(args)
    .output()
    .map_err(|e| format!("{program}: {e}"))?;
  if out.status.success() {
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
  } else {
    let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(format!("{program} {} failed: {detail}", args.join(" ")))
  }
}

/// Writes the service definition and (re)starts it. Returns what was registered.
pub fn register(exe: &Path) -> Result<String, String> {
  let log = log_path();
  if let Some(dir) = log.parent() {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
  }
  let env = passed_env();
  if cfg!(target_os = "macos") {
    let plist = plist_path();
    if let Some(dir) = plist.parent() {
      std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&plist, launch_agent(exe, &log, &env)).map_err(|e| format!("{}: {e}", plist.display()))?;
    let domain = gui_domain();
    let service = format!("{domain}/{LABEL}");
    let _ = run("launchctl", &["bootout", &service]);
    // bootout returns before the label is gone, and bootstrap fails while it is still registered.
    let deadline = Instant::now() + Duration::from_secs(5);
    while run("launchctl", &["print", &service]).is_ok() && Instant::now() < deadline {
      std::thread::sleep(Duration::from_millis(100));
    }
    run("launchctl", &["bootstrap", &domain, &plist.to_string_lossy()])?;
    let _ = run("launchctl", &["kickstart", "-k", &service]);
    Ok(format!("LaunchAgent {}", plist.display()))
  } else if cfg!(target_os = "linux") {
    let unit = unit_path();
    if let Some(dir) = unit.parent() {
      std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&unit, systemd_unit(exe, &log, &env)).map_err(|e| format!("{}: {e}", unit.display()))?;
    run("systemctl", &["--user", "daemon-reload"])?;
    run("systemctl", &["--user", "enable", "--now", UNIT])?;
    run("systemctl", &["--user", "restart", UNIT])?;
    Ok(format!("systemd user unit {} (it stops at logout unless `loginctl enable-linger` is on)", unit.display()))
  } else {
    Err("no supported supervisor on this platform".to_string())
  }
}

/// Stops the service and removes its definition. `Ok(false)` when none was registered.
pub fn unregister() -> Result<bool, String> {
  let Some(path) = definition_path() else {
    return Ok(false);
  };
  if !path.exists() {
    return Ok(false);
  }
  if cfg!(target_os = "macos") {
    let _ = run("launchctl", &["bootout", &format!("{}/{LABEL}", gui_domain())]);
  } else {
    let _ = run("systemctl", &["--user", "disable", "--now", UNIT]);
  }
  std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
  if cfg!(target_os = "linux") {
    let _ = run("systemctl", &["--user", "daemon-reload"]);
  }
  Ok(true)
}

/// The supervisor's view of the service, one line each.
pub fn status_lines() -> Vec<String> {
  let Some(path) = definition_path() else {
    return vec!["service:       no supported supervisor on this platform".to_string()];
  };
  if !path.exists() {
    return vec!["service:       not registered (the wrapper starts a server on demand)".to_string()];
  }
  let mut lines = vec![format!("service:       {}", path.display())];
  if cfg!(target_os = "macos") {
    match run("launchctl", &["print", &format!("{}/{LABEL}", gui_domain())]) {
      Ok(text) => lines.extend(launchctl_summary(&text)),
      Err(_) => lines.push("  not loaded".to_string()),
    }
  } else {
    let state = run("systemctl", &["--user", "is-active", UNIT]).unwrap_or_else(|e| e);
    lines.push(format!("  state = {}", state.trim()));
  }
  lines
}

/// The service's own state, pid and last exit code from `launchctl print`. Nested blocks such
/// as endpoints have their own `state =` lines, indented one tab further.
fn launchctl_summary(text: &str) -> Vec<String> {
  text
    .lines()
    .filter_map(|l| l.strip_prefix('\t'))
    .filter(|l| !l.starts_with('\t'))
    .filter(|l| l.starts_with("state =") || l.starts_with("pid =") || l.starts_with("last exit code ="))
    .map(|l| format!("  {l}"))
    .collect()
}

/// How to start the service by hand when [`register`] could not.
pub fn start_hint() -> String {
  if cfg!(target_os = "macos") {
    format!("launchctl bootstrap {} {}", gui_domain(), plist_path().display())
  } else {
    format!("systemctl --user enable --now {UNIT}")
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_launch_agent_runs_the_server_without_an_idle_exit() {
    let env = vec![("DAMASMUS_STORE".to_string(), "/s & t".to_string())];
    let plist = launch_agent(Path::new("/u/bin/damasmus"), Path::new("/u/log"), &env);
    assert!(plist.contains("<string>/u/bin/damasmus</string>\n      <string>server</string>\n      <string>--idle-secs</string>\n      <string>0</string>"));
    assert!(plist.contains("<key>KeepAlive</key>\n    <true/>"));
    assert!(plist.contains("<key>DAMASMUS_STORE</key><string>/s &amp; t</string>"));
  }

  #[test]
  fn the_launchctl_summary_keeps_the_service_fields_only() {
    let text = "gui/501/com.damasmus.server = {\n\tactive count = 1\n\tstate = running\n\tpid = 63585\n\tendpoints = {\n\t\t\"x\" = {\n\t\tstate = active\n\t\t}\n\t}\n\tlast exit code = (never exited)\n}\n";
    assert_eq!(
      launchctl_summary(text),
      vec!["  state = running", "  pid = 63585", "  last exit code = (never exited)"]
    );
  }

  #[test]
  fn the_systemd_unit_runs_the_server_without_an_idle_exit() {
    let unit = systemd_unit(Path::new("/u/bin/damasmus"), Path::new("/u/log"), &[]);
    assert!(unit.contains("ExecStart=\"/u/bin/damasmus\" server --idle-secs 0\n"));
    assert!(unit.contains("Restart=always"));
  }

  #[test]
  fn the_systemd_unit_escapes_what_systemd_would_expand_or_unquote() {
    let env = vec![("DAMASMUS_STORE".to_string(), r#"/s "q" \ 100%"#.to_string())];
    let unit = systemd_unit(Path::new("/u/my $bin/100%/damasmus"), Path::new("/u/log 100%"), &env);
    assert!(unit.contains("ExecStart=\"/u/my $$bin/100%%/damasmus\" server --idle-secs 0\n"), "{unit}");
    assert!(unit.contains("Environment=\"DAMASMUS_STORE=/s \\\"q\\\" \\\\ 100%%\"\n"), "{unit}");
    assert!(unit.contains("StandardOutput=append:/u/log 100%%\n"), "{unit}");
    assert!(unit.contains("StandardError=append:/u/log 100%%\n"), "{unit}");
  }
}
