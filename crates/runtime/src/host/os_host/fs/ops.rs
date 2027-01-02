use super::super::args::{arg_bool, arg_bytes, arg_i64, arg_opt, arg_str, bytes_value};
use super::super::completion::Completions;
use crate::resumable::CallSite;
use super::super::{AnswerTarget, Keyed, OsHost, FIRST_HANDLE_ID};
use super::{FdEntry, FsTable, PipeEnd};
use orbital_core_base::os::{OsError, OsErrorKind, OsOp};
use orbital_core_base::os_grants::{AnchoredPath, FsMode, GrantAnchor, OsAnchors, OsGrants};
use orbital_core_base::value::{Value, ValueMap};
use std::collections::VecDeque;
#[cfg(unix)]
use std::ffi::CString;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LINKS: u32 = 40;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn answer(
    op: OsOp,
    args: &[Value],
    host: &OsHost<'_>,
) -> Option<Result<Value, OsError>> {
    answer_context(&Cx::new(op, host), args)
}

fn answer_context(cx: &Cx<'_>, args: &[Value]) -> Option<Result<Value, OsError>> {
    let op = cx.op;
    if op == OsOp::Close {
        let fd = match arg_i64(args, 0, op) {
            Ok(fd) => fd,
            Err(e) => return Some(Err(e)),
        };
        if fd < FIRST_HANDLE_ID || !cx.fs.fds.contains(fd) {
            return None;
        }
        cx.fs.kept.remove(fd);
        if let Some(entry) = cx.fs.fds.remove(fd) {
            entry.cancel_reads();
        }
        return Some(Ok(obj([])));
    }
    Some(cx.run(args))
}

fn obj<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Object(
        (pairs
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect::<ValueMap>()).into(),
    )
}

fn num(n: u64) -> Value {
    Value::Number(n as f64)
}

fn text(path: &Path) -> Value {
    Value::string(path.to_string_lossy().into_owned())
}

/// The root `path` starts at: `/`, or a drive's root (`C:\`, Windows); `None` for any other platform prefix (UNC,
/// device, drive-relative), which no grant names.
fn root_of(path: &Path) -> Option<PathBuf> {
    let mut drive: Option<PathBuf> = None;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    drive = Some(PathBuf::from(format!("{}:\\", char::from(letter.to_ascii_uppercase()))));
                }
                _ => return None,
            },
            Component::RootDir => return Some(drive.unwrap_or_else(|| PathBuf::from("/"))),
            _ => return drive.is_none().then(|| PathBuf::from("/")),
        }
    }
    drive.is_none().then(|| PathBuf::from("/"))
}

/// The absolute path `raw` names: as written, a `~/` or `./` form under its anchor, or a bare relative path under `cwd`,
/// the working directory `os/chdir` set.
pub(crate) fn named_path(anchors: &OsAnchors, cwd: Option<&Path>, raw: &str) -> Result<PathBuf, String> {
    if let Some(anchored) = anchors.expand(raw)? {
        return Ok(anchored);
    }
    let given = Path::new(raw);
    #[cfg(windows)]
    if let Some(named) = under_its_drive(given) {
        return Ok(named);
    }
    if given.is_absolute() {
        return Ok(given.to_path_buf());
    }
    cwd.map(|cwd| cwd.join(given)).ok_or_else(|| format!("{raw} is relative and no working directory is set (os/chdir)"))
}

/// The drive path a program spells under the root, as its grants do (`/C:/x`): `C:/x`.
#[cfg(any(windows, test))]
pub(super) fn under_its_drive(path: &Path) -> Option<PathBuf> {
    let rest = path.to_str()?.strip_prefix('/')?;
    match rest.as_bytes() {
        [letter, b':'] if letter.is_ascii_alphabetic() => Some(PathBuf::from(format!("{rest}/"))),
        [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic() => Some(PathBuf::from(rest)),
        _ => None,
    }
}

pub(crate) fn lexical(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let named = under_its_drive(path);
    #[cfg(windows)]
    let path = named.as_deref().unwrap_or(path);
    let root = root_of(path)?;
    let mut out = root.clone();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if out == root || !out.pop() {
                    return None;
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Some(out)
}

#[cfg(unix)]
fn too_many_links() -> io::Error {
    io::Error::from_raw_os_error(libc::ELOOP)
}

#[cfg(not(unix))]
fn too_many_links() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "too many levels of symbolic links")
}

