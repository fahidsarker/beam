//! `install.sh` and `update.sh`, with stand-ins for the network and for beam itself.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Answers for GitHub from the files in `$FAKE`.
const CURL: &str = r#"#!/bin/sh
file=/dev/stdout
while [ $# -gt 0 ]; do
    case $1 in
        -o) file=$2; shift ;;
        -w) shift ;;
        https://*) url=$1 ;;
    esac
    shift
done
echo "$url" >>"$FAKE/downloads"
case $url in
    */releases/latest) cat "$FAKE/latest" ;;
    */latest/download/*) cat "$FAKE/release.tar.gz" >"$file" ;;
    */main/install.sh) cat "$INSTALLER" ;;
    *) exit 22 ;;
esac
"#;

struct Computer {
    shell: Option<&'static str>,
    temp: tempfile::TempDir,
}

impl Computer {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        for folder in ["home", "tools", "fake"] {
            fs::create_dir(temp.path().join(folder)).unwrap();
        }
        write_program(&temp.path().join("tools/curl"), CURL);
        Self {
            shell: Some("/bin/zsh"),
            temp,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// A beam that only knows its version, whether it is running, and how to restart.
    fn beam(&self, version: &str) -> String {
        let fake = self.path("fake");
        let fake = fake.display();
        format!(
            "#!/bin/sh\ncase $1 in\n--version) echo 'beam {version}' ;;\n\
             status) cat '{fake}/status' ;;\n\
             restart) echo {version} >>'{fake}/restarted'; test ! -e '{fake}/broken' ;;\nesac\n"
        )
    }

    fn release(&self, version: &str, program: &str) {
        let latest = format!("https://github.com/fahidsarker/beam/releases/tag/v{version}");
        fs::write(self.path("fake/latest"), latest).unwrap();
        write_program(&self.path("fake/beam"), program);
        let packed = Command::new("tar")
            .arg("-czf")
            .arg(self.path("fake/release.tar.gz"))
            .arg("-C")
            .arg(self.path("fake"))
            .arg("beam")
            .status();
        assert!(packed.unwrap().success());
    }

    fn run(&self, script: &str, folder: Option<&Path>, in_path: Option<&Path>) -> Output {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut path = self.path("tools").display().to_string();
        if let Some(folder) = in_path {
            path += &format!(":{}", folder.display());
        }
        let mut command = Command::new("sh");
        command
            .arg(project.join(script))
            .env_clear()
            .env("PATH", path + ":/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", self.path("home"))
            .env("FAKE", self.path("fake"))
            .env("INSTALLER", project.join("install.sh"));
        if let Some(shell) = self.shell {
            command.env("SHELL", shell);
        }
        if let Some(folder) = folder {
            command.env("BEAM_INSTALL_DIR", folder);
        }
        command.output().unwrap()
    }
}

fn write_program(file: &Path, text: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
}

fn succeeded(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn failed(output: Output) -> String {
    assert!(!output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn installing_makes_beam_ready_to_use() {
    let computer = Computer::new();
    computer.release("1.0.0", &computer.beam("1.0.0"));
    let said = succeeded(computer.run("install.sh", None, None));
    let program = computer.path("home/.local/bin/beam");
    assert!(said.contains(&format!("Installed beam 1.0.0 in {}", program.display())));
    assert!(said.contains("beam setup"), "{said}");
    let system = std::env::consts::OS;
    let processor = std::env::consts::ARCH.replace("aarch64", "arm64");
    let download = format!("/releases/latest/download/beam-{system}-{processor}.tar.gz\n");
    assert!(computer.read("fake/downloads").ends_with(&download));

    // New terminals find it, and installing again doesn't add the folder twice.
    succeeded(computer.run("install.sh", None, None));
    let settings = computer.read("home/.zshrc");
    let line = format!(
        "export PATH=\"{}:$PATH\"\n",
        program.parent().unwrap().display()
    );
    assert_eq!(settings.matches(&line).count(), 1, "{settings}");
    assert!(!computer.path("fake/restarted").exists());
}

#[test]
fn the_path_is_only_changed_for_known_shells() {
    let is_linux = cfg!(target_os = "linux");
    for (shell, file) in [
        (Some("/bin/bash"), is_linux.then_some(".bashrc")),
        (Some("/usr/bin/fish"), None),
        (None, None),
    ] {
        let mut computer = Computer::new();
        computer.shell = shell;
        computer.release("1.0.0", &computer.beam("1.0.0"));
        let said = succeeded(computer.run("install.sh", None, None));
        assert!(said.contains("  export PATH="), "{shell:?}: {said}");
        assert!(said.contains("beam setup"), "{shell:?}: {said}");
        if shell.is_none() {
            // Then bash, which is `sh` on macOS, looks up the shell of the user by itself.
            continue;
        }
        let changed: Vec<_> = fs::read_dir(computer.path("home"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".local")
            .collect();
        assert_eq!(changed, Vec::from_iter(file), "{shell:?}");
    }
}

#[test]
fn a_folder_that_is_in_the_path_needs_no_change() {
    let computer = Computer::new();
    computer.release("1.0.0", &computer.beam("1.0.0"));
    let folder = computer.path("my programs");
    let said = succeeded(computer.run("install.sh", Some(&folder), Some(&folder)));
    assert!(folder.join("beam").exists());
    assert!(!said.contains("PATH"), "{said}");
    assert!(!computer.path("home/.zshrc").exists());

    // Also with a slash at the end. The beam that is there now was set up before.
    let slash = folder.join("");
    let said = succeeded(computer.run("install.sh", Some(&slash), Some(&slash)));
    assert!(
        !said.contains("PATH") && !said.contains("beam setup"),
        "{said}"
    );

    // Another beam that is found first is pointed out.
    write_program(&computer.path("tools/beam"), &computer.beam("0.9.0"));
    let said = succeeded(computer.run("install.sh", Some(&folder), Some(&folder)));
    let other = computer.path("tools/beam").display().to_string();
    assert!(said.contains(&format!("Another beam comes first in your PATH: {other}")));

    let error = failed(computer.run("install.sh", Some(Path::new("bin")), None));
    assert!(error.contains("has to be a full path"), "{error}");
}

#[test]
fn updating_replaces_beam_where_it_is_and_restarts_it() {
    let computer = Computer::new();
    let folder = computer.path("elsewhere");
    let program = folder.join("beam");
    write_program(&program, &computer.beam("1.0.0"));
    computer.release("1.1.0", &computer.beam("1.1.0"));
    fs::write(computer.path("fake/status"), "beam isn't running. Start it").unwrap();
    let said = succeeded(computer.run("update.sh", None, Some(&folder)));
    assert!(said.contains("Updating beam from 1.0.0 to 1.1.0"), "{said}");
    assert_eq!(
        fs::read_to_string(&program).unwrap(),
        computer.beam("1.1.0")
    );
    assert!(!computer.path("fake/restarted").exists());

    computer.release("1.2.0", &computer.beam("1.2.0"));
    fs::write(
        computer.path("fake/status"),
        "beam 1.1.0 is running (process 7)",
    )
    .unwrap();
    succeeded(computer.run("update.sh", None, Some(&folder)));
    assert_eq!(computer.read("fake/restarted"), "1.2.0\n");

    // There is nothing newer now.
    fs::remove_file(computer.path("fake/downloads")).unwrap();
    let said = succeeded(computer.run("update.sh", None, Some(&folder)));
    assert_eq!(
        said,
        "beam 1.2.0 is up to date. The latest release is 1.2.0.\n"
    );
    assert!(!computer.read("fake/downloads").contains("tar.gz"));
    assert_eq!(computer.read("fake/restarted"), "1.2.0\n");
    assert!(!computer.path("home/.local").exists());

    // One that was built from the source is not replaced by an older release.
    write_program(&program, &computer.beam("1.10.0"));
    let said = succeeded(computer.run("update.sh", None, Some(&folder)));
    assert!(said.contains("beam 1.10.0 is up to date"), "{said}");

    // Outside the PATH, the folder has to be named. The new beam stays if it can't restart.
    write_program(&program, &computer.beam("1.1.0"));
    fs::write(computer.path("fake/broken"), "").unwrap();
    let error = failed(computer.run("update.sh", Some(&folder), None));
    assert!(error.contains("Restart it with: beam restart"), "{error}");
    assert_eq!(
        fs::read_to_string(&program).unwrap(),
        computer.beam("1.2.0")
    );
}

#[test]
fn a_failed_update_keeps_the_old_beam() {
    let computer = Computer::new();
    let error = failed(computer.run("update.sh", None, None));
    assert!(error.contains("beam isn't installed in"), "{error}");

    let program = computer.path("home/.local/bin/beam");
    write_program(&program, &computer.beam("1.0.0"));
    let update = || failed(computer.run("update.sh", None, None));
    fs::write(
        computer.path("fake/latest"),
        "https://github.com/fahidsarker/beam/releases",
    )
    .unwrap();
    assert!(update().contains("there is no release yet"));

    // Its files aren't there yet.
    computer.release("1.1.0", &computer.beam("1.1.0"));
    fs::remove_file(computer.path("fake/release.tar.gz")).unwrap();
    assert!(update().contains("can't download beam"));

    computer.release("1.1.0", "#!/bin/sh\nexit 1\n");
    assert!(update().contains("doesn't run on this computer"));
    assert_eq!(
        fs::read_to_string(&program).unwrap(),
        computer.beam("1.0.0")
    );
    assert_eq!(fs::read_dir(program.parent().unwrap()).unwrap().count(), 1);
}
