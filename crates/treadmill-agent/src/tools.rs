//! What a model may do in a working tree.
//!
//! A model that is talked to directly ([`chat`](crate::chat)) can only
//! write text. Everything it does to the repository it does by calling one
//! of the functions here: read a file, list a directory, search, write,
//! edit, run a program, say that it is done. The set is small on purpose.
//! Each function is one a small model can be told about in a sentence, and
//! each answer is short enough to be read back by it.
//!
//! # What holds for every call
//!
//! * **A path stays inside the working tree.** It is relative, has no
//!   `..`, and no symbolic link on the way leads out of the tree or into
//!   its `.git`. This keeps a confused model from wandering; it is not a
//!   sandbox. A program started by `run` can do whatever the engine's user
//!   can.
//! * **An answer has an upper size.** A long file is read in parts, a long
//!   listing and a long output are cut, and the answer says so and how to
//!   get the rest.
//! * **A mistake is an answer, not an error.** A missing file, an argument
//!   of the wrong type, a text to replace that is there twice: the model is
//!   told what was wrong in a sentence it can act on ([`ToolOutcome::Failed`]).
//! * **`run` starts only what was allowed by name.** There is no shell: the
//!   command is split into words here, and its first word must be on the
//!   list. With an empty list the function is not offered at all.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Map, Value, json};
use treadmill_proc::{BASE_ENVIRONMENT, Cancel, Capture, End, Env, Limits, Sandbox, Spec, Stdin};

use crate::chat::ToolSpec;

/// The sizes that bound what one call reads, writes and answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolLimits {
    /// Most bytes of one answer.
    pub max_result_bytes: usize,
    /// Most bytes `write_file` and `edit_file` put into one file.
    pub max_write_bytes: usize,
    /// Most entries `list_dir` names.
    pub max_entries: usize,
    /// Most lines `search` reports.
    pub max_matches: usize,
    /// Most files `search` opens.
    pub max_search_files: usize,
    /// Files larger than this are not searched.
    pub max_search_file_bytes: u64,
    /// Largest file `read_file` and `edit_file` open, in bytes. A file is
    /// read whole before a part of it is given, so this is what bounds the
    /// memory of one call.
    pub max_file_bytes: u64,
    /// Longest time a program started by `run` gets.
    pub run_timeout: Duration,
    /// Most bytes such a program may print before it is stopped.
    pub run_output_bytes: u64,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            max_result_bytes: 24 * 1024,
            max_write_bytes: 512 * 1024,
            max_entries: 400,
            max_matches: 80,
            max_search_files: 20_000,
            max_search_file_bytes: 1024 * 1024,
            max_file_bytes: 16 * 1024 * 1024,
            run_timeout: Duration::from_secs(300),
            run_output_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Longest list of files `search` takes from git, in bytes.
const MAX_FILE_LIST_BYTES: u64 = 8 * 1024 * 1024;

/// Directories `search` does not go into where it has to walk the tree
/// itself: the repository's own records and the places where build tools
/// keep what they made. In a working tree of git it does not walk: it asks
/// git for the files that are tracked or new and not ignored, and so follows
/// `.gitignore`.
pub const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    "dist",
    "build",
];

/// Characters that mean something to a shell. `run` has no shell, and a
/// command with one of them outside quotes is refused with that said,
/// before a program gets it as a word.
const SHELL_CHARACTERS: &str = "|&;<>()$`*?~{}[]#!\n";

/// How one call ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolOutcome {
    /// It did what was asked. The text is the answer for the model.
    Done(String),
    /// It could not, for a reason the model can do something about. The
    /// text says what.
    Failed(String),
    /// The model called `finish`: it considers the work done. The text is
    /// its summary. Whether the work is any good is not decided here.
    Finished(String),
    /// The engine was asked to stop while a program ran.
    Cancelled,
}

impl ToolOutcome {
    /// The text to give back to the model as the result of the call.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Done(text) => text.clone(),
            Self::Failed(reason) => format!("error: {reason}"),
            Self::Finished(_) => "finished".to_owned(),
            Self::Cancelled => "error: the engine is stopping".to_owned(),
        }
    }
}

/// The functions a model may call in one working tree.
#[derive(Debug)]
pub struct Toolbox {
    root: PathBuf,
    scratch: PathBuf,
    limits: ToolLimits,
    run_allow: Vec<String>,
    env_allow: Vec<String>,
    sandbox: Sandbox,
    serial: AtomicU64,
}

/// A failure the model is told about.
type Refusal = String;