pub(crate) fn resolve(path: &Path, follow_last: bool) -> io::Result<PathBuf> {
    let unrooted = || io::Error::new(io::ErrorKind::InvalidInput, "not a drive or `/`-rooted path");
    let mut root = root_of(path).ok_or_else(unrooted)?;
    let mut queue: VecDeque<OsString> = VecDeque::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => queue.push_back(part.to_os_string()),
            Component::ParentDir => queue.push_back("..".into()),
            _ => {}
        }
    }
    let mut cur = root.clone();
    let mut links = 0u32;
    while let Some(part) = queue.pop_front() {
        if part == ".." {
            if cur != root {
                cur.pop();
            }
            continue;
        }
        let next = cur.join(&part);
        match fs::symlink_metadata(&next) {
            Ok(md) if md.file_type().is_symlink() && (follow_last || !queue.is_empty()) => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(too_many_links());
                }
                let target = fs::read_link(&next)?;
                if target.has_root() {
                    cur = root_of(&target).ok_or_else(unrooted)?;
                    root.clone_from(&cur);
                }
                for component in target.components().rev() {
                    match component {
                        Component::Normal(p) => queue.push_front(p.to_os_string()),
                        Component::ParentDir => queue.push_front("..".into()),
                        _ => {}
                    }
                }
            }
            Ok(_) => cur = next,
            Err(e) if e.kind() == io::ErrorKind::NotFound => cur = next,
            Err(e) => return Err(e),
        }
    }
    Ok(cur)
}

fn kind_of(file_type: fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_dir() {
        "dir"
    } else if file_type.is_file() {
        "file"
    } else {
        "other"
    }
}

#[cfg(unix)]
fn millis(sec: i64, nsec: i64) -> Value {
    Value::Number(sec as f64 * 1000.0 + nsec as f64 / 1_000_000.0)
}

#[cfg(unix)]
fn stat_value(md: &fs::Metadata, _path: &Path, _follow: bool) -> io::Result<Value> {
    Ok(obj([
        ("kind", Value::string(kind_of(md.file_type()).to_string())),
        ("size", num(md.len())),
        ("mode", num(u64::from(md.mode() & 0o7777))),
        ("uid", num(u64::from(md.uid()))),
        ("gid", num(u64::from(md.gid()))),
        ("atime", millis(md.atime(), md.atime_nsec())),
        ("mtime", millis(md.mtime(), md.mtime_nsec())),
        ("ctime", millis(md.ctime(), md.ctime_nsec())),
    ]))
}

/// Windows has no owner ids or permission bits: `uid`/`gid` are 0 and `mode` is the read-only attribute as
/// `0o444`/`0o666` (`0o555`/`0o777` for a directory), as libuv reports them; `ctime` is the NTFS change time.
#[cfg(windows)]
fn stat_value(md: &fs::Metadata, path: &Path, follow: bool) -> io::Result<Value> {
    use std::os::windows::fs::MetadataExt;
    let mut mode: u64 = if md.permissions().readonly() { 0o444 } else { 0o666 };
    if md.is_dir() {
        mode |= 0o111;
    }
    Ok(obj([
        ("kind", Value::string(kind_of(md.file_type()).to_string())),
        ("size", num(md.len())),
        ("mode", num(mode)),
        ("uid", num(0)),
        ("gid", num(0)),
        ("atime", filetime_millis(md.last_access_time() as i64)),
        ("mtime", filetime_millis(md.last_write_time() as i64)),
        ("ctime", filetime_millis(windows::change_time(path, follow)?)),
    ]))
}

