use std::fs;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ring::digest;

use super::Service;
use crate::clipboard::has_desktop;
use crate::config::Home;
use crate::util::{check, ignore_missing, private_file};

const NAME: &str = "beam";

/// A systemd service of the user. Where there is no systemd, like in a container, a process that
/// stays when the terminal is closed.
pub struct LinuxService {
    name: String,
    /// Where systemd looks for the user's services.
    folder: PathBuf,
    program: PathBuf,
    home: Home,
}

impl LinuxService {
    pub fn new(home: &Home) -> Result<Self> {
        let settings = match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
            Some(folder) if folder.is_absolute() => folder,
            _ => {
                let user = std::env::home_dir().context("can't find your home folder")?;
                user.join(".config")
            }
        };
        Ok(Self {
            name: name(home),
            folder: settings.join("systemd/user"),
            program: std::env::current_exe()?,
            home: home.clone(),
        })
    }

    fn unit(&self) -> PathBuf {
        self.folder.join(&self.name)
    }

    fn start_service(&self) -> Result<String> {
        let unit = self.unit();
        let write = || {
            fs::create_dir_all(&self.folder)?;
            fs::write(&unit, describe(&self.program, &self.home)?)?;
            anyhow::Ok(())
        };
        write().with_context(|| format!("can't write {}", unit.display()))?;
        for arguments in [
            &["daemon-reload"][..],
            &["enable", &self.name],
            &["restart", &self.name],
        ] {
            systemctl(arguments).context("systemd did not start the background program")?;
        }
        let mut message = "beam is running, and will start when you log in.".to_owned();
        if !has_desktop() && stops_at_logout() {
            message += "\nIt stops when you log out. To keep it running, also after this computer \
                        restarts, run: loginctl enable-linger";
        }
        Ok(message)
    }

    fn start_process(&self) -> Result<String> {
        let mut command = Command::new(&self.program);
        command.arg("--home").arg(self.home.dir());
        if !self.home.has_usual_config() {
            command.arg("--config").arg(self.home.config());
        }
        command
            .arg("daemon")
            // The options above count, not what the terminal has.
            .env_remove("BEAM_CONFIG")
            // So that it doesn't keep a disk busy.
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(private_file(&self.home.log())?);
        // SAFETY: setsid may be called between fork and exec, and takes no arguments.
        unsafe {
            // Closing the terminal doesn't stop programs that have their own session.
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        command.spawn().context("can't start beam")?;
        Ok(
            "beam is running. It won't start when you log in, because systemd can't be used here. \
            Run `beam start` again after a restart."
                .into(),
        )
    }

    /// Stops the program that answers on beam's socket, however it was started.
    fn stop_process(&self) -> Result<bool> {
        let socket = self.home.socket();
        let Some(process) = listener(&socket)? else {
            return Ok(false);
        };
        // SAFETY: the call takes two numbers.
        check(unsafe { libc::kill(process, libc::SIGTERM) })
            .with_context(|| format!("can't stop beam (process {process})"))?;
        for _ in 0..100 {
            // Another one means that something started it again, which the caller finds out.
            if listener(&socket)? != Some(process) {
                return Ok(true);
            }
            sleep(Duration::from_millis(100));
        }
        bail!("beam (process {process}) did not stop in time. Try again");
    }
}

impl Service for LinuxService {
    fn start(&self) -> Result<String> {
        if has_systemd() {
            self.start_service()
        } else {
            self.start_process()
        }
    }

    fn stop(&self) -> Result<bool> {
        let unit = self.unit();
        let was_set_up = unit.exists();
        if was_set_up {
            let has_systemd = has_systemd();
            if has_systemd {
                systemctl(&["disable", "--now", &self.name])?;
            }
            for file in [
                unit,
                // What `enable` adds, in case systemd can't be reached right now.
                self.folder.join("default.target.wants").join(&self.name),
            ] {
                ignore_missing(fs::remove_file(&file))
                    .with_context(|| format!("can't remove {}", file.display()))?;
            }
            if has_systemd {
                systemctl(&["daemon-reload"])?;
            }
        }
        Ok(self.stop_process()? || was_set_up)
    }
}

/// A different home folder gets its own name, so two copies can run on one computer.
fn name(home: &Home) -> String {
    if !home.is_custom() {
        return format!("{NAME}.service");
    }
    let hash = digest::digest(&digest::SHA256, home.dir().as_os_str().as_encoded_bytes());
    format!("{NAME}-{}.service", hex::encode(&hash.as_ref()[..4]))
}

fn has_systemd() -> bool {
    systemctl(&["show", "--property=Version"]).is_ok()
}

fn systemctl(arguments: &[&str]) -> Result<()> {
    let mut command = Command::new("systemctl");
    let output = command.arg("--user").args(arguments).output()?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        bail!("systemctl --user {}: {}", arguments[0], error.trim());
    }
    Ok(())
}

