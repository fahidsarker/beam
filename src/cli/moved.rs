//! Commands and options that have another name now. The old ones never run, but say what the new one
//! is.

use std::ffi::OsString;

use clap::error::{ContextKind, ContextValue, ErrorKind};

/// What was typed after `beam` before, and what to type now.
const MOVED: &[(&str, &str)] = &[
    ("mount", "share"),
    ("unmount", "share remove"),
    ("serve", "share"),
    ("serve on", "share resume"),
    ("serve off", "share pause"),
    (
        "receive --auto-approve-from",
        "inbox on <folder> --from <peer>",
    ),
    ("receive --list", "inbox"),
    ("receive --json", "inbox --json"),
    ("receive --stop-from", "inbox off <peer>"),
    (
        "peers add-mirror",
        "peers addresses <peer> --add <address>...",
    ),
    ("send --inbox", "send <path>... --to <peer>"),
];

/// Looks up an unknown command, with everything after it.
pub fn command(words: &[OsString]) -> Option<String> {
    let mut words = words.iter().map(|word| word.to_string_lossy());
    let command = words.next()?;
    let longer = words.next().map(|next| format!("{command} {next}"));
    longer
        .and_then(|longer| find(&longer))
        .or_else(|| find(&command))
}

/// Looks up the option or subcommand that `error` is about. `arguments` are all, with the program.
pub fn argument(error: &clap::Error, arguments: &[OsString]) -> Option<String> {
    let kind = match error.kind() {
        ErrorKind::UnknownArgument => ContextKind::InvalidArg,
        ErrorKind::InvalidSubcommand => ContextKind::InvalidSubcommand,
        _ => return None,
    };
    let Some(ContextValue::String(unknown)) = error.get(kind) else {
        return None;
    };
    find(&format!("{} {unknown}", command_in(arguments)?))
}

fn find(old: &str) -> Option<String> {
    let (old, new) = MOVED.iter().find(|(known, _)| *known == old)?;
    Some(format!("`beam {old}` is now `beam {new}`"))
}

/// The first word that isn't an option, or the value of one.
fn command_in(arguments: &[OsString]) -> Option<&str> {
    let mut arguments = arguments.iter().skip(1);
    loop {
        match arguments.next()?.to_str()? {
            "--home" | "--config" => drop(arguments.next()),
            option if option.starts_with('-') => {}
            command => return Some(command),
        }
    }
}