/// A Windows `FILETIME` (100 ns ticks since 1601-01-01) as Unix milliseconds.
#[cfg(windows)]
fn filetime_millis(ticks: i64) -> Value {
    const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    Value::Number((ticks - UNIX_EPOCH_TICKS) as f64 / 10_000.0)
}

struct Located {
    norm: PathBuf,
    real: PathBuf,
}

struct Flags {
    read: bool,
    write: bool,
    append: bool,
    create: bool,
    truncate: bool,
    exclusive: bool,
}

fn io_os_error(op: OsOp, path: &Path, e: &io::Error) -> OsError {
    let kind = match e.kind() {
        io::ErrorKind::NotFound => OsErrorKind::NotFound,
        io::ErrorKind::AlreadyExists => OsErrorKind::Exists,
        io::ErrorKind::PermissionDenied => OsErrorKind::Denied,
        io::ErrorKind::TimedOut => OsErrorKind::Timeout,
        io::ErrorKind::BrokenPipe => OsErrorKind::Closed,
        io::ErrorKind::InvalidInput
        | io::ErrorKind::InvalidData
        | io::ErrorKind::IsADirectory
        | io::ErrorKind::NotADirectory
        | io::ErrorKind::InvalidFilename => OsErrorKind::Invalid,
        _ if invalid_os_code(e.raw_os_error()) => OsErrorKind::Invalid,
        _ => OsErrorKind::Io,
    };
    OsError::new(kind, format!("{}: {}: {e}", op.name(), path.display()))
}

#[cfg(unix)]
fn invalid_os_code(code: Option<i32>) -> bool {
    matches!(code, Some(c) if c == libc::ELOOP || c == libc::EBADF || c == libc::ENAMETOOLONG)
}

/// `ERROR_INVALID_HANDLE` (6), `ERROR_FILENAME_EXCED_RANGE` (206), `ERROR_CANT_RESOLVE_FILENAME` (1921).
#[cfg(windows)]
fn invalid_os_code(code: Option<i32>) -> bool {
    matches!(code, Some(6 | 206 | 1921))
}

/// What `os/read` reads: a duplicate of an open file, which outlives a close of its fd, a file's bytes already taken,
/// or a child's pipe.
enum ReadSource {
    File(fs::File),
    Taken(Vec<u8>),
    Pipe(PipeEnd),
}

/// The blocking half of `os/read`: the bytes read.
fn read_bytes(op: OsOp, count: u64, source: ReadSource) -> Result<Vec<u8>, OsError> {
    let mut buf = Vec::new();
    match source {
        ReadSource::File(file) => file.take(count).read_to_end(&mut buf).map(|_| ()),
        ReadSource::Taken(taken) => return Ok(taken),
        ReadSource::Pipe(PipeEnd::Stdout(pipe)) => pipe_read(&pipe, count, &mut buf),
        ReadSource::Pipe(PipeEnd::Stderr(pipe)) => pipe_read(&pipe, count, &mut buf),
        ReadSource::Pipe(PipeEnd::Stdin(_)) => Ok(()),
    }
    .map_err(|e| match e.kind() {
        io::ErrorKind::ConnectionAborted => OsError::new(OsErrorKind::Closed, format!("{}: fd closed during read", op.name())),
        _ => io_os_error(op, Path::new("fd"), &e),
    })?;
    Ok(buf)
}

fn read_reply(count: u64, buf: &[u8]) -> Value {
    obj([("data", bytes_value(buf)), ("eof", Value::Bool(count > 0 && buf.is_empty()))])
}

/// `os/read`'s answer: the bytes a cancelled read left with the descriptor come first; a pipe is read only when none are kept.
fn finish_read(fs: &FsTable, fd: i64, op: OsOp, count: u64, source: ReadSource) -> (Result<Value, OsError>, Vec<u8>) {
    if matches!(source, ReadSource::Pipe(_)) {
        if let Some(bytes) = fs.kept.take(fd, usize::try_from(count).unwrap_or(usize::MAX)) {
            return (Ok(read_reply(count, &bytes)), bytes);
        }
    }
    match read_bytes(op, count, source) {
        Ok(bytes) => (Ok(read_reply(count, &bytes)), bytes),
        Err(e) => (Err(e), Vec::new()),
    }
}