impl Toolbox {
    /// The functions for the working tree `root`. `scratch` is a directory
    /// outside it for the output of programs; `run_allow` names the
    /// programs `run` may start.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` is not a directory that can be
    /// resolved, or `scratch` lies inside it.
    pub fn new(
        root: &Path,
        scratch: &Path,
        limits: ToolLimits,
        run_allow: Vec<String>,
    ) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "the working tree is not a directory",
            ));
        }
        fs::create_dir_all(scratch)?;
        let scratch = fs::canonicalize(scratch)?;
        if scratch.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the directory for program output must be outside the working tree",
            ));
        }
        Ok(Self {
            root,
            scratch,
            limits,
            run_allow,
            env_allow: Vec::new(),
            sandbox: Sandbox::None,
            serial: AtomicU64::new(0),
        })
    }

    /// The same functions with what `run` starts confined by `sandbox`,
    /// which gives the program the working tree to write in. The functions
    /// that read and write files are the engine's own code and stay as
    /// they are: they keep to the tree by themselves.
    #[must_use]
    pub fn confined(mut self, sandbox: Sandbox) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// The same functions with these variables of the engine's environment
    /// given to what `run` starts, on top of the basic ones.
    #[must_use]
    pub fn seeing(mut self, env_allow: Vec<String>) -> Self {
        self.env_allow = env_allow;
        self
    }

    /// The functions, as they are described to the model.
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        let spec = |name: &str, description: &str, properties: Value, required: &[&str]| ToolSpec {
            name: name.to_owned(),
            description: description.to_owned(),
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            }),
        };
        let path = |what: &str| json!({"type": "string", "description": what});
        let mut specs = vec![
            spec(
                "read_file",
                "Read a text file of the repository. Long files are read in parts: \
                 give start_line to go on where the last part ended.",
                json!({
                    "path": path("Path relative to the repository root."),
                    "start_line": {"type": "integer", "minimum": 1,
                                   "description": "First line to read. 1 when left out."},
                    "max_lines": {"type": "integer", "minimum": 1,
                                  "description": "Most lines to read."},
                }),
                &["path"],
            ),
            spec(
                "list_dir",
                "List the files and directories in a directory of the repository. \
                 Directories end with a slash.",
                json!({"path": path("Directory relative to the repository root. \".\" when left out.")}),
                &[],
            ),
            spec(
                "search",
                "Find the lines that contain a text, in the files below a directory. \
                 The text is searched as it is; it is not a pattern.",
                json!({
                    "text": {"type": "string", "description": "The text to look for."},
                    "path": path("Directory or file to search. \".\" when left out."),
                    "ignore_case": {"type": "boolean",
                                    "description": "Whether upper and lower case count as the same."},
                }),
                &["text"],
            ),
            spec(
                "write_file",
                "Create a file with the given content, or replace all of an existing file. \
                 Missing directories are created.",
                json!({
                    "path": path("Path relative to the repository root."),
                    "content": {"type": "string", "description": "The whole content of the file."},
                }),
                &["path", "content"],
            ),
            spec(
                "edit_file",
                "Replace one piece of text in a file. old_text must be in the file exactly \
                 once, with its exact spaces and line breaks; include a few lines around \
                 the change to make it so.",
                json!({
                    "path": path("Path relative to the repository root."),
                    "old_text": {"type": "string", "description": "The text to replace."},
                    "new_text": {"type": "string", "description": "What to put in its place."},
                }),
                &["path", "old_text", "new_text"],
            ),
        ];
        if !self.run_allow.is_empty() {
            specs.push(spec(
                "run",
                &format!(
                    "Run a program in the repository root and get what it printed. \
                     There is no shell: no pipes, no redirection, no wildcards. \
                     These programs may be run: {}. One that runs longer than {} seconds is \
                     stopped.",
                    self.run_allow.join(", "),
                    self.limits.run_timeout.as_secs()
                ),
                json!({"command": {"type": "string",
                                   "description": "The program and its arguments, as on a command line."}}),
                &["command"],
            ));
        }
        specs.push(spec(
            "finish",
            "Say that the work is done. Call this once, when nothing is left to do.",
            json!({"summary": {"type": "string",
                               "description": "What was done, in a few sentences."}}),
            &[],
        ));
        specs
    }

    /// Carries out one call.
    #[must_use]
    pub fn call(&self, name: &str, arguments: &Map<String, Value>, cancel: &Cancel) -> ToolOutcome {
        self.call_within(name, arguments, Duration::MAX, cancel)
    }

    /// Carries out one call that may take `time_left` at most. Only `run`
    /// can take long: its program is stopped at the shorter of this and
    /// [`ToolLimits::run_timeout`].
    #[must_use]
    pub fn call_within(
        &self,
        name: &str,
        arguments: &Map<String, Value>,
        time_left: Duration,
        cancel: &Cancel,
    ) -> ToolOutcome {
        let result = match name {
            "read_file" => self.read_file(arguments),
            "list_dir" => self.list_dir(arguments),
            "search" => self.search(arguments),
            "write_file" => self.write_file(arguments),
            "edit_file" => self.edit_file(arguments),
            "run" if !self.run_allow.is_empty() => {
                return self.run(arguments, time_left, cancel);
            }
            "finish" => {
                return match Arguments::new(arguments, &["summary"])
                    .and_then(|arguments| arguments.text_or("summary", ""))
                {
                    Ok(summary) => ToolOutcome::Finished(summary),
                    Err(reason) => ToolOutcome::Failed(reason),
                };
            }
            other => Err(format!(
                "there is no function `{other}`; the functions are {}",
                self.specs()
                    .iter()
                    .map(|spec| spec.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
        match result {
            Ok(text) => ToolOutcome::Done(self.capped(text)),
            Err(reason) => ToolOutcome::Failed(reason),
        }
    }

    /// Cuts an answer to its upper size, on a character boundary.
    fn capped(&self, mut text: String) -> String {
        let max = self.limits.max_result_bytes;
        if text.len() > max {
            let mut end = max;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push_str("\n[cut here: the answer was too long]");
        }
        text
    }

    /// The place in the working tree a path names. The path may name
    /// something that does not exist yet; what does exist on the way to it
    /// must not lead outside.
    fn resolve(&self, raw: &str) -> Result<PathBuf, Refusal> {
        if raw.is_empty() {
            return Err("the path is empty".to_owned());
        }
        if raw.contains('\0') {
            return Err("the path has a NUL character in it".to_owned());
        }
        let mut path = self.root.clone();
        for component in Path::new(raw).components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => {
                    if name == ".git" {
                        return Err(
                            "`.git` is the repository's own record and is not to be touched"
                                .to_owned(),
                        );
                    }
                    path.push(name);
                    match fs::symlink_metadata(&path) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            let target = fs::canonicalize(&path).map_err(|_| {
                                format!("`{raw}` goes through a symbolic link that leads nowhere")
                            })?;
                            let inside = target.strip_prefix(&self.root).map_err(|_| {
                                format!("`{raw}` goes through a symbolic link that leads out of the repository")
                            })?;
                            if inside.starts_with(".git") {
                                return Err(format!(
                                    "`{raw}` goes through a symbolic link into `.git`"
                                ));
                            }
                        }
                        // What is not there yet cannot lead anywhere.
                        Ok(_) | Err(_) => {}
                    }
                }
                Component::ParentDir => {
                    return Err(format!(
                        "`{raw}` has `..` in it; give the path from the repository root"
                    ));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(format!(
                        "`{raw}` is an absolute path; give the path from the repository root"
                    ));
                }
            }
        }
        Ok(path)
    }

    /// The path as the model is to see it: from the root, with slashes.
    fn shown(&self, path: &Path) -> String {
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        if relative.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            relative.to_string_lossy().into_owned()
        }
    }

    fn read_text(&self, path: &Path, raw: &str) -> Result<String, Refusal> {
        let meta = fs::metadata(path).map_err(|error| missing(raw, &error))?;
        if meta.is_dir() {
            return Err(format!("`{raw}` is a directory; use list_dir"));
        }
        // To open a named pipe is to wait for somebody to write into it,
        // and nothing would end the wait.
        if !meta.is_file() {
            return Err(format!("`{raw}` is not a regular file"));
        }
        if meta.len() > self.limits.max_file_bytes {
            return Err(format!(
                "`{raw}` has {} bytes, and files over {} bytes are not opened here; it is \
                 probably not a file to read or edit by hand",
                meta.len(),
                self.limits.max_file_bytes
            ));
        }
        // The size is asked again while reading: a file can grow, and some
        // files (in /proc) report no size at all.
        let mut bytes = Vec::new();
        fs::File::open(path)
            .and_then(|file| {
                file.take(self.limits.max_file_bytes.saturating_add(1))
                    .read_to_end(&mut bytes)
            })
            .map_err(|error| missing(raw, &error))?;
        if bytes.len() as u64 > self.limits.max_file_bytes {
            return Err(format!(
                "`{raw}` has more than {} bytes, and such files are not opened here",
                self.limits.max_file_bytes
            ));
        }
        String::from_utf8(bytes).map_err(|_| format!("`{raw}` is not a text file"))
    }

    fn read_file(&self, arguments: &Map<String, Value>) -> Result<String, Refusal> {
        let arguments = Arguments::new(arguments, &["path", "start_line", "max_lines"])?;
        let raw = arguments.text("path")?;
        let start = arguments.count_or("start_line", 1)?.max(1);
        let max_lines = arguments.count_or("max_lines", usize::MAX)?.max(1);
        let text = self.read_text(&self.resolve(&raw)?, &raw)?;

        let total = text.lines().count();
        if total == 0 {
            return Ok(format!("`{raw}` is empty"));
        }
        if start > total {
            return Err(format!(
                "`{raw}` has {total} lines; start_line {start} is past its end"
            ));
        }
        // Room for the note about what was left out.
        let budget = self.limits.max_result_bytes.saturating_sub(200);
        let mut body = String::new();
        let mut last = start - 1;
        for (number, line) in text.lines().enumerate().skip(start - 1) {
            if number + 1 - start >= max_lines {
                break;
            }
            if !body.is_empty() && body.len() + line.len() + 1 > budget {
                break;
            }
            if line.len() > budget {
                // One line that is longer than a whole answer. There is no
                // reading on inside a line, so it is said that it is cut
                // and not passed off as read.
                let mut end = budget.saturating_sub(120);
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                let _ = writeln!(
                    body,
                    "{}\n[line {} is {} bytes long; only its first {end} are shown, and \
                     read_file cannot show the rest of it]",
                    &line[..end],
                    number + 1,
                    line.len()
                );
                last = number + 1;
                break;
            }
            body.push_str(line);
            body.push('\n');
            last = number + 1;
        }
        let mut answer = format!("[lines {start} to {last} of {total}]\n{body}");
        if last < total {
            let _ = write!(
                answer,
                "[{} more lines; read on with start_line {}]",
                total - last,
                last + 1
            );
        }
        Ok(answer)
    }

    fn list_dir(&self, arguments: &Map<String, Value>) -> Result<String, Refusal> {
        let arguments = Arguments::new(arguments, &["path"])?;
        let raw = arguments.text_or("path", ".")?;
        let path = self.resolve(&raw)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&path).map_err(|error| match error.kind() {
            io::ErrorKind::NotADirectory => format!("`{raw}` is a file; use read_file"),
            _ => missing(&raw, &error),
        })? {
            let entry = entry.map_err(|error| format!("cannot list `{raw}`: {error}"))?;
            let mut name = entry.file_name().to_string_lossy().into_owned();
            if path == self.root && name == ".git" {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                name.push('/');
            }
            names.push(name);
        }
        names.sort();
        if names.is_empty() {
            return Ok(format!("`{raw}` is an empty directory"));
        }
        let more = names.len().saturating_sub(self.limits.max_entries);
        names.truncate(self.limits.max_entries);
        let mut answer = names.join("\n");
        if more > 0 {
            let _ = write!(answer, "\n[{more} more entries are not shown]");
        }
        Ok(answer)
    }

    fn search(&self, arguments: &Map<String, Value>) -> Result<String, Refusal> {
        let arguments = Arguments::new(arguments, &["text", "path", "ignore_case"])?;
        let needle = arguments.text("text")?;
        if needle.is_empty() {
            return Err("the text to search for is empty".to_owned());
        }
        let raw = arguments.text_or("path", ".")?;
        let ignore_case = arguments.flag_or("ignore_case", false)?;
        let start = self.resolve(&raw)?;
        fs::symlink_metadata(&start).map_err(|error| missing(&raw, &error))?;
        let needle = if ignore_case {
            needle.to_lowercase()
        } else {
            needle
        };

        let mut matches = Vec::new();
        let mut opened = 0;
        let mut cut = None;
        // Depth first, in the order of the names, so that the same search
        // gives the same answer.
        // A file that is named is searched whatever git thinks of it.
        let listed = if start.is_dir() {
            self.files_git_knows(&start)
        } else {
            None
        };
        let mut pending = match listed {
            Some(mut files) => {
                files.sort();
                files.reverse();
                files
            }
            None => vec![start],
        };
        'files: while let Some(path) = pending.pop() {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                let mut children: Vec<PathBuf> = fs::read_dir(&path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|entry| {
                        entry.file_name().to_str().is_none_or(|name| {
                            !SKIPPED_DIRECTORIES.contains(&name)
                                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
                        })
                    })
                    .map(|entry| entry.path())
                    .collect();
                children.sort();
                pending.extend(children.into_iter().rev());
                continue;
            }
            // A link is not followed: its target is found where it is, or
            // is outside.
            if !meta.is_file() || meta.len() > self.limits.max_search_file_bytes {
                continue;
            }
            if opened == self.limits.max_search_files {
                cut = Some("too many files; search a directory further down");
                break;
            }
            opened += 1;
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            // A file with a NUL in it is not text.
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            if text.contains('\0') {
                continue;
            }
            for (number, line) in text.lines().enumerate() {
                let found = if ignore_case {
                    line.to_lowercase().contains(&needle)
                } else {
                    line.contains(&needle)
                };
                if found {
                    if matches.len() == self.limits.max_matches {
                        cut =
                            Some("more lines match; make the text longer or the directory smaller");
                        break 'files;
                    }
                    let shown: String = line.trim_end().chars().take(300).collect();
                    matches.push(format!("{}:{}: {shown}", self.shown(&path), number + 1));
                }
            }
        }
        if matches.is_empty() {
            return Ok(match cut {
                Some(reason) => format!("nothing found so far [{reason}]"),
                None => "nothing found".to_owned(),
            });
        }
        let mut answer = matches.join("\n");
        if let Some(reason) = cut {
            let _ = write!(answer, "\n[{reason}]");
        }
        Ok(answer)
    }

    /// The files below `start` that git tracks or would add: everything but
    /// what `.gitignore` leaves out. `None` when the tree is not a working
    /// tree of git, when git is not there, or when the list is too long to
    /// take; the caller then walks the tree itself.
    fn files_git_knows(&self, start: &Path) -> Option<Vec<PathBuf>> {
        let below = start.strip_prefix(&self.root).ok()?;
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let file = |stream: &str| {
            self.scratch
                .join(format!("files-{}-{serial}.{stream}", std::process::id()))
        };
        let (stdout, stderr) = (file("out"), file("err"));
        let mut args: Vec<OsString> = [
            // Nothing a configuration could name is run for this question.
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ]
        .map(OsString::from)
        .to_vec();
        args.push(if below.as_os_str().is_empty() {
            OsString::from(".")
        } else {
            below.as_os_str().to_owned()
        });
        let spec = Spec {
            program: OsString::from("git"),
            args,
            cwd: Some(self.root.clone()),
            stdin: Stdin::Empty,
            env: Env {
                inherit: BASE_ENVIRONMENT.iter().map(OsString::from).collect(),
                set: vec![
                    ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                    ("GIT_OPTIONAL_LOCKS".into(), "0".into()),
                ],
            },
            limits: Limits {
                timeout: Duration::from_secs(20),
                idle_timeout: None,
                max_output_bytes: Some(MAX_FILE_LIST_BYTES),
                term_grace: Duration::from_secs(2),
                drain_timeout: Duration::from_secs(2),
            },
            capture: Capture {
                stdout: stdout.clone(),
                stderr: stderr.clone(),
                max_bytes: MAX_FILE_LIST_BYTES,
            },
            confinement: None,
        };
        let outcome = treadmill_proc::run(&spec, &Cancel::new());
        let listed = fs::read(&stdout);
        let _ = fs::remove_file(&stdout);
        let _ = fs::remove_file(&stderr);
        if !matches!(outcome.ok()?.end, End::Exited { code: 0 }) {
            return None;
        }
        // Git lists what its index names, whatever is on the disk now: a
        // directory that was replaced by a link still has its files
        // listed, and opening one of those would follow the link out of
        // the tree. A walk never goes into a link, and neither does this.
        let mut real: HashMap<PathBuf, bool> = HashMap::new();
        Some(
            listed
                .ok()?
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(|name| Path::new(std::ffi::OsStr::from_bytes(name)))
                .filter(|name| {
                    name.parent()
                        .is_none_or(|parent| self.is_real_directory(parent, &mut real))
                })
                .map(|name| self.root.join(name))
                .collect(),
        )
    }

    /// Whether `relative`, a path below the root, is a directory with no
    /// symbolic link on the way to it. `known` remembers the answers.
    fn is_real_directory(&self, relative: &Path, known: &mut HashMap<PathBuf, bool>) -> bool {
        if relative.as_os_str().is_empty() {
            return true;
        }
        if let Some(answer) = known.get(relative) {
            return *answer;
        }
        let answer = relative
            .parent()
            .is_none_or(|parent| self.is_real_directory(parent, known))
            && fs::symlink_metadata(self.root.join(relative)).is_ok_and(|meta| meta.is_dir());
        known.insert(relative.to_owned(), answer);
        answer
    }

    /// Puts `content` in the place of a file in one step, so that a reader
    /// sees the old file or the new one.
    fn replace_file(&self, path: &Path, raw: &str, content: &str) -> Result<(), Refusal> {
        if content.len() > self.limits.max_write_bytes {
            return Err(format!(
                "the content is {} bytes, and a file written here may have {} at most",
                content.len(),
                self.limits.max_write_bytes
            ));
        }
        if path == self.root {
            return Err(format!("`{raw}` is the repository itself, not a file"));
        }
        let mode = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => return Err(format!("`{raw}` is a directory")),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "`{raw}` is a symbolic link; write the file it points to"
                ));
            }
            Ok(meta) => Some(meta.permissions().mode()),
            Err(_) => None,
        };
        let cannot = |error: io::Error| format!("cannot write `{raw}`: {error}");
        let parent = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(cannot)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        // A new file of its own, never one that is there: a name that is
        // taken may be a link to anywhere, and writing to it would follow
        // the link past every check made on the path.
        let mut attempts = 0;
        let (temporary, created) = loop {
            let serial = self.serial.fetch_add(1, Ordering::Relaxed);
            let temporary = parent.join(format!(".{name}.{}.{serial}.tmp", std::process::id()));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempts < 100 => {
                    attempts += 1;
                }
                created => break (temporary, created),
            }
        };
        let written = created.and_then(|mut file| {
            file.write_all(content.as_bytes())?;
            if let Some(mode) = mode {
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            file.sync_all()
        });
        match written {
            Ok(()) => fs::rename(&temporary, path).map_err(|error| {
                let _ = fs::remove_file(&temporary);
                cannot(error)
            }),
            // The file could not be made, or not written. If it is not
            // this call's own, it is not this call's to remove.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(cannot(error)),
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                Err(cannot(error))
            }
        }
    }

    fn write_file(&self, arguments: &Map<String, Value>) -> Result<String, Refusal> {
        let arguments = Arguments::new(arguments, &["path", "content"])?;
        let raw = arguments.text("path")?;
        let content = arguments.text("content")?;
        let path = self.resolve(&raw)?;
        let existed = path.exists();
        self.replace_file(&path, &raw, &content)?;
        Ok(format!(
            "{} `{raw}`: {} lines, {} bytes",
            if existed { "replaced" } else { "created" },
            content.lines().count(),
            content.len()
        ))
    }

    fn edit_file(&self, arguments: &Map<String, Value>) -> Result<String, Refusal> {
        let arguments = Arguments::new(arguments, &["path", "old_text", "new_text"])?;
        let raw = arguments.text("path")?;
        let old = arguments.text("old_text")?;
        let new = arguments.text("new_text")?;
        if old.is_empty() {
            return Err("old_text is empty; to create a file use write_file".to_owned());
        }
        if old == new {
            return Err("old_text and new_text are the same; nothing would change".to_owned());
        }
        let path = self.resolve(&raw)?;
        let text = self.read_text(&path, &raw)?;
        let count = text.matches(&old).count();
        match count {
            0 => Err(format!(
                "old_text is not in `{raw}`. It must match exactly, spaces and line breaks \
                 included; read the file again and copy the lines from it"
            )),
            1 => {
                let at = text.find(&old).unwrap_or(0);
                let line = text[..at].matches('\n').count() + 1;
                self.replace_file(&path, &raw, &text.replacen(&old, &new, 1))?;
                Ok(format!("edited `{raw}` at line {line}"))
            }
            _ => Err(format!(
                "old_text is in `{raw}` {count} times; add lines around it until it is there once"
            )),
        }
    }

    fn run(
        &self,
        arguments: &Map<String, Value>,
        time_left: Duration,
        cancel: &Cancel,
    ) -> ToolOutcome {
        let timeout = self.limits.run_timeout.min(time_left);
        let words = Arguments::new(arguments, &["command"])
            .and_then(|arguments| arguments.text("command"))
            .and_then(|command| split_command(&command));
        let words = match words {
            Ok(words) => words,
            Err(reason) => return ToolOutcome::Failed(reason),
        };
        let program = &words[0];
        if !self.run_allow.iter().any(|allowed| allowed == program) {
            return ToolOutcome::Failed(format!(
                "`{program}` may not be run here; these may: {}",
                self.run_allow.join(", ")
            ));
        }
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let file = |stream: &str| {
            self.scratch
                .join(format!("run-{}-{serial}.{stream}", std::process::id()))
        };
        let (stdout, stderr) = (file("out"), file("err"));
        // Half of an answer for each stream.
        let keep = u64::try_from((self.limits.max_result_bytes / 2).saturating_sub(200))
            .unwrap_or(u64::MAX);
        let spec = Spec {
            program: OsString::from(program),
            args: words[1..].iter().map(OsString::from).collect(),
            cwd: Some(self.root.clone()),
            stdin: Stdin::Empty,
            env: Env {
                inherit: BASE_ENVIRONMENT
                    .iter()
                    .copied()
                    .chain(self.env_allow.iter().map(String::as_str))
                    .map(OsString::from)
                    .collect(),
                set: Vec::new(),
            },
            limits: Limits {
                timeout,
                idle_timeout: None,
                max_output_bytes: Some(self.limits.run_output_bytes),
                term_grace: Duration::from_secs(2),
                drain_timeout: Duration::from_secs(2),
            },
            capture: Capture {
                stdout: stdout.clone(),
                stderr: stderr.clone(),
                max_bytes: keep,
            },
            confinement: None,
        };
        let spec = self.sandbox.wrap(spec, &[&self.root]);
        let outcome = treadmill_proc::run(&spec, cancel);
        let read = |path: &Path| {
            let mut text = String::new();
            if let Ok(mut file) = fs::File::open(path) {
                let mut bytes = Vec::new();
                let _ = file.read_to_end(&mut bytes);
                text = String::from_utf8_lossy(&bytes).into_owned();
            }
            let _ = fs::remove_file(path);
            text
        };
        let (out, err) = (read(&stdout), read(&stderr));
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                return ToolOutcome::Failed(format!("`{program}` could not be run: {error}"));
            }
        };
        let ended = match outcome.end {
            End::Cancelled => return ToolOutcome::Cancelled,
            End::Exited { code } => format!("exit code {code}"),
            End::Signaled { signal } => format!("ended by signal {signal}"),
            End::TimedOut => format!("stopped: it ran longer than {} seconds", timeout.as_secs()),
            End::Stalled => "stopped: it was silent for too long".to_owned(),
            End::OutputLimit => "stopped: it printed too much".to_owned(),
        };
        let mut answer = ended;
        for (name, text) in [("stdout", out), ("stderr", err)] {
            if !text.trim().is_empty() {
                let _ = write!(answer, "\n--- {name} ---\n{}", text.trim_end());
            }
        }
        let answer = self.capped(answer);
        // A program that ran to its end did what was asked, whatever it
        // found: a test that fails is an answer, and `grep` ends with 1
        // when there is nothing to find. The call failed only when the
        // program did not get to its end.
        match outcome.end {
            End::Exited { .. } => ToolOutcome::Done(answer),
            _ => ToolOutcome::Failed(answer),
        }
    }
}

