use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

pub const USAGE: &str = "\
Usage: greenpoint <run|watch> [OPTIONS] -- CMD [ARGS...]

  --path PATH         Own this literal file or directory (repeatable)
  --slice NAME        State and lock identity [hash of owned paths]
  --lock-timeout-s S  Maximum wait per lock [600]
  --message TEXT      Commit message [greenpoint: tests pass]
  --trailer 'K: V'    Append a Git trailer (repeatable)
  --log FILE          Append step records in JSON Lines format
  --quiet             Suppress the child command's stdout and stderr
  --allow-hooks       Run Git commit hooks for checkpoints
  --dry-run           Record state and events without staging or committing

Watch options:
  --watch DIR         Directory to poll [.]
  --ext EXT           Match this extension (repeatable, default all files)
  --interval-ms MS    Time between polls [500]";

pub struct Watch {
    pub directory: PathBuf,
    pub extensions: Vec<OsString>,
    pub interval: Duration,
}

pub struct Options {
    pub watch: Option<Watch>,
    pub paths: Vec<PathBuf>,
    pub slice: Option<OsString>,
    pub lock_timeout: Duration,
    pub message: String,
    pub log: Option<PathBuf>,
    pub dry_run: bool,
    pub allow_hooks: bool,
    pub quiet: bool,
    pub command: Command,
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Option<Options>, String> {
    let mut watch = match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("run") => None,
        Some("watch") => Some(Watch {
            directory: PathBuf::from("."),
            extensions: Vec::new(),
            interval: Duration::from_millis(500),
        }),
        Some("-h" | "--help") => return Ok(None),
        _ => return Err("expected 'run' or 'watch'".into()),
    };

    let mut paths = Vec::new();
    let mut slice = None;
    let mut lock_timeout = Duration::from_secs(600);
    let mut message = String::from("greenpoint: tests pass");
    let mut trailers = Vec::new();
    let mut log = None;
    let mut dry_run = false;
    let mut allow_hooks = false;
    let mut quiet = false;
    loop {
        let flag = args.next().ok_or("expected '--' followed by a command")?;
        let mut value = || {
            args.next()
                .filter(|value| !value.is_empty() && value != "--")
                .ok_or_else(|| format!("missing value for {}", flag.to_string_lossy()))
        };
        match flag.to_str() {
            Some("--") => break,
            Some("-h" | "--help") => return Ok(None),
            Some("--path") => paths.push(PathBuf::from(value()?)),
            Some("--slice") => slice = Some(value()?),
            Some("--lock-timeout-s") => {
                let seconds = utf8(value()?, "--lock-timeout-s")?
                    .parse::<u64>()
                    .map_err(|_| "--lock-timeout-s must be a non-negative integer")?;
                lock_timeout = Duration::from_secs(seconds);
            }
            Some("--message") => message = utf8(value()?, "--message")?,
            Some("--trailer") => {
                let trailer = utf8(value()?, "--trailer")?;
                if trailer.contains(['\n', '\r'])
                    || !trailer.split_once(": ").is_some_and(|(key, text)| {
                        !key.is_empty() && !text.is_empty() && !key.contains(char::is_whitespace)
                    })
                {
                    return Err("expected a single 'K: V' line for --trailer".into());
                }
                trailers.push(trailer);
            }
            Some("--log") => log = Some(PathBuf::from(value()?)),
            Some("--dry-run") => dry_run = true,
            Some("--allow-hooks") => allow_hooks = true,
            Some("--quiet") => quiet = true,
            Some("--watch" | "--ext" | "--interval-ms") => {
                let mode = watch.as_mut().ok_or("watch options require 'watch' mode")?;
                match flag.to_str() {
                    Some("--watch") => mode.directory = PathBuf::from(value()?),
                    Some("--ext") => {
                        let extension = value()?;
                        let bytes = extension.as_bytes();
                        mode.extensions.push(
                            OsStr::from_bytes(bytes.strip_prefix(b".").unwrap_or(bytes)).to_owned(),
                        );
                    }
                    _ => {
                        let millis = utf8(value()?, "--interval-ms")?
                            .parse::<u64>()
                            .ok()
                            .filter(|millis| *millis > 0)
                            .ok_or("--interval-ms must be a positive integer")?;
                        mode.interval = Duration::from_millis(millis);
                    }
                }
            }
            _ => return Err(format!("unknown option {}", flag.to_string_lossy())),
        }
    }
    if paths.is_empty() && !dry_run {
        return Err("at least one --path is required unless --dry-run is set".into());
    }
    if !trailers.is_empty() {
        message.push_str("\n\n");
        message.push_str(&trailers.join("\n"));
    }
    let program = args.next().ok_or("missing command after '--'")?;
    let mut command = Command::new(program);
    command.args(args);
    Ok(Some(Options {
        watch,
        paths,
        slice,
        lock_timeout,
        message,
        log,
        dry_run,
        allow_hooks,
        quiet,
        command,
    }))
}

fn utf8(argument: OsString, option: &str) -> Result<String, String> {
    argument
        .into_string()
        .map_err(|_| format!("{option} requires UTF-8 text"))
}
