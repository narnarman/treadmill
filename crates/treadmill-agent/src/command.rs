//! The executor for agents with a command line.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use treadmill_core::{
    ExecutorConfig, LAST_MESSAGE_FILE_PLACEHOLDER, PROMPT_FILE_PLACEHOLDER, PromptVia,
    strip_control_sequences,
};
use treadmill_proc::{BASE_ENVIRONMENT, Cancel, Capture, End, Env, Limits, Spec, Stdin};

use crate::usage::{self, Report};
use crate::{AgentError, AgentFiles, AgentOutcome, AgentRequest, AgentStatus, Executor, limit};

/// The variable that tells the program which executor it runs as.
pub const EXECUTOR_VARIABLE: &str = "TREADMILL_EXECUTOR";
/// The variable that tells the program the number of the iteration.
pub const ITERATION_VARIABLE: &str = "TREADMILL_ITERATION";
/// The variable that tells the program the phase: `plan`, `build` or
/// `feedback`.
pub const PHASE_VARIABLE: &str = "TREADMILL_PHASE";
/// The variable that tells the program which attempt of the phase this is.
pub const ATTEMPT_VARIABLE: &str = "TREADMILL_ATTEMPT";

/// Bytes kept of each output stream of a call. A longer stream keeps its
/// beginning and its end; the end is where programs report what they used.
pub const TRANSCRIPT_BYTES: u64 = 16 * 1024 * 1024;

/// The longest prompt that can be passed as an argument, in bytes. Linux
/// takes at most 32 pages per argument, with the byte that ends it; this is
/// that limit for the smallest page size.
pub const MAX_ARGUMENT_PROMPT_BYTES: usize = 32 * 4096 - 1;

/// The longest final message kept in an outcome, in bytes.
pub const MAX_FINAL_MESSAGE_BYTES: usize = 64 * 1024;

/// The longest account of a failure taken over from a program, in bytes.
const MAX_REASON_BYTES: usize = 200;

const DEFAULT_TERM_GRACE: Duration = Duration::from_secs(10);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs an agent program as described by an `[executor.<name>]` table.
///
/// One call is one run of the program, in the working tree, under the
/// process supervisor. The files of the call are named after the phase and
/// the attempt: `build.2.prompt.md`, `build.2.stdout`, `build.2.stderr` and,
/// when the command line asks for one, `build.2.last-message`.
#[derive(Clone, Debug)]
pub struct CommandExecutor {
    config: ExecutorConfig,
    term_grace: Duration,
}

impl CommandExecutor {
    /// An executor for `config`.
    #[must_use]
    pub const fn new(config: ExecutorConfig) -> Self {
        Self {
            config,
            term_grace: DEFAULT_TERM_GRACE,
        }
    }

    /// Sets the time between `SIGTERM` and `SIGKILL` when a call has to be
    /// stopped. Default: ten seconds.
    #[must_use]
    pub const fn with_term_grace(mut self, term_grace: Duration) -> Self {
        self.term_grace = term_grace;
        self
    }

    /// The configuration the executor was made from.
    #[must_use]
    pub const fn config(&self) -> &ExecutorConfig {
        &self.config
    }
}

pub(crate) fn invalid(message: String) -> AgentError {
    AgentError::InvalidRequest(message)
}

pub(crate) fn io_error(what: &'static str, path: &Path) -> impl FnOnce(io::Error) -> AgentError {
    let path = path.to_owned();
    move |source| AgentError::Io { what, path, source }
}

/// `argument` with each placeholder replaced by its path. A placeholder
/// without a path stays as it is.
fn fill(argument: &str, paths: &[(&str, Option<&Path>)]) -> OsString {
    let mut out = OsString::new();
    let mut rest = argument;
    loop {
        let next = paths
            .iter()
            .filter_map(|(placeholder, path)| {
                Some((rest.find(placeholder)?, *placeholder, (*path)?))
            })
            .min_by_key(|(position, ..)| *position);
        let Some((position, placeholder, path)) = next else {
            out.push(rest);
            return out;
        };
        out.push(&rest[..position]);
        out.push(path);
        rest = &rest[position + placeholder.len()..];
    }
}

/// Writes a file that only the owner can read.
pub(crate) fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

/// How many earlier calls of one number keep their files.
const EARLIER_CALLS: u32 = 3;

