//! What to call things and where to change them, on each system.

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "macos")]
mod macos {
    /// The suggested name if the computer has none.
    pub const DEFAULT_NAME: &str = "my-mac";
    pub const CHECKING: &str = "Checking. macOS may ask you to allow something.";
    pub const CANT_READ_FILE: &str = "macOS doesn't let beam read it. See: beam doctor";
    pub const SLOW_FILE: &str = "it took too long to read. If macOS asks whether beam may read \
                                 it, allow it, then copy it again. See: beam doctor";
    pub const TRYING_FOLDER: &str =
        "Checking that beam can save files there. macOS may ask you to allow it.";
    pub const TRYING_MOUNT: &str =
        "Checking that beam can use the folder. macOS may ask you to allow it.";
    pub const FOLDER_WAITING: &str = "macOS is asking whether beam may use this folder";
    pub const ANSWER_FOLDER: &str =
        "Click Allow in the window that macOS shows, then run `beam doctor` again.";
    pub const ALLOW_FOLDER: &str = "Open System Settings > Privacy & Security > Files & Folders, \
                                    and allow the folder for beam";
    pub const ALLOW_CLIPBOARD: &str =
        "Open System Settings > Privacy & Security > Paste from Other Apps, and allow beam.";
    pub const NO_ROUTE: &str = "Open System Settings > Privacy & Security > Local Network, and \
                                allow beam. Also check that the other device is awake and on the \
                                same network.";
}

#[cfg(target_os = "linux")]
mod linux {
    /// The suggested name if the computer has none.
    pub const DEFAULT_NAME: &str = "my-computer";
    pub const CHECKING: &str = "Checking.";
    pub const CANT_READ_FILE: &str = "beam isn't allowed to read it";
    pub const SLOW_FILE: &str = "it took too long to read. Check the disk or network share it is \
                                 on, then copy it again";
    pub const TRYING_FOLDER: &str = "Checking that beam can save files there.";
    pub const TRYING_MOUNT: &str = "Checking that beam can use the folder.";
    pub const FOLDER_WAITING: &str = "the disk or network share with this folder doesn't answer";
    pub const ANSWER_FOLDER: &str = "Check that it is connected, then run `beam doctor` again.";
    pub const ALLOW_FOLDER: &str = "Give yourself access to the folder with chmod or chown";
    pub const ALLOW_CLIPBOARD: &str = "beam can use the clipboard in X11 sessions, and on Wayland if the desktop allows it, like \
         KDE Plasma and Sway. If yours does, tell systemd about it with `systemctl --user \
         import-environment DISPLAY XAUTHORITY WAYLAND_DISPLAY`.";
    pub const NO_ROUTE: &str = "Check that the other device is awake and on the same network, and \
                                that its firewall lets other devices use beam's port.";
}