pub(super) fn read_later(args: &[Value], key: &str, site: &CallSite, host: &OsHost<'_>) -> Result<(), OsError> {
    read_to(args, Keyed { key, site }, host)
}

pub(super) fn read_to<R: AnswerTarget>(args: &[Value], target: R, host: &OsHost<'_>) -> R::Started {
    let cx = Cx::new(OsOp::Read, host);
    let asked = || -> Result<_, OsError> {
        let fd = cx.fd_arg(args, 0)?;
        let (count, source) = cx.read_source(args)?;
        // A keyed read parks no turn: a later write, seek or truncate of its dispatch must not reach its bytes.
        let source = match source {
            file @ ReadSource::File(_) if R::KEYED => ReadSource::Taken(read_bytes(OsOp::Read, count, file)?),
            source => source,
        };
        Ok((fd, count, source))
    };
    let (fd, count, source) = match asked() {
        Ok(asked) => asked,
        Err(error) => return target.refused(error),
    };
    let (fs, kept_fs) = (host.handles.fs.clone(), host.handles.fs.clone());
    let turn = fs.reads.ticket(fd);
    let start = turn.start();
    target.run(
        OsOp::Read,
        &host.handles.completions,
        move |job| start.submit(job),
        move || {
            let (outcome, bytes) = finish_read(&fs, fd, OsOp::Read, count, source);
            (outcome, (bytes, turn))
        },
        move |(bytes, _turn)| kept_fs.keep(fd, bytes),
    )
}

struct OpenedFile {
    table: Arc<super::super::HandleSlab<FdEntry>>,
    fd: Option<i64>,
}

impl OpenedFile {
    fn release(mut self) -> Value {
        let fd = self.fd.take().expect("owned Open allocation");
        obj([("fd", Value::Number(fd as f64))])
    }
}

impl Drop for OpenedFile {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() { self.table.remove(fd); }
    }
}

enum FsCompletion {
    Answer(Result<Value, OsError>),
    Open(Result<OpenedFile, OsError>),
}

pub(super) fn later(
    op: OsOp,
    args: &[Value],
    key: &str,
    site: &CallSite,
    host: &OsHost<'_>,
) -> Result<(), OsError> {
    let (fs, net) = (host.handles.fs.clone(), host.handles.net.clone());
    let (grants, anchors) = (host.grants.clone(), host.handles.anchors.clone());
    let cwd = fs.cwd.lock().clone();
    let reads = host.handles.reads.get().cloned();
    let args = args.to_vec();
    Completions::spawn_later(&host.handles.completions, key, site, move |_| {
        let cx = Cx { op, grants: &grants, anchors: &anchors, fs: &fs, reads: reads.as_ref(), cwd };
        if op == OsOp::Open {
            FsCompletion::Open(cx.open(&args))
        } else {
            let answered = answer_context(&cx, &args);
            let answered = match (answered, op) {
                (None, OsOp::Close) => super::super::net::close(&args, &net),
                (answered, _) => answered,
            };
            FsCompletion::Answer(super::super::finish_answer(op, answered))
        }
    }, |completions, key, site, outcome| {
        let result = match outcome {
            FsCompletion::Answer(result) => result,
            FsCompletion::Open(result) => result.map(OpenedFile::release),
        };
        completions.deliver(key, site, result);
    }).map_err(|error| super::super::net::later_error(op, error, key))
}

struct Cx<'a> {
    op: OsOp,
    grants: &'a OsGrants,
    anchors: &'a OsAnchors,
    fs: &'a FsTable,
    reads: Option<&'a orbital_core_base::read_set::ReadRecorder>,
    cwd: Option<PathBuf>,
}

impl<'a> Cx<'a> {
    fn new(op: OsOp, host: &'a OsHost<'_>) -> Self {
        Self { op, grants: host.grants, anchors: &host.handles.anchors,
            fs: &host.handles.fs, reads: host.handles.reads.get(), cwd: host.handles.fs.cwd.lock().clone() }
    }