/// Moves the files of an earlier call with the same `stem` out of the way:
/// `build.1.stdout` becomes `build.1.earlier-1.stdout`, and what had that
/// name `build.1.earlier-2.stdout`. A call has the number of an earlier one
/// when the engine was gone in the middle of that one and the work is taken
/// up again, and what it had printed is then all there is to say how far it
/// got.
///
/// Nothing here stands in the way of the call. What cannot be moved is
/// written over, as is what is not a plain file.
pub(crate) fn set_earlier_aside(out_dir: &Path, stem: &str) {
    let kinds = ["prompt.md", "stdout", "stderr", "last-message"];
    let name = |back: u32, kind: &str| match back {
        0 => out_dir.join(format!("{stem}.{kind}")),
        back => out_dir.join(format!("{stem}.earlier-{back}.{kind}")),
    };
    let plain = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
    };
    if !kinds.iter().any(|kind| plain(&name(0, kind))) {
        return;
    }
    // The files of one call move together, so that a number never stands
    // for the parts of two.
    for kind in kinds {
        let _ = fs::remove_file(name(EARLIER_CALLS, kind));
        for back in (0..EARLIER_CALLS).rev() {
            let from = name(back, kind);
            if plain(&from) {
                let _ = fs::rename(&from, name(back + 1, kind));
            }
        }
    }
}

/// Up to `limit` bytes from the start of a regular file. Anything that
/// cannot be read that way is read as nothing: after a call has run, its
/// outcome must be reported whatever state its files are in.
fn read_start(path: &Path, limit: u64) -> Vec<u8> {
    // A program chooses what it leaves at a path it was given. Something
    // other than a plain file (a link to elsewhere, a pipe that would block
    // the reader) is not opened.
    let plain = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file());
    let mut content = Vec::new();
    if plain
        && let Ok(file) = File::open(path)
        && file.take(limit).read_to_end(&mut content).is_err()
    {
        content.clear();
    }
    content
}

/// Up to `limit` bytes from the end of a regular file, or nothing.
fn read_end(path: &Path, limit: usize) -> Vec<u8> {
    let plain = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file());
    let mut content = Vec::new();
    if plain && let Ok(mut file) = File::open(path) {
        let back = i64::try_from(limit).unwrap_or(i64::MAX);
        // Seeking to before the start fails for a short file; then the
        // whole file is the end.
        let placed = file
            .seek(SeekFrom::End(-back))
            .or_else(|_| file.seek(SeekFrom::Start(0)));
        if placed.is_err() || file.take(limit as u64).read_to_end(&mut content).is_err() {
            content.clear();
        }
    }
    content
}

/// `text` as one line that is safe to print and at most `limit` bytes long.
pub(crate) fn one_line(text: &str, limit: usize) -> String {
    let clean = strip_control_sequences(text);
    let mut line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.len() > limit {
        let mut end = limit;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str("...");
    }
    line
}