fn missing(raw: &str, error: &io::Error) -> Refusal {
    match error.kind() {
        io::ErrorKind::NotFound => format!("there is no `{raw}`"),
        _ => format!("cannot read `{raw}`: {error}"),
    }
}

/// The arguments of one call, checked against the names the function has.
struct Arguments<'a>(&'a Map<String, Value>);

impl<'a> Arguments<'a> {
    fn new(arguments: &'a Map<String, Value>, known: &[&str]) -> Result<Self, Refusal> {
        match arguments
            .keys()
            .find(|name| !known.contains(&name.as_str()))
        {
            Some(unknown) => Err(format!(
                "there is no argument `{unknown}`; the arguments are {}",
                known.join(", ")
            )),
            None => Ok(Self(arguments)),
        }
    }

    fn text(&self, name: &str) -> Result<String, Refusal> {
        match self.0.get(name) {
            Some(Value::String(text)) => Ok(text.clone()),
            Some(Value::Null) | None => Err(format!("the argument `{name}` is missing")),
            Some(_) => Err(format!("the argument `{name}` must be a string")),
        }
    }

    fn text_or(&self, name: &str, default: &str) -> Result<String, Refusal> {
        match self.0.get(name) {
            Some(Value::Null) | None => Ok(default.to_owned()),
            Some(_) => self.text(name),
        }
    }