    fn err(&self, kind: OsErrorKind, what: impl std::fmt::Display) -> OsError {
        OsError::new(kind, format!("{}: {what}", self.op.name()))
    }

    fn io(&self, path: &Path, e: &io::Error) -> OsError {
        io_os_error(self.op, path, e)
    }

    fn fd_io(&self, e: &io::Error) -> OsError {
        self.io(Path::new("fd"), e)
    }

    fn absolute(&self, raw: &str) -> Result<PathBuf, OsError> {
        named_path(self.anchors, self.cwd.as_deref(), raw).map_err(|m| self.err(OsErrorKind::Invalid, m))
    }

    fn allow(&self, path: &Path, mode: FsMode) -> Result<(), OsError> {
        if self.grants.fs_allows_at(path, mode, self.anchors) {
            Ok(())
        } else {
            Err(self.err(
                OsErrorKind::Denied,
                format!("{} is not granted for {mode:?}", path.display()),
            ))
        }
    }

    fn locate(&self, raw: &str, mode: FsMode, follow_last: bool) -> Result<Located, OsError> {
        if raw.is_empty() {
            return Err(self.err(OsErrorKind::Invalid, "empty path"));
        }
        let absolute = self.absolute(raw)?;
        let norm = lexical(&absolute).ok_or_else(|| {
            self.err(OsErrorKind::Denied, format!("{raw} climbs above the root"))
        })?;
        self.allow(&norm, mode)?;
        let real = resolve(&norm, follow_last).map_err(|e| self.io(&norm, &e))?;
        if real != norm {
            self.allow(&real, mode).map_err(|_| {
                self.err(
                    OsErrorKind::Denied,
                    format!(
                        "{} resolves to {}, outside the grant",
                        norm.display(),
                        real.display()
                    ),
                )
            })?;
        }
        Ok(Located { norm, real })
    }

    fn require(&self, at: &Located, mode: FsMode) -> Result<(), OsError> {
        self.allow(&at.norm, mode)?;
        if at.real != at.norm {
            self.allow(&at.real, mode)?;
        }
        Ok(())
    }

    fn path(&self, raw: &str, mode: FsMode, follow_last: bool) -> Result<PathBuf, OsError> {
        Ok(self.locate(raw, mode, follow_last)?.real)
    }

    fn missing(&self, at: &Located) -> Result<bool, OsError> {
        match fs::symlink_metadata(&at.real) {
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(self.io(&at.real, &e)),
        }
    }

    fn write_target(&self, raw: &str) -> Result<PathBuf, OsError> {
        let at = self.locate(raw, FsMode::Write, true)?;
        if self.missing(&at)? {
            self.require(&at, FsMode::Create)?;
        }
        Ok(at.real)
    }

    fn fd_arg(&self, args: &[Value], i: usize) -> Result<i64, OsError> {
        arg_i64(args, i, self.op)
    }

    fn with_fd<R>(
        &self,
        fd: i64,
        f: impl FnOnce(&mut FdEntry) -> Result<R, OsError>,
    ) -> Result<R, OsError> {
        self.fs.fds.with(fd, f).unwrap_or_else(|| {
            Err(self.err(OsErrorKind::Closed, format!("fd {fd} is not open")))
        })
    }

    fn with_file<R>(
        &self,
        fd: i64,
        f: impl FnOnce(&mut fs::File) -> Result<R, OsError>,
    ) -> Result<R, OsError> {
        self.with_fd(fd, |entry| match entry {
            FdEntry::File(file) => f(file),
            _ => Err(self.err(
                OsErrorKind::Invalid,
                format!("fd {fd} is a pipe, not a file"),
            )),
        })
    }