/// The agent's last words, fit to be kept: printable, bounded, or nothing.
pub(crate) fn final_message(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let mut text = strip_control_sequences(&text).trim().to_owned();
    if text.len() > MAX_FINAL_MESSAGE_BYTES {
        let mut end = MAX_FINAL_MESSAGE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    (!text.is_empty()).then_some(text)
}

impl CommandExecutor {
    /// Says how a call ended that did not end well by itself: for a used-up
    /// allowance or for another reason.
    fn failure(&self, what: String, report: &Report, stdout: &[u8], stderr: &[u8]) -> AgentStatus {
        let patterns = &self.config.limit_patterns;
        // When the program gave its own account of the failure, that is
        // what is searched, even if the account is empty. The end of its
        // output is searched only when it gave none.
        let said = if report.failed {
            report.error_text.as_deref().unwrap_or_default().as_bytes()
        } else {
            limit::tail(stdout)
        };
        if report.throttled
            || limit::mentions(patterns, said)
            || limit::mentions(patterns, limit::tail(stderr))
        {
            return AgentStatus::RateLimited { until: None };
        }
        let reason = match report
            .error
            .as_deref()
            .map(|error| one_line(error, MAX_REASON_BYTES))
        {
            Some(error) if !error.is_empty() => format!("{what}: {error}"),
            _ => what,
        };
        AgentStatus::Failed { reason }
    }
}

/// Where a call works and where its record goes, as absolute paths. The
/// directory for the record is made, for its owner only.
///
/// # Errors
///
/// Returns an error when the working tree is not a directory, when the
/// record would lie inside it, or when the directory cannot be made.
pub(crate) fn place(request: &AgentRequest<'_>) -> Result<(PathBuf, PathBuf), AgentError> {
    // The program starts in the working tree, so every path it is given
    // must hold from there.
    let absolute = |path: &Path| {
        std::path::absolute(path).map_err(io_error("cannot make an absolute path of", path))
    };
    let workdir = absolute(request.workdir)?;
    let out_dir = absolute(request.out_dir)?;
    if !workdir.is_dir() {
        return Err(invalid(format!(
            "the working tree {} is not a directory",
            workdir.display()
        )));
    }
    // Compared as the places they really are: a symbolic link or a
    // `..` on the way must not lead the record into the tree unnoticed.
    let real_workdir = workdir
        .canonicalize()
        .map_err(io_error("cannot resolve", &workdir))?;
    let real_out_dir = resolve_existing(&out_dir).map_err(io_error("cannot resolve", &out_dir))?;
    if real_out_dir.starts_with(&real_workdir) {
        return Err(invalid(format!(
            "the output directory {} is inside the working tree {}; the record of a call \
             must not be part of the change the call makes",
            out_dir.display(),
            workdir.display()
        )));
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&out_dir)
        .map_err(io_error("cannot create", &out_dir))?;
    Ok((workdir, out_dir))
}

/// Where `path` really is: symbolic links and `..` are resolved for the
/// part of it that exists, and the part that does not exist yet is added
/// as it was written.
fn resolve_existing(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match existing.canonicalize() {
            Ok(resolved) => {
                return Ok(missing
                    .iter()
                    .rev()
                    .fold(resolved, |path, part| path.join(part)));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A name that is not a plain one (`..`) below a directory
                // that is missing cannot be followed anywhere.
                let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                    return Err(error);
                };
                missing.push(name.to_owned());
                existing = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

impl Executor for CommandExecutor {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn run(&self, request: &AgentRequest<'_>, cancel: &Cancel) -> Result<AgentOutcome, AgentError> {
        let config = &self.config;
        let Some((program, arguments)) = config
            .argv
            .split_first()
            .filter(|(program, _)| !program.trim().is_empty())
        else {
            return Err(invalid(format!(
                "the executor {} has no program to run",
                config.name
            )));
        };
        if request.prompt.trim().is_empty() {
            return Err(invalid("the prompt is empty".to_owned()));
        }

        let timeout = match request.time_left {
            Some(left) if left.is_zero() => {
                return Err(invalid("there is no time left for the call".to_owned()));
            }
            Some(left) => config.timeout.min(left),
            None => config.timeout,
        };

        let (workdir, out_dir) = place(request)?;

        let stem = format!("{}.{}", request.phase, request.attempt);
        let file = |kind: &str| out_dir.join(format!("{stem}.{kind}"));
        let wants_last_message = arguments
            .iter()
            .any(|argument| argument.contains(LAST_MESSAGE_FILE_PLACEHOLDER));
        let files = AgentFiles {
            prompt: file("prompt.md"),
            stdout: file("stdout"),
            stderr: file("stderr"),
            last_message: wants_last_message.then(|| file("last-message")),
        };

        set_earlier_aside(&out_dir, &stem);
        write_private(&files.prompt, request.prompt.as_bytes())
            .map_err(io_error("cannot write", &files.prompt))?;
        // The supervisor fills these. Made here first, they are the
        // owner's alone even in a directory that others can enter: what an
        // agent prints is not for everyone on the machine.
        for path in [&files.stdout, &files.stderr] {
            write_private(path, b"").map_err(io_error("cannot write", path))?;
        }
        if let Some(path) = &files.last_message {
            // A message left by an earlier call with the same attempt
            // number must not be taken for this call's.
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error("cannot remove", path)(error)),
            }
        }

        let via_file = config.prompt_via == PromptVia::File;
        let paths = [
            (
                PROMPT_FILE_PLACEHOLDER,
                via_file.then_some(files.prompt.as_path()),
            ),
            (LAST_MESSAGE_FILE_PLACEHOLDER, files.last_message.as_deref()),
        ];
        let mut args: Vec<OsString> = arguments
            .iter()
            .map(|argument| fill(argument, &paths))
            .collect();
        let mut stdin = Stdin::Empty;
        match config.prompt_via {
            PromptVia::Stdin => stdin = Stdin::File(files.prompt.clone()),
            PromptVia::File => {
                let named = arguments
                    .iter()
                    .any(|argument| argument.contains(PROMPT_FILE_PLACEHOLDER));
                if !named {
                    args.push(files.prompt.clone().into());
                }
            }
            PromptVia::Arg => {
                if request.prompt.len() > MAX_ARGUMENT_PROMPT_BYTES {
                    return Err(AgentError::PromptTooLong {
                        len: request.prompt.len(),
                        max: MAX_ARGUMENT_PROMPT_BYTES,
                    });
                }
                if request.prompt.contains('\0') {
                    return Err(invalid(
                        "the prompt contains a NUL character, which cannot be part of an \
                         argument; use prompt_via = \"stdin\" or \"file\""
                            .to_owned(),
                    ));
                }
                // Text that starts with a hyphen in the place of an
                // argument is an option to most programs. After `--` it is
                // not.
                let guarded = arguments.last().is_some_and(|last| last == "--");
                if request.prompt.starts_with('-') && !guarded {
                    return Err(invalid(format!(
                        "the prompt starts with a hyphen, and as an argument {program} could \
                         take it for an option; end argv with \"--\" if the program knows \
                         that sign, or use prompt_via = \"stdin\" or \"file\""
                    )));
                }
                args.push(request.prompt.into());
            }
        }

        let spec = Spec {
            program: program.into(),
            args,
            cwd: Some(workdir.clone()),
            stdin,
            env: Env {
                inherit: BASE_ENVIRONMENT
                    .iter()
                    .map(OsString::from)
                    .chain(config.env_allow.iter().map(OsString::from))
                    .collect(),
                set: vec![
                    (EXECUTOR_VARIABLE.into(), OsString::from(&config.name)),
                    (ITERATION_VARIABLE.into(), request.iter.to_string().into()),
                    (PHASE_VARIABLE.into(), request.phase.as_str().into()),
                    (ATTEMPT_VARIABLE.into(), request.attempt.to_string().into()),
                ],
            },
            limits: Limits {
                timeout,
                idle_timeout: config.idle_timeout,
                max_output_bytes: Some(config.max_output),
                term_grace: self.term_grace,
                drain_timeout: DRAIN_TIMEOUT,
            },
            capture: Capture {
                stdout: files.stdout.clone(),
                stderr: files.stderr.clone(),
                max_bytes: TRANSCRIPT_BYTES,
            },
            confinement: None,
        };
        // Confined, the program sees the working tree and, of the record
        // of the call, only what it is handed: the prompt to read, and the
        // file for its last message to fill. That file has to be there to
        // be handed over.
        let mut writable = vec![workdir.as_path()];
        let mut readable = Vec::new();
        if !request.sandbox.is_none() {
            if via_file {
                readable.push(files.prompt.as_path());
            }
            if let Some(path) = &files.last_message {
                write_private(path, b"").map_err(io_error("cannot write", path))?;
                writable.push(path.as_path());
            }
        }
        let spec = request.sandbox.wrap_with(spec, &writable, &readable);
        let outcome = treadmill_proc::run(&spec, cancel)?;

        // From here on the call has happened and has to be accounted for:
        // nothing below returns an error.
        let stdout = read_start(&files.stdout, TRANSCRIPT_BYTES + 1024);
        let stderr = read_end(&files.stderr, limit::TAIL_BYTES);
        let report = usage::read(config.usage_parser, &stdout);

        let status = match outcome.end {
            End::TimedOut => AgentStatus::TimedOut,
            End::Stalled => AgentStatus::Stalled,
            End::Cancelled => AgentStatus::Cancelled,
            End::OutputLimit => AgentStatus::Failed {
                reason: format!(
                    "printed more than {} bytes and was stopped",
                    config.max_output
                ),
            },
            End::Exited { code: 0 } if !report.failed => AgentStatus::Completed,
            End::Exited { code: 0 } => self.failure(
                "exited with code 0 and reported a failure".to_owned(),
                &report,
                &stdout,
                &stderr,
            ),
            End::Exited { code } => self.failure(
                format!("exited with code {code}"),
                &report,
                &stdout,
                &stderr,
            ),
            End::Signaled { signal } => self.failure(
                format!("was killed by signal {signal}"),
                &report,
                &stdout,
                &stderr,
            ),
        };

        let written = files
            .last_message
            .as_deref()
            .map(|path| read_start(path, MAX_FINAL_MESSAGE_BYTES as u64 + 4))
            .filter(|content| !content.is_empty());
        let final_message = written
            .as_deref()
            .or(report.final_message.as_deref().map(str::as_bytes))
            .and_then(final_message);

        Ok(AgentOutcome {
            status,
            usage: report.usage,
            duration: outcome.duration,
            end: outcome.end,
            final_message,
            files,
            output_bytes: outcome.stdout.bytes.saturating_add(outcome.stderr.bytes),
            leftover: outcome.leftover,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_replaced_wherever_they_stand() {
        let prompt = Path::new("/out/build.1.prompt.md");
        let last = Path::new("/out/build.1.last-message");
        let both = [
            (PROMPT_FILE_PLACEHOLDER, Some(prompt)),
            (LAST_MESSAGE_FILE_PLACEHOLDER, Some(last)),
        ];
        assert_eq!(fill("--verbose", &both), "--verbose");
        assert_eq!(fill("{prompt_file}", &both), "/out/build.1.prompt.md");
        assert_eq!(
            fill("--out={last_message_file},{prompt_file}!", &both),
            "--out=/out/build.1.last-message,/out/build.1.prompt.md!"
        );
        assert_eq!(
            fill("{prompt_file}{prompt_file}", &both),
            "/out/build.1.prompt.md/out/build.1.prompt.md"
        );
        // Other braces are nobody's business.
        assert_eq!(fill("{other} {prompt_file", &both), "{other} {prompt_file");

        // Without a path a placeholder stays.
        let only_last = [
            (PROMPT_FILE_PLACEHOLDER, None),
            (LAST_MESSAGE_FILE_PLACEHOLDER, Some(last)),
        ];
        assert_eq!(
            fill("{prompt_file}:{last_message_file}", &only_last),
            "{prompt_file}:/out/build.1.last-message"
        );
    }

    #[test]
    fn a_path_is_not_searched_for_placeholders() {
        let odd = Path::new("/out/{last_message_file}/p");
        let last = Path::new("/out/last");
        let paths = [
            (PROMPT_FILE_PLACEHOLDER, Some(odd)),
            (LAST_MESSAGE_FILE_PLACEHOLDER, Some(last)),
        ];
        assert_eq!(
            fill("{prompt_file} {last_message_file}", &paths),
            "/out/{last_message_file}/p /out/last"
        );
    }

    #[test]
    fn the_end_of_a_file_is_read_whatever_its_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream");
        fs::write(&path, b"0123456789").unwrap();
        assert_eq!(read_end(&path, 4), b"6789");
        assert_eq!(read_end(&path, 10), b"0123456789");
        assert_eq!(read_end(&path, 11), b"0123456789");
        assert_eq!(read_end(&path, 0), b"");
        assert_eq!(read_start(&path, 4), b"0123");
        assert_eq!(read_start(&path, 99), b"0123456789");
        fs::write(&path, b"").unwrap();
        assert_eq!(read_end(&path, 4), b"");
        // What is not a plain file is read as nothing.
        assert_eq!(read_end(dir.path(), 4), b"");
        assert_eq!(read_start(dir.path(), 4), b"");
        assert_eq!(read_end(&dir.path().join("missing"), 4), b"");
        assert_eq!(read_start(&dir.path().join("missing"), 4), b"");
    }

    #[test]
    fn a_reason_is_one_printable_bounded_line() {
        assert_eq!(one_line("error_max_turns", 200), "error_max_turns");
        assert_eq!(
            one_line("first\n\tsecond  \u{1b}[31mred\u{1b}[0m\u{7}", 200),
            "first second red"
        );
        assert_eq!(one_line("abcdef", 3), "abc...");
        // Cut between characters, never inside one.
        assert_eq!(one_line("가나다", 4), "가...");
        assert_eq!(one_line("", 10), "");
    }

    #[test]
    fn a_final_message_is_printable_and_bounded_or_nothing() {
        assert_eq!(
            final_message(b"  Done.\nTwo files changed.\n\n").as_deref(),
            Some("Done.\nTwo files changed.")
        );
        assert_eq!(
            final_message(b"\x1b]0;title\x07ok \x1b[1mbold\x1b[0m").as_deref(),
            Some("ok bold")
        );
        assert_eq!(final_message(b" \n\t "), None);
        assert_eq!(final_message(b""), None);
        // Bytes that are no text become the replacement character.
        assert_eq!(final_message(b"a\xffb").as_deref(), Some("a\u{fffd}b"));

        let long = "가".repeat(MAX_FINAL_MESSAGE_BYTES);
        let kept = final_message(long.as_bytes()).unwrap();
        assert!(kept.len() <= MAX_FINAL_MESSAGE_BYTES);
        assert!(kept.len() > MAX_FINAL_MESSAGE_BYTES - 3);
        assert!(kept.chars().all(|character| character == '가'));
    }
}