/// Whether systemd stops the user's services when their last session ends.
fn stops_at_logout() -> bool {
    // SAFETY: getuid has no requirements and can't fail.
    let user = unsafe { libc::getuid() }.to_string();
    let mut command = Command::new("loginctl");
    let output = command
        .args(["show-user", &user, "--property=Linger"])
        .output();
    output.is_ok_and(|output| output.stdout.trim_ascii() == b"Linger=no")
}

/// The process that listens on a socket, if there is one.
fn listener(socket: &Path) -> Result<Option<libc::pid_t>> {
    // An error means that nothing listens there.
    let Ok(connection) = UnixStream::connect(socket) else {
        return Ok(None);
    };
    let mut found = MaybeUninit::<libc::ucred>::uninit();
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the size matches, and `found` is only read after a success.
    let found = unsafe {
        check(libc::getsockopt(
            connection.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            found.as_mut_ptr().cast(),
            &mut size,
        ))?;
        found.assume_init()
    };
    ensure!(
        found.pid > 0,
        "beam runs in another container. Stop it there"
    );
    Ok(Some(found.pid))
}

/// The service file. Everything in it is text, and `%` stands for something else.
fn describe(program: &Path, home: &Home) -> Result<String> {
    let text = |path: &Path| {
        let text = path
            .to_str()
            .filter(|text| !text.contains(|c: char| c.is_control()))
            .with_context(|| format!("systemd can't use a path like {}", path.display()))?;
        anyhow::Ok(text.replace('%', "%%"))
    };
    let quoted = |path: &Path| {
        let escaped = text(path)?.replace('\\', "\\\\").replace('"', "\\\"");
        anyhow::Ok(format!("\"{escaped}\""))
    };
    ensure!(
        !program.to_string_lossy().contains(['"', '\'', '\\']),
        "systemd can't start a program with quotes or backslashes in its path: {}",
        program.display()
    );
    let config = if home.has_usual_config() {
        String::new()
    } else {
        format!(" --config {}", quoted(home.config())?)
    };
    // The colon keeps systemd from replacing words that start with a dollar sign.
    Ok(format!(
        r#"[Unit]
Description=beam: send files between your devices
StartLimitIntervalSec=0

[Service]
UnsetEnvironment=BEAM_CONFIG
ExecStart=:{program} --home {home}{config} daemon
Restart=on-failure
RestartSec=10
StandardError=append:{log}

[Install]
WantedBy=default.target
"#,
        program = quoted(program)?,
        home = quoted(home.dir())?,
        log = text(&home.log())?,
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn the_service_file_is_valid_even_with_unusual_paths() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join(r#"a "b" 100% $HOME \n 'c' ü"#);
        let home = Home::open(Some(folder.join("home"))).unwrap();
        let program = temp.path().join("100% $HOME ü");
        fs::write(&program, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let escaped = format!(
            r#""{}/a \"b\" 100%% $HOME \\n 'c' ü/"#,
            temp.path().display()
        );
        let plain = describe(&program, &home).unwrap();
        let expected = format!(
            "ExecStart=:\"{}/100%% $HOME ü\" --home {escaped}home\" daemon\n",
            temp.path().display()
        );
        assert!(plain.contains(&expected), "{plain}");

        let config = folder.join("dotfiles/beam.toml");
        let other = home.clone().with_config(&config).unwrap();
        let text = describe(&program, &other).unwrap();
        let expected = format!(" --config {escaped}dotfiles/beam.toml\" daemon\n");
        assert!(text.contains(&expected), "{text}");

        let file = temp.path().join("beam-test.service");
        fs::write(&file, &text).unwrap();
        let mut command = Command::new("systemd-analyze");
        command.args(["--user", "verify"]).arg(&file);
        match command.env("XDG_RUNTIME_DIR", temp.path()).output() {
            Ok(output) => {
                let answer = String::from_utf8_lossy(&output.stderr);
                // Some mistakes are only mentioned.
                let is_valid = output.status.success() && !answer.contains("beam-test.service");
                assert!(is_valid, "{answer}\n{text}");
            }
            Err(error) => eprintln!("not verified, because systemd-analyze can't run: {error}"),
        }

        let broken = Home::open(Some(temp.path().join("a\nb"))).unwrap();
        assert!(describe(&program, &broken).is_err());
        assert!(describe(&folder.join("beam"), &home).is_err());
    }

    #[test]
    fn each_home_folder_has_its_own_name() {
        let temp = tempfile::tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|folder| {
            let home = Home::open(Some(temp.path().join(folder))).unwrap();
            name(&home)
        });
        assert_ne!(a, b);
        assert!(a.starts_with("beam-") && a.ends_with(".service"));
    }

    #[test]
    fn the_program_behind_a_socket_is_known() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("beam.sock");
        assert_eq!(listener(&socket).unwrap(), None);
        let open = UnixListener::bind(&socket).unwrap();
        let own = std::process::id() as libc::pid_t;
        assert_eq!(listener(&socket).unwrap(), Some(own));
        drop(open);
        assert_eq!(listener(&socket).unwrap(), None, "left behind");
    }
}