    fn mode_arg(&self, args: &[Value], i: usize) -> Result<Option<u32>, OsError> {
        match arg_opt(args, i) {
            None => Ok(None),
            Some(_) => {
                let mode = arg_i64(args, i, self.op)?;
                u32::try_from(mode)
                    .ok()
                    .filter(|m| *m <= 0o7777)
                    .map(Some)
                    .ok_or_else(|| {
                        self.err(OsErrorKind::Invalid, "mode must be within 0..=0o7777")
                    })
            }
        }
    }

    fn run(&self, args: &[Value]) -> Result<Value, OsError> {
        match self.op {
            OsOp::ReadFile => self.read_file(args),
            OsOp::WriteFile => self.write_file(args, false),
            OsOp::AppendFile => self.write_file(args, true),
            OsOp::Open => self.open(args).map(OpenedFile::release),
            OsOp::Close => Ok(obj([])),
            OsOp::Read => self.read(args),
            OsOp::Write => self.write(args),
            OsOp::Seek => self.seek(args),
            OsOp::Truncate => self.truncate(args),
            OsOp::Fsync => {
                let fd = self.fd_arg(args, 0)?;
                self.with_file(fd, |f| f.sync_all().map_err(|e| self.fd_io(&e)))?;
                Ok(obj([]))
            }
            OsOp::Copy => self.copy(args),
            OsOp::Rename => self.rename(args),
            OsOp::Remove => self.remove(args),
            OsOp::Link => self.link(args),
            OsOp::Symlink => self.symlink(args),
            OsOp::Readlink => {
                let path = self.path(arg_str(args, 0, self.op)?, FsMode::Read, false)?;
                let target = fs::read_link(&path).map_err(|e| self.io(&path, &e))?;
                Ok(obj([("target", text(&target))]))
            }
            OsOp::WatchFiles => {
                Err(self.err(OsErrorKind::Unsupported, "streaming host not implemented"))
            }
            OsOp::Mkdir => self.mkdir(args),
            OsOp::Rmdir => self.rmdir(args),
            OsOp::ListDir => self.list_dir(args),
            OsOp::Glob => self.glob(args),
            OsOp::Mktemp => self.mktemp(args),
            OsOp::Realpath => {
                let path = self.path(arg_str(args, 0, self.op)?, FsMode::Read, true)?;
                fs::symlink_metadata(&path).map_err(|e| self.io(&path, &e))?;
                Ok(obj([("path", text(&path))]))
            }
            OsOp::Cwd => match self.fs.cwd.lock().as_ref() {
                Some(cwd) => Ok(obj([("path", text(cwd))])),
                None => Err(self.err(
                    OsErrorKind::Invalid,
                    "no working directory is set (os/chdir)",
                )),
            },
            OsOp::Chdir => {
                let path = self.path(arg_str(args, 0, self.op)?, FsMode::Read, true)?;
                let md = fs::metadata(&path).map_err(|e| self.io(&path, &e))?;
                if !md.is_dir() {
                    return Err(self.err(
                        OsErrorKind::Invalid,
                        format!("{} is not a directory", path.display()),
                    ));
                }
                *self.fs.cwd.lock() = Some(path);
                Ok(obj([]))
            }
            OsOp::Stat | OsOp::Lstat => {
                let follow = self.op == OsOp::Stat;
                let path = self.path(arg_str(args, 0, self.op)?, FsMode::Read, follow)?;
                let md = if follow {
                    fs::metadata(&path)
                } else {
                    fs::symlink_metadata(&path)
                }
                .map_err(|e| self.io(&path, &e))?;
                stat_value(&md, &path, follow).map_err(|e| self.io(&path, &e))
            }
            OsOp::Access => self.access(args),
            OsOp::Exists => {
                let path = self.path(arg_str(args, 0, self.op)?, FsMode::Read, true)?;
                Ok(obj([("ok", Value::Bool(fs::metadata(&path).is_ok()))]))
            }
            OsOp::Chmod => {
                let path = self.path(arg_str(args, 0, self.op)?, FsMode::Meta, true)?;
                let mode = self
                    .mode_arg(args, 1)?
                    .ok_or_else(|| self.err(OsErrorKind::Invalid, "missing mode"))?;
                set_mode(&path, mode).map_err(|e| self.io(&path, &e))?;
                Ok(obj([]))
            }
            OsOp::Chown => self.chown(args),
            OsOp::Utimes => self.utimes(args),
            _ => Err(self.err(OsErrorKind::Unsupported, "not a file operation")),
        }
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Windows keeps one permission: the read-only attribute, set when `mode` grants no write bit.
#[cfg(windows)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(mode & 0o222 == 0);
    fs::set_permissions(path, permissions)
}

/// A file or directory mode applies only when the call creates it: through the open on Unix, and on Windows as the
/// read-only attribute once it exists ([`set_mode`]).
#[cfg(unix)]
fn open_mode(options: &mut fs::OpenOptions, mode: Option<u32>) {
    if let Some(mode) = mode {
        options.mode(mode);
    }
}

#[cfg(windows)]
fn open_mode(_options: &mut fs::OpenOptions, _mode: Option<u32>) {}

#[cfg(unix)]
fn created_mode(_path: &Path, _mode: Option<u32>, _created: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn created_mode(path: &Path, mode: Option<u32>, created: bool) -> io::Result<()> {
    match mode {
        Some(mode) if created => set_mode(path, mode),
        _ => Ok(()),
    }
}

fn system_time(ms: i64) -> Option<SystemTime> {
    let delta = Duration::from_millis(ms.unsigned_abs());
    if ms >= 0 {
        UNIX_EPOCH.checked_add(delta)
    } else {
        UNIX_EPOCH.checked_sub(delta)
    }
}

#[cfg(unix)]
fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

#[cfg(unix)]
const CLOSE_POLL_MS: libc::c_int = 50;

#[cfg(unix)]
fn pipe_read<T: Read>(pipe: &super::ReadPipe<T>, count: u64, out: &mut Vec<u8>) -> io::Result<()> {
    let mut buf = vec![0u8; count as usize];
    let mut guard = pipe.lock();
    loop {
        if pipe.is_cancelled() {
            return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
        }
        let mut waiting = libc::pollfd { fd: pipe.raw(), events: libc::POLLIN, revents: 0 };
        // SAFETY: `waiting` is one valid pollfd and the descriptor stays open while `pipe` is held.
        match unsafe { libc::poll(&mut waiting, 1, CLOSE_POLL_MS) } {
            0 => continue,
            n if n < 0 => {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            _ => break,
        }
    }
    let n = guard.read(&mut buf)?;
    buf.truncate(n);
    *out = buf;
    Ok(())
}

/// A pipe read on Windows waits in bounded peeks, as the Unix read waits in bounded polls, so `os/close` cancels it.
#[cfg(windows)]
fn pipe_read<T: Read + std::os::windows::io::AsRawHandle>(
    pipe: &super::ReadPipe<T>,
    count: u64,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    let mut buf = vec![0u8; count as usize];
    let mut guard = pipe.lock();
    loop {
        if pipe.is_cancelled() {
            return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
        }
        match windows::pipe_available(guard.as_raw_handle()) {
            Ok(0) => std::thread::sleep(Duration::from_millis(50)),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
            Err(e) => return Err(e),
        }
    }
    let n = match guard.read(&mut buf) {
        Ok(n) => n,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(e) => return Err(e),
    };
    buf.truncate(n);
    *out = buf;
    Ok(())
}

mod files;
mod paths;
mod dirs;
mod metadata;
#[cfg(windows)]
mod windows;

#[cfg(test)]
mod io_error_kind_tests {
    use super::*;

    #[test]
    fn g_std_533_a_broken_pipe_reads_as_closed_and_a_control_other_error_reads_as_io() {
        let broken = io_os_error(OsOp::Read, Path::new("fd"), &io::Error::from(io::ErrorKind::BrokenPipe));
        assert_eq!(broken.kind, OsErrorKind::Closed);
        let other = io_os_error(OsOp::Read, Path::new("fd"), &io::Error::from(io::ErrorKind::Interrupted));
        assert_eq!(other.kind, OsErrorKind::Io, "control: an unmapped error stays io");
    }
}