    /// A whole number from 0 up. A number written as a string is taken
    /// too: small models write `"3"`.
    fn count_or(&self, name: &str, default: usize) -> Result<usize, Refusal> {
        let wrong = || format!("the argument `{name}` must be a whole number from 1 up");
        match self.0.get(name) {
            Some(Value::Null) | None => Ok(default),
            Some(Value::Number(number)) => number
                .as_u64()
                .and_then(|number| usize::try_from(number).ok())
                .ok_or_else(wrong),
            Some(Value::String(text)) => text.trim().parse().map_err(|_| wrong()),
            Some(_) => Err(wrong()),
        }
    }

    fn flag_or(&self, name: &str, default: bool) -> Result<bool, Refusal> {
        match self.0.get(name) {
            Some(Value::Null) | None => Ok(default),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(Value::String(text)) if text == "true" => Ok(true),
            Some(Value::String(text)) if text == "false" => Ok(false),
            Some(_) => Err(format!("the argument `{name}` must be true or false")),
        }
    }
}

/// Splits a command line into words, the way a shell would for a plain
/// command: spaces separate, single quotes keep everything, double quotes
/// keep everything but take `\"` and `\\`, and a backslash outside quotes
/// keeps the next character. Anything that would need a shell is refused.
///
/// # Errors
///
/// Returns a sentence for the model that says what cannot be done.
pub fn split_command(command: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut characters = command.chars();
    while let Some(character) = characters.next() {
        match character {
            '\'' => {
                started = true;
                loop {
                    match characters.next() {
                        Some('\'') => break,
                        Some(inner) => word.push(inner),
                        None => return Err("a single quote is not closed".to_owned()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match characters.next() {
                        Some('"') => break,
                        Some('\\') => match characters.next() {
                            Some(escaped @ ('"' | '\\')) => word.push(escaped),
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err("a double quote is not closed".to_owned()),
                        },
                        Some('$' | '`') => {
                            return Err(
                                "there is no shell here: `$` and backquotes are not replaced by \
                                 anything. Put the text in single quotes if it is meant as it is"
                                    .to_owned(),
                            );
                        }
                        Some(inner) => word.push(inner),
                        None => return Err("a double quote is not closed".to_owned()),
                    }
                }
            }
            '\\' => match characters.next() {
                Some(escaped) => {
                    started = true;
                    word.push(escaped);
                }
                None => return Err("the command ends with a backslash".to_owned()),
            },
            ' ' | '\t' => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            special if SHELL_CHARACTERS.contains(special) => {
                return Err(format!(
                    "there is no shell here, so `{}` does nothing: no pipes, no redirection, \
                     no wildcards, no variables, one program for each call. Put the character \
                     in single quotes if it is meant as it is",
                    special.escape_default()
                ));
            }
            other => {
                started = true;
                word.push(other);
            }
        }
    }
    if started {
        words.push(word);
    }
    match words.first() {
        None => Err("the command is empty".to_owned()),
        Some(program) if program.is_empty() => Err("the program's name is empty".to_owned()),
        Some(program) if program.contains('/') => Err(format!(
            "`{program}` is a path; name the program as it is on the list"
        )),
        Some(_) => Ok(words),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_split_into_words_without_a_shell() {
        let words = |command: &str| split_command(command).unwrap();
        assert_eq!(words("cargo test"), ["cargo", "test"]);
        assert_eq!(words("  cargo   test\t-q "), ["cargo", "test", "-q"]);
        assert_eq!(
            words(r#"git commit -m "say \"hi\" \\ there""#),
            ["git", "commit", "-m", r#"say "hi" \ there"#]
        );
        assert_eq!(words("grep 'a|b $x *' src"), ["grep", "a|b $x *", "src"]);
        assert_eq!(words(r"echo a\ b \*"), ["echo", "a b", "*"]);
        assert_eq!(words("echo '' \"\""), ["echo", "", ""]);
        assert_eq!(words(r#"echo "a\nb""#), ["echo", r"a\nb"]);
        assert_eq!(words("echo a'b'\"c\""), ["echo", "abc"]);
    }

    #[test]
    fn what_needs_a_shell_is_refused_with_the_reason() {
        for (command, needle) in [
            ("cargo test | tail", "no shell"),
            ("cargo test > out.txt", "no shell"),
            ("cargo test && cargo doc", "no shell"),
            ("cargo test; rm -rf .", "no shell"),
            ("ls *.rs", "no shell"),
            ("echo $HOME", "no shell"),
            ("echo \"$HOME\"", "no shell"),
            ("echo `id`", "no shell"),
            ("echo $(id)", "no shell"),
            ("cargo test\nrm x", "no shell"),
            ("echo 'open", "single quote"),
            ("echo \"open", "double quote"),
            ("echo open\\", "backslash"),
            ("", "empty"),
            ("   ", "empty"),
            ("'' x", "name is empty"),
            ("/bin/sh -c id", "is a path"),
            ("./script.sh", "is a path"),
        ] {
            let reason = split_command(command).unwrap_err();
            assert!(reason.contains(needle), "{command:?}: {reason}");
        }
    }
}
