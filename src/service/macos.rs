use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ring::digest;

use super::Service;
use crate::config::Home;

const LABEL: &str = "com.beam.agent";

/// A LaunchAgent, managed with `launchctl`.
pub struct LaunchAgent {
    label: String,
    plist: PathBuf,
    program: PathBuf,
    home: Home,
}

impl LaunchAgent {
    pub fn new(home: &Home) -> Result<Self> {
        let label = label(home);
        let user = std::env::home_dir().context("can't find your home folder")?;
        Ok(Self {
            plist: user.join(format!("Library/LaunchAgents/{label}.plist")),
            label,
            program: std::env::current_exe()?,
            home: home.clone(),
        })
    }

    /// The launchd name of the user's login session.
    fn domain() -> String {
        // SAFETY: getuid has no requirements and can't fail.
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn target(&self) -> String {
        format!("{}/{}", Self::domain(), self.label)
    }

    /// Removes the running program from launchd and waits until it is gone.
    fn unload(&self) -> Result<bool> {
        let target = self.target();
        if launchctl(&["print", &target]).is_err() {
            return Ok(false);
        }
        launchctl(&["bootout", &target])?;
        for _ in 0..50 {
            if launchctl(&["print", &target]).is_err() {
                return Ok(true);
            }
            sleep(Duration::from_millis(100));
        }
        bail!("macOS did not stop the background program in time. Try again");
    }
}

impl Service for LaunchAgent {
    fn start(&self) -> Result<()> {
        self.unload()?;
        let path = self.plist.display();
        if let Some(folder) = self.plist.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(&self.plist, plist(&self.label, &self.program, &self.home))
            .with_context(|| format!("can't write {path}"))?;
        launchctl(&["bootstrap", &Self::domain(), &path.to_string()])
            .context("macOS did not start the background program")
    }

    fn stop(&self) -> Result<bool> {
        let was_loaded = self.unload()?;
        match fs::remove_file(&self.plist) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(error).with_context(|| format!("can't remove {}", self.plist.display()))
            }
            _ => Ok(was_loaded),
        }
    }
}

/// A different home folder gets its own label, so two copies can run on one Mac.
fn label(home: &Home) -> String {
    if !home.is_custom() {
        return LABEL.into();
    }
    let hash = digest::digest(&digest::SHA256, home.dir().as_os_str().as_encoded_bytes());
    format!("{LABEL}.{}", hex::encode(&hash.as_ref()[..4]))
}

fn launchctl(arguments: &[&str]) -> Result<()> {
    let output = Command::new("/bin/launchctl").args(arguments).output()?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        bail!("launchctl {}: {}", arguments[0], error.trim());
    }
    Ok(())
}

fn plist(label: &str, program: &Path, home: &Home) -> String {
    let escape = |path: &Path| {
        path.to_string_lossy()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let config = if home.has_usual_config() {
        String::new()
    } else {
        let file = escape(home.config());
        format!("<string>--config</string>\n        <string>{file}</string>\n        ")
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
        <string>--home</string>
        <string>{home}</string>
        {config}<string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        program = escape(program),
        home = escape(home.dir()),
        log = escape(&home.log()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_file_is_valid_even_with_unusual_paths() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("a <b> & c"))).unwrap();
        let file = temp.path().join("agent.plist");
        fs::write(&file, plist("test", Path::new("/bin/be&am"), &home)).unwrap();
        let read = |key: &str| {
            let output = Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-o", "-"])
                .arg(&file)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        assert_eq!(read("ProgramArguments.0"), "/bin/be&am");
        assert_eq!(Path::new(&read("ProgramArguments.2")), home.dir());
        assert_eq!(read("ProgramArguments.3"), "daemon");
        assert_eq!(Path::new(&read("StandardErrorPath")), home.log());

        let config = temp.path().join("dot & files/beam.toml");
        let home = home.with_config(&config).unwrap();
        fs::write(&file, plist("test", Path::new("/bin/beam"), &home)).unwrap();
        assert_eq!(read("ProgramArguments.3"), "--config");
        assert_eq!(Path::new(&read("ProgramArguments.4")), config);
        assert_eq!(read("ProgramArguments.5"), "daemon");
    }

    #[test]
    fn each_home_folder_has_its_own_label() {
        let temp = tempfile::tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|name| {
            let home = Home::open(Some(temp.path().join(name))).unwrap();
            label(&home)
        });
        assert_ne!(a, b);
        assert!(a.starts_with("com.beam.agent."));
    }
}
